//! Hands the latest decoded picture to a display without depending on its UI.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::DecodedFrame;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PictureKind {
    Cpu,
    Native,
}

pub struct PictureUpdate {
    /// A display callback must be requested when there is none pending.
    pub schedule: bool,
    pub superseded: Option<PictureKind>,
}

pub enum DisplayUpdate {
    Cpu(DecodedFrame),
    /// Request a redraw. The native renderer takes the picture during rendering.
    RedrawNative,
}

#[derive(Default)]
struct Pending {
    latest: Option<DecodedFrame>,
    /// Smoothest pacing: the native picture before `latest`, still to be
    /// drawn. The renderer takes it first.
    earlier: Option<DecodedFrame>,
    spare: Option<DecodedFrame>,
    scheduled: bool,
}

/// One stream's single pending picture, shared by the decoder and display.
/// Keeps one spare CPU buffer for reuse and releases superseded native images.
/// With [`Self::keep_earlier`], a native picture replaced before it was drawn
/// is kept for the next redraw instead (one picture at most).
#[derive(Default)]
pub struct PictureMailbox {
    pending: Mutex<Pending>,
    closed: AtomicBool,
    keep_earlier: bool,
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
        if self.is_closed() || (frame.rgba().is_none() && !native_available()) {
            return None;
        }
        let (reusable, superseded, release) = match pending.latest.take() {
            Some(older) if older.rgba().is_some() => (older, Some(PictureKind::Cpu), None),
            // Keep the undrawn picture for the next redraw; the one kept
            // before it, if still undrawn, is the one superseded.
            Some(older) if self.keep_earlier && frame.rgba().is_none() => {
                let dropped = pending.earlier.replace(older);
                let superseded = dropped.is_some().then_some(PictureKind::Native);
                (pending.spare.take().unwrap_or_default(), superseded, dropped)
            }
            Some(older) => match pending.spare.take() {
                Some(spare) => (spare, Some(PictureKind::Native), Some(older)),
                None => (older, Some(PictureKind::Native), None),
            },
            None => (pending.spare.take().unwrap_or_default(), None, None),
        };
        pending.latest = Some(std::mem::replace(frame, reusable));
        let schedule = !std::mem::replace(&mut pending.scheduled, true);
        drop(pending);
        frame.discard_native();
        drop(release);
        Some(PictureUpdate { schedule, superseded })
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

    /// Takes a native frame at draw time, leaving any CPU frame queued. A
    /// kept earlier picture comes first.
    pub fn take_native(&self) -> Option<DecodedFrame> {
        let mut pending = self.lock();
        if self.is_closed() {
            return None;
        }
        if let Some(earlier) = pending.earlier.take() {
            return Some(earlier);
        }
        if pending.latest.as_ref()?.rgba().is_some() {
            return None;
        }
        pending.latest.take()
    }

    /// Whether a native picture is still waiting to be drawn (after
    /// [`Self::take_native`] took a kept earlier one): the renderer should
    /// draw again at the next refresh.
    pub fn native_waiting(&self) -> bool {
        let pending = self.lock();
        !self.is_closed() && pending.latest.as_ref().is_some_and(|latest| latest.rgba().is_none())
    }

    /// Drops pending native frames when the renderer becomes unavailable.
    pub fn discard_native(&self) {
        while self.take_native().is_some() {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

        assert!(mailbox.take_native().is_none());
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
        assert_eq!(mailbox.take_native().unwrap().frame_number, 2);
        assert!(!mailbox.native_waiting());
        assert!(mailbox.take_native().is_none());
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
        assert_eq!(mailbox.take_native().unwrap().frame_number, 1);
        assert!(mailbox.native_waiting(), "the newer picture needs the next redraw");
        assert_eq!(mailbox.take_native().unwrap().frame_number, 2);
        assert!(!mailbox.native_waiting());

        // Three before a redraw: the oldest goes, the other two are drawn in order.
        mailbox.push(&mut native_frame(3), || true);
        mailbox.push(&mut native_frame(4), || true);
        let update = mailbox.push(&mut native_frame(5), || true).unwrap();
        assert_eq!(update.superseded, Some(PictureKind::Native));
        assert_eq!(mailbox.take_native().unwrap().frame_number, 4);
        assert_eq!(mailbox.take_native().unwrap().frame_number, 5);

        mailbox.push(&mut native_frame(6), || true);
        mailbox.push(&mut native_frame(7), || true);
        mailbox.discard_native();
        assert!(mailbox.take_native().is_none());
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
}
