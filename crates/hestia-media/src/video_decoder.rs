//! Selects a decoder and its advertised formats before a stream starts.

use std::sync::Arc;

#[cfg(target_os = "android")]
use crate::mediacodec::MediaCodecDecoder;
use crate::native_picture::GpuOutput;
use crate::{Colorimetry, FrameDecoder, VideoFormat};

/// Whether this build can open the PyroWave runtime. Device and driver
/// support is a separate question, answered at runtime by
/// [`pyrowave_device_supported`].
pub const PYROWAVE_SUPPORTED: bool = cfg!(any(
    target_os = "linux",
    all(target_os = "android", target_pointer_width = "64")
));

/// Whether this device can open a PyroWave decode device right now.
/// [`PYROWAVE_SUPPORTED`] only says the build ships the runtime; the device
/// still needs a loadable Vulkan loader new enough for the SDK and a hardware
/// GPU. The first call pays the probe (one library load and device creation);
/// later calls read the cached result.
pub fn pyrowave_device_supported() -> bool {
    pyrowave_device_support().is_ok()
}

/// Like [`pyrowave_device_supported`], but with the probe's failure reason
/// for a report or a log line. The result is cached for the process lifetime.
pub fn pyrowave_device_support() -> Result<(), String> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        static CACHE: std::sync::OnceLock<Result<(), String>> = std::sync::OnceLock::new();
        CACHE.get_or_init(crate::pyrowave::probe).clone()
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        Err("PyroWave is available on Linux and Android".into())
    }
}

/// Whether this build tries GStreamer's decoders: Linux on ARM boards, which
/// rarely have VA-API.
pub(crate) const USES_GSTREAMER: bool = cfg!(all(
    target_os = "linux",
    any(target_arch = "aarch64", target_arch = "arm")
));

/// The decoder and the formats it can announce to the host.
pub type DecoderChoice = (Box<dyn FrameDecoder>, Vec<VideoFormat>);

/// Opens the experimental Vulkan codec before launch so an unavailable
/// runtime or incompatible GPU is reported before starting the host app.
pub fn pyrowave_decoder(
    width: u32,
    height: u32,
    hardware: bool,
    gpu: Option<Arc<GpuOutput>>,
) -> Result<DecoderChoice, String> {
    if !hardware {
        return Err("Enable hardware decoding to use PyroWave".into());
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        crate::pyrowave::open(width, height, gpu)
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        let _ = (width, height, gpu);
        Err("PyroWave is available on Linux and Android".into())
    }
}

/// [`pyrowave_decoder`] for an HDR launch: it offers PyroWave in 10 bits
/// only. The error says what is missing for it, `host` being whether the host
/// sends it; the stream can still be SDR then. `strict_gpu_only`: pictures must stay in GPU memory.
#[cfg(target_os = "linux")]
pub fn pyrowave_ten_bit_decoder(
    width: u32,
    height: u32,
    hardware: bool,
    gpu: Option<Arc<GpuOutput>>,
    host: bool,
    strict_gpu_only: bool,
) -> Result<DecoderChoice, String> {
    if !hardware {
        return Err("Enable hardware decoding to use PyroWave".into());
    }
    crate::pyrowave::open_ten_bit(width, height, gpu, host, strict_gpu_only)
}

/// Whether [`pyrowave_ten_bit_decoder`]'s decoder opens at this size, whether
/// or not HDR can be shown.
#[cfg(target_os = "linux")]
pub fn check_pyrowave_ten_bit(
    width: u32,
    height: u32,
    gpu: Option<Arc<GpuOutput>>,
    strict_gpu_only: bool,
) -> Result<(), String> {
    crate::pyrowave::check_ten_bit(width, height, gpu, strict_gpu_only)
}

/// The last HDR launch's answer from [`pyrowave_ten_bit_decoder`], for the
/// stream report.
#[cfg(target_os = "linux")]
pub fn pyrowave_ten_bit_offer() -> Option<String> {
    crate::pyrowave::ten_bit_offer()
}

/// Select hardware for this session when requested. The platform supplies its
/// probe, so asking for software never queries the native decoder APIs.
pub fn select_decoder(
    colorimetry: Colorimetry,
    hardware: bool,
    probe_hardware: impl FnOnce(Colorimetry) -> Option<DecoderChoice>,
) -> Result<DecoderChoice, String> {
    select_decoder_for_renderer(colorimetry, hardware, probe_hardware, None, false)
}

/// Like [`select_decoder`]; the software decoder hands its pictures to
/// `software_output` as 4:2:0 planes while that renderer is available
/// (the desktop's GL renderer converts them to RGB itself).
///
/// `strict_gpu_only`: only a hardware decoder that promises to keep its
/// pictures in GPU memory, with no software fallback; otherwise an error
/// before the stream starts.
pub fn select_decoder_for_renderer(
    colorimetry: Colorimetry,
    hardware: bool,
    probe_hardware: impl FnOnce(Colorimetry) -> Option<DecoderChoice>,
    software_output: Option<Arc<GpuOutput>>,
    strict_gpu_only: bool,
) -> Result<DecoderChoice, String> {
    if strict_gpu_only {
        if !hardware {
            return Err(
                "Strict GPU-only needs hardware decoding. Turn on hardware decoding in stream settings.".into(),
            );
        }
        let (mut decoder, formats) = probe_hardware(colorimetry)
            .ok_or_else(|| "Strict GPU-only is on, and no hardware video decoder is available".to_owned())?;
        decoder.require_gpu_output()?;
        // 10-bit formats it would have to copy go.
        let formats = formats
            .into_iter()
            .filter(|&f| !f.ten_bit || decoder.supports(f))
            .collect();
        #[cfg(all(target_os = "linux", feature = "openh264"))]
        let decoder = crate::linux_decoder::without_fallback(decoder, colorimetry);
        return Ok((decoder, formats));
    }
    if hardware && let Some(decoder) = probe_hardware(colorimetry) {
        #[cfg(all(target_os = "linux", feature = "openh264"))]
        let decoder = crate::linux_decoder::with_fallback(decoder, colorimetry, software_output);
        return Ok(decoder);
    }
    software_decoder(colorimetry, software_output)
}

/// The best video decoder this build offers without a native renderer.
pub fn default_decoder(colorimetry: Colorimetry) -> Result<DecoderChoice, String> {
    decoder_with(colorimetry, true)
}

/// Like [`default_decoder`]; `hardware: false` skips hardware decoders.
pub fn decoder_with(colorimetry: Colorimetry, hardware: bool) -> Result<DecoderChoice, String> {
    select_decoder(colorimetry, hardware, |colorimetry| {
        #[cfg(target_os = "android")]
        {
            MediaCodecDecoder::probe(colorimetry).map(mediacodec_choice)
        }
        // No window renderer here: pictures are read back as RGBA.
        #[cfg(target_os = "linux")]
        {
            probe_linux_hardware(colorimetry, None)
        }
        #[cfg(not(any(target_os = "android", target_os = "linux")))]
        {
            let _ = colorimetry;
            None
        }
    })
}

/// Linux hardware decoders, best first: VA-API, then on ARM boards (which
/// rarely have VA-API) GStreamer's V4L2 and Rockchip MPP decoders.
/// `output`: the window's GPU renderer, when there is one.
#[cfg(target_os = "linux")]
pub fn probe_linux_hardware(colorimetry: Colorimetry, output: Option<Arc<GpuOutput>>) -> Option<DecoderChoice> {
    probe_linux_decoders(colorimetry, output, false, false, false)
}

/// Like [`probe_linux_hardware`]; `vulkan_video` tries Vulkan Video first
/// (beta), on the renderer's GPU. With `hdr` on, a decoder that offers
/// 10-bit is taken over one that doesn't (under `strict_gpu_only`, only
/// 10-bit it decodes without a copy counts).
#[cfg(target_os = "linux")]
pub fn probe_linux_decoders(
    colorimetry: Colorimetry,
    output: Option<Arc<GpuOutput>>,
    vulkan_video: bool,
    hdr: bool,
    strict_gpu_only: bool,
) -> Option<DecoderChoice> {
    #[cfg(feature = "vulkan-video")]
    if vulkan_video {
        if let Some(choice) = crate::vulkan_video::probe(colorimetry, output.clone()) {
            #[cfg(feature = "vaapi")]
            if hdr {
                return Some(prefer_ten_bit(choice, strict_gpu_only, || {
                    crate::vaapi::probe(colorimetry, output.clone())
                }));
            }
            return Some(choice);
        }
        log::warn!("Vulkan Video decoding is unavailable here; using the usual decoder");
    }
    #[cfg(not(feature = "vulkan-video"))]
    if vulkan_video {
        log::warn!("this build has no Vulkan Video decoding; using the usual decoder");
    }
    #[cfg(feature = "vaapi")]
    if let Some(choice) = crate::vaapi::probe(colorimetry, output.clone()) {
        return Some(choice);
    }
    if USES_GSTREAMER {
        return crate::gst_decoder::probe(colorimetry, output);
    }
    let _ = (hdr, strict_gpu_only);
    None
}

/// For an HDR stream: keeps `first` when it offers 10-bit, else takes
/// `other` when that one does, else keeps `first` (the stream is SDR either
/// way). Under strict GPU-only, 10-bit counts only where the decoder takes
/// it without a copy.
#[cfg_attr(
    not(all(target_os = "linux", feature = "vulkan-video", feature = "vaapi")),
    allow(dead_code)
)]
fn prefer_ten_bit(
    first: DecoderChoice,
    strict_gpu_only: bool,
    other: impl FnOnce() -> Option<DecoderChoice>,
) -> DecoderChoice {
    if offers_ten_bit(&first, strict_gpu_only) {
        return first;
    }
    match other() {
        Some(mut other) => {
            if strict_gpu_only && other.0.require_gpu_output().is_err() {
                return first;
            }
            if offers_ten_bit(&other, strict_gpu_only) {
                log::info!(
                    "{} doesn't decode 10-bit video, so {} decodes this HDR stream",
                    first.0.name(),
                    other.0.name()
                );
                other
            } else {
                first
            }
        }
        None => first,
    }
}

#[cfg_attr(
    not(all(target_os = "linux", feature = "vulkan-video", feature = "vaapi")),
    allow(dead_code)
)]
fn offers_ten_bit((decoder, formats): &DecoderChoice, strict_gpu_only: bool) -> bool {
    formats
        .iter()
        .any(|&f| f.ten_bit && (!strict_gpu_only || decoder.supports(f)))
}

/// Constructs the MediaCodec choice from components already matched to the
/// requested stream mode by Android's codec discovery API.
#[cfg(target_os = "android")]
/// `ten_bit`: codecs whose decoder shows HDR10 on this display, offered as
/// 10-bit when the stream uses direct video.
pub fn probe_android_decoder(
    colorimetry: Colorimetry,
    candidates: Vec<(crate::VideoCodec, String)>,
    output: Option<Arc<GpuOutput>>,
    pacing: crate::DirectPacing,
    ten_bit: Vec<crate::VideoCodec>,
    dolby_vision: Option<(String, u8)>,
) -> Option<DecoderChoice> {
    MediaCodecDecoder::with_components(colorimetry, candidates, output).map(|decoder| {
        mediacodec_choice(
            decoder
                .with_pacing(pacing)
                .with_ten_bit(ten_bit)
                .with_dolby_vision(dolby_vision),
        )
    })
}

#[cfg(target_os = "android")]
pub fn decoder_with_android_capabilities(
    colorimetry: Colorimetry,
    candidates: Vec<(crate::VideoCodec, String)>,
    output: Option<Arc<GpuOutput>>,
) -> Result<DecoderChoice, String> {
    select_decoder(colorimetry, true, |colorimetry| {
        probe_android_decoder(
            colorimetry,
            candidates,
            output,
            crate::DirectPacing::Immediate,
            Vec::new(),
            None,
        )
    })
}

#[cfg(target_os = "android")]
fn mediacodec_choice(decoder: MediaCodecDecoder) -> DecoderChoice {
    let formats = decoder.formats();
    (Box::new(decoder), formats)
}

fn software_decoder(colorimetry: Colorimetry, output: Option<Arc<GpuOutput>>) -> Result<DecoderChoice, String> {
    #[cfg(feature = "openh264")]
    {
        use crate::software_h264::OpenH264Decoder;

        let decoder = OpenH264Decoder::with_gpu_output(colorimetry, output)?;
        Ok((Box::new(decoder), OpenH264Decoder::formats()))
    }
    #[cfg(not(feature = "openh264"))]
    {
        let _ = (colorimetry, output);
        Err("this build has no video decoder (enable the `openh264` feature)".into())
    }
}

#[cfg(all(test, feature = "openh264"))]
mod tests {
    use super::*;

    #[test]
    fn software_selection_skips_the_probe_and_unavailable_hardware_falls_back() {
        let (_, forced) =
            select_decoder(Colorimetry::default(), false, |_| panic!("unexpected hardware probe")).unwrap();
        let (_, fallback) = select_decoder(Colorimetry::default(), true, |_| None).unwrap();
        assert_eq!(forced, crate::software_h264::OpenH264Decoder::formats());
        assert_eq!(fallback, forced);
    }

    #[test]
    fn selected_backend_supplies_its_advertised_formats() {
        let (decoder, _) = software_decoder(Colorimetry::default(), None).unwrap();
        let format = VideoFormat {
            codec: crate::VideoCodec::Av1,
            ten_bit: false,
            yuv444: false,
        };
        let (_, advertised) = select_decoder(Colorimetry::default(), true, |_| Some((decoder, vec![format]))).unwrap();
        assert_eq!(advertised[0], format);
        #[cfg(target_os = "linux")]
        assert_eq!(&advertised[1..], crate::software_h264::OpenH264Decoder::formats());
    }

    /// A hardware decoder that keeps its pictures in GPU memory.
    struct GpuOnly(std::sync::Arc<std::sync::atomic::AtomicBool>);

    impl FrameDecoder for GpuOnly {
        fn name(&self) -> &'static str {
            "test GPU decoder"
        }
        fn supports(&self, _format: VideoFormat) -> bool {
            true
        }
        fn decode(&mut self, _frame: &crate::EncodedFrame, _out: &mut crate::DecodedFrame) -> Result<bool, String> {
            Ok(false)
        }
        fn require_gpu_output(&mut self) -> Result<(), String> {
            self.0.store(true, std::sync::atomic::Ordering::Relaxed);
            Ok(())
        }
    }

    fn select_strict(
        hardware: bool,
        probe: impl FnOnce(Colorimetry) -> Option<DecoderChoice>,
    ) -> Result<DecoderChoice, String> {
        select_decoder_for_renderer(Colorimetry::default(), hardware, probe, None, true)
    }

    #[test]
    fn strict_gpu_only_keeps_a_gpu_decoder_without_a_software_fallback() {
        let format = VideoFormat {
            codec: crate::VideoCodec::Hevc,
            ten_bit: false,
            yuv444: false,
        };
        let promised = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (decoder, advertised) =
            select_strict(true, |_| Some((Box::new(GpuOnly(promised.clone())), vec![format]))).unwrap();
        assert_eq!(decoder.name(), "test GPU decoder");
        assert!(promised.load(std::sync::atomic::Ordering::Relaxed));
        // Only what the hardware decodes: no software H.264 offered.
        assert_eq!(advertised, vec![format]);
    }

    #[test]
    fn strict_gpu_only_refuses_every_route_through_cpu_memory() {
        // Hardware decoding off, or none found: never the software decoder.
        assert!(select_strict(false, |_| panic!("unexpected hardware probe")).is_err());
        assert!(select_strict(true, |_| None).is_err());
        // A decoder that cannot promise GPU output (the default) is refused.
        let (software, formats) = software_decoder(Colorimetry::default(), None).unwrap();
        let refused = select_strict(true, |_| Some((software, formats))).err().unwrap();
        assert!(refused.contains("copies pictures through CPU memory"), "{refused}");
    }
}

#[cfg(test)]
mod ten_bit_tests {
    use super::*;
    use crate::VideoCodec;

    /// `copies`: its 10-bit goes through CPU memory (refused when strict).
    struct Fake {
        name: &'static str,
        copies_ten_bit: bool,
        gpu_only: bool,
    }

    impl FrameDecoder for Fake {
        fn name(&self) -> &'static str {
            self.name
        }
        fn supports(&self, format: VideoFormat) -> bool {
            !format.ten_bit || !self.copies_ten_bit
        }
        fn decode(&mut self, _frame: &crate::EncodedFrame, _out: &mut crate::DecodedFrame) -> Result<bool, String> {
            Ok(false)
        }
        fn require_gpu_output(&mut self) -> Result<(), String> {
            if self.gpu_only { Ok(()) } else { Err("copies".into()) }
        }
    }

    fn choice(name: &'static str, ten_bit: bool, copies_ten_bit: bool, gpu_only: bool) -> DecoderChoice {
        let mut formats = vec![VideoFormat {
            codec: VideoCodec::Hevc,
            ten_bit: false,
            yuv444: false,
        }];
        if ten_bit {
            formats.insert(
                0,
                VideoFormat {
                    ten_bit: true,
                    ..formats[0]
                },
            );
        }
        (
            Box::new(Fake {
                name,
                copies_ten_bit,
                gpu_only,
            }),
            formats,
        )
    }

    fn pick(first: DecoderChoice, strict: bool, other: Option<DecoderChoice>) -> &'static str {
        prefer_ten_bit(first, strict, || other).0.name()
    }

    #[test]
    fn an_hdr_stream_takes_the_decoder_that_offers_ten_bit() {
        // Vulkan Video without 10-bit, VA-API with it: VA-API.
        let vaapi = || Some(choice("vaapi", true, false, true));
        assert_eq!(pick(choice("vulkan", false, false, true), false, vaapi()), "vaapi");
        // The first one already offers 10-bit, or nothing else does: kept.
        assert_eq!(pick(choice("vulkan", true, false, true), false, vaapi()), "vulkan");
        assert_eq!(pick(choice("vulkan", false, false, true), false, None), "vulkan");
        assert_eq!(
            pick(
                choice("vulkan", false, false, true),
                false,
                Some(choice("vaapi", false, false, true))
            ),
            "vulkan"
        );
    }

    #[test]
    fn strict_gpu_only_never_trades_for_copied_ten_bit() {
        // Copied 10-bit counts without strict, not with it.
        let copied = || Some(choice("vaapi", true, true, true));
        assert_eq!(pick(choice("vulkan", false, false, true), false, copied()), "vaapi");
        assert_eq!(pick(choice("vulkan", false, false, true), true, copied()), "vulkan");
        // A decoder that can't promise GPU output at all.
        let cpu = Some(choice("vaapi", true, false, false));
        assert_eq!(pick(choice("vulkan", false, false, true), true, cpu), "vulkan");
        // Zero-copy 10-bit under strict: taken.
        let zero_copy = Some(choice("vaapi", true, false, true));
        assert_eq!(pick(choice("vulkan", false, false, true), true, zero_copy), "vaapi");
    }
}
