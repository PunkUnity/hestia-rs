//! One native decode path with a one-way fallback to the existing GameStream session.

use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

pub(super) use hestia_core::stream::media_route::Route;
use hestia_core::stream::media_route::{AudioHandoff, VideoAction as FrameAction, VideoRoute as Selection};
use hestia_core::stream::{AudioFormat, EncodedFrame, KeyframeCause, KeyframeRequester, SubmitResult, VideoSink};

use super::{FORMAT, FPS, HEIGHT, WIDTH, elapsed_ms, opus_probe::OpusProbe};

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

impl Media {
    fn play_opus(&mut self, route: Route, packet: &[u8]) {
        if packet.is_empty() {
            return;
        }
        self.mirror_opus_units += u64::from(route == Route::WebTransport);
        self.opus_units += 1;
        self.opus.record(packet);
    }
}

impl Playback {
    pub(super) fn new(mut video: Box<dyn VideoSink>, has_offer: bool) -> Result<Self, String> {
        let requester = Arc::new(Mutex::new(None::<KeyframeRequester>));
        let video_requester = requester.clone();
        video.attach_keyframe_requester(KeyframeRequester::new(move |cause| {
            let request = video_requester
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            if let Some(request) = request {
                request.request(cause);
            }
        }));
        let mut opus = OpusProbe::new(true);
        opus.setup(&AudioFormat::stereo())?;
        video.setup(FORMAT, WIDTH, HEIGHT, FPS)?;
        let state = Selection::new(has_offer);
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
        match media.state.select(route, &frame, now) {
            FrameAction::Skip => return SubmitResult::Ok,
            FrameAction::RequestKeyframe => {
                media.fallback_started.get_or_insert(now);
                return SubmitResult::NeedKeyframe(KeyframeCause::Error);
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
        let video = media.state;
        // An empty packet is a mirror loss. It only keeps the routes lined up.
        if media.audio_handoff.accepts(video, route, now) && !packet.is_empty() {
            match route {
                Route::WebTransport => media.audio_handoff.note_mirror_packet(now),
                Route::GameStream => {
                    if media.audio_handoff.start_game_stream(now) {
                        media.opus.reset();
                    }
                }
            }
            media.play_opus(route, packet);
        }
        for packet in media.audio_handoff.join_mirror(video, route, packet, now) {
            media.play_opus(Route::WebTransport, &packet);
        }
        if media.audio_handoff.on_mirror() {
            let _ = self.mirror_ready.set(now);
        }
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
        println!("playback_opus_switch_gap_ms={}", elapsed_ms(media.audio_handoff.gap()));
        let game_opus_before_video = media.video_handoff.as_ref().and_then(|video| {
            media
                .audio_handoff
                .first_game_packet()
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
            data: vec![].into(),
            received_at: at(310),
            idr_requested_at: Some(at(270)),
            loss_detected_at: None,
            host_latency: None,
            host_time: None,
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
}
