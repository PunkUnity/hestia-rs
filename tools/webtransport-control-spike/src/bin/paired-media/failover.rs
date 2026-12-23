//! One native decode path with a one-way fallback to the existing GameStream session.

use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use hestia_core::stream::{AudioFormat, EncodedFrame, KeyframeRequester, SubmitResult, VideoSink};

use super::{FORMAT, FPS, HEIGHT, WIDTH, elapsed_ms, opus_probe::OpusProbe};

const VIDEO_TIMEOUT: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Route {
    WebTransport,
    GameStream,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Selection {
    Starting(Option<Instant>),
    WebTransport(Instant),
    FallbackPending,
    WaitingForGameStreamKeyframe,
    GameStream,
}

#[derive(Debug, PartialEq, Eq)]
enum FrameAction {
    Skip,
    RequestKeyframe,
    Decode,
}

impl Selection {
    fn select(&mut self, route: Route, keyframe: bool, now: Instant) -> FrameAction {
        match (*self, route) {
            (Self::Starting(_), Route::WebTransport) if keyframe => {
                *self = Self::WebTransport(now);
                FrameAction::Decode
            }
            (Self::Starting(None), Route::GameStream) => {
                *self = Self::Starting(Some(now));
                FrameAction::Skip
            }
            (Self::Starting(Some(since)) | Self::WebTransport(since), Route::GameStream)
                if now.saturating_duration_since(since) >= VIDEO_TIMEOUT =>
            {
                self.begin_fallback(keyframe)
            }
            (Self::WebTransport(_), Route::WebTransport) => {
                *self = Self::WebTransport(now);
                FrameAction::Decode
            }
            (Self::FallbackPending, Route::GameStream) => self.begin_fallback(keyframe),
            (Self::WaitingForGameStreamKeyframe, Route::GameStream) if keyframe => {
                *self = Self::GameStream;
                FrameAction::Decode
            }
            (Self::GameStream, Route::GameStream) => FrameAction::Decode,
            _ => FrameAction::Skip,
        }
    }

    fn begin_fallback(&mut self, keyframe: bool) -> FrameAction {
        if keyframe {
            *self = Self::GameStream;
            FrameAction::Decode
        } else {
            *self = Self::WaitingForGameStreamKeyframe;
            FrameAction::RequestKeyframe
        }
    }

    fn mirror_ended(&mut self) {
        if matches!(self, Self::Starting(_) | Self::WebTransport(_)) {
            *self = Self::FallbackPending;
        }
    }

    fn plays_audio(&self, route: Route) -> bool {
        matches!(
            (self, route),
            (Self::WebTransport(_), Route::WebTransport) | (Self::GameStream, Route::GameStream)
        )
    }
}

#[derive(Clone)]
pub(super) struct Playback {
    media: Arc<Mutex<Media>>,
    requester: Arc<Mutex<Option<KeyframeRequester>>>,
    mirror_ready: Arc<OnceLock<Instant>>,
}

struct Media {
    state: Selection,
    video: Box<dyn VideoSink>,
    opus: OpusProbe,
    video_units: u64,
    opus_units: u64,
    mirror_video_units: u64,
    mirror_opus_units: u64,
    last_mirror_picture: Option<Instant>,
    last_mirror_opus: Option<Instant>,
    switched_video: Option<Duration>,
    switched_opus: Option<Duration>,
}

impl Playback {
    pub(super) fn new(mut video: Box<dyn VideoSink>, has_offer: bool) -> Result<Self, String> {
        let requester = Arc::new(Mutex::new(None::<KeyframeRequester>));
        let video_requester = requester.clone();
        video.attach_keyframe_requester(KeyframeRequester::new(move || {
            let request = video_requester
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            if let Some(request) = request {
                request.request();
            }
        }));
        let mut opus = OpusProbe::new(true);
        opus.setup(&AudioFormat::stereo())?;
        video.setup(FORMAT, WIDTH, HEIGHT, FPS)?;
        let state = if has_offer {
            Selection::Starting(None)
        } else {
            Selection::FallbackPending
        };
        Ok(Self {
            media: Arc::new(Mutex::new(Media {
                state,
                video,
                opus,
                video_units: 0,
                opus_units: 0,
                mirror_video_units: 0,
                mirror_opus_units: 0,
                last_mirror_picture: None,
                last_mirror_opus: None,
                switched_video: None,
                switched_opus: None,
            })),
            requester,
            mirror_ready: Arc::default(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Media> {
        self.media.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub(super) fn set_keyframe_requester(&self, requester: KeyframeRequester) {
        *self.requester.lock().unwrap_or_else(|error| error.into_inner()) = Some(requester);
    }

    pub(super) fn mirror_ready(&self) -> Arc<OnceLock<Instant>> {
        self.mirror_ready.clone()
    }

    pub(super) fn mirror_ended(&self) {
        self.lock().state.mirror_ended();
    }

    pub(super) fn video(&self, route: Route, mut frame: EncodedFrame) -> SubmitResult {
        let mut media = self.lock();
        let now = Instant::now();
        match media.state.select(route, frame.keyframe, now) {
            FrameAction::Skip => return SubmitResult::Ok,
            FrameAction::RequestKeyframe => return SubmitResult::NeedKeyframe,
            FrameAction::Decode => {}
        }
        match route {
            Route::WebTransport => {
                media.mirror_video_units += 1;
                media.last_mirror_picture = Some(now);
            }
            Route::GameStream if media.switched_video.is_none() => {
                media.switched_video = media.last_mirror_picture.map(|previous| now - previous);
            }
            Route::GameStream => {}
        }
        // Each transport numbers the encoder's output independently.
        frame.frame_number = media.video_units as u32;
        media.video_units += 1;
        media.video.submit(frame)
    }

    pub(super) fn opus(&self, route: Route, packet: &[u8]) {
        let mut media = self.lock();
        if !media.state.plays_audio(route) {
            return;
        }
        let now = Instant::now();
        match route {
            Route::WebTransport => {
                // Opus is selected only after the first complete mirror picture.
                if media.mirror_opus_units == 0 {
                    let _ = self.mirror_ready.set(now);
                }
                media.mirror_opus_units += 1;
                media.last_mirror_opus = Some(now);
            }
            Route::GameStream if let Some(previous) = media.last_mirror_opus.take() => {
                media.opus.reset();
                media.switched_opus = Some(now - previous);
            }
            Route::GameStream => {}
        }
        media.opus_units += 1;
        media.opus.record(packet);
    }

    pub(super) fn finish(&self) {
        let mut media = self.lock();
        media.video.cleanup();
        println!("playback_webtransport_video_units={}", media.mirror_video_units);
        println!("playback_webtransport_opus_units={}", media.mirror_opus_units);
        println!(
            "playback_gamestream_video_units={}",
            media.video_units - media.mirror_video_units
        );
        println!(
            "playback_gamestream_opus_units={}",
            media.opus_units - media.mirror_opus_units
        );
        println!("playback_video_switch_gap_ms={}", elapsed_ms(media.switched_video));
        println!("playback_opus_switch_gap_ms={}", elapsed_ms(media.switched_opus));
        if let Some(metrics) = media.opus.metrics() {
            metrics.print("playback_opus");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mirror_silence_switches_at_a_fresh_gamestream_keyframe() {
        let mut choice = Selection::Starting(None);
        let start = Instant::now();
        let silent = start + VIDEO_TIMEOUT;
        assert_eq!(choice.select(Route::GameStream, true, start), FrameAction::Skip);
        assert_eq!(choice.select(Route::WebTransport, false, start), FrameAction::Skip);
        assert_eq!(choice.select(Route::WebTransport, true, start), FrameAction::Decode);
        assert!(choice.plays_audio(Route::WebTransport));
        assert_eq!(
            choice.select(Route::GameStream, false, silent),
            FrameAction::RequestKeyframe
        );
        assert!(!choice.plays_audio(Route::WebTransport));
        assert!(!choice.plays_audio(Route::GameStream));
        assert_eq!(choice.select(Route::GameStream, false, silent), FrameAction::Skip);
        assert_eq!(choice.select(Route::WebTransport, true, silent), FrameAction::Skip);
        assert_eq!(choice.select(Route::GameStream, true, silent), FrameAction::Decode);
        assert!(choice.plays_audio(Route::GameStream));
        assert_eq!(choice.select(Route::WebTransport, true, silent), FrameAction::Skip);
        assert_eq!(choice.select(Route::GameStream, false, silent), FrameAction::Decode);
    }

    #[test]
    fn missing_or_closed_mirror_can_use_the_next_gamestream_keyframe() {
        let now = Instant::now();
        for state in [Selection::Starting(None), Selection::WebTransport(now)] {
            let mut choice = state;
            choice.mirror_ended();
            assert_eq!(
                choice.select(Route::GameStream, false, now),
                FrameAction::RequestKeyframe
            );
            assert_eq!(choice.select(Route::GameStream, true, now), FrameAction::Decode);
        }
    }

    #[test]
    fn a_mirror_that_never_yields_video_cannot_hold_up_gamestream_indefinitely() {
        let now = Instant::now();
        let mut choice = Selection::Starting(None);
        assert_eq!(choice.select(Route::GameStream, true, now), FrameAction::Skip);
        assert_eq!(
            choice.select(Route::GameStream, true, now + VIDEO_TIMEOUT),
            FrameAction::Decode
        );
    }
}
