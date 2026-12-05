//! Timing starts with the launch page. The first-picture deadline starts
//! separately, after the host has accepted the stream connection.
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use hestia_core::stream::video::FIRST_DATA_TIMEOUT;
use hestia_core::{StreamSettings, VideoRange};
use hestia_media::{AudioFormat, AudioSink, FrameDecoder, VideoFormat};

const MINIMUM_DISPLAY: Duration = Duration::from_secs(2);
pub(super) const HDR_FALLBACK_NOTICE: &str = "The host and decoder have no compatible HDR codec. Streaming in SDR.";

#[derive(Clone, Copy)]
pub(super) struct Launch {
    pub seq: u64,
    pub shown_at: Instant,
    pub hdr_fallback: bool,
    pub(super) hdr_check: Option<super::hdr_check::HdrCheck>,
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

pub(super) fn apply_decoder_rate_limit(
    settings: &mut StreamSettings,
    decoder: &dyn FrameDecoder,
) -> Result<Option<String>, String> {
    let max_fps = decoder.max_stream_fps(settings.width, settings.height)?;
    let requested = settings.fps;
    if requested <= max_fps {
        return Ok(None);
    }

    settings.fps = crate::view::FRAME_RATES
        .into_iter()
        .rfind(|&fps| fps <= max_fps)
        .unwrap_or(max_fps);
    Ok(Some(format!(
        "{} supports {}×{} at up to {} fps. Requested {} fps, asking the host for {} fps.",
        decoder.name(),
        settings.width,
        settings.height,
        max_fps,
        requested,
        settings.fps
    )))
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

    #[cfg(feature = "openh264")]
    #[test]
    fn software_decoder_requests_4k60_and_preserves_the_saved_selection() {
        use hestia_core::nvhttp::LaunchRequest;
        use hestia_media::{Colorimetry, software_h264::OpenH264Decoder};

        let decoder = OpenH264Decoder::new(Colorimetry::default()).unwrap();
        let saved = StreamSettings {
            width: 3840,
            height: 2160,
            fps: 120,
            ..Default::default()
        };
        let mut effective = saved.clone();
        let notice = apply_decoder_rate_limit(&mut effective, &decoder).unwrap();
        assert!(notice.unwrap().contains("asking the host for 60 fps"));
        let request = LaunchRequest::new(1, effective.width, effective.height, effective.fps);
        assert!(
            request
                .query_pairs()
                .iter()
                .any(|(key, value)| *key == "mode" && value == "3840x2160x60")
        );
        assert_eq!(saved.fps, 120);

        effective.width = 2560;
        effective.height = 1440;
        effective.fps = 120;
        assert_eq!(apply_decoder_rate_limit(&mut effective, &decoder), Ok(None));
        assert_eq!(effective.fps, 120);
    }

    #[test]
    fn fast_and_slow_hosts_share_the_visible_minimum() {
        let start = Instant::now();
        let launch = Launch {
            seq: 1,
            shown_at: start,
            hdr_fallback: false,
            hdr_check: None,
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
            hdr_check: None,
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
