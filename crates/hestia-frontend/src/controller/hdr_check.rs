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
                lines.push(if plus.is_empty() {
                    "This device supports HDR10+: no.".into()
                } else {
                    let codecs = plus.iter().map(|codec| format!("{codec:?}")).collect::<Vec<_>>();
                    format!("This device supports HDR10+ via {}.", codecs.join(", "))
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
                let (hevc_plus, detail) = host_hdr10plus(info.hevc_hdr10plus_status.as_deref(), "HEVC", false);
                lines.push(format!("Host HEVC HDR10+: {detail}."));
                // Hosts that report HEVC HDR10+ without AV1 predate AV1 HDR10+.
                let older_host = info.hevc_hdr10plus_status.is_some();
                let (av1_plus, detail) = host_hdr10plus(info.av1_hdr10plus_status.as_deref(), "AV1", older_host);
                lines.push(format!("Host AV1 HDR10+: {detail}."));
                let common = device.as_ref().map(|(formats, device_plus)| {
                    self.common_format(formats, device_plus, info.codec_mode_support, hevc_plus, av1_plus)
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
        hevc_plus: Option<bool>,
        av1_plus: Option<bool>,
    ) -> &'static str {
        if formats.is_empty() {
            return "no shared HDR format at this device mode";
        }
        if host_modes == 0 {
            return "unknown";
        }
        if !hestia_core::stream::sdp::can_negotiate_hdr(formats, host_modes, false) {
            return "no shared HDR codec";
        }
        if self != Self::Hdr10 {
            let host_plus: Vec<_> = device_plus
                .iter()
                .filter_map(|codec| match codec {
                    VideoCodec::Hevc if host_modes & codecs::SCM_HEVC_MAIN10 != 0 => Some(hevc_plus),
                    VideoCodec::Av1 if host_modes & codecs::SCM_AV1_MAIN10 != 0 => Some(av1_plus),
                    _ => None,
                })
                .collect();
            if host_plus.contains(&Some(true)) {
                return "HDR10+ candidate";
            }
            if host_plus.contains(&None) {
                return "HDR10 candidate, HDR10+ unknown";
            }
        }
        "HDR10 candidate"
    }
}

/// Describe a Hermes HDR10+ preflight status for one codec.
fn host_hdr10plus(status: Option<&str>, codec: &str, older_host: bool) -> (Option<bool>, String) {
    match status {
        Some("available") => (Some(true), "available with compatible Hermes-KMS capture".into()),
        Some("disabled") => (Some(false), "disabled in host settings".into()),
        Some("capture_backend") => (Some(false), "host capture is not configured for Hermes-KMS".into()),
        Some("encoder") => (Some(false), format!("the selected encoder is not VAAPI {codec} Main10")),
        Some("unsupported_build") => (Some(false), "unavailable in this Hermes build".into()),
        Some("encoder_unverified") => (None, "unknown until the host probes its encoder".into()),
        None if older_host => (Some(false), "not supported by this Hermes version".into()),
        _ => (None, "unknown, this host did not report support".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hdr10plus_requires_explicit_host_and_device_support() {
        let hevc = [VideoFormat {
            codec: VideoCodec::Hevc,
            ten_bit: true,
            yuv444: false,
        }];
        let plus = [VideoCodec::Hevc];
        let result =
            |plus: &[VideoCodec], modes, host| HdrCheck::Hdr10Plus.common_format(&hevc, plus, modes, host, Some(false));
        assert_eq!(result(&plus, codecs::SCM_HEVC_MAIN10, Some(true)), "HDR10+ candidate");
        assert_eq!(
            result(&plus, codecs::SCM_HEVC_MAIN10, None),
            "HDR10 candidate, HDR10+ unknown"
        );
        assert_eq!(result(&plus, codecs::SCM_HEVC_MAIN10, Some(false)), "HDR10 candidate");
        assert_eq!(result(&[], codecs::SCM_HEVC_MAIN10, Some(true)), "HDR10 candidate");
        assert_eq!(result(&plus, codecs::SCM_AV1_MAIN10, Some(true)), "no shared HDR codec");
    }

    #[test]
    fn hdr10plus_accepts_av1_when_the_host_offers_it() {
        let av1 = [VideoFormat {
            codec: VideoCodec::Av1,
            ten_bit: true,
            yuv444: false,
        }];
        let plus = [VideoCodec::Av1];
        let modes = codecs::SCM_AV1_MAIN10;
        let check = HdrCheck::Hdr10Plus;
        assert_eq!(
            check.common_format(&av1, &plus, modes, Some(false), Some(true)),
            "HDR10+ candidate"
        );
        assert_eq!(
            check.common_format(&av1, &plus, modes, Some(true), Some(false)),
            "HDR10 candidate"
        );
        assert_eq!(
            check.common_format(&av1, &plus, modes, Some(false), None),
            "HDR10 candidate, HDR10+ unknown"
        );
        assert_eq!(
            HdrCheck::Hdr10.common_format(&av1, &plus, modes, None, Some(true)),
            "HDR10 candidate"
        );
        assert_eq!(host_hdr10plus(None, "AV1", true).0, Some(false));
        assert_eq!(host_hdr10plus(None, "AV1", false).0, None);
    }
}
