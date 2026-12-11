//! Timing starts with the launch page. The first-picture deadline starts
//! separately, after the host has accepted the stream connection.
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use hestia_core::handoff::{self, ReconnectSchedule};
use hestia_core::stream::control::HostHandoff;
use hestia_core::stream::video::FIRST_DATA_TIMEOUT;
use hestia_core::{HestiaClient, StreamSettings, VideoRange};
use hestia_media::{AudioFormat, AudioSink, VideoFormat};
use log::info;

use super::Controller;

const MINIMUM_DISPLAY: Duration = Duration::from_secs(2);
pub(super) const HDR_FALLBACK_NOTICE: &str = "The host and decoder have no compatible HDR codec. Streaming in SDR.";

#[derive(Clone, Copy)]
pub(super) struct Launch {
    pub seq: u64,
    pub shown_at: Instant,
    pub hdr_fallback: bool,
}

#[derive(Debug, PartialEq)]
pub(super) enum LaunchStatus {
    Wait(Duration),
    Reveal,
    TimedOut,
}

impl Launch {
    pub fn apply_hdr_limit(&mut self, settings: &mut StreamSettings, formats: &[VideoFormat], host_modes: u32) {
        self.hdr_fallback =
            settings.video_range.is_hdr() && !hestia_core::stream::sdp::can_negotiate_hdr(formats, host_modes);
        if self.hdr_fallback {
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

pub(super) const HANDOFF_STATUS: &str = "Switching to your desktop…";

/// A launch that picks up after a pre-login host handed over to a logged-in
/// session: the same app on the same host, once the host answers again.
pub(super) struct HandoffResume {
    pub host_id: String,
    /// When the stream from the pre-login host ended.
    pub ended_at: Instant,
    pub schedule: ReconnectSchedule,
}

impl HandoffResume {
    pub fn new(host_id: String, notice: HostHandoff, ended_at: Instant) -> Self {
        let window = handoff::reconnect_window(notice.reconnect_window);
        Self {
            host_id,
            ended_at,
            schedule: ReconnectSchedule::new(window),
        }
    }

    pub fn window_over(&self) -> bool {
        self.ended_at.elapsed() >= self.schedule.window()
    }
}

/// Why waiting for the host after a handoff stopped short.
pub(super) enum HandoffWait {
    Cancelled,
    /// The host never answered in the window; the last failure.
    TimedOut(String),
    /// The host answered with something waiting won't change.
    Failed(String),
}

impl Controller {
    /// Probes the host on the schedule until it answers, the window ends or
    /// the launch is cancelled. Runs on the launch thread.
    pub(super) fn await_handoff_host(
        &self,
        core: &HestiaClient,
        seq: u64,
        resume: &mut HandoffResume,
    ) -> Result<(), HandoffWait> {
        let mut last_error = "the host did not answer".to_owned();
        loop {
            let Some(delay) = resume.schedule.next(resume.ended_at.elapsed()) else {
                return Err(HandoffWait::TimedOut(last_error));
            };
            // Sleep in slices so a cancel takes effect at once.
            let until = Instant::now() + delay;
            while let Some(left) = until.checked_duration_since(Instant::now()).filter(|d| !d.is_zero()) {
                if !self.launch_current(seq) {
                    return Err(HandoffWait::Cancelled);
                }
                std::thread::sleep(left.min(Duration::from_millis(50)));
            }
            if !self.launch_current(seq) {
                return Err(HandoffWait::Cancelled);
            }
            match core.query_server_info(&resume.host_id) {
                Ok(_) => {
                    info!(
                        "host answered {} ms after the handoff (probe {})",
                        resume.ended_at.elapsed().as_millis(),
                        resume.schedule.attempts()
                    );
                    return Ok(());
                }
                Err(e) if handoff::is_transient(&e) => last_error = e.to_string(),
                Err(e) => return Err(HandoffWait::Failed(e.to_string())),
            }
        }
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
            hdr_fallback: false,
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
    fn handoff_resume_takes_the_hosts_window_from_the_end_of_the_stream() {
        let ended = Instant::now() - Duration::from_secs(3);
        let resume = HandoffResume::new(
            "host".into(),
            HostHandoff {
                reconnect_window: Some(Duration::from_secs(45)),
            },
            ended,
        );
        assert_eq!(resume.schedule.window(), Duration::from_secs(45));
        assert!(!resume.window_over());
        let silent = HandoffResume::new("host".into(), HostHandoff { reconnect_window: None }, ended);
        assert_eq!(silent.schedule.window(), handoff::DEFAULT_WINDOW);
        let late = HandoffResume::new(
            "host".into(),
            HostHandoff {
                reconnect_window: Some(Duration::from_secs(10)),
            },
            Instant::now() - Duration::from_secs(11),
        );
        assert!(late.window_over());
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
            hdr_fallback: false,
        };

        launch.apply_hdr_limit(&mut settings, &[SDR, hdr], SCM_HEVC_MAIN10);
        assert_eq!(settings.video_range, VideoRange::Hdr);
        assert!(!launch.hdr_fallback);

        launch.apply_hdr_limit(&mut settings, &[SDR, hdr], SCM_AV1_MAIN10);
        assert_eq!(settings.video_range, VideoRange::Sdr);
        assert!(launch.hdr_fallback);

        launch.apply_hdr_limit(&mut settings, &[SDR], SCM_HEVC_MAIN10);
        assert_eq!(settings.video_range, VideoRange::Sdr);
        assert!(!launch.hdr_fallback);
    }
}
