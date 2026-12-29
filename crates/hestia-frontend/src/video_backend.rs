//! Composes the GUI's video decoder probe with the window's native output.
//!
//! The "GPU video" setting (`gpu_video`) gives the stream a [`GpuOutput`]
//! tied to the window's renderer: on Android, MediaCodec renders into
//! hardware buffers drawn without a CPU copy; on Linux, VA-API decodes into
//! DMA-BUFs the GL pass draws in place, and OpenH264 hands it YUV planes.
//! Either way the decoder falls back to RGBA on the CPU whenever that
//! renderer is not available.

use std::sync::Arc;

use hestia_core::{CodecCheck, StreamSettings};
use hestia_media::benchmark::{Benchmark, Outcome};
use hestia_media::native_picture::GpuOutput;
#[cfg(target_os = "android")]
use hestia_media::video_decoder::probe_android_decoder;
use hestia_media::video_decoder::select_decoder_for_renderer;
use hestia_media::{Colorimetry, DecoderChoice, LiveOutput, VideoCodec, VideoFormat};

use crate::presentation::GpuWindow;

pub(crate) struct StreamVideo {
    pub(crate) decoder: DecoderChoice,
    pub(crate) gpu: Option<Arc<GpuOutput>>,
    pub(crate) hdr10plus_codecs: Vec<hestia_media::VideoCodec>,
    pub(crate) hevc_dolby_vision: bool,
}

/// How the Auto codec's order is found for one launch.
pub(crate) enum CodecOrder {
    /// Measured before an earlier stream, under the same conditions.
    Kept(CodecCheck),
    /// The codec of the stream that starts again. The user waits for that one,
    /// and a new screen is no reason to measure first.
    Running(VideoCodec),
    Measuring {
        benchmark: Benchmark,
        key: String,
        formats: Vec<VideoFormat>,
    },
}

impl CodecOrder {
    /// Puts the best codec first in `formats`. A new measurement may wait for
    /// the rest of its time; one worth keeping goes to `keep` (key, codecs
    /// best first, summary). Returns the line for the stream report.
    pub(crate) fn apply(self, formats: &mut [VideoFormat], keep: impl FnOnce(String, Vec<String>, String)) -> String {
        match self {
            Self::Kept(check) => {
                formats.sort_by_key(|f| {
                    check
                        .order
                        .iter()
                        .position(|c| *c == codec_name(f))
                        .unwrap_or(usize::MAX)
                });
                let at = std::time::UNIX_EPOCH + std::time::Duration::from_secs(check.measured_at);
                format!("stored, from {}: {}", hestia_core::report::utc(at), check.summary)
            }
            Self::Running(codec) => {
                formats.sort_by_key(|f| f.codec != codec);
                format!("not measured, {codec:?} as before the restart")
            }
            Self::Measuring {
                benchmark,
                key,
                formats: measured,
            } => {
                let Outcome { summary, complete } = benchmark.finish(formats);
                if !complete {
                    return format!("new, not stored (a codec failed, fell behind or ran out of time): {summary}");
                }
                let order = formats
                    .iter()
                    .filter(|f| measured.contains(f))
                    .map(codec_name)
                    .collect();
                keep(key, order, summary.clone());
                format!("new: {summary}")
            }
        }
    }
}

fn codec_name(format: &VideoFormat) -> String {
    format!("{:?}", format.codec)
}

/// A kept result must name exactly the codecs there are to choose from.
fn covers(check: &CodecCheck, formats: &[VideoFormat]) -> bool {
    check.order.len() == formats.len() && formats.iter().all(|f| check.order.contains(&codec_name(f)))
}

impl StreamVideo {
    /// The order for the Auto codec: the one `kept` has for the same
    /// conditions, else the codec that was `running` until now, else a
    /// benchmark started now. `None` when there is nothing to choose.
    pub(crate) fn codec_order(
        &self,
        settings: &StreamSettings,
        window: Arc<GpuWindow>,
        host_modes: Option<u32>,
        deadline: std::time::Instant,
        running: Option<VideoCodec>,
        kept: impl FnOnce(&str) -> Option<CodecCheck>,
    ) -> Option<CodecOrder> {
        use hestia_core::nvhttp::codecs::{SCM_MASK_AV1, SCM_MASK_HEVC};
        if settings.codec != hestia_core::CodecPreference::Auto {
            return None;
        }
        let formats = self
            .decoder
            .1
            .iter()
            .copied()
            // OpenH264 comes last anyway. Too slow for the stream, it would
            // cost the time for a benchmark at every launch.
            .filter(|&f| self.decoder.0.in_hardware(f))
            .filter(|f| match f.codec {
                VideoCodec::H264 => true,
                VideoCodec::Hevc => host_modes.is_none_or(|m| m & SCM_MASK_HEVC != 0),
                VideoCodec::Av1 => host_modes.is_none_or(|m| m & SCM_MASK_AV1 != 0),
                VideoCodec::PyroWave => false,
            })
            .collect::<Vec<_>>();
        // What the stream will do with the decoder's pictures, so the trial
        // decodes the same way the stream will.
        let live = if settings.direct_video {
            LiveOutput::Surface
        } else if settings.gpu_video {
            LiveOutput::Texture
        } else {
            LiveOutput::Cpu
        };
        let driver = self.decoder.0.driver();
        let key = self.codec_order_key(settings, &formats, live, &driver);
        if let Some(check) = kept(&key).filter(|check| covers(check, &formats)) {
            return Some(CodecOrder::Kept(check));
        }
        if let Some(codec) = running.filter(|codec| formats.iter().any(|f| f.codec == *codec)) {
            return Some(CodecOrder::Running(codec));
        }
        let settings = settings.clone();
        let benchmark = Benchmark::start(
            &formats,
            (settings.width, settings.height, settings.fps),
            live,
            deadline,
            move || {
                let decoder = Self::select(&settings, &window)?.decoder.0;
                // Never score a decoder the stream won't use.
                if decoder.driver() != driver {
                    return Err(format!("{} was opened instead", decoder.driver()));
                }
                Ok(decoder)
            },
        )?;
        Some(CodecOrder::Measuring {
            benchmark,
            key,
            formats,
        })
    }

    /// All that can change which codec is fastest here. The formats include
    /// their order, which settles close results, and their bit depth.
    fn codec_order_key(
        &self,
        settings: &StreamSettings,
        formats: &[VideoFormat],
        live: LiveOutput,
        driver: &str,
    ) -> String {
        let renderer = self.gpu.as_ref().is_some_and(|gpu| gpu.available());
        #[cfg(target_os = "linux")]
        let renderer = (renderer, self.gpu.as_ref().is_some_and(|gpu| gpu.dmabuf()));
        format!(
            "{}; {}; {driver}; {}x{}@{}; {formats:?}; {live:?}, renderer {renderer:?}, strict {}",
            crate::view::version_text(),
            crate::platform::system_build(),
            settings.width,
            settings.height,
            settings.fps,
            settings.strict_gpu_only,
        )
    }

    pub(crate) fn for_launch(
        settings: &mut StreamSettings,
        window: &GpuWindow,
        #[cfg_attr(not(any(target_os = "android", target_os = "linux")), allow(unused_variables))]
        host: &hestia_core::nvhttp::ServerInfo,
    ) -> Result<Self, String> {
        #[cfg(all(target_os = "linux", feature = "vulkan-video"))]
        hestia_media::vulkan_video::forget_ten_bit_offer();
        #[cfg(target_os = "android")]
        if let Some(fps) = lower_rate(settings, host.codec_mode_support, |fps| {
            crate::platform::video_decoders(settings.width, settings.height, fps)
                .unwrap_or_default()
                .into_iter()
                .map(|(codec, _)| codec)
                .collect()
        }) {
            settings.fps = fps;
        }
        #[cfg(target_os = "android")]
        if settings.video_range.is_hdr() {
            let host_modes = host.codec_mode_support;
            return select_android_hdr_video(settings, host_modes, |settings| Self::select(settings, window));
        }
        #[cfg(target_os = "linux")]
        if settings.codec == hestia_core::CodecPreference::PyroWave && settings.video_range.is_hdr() {
            let gpu = settings
                .gpu_video
                .then(|| Arc::new(GpuOutput::new(window.status.clone())));
            let ten_bit = hestia_media::video_decoder::pyrowave_ten_bit_decoder(
                settings.width,
                settings.height,
                settings.hardware_decoding,
                gpu.clone(),
                host.pyrowave_hdr10,
                settings.strict_gpu_only,
            );
            return pyrowave_hdr_or_sdr(settings, ten_bit, gpu, |settings| Self::select(settings, window));
        }
        Self::select(settings, window)
    }

    fn select(settings: &StreamSettings, window: &GpuWindow) -> Result<Self, String> {
        let colorimetry = Colorimetry::default();
        let gpu = settings
            .gpu_video
            .then(|| Arc::new(GpuOutput::new(window.status.clone())));
        if settings.codec == hestia_core::CodecPreference::PyroWave {
            if settings.video_range.is_hdr() {
                return Err("PyroWave requires SDR. Turn off HDR in stream settings.".into());
            }
            let decoder = hestia_media::video_decoder::pyrowave_decoder(
                settings.width,
                settings.height,
                settings.hardware_decoding,
                gpu.clone(),
            )?;
            let mut decoder = decoder;
            if settings.strict_gpu_only {
                decoder.0.require_gpu_output()?;
            }
            return Ok(Self {
                decoder,
                gpu,
                hdr10plus_codecs: Vec::new(),
                hevc_dolby_vision: false,
            });
        }
        #[cfg(target_os = "android")]
        let mut hdr10plus_codecs = Vec::new();
        #[cfg(target_os = "android")]
        let mut hevc_dolby_vision = false;
        #[cfg(not(target_os = "android"))]
        let hdr10plus_codecs = Vec::new();
        #[cfg(not(target_os = "android"))]
        let hevc_dolby_vision = false;
        #[cfg(target_os = "android")]
        let decoder = select_decoder_for_renderer(
            colorimetry,
            settings.hardware_decoding,
            |colorimetry| {
                let (candidates, ten_bit, dynamic_hdr) = crate::platform::stream_video_decoders(
                    settings.width,
                    settings.height,
                    settings.fps,
                    settings.video_range.is_hdr(),
                )
                .unwrap_or_else(|e| {
                    log::warn!("could not check Android video decoders: {e}");
                    Default::default()
                });
                if settings.direct_video {
                    hdr10plus_codecs = dynamic_hdr;
                }
                let dolby = if settings.direct_video
                    && settings.video_range == hestia_core::VideoRange::DolbyVision
                    && ten_bit.contains(&hestia_media::VideoCodec::Hevc)
                {
                    crate::platform::dolby_vision81_decoder(settings.width, settings.height, settings.fps)
                } else {
                    None
                };
                hevc_dolby_vision = dolby.is_some();
                probe_android_decoder(
                    colorimetry,
                    candidates,
                    gpu.clone(),
                    match settings.frame_pacing {
                        hestia_core::FramePacing::MinLatency => hestia_media::DirectPacing::Immediate,
                        hestia_core::FramePacing::Balanced => hestia_media::DirectPacing::Balanced,
                        hestia_core::FramePacing::Smoothest => hestia_media::DirectPacing::Smoothest,
                    },
                    ten_bit,
                    dolby,
                )
            },
            // Android's renderer draws hardware buffers only: OpenH264
            // (the fallback) converts on the CPU.
            None,
            settings.strict_gpu_only,
        )?;
        // VA-API on Linux (on the renderer's GPU when it knows it), or on
        // ARM boards GStreamer's hardware decoders, else OpenH264 with GPU
        // colour conversion.
        #[cfg(not(target_os = "android"))]
        let decoder = select_decoder_for_renderer(
            colorimetry,
            settings.hardware_decoding,
            |colorimetry| {
                #[cfg(target_os = "linux")]
                {
                    hestia_media::video_decoder::probe_linux_decoders(
                        colorimetry,
                        gpu.clone(),
                        settings.vulkan_decode,
                        settings.video_range.is_hdr(),
                        settings.strict_gpu_only,
                    )
                }
                #[cfg(not(target_os = "linux"))]
                {
                    let _ = colorimetry;
                    None
                }
            },
            gpu.clone(),
            settings.strict_gpu_only,
        )?;
        Ok(Self {
            decoder,
            gpu,
            hdr10plus_codecs,
            hevc_dolby_vision,
        })
    }
}

/// PyroWave for an HDR launch. When the host doesn't have it in 10 bits, or
/// this client can't show that, a new decoder for SDR: with no 10-bit format to
/// offer, the launch then turns HDR off before the host hears of it.
#[cfg(any(target_os = "linux", test))]
fn pyrowave_hdr_or_sdr(
    settings: &StreamSettings,
    ten_bit: Result<DecoderChoice, String>,
    gpu: Option<Arc<GpuOutput>>,
    select: impl FnOnce(&StreamSettings) -> Result<StreamVideo, String>,
) -> Result<StreamVideo, String> {
    match ten_bit {
        Ok(decoder) => Ok(StreamVideo {
            decoder,
            gpu,
            hdr10plus_codecs: Vec::new(),
            hevc_dolby_vision: false,
        }),
        Err(why) => {
            log::warn!("PyroWave streams in SDR: {why}");
            let mut sdr = settings.clone();
            sdr.video_range = hestia_core::VideoRange::Sdr;
            select(&sdr)
        }
    }
}

/// The highest usual frame rate a hardware decoder takes, when none that this
/// stream can use takes the one asked for. `decoders`: the codecs with a
/// hardware decoder at a rate.
#[cfg(any(target_os = "android", test))]
fn lower_rate(settings: &StreamSettings, host_modes: u32, decoders: impl Fn(u32) -> Vec<VideoCodec>) -> Option<u32> {
    use hestia_core::CodecPreference;
    use hestia_core::nvhttp::codecs::{SCM_MASK_AV1, SCM_MASK_HEVC};

    if !settings.hardware_decoding || settings.codec == CodecPreference::PyroWave {
        return None;
    }
    // H.264 is the one codec that would be decoded in software instead.
    let h264_only = settings.codec == CodecPreference::H264 && !settings.video_range.is_hdr();
    let host_has = |mask| host_modes == 0 || host_modes & mask != 0;
    let usable = |codec: &VideoCodec| match codec {
        VideoCodec::H264 => true,
        VideoCodec::Hevc => !h264_only && host_has(SCM_MASK_HEVC),
        VideoCodec::Av1 => !h264_only && host_has(SCM_MASK_AV1),
        VideoCodec::PyroWave => false,
    };
    let taken = |fps: u32| decoders(fps).iter().any(usable);
    if taken(settings.fps) {
        return None;
    }
    crate::view::FRAME_RATES
        .into_iter()
        .rev()
        .filter(|&fps| fps < settings.fps)
        .find(|&fps| taken(fps))
}

#[cfg(any(target_os = "android", test))]
fn select_android_hdr_video(
    settings: &mut StreamSettings,
    host_modes: u32,
    mut select: impl FnMut(&StreamSettings) -> Result<StreamVideo, String>,
) -> Result<StreamVideo, String> {
    use hestia_core::CodecPreference;

    // Android presents HDR10 through a hardware decoder on the direct surface.
    // Apply these choices to this launch's copy of the settings.
    let mut hdr = settings.clone();
    hdr.direct_video = true;
    hdr.hardware_decoding = true;
    if matches!(hdr.codec, CodecPreference::H264 | CodecPreference::PyroWave) {
        hdr.codec = CodecPreference::Auto;
    }
    if let Ok(video) = select(&hdr)
        && hestia_core::stream::sdp::can_negotiate_hdr(&video.decoder.1, host_modes, false)
    {
        *settings = hdr;
        return Ok(video);
    }

    // Keep the requested HDR bit until Launch records the fallback. Probe
    // SDR with the user's normal playback settings.
    let mut sdr = settings.clone();
    sdr.video_range = hestia_core::VideoRange::Sdr;
    select(&sdr)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hestia_core::CodecPreference;
    use hestia_media::{DecodedFrame, EncodedFrame, FrameDecoder};

    struct ProbeDecoder;

    impl FrameDecoder for ProbeDecoder {
        fn name(&self) -> &'static str {
            "probe"
        }
        fn supports(&self, _: VideoFormat) -> bool {
            true
        }
        fn decode(&mut self, _: &EncodedFrame, _: &mut DecodedFrame) -> Result<bool, String> {
            unreachable!("the launch probe never decodes a frame")
        }
    }

    /// Has no H.264 in hardware.
    struct HevcOnly;

    impl FrameDecoder for HevcOnly {
        fn name(&self) -> &'static str {
            "hevc only"
        }
        fn supports(&self, _: VideoFormat) -> bool {
            true
        }
        fn in_hardware(&self, format: VideoFormat) -> bool {
            format.codec == VideoCodec::Hevc
        }
        fn decode(&mut self, _: &EncodedFrame, _: &mut DecodedFrame) -> Result<bool, String> {
            unreachable!("there is nothing to choose")
        }
    }

    #[test]
    fn one_hardware_codec_needs_no_benchmark() {
        let formats = [VideoCodec::Hevc, VideoCodec::H264].map(|codec| VideoFormat {
            codec,
            ten_bit: false,
            yuv444: false,
        });
        let video = StreamVideo {
            decoder: (Box::new(HevcOnly), formats.to_vec()),
            gpu: None,
            hdr10plus_codecs: Vec::new(),
            hevc_dolby_vision: false,
        };
        let deadline = std::time::Instant::now() + hestia_media::benchmark::BUDGET;
        let order = video.codec_order(&StreamSettings::default(), Arc::default(), None, deadline, None, |_| {
            None
        });
        assert!(order.is_none());
    }

    #[test]
    fn a_kept_codec_order_is_used_only_for_the_same_conditions() {
        use hestia_core::nvhttp::codecs::{SCM_MASK_AV1, SCM_MASK_HEVC};
        const fn format(codec: VideoCodec) -> VideoFormat {
            VideoFormat {
                codec,
                ten_bit: false,
                yuv444: false,
            }
        }
        let formats = [VideoCodec::Hevc, VideoCodec::H264, VideoCodec::Av1].map(format);
        let video = StreamVideo {
            decoder: (Box::new(ProbeDecoder), formats.to_vec()),
            gpu: None,
            hdr10plus_codecs: Vec::new(),
            hevc_dolby_vision: false,
        };
        let settings = StreamSettings::default();
        let host = SCM_MASK_HEVC;
        // The deadline has passed, so nothing is ever measured here.
        let order = |settings: &StreamSettings, host, kept: &dyn Fn(&str) -> Option<CodecCheck>| {
            video.codec_order(
                settings,
                Arc::default(),
                Some(host),
                std::time::Instant::now(),
                None,
                kept,
            )
        };
        let key_of = |settings: &StreamSettings, host| {
            let key = std::cell::RefCell::new(String::new());
            let none = order(settings, host, &|k| {
                *key.borrow_mut() = k.to_owned();
                None
            });
            assert!(none.is_none());
            key.into_inner()
        };
        let key = key_of(&settings, host);
        assert_eq!(key, key_of(&settings, host));
        type Change = fn(&mut StreamSettings);
        let changes: [Change; 5] = [
            |s| s.width += 2,
            |s| s.fps += 1,
            |s| s.strict_gpu_only = !s.strict_gpu_only,
            |s| s.direct_video = !s.direct_video,
            |s| (s.direct_video, s.gpu_video) = (false, !s.gpu_video),
        ];
        for (i, change) in changes.into_iter().enumerate() {
            let mut changed = settings.clone();
            changed.direct_video = false;
            let before = key_of(&changed, host);
            change(&mut changed);
            assert_ne!(before, key_of(&changed, host), "change {i}");
        }
        assert_ne!(
            key,
            key_of(&settings, SCM_MASK_HEVC | SCM_MASK_AV1),
            "the host's codecs"
        );

        let check = |codecs: &[&str]| CodecCheck {
            key: key.clone(),
            order: codecs.iter().map(|c| (*c).to_owned()).collect(),
            summary: "H264 was faster".into(),
            measured_at: 1_766_000_000,
        };
        let kept = order(&settings, host, &|_| Some(check(&["H264", "Hevc"]))).unwrap();
        let mut offered = formats;
        let line = kept.apply(&mut offered, |_, _, _| panic!("already stored"));
        // AV1, which the host lacks, goes last, as after a measurement.
        assert_eq!(
            offered,
            [VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1].map(format)
        );
        assert_eq!(line, "stored, from 2025-12-17 19:33:20 UTC: H264 was faster");
        // Incomplete, or not these codecs.
        for codecs in [
            &[][..],
            &["H264"],
            &["H264", "H264"],
            &["H264", "Av1"],
            &["H264", "Hevc", "Av1"],
        ] {
            assert!(order(&settings, host, &|_| Some(check(codecs))).is_none(), "{codecs:?}");
        }
        // A stream that starts again keeps its codec instead of measuring,
        // unless there is a measurement, or it can't be used any more.
        let running = |codec, kept: Option<CodecCheck>| {
            let now = std::time::Instant::now();
            video.codec_order(&settings, Arc::default(), Some(host), now, Some(codec), |_| kept)
        };
        let mut offered = formats;
        let order_now = running(VideoCodec::H264, None).unwrap();
        order_now.apply(&mut offered, |_, _, _| panic!("nothing was measured"));
        assert_eq!(
            offered,
            [VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1].map(format)
        );
        let stored = running(VideoCodec::Hevc, Some(check(&["H264", "Hevc"])));
        assert!(matches!(stored, Some(CodecOrder::Kept(_))));
        assert!(running(VideoCodec::Av1, None).is_none(), "the host lacks it");
        let forced = StreamSettings {
            codec: CodecPreference::Hevc,
            ..settings
        };
        assert!(order(&forced, host, &|_| panic!("the codec is not Auto")).is_none());
    }

    #[test]
    fn an_hdr_pyrowave_launch_is_ten_bit_or_sdr() {
        let settings = StreamSettings {
            video_range: hestia_core::VideoRange::Hdr,
            codec: CodecPreference::PyroWave,
            strict_gpu_only: true,
            ..Default::default()
        };
        let offer = |ten_bit| -> DecoderChoice {
            let format = VideoFormat {
                codec: VideoCodec::PyroWave,
                ten_bit,
                yuv444: false,
            };
            (Box::new(ProbeDecoder), vec![format])
        };
        let video = pyrowave_hdr_or_sdr(&settings, Ok(offer(true)), None, |_| unreachable!("no second decoder"));
        assert!(video.unwrap().decoder.1.iter().all(|format| format.ten_bit));

        // Strict GPU-only without the shared pictures, for one: SDR, still
        // under the same rule.
        let missing = Err("pictures would be copied".to_owned());
        let video = pyrowave_hdr_or_sdr(&settings, missing, None, |sdr| {
            assert_eq!(sdr.video_range, hestia_core::VideoRange::Sdr);
            assert!(sdr.strict_gpu_only && sdr.codec == CodecPreference::PyroWave);
            Ok(StreamVideo {
                decoder: offer(false),
                gpu: None,
                hdr10plus_codecs: Vec::new(),
                hevc_dolby_vision: false,
            })
        });
        assert!(video.unwrap().decoder.1.iter().all(|format| !format.ten_bit));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_host_without_ten_bit_pyrowave_gets_an_sdr_launch() {
        let mut settings = StreamSettings {
            video_range: hestia_core::VideoRange::Hdr,
            codec: CodecPreference::PyroWave,
            ..Default::default()
        };
        let launch = StreamVideo::for_launch(&mut settings, &GpuWindow::default(), &Default::default());
        match launch {
            Ok(video) => assert!(video.decoder.1.iter().all(|format| !format.ten_bit)),
            // Without PyroWave's runtime it can't start in SDR either.
            Err(why) => assert!(!why.contains("Turn off HDR"), "{why}"),
        }
    }

    #[test]
    fn a_rate_no_hardware_decoder_takes_is_lowered() {
        use hestia_core::nvhttp::codecs::{SCM_MASK_AV1, SCM_MASK_H264, SCM_MASK_HEVC};
        let settings = StreamSettings {
            fps: 120,
            ..Default::default()
        };
        let rate = |settings: &StreamSettings, host, av1, hevc, h264| {
            lower_rate(settings, host, |fps| {
                [
                    (VideoCodec::Av1, av1),
                    (VideoCodec::Hevc, hevc),
                    (VideoCodec::H264, h264),
                ]
                .into_iter()
                .filter_map(|(codec, max)| (fps <= max).then_some(codec))
                .collect()
            })
        };
        let host = SCM_MASK_HEVC;
        assert_eq!(rate(&settings, host, 0, 60, 60), Some(60));
        assert_eq!(rate(&settings, host, 0, 120, 60), None, "taken as asked");
        assert_eq!(rate(&settings, host, 0, 0, 0), None, "no decoder at any rate");
        // Codecs the stream can't use don't count.
        assert_eq!(rate(&settings, host, 90, 60, 30), Some(60));
        assert_eq!(rate(&settings, host | SCM_MASK_AV1, 90, 60, 30), Some(90));
        let with = |codec| StreamSettings {
            codec,
            ..settings.clone()
        };
        assert_eq!(rate(&with(CodecPreference::H264), host, 0, 60, 30), Some(30));
        // Not even where they take the rate asked for.
        assert_eq!(rate(&with(CodecPreference::H264), host, 0, 120, 60), Some(60));
        assert_eq!(rate(&settings, host, 120, 60, 30), Some(60));
        assert_eq!(rate(&settings, SCM_MASK_H264, 0, 120, 60), Some(60));
        assert_eq!(rate(&settings, 0, 120, 60, 30), None, "the host doesn't say");
        assert_eq!(rate(&with(CodecPreference::PyroWave), host, 0, 60, 60), None);
        let software = StreamSettings {
            hardware_decoding: false,
            ..settings.clone()
        };
        assert_eq!(rate(&software, host, 0, 60, 60), None);
    }

    #[test]
    fn android_hdr_enables_direct_hardware_playback_for_this_launch() {
        for codec in [CodecPreference::H264, CodecPreference::PyroWave, CodecPreference::Av1] {
            let saved = StreamSettings {
                video_range: hestia_core::VideoRange::Hdr,
                direct_video: false,
                hardware_decoding: false,
                codec,
                ..Default::default()
            };
            let mut effective = saved.clone();
            let expected_codec = if codec == CodecPreference::Av1 {
                codec
            } else {
                CodecPreference::Auto
            };
            let video = select_android_hdr_video(&mut effective, u32::MAX, |attempt| {
                assert!(attempt.video_range.is_hdr() && attempt.direct_video && attempt.hardware_decoding);
                assert_eq!(attempt.codec, expected_codec);
                Ok(StreamVideo {
                    decoder: (
                        Box::new(ProbeDecoder),
                        vec![VideoFormat {
                            codec: VideoCodec::Hevc,
                            ten_bit: true,
                            yuv444: false,
                        }],
                    ),
                    gpu: None,
                    hdr10plus_codecs: Vec::new(),
                    hevc_dolby_vision: false,
                })
            })
            .unwrap();
            assert!(video.decoder.1[0].ten_bit);
            assert!(effective.video_range.is_hdr() && effective.direct_video && effective.hardware_decoding);
            assert_eq!(effective.codec, expected_codec);
            assert!(!saved.direct_video && !saved.hardware_decoding);
            assert_eq!(saved.codec, codec);
        }
    }

    #[test]
    fn android_without_a_shared_hdr10_mode_reuses_the_saved_sdr_path() {
        use hestia_core::nvhttp::codecs::SCM_AV1_MAIN10;
        let mut settings = StreamSettings {
            video_range: hestia_core::VideoRange::Hdr,
            direct_video: false,
            hardware_decoding: false,
            codec: CodecPreference::H264,
            ..Default::default()
        };
        let mut attempts = Vec::new();
        let video = select_android_hdr_video(&mut settings, SCM_AV1_MAIN10, |attempt| {
            attempts.push((
                attempt.video_range.is_hdr(),
                attempt.codec,
                attempt.direct_video,
                attempt.hardware_decoding,
            ));
            Ok(StreamVideo {
                decoder: (
                    Box::new(ProbeDecoder),
                    vec![VideoFormat {
                        codec: if attempt.video_range.is_hdr() {
                            VideoCodec::Hevc
                        } else {
                            VideoCodec::H264
                        },
                        ten_bit: attempt.video_range.is_hdr(),
                        yuv444: false,
                    }],
                ),
                gpu: None,
                hdr10plus_codecs: Vec::new(),
                hevc_dolby_vision: false,
            })
        })
        .unwrap();
        assert_eq!(
            attempts,
            [
                (true, CodecPreference::Auto, true, true),
                (false, CodecPreference::H264, false, false),
            ]
        );
        assert!(!video.decoder.1[0].ten_bit);
        assert!(settings.video_range.is_hdr() && !settings.direct_video && !settings.hardware_decoding);
    }
}
