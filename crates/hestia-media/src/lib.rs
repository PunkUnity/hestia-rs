//! Media backends that consume a [`hestia_stream`] session.
//!
//! Each backend implements [`VideoSink`] / [`AudioSink`], so the streaming
//! code never knows which decoder or audio API is in use.
//!
//! Available today:
//! * [`decode`]: [`DecodingSink`], which decodes on its own thread with any
//!   [`FrameDecoder`] and hands decoded frames to a [`FramePresenter`].
//! * `software_h264` (feature `openh264`, on by default): OpenH264 software
//!   H.264 decoding, on every platform. On the desktop it hands 4:2:0 planes
//!   to the window's GL renderer, which converts them to RGB on the GPU
//!   ([`native_picture`]), and converts on the CPU ([`color`]) otherwise.
//! * [`audio_playback`]: independently selected Opus decoders and PCM outputs,
//!   connected by the low-latency playback FIFO.
//! * [`null`]: counts frames and packets; for exercising the pipeline.
//! * [`dump`]: writes the elementary video stream to a file (`ffplay out.h264`).
//!
//! * `mediacodec` (Android): hardware H.264/HEVC/AV1 through `AMediaCodec`,
//!   rendered into GPU buffers the UI draws directly (`gpu_video`), or read
//!   back on the CPU; falls back to OpenH264 for H.264.
//! * `vaapi` (Linux, feature `vaapi`): hardware H.264/HEVC/AV1 through
//!   VA-API, its NV12 pictures shared with the window's renderer as
//!   DMA-BUFs, or read back.
//! * `vulkan_video` (Linux, feature `vulkan-video`, beta): the same codecs
//!   through Vulkan Video, when the setting asks for it.
//! * `gst_decoder` (Linux on ARM): hardware H.264 through GStreamer's V4L2
//!   and Rockchip MPP decoders.
//!
//! See `docs/VIDEO.md` in the repository for the whole video pipeline.

#[cfg(target_os = "android")]
pub mod aaudio;
#[cfg(all(feature = "audio", target_os = "linux"))]
mod alsa_surround;
#[cfg(target_os = "android")]
pub mod android_audio;
#[cfg(target_os = "android")]
mod android_microphone;
pub mod audio_fifo;
#[cfg(feature = "audio")]
pub mod audio_out;
pub mod audio_playback;
pub mod audio_stats;
pub mod benchmark;
pub mod color;
pub mod decode;
#[cfg(target_os = "android")]
pub mod direct_video;
#[cfg(any(target_os = "android", test))]
mod direct_video_stats;
pub mod dump;
#[cfg(target_os = "android")]
pub mod gpu_video;
#[cfg(target_os = "linux")]
mod gst_decoder;
pub mod host_pacing;
#[cfg(all(target_os = "linux", feature = "openh264"))]
mod linux_decoder;
#[cfg(target_os = "android")]
pub mod mediacodec;
#[cfg(any(target_os = "android", test))]
mod mediacodec_setup;
pub mod microphone;
pub mod native_picture;
pub mod null;
#[cfg(feature = "audio")]
pub mod opus_decode;
#[cfg(any(target_os = "android", test))]
mod pacing;
pub mod picture_mailbox;
#[cfg(any(target_os = "linux", target_os = "android"))]
mod pyrowave;
#[cfg(target_os = "linux")]
mod pyrowave_dmabuf;
#[cfg(target_os = "linux")]
mod pyrowave_readback;
pub mod rhythm;
#[cfg(feature = "openh264")]
pub mod software_h264;
#[cfg(all(feature = "vaapi", target_os = "linux"))]
pub mod vaapi;
pub mod video_decoder;
#[cfg(target_os = "linux")]
mod vk_gpu;
#[cfg(all(feature = "vulkan-video", target_os = "linux"))]
pub mod vulkan_video;
#[cfg(target_os = "linux")]
pub mod wayland_clipboard;
#[cfg(target_os = "linux")]
pub mod wayland_colour;
#[cfg(target_os = "linux")]
pub mod wayland_output;

pub use audio_stats::AudioStats;
pub use color::Colorimetry;
pub use decode::{
    DecodeStats, DecodedFrame, DecodingSink, FrameBuffer, FrameDecoder, FramePresenter, LatencyHistogram, LiveOutput,
    RecoveryLatency,
};
pub use hestia_stream::sink::{AudioFormat, AudioSink, EncodedFrame, SubmitResult, VideoCodec, VideoFormat, VideoSink};

pub use video_decoder::{DecoderChoice, decoder_with, default_decoder};

#[cfg(target_os = "android")]
pub use video_decoder::decoder_with_android_capabilities;

/// Description of a decoder backend, for settings screens and logs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendInfo {
    pub name: &'static str,
    pub hardware: bool,
    pub available: bool,
}

/// Backends compiled into this build, best first. Nothing is probed: a
/// backend listed here may still find no driver, plugin or device.
pub fn video_backends() -> Vec<BackendInfo> {
    backends(video_decoder::USES_GSTREAMER)
}

fn backends(gstreamer: bool) -> Vec<BackendInfo> {
    vec![
        BackendInfo {
            name: "Vulkan Video (beta, when turned on)",
            hardware: true,
            available: cfg!(all(feature = "vulkan-video", target_os = "linux")),
        },
        BackendInfo {
            name: if cfg!(target_os = "android") {
                "MediaCodec"
            } else {
                "VA-API"
            },
            hardware: true,
            available: cfg!(any(target_os = "android", all(feature = "vaapi", target_os = "linux"))),
        },
        BackendInfo {
            name: "V4L2 or Rockchip MPP (H.264, GStreamer)",
            hardware: true,
            available: gstreamer,
        },
        BackendInfo {
            name: "OpenH264 (software H.264)",
            hardware: false,
            available: cfg!(feature = "openh264"),
        },
        BackendInfo {
            name: "Null (testing)",
            hardware: false,
            available: true,
        },
    ]
}

/// Audio playback when this build has it, otherwise a sink that only counts.
pub fn default_audio_sink() -> Box<dyn AudioSink> {
    default_audio_sink_with_stats().0
}

/// [`default_audio_sink`], and the counters of its playback path for the
/// session report (left at zero by the counting sink).
pub fn default_audio_sink_with_stats() -> (Box<dyn AudioSink>, std::sync::Arc<AudioStats>) {
    #[cfg(target_os = "android")]
    {
        let sink = audio_playback::PlaybackSink::new(
            android_audio::MediaCodecOpusDecoder::default(),
            aaudio::AAudioOutput::default(),
        );
        let stats = sink.stats();
        (Box::new(sink), stats)
    }
    #[cfg(all(feature = "audio", not(target_os = "android")))]
    {
        let sink =
            audio_playback::PlaybackSink::new(opus_decode::LibOpusDecoder::default(), audio_out::CpalOutput::default());
        let stats = sink.stats();
        (Box::new(sink), stats)
    }
    #[cfg(not(any(feature = "audio", target_os = "android")))]
    {
        (Box::new(null::NullAudioSink::default()), std::sync::Arc::default())
    }
}

/// How Direct video releases decoded pictures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DirectPacing {
    /// Release each picture as soon as it is decoded.
    #[default]
    Immediate,
    /// At most one picture per display refresh. A picture whose refresh is
    /// taken waits for the one after it; beyond that the newest picture
    /// replaces the last one.
    Balanced,
    /// One picture per refresh, oldest first, with a queue of up to about
    /// 50 ms, so a burst after a network stall is shown instead of dropped.
    Smoothest,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_decoder_list_names_what_the_build_can_use() {
        let names = |gstreamer| -> Vec<&str> {
            backends(gstreamer)
                .into_iter()
                .filter(|b| b.available)
                .map(|b| b.name)
                .collect()
        };
        let has = |names: &[&str], what: &str| names.iter().any(|n| n.contains(what));
        // An ARM Linux build, then any other.
        let arm = names(true);
        assert!(has(&arm, "V4L2") && has(&arm, "MPP"), "{arm:?}");
        assert!(!has(&names(false), "GStreamer"));
        assert_eq!(
            has(&arm, "Vulkan Video"),
            cfg!(all(feature = "vulkan-video", target_os = "linux"))
        );
        assert_eq!(
            has(
                &video_backends()
                    .iter()
                    .filter(|b| b.available)
                    .map(|b| b.name)
                    .collect::<Vec<_>>(),
                "GStreamer"
            ),
            cfg!(all(
                target_os = "linux",
                any(target_arch = "aarch64", target_arch = "arm")
            ))
        );
    }
}
