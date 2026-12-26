//! Android hardware decoding with `AMediaCodec`.
//!
//! The GPU path samples MediaCodec output directly. If a mode is unavailable
//! or fails during playback, try SDR pictures from the image reader, then
//! the codec's own planar/semi-planar buffers, then OpenH264 for H.264.
//! Low-latency keys keep supported codec components from holding frames back.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use hestia_stream::sink::{HdrMetadataSource, HdrStaticMetadata, VideoCodec};
use log::{info, warn};
use ndk::media::image_reader::{AcquireResult, Image, ImageFormat, ImageReader};
use ndk::media::media_codec::{
    DequeuedInputBufferResult, DequeuedOutputBufferInfoResult, MediaCodec, MediaCodecDirection, OutputBuffer,
};
use ndk::media::media_format::MediaFormat;
use ndk::native_window::NativeWindow;

use std::sync::Arc;
use std::sync::atomic::Ordering;

use ndk::hardware_buffer::HardwareBufferUsage;

use crate::DirectPacing;
use crate::color::{Colorimetry, Yuv420, yuv420_to_rgba};
use crate::decode::{DecodeStats, DecodedFrame, FrameBuffer, FrameDecoder, FrameTiming, LiveOutput};
use crate::gpu_video::{GpuOutput, GpuPicture, PlaneLayout, ReaderPicture, SharedReader};
use crate::native_picture::{NativePicture, PlanarPicture, PlanePool};
use crate::pacing::{DisplaySlot, ReleaseSchedule, VsyncClock};
use crate::{EncodedFrame, VideoFormat};

/// Bound time spent feeding one frame when the codec is under pressure.
///
/// After a network stall, frames arrive in a burst and the codec can stay
/// busy for longer than one frame. Giving up throws away a good frame, and
/// the reference chain with it, so the stream waits for a keyframe, which
/// takes a round trip or more on a slow link. Wait instead, while releasing
/// output, and give up only when the codec looks stuck (well under
/// `OUTPUT_STALL`, which switches outputs).
const INPUT_WAIT: Duration = Duration::from_millis(500);
const INPUT_RETRY: Duration = Duration::from_millis(4);
const OUTPUT_POLL: Duration = Duration::from_millis(2);
/// How far past the next refresh Smoothest pacing may queue pictures.
const SMOOTHEST_QUEUE_NS: i64 = 50_000_000;
const SLOW_OUTPUT_POLL: Duration = Duration::from_millis(8);
const FAST_POLL_WINDOW: Duration = Duration::from_millis(50);
const MAX_PENDING_FRAMES: usize = 32;
/// Try another output after repeated failures, including mid-stream.
const FAILURES_BEFORE_FALLBACK: u32 = 3;
const OUTPUT_STALL: Duration = Duration::from_secs(1);
/// A decoder that keeps refusing input is stuck even if each flush lets a
/// few pictures through: those reset `failures`, and each flush clears
/// `last_output`, so neither check would switch outputs.
const INPUT_FULL: &str = "decoder input is full after draining output";
const INPUT_STALLS_BEFORE_FALLBACK: usize = 3;
const INPUT_STALL_WINDOW: Duration = Duration::from_secs(10);
const BUFFER_FLAG_CODEC_CONFIG: u32 = 2;
/// How long the decoder waits for the direct video surface at start.
const DIRECT_SURFACE_WAIT: Duration = Duration::from_millis(1500);
const HDR_STATIC_INFO_KEY: &str = "hdr-static-info";

/// The system clock MediaCodec renders on (`System.nanoTime`), in ns.
pub(crate) fn monotonic_ns() -> i64 {
    // SAFETY: an all-zero timespec is valid, and the call only writes it.
    let mut now: libc::timespec = unsafe { std::mem::zeroed() };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
    now.tv_sec as i64 * 1_000_000_000 + now.tv_nsec as i64
}

/// What the codec's crop says about the frame it decoded. An encoder can
/// carry a wider picture than the one it shows, padded to a macroblock or a
/// level boundary, and the crop names the part that is the image. Saying so
/// once per stream keeps a host that encodes 4096x2160 and shows 3840x2160
/// from looking like a client that chopped the picture or letterboxed it.
/// Empty when the crop is the whole frame, which is the usual case.
fn crop_note(format: &MediaFormat) -> String {
    let (Some(left), Some(top), Some(right), Some(bottom)) = (
        format.i32("crop-left"),
        format.i32("crop-top"),
        format.i32("crop-right"),
        format.i32("crop-bottom"),
    ) else {
        return String::new();
    };
    let width = format.i32("width").unwrap_or(0);
    let height = format.i32("height").unwrap_or(0);
    if left == 0 && top == 0 && right + 1 == width && bottom + 1 == height {
        return String::new();
    }
    format!(
        " in a {}x{} coded frame, cropped at {},{}-{},{}",
        right + 1,
        bottom + 1,
        left,
        top,
        right,
        bottom
    )
}

// MediaCodecInfo.CodecCapabilities colour formats.
const COLOR_YUV420_PLANAR: i32 = 19;
const COLOR_YUV420_PACKED_PLANAR: i32 = 20;
const COLOR_YUV420_SEMI_PLANAR: i32 = 21;
const COLOR_YUV420_PACKED_SEMI_PLANAR: i32 = 39;
const COLOR_YUV420_FLEXIBLE: i32 = 0x7F42_0888;
/// Qualcomm's NV12 with 128-byte rows and 32-row planes.
const COLOR_QCOM_YUV420_SEMI_PLANAR_32M: i32 = 0x7FA3_0C04;

/// Where the codec puts its pictures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Output {
    /// The direct video surface behind the window: the system shows the
    /// pictures, the UI draws nothing (see `direct_video`).
    Direct,
    /// GPU buffers the UI draws directly (zero-copy).
    Gpu,
    /// An image reader's surface, read on the CPU.
    Images,
    /// The codec's own output buffers.
    Buffers,
}

enum DirectSurface {
    Ready,
    Hidden,
    Replaced,
}

/// Real-time decoding, no reordering delay (Android 11+ and vendors).
const LOW_LATENCY: &[(&str, i32)] = &[
    ("priority", 0),
    ("operating-rate", i16::MAX as i32),
    ("low-latency", 1),
    ("vendor.qti-ext-dec-low-latency.enable", 1),
    ("vendor.qti-ext-dec-picture-order.enable", 1),
    ("vendor.rtc-ext-dec-low-latency.enable", 1),
    ("vendor.low-latency.enable", 1),
    (
        "vendor.hisi-ext-low-latency-video-dec.video-scene-for-low-latency-req",
        1,
    ),
];

/// Affected Realtek Codec2 decoders can stop returning surface buffers with
/// Android's standard low-latency key. Use the vendor key for Direct video.
const REALTEK_DIRECT_LOW_LATENCY: &[(&str, i32)] = &[("vdec-lowlatency", 1)];

fn realtek_hdr_direct(format: VideoFormat, output: Output, component: Option<&str>) -> bool {
    format.codec == VideoCodec::Hevc
        && format.ten_bit
        && output == Output::Direct
        && component.is_some_and(|name| name.starts_with("c2.realtek."))
}

fn low_latency_keys(realtek_hdr: bool, plain: bool) -> &'static [(&'static str, i32)] {
    match (realtek_hdr, plain) {
        (true, true) => &[],
        (true, false) => REALTEK_DIRECT_LOW_LATENCY,
        (false, _) => LOW_LATENCY,
    }
}

fn mime(codec: VideoCodec) -> Option<&'static str> {
    match codec {
        VideoCodec::H264 => Some("video/avc"),
        VideoCodec::Hevc => Some("video/hevc"),
        VideoCodec::Av1 => Some("video/av01"),
        VideoCodec::PyroWave => None,
    }
}

/// The codec and the image reader it renders into. Neither is `Send` in
/// the ndk crate, but both may be used from any thread one at a time, and
/// only the decoder thread uses them after setup.
struct Running {
    codec: MediaCodec,
    output: Output,
    realtek_hdr: bool,
    /// The image reader and its surface (kept referenced while the codec
    /// renders to it); none with buffer output. Shared with the GPU
    /// pictures still out, which must not outlive it.
    images: Option<(Arc<SharedReader>, NativeWindow)>,
    /// Buffer output's picture layout, from the codec's output format.
    layout: Option<BufferLayout>,
    width: i32,
    height: i32,
    pts_us: u64,
    frame_us: u64,
    pending: VecDeque<(u64, FrameTiming)>,
    /// Output in release order, awaiting an image from the reader.
    rendered: VecDeque<(u64, FrameTiming)>,
    /// Direct output: the surface rendered to (None while it's gone) and
    /// its generation, to follow it when the helper replaces it.
    direct: Option<(u64, Option<NativeWindow>)>,
    direct_measurement: Option<crate::direct_video::Measurement>,
    pacing: Option<(VsyncClock, ReleaseSchedule)>,
    /// Which pacing design this run uses: Balanced drains with the
    /// advancing schedule, Smoothest keeps the bounded queue.
    pacing_mode: DirectPacing,
    /// Paced output: how far past the next refresh pictures may queue.
    queue_limit_ns: i64,
    hdr_metadata: Option<HdrStaticMetadata>,
    /// Image-reader output that can hand its planes to a renderer: that
    /// renderer, plus the plane storage that circulates with its pictures.
    /// The renderer is asked again per picture, because it comes and goes with
    /// the window.
    planes: Option<(Arc<GpuOutput>, Arc<PlanePool>)>,
    /// Whether the last picture went out as planes rather than RGBA, which
    /// changes the name in the stream report.
    gpu_colour: bool,
    /// Whether the first picture already said where the colour conversion
    /// runs; that is worth one line per decoder run, not one per frame.
    planar_reported: bool,
    /// Diagnostic logs already emitted for pictures the codec produced
    /// whose pts matched no fed frame (first few only).
    unmatched_logged: u32,
}

// SAFETY: see the type's documentation.
unsafe impl Send for Running {}

impl Drop for Running {
    fn drop(&mut self) {
        if let Some(measurement) = &self.direct_measurement {
            if self
                .direct
                .as_ref()
                .is_some_and(|(generation, _)| !crate::direct_video::is_current(*generation))
            {
                measurement.surface_changed();
            }
            measurement.end_codec();
        }
        let _ = self.codec.stop();
    }
}

pub struct MediaCodecDecoder {
    colorimetry: Colorimetry,
    components: Vec<(VideoCodec, Option<String>)>,
    /// Codecs whose decoder shows 10-bit HDR10 on this display. Offered as
    /// 10-bit only with direct video, the one output that hands the decoded
    /// picture to the system compositor as it is.
    ten_bit: Vec<VideoCodec>,
    dolby_decoder: Option<(String, u8)>,
    dolby_pending: bool,
    dolby_parameter_sets: Option<Vec<u8>>,
    hdr_metadata: Option<HdrMetadataSource>,
    running: Option<Running>,
    /// What `configure` was asked for, to restart the codec differently.
    config: Option<(VideoFormat, u32, u32, u32)>,
    last_output: Option<Instant>,
    last_input: Option<Instant>,
    failures: u32,
    /// The Realtek HEVC Main 10 decoder has used its one plain-settings attempt.
    plain_realtek_hdr: bool,
    /// One restart on the HDR surface before treating AV1 as unusable.
    restarted_direct_hdr: bool,
    /// Recent times the codec refused input for `INPUT_WAIT`.
    input_stalls: VecDeque<Instant>,
    /// Nothing left to try: every decode reports this.
    fatal: Option<String>,
    stats: Option<Arc<DecodeStats>>,
    gpu_output: Option<Arc<GpuOutput>>,
    pacing: DirectPacing,
    /// Strict GPU-only: only outputs that stay in GPU memory, no software
    /// decoder (see [`FrameDecoder::require_gpu_output`]).
    strict: bool,
    /// Software decoder used when the hardware one can't be set up or its
    /// pictures can't be read (H.264).
    #[cfg(feature = "openh264")]
    fallback: Option<crate::software_h264::OpenH264Decoder>,
}

impl MediaCodecDecoder {
    /// Standalone probe for consumers that cannot query Java's codec list.
    pub fn probe(colorimetry: Colorimetry) -> Option<Self> {
        let components = [VideoCodec::Hevc, VideoCodec::H264, VideoCodec::Av1]
            .into_iter()
            .filter(|&codec| mime(codec).and_then(MediaCodec::from_decoder_type).is_some())
            .map(|codec| (codec, None))
            .collect();
        Self::new(colorimetry, components, None)
    }

    pub fn with_components(
        colorimetry: Colorimetry,
        components: Vec<(VideoCodec, String)>,
        gpu_output: Option<Arc<GpuOutput>>,
    ) -> Option<Self> {
        let components = components
            .into_iter()
            .filter(|(codec, _)| mime(*codec).is_some())
            .map(|(codec, name)| (codec, Some(name)))
            .collect();
        Self::new(colorimetry, components, gpu_output)
    }

    fn new(
        colorimetry: Colorimetry,
        components: Vec<(VideoCodec, Option<String>)>,
        gpu_output: Option<Arc<GpuOutput>>,
    ) -> Option<Self> {
        (!components.is_empty()).then_some(Self {
            colorimetry,
            components,
            ten_bit: Vec::new(),
            dolby_decoder: None,
            dolby_pending: false,
            dolby_parameter_sets: None,
            hdr_metadata: None,
            running: None,
            config: None,
            last_output: None,
            last_input: None,
            failures: 0,
            plain_realtek_hdr: false,
            restarted_direct_hdr: false,
            input_stalls: VecDeque::new(),
            fatal: None,
            stats: None,
            gpu_output,
            pacing: DirectPacing::Immediate,
            strict: false,
            #[cfg(feature = "openh264")]
            fallback: None,
        })
    }

    pub(crate) fn with_dolby_vision(mut self, decoder: Option<(String, u8)>) -> Self {
        self.dolby_decoder = decoder;
        self
    }

    /// Offer `codecs` as 10-bit too (HDR10 through direct video).
    pub(crate) fn with_ten_bit(mut self, codecs: Vec<VideoCodec>) -> Self {
        self.ten_bit = codecs;
        self
    }

    /// The caller fills `ten_bit` only for streams that use direct video,
    /// so this does not check `direct_video::wanted()`: that flag is set
    /// when the stream starts, after the launch has read `formats()`.
    /// `start()` still refuses 10-bit on any other output.
    fn decodes_ten_bit(&self, codec: VideoCodec) -> bool {
        self.ten_bit.contains(&codec)
    }

    pub(crate) fn with_pacing(mut self, pacing: DirectPacing) -> Self {
        self.pacing = pacing;
        self
    }

    pub fn formats(&self) -> Vec<VideoFormat> {
        let mut codecs: Vec<_> = self.components.iter().map(|(codec, _)| *codec).collect();
        if cfg!(feature = "openh264") && !codecs.contains(&VideoCodec::H264) {
            codecs.push(VideoCodec::H264);
        }
        // 10-bit first: a stream that asks for HDR takes the first match.
        let mut formats: Vec<_> = codecs
            .iter()
            .filter(|&&codec| self.decodes_ten_bit(codec))
            .map(|&codec| VideoFormat {
                codec,
                ten_bit: true,
                yuv444: false,
            })
            .collect();
        formats.extend(codecs.into_iter().map(|codec| VideoFormat {
            codec,
            ten_bit: false,
            yuv444: false,
        }));
        formats
    }

    fn start(
        &self,
        format: VideoFormat,
        width: u32,
        height: u32,
        fps: u32,
        output: Output,
        component: Option<&str>,
    ) -> Result<Running, String> {
        let dolby = self.dolby_parameter_sets.as_ref().zip(self.dolby_decoder.as_ref());
        let (mime, component) = if let Some((_, (decoder, _))) = dolby {
            if output != Output::Direct {
                return Err("Dolby Vision requires direct video".into());
            }
            ("video/dolby-vision", Some(decoder.as_str()))
        } else {
            (mime(format.codec).ok_or("not a MediaCodec format")?, component)
        };
        if format.ten_bit && output != Output::Direct {
            return Err(format!("10-bit {mime} is shown through direct video only"));
        }
        let create_codec = || {
            match component {
                Some(name) => MediaCodec::from_codec_name(name),
                None => MediaCodec::from_decoder_type(mime),
            }
            .ok_or_else(|| format!("no decoder for {}", component.unwrap_or(mime)))
        };
        let mut codec = create_codec()?;
        let (w, h) = (width as i32, height as i32);
        let direct = match output {
            Output::Direct => {
                let (generation, window) =
                    crate::direct_video::wait_for_surface(DIRECT_SURFACE_WAIT).ok_or("no direct video surface")?;
                Some((generation, window))
            }
            _ => None,
        };
        let reader = match output {
            // A few buffers: one being drawn, one waiting, the codec's own.
            Output::Gpu => Some(
                ImageReader::new_with_usage(w, h, ImageFormat::PRIVATE, HardwareBufferUsage::GPU_SAMPLED_IMAGE, 4)
                    .map_err(|e| format!("GPU image reader: {e:?}"))?,
            ),
            Output::Images => {
                Some(ImageReader::new(w, h, ImageFormat::YUV_420_888, 4).map_err(|e| format!("image reader: {e:?}"))?)
            }
            Output::Buffers | Output::Direct => None,
        };
        let images = match reader {
            Some(reader) => {
                let window = reader.window().map_err(|e| format!("image reader surface: {e:?}"))?;
                Some((Arc::new(SharedReader(reader)), window))
            }
            None => None,
        };
        let realtek_hdr = dolby.is_none() && realtek_hdr_direct(format, output, component);
        let latency = if dolby.is_some() {
            &[]
        } else {
            low_latency_keys(realtek_hdr, self.plain_realtek_hdr)
        };
        if realtek_hdr {
            if self.plain_realtek_hdr {
                info!("MediaCodec Realtek HEVC Main 10 Direct: no low-latency keys");
            } else {
                info!("MediaCodec Realtek HEVC Main 10 Direct: asking for vdec-lowlatency only");
            }
        }
        let media = |color: Option<i32>| {
            let mut media = Self::media_format(mime, w, h, fps);
            if let Some((parameter_sets, (_, level))) = dolby {
                // Match the HEVC parameter sets and Dolby decoder record supplied by Android's MP4 extractor.
                media.set_buffer("csd-0", parameter_sets);
                media.set_buffer("csd-2", &hestia_stream::dolby_vision::configuration_record(*level));
                media.set_i32("profile", 0x100); // Android DolbyVisionProfileDvheSt
                media.set_i32("level", 1 << (*level - 1));
            }
            // MediaCodec reads colour from the bitstream. A Main 10 stream
            // can also carry SDR when the host output cannot switch to HDR.
            if let Some(color) = color {
                media.set_i32("color-format", color);
            }
            for &(key, value) in latency {
                media.set_i32(key, value);
            }
            media
        };
        match (&images, &direct) {
            (_, Some((_, window))) => codec
                .configure(&media(None), Some(window), MediaCodecDirection::Decoder)
                .map_err(|e| format!("configure {mime} for direct video: {e:?}"))?,
            (Some((_, window)), None) => codec
                .configure(&media(None), Some(window), MediaCodecDirection::Decoder)
                .map_err(|e| format!("configure {mime}: {e:?}"))?,
            // NV12 if the codec will convert to it (Codec2 does), else its own.
            (None, None) => {
                if codec
                    .configure(
                        &media(Some(COLOR_YUV420_SEMI_PLANAR)),
                        None,
                        MediaCodecDirection::Decoder,
                    )
                    .is_err()
                {
                    // A failed configure may leave the component unusable.
                    drop(codec);
                    codec = create_codec()?;
                    codec
                        .configure(&media(None), None, MediaCodecDirection::Decoder)
                        .map_err(|e| format!("configure {mime} for buffer output: {e:?}"))?;
                }
            }
        }
        let direct_measurement = self
            .stats
            .as_ref()
            .filter(|_| direct.is_some())
            .map(|stats| crate::direct_video::measure(&codec, stats.clone(), fps));
        // Image-reader output only, and only while the renderer is up: the
        // planes it hands over are drawn as they are, so nothing converts
        // them on the CPU.
        let planes = self
            .gpu_output
            .clone()
            .filter(|_| output == Output::Images)
            .map(|output| (output, Arc::new(PlanePool::default())));
        codec.start().map_err(|e| format!("start {mime}: {e:?}"))?;
        let paced = direct.is_some() && self.pacing != DirectPacing::Immediate;
        let pacing = paced.then(|| (VsyncClock::start(), ReleaseSchedule::default()));
        let (queue_limit_ns, pacing_label) = match self.pacing {
            _ if !paced => (0, ""),
            DirectPacing::Smoothest => (SMOOTHEST_QUEUE_NS, ", Smoothest pacing"),
            // Balanced always drains; it has no queue to limit.
            DirectPacing::Balanced => (0, ", Balanced pacing"),
            // Immediate never reaches here (paced is false for it); the arm
            // keeps the match total.
            DirectPacing::Immediate => (0, ""),
        };
        info!(
            "MediaCodec {} {w}x{h}@{fps} started ({output:?} output{pacing_label})",
            component.unwrap_or(mime)
        );
        Ok(Running {
            codec,
            output,
            realtek_hdr,
            images,
            layout: None,
            width: w,
            height: h,
            pts_us: 0,
            frame_us: (1_000_000 / u64::from(fps.max(1))).max(1),
            pending: VecDeque::with_capacity(MAX_PENDING_FRAMES),
            rendered: VecDeque::with_capacity(MAX_PENDING_FRAMES),
            direct: direct.map(|(generation, window)| (generation, Some(window))),
            direct_measurement,
            pacing,
            pacing_mode: self.pacing,
            queue_limit_ns,
            hdr_metadata: None,
            planes,
            gpu_colour: false,
            planar_reported: false,
            unmatched_logged: 0,
        })
    }

    fn media_format(mime: &str, w: i32, h: i32, fps: u32) -> MediaFormat {
        let mut media = MediaFormat::new();
        media.set_str("mime", mime);
        media.set_i32("width", w);
        media.set_i32("height", h);
        // One access unit must fit whole. A host IDR measured 2.2 MB on a
        // 4K/60 stream, and the host sizes its rate-limit buffer by bitrate,
        // not pixels, so a lower-resolution high-bitrate stream needs the same
        // room a 4K one does. w*h alone starves 720p/1080p.
        media.set_i32("max-input-size", (w * h).max(4 << 20));
        media.set_i32("frame-rate", fps.max(1) as i32);
        media
    }

    fn start_output(&mut self, outputs: &[Output], reason: &str) -> Result<(), String> {
        let (format, width, height, fps) = self.config.ok_or("decoder not configured")?;
        self.running = None; // Some devices allow only one decoder at a time.
        self.last_output = None;
        self.last_input = None;
        self.failures = 0;
        self.input_stalls.clear();
        let mut error = reason.to_owned();
        let kept: Vec<Output>;
        let outputs = if self.strict {
            kept = outputs
                .iter()
                .copied()
                .filter(|output| matches!(output, Output::Direct | Output::Gpu))
                .collect();
            if kept.is_empty() {
                error = format!("{reason}; Strict GPU-only allows no output that copies pictures");
            }
            &kept[..]
        } else {
            outputs
        };
        if let Some((_, component)) = self.components.iter().find(|(codec, _)| *codec == format.codec) {
            for &output in outputs {
                let component = component.as_deref();
                let realtek_hdr = realtek_hdr_direct(format, output, component);
                let mut attempt = self.start(format, width, height, fps, output, component);
                if let Err(first) = &attempt
                    && realtek_hdr
                    && !self.plain_realtek_hdr
                    && crate::direct_video::surface_generation().is_some()
                {
                    warn!(
                        "MediaCodec Realtek HEVC Main 10 Direct setup failed: {first}; retrying without latency options"
                    );
                    self.plain_realtek_hdr = true;
                    attempt = self.start(format, width, height, fps, output, component);
                }
                match attempt {
                    Ok(running) => {
                        self.running = Some(running);
                        return Ok(());
                    }
                    Err(e) => {
                        warn!("MediaCodec {output:?} output for {:?} failed: {e}", format.codec);
                        error = e;
                        if realtek_hdr {
                            break;
                        }
                    }
                }
            }
        }
        #[cfg(feature = "openh264")]
        if format.codec == VideoCodec::H264 && !self.strict {
            match crate::software_h264::OpenH264Decoder::new(self.colorimetry) {
                Ok(decoder) => {
                    warn!("MediaCodec unavailable ({error}); decoding H.264 in software");
                    self.note_failure();
                    self.fallback = Some(decoder);
                    return Ok(());
                }
                Err(e) => error = e,
            }
        }
        let hint = if format.ten_bit {
            " Try a lower stream resolution or frame rate."
        } else if format.codec == VideoCodec::H264 {
            ""
        } else {
            " Choose H.264 to try another decoder."
        };
        let detail = if error == reason {
            error
        } else {
            format!("{reason} ({error})")
        };
        let fatal = format!("{:?} decoder failed: {detail}.{hint}", format.codec);
        self.fatal = Some(fatal.clone());
        Err(fatal)
    }

    fn note_failure(&self) {
        if let Some(stats) = &self.stats {
            stats.decoder_failed.store(true, Ordering::Relaxed);
        }
    }

    fn fall_back(&mut self, why: &str) -> Result<(), String> {
        warn!("MediaCodec output failed: {why}");
        self.note_failure();
        if self.dolby_parameter_sets.take().is_some() {
            info!("Falling back from Dolby Vision to the HDR10 base layer");
            self.start_output(&[Output::Direct], why)?;
            self.report_decoder();
            return Ok(());
        }
        if self.running.as_ref().is_some_and(|running| running.realtek_hdr) {
            if self.plain_realtek_hdr {
                return self.start_output(&[], why);
            }
            // All the other outputs are SDR-only. Reopen the codec on the
            // same Direct surface and let the decode queue request an IDR.
            self.plain_realtek_hdr = true;
            info!("Restarting MediaCodec Realtek HEVC Main 10 Direct output");
            return self.start_output(&[Output::Direct], why);
        }
        if self
            .running
            .as_ref()
            .is_some_and(|running| running.output == Output::Gpu)
            && let Some(output) = &self.gpu_output
        {
            output.retire();
        }
        if let Some((format, _, _, _)) = self.config
            && format.ten_bit
            && self
                .running
                .as_ref()
                .is_some_and(|running| running.output == Output::Direct)
        {
            if self.restarted_direct_hdr {
                return self.start_output(&[], why);
            }
            // The other outputs cannot present Main 10. Reopen Direct
            // so the decoder can accept the recovery keyframe.
            self.restarted_direct_hdr = true;
            info!("Restarting MediaCodec {:?} Main 10 Direct output", format.codec);
            return self.start_output(&[Output::Direct], why);
        }
        let gpu = self.gpu_output.as_ref().is_some_and(|output| output.available());
        let outputs: &[_] = match self.running.as_ref().map(|r| r.output) {
            Some(Output::Direct) if gpu => &[Output::Gpu, Output::Images, Output::Buffers],
            Some(Output::Direct) => &[Output::Images, Output::Buffers],
            Some(Output::Gpu) => &[Output::Images, Output::Buffers],
            Some(Output::Images) => &[Output::Buffers],
            Some(Output::Buffers) | None => &[],
        };
        self.start_output(outputs, why)
    }
}

impl Running {
    fn update_hdr_metadata(&mut self, metadata: Option<HdrStaticMetadata>) {
        if metadata == self.hdr_metadata {
            return;
        }
        self.hdr_metadata = metadata;
        let Some(metadata) = metadata else { return };

        let mut parameters = MediaFormat::new();
        parameters.set_buffer(HDR_STATIC_INFO_KEY, &android_hdr_static_info(metadata));
        match self.codec.set_parameters(parameters) {
            Ok(()) => info!("MediaCodec accepted host HDR static metadata as a parameter"),
            Err(error) => warn!("MediaCodec declined host HDR static metadata: {error:?}"),
        }
    }

    fn flush(&mut self) -> Result<(), String> {
        self.codec
            .flush()
            .map_err(|e| format!("could not flush decoder: {e:?}"))?;
        if let Some(measurement) = &self.direct_measurement {
            measurement.codec_flushed();
        }
        // Keep timestamps monotonic across resets so an image already handed
        // to the reader cannot be mistaken for an output from the new IDR.
        self.pending.clear();
        self.rendered.clear();
        if let Some((_, schedule)) = &mut self.pacing {
            schedule.flushed();
        }
        Ok(())
    }

    fn sync_direct_surface(&mut self) -> Result<DirectSurface, String> {
        let Some((have, current)) = &self.direct else {
            return Ok(DirectSurface::Ready);
        };
        let (generation, window) = crate::direct_video::current();
        if *have == generation {
            return Ok(if current.is_some() {
                DirectSurface::Ready
            } else {
                DirectSurface::Hidden
            });
        }
        if let Some(measurement) = &self.direct_measurement {
            measurement.surface_changed();
        }
        let Some(window) = window else {
            // A destroyed SurfaceView can leave the codec's output blocked.
            // Stop feeding it until there is a window to bind.
            self.direct = Some((generation, None));
            self.pending.clear();
            return Ok(DirectSurface::Hidden);
        };
        self.codec
            .set_output_surface(&window)
            .map_err(|e| format!("direct video surface: {e:?}"))?;
        self.flush()?;
        self.direct = Some((generation, Some(window)));
        info!("direct video: following the new surface");
        Ok(DirectSurface::Replaced)
    }

    /// Queues one access unit; false when the codec had no free input buffer.
    fn feed(&mut self, data: &[u8], mut timing: FrameTiming, wait: Duration) -> Result<bool, String> {
        let mut input = match self.codec.dequeue_input_buffer(wait) {
            Ok(DequeuedInputBufferResult::Buffer(b)) => b,
            Ok(DequeuedInputBufferResult::TryAgainLater) => return Ok(false),
            Err(e) => return Err(format!("input buffer: {e:?}")),
        };
        let buffer = input.buffer_mut();
        if data.len() > buffer.len() {
            return Err(format!("frame of {} bytes > input buffer {}", data.len(), buffer.len()));
        }
        // The codec buffer comes back as MaybeUninit; the whole access unit
        // goes in with one memcpy rather than a byte at a time.
        //
        // SAFETY: MaybeUninit<u8> and u8 have the same size and alignment, the
        // destination is writable memory owned by the codec input buffer, and
        // `data.len()` bytes of it are checked to exist just above.
        unsafe { std::slice::from_raw_parts_mut(buffer.as_mut_ptr().cast::<u8>(), data.len()) }.copy_from_slice(data);
        self.pts_us += self.frame_us;
        self.codec
            .queue_input_buffer(input, 0, data.len(), self.pts_us, 0)
            .map_err(|e| format!("queue input: {e:?}"))?;
        timing.codec_input_at = Instant::now();
        if self.pending.len() == MAX_PENDING_FRAMES {
            self.pending.pop_front();
        }
        self.pending.push_back((self.pts_us, timing));
        Ok(true)
    }

    fn take_timing(pending: &mut VecDeque<(u64, FrameTiming)>, pts: u64) -> Option<FrameTiming> {
        let index = pending.iter().position(|(pending_pts, _)| *pending_pts == pts)?;
        pending.remove(index).map(|(_, timing)| timing)
    }

    /// A picture the codec produced whose pts matches no fed frame still
    /// awaiting output. Counts it and logs the first few with the pending
    /// queue's pts range, to tell an evicted frame (pts below the front), a
    /// duplicate (pts inside the range, already matched), or one the codec
    /// invented (pts above the back) from a fed frame. Takes the fields it
    /// touches as separate borrows so a dequeued output buffer (which borrows
    /// the codec) can stay alive across the call.
    fn note_unmatched_output(
        pending: &mut VecDeque<(u64, FrameTiming)>,
        logged: &mut u32,
        pts: u64,
        stats: Option<&DecodeStats>,
    ) {
        if let Some(stats) = stats {
            stats.codec_output_unmatched.fetch_add(1, Ordering::Relaxed);
        }
        if *logged < 5 {
            *logged += 1;
            let front = pending.front().map(|(pending_pts, _)| *pending_pts);
            let back = pending.back().map(|(pending_pts, _)| *pending_pts);
            warn!(
                "MediaCodec output pts {pts} matches no fed frame (pending {} frames, pts {front:?}..{back:?})",
                pending.len()
            );
        }
    }

    /// Buffer output: takes every finished picture, converts the newest
    /// into `out` (older ones go back unread) and returns its timing.
    fn drain_buffers(
        &mut self,
        colorimetry: Colorimetry,
        out: &mut DecodedFrame,
        stats: Option<&DecodeStats>,
    ) -> Result<Option<FrameTiming>, String> {
        let mut newest = None;
        loop {
            match self.codec.dequeue_output_buffer(Duration::ZERO) {
                Ok(DequeuedOutputBufferInfoResult::Buffer(buffer)) => {
                    // Codec configuration and empty buffers do not contain pictures.
                    if buffer.info().size() <= 0 || buffer.info().flags() & BUFFER_FLAG_CODEC_CONFIG != 0 {
                        self.codec
                            .release_output_buffer(buffer, false)
                            .map_err(|e| format!("release output: {e:?}"))?;
                        continue;
                    }
                    let pts = buffer.info().presentation_time_us() as u64;
                    let Some(mut timing) = Self::take_timing(&mut self.pending, pts) else {
                        self.codec
                            .release_output_buffer(buffer, false)
                            .map_err(|e| format!("release output: {e:?}"))?;
                        continue;
                    };
                    timing.codec_output_at = Instant::now();
                    if let Some((older, _)) = newest.replace((buffer, timing)) {
                        record_superseded(stats, 1);
                        self.codec
                            .release_output_buffer(older, false)
                            .map_err(|e| format!("release output: {e:?}"))?;
                    }
                }
                Ok(DequeuedOutputBufferInfoResult::OutputFormatChanged) => {
                    let format = self.codec.output_format();
                    match BufferLayout::from_format(|key| format.i32(key), (self.width, self.height)) {
                        Ok(layout) => {
                            info!("MediaCodec buffer output: {layout:?}");
                            self.layout = Some(layout);
                        }
                        Err(e) => {
                            warn!("MediaCodec buffer output: {e}");
                            self.layout = None;
                        }
                    }
                }
                Ok(DequeuedOutputBufferInfoResult::OutputBuffersChanged) => {}
                Ok(DequeuedOutputBufferInfoResult::TryAgainLater) => break,
                Err(e) => {
                    if let Some((buffer, _)) = newest.take() {
                        let _ = self.codec.release_output_buffer(buffer, false);
                    }
                    return Err(format!("output buffer: {e:?}"));
                }
            }
        }
        let Some((buffer, timing)) = newest else {
            return Ok(None);
        };
        let converted = (|| {
            if self.layout.is_none() {
                let format = self.codec.output_format();
                self.layout = Some(BufferLayout::from_format(
                    |key| format.i32(key),
                    (self.width, self.height),
                )?);
            }
            let layout = self.layout.as_ref().ok_or("no output buffer layout")?;
            // The NDK reports the amount of valid picture data in BufferInfo.
            let size = buffer.info().size() as usize;
            let data = buffer.buffer().get(..size).ok_or("incomplete decoder output buffer")?;
            layout.convert(data, colorimetry, out)
        })();
        self.codec
            .release_output_buffer(buffer, false)
            .map_err(|e| format!("release output: {e:?}"))?;
        converted?;
        Ok(Some(timing))
    }

    /// Release just the newest available picture to the image reader.
    fn drain_surface(&mut self, stats: Option<&DecodeStats>) -> Result<(), String> {
        let mut newest = None;
        loop {
            match self.codec.dequeue_output_buffer(Duration::ZERO) {
                Ok(DequeuedOutputBufferInfoResult::Buffer(buffer)) => {
                    let pts = buffer.info().presentation_time_us() as u64;
                    let timing = (buffer.info().flags() & BUFFER_FLAG_CODEC_CONFIG == 0)
                        .then(|| Self::take_timing(&mut self.pending, pts))
                        .flatten();
                    let Some(mut timing) = timing else {
                        self.codec
                            .release_output_buffer(buffer, false)
                            .map_err(|e| format!("release output: {e:?}"))?;
                        continue;
                    };
                    timing.codec_output_at = Instant::now();
                    if let Some((older, _, _)) = newest.replace((buffer, pts, timing)) {
                        record_superseded(stats, 1);
                        self.codec
                            .release_output_buffer(older, false)
                            .map_err(|e| format!("release output: {e:?}"))?;
                    }
                }
                Ok(DequeuedOutputBufferInfoResult::OutputFormatChanged) => {
                    let format = self.codec.output_format();
                    info!(
                        "MediaCodec output: {}x{} colour format {:?}{}",
                        format.i32("width").unwrap_or(0),
                        format.i32("height").unwrap_or(0),
                        format.i32("color-format"),
                        crop_note(&format),
                    );
                }
                Ok(DequeuedOutputBufferInfoResult::OutputBuffersChanged) => {}
                Ok(DequeuedOutputBufferInfoResult::TryAgainLater) => break,
                Err(e) => {
                    if let Some((buffer, _, _)) = newest {
                        let _ = self.codec.release_output_buffer(buffer, false);
                    }
                    return Err(format!("output buffer: {e:?}"));
                }
            }
        }
        if let Some((buffer, pts, timing)) = newest {
            self.codec
                .release_output_buffer_at_time(buffer, (pts * 1_000) as i64)
                .map_err(|e| format!("release output: {e:?}"))?;
            if self.rendered.len() == MAX_PENDING_FRAMES {
                self.rendered.pop_front();
            }
            self.rendered.push_back((pts, timing));
        }
        Ok(())
    }

    /// Direct output. Balanced pacing always drains: the newest decoded
    /// picture is released at once, for the next free refresh (see
    /// [`ReleaseSchedule::next`]). Smoothest keeps the
    /// queued design — each ready picture its own refresh, oldest first,
    /// within the mode's queue limit. Unpaced releases the newest picture
    /// now.
    fn drain_direct(
        &mut self,
        out: &mut DecodedFrame,
        stats: Option<&DecodeStats>,
    ) -> Result<Option<FrameTiming>, String> {
        let visible = self
            .direct
            .as_ref()
            .is_some_and(|(generation, window)| window.is_some() && crate::direct_video::is_current(*generation));
        if self.pacing_mode == DirectPacing::Balanced && self.pacing.is_some() {
            return self.drain_direct_balanced(out, stats, visible);
        }
        let mut paced = None;
        if visible
            && let Some((clock, schedule)) = &mut self.pacing
            && let Some((now, vsync, period)) = clock.latest()
        {
            learn_renders(self.direct_measurement.as_ref(), schedule, vsync, period);
            if let Some(stats) = stats {
                stats.saw_display_refresh(period as u64);
            }
            if schedule.room(now, vsync, period, self.queue_limit_ns) == 0 {
                return Ok(None);
            }
            paced = Some((now, vsync, period));
        }
        let mut ready = VecDeque::new();
        loop {
            match self.codec.dequeue_output_buffer(Duration::ZERO) {
                Ok(DequeuedOutputBufferInfoResult::Buffer(buffer)) => {
                    let pts = buffer.info().presentation_time_us() as u64;
                    let is_config = buffer.info().flags() & BUFFER_FLAG_CODEC_CONFIG != 0;
                    let timing = (!is_config)
                        .then(|| Self::take_timing(&mut self.pending, pts))
                        .flatten();
                    let Some(mut timing) = timing else {
                        if !is_config {
                            Self::note_unmatched_output(&mut self.pending, &mut self.unmatched_logged, pts, stats);
                        }
                        self.codec
                            .release_output_buffer(buffer, false)
                            .map_err(|e| format!("release output: {e:?}"))?;
                        continue;
                    };
                    timing.codec_output_at = Instant::now();
                    if visible && let Some(measurement) = &self.direct_measurement {
                        measurement.output(timing.codec_output_at);
                    }
                    ready.push_back((buffer, timing));
                    // Unpaced, only the newest picture is kept.
                    if paced.is_none() && ready.len() > 1 {
                        let (older, _) = ready.pop_front().expect("two pictures are ready");
                        self.discard_older(older, visible, stats)?;
                    }
                }
                Ok(DequeuedOutputBufferInfoResult::OutputFormatChanged) => {
                    let format = self.codec.output_format();
                    let transfer = format.i32("color-transfer");
                    if let Some(measurement) = &self.direct_measurement {
                        measurement.report_output_transfer(transfer);
                    }
                    info!(
                        "MediaCodec output: {}x{} colour format {:?}, standard {:?}, transfer {:?} (direct){}",
                        format.i32("width").unwrap_or(0),
                        format.i32("height").unwrap_or(0),
                        format.i32("color-format"),
                        format.i32("color-standard"),
                        transfer,
                        crop_note(&format),
                    );
                    if let Some(metadata) = self.hdr_metadata {
                        let info = android_hdr_static_info(metadata);
                        if format.buffer(HDR_STATIC_INFO_KEY) == Some(info.as_slice()) {
                            info!("MediaCodec output carries the host HDR static metadata");
                        }
                    }
                }
                Ok(DequeuedOutputBufferInfoResult::OutputBuffersChanged) => {}
                Ok(DequeuedOutputBufferInfoResult::TryAgainLater) => break,
                Err(e) => {
                    for (buffer, _) in ready {
                        let _ = self.codec.release_output_buffer(buffer, false);
                    }
                    return Err(format!("output buffer: {e:?}"));
                }
            }
        }
        if ready.is_empty() {
            return Ok(None);
        }
        let mut slot = None;
        if let Some((now, vsync, period)) = paced
            && let Some((_, schedule)) = &mut self.pacing
        {
            let (batch, first) = schedule.plan(now, vsync, period, ready.len(), self.queue_limit_ns);
            if let Some(stats) = stats {
                stats.paced_later.fetch_add(batch.later as u64, Ordering::Relaxed);
                stats
                    .paced_catch_up
                    .fetch_add(u64::from(batch.catch_up), Ordering::Relaxed);
            }
            for _ in 0..batch.discard {
                let (older, _) = ready.pop_front().expect("planned within the ready pictures");
                self.discard_older(older, visible, stats)?;
            }
            slot = Some(first);
        } else if visible && let Some((_, schedule)) = &self.pacing {
            slot = Some(schedule.unpaced(monotonic_ns()));
        }
        let released: Vec<i64> = ready
            .iter()
            .filter(|_| paced.is_some())
            .map(|(buffer, _)| buffer.info().presentation_time_us())
            .collect();
        let first = slot;
        let Some(&(_, timing)) = ready.front() else {
            return Ok(None);
        };
        let mut last = None;
        while let Some((buffer, timing)) = ready.pop_front() {
            if let Err(e) = self.release_direct(buffer, timing.host_time, visible, slot) {
                for (buffer, _) in ready {
                    let _ = self.codec.release_output_buffer(buffer, false);
                }
                return Err(e);
            }
            last = slot;
            slot = slot.map(DisplaySlot::following);
        }
        // Later output waits for the refresh after the last one taken.
        if let (Some(taken), Some((_, schedule))) = (last, &mut self.pacing) {
            schedule.released(taken);
            if let (Some((now, _, _)), Some(mut slot)) = (paced, first) {
                for pts in released {
                    schedule.expect_render(pts, now, slot);
                    slot = slot.following();
                }
            }
        }
        out.width = self.width as u32;
        out.height = self.height as u32;
        out.buffer = FrameBuffer::Direct;
        Ok(Some(timing))
    }

    /// Balanced pacing: always drain the codec, releasing the newest
    /// decoded picture for the next free refresh, or in place of the last
    /// one when that is too far away (see [`ReleaseSchedule::next`]).
    fn drain_direct_balanced(
        &mut self,
        out: &mut DecodedFrame,
        stats: Option<&DecodeStats>,
        visible: bool,
    ) -> Result<Option<FrameTiming>, String> {
        let mut newest = None;
        loop {
            match self.codec.dequeue_output_buffer(Duration::ZERO) {
                Ok(DequeuedOutputBufferInfoResult::Buffer(buffer)) => {
                    let pts = buffer.info().presentation_time_us() as u64;
                    let is_config = buffer.info().flags() & BUFFER_FLAG_CODEC_CONFIG != 0;
                    let timing = (!is_config)
                        .then(|| Self::take_timing(&mut self.pending, pts))
                        .flatten();
                    let Some(mut timing) = timing else {
                        if !is_config {
                            Self::note_unmatched_output(&mut self.pending, &mut self.unmatched_logged, pts, stats);
                        }
                        self.codec
                            .release_output_buffer(buffer, false)
                            .map_err(|e| format!("release output: {e:?}"))?;
                        continue;
                    };
                    timing.codec_output_at = Instant::now();
                    if visible && let Some(measurement) = &self.direct_measurement {
                        measurement.output(timing.codec_output_at);
                    }
                    if let Some((older, _)) = newest.replace((buffer, timing)) {
                        record_superseded(stats, 1);
                        let release = self.codec.release_output_buffer(older, false);
                        if let Some(measurement) = &self.direct_measurement {
                            if release.is_ok() {
                                measurement.discard_older(visible);
                            } else {
                                measurement.release_result(0, false, false);
                            }
                        }
                        release.map_err(|e| format!("release output: {e:?}"))?;
                    }
                }
                Ok(DequeuedOutputBufferInfoResult::OutputFormatChanged) => {
                    let format = self.codec.output_format();
                    let transfer = format.i32("color-transfer");
                    if let Some(measurement) = &self.direct_measurement {
                        measurement.report_output_transfer(transfer);
                    }
                    info!(
                        "MediaCodec output: {}x{} colour format {:?}, standard {:?}, transfer {:?} (direct){}",
                        format.i32("width").unwrap_or(0),
                        format.i32("height").unwrap_or(0),
                        format.i32("color-format"),
                        format.i32("color-standard"),
                        transfer,
                        crop_note(&format),
                    );
                    if let Some(metadata) = self.hdr_metadata {
                        let info = android_hdr_static_info(metadata);
                        if format.buffer(HDR_STATIC_INFO_KEY) == Some(info.as_slice()) {
                            info!("MediaCodec output carries the host HDR static metadata");
                        }
                    }
                }
                Ok(DequeuedOutputBufferInfoResult::OutputBuffersChanged) => {}
                Ok(DequeuedOutputBufferInfoResult::TryAgainLater) => break,
                Err(e) => {
                    if let Some((buffer, _)) = newest {
                        let _ = self.codec.release_output_buffer(buffer, false);
                    }
                    return Err(format!("output buffer: {e:?}"));
                }
            }
        }
        let Some((buffer, timing)) = newest else {
            return Ok(None);
        };
        let mut slot = None;
        let mut released_at = 0;
        if visible
            && let Some((clock, schedule)) = &mut self.pacing
            && let Some((now, vsync, period)) = clock.latest()
        {
            learn_renders(self.direct_measurement.as_ref(), schedule, vsync, period);
            let release = schedule.next(now, vsync, period);
            if let Some(stats) = stats {
                stats.saw_display_refresh(period as u64);
                let later = release.is_some_and(|release| release.later);
                stats.paced_later.fetch_add(u64::from(later), Ordering::Relaxed);
                let replaces = release.is_some_and(|release| release.replaces);
                stats.paced_catch_up.fetch_add(u64::from(replaces), Ordering::Relaxed);
            }
            slot = release.map(|release| release.slot);
            released_at = now;
        } else if visible && let Some((_, schedule)) = &self.pacing {
            released_at = monotonic_ns();
            slot = Some(schedule.unpaced(released_at));
        }
        let pts = buffer.info().presentation_time_us();
        // Visible buffers need a timestamp on the display clock. Use the
        // scheduled slot for Balanced, or the current time for immediate
        // presentation so that a burst does not queue stale pictures.
        let release = if visible {
            let target_ns = slot.map_or_else(monotonic_ns, |slot| slot.timestamp_ns);
            if let Some(measurement) = &self.direct_measurement {
                measurement.expect_callback(pts, target_ns, timing.host_time);
            }
            self.codec.release_output_buffer_at_time(buffer, target_ns)
        } else {
            self.codec.release_output_buffer(buffer, false)
        };
        if let Some(measurement) = &self.direct_measurement {
            measurement.release_result(pts, visible, release.is_ok());
        }
        release.map_err(|e| format!("release output: {e:?}"))?;
        if let (Some(slot), Some((_, schedule))) = (slot, &mut self.pacing) {
            schedule.released(slot);
            schedule.expect_render(pts, released_at, slot);
        }
        out.width = self.width as u32;
        out.height = self.height as u32;
        out.buffer = FrameBuffer::Direct;
        Ok(Some(timing))
    }

    /// Drops an older Direct picture without showing it.
    fn discard_older(
        &self,
        buffer: OutputBuffer<'_>,
        visible: bool,
        stats: Option<&DecodeStats>,
    ) -> Result<(), String> {
        record_superseded(stats, 1);
        let release = self.codec.release_output_buffer(buffer, false);
        if let Some(measurement) = &self.direct_measurement {
            if release.is_ok() {
                measurement.discard_older(visible);
            } else {
                measurement.release_result(0, false, false);
            }
        }
        release.map_err(|e| format!("release output: {e:?}"))
    }

    /// Releases a Direct picture: to the display at `slot` (or now when
    /// unpaced) while visible, otherwise unrendered.
    fn release_direct(
        &self,
        buffer: OutputBuffer<'_>,
        host_time: Option<u32>,
        visible: bool,
        slot: Option<DisplaySlot>,
    ) -> Result<(), String> {
        let pts = buffer.info().presentation_time_us();
        // Visible buffers need a timestamp on the display clock. Use the
        // scheduled slot when paced, or the current time for immediate
        // presentation so that a burst does not queue stale pictures.
        let release = if visible {
            let target_ns = slot.map_or_else(monotonic_ns, |slot| slot.timestamp_ns);
            if let Some(measurement) = &self.direct_measurement {
                measurement.expect_callback(pts, target_ns, host_time);
            }
            self.codec.release_output_buffer_at_time(buffer, target_ns)
        } else {
            self.codec.release_output_buffer(buffer, false)
        };
        if let Some(measurement) = &self.direct_measurement {
            measurement.release_result(pts, visible, release.is_ok());
        }
        release.map_err(|e| format!("release output: {e:?}"))
    }

    fn poll_picture(
        &mut self,
        out: &mut DecodedFrame,
        colorimetry: Colorimetry,
        stats: Option<&DecodeStats>,
    ) -> Result<Option<FrameTiming>, String> {
        if self.output == Output::Direct {
            return self.drain_direct(out, stats);
        }
        if self.images.is_none() {
            return self.drain_buffers(colorimetry, out, stats);
        }
        self.drain_surface(stats)?;
        let (reader, _) = self.images.as_ref().expect("surface output has a reader");
        let image = match reader
            .0
            .acquire_latest_image()
            .map_err(|e| format!("acquire image: {e:?}"))?
        {
            AcquireResult::Image(image) => image,
            AcquireResult::MaxImagesAcquired => {
                if let Some(stats) = stats {
                    stats.codec_image_reader_full.fetch_add(1, Ordering::Relaxed);
                }
                return Ok(None);
            }
            AcquireResult::NoBufferAvailable => return Ok(None),
        };
        let pts = image.timestamp().map_err(|e| format!("image timestamp: {e:?}"))? / 1_000;
        let Some(index) = self.rendered.iter().position(|(at, _)| *at == pts as u64) else {
            return Ok(None);
        };
        let (_, timing) = self
            .rendered
            .drain(..=index)
            .next_back()
            .expect("matched rendered image");
        record_superseded(stats, index as u64);
        if self.output == Output::Gpu {
            let picture = GpuPicture::new(image, reader.clone())?;
            out.width = picture.width;
            out.height = picture.height;
            out.buffer = FrameBuffer::Native(NativePicture::Android(picture));
            return Ok(Some(timing));
        }
        // With a renderer drawing, the picture goes out as planes: the same
        // pixels as the copy below, but the colour conversion is the
        // renderer's shader instead of a few tens of megabytes of CPU work.
        // Best of all, the renderer can upload the reader's own planes where
        // they lie, which costs no copy at all.
        let layout = PlaneLayout::read(&image, (self.width, self.height));
        let renderer = self.planes.as_ref().filter(|(output, _)| output.renderer_up());
        // Uploading the planes where they lie needs both sides to agree: the
        // renderer has not refused a borrowed plane, and this picture is a
        // shape it can sample. Otherwise it is handed a copy, and the shader
        // still does the colour conversion.
        let in_place = renderer.is_some_and(|(output, _)| output.uploads_planes_in_place())
            && layout.as_ref().is_some_and(PlaneLayout::can_borrow);
        if let (Some(layout), true) = (layout, in_place) {
            let picture = ReaderPicture::new(image, reader.clone(), colorimetry, layout);
            out.width = picture.width();
            out.height = picture.height();
            out.buffer = FrameBuffer::Native(NativePicture::Reader(picture));
            self.gpu_colour = true;
            self.report_planes("where they lie", true);
            return Ok(Some(timing));
        }
        let planes = match (renderer, layout) {
            (Some((_, pool)), Some(layout)) => read_planes(&image, pool, colorimetry, layout),
            _ => None,
        };
        self.report_planes("through the decoder's own buffers", planes.is_some());
        match planes {
            Some(picture) => {
                out.width = picture.width;
                out.height = picture.height;
                out.buffer = FrameBuffer::Native(NativePicture::Planar(picture));
                self.gpu_colour = true;
            }
            // No renderer, or planes the shape didn't promise: convert here.
            None => {
                self.gpu_colour = false;
                convert(&image, colorimetry, (self.width, self.height), out)?;
            }
        }
        Ok(Some(timing))
    }

    /// Says once how a read-back picture reaches the screen, so the log
    /// shows which of the three routes a stream took and why.
    fn report_planes(&mut self, route: &str, handed_over: bool) {
        if self.planar_reported {
            return;
        }
        self.planar_reported = true;
        if handed_over {
            info!("MediaCodec hands its planes to the renderer {route}");
            return;
        }
        match self.planes.as_ref() {
            None => info!("MediaCodec converts colour on the CPU: zero-copy video is off for this stream"),
            Some((output, _)) if !output.renderer_up() => {
                info!("MediaCodec converts colour on the CPU: the window's renderer is not drawing")
            }
            Some(_) => {
                warn!("MediaCodec converts colour on the CPU: the reader's planes were not the shape they promised")
            }
        }
    }
}

/// Records an input stall; true when enough came close together to give up
/// on this output.
fn record_input_stall(stalls: &mut VecDeque<Instant>, now: Instant) -> bool {
    while stalls
        .front()
        .is_some_and(|at| now.duration_since(*at) > INPUT_STALL_WINDOW)
    {
        stalls.pop_front();
    }
    stalls.push_back(now);
    if stalls.len() >= INPUT_STALLS_BEFORE_FALLBACK {
        stalls.clear();
        return true;
    }
    false
}

/// Hands the render times that came in since the last call to the pacing.
fn learn_renders(
    measurement: Option<&crate::direct_video::Measurement>,
    schedule: &mut ReleaseSchedule,
    vsync: i64,
    period: i64,
) {
    for (pts, render_ns) in measurement
        .into_iter()
        .flat_map(crate::direct_video::Measurement::take_rendered)
    {
        schedule.rendered(pts, render_ns, vsync, period);
    }
    if measurement.is_some_and(crate::direct_video::Measurement::repeats_requested_times) {
        schedule.forget_renders();
    }
}

fn record_superseded(stats: Option<&DecodeStats>, count: u64) {
    if count != 0
        && let Some(stats) = stats
    {
        stats.codec_output_superseded.fetch_add(count, Ordering::Relaxed);
    }
}

/// The image reader's picture as I420 planes in pooled storage, or None when
/// the planes aren't as expected; the caller converts on the CPU instead.
///
/// `ImageReader` reports `YUV_420_888` however the codec wrote it: three flat
/// planes, or chroma interleaved with a pixel stride of 2. Plane 1 is always
/// the blue-difference one and plane 2 the red-difference one whatever order
/// they are stored in, so copying by row and pixel stride is correct for both.
/// Like `convert`, it takes the crop's size and not its offset: a decoder
/// starts its picture at the top of the buffer, and pads the bottom and the
/// right instead. [`PlaneLayout::read`] already checked the strides and that
/// every plane reaches its last row.
fn read_planes(
    image: &Image,
    pool: &Arc<PlanePool>,
    colorimetry: Colorimetry,
    layout: PlaneLayout,
) -> Option<PlanarPicture> {
    let (width, height) = (layout.width, layout.height);
    let plane = |i| image.plane_data(i).ok();
    let (y, u, v) = (plane(0)?, plane(1)?, plane(2)?);
    let [y_stride, u_stride, v_stride] = layout.row_stride;
    let [_y_pixel, u_pixel, v_pixel] = layout.pixel_stride;
    let (cw, ch) = (width.div_ceil(2), height.div_ceil(2));
    let mut picture = PlanarPicture::allocate(pool, width as u32, height as u32, colorimetry);
    let data = picture.bytes_mut();
    let (dy, rest) = data.split_at_mut(width * height);
    let (du, dv) = rest.split_at_mut(cw * ch);
    copy_strided(y, y_stride, 1, width, dy);
    copy_strided(u, u_stride, u_pixel, cw, du);
    copy_strided(v, v_stride, v_pixel, cw, dv);
    Some(picture)
}

/// One plane into tightly packed storage, stepping by row and by pixel. `dst`
/// is the whole plane (`width` by as many rows as it holds); `read_planes`
/// checked that `src` reaches the last byte of every row.
fn copy_strided(src: &[u8], row: usize, pixel: usize, width: usize, dst: &mut [u8]) {
    for (y, out) in dst.chunks_exact_mut(width).enumerate() {
        let from = y * row;
        if pixel == 1 {
            out.copy_from_slice(&src[from..from + width]);
        } else {
            for (x, byte) in out.iter_mut().enumerate() {
                *byte = src[from + x * pixel];
            }
        }
    }
}

fn convert(
    image: &Image,
    colorimetry: Colorimetry,
    fallback: (i32, i32),
    out: &mut DecodedFrame,
) -> Result<(), String> {
    let err = |what: &str, e: ndk::media_error::MediaError| format!("{what}: {e:?}");
    let (width, height) = match image.crop_rect() {
        Ok(r) if r.right > r.left && r.bottom > r.top => (r.right - r.left, r.bottom - r.top),
        _ => fallback,
    };
    let plane = |i| image.plane_data(i).map_err(|e| err("plane", e));
    let row = |i| {
        image
            .plane_row_stride(i)
            .map(|s| s as usize)
            .map_err(|e| err("row stride", e))
    };
    let src = Yuv420 {
        y: plane(0)?,
        u: plane(1)?,
        v: plane(2)?,
        y_stride: row(0)?,
        u_stride: row(1)?,
        v_stride: row(2)?,
        uv_pixel_stride: image
            .plane_pixel_stride(1)
            .map(|s| s as usize)
            .map_err(|e| err("pixel stride", e))?,
        width: width as usize,
        height: height as usize,
    };
    if src.y.len() < src.y_stride * (src.height - 1) + src.width {
        return Err("luma plane smaller than the picture".into());
    }
    let pixels = out.reshape(width as u32, height as u32);
    yuv420_to_rgba(&src, colorimetry, pixels);
    Ok(())
}

impl FrameDecoder for MediaCodecDecoder {
    fn set_hevc_dolby_vision(&mut self, enabled: bool) {
        self.dolby_pending = enabled && self.dolby_decoder.is_some();
    }

    fn require_gpu_output(&mut self) -> Result<(), String> {
        if self.gpu_output.is_none() && !crate::direct_video::wanted() {
            return Err("Strict GPU-only needs GPU video or direct video. Turn one on in stream settings.".into());
        }
        self.strict = true;
        Ok(())
    }

    fn name(&self) -> &'static str {
        if self.dolby_parameter_sets.is_some() && self.running.is_some() {
            return "MediaCodec (Dolby Vision Profile 8.1, direct to the display)";
        }
        #[cfg(feature = "openh264")]
        if self.fallback.is_some() {
            return "OpenH264 (software; MediaCodec failed)";
        }
        match self.running.as_ref().map(|r| (r.output, r.gpu_colour)) {
            Some((Output::Direct, _)) => "MediaCodec (hardware, direct to the display)",
            Some((Output::Gpu, _)) => "MediaCodec (hardware, zero-copy to the GPU)",
            Some((Output::Buffers, _)) => "MediaCodec (hardware, buffer output)",
            // Read back from the image reader but handed over as planes, so
            // the renderer's shader does the colour conversion.
            Some((Output::Images, true)) => "MediaCodec (hardware, read back, colour on the GPU)",
            _ => "MediaCodec (hardware)",
        }
    }

    fn driver(&self) -> String {
        format!("MediaCodec {:?}", self.components)
    }

    fn supports(&self, format: VideoFormat) -> bool {
        (!format.ten_bit || self.decodes_ten_bit(format.codec))
            && !format.yuv444
            && (self.components.iter().any(|(codec, _)| *codec == format.codec)
                || (cfg!(feature = "openh264") && !self.strict && format.codec == VideoCodec::H264))
    }

    fn configure(&mut self, format: VideoFormat, width: u32, height: u32, fps: u32) -> Result<(), String> {
        self.config = Some((format, width, height, fps));
        self.fatal = None;
        self.plain_realtek_hdr = false;
        self.restarted_direct_hdr = false;
        let gpu = self.gpu_output.as_ref().is_some_and(|output| output.available());
        let outputs: &[_] = match (crate::direct_video::wanted(), gpu) {
            (true, true) => &[Output::Direct, Output::Gpu, Output::Images, Output::Buffers],
            (true, false) => &[Output::Direct, Output::Images, Output::Buffers],
            (false, true) => &[Output::Gpu, Output::Images, Output::Buffers],
            (false, false) => &[Output::Images, Output::Buffers],
        };
        self.start_output(outputs, "could not initialize video output")
    }

    fn configure_offscreen(
        &mut self,
        format: VideoFormat,
        width: u32,
        height: u32,
        fps: u32,
        live: LiveOutput,
    ) -> Result<(), String> {
        self.config = Some((format, width, height, fps));
        // A private ImageReader exercises surface output without binding the
        // activity's SurfaceView. Do not silently score a software fallback.
        let component = self
            .components
            .iter()
            .find(|(codec, _)| *codec == format.codec)
            .ok_or("no hardware decoder for the sample")?
            .1
            .as_deref();
        // Benchmark the route this stream would actually take: a renderer
        // that cannot import the decoder's buffer gets the image reader
        // instead. Direct video feeds a surface the system composes, and
        // there is no such surface before the app's window exists; an image
        // reader costs several times what the decoder does at 4K, so scoring
        // one would rank codecs by plumbing the stream never uses.
        let gpu = self.gpu_output.as_ref().is_some_and(|output| output.available());
        let output = match (live, gpu) {
            (LiveOutput::Surface, false) => return Err("direct video has no surface to decode into yet".into()),
            (LiveOutput::Surface, true) | (LiveOutput::Texture, true) => Output::Gpu,
            (LiveOutput::Texture, false) | (LiveOutput::Cpu, _) => Output::Images,
        };
        self.running = Some(self.start(format, width, height, fps, output, component)?);
        Ok(())
    }

    fn terminal_error(&self) -> Option<&str> {
        self.fatal.as_deref()
    }

    fn decode(&mut self, frame: &EncodedFrame, out: &mut DecodedFrame) -> Result<bool, String> {
        let now = Instant::now();
        self.decode_timed(frame, out, FrameTiming::new(frame, now, now))
            .map(|t| t.is_some())
    }

    fn attach_stats(&mut self, stats: Arc<DecodeStats>) {
        self.stats = Some(stats);
    }

    fn attach_hdr_metadata(&mut self, source: HdrMetadataSource) {
        self.hdr_metadata = Some(source);
    }

    fn output_poll_interval(&self) -> Option<Duration> {
        let running = self.running.as_ref()?;
        if running.pending.is_empty() && running.rendered.is_empty() {
            return None;
        }
        let elapsed = self.last_input?.elapsed();
        if elapsed >= OUTPUT_STALL {
            return None;
        }
        Some(if elapsed < FAST_POLL_WINDOW {
            OUTPUT_POLL
        } else {
            SLOW_OUTPUT_POLL
        })
    }

    /// Pictures queued to the codec whose output has not been dequeued
    /// yet — the in-flight count the held-decoder watch in `decode.rs`
    /// judges (see its IN_FLIGHT_* constants).
    fn in_flight(&self) -> usize {
        self.running.as_ref().map_or(0, |running| running.pending.len())
    }

    fn drain_output(&mut self, out: &mut DecodedFrame) -> Result<Option<FrameTiming>, String> {
        self.check_renderer()?;
        let Some(running) = self.running.as_mut() else {
            return Ok(None);
        };
        let result = match running.sync_direct_surface() {
            Ok(DirectSurface::Hidden) => return Ok(None),
            Ok(DirectSurface::Replaced) => return Err("direct video surface replaced; waiting for a keyframe".into()),
            Ok(DirectSurface::Ready) => running.poll_picture(out, self.colorimetry, self.stats.as_deref()),
            Err(e) => Err(e),
        };
        self.observe_output(result, false)
    }

    fn reset(&mut self) -> Result<(), String> {
        #[cfg(feature = "openh264")]
        if let Some(software) = &mut self.fallback {
            return software.reset();
        }
        let running = self.running.as_mut().ok_or("decoder not configured")?;
        match running.sync_direct_surface().and_then(|surface| match surface {
            DirectSurface::Ready => running.flush(),
            DirectSurface::Hidden | DirectSurface::Replaced => Ok(()),
        }) {
            Ok(()) => {}
            Err(e) => return self.fall_back(&e),
        }
        self.last_output = None;
        self.last_input = None;
        Ok(())
    }

    fn decode_timed(
        &mut self,
        frame: &EncodedFrame,
        out: &mut DecodedFrame,
        timing: FrameTiming,
    ) -> Result<Option<FrameTiming>, String> {
        #[cfg(feature = "openh264")]
        if let Some(software) = &mut self.fallback {
            return software.decode_timed(frame, out, timing);
        }
        if let Some(fatal) = &self.fatal {
            return Err(fatal.clone());
        }
        if self.dolby_pending && frame.keyframe {
            self.configure_dolby_from_keyframe(frame)?;
        }
        self.check_renderer()?;
        if let Some(running) = &mut self.running {
            match running.sync_direct_surface() {
                Ok(DirectSurface::Hidden) => {
                    self.last_input = None;
                    self.last_output = None;
                    self.failures = 0;
                    return Ok(None);
                }
                Ok(DirectSurface::Replaced) if !frame.keyframe => {
                    return Err("direct video surface replaced; waiting for a keyframe".into());
                }
                Ok(_) => {}
                Err(e) => return self.observe_output(Err(e), true),
            }
            if running.output == Output::Direct
                && self.dolby_parameter_sets.is_none()
                && self.config.is_some_and(|(format, _, _, _)| format.ten_bit)
                && let Some(source) = &self.hdr_metadata
            {
                let metadata = source.lock().unwrap_or_else(|p| p.into_inner()).metadata;
                running.update_hdr_metadata(metadata);
            }
        }
        let now = Instant::now();
        if self
            .last_input
            .replace(now)
            .is_none_or(|previous| now.duration_since(previous) >= OUTPUT_STALL)
        {
            self.last_output = Some(now);
        }
        let result = self.running_decode(frame, out, timing);
        self.observe_output(result, true)
    }
}

fn android_hdr_static_info(metadata: HdrStaticMetadata) -> [u8; 25] {
    let mut info = [0; 25];
    // Android prefixes the CTA Type 1 fields with descriptor ID 0.
    info[1..].copy_from_slice(&metadata.0);
    info
}

impl MediaCodecDecoder {
    fn report_decoder(&self) {
        if let Some(stats) = &self.stats {
            *stats.decoder.lock().unwrap_or_else(|p| p.into_inner()) = self.name();
        }
    }

    fn configure_dolby_from_keyframe(&mut self, frame: &EncodedFrame) -> Result<(), String> {
        self.dolby_pending = false;
        let Some((format, width, height, fps)) = self.config else {
            return Ok(());
        };
        let Some(parameter_sets) = hestia_stream::dolby_vision::parameter_sets(&frame.data) else {
            info!("The first keyframe had no usable Dolby Vision startup data. Keeping the HDR10 decoder");
            return Ok(());
        };
        self.running = None;
        self.dolby_parameter_sets = Some(parameter_sets);
        match self.start(format, width, height, fps, Output::Direct, None) {
            Ok(running) => {
                self.running = Some(running);
                info!("MediaCodec configured Dolby Vision Profile 8.1 on the direct surface");
                self.report_decoder();
                Ok(())
            }
            Err(error) => self.fall_back(&error),
        }
    }

    fn check_renderer(&mut self) -> Result<(), String> {
        if self.running.as_ref().is_some_and(|r| r.output == Output::Gpu)
            && let Some(why) = self.gpu_output.as_ref().and_then(|output| output.failure())
        {
            self.fall_back(&format!("GPU renderer: {why}"))?;
            return Err("switched video output; waiting for a keyframe".into());
        }
        Ok(())
    }

    fn observe_output(
        &mut self,
        result: Result<Option<FrameTiming>, String>,
        feeding: bool,
    ) -> Result<Option<FrameTiming>, String> {
        match &result {
            Ok(Some(_)) => {
                self.last_output = Some(Instant::now());
                self.failures = 0;
            }
            Ok(None) if feeding && self.last_output.is_some_and(|at| at.elapsed() >= OUTPUT_STALL) => {
                self.fall_back("packets arrive but the decoder produced no pictures for one second")?;
                return Err("recovering video output; waiting for a keyframe".into());
            }
            Err(e)
                if e == INPUT_FULL
                    && self.running.as_ref().is_some_and(|running| running.realtek_hdr)
                    && record_input_stall(&mut self.input_stalls, Instant::now()) =>
            {
                self.fall_back("the decoder refused input three times in ten seconds")?;
                return Err("recovering video output; waiting for a keyframe".into());
            }
            Err(e) => {
                self.failures += 1;
                if self.failures >= FAILURES_BEFORE_FALLBACK {
                    self.fall_back(e)?;
                }
            }
            Ok(None) => {}
        }
        result
    }

    fn running_decode(
        &mut self,
        frame: &EncodedFrame,
        out: &mut DecodedFrame,
        timing: FrameTiming,
    ) -> Result<Option<FrameTiming>, String> {
        let running = self.running.as_mut().ok_or("decoder not configured")?;
        let stats = self.stats.as_deref();
        let mut picture = None;
        if !running.feed(&frame.data, timing, Duration::ZERO)? {
            if let Some(stats) = stats {
                stats.codec_input_busy.fetch_add(1, Ordering::Relaxed);
            }
            let deadline = Instant::now() + INPUT_WAIT;
            loop {
                // Release output while waiting for input capacity. Some codecs
                // cannot make progress until the client returns a buffer.
                picture = running.poll_picture(out, self.colorimetry, stats)?.or(picture);
                let wait = deadline.saturating_duration_since(Instant::now()).min(INPUT_RETRY);
                if running.feed(&frame.data, timing, wait)? {
                    break;
                }
                if wait.is_zero() {
                    if let Some(stats) = stats {
                        stats.codec_input_timeouts.fetch_add(1, Ordering::Relaxed);
                    }
                    return Err(INPUT_FULL.into());
                }
            }
        }
        Ok(running.poll_picture(out, self.colorimetry, stats)?.or(picture))
    }
}

/// How the codec lays out a picture in its output buffers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BufferLayout {
    /// Interleaved U/V (NV12) rather than separate planes (I420).
    semi_planar: bool,
    color_format: i32,
    stride: usize,
    slice_height: usize,
    /// The visible picture inside the buffer.
    left: usize,
    top: usize,
    width: usize,
    height: usize,
}

fn align(v: i32, to: i32) -> i32 {
    (v + to - 1) / to * to
}

impl BufferLayout {
    /// From the output format's keys (`get`), `size` when it lacks them.
    fn from_format(get: impl Fn(&str) -> Option<i32>, size: (i32, i32)) -> Result<Self, String> {
        let width = get("width").filter(|&w| w > 0).unwrap_or(size.0);
        let height = get("height").filter(|&h| h > 0).unwrap_or(size.1);
        let color_format = get("color-format").unwrap_or(COLOR_YUV420_SEMI_PLANAR);
        let semi_planar = match color_format {
            COLOR_YUV420_PLANAR | COLOR_YUV420_PACKED_PLANAR => false,
            // Flexible in a buffer is the codec's native layout; NV12 is
            // what hardware decoders use.
            COLOR_YUV420_SEMI_PLANAR
            | COLOR_YUV420_PACKED_SEMI_PLANAR
            | COLOR_YUV420_FLEXIBLE
            | COLOR_QCOM_YUV420_SEMI_PLANAR_32M => true,
            other => return Err(format!("output colour format {other:#x} isn't supported")),
        };
        let (aligned_w, aligned_h) = if color_format == COLOR_QCOM_YUV420_SEMI_PLANAR_32M {
            (align(width, 128), align(height, 32))
        } else {
            (width, height)
        };
        let stride = get("stride").filter(|&s| s >= width).unwrap_or(aligned_w);
        let slice_height = get("slice-height").filter(|&s| s >= height).unwrap_or(aligned_h);
        let left = get("crop-left").unwrap_or(0).clamp(0, width - 1);
        let top = get("crop-top").unwrap_or(0).clamp(0, height - 1);
        let right = get("crop-right")
            .filter(|&r| r > left)
            .unwrap_or(width - 1)
            .min(width - 1);
        let bottom = get("crop-bottom")
            .filter(|&b| b > top)
            .unwrap_or(height - 1)
            .min(height - 1);
        Ok(Self {
            semi_planar,
            color_format,
            stride: stride as usize,
            slice_height: slice_height as usize,
            left: left as usize,
            top: top as usize,
            width: (right - left + 1) as usize,
            height: (bottom - top + 1) as usize,
        })
    }

    /// The visible picture's planes in `data`.
    fn planes<'a>(&self, data: &'a [u8]) -> Result<Yuv420<'a>, String> {
        let (stride, left, top) = (self.stride, self.left, self.top);
        // Chroma right after the luma rows, at the reported slice height,
        // or (some decoders) right after the picture's own rows.
        let fits = |slice: usize| {
            let luma = stride * slice;
            let last_row = top + self.height - 1;
            let chroma_end = if self.semi_planar {
                luma + (last_row / 2) * stride + left + self.width
            } else {
                luma + (stride / 2) * (slice / 2) + (last_row / 2) * (stride / 2) + (left + self.width) / 2
            };
            last_row * stride + left + self.width <= data.len() && chroma_end <= data.len()
        };
        let slice = [self.slice_height, top + self.height]
            .into_iter()
            .find(|&s| fits(s))
            .ok_or_else(|| format!("output buffer of {} bytes is smaller than {self:?}", data.len()))?;
        let luma = stride * slice;
        let y = &data[top * stride + left..];
        Ok(if self.semi_planar {
            let uv = luma + (top / 2) * stride + (left & !1);
            Yuv420 {
                y,
                u: &data[uv..],
                v: &data[uv + 1..],
                y_stride: stride,
                u_stride: stride,
                v_stride: stride,
                uv_pixel_stride: 2,
                width: self.width,
                height: self.height,
            }
        } else {
            let chroma = stride / 2;
            let offset = (top / 2) * chroma + left / 2;
            let u = luma + offset;
            let v = luma + chroma * (slice / 2) + offset;
            Yuv420 {
                y,
                u: &data[u..],
                v: &data[v..],
                y_stride: stride,
                u_stride: chroma,
                v_stride: chroma,
                uv_pixel_stride: 1,
                width: self.width,
                height: self.height,
            }
        })
    }

    fn convert(&self, data: &[u8], colorimetry: Colorimetry, out: &mut DecodedFrame) -> Result<(), String> {
        let planes = self.planes(data)?;
        let pixels = out.reshape(self.width as u32, self.height as u32);
        yuv420_to_rgba(&planes, colorimetry, pixels);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_input_stalls_switch_outputs() {
        // TCL Smart TV Pro after a host reboot, 2026-12-04: seven input
        // timeouts and nine flushes in 28 s, each flush followed by a few
        // pictures, and the output was never restarted.
        let start = Instant::now();
        let mut stalls = VecDeque::new();
        assert!(!record_input_stall(&mut stalls, start));
        assert!(!record_input_stall(&mut stalls, start + Duration::from_secs(3)));
        assert!(record_input_stall(&mut stalls, start + Duration::from_secs(6)));
        assert!(stalls.is_empty());
    }

    #[test]
    fn input_stalls_far_apart_do_not_switch_outputs() {
        let start = Instant::now();
        let mut stalls = VecDeque::new();
        for minute in 0..5 {
            assert!(!record_input_stall(
                &mut stalls,
                start + Duration::from_secs(60 * minute)
            ));
        }
    }

    #[test]
    fn realtek_main10_direct_video_avoids_the_low_latency_tunnel() {
        // TCL Smart TV Pro (RTD2875P, Android 14), 2026-12-04: with
        // low-latency on Direct video, c2.realtek.video.hevc.decoder stopped
        // taking input within a second and only produced bursts after flushes.
        let format = VideoFormat {
            codec: VideoCodec::Hevc,
            ten_bit: true,
            yuv444: false,
        };
        let affected = realtek_hdr_direct(format, Output::Direct, Some("c2.realtek.video.hevc.decoder"));
        assert!(affected);
        assert_eq!(low_latency_keys(affected, false), &[("vdec-lowlatency", 1)]);
        assert!(low_latency_keys(affected, true).is_empty());
    }

    #[test]
    fn other_formats_decoders_and_outputs_keep_every_low_latency_key() {
        let hdr = VideoFormat {
            codec: VideoCodec::Hevc,
            ten_bit: true,
            yuv444: false,
        };
        let sdr = VideoFormat { ten_bit: false, ..hdr };
        let av1 = VideoFormat {
            codec: VideoCodec::Av1,
            ..hdr
        };
        let realtek = Some("c2.realtek.video.hevc.decoder");
        let cases = [
            (hdr, Output::Gpu, realtek),
            (sdr, Output::Direct, realtek),
            (av1, Output::Direct, Some("c2.realtek.video.av1.decoder")),
            (hdr, Output::Direct, Some("c2.qti.hevc.decoder")),
            (hdr, Output::Direct, None),
        ];
        for (format, output, component) in cases {
            let affected = realtek_hdr_direct(format, output, component);
            assert!(!affected);
            assert_eq!(low_latency_keys(affected, false), LOW_LATENCY);
        }
    }

    fn layout(keys: &[(&str, i32)]) -> Result<BufferLayout, String> {
        BufferLayout::from_format(|key| keys.iter().find(|(k, _)| *k == key).map(|&(_, v)| v), (8, 4))
    }

    #[test]
    fn nv12_with_padding() {
        let l = layout(&[("color-format", 21), ("stride", 16), ("slice-height", 6)]).unwrap();
        assert_eq!((l.stride, l.slice_height, l.width, l.height), (16, 6, 8, 4));
        let mut data = vec![0u8; 16 * 6 * 3 / 2];
        data[16 * 6] = 7; // first U
        data[16 * 6 + 1] = 9; // first V
        let p = l.planes(&data).unwrap();
        assert_eq!((p.u[0], p.v[0], p.uv_pixel_stride, p.u_stride), (7, 9, 2, 16));
    }

    #[test]
    fn i420_planes() {
        let l = layout(&[("color-format", 19)]).unwrap();
        let mut data = vec![0u8; 8 * 4 * 3 / 2];
        data[32] = 1; // U plane
        data[32 + 8] = 2; // V plane: 4x2 chroma after U
        let p = l.planes(&data).unwrap();
        assert_eq!((p.u[0], p.v[0], p.uv_pixel_stride, p.u_stride), (1, 2, 1, 4));
    }

    #[test]
    fn qualcomm_alignment_and_crop() {
        let l = layout(&[
            ("color-format", COLOR_QCOM_YUV420_SEMI_PLANAR_32M),
            ("width", 1280),
            ("height", 736),
            ("crop-right", 1279),
            ("crop-bottom", 719),
        ])
        .unwrap();
        assert_eq!((l.stride, l.slice_height, l.width, l.height), (1280, 736, 1280, 720));
        assert!(l.planes(&vec![0; 1280 * 736 * 3 / 2]).is_ok());
    }

    #[test]
    fn chroma_right_after_the_picture() {
        // Reports a 6-row slice but packs chroma after the 4 rows.
        let l = layout(&[("color-format", 21), ("slice-height", 6)]).unwrap();
        let data = vec![0u8; 8 * 4 * 3 / 2];
        assert!(l.planes(&data).is_ok());
        assert!(l.planes(&data[..20]).is_err());
    }

    #[test]
    fn tiled_formats_are_refused() {
        assert!(layout(&[("color-format", 0x7FC0_0002)]).is_err());
    }
}
