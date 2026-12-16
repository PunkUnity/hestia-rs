//! Paced Direct video releases at most one picture per display refresh.
//! Pictures that are ready together take successive refreshes, oldest
//! first, instead of all but the newest being dropped. A per-mode limit
//! caps how far behind the next refresh a picture may be queued; beyond it
//! the oldest pictures are dropped, and a queue that stays two or more
//! refreshes behind drops one picture to catch up.

#[derive(Clone, Copy)]
pub(crate) struct DisplaySlot {
    refresh_ns: i64,
    period_ns: i64,
    pub(crate) timestamp_ns: i64,
}

/// A queue at least this many refreshes behind for this long drops a picture.
const CATCH_UP_BEHIND: i64 = 2;
const CATCH_UP_AFTER_NS: i64 = 1_000_000_000;

/// What to do with pictures that are ready together, oldest first.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Batch {
    /// Oldest pictures to drop.
    pub(crate) discard: usize,
    /// Pictures to show, one per refresh from `first`.
    pub(crate) keep: usize,
    /// Kept pictures that go to a later refresh than the next one.
    pub(crate) later: usize,
    /// Of the dropped pictures, the one dropped to catch up.
    pub(crate) catch_up: bool,
}

#[derive(Default)]
pub(crate) struct ReleaseSchedule {
    last: Option<DisplaySlot>,
    behind_since: Option<i64>,
}

impl ReleaseSchedule {
    /// The next refresh a picture released now can make.
    fn upcoming(now: i64, vsync: i64, period: i64) -> DisplaySlot {
        let earliest = now + period / 2;
        let offset = earliest - vsync;
        let refresh_ns = earliest + (period - offset.rem_euclid(period)).rem_euclid(period);
        DisplaySlot {
            refresh_ns,
            period_ns: period,
            timestamp_ns: refresh_ns - period / 2,
        }
    }

    fn taken(&self, slot: DisplaySlot) -> bool {
        self.last.is_some_and(|last| {
            slot.refresh_ns - last.refresh_ns < last.period_ns.min(slot.period_ns) / 2
                || slot.timestamp_ns <= last.timestamp_ns
        })
    }

    /// The next refresh, unless a picture is already released for it.
    #[cfg(test)]
    pub(crate) fn next(&self, now: i64, vsync: i64, period: i64) -> Option<DisplaySlot> {
        let slot = Self::upcoming(now, vsync, period);
        (!self.taken(slot)).then_some(slot)
    }

    /// The first free refresh, and how many refreshes after the next one it is.
    fn free(&self, now: i64, vsync: i64, period: i64) -> (DisplaySlot, i64) {
        let upcoming = Self::upcoming(now, vsync, period);
        match self.last {
            Some(last) if self.taken(upcoming) => {
                let free = DisplaySlot {
                    refresh_ns: last.refresh_ns + period,
                    period_ns: period,
                    timestamp_ns: last.timestamp_ns + period,
                };
                let behind = (free.refresh_ns - upcoming.refresh_ns + period / 2).div_euclid(period);
                (free, behind.max(0))
            }
            _ => (upcoming, 0),
        }
    }

    /// Refreshes after the next one that `limit_ns` of queueing allows.
    fn max_behind(limit_ns: i64, period: i64) -> i64 {
        (limit_ns + period / 4) / period
    }

    /// How many pictures can be queued now. 0: leave output in the codec.
    pub(crate) fn room(&self, now: i64, vsync: i64, period: i64, limit_ns: i64) -> usize {
        let (_, behind) = self.free(now, vsync, period);
        (Self::max_behind(limit_ns, period) - behind + 1).max(0) as usize
    }

    /// Plans `ready` pictures and returns where the first kept one goes;
    /// each later one takes the refresh after it.
    pub(crate) fn plan(
        &mut self,
        now: i64,
        vsync: i64,
        period: i64,
        ready: usize,
        limit_ns: i64,
    ) -> (Batch, DisplaySlot) {
        let (first, behind) = self.free(now, vsync, period);
        let room = (Self::max_behind(limit_ns, period) - behind + 1).max(0) as usize;
        let mut keep = ready.min(room);
        let mut catch_up = false;
        if behind >= CATCH_UP_BEHIND {
            let since = *self.behind_since.get_or_insert(now);
            if now - since >= CATCH_UP_AFTER_NS && keep > 0 {
                keep -= 1;
                catch_up = true;
                self.behind_since = None;
            }
        } else {
            self.behind_since = None;
        }
        let later = if behind > 0 { keep } else { keep.saturating_sub(1) };
        let batch = Batch {
            discard: ready - keep,
            keep,
            later,
            catch_up,
        };
        (batch, first)
    }

    pub(crate) fn released(&mut self, slot: DisplaySlot) {
        self.last = Some(slot);
    }
}

impl DisplaySlot {
    /// The refresh after this one.
    pub(crate) fn following(self) -> Self {
        Self {
            refresh_ns: self.refresh_ns + self.period_ns,
            period_ns: self.period_ns,
            timestamp_ns: self.timestamp_ns + self.period_ns,
        }
    }
}

#[cfg(target_os = "android")]
pub(crate) use clock::VsyncClock;

#[cfg(target_os = "android")]
mod clock {
    use std::collections::VecDeque;
    use std::ffi::{c_long, c_void};
    use std::sync::{Condvar, Mutex, OnceLock};
    use std::time::Duration;

    use ndk::looper::ThreadLooper;

    #[repr(C)]
    struct AChoreographer {
        _unused: [u8; 0],
    }

    #[link(name = "android")]
    unsafe extern "C" {
        fn AChoreographer_getInstance() -> *mut AChoreographer;
        fn AChoreographer_postFrameCallback(
            choreographer: *mut AChoreographer,
            callback: unsafe extern "C" fn(c_long, *mut c_void),
            data: *mut c_void,
        );
    }

    struct ClockState {
        users: usize,
        sample: Option<(i64, i64)>,
    }

    static STATE: Mutex<ClockState> = Mutex::new(ClockState { users: 0, sample: None });
    static WAKE: Condvar = Condvar::new();
    static STARTED: OnceLock<bool> = OnceLock::new();

    pub(crate) struct VsyncClock(bool);

    impl VsyncClock {
        pub(crate) fn start() -> Self {
            let started = *STARTED.get_or_init(|| {
                std::thread::Builder::new()
                    .name("video vsync".into())
                    .spawn(run)
                    .map_err(|e| log::warn!("frame pacing: no vsync thread: {e}"))
                    .is_ok()
            });
            if started {
                STATE.lock().unwrap_or_else(|p| p.into_inner()).users += 1;
                WAKE.notify_one();
            }
            Self(started)
        }

        /// CLOCK_MONOTONIC now, the last vsync timestamp and its refresh period.
        /// Wait out warm-up or fall back to immediate releases when vsync stops.
        pub(crate) fn latest(&self) -> Option<(i64, i64, i64)> {
            let (vsync, period) = STATE.lock().unwrap_or_else(|p| p.into_inner()).sample?;
            let now = monotonic_ns();
            (now - vsync <= 3 * period).then_some((now, vsync, period))
        }
    }

    impl Drop for VsyncClock {
        fn drop(&mut self) {
            if self.0 {
                let mut state = STATE.lock().unwrap_or_else(|p| p.into_inner());
                state.users -= 1;
                if state.users == 0 {
                    state.sample = None;
                }
            }
        }
    }

    #[allow(clippy::unnecessary_cast)] // timespec fields vary by Android ABI.
    fn monotonic_ns() -> i64 {
        let mut now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: `now` is valid writable memory for a timespec.
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
        now.tv_sec as i64 * 1_000_000_000 + now.tv_nsec as i64
    }

    #[derive(Default)]
    struct Samples {
        pending: bool,
        last: Option<i64>,
        periods: VecDeque<i64>,
    }

    const SAMPLE_COUNT: usize = 12;

    unsafe extern "C" fn on_frame(timestamp: c_long, data: *mut c_void) {
        // SAFETY: `data` points to a Samples on the same running looper thread.
        let samples = unsafe { &mut *data.cast::<Samples>() };
        samples.pending = false;
        #[cfg(target_pointer_width = "32")]
        let timestamp = {
            // The API 26 callback uses a signed C long. Recover its full
            // monotonic timestamp from the closest value to callback time.
            let now = monotonic_ns();
            now - i64::from((now as i32).wrapping_sub(timestamp))
        };
        if let Some(last) = samples.last.replace(timestamp) {
            let delta = timestamp - last;
            if (4_000_000..=50_000_000).contains(&delta) {
                if samples.periods.len() == SAMPLE_COUNT {
                    samples.periods.pop_front();
                }
                samples.periods.push_back(delta);
            } else {
                samples.periods.clear();
            }
        }
        // A missed callback is a multiple of the refresh interval. Use the
        // shortest recent interval and let older modes age out quickly.
        let sample = samples.periods.iter().min().map(|&period| (timestamp, period));
        let mut state = STATE.lock().unwrap_or_else(|p| p.into_inner());
        if state.users > 0 {
            state.sample = sample;
        }
    }

    fn run() {
        let looper = ThreadLooper::prepare();
        // SAFETY: The thread has an Android looper and owns this Choreographer.
        let choreographer = unsafe { AChoreographer_getInstance() };
        if choreographer.is_null() {
            log::warn!("frame pacing: no Choreographer; frames go out unpaced");
            return;
        }
        let mut samples = Samples::default();
        loop {
            let state = STATE.lock().unwrap_or_else(|p| p.into_inner());
            if state.users == 0 {
                samples.last = None;
                samples.periods.clear();
                drop(
                    WAKE.wait_while(state, |s| s.users == 0)
                        .unwrap_or_else(|p| p.into_inner()),
                );
            } else {
                drop(state);
            }
            if !samples.pending {
                samples.pending = true;
                // SAFETY: the callback runs on this looper, and the Samples
                // is alive on this thread for the entire loop.
                unsafe { AChoreographer_postFrameCallback(choreographer, on_frame, (&raw mut samples).cast()) };
            }
            let _ = looper.poll_once_timeout(Duration::from_millis(100));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PERIOD: i64 = 8_333_333;
    const START: i64 = 1_000_000_000;

    #[test]
    fn steady_input_keeps_its_cadence_on_a_120_hz_screen() {
        for spacing in [PERIOD, 2 * PERIOD, 4 * PERIOD] {
            let mut schedule = ReleaseSchedule::default();
            for frame in 0..12 {
                let now = START + frame * spacing + 1_000_000;
                let slot = schedule.next(now, START, PERIOD).unwrap();
                assert_eq!(slot.refresh_ns, START + frame * spacing + PERIOD);
                assert!((now..now + PERIOD).contains(&slot.timestamp_ns));
                schedule.released(slot);
            }
        }
    }

    #[test]
    fn burst_leaves_the_next_slot_free_for_newest_output() {
        let mut schedule = ReleaseSchedule::default();
        let first = schedule.next(START, START, PERIOD).unwrap();
        schedule.released(first);
        for tenth in 1..=4 {
            assert!(schedule.next(START + tenth * PERIOD / 10, START, PERIOD).is_none());
        }
        assert!(schedule.next(START + 10_000, START + 10_000, PERIOD).is_none());
        let next = schedule.next(START + PERIOD, START, PERIOD).unwrap();
        assert_eq!(next.refresh_ns, first.refresh_ns + PERIOD);
    }

    #[test]
    fn a_spare_picture_takes_the_following_refresh() {
        let mut schedule = ReleaseSchedule::default();
        let slot = schedule.next(START, START, PERIOD).unwrap();
        let spare = slot.following();
        assert_eq!(spare.refresh_ns, slot.refresh_ns + PERIOD);
        assert_eq!(spare.timestamp_ns, slot.timestamp_ns + PERIOD);
        schedule.released(spare);
        // The spare's refresh is taken: output waits for the one after it.
        assert!(schedule.next(START + PERIOD, START, PERIOD).is_none());
        let next = schedule.next(START + 2 * PERIOD, START, PERIOD).unwrap();
        assert_eq!(next.refresh_ns, spare.refresh_ns + PERIOD);
    }

    #[test]
    fn slower_refresh_keeps_release_timestamps_in_order() {
        let mut schedule = ReleaseSchedule::default();
        let first = schedule.next(START, START, PERIOD).unwrap();
        schedule.released(first);
        let slow = 4 * PERIOD;
        let next = schedule.next(START + slow, START, slow).unwrap();
        assert!(next.timestamp_ns > first.timestamp_ns);
    }
    const BALANCED: i64 = 17_000_000;
    const SMOOTHEST: i64 = 50_000_000;
    const PERIOD_60: i64 = 16_666_667;

    /// Plans a batch and releases what it keeps, like drain_direct.
    fn take(schedule: &mut ReleaseSchedule, now: i64, period: i64, ready: usize, limit: i64) -> (Batch, Vec<i64>) {
        if schedule.room(now, START, period, limit) == 0 {
            return (
                Batch {
                    discard: 0,
                    keep: 0,
                    later: 0,
                    catch_up: false,
                },
                Vec::new(),
            );
        }
        let (batch, mut slot) = schedule.plan(now, START, period, ready, limit);
        let mut refreshes = Vec::new();
        for index in 0..batch.keep {
            if index > 0 {
                slot = slot.following();
            }
            refreshes.push(slot.refresh_ns);
        }
        if batch.keep > 0 {
            schedule.released(slot);
        }
        (batch, refreshes)
    }

    #[test]
    fn two_pictures_in_one_refresh_both_show_at_60_hz() {
        for limit in [BALANCED, SMOOTHEST] {
            let mut schedule = ReleaseSchedule::default();
            let (batch, shown) = take(&mut schedule, START, PERIOD_60, 2, limit);
            assert_eq!(batch.discard, 0);
            assert_eq!(batch.later, 1);
            assert_eq!(shown, vec![START + PERIOD_60, START + 2 * PERIOD_60]);
        }
    }

    #[test]
    fn a_late_picture_takes_the_refresh_after_the_taken_one() {
        let mut schedule = ReleaseSchedule::default();
        let (_, first) = take(&mut schedule, START, PERIOD_60, 1, BALANCED);
        let (batch, second) = take(&mut schedule, START + 5_000_000, PERIOD_60, 1, BALANCED);
        assert_eq!(batch.discard, 0);
        assert_eq!(second, vec![first[0] + PERIOD_60]);
        // Balanced allows one refresh of queueing at 60 Hz: a third waits.
        assert_eq!(schedule.room(START + 8_000_000, START, PERIOD_60, BALANCED), 0);
    }

    #[test]
    fn a_burst_keeps_only_what_fits_the_limit() {
        let mut schedule = ReleaseSchedule::default();
        let (batch, shown) = take(&mut schedule, START, PERIOD_60, 5, BALANCED);
        assert_eq!((batch.discard, batch.keep), (3, 2));
        assert_eq!(shown.len(), 2);
        let mut schedule = ReleaseSchedule::default();
        let (batch, shown) = take(&mut schedule, START, PERIOD_60, 6, SMOOTHEST);
        assert_eq!((batch.discard, batch.keep), (2, 4));
        assert_eq!(shown.last(), Some(&(START + 4 * PERIOD_60)));
    }

    #[test]
    fn a_120_hz_screen_gives_more_refreshes_to_the_same_limit() {
        let mut schedule = ReleaseSchedule::default();
        let (batch, _) = take(&mut schedule, START, PERIOD, 5, BALANCED);
        assert_eq!((batch.discard, batch.keep), (2, 3));
    }

    #[test]
    fn steady_60_fps_with_jitter_drops_nothing() {
        // Pictures every 16.7 ms on a 60 Hz screen, some 6 ms late, some
        // arriving in pairs.
        let mut schedule = ReleaseSchedule::default();
        let mut shown = Vec::new();
        let mut dropped = 0;
        let mut waiting = 0;
        for frame in 0..600i64 {
            let jitter = match frame % 5 {
                1 => 6_000_000,
                3 => 12_000_000,
                _ => 1_000_000,
            };
            waiting += 1;
            let now = START + frame * PERIOD_60 + jitter;
            let (batch, refreshes) = take(&mut schedule, now, PERIOD_60, waiting, BALANCED);
            if batch.keep > 0 || batch.discard > 0 {
                waiting = 0;
            }
            dropped += batch.discard;
            shown.extend(refreshes);
        }
        assert_eq!(dropped, 0);
        assert!(shown.windows(2).all(|pair| pair[1] > pair[0]));
    }

    #[test]
    fn a_queue_stuck_behind_drops_one_picture_to_catch_up() {
        let mut schedule = ReleaseSchedule::default();
        take(&mut schedule, START, PERIOD_60, 3, SMOOTHEST);
        // One picture per refresh from now on keeps the queue two behind.
        let mut caught_up = None;
        for frame in 1..200i64 {
            let now = START + frame * PERIOD_60;
            let (batch, _) = take(&mut schedule, now, PERIOD_60, 1, SMOOTHEST);
            if batch.catch_up {
                caught_up = Some(now - START);
                break;
            }
        }
        let after = caught_up.expect("the queue catches up");
        assert!((CATCH_UP_AFTER_NS..CATCH_UP_AFTER_NS + 3 * PERIOD_60).contains(&after));
    }
}
