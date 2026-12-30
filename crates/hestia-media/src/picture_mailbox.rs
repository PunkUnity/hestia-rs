//! Hands the latest decoded picture to a display without depending on its UI.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::DecodedFrame;

/// Balanced pacing: when every picture drawn for this long had waited for the
/// display, the queue is not needed and one picture is dropped. Shorter drops
/// more where late pictures are frequent; longer mostly adds delay (see the
/// simulation in the tests).
const CATCH_UP_AFTER: Duration = Duration::from_secs(2);
/// A picture drawn this long after it was decoded waited for an earlier one to
/// leave the screen. Less is the time the window takes to start a draw.
const WAITED: Duration = Duration::from_millis(4);
/// Dropping a picture helped when this many in a row were then drawn without
/// a wait. The first one always is, even if it misses the same refresh.
const CAUGHT_UP_DRAWS: u8 = 60;
/// Each drop that did not help doubles [`CATCH_UP_AFTER`], up to 64 s: the
/// window is slow, or the pictures arrive just too late for a refresh.
const MAX_DOUBLINGS: u32 = 5;
/// Longer than a refresh: a picture decoded this long after the last draw has
/// no queue in front of it, and one held to catch up is drawn after this long.
pub const HOLD_AT_MOST: Duration = Duration::from_millis(40);
/// Less than what makes motion uneven.
const ALMOST_DUE: Duration = Duration::from_micros(300);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PictureKind {
    Cpu,
    Native,
}

pub struct PictureUpdate {
    /// A display callback must be requested when there is none pending.
    pub schedule: bool,
    /// No callback is requested, because the next picture should replace this
    /// one. If it is still waiting after [`HOLD_AT_MOST`], request a redraw.
    pub held: bool,
    pub superseded: Option<PictureKind>,
    /// The superseded picture was dropped to return to the lowest delay.
    pub caught_up: bool,
    /// The picture is not to be shown before this. Request a redraw then.
    pub later: Option<Instant>,
}

pub enum DisplayUpdate {
    Cpu(DecodedFrame),
    /// Request a redraw. The native renderer takes the picture during rendering.
    RedrawNative,
}

#[derive(Default)]
struct Pending {
    latest: Option<DecodedFrame>,
    /// Balanced and Smoothest pacing: the native picture before `latest`,
    /// still to be drawn. The renderer takes it first.
    earlier: Option<DecodedFrame>,
    /// Since when every drawn picture had waited (see [`WAITED`]).
    behind_since: Option<Instant>,
    /// The next native picture may replace the undrawn one.
    catch_up: bool,
    /// Pictures dropped to catch up since that last helped.
    catch_ups: u32,
    /// Pictures drawn in a row without a wait.
    quick_draws: u8,
    last_drawn: Option<Instant>,
    /// Due pictures passed over for a newer due one, not yet reported.
    skipped: u64,
    spare: Option<DecodedFrame>,
    scheduled: bool,
}

impl Pending {
    /// The stream paused before this picture (see [`HOLD_AT_MOST`]).
    fn idle_before(&self, frame: &DecodedFrame) -> bool {
        self.last_drawn
            .is_some_and(|drawn| frame.decoded_at.saturating_duration_since(drawn) >= HOLD_AT_MOST)
    }

    fn native_due(&self, now: Instant) -> bool {
        self.latest
            .as_ref()
            .is_some_and(|latest| latest.rgba().is_none() && is_due(latest, now))
    }
}

/// See [`DecodedFrame::show_at`]. A redraw that comes for something else just
/// before that may take the picture along.
fn is_due(frame: &DecodedFrame, now: Instant) -> bool {
    frame
        .show_at
        .is_none_or(|at| at.saturating_duration_since(now) < ALMOST_DUE)
}

/// One stream's single pending picture, shared by the decoder and display.
/// Keeps one spare CPU buffer for reuse and releases superseded native images.
/// With [`Self::keeping_earlier`], a native picture replaced before it was drawn
/// is kept for the next redraw instead (one picture at most).
/// At a stream rate that matches the display, nothing drains that queue
/// except a late picture: each picture arrives while the one before it still
/// has the refresh, and stays one behind. [`Self::catching_up`] drops one
/// picture then.
/// A picture with a [`DecodedFrame::show_at`] waits here until then, whatever
/// the pacing, and so does the one before it.
#[derive(Default)]
pub struct PictureMailbox {
    pending: Mutex<Pending>,
    closed: AtomicBool,
    keep_earlier: bool,
    catch_up_after: Option<Duration>,
}

impl PictureMailbox {
    fn lock(&self) -> std::sync::MutexGuard<'_, Pending> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Smoothest pacing: draw a native picture that a newer one arrived
    /// behind at the next redraw, instead of dropping it.
    pub fn keeping_earlier() -> Self {
        Self {
            keep_earlier: true,
            ..Self::default()
        }
    }

    /// Balanced pacing: like [`Self::keeping_earlier`], but a queue that
    /// stayed behind without being needed drops one picture.
    pub fn catching_up() -> Self {
        Self {
            catch_up_after: Some(CATCH_UP_AFTER),
            ..Self::keeping_earlier()
        }
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Drops queued pictures and prevents new ones from entering this mailbox.
    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
        let (latest, earlier, spare) = {
            let mut pending = self.lock();
            (pending.latest.take(), pending.earlier.take(), pending.spare.take())
        };
        drop((latest, earlier, spare));
    }

    /// Takes the picture and returns a reusable frame to the decoder. The
    /// availability check runs under the lock, and must be fast and nonblocking.
    pub fn push(&self, frame: &mut DecodedFrame, native_available: impl FnOnce() -> bool) -> Option<PictureUpdate> {
        let mut pending = self.lock();
        let native = frame.rgba().is_none();
        if self.is_closed() || (native && !native_available()) {
            return None;
        }
        if native && pending.catch_up && pending.idle_before(frame) {
            // The stream paused, which emptied the queue.
            pending.behind_since = None;
            pending.catch_up = false;
        }
        let later = frame.show_at.filter(|at| native && *at > Instant::now());
        let catch_up = native && pending.catch_up && later.is_none();
        // To catch up, a picture that would wait for the next refresh anyway
        // asks for no redraw yet, so that the window is free to draw the one
        // that replaces it at once.
        let held = catch_up && pending.latest.is_none() && !pending.scheduled;
        if held {
            // If it is drawn after all, the wait starts over.
            pending.behind_since = None;
        }
        let (reusable, superseded, release) = match pending.latest.take() {
            Some(older) if older.rgba().is_some() => (older, Some(PictureKind::Cpu), None),
            // Keep the undrawn picture for the next redraw; the one kept
            // before it, if still undrawn, is the one superseded.
            Some(older) if (self.keep_earlier || older.show_at.is_some()) && native && !catch_up => {
                let dropped = pending.earlier.replace(older);
                let superseded = dropped.is_some().then_some(PictureKind::Native);
                if dropped.is_some() {
                    // The stream outruns the display, or a burst arrived: the
                    // queue just dropped one, so one more gains nothing.
                    pending.behind_since = None;
                    pending.catch_up = false;
                }
                (pending.spare.take().unwrap_or_default(), superseded, dropped)
            }
            Some(older) => match pending.spare.take() {
                Some(spare) => (spare, Some(PictureKind::Native), Some(older)),
                None => (older, Some(PictureKind::Native), None),
            },
            None => (pending.spare.take().unwrap_or_default(), None, None),
        };
        pending.latest = Some(std::mem::replace(frame, reusable));
        let caught_up = catch_up && superseded == Some(PictureKind::Native);
        if caught_up {
            pending.catch_up = false;
            pending.behind_since = None;
            pending.catch_ups = pending.catch_ups.saturating_add(1);
            pending.quick_draws = 0;
        }
        let schedule = !held && later.is_none() && !std::mem::replace(&mut pending.scheduled, true);
        drop(pending);
        frame.discard_native();
        drop(release);
        Some(PictureUpdate {
            schedule,
            held,
            superseded,
            caught_up,
            later,
        })
    }

    /// Runs when the display callback fires. A CPU frame is ready for upload.
    /// A native frame stays queued until the renderer draws it.
    pub fn next_for_display(&self, native_available: impl FnOnce() -> bool) -> Option<DisplayUpdate> {
        let mut pending = self.lock();
        pending.scheduled = false;
        if self.is_closed() {
            return None;
        }
        if pending.earlier.is_none() && pending.latest.as_ref()?.rgba().is_some() {
            return pending.latest.take().map(DisplayUpdate::Cpu);
        }
        if native_available() {
            return Some(DisplayUpdate::RedrawNative);
        }
        let discarded = (pending.latest.take(), pending.earlier.take());
        drop(pending);
        drop(discarded);
        None
    }

    /// Returns a CPU buffer after upload so the decoder can reuse it.
    pub fn recycle_cpu(&self, frame: DecodedFrame) {
        let mut pending = self.lock();
        if !self.is_closed() && frame.rgba().is_some() {
            pending.spare = Some(frame);
        }
    }

    /// Takes a native frame at draw time (`now`), leaving any CPU frame
    /// queued. A kept earlier picture comes first.
    pub fn take_native(&self, now: Instant) -> Option<DecodedFrame> {
        let mut pending = self.lock();
        if self.is_closed() {
            return None;
        }
        let mut passed_over = None;
        let frame = match pending.earlier.take() {
            // It waited for its time, but the next one's has come as well:
            // only a pacing that shows every picture still wants it.
            Some(earlier) if !self.keep_earlier && pending.native_due(now) => {
                pending.skipped += 1;
                passed_over = Some(earlier);
                pending.latest.take()?
            }
            Some(earlier) if is_due(&earlier, now) => earlier,
            Some(earlier) => {
                pending.earlier = Some(earlier);
                return None;
            }
            None => pending
                .latest
                .take_if(|latest| latest.rgba().is_none() && is_due(latest, now))?,
        };
        if let Some(after) = self.catch_up_after {
            let ready = frame.show_at.map_or(frame.decoded_at, |at| at.max(frame.decoded_at));
            if now.saturating_duration_since(ready) < WAITED {
                // Drawn almost at once: the queue is empty or was needed.
                pending.behind_since = None;
                pending.catch_up = false;
                pending.quick_draws = pending.quick_draws.saturating_add(1);
                if pending.quick_draws >= CAUGHT_UP_DRAWS {
                    pending.catch_ups = 0;
                }
            } else {
                pending.quick_draws = 0;
                if pending.idle_before(&frame) {
                    // It waited for the window, not for an earlier picture.
                    pending.behind_since = None;
                }
                let since = *pending.behind_since.get_or_insert(now);
                let after = after * (1 << pending.catch_ups.min(MAX_DOUBLINGS));
                pending.catch_up = now.saturating_duration_since(since) >= after;
            }
            pending.last_drawn = Some(now);
        }
        drop(pending);
        drop(passed_over);
        Some(frame)
    }

    /// Whether a native picture is still waiting to be drawn (after
    /// [`Self::take_native`] took a kept earlier one): the renderer should
    /// draw again at the next refresh. One that is not due yet doesn't count.
    pub fn native_waiting(&self) -> bool {
        let pending = self.lock();
        !self.is_closed() && pending.native_due(Instant::now())
    }

    /// Pictures [`Self::take_native`] passed over since the last call.
    pub fn take_skipped(&self) -> u64 {
        std::mem::take(&mut self.lock().skipped)
    }

    /// Drops pending native frames when the renderer becomes unavailable.
    pub fn discard_native(&self) {
        let mut pending = self.lock();
        let latest = pending.latest.take_if(|latest| latest.rgba().is_none());
        let discarded = (latest, pending.earlier.take());
        pending.behind_since = None;
        pending.catch_up = false;
        drop(pending);
        drop(discarded);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn take(mailbox: &PictureMailbox) -> Option<u32> {
        mailbox.take_native(Instant::now()).map(|frame| frame.frame_number)
    }

    #[test]
    fn displays_only_the_newest_picture_and_reuses_cpu_buffers() {
        let mailbox = PictureMailbox::default();
        let mut frame = DecodedFrame::default();
        let pixels = frame.reshape(2, 1).as_ptr();
        frame.frame_number = 1;
        assert!(mailbox.push(&mut frame, || false).unwrap().schedule);
        frame.reshape(2, 1);
        frame.frame_number = 2;
        let update = mailbox.push(&mut frame, || false).unwrap();
        assert!(!update.schedule, "the first callback is still pending");
        assert_eq!(update.superseded, Some(PictureKind::Cpu));
        assert_eq!(frame.rgba().unwrap().as_ptr(), pixels, "reuse the superseded buffer");

        assert!(take(&mailbox).is_none());
        mailbox.discard_native();
        let Some(DisplayUpdate::Cpu(displayed)) = mailbox.next_for_display(|| false) else {
            panic!("missing CPU frame");
        };
        assert_eq!(displayed.frame_number, 2);
        let pixels = displayed.rgba().unwrap().as_ptr();
        mailbox.recycle_cpu(displayed);
        assert!(mailbox.push(&mut frame, || false).unwrap().schedule);
        assert_eq!(frame.rgba().unwrap().as_ptr(), pixels, "reuse the displayed buffer");
    }

    fn native_frame(number: u32) -> DecodedFrame {
        let pool = std::sync::Arc::new(crate::native_picture::PlanePool::default());
        let picture = crate::native_picture::PlanarPicture::copy_from(
            &pool,
            (&[0u8; 4], &[0u8; 1], &[0u8; 1]),
            (2, 1, 1),
            2,
            2,
            crate::Colorimetry::default(),
        )
        .unwrap();
        let mut frame = DecodedFrame::default();
        frame.buffer = crate::FrameBuffer::Native(crate::native_picture::NativePicture::Planar(picture));
        frame.frame_number = number;
        frame
    }

    #[test]
    fn newest_native_picture_wins_by_default() {
        let mailbox = PictureMailbox::default();
        assert!(mailbox.push(&mut native_frame(1), || true).unwrap().schedule);
        let update = mailbox.push(&mut native_frame(2), || true).unwrap();
        assert_eq!(update.superseded, Some(PictureKind::Native));
        assert_eq!(take(&mailbox).unwrap(), 2);
        assert!(!mailbox.native_waiting());
        assert!(take(&mailbox).is_none());
    }

    #[test]
    fn keeping_earlier_draws_a_pair_in_order_and_drops_a_third() {
        let mailbox = PictureMailbox::keeping_earlier();
        assert!(mailbox.push(&mut native_frame(1), || true).unwrap().schedule);
        let update = mailbox.push(&mut native_frame(2), || true).unwrap();
        assert_eq!(update.superseded, None, "the earlier picture is kept");
        assert!(matches!(
            mailbox.next_for_display(|| true),
            Some(DisplayUpdate::RedrawNative)
        ));
        assert_eq!(take(&mailbox).unwrap(), 1);
        assert!(mailbox.native_waiting(), "the newer picture needs the next redraw");
        assert_eq!(take(&mailbox).unwrap(), 2);
        assert!(!mailbox.native_waiting());

        // Three before a redraw: the oldest goes, the other two are drawn in order.
        mailbox.push(&mut native_frame(3), || true);
        mailbox.push(&mut native_frame(4), || true);
        let update = mailbox.push(&mut native_frame(5), || true).unwrap();
        assert_eq!(update.superseded, Some(PictureKind::Native));
        assert_eq!(take(&mailbox).unwrap(), 4);
        assert_eq!(take(&mailbox).unwrap(), 5);

        mailbox.push(&mut native_frame(6), || true);
        mailbox.push(&mut native_frame(7), || true);
        mailbox.discard_native();
        assert!(take(&mailbox).is_none());
    }

    #[test]
    fn a_picture_waits_for_its_time() {
        let start = Instant::now() + Duration::from_secs(60);
        let at = |ms: u64| start + Duration::from_millis(ms);
        let push = |mailbox: &PictureMailbox, number: u32, show_at: Option<Instant>| {
            let mut frame = native_frame(number);
            frame.show_at = show_at;
            let update = mailbox.push(&mut frame, || true).unwrap();
            assert_eq!(update.later, show_at, "asks for a redraw then, and not before");
            assert_eq!(update.schedule, show_at.is_none());
            assert!(!update.held);
            update.superseded
        };
        let draw = |mailbox: &PictureMailbox, ms: u64| mailbox.take_native(at(ms)).map(|frame| frame.frame_number);

        for mailbox in [
            PictureMailbox::default(),
            PictureMailbox::catching_up(),
            PictureMailbox::keeping_earlier(),
        ] {
            push(&mailbox, 1, Some(at(4)));
            assert!(!mailbox.native_waiting(), "another redraw would only spin");
            assert_eq!(draw(&mailbox, 3), None);
            // The next one comes before the first was shown.
            assert_eq!(push(&mailbox, 2, Some(at(12))), None);
            assert_eq!(draw(&mailbox, 3), None);
            assert_eq!(draw(&mailbox, 4), Some(1));
            assert_eq!(draw(&mailbox, 11), None);
            assert_eq!(draw(&mailbox, 12), Some(2));
            assert_eq!((draw(&mailbox, 20), mailbox.take_skipped()), (None, 0));
        }

        // The window was busy until both were due.
        let newest = PictureMailbox::default();
        push(&newest, 1, Some(at(4)));
        push(&newest, 2, Some(at(12)));
        assert_eq!(draw(&newest, 13), Some(2));
        assert_eq!((draw(&newest, 13), newest.take_skipped()), (None, 1));
        let every = PictureMailbox::keeping_earlier();
        push(&every, 1, Some(at(4)));
        push(&every, 2, Some(at(12)));
        assert_eq!((draw(&every, 13), draw(&every, 13)), (Some(1), Some(2)));
        assert_eq!(every.take_skipped(), 0);
    }

    #[test]
    fn a_closed_mailbox_rejects_frames_and_ignores_an_already_scheduled_callback() {
        let previous = PictureMailbox::default();
        let next = PictureMailbox::default();
        let mut frame = DecodedFrame::default();
        frame.reshape(2, 1);
        assert!(previous.push(&mut frame, || false).unwrap().schedule);
        previous.close();
        assert!(previous.next_for_display(|| false).is_none());
        frame.frame_number = 3;
        assert!(previous.push(&mut frame, || false).is_none());
        assert!(next.push(&mut frame, || false).unwrap().schedule);
        let Some(DisplayUpdate::Cpu(displayed)) = next.next_for_display(|| false) else {
            panic!("missing CPU frame");
        };
        assert_eq!(displayed.frame_number, 3);
    }

    #[test]
    fn catching_up_drops_one_picture_after_a_quiet_time_behind() {
        let refresh = CATCH_UP_AFTER / 100;
        let start = Instant::now();
        let mailbox = PictureMailbox::catching_up();
        // Picture `number` is decoded right after refresh `number`.
        let push = |number: u32| {
            let mut frame = native_frame(number);
            frame.decoded_at = start + refresh * number;
            let update = mailbox.push(&mut frame, || true).unwrap();
            if update.schedule {
                assert!(mailbox.next_for_display(|| true).is_some());
            }
            assert_eq!(update.held, !update.schedule);
            (update.schedule, update.superseded.is_some(), update.caught_up)
        };
        let draw = |tick: u32| mailbox.take_native(start + refresh * tick).unwrap().frame_number;
        for number in 0..60 {
            assert_eq!(push(number), (true, false, false));
            assert_eq!(draw(number + 1), number, "one refresh behind");
        }
        // A late picture is drawn at once, so the wait starts over.
        push(60);
        assert_eq!(draw(60), 60);
        for number in 61..162 {
            assert_eq!(push(number), (true, false, false));
            assert_eq!(draw(number + 1), number);
        }
        assert_eq!(push(162), (false, false, false), "held without a redraw");
        assert_eq!(push(163), (true, true, true), "162 is dropped");
        assert_eq!(draw(163), 163, "back at the lowest delay");
        assert!(!mailbox.native_waiting());
    }

    /// Decodes a picture `at` ms after `start`; true if it was held.
    fn push_at(mailbox: &PictureMailbox, start: Instant, at: u64) -> bool {
        let mut frame = native_frame(at as u32);
        frame.decoded_at = start + Duration::from_millis(at);
        let update = mailbox.push(&mut frame, || true).unwrap();
        if update.schedule {
            assert!(mailbox.next_for_display(|| true).is_some());
        }
        assert_ne!(update.schedule, update.held);
        update.held
    }

    #[test]
    fn a_pause_ends_catching_up() {
        let start = Instant::now();
        let behind = || {
            let mailbox = PictureMailbox::catching_up();
            for at in (0..=2_000).step_by(20) {
                assert!(!push_at(&mailbox, start, at));
                mailbox.take_native(start + Duration::from_millis(at + 15)).unwrap();
            }
            mailbox
        };
        // The stream pauses right before the picture that would be held.
        assert!(!push_at(&behind(), start, 5_000), "drawn at once");

        // It pauses on that picture: drawn later, and the next ones at once.
        let mailbox = behind();
        assert!(push_at(&mailbox, start, 2_020));
        assert!(mailbox.native_waiting());
        let late = start + Duration::from_millis(2_020) + HOLD_AT_MOST;
        assert_eq!(mailbox.take_native(late).unwrap().frame_number, 2_020);
        assert!(!push_at(&mailbox, start, 2_080));

        // Pictures far apart never wait for each other, however slow the draw.
        let mailbox = PictureMailbox::catching_up();
        for at in (0..60_000).step_by(91) {
            assert!(!push_at(&mailbox, start, at));
            mailbox.take_native(start + Duration::from_millis(at + 6)).unwrap();
        }
    }

    /// What a pacing policy did to a stream in [`simulate`].
    #[derive(Debug, Default, Clone, Copy)]
    struct Outcome {
        /// Pictures never drawn, catching up included.
        drops: u64,
        caught_up: u64,
        /// Refreshes that showed a picture for longer than its turn.
        repeats: u64,
        /// Mean time from ready to on screen.
        wait_ms: f64,
    }

    /// How long a window's steps take, in µs. The default takes no time.
    #[derive(Debug, Default, Clone, Copy)]
    struct Window {
        /// From the redraw request, or the frame callback, to the draw.
        start: u64,
        /// From there to the commit.
        render: u64,
        /// How long before a refresh the compositor needs the commit.
        deadline: u64,
        /// The frame callback comes at that deadline, not at the refresh.
        early_callback: bool,
    }

    /// About a laptop's: its reports gave 3.25 ms from ready to drawn.
    const TYPICAL: Window = Window {
        start: 1_500,
        render: 3_000,
        deadline: 0,
        early_callback: true,
    };

    /// Draws pictures that get ready at `arrivals` (in µs) on a display with
    /// this refresh rate, as the window does: at once, or when the compositor
    /// is done with the previous draw (its frame callback).
    /// `turn`: refreshes each picture should stay.
    fn simulate(mailbox: &PictureMailbox, arrivals: &[u64], display_hz: f64, turn: u64, window: Window) -> Outcome {
        let start = Instant::now();
        let refresh_us = |tick: u64| (tick as f64 * 1e6 / display_hz) as u64;
        let mut outcome = Outcome::default();
        let (mut next, mut callback) = (0, 0);
        // When a redraw was requested, and when a held picture gets one.
        let (mut redraw, mut held): (Option<u64>, Option<u64>) = (None, None);
        let (mut drawn, mut wait_us) = (0u64, 0);
        // The picture on screen, and the refresh that first showed it.
        let mut last: Option<(u32, u64)> = None;
        loop {
            let draw_at = redraw.map_or(u64::MAX, |asked| asked.max(callback) + window.start);
            let arrival = arrivals.get(next).copied().unwrap_or(u64::MAX);
            if let Some(at) = held
                && at < arrival.min(draw_at)
            {
                held = None;
                if redraw.is_none() && mailbox.native_waiting() {
                    redraw = Some(at);
                }
                continue;
            }
            if arrival == u64::MAX && redraw.is_none() {
                break;
            }
            if arrival <= draw_at {
                let mut frame = native_frame(next as u32);
                frame.decoded_at = start + Duration::from_micros(arrival);
                let update = mailbox.push(&mut frame, || true).unwrap();
                outcome.drops += u64::from(update.superseded.is_some());
                outcome.caught_up += u64::from(update.caught_up);
                if update.held {
                    held = Some(arrival + HOLD_AT_MOST.as_micros() as u64);
                }
                if update.schedule && mailbox.next_for_display(|| true).is_some() {
                    redraw.get_or_insert(arrival);
                }
                next += 1;
                continue;
            }
            let number = mailbox
                .take_native(start + Duration::from_micros(draw_at))
                .unwrap()
                .frame_number;
            redraw = mailbox.native_waiting().then_some(draw_at);
            let ready = draw_at + window.render + window.deadline;
            let mut tick = (ready as f64 * display_hz / 1e6) as u64;
            while refresh_us(tick) <= ready {
                tick += 1;
            }
            callback = refresh_us(tick) - if window.early_callback { window.deadline } else { 0 };
            if let Some((previous, at)) = last.replace((number, tick)) {
                assert!(number > previous, "out of order");
                outcome.repeats += (tick - at).saturating_sub(turn);
            }
            drawn += 1;
            wait_us += refresh_us(tick) - arrivals[number as usize];
        }
        assert_eq!(
            drawn + outcome.drops,
            arrivals.len() as u64,
            "every picture is accounted for"
        );
        outcome.wait_ms = wait_us as f64 / drawn as f64 / 1e3;
        outcome
    }

    /// When a stream's pictures are ready, in µs: evenly spaced, each up to
    /// `jitter_ms` later, and every `late_every_s` one `late_ms` later. A late
    /// picture holds back the ones behind it.
    fn arrivals(seconds: u64, fps: f64, phase_ms: f64, jitter_ms: f64, late: Option<(f64, [f64; 2])>) -> Vec<u64> {
        let mut seed = 1u64;
        let mut random = || {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) as f64 / (1u64 << 31) as f64
        };
        let mut next_late = late.map_or(f64::MAX, |(every, _)| every);
        let mut previous = 0.0f64;
        (0..(seconds as f64 * fps) as u64)
            .map(|picture| {
                let sent = picture as f64 / fps;
                let mut ready = sent * 1e3 + phase_ms + random() * jitter_ms;
                if let Some((every, [least, most])) = late
                    && sent >= next_late
                {
                    // Independent of the one before it, as on a real network.
                    next_late = sent - every * (1.0 - random()).ln();
                    ready += least + random() * (most - least);
                }
                previous = ready.max(previous);
                (previous * 1e3) as u64
            })
            .collect()
    }

    /// Run with `--nocapture` for the table that [`CATCH_UP_AFTER`] comes from.
    #[test]
    fn catching_up_costs_less_delay_than_a_kept_queue_and_no_more_drops_than_the_newest() {
        let late = [20.0, 40.0];
        let scenarios = [
            // name, stream fps, display Hz, refreshes per picture, jitter ms, late pictures
            ("60 fps on 60.0 Hz", 60.0, 60.0, 1, 2.0, None),
            ("60 fps on 60.1 Hz", 60.0, 60.1, 1, 2.0, None),
            ("60 fps on 59.9 Hz", 60.0, 59.9, 1, 2.0, None),
            ("60.1 Hz, 6 ms jitter", 60.0, 60.1, 1, 6.0, None),
            ("60.0 Hz, late every 1 s", 60.0, 60.0, 1, 2.0, Some((1.0, late))),
            ("60.0 Hz, late every 3 s", 60.0, 60.0, 1, 2.0, Some((3.0, late))),
            ("60.0 Hz, late every 10 s", 60.0, 60.0, 1, 2.0, Some((10.0, late))),
            ("60.1 Hz, late every 1 s", 60.0, 60.1, 1, 2.0, Some((1.0, late))),
            ("60.1 Hz, late every 10 s", 60.0, 60.1, 1, 2.0, Some((10.0, late))),
            (
                "60.1 Hz, 60-100 ms bursts",
                60.0,
                60.1,
                1,
                2.0,
                Some((5.0, [60.0, 100.0])),
            ),
            ("30 fps on 60 Hz, late 3 s", 30.0, 60.0, 2, 2.0, Some((3.0, late))),
            ("60 fps on 120 Hz, late 3 s", 60.0, 120.0, 2, 2.0, Some((3.0, late))),
            ("60 fps on 50 Hz", 60.0, 50.0, 1, 2.0, None),
            ("90 fps on 60 Hz", 90.0, 60.0, 1, 2.0, None),
            ("120 fps on 60 Hz", 120.0, 60.0, 1, 2.0, None),
            ("144 fps on 120 Hz", 144.0, 120.0, 1, 2.0, None),
        ];
        println!("drops/repeats/added ms:      newest | catching up | keeping earlier");
        for (name, fps, display_hz, turn, jitter_ms, late) in scenarios {
            let run = |mailbox: fn() -> PictureMailbox| {
                // Where in a refresh the pictures arrive matters: average a few.
                let phases = [1.0, 4.0, 7.0, 10.0, 13.0];
                phases.iter().fold(Outcome::default(), |sum, &phase_ms| {
                    let pictures = arrivals(100, fps, phase_ms, jitter_ms, late);
                    let one = simulate(&mailbox(), &pictures, display_hz, turn, TYPICAL);
                    Outcome {
                        drops: sum.drops + one.drops,
                        caught_up: sum.caught_up + one.caught_up,
                        repeats: sum.repeats + one.repeats,
                        wait_ms: sum.wait_ms + one.wait_ms / phases.len() as f64,
                    }
                })
            };
            let newest = run(PictureMailbox::default);
            let balanced = run(PictureMailbox::catching_up);
            let smoothest = run(PictureMailbox::keeping_earlier);
            print!("{name:26}");
            for policy in [newest, balanced, smoothest] {
                let added = policy.wait_ms - newest.wait_ms;
                print!(" | {:4}/{:4}/{added:+5.1}", policy.drops, policy.repeats);
            }
            println!(" | caught up {}", balanced.caught_up);
            assert!(balanced.drops <= newest.drops + newest.drops / 10, "{name}");
            assert!(balanced.repeats <= newest.repeats + newest.repeats / 10, "{name}");
            assert!(balanced.wait_ms <= smoothest.wait_ms + 0.01, "{name}");
            if name.starts_with("60.0 Hz, late") {
                let often = !name.ends_with("10 s");
                let added = |policy: Outcome| policy.wait_ms - newest.wait_ms;
                if often {
                    assert!(balanced.drops * 2 < newest.drops, "{name}: the queue is needed");
                } else {
                    assert!(balanced.drops * 4 < newest.drops * 3, "{name}: the queue helps");
                    assert!(added(balanced) * 2.0 < added(smoothest), "{name}: but not for long");
                }
            }
            if fps > display_hz + 1.0 {
                assert_eq!(balanced.caught_up, 0, "{name}: catching up gains nothing");
            }
        }
    }

    #[test]
    fn one_late_picture_delays_only_a_kept_queue_for_good() {
        let mut pictures = arrivals(60, 60.0, 5.0, 0.0, None);
        pictures[600] = pictures[601];
        let run = |mailbox: PictureMailbox| simulate(&mailbox, &pictures, 60.0, 1, Window::default());
        let (newest, balanced, smoothest) = (
            run(PictureMailbox::default()),
            run(PictureMailbox::catching_up()),
            run(PictureMailbox::keeping_earlier()),
        );
        assert_eq!((newest.drops, balanced.drops, smoothest.drops), (1, 1, 0));
        // 50 of the 60 seconds one refresh behind, against two of them.
        assert!((smoothest.wait_ms - newest.wait_ms - 16.7 * 50.0 / 60.0).abs() < 0.1);
        assert!((balanced.wait_ms - newest.wait_ms - 16.7 * 2.0 / 60.0).abs() < 0.1);
    }

    /// Where in a refresh a clean stream's pictures arrive, and how long the
    /// window takes, decide whether a draw can make the next refresh. Where it
    /// can't, a drop gains nothing and must not be repeated every two seconds.
    #[test]
    fn a_clean_stream_loses_few_pictures_to_catching_up() {
        let windows = [
            TYPICAL,
            Window {
                start: 1_500,
                render: 2_000,
                deadline: 3_000,
                early_callback: false,
            },
            Window {
                start: 5_000,
                render: 2_000,
                ..Window::default()
            },
        ];
        for hz in [60.0, 120.0] {
            for window in windows {
                let caught_up = (0..12).map(|phase| {
                    let pictures = arrivals(100, hz, f64::from(phase) * 1e3 / hz / 12.0, 0.4, None);
                    simulate(&PictureMailbox::catching_up(), &pictures, hz, 1, window).caught_up
                });
                let worst = caught_up.max().unwrap();
                println!("{hz} Hz, {window:?}: at most {worst} caught up in 100 s");
                // After 2, 4, 8, 16 and 32 s behind.
                assert!(worst <= 5, "{hz} Hz, {window:?}");
            }
        }
    }
}
