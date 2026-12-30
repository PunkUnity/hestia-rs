//! Decoding off the network thread.
//!
//! [`DecodingSink`] is the [`VideoSink`] handed to the session: `submit` only
//! queues the frame, a dedicated thread runs a [`FrameDecoder`] and gives each
//! picture to a [`FramePresenter`] (the UI, a test, a benchmark). When the
//! queue overflows or the decoder fails, frames are dropped until the next
//! keyframe and an IDR is requested from the host.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use hestia_stream::sink::HdrMetadataSource;
use hestia_stream::{EncodedFrame, KeyframeCause, KeyframeRequester, SubmitResult, VideoFormat, VideoSink};
use log::{info, warn};

use crate::native_picture::NativePicture;
use crate::rhythm::{Arrivals, FrameRhythm, LastPicture};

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
    /// See [`EncodedFrame::host_time`].
    pub host_time: Option<u32>,
    /// Not to be shown before this (see [`crate::host_pacing`]). The presenter
    /// sets it for every picture.
    pub show_at: Option<Instant>,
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
            host_time: None,
            show_at: None,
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
    pub host_time: Option<u32>,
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
            host_time: frame.host_time,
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

/// Consumes compressed access units. Decoders with asynchronous output can
/// return the timing of a previous input when that picture becomes available.
pub trait FrameDecoder: Send {
    fn set_hevc_dolby_vision(&mut self, _enabled: bool) {}
    fn name(&self) -> &'static str;
    /// What does the decoding, in more detail than the name: the driver and
    /// its version, or the codec components. A codec benchmark holds only
    /// while this stays the same.
    fn driver(&self) -> String {
        self.name().to_owned()
    }
    fn supports(&self, format: VideoFormat) -> bool;
    /// Whether `format` is decoded by the GPU or a codec chip rather than by
    /// the software decoder kept for when there is none.
    fn in_hardware(&self, format: VideoFormat) -> bool {
        self.supports(format)
    }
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

    /// Whether a keyframe alone restarts this decoder after frames were left
    /// out before it, because nothing it was fed is still pending when
    /// `decode_timed` returns a picture. Dropping a backlog then costs no
    /// [`FrameDecoder::reset`]; one that failed is always reset.
    fn resumes_at_keyframe(&self) -> bool {
        false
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

    /// Forgets every sample: they turned out not to be measurements.
    pub fn clear(&self) {
        for bucket in &self.buckets {
            bucket.store(0, Ordering::Relaxed);
        }
    }

    /// How many samples were longer than `limit` (a multiple of 250 µs, at
    /// most 64 ms), and how many there are.
    pub(crate) fn over(&self, limit: Duration) -> (u64, u64) {
        let first = (limit.as_micros() / 250) as usize + 1;
        let counts = self.buckets.each_ref().map(|n| n.load(Ordering::Relaxed));
        (counts[first..].iter().sum(), counts.iter().sum())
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
    /// The decoder could not be set up, stopped, or was replaced by another
    /// output or by software. Damaged video alone doesn't count.
    pub decoder_failed: AtomicBool,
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
    /// The same, until [`DecodeStats::take_display_refresh`] takes it.
    new_display_refresh_ns: AtomicU64,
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
    /// The gaps between pictures against the host's.
    pub rhythm: FrameRhythm,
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
    /// Paced output measured the display's refresh period.
    pub fn saw_display_refresh(&self, period_ns: u64) {
        self.display_refresh_ns.store(period_ns, Ordering::Relaxed);
        self.new_display_refresh_ns.store(period_ns, Ordering::Relaxed);
    }

    /// The refresh period measured since the last call, nanoseconds. 0 when
    /// none was, as while the picture is hidden.
    pub fn take_display_refresh(&self) -> u64 {
        self.new_display_refresh_ns.swap(0, Ordering::Relaxed)
    }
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
/// bar absurdly low. The bar is the bar for a whole session: nothing it
/// sees lifts it (the note under SUSTAINED_WINDOW says why the learned
/// tail that used to is gone). A decoder holding a backlog this deep
/// never shows it in the queue-age watchdog — its input buffers stay
/// full, so the backlog only reaches `MIN_BACKLOG_AGE` after tens of
/// seconds — so flush for a keyframe while the pictures are still young.
const LATENCY_FRAMETIME_BUDGET: u32 = 3;
const LATENCY_FLOOR: Duration = Duration::from_millis(30);
/// Consecutive held pictures that mean the decoder has entered a held
/// state: a burst of one or two slow pictures (a keyframe's decode, a
/// catch-up) is decoded through; a run of three is not.
const LATENCY_CONFIRM: u32 = 3;
/// Require both a minimum picture count and a minimum elapsed time so a
/// short catch-up burst is decoded through instead of triggering a keyframe.
const LATENCY_MIN_DURATION: Duration = Duration::from_millis(100);
/// Frames a decoder that has never run fast gets before its first (and
/// only) held judgment: startup runs slow and must not count against the
/// codec. After a flush, a picture below the threshold must prove the
/// decoder can run fast again before it is judged once more: a decoder
/// whose pipeline is simply that deep gains nothing from another
/// keyframe.
const FIRST_JUDGMENT: u64 = 90;
/// Order-independent backstop: the rolling codec-latency mean over this
/// window of pictures, judged against the base bar alone. The streak
/// above needs consecutive pictures over the bar; a hold whose pictures
/// jitter across it (half at 48 ms, half at 56 ms) never builds one,
/// yet four seconds of that mean *is* a hold. Why the mean is judged
/// against the base bar and nothing else: the session used to learn its
/// largest self-recovered catch-up run and judge above it, and one
/// startup spike could mask a hold that settled under the lifted bar —
/// Gitrebase7's 23 s at 89-99 ms ran under a 100 ms bar learned from one
/// 80 ms spike. The noise that motivated the memory was the queued-
/// pacing decoder backlog itself; Balanced pacing now always drains, and
/// the healthy tail went with it (Gitrebase8: codec p99 7.75 ms over
/// 20k pictures; elegance1: p95 5.25 ms). A hold is simply a hold now:
/// no episode can change the bar for the next one, so no hold can hide.
const SUSTAINED_WINDOW: Duration = Duration::from_secs(4);
/// Pictures the decoder may hold before its output is judged stuck: a
/// hundred ms of video, at least four pictures so low frame rates do not
/// set the bar below one pipeline's natural depth. The latency witnesses
/// above can only judge pictures that *come out*; a decoder that stops
/// emitting entirely produces no samples for them, and its feed loop
/// would grind through `INPUT_WAIT` before the codec's own exhaustion
/// surfaces an error. Counting what is in, and not yet out, catches that
/// stall within a few checks. Depth alone is not a stall — a deep but
/// flowing decoder emits every picture and is left alone — so this
/// counts turns with no output while the budget is exceeded. A keyframe's
/// decode is legitimately slow (measured up to ~120 ms at 1440p60, some
/// seven pictures of residency), so the check stands down for a short
/// grace after feeding one — an IDR-triggered stall is still the
/// queue-age watchdog's and the input-exhaustion error's to catch.
const RESIDENCY_BUDGET: Duration = Duration::from_millis(100);
/// Consecutive checks with the budget exceeded and no output before
/// recovery: the check runs once per loop turn (about one frame period
/// while feeding), so this is roughly 50 ms of confirmed non-drain at
/// 60 fps.
const RESIDENCY_CONFIRM: u32 = 3;
/// Grace after feeding a keyframe before the residency check judges.
const KEYFRAME_GRACE: Duration = Duration::from_millis(250);

/// Why the decode loop flushed the queue for a keyframe: which of the
/// codec-internal backlog witnesses (see the LATENCY_*, SUSTAINED_WINDOW
/// and RESIDENCY_* constants) tripped, and the measurement that tripped
/// it.
enum Flush {
    /// A streak of consecutive over-threshold pictures (the held streak).
    Held { codec_us: u64 },
    /// The rolling codec-latency mean stayed over the base threshold for
    /// a whole window (the sustained-mean backstop).
    Sustained { mean_us: u64 },
    /// Pictures were fed with no output coming back (the residency check).
    Stalled { in_flight: usize },
}

/// The codec-internal backlog watch (see the LATENCY_*, SUSTAINED_WINDOW,
/// RESIDENCY_* constants): every signal that a decoder is holding
/// pictures inside itself, the gates they share, and the one place their
/// state resets. The decode loop feeds it two observations — every
/// picture that comes out ([`BacklogGovernor::observe_output`]) and every
/// loop turn's in-flight count ([`BacklogGovernor::observe_stalled`]) —
/// and acts on the single [`Flush`] it returns. Consolidating the
/// witnesses here means a flush can never leave one witness's state
/// half-reset: [`BacklogGovernor::reset`] clears all of it in one place.
/// Nothing in here remembers a session's history into its own judgment —
/// the bar is the bar from the first picture to the last — so one
/// episode can never mask the next (see SUSTAINED_WINDOW's note).
struct BacklogGovernor {
    /// The per-picture bar (see LATENCY_FRAMETIME_BUDGET / LATENCY_FLOOR).
    threshold_us: u64,
    /// Consecutive over-threshold pictures (the held streak).
    over_bar: u32,
    /// When the current over-threshold streak began.
    over_bar_started_at: Option<Instant>,
    frames_since_flush: u64,
    proved_fast: bool,
    ever_flushed: bool,
    /// The rolling codec-latency mean, judged against the base bar
    /// alone (see SUSTAINED_WINDOW).
    sustained_window: usize,
    sustained_ring: Vec<u64>,
    sustained_sum: u64,
    sustained_valid: usize,
    sustained_idx: usize,
    /// Pictures handed to the decoder whose output has not arrived
    /// (see RESIDENCY_* constants): a decoder that stops emitting
    /// entirely is invisible to the pictures that do come out.
    residency_cap: usize,
    stuck_checks: u32,
    /// When a keyframe was last fed: the residency check stands down
    /// briefly while its (legitimately slow) decode runs.
    keyframe_fed_at: Option<Instant>,
}

impl BacklogGovernor {
    fn new(fps: u32) -> Self {
        let sustained_window = (SUSTAINED_WINDOW.as_micros() as u64 * u64::from(fps.max(1)))
            .div_ceil(1_000_000)
            .max(4) as usize;
        Self {
            threshold_us: (LATENCY_FRAMETIME_BUDGET as u64 * 1_000_000 / u64::from(fps.max(1)))
                .max(LATENCY_FLOOR.as_micros() as u64),
            over_bar: 0,
            over_bar_started_at: None,
            frames_since_flush: 0,
            proved_fast: false,
            ever_flushed: false,
            sustained_window,
            sustained_ring: vec![0; sustained_window],
            sustained_sum: 0,
            sustained_valid: 0,
            sustained_idx: 0,
            residency_cap: (RESIDENCY_BUDGET.as_micros() as u64 * u64::from(fps.max(1)))
                .div_ceil(1_000_000)
                .max(4) as usize,
            stuck_checks: 0,
            keyframe_fed_at: None,
        }
    }

    /// The residency check stands down while a just-fed keyframe decodes.
    fn note_keyframe_fed(&mut self) {
        self.keyframe_fed_at = Some(Instant::now());
    }

    /// Judges one picture that came out: the held streak and the
    /// sustained-mean backstop, in that order. `inflight`, `qlen`, and
    /// `frame_number` only feed the optional debug line; `debug` is read
    /// once before the decode loop starts, never per picture.
    fn observe_output(
        &mut self,
        codec_us: u64,
        inflight_dbg: usize,
        qlen_dbg: usize,
        frame_number: u32,
        debug: bool,
        now: Instant,
    ) -> Option<Flush> {
        self.frames_since_flush += 1;
        if codec_us < self.threshold_us {
            self.proved_fast = true;
            self.over_bar = 0;
            self.over_bar_started_at = None;
        } else {
            if self.over_bar == 0 {
                self.over_bar_started_at = Some(now);
            }
            self.over_bar = self.over_bar.saturating_add(1);
        }
        let can_judge = if self.ever_flushed {
            self.proved_fast
        } else {
            self.proved_fast || self.frames_since_flush >= FIRST_JUDGMENT
        };
        // Rolling mean over the last SUSTAINED_WINDOW of pictures,
        // this one included.
        if self.sustained_valid == self.sustained_window {
            self.sustained_sum -= self.sustained_ring[self.sustained_idx];
        } else {
            self.sustained_valid += 1;
        }
        self.sustained_ring[self.sustained_idx] = codec_us;
        self.sustained_sum += codec_us;
        self.sustained_idx = (self.sustained_idx + 1) % self.sustained_window;
        let sustained_mean_us = self.sustained_sum / self.sustained_valid.max(1) as u64;
        if debug {
            eprintln!(
                "HELD dbg: frame {frame_number} codec_us={codec_us} threshold={} streak={} fast={} since_flush={} can_judge={can_judge} inflight={inflight_dbg} qlen={qlen_dbg} sustained_mean={sustained_mean_us}",
                self.threshold_us, self.over_bar, self.proved_fast, self.frames_since_flush,
            );
        }
        // A streak flush below clears the window, so one picture
        // cannot trip both in the same turn: check the streak first
        // and return.
        let streak_lasted = self
            .over_bar_started_at
            .is_some_and(|at| now.saturating_duration_since(at) >= LATENCY_MIN_DURATION);
        if can_judge && self.over_bar >= LATENCY_CONFIRM && streak_lasted {
            self.reset();
            return Some(Flush::Held { codec_us });
        }
        // Sustained-mean backstop (see SUSTAINED_WINDOW): the streak
        // needs consecutive pictures over the bar, but four seconds
        // of mean above it is a hold even when the pictures jitter
        // across the bar and never build a streak.
        if can_judge && self.sustained_valid == self.sustained_window && sustained_mean_us > self.threshold_us {
            self.reset();
            return Some(Flush::Sustained {
                mean_us: sustained_mean_us,
            });
        }
        None
    }

    /// Judges one loop turn's in-flight count: pictures in, no
    /// pictures out. Any output resets the count — depth alone is
    /// not a stall; a deep-but-flowing decoder keeps emitting and
    /// is left alone. Judgment follows the streak's startup and
    /// re-arm rules: a decoder that has never run fast is simply
    /// deep and is not punished (a stall before its first picture
    /// stays the input-exhaustion error's to catch).
    fn observe_stalled(&mut self, in_flight: usize, follow_up: bool) -> Option<Flush> {
        let keyframe_grace = self.keyframe_fed_at.is_none_or(|at| at.elapsed() >= KEYFRAME_GRACE);
        if follow_up || in_flight < self.residency_cap || !keyframe_grace {
            self.stuck_checks = 0;
        } else {
            self.stuck_checks += 1;
        }
        if self.stuck_checks >= RESIDENCY_CONFIRM && (self.proved_fast || self.frames_since_flush >= FIRST_JUDGMENT) {
            self.reset();
            return Some(Flush::Stalled { in_flight });
        }
        None
    }

    /// The one place the watch's state resets. A flush re-arms every
    /// gate: the decoder must prove it can run fast again before the
    /// next judgment, and the sustained window — which describes the
    /// pre-flush decoder — starts clean so its stale samples cannot
    /// re-trigger at once.
    fn reset(&mut self) {
        self.over_bar = 0;
        self.over_bar_started_at = None;
        self.frames_since_flush = 0;
        self.proved_fast = false;
        self.ever_flushed = true;
        self.sustained_sum = 0;
        self.sustained_valid = 0;
        self.sustained_idx = 0;
        self.stuck_checks = 0;
    }
}

/// Acts on a [`Flush`]: drops the queued backlog, counts it, and
/// requests the keyframe with the queue's own reason. The governor has
/// already reset its state by the time this runs.
fn apply_flush(shared: &Shared, requester: &Option<KeyframeRequester>, flush: Flush) {
    let (dropped, cause) = shared.queue().flush_backlog();
    shared.dropped_backlog(dropped);
    match flush {
        Flush::Held { codec_us } => warn!(
            "decoder holding {} ms of pictures: dropping {} frames for a keyframe",
            codec_us as f64 / 1_000.0,
            dropped
        ),
        Flush::Sustained { mean_us } => warn!(
            "decoder holding {} ms per picture on average for {} s: dropping {} frames for a keyframe",
            mean_us as f64 / 1_000.0,
            SUSTAINED_WINDOW.as_secs(),
            dropped
        ),
        Flush::Stalled { in_flight } => warn!(
            "decoder holding {} in-flight pictures with no output: dropping {} frames for a keyframe",
            in_flight, dropped
        ),
    }
    if let Some(r) = requester {
        r.request(cause);
    }
}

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
    strict_gpu_only: AtomicBool,
    /// Whether to print queue and in-flight samples for held pictures.
    held_debug: AtomicBool,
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
    arrivals: Arrivals,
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
            arrivals: Arrivals::default(),
            shared: Arc::new(Shared {
                queue: Mutex::new(Queue {
                    frames: VecDeque::with_capacity(QUEUE_DEPTH),
                    waiting_for_keyframe: true,
                    independent_frames: false,
                    generation: 0,
                    max_age: Duration::ZERO,
                    failing: false,
                    closed: false,
                }),
                ready: Condvar::new(),
                stats: Arc::new(DecodeStats::default()),
                strict_gpu_only: AtomicBool::new(false),
                held_debug: AtomicBool::new(std::env::var_os("HESTIA_HELD_DEBUG").is_some()),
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

    /// Enable or disable held-picture diagnostic samples.
    pub fn set_held_debug(&self, on: bool) {
        self.shared.held_debug.store(on, Ordering::Relaxed);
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
        decoder
            .configure(format, width, height, fps)
            .inspect_err(|_| self.shared.stats.decoder_failed.store(true, Ordering::Relaxed))?;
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
        self.shared.stats.rhythm.fps.store(fps, Ordering::Relaxed);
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
        self.arrivals.record(
            &self.shared.stats.rhythm,
            frame.frame_number,
            frame.host_time,
            frame.received_at,
        );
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
    let mut last_decoded = LastPicture::default();
    let mut decoder_generation = 0;
    // Set after every presented picture: the next loop turn drains immediately
    // instead of paying a whole poll tick. The codec usually has the next
    // picture ready by the time a buffer is released, and the Android 11
    // output timer (2-8 ms) would otherwise quantify every frame's latency.
    let mut follow_up = false;
    // The codec-internal backlog watch lives in one place now (see
    // BacklogGovernor and the LATENCY_*/RESIDENCY_* constants): the loop
    // feeds it every picture that comes out and every turn's in-flight
    // count, and acts on the single Flush it returns.
    let mut governor = BacklogGovernor::new(fps);
    // Read once, not per picture: the debug line's queue/in-flight
    // samples are only taken when it is on.
    let held_debug = shared.held_debug.load(Ordering::Relaxed);
    // An error since the last reset, whatever became of its frame.
    let mut failed = false;
    loop {
        let queue = shared.queue();
        let wait_for_input = |q: &mut Queue| q.frames.is_empty() && !q.closed;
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
                governor.note_keyframe_fed();
            }
            let reset = if decoder_generation != generation && (failed || !decoder.resumes_at_keyframe()) {
                shared.stats.resets.fetch_add(1, Ordering::Relaxed);
                decoder.reset().map(|()| failed = false)
            } else {
                Ok(())
            };
            let result = reset.and_then(|()| {
                decoder_generation = generation;
                decoder.decode_timed(&frame, &mut picture, timing)
            });
            (result, generation, Some(frame.frame_number))
        } else if queue.closed {
            break;
        } else if queue.generation == decoder_generation {
            drop(queue);
            (decoder.drain_output(&mut picture), decoder_generation, None)
        } else {
            continue;
        };
        failed |= result.is_err();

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
        // Bookkeeping for this result — terminal errors, the failing
        // flag, the generation check — under one queue guard, scoped to
        // this block. The guard drops at the block's end: nothing below
        // (the result match, the governor, the residency check,
        // apply_flush) can deadlock against a held guard, because none
        // is held. The error arm is the one place that re-locks, and it
        // re-checks the generation for the same reason the check above
        // skips stale results: a newer keyframe's generation owns
        // recovery.
        {
            let mut queue = shared.queue();
            if let Some(reason) = decoder.terminal_error() {
                let dropped = queue.invalidate();
                queue.closed = true;
                drop(queue);
                shared.stats.decoder_failed.store(true, Ordering::Relaxed);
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
        }
        match result {
            Ok(Some(timing)) => {
                picture.frame_number = timing.frame_number;
                picture.received_at = timing.received_at;
                picture.decoded_at = Instant::now();
                picture.host_time = timing.host_time;
                picture.idr_requested_at = timing.idr_requested_at;
                picture.loss_detected_at = timing.loss_detected_at;
                let stats = &shared.stats;
                stats
                    .rhythm
                    .decoded
                    .record(&mut last_decoded, picture.host_time, picture.decoded_at);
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
                // Held-pipeline watch: the governor judges this picture
                // (held streak, sustained mean — see BacklogGovernor),
                // and a Flush drops the young backlog
                // for a keyframe instead of waiting for the queue-age
                // watchdog to feel it through the codec's full input
                // buffers. A decoder that never ran fast is simply deep:
                // it is judged once after FIRST_JUDGMENT frames,
                // then left alone until a fast picture proves the codec
                // can run fast again.
                let codec_us = timing.codec_output_at.duration_since(timing.codec_input_at).as_micros() as u64;
                let (inflight_dbg, qlen_dbg) = if held_debug {
                    let q = shared.queue();
                    (decoder.in_flight(), q.frames.len())
                } else {
                    (0, 0)
                };
                if let Some(flush) = governor.observe_output(
                    codec_us,
                    inflight_dbg,
                    qlen_dbg,
                    picture.frame_number,
                    held_debug,
                    picture.decoded_at,
                ) {
                    apply_flush(&shared, &requester, flush);
                }
            }
            Ok(None) => {}
            Err(e) => {
                let mut queue = shared.queue();
                // The generation is re-checked under this fresh guard:
                // it could have moved while the bookkeeping guard was
                // down, and a newer keyframe's generation owns recovery
                // — its queue is not this error's to flush.
                let stale = queue.generation != generation;
                let independent = queue.independent_frames;
                let dropped = if stale || independent { 1 } else { queue.invalidate() };
                drop(queue);
                picture.discard_native();
                note_error(&shared.stats, input_number, &e);
                shared.stats.dropped.fetch_add(dropped, Ordering::Relaxed);
                if !stale
                    && !independent
                    && let Some(r) = &requester
                {
                    r.request(KeyframeCause::Error);
                }
            }
        }
        // In-flight cap: pictures in, no pictures out (see
        // BacklogGovernor::observe_stalled for the judgment rules).
        if let Some(flush) = governor.observe_stalled(decoder.in_flight(), follow_up) {
            apply_flush(&shared, &requester, flush);
        }
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_measured_display_refresh_is_new_once() {
        let stats = DecodeStats::default();
        stats.saw_display_refresh(16_666_667);
        assert_eq!(stats.take_display_refresh(), 16_666_667);
        assert_eq!(stats.take_display_refresh(), 0);
        assert_eq!(stats.display_refresh_ns.load(Ordering::Relaxed), 16_666_667);
    }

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

    fn output_at(g: &mut BacklogGovernor, codec_us: u64, frame: u32, at: Instant) -> Option<Flush> {
        g.observe_output(codec_us, 0, 0, frame, false, at)
    }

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
            host_time: None,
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

    /// Submits the non-keyframe batch `first..=last` and waits until
    /// every picture up to `last` has been presented. The queue-depth
    /// rule lives here: a batch longer than QUEUE_DEPTH trips the
    /// submit-path watchdog and drops pictures the test never meant to
    /// drop, so the rule is asserted rather than remembered. (A batch
    /// that must end past a governor trigger — the trip frame dropped
    /// with the flush — submits manually instead; see
    /// `an_unemitting_decoder_is_flushed_by_the_in_flight_cap`.)
    fn submit_batch(sink: &mut DecodingSink, shown: &Mutex<Vec<u32>>, first: u32, last: u32) {
        let count = usize::try_from(last - first + 1).expect("batch fits a usize");
        assert!(count <= QUEUE_DEPTH, "batch of {count} frames exceeds QUEUE_DEPTH");
        for n in first..=last {
            sink.submit(frame(n, false));
        }
        wait_for_presented(shown, usize::try_from(last).expect("picture numbers fit a usize"));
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
                    .send((
                        frame.frame_number,
                        frame.host_time,
                        frame.idr_requested_at,
                        frame.loss_detected_at,
                    ))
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
        keyframe.host_time = Some(90_000);
        keyframe.idr_requested_at = Some(requested);
        keyframe.loss_detected_at = Some(loss);
        assert_eq!(sink.submit(keyframe), SubmitResult::Ok);
        assert_eq!(
            pictures.recv_timeout(Duration::from_secs(2)).unwrap(),
            (17, Some(90_000), Some(requested), Some(loss))
        );
        sink.cleanup();
        assert_eq!(stats.decoded.load(Ordering::Relaxed), 1);
        assert_eq!(stats.idle_output.load(Ordering::Relaxed), 1);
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
        assert_eq!(stats.resets.load(Ordering::Relaxed), 1);
        assert_eq!(stats.decoded.load(Ordering::Relaxed), 3);
        assert_eq!(stats.dropped.load(Ordering::Relaxed), 4);
    }

    /// What a [`Steps`] decoder does with one frame.
    #[derive(Clone, Copy)]
    enum Step {
        Picture,
        Error,
    }

    /// Takes each frame's outcome from the test, so frames can be queued or
    /// dropped while it works on one.
    struct Steps {
        resumes: bool,
        started: mpsc::Sender<u32>,
        steps: mpsc::Receiver<Step>,
    }

    impl FrameDecoder for Steps {
        fn name(&self) -> &'static str {
            "steps"
        }
        fn supports(&self, _: VideoFormat) -> bool {
            true
        }
        fn resumes_at_keyframe(&self) -> bool {
            self.resumes
        }
        fn decode(&mut self, frame: &EncodedFrame, out: &mut DecodedFrame) -> Result<bool, String> {
            self.started.send(frame.frame_number).unwrap();
            match self.steps.recv_timeout(Duration::from_secs(5)).unwrap() {
                Step::Picture => {
                    out.reshape(1, 1);
                    Ok(true)
                }
                Step::Error => Err("no picture came out".into()),
            }
        }
    }

    /// Drops a backlog while the decoder works on frame 2, which then ends
    /// with `step`, and recovers at keyframe 5. Returns the pictures shown
    /// and how often the decoder was reset.
    fn backlog_during(resumes: bool, step: Step) -> (Vec<u32>, u64) {
        let (started, decoding) = mpsc::channel();
        let (go, steps) = mpsc::channel();
        let (presented, pictures) = mpsc::channel();
        let mut sink = DecodingSink::new(
            Box::new(Steps {
                resumes,
                started,
                steps,
            }),
            Box::new(move |f: &DecodedFrame| presented.send(f.frame_number).unwrap()),
        );
        sink.setup(H264, 1, 1, 60).unwrap();
        let starts = |n: u32| assert_eq!(decoding.recv_timeout(Duration::from_secs(5)), Ok(n));
        sink.shared.queue().max_age = Duration::MAX;
        sink.submit(frame(1, true));
        starts(1);
        go.send(Step::Picture).unwrap();
        sink.submit(frame(2, false));
        starts(2);
        // Frame 3 waits longer than allowed, so frame 4 finds a backlog.
        sink.submit(frame(3, false));
        sink.shared.queue().max_age = Duration::ZERO;
        std::thread::sleep(Duration::from_millis(1));
        assert_eq!(
            sink.submit(frame(4, false)),
            SubmitResult::NeedKeyframe(KeyframeCause::Backlog)
        );
        sink.shared.queue().max_age = Duration::MAX;
        go.send(step).unwrap();
        sink.submit(frame(5, true));
        starts(5);
        go.send(Step::Picture).unwrap();
        sink.cleanup();
        let resets = sink.stats().resets.load(Ordering::Relaxed);
        drop(sink);
        (pictures.iter().collect(), resets)
    }

    #[test]
    fn a_dropped_backlog_only_resets_decoders_that_need_it() {
        assert_eq!(backlog_during(true, Step::Picture), (vec![1, 5], 0));
        assert_eq!(backlog_during(false, Step::Picture), (vec![1, 5], 1));
    }

    /// The failed frame belongs to the dropped backlog, but the decoder that
    /// failed on it still has to be reset.
    #[test]
    fn an_error_behind_a_dropped_backlog_still_resets_the_decoder() {
        assert_eq!(backlog_during(true, Step::Error), (vec![1, 5], 1));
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
                // Pace the test output so the duration gate sees a sustained hold.
                std::thread::sleep(Duration::from_millis(50));
            }
            Ok(Some(timing))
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
                // Pace the test output so the duration gate sees a sustained hold.
                std::thread::sleep(Duration::from_millis(50));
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

    /// A decoder that stops emitting entirely is invisible to the held
    /// streak — there are no pictures to judge — so the residency check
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

        // submit_batch asserts the queue-depth rule and drains between
        // batches, so the depth watchdog never trips.
        sink.submit(frame(1, true));
        submit_batch(&mut sink, &shown, 2, 21);
        submit_batch(&mut sink, &shown, 22, 60);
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
            Box::new(Held { slow_from: 31 }),
            Box::new(move |f: &DecodedFrame| s.lock().unwrap().push(f.rgba().unwrap()[0] as u32)),
        );
        sink.attach_keyframe_requester(KeyframeRequester::new(move |cause| {
            requested.send(cause).unwrap();
        }));
        sink.setup(H264, 2, 1, 60).unwrap();

        // 30 fast pictures show the codec can run fast; every picture from
        // 31 on is held 150 ms inside it. Three held pictures in a row
        // trigger the flush at picture 33, with no window to fill. The
        // batch ends at the trigger, so the worker has drained it all by
        // then and the drop count below is exact.
        sink.submit(frame(1, true));
        submit_batch(&mut sink, &shown, 2, 33);
        assert_eq!(
            request.recv_timeout(Duration::from_secs(2)).unwrap(),
            KeyframeCause::Backlog
        );
        // Frames skipped while waiting for the recovery keyframe: never
        // presented, so no submit_batch wait here.
        for n in 34..=125 {
            sink.submit(frame(n, false));
        }
        sink.submit(frame(126, true));
        sink.cleanup();

        assert_eq!(*shown.lock().unwrap(), (1..=33).chain([126]).collect::<Vec<_>>());
        assert!(request.try_recv().is_err(), "the flush asked for one keyframe");
        let stats = sink.stats();
        assert_eq!(stats.decoded.load(Ordering::Relaxed), 34);
        assert_eq!(stats.dropped.load(Ordering::Relaxed), 92);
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
            Box::new(Held { slow_from: 0 }),
            Box::new(move |f: &DecodedFrame| s.lock().unwrap().push(f.rgba().unwrap()[0] as u32)),
        );
        sink.attach_keyframe_requester(KeyframeRequester::new(move |_| {
            requested.send(()).unwrap();
        }));
        sink.setup(H264, 2, 1, 60).unwrap();
        // The paced test decoder must not trip the unrelated queue-age watchdog.
        sink.shared.queue().max_age = Duration::MAX;

        // Every picture is held from the start: nothing proves a faster
        // pace, so the first (and only) judgment waits out
        // FIRST_JUDGMENT pictures. submit_batch drains between batches,
        // so the depth watchdog never trips; the 90-batch ends at the
        // trigger, which is presented before the flush judges it.
        sink.submit(frame(1, true));
        submit_batch(&mut sink, &shown, 2, 35);
        submit_batch(&mut sink, &shown, 36, 70);
        submit_batch(&mut sink, &shown, 71, 90);
        request.recv_timeout(Duration::from_secs(2)).unwrap();
        // The recovery keyframe and more held pictures: the held streak
        // builds again, but nothing proves a faster pace, so there is no
        // second flush.
        sink.submit(frame(91, true));
        submit_batch(&mut sink, &shown, 92, 126);
        submit_batch(&mut sink, &shown, 127, 161);
        submit_batch(&mut sink, &shown, 162, 200);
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

    /// After a flush, a fast picture re-arms the judgment: a decoder that
    /// held again after proving it can run fast is flushed again, and the
    /// recovery keyframe of each flush decodes after a reset. Each burst
    /// is exactly LATENCY_CONFIRM pictures and ends at its trigger, so
    /// the queue is provably empty when the flush fires.
    #[test]
    fn a_flushed_decoder_is_judged_again_only_after_proving_fast() {
        let shown = Arc::new(Mutex::new(Vec::new()));
        let (requested, request) = mpsc::channel();
        let s = shown.clone();
        let slow: Vec<u32> = (11..=13).chain(16..=18).collect();
        let mut sink = DecodingSink::new(
            Box::new(Bursts { slow }),
            Box::new(move |f: &DecodedFrame| s.lock().unwrap().push(f.rgba().unwrap()[0] as u32)),
        );
        sink.attach_keyframe_requester(KeyframeRequester::new(move |_| {
            requested.send(()).unwrap();
        }));
        sink.setup(H264, 2, 1, 60).unwrap();

        // Ten fast pictures prove the codec can run fast; pictures 11..=13
        // held in a row trigger the first flush.
        sink.submit(frame(1, true));
        submit_batch(&mut sink, &shown, 2, 10);
        submit_batch(&mut sink, &shown, 11, 13);
        request.recv_timeout(Duration::from_secs(2)).unwrap();
        // The recovery keyframe is fast, proving the codec can run fast
        // again; pictures 16..=18 held in a row trigger a second flush.
        sink.submit(frame(14, true));
        sink.submit(frame(15, false));
        submit_batch(&mut sink, &shown, 16, 18);
        request.recv_timeout(Duration::from_secs(2)).unwrap();
        sink.submit(frame(19, true));
        sink.cleanup();

        assert_eq!(*shown.lock().unwrap(), (1..=19).collect::<Vec<_>>());
        assert!(request.try_recv().is_err(), "two streaks, two keyframes");
        let stats = sink.stats();
        assert_eq!(stats.decoded.load(Ordering::Relaxed), 19);
        assert_eq!(stats.dropped.load(Ordering::Relaxed), 0);
    }

    /// The governor's own witnesses, judged without a pipeline: a flush
    /// has to clear every witness at once — the bug class the Gitrebase7
    /// masking came from — and no witness may remember the flushed
    /// episode into the next judgment.
    #[test]
    fn a_governor_flush_resets_every_witness_at_once() {
        let mut g = BacklogGovernor::new(60);
        let start = Instant::now();
        // One fast picture proves the codec can run fast.
        assert!(output_at(&mut g, 1_000, 1, start).is_none());
        // Two over-threshold pictures are decoded through ...
        for n in 2..=3 {
            let at = start + Duration::from_millis(u64::from(n - 2) * 50);
            assert!(output_at(&mut g, 150_000, n, at).is_none());
        }
        // ... the third flushes once the streak has lasted 100 ms.
        assert!(matches!(
            output_at(&mut g, 150_000, 4, start + Duration::from_millis(100)),
            Some(Flush::Held { codec_us: 150_000 })
        ));
        // Every witness is back to its re-armed state: no streak, no
        // judgment credit, an empty sustained window, and no stuck
        // checks — all of it from the one reset.
        assert_eq!(g.over_bar, 0);
        assert_eq!(g.frames_since_flush, 0);
        assert!(!g.proved_fast);
        assert!(g.ever_flushed);
        assert_eq!(g.sustained_valid, 0);
        assert_eq!(g.sustained_sum, 0);
        assert_eq!(g.sustained_idx, 0);
        assert_eq!(g.stuck_checks, 0);
    }

    /// Short catch-up bursts must not flush merely because three pictures
    /// are over the bar. At 60 fps, six pictures span less than 100 ms;
    /// a seventh picture reaches the duration requirement and flushes.
    #[test]
    fn catch_up_bursts_need_a_sustained_streak() {
        for burst_len in 1_u32..=6 {
            let mut g = BacklogGovernor::new(60);
            let start = Instant::now();
            assert!(output_at(&mut g, 10_000, 1, start).is_none());
            for n in 0_u32..burst_len {
                let at = start + Duration::from_micros(16_667 * u64::from(n));
                assert!(
                    output_at(&mut g, 150_000, n + 2, at).is_none(),
                    "burst of {burst_len} pictures flushed too early"
                );
            }
        }

        // Ten six-picture bursts, separated by fast pictures, must all pass.
        let mut g = BacklogGovernor::new(60);
        let start = Instant::now();
        let mut frame = 1_u32;
        assert!(output_at(&mut g, 10_000, frame, start).is_none());
        for _ in 0..10 {
            for _ in 0..6 {
                frame += 1;
                let at = start + Duration::from_micros(16_667 * u64::from(frame - 1));
                assert!(output_at(&mut g, 150_000, frame, at).is_none());
            }
            frame += 1;
            let at = start + Duration::from_micros(16_667 * u64::from(frame - 1));
            assert!(output_at(&mut g, 10_000, frame, at).is_none());
        }

        let mut g = BacklogGovernor::new(60);
        let start = Instant::now();
        assert!(output_at(&mut g, 10_000, 1, start).is_none());
        for n in 0_u32..7 {
            let at = start + Duration::from_micros(16_667 * u64::from(n));
            let flush = output_at(&mut g, 150_000, n + 2, at);
            if n < 6 {
                assert!(flush.is_none(), "the streak must last 100 ms");
            } else {
                assert!(matches!(flush, Some(Flush::Held { .. })));
            }
        }
    }

    /// The residency witness inside the governor: a deep decoder that
    /// keeps emitting is left alone, a stalled one flushes on the
    /// count alone once it has proved fast, and a picture that came
    /// out resets the count.
    #[test]
    fn a_governor_stalled_decoder_flushes_on_the_count_and_rearms() {
        let mut g = BacklogGovernor::new(60);
        assert!(output_at(&mut g, 1_000, 1, Instant::now()).is_none());
        // The cap is six pictures (100 ms of video at 60 fps).
        assert_eq!(g.residency_cap, 6);
        // Deep but flowing: every turn ends with a picture, so the
        // count never accumulates.
        for _ in 0..10 {
            assert!(g.observe_stalled(6, true).is_none());
        }
        // Fed with no output: three turns over the cap flush it.
        assert!(g.observe_stalled(6, false).is_none());
        assert!(g.observe_stalled(6, false).is_none());
        assert!(matches!(
            g.observe_stalled(6, false),
            Some(Flush::Stalled { in_flight: 6 })
        ));
        // Re-armed: the decoder must prove fast again before its next
        // judgment, and the stuck count starts over.
        assert!(!g.proved_fast);
        assert_eq!(g.stuck_checks, 0);
        // A keyframe just fed stands the check down for its grace.
        g.proved_fast = true;
        g.note_keyframe_fed();
        for _ in 0..5 {
            assert!(g.observe_stalled(6, false).is_none());
        }
    }

    /// A decoder that has never run fast is judged only after
    /// FIRST_JUDGMENT pictures — the governor keeps the streak's
    /// startup rule exactly.
    #[test]
    fn a_governor_does_not_judge_a_decoder_that_never_ran_fast() {
        let mut g = BacklogGovernor::new(60);
        let start = Instant::now();
        for n in 1..FIRST_JUDGMENT {
            let at = start + Duration::from_millis(n * 100);
            assert!(output_at(&mut g, 150_000, n as u32, at).is_none());
        }
        // The 90th picture is the first judgeable one, and the streak
        // is long past both the picture count and duration requirements.
        assert!(matches!(
            output_at(
                &mut g,
                150_000,
                FIRST_JUDGMENT as u32,
                start + Duration::from_millis(FIRST_JUDGMENT * 100)
            ),
            Some(Flush::Held { .. })
        ));
    }

    /// The Gitrebase7 bug class with the learned tail gone, judged at
    /// the witness level with fabricated latencies so the arithmetic —
    /// not the clock — is what is under test. A hold whose pictures
    /// jitter across the bar (60 ms and 44 ms alternating around the
    /// 50 ms bar at 60 fps) never builds a streak, but the rolling
    /// mean climbs over the bar as the window fills with the hold:
    /// 240 baseline pictures at 10 ms, then 228 jittering pictures
    /// leave the mean at 49.9 ms — under the bar, no flush — and the
    /// 229th pushes it to 50.1 ms. The sustained backstop flushes;
    /// nothing earlier could have raised the bar to hide it, because
    /// the bar never moves.
    #[test]
    fn a_governor_jittering_hold_flushes_on_the_mean_alone() {
        let mut g = BacklogGovernor::new(60);
        let start = Instant::now();
        // The window (240 pictures at 60 fps) fills with a known 10 ms
        // mean; the codec proves fast on the first picture.
        for n in 1..=240 {
            assert!(output_at(&mut g, 10_000, n, start).is_none());
        }
        // 228 jittering pictures: the streak never passes one, and the
        // window mean stays under the bar (49.9 ms on the 228th).
        let mut jitter_us = 60_000;
        for n in 241..=240 + 228 {
            assert!(output_at(&mut g, jitter_us, n, start).is_none());
            jitter_us = if jitter_us == 60_000 { 44_000 } else { 60_000 };
        }
        // The 229th pushes the mean over the bar: the sustained
        // backstop flushes it, carrying the mean.
        assert!(matches!(
            output_at(&mut g, jitter_us, 240 + 229, start),
            Some(Flush::Sustained { mean_us }) if mean_us > g.threshold_us
        ));
    }

    /// The Gitrebase7 hold, replayed: a decoder settling into 89–99 ms
    /// per picture — every one over the 50 ms bar at 60 fps. The old
    /// learned tail lifted the bar above these frames after a startup
    /// spike and masked the hold for 23 s. With no learned state there
    /// is nothing to lift the bar, so the streak flushes on the third
    /// held picture — no prior spike to unlearn, no waiting for the
    /// four-second window. This is the masking bug, designed out.
    #[test]
    fn a_gitrebase7_shaped_hold_flushes_within_three_pictures() {
        let mut g = BacklogGovernor::new(60);
        let start = Instant::now();
        // A real session proves fast before any hold; so does this one.
        assert!(output_at(&mut g, 10_000, 1, start).is_none());
        // 89 and 99 ms alternating: Gitrebase7's held range. Every
        // picture is over the bar, so the streak builds on each one.
        let mut held_us = 89_000;
        for n in 2..=4 {
            let at = start + Duration::from_millis(u64::from(n - 1) * 50);
            let flush = output_at(&mut g, held_us, n, at);
            held_us = if held_us == 89_000 { 99_000 } else { 89_000 };
            if n < 4 {
                assert!(flush.is_none(), "two held pictures are not yet a streak");
            } else {
                assert!(matches!(flush, Some(Flush::Held { .. })), "the third flushes");
            }
        }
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
        let stats = sink.stats();
        sink.attach_failure_handler(Box::new(move |reason| send_error.send(reason).unwrap()));
        sink.attach_keyframe_requester(KeyframeRequester::new(move |cause| send_idr.send(cause).unwrap()));
        sink.setup(H264, 1280, 720, 60).unwrap();
        sink.submit(frame(1, true));
        assert_eq!(
            errors.recv_timeout(Duration::from_secs(1)).unwrap(),
            "no usable video output"
        );
        assert!(stats.decoder_failed.load(Ordering::Relaxed));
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
