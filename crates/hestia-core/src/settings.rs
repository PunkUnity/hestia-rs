//! User-facing stream settings, persisted next to the host list.

use hestia_stream::MediaEncryptionPolicy;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum CodecPreference {
    #[default]
    Auto,
    H264,
    Hevc,
    Av1,
    PyroWave,
}

impl CodecPreference {
    pub const ALL: [Self; 5] = [Self::Auto, Self::H264, Self::Hevc, Self::Av1, Self::PyroWave];

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::H264 => "H.264",
            Self::Hevc => "HEVC",
            Self::Av1 => "AV1",
            Self::PyroWave => "PyroWave",
        }
    }

    /// Name used by the Hestia API (`h264`, `hevc`, `av1`).
    pub fn api_name(self) -> &'static str {
        match self {
            Self::Auto | Self::Hevc => "hevc",
            Self::H264 => "h264",
            Self::Av1 => "av1",
            Self::PyroWave => "pyrowave",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum LaunchMode {
    #[default]
    Normal,
    /// Hermes: run the app inside an isolated Gamescope session.
    Gamescope,
}

/// Mutually exclusive video modes, independent of the audio layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum VideoRange {
    #[default]
    Sdr,
    Hdr,
    Hdr10Plus,
    DolbyVision,
}

impl VideoRange {
    pub const ALL: [Self; 4] = [Self::Sdr, Self::Hdr, Self::Hdr10Plus, Self::DolbyVision];

    pub fn is_hdr(self) -> bool {
        self != Self::Sdr
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Sdr => "SDR",
            Self::Hdr => "HDR",
            Self::Hdr10Plus => "HDR10+",
            Self::DolbyVision => "Dolby Vision",
        }
    }
}

/// Read the previous boolean HDR setting from existing settings and profiles.
pub(crate) fn deserialize_video_range<'de, D: serde::Deserializer<'de>>(d: D) -> Result<VideoRange, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum SavedRange {
        Current(VideoRange),
        Legacy(bool),
    }
    Ok(match SavedRange::deserialize(d)? {
        SavedRange::Current(range) => range,
        SavedRange::Legacy(true) => VideoRange::Hdr,
        SavedRange::Legacy(false) => VideoRange::Sdr,
    })
}

/// For what is saved with the hosts: a choice that this version doesn't know,
/// from a newer one, is its default. Without the host list, the pairings in it
/// would be lost too.
pub(crate) fn known_or_default<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned + Default,
{
    let saved = serde_json::Value::deserialize(d)?;
    Ok(serde_json::from_value(saved).unwrap_or_default())
}

/// [`known_or_default`] for [`deserialize_video_range`].
pub(crate) fn known_video_range<'de, D: serde::Deserializer<'de>>(d: D) -> Result<VideoRange, D::Error> {
    let saved = serde_json::Value::deserialize(d)?;
    Ok(deserialize_video_range(saved).unwrap_or_default())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum AudioLayout {
    #[default]
    Stereo,
    Surround51,
    Surround71,
}

/// How the video fits the window (from Hestia Android).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum VideoScale {
    /// Whole picture, black bars if the aspect ratios differ.
    #[default]
    Fit,
    /// Fill the window, cropping the edges.
    Fill,
    /// Fill the window, distorting the picture.
    Stretch,
}

impl VideoScale {
    pub fn label(self) -> &'static str {
        match self {
            Self::Fit => "Fit",
            Self::Fill => "Fill",
            Self::Stretch => "Stretch",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Fit => Self::Fill,
            Self::Fill => Self::Stretch,
            Self::Stretch => Self::Fit,
        }
    }

    pub fn index(self) -> i32 {
        match self {
            Self::Fit => 0,
            Self::Fill => 1,
            Self::Stretch => 2,
        }
    }
}

/// When a decoded picture is shown: by Android Direct video, or by the
/// window's GPU renderer (Linux, and Android without Direct video).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum FramePacing {
    #[default]
    #[serde(alias = "max_smoothness")]
    MinLatency,
    /// Direct video: at most one picture per refresh. Window: like Smoothest,
    /// but one picture is dropped to catch up once the stream has been steady.
    Balanced,
    /// Pictures that arrive together are shown one per refresh instead of
    /// being dropped: up to about 50 ms of them with Direct video, two in the
    /// window.
    Smoothest,
}

impl FramePacing {
    pub const ALL: [Self; 3] = [Self::MinLatency, Self::Balanced, Self::Smoothest];

    pub fn label(self) -> &'static str {
        match self {
            Self::MinLatency => "Prefer lowest latency",
            Self::Balanced => "Balanced",
            Self::Smoothest => "Smoothest",
        }
    }
}

/// What a finger on the stream does (Artemis' mouse modes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum TouchMode {
    /// Relative cursor, tap = click, hold = right click.
    #[default]
    Trackpad,
    /// The cursor goes where the finger is.
    Mouse,
    /// Real touches, every finger, for touch-aware apps.
    Touchscreen,
}

impl TouchMode {
    pub const ALL: [Self; 3] = [Self::Trackpad, Self::Mouse, Self::Touchscreen];

    pub fn label(self) -> &'static str {
        match self {
            Self::Trackpad => "trackpad",
            Self::Mouse => "mouse",
            Self::Touchscreen => "touchscreen",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Trackpad => Self::Mouse,
            Self::Mouse => Self::Touchscreen,
            Self::Touchscreen => Self::Trackpad,
        }
    }

    pub fn index(self) -> i32 {
        Self::ALL.iter().position(|&m| m == self).unwrap_or(0) as i32
    }
}

/// Screen orientation while streaming (Android).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum StreamOrientation {
    /// Landscape, either way up.
    #[default]
    Landscape,
    /// Portrait, either way up.
    Portrait,
    /// Whatever the device and its rotation lock say.
    Auto,
}

impl StreamOrientation {
    pub const ALL: [Self; 3] = [Self::Landscape, Self::Portrait, Self::Auto];

    pub fn label(self) -> &'static str {
        match self {
            Self::Landscape => "landscape",
            Self::Portrait => "portrait",
            Self::Auto => "auto",
        }
    }
}

/// How metrics are arranged in the in-stream statistics overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum StatsLayout {
    #[default]
    Horizontal,
    Vertical,
}

impl StatsLayout {
    pub const ALL: [Self; 2] = [Self::Horizontal, Self::Vertical];
}

/// Anchor for the in-stream statistics overlay, in row-major display order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum StatsPosition {
    #[default]
    TopLeft,
    TopCenter,
    TopRight,
    MiddleLeft,
    Center,
    MiddleRight,
    BottomLeft,
    BottomCenter,
    BottomRight,
}

impl StatsPosition {
    pub const ALL: [Self; 9] = [
        Self::TopLeft,
        Self::TopCenter,
        Self::TopRight,
        Self::MiddleLeft,
        Self::Center,
        Self::MiddleRight,
        Self::BottomLeft,
        Self::BottomCenter,
        Self::BottomRight,
    ];
}

/// What brings video and sound from the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum StreamingProtocol {
    #[default]
    GameStream,
    /// Experimental: WebTransport where the host offers it and the stream
    /// allows it. GameStream runs next to it and takes over when it fails.
    WebTransport,
}

impl StreamingProtocol {
    pub const ALL: [Self; 2] = [Self::GameStream, Self::WebTransport];

    pub fn label(self) -> &'static str {
        match self {
            Self::GameStream => "GameStream",
            Self::WebTransport => "WebTransport (experimental)",
        }
    }
}

/// Which Linux gamepads this device uses, independent of host profiles.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GamepadSource {
    Auto,
    Steam,
    All,
    #[default]
    #[serde(other)]
    Direct,
}

impl GamepadSource {
    pub const ALL: [Self; 4] = [Self::Direct, Self::Auto, Self::Steam, Self::All];

    pub fn index(self) -> i32 {
        Self::ALL.iter().position(|&source| source == self).unwrap() as i32
    }
}

/// Inner deadzones for physical controllers on this client, in percent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ControllerDeadzones {
    pub left_stick: u8,
    pub right_stick: u8,
    pub left_trigger: u8,
    pub right_trigger: u8,
}

impl ControllerDeadzones {
    // Leave some travel to reach full scale.
    pub const MAX: u8 = 90;
    pub const OFF: Self = Self {
        left_stick: 0,
        right_stick: 0,
        left_trigger: 0,
        right_trigger: 0,
    };

    pub fn bounded(self) -> Self {
        Self {
            left_stick: self.left_stick.min(Self::MAX),
            right_stick: self.right_stick.min(Self::MAX),
            left_trigger: self.left_trigger.min(Self::MAX),
            right_trigger: self.right_trigger.min(Self::MAX),
        }
    }
}

impl Default for ControllerDeadzones {
    fn default() -> Self {
        // Preserve the original platform mappings for existing installations.
        let stick = if cfg!(target_os = "android") { 7 } else { 0 };
        Self {
            left_stick: stick,
            right_stick: stick,
            ..Self::OFF
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StreamSettings {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// The requested video rate in kbps. Zero selects the adaptive bitrate:
    /// the session starts at the negotiated format's band and steers it from
    /// the link measurements (see hestia-stream::bitrate).
    pub bitrate_kbps: u32,
    /// Android's request ceiling on metered connections. Zero uses the normal bitrate.
    pub metered_bitrate_kbps: u32,
    /// The cap the metered decision resolves to for THIS launch: the metered
    /// ceiling when the runtime says the network is metered, zero otherwise.
    /// Runtime state, not a setting — never persisted. The adaptive controller
    /// clamps its start and ceiling to it (fixed mode bakes the cap into
    /// `bitrate_kbps` instead).
    #[serde(skip)]
    pub metered_cap_kbps: u32,
    pub codec: CodecPreference,
    #[serde(alias = "hdr", deserialize_with = "deserialize_video_range")]
    pub video_range: VideoRange,
    /// Allow an opted-in Hermes app to map HDR10 to the Android display.
    pub hdr_game_mapping: bool,
    pub audio: AudioLayout,
    pub play_audio_on_host: bool,
    /// Send this device's microphone to hosts that take it.
    pub microphone: bool,
    /// Device policy that holds across hosts and quality profiles.
    pub media_encryption: MediaEncryptionPolicy,
    /// Device choice like the encryption. One this version doesn't know, from
    /// a newer one, is the default and leaves the other settings alone.
    #[serde(deserialize_with = "known_or_default")]
    pub streaming_protocol: StreamingProtocol,
    /// Apollo/Hermes: stream from a virtual display matching this client.
    pub virtual_display: bool,
    /// Prefer the Vulkan Video encoder when Hermes uses automatic selection.
    pub prefer_vulkan_video: bool,
    /// Desktop scale in percent (Hermes `scale_factor` feature).
    pub scale_factor: u32,
    pub launch_mode: LaunchMode,
    pub optimize_game_settings: bool,
    /// Keep the clipboard in sync with the host when it supports it.
    pub clipboard_sync: bool,
    /// Touch drives the host cursor like a trackpad (relative); otherwise
    /// a touch clicks where the finger lands.
    pub touch_trackpad: bool,
    /// Show the live statistics overlay when a stream starts.
    pub show_stats_overlay: bool,
    pub stats_layout: StatsLayout,
    pub stats_position: StatsPosition,
    /// Show the session report (stats + logs) when a stream ends.
    pub show_stream_report: bool,
    /// Preset that produced resolution/fps/bitrate (Custom once edited).
    pub preset: crate::Preset,
    pub video_scale: VideoScale,
    /// Keep the menu button on the stream. Without it Back opens the menu on
    /// Android, and a keyboard shortcut on the desktop. Off on phones, where
    /// the button only covers the picture.
    pub show_menu_button: bool,
    /// Use the platform's hardware decoder when there is one.
    pub hardware_decoding: bool,
    /// The window's GPU renderer draws decoded pictures itself. Android:
    /// hardware-decoded pictures go straight to the GPU (no CPU copy or
    /// conversion). Desktop: the GPU converts the software decoder's YUV to
    /// RGB. Off: pictures are converted to RGBA on the CPU.
    pub gpu_video: bool,
    /// Android: the decoder renders straight to its own surface behind the
    /// window, and the system composes it (as Moonlight does), instead of
    /// the picture going through the UI's frame. Off, or when that surface
    /// can't be set up: the zero-copy or CPU path above.
    pub direct_video: bool,
    /// Desktop on Wayland: a full-screen stream reaches the screen as soon
    /// as each picture is drawn instead of at the display's next refresh,
    /// where the compositor allows it (KWin's "Allow tearing in full
    /// screen"). Pictures can tear; each one shows up to a refresh sooner.
    pub allow_tearing: bool,
    /// Desktop on Wayland, beta: while the screen uses variable refresh, each
    /// picture is shown the same time after the host captured it, up to 4 ms
    /// later than it could be.
    pub follow_host_rhythm: bool,
    /// Desktop on Wayland: in full screen, the desktop's own key combinations
    /// (Alt+Tab, Super) go to the host.
    pub system_keys: bool,
    pub frame_pacing: FramePacing,
    /// Experimental: when a frame is lost, keep decoding the frames after
    /// it while the keyframe that repairs the picture is on its way. The
    /// picture smears where the lost frame changed it, but it keeps moving
    /// instead of freezing (lossy Wi-Fi, hosts without reference frame
    /// invalidation).
    pub show_video_through_loss: bool,
    /// Beta: stream only while every picture stays in GPU memory, from the
    /// host's capture to this screen. The host is asked to enforce it and
    /// must confirm; decoders that would copy (software, readback, NVIDIA's
    /// VA-API driver) are refused before launch; a stream that would start
    /// copying ends with the reason.
    pub strict_gpu_only: bool,
    /// Beta (Linux): decode with Vulkan Video on the window's GPU instead of
    /// VA-API. The way to keep pictures on NVIDIA GPUs, whose VA-API driver
    /// copies every one through CPU memory.
    pub vulkan_decode: bool,
    /// Draw the host's cursor as a local overlay positioned from the cursor
    /// state messages the host publishes, instead of the cursor burned into
    /// the video. The overlay tracks the host pointer at control-channel
    /// latency instead of video-pipeline latency. Hosts without cursor mode
    /// never publish state, so the overlay simply stays hidden there.
    pub draw_host_cursor: bool,
    /// Touch mode; unset in settings saved before it existed, which only
    /// had `touch_trackpad` (see [`StreamSettings::touch`]).
    pub touch_mode: Option<TouchMode>,
    /// Show the on-screen controller over the stream.
    pub onscreen_controller: bool,
    /// None reports each physical controller as detected.
    pub controller_model: Option<hestia_stream::input::ControllerModel>,
    /// Pass the host's rumble on to controllers.
    pub controller_rumble: bool,
    /// Controllers without motion sensors use this device's (Android).
    pub device_motion: bool,
    pub orientation: StreamOrientation,
    /// Local keyboard and controller commands. Never sent to a host profile.
    pub shortcuts: crate::shortcuts::Shortcuts,
    pub controller_deadzones: ControllerDeadzones,
    pub gamepad_source: GamepadSource,
}

impl StreamSettings {
    pub fn prefers_vulkan_encoder(&self) -> bool {
        self.prefer_vulkan_video && self.codec != CodecPreference::PyroWave && self.video_range == VideoRange::Sdr
    }

    /// Whether a launch tries Vulkan Video decoding: PyroWave has its own
    /// decoder, and with hardware decoding off no hardware decoder is tried.
    pub fn tries_vulkan_decode(&self) -> bool {
        self.vulkan_decode && self.hardware_decoding && self.codec != CodecPreference::PyroWave
    }
}

impl Default for StreamSettings {
    fn default() -> Self {
        Self {
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_kbps: 20_000,
            metered_bitrate_kbps: 0,
            metered_cap_kbps: 0,
            codec: CodecPreference::Auto,
            video_range: VideoRange::Sdr,
            hdr_game_mapping: true,
            audio: AudioLayout::Stereo,
            play_audio_on_host: false,
            microphone: false,
            media_encryption: MediaEncryptionPolicy::default(),
            streaming_protocol: StreamingProtocol::default(),
            virtual_display: true,
            prefer_vulkan_video: false,
            scale_factor: 100,
            launch_mode: LaunchMode::Normal,
            optimize_game_settings: true,
            clipboard_sync: false,
            touch_trackpad: true,
            show_stats_overlay: true,
            stats_layout: StatsLayout::default(),
            stats_position: StatsPosition::default(),
            show_stream_report: true,
            preset: crate::Preset::Custom,
            video_scale: VideoScale::Fit,
            show_menu_button: !cfg!(target_os = "android"),
            hardware_decoding: true,
            gpu_video: true,
            direct_video: true,
            allow_tearing: false,
            follow_host_rhythm: false,
            system_keys: true,
            frame_pacing: FramePacing::default(),
            show_video_through_loss: false,
            strict_gpu_only: false,
            vulkan_decode: false,
            draw_host_cursor: true,
            touch_mode: None,
            onscreen_controller: false,
            controller_model: None,
            controller_rumble: true,
            device_motion: false,
            orientation: StreamOrientation::Landscape,
            shortcuts: crate::shortcuts::Shortcuts::default(),
            controller_deadzones: ControllerDeadzones::default(),
            gamepad_source: GamepadSource::default(),
        }
    }
}

impl StreamSettings {
    pub fn bitrate_for_network(&self, metered: bool) -> u32 {
        if metered && self.metered_bitrate_kbps != 0 {
            self.bitrate_kbps.min(self.metered_bitrate_kbps)
        } else {
            self.bitrate_kbps
        }
    }

    /// The touch mode, from the old trackpad switch when never chosen.
    pub fn touch(&self) -> TouchMode {
        self.touch_mode.unwrap_or(if self.touch_trackpad {
            TouchMode::Trackpad
        } else {
            TouchMode::Mouse
        })
    }

    pub fn set_touch(&mut self, mode: TouchMode) {
        self.touch_mode = Some(mode);
        self.touch_trackpad = mode == TouchMode::Trackpad;
    }

    /// Adds these settings to a session report.
    pub fn add_to_report(&self, r: &mut crate::report::StreamReport) {
        r.field(
            "Settings",
            "resolution",
            format!("{}x{} @ {} fps", self.width, self.height, self.fps),
        );
        r.field("Settings", "bitrate", format!("{} kbps", self.bitrate_kbps));
        r.field("Settings", "codec preference", self.codec.label());
        r.field("Settings", "audio", format!("{:?}", self.audio));
        r.field("Settings", "video range", self.video_range.label());
        r.field("Settings", "virtual display", self.virtual_display);
        r.field("Settings", "prefer Vulkan Video", self.prefer_vulkan_video);
        r.field("Settings", "launch mode", format!("{:?}", self.launch_mode));
        r.field("Settings", "streaming protocol", self.streaming_protocol.label());
        r.field("Settings", "touch", self.touch().label());
        r.field("Settings", "orientation", self.orientation.label());
        r.field(
            "Settings",
            "on-screen controller",
            if self.onscreen_controller { "on" } else { "off" },
        );
        r.field(
            "Settings",
            "controller rumble",
            if self.controller_rumble { "on" } else { "off" },
        );
        r.field("Settings", "preset", self.preset.label());
        r.field("Settings", "video scale", self.video_scale.label());
        r.field(
            "Settings",
            "hardware decoding",
            if self.hardware_decoding { "on" } else { "off" },
        );
        r.field(
            "Settings",
            "video through losses",
            if self.show_video_through_loss { "on" } else { "off" },
        );
        r.field(
            "Settings",
            "strict GPU-only",
            if self.strict_gpu_only { "on" } else { "off" },
        );
        if cfg!(target_os = "linux") {
            r.field(
                "Settings",
                "Vulkan Video decoding",
                if self.vulkan_decode { "on" } else { "off" },
            );
        }
        r.field(
            "Settings",
            "host cursor",
            if self.draw_host_cursor { "on" } else { "off" },
        );
        let on = if self.gpu_video { "on" } else { "off" };
        if cfg!(target_os = "android") {
            r.field("Settings", "zero-copy video", on);
            r.field("Settings", "direct video", if self.direct_video { "on" } else { "off" });
            // Without either, pictures are converted on the CPU, unpaced.
            let direct = self.direct_video && self.codec != CodecPreference::PyroWave;
            if self.hardware_decoding && (direct || self.gpu_video) {
                r.field("Settings", "frame pacing", self.frame_pacing.label());
            }
        } else {
            r.field("Settings", "GPU colour conversion", on);
            r.field("Settings", "frame pacing", self.frame_pacing.label());
            r.field(
                "Settings",
                "tearing",
                if self.allow_tearing { "allowed" } else { "off" },
            );
            r.field(
                "Settings",
                "follow the game's rhythm",
                if self.follow_host_rhythm { "on" } else { "off" },
            );
            r.field(
                "Settings",
                "system keys in full screen",
                if self.system_keys {
                    "to the host"
                } else {
                    "to this desktop"
                },
            );
        }
    }

    /// Rough default bitrate (kbps) for a resolution/frame rate, in the spirit
    /// of Moonlight's defaults.
    pub fn suggested_bitrate_kbps(width: u32, height: u32, fps: u32) -> u32 {
        let pixels = (width as u64 * height as u64).max(1);
        let base_1080p60 = 20_000f64;
        let scale = pixels as f64 / (1920.0 * 1080.0);
        let fps_factor = (fps.max(30) as f64 / 60.0).sqrt();
        ((base_1080p60 * scale * fps_factor) as u32).clamp(5_000, 150_000)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn physical_controller_settings_are_backward_compatible() {
        let mut settings: StreamSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(settings.controller_deadzones, ControllerDeadzones::default());
        assert_eq!(settings.gamepad_source, GamepadSource::Direct);
        settings.gamepad_source = GamepadSource::Steam;
        settings.controller_deadzones = ControllerDeadzones {
            left_stick: 15,
            right_stick: 9,
            left_trigger: 3,
            right_trigger: 8,
        };
        let json = serde_json::to_string(&settings).unwrap();
        let restored: StreamSettings = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.controller_deadzones, settings.controller_deadzones);
        assert_eq!(restored.gamepad_source, GamepadSource::Steam);
        let legacy: ControllerDeadzones = serde_json::from_str(r#"{"left_stick":255}"#).unwrap();
        assert_eq!(legacy.bounded().left_stick, ControllerDeadzones::MAX);
    }

    #[test]
    fn vulkan_encoder_preference_applies_to_sdr() {
        let mut settings = StreamSettings::default();
        assert!(!settings.prefers_vulkan_encoder());
        settings.prefer_vulkan_video = true;
        assert!(settings.prefers_vulkan_encoder());
        settings.video_range = VideoRange::Hdr;
        assert!(!settings.prefers_vulkan_encoder());
        settings.video_range = VideoRange::Hdr10Plus;
        assert!(!settings.prefers_vulkan_encoder());
        settings.video_range = VideoRange::DolbyVision;
        assert!(!settings.prefers_vulkan_encoder());
        settings.video_range = VideoRange::Sdr;
        settings.codec = CodecPreference::PyroWave;
        assert!(!settings.prefers_vulkan_encoder());
    }

    #[test]
    fn vulkan_decoding_is_not_tried_for_pyrowave_or_software_decoding() {
        let mut settings = StreamSettings::default();
        assert!(!settings.tries_vulkan_decode());
        settings.vulkan_decode = true;
        assert!(settings.tries_vulkan_decode());
        settings.codec = CodecPreference::PyroWave;
        assert!(!settings.tries_vulkan_decode());
        settings.codec = CodecPreference::Hevc;
        assert!(settings.tries_vulkan_decode());
        settings.hardware_decoding = false;
        assert!(!settings.tries_vulkan_decode());
    }

    #[test]
    #[cfg(not(target_os = "android"))]
    fn the_report_names_the_frame_pacing() {
        let settings = StreamSettings {
            frame_pacing: FramePacing::Balanced,
            ..StreamSettings::default()
        };
        let mut report = crate::report::StreamReport::new("Pacing", 0);
        settings.add_to_report(&mut report);
        let text = report.render_with_logs(&[]);
        let line = text.lines().find(|line| line.contains("frame pacing")).unwrap();
        assert!(line.ends_with("Balanced"));
    }

    #[test]
    fn defaults_roundtrip() {
        let s = StreamSettings::default();
        let json = serde_json::to_string(&s).unwrap();
        assert_eq!(serde_json::from_str::<StreamSettings>(&json).unwrap(), s);
        // Missing fields fall back to defaults.
        let partial: StreamSettings =
            serde_json::from_str(r#"{"fps": 120, "codec": "av1", "show_stream_report": false}"#).unwrap();
        assert_eq!(partial.fps, 120);
        assert_eq!(partial.codec, CodecPreference::Av1);
        assert_eq!(partial.width, 1920);
        assert_eq!(partial.frame_pacing, FramePacing::MinLatency);
        assert_eq!(partial.controller_model, None);
        assert!(partial.controller_rumble);
        assert_eq!(partial.bitrate_for_network(true), partial.bitrate_kbps);
        assert!(partial.show_stats_overlay);
        assert_eq!(partial.stats_layout, StatsLayout::Horizontal);
        assert_eq!(partial.stats_position, StatsPosition::TopLeft);
        assert!(!partial.show_stream_report);
    }

    #[test]
    fn saved_hdr_preferences_migrate_and_preserve_hdr10plus() {
        use crate::profiles::StreamProfile;

        for (field, expected) in [
            (r#""hdr":false"#, VideoRange::Sdr),
            (r#""hdr":true"#, VideoRange::Hdr),
            (r#""video_range":"hdr10plus""#, VideoRange::Hdr10Plus),
        ] {
            let saved = format!("{{{field}}}");
            let settings: StreamSettings = serde_json::from_str(&saved).unwrap();
            let profile: StreamProfile = serde_json::from_str(&saved).unwrap();
            assert_eq!(settings.video_range, expected);
            assert_eq!(profile.apply(&StreamSettings::default()).video_range, expected);
            let roundtrip: StreamSettings = serde_json::from_value(serde_json::to_value(&settings).unwrap()).unwrap();
            assert_eq!(roundtrip, settings);
        }
    }

    #[test]
    fn metered_bitrate_only_lowers_the_request_on_metered_networks() {
        let mut settings = StreamSettings {
            bitrate_kbps: 20_000,
            metered_bitrate_kbps: 2_500,
            ..StreamSettings::default()
        };
        assert_eq!(settings.bitrate_for_network(true), 2_500);
        assert_eq!(settings.bitrate_for_network(false), 20_000);
        settings.bitrate_kbps = 1_000;
        assert_eq!(settings.bitrate_for_network(true), 1_000);
    }

    #[test]
    fn the_adaptive_bitrate_marker_survives_the_metered_path() {
        // Zero is the adaptive marker: the metered ceiling must not turn it
        // into a fixed request, on metered networks or not.
        let settings = StreamSettings {
            bitrate_kbps: 0,
            metered_bitrate_kbps: 2_500,
            ..StreamSettings::default()
        };
        assert_eq!(settings.bitrate_for_network(true), 0);
        assert_eq!(settings.bitrate_for_network(false), 0);
    }

    #[test]
    fn media_encryption_defaults_to_automatic_and_round_trips() {
        for (settings, expected) in [
            ("{}", MediaEncryptionPolicy::Automatic),
            (
                r#"{"media_encryption":"host_requirements"}"#,
                MediaEncryptionPolicy::HostRequirements,
            ),
            (r#"{"media_encryption":"require"}"#, MediaEncryptionPolicy::Require),
        ] {
            let loaded: StreamSettings = serde_json::from_str(settings).unwrap();
            assert_eq!(loaded.media_encryption, expected);
            let saved = serde_json::to_string(&loaded).unwrap();
            assert_eq!(
                serde_json::from_str::<StreamSettings>(&saved).unwrap().media_encryption,
                expected
            );
        }
    }

    #[test]
    fn the_streaming_protocol_round_trips_and_an_unknown_one_costs_nothing() {
        let load = |saved: &str| serde_json::from_str::<StreamSettings>(saved).unwrap();
        for (saved, expected) in [
            (r#"{"fps":120}"#, StreamingProtocol::GameStream),
            (
                r#"{"fps":120,"streaming_protocol":"gamestream"}"#,
                StreamingProtocol::GameStream,
            ),
            (
                r#"{"fps":120,"streaming_protocol":"webtransport"}"#,
                StreamingProtocol::WebTransport,
            ),
            // A later version's, and damaged ones.
            (
                r#"{"fps":120,"streaming_protocol":"automatic"}"#,
                StreamingProtocol::GameStream,
            ),
            (
                r#"{"fps":120,"streaming_protocol":null}"#,
                StreamingProtocol::GameStream,
            ),
            (r#"{"fps":120,"streaming_protocol":7}"#, StreamingProtocol::GameStream),
        ] {
            let loaded = load(saved);
            assert_eq!((loaded.streaming_protocol, loaded.fps), (expected, 120), "{saved}");
            assert_eq!(load(&serde_json::to_string(&loaded).unwrap()), loaded);
        }
    }

    #[test]
    fn bitrate_scales() {
        assert_eq!(StreamSettings::suggested_bitrate_kbps(1920, 1080, 60), 20_000);
        assert!(StreamSettings::suggested_bitrate_kbps(3840, 2160, 60) > 60_000);
        assert!(StreamSettings::suggested_bitrate_kbps(1280, 720, 60) < 20_000);
    }
}
