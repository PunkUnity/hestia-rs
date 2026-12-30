//! A stream's pictures on their way to the window, without a toolkit.
//!
//! The decoder thread hands each picture to [`UiPresenter`], which keeps the
//! newest one (or two, see [`PictureMailbox`]) in a mailbox and schedules the
//! UI thread through the port: RGBA pictures go to
//! [`View::show_video_frame`]; native pictures (Android hardware buffers,
//! desktop YUV planes) only ask for a redraw, and the
//! window's GPU renderer — part of the shell, since it hooks into the
//! toolkit's rendering — takes the next one with [`Presentation::take_gpu`]
//! while the window renders. [`GpuWindow`] tells that renderer which stream
//! is active.

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Instant;

use hestia_core::FramePacing;
use hestia_media::host_pacing::{HostPacer, Pacing, PacingStats};
use hestia_media::native_picture::{GpuOutput, GpuRendererStatus};
use hestia_media::picture_mailbox::{DisplayUpdate, HOLD_AT_MOST, PictureKind, PictureMailbox, PictureUpdate};
use hestia_media::rhythm::{GapStats, LastPicture};
use hestia_media::{DecodedFrame, FramePresenter, LatencyHistogram, RecoveryLatency};

use crate::platform;
use crate::ui::{UiHandle, View};

/// Pictures drawn by the window's own GPU renderer (Android hardware
/// buffers, desktop YUV planes); the renderer records them.
#[derive(Default)]
pub struct GpuVideoStats {
    pub redraw_requests: AtomicU64,
    pub drawn: AtomicU64,
    /// Pictures never drawn: replaced by a newer one, or dropped to catch up.
    pub superseded: AtomicU64,
    /// Of those, the ones Balanced pacing dropped to catch up.
    pub caught_up: AtomicU64,
    /// What following the host's rhythm did, when the user turned that on.
    pub(crate) host_pacing: PacingStats,
    pub ready_to_draw: LatencyHistogram,
    /// Render-thread time to upload a copied (planar) picture's planes and
    /// submit its conversion: work the window's frame waits for.
    pub planar_upload: LatencyHistogram,
    pub receive_to_draw: LatencyHistogram,
    pub recovery: RecoveryLatency,
    pub loss_to_draw: RecoveryLatency,
    /// How the window showed 10-bit pictures (Linux).
    pub ten_bit: TenBitStats,
    /// When drawn pictures reached the screen, when the window can tell.
    pub glass: GlassStats,
    #[cfg(target_os = "android")]
    pub(crate) pip: PipDraw,
}

/// How a 10-bit picture was shown.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TenBitShown {
    /// Handed to the compositor as HDR.
    Hdr,
    /// HDR video converted to SDR, because the window or the screen is SDR.
    ToneMapped,
    /// The host sent SDR in a 10-bit stream.
    Sdr,
}

impl TenBitShown {
    pub const ALL: [Self; 3] = [Self::Hdr, Self::ToneMapped, Self::Sdr];

    /// `sdr`: the host sent it as SDR. `as_hdr`: it went to an HDR surface.
    pub fn new(sdr: bool, as_hdr: bool) -> Self {
        match (as_hdr, sdr) {
            (true, _) => Self::Hdr,
            (false, true) => Self::Sdr,
            (false, false) => Self::ToneMapped,
        }
    }

    /// For the statistics overlay.
    pub fn label(self) -> &'static str {
        match self {
            Self::Hdr => "HDR",
            Self::ToneMapped => "HDR shown as SDR",
            Self::Sdr => "10-bit SDR",
        }
    }
}

/// Counts of drawn 10-bit pictures by how they were shown, and the latest.
#[derive(Default)]
pub struct TenBitStats {
    counts: [AtomicU64; 3],
    /// Index into [`TenBitShown::ALL`] plus one; 0 before the first picture
    /// and after one converted on the CPU.
    latest: AtomicU8,
}

impl TenBitStats {
    pub fn record(&self, shown: TenBitShown) {
        self.counts[shown as usize].fetch_add(1, Ordering::Relaxed);
        self.latest.store(shown as u8 + 1, Ordering::Relaxed);
    }

    /// The window got a picture converted on the CPU instead.
    pub fn left_gpu(&self) {
        self.latest.store(0, Ordering::Relaxed);
    }

    pub fn latest(&self) -> Option<TenBitShown> {
        let index = usize::from(self.latest.load(Ordering::Relaxed)).checked_sub(1)?;
        TenBitShown::ALL.get(index).copied()
    }

    pub fn count(&self, shown: TenBitShown) -> u64 {
        self.counts[shown as usize].load(Ordering::Relaxed)
    }
}

/// When drawn pictures reached the screen, by the compositor's own clock
/// (Wayland's `wp_presentation`): the part of a picture's way after the draw
/// submission, compositing and the refresh it waits for included, which the
/// draw submission itself can't see. Only frames that carried a new picture
/// are counted.
#[derive(Default)]
pub struct GlassStats {
    pub presented: AtomicU64,
    /// Frames the compositor never showed (a newer one replaced them).
    pub discarded: AtomicU64,
    /// Frames the compositor put on screen without copying them.
    pub zero_copy: AtomicU64,
    /// Frames the compositor showed without waiting for a refresh (tearing).
    pub without_vsync: AtomicU64,
    pub draw_to_glass: LatencyHistogram,
    pub receive_to_glass: LatencyHistogram,
    /// Time between consecutive new pictures reaching the screen.
    pub between_pictures: LatencyHistogram,
    /// The output's refresh interval in nanoseconds, as the compositor last
    /// reported it (0: unknown or variable).
    pub refresh_ns: AtomicU64,
    /// Of the presented frames, those the compositor reported no constant
    /// refresh rate for (`refresh_ns` 0). It says so while variable refresh
    /// is on, whether or not the panel's rate then changed.
    pub variable_refresh: AtomicU64,
    /// The compositor sends a fixed refresh interval even with variable
    /// refresh on (gamescope), so a fixed one says nothing.
    pub always_fixed_refresh: AtomicBool,
    /// How many refreshes passed between consecutive new pictures on the same
    /// output, by the output's refresh counter: one, two, and three or more.
    /// Two or more at a stream rate that matches the display means a refresh
    /// showed the previous picture again.
    pub refreshes_between: [AtomicU64; 3],
    /// The same, estimated from the time between pictures and the reported
    /// refresh interval, for compositors without a refresh counter (KWin).
    pub refreshes_between_estimated: [AtomicU64; 3],
    /// The gaps between new pictures on screen against the host's.
    pub rhythm: GapStats,
    previous: Mutex<PreviousOnScreen>,
}

#[derive(Default)]
struct PreviousOnScreen {
    frame: Option<OnScreen>,
    /// The last one the host didn't only repeat.
    new: LastPicture,
}

/// Identifies the output for comparing consecutive presentation feedback.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PresentationOutput {
    /// The compositor named this output in presentation feedback.
    Reported(u32),
    /// The registry listed exactly one output throughout the feedback.
    SoleOutput(u64),
}

/// What the compositor reported for a frame that reached the screen.
#[derive(Clone, Copy, Debug)]
pub struct OnScreen {
    pub at: Instant,
    /// Shown without the compositor copying it.
    pub zero_copy: bool,
    /// Shown without waiting for a refresh (tearing).
    pub without_vsync: bool,
    /// The output it was shown on, when it can be identified.
    pub output: Option<PresentationOutput>,
    /// The output's refresh counter for that frame. `None` when the
    /// compositor has none: it reports zero or no hardware clock.
    pub sequence: Option<u64>,
    /// The output's refresh interval in nanoseconds; 0 when unknown.
    pub refresh_ns: u32,
}

/// Slot for `refreshes` refreshes between two pictures: 1, 2, 3+.
fn refresh_slot(refreshes: u64) -> usize {
    refreshes.clamp(1, 3) as usize - 1
}

impl GlassStats {
    /// A frame with a new picture reached the screen. `host_time` is the
    /// picture's [`DecodedFrame::host_time`].
    pub fn record_presented(&self, received_at: Instant, drawn_at: Instant, host_time: Option<u32>, screen: OnScreen) {
        let on_glass = screen.at;
        self.presented.fetch_add(1, Ordering::Relaxed);
        self.refresh_ns.store(u64::from(screen.refresh_ns), Ordering::Relaxed);
        if screen.refresh_ns == 0 {
            self.variable_refresh.fetch_add(1, Ordering::Relaxed);
        }
        let previous = {
            let mut previous = self.previous.lock().unwrap_or_else(|p| p.into_inner());
            self.rhythm.record(&mut previous.new, host_time, on_glass);
            previous.frame.replace(screen)
        };
        if let Some(previous) = previous {
            let between = on_glass.saturating_duration_since(previous.at);
            self.between_pictures.record(between);
            // Refreshes are only comparable on the same known output. An
            // output change or an ambiguous assignment starts over.
            let same_output = screen.output.is_some() && screen.output == previous.output;
            if same_output {
                if let (Some(now), Some(then)) = (screen.sequence, previous.sequence) {
                    if now > then {
                        self.refreshes_between[refresh_slot(now - then)].fetch_add(1, Ordering::Relaxed);
                    }
                } else if screen.refresh_ns > 0 && screen.refresh_ns == previous.refresh_ns {
                    // Count it only when the time is close to a whole number
                    // of refreshes, so a variable rate is left out.
                    let refresh = u128::from(screen.refresh_ns);
                    let elapsed = between.as_nanos();
                    let refreshes = (elapsed + refresh / 2) / refresh;
                    if refreshes >= 1 && elapsed.abs_diff(refreshes * refresh) <= refresh / 4 {
                        let refreshes = u64::try_from(refreshes).unwrap_or(u64::MAX);
                        self.refreshes_between_estimated[refresh_slot(refreshes)].fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }
        if screen.zero_copy {
            self.zero_copy.fetch_add(1, Ordering::Relaxed);
        }
        if screen.without_vsync {
            self.without_vsync.fetch_add(1, Ordering::Relaxed);
        }
        self.draw_to_glass.record(on_glass.saturating_duration_since(drawn_at));
        self.receive_to_glass
            .record(on_glass.saturating_duration_since(received_at));
    }

    pub fn record_discarded(&self) {
        self.discarded.fetch_add(1, Ordering::Relaxed);
    }

    /// The latest picture was shown with variable refresh, as far as the
    /// compositor says.
    fn refreshes_variably(&self) -> bool {
        self.presented.load(Ordering::Relaxed) > 0
            && self.refresh_ns.load(Ordering::Relaxed) == 0
            && !self.always_fixed_refresh.load(Ordering::Relaxed)
    }

    /// For the report: whether the compositor reported variable refresh.
    #[cfg(any(not(target_os = "android"), test))]
    pub(crate) fn variable_refresh_text(&self) -> String {
        let presented = self.presented.load(Ordering::Relaxed);
        let refresh_ns = self.refresh_ns.load(Ordering::Relaxed);
        // The window may still be recording a picture while the report is
        // written: never take its 0 for a fixed rate.
        let variable = self
            .variable_refresh
            .load(Ordering::Relaxed)
            .max(u64::from(refresh_ns == 0));
        if presented == 0 {
            "cannot tell (no compositor feedback)".to_owned()
        } else if variable > 0 {
            format!("reported for {variable} of {presented} pictures")
        } else if self.always_fixed_refresh.load(Ordering::Relaxed) {
            "cannot tell (gamescope always reports a fixed refresh)".to_owned()
        } else {
            format!("not reported (fixed {:.1} Hz)", 1e9 / refresh_ns as f64)
        }
    }

    /// For the report: `refreshes_between_estimated`, which leaves out
    /// pictures without a fixed refresh.
    pub(crate) fn estimated_refreshes_text(&self) -> Option<String> {
        let [one, two, more] = self
            .refreshes_between_estimated
            .each_ref()
            .map(|n| n.load(Ordering::Relaxed));
        if one + two + more == 0 {
            return None;
        }
        let presented = self.presented.load(Ordering::Relaxed);
        let variable = self.variable_refresh.load(Ordering::Relaxed);
        Some(if variable > 0 {
            let fixed = presented.saturating_sub(variable);
            format!("{one} / {two} / {more}, only among the {fixed} of {presented} pictures with a fixed refresh")
        } else {
            format!("{one} / {two} / {more}")
        })
    }
}

/// Only the first GPU submission after a PiP transition takes the report lock.
#[cfg(any(target_os = "android", test))]
#[derive(Default)]
pub(crate) struct PipDraw {
    armed: std::sync::atomic::AtomicBool,
    pending: Mutex<Option<PipDrawEvent>>,
}

#[cfg(any(target_os = "android", test))]
struct PipDrawEvent {
    mode: &'static str,
    started: Instant,
    report: Arc<Mutex<hestia_core::report::StreamReport>>,
}

#[cfg(any(target_os = "android", test))]
impl PipDraw {
    pub(crate) fn transition(
        &self,
        mode: &'static str,
        await_draw: bool,
        report: &Arc<Mutex<hestia_core::report::StreamReport>>,
    ) {
        let mut pending = self.pending.lock().unwrap_or_else(|p| p.into_inner());
        let started = Instant::now();
        report
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .event(format!("Android PiP {mode}"));
        *pending = await_draw.then(|| PipDrawEvent {
            mode,
            started,
            report: report.clone(),
        });
        self.armed.store(await_draw, Ordering::Release);
    }

    fn draw(&self, now: Instant) {
        if !self.armed.load(Ordering::Acquire) {
            return;
        }
        let mut pending = self.pending.lock().unwrap_or_else(|p| p.into_inner());
        if pending.as_ref().is_some_and(|event| now >= event.started) {
            let event = pending.take().unwrap();
            self.armed.store(false, Ordering::Release);
            let ms = now.duration_since(event.started).as_secs_f64() * 1000.0;
            event.report.lock().unwrap_or_else(|p| p.into_inner()).event(format!(
                "first GPU draw submission after PiP {} ({ms:.2} ms)",
                event.mode
            ));
        }
    }
}

impl GpuVideoStats {
    /// What to tell a user whose "Follow the game's rhythm" does nothing.
    /// `None` when it works, or when there is nothing to go by.
    /// `rate_known`: the screen's highest refresh rate is.
    #[cfg(not(target_os = "android"))]
    pub(crate) fn no_rhythm_hint(&self, rate_known: bool) -> Option<&'static str> {
        let why = self.host_pacing.never_followed()?;
        if self.glass.presented.load(Ordering::Relaxed) == 0 {
            // A window that is minimised draws nothing either.
            return (self.drawn.load(Ordering::Relaxed) > 0).then_some(
                "\"Follow the game's rhythm\" can't work here: this desktop doesn't tell Hestia when a picture \
                 is on screen. It needs Wayland.",
            );
        }
        if self.glass.always_fixed_refresh.load(Ordering::Relaxed) {
            return Some(
                "\"Follow the game's rhythm\" can't work in Gamescope, which doesn't say when the refresh is variable.",
            );
        }
        match why {
            Pacing::TooFast => rate_known.then_some(
                "\"Follow the game's rhythm\" is waiting: the stream is about as fast as this screen. \
                 Choose a lower frame rate.",
            ),
            _ => Some(
                "\"Follow the game's rhythm\" is waiting: this screen refreshes at a fixed rate. \
                 Turn on variable refresh in your display settings and stream in full screen.",
            ),
        }
    }

    pub fn record_draw(&self, requested_at: Option<Instant>, loss_at: Option<Instant>, now: Instant) {
        self.recovery.record(requested_at, now);
        self.loss_to_draw.record(loss_at, now);
        self.drawn.fetch_add(1, Ordering::Relaxed);
        #[cfg(target_os = "android")]
        self.pip.draw(now);
    }
}

/// One stream's link to the window and its presentation metrics.
#[derive(Default)]
pub struct Presentation {
    pictures: PictureMailbox,
    pub(crate) delivered: AtomicU64,
    pub(crate) superseded: AtomicU64,
    pub(crate) handoff: LatencyHistogram,
    pub(crate) receive_to_ui: LatencyHistogram,
    pub(crate) recovery: RecoveryLatency,
    pub gpu: GpuVideoStats,
    output: Option<Arc<GpuOutput>>,
    /// The stream this belongs to (see [`GpuWindow::is_active`]).
    pub generation: u64,
    /// The user lets the window show pictures without waiting for a
    /// refresh (`StreamSettings::allow_tearing`).
    pub allow_tearing: bool,
}

impl Presentation {
    pub(crate) fn new(
        generation: u64,
        output: Option<Arc<GpuOutput>>,
        allow_tearing: bool,
        pacing: FramePacing,
    ) -> Self {
        Self {
            generation,
            output,
            allow_tearing,
            pictures: match pacing {
                FramePacing::MinLatency => PictureMailbox::default(),
                FramePacing::Balanced => PictureMailbox::catching_up(),
                FramePacing::Smoothest => PictureMailbox::keeping_earlier(),
            },
            ..Self::default()
        }
    }

    pub(crate) fn close(&self) {
        self.pictures.close();
    }

    pub(crate) fn superseded(&self) -> u64 {
        self.superseded.load(Ordering::Relaxed) + self.gpu.superseded.load(Ordering::Relaxed)
    }

    /// Returns what needs to be scheduled on the UI thread.
    fn enqueue(&self, frame: &mut DecodedFrame) -> Option<PictureUpdate> {
        let update = self.pictures.push(frame, || self.gpu_available())?;
        match update.superseded {
            Some(PictureKind::Cpu) => {
                self.superseded.fetch_add(1, Ordering::Relaxed);
            }
            Some(PictureKind::Native) => {
                self.gpu.superseded.fetch_add(1, Ordering::Relaxed);
            }
            None => {}
        }
        self.gpu
            .caught_up
            .fetch_add(u64::from(update.caught_up), Ordering::Relaxed);
        Some(update)
    }

    /// The window's GPU renderer draws this stream's native pictures now,
    /// whether it imports the decoder's buffer or draws one the decoder
    /// copied into memory.
    pub fn gpu_available(&self) -> bool {
        !self.pictures.is_closed() && self.output.as_ref().is_some_and(|output| output.renderer_up())
    }

    /// Drops a pending native picture (the renderer failed or went away).
    pub fn discard_gpu(&self) {
        self.pictures.discard_native();
    }

    /// The next native picture, for the renderer to draw now.
    pub fn take_gpu(&self) -> Option<DecodedFrame> {
        let frame = self.pictures.take_native(Instant::now());
        self.gpu
            .superseded
            .fetch_add(self.pictures.take_skipped(), Ordering::Relaxed);
        let frame = frame?;
        self.gpu_available().then_some(frame)
    }

    /// Another native picture waits for the next refresh (Balanced or Smoothest
    /// pacing kept an earlier one): the renderer should request another redraw.
    pub fn gpu_waiting(&self) -> bool {
        self.gpu_available() && self.pictures.native_waiting()
    }
}

/// The window's native renderer knows only which session is active.
#[derive(Default)]
pub struct GpuWindow {
    /// Set by the renderer: ready, paused (no GL context) or failed.
    pub status: Arc<GpuRendererStatus>,
    active: Mutex<std::sync::Weak<Presentation>>,
    active_generation: AtomicU64,
}

impl GpuWindow {
    pub(crate) fn set_active(&self, session: &Arc<Presentation>) {
        let mut active = self.active.lock().unwrap_or_else(|p| p.into_inner());
        self.active_generation.store(session.generation, Ordering::Release);
        *active = Arc::downgrade(session);
    }

    /// The stream being shown, if any.
    pub fn active(&self) -> Option<Arc<Presentation>> {
        self.active.lock().unwrap_or_else(|p| p.into_inner()).upgrade()
    }

    pub fn is_active(&self, generation: u64) -> bool {
        self.active_generation.load(Ordering::Acquire) == generation
    }
}

pub(crate) struct UiPresenter {
    pub(crate) ui: Arc<dyn UiHandle>,
    pub(crate) presentation: Arc<Presentation>,
    /// Shows native pictures in the host's rhythm where it can.
    pub(crate) follower: Option<HostFollower>,
}

/// The stream's side of [`HostPacer`]: gives pictures their time, and asks for
/// the redraws when it comes.
pub(crate) struct HostFollower {
    pacer: HostPacer,
    top_rate: u32,
    pictures: u32,
    /// To the thread that waits. A UI timer is only good for whole
    /// milliseconds. The thread ends with this.
    redraw_at: mpsc::Sender<Instant>,
}

impl HostFollower {
    /// The screen can change during a stream; this is how often to look.
    const LOOK_EVERY: u32 = 120;

    pub(crate) fn start(ui: Arc<dyn UiHandle>, presentation: Arc<Presentation>) -> Option<Self> {
        let (redraw_at, times) = mpsc::channel::<Instant>();
        std::thread::Builder::new()
            .name("hestia-rhythm".into())
            .spawn(move || {
                for at in times {
                    std::thread::sleep(at.saturating_duration_since(Instant::now()));
                    show_next(&ui, &presentation);
                }
            })
            .inspect_err(|e| log::warn!("pictures are shown as they come, not in the host's rhythm: {e}"))
            .ok()?;
        Some(Self {
            pacer: HostPacer::new(Instant::now()),
            top_rate: 0,
            pictures: 0,
            redraw_at,
        })
    }

    fn show_at(&mut self, frame: &DecodedFrame, gpu: &GpuVideoStats) -> Option<Instant> {
        if frame.rgba().is_some() {
            return None;
        }
        if self.pictures.is_multiple_of(Self::LOOK_EVERY) {
            self.top_rate = platform::native_display()
                .filter(|_| platform::native_rate_known())
                .map_or(0, |(_, _, rate)| rate);
        }
        self.pictures = self.pictures.wrapping_add(1);
        let now = Instant::now();
        let pacing = self
            .pacer
            .show(frame.host_time, now, gpu.glass.refreshes_variably(), self.top_rate);
        gpu.host_pacing.record(pacing, now);
        match pacing {
            Pacing::At(at) => Some(at),
            Pacing::FixedRefresh | Pacing::TooFast | Pacing::NoTime => None,
        }
    }
}

/// Has the UI thread show the next picture: an RGBA one itself, a native one
/// by asking the window to draw.
fn show_next(ui: &Arc<dyn UiHandle>, presentation: &Arc<Presentation>) {
    let presentation = presentation.clone();
    ui.run(Box::new(move |ui: &dyn View| {
        let frame = match presentation.pictures.next_for_display(|| presentation.gpu_available()) {
            Some(DisplayUpdate::Cpu(frame)) => frame,
            Some(DisplayUpdate::RedrawNative) => {
                presentation.gpu.redraw_requests.fetch_add(1, Ordering::Relaxed);
                ui.request_redraw();
                return;
            }
            None => return,
        };
        if frame.rgba().is_none() || presentation.pictures.is_closed() {
            return;
        }
        ui.show_video_frame(&frame);
        presentation.gpu.ten_bit.left_gpu();
        let delivered_at = Instant::now();
        presentation.recovery.record(frame.idr_requested_at, delivered_at);
        presentation
            .handoff
            .record(delivered_at.duration_since(frame.decoded_at));
        presentation
            .receive_to_ui
            .record(delivered_at.duration_since(frame.received_at));
        if presentation.delivered.fetch_add(1, Ordering::Relaxed) == 0 {
            ui.set_stream_status(String::new());
        }
        presentation.pictures.recycle_cpu(frame);
    }));
}

impl FramePresenter for UiPresenter {
    fn present(&mut self, frame: &mut DecodedFrame) {
        if matches!(frame.buffer, hestia_media::FrameBuffer::Direct) {
            // Already on its way to the display (Android direct video).
            let now = Instant::now();
            self.presentation.recovery.record(frame.idr_requested_at, now);
            self.presentation.handoff.record(now.duration_since(frame.decoded_at));
            self.presentation
                .receive_to_ui
                .record(now.duration_since(frame.received_at));
            if self.presentation.delivered.fetch_add(1, Ordering::Relaxed) == 0 {
                self.ui
                    .run(Box::new(|ui: &dyn View| ui.set_stream_status(String::new())));
            }
            frame.discard_native();
            return;
        }
        // A reused frame still has the time of the picture before.
        frame.show_at = self
            .follower
            .as_mut()
            .and_then(|follower| follower.show_at(frame, &self.presentation.gpu));
        let Some(update) = self.presentation.enqueue(frame) else {
            return;
        };
        if let (Some(at), Some(follower)) = (update.later, &self.follower) {
            let _ = follower.redraw_at.send(at);
            return;
        }
        if update.held {
            let presentation = self.presentation.clone();
            // Normally the next picture has replaced it by then.
            self.ui.run_after(
                HOLD_AT_MOST,
                Box::new(move |ui: &dyn View| {
                    if presentation.gpu_waiting() {
                        ui.request_redraw();
                    }
                }),
            );
            return;
        }
        if !update.schedule {
            return;
        }
        show_next(&self.ui, &self.presentation);
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::ui::UiTask;
    use hestia_core::report::StreamReport;
    use hestia_media::FrameBuffer;
    use hestia_media::native_picture::{NativePicture, PlanarPicture};

    fn counts(slots: &[AtomicU64; 3]) -> [u64; 3] {
        slots.each_ref().map(|n| n.load(Ordering::Relaxed))
    }

    fn screen(start: Instant, ms: u64, output: Option<u32>, sequence: Option<u64>, refresh_ns: u32) -> OnScreen {
        OnScreen {
            at: start + std::time::Duration::from_millis(ms),
            zero_copy: false,
            without_vsync: false,
            output: output.map(PresentationOutput::Reported),
            sequence,
            refresh_ns,
        }
    }

    /// Records whether each task runs at once (`None`) or after a delay.
    #[derive(Default)]
    struct Scheduled(Mutex<Vec<Option<Duration>>>);

    impl UiHandle for Scheduled {
        fn run(&self, _: UiTask) {
            self.0.lock().unwrap().push(None);
        }
        fn run_after(&self, delay: Duration, _: UiTask) {
            self.0.lock().unwrap().push(Some(delay));
        }
    }

    #[test]
    fn a_held_picture_gets_a_delayed_redraw() {
        let status = Arc::new(GpuRendererStatus::default());
        status.ready();
        let output = Arc::new(GpuOutput::new(status));
        let presentation = Arc::new(Presentation::new(1, Some(output), false, FramePacing::Balanced));
        let ui = Arc::new(Scheduled::default());
        let mut presenter = UiPresenter {
            ui: ui.clone(),
            presentation: presentation.clone(),
            follower: None,
        };
        let start = Instant::now();
        for number in 0..200 {
            let picture = PlanarPicture::copy_from(
                &Arc::default(),
                (&[0; 4], &[0; 1], &[0; 1]),
                (2, 1, 1),
                2,
                2,
                Default::default(),
            )
            .unwrap();
            let mut frame = DecodedFrame {
                buffer: FrameBuffer::Native(NativePicture::Planar(picture)),
                decoded_at: start + Duration::from_millis(16) * number,
                ..DecodedFrame::default()
            };
            let drawn_at = frame.decoded_at + Duration::from_millis(15);
            presenter.present(&mut frame);
            match ui.0.lock().unwrap().pop() {
                Some(None) => {
                    presentation.pictures.next_for_display(|| true);
                    presentation.pictures.take_native(drawn_at).unwrap();
                }
                Some(Some(delay)) => {
                    assert_eq!(delay, HOLD_AT_MOST);
                    assert!(presentation.gpu_waiting(), "the redraw will draw it");
                    return;
                }
                None => panic!("picture {number} was not scheduled"),
            }
        }
        panic!("no picture was held");
    }

    /// Counts the redraws asked for by the thread that waits, and by others.
    #[derive(Default)]
    struct Redraws {
        in_time: AtomicU64,
        at_once: AtomicU64,
    }

    impl UiHandle for Redraws {
        fn run(&self, _: UiTask) {
            let waited = std::thread::current().name() == Some("hestia-rhythm");
            let counter = if waited { &self.in_time } else { &self.at_once };
            counter.fetch_add(1, Ordering::Relaxed);
        }
        fn run_after(&self, _: Duration, _: UiTask) {
            panic!("no picture is held to catch up");
        }
    }

    #[test]
    fn the_rhythm_hint_claims_only_what_is_known() {
        let now = Instant::now();
        let hint = |why, shown: Option<u32>, drawn, gamescope, rate_known| {
            let gpu = GpuVideoStats::default();
            (0..100).for_each(|_| gpu.host_pacing.record(why, now));
            gpu.drawn.store(drawn, Ordering::Relaxed);
            gpu.glass.always_fixed_refresh.store(gamescope, Ordering::Relaxed);
            if let Some(refresh_ns) = shown {
                gpu.glass
                    .record_presented(now, now, None, screen(now, 0, None, None, refresh_ns));
            }
            gpu.no_rhythm_hint(rate_known)
        };
        let says = |hint: Option<&str>, part: &str| hint.is_some_and(|hint| hint.contains(part));
        assert!(says(
            hint(Pacing::FixedRefresh, Some(16_666_667), 100, false, true),
            "fixed rate"
        ));
        assert!(says(
            hint(Pacing::TooFast, Some(0), 100, false, true),
            "as fast as this screen"
        ));
        assert_eq!(hint(Pacing::TooFast, Some(0), 100, false, false), None);
        assert!(says(
            hint(Pacing::FixedRefresh, Some(16_666_667), 100, true, true),
            "Gamescope"
        ));
        // X11 never says when a picture is on screen, so nothing about its rate.
        assert!(says(
            hint(Pacing::FixedRefresh, None, 100, false, true),
            "needs Wayland"
        ));
        assert_eq!(hint(Pacing::FixedRefresh, None, 0, false, true), None, "minimised");
        assert_eq!(hint(Pacing::At(now), Some(0), 100, false, true), None);
    }

    #[test]
    fn pictures_wait_for_the_hosts_rhythm_only_with_variable_refresh() {
        for refresh_ns in [0, 6_944_444] {
            let status = Arc::new(GpuRendererStatus::default());
            status.ready();
            let output = Arc::new(GpuOutput::new(status));
            let presentation = Arc::new(Presentation::new(1, Some(output), false, FramePacing::MinLatency));
            let ui = Arc::new(Redraws::default());
            let mut follower = HostFollower::start(ui.clone(), presentation.clone()).unwrap();
            // As if it had looked at the screen already.
            (follower.top_rate, follower.pictures) = (144, 1);
            let mut presenter = UiPresenter {
                ui: ui.clone(),
                presentation: presentation.clone(),
                follower: Some(follower),
            };
            let start = Instant::now();
            presentation
                .gpu
                .glass
                .record_presented(start, start, None, screen(start, 0, None, None, refresh_ns));
            for number in 0..60u32 {
                // 100 a second, every other one 3 ms late.
                let ready = start + Duration::from_millis(u64::from(number * 10 + number % 2 * 3));
                std::thread::sleep(ready.saturating_duration_since(Instant::now()));
                let picture = PlanarPicture::copy_from(
                    &Arc::default(),
                    (&[0; 4], &[0; 1], &[0; 1]),
                    (2, 1, 1),
                    2,
                    2,
                    Default::default(),
                )
                .unwrap();
                presenter.present(&mut DecodedFrame {
                    buffer: FrameBuffer::Native(NativePicture::Planar(picture)),
                    host_time: Some(number * 900),
                    ..DecodedFrame::default()
                });
                // The window is asleep: whatever is due was taken long ago.
                presentation.pictures.next_for_display(|| true);
                presentation.take_gpu();
            }
            // Ends the thread once it has done the last one.
            drop(presenter);
            std::thread::sleep(Duration::from_millis(50));
            let in_time = ui.in_time.load(Ordering::Relaxed);
            let report = presentation.gpu.host_pacing.report().unwrap();
            let hint = presentation.gpu.no_rhythm_hint(true);
            assert_eq!(hint.is_some_and(|hint| hint.contains("fixed rate")), refresh_ns != 0);
            if refresh_ns == 0 {
                assert!(in_time > 5, "{in_time} waited: {report}");
            } else {
                assert_eq!((in_time, ui.at_once.load(Ordering::Relaxed)), (0, 60), "{report}");
            }
        }
    }

    #[test]
    fn ten_bit_pictures_are_counted_by_how_they_were_shown() {
        let stats = TenBitStats::default();
        assert_eq!(stats.latest(), None);
        for shown in [
            TenBitShown::Sdr,
            TenBitShown::Hdr,
            TenBitShown::Hdr,
            TenBitShown::ToneMapped,
        ] {
            stats.record(shown);
            assert_eq!(stats.latest(), Some(shown));
        }
        assert_eq!(TenBitShown::ALL.map(|shown| stats.count(shown)), [2, 1, 1]);
        stats.left_gpu();
        assert_eq!(stats.latest(), None);
        assert_eq!(stats.count(TenBitShown::Hdr), 2);

        assert_eq!(TenBitShown::new(false, true), TenBitShown::Hdr);
        assert_eq!(TenBitShown::new(false, false), TenBitShown::ToneMapped);
        assert_eq!(TenBitShown::new(true, false), TenBitShown::Sdr);
    }

    #[test]
    fn glass_counts_refreshes_on_one_output_by_its_counter() {
        let glass = GlassStats::default();
        let start = Instant::now();
        let present = |ms, output, sequence| {
            glass.record_presented(start, start, None, screen(start, ms, output, sequence, 8_333_333))
        };
        present(0, Some(1), Some(100));
        present(8, Some(1), Some(101));
        present(25, Some(1), Some(103));
        // The same counter again, or an older one: not counted.
        present(33, Some(1), Some(103));
        present(41, Some(1), Some(102));
        present(66, Some(1), Some(105));
        // Another output with a much larger counter: starts over.
        present(75, Some(2), Some(10_000));
        present(83, Some(2), Some(10_001));
        // No output named: not comparable.
        present(91, None, Some(10_002));
        assert_eq!(counts(&glass.refreshes_between), [2, 1, 1]);
        assert_eq!(counts(&glass.refreshes_between_estimated), [0, 0, 0]);
        assert_eq!(glass.presented.load(Ordering::Relaxed), 9);
        assert_eq!(glass.refresh_ns.load(Ordering::Relaxed), 8_333_333);
        assert!(glass.between_pictures.summary().is_some());
    }

    #[test]
    fn glass_estimates_refreshes_without_a_counter() {
        // KWin: hardware clock, but the counter is always zero (`None`).
        let glass = GlassStats::default();
        let start = Instant::now();
        let refresh = 16_666_667;
        let present = |ms, output, refresh_ns| {
            glass.record_presented(start, start, None, screen(start, ms, output, None, refresh_ns))
        };
        present(0, Some(1), refresh);
        present(17, Some(1), refresh);
        present(50, Some(1), refresh);
        present(100, Some(1), refresh);
        // Between two and three refreshes: a variable rate, not counted.
        present(141, Some(1), refresh);
        // A move to a 120 Hz output: starts over.
        present(150, Some(2), 8_333_333);
        present(158, Some(2), 8_333_333);
        // Unknown refresh: not estimated.
        present(166, Some(2), 0);
        present(175, Some(2), 0);
        assert_eq!(counts(&glass.refreshes_between_estimated), [2, 1, 1]);
        assert_eq!(counts(&glass.refreshes_between), [0, 0, 0]);
    }

    #[test]
    fn glass_estimates_refreshes_on_an_unchanged_sole_output() {
        let glass = GlassStats::default();
        let start = Instant::now();
        let present = |ms, revision| {
            let mut frame = screen(start, ms, None, None, 8_333_333);
            frame.output = Some(PresentationOutput::SoleOutput(revision));
            glass.record_presented(start, start, None, frame);
        };
        present(0, 1);
        present(8, 1);
        present(25, 1);
        // A topology change starts a new series, even at the same rate.
        present(50, 3);
        present(58, 3);
        assert_eq!(counts(&glass.refreshes_between_estimated), [2, 1, 0]);
    }

    #[test]
    fn glass_compares_a_skipped_pictures_neighbours_with_the_hosts_times() {
        let glass = GlassStats::default();
        let start = Instant::now();
        // 60 fps. Every fourth picture is never drawn, and one is a repeat.
        for number in (0..200u32).filter(|number| number % 4 != 1) {
            let host_time = (number != 50).then_some(number * 1500);
            let ms = u64::from(number) * 50 / 3;
            glass.record_presented(start, start, host_time, screen(start, ms, Some(1), None, 16_666_667));
        }
        assert_eq!(glass.rhythm.over(Duration::from_millis(2)), (0, 148));
        assert_eq!(glass.presented.load(Ordering::Relaxed), 150);
    }

    /// Shows a picture every 16 ms on one output without a refresh counter.
    fn glass_with_refreshes(refreshes: &[u32]) -> GlassStats {
        let glass = GlassStats::default();
        let start = Instant::now();
        for (n, &refresh_ns) in (0..).zip(refreshes) {
            glass.record_presented(start, start, None, screen(start, n * 16, Some(1), None, refresh_ns));
        }
        glass
    }

    #[test]
    fn the_report_says_whether_variable_refresh_was_reported() {
        const FIXED: u32 = 16_666_667;
        for (refreshes, expected, estimated) in [
            (&[][..], "cannot tell (no compositor feedback)", None),
            (&[FIXED; 3], "not reported (fixed 60.0 Hz)", Some("2 / 0 / 0")),
            (&[0; 3], "reported for 3 of 3 pictures", None),
            (
                &[FIXED, FIXED, 0, 0, FIXED],
                "reported for 2 of 5 pictures",
                Some("1 / 0 / 0, only among the 3 of 5 pictures with a fixed refresh"),
            ),
        ] {
            let glass = glass_with_refreshes(refreshes);
            assert_eq!(glass.variable_refresh_text(), expected);
            assert_eq!(glass.estimated_refreshes_text().as_deref(), estimated);
        }
        // Discarded frames were never shown, so they say nothing.
        let glass = GlassStats::default();
        glass.record_discarded();
        assert_eq!(glass.variable_refresh_text(), "cannot tell (no compositor feedback)");
    }

    #[test]
    fn a_compositor_that_always_reports_a_fixed_refresh_cannot_tell() {
        let glass = glass_with_refreshes(&[16_666_667; 3]);
        glass.always_fixed_refresh.store(true, Ordering::Relaxed);
        assert_eq!(
            glass.variable_refresh_text(),
            "cannot tell (gamescope always reports a fixed refresh)"
        );
    }

    #[test]
    fn pip_only_counts_draws_after_the_latest_transition() {
        let report = Arc::new(Mutex::new(StreamReport::new("PiP", 0)));
        let pip = PipDraw::default();
        let earlier = Instant::now();
        pip.transition("entered", true, &report);
        pip.draw(earlier - std::time::Duration::from_millis(1));
        pip.transition("expanded", true, &report);
        pip.draw(Instant::now());
        pip.draw(Instant::now());
        pip.transition("entered", true, &report);
        pip.transition("dismissed", false, &report);
        pip.draw(Instant::now());
        let text = report.lock().unwrap().render_with_logs(&[]);
        assert_eq!(text.matches("Android PiP entered").count(), 2);
        assert!(text.contains("Android PiP dismissed"));
        assert!(text.contains("first GPU draw submission after PiP expanded"));
        assert_eq!(text.matches("first GPU draw submission after PiP").count(), 1);
    }
}
