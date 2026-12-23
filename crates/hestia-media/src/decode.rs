//! Decoding off the network thread.
//!
//! [`DecodingSink`] is the [`VideoSink`] handed to the session: `submit` only
//! queues the frame, a dedicated thread runs a [`FrameDecoder`] and gives each
//! picture to a [`FramePresenter`] (the UI, a test, a benchmark). When the
//! queue overflows or the decoder fails, frames are dropped until the next
//! keyframe and an IDR is requested from the host.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use hestia_stream::sink::HdrMetadataSource;
use hestia_stream::{EncodedFrame, KeyframeCause, KeyframeRequester, SubmitResult, VideoFormat, VideoSink};
use log::{info, warn};

use crate::native_picture::NativePicture;

/// Pixel storage owned by a decoded picture.
pub enum FrameBuffer {
    /// RGBA8, row-major, without padding: the toolkit uploads it as an image.
    Rgba(Vec<u8>),
    /// A picture the window's GPU renderer takes at draw time (a hardware
    /// buffer, or 4:2:0 planes it converts itself).
    Native(crate::native_picture::NativePicture),
    /// Already sent to the display by the decoder (Android direct video):
    /// nothing for the UI to draw.
    Direct,
}

/// The decoder hands its buffer and its timing to the presenter together.
pub struct DecodedFrame {
    pub width: u32,
    pub height: u32,
    pub buffer: FrameBuffer,
    pub frame_number: u32,
    /// When the first packet of this frame arrived.
    pub received_at: Instant,
    pub decoded_at: Instant,
    pub idr_requested_at: Option<Instant>,
    pub loss_detected_at: Option<Instant>,
}

impl Default for DecodedFrame {
    fn default() -> Self {
        let now = Instant::now();
        Self {
            width: 0,
            height: 0,
            buffer: FrameBuffer::Rgba(Vec::new()),
            frame_number: 0,
            received_at: now,
            decoded_at: now,
            idr_requested_at: None,
            loss_detected_at: None,
        }
    }
}

impl FrameBuffer {
    /// Whether the picture's pixels stayed in GPU memory from the decoder
    /// on: a hardware buffer, a DMA-BUF, or video the decoder sent to the
    /// display itself. RGBA, 4:2:0 planes and P010 are a copy in CPU memory.
    pub fn in_gpu_memory(&self) -> bool {
        match self {
            FrameBuffer::Direct => true,
            FrameBuffer::Native(NativePicture::Planar(_)) => false,
            #[cfg(target_os = "linux")]
            FrameBuffer::Native(NativePicture::P010(_)) => false,
            FrameBuffer::Native(_) => true,
            FrameBuffer::Rgba(_) => false,
        }
    }
}

impl DecodedFrame {
    pub fn rgba(&self) -> Option<&[u8]> {
        match &self.buffer {
            FrameBuffer::Rgba(data) => Some(data),
            FrameBuffer::Native(_) | FrameBuffer::Direct => None,
        }
    }

    /// Keeps a CPU allocation for reuse without retaining a native picture
    /// (dropping it releases the hardware image or returns the planes).
    pub fn discard_native(&mut self) {
        if matches!(self.buffer, FrameBuffer::Native(_) | FrameBuffer::Direct) {
            self.buffer = FrameBuffer::Rgba(Vec::new());
        }
    }

    pub fn reshape(&mut self, width: u32, height: u32) -> &mut [u8] {
        self.discard_native();
        self.width = width;
        self.height = height;
        match &mut self.buffer {
            FrameBuffer::Rgba(data) => {
                data.resize(width as usize * height as usize * 4, 0);
                data
            }
            FrameBuffer::Native(_) | FrameBuffer::Direct => unreachable!("native output was discarded"),
        }
    }
}

/// Timing and identity carried from input to its corresponding decoder output.
#[derive(Debug, Clone, Copy)]
pub struct FrameTiming {
    pub frame_number: u32,
    pub received_at: Instant,
    pub queued_at: Instant,
    pub decode_started_at: Instant,
    pub codec_input_at: Instant,
    pub codec_output_at: Instant,
    pub idr_requested_at: Option<Instant>,
    pub loss_detected_at: Option<Instant>,
}

impl FrameTiming {
    pub(crate) fn new(frame: &EncodedFrame, queued_at: Instant, started_at: Instant) -> Self {
        Self {
            frame_number: frame.frame_number,
            received_at: frame.received_at,
            queued_at,
            decode_started_at: started_at,
            codec_input_at: started_at,
            codec_output_at: started_at,
            idr_requested_at: frame.idr_requested_at,
            loss_detected_at: frame.loss_detected_at,
        }
    }
}

/// Where the running stream will take the decoder's pictures, so a
/// disposable trial measures the route it will actually use. A decoder that
/// cannot produce that kind of output offscreen says so instead of being
/// scored on one it will never use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveOutput {
    /// A surface the system composes (Android direct video).
    Surface,
    /// An image the app samples as a texture (Android zero-copy video).
    Texture,
    /// The decoder's own buffers, copied by the app.
    Cpu,
}

/// Tells the decoder thread, from any thread, that a decoder has output (or a
/// failure) to collect.
pub type OutputWaker = Arc<dyn Fn() + Send + Sync>;

/// Consumes compressed access units. Decoders with asynchronous output can
/// return the timing of a previous input when that picture becomes available.
pub trait FrameDecoder: Send {
    fn set_hevc_dolby_vision(&mut self, _enabled: bool) {}
    fn name(&self) -> &'static str;
    fn supports(&self, format: VideoFormat) -> bool;
    /// Called once the stream's format and size are known, before the
    /// first frame (hardware decoders are created here).
    fn configure(&mut self, _format: VideoFormat, _width: u32, _height: u32, _fps: u32) -> Result<(), String> {
        Ok(())
    }
    /// Configure a disposable decoder without attaching it to a visible window.
    fn configure_offscreen(
        &mut self,
        format: VideoFormat,
        width: u32,
        height: u32,
        fps: u32,
        _live: LiveOutput,
    ) -> Result<(), String> {
        self.configure(format, width, height, fps)
    }

    /// Decodes one access unit; `Ok(true)` when `out` now holds a picture.
    fn decode(&mut self, frame: &EncodedFrame, out: &mut DecodedFrame) -> Result<bool, String>;

    /// Discards pending output and references before decoding a recovery IDR.
    fn reset(&mut self) -> Result<(), String> {
        Ok(())
    }

    /// Continues at a recovery IDR, after an error or because the decoder was
    /// late and its queue was dropped. Returns whether it had to `reset`: a
    /// healthy decoder that keeps nothing from before the IDR can go on.
    fn restart(&mut self) -> Result<bool, String> {
        self.reset().map(|()| true)
    }

    /// Time to wait for input before collecting pending output on the decoder thread.
    fn output_poll_interval(&self) -> Option<Duration> {
        None
    }

    fn drain_output(&mut self, _out: &mut DecodedFrame) -> Result<Option<FrameTiming>, String> {
        Ok(None)
    }

    /// Pictures handed to the decoder whose output has not arrived yet.
    /// Asynchronous decoders that can hold pictures inside themselves
    /// report their real count; synchronous ones hold nothing and leave
    /// this at zero, which keeps the in-flight cap inert for them.
    fn in_flight(&self) -> usize {
        0
    }

    /// Whether the decoder keeps only a few pictures inside itself and makes
    /// the rest wait in the queue. The queue's age then shows a backlog, and
    /// the codec latency only shows how those few overlap.
    fn limits_in_flight(&self) -> bool {
        false
    }

    /// Given before `configure`. A decoder that calls it when a picture is
    /// ready gets `drain_output` at once, without polling for it.
    fn attach_output_waker(&mut self, _waker: OutputWaker) {}

    fn attach_stats(&mut self, _stats: Arc<DecodeStats>) {}

    /// Strict GPU-only: from now on hand pictures over only in GPU memory,
    /// and stop rather than copy one through the CPU. Called before the
    /// stream starts; a decoder that cannot promise this refuses, which the
    /// default does.
    fn require_gpu_output(&mut self) -> Result<(), String> {
        Err(format!(
            "Strict GPU-only is on, and the {} decoder copies pictures through CPU memory",
            self.name()
        ))
    }

    /// Called before each `decode_timed` with whether a newer frame is
    /// already waiting in the queue. A decoder that copies its pictures out
    /// may then decode this frame without copying its picture, which the
    /// next one would replace before it was shown.
    fn set_newer_frame_waiting(&mut self, _waiting: bool) {}

    fn attach_hdr_metadata(&mut self, _source: HdrMetadataSource) {}

    /// A failure that requesting a new keyframe cannot recover from.
    fn terminal_error(&self) -> Option<&str> {
        None
    }

    fn decode_timed(
        &mut self,
        frame: &EncodedFrame,
        out: &mut DecodedFrame,
        mut timing: FrameTiming,
    ) -> Result<Option<FrameTiming>, String> {
        if !self.decode(frame, out)? {
            return Ok(None);
        }
        timing.codec_output_at = Instant::now();
        Ok(Some(timing))
    }
}

/// Receives pictures on the decoder thread. A presenter handing a picture to
/// another thread can take the buffer and return an older one for reuse.
pub trait FramePresenter: Send {
    fn present(&mut self, frame: &mut DecodedFrame);
}

impl<F: FnMut(&DecodedFrame) + Send> FramePresenter for F {
    fn present(&mut self, frame: &mut DecodedFrame) {
        self(frame)
    }
}

/// Keep fine resolution for normal playback and retain the multi-second tail.
const FINE_BUCKETS: usize = 256;
const COARSE_BUCKETS: usize = 240;
const TAIL_BUCKETS: usize = 224;
const COARSE_END: usize = FINE_BUCKETS + COARSE_BUCKETS;
const LATENCY_OVERFLOW: usize = COARSE_END + TAIL_BUCKETS + 1;

#[derive(Debug)]
pub struct LatencyHistogram {
    buckets: [AtomicU64; LATENCY_OVERFLOW + 1],
}

impl Default for LatencyHistogram {
    fn default() -> Self {
        Self {
            buckets: std::array::from_fn(|_| AtomicU64::new(0)),
        }
    }
}

impl LatencyHistogram {
    pub fn record(&self, elapsed: Duration) {
        let us = elapsed.as_micros();
        let bucket = if us <= 64_000 {
            us.div_ceil(250) as usize
        } else if us <= 1_024_000 {
            FINE_BUCKETS + (us - 64_000).div_ceil(4_000) as usize
        } else {
            COARSE_END + (us - 1_024_000).div_ceil(32_000).min(TAIL_BUCKETS as u128 + 1) as usize
        };
        self.buckets[bucket].fetch_add(1, Ordering::Relaxed);
    }

    pub fn summary(&self) -> Option<String> {
        let counts = self.buckets.each_ref().map(|n| n.load(Ordering::Relaxed));
        let total: u64 = counts.iter().sum();
        if total == 0 {
            return None;
        }
        let percentile = |p: u64| {
            let target = (total * p).div_ceil(100);
            let mut cumulative = 0;
            let bucket = counts
                .iter()
                .position(|n| {
                    cumulative += *n;
                    cumulative >= target
                })
                .unwrap_or(LATENCY_OVERFLOW);
            if bucket <= FINE_BUCKETS {
                format!("{:.2}", bucket as f64 * 0.25)
            } else if bucket <= COARSE_END {
                format!("{}.00", 64 + (bucket - FINE_BUCKETS) * 4)
            } else if bucket < LATENCY_OVERFLOW {
                format!("{}.00", 1024 + (bucket - COARSE_END) * 32)
            } else {
                ">8192".to_owned()
            }
        };
        Some(format!(
            "p50 {} / p95 {} / p99 {} ms ({total} samples)",
            percentile(50),
            percentile(95),
            percentile(99)
        ))
    }
}

#[derive(Debug, Default)]
pub struct DecodeStats {
    /// The decoder in use, as it calls itself now (fallbacks change it).
    pub decoder: Mutex<&'static str>,
    pub decoded: AtomicU64,
    pub dropped: AtomicU64,
    pub errors: AtomicU64,
    /// Sum of decode + conversion time, microseconds.
    pub decode_time_us: AtomicU64,
    pub dropped_backlog: AtomicU64,
    pub resets: AtomicU64,
    pub idle_output: AtomicU64,
    pub codec_input_busy: AtomicU64,
    pub codec_input_timeouts: AtomicU64,
    pub codec_image_reader_full: AtomicU64,
    pub codec_output_superseded: AtomicU64,
    /// Paced Direct pictures queued for a later refresh than the next one.
    pub paced_later: AtomicU64,
    /// Paced Direct pictures dropped because the queue stayed behind.
    pub paced_catch_up: AtomicU64,
    /// The display refresh period paced output last saw, nanoseconds.
    pub display_refresh_ns: AtomicU64,
    /// Pictures decoded but not copied out, because a newer frame was
    /// already waiting (see [`FrameDecoder::set_newer_frame_waiting`]).
    pub copies_skipped: AtomicU64,
    /// Pictures whose pixels stayed in GPU memory (see [`FrameBuffer::in_gpu_memory`]).
    pub gpu_pictures: AtomicU64,
    /// Pictures whose pixels were copied to CPU memory: a readback, or a
    /// software decoder.
    pub cpu_pictures: AtomicU64,
    /// Pictures the codec produced whose pts matched no fed frame still
    /// awaiting output (evicted, duplicated, or never fed).
    pub codec_output_unmatched: AtomicU64,
    #[cfg(target_os = "android")]
    pub direct_video: crate::direct_video::DirectVideoStats,
    pub receive_to_queue: LatencyHistogram,
    pub queue_wait: LatencyHistogram,
    pub codec_feed: LatencyHistogram,
    pub codec: LatencyHistogram,
    pub frame_conversion: LatencyHistogram,
    /// Parts of "codec output to frame ready" for decoders that copy
    /// pictures out: reading the picture back from the decoder (image
    /// create, read and map), then the CPU work on its planes: a copy into
    /// the upload buffer, or colour conversion without the GPU renderer.
    /// Neither includes the upload to the GPU.
    pub picture_download: LatencyHistogram,
    pub picture_copy: LatencyHistogram,
    pub recovery: RecoveryLatency,
}

impl DecodeStats {
    pub fn latency_stages(&self) -> [(&'static str, &LatencyHistogram); 8] {
        [
            ("first packet to decode queue", &self.receive_to_queue),
            ("decoder queue", &self.queue_wait),
            ("decoder worker to codec input", &self.codec_feed),
            ("codec input to output", &self.codec),
            ("codec output to frame ready", &self.frame_conversion),
            (
                "  of which: read back from the decoder (create, read, map)",
                &self.picture_download,
            ),
            ("  of which: CPU plane copy or colour conversion", &self.picture_copy),
            ("IDR request to first decoded picture", &self.recovery.latency),
        ]
    }

    /// Mean decode time in milliseconds over everything decoded so far.
    pub fn mean_decode_ms(&self) -> f64 {
        let n = self.decoded.load(Ordering::Relaxed);
        if n == 0 {
            return 0.0;
        }
        self.decode_time_us.load(Ordering::Relaxed) as f64 / n as f64 / 1000.0
    }
}

/// Count the first picture delivered for each recovery, even if a newer
/// picture replaces its keyframe at presentation time.
#[derive(Debug, Default)]
pub struct RecoveryLatency {
    last: Mutex<Option<Instant>>,
    pub latency: LatencyHistogram,
}

impl RecoveryLatency {
    pub fn record(&self, request: Option<Instant>, delivered_at: Instant) {
        if let Some(request) = request {
            let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
            if last.is_none_or(|previous| request > previous) {
                *last = Some(request);
                self.latency.record(delivered_at.saturating_duration_since(request));
            }
        }
    }
}

/// Compressed frames are never dropped for being late: each one is a
/// reference for the next, so dropping one costs a keyframe (large, slow on
/// WAN links, and a stall until it arrives). The decoder catches up and only
/// the newest picture is shown. Only a backlog this deep or this old (the
/// decoder can't keep up at all) is flushed for a keyframe.
const QUEUE_DEPTH: usize = 48;
const MIN_BACKLOG_AGE: Duration = Duration::from_millis(300);
/// Frames of backlog allowed at low frame rates (more than the age above).
const MIN_BACKLOG_FRAMES: u64 = 8;

/// Codec latency at which a picture counts as held inside the decoder:
/// three frame periods, with a floor so high frame rates do not set the
/// bar absurdly low. This is only the starting bar — the learned tail
/// below raises it above each session's own catch-up noise. A decoder
/// holding a backlog this deep never shows it in the queue-age watchdog —
/// its input buffers stay full, so the backlog only reaches
/// `MIN_BACKLOG_AGE` after tens of seconds — so flush for a keyframe
/// while the pictures are still young.
const HELD_FRAMETIME_BUDGET: u32 = 3;
const HELD_FLOOR: Duration = Duration::from_millis(30);
/// Consecutive held pictures that mean the decoder has entered a held
/// state: a burst of one or two slow pictures (a keyframe's decode, a
/// catch-up) is decoded through, a streak is not.
const HELD_STREAK: u32 = 5;
/// The healthy tail is not flat: links deliver in clumps (jitter buffers,
/// FEC reassembly, Wi-Fi aggregation) and a decoder draining such a burst
/// runs tens of ms per picture without being held. A run of over-threshold
/// pictures that *self-recovers* was one of those catch-ups: its peak
/// lifts the threshold for the rest of the session, keeping judgments
/// above the decoder's own noise. A held pipeline never self-recovers,
/// so it cannot lift its own bar; the ceiling keeps the learned threshold
/// below the lowest observed hold regardless of how bumpy the tail gets.
const HELD_TAIL_MARGIN_NUM: u64 = 5;
const HELD_TAIL_MARGIN_DEN: u64 = 4;
const HELD_CEILING: Duration = Duration::from_millis(100);
/// Frames a decoder that has never run fast gets before its first (and
/// only) held judgment: startup runs slow and must not count against the
/// codec. After a flush, a picture below the threshold must prove the
/// decoder can run fast again before it is judged once more: a decoder
/// whose pipeline is simply that deep gains nothing from another
/// keyframe.
const HELD_FIRST_JUDGMENT: u64 = 90;
/// A learned tail is a memory, not a promise: once HELD_TAIL_DECAY has
/// passed without a new spike, the learned bar decays by half, so one
/// startup catch-up cannot keep it high for a whole session — a hold that
/// forms later deserves the base bar again.
const HELD_TAIL_DECAY: Duration = Duration::from_secs(60);
/// Sustained-hold backstop: the rolling codec-latency mean over this
/// window of pictures. The tail ratchet lifts only the per-picture bar;
/// a hold that settles just under it stays unjudged — a 23 s hold at
/// 89-99 ms ran under a 100 ms bar learned from one 80 ms spike. The
/// mean ignores the learned tail entirely: this long above the base
/// threshold is a hold at any bar, and flushes for a keyframe like the
/// streak does.
const HELD_SUSTAINED_WINDOW: Duration = Duration::from_secs(4);
/// In-flight pictures the decoder may hold before its output is judged
/// stuck: a hundred ms of video, at least four pictures so low frame
/// rates do not set the bar below one pipeline's natural depth. The held
/// streak above can only judge pictures that *come out*; a decoder that
/// stops emitting entirely produces no samples for it, and its feed loop
/// would grind through `INPUT_WAIT` before the codec's own exhaustion
/// surfaces an error. Counting what is in, and not yet out, catches that
/// stall within a few checks and bounds the backlog: a hold deeper than
/// this budget can never form. A keyframe's decode is legitimately slow
/// (measured up to ~120 ms at 1440p60), so the check stands down for a
/// short grace after feeding one — an IDR-triggered stall is still the
/// queue-age watchdog's and the input-exhaustion error's to catch.
const IN_FLIGHT_BUDGET: Duration = Duration::from_millis(100);
/// Consecutive checks with the budget exceeded before recovery: the
/// check runs once per loop turn (about one frame period while feeding),
/// so this is roughly 50 ms of confirmed non-drain at 60 fps.
const IN_FLIGHT_STUCK: u32 = 3;
/// Grace after feeding a keyframe before the in-flight check judges.
const IN_FLIGHT_KEYFRAME_GRACE: Duration = Duration::from_millis(250);

struct QueuedFrame {
    frame: EncodedFrame,
    queued_at: Instant,
    generation: u64,
}

struct Queue {
    frames: VecDeque<QueuedFrame>,
    waiting_for_keyframe: bool,
    independent_frames: bool,
    generation: u64,
    max_age: Duration,
    /// Decoding failed and no picture has come out since.
    failing: bool,
    /// The decoder has output to collect (see [`OutputWaker`]).
    output_ready: bool,
    closed: bool,
}

impl Queue {
    /// Why a backlog needs a keyframe. A decoder can take longer to fail than
    /// the backlog limit: its queue then ages out first, but it isn't just slow.
    fn backlog_cause(&self) -> KeyframeCause {
        if self.failing {
            KeyframeCause::Error
        } else {
            KeyframeCause::Backlog
        }
    }

    /// Drops what is queued because the decoder is too far behind. Returns how
    /// much that was, and why the keyframe is needed.
    fn flush_backlog(&mut self) -> (u64, KeyframeCause) {
        (self.invalidate(), self.backlog_cause())
    }

    fn invalidate(&mut self) -> u64 {
        let dropped = self.frames.len() as u64;
        self.frames.clear();
        self.waiting_for_keyframe = true;
        self.generation += 1;
        dropped
    }
}

struct Shared {
    queue: Mutex<Queue>,
    ready: Condvar,
    stats: Arc<DecodeStats>,
    /// End the stream at the first picture copied through CPU memory.
    strict_gpu_only: std::sync::atomic::AtomicBool,
}

impl Shared {
    fn queue(&self) -> std::sync::MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn dropped_backlog(&self, count: u64) {
        self.stats.dropped.fetch_add(count, Ordering::Relaxed);
        self.stats.dropped_backlog.fetch_add(count, Ordering::Relaxed);
    }
}

pub struct DecodingSink {
    decoder: Option<Box<dyn FrameDecoder>>,
    prepared: Option<(VideoFormat, u32, u32, u32)>,
    presenter: Option<Box<dyn FramePresenter>>,
    requester: Option<KeyframeRequester>,
    failure_handler: Option<Box<dyn Fn(String) + Send>>,
    thread: Option<JoinHandle<()>>,
    shared: Arc<Shared>,
}

impl DecodingSink {
    pub fn new(decoder: Box<dyn FrameDecoder>, presenter: Box<dyn FramePresenter>) -> Self {
        Self {
            decoder: Some(decoder),
            prepared: None,
            presenter: Some(presenter),
            requester: None,
            failure_handler: None,
            thread: None,
            shared: Arc::new(Shared {
                queue: Mutex::new(Queue {
                    frames: VecDeque::with_capacity(QUEUE_DEPTH),
                    waiting_for_keyframe: true,
                    independent_frames: false,
                    generation: 0,
                    max_age: Duration::ZERO,
                    failing: false,
                    output_ready: false,
                    closed: false,
                }),
                ready: Condvar::new(),
                stats: Arc::new(DecodeStats::default()),
                strict_gpu_only: std::sync::atomic::AtomicBool::new(false),
            }),
        }
    }

    pub fn stats(&self) -> Arc<DecodeStats> {
        self.shared.stats.clone()
    }

    /// Strict GPU-only: the first picture copied through CPU memory ends
    /// decoding, reported through the failure handler with the reason.
    pub fn set_strict_gpu_only(&self, on: bool) {
        self.shared.strict_gpu_only.store(on, Ordering::Relaxed);
    }

    fn configure_decoder(&mut self, format: VideoFormat, width: u32, height: u32, fps: u32) -> Result<(), String> {
        let decoder = self.decoder.as_mut().ok_or("decoder already set up")?;
        let config = (format, width, height, fps);
        if self.prepared == Some(config) {
            return Ok(());
        }
        self.prepared = None;
        if !decoder.supports(format) {
            return Err(format!("{} cannot decode {format:?}", decoder.name()));
        }
        decoder.attach_stats(self.shared.stats.clone());
        let shared = self.shared.clone();
        decoder.attach_output_waker(Arc::new(move || {
            shared.queue().output_ready = true;
            shared.ready.notify_one();
        }));
        decoder.configure(format, width, height, fps)?;
        self.prepared = Some(config);
        Ok(())
    }
}

impl VideoSink for DecodingSink {
    fn set_hevc_dolby_vision(&mut self, enabled: bool) {
        if let Some(decoder) = self.decoder.as_mut() {
            decoder.set_hevc_dolby_vision(enabled);
        }
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn prepare_format(
        &mut self,
        format: VideoFormat,
        width: u32,
        height: u32,
        fps: u32,
        dolby: bool,
    ) -> Result<(), String> {
        self.set_hevc_dolby_vision(dolby);
        self.configure_decoder(format, width, height, fps)
    }

    fn setup(&mut self, format: VideoFormat, width: u32, height: u32, fps: u32) -> Result<(), String> {
        self.configure_decoder(format, width, height, fps)?;
        let decoder = self.decoder.take().ok_or("decoder already set up")?;
        info!(
            "video decoder: {} for {format:?} {width}x{height}@{fps}",
            decoder.name()
        );
        *self.shared.stats.decoder.lock().unwrap_or_else(|p| p.into_inner()) = decoder.name();
        let presenter = self.presenter.take().ok_or("decoder already set up")?;
        // Bursts (Wi-Fi, VPNs, keyframes) are decoded through; only a
        // decoder that can't keep up at all is reset (see QUEUE_DEPTH).
        self.shared.queue().max_age =
            Duration::from_micros(MIN_BACKLOG_FRAMES * 1_000_000 / u64::from(fps.max(1))).max(MIN_BACKLOG_AGE);
        self.shared.queue().independent_frames = format.codec == hestia_stream::VideoCodec::PyroWave;
        let shared = self.shared.clone();
        let requester = self.requester.clone();
        let failure_handler = self.failure_handler.take();
        self.thread = Some(
            std::thread::Builder::new()
                .name("hestia-decode".into())
                .spawn(move || decode_loop(decoder, presenter, shared, requester, failure_handler, fps))
                .map_err(|e| e.to_string())?,
        );
        Ok(())
    }

    fn attach_keyframe_requester(&mut self, requester: KeyframeRequester) {
        self.requester = Some(requester);
    }

    fn attach_hdr_metadata(&mut self, source: HdrMetadataSource) {
        if let Some(decoder) = &mut self.decoder {
            decoder.attach_hdr_metadata(source);
        }
    }

    fn attach_failure_handler(&mut self, handler: Box<dyn Fn(String) + Send>) {
        self.failure_handler = Some(handler);
    }

    fn submit(&mut self, frame: EncodedFrame) -> SubmitResult {
        if self.thread.is_none() {
            return SubmitResult::Ok;
        }
        let now = Instant::now();
        let mut queue = self.shared.queue();
        if queue.closed {
            return SubmitResult::Ok;
        }
        // A pending PyroWave frame can be replaced without losing references.
        if queue.independent_frames && !queue.frames.is_empty() {
            self.shared.dropped_backlog(queue.frames.len() as u64);
            queue.frames.clear();
        }
        let overloaded = queue.frames.len() == QUEUE_DEPTH
            || queue
                .frames
                .front()
                .is_some_and(|f| now.duration_since(f.queued_at) > queue.max_age);
        if overloaded {
            let dropped = queue.invalidate();
            self.shared.dropped_backlog(dropped);
        }
        if queue.waiting_for_keyframe && !frame.keyframe {
            if overloaded {
                self.shared.dropped_backlog(1);
                return SubmitResult::NeedKeyframe(queue.backlog_cause());
            }
            self.shared.stats.dropped.fetch_add(1, Ordering::Relaxed);
            return SubmitResult::Ok;
        }
        queue.waiting_for_keyframe = false;
        let generation = queue.generation;
        self.shared
            .stats
            .receive_to_queue
            .record(now.saturating_duration_since(frame.received_at));
        queue.frames.push_back(QueuedFrame {
            frame,
            queued_at: now,
            generation,
        });
        drop(queue);
        self.shared.ready.notify_one();
        SubmitResult::Ok
    }

    fn cleanup(&mut self) {
        self.shared.queue().closed = true;
        self.shared.ready.notify_one();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for DecodingSink {
    fn drop(&mut self) {
        self.cleanup();
    }
}

fn note_error(stats: &DecodeStats, input_number: Option<u32>, e: &str) {
    // The first few in full, then a reminder now and then: a
    // decoder failing every frame would bury the log.
    let errors = stats.errors.fetch_add(1, Ordering::Relaxed) + 1;
    if errors <= 5 || errors.is_multiple_of(100) {
        if let Some(frame) = input_number {
            warn!("decode error on frame {frame} ({errors} so far): {e}");
        } else {
            warn!("decode output error ({errors} so far): {e}");
        }
    }
}

fn decode_loop(
    mut decoder: Box<dyn FrameDecoder>,
    mut presenter: Box<dyn FramePresenter>,
    shared: Arc<Shared>,
    requester: Option<KeyframeRequester>,
    failure_handler: Option<Box<dyn Fn(String) + Send>>,
    fps: u32,
) {
    hestia_stream::thread_priority::raise_current("hestia-decode", hestia_stream::thread_priority::Role::Video);
    let mut picture = DecodedFrame::default();
    let mut logged_size = (0, 0);
    let mut decoder_generation = 0;
    // Set after every presented picture: the next loop turn drains immediately
    // instead of paying a whole poll tick. The codec usually has the next
    // picture ready by the time a buffer is released, and the Android 11
    // output timer (2-8 ms) would otherwise quantify every frame's latency.
    let mut follow_up = false;
    // Codec-internal backlog watch (see HELD_* constants): a decoder holding
    // pictures inside itself keeps its input buffers full, so the queue-age
    // watchdog only sees the backlog after tens of seconds. Codec latency
    // shows it within a few pictures of forming.
    let held_threshold_us =
        (HELD_FRAMETIME_BUDGET as u64 * 1_000_000 / u64::from(fps.max(1))).max(HELD_FLOOR.as_micros() as u64);
    let mut over_streak = 0u32;
    // Peak latency of the current over-threshold run, and the session's
    // largest peak from runs that self-recovered (see HELD_TAIL_MARGIN_*).
    let mut episode_peak_us = 0u64;
    let mut tail_peak_us = 0u64;
    let mut frames_since_flush = 0u64;
    let mut proved_fast = false;
    let mut ever_flushed = false;
    // When the learned tail was last lifted by a new spike (see
    // HELD_TAIL_DECAY): elapsed() is wall time, so a decoder that keeps
    // emitting decays its own bar even while it is held.
    let mut tail_peak_at: Option<Instant> = None;
    // Sustained-mean watch (see HELD_SUSTAINED_WINDOW): the rolling
    // codec-latency mean the learned tail cannot mask.
    let sustained_window = (HELD_SUSTAINED_WINDOW.as_micros() as u64 * u64::from(fps.max(1)))
        .div_ceil(1_000_000)
        .max(4) as usize;
    let mut sustained_ring = vec![0u64; sustained_window];
    let mut sustained_sum = 0u64;
    let mut sustained_valid = 0usize;
    let mut sustained_idx = 0usize;
    // In-flight cap watch (see IN_FLIGHT_* constants): counts the pictures
    // handed to the decoder whose output has not arrived. The held streak
    // can only judge pictures that come out, so a decoder that stops
    // emitting entirely is invisible to it; this counts what is in.
    let in_flight_cap = (IN_FLIGHT_BUDGET.as_micros() as u64 * u64::from(fps.max(1)))
        .div_ceil(1_000_000)
        .max(4) as usize;
    let mut stuck_checks = 0u32;
    let mut keyframe_fed_at: Option<Instant> = None;
    loop {
        let queue = shared.queue();
        let wait_for_input = |q: &mut Queue| q.frames.is_empty() && !q.closed && !q.output_ready;
        let poll = (queue.frames.is_empty() && queue.generation == decoder_generation)
            .then(|| {
                if follow_up {
                    Some(Duration::ZERO)
                } else {
                    decoder.output_poll_interval()
                }
            })
            .flatten();
        let mut queue = if let Some(interval) = poll {
            shared
                .ready
                .wait_timeout_while(queue, interval, wait_for_input)
                .unwrap_or_else(|e| e.into_inner())
                .0
        } else {
            shared
                .ready
                .wait_while(queue, wait_for_input)
                .unwrap_or_else(|e| e.into_inner())
        };
        // Cleared before collecting, so output that comes later wakes again.
        queue.output_ready = false;
        let (result, generation, input_number) = if let Some(QueuedFrame {
            frame,
            queued_at,
            generation,
        }) = queue.frames.pop_front()
        {
            let started = Instant::now();
            let queue_age = started.duration_since(queued_at);
            shared.stats.queue_wait.record(queue_age);
            if !queue.independent_frames && queue_age > queue.max_age {
                let (dropped, cause) = queue.flush_backlog();
                drop(queue);
                warn!(
                    "decoder {} ms behind: dropping {} frames for a keyframe",
                    queue_age.as_millis(),
                    dropped + 1
                );
                shared.dropped_backlog(dropped + 1);
                if let Some(r) = &requester {
                    r.request(cause);
                }
                continue;
            }
            let newer_waiting = !queue.frames.is_empty();
            drop(queue);
            decoder.set_newer_frame_waiting(newer_waiting);
            let timing = FrameTiming::new(&frame, queued_at, started);
            if frame.keyframe {
                // The in-flight check stands down while this picture is
                // decoding: its decode is legitimately slow.
                keyframe_fed_at = Some(Instant::now());
            }
            let result = if decoder_generation != generation {
                let restarted = decoder.restart();
                if !matches!(restarted, Ok(false)) {
                    shared.stats.resets.fetch_add(1, Ordering::Relaxed);
                }
                restarted.and_then(|_| {
                    decoder_generation = generation;
                    decoder.decode_timed(&frame, &mut picture, timing)
                })
            } else {
                decoder.decode_timed(&frame, &mut picture, timing)
            };
            (result, generation, Some(frame.frame_number))
        } else if queue.closed {
            break;
        } else if queue.generation == decoder_generation {
            drop(queue);
            (decoder.drain_output(&mut picture), decoder_generation, None)
        } else {
            continue;
        };

        follow_up = matches!(&result, Ok(Some(_)));
        if input_number.is_none() && matches!(&result, Ok(None)) && decoder.terminal_error().is_none() {
            continue;
        }
        let name = decoder.name();
        let mut current = shared.stats.decoder.lock().unwrap_or_else(|p| p.into_inner());
        if *current != name {
            info!("video decoder now: {name}");
            *current = name;
        }
        drop(current);
        let mut queue = shared.queue();
        if let Some(reason) = decoder.terminal_error() {
            let dropped = queue.invalidate();
            queue.closed = true;
            drop(queue);
            shared.stats.errors.fetch_add(1, Ordering::Relaxed);
            shared.stats.dropped.fetch_add(dropped, Ordering::Relaxed);
            if let Some(report) = &failure_handler {
                report(reason.to_owned());
            } else {
                warn!("video decoder stopped: {reason}");
            }
            return;
        }
        match &result {
            Ok(Some(_)) => queue.failing = false,
            Ok(None) => {}
            Err(_) => queue.failing = true,
        }
        if queue.generation != generation {
            // A newer keyframe may already be queued. Its generation owns recovery.
            drop(queue);
            if let Err(e) = &result {
                note_error(&shared.stats, input_number, e);
            }
            picture.discard_native();
            if input_number.is_some() {
                shared.dropped_backlog(1);
            }
            continue;
        }
        match result {
            Ok(Some(timing)) => {
                drop(queue);
                picture.frame_number = timing.frame_number;
                picture.received_at = timing.received_at;
                picture.decoded_at = Instant::now();
                picture.idr_requested_at = timing.idr_requested_at;
                picture.loss_detected_at = timing.loss_detected_at;
                let stats = &shared.stats;
                stats.recovery.record(timing.idr_requested_at, picture.decoded_at);
                if input_number.is_none() {
                    stats.idle_output.fetch_add(1, Ordering::Relaxed);
                }
                let decode_time = picture.decoded_at.duration_since(timing.decode_started_at);
                stats
                    .decode_time_us
                    .fetch_add(decode_time.as_micros() as u64, Ordering::Relaxed);
                stats
                    .codec_feed
                    .record(timing.codec_input_at.duration_since(timing.decode_started_at));
                stats
                    .codec
                    .record(timing.codec_output_at.duration_since(timing.codec_input_at));
                stats
                    .frame_conversion
                    .record(picture.decoded_at.duration_since(timing.codec_output_at));
                stats.decoded.fetch_add(1, Ordering::Relaxed);
                if picture.buffer.in_gpu_memory() {
                    stats.gpu_pictures.fetch_add(1, Ordering::Relaxed);
                } else {
                    stats.cpu_pictures.fetch_add(1, Ordering::Relaxed);
                    if shared.strict_gpu_only.load(Ordering::Relaxed) {
                        let reason = format!(
                            "Strict GPU-only is on, and the {} decoder copied a picture through CPU memory",
                            decoder.name()
                        );
                        let mut queue = shared.queue();
                        let dropped = queue.invalidate();
                        queue.closed = true;
                        drop(queue);
                        stats.dropped.fetch_add(dropped, Ordering::Relaxed);
                        picture.discard_native();
                        if let Some(report) = &failure_handler {
                            report(reason);
                        } else {
                            warn!("video decoder stopped: {reason}");
                        }
                        return;
                    }
                }
                if (picture.width, picture.height) != logged_size {
                    logged_size = (picture.width, picture.height);
                    info!("decoding {}x{}", picture.width, picture.height);
                }
                presenter.present(&mut picture);
                picture.discard_native();
                // Held-pipeline watch: a few consecutive pictures held this
                // long inside the codec mean the decoder has entered a held
                // state. Flush for a keyframe while the backlog is young
                // instead of waiting for the queue-age watchdog to feel it
                // through the codec's full input buffers. A decoder that
                // never ran fast is simply deep: it is judged once after
                // HELD_FIRST_JUDGMENT frames, then left alone until a fast
                // picture proves the codec can run fast again.
                let codec_us = timing.codec_output_at.duration_since(timing.codec_input_at).as_micros() as u64;
                frames_since_flush += 1;
                // A tail learned long ago stops protecting the session:
                // decay it every HELD_TAIL_DECAY of quiet so one startup
                // spike cannot keep the bar high indefinitely.
                if tail_peak_us > 0 && tail_peak_at.is_some_and(|at| at.elapsed() >= HELD_TAIL_DECAY) {
                    tail_peak_us /= 2;
                    tail_peak_at = Some(Instant::now());
                }
                let threshold_us = held_threshold_us.max(match tail_peak_us {
                    0 => 0,
                    _ => (tail_peak_us * HELD_TAIL_MARGIN_NUM / HELD_TAIL_MARGIN_DEN)
                        .min(HELD_CEILING.as_micros() as u64),
                });
                if codec_us < threshold_us {
                    proved_fast = true;
                    if over_streak > 0 {
                        // The run self-recovered: it was a catch-up burst,
                        // not a held pipeline, and its peak is this
                        // decoder's tail noise. Remember it — a new spike
                        // re-arms the decay timer.
                        if episode_peak_us > tail_peak_us {
                            tail_peak_us = episode_peak_us;
                            tail_peak_at = Some(Instant::now());
                        }
                        over_streak = 0;
                        episode_peak_us = 0;
                    }
                } else {
                    over_streak = over_streak.saturating_add(1);
                    episode_peak_us = episode_peak_us.max(codec_us);
                }
                let can_judge = !decoder.limits_in_flight()
                    && (proved_fast || (!ever_flushed && frames_since_flush >= HELD_FIRST_JUDGMENT));
                // Rolling mean over the last HELD_SUSTAINED_WINDOW of
                // pictures, this one included.
                if sustained_valid == sustained_window {
                    sustained_sum -= sustained_ring[sustained_idx];
                } else {
                    sustained_valid += 1;
                }
                sustained_ring[sustained_idx] = codec_us;
                sustained_sum += codec_us;
                sustained_idx = (sustained_idx + 1) % sustained_window;
                let sustained_mean_us = sustained_sum / sustained_valid.max(1) as u64;
                if std::env::var_os("HESTIA_HELD_DEBUG").is_some() {
                    let (inflight_dbg, qlen_dbg) = {
                        let q = shared.queue();
                        (decoder.in_flight(), q.frames.len())
                    };
                    eprintln!(
                        "HELD dbg: frame {} codec_us={codec_us} threshold={threshold_us} streak={over_streak} tail={tail_peak_us} fast={proved_fast} since_flush={frames_since_flush} can_judge={can_judge} inflight={inflight_dbg} qlen={qlen_dbg} sustained_mean={sustained_mean_us}",
                        picture.frame_number,
                    );
                }
                if can_judge && over_streak >= HELD_STREAK {
                    let (dropped, cause) = shared.queue().flush_backlog();
                    shared.dropped_backlog(dropped);
                    warn!(
                        "decoder holding {} ms of pictures: dropping {} frames for a keyframe",
                        codec_us as f64 / 1_000.0,
                        dropped
                    );
                    if let Some(r) = &requester {
                        r.request(cause);
                    }
                    over_streak = 0;
                    // The held run is discarded, not learned from: a hold
                    // that taught the threshold up would disable its own
                    // detection.
                    episode_peak_us = 0;
                    frames_since_flush = 0;
                    proved_fast = false;
                    ever_flushed = true;
                    // The window describes the pre-flush decoder: start it
                    // clean so its stale samples cannot re-trigger at once.
                    sustained_sum = 0;
                    sustained_valid = 0;
                    sustained_idx = 0;
                }
                // Sustained-mean backstop (see HELD_SUSTAINED_WINDOW): the
                // tail ratchet lifts only the per-picture bar, so a hold
                // that settles under it stays unjudged picture by picture.
                // The rolling mean ignores the learned tail: this long
                // above the base threshold is a hold at any bar. A streak
                // flush above cleared the window, so one picture cannot
                // trip both in the same turn.
                if can_judge && sustained_valid == sustained_window && sustained_mean_us > held_threshold_us {
                    let (dropped, cause) = shared.queue().flush_backlog();
                    shared.dropped_backlog(dropped);
                    warn!(
                        "decoder holding {} ms per picture on average for {} s: dropping {} frames for a keyframe",
                        sustained_mean_us as f64 / 1_000.0,
                        HELD_SUSTAINED_WINDOW.as_secs(),
                        dropped
                    );
                    if let Some(r) = &requester {
                        r.request(cause);
                    }
                    over_streak = 0;
                    episode_peak_us = 0;
                    frames_since_flush = 0;
                    proved_fast = false;
                    ever_flushed = true;
                    sustained_sum = 0;
                    sustained_valid = 0;
                    sustained_idx = 0;
                }
            }
            Ok(None) => {
                // Release the queue lock here as the other arms do: the
                // in-flight check below re-locks to invalidate on a trip,
                // and a held guard would deadlock that re-lock.
                drop(queue);
            }
            Err(e) => {
                let independent = queue.independent_frames;
                let dropped = if independent { 1 } else { queue.invalidate() };
                drop(queue);
                picture.discard_native();
                note_error(&shared.stats, input_number, &e);
                shared.stats.dropped.fetch_add(dropped, Ordering::Relaxed);
                if !independent && let Some(r) = &requester {
                    r.request(KeyframeCause::Error);
                }
            }
        }
        // In-flight cap: pictures in, no pictures out. Any output resets
        // the count — depth alone is not a stall; a deep-but-flowing
        // decoder keeps emitting and is left alone. Judgment follows the
        // held streak's startup and re-arm rules: a decoder that has never
        // run fast is simply deep and is not punished (a stall before its
        // first picture stays the input-exhaustion error's to catch).
        let in_flight = decoder.in_flight();
        let keyframe_grace = keyframe_fed_at.is_none_or(|at| at.elapsed() >= IN_FLIGHT_KEYFRAME_GRACE);
        if follow_up || in_flight < in_flight_cap || !keyframe_grace {
            stuck_checks = 0;
        } else {
            stuck_checks += 1;
        }
        if stuck_checks >= IN_FLIGHT_STUCK && (proved_fast || frames_since_flush >= HELD_FIRST_JUDGMENT) {
            let (dropped, cause) = shared.queue().flush_backlog();
            shared.dropped_backlog(dropped);
            warn!(
                "decoder holding {} in-flight pictures with no output: dropping {} frames for a keyframe",
                in_flight, dropped
            );
            if let Some(r) = &requester {
                r.request(cause);
            }
            stuck_checks = 0;
            over_streak = 0;
            episode_peak_us = 0;
            frames_since_flush = 0;
            proved_fast = false;
            ever_flushed = true;
            sustained_sum = 0;
            sustained_valid = 0;
            sustained_idx = 0;
        }
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn planes_and_rgba_are_cpu_copies_and_direct_video_stays_on_the_gpu() {
        assert!(FrameBuffer::Direct.in_gpu_memory());
        assert!(!FrameBuffer::Rgba(vec![0; 4]).in_gpu_memory());
        #[cfg(target_os = "linux")]
        {
            use crate::color::Colorimetry;
            use crate::native_picture::P010Picture;
            let p010 = P010Picture::copy_from_p010(
                &Arc::default(),
                (&[0; 8], &[0; 4]),
                (4, 4),
                2,
                2,
                Colorimetry::Bt2020Limited,
            );
            assert!(!FrameBuffer::Native(NativePicture::P010(p010.unwrap())).in_gpu_memory());
        }
    }
    use super::*;
    use hestia_stream::VideoCodec;
    use std::sync::mpsc;

    /// "Decodes" a frame into a 2x1 picture whose red channel is the frame
    /// number; fails on frames listed in `fail`.
    struct Fake {
        fail: Vec<u32>,
    }

    impl FrameDecoder for Fake {
        fn name(&self) -> &'static str {
            "fake"
        }
        fn supports(&self, f: VideoFormat) -> bool {
            f.codec == VideoCodec::H264
        }
        fn decode(&mut self, frame: &EncodedFrame, out: &mut DecodedFrame) -> Result<bool, String> {
            if self.fail.contains(&frame.frame_number) {
                return Err("corrupt".into());
            }
            out.reshape(2, 1)[0] = frame.frame_number as u8;
            Ok(true)
        }
    }

    fn frame(n: u32, keyframe: bool) -> EncodedFrame {
        EncodedFrame {
            frame_number: n,
            keyframe,
            data: vec![0, 0, 0, 1].into(),
            received_at: Instant::now(),
            idr_requested_at: None,
            loss_detected_at: None,
            host_latency: None,
        }
    }

    const H264: VideoFormat = VideoFormat {
        codec: VideoCodec::H264,
        ten_bit: false,
        yuv444: false,
    };

    /// Waits until `n` pictures have been presented, or fails: a test must
    /// not submit a batch longer than the queue the worker drains, or the
    /// queue-depth watchdog trips and the test measures the wrong thing.
    fn wait_for_presented(shown: &Mutex<Vec<u32>>, n: usize) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let len = shown.lock().unwrap().len();
            if len >= n {
                return;
            }
            assert!(Instant::now() < deadline, "only {len} pictures presented, wanted {n}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn collects_delayed_output_without_another_input_frame() {
        #[derive(Default)]
        struct Delayed(Option<FrameTiming>);

        impl FrameDecoder for Delayed {
            fn name(&self) -> &'static str {
                "delayed"
            }
            fn supports(&self, _: VideoFormat) -> bool {
                true
            }
            fn decode(&mut self, _: &EncodedFrame, _: &mut DecodedFrame) -> Result<bool, String> {
                unreachable!("the worker uses the timed API")
            }
            fn decode_timed(
                &mut self,
                _: &EncodedFrame,
                _: &mut DecodedFrame,
                timing: FrameTiming,
            ) -> Result<Option<FrameTiming>, String> {
                self.0 = Some(timing);
                Ok(None)
            }
            fn output_poll_interval(&self) -> Option<Duration> {
                self.0.map(|_| Duration::from_millis(1))
            }
            fn drain_output(&mut self, out: &mut DecodedFrame) -> Result<Option<FrameTiming>, String> {
                out.reshape(2, 1);
                Ok(self.0.take().map(|mut timing| {
                    timing.codec_output_at = Instant::now();
                    timing
                }))
            }
        }

        let (presented, pictures) = mpsc::channel();
        let mut sink = DecodingSink::new(
            Box::new(Delayed::default()),
            Box::new(move |frame: &DecodedFrame| {
                presented
                    .send((frame.frame_number, frame.idr_requested_at, frame.loss_detected_at))
                    .unwrap()
            }),
        );
        let stats = sink.stats();
        // At 1 fps the backlog limit (8 frames, 8 s) outlasts the wait
        // below, so a busy runner that starts the decode thread late
        // doesn't flush the frame for a keyframe.
        sink.setup(H264, 2, 1, 1).unwrap();
        let mut keyframe = frame(17, true);
        let requested = Instant::now();
        let loss = requested - Duration::from_millis(80);
        keyframe.idr_requested_at = Some(requested);
        keyframe.loss_detected_at = Some(loss);
        assert_eq!(sink.submit(keyframe), SubmitResult::Ok);
        assert_eq!(
            pictures.recv_timeout(Duration::from_secs(2)).unwrap(),
            (17, Some(requested), Some(loss))
        );
        sink.cleanup();
        assert_eq!(stats.decoded.load(Ordering::Relaxed), 1);
        assert_eq!(stats.idle_output.load(Ordering::Relaxed), 1);
    }

    /// The poll interval alone would leave the picture for 10 s.
    #[test]
    fn collects_output_as_soon_as_the_decoder_wakes_it() {
        struct Waking {
            waker: Option<OutputWaker>,
            output: Arc<Mutex<Option<FrameTiming>>>,
        }

        impl FrameDecoder for Waking {
            fn name(&self) -> &'static str {
                "waking"
            }
            fn supports(&self, _: VideoFormat) -> bool {
                true
            }
            fn decode(&mut self, _: &EncodedFrame, _: &mut DecodedFrame) -> Result<bool, String> {
                unreachable!("the worker uses the timed API")
            }
            fn attach_output_waker(&mut self, waker: OutputWaker) {
                self.waker = Some(waker);
            }
            fn decode_timed(
                &mut self,
                _: &EncodedFrame,
                _: &mut DecodedFrame,
                timing: FrameTiming,
            ) -> Result<Option<FrameTiming>, String> {
                let (waker, output) = (self.waker.clone().unwrap(), self.output.clone());
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(20));
                    *output.lock().unwrap() = Some(timing);
                    waker();
                });
                Ok(None)
            }
            fn output_poll_interval(&self) -> Option<Duration> {
                Some(Duration::from_secs(10))
            }
            fn drain_output(&mut self, out: &mut DecodedFrame) -> Result<Option<FrameTiming>, String> {
                out.reshape(1, 1);
                Ok(self.output.lock().unwrap().take())
            }
        }

        let (presented, pictures) = mpsc::channel();
        let mut sink = DecodingSink::new(
            Box::new(Waking {
                waker: None,
                output: Arc::default(),
            }),
            Box::new(move |f: &DecodedFrame| presented.send(f.frame_number).unwrap()),
        );
        sink.setup(H264, 1, 1, 1).unwrap();
        for n in 1..=2 {
            sink.submit(frame(n, true));
            assert_eq!(pictures.recv_timeout(Duration::from_secs(2)), Ok(n));
        }
        sink.cleanup();
    }

    #[test]
    fn tells_the_decoder_when_a_newer_frame_is_waiting() {
        /// Holds the first frame until told to go, then records the flag
        /// it was given for each frame.
        struct Gated {
            go: mpsc::Receiver<()>,
            waiting: bool,
            seen: Arc<Mutex<Vec<(u32, bool)>>>,
        }

        impl FrameDecoder for Gated {
            fn name(&self) -> &'static str {
                "gated"
            }
            fn supports(&self, _: VideoFormat) -> bool {
                true
            }
            fn set_newer_frame_waiting(&mut self, waiting: bool) {
                self.waiting = waiting;
            }
            fn decode(&mut self, frame: &EncodedFrame, out: &mut DecodedFrame) -> Result<bool, String> {
                if frame.frame_number == 1 {
                    self.go.recv_timeout(Duration::from_secs(2)).unwrap();
                }
                self.seen.lock().unwrap().push((frame.frame_number, self.waiting));
                out.reshape(1, 1);
                Ok(true)
            }
        }

        let (go, gate) = mpsc::channel();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (presented, pictures) = mpsc::channel();
        let mut sink = DecodingSink::new(
            Box::new(Gated {
                go: gate,
                waiting: false,
                seen: seen.clone(),
            }),
            Box::new(move |f: &DecodedFrame| presented.send(f.frame_number).unwrap()),
        );
        sink.setup(H264, 1, 1, 60).unwrap();
        sink.submit(frame(1, true));
        // Frame 1 is held in the decoder; queue two behind it.
        sink.submit(frame(2, false));
        sink.submit(frame(3, false));
        go.send(()).unwrap();
        for _ in 0..3 {
            pictures.recv_timeout(Duration::from_secs(2)).unwrap();
        }
        sink.cleanup();
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.iter().map(|(n, _)| *n).collect::<Vec<_>>(), [1, 2, 3]);
        // Frame 2 was decoded with frame 3 still queued; frame 3 had nothing behind it.
        assert_eq!(seen[1], (2, true));
        assert_eq!(seen[2], (3, false));
    }

    #[test]
    fn decodes_and_recovers_from_errors() {
        let shown = Arc::new(Mutex::new(Vec::new()));
        let (requested, request) = mpsc::channel();
        let s = shown.clone();
        let mut sink = DecodingSink::new(
            Box::new(Fake { fail: vec![3] }),
            Box::new(move |f: &DecodedFrame| s.lock().unwrap().push(f.rgba().unwrap()[0] as u32)),
        );
        sink.attach_keyframe_requester(KeyframeRequester::new(move |cause| {
            requested.send(cause).unwrap();
        }));
        sink.setup(H264, 1280, 720, 60).unwrap();

        // P-frame before the first keyframe is dropped.
        assert_eq!(sink.submit(frame(1, false)), SubmitResult::Ok);
        sink.submit(frame(2, true));
        sink.submit(frame(3, false));
        assert_eq!(
            request.recv_timeout(Duration::from_secs(1)).unwrap(),
            KeyframeCause::Error
        );
        for n in 4..=6 {
            sink.submit(frame(n, false));
        }
        sink.submit(frame(7, true));
        sink.submit(frame(8, false));
        sink.cleanup();

        // 3 fails → 4..6 are dropped until keyframe 7.
        assert_eq!(*shown.lock().unwrap(), vec![2, 7, 8]);
        assert!(request.try_recv().is_err());
        let stats = sink.stats();
        assert_eq!(stats.errors.load(Ordering::Relaxed), 1);
        assert_eq!(stats.decoded.load(Ordering::Relaxed), 3);
        assert_eq!(stats.dropped.load(Ordering::Relaxed), 4);
    }

    /// A burst that fits in the queue is decoded in order without requesting a keyframe.
    #[test]
    fn bursts_are_decoded_through() {
        let shown = Arc::new(Mutex::new(Vec::new()));
        let (requested, request) = mpsc::channel();
        let s = shown.clone();
        let mut sink = DecodingSink::new(
            Box::new(Fake { fail: vec![] }),
            Box::new(move |f: &DecodedFrame| s.lock().unwrap().push(f.rgba().unwrap()[0] as u32)),
        );
        sink.attach_keyframe_requester(KeyframeRequester::new(move |cause| {
            requested.send(cause).unwrap();
        }));
        sink.setup(H264, 1280, 720, 60).unwrap();
        // Hold the first presentation while queuing the rest. This test checks
        // queue depth, so scheduler delays should never age out the frames.
        let hold_output = shown.lock().unwrap();
        sink.shared.queue().max_age = Duration::MAX;
        assert_eq!(sink.submit(frame(1, true)), SubmitResult::Ok);
        for n in 2..=20 {
            assert_eq!(sink.submit(frame(n, false)), SubmitResult::Ok);
        }
        drop(hold_output);
        sink.cleanup();
        assert_eq!(*shown.lock().unwrap(), (1..=20).collect::<Vec<_>>());
        assert!(request.try_recv().is_err(), "no keyframe needed");
        assert_eq!(sink.stats().dropped.load(Ordering::Relaxed), 0);
    }

    /// Reports a fixed 150 ms codec latency on pictures from `slow_from`
    /// on, like a decoder holding frames inside itself.
    struct Held {
        slow_from: u32,
        limits_in_flight: bool,
    }

    impl FrameDecoder for Held {
        fn name(&self) -> &'static str {
            "held"
        }
        fn supports(&self, _: VideoFormat) -> bool {
            true
        }
        fn decode(&mut self, _: &EncodedFrame, _: &mut DecodedFrame) -> Result<bool, String> {
            unreachable!("the worker uses the timed API")
        }
        fn decode_timed(
            &mut self,
            frame: &EncodedFrame,
            out: &mut DecodedFrame,
            mut timing: FrameTiming,
        ) -> Result<Option<FrameTiming>, String> {
            out.reshape(2, 1)[0] = frame.frame_number as u8;
            if frame.frame_number >= self.slow_from {
                timing.codec_output_at = timing.codec_input_at + Duration::from_millis(150);
            }
            Ok(Some(timing))
        }
        fn limits_in_flight(&self) -> bool {
            self.limits_in_flight
        }
    }

    /// Reports a fixed 150 ms codec latency on the listed frames only,
    /// like a decoder holding a few pictures of a burst inside itself.
    struct Bursts {
        slow: Vec<u32>,
    }

    impl FrameDecoder for Bursts {
        fn name(&self) -> &'static str {
            "bursts"
        }
        fn supports(&self, _: VideoFormat) -> bool {
            true
        }
        fn decode(&mut self, _: &EncodedFrame, _: &mut DecodedFrame) -> Result<bool, String> {
            unreachable!("the worker uses the timed API")
        }
        fn decode_timed(
            &mut self,
            frame: &EncodedFrame,
            out: &mut DecodedFrame,
            mut timing: FrameTiming,
        ) -> Result<Option<FrameTiming>, String> {
            out.reshape(2, 1)[0] = frame.frame_number as u8;
            if self.slow.contains(&frame.frame_number) {
                timing.codec_output_at = timing.codec_input_at + Duration::from_millis(150);
            }
            Ok(Some(timing))
        }
    }

    /// A healthy decoder with a noisy tail: frames in `noisy` are held
    /// `noisy_ms` (catch-up after a delivery clump), frames in `slow`
    /// are held 150 ms (a genuine hold), the rest run fast.
    struct Noisy {
        noisy: Vec<u32>,
        noisy_ms: u64,
        slow: Vec<u32>,
    }

    impl FrameDecoder for Noisy {
        fn name(&self) -> &'static str {
            "noisy"
        }
        fn supports(&self, _: VideoFormat) -> bool {
            true
        }
        fn decode(&mut self, _: &EncodedFrame, _: &mut DecodedFrame) -> Result<bool, String> {
            unreachable!("the worker uses the timed API")
        }
        fn decode_timed(
            &mut self,
            frame: &EncodedFrame,
            out: &mut DecodedFrame,
            mut timing: FrameTiming,
        ) -> Result<Option<FrameTiming>, String> {
            out.reshape(2, 1)[0] = frame.frame_number as u8;
            if self.slow.contains(&frame.frame_number) {
                timing.codec_output_at = timing.codec_input_at + Duration::from_millis(150);
            } else if self.noisy.contains(&frame.frame_number) {
                timing.codec_output_at = timing.codec_input_at + Duration::from_millis(self.noisy_ms);
            }
            Ok(Some(timing))
        }
    }

    /// Emits fast pictures until `stall_from`, then swallows every
    /// picture without emitting it: a total stall, which the held streak
    /// cannot see because it only judges pictures that come out.
    struct Stalling {
        stall_from: u32,
        fed: u64,
        flushed: bool,
    }

    impl FrameDecoder for Stalling {
        fn name(&self) -> &'static str {
            "stalling"
        }
        fn supports(&self, _: VideoFormat) -> bool {
            true
        }
        fn decode(&mut self, _: &EncodedFrame, _: &mut DecodedFrame) -> Result<bool, String> {
            unreachable!("the worker uses the timed API")
        }
        fn decode_timed(
            &mut self,
            frame: &EncodedFrame,
            out: &mut DecodedFrame,
            timing: FrameTiming,
        ) -> Result<Option<FrameTiming>, String> {
            if frame.frame_number >= self.stall_from && !self.flushed {
                // Swallowed: fed, never emitted. The sleep paces the loop
                // so the wall-clock keyframe grace elapses while frames
                // pile up inside.
                self.fed += 1;
                std::thread::sleep(Duration::from_millis(10));
                return Ok(None);
            }
            out.reshape(2, 1)[0] = frame.frame_number as u8;
            Ok(Some(timing))
        }
        fn reset(&mut self) -> Result<(), String> {
            self.fed = 0;
            self.flushed = true;
            Ok(())
        }
        fn in_flight(&self) -> usize {
            self.fed as usize
        }
    }

    /// Holds `depth` pictures in flight at all times but emits every
    /// picture it is fed: deep, never stalled.
    struct DeepFlow {
        depth: usize,
    }

    impl FrameDecoder for DeepFlow {
        fn name(&self) -> &'static str {
            "deep-flow"
        }
        fn supports(&self, _: VideoFormat) -> bool {
            true
        }
        fn decode(&mut self, _: &EncodedFrame, _: &mut DecodedFrame) -> Result<bool, String> {
            unreachable!("the worker uses the timed API")
        }
        fn decode_timed(
            &mut self,
            frame: &EncodedFrame,
            out: &mut DecodedFrame,
            timing: FrameTiming,
        ) -> Result<Option<FrameTiming>, String> {
            out.reshape(2, 1)[0] = frame.frame_number as u8;
            Ok(Some(timing))
        }
        fn in_flight(&self) -> usize {
            self.depth
        }
    }

    /// Codec latency is a function of the picture number: pictures in
    /// `slow` run `slow_ms`, pictures in `sustained` run `sustained_ms`,
    /// everything else is fast. The latencies are fabricated on the timing
    /// stamps, so the test measures the watch logic, not the clock.
    struct SustainedHold {
        slow: Vec<u32>,
        slow_ms: u64,
        sustained: Vec<u32>,
        sustained_ms: u64,
    }

    impl FrameDecoder for SustainedHold {
        fn name(&self) -> &'static str {
            "sustained-hold"
        }
        fn supports(&self, _: VideoFormat) -> bool {
            true
        }
        fn decode(&mut self, _: &EncodedFrame, _: &mut DecodedFrame) -> Result<bool, String> {
            unreachable!("the worker uses the timed API")
        }
        fn decode_timed(
            &mut self,
            frame: &EncodedFrame,
            out: &mut DecodedFrame,
            mut timing: FrameTiming,
        ) -> Result<Option<FrameTiming>, String> {
            out.reshape(2, 1)[0] = frame.frame_number as u8;
            if self.slow.contains(&frame.frame_number) {
                timing.codec_output_at = timing.codec_input_at + Duration::from_millis(self.slow_ms);
            } else if self.sustained.contains(&frame.frame_number) {
                timing.codec_output_at = timing.codec_input_at + Duration::from_millis(self.sustained_ms);
            }
            Ok(Some(timing))
        }
    }

    /// A decoder that stops emitting entirely is invisible to the held
    /// streak — there are no pictures to judge — so the in-flight cap
    /// flushes it on the count alone, and the recovery keyframe decodes
    /// after a reset.
    #[test]
    fn an_unemitting_decoder_is_flushed_by_the_in_flight_cap() {
        let shown = Arc::new(Mutex::new(Vec::new()));
        let (requested, request) = mpsc::channel();
        let s = shown.clone();
        let mut sink = DecodingSink::new(
            Box::new(Stalling {
                stall_from: 31,
                fed: 0,
                flushed: false,
            }),
            Box::new(move |f: &DecodedFrame| s.lock().unwrap().push(f.rgba().unwrap()[0] as u32)),
        );
        sink.attach_keyframe_requester(KeyframeRequester::new(move |_| {
            requested.send(()).unwrap();
        }));
        sink.setup(H264, 2, 1, 60).unwrap();

        // 30 fast pictures prove the codec can run fast.
        sink.submit(frame(1, true));
        for n in 2..=30 {
            sink.submit(frame(n, false));
        }
        wait_for_presented(&shown, 30);
        // Let the keyframe grace elapse so the batch below is judged on
        // its count alone.
        std::thread::sleep(Duration::from_millis(300));
        // From 31 on every picture is swallowed. The cap is 6 pictures
        // (100 ms of video at 60 fps); three checks with no output flush
        // it — with no fifth slow picture ever arriving, which is exactly
        // the case the streak cannot see. The trip lands on picture 38
        // (six in flight, then three checks); pictures 39..=45 are still
        // queued and are dropped with it.
        for n in 31..=45 {
            sink.submit(frame(n, false));
        }
        request.recv_timeout(Duration::from_secs(2)).unwrap();
        // Deltas shown while waiting for the keyframe are skipped.
        for n in 46..=60 {
            sink.submit(frame(n, false));
        }
        sink.submit(frame(61, true));
        wait_for_presented(&shown, 31);
        sink.cleanup();

        assert_eq!(*shown.lock().unwrap(), (1..=30).chain([61]).collect::<Vec<_>>());
        assert!(request.try_recv().is_err(), "the flush asked for one keyframe");
        let stats = sink.stats();
        assert_eq!(stats.decoded.load(Ordering::Relaxed), 31);
        // 7 queued pictures dropped by the flush, 15 skipped for the keyframe.
        assert_eq!(stats.dropped.load(Ordering::Relaxed), 22);
    }

    /// Depth alone is not a stall: a decoder holding more pictures than
    /// the cap allows but emitting every one of them is never flushed.
    #[test]
    fn a_deep_but_flowing_decoder_is_not_flushed() {
        let shown = Arc::new(Mutex::new(Vec::new()));
        let (requested, request) = mpsc::channel();
        let s = shown.clone();
        let mut sink = DecodingSink::new(
            Box::new(DeepFlow { depth: 12 }),
            Box::new(move |f: &DecodedFrame| s.lock().unwrap().push(f.rgba().unwrap()[0] as u32)),
        );
        sink.attach_keyframe_requester(KeyframeRequester::new(move |_| {
            requested.send(()).unwrap();
        }));
        sink.setup(H264, 2, 1, 60).unwrap();

        // Fed in batches below QUEUE_DEPTH: one batch longer than the queue
        // would trip the depth watchdog and drop pictures this test means
        // to decode (see wait_for_presented).
        sink.submit(frame(1, true));
        for n in 2..=21 {
            sink.submit(frame(n, false));
        }
        wait_for_presented(&shown, 21);
        for n in 22..=60 {
            sink.submit(frame(n, false));
        }
        wait_for_presented(&shown, 60);
        sink.cleanup();

        assert_eq!(*shown.lock().unwrap(), (1..=60).collect::<Vec<_>>());
        assert!(request.try_recv().is_err(), "a flowing decoder is never flushed");
        assert_eq!(sink.stats().dropped.load(Ordering::Relaxed), 0);
    }

    /// A decoder holding pictures inside itself is flushed for a keyframe
    /// after a short streak of held pictures, without waiting for the
    /// queue-age watchdog; the recovery keyframe decodes after a reset.
    #[test]
    fn a_held_decoder_pipeline_flushes_for_a_keyframe() {
        let shown = Arc::new(Mutex::new(Vec::new()));
        let (requested, request) = mpsc::channel();
        let s = shown.clone();
        let mut sink = DecodingSink::new(
            Box::new(Held {
                slow_from: 31,
                limits_in_flight: false,
            }),
            Box::new(move |f: &DecodedFrame| s.lock().unwrap().push(f.rgba().unwrap()[0] as u32)),
        );
        sink.attach_keyframe_requester(KeyframeRequester::new(move |cause| {
            requested.send(cause).unwrap();
        }));
        sink.setup(H264, 2, 1, 60).unwrap();

        // 30 fast pictures show the codec can run fast; every picture from
        // 31 on is held 150 ms inside it. Five held pictures in a row
        // trigger the flush at picture 35, with no window to fill. The
        // batch stays under the queue depth, so the worker drains it all
        // before the trigger and the drop count below is exact.
        sink.submit(frame(1, true));
        for n in 2..=35 {
            sink.submit(frame(n, false));
        }
        assert_eq!(
            request.recv_timeout(Duration::from_secs(2)).unwrap(),
            KeyframeCause::Backlog
        );
        // Frames skipped while waiting for the recovery keyframe.
        for n in 36..=125 {
            sink.submit(frame(n, false));
        }
        sink.submit(frame(126, true));
        sink.cleanup();

        assert_eq!(*shown.lock().unwrap(), (1..=35).chain([126]).collect::<Vec<_>>());
        assert!(request.try_recv().is_err(), "the flush asked for one keyframe");
        let stats = sink.stats();
        assert_eq!(stats.decoded.load(Ordering::Relaxed), 36);
        assert_eq!(stats.dropped.load(Ordering::Relaxed), 90);
    }

    /// A dropped queue alone doesn't make a healthy decoder start over; an
    /// error does. The report counts only the second.
    #[test]
    fn only_a_failed_decoder_starts_over() {
        struct Recovers {
            failed: bool,
            log: mpsc::Sender<(u32, bool)>,
            reset: bool,
        }
        impl FrameDecoder for Recovers {
            fn name(&self) -> &'static str {
                "recovers"
            }
            fn supports(&self, _: VideoFormat) -> bool {
                true
            }
            fn reset(&mut self) -> Result<(), String> {
                (self.failed, self.reset) = (false, true);
                Ok(())
            }
            fn restart(&mut self) -> Result<bool, String> {
                if self.failed {
                    self.reset()?;
                }
                Ok(self.reset)
            }
            fn decode(&mut self, frame: &EncodedFrame, out: &mut DecodedFrame) -> Result<bool, String> {
                self.log
                    .send((frame.frame_number, std::mem::take(&mut self.reset)))
                    .unwrap();
                self.failed = frame.frame_number == 3;
                out.reshape(1, 1);
                if self.failed { Err("broken".into()) } else { Ok(true) }
            }
        }
        let (log, fed) = mpsc::channel();
        let decoder = Recovers {
            failed: false,
            log,
            reset: false,
        };
        let mut sink = DecodingSink::new(Box::new(decoder), Box::new(|_: &DecodedFrame| {}));
        sink.setup(H264, 1280, 720, 60).unwrap();
        let wait = Duration::from_secs(2);
        sink.submit(frame(1, true));
        assert_eq!(fed.recv_timeout(wait).unwrap(), (1, false));
        // Only late.
        sink.shared.queue().flush_backlog();
        sink.submit(frame(2, true));
        assert_eq!(fed.recv_timeout(wait).unwrap(), (2, false));
        // Failed.
        sink.submit(frame(3, false));
        assert_eq!(fed.recv_timeout(wait).unwrap(), (3, false));
        let deadline = Instant::now() + wait;
        while !sink.shared.queue().failing && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        sink.submit(frame(4, true));
        assert_eq!(fed.recv_timeout(wait).unwrap(), (4, true));
        sink.cleanup();
        assert_eq!(sink.stats().resets.load(Ordering::Relaxed), 1);
    }

    /// A decoder that limits what it holds is only slow, not holding: its
    /// backlog is in the queue, and the queue's age is what asks for a
    /// keyframe. Neither the streak nor the 4 s mean (240 pictures) may.
    #[test]
    fn a_slow_decoder_that_limits_its_pictures_is_not_flushed() {
        let shown = Arc::new(Mutex::new(Vec::new()));
        let (requested, request) = mpsc::channel();
        let s = shown.clone();
        let mut sink = DecodingSink::new(
            Box::new(Held {
                slow_from: 31,
                limits_in_flight: true,
            }),
            Box::new(move |f: &DecodedFrame| s.lock().unwrap().push(f.rgba().unwrap()[0])),
        );
        sink.attach_keyframe_requester(KeyframeRequester::new(move |cause| {
            requested.send(cause).unwrap();
        }));
        sink.setup(H264, 2, 1, 60).unwrap();
        for n in 1..=300 {
            sink.submit(frame(n, n == 1));
            // Batches below the queue's depth.
            if n % 30 == 0 {
                let deadline = Instant::now() + Duration::from_secs(2);
                while shown.lock().unwrap().len() < n as usize && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }
        sink.cleanup();
        assert_eq!(shown.lock().unwrap().len(), 300);
        assert!(request.try_recv().is_err(), "nothing to flush");
        assert_eq!(sink.stats().dropped.load(Ordering::Relaxed), 0);
    }

    /// A decoder whose pipeline is simply deep — every picture held the
    /// same amount, none ever fast — is flushed once for a keyframe and
    /// then left alone: it proves no faster pace, and another keyframe
    /// would only cost bitrate.
    #[test]
    fn a_deep_pipeline_decoder_is_flushed_once_then_left_alone() {
        let shown = Arc::new(Mutex::new(Vec::new()));
        let (requested, request) = mpsc::channel();
        let s = shown.clone();
        let mut sink = DecodingSink::new(
            Box::new(Held {
                slow_from: 0,
                limits_in_flight: false,
            }),
            Box::new(move |f: &DecodedFrame| s.lock().unwrap().push(f.rgba().unwrap()[0] as u32)),
        );
        sink.attach_keyframe_requester(KeyframeRequester::new(move |_| {
            requested.send(()).unwrap();
        }));
        sink.setup(H264, 2, 1, 60).unwrap();

        // Every picture is held from the start: nothing proves a faster
        // pace, so the first (and only) judgment waits out
        // HELD_FIRST_JUDGMENT pictures. The batches stay under the queue
        // depth, with a wait between them so the worker drains each one.
        sink.submit(frame(1, true));
        for n in 2..=35 {
            sink.submit(frame(n, false));
        }
        wait_for_presented(&shown, 35);
        for n in 36..=70 {
            sink.submit(frame(n, false));
        }
        wait_for_presented(&shown, 70);
        for n in 71..=90 {
            sink.submit(frame(n, false));
        }
        request.recv_timeout(Duration::from_secs(2)).unwrap();
        // The recovery keyframe and more held pictures: the held streak
        // builds again, but nothing proves a faster pace, so there is no
        // second flush.
        sink.submit(frame(91, true));
        for n in 92..=126 {
            sink.submit(frame(n, false));
        }
        wait_for_presented(&shown, 126);
        for n in 127..=161 {
            sink.submit(frame(n, false));
        }
        wait_for_presented(&shown, 161);
        for n in 162..=200 {
            sink.submit(frame(n, false));
        }
        sink.cleanup();

        assert_eq!(*shown.lock().unwrap(), (1..=200).collect::<Vec<_>>());
        assert!(request.try_recv().is_err(), "one keyframe per stream is enough");
        let stats = sink.stats();
        assert_eq!(stats.decoded.load(Ordering::Relaxed), 200);
        assert_eq!(stats.dropped.load(Ordering::Relaxed), 0);
    }

    /// One or two held pictures between fast ones are a burst, not a held
    /// pipeline: decoded through without a keyframe.
    #[test]
    fn short_held_bursts_are_decoded_through() {
        let shown = Arc::new(Mutex::new(Vec::new()));
        let (requested, request) = mpsc::channel();
        let s = shown.clone();
        let mut sink = DecodingSink::new(
            Box::new(Bursts {
                slow: vec![21, 31, 22, 32],
            }),
            Box::new(move |f: &DecodedFrame| s.lock().unwrap().push(f.rgba().unwrap()[0] as u32)),
        );
        sink.attach_keyframe_requester(KeyframeRequester::new(move |_| {
            requested.send(()).unwrap();
        }));
        sink.setup(H264, 2, 1, 60).unwrap();
        // One batch under the queue depth: the worker drains it without
        // the queue-depth watchdog ever tripping.
        sink.submit(frame(1, true));
        for n in 2..=40 {
            sink.submit(frame(n, false));
        }
        sink.cleanup();
        assert_eq!(*shown.lock().unwrap(), (1..=40).collect::<Vec<_>>());
        assert!(request.try_recv().is_err(), "a burst is not a held pipeline");
        assert_eq!(sink.stats().dropped.load(Ordering::Relaxed), 0);
    }

    /// The healthy tail is noise, not a held pipeline: once a self-
    /// recovered burst has lifted the threshold above it, identical
    /// bursts pass through untouched, while a genuine hold — which can
    /// never lift its own bar — still flushes.
    #[test]
    fn a_learned_threshold_sits_above_the_healthy_tail() {
        let shown = Arc::new(Mutex::new(Vec::new()));
        let (requested, request) = mpsc::channel();
        let s = shown.clone();
        let mut sink = DecodingSink::new(
            Box::new(Noisy {
                noisy: (6..=11).chain(20..=25).chain(34..=39).collect(),
                noisy_ms: 60,
                slow: (44..=48).collect(),
            }),
            Box::new(move |f: &DecodedFrame| s.lock().unwrap().push(f.rgba().unwrap()[0] as u32)),
        );
        sink.attach_keyframe_requester(KeyframeRequester::new(move |_| {
            requested.send(()).unwrap();
        }));
        sink.setup(H264, 2, 1, 60).unwrap();

        // Five 60 ms pictures in a row cross the 50 ms base threshold:
        // the first burst flushes once — the tail is not learned from
        // before it is seen.
        sink.submit(frame(1, true));
        for n in 2..=10 {
            sink.submit(frame(n, false));
        }
        request.recv_timeout(Duration::from_secs(2)).unwrap();
        wait_for_presented(&shown, 10);
        // The recovery keyframe is itself one slow picture; the next fast
        // picture ends the run, and its 60 ms peak lifts the threshold to
        // 75 ms (5/4 of the peak, under the 100 ms ceiling).
        sink.submit(frame(11, true));
        for n in 12..=19 {
            sink.submit(frame(n, false));
        }
        wait_for_presented(&shown, 19);
        // Two identical 60 ms bursts stay under the learned threshold:
        // with the fixed 50 ms threshold each would have flushed.
        for n in 20..=25 {
            sink.submit(frame(n, false));
        }
        wait_for_presented(&shown, 25);
        for n in 26..=39 {
            sink.submit(frame(n, false));
        }
        wait_for_presented(&shown, 39);
        assert!(
            request.try_recv().is_err(),
            "catch-up bursts pass the learned threshold"
        );
        // A genuine hold sits far above any learned bar and still flushes.
        for n in 40..=48 {
            sink.submit(frame(n, false));
        }
        request.recv_timeout(Duration::from_secs(2)).unwrap();
        sink.submit(frame(49, true));
        wait_for_presented(&shown, 49);
        sink.cleanup();

        assert_eq!(*shown.lock().unwrap(), (1..=49).collect::<Vec<_>>());
        assert!(request.try_recv().is_err(), "one flush per genuine hold");
        assert_eq!(sink.stats().dropped.load(Ordering::Relaxed), 0);
    }

    /// The Gitrebase7 masking: a spike lifts the per-picture bar to the
    /// ceiling, then a hold settles just under it — the streak stays
    /// silent picture by picture, but the rolling mean sits far above the
    /// base threshold and flushes anyway.
    #[test]
    fn a_sustained_hold_under_the_learned_ceiling_is_still_flushed() {
        let shown = Arc::new(Mutex::new(Vec::new()));
        let (requested, request) = mpsc::channel();
        let s = shown.clone();
        let mut sink = DecodingSink::new(
            Box::new(SustainedHold {
                slow: (11..=13).collect(),
                slow_ms: 90,
                sustained: (15..=240).collect(),
                sustained_ms: 95,
            }),
            Box::new(move |f: &DecodedFrame| s.lock().unwrap().push(f.rgba().unwrap()[0] as u32)),
        );
        sink.attach_keyframe_requester(KeyframeRequester::new(move |_| {
            requested.send(()).unwrap();
        }));
        sink.setup(H264, 2, 1, 60).unwrap();

        // Ten fast pictures prove the codec can run fast.
        sink.submit(frame(1, true));
        for n in 2..=10 {
            sink.submit(frame(n, false));
        }
        wait_for_presented(&shown, 10);
        // A three-picture 90 ms spike self-recovers: its peak lifts the
        // per-picture bar to the 100 ms ceiling (90 × 5/4 = 112.5, capped).
        for n in 11..=14 {
            sink.submit(frame(n, false));
        }
        wait_for_presented(&shown, 14);
        assert!(
            request.try_recv().is_err(),
            "a three-picture spike is not a held pipeline"
        );
        // 95 ms sustained: under the 100 ms per-picture bar, so the streak
        // never builds — but the window (240 pictures at 60 fps) fills on
        // picture 240 with a mean far above the 50 ms base. Batches stay
        // under the queue depth so the worker drains each one.
        for (batch, presented) in [
            (15..=54, 54),
            (55..=94, 94),
            (95..=134, 134),
            (135..=174, 174),
            (175..=214, 214),
            (215..=240, 240),
        ] {
            for n in batch {
                sink.submit(frame(n, false));
            }
            wait_for_presented(&shown, presented);
        }
        request.recv_timeout(Duration::from_secs(2)).unwrap();
        // The recovery keyframe decodes after a reset.
        sink.submit(frame(241, true));
        wait_for_presented(&shown, 241);
        sink.cleanup();

        assert_eq!(*shown.lock().unwrap(), (1..=240).chain([241]).collect::<Vec<_>>());
        assert!(request.try_recv().is_err(), "the flush asked for one keyframe");
        let stats = sink.stats();
        assert_eq!(stats.decoded.load(Ordering::Relaxed), 241);
        assert_eq!(stats.dropped.load(Ordering::Relaxed), 0);
    }

    /// After a flush, a fast picture re-arms the judgment: a decoder that
    /// held again after proving it can run fast is flushed again, and the
    /// recovery keyframe of each flush decodes after a reset.
    #[test]
    fn a_flushed_decoder_is_judged_again_only_after_proving_fast() {
        let shown = Arc::new(Mutex::new(Vec::new()));
        let (requested, request) = mpsc::channel();
        let s = shown.clone();
        let slow: Vec<u32> = (11..=15).chain(18..=22).collect();
        let mut sink = DecodingSink::new(
            Box::new(Bursts { slow }),
            Box::new(move |f: &DecodedFrame| s.lock().unwrap().push(f.rgba().unwrap()[0] as u32)),
        );
        sink.attach_keyframe_requester(KeyframeRequester::new(move |_| {
            requested.send(()).unwrap();
        }));
        sink.setup(H264, 2, 1, 60).unwrap();

        // Ten fast pictures prove the codec can run fast; pictures 11..=15
        // held in a row trigger the first flush.
        sink.submit(frame(1, true));
        for n in 2..=10 {
            sink.submit(frame(n, false));
        }
        for n in 11..=15 {
            sink.submit(frame(n, false));
        }
        request.recv_timeout(Duration::from_secs(2)).unwrap();
        // The recovery keyframe is fast, proving the codec can run fast
        // again; pictures 18..=22 held in a row trigger a second flush.
        sink.submit(frame(16, true));
        sink.submit(frame(17, false));
        for n in 18..=22 {
            sink.submit(frame(n, false));
        }
        request.recv_timeout(Duration::from_secs(2)).unwrap();
        sink.submit(frame(23, true));
        sink.cleanup();

        assert_eq!(*shown.lock().unwrap(), (1..=23).collect::<Vec<_>>());
        assert!(request.try_recv().is_err(), "two streaks, two keyframes");
        let stats = sink.stats();
        assert_eq!(stats.decoded.load(Ordering::Relaxed), 23);
        assert_eq!(stats.dropped.load(Ordering::Relaxed), 0);
    }

    /// Falling behind is reported as such on both paths, never as a failure.
    #[test]
    fn a_backlog_is_told_apart_from_a_decode_error() {
        // Found by the decode thread, then by `submit`.
        for frames_after_aging in [0, 1] {
            let shown = Arc::new(Mutex::new(()));
            let (requested, request) = mpsc::channel();
            let (started, first_shown) = mpsc::channel();
            let s = shown.clone();
            let mut sink = DecodingSink::new(
                Box::new(Fake { fail: vec![] }),
                Box::new(move |_: &DecodedFrame| {
                    started.send(()).unwrap();
                    drop(s.lock().unwrap());
                }),
            );
            sink.attach_keyframe_requester(KeyframeRequester::new(move |cause| {
                requested.send(cause).unwrap();
            }));
            sink.setup(H264, 1280, 720, 60).unwrap();
            sink.shared.queue().max_age = Duration::MAX;
            let hold_output = shown.lock().unwrap();
            sink.submit(frame(1, true));
            first_shown.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!(sink.submit(frame(2, false)), SubmitResult::Ok);
            sink.shared.queue().max_age = Duration::ZERO;
            std::thread::sleep(Duration::from_millis(1));
            for n in 0..frames_after_aging {
                assert_eq!(
                    sink.submit(frame(3 + n, false)),
                    SubmitResult::NeedKeyframe(KeyframeCause::Backlog)
                );
            }
            drop(hold_output);
            if frames_after_aging == 0 {
                assert_eq!(
                    request.recv_timeout(Duration::from_secs(2)).unwrap(),
                    KeyframeCause::Backlog
                );
            }
            sink.cleanup();
            assert!(request.try_recv().is_err(), "one request per backlog");
            assert_eq!(sink.stats().errors.load(Ordering::Relaxed), 0);
        }
    }

    /// A decoder can wait longer than the backlog limit before it fails (a
    /// hardware one reopened for a keyframe, say). Its queue ages out first,
    /// yet the requests must space out as for any other failure.
    #[test]
    fn a_backlog_behind_a_failing_decoder_is_a_decode_error() {
        /// Holds each frame until told how it ends.
        struct Held {
            started: mpsc::Sender<()>,
            outcome: mpsc::Receiver<Result<bool, String>>,
        }

        impl FrameDecoder for Held {
            fn name(&self) -> &'static str {
                "held"
            }
            fn supports(&self, _: VideoFormat) -> bool {
                true
            }
            fn decode(&mut self, _: &EncodedFrame, out: &mut DecodedFrame) -> Result<bool, String> {
                self.started.send(()).unwrap();
                out.reshape(1, 1);
                self.outcome.recv_timeout(Duration::from_secs(2)).unwrap()
            }
        }

        let wait = Duration::from_secs(2);
        let (started, decoding) = mpsc::channel();
        let (finish, outcome) = mpsc::channel();
        let (requested, request) = mpsc::channel();
        let mut sink = DecodingSink::new(Box::new(Held { started, outcome }), Box::new(|_: &DecodedFrame| {}));
        sink.attach_keyframe_requester(KeyframeRequester::new(move |cause| {
            requested.send(cause).unwrap();
        }));
        sink.setup(H264, 1280, 720, 60).unwrap();
        // Each keyframe is held in the decoder until the frame behind it is
        // too old, so its outcome always comes after the flush.
        let backlog_behind_a_keyframe = |sink: &mut DecodingSink, n| {
            sink.shared.queue().max_age = Duration::MAX;
            sink.submit(frame(n, true));
            // The previous keyframe ends here, with this one already queued.
            if n > 1 {
                finish
                    .send(if n == 4 { Err("no picture".into()) } else { Ok(true) })
                    .unwrap();
            }
            decoding.recv_timeout(wait).unwrap();
            sink.submit(frame(n + 1, false));
            sink.shared.queue().max_age = Duration::ZERO;
            std::thread::sleep(Duration::from_millis(1));
            sink.submit(frame(n + 2, false))
        };
        // Nothing has failed yet; then the first keyframe has; then the
        // second one gave a picture, only late.
        for (n, cause) in [
            (1, KeyframeCause::Backlog),
            (4, KeyframeCause::Error),
            (7, KeyframeCause::Backlog),
        ] {
            assert_eq!(
                backlog_behind_a_keyframe(&mut sink, n),
                SubmitResult::NeedKeyframe(cause),
                "keyframe {n}"
            );
        }
        // The decode thread finds the next backlog itself, after a failure.
        sink.submit(frame(10, true));
        finish.send(Err("no picture".into())).unwrap();
        assert_eq!(request.recv_timeout(wait).unwrap(), KeyframeCause::Error);
        sink.cleanup();
        assert!(request.try_recv().is_err(), "a late failure asks for nothing itself");
        assert_eq!(sink.stats().errors.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn reports_backlog_over_64_ms() {
        let histogram = LatencyHistogram::default();
        histogram.record(Duration::from_millis(300));
        assert_eq!(
            histogram.summary().as_deref(),
            Some("p50 300.00 / p95 300.00 / p99 300.00 ms (1 samples)")
        );
    }

    #[test]
    fn reports_recovery_latency_beyond_one_second_once_per_request() {
        let recovery = RecoveryLatency::default();
        let request = Instant::now();
        recovery.record(Some(request), request + Duration::from_millis(1937));
        recovery.record(Some(request), request + Duration::from_secs(3));
        assert_eq!(
            recovery.latency.summary().unwrap(),
            "p50 1952.00 / p95 1952.00 / p99 1952.00 ms (1 samples)"
        );
    }

    #[test]
    fn terminal_failure_reports_once_without_requesting_an_idr() {
        struct Broken(bool);
        impl FrameDecoder for Broken {
            fn name(&self) -> &'static str {
                "broken"
            }
            fn supports(&self, _format: VideoFormat) -> bool {
                true
            }
            fn decode(&mut self, _frame: &EncodedFrame, _out: &mut DecodedFrame) -> Result<bool, String> {
                self.0 = true;
                Err("no usable video output".into())
            }
            fn terminal_error(&self) -> Option<&str> {
                self.0.then_some("no usable video output")
            }
        }

        let (send_error, errors) = mpsc::channel();
        let (send_idr, idrs) = mpsc::channel();
        let mut sink = DecodingSink::new(Box::new(Broken(false)), Box::new(|_: &DecodedFrame| {}));
        sink.attach_failure_handler(Box::new(move |reason| send_error.send(reason).unwrap()));
        sink.attach_keyframe_requester(KeyframeRequester::new(move |cause| send_idr.send(cause).unwrap()));
        sink.setup(H264, 1280, 720, 60).unwrap();
        sink.submit(frame(1, true));
        assert_eq!(
            errors.recv_timeout(Duration::from_secs(1)).unwrap(),
            "no usable video output"
        );
        sink.submit(frame(2, true));
        sink.cleanup();
        assert!(errors.try_recv().is_err());
        assert!(idrs.try_recv().is_err());
    }

    #[test]
    fn strict_gpu_only_ends_decoding_at_a_picture_in_cpu_memory() {
        let (send_error, errors) = mpsc::channel();
        let (presented, pictures) = mpsc::channel();
        let sink_presenter = move |frame: &DecodedFrame| presented.send(frame.frame_number).unwrap();
        let mut sink = DecodingSink::new(Box::new(Fake { fail: vec![] }), Box::new(sink_presenter));
        sink.set_strict_gpu_only(true);
        let stats = sink.stats();
        sink.attach_failure_handler(Box::new(move |reason| send_error.send(reason).unwrap()));
        sink.setup(H264, 2, 1, 60).unwrap();
        sink.submit(frame(1, true));
        let reason = errors.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(
            reason.contains("fake decoder copied a picture through CPU memory"),
            "{reason}"
        );
        sink.cleanup();
        assert!(pictures.try_recv().is_err(), "the CPU picture must not be shown");
        assert_eq!(stats.cpu_pictures.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn rejects_unsupported_codec() {
        let mut sink = DecodingSink::new(Box::new(Fake { fail: vec![] }), Box::new(|_: &DecodedFrame| {}));
        let hevc = VideoFormat {
            codec: VideoCodec::Hevc,
            ..H264
        };
        assert!(sink.setup(hevc, 1920, 1080, 60).is_err());
    }
}
