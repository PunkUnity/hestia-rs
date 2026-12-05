//! Read-only HDR compatibility checks for the selected host and client.

use hestia_core::StreamSettings;
use hestia_core::nvhttp::{codecs, serverinfo::ServerInfo};
use hestia_media::VideoFormat;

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
                lines.push(format!(
                    "This device supports HEVC HDR10+: {}.",
                    if plus { "yes" } else { "no" }
                ));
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
        let device: Option<(Vec<VideoFormat>, bool)> = {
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
                let (host_plus, detail) = match info.hevc_hdr10plus_status.as_deref() {
                    Some("available") => (Some(true), "available with compatible Hermes-KMS capture"),
                    Some("disabled") => (Some(false), "disabled in host settings"),
                    Some("capture_backend") => (Some(false), "host capture is not configured for Hermes-KMS"),
                    Some("encoder") => (Some(false), "the selected encoder is not VAAPI HEVC Main10"),
                    Some("unsupported_build") => (Some(false), "unavailable in this Hermes build"),
                    Some("encoder_unverified") => (None, "unknown until the host probes its encoder"),
                    _ => (None, "unknown, this host did not report support"),
                };
                lines.push(format!("Host HEVC HDR10+: {detail}."));
                let common = device.as_ref().map(|(formats, device_plus)| {
                    self.common_format(formats, *device_plus, info.codec_mode_support, host_plus)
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
        device_plus: bool,
        host_modes: u32,
        host_plus: Option<bool>,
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
        if self != Self::Hdr10 && device_plus && host_modes & codecs::SCM_HEVC_MAIN10 != 0 {
            return match host_plus {
                Some(true) => "HDR10+ candidate",
                None => "HDR10 candidate, HDR10+ unknown",
                Some(false) => "HDR10 candidate",
            };
        }
        "HDR10 candidate"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hestia_media::VideoCodec;

    #[test]
    fn hdr10plus_requires_explicit_host_and_device_support() {
        let hevc = [VideoFormat {
            codec: VideoCodec::Hevc,
            ten_bit: true,
            yuv444: false,
        }];
        let result = |plus, modes, host| HdrCheck::Hdr10Plus.common_format(&hevc, plus, modes, host);
        assert_eq!(result(true, codecs::SCM_HEVC_MAIN10, Some(true)), "HDR10+ candidate");
        assert_eq!(
            result(true, codecs::SCM_HEVC_MAIN10, None),
            "HDR10 candidate, HDR10+ unknown"
        );
        assert_eq!(result(true, codecs::SCM_HEVC_MAIN10, Some(false)), "HDR10 candidate");
        assert_eq!(result(false, codecs::SCM_HEVC_MAIN10, Some(true)), "HDR10 candidate");
        assert_eq!(result(true, codecs::SCM_AV1_MAIN10, Some(true)), "no shared HDR codec");
    }
}
