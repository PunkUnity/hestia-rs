//! The streaming data plane, in pure Rust.
//!
//! Once `/launch` succeeds, a GameStream client:
//!
//! 1. **RTSP handshake** ([`rtsp`], TCP 48010, AES-GCM framed when
//!    `rtspenc://`): OPTIONS, DESCRIBE (host SDP), SETUP for audio, video and
//!    control (ports, session id, ping payload, connect data), ANNOUNCE (our
//!    SDP, [`sdp`]) and PLAY.
//! 2. **Control stream** ([`control`] over [`enet`], UDP 47999, AES-GCM):
//!    start packets, periodic pings, IDR requests, input; termination, rumble
//!    and HDR state from the host.
//! 3. **Video** ([`video`], RTP over UDP 47998): pings to open the path,
//!    FEC-block reassembly with Reed–Solomon recovery ([`fec`]), frame
//!    depacketization.
//! 4. **Audio** ([`audio`], RTP over UDP 48000): Opus packets, optional AES-CBC.
//! 5. **Input** ([`input`]): events encoded into input packets sent on the
//!    control stream.
//!
//! [`StreamSession`] runs all of it; decoders plug in through the
//! [`VideoSink`] / [`AudioSink`] traits.

pub mod audio;
pub mod bitrate;
pub mod control;
pub mod dolby_vision;
pub mod enet;
pub mod fec;
pub mod input;
pub mod media_probe;
pub mod media_route;
pub mod microphone;
/// A fake host, for tests here and in crates built on this one.
#[cfg(any(test, feature = "mock-host"))]
#[doc(hidden)]
pub mod mock_host;
pub mod pool;
pub mod qos;
pub mod rtsp;
pub mod sdp;
pub mod session;
pub mod sink;
pub mod thread_priority;
pub mod video;

use std::fmt;

pub use input::InputEvent;
pub use microphone::MicrophoneSender;
pub use rtsp::SessionUrl;
pub use session::StreamSession;
pub use sink::{
    AudioFormat, AudioSink, EncodedFrame, KeyframeCause, KeyframeRequester, SubmitResult, VideoCodec, VideoFormat,
    VideoSink,
};

/// Client preference for optional GameStream media encryption.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaEncryptionPolicy {
    #[default]
    Automatic,
    HostRequirements,
    Prefer,
    Require,
}

impl MediaEncryptionPolicy {
    pub const ALL: [Self; 4] = [Self::Automatic, Self::HostRequirements, Self::Prefer, Self::Require];

    pub fn label(self) -> &'static str {
        match self {
            Self::Automatic => "Automatic",
            Self::HostRequirements => "Host requirements only",
            Self::Prefer => "Prefer encryption",
            Self::Require => "Require encryption",
        }
    }
}

/// Everything needed to open the stream, taken from the launch request and
/// the host's `/launch` answer.
#[derive(Debug, Clone)]
pub struct StreamConfig {
    pub session_url: SessionUrl,
    /// `ServerCodecModeSupport` from `/serverinfo`.
    pub server_codec_modes: u32,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    /// The metered-network cap for an adaptive session, in kbps; zero means
    /// no cap. The announce start and the controller's range stay within it,
    /// also below the format's floor. Set from the runtime metered decision;
    /// fixed mode bakes its cap into `bitrate_kbps` instead.
    pub metered_cap_kbps: u32,
    /// Max UDP payload for video packets (rounded down to a multiple of 16).
    pub packet_size: u32,
    /// Formats the decoder handles, best first.
    pub video_formats: Vec<VideoFormat>,
    /// Codecs whose selected decoder and target display support in-band HDR10+.
    pub hdr10plus_codecs: Vec<VideoCodec>,
    pub media_encryption: MediaEncryptionPolicy,
    pub hevc_dolby_vision: bool,
    pub hdr_game_peak_nits: Option<u16>,
    pub audio_channels: u8,
    pub audio_channel_mask: u32,
    /// Ask the host to take this device's microphone.
    pub microphone: bool,
    /// `rikey` / `rikeyid` from `/launch`.
    pub remote_input_key: [u8; 16],
    pub remote_input_key_id: u32,
    pub streaming_remotely: bool,
    /// Experimental: keep decoding delta frames after a lost frame while
    /// the keyframe is on its way (artifacts) instead of freezing.
    pub show_video_through_loss: bool,
    /// Ask the host to publish cursor state so the app can draw the host
    /// cursor locally (cursor mode). Hosts that do not know the capability
    /// ignore it and keep burning the cursor into video.
    pub cursor_mode: bool,
}

impl StreamConfig {
    /// Typical LAN packet size (Moonlight uses 1392 locally, 1024 remotely).
    pub const LAN_PACKET_SIZE: u32 = 1392;
    pub const WAN_PACKET_SIZE: u32 = 1024;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamStage {
    Rtsp,
    Control,
    Video,
    Audio,
    Input,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StreamStats {
    pub frames: u64,
    pub packets: u64,
    pub bytes: u64,
    pub recovered_packets: u64,
    pub lost_frames: u64,
    pub dropped_waiting_idr: u64,
    pub idr_requests: u64,
    pub rtt_ms: u32,
    pub rtt_variance_ms: u32,
    /// Most recent client-measured input-direction round trip, in microseconds,
    /// from the input-echo packet (chain-audit P8). 0 until the first reply lands.
    pub input_rtt_us: u64,
    /// Running totals of host-reported frame processing latency.
    pub host_latency_us: u64,
    pub host_latency_frames: u64,
    /// The rate this second's target is: the adaptive controller's current
    /// value, or the configured rate in fixed mode. None when the session
    /// asked the host for its own default (a band-less codec in adaptive
    /// mode), which the client never learns.
    pub target_kbps: Option<u32>,
}

/// The reason in [`StreamEvent::Terminated`] when the host ends a stream normally.
pub const APP_CLOSED: &str = "the app was closed on the host";

#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    StageStarting(StreamStage),
    StageFailed(StreamStage, String),
    Connected,
    FirstFrame,
    /// Roughly once a second.
    Stats(StreamStats),
    Rumble {
        gamepad: u8,
        low: u16,
        high: u16,
    },
    /// See [`control::ControlEvent::MotionRate`].
    MotionRate {
        gamepad: u8,
        sensor: input::MotionSensor,
        hz: u16,
    },
    HdrMode(bool),
    /// The host published its cursor's position and visibility (cursor mode).
    /// `x`, `y` are pixels of the captured output; `width`, `height` are that
    /// output's dimensions, so listeners can normalize the position against
    /// the frame they show.
    CursorState {
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        visible: bool,
        position_valid: bool,
    },
    /// A received HEVC picture contains registered HDR10+ dynamic metadata.
    Hdr10PlusMetadata,
    DolbyVisionMetadata,
    /// The adaptive bitrate controller moved the requested rate. `trigger` is
    /// the controller's reason (see [`bitrate::AdaptationTrigger`]); `rtt_ms`
    /// is the control round trip that justified it. The report collects these
    /// as a flight recorder for the session.
    BitrateAdaptation {
        from_kbps: u32,
        to_kbps: u32,
        trigger: &'static str,
        rtt_ms: u32,
    },
    Terminated {
        reason: String,
        graceful: bool,
        /// Nobody ended it: the video went silent or the control connection
        /// was lost. The app may still run on the host.
        dropped: bool,
    },
}

pub trait SessionListener: Send + Sync {
    fn on_event(&self, event: StreamEvent);

    /// Whether the stream being started is still wanted. Asked before each
    /// step of the handshake, which takes seconds on a slow network.
    fn wanted(&self) -> bool {
        true
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamError {
    Rtsp(String),
    Io(String),
}

impl fmt::Display for StreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rtsp(e) => write!(f, "{e}"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for StreamError {}

/// Waits for threads told to stop. A ping thread waits for its next ping with
/// `park_timeout`: it is woken, so that the end of a stream doesn't wait for it.
fn join_all(threads: &mut Vec<std::thread::JoinHandle<()>>) {
    for thread in threads.iter() {
        thread.thread().unpark();
    }
    for thread in threads.drain(..) {
        let _ = thread.join();
    }
}

/// True for RFC 1918 / ULA / link-local addresses (stream "locally").
pub fn is_private_address(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => v4.is_private() || v4.is_loopback() || v4.is_link_local(),
        std::net::IpAddr::V6(v6) => {
            let s = v6.segments()[0];
            v6.is_loopback() || (s & 0xfe00) == 0xfc00 || (s & 0xffc0) == 0xfe80
        }
    }
}
