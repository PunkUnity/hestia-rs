//! Timing starts with the launch page. The first-picture deadline starts
//! separately, after the host has accepted the stream connection.
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use hestia_core::nvhttp::{NvHttpError, ServerInfo};
use hestia_core::presets::{Preset, preset_mode_after};
use hestia_core::stream::video::FIRST_DATA_TIMEOUT;
use hestia_core::{CodecPreference, CoreError, StreamSettings, VideoRange};
use hestia_media::native_picture::GpuRendererStatus;
#[cfg(target_os = "linux")]
use hestia_media::wayland_colour::{ColourManagement, HdrOutput};
use hestia_media::{AudioFormat, AudioSink, VideoCodec, VideoFormat};

const MINIMUM_DISPLAY: Duration = Duration::from_secs(2);

#[derive(Clone, Copy)]
pub(super) struct Launch {
    pub seq: u64,
    pub shown_at: Instant,
    /// Resumed with mouse capture on, as it was before the restart.
    pub mouse_capture: bool,
    /// The codec chosen in Settings; HDR on Android replaces PyroWave.
    pub codec: CodecPreference,
    /// Why the stream is SDR although HDR is on, for the user.
    pub hdr_fallback: Option<&'static str>,
    /// Why the host wasn't asked for WebTransport although it is chosen.
    pub no_webtransport: Option<&'static str>,
    /// It was asked for in HDR.
    pub hdr: bool,
    /// Why it started by itself, if it did.
    pub restarted: Option<Restart>,
    /// The preset, and the mode asked for with it.
    pub preset: Preset,
    pub mode: (u32, u32, u32),
    /// The host says that the app goes on when the stream ends. Otherwise the
    /// stream doesn't follow the screen: that could close a game.
    pub keeps_app: bool,
    /// Resumed with the microphone off, as it was before the restart.
    pub microphone_off: bool,
    /// The frame rate asked for, when this device decodes only a lower one.
    pub asked_fps: Option<u32>,
}

/// Why a stream starts again by itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Restart {
    /// It dropped.
    Drop,
    /// Its preset means another mode on the screen it is on now.
    Screen,
}

impl Restart {
    /// On the launch page until the picture is back.
    pub fn status(self) -> &'static str {
        match self {
            Self::Drop => "The connection to the host was lost. Reconnecting…",
            Self::Screen => "Fitting the stream to this screen…",
        }
    }

    /// Once it is.
    pub fn notice(self) -> &'static str {
        match self {
            Self::Drop => "The connection was lost. The stream started again.",
            Self::Screen => "The stream started again to fit this screen.",
        }
    }

    /// When it doesn't come back; "the stream could not start again" follows.
    pub fn failure(self) -> &'static str {
        match self {
            Self::Drop => "The connection was lost",
            Self::Screen => "The screen changed",
        }
    }
}

/// How long after the drop another attempt may still start.
const RESUME_WINDOW: Duration = Duration::from_secs(30);
/// How long the host may take to answer a resume. Hermes drops a session that
/// nobody connects to after 10 s, so a later answer is no use.
pub(super) const RESUME_ANSWER: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 15 });

/// An automatic restart of an app's stream.
pub(super) struct Resume {
    pub why: Restart,
    /// The launch reserved when the stream ended, so Back cancels at once.
    pub seq: u64,
    pub host_id: String,
    pub app_id: u32,
    /// Mouse capture was on when the stream ended.
    pub mouse_capture: bool,
    pub dropped_at: Instant,
    /// Muted when the stream ended, or not working.
    pub microphone_off: bool,
    /// Asked for in HDR when it started.
    pub hdr: bool,
    /// The codec it had, unless its decoder failed.
    pub codec: Option<VideoCodec>,
    /// Why the stream ended, and where its report was saved.
    pub reason: String,
    pub report: Option<PathBuf>,
}

impl Resume {
    /// Whether a stream starts again: only one the user was watching, and
    /// after a drop not one that already came back from a drop.
    pub fn wanted(why: Option<Restart>, watching: bool, launch: &Launch) -> bool {
        watching && why.is_some_and(|why| why == Restart::Screen || launch.restarted != Some(why))
    }

    /// Whether the host refused `error`'s attempt over its HDR: a display that
    /// this app started on in SDR may have to stay in SDR.
    pub fn hdr_refused(&self, error: &CoreError, asked_for_hdr: bool) -> bool {
        asked_for_hdr
            && !self.hdr
            && matches!(error, CoreError::Host(e @ NvHttpError::Host { code: 503, .. }) if !e.is_launch_pending())
    }

    /// The wait before trying again after `error`, `None` to give up: only
    /// failures that waiting can change, and only inside the window.
    pub fn retry_after(&self, error: &CoreError, attempt: u32, now: Instant) -> Option<Duration> {
        let passing = match error {
            CoreError::Host(NvHttpError::Io(_)) => true,
            // Still ending the old session, or finishing another handshake.
            CoreError::Host(NvHttpError::Host { code: 409 | 503, .. } | NvHttpError::HttpStatus(409 | 503)) => true,
            _ => false,
        };
        let delay = Duration::from_millis(500 << attempt.min(2));
        (passing && !self.is_late(now + delay)).then_some(delay)
    }

    /// Too long after the drop to start another attempt.
    pub fn is_late(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.dropped_at) >= RESUME_WINDOW
    }

    /// Why no other attempt may start now: what the last one ended with, or
    /// that the old stream left no time for a first one.
    pub fn late_error(&self, now: Instant, last: &mut Option<CoreError>) -> Option<CoreError> {
        self.is_late(now).then(|| {
            last.take()
                .unwrap_or_else(|| CoreError::Invalid("ending the old stream took too long".into()))
        })
    }
}

#[derive(Debug, PartialEq)]
pub(super) enum LaunchStatus {
    Wait(Duration),
    Reveal,
    TimedOut,
}

/// Said when a stream runs in SDR because of [`Resume::hdr_refused`],
/// or because the host said so itself.
pub(super) const HDR_REFUSED: &str = "The host could not turn on HDR for this app. Streaming in SDR.";

impl Launch {
    pub fn apply_hdr_limit(
        &mut self,
        settings: &mut StreamSettings,
        formats: &[VideoFormat],
        host: &ServerInfo,
        window: &GpuRendererStatus,
    ) {
        self.hdr_fallback = None;
        if settings.video_range.is_hdr()
            && !hestia_core::stream::sdp::can_negotiate_hdr(formats, host.codec_mode_support, host.pyrowave_hdr10)
        {
            self.hdr_fallback = Some(no_hdr_screen(window).unwrap_or_else(|| no_hdr_codec(settings, formats, host)));
            settings.video_range = VideoRange::Sdr;
        }
    }

    pub fn rate_notice(&self, settings: &StreamSettings) -> Option<String> {
        self.asked_fps.map(|asked| {
            let (width, height, fps) = (settings.width, settings.height, settings.fps);
            if settings.codec == CodecPreference::H264 {
                format!("This device can't decode H.264 in {width}×{height} at {asked} fps. Streaming at {fps} fps.")
            } else {
                format!("This device can't decode this host's {width}×{height} at {asked} fps. Streaming at {fps} fps.")
            }
        })
    }

    /// The mode its preset means on a screen of `native`, if that is another
    /// one than was asked for.
    pub fn other_mode_on(&self, native: (u32, u32, u32), known_rate: bool) -> Option<(u32, u32, u32)> {
        let mode = preset_mode_after(self.preset, self.mode, native, known_rate);
        let (w, h, fps, _) = mode.filter(|_| self.keeps_app)?;
        Some((w, h, fps)).filter(|mode| *mode != self.mode)
    }

    pub fn status(self, now: Instant, connected: Instant, picture_ready: bool) -> LaunchStatus {
        // The user watches this one already: back as soon as it can be.
        let minimum = match self.restarted {
            Some(_) => Duration::ZERO,
            None => MINIMUM_DISPLAY,
        };
        let minimum_left = minimum.saturating_sub(now.duration_since(self.shown_at));
        if !minimum_left.is_zero() {
            return LaunchStatus::Wait(minimum_left);
        }
        if picture_ready {
            return LaunchStatus::Reveal;
        }
        let time_left = FIRST_DATA_TIMEOUT.saturating_sub(now.duration_since(connected));
        if time_left.is_zero() {
            LaunchStatus::TimedOut
        } else {
            // Only while waiting for the first presentation. Normal playback
            // already records its handoffs for CPU, native GPU and direct video.
            LaunchStatus::Wait(time_left.min(Duration::from_millis(16)))
        }
    }
}

/// Why no screen of this device can show HDR now, or this window can't, if so.
#[cfg(target_os = "linux")]
fn no_hdr_screen(window: &GpuRendererStatus) -> Option<&'static str> {
    not_shown(HdrOutput::current(), &ColourManagement::query(), window)
}

#[cfg(target_os = "linux")]
fn not_shown(
    output: HdrOutput,
    colour: &Result<ColourManagement, String>,
    window: &GpuRendererStatus,
) -> Option<&'static str> {
    if let Ok(shown) = output.shows(colour.as_ref().map_err(String::as_str)) {
        shown.in_window(window.ten_bit_window().as_ref()).err()?;
        return Some("This window can't show HDR. Streaming in SDR.");
    }
    Some(if colour.as_ref().is_ok_and(|c| c.takes_hdr_video()) {
        "No screen of this device is in HDR mode. Turn on HDR in its display settings. Streaming in SDR."
    } else {
        "This desktop can't show HDR from apps. KDE Plasma 6 and recent GNOME can, on Wayland. Streaming in SDR."
    })
}

#[cfg(target_os = "android")]
fn no_hdr_screen(_: &GpuRendererStatus) -> Option<&'static str> {
    (!crate::platform::display_supports_hdr10()).then_some(
        "This screen doesn't show HDR10 in its current mode. On a TV, check its HDR settings. Streaming in SDR.",
    )
}

#[cfg(not(any(target_os = "android", target_os = "linux")))]
fn no_hdr_screen(_: &GpuRendererStatus) -> Option<&'static str> {
    None
}

/// Why the host and this device have no HDR format in common.
fn no_hdr_codec(settings: &StreamSettings, formats: &[VideoFormat], host: &ServerInfo) -> &'static str {
    use hestia_core::nvhttp::codecs::{SCM_AV1_MAIN10, SCM_HEVC_MAIN10};

    if formats.iter().any(|f| f.ten_bit) || host.codec_mode_support & (SCM_HEVC_MAIN10 | SCM_AV1_MAIN10) == 0 {
        "The host has no HDR codec that this device can play. Streaming in SDR."
    } else if cfg!(target_os = "android") {
        "This device can't decode the host's HDR video at this resolution and frame rate. Try lower ones. \
         Streaming in SDR."
    } else if settings.codec == CodecPreference::PyroWave && !host.pyrowave_hdr10 {
        "This host has no HDR for PyroWave. Streaming in SDR."
    } else if !settings.hardware_decoding {
        "HDR needs hardware decoding, which is turned off in Settings. Streaming in SDR."
    } else if !settings.gpu_video {
        "HDR needs GPU colour conversion, which is turned off in Settings. Streaming in SDR."
    } else if !settings.vulkan_decode && settings.codec != CodecPreference::PyroWave {
        "Hestia found no HDR decoder on this device. Vulkan Video decoding in Settings may help. Streaming in SDR."
    } else {
        "Hestia found no HDR decoder on this device. Streaming in SDR."
    }
}

/// Set up the audio device during negotiation; start it at live audio when
/// the picture is revealed. Startup packets are never queued for replay.
pub(super) struct LaunchAudio {
    pub output: Box<dyn AudioSink>,
    pub revealed: Arc<AtomicBool>,
}

impl AudioSink for LaunchAudio {
    fn setup(&mut self, format: &AudioFormat) -> Result<(), String> {
        self.output.setup(format)
    }

    fn submit(&mut self, packet: &[u8]) {
        if self.revealed.load(Ordering::Relaxed) {
            self.output.submit(packet);
        }
    }

    fn reset_decoder(&mut self) -> Result<(), String> {
        self.output.reset_decoder()
    }

    fn cleanup(&mut self) {
        self.output.cleanup();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_and_slow_hosts_share_the_visible_minimum() {
        let start = Instant::now();
        let launch = Launch {
            seq: 1,
            shown_at: start,
            mouse_capture: false,
            codec: CodecPreference::Auto,
            hdr_fallback: None,
            no_webtransport: None,
            hdr: false,
            restarted: None,
            preset: Preset::Custom,
            mode: (1920, 1080, 60),
            keeps_app: true,
            microphone_off: false,
            asked_fps: None,
        };
        let early = start + Duration::from_millis(450);
        assert_eq!(
            launch.status(early, early, true),
            LaunchStatus::Wait(Duration::from_millis(1550))
        );
        assert_eq!(
            launch.status(start + MINIMUM_DISPLAY, early, true),
            LaunchStatus::Reveal
        );
        let late = start + Duration::from_secs(9);
        assert!(matches!(launch.status(late, late, false), LaunchStatus::Wait(_)));
        // Nobody waits for the page when a stream comes back by itself.
        for restarted in [Restart::Drop, Restart::Screen] {
            let restarted = Some(restarted);
            assert_eq!(
                Launch { restarted, ..launch }.status(early, early, true),
                LaunchStatus::Reveal
            );
        }
        assert_eq!(launch.status(late, late, true), LaunchStatus::Reveal);
        assert_eq!(
            launch.status(late + FIRST_DATA_TIMEOUT, late, false),
            LaunchStatus::TimedOut
        );
    }

    #[test]
    fn only_a_preset_wants_another_mode_on_another_screen() {
        let mut launch = Launch {
            seq: 1,
            shown_at: Instant::now(),
            mouse_capture: false,
            codec: CodecPreference::Auto,
            hdr_fallback: None,
            no_webtransport: None,
            hdr: false,
            restarted: None,
            preset: Preset::Balanced,
            mode: (1920, 1080, 60),
            keeps_app: true,
            microphone_off: false,
            asked_fps: None,
        };
        assert_eq!(launch.other_mode_on((1920, 1080, 60), true), None);
        // Balanced stays at 60 fps.
        assert_eq!(launch.other_mode_on((1920, 1080, 144), true), None);
        assert_eq!(launch.other_mode_on((2560, 1440, 144), true), Some((2560, 1440, 60)));
        launch.preset = Preset::Quality;
        assert_eq!(launch.other_mode_on((1920, 1080, 144), true), Some((1920, 1080, 144)));
        // A launch keeps a higher rate where the screen's is a guess, and so
        // does the stream: it would start again for ever.
        launch.mode = (1920, 1080, 144);
        assert_eq!(launch.other_mode_on((1920, 1080, 60), false), None);
        launch.mode = (1920, 1080, 60);
        assert_eq!(launch.other_mode_on((1920, 1080, 144), false), Some((1920, 1080, 144)));
        assert_eq!(launch.other_mode_on((2560, 1440, 60), false), Some((2560, 1440, 60)));
        launch.keeps_app = false;
        assert_eq!(launch.other_mode_on((1920, 1080, 144), true), None);
        launch.keeps_app = true;
        launch.preset = Preset::Custom;
        assert_eq!(launch.other_mode_on((2560, 1440, 144), true), None);
    }

    #[test]
    fn resumes_once_and_only_after_a_drop() {
        let now = Instant::now();
        let first = Launch {
            seq: 1,
            shown_at: now,
            mouse_capture: false,
            codec: CodecPreference::Auto,
            hdr_fallback: None,
            no_webtransport: None,
            hdr: false,
            restarted: None,
            preset: Preset::Custom,
            mode: (1920, 1080, 60),
            keeps_app: true,
            microphone_off: false,
            asked_fps: None,
        };
        let after = |why| Launch {
            restarted: Some(why),
            ..first
        };
        let (dropped, screen) = (Some(Restart::Drop), Some(Restart::Screen));
        assert!(Resume::wanted(dropped, true, &first));
        assert!(!Resume::wanted(None, true, &first), "the user or the host ended it");
        assert!(!Resume::wanted(dropped, false, &first), "no picture yet");
        assert!(!Resume::wanted(dropped, true, &after(Restart::Drop)));
        // The user changes screens as often as they like.
        assert!(Resume::wanted(screen, true, &after(Restart::Screen)));
        assert!(Resume::wanted(screen, true, &after(Restart::Drop)));
        assert!(Resume::wanted(dropped, true, &after(Restart::Screen)));

        let resume = Resume {
            why: Restart::Drop,
            seq: 2,
            host_id: "host".into(),
            app_id: 1,
            mouse_capture: false,
            dropped_at: now,
            microphone_off: false,
            hdr: false,
            codec: None,
            reason: "lost".into(),
            report: None,
        };
        assert!(!resume.is_late(now + RESUME_WINDOW - Duration::from_millis(1)));
        assert!(resume.is_late(now + RESUME_WINDOW));
        let mut last = Some(CoreError::Invalid("the real reason".into()));
        assert!(resume.late_error(now, &mut last).is_none());
        let late = |last: &mut _| resume.late_error(now + RESUME_WINDOW, last).unwrap().to_string();
        assert_eq!(late(&mut last), "the real reason");
        assert_eq!(late(&mut None), "ending the old stream took too long");
        let host = |code| {
            CoreError::Host(NvHttpError::Host {
                code,
                message: String::new(),
            })
        };
        let lost = CoreError::Host(NvHttpError::Io(std::io::ErrorKind::TimedOut.into()));
        assert_eq!(resume.retry_after(&lost, 0, now), Some(Duration::from_millis(500)));
        assert_eq!(resume.retry_after(&lost, 1, now), Some(Duration::from_secs(1)));
        assert_eq!(resume.retry_after(&lost, 2, now), Some(Duration::from_secs(2)));
        assert_eq!(resume.retry_after(&host(503), 9, now), Some(Duration::from_secs(2)));
        assert!(resume.retry_after(&host(409), 0, now).is_some());
        assert_eq!(resume.retry_after(&lost, 0, now + RESUME_WINDOW), None);
        for error in [
            host(401),
            host(403),
            CoreError::Host(NvHttpError::HttpStatus(401)),
            CoreError::Host(NvHttpError::TlsHandshake("refused".into())),
            CoreError::Host(NvHttpError::NotPaired),
            CoreError::Host(NvHttpError::CertificateMismatch),
            CoreError::Invalid("the app is no longer running on the host".into()),
        ] {
            assert_eq!(resume.retry_after(&error, 0, now), None, "{error}");
        }
    }

    #[test]
    fn only_request_hdr_from_the_host_when_both_offer_the_same_ten_bit_mode() {
        use hestia_core::nvhttp::codecs::{SCM_AV1_MAIN10, SCM_HEVC_MAIN10};
        const SDR: VideoFormat = VideoFormat {
            codec: hestia_media::VideoCodec::Hevc,
            ten_bit: false,
            yuv444: false,
        };
        let hdr = VideoFormat { ten_bit: true, ..SDR };
        let mut settings = StreamSettings {
            video_range: VideoRange::Hdr,
            ..Default::default()
        };
        let mut launch = Launch {
            seq: 1,
            shown_at: Instant::now(),
            mouse_capture: false,
            codec: CodecPreference::Auto,
            hdr_fallback: None,
            no_webtransport: None,
            hdr: false,
            restarted: None,
            preset: Preset::Custom,
            mode: (1920, 1080, 60),
            keeps_app: true,
            microphone_off: false,
            asked_fps: None,
        };

        let host = |codec_mode_support| ServerInfo {
            codec_mode_support,
            ..Default::default()
        };

        let window = GpuRendererStatus::default();
        launch.apply_hdr_limit(&mut settings, &[SDR, hdr], &host(SCM_HEVC_MAIN10), &window);
        assert_eq!(settings.video_range, VideoRange::Hdr);
        assert!(launch.hdr_fallback.is_none());

        launch.apply_hdr_limit(&mut settings, &[SDR, hdr], &host(SCM_AV1_MAIN10), &window);
        assert_eq!(settings.video_range, VideoRange::Sdr);
        assert!(launch.hdr_fallback.is_some());

        launch.apply_hdr_limit(&mut settings, &[SDR], &host(SCM_HEVC_MAIN10), &window);
        assert_eq!(settings.video_range, VideoRange::Sdr);
        assert!(launch.hdr_fallback.is_none());

        let why = |settings: &_, formats: &[_], modes| no_hdr_codec(settings, formats, &host(modes));
        assert!(why(&settings, &[SDR], 0).starts_with("The host has no HDR codec"));
        assert!(why(&settings, &[hdr], SCM_AV1_MAIN10).starts_with("The host has no HDR codec"));
        #[cfg(not(target_os = "android"))]
        {
            let hint = "Vulkan Video decoding in Settings";
            assert!(why(&settings, &[SDR], SCM_HEVC_MAIN10).contains(hint));
            settings.vulkan_decode = true;
            assert!(!why(&settings, &[SDR], SCM_HEVC_MAIN10).contains(hint));
            let mut off = settings.clone();
            off.gpu_video = false;
            assert!(why(&off, &[SDR], SCM_HEVC_MAIN10).contains("GPU colour conversion"));
            off.hardware_decoding = false;
            assert!(why(&off, &[SDR], SCM_HEVC_MAIN10).contains("hardware decoding"));
        }

        #[cfg(not(target_os = "android"))]
        {
            let pyrowave = StreamSettings {
                codec: CodecPreference::PyroWave,
                ..settings.clone()
            };
            let mut host = host(SCM_HEVC_MAIN10);
            assert!(no_hdr_codec(&pyrowave, &[SDR], &host).starts_with("This host has no HDR for PyroWave"));
            host.pyrowave_hdr10 = true;
            assert!(no_hdr_codec(&pyrowave, &[SDR], &host).starts_with("Hestia found no HDR decoder"));
        }

        // PyroWave in 10 bits takes the host's own word for it.
        let pyrowave = |ten_bit| VideoFormat {
            codec: hestia_media::VideoCodec::PyroWave,
            ten_bit,
            yuv444: false,
        };
        for (capable, ten_bit, range) in [
            (true, true, VideoRange::Hdr),
            (true, false, VideoRange::Sdr),
            (false, true, VideoRange::Sdr),
        ] {
            settings.video_range = VideoRange::Hdr;
            let host = ServerInfo {
                pyrowave_hdr10: capable,
                ..host(u32::MAX)
            };
            launch.apply_hdr_limit(&mut settings, &[pyrowave(ten_bit)], &host, &window);
            assert_eq!(settings.video_range, range);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_window_that_cannot_show_hdr_is_named() {
        use wayland_protocols::wp::color_management::v1::client::wp_color_manager_v1::{
            Feature, Primaries, RenderIntent, TransferFunction,
        };

        let desktop = Ok(ColourManagement {
            version: Some(1),
            features: vec![Feature::Parametric],
            transfer_functions: vec![TransferFunction::St2084Pq],
            primaries: vec![Primaries::Bt2020],
            intents: vec![RenderIntent::Perceptual],
            outputs: Vec::new(),
        });
        let window = GpuRendererStatus::default();
        assert_eq!(not_shown(HdrOutput::Hdr, &desktop, &window), None, "not looked yet");
        window.set_ten_bit_window(Err("no 10-bit EGL config".into()));
        let notice = |output| not_shown(output, &desktop, &window);
        assert!(notice(HdrOutput::Hdr).is_some_and(|n| n.starts_with("This window can't show HDR")));
        assert!(notice(HdrOutput::Auto).is_some_and(|n| n.starts_with("No screen")));
        assert_eq!(notice(HdrOutput::ToneMap), None);
    }

    #[test]
    fn hdr_is_given_up_only_when_the_host_refuses_it() {
        let mut resume = Resume {
            why: Restart::Screen,
            seq: 1,
            host_id: "host".into(),
            app_id: 1,
            mouse_capture: false,
            dropped_at: Instant::now(),
            microphone_off: false,
            hdr: false,
            codec: None,
            reason: String::new(),
            report: None,
        };
        let host = |code, message: &str| {
            let message = message.into();
            CoreError::Host(NvHttpError::Host { code, message })
        };
        let refusal = host(
            503,
            "Start a fresh Detached desktop to change HDR on its virtual monitor.",
        );
        assert!(resume.hdr_refused(&refusal, true));
        // Not what an SDR request ended with.
        assert!(!resume.hdr_refused(&refusal, false));
        // The network, and the old session still ending, say nothing about HDR.
        let io = CoreError::Host(NvHttpError::Io(std::io::ErrorKind::TimedOut.into()));
        assert!(!resume.hdr_refused(&io, true));
        assert!(!resume.hdr_refused(&host(409, "This client already has an active stream"), true));
        let pending = host(503, "Another client is still completing its RTSP handshake");
        assert!(!resume.hdr_refused(&pending, true));
        // The stream had HDR, so the host can do it.
        resume.hdr = true;
        assert!(!resume.hdr_refused(&refusal, true));
    }
}
