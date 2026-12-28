//! Timing starts with the launch page. The first-picture deadline starts
//! separately, after the host has accepted the stream connection.
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use hestia_core::nvhttp::{NvHttpError, ServerInfo};
use hestia_core::stream::video::FIRST_DATA_TIMEOUT;
use hestia_core::{CodecPreference, CoreError, StreamSettings, VideoRange};
use hestia_media::{AudioFormat, AudioSink, VideoFormat};

const MINIMUM_DISPLAY: Duration = Duration::from_secs(2);

#[derive(Clone, Copy)]
pub(super) struct Launch {
    pub seq: u64,
    pub shown_at: Instant,
    /// Resumed with mouse capture on, as it was before the drop.
    pub mouse_capture: bool,
    /// The codec chosen in Settings; HDR on Android replaces PyroWave.
    pub codec: CodecPreference,
    /// Why the stream is SDR although HDR is on, for the user.
    pub hdr_fallback: Option<&'static str>,
    /// Started by itself after a drop; such a stream is not resumed again.
    pub resumed: bool,
    /// Resumed with the microphone off, as it was before the drop.
    pub microphone_off: bool,
}

pub(super) const RESUME_STATUS: &str = "The connection to the host was lost. Reconnecting…";
/// How long after the drop another attempt may still start.
const RESUME_WINDOW: Duration = Duration::from_secs(30);
/// How long the host may take to answer a resume. Hermes drops a session that
/// nobody connects to after 10 s, so a later answer is no use.
pub(super) const RESUME_ANSWER: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 15 });

/// The one automatic restart of an app whose stream dropped.
pub(super) struct Resume {
    /// The launch reserved when the stream dropped, so Back cancels at once.
    pub seq: u64,
    pub host_id: String,
    pub app_id: u32,
    /// Mouse capture was on when the stream dropped.
    pub mouse_capture: bool,
    pub dropped_at: Instant,
    /// Muted when the stream dropped, or not working.
    pub microphone_off: bool,
    /// Why the stream dropped, and where its report was saved.
    pub reason: String,
    pub report: Option<PathBuf>,
}

impl Resume {
    /// Whether to resume a stream that ended: only one the user was watching,
    /// that nobody ended, and that is not itself a resumed one.
    pub fn wanted(dropped: bool, watching: bool, launch: &Launch) -> bool {
        dropped && watching && !launch.resumed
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

impl Launch {
    pub fn apply_hdr_limit(&mut self, settings: &mut StreamSettings, formats: &[VideoFormat], host: &ServerInfo) {
        self.hdr_fallback = None;
        if settings.video_range.is_hdr()
            && !hestia_core::stream::sdp::can_negotiate_hdr(formats, host.codec_mode_support, host.pyrowave_hdr10)
        {
            self.hdr_fallback = Some(no_hdr_screen().unwrap_or_else(|| no_hdr_codec(settings, formats, host)));
            settings.video_range = VideoRange::Sdr;
        }
    }

    pub fn status(self, now: Instant, connected: Instant, picture_ready: bool) -> LaunchStatus {
        let minimum_left = MINIMUM_DISPLAY.saturating_sub(now.duration_since(self.shown_at));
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

/// Why no screen of this device can show HDR now, if none can.
#[cfg(target_os = "linux")]
fn no_hdr_screen() -> Option<&'static str> {
    use hestia_media::wayland_colour::{ColourManagement, HdrOutput};

    let colour = ColourManagement::query();
    HdrOutput::current()
        .shows(colour.as_ref().map_err(String::as_str))
        .err()?;
    Some(if colour.is_ok_and(|c| c.takes_hdr_video()) {
        "No screen of this device is in HDR mode. Turn on HDR in its display settings. Streaming in SDR."
    } else {
        "This desktop can't show HDR from apps. KDE Plasma 6 and recent GNOME can, on Wayland. Streaming in SDR."
    })
}

#[cfg(target_os = "android")]
fn no_hdr_screen() -> Option<&'static str> {
    (!crate::platform::display_supports_hdr10()).then_some(
        "This screen doesn't show HDR10 in its current mode. On a TV, check its HDR settings. Streaming in SDR.",
    )
}

#[cfg(not(any(target_os = "android", target_os = "linux")))]
fn no_hdr_screen() -> Option<&'static str> {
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
    } else if settings.hardware_decoding
        && settings.gpu_video
        && !settings.vulkan_decode
        && settings.codec != CodecPreference::PyroWave
    {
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
            resumed: false,
            microphone_off: false,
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
        assert_eq!(launch.status(late, late, true), LaunchStatus::Reveal);
        assert_eq!(
            launch.status(late + FIRST_DATA_TIMEOUT, late, false),
            LaunchStatus::TimedOut
        );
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
            resumed: false,
            microphone_off: false,
        };
        assert!(Resume::wanted(true, true, &first));
        assert!(!Resume::wanted(false, true, &first), "the user or the host ended it");
        assert!(!Resume::wanted(true, false, &first), "no picture yet");
        assert!(!Resume::wanted(true, true, &Launch { resumed: true, ..first }));

        let resume = Resume {
            seq: 2,
            host_id: "host".into(),
            app_id: 1,
            mouse_capture: false,
            dropped_at: now,
            microphone_off: false,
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
            resumed: false,
            microphone_off: false,
        };

        let host = |codec_mode_support| ServerInfo {
            codec_mode_support,
            ..Default::default()
        };

        launch.apply_hdr_limit(&mut settings, &[SDR, hdr], &host(SCM_HEVC_MAIN10));
        assert_eq!(settings.video_range, VideoRange::Hdr);
        assert!(launch.hdr_fallback.is_none());

        launch.apply_hdr_limit(&mut settings, &[SDR, hdr], &host(SCM_AV1_MAIN10));
        assert_eq!(settings.video_range, VideoRange::Sdr);
        assert!(launch.hdr_fallback.is_some());

        launch.apply_hdr_limit(&mut settings, &[SDR], &host(SCM_HEVC_MAIN10));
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
            launch.apply_hdr_limit(&mut settings, &[pyrowave(ten_bit)], &host);
            assert_eq!(settings.video_range, range);
        }
    }
}
