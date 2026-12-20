//! Video route selection for clients that keep a mirrored stream on standby.

use std::time::{Duration, Instant};

const VIDEO_TIMEOUT: Duration = Duration::from_millis(250);
const OPUS_STALL_TIMEOUT: Duration = Duration::from_millis(120);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    WebTransport,
    GameStream,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoRoute {
    Starting(Option<Instant>),
    WebTransport(Instant),
    FallbackPending,
    WaitingForGameStreamKeyframe,
    GameStream,
}

#[derive(Debug, PartialEq, Eq)]
pub enum VideoAction {
    Skip,
    RequestKeyframe,
    Decode,
}

impl VideoRoute {
    pub fn new(has_offer: bool) -> Self {
        if has_offer {
            Self::Starting(None)
        } else {
            Self::FallbackPending
        }
    }

    pub fn select(&mut self, route: Route, keyframe: bool, now: Instant) -> VideoAction {
        match (*self, route) {
            // The mirror can resume until a GameStream keyframe commits the handoff.
            (Self::Starting(_) | Self::WaitingForGameStreamKeyframe, Route::WebTransport) if keyframe => {
                *self = Self::WebTransport(now);
                VideoAction::Decode
            }
            (Self::Starting(None), Route::GameStream) => {
                *self = Self::Starting(Some(now));
                VideoAction::Skip
            }
            (Self::Starting(Some(since)) | Self::WebTransport(since), Route::GameStream)
                if now.saturating_duration_since(since) >= VIDEO_TIMEOUT =>
            {
                self.begin_fallback(keyframe)
            }
            (Self::WebTransport(_), Route::WebTransport) => {
                *self = Self::WebTransport(now);
                VideoAction::Decode
            }
            (Self::FallbackPending, Route::GameStream) => self.begin_fallback(keyframe),
            (Self::WaitingForGameStreamKeyframe, Route::GameStream) if keyframe => {
                *self = Self::GameStream;
                VideoAction::Decode
            }
            (Self::GameStream, Route::GameStream) => VideoAction::Decode,
            _ => VideoAction::Skip,
        }
    }

    fn begin_fallback(&mut self, keyframe: bool) -> VideoAction {
        if keyframe {
            *self = Self::GameStream;
            VideoAction::Decode
        } else {
            *self = Self::WaitingForGameStreamKeyframe;
            VideoAction::RequestKeyframe
        }
    }

    pub fn mirror_ended(&mut self) {
        if matches!(self, Self::Starting(_) | Self::WebTransport(_)) {
            *self = Self::FallbackPending;
        }
    }
}

/// Chooses the audio route while the video path is acquiring or changing reference frames.
#[derive(Default)]
pub struct AudioHandoff {
    last_mirror_packet: Option<Instant>,
    first_game_packet: Option<Instant>,
    gap: Option<Duration>,
}

impl AudioHandoff {
    pub fn accepts(&self, video: VideoRoute, had_mirror_picture: bool, route: Route, now: Instant) -> bool {
        if self.first_game_packet.is_some() {
            return route == Route::GameStream;
        }
        match video {
            VideoRoute::WebTransport(_) => route == Route::WebTransport,
            VideoRoute::GameStream => route == Route::GameStream,
            VideoRoute::FallbackPending | VideoRoute::WaitingForGameStreamKeyframe if had_mirror_picture => {
                // Keep mirror Opus while it is healthy, even when video needs a keyframe.
                route == Route::WebTransport
                    || self
                        .last_mirror_packet
                        .is_none_or(|last| now.duration_since(last) >= OPUS_STALL_TIMEOUT)
            }
            _ => false,
        }
    }

    pub fn note_mirror_packet(&mut self, now: Instant) {
        self.last_mirror_packet = Some(now);
    }

    pub fn first_game_packet(&self) -> Option<Instant> {
        self.first_game_packet
    }

    pub fn gap(&self) -> Option<Duration> {
        self.gap
    }

    /// Returns true when Opus decoder state must be reset for the new route.
    pub fn start_game_stream(&mut self, now: Instant) -> bool {
        self.first_game_packet.get_or_insert(now);
        let Some(last_mirror) = self.last_mirror_packet.take() else {
            return false;
        };
        self.gap = Some(now - last_mirror);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mirror_silence_switches_at_a_fresh_gamestream_keyframe() {
        let mut choice = VideoRoute::Starting(None);
        let start = Instant::now();
        let silent = start + VIDEO_TIMEOUT;
        assert_eq!(choice.select(Route::GameStream, true, start), VideoAction::Skip);
        assert_eq!(choice.select(Route::WebTransport, false, start), VideoAction::Skip);
        assert_eq!(choice.select(Route::WebTransport, true, start), VideoAction::Decode);
        assert_eq!(
            choice.select(Route::GameStream, false, silent),
            VideoAction::RequestKeyframe
        );
        assert_eq!(choice.select(Route::GameStream, false, silent), VideoAction::Skip);
        assert_eq!(choice.select(Route::WebTransport, false, silent), VideoAction::Skip);
        assert_eq!(choice.select(Route::GameStream, true, silent), VideoAction::Decode);
        assert_eq!(choice.select(Route::WebTransport, true, silent), VideoAction::Skip);
        assert_eq!(choice.select(Route::GameStream, false, silent), VideoAction::Decode);
    }

    #[test]
    fn a_recovered_mirror_keyframe_can_resume_before_gamestream_decodes() {
        let start = Instant::now();
        let mut choice = VideoRoute::WebTransport(start);
        let silent = start + VIDEO_TIMEOUT;
        assert_eq!(
            choice.select(Route::GameStream, false, silent),
            VideoAction::RequestKeyframe
        );
        assert_eq!(choice.select(Route::WebTransport, false, silent), VideoAction::Skip);
        assert_eq!(choice.select(Route::WebTransport, true, silent), VideoAction::Decode);
        assert_eq!(choice.select(Route::GameStream, true, silent), VideoAction::Skip);
        assert_eq!(
            choice.select(Route::GameStream, true, silent + VIDEO_TIMEOUT),
            VideoAction::Decode
        );
        assert_eq!(
            choice.select(Route::WebTransport, true, silent + VIDEO_TIMEOUT),
            VideoAction::Skip
        );
    }

    #[test]
    fn missing_or_closed_mirror_can_use_the_next_gamestream_keyframe() {
        let now = Instant::now();
        for state in [VideoRoute::Starting(None), VideoRoute::WebTransport(now)] {
            let mut choice = state;
            choice.mirror_ended();
            assert_eq!(
                choice.select(Route::GameStream, false, now),
                VideoAction::RequestKeyframe
            );
            assert_eq!(choice.select(Route::GameStream, true, now), VideoAction::Decode);
        }
    }

    #[test]
    fn a_mirror_that_never_yields_video_cannot_hold_up_gamestream_indefinitely() {
        let now = Instant::now();
        let mut choice = VideoRoute::Starting(None);
        assert_eq!(choice.select(Route::GameStream, true, now), VideoAction::Skip);
        assert_eq!(
            choice.select(Route::GameStream, true, now + VIDEO_TIMEOUT),
            VideoAction::Decode
        );
    }
    #[test]
    fn healthy_mirror_audio_keeps_playing_while_video_waits_for_a_keyframe() {
        let start = Instant::now();
        let audio = AudioHandoff {
            last_mirror_packet: Some(start),
            ..AudioHandoff::default()
        };
        let video = VideoRoute::WaitingForGameStreamKeyframe;
        let now = start + Duration::from_millis(40);
        assert!(audio.accepts(video, true, Route::WebTransport, now));
        assert!(!audio.accepts(video, true, Route::GameStream, now));
        assert!(!audio.accepts(video, false, Route::WebTransport, now));
        assert!(!audio.accepts(video, false, Route::GameStream, now));
        assert!(audio.accepts(VideoRoute::GameStream, true, Route::GameStream, now));
    }

    #[test]
    fn stale_mirror_audio_switches_once_before_the_game_stream_keyframe() {
        let start = Instant::now();
        let mut audio = AudioHandoff {
            last_mirror_packet: Some(start),
            ..AudioHandoff::default()
        };
        let video = VideoRoute::WaitingForGameStreamKeyframe;
        let now = start + OPUS_STALL_TIMEOUT;
        assert!(!audio.accepts(VideoRoute::WebTransport(start), true, Route::GameStream, now));
        assert!(audio.accepts(video, true, Route::GameStream, now));
        assert!(audio.start_game_stream(now));
        assert_eq!(audio.gap, Some(OPUS_STALL_TIMEOUT));
        assert!(!audio.accepts(video, true, Route::WebTransport, now));
        let recovered = VideoRoute::WebTransport(now);
        assert!(audio.accepts(recovered, true, Route::GameStream, now));
        assert!(!audio.accepts(recovered, true, Route::WebTransport, now));
        assert!(!audio.start_game_stream(now + Duration::from_millis(5)));
        assert_eq!(audio.first_game_packet, Some(now));
    }
}
