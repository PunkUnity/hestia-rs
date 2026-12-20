//! One native decode path with a one-way fallback to the existing GameStream session.

use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use hestia_core::stream::{AudioFormat, EncodedFrame, KeyframeRequester, SubmitResult, VideoSink};

use super::{FORMAT, FPS, HEIGHT, WIDTH, elapsed_ms, opus_probe::OpusProbe};

const VIDEO_TIMEOUT: Duration = Duration::from_millis(250);
const OPUS_STALL_TIMEOUT: Duration = Duration::from_millis(120);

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
    fallback_started: Option<Instant>,
    video_handoff: Option<VideoHandoff>,
    audio_handoff: AudioHandoff,
}

#[derive(Default)]
struct AudioHandoff {
    last_mirror_packet: Option<Instant>,
    first_game_packet: Option<Instant>,
    gap: Option<Duration>,
}

impl AudioHandoff {
    fn accepts(&self, video: Selection, had_mirror_picture: bool, route: Route, now: Instant) -> bool {
        if self.first_game_packet.is_some() {
            return route == Route::GameStream;
        }
        match video {
            Selection::WebTransport(_) => route == Route::WebTransport,
            Selection::GameStream => route == Route::GameStream,
            Selection::FallbackPending | Selection::WaitingForGameStreamKeyframe if had_mirror_picture => {
                // Keep mirror Opus while it is healthy, even when video needs a keyframe.
                route == Route::WebTransport
                    || self
                        .last_mirror_packet
                        .is_none_or(|last| now.duration_since(last) >= OPUS_STALL_TIMEOUT)
            }
            _ => false,
        }
    }

    /// Returns true when Opus decoder state must be reset for the new route.
    fn start_game_stream(&mut self, now: Instant) -> bool {
        self.first_game_packet.get_or_insert(now);
        let Some(last_mirror) = self.last_mirror_packet.take() else {
            return false;
        };
        self.gap = Some(now - last_mirror);
        true
    }
}

struct VideoHandoff {
    submitted_at: Instant,
    gap: Duration,
    mirror_to_fallback: Duration,
    fallback_to_submission: Duration,
    fallback_to_request: Option<Duration>,
    request_to_packet: Option<Duration>,
    packet_to_submission: Option<Duration>,
}

impl VideoHandoff {
    fn observe(last_mirror: Instant, fallback: Instant, submission: Instant, frame: &EncodedFrame) -> Self {
        let request = frame
            .idr_requested_at
            .filter(|request| *request >= fallback && *request <= submission);
        Self {
            submitted_at: submission,
            gap: submission.duration_since(last_mirror),
            mirror_to_fallback: fallback.duration_since(last_mirror),
            fallback_to_submission: submission.duration_since(fallback),
            fallback_to_request: request.map(|request| request.duration_since(fallback)),
            request_to_packet: request.and_then(|request| frame.received_at.checked_duration_since(request)),
            packet_to_submission: submission.checked_duration_since(frame.received_at),
        }
    }

    fn print(sample: Option<&Self>) {
        for (name, duration) in [
            ("switch_gap", sample.map(|sample| sample.gap)),
            ("mirror_to_fallback", sample.map(|sample| sample.mirror_to_fallback)),
            (
                "fallback_to_keyframe_submit",
                sample.map(|sample| sample.fallback_to_submission),
            ),
            (
                "fallback_to_idr_request",
                sample.and_then(|sample| sample.fallback_to_request),
            ),
            (
                "idr_request_to_first_packet",
                sample.and_then(|sample| sample.request_to_packet),
            ),
            (
                "keyframe_first_packet_to_submit",
                sample.and_then(|sample| sample.packet_to_submission),
            ),
        ] {
            println!("playback_video_{name}_ms={}", elapsed_ms(duration));
        }
    }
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
                fallback_started: None,
                video_handoff: None,
                audio_handoff: AudioHandoff::default(),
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
        let mut media = self.lock();
        if matches!(media.state, Selection::WebTransport(_)) {
            media.fallback_started = Some(Instant::now());
        }
        media.state.mirror_ended();
    }

    pub(super) fn video(&self, route: Route, mut frame: EncodedFrame) -> SubmitResult {
        let mut media = self.lock();
        let now = Instant::now();
        match media.state.select(route, frame.keyframe, now) {
            FrameAction::Skip => return SubmitResult::Ok,
            FrameAction::RequestKeyframe => {
                media.fallback_started.get_or_insert(now);
                return SubmitResult::NeedKeyframe;
            }
            FrameAction::Decode => {}
        }
        match route {
            Route::WebTransport => {
                media.mirror_video_units += 1;
                media.last_mirror_picture = Some(now);
            }
            Route::GameStream if let Some(last_mirror) = media.last_mirror_picture.take() => {
                let fallback = media.fallback_started.take().unwrap_or(now);
                media.video_handoff = Some(VideoHandoff::observe(last_mirror, fallback, now, &frame));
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
        let now = Instant::now();
        if !media
            .audio_handoff
            .accepts(media.state, media.mirror_video_units != 0, route, now)
        {
            return;
        }
        match route {
            Route::WebTransport => {
                // Opus is selected only after the first complete mirror picture.
                if media.mirror_opus_units == 0 {
                    let _ = self.mirror_ready.set(now);
                }
                media.mirror_opus_units += 1;
                media.audio_handoff.last_mirror_packet = Some(now);
            }
            Route::GameStream => {
                if media.audio_handoff.start_game_stream(now) {
                    media.opus.reset();
                }
            }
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
        VideoHandoff::print(media.video_handoff.as_ref());
        println!("playback_opus_switch_gap_ms={}", elapsed_ms(media.audio_handoff.gap));
        let game_opus_before_video = media.video_handoff.as_ref().and_then(|video| {
            media
                .audio_handoff
                .first_game_packet
                .and_then(|audio| video.submitted_at.checked_duration_since(audio))
        });
        println!(
            "playback_gamestream_opus_before_video_ms={}",
            elapsed_ms(game_opus_before_video)
        );
        if let Some(metrics) = media.opus.metrics() {
            metrics.print("playback_opus");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handoff_timing_uses_only_feedback_from_this_fallback() {
        let last = Instant::now();
        let at = |ms| last + Duration::from_millis(ms);
        let mut frame = EncodedFrame {
            frame_number: 10,
            keyframe: true,
            data: vec![],
            received_at: at(310),
            idr_requested_at: Some(at(270)),
            loss_detected_at: None,
            host_latency: None,
        };
        let timing = VideoHandoff::observe(last, at(250), at(315), &frame);
        assert_eq!(timing.gap, Duration::from_millis(315));
        assert_eq!(timing.mirror_to_fallback, Duration::from_millis(250));
        assert_eq!(timing.fallback_to_submission, Duration::from_millis(65));
        assert_eq!(timing.fallback_to_request, Some(Duration::from_millis(20)));
        assert_eq!(timing.request_to_packet, Some(Duration::from_millis(40)));
        assert_eq!(timing.packet_to_submission, Some(Duration::from_millis(5)));

        frame.idr_requested_at = Some(at(200));
        let timing = VideoHandoff::observe(last, at(250), at(315), &frame);
        assert_eq!(timing.fallback_to_request, None);
        assert_eq!(timing.request_to_packet, None);

        frame.idr_requested_at = Some(at(312));
        let timing = VideoHandoff::observe(last, at(250), at(315), &frame);
        assert_eq!(timing.fallback_to_request, Some(Duration::from_millis(62)));
        assert_eq!(timing.request_to_packet, None);
    }

    #[test]
    fn a_mirror_silence_switches_at_a_fresh_gamestream_keyframe() {
        let mut choice = Selection::Starting(None);
        let start = Instant::now();
        let silent = start + VIDEO_TIMEOUT;
        assert_eq!(choice.select(Route::GameStream, true, start), FrameAction::Skip);
        assert_eq!(choice.select(Route::WebTransport, false, start), FrameAction::Skip);
        assert_eq!(choice.select(Route::WebTransport, true, start), FrameAction::Decode);
        assert_eq!(
            choice.select(Route::GameStream, false, silent),
            FrameAction::RequestKeyframe
        );
        assert_eq!(choice.select(Route::GameStream, false, silent), FrameAction::Skip);
        assert_eq!(choice.select(Route::WebTransport, true, silent), FrameAction::Skip);
        assert_eq!(choice.select(Route::GameStream, true, silent), FrameAction::Decode);
        assert_eq!(choice.select(Route::WebTransport, true, silent), FrameAction::Skip);
        assert_eq!(choice.select(Route::GameStream, false, silent), FrameAction::Decode);
    }

    #[test]
    fn healthy_mirror_audio_keeps_playing_while_video_waits_for_a_keyframe() {
        let start = Instant::now();
        let audio = AudioHandoff {
            last_mirror_packet: Some(start),
            ..AudioHandoff::default()
        };
        let video = Selection::WaitingForGameStreamKeyframe;
        let now = start + Duration::from_millis(40);
        assert!(audio.accepts(video, true, Route::WebTransport, now));
        assert!(!audio.accepts(video, true, Route::GameStream, now));
        assert!(!audio.accepts(video, false, Route::WebTransport, now));
        assert!(!audio.accepts(video, false, Route::GameStream, now));
        assert!(audio.accepts(Selection::GameStream, true, Route::GameStream, now));
    }

    #[test]
    fn stale_mirror_audio_switches_once_before_the_game_stream_keyframe() {
        let start = Instant::now();
        let mut audio = AudioHandoff {
            last_mirror_packet: Some(start),
            ..AudioHandoff::default()
        };
        let video = Selection::WaitingForGameStreamKeyframe;
        let now = start + OPUS_STALL_TIMEOUT;
        assert!(!audio.accepts(Selection::WebTransport(start), true, Route::GameStream, now));
        assert!(audio.accepts(video, true, Route::GameStream, now));
        assert!(audio.start_game_stream(now));
        assert_eq!(audio.gap, Some(OPUS_STALL_TIMEOUT));
        assert!(!audio.accepts(video, true, Route::WebTransport, now));
        assert!(!audio.start_game_stream(now + Duration::from_millis(5)));
        assert_eq!(audio.first_game_packet, Some(now));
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
