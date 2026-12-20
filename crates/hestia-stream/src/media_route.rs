//! Video route selection for clients that keep a mirrored stream on standby.

use std::time::{Duration, Instant};

const VIDEO_TIMEOUT: Duration = Duration::from_millis(250);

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
            (Self::Starting(_), Route::WebTransport) if keyframe => {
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
        assert_eq!(choice.select(Route::WebTransport, true, silent), VideoAction::Skip);
        assert_eq!(choice.select(Route::GameStream, true, silent), VideoAction::Decode);
        assert_eq!(choice.select(Route::WebTransport, true, silent), VideoAction::Skip);
        assert_eq!(choice.select(Route::GameStream, false, silent), VideoAction::Decode);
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
}
