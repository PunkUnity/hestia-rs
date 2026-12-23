//! H.264 and HEVC through GStreamer's hardware decoders, for Linux boards
//! without VA-API: V4L2 (stateless and stateful drivers: Raspberry Pi,
//! Rockchip, Allwinner, i.MX, Snapdragon...) and Rockchip MPP.
//!
//! The GStreamer calls live in a small C library (`gst/hestia-gst.c`, built
//! by `scripts/build-gst-decoder.sh`) that the packages ship in `lib/` beside
//! the executable and that is opened at run time. GStreamer and the board's
//! plugins stay optional: without them, this decoder is not offered.
//!
//! The probe decodes the reference clip of each codec with each decoder in
//! turn and keeps the first that returns every picture without waiting for a
//! later one (once per run: the answer doesn't change).
//!
//! Decoding is pipelined: access units go in without waiting for their
//! pictures, because a hardware decoder can take longer than a frame time
//! over each picture and still keep up. The pipeline wakes the decoder thread
//! when a picture is ready, and the picture's timestamp finds the timing of
//! its own access unit. Pictures come back as NV12 or I420 planes that go to
//! the GPU renderer or the CPU conversion like OpenH264's.

use std::collections::VecDeque;
use std::ffi::{CStr, c_char, c_int, c_void};
use std::path::PathBuf;
use std::ptr::NonNull;
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use hestia_stream::{EncodedFrame, VideoCodec, VideoFormat};
use libloading::Library;
use log::{debug, info, warn};

use crate::decode::{DecodeStats, DecodedFrame, FrameDecoder, FrameTiming, OutputWaker};
use crate::native_picture::{GpuOutput, PlanarOutput, Yuv420Planes};
use crate::video_decoder::DecoderChoice;
use crate::{Colorimetry, benchmark};

const LIBRARY: &str = "libhestia-gst.so.0";
/// `HESTIA_GST_ABI` in `hestia-gst.c`.
const ABI: u32 = 2;

/// Access units given to a pipeline whose pictures have not come back: enough
/// to overlap the decoder's stages. A decoder too slow for the stream always
/// holds this many, and the keyframe after a backlog waits behind them, so
/// more only adds delay. At most `MAX_PICTURES` in `hestia-gst.c`.
const MAX_IN_FLIGHT: usize = 3;
/// How long the decoder may go without returning a picture it owes. The
/// first one also waits for the pipeline to start.
const FIRST_PICTURE: Duration = Duration::from_secs(1);
const NEXT_PICTURE: Duration = Duration::from_millis(500);
/// How often a full pipeline is checked for errors (a picture ends the wait).
const FULL_WAIT: Duration = Duration::from_millis(20);
/// How long a picture may take in the probe.
const TRIAL_PICTURE: Duration = Duration::from_millis(250);
/// HEVC pipelines in a row that fail without giving a picture before the
/// stream ends. H.264 goes to OpenH264 after the first.
const FAILED_PIPELINES: u32 = 3;

/// The C library's decoder table, in its order.
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(not(all(test, feature = "openh264")), allow(dead_code))]
pub(crate) enum Backend {
    V4l2Stateless = 0,
    V4l2 = 1,
    RockchipMpp = 2,
    /// FFmpeg's software decoder, giving I420, then NV12. From here on they
    /// test the library and are never offered.
    Software = 3,
    SoftwareNv12 = 4,
    /// 20 ms of latency, 100 pictures per second.
    SoftwareSlow = 5,
    /// Returns pictures only once later access units arrive.
    SoftwareHolding = 6,
    /// Returns no picture.
    SoftwareSilent = 7,
    /// Fails after a few pictures.
    SoftwareFailing = 8,
}

impl Backend {
    const HARDWARE: [Backend; 3] = [Backend::V4l2Stateless, Backend::V4l2, Backend::RockchipMpp];

    fn name(self) -> &'static str {
        match self {
            Backend::V4l2Stateless => "V4L2 stateless (hardware, GStreamer)",
            Backend::V4l2 => "V4L2 (hardware, GStreamer)",
            Backend::RockchipMpp => "Rockchip MPP (hardware, GStreamer)",
            _ => "FFmpeg (software, GStreamer, testing)",
        }
    }
}

#[repr(C)]
struct Picture {
    data: [*const u8; 3],
    stride: [i32; 3],
    width: u32,
    height: u32,
    nv12: u32,
}

struct Api {
    open: unsafe extern "C" fn(u32, u32, u32, extern "C" fn(*mut c_void), *mut c_void) -> *mut c_void,
    push: unsafe extern "C" fn(*mut c_void, *const u8, usize, u64) -> c_int,
    pull: unsafe extern "C" fn(*mut c_void, u64, *mut u64) -> c_int,
    map: unsafe extern "C" fn(*mut c_void, *mut Picture) -> c_int,
    error: unsafe extern "C" fn(*const c_void) -> *const c_char,
    close: unsafe extern "C" fn(*mut c_void),
    _library: Library,
}

impl Api {
    fn get() -> Result<&'static Api, &'static str> {
        static API: OnceLock<Result<Api, String>> = OnceLock::new();
        API.get_or_init(Api::load).as_ref().map_err(String::as_str)
    }

    fn load() -> Result<Api, String> {
        // HESTIA_GST_LIBRARY: a library built elsewhere (tests, development).
        let path = std::env::var_os("HESTIA_GST_LIBRARY").map(PathBuf::from).or_else(|| {
            let bundled = std::env::current_exe().ok()?.with_file_name("lib").join(LIBRARY);
            bundled.is_file().then_some(bundled)
        });
        // SAFETY: the library's initialisers only register GLib types. A
        // system copy is found by SONAME, like the packaged one.
        let library = match &path {
            Some(path) => unsafe { Library::new(path) },
            None => unsafe { Library::new(LIBRARY) },
        }
        .map_err(|e| e.to_string())?;
        // SAFETY: the signatures mirror hestia-gst.c at the checked ABI. The
        // library stays loaded for the process (the API is a static).
        unsafe {
            let abi = library
                .get::<unsafe extern "C" fn() -> u32>(b"hestia_gst_abi\0")
                .map_err(|e| e.to_string())?;
            if abi() != ABI {
                return Err(format!("{LIBRARY} has ABI {}, this build needs {ABI}", abi()));
            }
            Ok(Api {
                open: *library.get(b"hestia_gst_open\0").map_err(|e| e.to_string())?,
                push: *library.get(b"hestia_gst_push\0").map_err(|e| e.to_string())?,
                pull: *library.get(b"hestia_gst_pull\0").map_err(|e| e.to_string())?,
                map: *library.get(b"hestia_gst_map\0").map_err(|e| e.to_string())?,
                error: *library.get(b"hestia_gst_error\0").map_err(|e| e.to_string())?,
                close: *library.get(b"hestia_gst_close\0").map_err(|e| e.to_string())?,
                _library: library,
            })
        }
    }
}

/// An access unit whose picture has not come back.
struct InFlight {
    number: u64,
    pushed_at: Instant,
    keyframe: bool,
    /// None once a reset has made its picture unwanted.
    timing: Option<FrameTiming>,
}

/// One GStreamer pipeline, from `appsrc` to an NV12 or I420 `appsink`.
struct Pipeline {
    api: &'static Api,
    handle: NonNull<c_void>,
    /// What `wake` gets: at a fixed address, and dropped after the handle.
    _waker: Box<Option<OutputWaker>>,
    /// Nanoseconds between access units' timestamps, which number them.
    period: u64,
    pushed: u64,
    in_flight: VecDeque<InFlight>,
    last_output: Option<Instant>,
    /// The timing of the picture last pulled, while it is still to be shown.
    ready: Option<FrameTiming>,
    /// A wanted picture never came, so those after it are damaged until the
    /// next keyframe's.
    gap: bool,
    /// Whether a picture reached the caller's frame.
    shown: bool,
}

/// Called from GStreamer's threads.
extern "C" fn wake(waker: *mut c_void) {
    // SAFETY: `Pipeline::_waker`, which outlives the pipeline's threads.
    if let Some(waker) = unsafe { &*waker.cast::<Option<OutputWaker>>() } {
        waker();
    }
}

// SAFETY: a pipeline handle is used by one thread at a time (it moves with
// the decoder to the decoding thread). GStreamer objects are thread-safe.
unsafe impl Send for Pipeline {}

/// One decoded picture, borrowed from the pipeline until its next call.
struct Picture420<'a> {
    planes: Yuv420Planes<'a>,
    width: usize,
    height: usize,
}

impl Pipeline {
    fn open(
        api: &'static Api,
        backend: Backend,
        codec: VideoCodec,
        fps: u32,
        waker: Option<OutputWaker>,
    ) -> Result<Self, String> {
        let fps = fps.max(1);
        let hevc = u32::from(codec == VideoCodec::Hevc);
        let waker = Box::new(waker);
        // SAFETY: the backend is an index into the library's table, and the
        // waker is kept until after the pipeline is closed.
        let handle = unsafe { (api.open)(backend as u32, hevc, fps, wake, (&raw const *waker).cast_mut().cast()) };
        Ok(Self {
            api,
            handle: NonNull::new(handle)
                .ok_or_else(|| format!("{}: GStreamer or its decoder plugin is unavailable", backend.name()))?,
            _waker: waker,
            period: 1_000_000_000 / u64::from(fps),
            pushed: 0,
            in_flight: VecDeque::with_capacity(MAX_IN_FLIGHT),
            last_output: None,
            ready: None,
            gap: false,
            shown: false,
        })
    }

    fn error(&self) -> String {
        // SAFETY: the library keeps a NUL-terminated message.
        let error = unsafe { CStr::from_ptr((self.api.error)(self.handle.as_ptr())) };
        error.to_string_lossy().into_owned()
    }

    /// Feeds an access unit without waiting for its picture.
    fn push(&mut self, data: &[u8], keyframe: bool, timing: Option<FrameTiming>) -> Result<(), String> {
        let time = self.pushed * self.period;
        // SAFETY: `data` outlives the call (the library copies it).
        if unsafe { (self.api.push)(self.handle.as_ptr(), data.as_ptr(), data.len(), time) } < 0 {
            return Err(self.error());
        }
        self.in_flight.push_back(InFlight {
            number: self.pushed,
            pushed_at: Instant::now(),
            keyframe,
            timing,
        });
        self.pushed += 1;
        Ok(())
    }

    /// Takes the next picture and returns its access unit, if one comes
    /// within `wait`. An access unit still in flight that was fed before
    /// that one gave no picture: without B-frames, they come out in order.
    fn pull(&mut self, wait: Duration) -> Result<Option<InFlight>, String> {
        loop {
            let mut time = 0;
            // SAFETY: plain values; it replaces the last picture, whose planes
            // borrow `self`.
            match unsafe { (self.api.pull)(self.handle.as_ptr(), wait.as_nanos() as u64, &mut time) } {
                1 => {}
                0 => return Ok(None),
                _ => return Err(self.error()),
            }
            // The picture it was for is gone.
            self.ready = None;
            // Rounded: some V4L2 drivers keep microseconds.
            let number = time.saturating_add(self.period / 2) / self.period;
            if number >= self.pushed {
                // No timestamp, or not one of ours.
                continue;
            }
            while let Some(input) = self.in_flight.pop_front_if(|input| input.number <= number) {
                self.gap &= !input.keyframe;
                if input.number == number {
                    // It cannot decode this stream's keyframes.
                    if self.gap && self.last_output.is_none() {
                        return Err("no picture came out for the first access unit".into());
                    }
                    self.last_output = Some(Instant::now());
                    return Ok(Some(input));
                }
                self.gap |= input.timing.is_some();
            }
        }
    }

    /// Takes every picture that is ready and keeps the newest one wanted.
    /// Returns how many wanted ones it replaced.
    fn collect(&mut self, mut wait: Duration) -> Result<u64, String> {
        let mut replaced = 0;
        loop {
            let had_picture = self.ready.is_some();
            let Some(input) = self.pull(wait)? else {
                return Ok(replaced);
            };
            wait = Duration::ZERO;
            replaced += u64::from(had_picture);
            self.ready = input.timing.map(|mut timing| {
                timing.codec_output_at = Instant::now();
                timing
            });
        }
    }

    /// Whether only a new keyframe can repair the picture: a decoder may drop
    /// a damaged access unit without an error.
    fn needs_keyframe(&self) -> bool {
        self.gap && !self.in_flight.iter().any(|input| input.keyframe)
    }

    /// When the decoder is late with the oldest picture it owes.
    fn late_at(&self) -> Option<Instant> {
        let oldest = self.in_flight.front()?.pushed_at;
        Some(match self.last_output {
            Some(last) => oldest.max(last) + NEXT_PICTURE,
            None => oldest + FIRST_PICTURE,
        })
    }

    fn check_late(&self) -> Result<(), String> {
        match self.late_at() {
            Some(late) if Instant::now() >= late => Err("no picture came out in time".into()),
            _ => Ok(()),
        }
    }

    /// Makes the pictures of everything fed so far unwanted.
    fn discard(&mut self) {
        self.ready = None;
        self.gap = false;
        for input in &mut self.in_flight {
            input.timing = None;
        }
    }

    /// The planes of the last picture taken.
    fn picture(&mut self) -> Result<Picture420<'_>, String> {
        let mut picture = Picture {
            data: [std::ptr::null(); 3],
            stride: [0; 3],
            width: 0,
            height: 0,
            nv12: 0,
        };
        // SAFETY: the picture stays mapped until the next call on this
        // pipeline, which needs `&mut self` while the planes borrow `self`.
        if unsafe { (self.api.map)(self.handle.as_ptr(), &mut picture) } < 0 {
            return Err(self.error());
        }
        let (width, height) = (picture.width as usize, picture.height as usize);
        let (cw, ch) = (width.div_ceil(2), height.div_ceil(2));
        // `w`: bytes per row.
        let plane = |i: usize, w: usize, h: usize| -> Result<(&[u8], usize), String> {
            let stride = usize::try_from(picture.stride[i]).map_err(|_| "negative stride")?;
            if picture.data[i].is_null() || stride < w || h == 0 {
                return Err(format!("bad plane {i}: {w}x{h}, stride {stride}"));
            }
            // SAFETY: the mapped plane holds `h` rows of `stride` bytes; the
            // last row is only read up to the picture's width.
            Ok((
                unsafe { std::slice::from_raw_parts(picture.data[i], stride * (h - 1) + w) },
                stride,
            ))
        };
        let (y, y_stride) = plane(0, width, height)?;
        let planes = if picture.nv12 != 0 {
            let (uv, uv_stride) = plane(1, cw * 2, ch)?;
            Yuv420Planes::Nv12 {
                y,
                uv,
                y_stride,
                uv_stride,
            }
        } else {
            let (u, u_stride) = plane(1, cw, ch)?;
            let (v, v_stride) = plane(2, cw, ch)?;
            Yuv420Planes::I420 {
                y,
                u,
                v,
                y_stride,
                u_stride,
                v_stride,
            }
        };
        Ok(Picture420 { planes, width, height })
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        // SAFETY: the handle came from `open` and is closed once.
        unsafe { (self.api.close)(self.handle.as_ptr()) };
    }
}

/// Whether `backend` decodes the reference clip nearest this size without
/// holding pictures back: alone, each picture must come out before the next
/// access unit goes in. The rest go in together, as in a stream whose
/// decoder takes longer than a frame time.
fn trial(api: &'static Api, backend: Backend, codec: VideoCodec, width: u32, height: u32) -> Result<(), String> {
    let units = benchmark::reference_access_units(codec, width, height)?;
    let size = benchmark::reference_size(codec, width, height);
    let mut pipeline = Pipeline::open(api, backend, codec, 60, None)?;
    let expect = |pipeline: &mut Pipeline, i: usize| {
        let wait = if i == 0 { FIRST_PICTURE } else { TRIAL_PICTURE };
        match pipeline.pull(wait).map_err(|e| format!("picture {i}: {e}"))? {
            Some(input) if input.number == i as u64 => {}
            Some(input) => return Err(format!("picture {} instead of {i}", input.number)),
            None => return Err(format!("picture {i} did not come out")),
        }
        let picture = pipeline.picture().map_err(|e| format!("picture {i}: {e}"))?;
        if Some((picture.width as u32, picture.height as u32)) != size {
            return Err(format!("picture {i} is {}x{}", picture.width, picture.height));
        }
        Ok(())
    };
    let (alone, together) = units.split_at(units.len().min(4));
    for (i, unit) in alone.iter().enumerate() {
        pipeline.push(unit, i == 0, None)?;
        expect(&mut pipeline, i)?;
    }
    let together = &together[..together.len().min(MAX_IN_FLIGHT)];
    for unit in together {
        pipeline.push(unit, false, None)?;
    }
    (alone.len()..alone.len() + together.len()).try_for_each(|i| expect(&mut pipeline, i))
}

/// The first hardware decoder of each codec that GStreamer offers and that
/// passes the trial.
pub(crate) fn probe(colorimetry: Colorimetry, output: Option<Arc<GpuOutput>>) -> Option<DecoderChoice> {
    static FOUND: OnceLock<Vec<(VideoCodec, Backend)>> = OnceLock::new();
    let api = Api::get()
        .inspect_err(|e| debug!("GStreamer decoders unavailable: {e}"))
        .ok()?;
    // In the order VA-API offers them.
    let backends = FOUND.get_or_init(|| {
        let find = |codec| {
            let backend = Backend::HARDWARE.into_iter().find(|&backend| {
                trial(api, backend, codec, 1280, 720)
                    .inspect_err(|e| debug!("{} {codec:?}: {e}", backend.name()))
                    .is_ok()
            })?;
            info!("video decoder available: {} {codec:?}", backend.name());
            Some((codec, backend))
        };
        [VideoCodec::H264, VideoCodec::Hevc]
            .into_iter()
            .filter_map(find)
            .collect()
    });
    if backends.is_empty() {
        return None;
    }
    let formats = backends
        .iter()
        .map(|&(codec, _)| VideoFormat {
            codec,
            ten_bit: false,
            yuv444: false,
        })
        .collect();
    let decoder = GstDecoder::new(api, backends.clone(), colorimetry, output);
    Some((Box::new(decoder), formats))
}

pub(crate) struct GstDecoder {
    api: &'static Api,
    /// The decoder of each codec on offer (never empty).
    backends: Vec<(VideoCodec, Backend)>,
    codec: VideoCodec,
    /// None after an error, until the next access unit (a keyframe).
    pipeline: Option<Pipeline>,
    fps: u32,
    output: PlanarOutput,
    waker: Option<OutputWaker>,
    stats: Option<Arc<DecodeStats>>,
    /// Pipelines in a row that failed without giving a picture.
    failures: u32,
    failed: Option<String>,
}

impl GstDecoder {
    fn new(
        api: &'static Api,
        backends: Vec<(VideoCodec, Backend)>,
        colorimetry: Colorimetry,
        output: Option<Arc<GpuOutput>>,
    ) -> Self {
        Self {
            api,
            codec: backends[0].0,
            backends,
            pipeline: None,
            fps: 60,
            output: PlanarOutput::new(colorimetry, output),
            waker: None,
            stats: None,
            failures: 0,
            failed: None,
        }
    }

    fn backend(&self) -> Backend {
        let of_codec = self.backends.iter().find(|(codec, _)| *codec == self.codec);
        of_codec.unwrap_or(&self.backends[0]).1
    }

    fn open(&self) -> Result<Pipeline, String> {
        Pipeline::open(self.api, self.backend(), self.codec, self.fps, self.waker.clone())
    }

    fn count_replaced(&self, count: u64) {
        if let Some(stats) = &self.stats {
            stats.copies_skipped.fetch_add(count, Ordering::Relaxed);
        }
    }

    /// Feeds one access unit, first waiting for room if the decoder is behind.
    fn feed(&mut self, frame: &EncodedFrame, mut timing: FrameTiming) -> Result<(), String> {
        let mut pipeline = match self.pipeline.take() {
            Some(pipeline) => pipeline,
            None => self.open()?,
        };
        let mut replaced = 0;
        let fed = (|| {
            replaced += pipeline.collect(Duration::ZERO)?;
            pipeline.check_late()?;
            while pipeline.in_flight.len() >= MAX_IN_FLIGHT {
                replaced += pipeline.collect(FULL_WAIT)?;
                pipeline.check_late()?;
            }
            timing.codec_input_at = Instant::now();
            pipeline.push(&frame.data, frame.keyframe, Some(timing))?;
            replaced += pipeline.collect(Duration::ZERO)?;
            Ok(())
        })();
        self.pipeline = Some(pipeline);
        self.count_replaced(replaced);
        fed
    }

    /// Copies the newest picture taken into `out`.
    fn show(&mut self, out: &mut DecodedFrame) -> Result<Option<FrameTiming>, String> {
        let Some(pipeline) = &mut self.pipeline else {
            return Ok(None);
        };
        let Some(timing) = pipeline.ready.take() else {
            return Ok(None);
        };
        let picture = pipeline.picture()?;
        self.output.write(picture.planes, picture.width, picture.height, out)?;
        pipeline.shown = true;
        Ok(Some(timing))
    }

    /// Ends a call that fed or collected: the newest picture, or the error.
    fn finish(&mut self, result: Result<(), String>, out: &mut DecodedFrame) -> Result<Option<FrameTiming>, String> {
        if result.is_ok()
            && let Some(pipeline) = &mut self.pipeline
            && pipeline.needs_keyframe()
        {
            // The pipeline itself is healthy, so it stays open.
            pipeline.discard();
            return Err("no picture came out for an access unit".into());
        }
        result.and_then(|()| self.show(out)).or_else(|e| self.give_up(e))
    }

    /// Gives the pipeline up after an error; the next keyframe opens another.
    fn give_up<T>(&mut self, why: String) -> Result<T, String> {
        let worked = self.pipeline.take().is_some_and(|pipeline| pipeline.shown);
        self.failures = if worked { 0 } else { self.failures + 1 };
        let software_next = cfg!(feature = "openh264") && self.codec == VideoCodec::H264;
        if self.failures >= if software_next { 1 } else { FAILED_PIPELINES } {
            self.failed = Some(format!("{} cannot decode this stream: {why}", self.backend().name()));
        }
        Err(why)
    }
}

impl FrameDecoder for GstDecoder {
    fn name(&self) -> &'static str {
        self.backend().name()
    }

    fn supports(&self, format: VideoFormat) -> bool {
        self.backends.iter().any(|(codec, _)| *codec == format.codec) && !format.ten_bit && !format.yuv444
    }

    fn configure(&mut self, format: VideoFormat, width: u32, height: u32, fps: u32) -> Result<(), String> {
        if !self.supports(format) {
            return Err(format!("{} cannot decode {format:?}", self.name()));
        }
        self.codec = format.codec;
        self.fps = fps.max(1);
        self.failures = 0;
        self.failed = None;
        self.pipeline = None;
        // Nothing takes over from HEVC mid-stream, so find out now whether it
        // works near this size: the host can still send another codec.
        if format.codec != VideoCodec::H264 {
            trial(self.api, self.backend(), format.codec, width, height)?;
        }
        self.pipeline = Some(self.open()?);
        Ok(())
    }

    fn reset(&mut self) -> Result<(), String> {
        self.pipeline = None;
        Ok(())
    }

    /// The pipeline is healthy after a backlog, and what follows starts with
    /// a keyframe: only the pictures still to come are unwanted.
    fn restart(&mut self) -> Result<bool, String> {
        match &mut self.pipeline {
            Some(pipeline) => {
                pipeline.discard();
                Ok(false)
            }
            None => Ok(true),
        }
    }

    fn attach_output_waker(&mut self, waker: OutputWaker) {
        self.waker = Some(waker);
    }

    fn attach_stats(&mut self, stats: Arc<DecodeStats>) {
        self.stats = Some(stats);
    }

    fn terminal_error(&self) -> Option<&str> {
        self.failed.as_deref()
    }

    /// `MAX_IN_FLIGHT` pictures, each waiting for those before it.
    fn limits_in_flight(&self) -> bool {
        true
    }

    /// Pictures wake the decoder thread; this only notices missing ones.
    fn output_poll_interval(&self) -> Option<Duration> {
        let late = self.pipeline.as_ref()?.late_at()?;
        Some(
            late.saturating_duration_since(Instant::now())
                .max(Duration::from_millis(1)),
        )
    }

    fn drain_output(&mut self, out: &mut DecodedFrame) -> Result<Option<FrameTiming>, String> {
        let Some(pipeline) = &mut self.pipeline else {
            return Ok(None);
        };
        let collected = pipeline
            .collect(Duration::ZERO)
            .and_then(|replaced| pipeline.check_late().map(|()| replaced));
        let collected = collected.map(|replaced| self.count_replaced(replaced));
        self.finish(collected, out)
    }

    fn decode(&mut self, frame: &EncodedFrame, out: &mut DecodedFrame) -> Result<bool, String> {
        let now = Instant::now();
        self.decode_timed(frame, out, FrameTiming::new(frame, now, now))
            .map(|t| t.is_some())
    }

    fn decode_timed(
        &mut self,
        frame: &EncodedFrame,
        out: &mut DecodedFrame,
        timing: FrameTiming,
    ) -> Result<Option<FrameTiming>, String> {
        if let Some(why) = &self.failed {
            return Err(why.clone());
        }
        let mut fed = self.feed(frame, timing);
        // A keyframe needs nothing from before it, so a pipeline that worked
        // until earlier frames broke it is no reason to lose this one.
        if let Err(e) = &fed
            && frame.keyframe
            && self.pipeline.as_ref().is_some_and(|pipeline| pipeline.shown)
        {
            warn!("{}: {e}. Opening it again", self.name());
            self.pipeline = None;
            fed = self.feed(frame, timing);
        }
        self.finish(fed, out)
    }
}

#[cfg(all(test, feature = "openh264"))]
mod tests {
    use openh264::formats::YUVSource;

    use std::sync::mpsc;

    use hestia_stream::{KeyframeRequester, VideoSink};

    use super::*;
    use crate::DecodingSink;
    use crate::decode::FrameBuffer;
    use crate::native_picture::{GpuRendererStatus, NativePicture};

    /// The picture's rows, `width` bytes each, plane by plane (Y, U, V).
    fn rows(picture: &Picture420<'_>) -> [Vec<Vec<u8>>; 3] {
        let (w, h) = (picture.width, picture.height);
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        let take = |plane: &[u8], stride: usize, width: usize, height: usize, step: usize| {
            (0..height)
                .map(|row| {
                    plane[row * stride..]
                        .iter()
                        .step_by(step)
                        .take(width)
                        .copied()
                        .collect()
                })
                .collect()
        };
        match picture.planes {
            Yuv420Planes::I420 {
                y,
                u,
                v,
                y_stride,
                u_stride,
                v_stride,
            } => [
                take(y, y_stride, w, h, 1),
                take(u, u_stride, cw, ch, 1),
                take(v, v_stride, cw, ch, 1),
            ],
            Yuv420Planes::Nv12 {
                y,
                uv,
                y_stride,
                uv_stride,
            } => [
                take(y, y_stride, w, h, 1),
                take(uv, uv_stride, cw, ch, 2),
                take(&uv[1..], uv_stride, cw, ch, 2),
            ],
        }
    }

    // The ignored tests need the library built and GStreamer's FFmpeg plugin
    // installed (gstreamer1.0-libav): `scripts/build-gst-decoder.sh DIR`, then
    // `HESTIA_GST_LIBRARY=DIR/libhestia-gst.so.0 cargo test -p hestia-media
    // gstreamer -- --ignored`.
    const CODECS: [VideoCodec; 2] = [VideoCodec::H264, VideoCodec::Hevc];

    fn format(codec: VideoCodec) -> VideoFormat {
        VideoFormat {
            codec,
            ten_bit: false,
            yuv444: false,
        }
    }

    fn decoder(backend: Backend, codec: VideoCodec) -> GstDecoder {
        let api = Api::get().expect("HESTIA_GST_LIBRARY");
        let mut decoder = GstDecoder::new(api, vec![(codec, backend)], Colorimetry::default(), None);
        // The trial has a test of its own, and most of these would fail it.
        decoder.codec = codec;
        decoder.pipeline = Some(decoder.open().unwrap());
        decoder
    }

    /// The clip over and over, numbered from 0 (every twelfth is a keyframe).
    fn frame(codec: VideoCodec, number: u32) -> EncodedFrame {
        let units = benchmark::reference_access_units(codec, 1280, 720).unwrap();
        let index = number as usize % units.len();
        EncodedFrame {
            frame_number: number,
            keyframe: index == 0,
            data: units[index].to_vec().into(),
            received_at: Instant::now(),
            idr_requested_at: None,
            loss_detected_at: None,
            host_latency: None,
        }
    }

    /// Feeds one frame and collects what comes out, by frame number.
    fn feed(decoder: &mut dyn FrameDecoder, frame: &EncodedFrame, shown: &mut Vec<u32>) -> Result<(), String> {
        let now = Instant::now();
        let mut out = DecodedFrame::default();
        if let Some(timing) = decoder.decode_timed(frame, &mut out, FrameTiming::new(frame, now, now))? {
            assert_eq!((out.width, out.height), (1280, 720));
            assert!(out.rgba().is_some());
            shown.push(timing.frame_number);
        }
        Ok(())
    }

    /// Collects output for `time`, or until an error.
    fn drain(decoder: &mut dyn FrameDecoder, time: Duration, shown: &mut Vec<u32>) -> Result<(), String> {
        let end = Instant::now() + time;
        while Instant::now() < end {
            let timing = decoder.drain_output(&mut DecodedFrame::default())?;
            shown.extend(timing.map(|timing| timing.frame_number));
            std::thread::sleep(Duration::from_millis(1));
        }
        Ok(())
    }

    #[test]
    #[ignore = "needs libhestia-gst and GStreamer's FFmpeg plugin"]
    fn gstreamer_pictures_match_openh264() {
        let api = Api::get().expect("HESTIA_GST_LIBRARY");
        for (backend, nv12) in [(Backend::Software, false), (Backend::SoftwareNv12, true)] {
            // H.264 decoding is exact: both decoders must give the same planes.
            let mut pipeline = Pipeline::open(api, backend, VideoCodec::H264, 60, None).unwrap();
            let mut reference = openh264::decoder::Decoder::new().unwrap();
            let units = benchmark::reference_access_units(VideoCodec::H264, 1920, 1080).unwrap();
            for (i, unit) in units.into_iter().enumerate() {
                pipeline.push(unit, i == 0, None).unwrap();
                assert_eq!(pipeline.pull(FIRST_PICTURE).unwrap().unwrap().number, i as u64);
                let picture = pipeline.picture().unwrap();
                assert_eq!(matches!(picture.planes, Yuv420Planes::Nv12 { .. }), nv12, "{backend:?}");
                let expected = reference.decode(unit).unwrap().expect("OpenH264 picture");
                let (w, h) = expected.dimensions();
                assert_eq!((picture.width, picture.height), (w, h), "{backend:?} picture {i}");
                let (y_stride, u_stride, v_stride) = expected.strides();
                let want = rows(&Picture420 {
                    planes: Yuv420Planes::I420 {
                        y: expected.y(),
                        u: expected.u(),
                        v: expected.v(),
                        y_stride,
                        u_stride,
                        v_stride,
                    },
                    width: w,
                    height: h,
                });
                assert!(rows(&picture) == want, "{backend:?} picture {i} differs from OpenH264");
            }
        }
    }

    #[test]
    #[ignore = "needs libhestia-gst and GStreamer's FFmpeg plugin"]
    fn gstreamer_trial_refuses_decoders_that_hold_pictures_back() {
        let api = Api::get().expect("HESTIA_GST_LIBRARY");
        for codec in CODECS {
            for backend in [Backend::Software, Backend::SoftwareNv12, Backend::SoftwareSlow] {
                trial(api, backend, codec, 1280, 720).unwrap_or_else(|e| panic!("{backend:?} {codec:?}: {e}"));
            }
            for (backend, why) in [
                (Backend::SoftwareHolding, "picture 0 did not come out"),
                (Backend::SoftwareSilent, "picture 0 did not come out"),
                (Backend::SoftwareFailing, "picture "),
            ] {
                let error = trial(api, backend, codec, 1280, 720).unwrap_err();
                assert!(error.starts_with(why), "{backend:?} {codec:?}: {error}");
            }
            // At the size of the stream too.
            trial(api, Backend::Software, codec, 2800, 1752).unwrap();
        }
    }

    /// Gives planes for the GPU: colour conversion without optimisations takes
    /// longer than a frame.
    fn planar(backend: Backend, codec: VideoCodec) -> GstDecoder {
        let mut decoder = decoder(backend, codec);
        let renderer = Arc::new(GpuRendererStatus::default());
        renderer.ready();
        let output = Arc::new(GpuOutput::new(renderer));
        decoder.output = PlanarOutput::new(Colorimetry::default(), Some(output));
        decoder
    }

    /// Pixels in the middle of a picture of the clip, to tell which access
    /// unit it was decoded from.
    fn signature(out: &DecodedFrame) -> Vec<u8> {
        match &out.buffer {
            FrameBuffer::Native(NativePicture::Planar(picture)) => picture.planes().0[1280 * 360..][..1280].to_vec(),
            _ => panic!("not planes"),
        }
    }

    fn clip_signatures(codec: VideoCodec) -> Vec<Vec<u8>> {
        let mut reference = planar(Backend::Software, codec);
        (0..12)
            .map(|n| {
                let mut out = DecodedFrame::default();
                let mut decoded = reference.decode(&frame(codec, n), &mut out).unwrap();
                while !decoded {
                    decoded = reference.drain_output(&mut out).unwrap().is_some();
                }
                signature(&out)
            })
            .collect()
    }

    /// An access unit that FFmpeg drops without an error from the element:
    /// the NAL unit header of a slice, then nonsense.
    fn damaged(codec: VideoCodec, number: u32) -> EncodedFrame {
        let mut frame = frame(codec, number);
        let mut data = match codec {
            VideoCodec::H264 => vec![0, 0, 0, 1, 0x41],
            _ => vec![0, 0, 0, 1, 0x02, 0x01],
        };
        data.extend([0xff; 64]);
        frame.data = data.into();
        frame
    }

    /// A decoder that takes 20 ms over each picture, but can overlap them,
    /// must keep up with 60 fps, and each picture must have the timing of its
    /// own access unit and be shown as soon as it is ready.
    #[test]
    #[ignore = "needs libhestia-gst and GStreamer's FFmpeg plugin"]
    fn gstreamer_slow_decoder_keeps_up() {
        const FRAMES: u32 = 120;
        for codec in CODECS {
            let clip = clip_signatures(codec);
            let (presented, pictures) = mpsc::channel();
            let presenter = move |out: &DecodedFrame| {
                let shown = (out.frame_number, out.received_at, Instant::now(), signature(out));
                presented.send(shown).unwrap();
            };
            let mut sink = DecodingSink::new(Box::new(planar(Backend::SoftwareSlow, codec)), Box::new(presenter));
            let stats = sink.stats();
            sink.setup(format(codec), 1280, 720, 60).unwrap();
            let start = Instant::now();
            let mut received = Vec::new();
            for n in 0..FRAMES {
                let due = start + Duration::from_secs_f64(f64::from(n) / 60.0);
                std::thread::sleep(due.saturating_duration_since(Instant::now()));
                let frame = frame(codec, n);
                received.push(frame.received_at);
                assert_eq!(sink.submit(frame), hestia_stream::SubmitResult::Ok);
            }
            std::thread::sleep(Duration::from_millis(200));
            sink.cleanup();
            let shown: Vec<_> = pictures.try_iter().collect();
            assert!(
                shown.len() as u32 >= FRAMES * 9 / 10,
                "{codec:?}: {} pictures",
                shown.len()
            );
            assert_eq!(stats.dropped.load(Ordering::Relaxed), 0);
            assert_eq!(stats.errors.load(Ordering::Relaxed), 0);
            assert!(shown.is_sorted_by_key(|(number, ..)| *number));
            assert_eq!(
                shown.last().unwrap().0,
                FRAMES - 1,
                "the last picture waits for nothing"
            );
            let mut latencies = Vec::new();
            for (number, received_at, at, pixels) in shown {
                assert_eq!(received_at, received[number as usize]);
                assert!(
                    pixels == clip[number as usize % 12],
                    "{codec:?}: wrong picture for {number}"
                );
                latencies.push(at - received_at);
            }
            latencies.sort_unstable();
            let median = latencies[latencies.len() / 2];
            println!("{codec:?}: {} pictures, median {median:?}", latencies.len());
            assert!(median < Duration::from_millis(40), "{codec:?}: median {median:?}");
        }
    }

    #[test]
    #[ignore = "needs libhestia-gst and GStreamer's FFmpeg plugin"]
    fn gstreamer_reset_discards_old_pictures_and_keeps_the_pipeline() {
        for codec in CODECS {
            let mut decoder = decoder(Backend::SoftwareSlow, codec);
            let mut shown = Vec::new();
            for n in 0..5 {
                feed(&mut decoder, &frame(codec, n), &mut shown).unwrap();
            }
            decoder.restart().unwrap();
            shown.clear();
            // Another keyframe, and enough after it to need the room the old
            // frames took.
            for n in 12..24 {
                feed(&mut decoder, &frame(codec, n), &mut shown).unwrap();
            }
            drain(&mut decoder, Duration::from_millis(300), &mut shown).unwrap();
            assert!(shown.iter().all(|n| *n >= 12), "{codec:?}: old pictures in {shown:?}");
            assert_eq!(shown.last(), Some(&23), "{codec:?}");
            let pipeline = decoder.pipeline.as_ref().unwrap();
            assert_eq!(pipeline.pushed, 5 + 12, "{codec:?}: the pipeline was opened again");
            assert!(pipeline.in_flight.is_empty());
            assert_eq!(decoder.output_poll_interval(), None);
        }
    }

    /// Pictures after a dropped access unit are damaged, so the stream must ask
    /// for a keyframe, but only once and without opening the pipeline again.
    #[test]
    #[ignore = "needs libhestia-gst and GStreamer's FFmpeg plugin"]
    fn gstreamer_dropped_access_unit_asks_for_a_keyframe() {
        let input = |codec, n, bad| if n == bad { damaged(codec, n) } else { frame(codec, n) };
        for codec in CODECS {
            // Straight to the decoder: an error, and the pipeline stays.
            let mut direct = decoder(Backend::Software, codec);
            let mut shown = Vec::new();
            let mut step = |n| {
                feed(&mut direct, &input(codec, n, 5), &mut shown)?;
                drain(&mut direct, Duration::from_millis(30), &mut shown)
            };
            let error = (0..12).try_for_each(&mut step).unwrap_err();
            assert_eq!(error, "no picture came out for an access unit", "{codec:?}");
            direct.restart().unwrap();
            for n in 12..15 {
                feed(&mut direct, &frame(codec, n), &mut shown).unwrap();
                drain(&mut direct, Duration::from_millis(30), &mut shown).unwrap();
            }
            assert_eq!(shown, [0, 1, 2, 3, 4, 12, 13, 14], "{codec:?}");
            assert!(direct.pipeline.as_ref().unwrap().pushed > 8, "{codec:?}: opened again");

            // A keyframe fed before the gap shows repairs it by itself.
            let mut slow = decoder(Backend::SoftwareSlow, codec);
            shown.clear();
            for n in 0..10 {
                feed(&mut slow, &frame(codec, n), &mut shown).unwrap();
            }
            drain(&mut slow, Duration::from_millis(200), &mut shown).unwrap();
            for n in 10..14 {
                feed(&mut slow, &input(codec, n, 10), &mut shown).unwrap();
            }
            drain(&mut slow, Duration::from_millis(200), &mut shown).unwrap();
            assert_eq!(shown.last(), Some(&13), "{codec:?}");

            // Without the first picture the pipeline has not worked at all.
            let mut first = decoder(Backend::Software, codec);
            feed(&mut first, &damaged(codec, 0), &mut shown).unwrap();
            let mut next = frame(codec, 0);
            next.keyframe = false;
            let error = feed(&mut first, &next, &mut shown)
                .and_then(|()| drain(&mut first, Duration::from_millis(200), &mut shown))
                .unwrap_err();
            assert_eq!(error, "no picture came out for the first access unit", "{codec:?}");
            assert_eq!(first.terminal_error().is_some(), codec == VideoCodec::H264);

            // The whole path, with OpenH264 ready to take over.
            let choice = (
                Box::new(planar(Backend::Software, codec)) as Box<dyn FrameDecoder>,
                vec![format(codec)],
            );
            let (decoder, _) = crate::linux_decoder::with_fallback(choice, Colorimetry::default(), None);
            let (presented, pictures) = mpsc::channel();
            let presenter = move |out: &DecodedFrame| presented.send((out.frame_number, signature(out))).unwrap();
            let mut sink = DecodingSink::new(decoder, Box::new(presenter));
            let (requested, requests) = mpsc::channel();
            sink.attach_keyframe_requester(KeyframeRequester::new(move |_| requested.send(()).unwrap()));
            let stats = sink.stats();
            sink.setup(format(codec), 1280, 720, 60).unwrap();
            for n in 0..24 {
                sink.submit(input(codec, n, 5));
                std::thread::sleep(Duration::from_millis(30));
            }
            sink.cleanup();
            assert_eq!(requests.try_iter().count(), 1, "{codec:?}");
            assert_eq!(stats.errors.load(Ordering::Relaxed), 1);
            assert!(stats.decoder.lock().unwrap().contains("GStreamer"));
            let clip = clip_signatures(codec);
            let shown: Vec<_> = pictures.try_iter().collect();
            assert_eq!(shown.last().unwrap().0, 23);
            for (number, pixels) in shown {
                assert!(!(5..12).contains(&number), "{codec:?}: {number} is damaged");
                assert!(pixels == clip[number as usize % 12], "{codec:?}: {number} is damaged");
            }
        }
    }

    #[test]
    #[ignore = "needs libhestia-gst and GStreamer's FFmpeg plugin"]
    fn gstreamer_failure_opens_a_new_pipeline() {
        for codec in CODECS {
            let mut decoder = decoder(Backend::SoftwareFailing, codec);
            // Each pipeline gives six pictures: never a permanent failure.
            for _ in 0..4 {
                let mut shown = Vec::new();
                let error = (0..12)
                    .try_for_each(|n| {
                        feed(&mut decoder, &frame(codec, n), &mut shown)?;
                        drain(&mut decoder, Duration::from_millis(30), &mut shown)
                    })
                    .unwrap_err();
                assert!(!shown.is_empty(), "{codec:?}: {error}");
                assert!(decoder.pipeline.is_none());
                assert_eq!(decoder.terminal_error(), None);
            }
        }
    }

    #[test]
    #[ignore = "needs libhestia-gst and GStreamer's FFmpeg plugin"]
    fn gstreamer_silent_decoder_fails_in_time() {
        // Full: waits for room, but not for ever.
        let mut silent = decoder(Backend::SoftwareSilent, VideoCodec::Hevc);
        let mut shown = Vec::new();
        for pipelines in 1..=FAILED_PIPELINES {
            let start = Instant::now();
            let fed = (0..12)
                .take_while(|&n| feed(&mut silent, &frame(VideoCodec::Hevc, n), &mut shown).is_ok())
                .count();
            assert_eq!(fed, MAX_IN_FLIGHT);
            assert!(start.elapsed() < FIRST_PICTURE * 2);
            assert_eq!(silent.terminal_error().is_some(), pipelines == FAILED_PIPELINES);
        }

        // H.264 that stops coming in: found without another access unit, and
        // OpenH264 takes over at the next keyframe.
        let silent = decoder(Backend::SoftwareSilent, VideoCodec::H264);
        let choice = (
            Box::new(silent) as Box<dyn FrameDecoder>,
            vec![format(VideoCodec::H264)],
        );
        let (mut decoder, _) = crate::linux_decoder::with_fallback(choice, Colorimetry::default(), None);
        decoder.configure(format(VideoCodec::H264), 1280, 720, 60).unwrap();
        feed(&mut *decoder, &frame(VideoCodec::H264, 0), &mut shown).unwrap();
        drain(&mut *decoder, FIRST_PICTURE * 2, &mut shown).unwrap_err();
        assert!(decoder.name().starts_with("OpenH264"));
        assert!(shown.is_empty());
        feed(&mut *decoder, &frame(VideoCodec::H264, 12), &mut shown).unwrap();
        assert_eq!(shown, [12]);
    }
}
