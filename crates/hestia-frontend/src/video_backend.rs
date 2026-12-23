//! Composes the GUI's video decoder probe with the window's native output.
//!
//! The "GPU video" setting (`gpu_video`) gives the stream a [`GpuOutput`]
//! tied to the window's renderer: on Android, MediaCodec renders into
//! hardware buffers drawn without a CPU copy; on Linux, VA-API decodes into
//! DMA-BUFs the GL pass draws in place, and OpenH264 hands it YUV planes.
//! Either way the decoder falls back to RGBA on the CPU whenever that
//! renderer is not available.

use std::sync::Arc;

use hestia_core::StreamSettings;
use hestia_media::native_picture::GpuOutput;
#[cfg(target_os = "android")]
use hestia_media::video_decoder::probe_android_decoder;
use hestia_media::video_decoder::select_decoder_for_renderer;
use hestia_media::{Colorimetry, DecoderChoice};

use crate::presentation::GpuWindow;

pub(crate) struct StreamVideo {
    pub(crate) decoder: DecoderChoice,
    pub(crate) gpu: Option<Arc<GpuOutput>>,
    pub(crate) hdr10plus_codecs: Vec<hestia_media::VideoCodec>,
    pub(crate) hevc_dolby_vision: bool,
}

impl StreamVideo {
    pub(crate) fn benchmark(
        &self,
        settings: &StreamSettings,
        window: Arc<GpuWindow>,
        host_modes: Option<u32>,
        deadline: std::time::Instant,
    ) -> Option<hestia_media::benchmark::Benchmark> {
        use hestia_core::nvhttp::codecs::{SCM_MASK_AV1, SCM_MASK_HEVC};
        use hestia_media::VideoCodec;
        if settings.codec != hestia_core::CodecPreference::Auto {
            return None;
        }
        let formats = self
            .decoder
            .1
            .iter()
            .copied()
            .filter(|f| match f.codec {
                VideoCodec::H264 => true,
                VideoCodec::Hevc => host_modes.is_none_or(|m| m & SCM_MASK_HEVC != 0),
                VideoCodec::Av1 => host_modes.is_none_or(|m| m & SCM_MASK_AV1 != 0),
                VideoCodec::PyroWave => false,
            })
            .collect::<Vec<_>>();
        let settings = settings.clone();
        hestia_media::benchmark::Benchmark::start(
            &formats,
            (settings.width, settings.height, settings.fps),
            settings.direct_video || settings.gpu_video,
            deadline,
            move || Self::select(&settings, &window).map(|video| video.decoder.0),
        )
    }

    pub(crate) fn for_launch(
        settings: &mut StreamSettings,
        window: &GpuWindow,
        #[cfg_attr(not(any(target_os = "android", target_os = "linux")), allow(unused_variables))]
        host: &hestia_core::nvhttp::ServerInfo,
    ) -> Result<Self, String> {
        #[cfg(target_os = "android")]
        if settings.video_range.is_hdr() {
            let host_modes = host.codec_mode_support;
            return select_android_hdr_video(settings, host_modes, |settings| Self::select(settings, window));
        }
        #[cfg(target_os = "linux")]
        if settings.codec == hestia_core::CodecPreference::PyroWave
            && settings.video_range.is_hdr()
            && host.pyrowave_hdr10
        {
            let gpu = settings
                .gpu_video
                .then(|| Arc::new(GpuOutput::new(window.status.clone())));
            let ten_bit = hestia_media::video_decoder::pyrowave_ten_bit_decoder(
                settings.width,
                settings.height,
                settings.hardware_decoding,
                gpu.clone(),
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

/// PyroWave for an HDR launch on a host that has it in 10 bits. When this
/// client can't show that, a new decoder for SDR: with no 10-bit format to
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
    use hestia_media::{DecodedFrame, EncodedFrame, FrameDecoder, VideoCodec, VideoFormat};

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
