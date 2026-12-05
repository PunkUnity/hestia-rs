//! Read-only HDR compatibility checks for the selected host and client.

use hestia_core::StreamSettings;
use hestia_core::nvhttp::{codecs, serverinfo::ServerInfo};
use hestia_media::{VideoCodec, VideoFormat};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum HdrCheck {
    Auto,
    Hdr10,
    Hdr10Plus,
}

impl HdrCheck {
    pub(super) fn from_index(index: i32) -> Option<Self> {
        [Self::Auto, Self::Hdr10, Self::Hdr10Plus].get(index as usize).copied()
    }

    fn label(self) -> &'static str {
        match self {
            Self::Auto => "HDR (automatic)",
            Self::Hdr10 => "HDR10",
            Self::Hdr10Plus => "HDR10+",
        }
    }

    pub(super) fn check(self, settings: &StreamSettings, info: Result<&ServerInfo, String>) -> Vec<String> {
        let mut lines = vec![format!(
            "Requested: {} at {}x{} @ {} Hz",
            self.label(),
            settings.width,
            settings.height,
            settings.fps
        )];

        #[cfg(target_os = "android")]
        let device = match crate::platform::stream_video_decoders(settings.width, settings.height, settings.fps, true) {
            Ok((_, hdr_codecs, plus)) => {
                let formats: Vec<_> = hdr_codecs
                    .into_iter()
                    .map(|codec| VideoFormat {
                        codec,
                        ten_bit: true,
                        yuv444: false,
                    })
                    .collect();
                let displayed_codecs = formats
                    .iter()
                    .map(|format| format!("{:?}", format.codec))
                    .collect::<Vec<_>>();
                lines.push(if formats.is_empty() {
                    "This device: no matching HDR10 display and decoder at this mode.".into()
                } else {
                    format!("This device: HDR10 via {}.", displayed_codecs.join(", "))
                });
                let hdr10plus_codecs = plus.iter().map(|codec| format!("{codec:?}")).collect::<Vec<_>>();
                lines.push(if hdr10plus_codecs.is_empty() {
                    "This device: no compatible HDR10+ decoder.".into()
                } else {
                    format!("This device: HDR10+ via {}.", hdr10plus_codecs.join(", "))
                });
                Some((formats, plus))
            }
            Err(error) => {
                lines.push(format!("This device's HDR support: unknown ({error})."));
                None
            }
        };
        #[cfg(target_os = "android")]
        lines.push(format!(
            "Display-reported target luminance: {}",
            crate::platform::hdr_display_luminance()
        ));
        #[cfg(not(target_os = "android"))]
        let device: Option<(Vec<VideoFormat>, Vec<VideoCodec>)> = {
            lines.push("This device's HDR display and decoder support: unknown.".into());
            None
        };

        match info {
            Ok(info) => {
                let modes = codecs::describe(info.codec_mode_support);
                if modes.is_empty() {
                    lines.push("Host codec support: unknown.".into());
                } else {
                    lines.push(format!("Host codecs: {}.", modes.join(", ")));
                }
                let host_plus = [
                    (
                        VideoCodec::Hevc,
                        codecs::SCM_HEVC_MAIN10,
                        info.hevc_hdr10plus_status.as_deref(),
                    ),
                    (
                        VideoCodec::Av1,
                        codecs::SCM_AV1_MAIN10,
                        info.av1_hdr10plus_status.as_deref(),
                    ),
                ]
                .map(|(codec, mode, status)| {
                    let (available, detail) = match status {
                        Some("available") => (Some(true), "available with compatible Hermes-KMS capture"),
                        Some("disabled") => (Some(false), "disabled in host settings"),
                        Some("capture_backend") => (Some(false), "host capture requires Hermes-KMS"),
                        Some("encoder") => (Some(false), "compatible 10-bit VA-API encoder unavailable"),
                        Some("unsupported_build") => (Some(false), "unavailable in this Hermes build"),
                        Some("encoder_unverified") => (None, "unknown until the host probes its encoder"),
                        _ => (None, "unknown, this host did not report support"),
                    };
                    lines.push(format!("Host {codec:?} HDR10+: {detail}."));
                    (codec, mode, available)
                });
                let common = device.as_ref().map(|(formats, device_plus)| {
                    self.common_format(formats, device_plus, info.codec_mode_support, &host_plus)
                });
                lines.push(format!("Best shared format: {}.", common.unwrap_or("unknown")));
            }
            Err(error) => {
                lines.push(format!("Host HDR support: unknown ({error})."));
            }
        }
        lines
    }

    fn common_format(
        self,
        formats: &[VideoFormat],
        device_plus: &[VideoCodec],
        host_modes: u32,
        host_plus: &[(VideoCodec, u32, Option<bool>)],
    ) -> &'static str {
        if formats.is_empty() {
            return "no shared HDR format at this device mode";
        }
        if host_modes == 0 {
            return "unknown";
        }
        if !hestia_core::stream::sdp::can_negotiate_hdr(formats, host_modes) {
            return "no shared HDR codec";
        }
        if self != Self::Hdr10 {
            let matching = || {
                host_plus
                    .iter()
                    .filter(|(codec, mode, _)| device_plus.contains(codec) && host_modes & mode != 0)
            };
            if matching().any(|(_, _, availability)| *availability == Some(true)) {
                return "HDR10+ candidate";
            }
            if matching().any(|(_, _, availability)| availability.is_none()) {
                return "HDR10 candidate, HDR10+ unknown";
            }
        }
        "HDR10 candidate"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hdr10plus_requires_explicit_host_and_device_support_for_the_same_codec() {
        let make_format = |codec| VideoFormat {
            codec,
            ten_bit: true,
            yuv444: false,
        };
        let formats = [make_format(VideoCodec::Hevc), make_format(VideoCodec::Av1)];
        let result = |plus, modes, hevc, av1| {
            HdrCheck::Hdr10Plus.common_format(
                &formats,
                plus,
                modes,
                &[
                    (VideoCodec::Hevc, codecs::SCM_HEVC_MAIN10, hevc),
                    (VideoCodec::Av1, codecs::SCM_AV1_MAIN10, av1),
                ],
            )
        };
        assert_eq!(
            result(&[VideoCodec::Hevc], codecs::SCM_HEVC_MAIN10, Some(true), None),
            "HDR10+ candidate"
        );
        assert_eq!(
            result(&[VideoCodec::Av1], codecs::SCM_AV1_MAIN10, None, Some(true)),
            "HDR10+ candidate"
        );
        assert_eq!(
            result(&[VideoCodec::Av1], codecs::SCM_AV1_MAIN10, None, None),
            "HDR10 candidate, HDR10+ unknown"
        );
        assert_eq!(
            result(&[VideoCodec::Av1], codecs::SCM_HEVC_MAIN10, Some(true), Some(true)),
            "HDR10 candidate"
        );
    }
}
