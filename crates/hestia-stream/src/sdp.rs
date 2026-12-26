//! SDP in both directions: what the host offers in its DESCRIBE reply and
//! the stream parameters we ANNOUNCE (port of moonlight-common-c's
//! `SdpGenerator.c` for Sunshine-family hosts, GFE 7.1.431+ protocol).

use crate::sink::{AudioFormat, VideoCodec, VideoFormat};

/// Sunshine encryption feature bits.
pub const SS_ENC_CONTROL_V2: u32 = 0x01;
pub const SS_ENC_VIDEO: u32 = 0x02;
pub const SS_ENC_AUDIO: u32 = 0x04;
/// Apollo's microphone passthrough: the host takes the client's microphone,
/// always encrypted.
pub const SS_ENC_MICROPHONE: u32 = 0x08;

// Host feature bits (`x-ss-general.featureFlags`).

/// The host takes pen and touch events (`InputEvent::Pen`, `InputEvent::Touch`).
pub const SS_FF_PEN_TOUCH_EVENTS: u32 = 0x01;
/// The host takes controller touchpad and motion events.
pub const SS_FF_CONTROLLER_TOUCH_EVENTS: u32 = 0x02;

/// Moonlight client feature flags we advertise.
const ML_FF_FEC_STATUS: u32 = 0x01;
const ML_FF_SESSION_ID_V1: u32 = 0x02;

const NVFF_BASE: u32 = 0x07;
const NVFF_AUDIO_ENCRYPTION: u32 = 0x20;
const NVFF_RI_ENCRYPTION: u32 = 0x80;

/// Size of the per-packet video encryption prefix.
pub const ENC_VIDEO_HEADER_LEN: u32 = 12 + 4 + 16;

/// The host's DESCRIBE payload.
#[derive(Debug, Clone, Default)]
pub struct HostSdp {
    pub raw: String,
}

fn uint_attribute(raw: &str, name: &str) -> Option<u32> {
    let at = raw.find(name)?;
    let rest = &raw[at + name.len()..];
    let colon = rest.find(':')?;
    let value: String = rest[colon + 1..]
        .trim_start()
        .chars()
        .take_while(|c| c.is_ascii_hexdigit() || *c == 'x' || *c == 'X')
        .collect();
    if let Some(hex) = value.strip_prefix("0x").or_else(|| value.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16).ok()
    } else {
        value
            .chars()
            .take_while(char::is_ascii_digit)
            .collect::<String>()
            .parse()
            .ok()
    }
}

impl HostSdp {
    pub fn new(raw: impl Into<String>) -> Self {
        Self { raw: raw.into() }
    }

    pub fn supports_hevc(&self) -> bool {
        self.raw.contains("sprop-parameter-sets=AAAAAU")
    }

    fn supports_hdr10plus(&self, codec: VideoCodec) -> bool {
        let attribute = match codec {
            VideoCodec::Hevc => HEVC_HDR10PLUS_ATTRIBUTE,
            VideoCodec::Av1 => AV1_HDR10PLUS_ATTRIBUTE,
            _ => return false,
        };
        self.raw.lines().any(|line| line.trim_end() == attribute)
    }

    pub(crate) fn supports_hevc_dolby_vision(&self) -> bool {
        self.raw
            .lines()
            .any(|line| line.trim_end() == HEVC_DOLBY_VISION_ATTRIBUTE)
    }

    pub(crate) fn supports_game_hdr_mapping(&self) -> bool {
        self.raw
            .lines()
            .any(|line| line.trim_end() == "a=x-hermes-video[0].gameHdrMapping:1")
    }

    fn supports_ten_bit_pyrowave(&self) -> bool {
        self.raw
            .lines()
            .any(|line| line.trim_end() == TEN_BIT_PYROWAVE_ATTRIBUTE)
    }

    pub fn supports_av1(&self) -> bool {
        self.raw.contains("AV1/90000")
    }

    pub fn supports_rfi(&self) -> bool {
        self.raw.contains("x-nv-video[0].refPicInvalidation")
    }

    pub fn controller_protocol(&self) -> crate::input::ControllerProtocol {
        use crate::input::ControllerProtocol;
        if self
            .raw
            .lines()
            .any(|l| l.trim() == "a=x-hermes-general.controllerModels:1")
        {
            ControllerProtocol::ModelV1
        } else if self
            .raw
            .lines()
            .any(|l| l.trim().starts_with("a=x-ss-general.featureFlags:"))
        {
            ControllerProtocol::Family
        } else {
            ControllerProtocol::StateOnly
        }
    }

    pub fn feature_flags(&self) -> u32 {
        uint_attribute(&self.raw, "x-ss-general.featureFlags").unwrap_or(0)
    }

    pub fn encryption_supported(&self) -> u32 {
        uint_attribute(&self.raw, "x-ss-general.encryptionSupported").unwrap_or(0)
    }

    pub fn encryption_requested(&self) -> u32 {
        uint_attribute(&self.raw, "x-ss-general.encryptionRequested").unwrap_or(0)
    }

    /// Opus layouts the host offers for `channels`: (normal quality, high quality).
    pub fn opus_configs(&self, channels: u8) -> (Option<AudioFormat>, Option<AudioFormat>) {
        if channels == 2 {
            return (Some(AudioFormat::stereo()), None);
        }
        if !matches!(channels, 6 | 8) {
            return (None, None);
        }
        let prefix = format!("a=fmtp:97 surround-params={channels}");
        let mut found = self
            .raw
            .match_indices(&prefix)
            .map(|(i, _)| &self.raw[i + prefix.len()..]);
        let parse = |s: &str| -> Option<AudioFormat> {
            let digits: Vec<u8> = s.bytes().take_while(u8::is_ascii_digit).map(|b| b - b'0').collect();
            if digits.len() < 2 + channels as usize {
                return None;
            }
            let mut mapping = [0u8; 8];
            mapping[..channels as usize].copy_from_slice(&digits[2..2 + channels as usize]);
            Some(AudioFormat {
                sample_rate: 48_000,
                channels,
                streams: digits[0],
                coupled_streams: digits[1],
                samples_per_frame: 240,
                mapping,
            })
        };
        let normal = found.next().and_then(parse);
        let high = found.next().and_then(parse);
        let normal = normal.map(|mut cfg| {
            // Some Sunshine-family hosts rotate only the first six positions
            // of their 7.1 map. Their high-quality line carries the same
            // speaker map in the correct order, with different stream counts.
            if let Some(high) = high
                && (channels, cfg.streams, cfg.coupled_streams) == (8, 5, 3)
                && (high.streams, high.coupled_streams) == (8, 0)
            {
                let mut truncated = high.mapping;
                truncated[3..6].rotate_left(1);
                if cfg.mapping == truncated {
                    cfg.mapping = high.mapping;
                    return cfg;
                }
            }
            // GFE announces normal quality with LFE last. Restore
            // GameStream playback order (FL FR FC LFE BL BR SL SR).
            cfg.mapping[3..usize::from(channels)].rotate_right(1);
            cfg
        });
        (normal, high)
    }

    /// Prefer a compatible HDR10+ mode in the client's video format order.
    pub(crate) fn negotiate_hdr10plus(
        &self,
        wanted: &[VideoFormat],
        server_codec_modes: u32,
        supported: &[VideoCodec],
    ) -> Option<VideoFormat> {
        wanted.iter().copied().find(|format| {
            format.ten_bit
                && !format.yuv444
                && supported.contains(&format.codec)
                && self.supports_hdr10plus(format.codec)
                && self
                    .negotiate_video(std::slice::from_ref(format), server_codec_modes)
                    .is_some()
        })
    }

    /// Dolby Vision 8.1 carries HEVC Main 10 and never selects an 8-bit or 4:4:4 mode.
    pub(crate) fn negotiate_dolby_vision(
        &self,
        wanted: &[VideoFormat],
        server_codec_modes: u32,
    ) -> Option<VideoFormat> {
        let format = VideoFormat {
            codec: VideoCodec::Hevc,
            ten_bit: true,
            yuv444: false,
        };
        if self.supports_hevc_dolby_vision() && wanted.contains(&format) {
            self.negotiate_video(&[format], server_codec_modes)
        } else {
            None
        }
    }

    /// Picks the first offered format supported by the host.
    pub fn negotiate_video(&self, wanted: &[VideoFormat], server_codec_modes: u32) -> Option<VideoFormat> {
        wanted.iter().copied().find(|format| {
            let advertised = match format.codec {
                VideoCodec::H264 => true, // Legacy GameStream hosts always support baseline H.264.
                VideoCodec::Hevc => self.supports_hevc(),
                VideoCodec::Av1 => self.supports_av1(),
                VideoCodec::PyroWave => {
                    self.raw
                        .lines()
                        .filter_map(|line| line.trim().strip_prefix("a=rtpmap:"))
                        .any(|mapping| mapping.split_whitespace().nth(1) == Some("PYROWAVE/90000"))
                        && (!format.ten_bit || self.supports_ten_bit_pyrowave())
                }
            };
            advertised && server_codec_mode_supports(*format, server_codec_modes)
        })
    }
}

/// Check the server-info flags. RTSP must also advertise the codec itself.
fn server_codec_mode_supports(format: VideoFormat, server_codec_modes: u32) -> bool {
    use hestia_codec_flags::*;

    let required_flag = match (format.codec, format.ten_bit, format.yuv444) {
        // No flag for 10 bits: that takes the host's `HermesPyroWaveHdr10`.
        (VideoCodec::PyroWave, _, false) => SCM_PYROWAVE,
        (_, false, false) => return true,
        (VideoCodec::H264, false, true) => SCM_H264_HIGH8_444,
        (VideoCodec::H264, true, _) | (VideoCodec::PyroWave, _, true) => return false,
        (VideoCodec::Hevc, true, true) => SCM_HEVC_REXT10_444,
        (VideoCodec::Hevc, true, false) => SCM_HEVC_MAIN10,
        (VideoCodec::Hevc, false, true) => SCM_HEVC_REXT8_444,
        (VideoCodec::Av1, true, true) => SCM_AV1_HIGH10_444,
        (VideoCodec::Av1, true, false) => SCM_AV1_MAIN10,
        (VideoCodec::Av1, false, true) => SCM_AV1_HIGH8_444,
    };
    server_codec_modes & required_flag != 0
}

/// Whether the client and host advertise a common 10-bit video mode.
/// `pyrowave_hdr10`: the host's server info offers PyroWave in 10 bits.
pub fn can_negotiate_hdr(formats: &[VideoFormat], server_codec_modes: u32, pyrowave_hdr10: bool) -> bool {
    formats.iter().any(|format| {
        format.ten_bit
            && (pyrowave_hdr10 || format.codec != VideoCodec::PyroWave)
            && server_codec_mode_supports(*format, server_codec_modes)
    })
}

/// Server codec mode flags, duplicated here to keep this crate standalone.
mod hestia_codec_flags {
    pub const SCM_PYROWAVE: u32 = 0x4000_0000;
    pub const SCM_HEVC_MAIN10: u32 = 0x0000_0200;
    pub const SCM_AV1_MAIN10: u32 = 0x0002_0000;
    pub const SCM_H264_HIGH8_444: u32 = 0x0004_0000;
    pub const SCM_HEVC_REXT8_444: u32 = 0x0008_0000;
    pub const SCM_HEVC_REXT10_444: u32 = 0x0010_0000;
    pub const SCM_AV1_HIGH8_444: u32 = 0x0020_0000;
    pub const SCM_AV1_HIGH10_444: u32 = 0x0040_0000;
}

/// Everything that goes into our ANNOUNCE.
#[derive(Debug, Clone)]
pub struct AnnounceParams {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Max video payload per packet (already a multiple of 16).
    pub packet_size: u32,
    pub bitrate_kbps: u32,
    pub format: VideoFormat,
    pub hdr10plus: bool,
    pub hevc_dolby_vision: bool,
    pub hdr_game_peak_nits: Option<u16>,
    pub audio_channels: u8,
    pub audio_channel_mask: u32,
    pub high_quality_audio: bool,
    pub audio_packet_duration_ms: u32,
    pub encryption_enabled: u32,
    pub audio_encryption: bool,
    pub streaming_remotely: bool,
    pub ipv6: bool,
    /// Address as written in the `o=` line.
    pub host_address: String,
    pub video_port: u16,
    pub refresh_rate_x100: u32,
    /// `(colorSpace << 1) | colorRange`; 0 = Rec. 601 limited range.
    pub encoder_csc_mode: u32,
    /// Ask the host to publish cursor state (cursor mode).
    pub cursor_mode: bool,
}

const HEVC_DOLBY_VISION_ATTRIBUTE: &str = "a=x-hermes-video[0].dolbyVision81:1";
const HEVC_HDR10PLUS_ATTRIBUTE: &str = "a=x-hermes-video[0].hdr10plus:1";
const AV1_HDR10PLUS_ATTRIBUTE: &str = "a=x-hermes-video[0].av1Hdr10Plus:1";
const TEN_BIT_PYROWAVE_ATTRIBUTE: &str = "a=x-hermes-video[0].pyrowave10:1";

/// Builds the ANNOUNCE body. Attribute names and order follow common-c.
pub fn build_announce(p: &AnnounceParams) -> String {
    let mut attrs: Vec<(&str, String)> = Vec::new();
    let mut a = |name: &'static str, value: String| attrs.push((name, value));

    a(
        "x-ml-general.featureFlags",
        (ML_FF_FEC_STATUS | ML_FF_SESSION_ID_V1).to_string(),
    );
    a("x-ss-general.encryptionEnabled", p.encryption_enabled.to_string());
    a(
        "x-ss-video[0].chromaSamplingType",
        u8::from(p.format.yuv444).to_string(),
    );

    a("x-nv-video[0].clientViewportWd", p.width.to_string());
    a("x-nv-video[0].clientViewportHt", p.height.to_string());
    a("x-nv-video[0].maxFPS", p.fps.to_string());
    let packet_size = if p.encryption_enabled & SS_ENC_VIDEO != 0 {
        p.packet_size - ENC_VIDEO_HEADER_LEN
    } else {
        p.packet_size
    };
    a("x-nv-video[0].packetSize", packet_size.to_string());
    a("x-nv-video[0].rateControlMode", "4".into());
    a("x-nv-video[0].timeoutLengthMs", "7000".into());
    a("x-nv-video[0].framesWithInvalidRefThreshold", "0".into());

    // Hermes' FFmpeg path multiplies kbps by 1000 in a signed int.
    // PyroWave budgets bytes per frame using a wider integer.
    let bitrate_kbps = if p.format.codec == VideoCodec::PyroWave {
        p.bitrate_kbps
    } else {
        p.bitrate_kbps.min(i32::MAX as u32 / 1_000)
    };
    if bitrate_kbps < p.bitrate_kbps {
        log::warn!(
            "Requested bitrate limited from {} to {bitrate_kbps} kbps for FFmpeg host compatibility",
            p.bitrate_kbps,
        );
    }

    // 20% of the requested bitrate is left for FEC.
    let mut adjusted = (u64::from(bitrate_kbps) * 80 / 100) as u32;
    if p.streaming_remotely && adjusted > 500 {
        adjusted -= 500;
    }
    let adjusted = adjusted.min(100_000).to_string();
    a("x-nv-video[0].initialBitrateKbps", adjusted.clone());
    a("x-nv-video[0].initialPeakBitrateKbps", adjusted.clone());
    a("x-nv-vqos[0].bw.minimumBitrateKbps", adjusted.clone());
    a("x-nv-vqos[0].bw.maximumBitrateKbps", adjusted);
    a("x-ml-video.configuredBitrateKbps", bitrate_kbps.to_string());

    a("x-nv-vqos[0].fec.enable", "1".into());
    a("x-nv-vqos[0].videoQualityScoreUpdateTime", "5000".into());
    let (vqos, aqos) = if p.streaming_remotely { ("0", "0") } else { ("5", "4") };
    a("x-nv-vqos[0].qosTrafficType", vqos.into());
    a("x-nv-aqos.qosTrafficType", aqos.into());

    // Gen 5+ (7.1.431+) options
    let mut feature_flags = NVFF_BASE | NVFF_RI_ENCRYPTION;
    if p.audio_encryption {
        feature_flags |= NVFF_AUDIO_ENCRYPTION;
    }
    a("x-nv-general.featureFlags", feature_flags.to_string());
    a("x-nv-general.useReliableUdp", "13".into());
    a("x-nv-vqos[0].fec.minRequiredFecPackets", "2".into());
    a("x-nv-vqos[0].bllFec.enable", "0".into());
    if p.width < 720 || p.height < 540 {
        a("x-nv-vqos[0].drc.enable", "1".into());
        a("x-nv-vqos[0].drc.tableType", "2".into());
    } else {
        a("x-nv-vqos[0].drc.enable", "0".into());
    }
    a("x-nv-general.enableRecoveryMode", "0".into());

    a("x-nv-video[0].videoEncoderSlicesPerFrame", "1".into());
    match p.format.codec {
        VideoCodec::PyroWave => a("x-nv-vqos[0].bitStreamFormat", "64".into()),
        VideoCodec::Av1 => a("x-nv-vqos[0].bitStreamFormat", "2".into()),
        VideoCodec::Hevc => {
            a("x-nv-clientSupportHevc", "1".into());
            a("x-nv-vqos[0].bitStreamFormat", "1".into());
        }
        VideoCodec::H264 => {
            a("x-nv-clientSupportHevc", "0".into());
            a("x-nv-vqos[0].bitStreamFormat", "0".into());
        }
    }
    a("x-nv-video[0].dynamicRangeMode", u8::from(p.format.ten_bit).to_string());
    // Always state the cursor preference: "1" = the client draws the host
    // cursor from cursor-state messages, "0" = the host burns it into video.
    // Without it the host's default for clients that express no preference
    // (e.g. Moonlight) would apply. "1" is only a request: a host that can't
    // or won't leave the cursor out of the video keeps it there.
    a(
        "x-hermes-video[0].cursorMode",
        if p.cursor_mode { "1" } else { "0" }.into(),
    );
    if p.format.ten_bit && !p.format.yuv444 {
        match p.format.codec {
            VideoCodec::Hevc if p.hevc_dolby_vision => a("x-hermes-video[0].dolbyVision81", "1".into()),
            VideoCodec::Hevc if p.hdr10plus => a("x-hermes-video[0].hdr10plus", "1".into()),
            VideoCodec::Hevc => {
                if let Some(peak) = p.hdr_game_peak_nits {
                    a("x-hermes-video[0].gameHdrPeakNits", peak.to_string());
                }
            }
            VideoCodec::Av1 if p.hdr10plus && p.encoder_csc_mode & 1 == 0 => {
                a("x-hermes-video[0].av1Hdr10Plus", "1".into());
            }
            VideoCodec::PyroWave => a("x-hermes-video[0].pyrowave10", "1".into()),
            _ => {}
        }
    }
    // Without reference frame invalidation, keep a single reference frame so
    // a lost frame only costs us until the next IDR.
    a("x-nv-video[0].maxNumReferenceFrames", "1".into());
    a("x-nv-video[0].clientRefreshRateX100", p.refresh_rate_x100.to_string());

    a("x-nv-audio.surround.numChannels", p.audio_channels.to_string());
    a("x-nv-audio.surround.channelMask", p.audio_channel_mask.to_string());
    a(
        "x-nv-audio.surround.enable",
        if p.audio_channels > 2 { "1" } else { "0" }.into(),
    );
    a(
        "x-nv-audio.surround.AudioQuality",
        if p.high_quality_audio { "1" } else { "0" }.into(),
    );
    a("x-nv-aqos.packetDuration", p.audio_packet_duration_ms.to_string());
    a("x-nv-video[0].encoderCscMode", p.encoder_csc_mode.to_string());

    let mut out = format!(
        "v=0\r\no=android 0 14 IN {} {}\r\ns=NVIDIA Streaming Client\r\n",
        if p.ipv6 { "IPv6" } else { "IPv4" },
        p.host_address
    );
    for (name, value) in attrs {
        out.push_str("a=");
        out.push_str(name);
        out.push(':');
        out.push_str(&value);
        out.push_str(" \r\n");
    }
    out.push_str(&format!("t=0 0\r\nm=video {}  \r\n", p.video_port));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controller_models_require_explicit_version_support() {
        use crate::input::ControllerProtocol;
        assert_eq!(HostSdp::new("").controller_protocol(), ControllerProtocol::StateOnly);
        assert_eq!(
            HostSdp::new("a=x-ss-general.featureFlags:0\r\n").controller_protocol(),
            ControllerProtocol::Family
        );
        assert_eq!(
            HostSdp::new("a=x-ss-general.featureFlags:3\r\na=x-hermes-general.controllerModels:1\r\n")
                .controller_protocol(),
            ControllerProtocol::ModelV1
        );
        assert_eq!(
            HostSdp::new("a=x-ss-general.featureFlags:3\na=x-hermes-general.controllerModels:10\n")
                .controller_protocol(),
            ControllerProtocol::Family
        );
    }

    const HERMES_DESCRIBE: &str = "a=x-ss-general.featureFlags:3\n\
a=x-ss-general.encryptionSupported:7\n\
a=x-ss-general.encryptionRequested:1\n\
sprop-parameter-sets=AAAAAU\n\
a=rtpmap:98 AV1/90000\n\
a=fmtp:97 surround-params=21101\n\
a=fmtp:97 surround-params=642012345\n\
a=fmtp:97 surround-params=660012345\n\
a=fmtp:97 surround-params=85301234567\n\
a=fmtp:97 surround-params=88001234567\n";

    #[test]
    fn parses_describe() {
        let sdp = HostSdp::new(HERMES_DESCRIBE);
        assert!(sdp.supports_hevc() && sdp.supports_av1() && !sdp.supports_rfi());
        assert_eq!(sdp.feature_flags(), 3);
        assert_eq!(sdp.encryption_supported(), 7);
        assert_eq!(sdp.encryption_requested(), SS_ENC_CONTROL_V2);
        let (normal, high) = sdp.opus_configs(6);
        let normal = normal.unwrap();
        assert_eq!((normal.streams, normal.coupled_streams), (4, 2));
        // LFE (last digit) moved after centre.
        assert_eq!(&normal.mapping[..6], &[0, 1, 2, 5, 3, 4]);
        assert_eq!(high.unwrap().streams, 6);
        assert_eq!(sdp.opus_configs(2).0.unwrap(), AudioFormat::stereo());
    }

    #[test]
    fn parses_7_1_from_current_and_older_sunshine_family_hosts() {
        for normal in ["85301245673", "85301245367"] {
            let sdp = HostSdp::new(format!(
                "a=fmtp:97 surround-params={normal}\r\na=fmtp:97 surround-params=88001234567\r\n"
            ));
            let (normal, high) = sdp.opus_configs(8);
            let normal = normal.unwrap();
            let high = high.unwrap();
            assert_eq!((normal.streams, normal.coupled_streams), (5, 3));
            assert_eq!(normal.mapping, high.mapping);
            assert_eq!(normal.mapping, [0, 1, 2, 3, 4, 5, 6, 7]);
        }
    }

    #[test]
    fn negotiates_codecs() {
        let sdp = HostSdp::new(format!("{HERMES_DESCRIBE}\na=rtpmap:98 AV1/90000\n"));
        let h264 = VideoFormat {
            codec: VideoCodec::H264,
            ten_bit: false,
            yuv444: false,
        };
        let hevc = VideoFormat {
            codec: VideoCodec::Hevc,
            ten_bit: false,
            yuv444: false,
        };
        let av1 = VideoFormat {
            codec: VideoCodec::Av1,
            ..h264
        };
        let hevc_main10 = VideoFormat { ten_bit: true, ..hevc };
        assert_eq!(sdp.negotiate_video(&[h264, hevc, av1], u32::MAX), Some(h264));
        assert_eq!(sdp.negotiate_video(&[hevc, h264, av1], u32::MAX), Some(hevc));
        assert_eq!(sdp.negotiate_video(&[av1, h264], u32::MAX), Some(av1));
        assert_eq!(sdp.negotiate_video(&[hevc_main10, hevc], 0), Some(hevc));
        assert_eq!(sdp.negotiate_video(&[hevc_main10, hevc], u32::MAX), Some(hevc_main10));
        let plain = HostSdp::new("a=x-ss-general.featureFlags:0\n");
        assert_eq!(plain.negotiate_video(&[hevc, h264], u32::MAX), Some(h264));
        assert_eq!(plain.negotiate_video(&[hevc, av1], u32::MAX), None);
    }

    #[test]
    fn hdr10plus_requires_the_host_and_decoder_to_offer_the_same_codec() {
        use hestia_codec_flags::{SCM_AV1_MAIN10, SCM_HEVC_MAIN10};

        let base = format!("{HERMES_DESCRIBE}\na=rtpmap:98 AV1/90000\n");
        let standard_hdr = HostSdp::new(&base);
        let hdr10plus = HostSdp::new(format!("{base}{HEVC_HDR10PLUS_ATTRIBUTE}\r\n"));
        let hevc = VideoFormat {
            codec: VideoCodec::Hevc,
            ten_bit: true,
            yuv444: false,
        };
        let av1 = VideoFormat {
            codec: VideoCodec::Av1,
            ..hevc
        };
        let formats = [av1, hevc];
        let modes = SCM_HEVC_MAIN10 | SCM_AV1_MAIN10;
        assert_eq!(hdr10plus.negotiate_video(&formats, modes), Some(av1));
        let codecs = [VideoCodec::Av1, VideoCodec::Hevc];
        assert_eq!(hdr10plus.negotiate_hdr10plus(&formats, modes, &codecs), Some(hevc));
        assert_eq!(hdr10plus.negotiate_hdr10plus(&formats, SCM_AV1_MAIN10, &codecs), None);
        assert_eq!(hdr10plus.negotiate_hdr10plus(&[av1], modes, &codecs), None);
        assert_eq!(standard_hdr.negotiate_hdr10plus(&formats, modes, &codecs), None);
        let both = HostSdp::new(format!(
            "{base}{HEVC_HDR10PLUS_ATTRIBUTE}\r\n{AV1_HDR10PLUS_ATTRIBUTE}\r\n"
        ));
        assert_eq!(both.negotiate_hdr10plus(&formats, modes, &codecs), Some(av1));
        assert_eq!(
            both.negotiate_hdr10plus(&formats, modes, &[VideoCodec::Hevc]),
            Some(hevc)
        );
        assert_eq!(
            both.negotiate_hdr10plus(&formats, SCM_HEVC_MAIN10, &[VideoCodec::Av1]),
            None
        );
    }

    #[test]
    fn pyrowave_requires_both_host_advertisements_and_420() {
        let pyro = VideoFormat {
            codec: VideoCodec::PyroWave,
            ten_bit: false,
            yuv444: false,
        };
        let host = HostSdp::new("a=rtpmap:98 PYROWAVE/90000\r\n");
        let mask = hestia_codec_flags::SCM_PYROWAVE;
        assert_eq!(host.negotiate_video(&[pyro], mask), Some(pyro));
        assert_eq!(HostSdp::default().negotiate_video(&[pyro], mask), None);
        assert_eq!(host.negotiate_video(&[pyro], 0), None);
        assert_eq!(
            host.negotiate_video(
                &[
                    VideoFormat { ten_bit: true, ..pyro },
                    VideoFormat { yuv444: true, ..pyro }
                ],
                mask
            ),
            None
        );
    }

    #[test]
    fn ten_bit_pyrowave_requires_the_hermes_token_and_capability() {
        let pyro = VideoFormat {
            codec: VideoCodec::PyroWave,
            ten_bit: false,
            yuv444: false,
        };
        let ten = VideoFormat { ten_bit: true, ..pyro };
        let mask = hestia_codec_flags::SCM_PYROWAVE;
        let host = HostSdp::new(format!(
            "a=rtpmap:98 PYROWAVE/90000\r\n{TEN_BIT_PYROWAVE_ATTRIBUTE}\r\n"
        ));
        assert_eq!(host.negotiate_video(&[ten], mask), Some(ten));
        assert_eq!(host.negotiate_video(&[pyro], mask), Some(pyro));
        assert_eq!(host.negotiate_video(&[ten], 0), None);
        assert_eq!(host.negotiate_video(&[VideoFormat { yuv444: true, ..ten }], mask), None);
        let token_only = HostSdp::new(TEN_BIT_PYROWAVE_ATTRIBUTE);
        assert_eq!(token_only.negotiate_video(&[ten], mask), None);

        // Before launch: never from codec bits alone, whichever are set.
        assert!(can_negotiate_hdr(&[pyro, ten], mask, true));
        assert!(!can_negotiate_hdr(&[pyro, ten], u32::MAX, false));
        assert!(!can_negotiate_hdr(&[pyro], u32::MAX, true));
        assert!(!can_negotiate_hdr(&[ten], 0, true));
    }

    #[test]
    fn announce_has_everything_hermes_requires() {
        let p = AnnounceParams {
            width: 1920,
            height: 1080,
            fps: 60,
            packet_size: 1392,
            bitrate_kbps: 20_000,
            format: VideoFormat {
                codec: VideoCodec::H264,
                ten_bit: false,
                yuv444: false,
            },
            hdr10plus: false,
            hevc_dolby_vision: false,
            hdr_game_peak_nits: None,
            audio_channels: 2,
            audio_channel_mask: 3,
            high_quality_audio: false,
            audio_packet_duration_ms: 5,
            encryption_enabled: SS_ENC_CONTROL_V2,
            audio_encryption: false,
            streaming_remotely: false,
            ipv6: false,
            host_address: "192.168.0.10".into(),
            video_port: 47998,
            refresh_rate_x100: 6000,
            encoder_csc_mode: 0,
            cursor_mode: false,
        };
        let sdp = build_announce(&p);
        assert!(!sdp.contains(HEVC_HDR10PLUS_ATTRIBUTE));
        // The preference is always stated: off is an explicit "host burns it",
        // not an absence that would let the host default take over.
        assert!(sdp.contains("a=x-hermes-video[0].cursorMode:0"));
        let mut cursor = p.clone();
        cursor.cursor_mode = true;
        assert!(build_announce(&cursor).contains("a=x-hermes-video[0].cursorMode:1"));
        assert!(!sdp.contains("a=x-hermes-video[0].cursorMode:1"));
        let mut hdr10plus = p.clone();
        hdr10plus.hdr10plus = true;
        assert!(!build_announce(&hdr10plus).contains(HEVC_HDR10PLUS_ATTRIBUTE));
        hdr10plus.format.codec = VideoCodec::Hevc;
        assert!(!build_announce(&hdr10plus).contains(HEVC_HDR10PLUS_ATTRIBUTE));
        hdr10plus.format.ten_bit = true;
        let sdp_hdr10plus = build_announce(&hdr10plus);
        assert!(HostSdp::new(sdp_hdr10plus).supports_hdr10plus(VideoCodec::Hevc));
        hdr10plus.format.yuv444 = true;
        assert!(!build_announce(&hdr10plus).contains(HEVC_HDR10PLUS_ATTRIBUTE));
        hdr10plus.format.codec = VideoCodec::Av1;
        assert!(!build_announce(&hdr10plus).contains(AV1_HDR10PLUS_ATTRIBUTE));
        hdr10plus.format.yuv444 = false;
        let av1_sdp = build_announce(&hdr10plus);
        assert!(!av1_sdp.contains(HEVC_HDR10PLUS_ATTRIBUTE));
        assert!(HostSdp::new(av1_sdp).supports_hdr10plus(VideoCodec::Av1));
        hdr10plus.encoder_csc_mode = 1;
        assert!(!build_announce(&hdr10plus).contains(AV1_HDR10PLUS_ATTRIBUTE));
        let mut game_hdr = p.clone();
        let game_mapping_attribute = "a=x-hermes-video[0].gameHdrPeakNits:400";
        assert!(!HostSdp::default().supports_game_hdr_mapping());
        assert!(HostSdp::new("a=x-hermes-video[0].gameHdrMapping:1\r\n").supports_game_hdr_mapping());
        game_hdr.hdr_game_peak_nits = Some(400);
        assert!(!build_announce(&game_hdr).contains(game_mapping_attribute));
        game_hdr.format.codec = VideoCodec::Hevc;
        game_hdr.format.ten_bit = true;
        assert!(build_announce(&game_hdr).contains(game_mapping_attribute));
        game_hdr.hdr10plus = true;
        assert!(!build_announce(&game_hdr).contains(game_mapping_attribute));
        game_hdr.hdr10plus = false;
        game_hdr.hevc_dolby_vision = true;
        let dolby = build_announce(&game_hdr);
        assert!(!dolby.contains(game_mapping_attribute));
        assert!(HostSdp::new(dolby).supports_hevc_dolby_vision());

        let mut high_bitrate = p;
        high_bitrate.bitrate_kbps = 3_000_000;
        let ffmpeg = build_announce(&high_bitrate);
        assert!(ffmpeg.contains("a=x-ml-video.configuredBitrateKbps:2147483 \r\n"));
        high_bitrate.format.codec = VideoCodec::PyroWave;
        assert!(!build_announce(&high_bitrate).contains(TEN_BIT_PYROWAVE_ATTRIBUTE));
        let mut ten_bit = high_bitrate.clone();
        ten_bit.format.ten_bit = true;
        let ten_bit = build_announce(&ten_bit);
        assert!(HostSdp::new(ten_bit.as_str()).supports_ten_bit_pyrowave());
        assert!(ten_bit.contains("a=x-nv-video[0].dynamicRangeMode:1 "));
        let pyro = build_announce(&high_bitrate);
        assert!(pyro.contains("a=x-ml-video.configuredBitrateKbps:3000000 \r\n"));
        assert!(
            pyro.lines()
                .any(|line| line.trim() == "a=x-nv-vqos[0].bitStreamFormat:64")
        );

        assert!(sdp.starts_with("v=0\r\no=android 0 14 IN IPv4 192.168.0.10\r\ns=NVIDIA Streaming Client\r\n"));
        assert!(sdp.ends_with("t=0 0\r\nm=video 47998  \r\n"));
        // Every key Hermes' cmd_announce reads with args.at(...)
        for key in [
            "x-nv-audio.surround.numChannels",
            "x-nv-audio.surround.channelMask",
            "x-nv-aqos.packetDuration",
            "x-nv-audio.surround.AudioQuality",
            "x-nv-general.useReliableUdp",
            "x-nv-video[0].packetSize",
            "x-nv-vqos[0].fec.minRequiredFecPackets",
            "x-ml-general.featureFlags",
            "x-nv-aqos.qosTrafficType",
            "x-nv-vqos[0].qosTrafficType",
            "x-ss-general.encryptionEnabled",
            "x-nv-general.featureFlags",
            "x-nv-video[0].clientViewportHt",
            "x-nv-video[0].clientViewportWd",
            "x-nv-video[0].maxFPS",
            "x-nv-vqos[0].bw.maximumBitrateKbps",
            "x-nv-video[0].videoEncoderSlicesPerFrame",
            "x-nv-video[0].maxNumReferenceFrames",
            "x-nv-video[0].encoderCscMode",
            "x-nv-vqos[0].bitStreamFormat",
            "x-nv-video[0].dynamicRangeMode",
            "x-ss-video[0].chromaSamplingType",
            "x-ml-video.configuredBitrateKbps",
        ] {
            assert!(sdp.contains(&format!("a={key}:")), "missing {key}");
        }
        assert!(sdp.contains("a=x-nv-vqos[0].bw.maximumBitrateKbps:16000 \r\n"));
        assert!(sdp.contains("a=x-nv-general.featureFlags:135 \r\n"));
    }
}
