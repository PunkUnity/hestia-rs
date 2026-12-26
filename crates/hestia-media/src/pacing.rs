//! Paced Direct video releases at most one picture per display refresh.
//!
//! Balanced pacing always drains: a picture whose refresh is taken goes to
//! the one after it, and with that one taken too it replaces the last
//! picture. Output is never held back in the codec, the newest picture always
//! goes out, and the delay is bounded to one refresh of waiting. When the
//! stream is faster than the display, none waits.
//!
//! Smoothest pacing keeps the queued design: pictures that are ready
//! together take successive refreshes, oldest first, within a per-mode
//! limit; beyond it the oldest pictures are dropped, and a queue that
//! stays two or more refreshes behind drops one picture to catch up.
//!
//! Which refresh a picture can make is learned from the render callbacks
//! (`pacing/display.rs`).

mod display;

use display::Display;

#[derive(Clone, Copy)]
pub(crate) struct DisplaySlot {
    refresh_ns: i64,
    period_ns: i64,
    pub(crate) timestamp_ns: i64,
}

/// A queue at least this many refreshes behind for this long drops a picture.
const CATCH_UP_BEHIND: i64 = 2;
const CATCH_UP_AFTER_NS: i64 = 1_000_000_000;
/// Balanced: refreshes after the next one that a picture may wait.
const BALANCED_BEHIND: i64 = 1;
/// Balanced: when every picture for this long had to wait for an earlier one,
/// one is dropped.
const BALANCED_CATCH_UP_AFTER_NS: i64 = 2_000_000_000;
/// Balanced: each catch-up that did not last doubles the wait, up to 64 s.
const MAX_DOUBLINGS: u32 = 5;
/// Balanced: a catch-up that held this long was worth it.
const LASTED_NS: i64 = 1_000_000_000;
/// Balanced: how often the picture rate is compared with the refresh rate.
const RATE_WINDOW_NS: i64 = 1_000_000_000;
/// A timeline this many refreshes ahead did not come from queueing.
const OVERRUN_BEHIND: i64 = 5;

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

/// Where a Balanced picture goes.
#[derive(Clone, Copy)]
pub(crate) struct Release {
    pub(crate) slot: DisplaySlot,
    /// It takes a later refresh than the next one a picture can make.
    pub(crate) later: bool,
    /// It takes the last picture's refresh. The display shows only the newer
    /// of the two.
    pub(crate) replaces: bool,
}

#[derive(Default)]
pub(crate) struct ReleaseSchedule {
    last: Option<DisplaySlot>,
    behind_since: Option<i64>,
    /// Balanced: when it last dropped a picture to catch up, and how often in
    /// a row that did not last.
    caught_up_at: Option<i64>,
    catch_ups: u32,
    /// Balanced: a burst filled the queue; its delay is not kept.
    draining: bool,
    /// Balanced: when counting pictures started, and how many there were.
    counting: Option<(i64, i64)>,
    /// Balanced: more pictures come than the display has refreshes.
    surplus: bool,
    /// The timeline is too far ahead, and that was counted.
    overrun: bool,
    restarts: u64,
    display: Display,
}

impl ReleaseSchedule {
    /// The next refresh a picture released now can make.
    fn upcoming(&mut self, now: i64, vsync: i64, period: i64) -> DisplaySlot {
        self.display.set_period(period);
        let (offset, lead) = self.display.timing(period);
        let earliest = now + lead;
        let refresh_ns = earliest + (vsync + offset - earliest).rem_euclid(period);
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

    /// The first free refresh, and how many refreshes after the next one it is.
    fn free(&mut self, now: i64, vsync: i64, period: i64) -> (DisplaySlot, i64) {
        let mut slot = self.upcoming(now, vsync, period);
        let mut behind = 0;
        while self.taken(slot) {
            slot = slot.following();
            behind += 1;
        }
        (slot, behind)
    }

    /// Balanced: where a picture released now goes. Call it only with a
    /// picture in hand. It takes the first free refresh, at most
    /// [`BALANCED_BEHIND`] after the next one. Beyond that it takes the last
    /// picture's refresh: the newest picture always goes out, and neither
    /// the delay nor the codec's backlog can grow. Timestamps only ever
    /// increase. With more pictures than refreshes, none waits: each refresh
    /// gets the newest that makes it.
    pub(crate) fn next(&mut self, now: i64, vsync: i64, period: i64) -> Option<Release> {
        if period <= 0 {
            return None;
        }
        self.note_rate(now, period);
        let (slot, behind) = self.free(now, vsync, period);
        let Some(last) = self.last.filter(|_| behind > 0) else {
            self.behind_since = None;
            self.draining = false;
            self.overrun = false;
            return Some(Release {
                slot,
                later: false,
                replaces: false,
            });
        };
        self.note_overrun(last.timestamp_ns - now, behind);
        self.draining |= behind > BALANCED_BEHIND;
        if self.draining || self.surplus || self.catch_up_due(now) {
            return Some(Release {
                slot: DisplaySlot {
                    timestamp_ns: last.timestamp_ns + 1,
                    ..last
                },
                later: false,
                replaces: true,
            });
        }
        Some(Release {
            slot,
            later: true,
            replaces: false,
        })
    }

    /// Where a picture goes while the vsync clock is silent: out now, but
    /// never timed before the last one.
    pub(crate) fn unpaced(&self, now: i64) -> DisplaySlot {
        DisplaySlot {
            refresh_ns: self.last.map_or(now, |last| last.refresh_ns.max(now)),
            period_ns: 0,
            timestamp_ns: self.last.map_or(now, |last| (last.timestamp_ns + 1).max(now)),
        }
    }

    /// Whether the pictures of the last second were clearly more than the
    /// display can show. Some then have to go, and waiting would only make it
    /// uneven which.
    fn note_rate(&mut self, now: i64, period: i64) {
        let (since, pictures) = self.counting.unwrap_or((now, 0));
        if now - since < RATE_WINDOW_NS {
            self.counting = Some((since, pictures + 1));
            return;
        }
        self.surplus = pictures * period * 8 > (now - since) * 9;
        self.counting = Some((now, 1));
    }

    /// Whether every picture for a while had to wait for an earlier one.
    /// Replacing one brings the delay back down. When that did not last, the
    /// next try waits twice as long.
    fn catch_up_due(&mut self, now: i64) -> bool {
        let since = *self.behind_since.get_or_insert(now);
        let wait = BALANCED_CATCH_UP_AFTER_NS << self.catch_ups.min(MAX_DOUBLINGS);
        if now - since < wait {
            return false;
        }
        let lasted = self.caught_up_at.is_none_or(|at| since - at >= LASTED_NS);
        self.catch_ups = if lasted { 0 } else { self.catch_ups + 1 };
        self.caught_up_at = Some(now);
        self.behind_since = None;
        true
    }

    /// Refreshes after the next one that `limit_ns` of queueing allows.
    fn max_behind(limit_ns: i64, period: i64) -> i64 {
        (limit_ns + period / 4) / period
    }

    /// How many pictures can be queued now. 0: leave output in the codec.
    pub(crate) fn room(&mut self, now: i64, vsync: i64, period: i64, limit_ns: i64) -> usize {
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

    /// Picture `pts` went out at `now` for `slot`: its render time, if one
    /// comes, tells how the display keeps its refreshes.
    pub(crate) fn expect_render(&mut self, pts: i64, now: i64, slot: DisplaySlot) {
        self.display.released(pts, now, slot.timestamp_ns);
    }

    /// The system says picture `pts` was on screen at `render_ns`.
    pub(crate) fn rendered(&mut self, pts: i64, render_ns: i64, vsync: i64, period: i64) {
        if period > 0 {
            self.display.rendered(pts, render_ns, vsync, period);
        }
    }

    /// The render times turned out not to be real: back to the start values.
    pub(crate) fn forget_renders(&mut self) {
        self.display.start_over();
    }

    /// The codec was flushed. Released pictures may still be on their way to
    /// the display, so the timeline goes on.
    pub(crate) fn flushed(&mut self) {
        self.behind_since = None;
        self.counting = None;
        self.display.forget_pending();
    }

    /// Times the timeline was further ahead than any queue explains.
    #[cfg(test)]
    pub(crate) fn restarts(&self) -> u64 {
        self.restarts
    }

    /// Pictures timed much further ahead than the queue allows, as after a
    /// change to a faster refresh rate. They cannot be taken back; the newest
    /// picture replaces the last of them until the display is there.
    fn note_overrun(&mut self, ahead_ns: i64, behind: i64) {
        if behind <= OVERRUN_BEHIND {
            self.overrun = false;
        } else if !self.overrun {
            self.overrun = true;
            self.restarts += 1;
            log::warn!(
                "frame pacing: pictures are timed {:.1} ms ahead, more than the queue allows; restarting from the last one (restart #{})",
                ahead_ns as f64 / 1_000_000.0,
                self.restarts
            );
        }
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

    mod screen;

    const PERIOD: i64 = 8_333_333;
    const START: i64 = 1_000_000_000;

    #[test]
    fn steady_input_keeps_its_cadence_on_a_120_hz_screen() {
        for spacing in [PERIOD, 2 * PERIOD, 4 * PERIOD] {
            let mut schedule = ReleaseSchedule::default();
            for frame in 0..12 {
                let now = START + frame * spacing + 1_000_000;
                let slot = schedule.next(now, START, PERIOD).unwrap().slot;
                assert_eq!(slot.refresh_ns, START + frame * spacing + PERIOD);
                assert!((now..now + PERIOD).contains(&slot.timestamp_ns));
                schedule.released(slot);
            }
        }
    }

    #[test]
    fn a_burst_of_releases_stays_within_two_refreshes_of_now() {
        let mut schedule = ReleaseSchedule::default();
        let first = schedule.next(START, START, PERIOD).unwrap().slot;
        assert!(first.timestamp_ns > START);
        schedule.released(first);
        for tenth in 1..=4 {
            let now = START + tenth * PERIOD / 10;
            let next = schedule.next(now, START, PERIOD).unwrap().slot;
            assert!(next.timestamp_ns > now, "slot in the past");
            assert!(
                next.timestamp_ns - now <= 2 * PERIOD,
                "slot {:#x} ns past now is more than two refreshes ahead",
                next.timestamp_ns - now
            );
            schedule.released(next);
        }
        // Once the burst is over, steady pacing resumes from now.
        let now = START + 10 * PERIOD;
        let next = schedule.next(now, now, PERIOD).unwrap().slot;
        assert_eq!(next.refresh_ns, now + PERIOD);
        assert!((now + PERIOD / 2..now + PERIOD).contains(&next.timestamp_ns));
    }

    #[test]
    fn a_timeline_far_ahead_counts_one_restart_and_stays_in_order() {
        let mut schedule = ReleaseSchedule::default();
        let mut last = DisplaySlot {
            refresh_ns: START + 10 * PERIOD,
            period_ns: PERIOD,
            timestamp_ns: START + 10 * PERIOD - PERIOD / 2,
        };
        schedule.released(last);
        for frame in 0..20 {
            let now = START + frame * PERIOD;
            let next = schedule.next(now, START, PERIOD).unwrap();
            assert!(next.slot.timestamp_ns > last.timestamp_ns, "picture {frame}");
            // Nothing is timed later still.
            assert!(
                next.slot.refresh_ns <= last.refresh_ns.max(now + PERIOD),
                "picture {frame}"
            );
            last = next.slot;
            schedule.released(last);
        }
        assert_eq!(schedule.restarts(), 1);
    }

    #[test]
    fn two_pictures_in_one_refresh_are_no_restart_and_stay_in_order() {
        // Every other picture comes late, so two are released within one
        // refresh again and again.
        let mut schedule = ReleaseSchedule::default();
        let mut last = 0;
        for frame in 0..600 {
            let late = if frame % 2 == 0 { 0 } else { 12_000_000 };
            let now = START + frame * PERIOD_60 + late;
            for wait in [0, 200_000, 400_000] {
                let next = schedule.next(now + wait, START, PERIOD_60).unwrap().slot;
                assert!(next.timestamp_ns > last, "picture {frame}");
                last = next.timestamp_ns;
                schedule.released(next);
            }
        }
        assert_eq!(schedule.restarts(), 0);
    }

    #[test]
    fn a_silent_vsync_clock_keeps_release_timestamps_in_order() {
        let mut schedule = ReleaseSchedule::default();
        assert_eq!(schedule.unpaced(START).timestamp_ns, START);
        let mut last = 0;
        for early in [0, 1_000_000, 2_000_000, 3_000_000] {
            let now = START + early;
            let slot = if early == 2_000_000 {
                schedule.unpaced(now)
            } else {
                schedule.next(now, START, PERIOD_60).unwrap().slot
            };
            assert!(slot.timestamp_ns > last);
            last = slot.timestamp_ns;
            schedule.released(slot);
        }
    }

    #[test]
    fn a_flush_and_a_faster_display_keep_release_timestamps_in_order() {
        let mut schedule = ReleaseSchedule::default();
        let mut last = 0;
        for quarter in 0..200 {
            let now = START + quarter * PERIOD / 4;
            let period = if quarter < 100 { PERIOD_60 } else { PERIOD };
            if quarter % 30 == 0 {
                schedule.flushed();
            }
            let slot = schedule.next(now, START, period).unwrap().slot;
            assert!(slot.timestamp_ns > last, "release {quarter}");
            assert!(slot.refresh_ns - now <= 5 * period / 2 + PERIOD_60, "release {quarter}");
            last = slot.timestamp_ns;
            schedule.released(slot);
        }
        assert_eq!(schedule.restarts(), 0);
    }

    #[test]
    fn a_burst_takes_two_refreshes_and_its_delay_does_not_stay() {
        let mut schedule = ReleaseSchedule::default();
        let mut place = |now| {
            let next = schedule.next(now, START, PERIOD_60).unwrap();
            schedule.released(next.slot);
            (next.slot.refresh_ns - START) / PERIOD_60
        };
        let burst: Vec<_> = (0..6).map(|n| place(START + n * 500_000)).collect();
        assert_eq!(burst, [1, 2, 2, 2, 2, 2]);
        // The next one replaces the last of the burst, and the rest are on time.
        let after: Vec<_> = (1..5).map(|n| place(START + n * PERIOD_60 + 500_000)).collect();
        assert_eq!(after, [2, 3, 4, 5]);
    }

    #[test]
    fn a_stream_faster_than_the_display_shows_the_newest_picture_of_each_refresh() {
        // 120 fps at 60 Hz, a little early or late.
        let mut schedule = ReleaseSchedule::default();
        let mut shown = std::collections::BTreeMap::new();
        for picture in 0..600 {
            let jitter = (picture * 7 % 5) * 400_000;
            let now = START + picture * PERIOD + 2_000_000 + jitter;
            let next = schedule.next(now, START, PERIOD_60).unwrap().slot;
            schedule.released(next);
            shown.insert((next.refresh_ns - START + PERIOD_60 / 2) / PERIOD_60, picture);
        }
        // Every refresh of the time after the first second has a new picture,
        // always two after the last.
        let after: Vec<_> = shown.into_iter().filter(|(_, picture)| *picture > 130).collect();
        assert!(after.len() > 200);
        for pair in after[..after.len() - 1].windows(2) {
            assert_eq!((pair[1].0 - pair[0].0, pair[1].1 - pair[0].1), (1, 2), "{pair:?}");
        }
    }

    #[test]
    fn a_lasting_wait_is_dropped_once() {
        let mut schedule = ReleaseSchedule::default();
        for early in [0, 1_000_000] {
            let next = schedule.next(START + early, START, PERIOD_60).unwrap();
            schedule.released(next.slot);
        }
        let mut replaced = Vec::new();
        for frame in 1..1_000 {
            let next = schedule.next(START + frame * PERIOD_60, START, PERIOD_60).unwrap();
            assert_eq!(next.later, replaced.is_empty() && !next.replaces, "picture {frame}");
            if next.replaces {
                replaced.push(frame);
            }
            schedule.released(next.slot);
        }
        assert_eq!(replaced.len(), 1);
        assert!((120..=123).contains(&replaced[0]), "{replaced:?}");
    }

    #[test]
    fn non_positive_period_is_refused() {
        let mut schedule = ReleaseSchedule::default();
        assert!(schedule.next(START, START, 0).is_none());
        assert!(schedule.next(START, START, -PERIOD).is_none());
    }

    #[test]
    fn slower_refresh_keeps_release_timestamps_in_order() {
        let mut schedule = ReleaseSchedule::default();
        let first = schedule.next(START, START, PERIOD).unwrap().slot;
        schedule.released(first);
        let slow = 4 * PERIOD;
        let next = schedule.next(START + slow, START, slow).unwrap().slot;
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
