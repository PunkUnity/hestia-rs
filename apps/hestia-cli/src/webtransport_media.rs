//! Opt-in routing for paired WebTransport media and its GameStream fallback.

use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use hestia_core::nvhttp::NvHttpClient;
use hestia_core::nvhttp::launch::WebTransportMediaOffer;
use hestia_core::report::StreamReport;
use hestia_core::stream::media_route::{AudioHandoff, Route, VideoAction, VideoRoute};
use hestia_core::stream::sink::HdrMetadataSource;
use hestia_core::stream::video::is_keyframe_bitstream;
use hestia_core::stream::{
    AudioFormat, AudioSink, EncodedFrame, KeyframeCause, KeyframeRequester, SubmitResult, VideoCodec, VideoFormat,
    VideoSink,
};
use hestia_webtransport::media::{
    AudioPlayout, OPUS_DATAGRAM, OpusReorderBuffer, VIDEO_DATAGRAM, VideoFrameAssembler, parse_opus_datagram,
};
use hestia_webtransport::native::{KeyframeRequests, connect_paired};
use hestia_webtransport::{MediaTicket, attach_media};
use tokio::sync::oneshot;
use tokio::time::timeout;

pub(super) const MIRROR_FORMAT: VideoFormat = VideoFormat {
    codec: VideoCodec::H264,
    ten_bit: false,
    yuv444: false,
};
const ATTACH_TIMEOUT: Duration = Duration::from_millis(750);

type SharedVideo = Arc<Mutex<RoutedVideo>>;
type SharedAudio = Arc<Mutex<RoutedAudio>>;
type WorkerResult<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn lock<T>(shared: &Mutex<T>) -> MutexGuard<'_, T> {
    shared.lock().unwrap_or_else(|error| error.into_inner())
}

struct RoutedVideo {
    sink: Box<dyn VideoSink>,
    route: VideoRoute,
    mirror_frames: u32,
    game_frames: u32,
    first_submit: Option<Instant>,
    game_handoff: Option<Instant>,
    on_first_submit: Option<Box<dyn FnOnce() + Send>>,
    closed: bool,
}

impl RoutedVideo {
    fn submit(&mut self, source: Route, mut frame: EncodedFrame) -> SubmitResult {
        if self.closed {
            return SubmitResult::Ok;
        }
        let now = Instant::now();
        match self.route.select(source, frame.keyframe, now) {
            VideoAction::Skip => return SubmitResult::Ok,
            VideoAction::RequestKeyframe => return SubmitResult::NeedKeyframe(KeyframeCause::Error),
            VideoAction::Decode => {}
        }
        if source == Route::GameStream && self.mirror_frames != 0 && self.game_frames == 0 {
            self.game_handoff = Some(now);
        }
        // The transports have independent frame numbers, including at the handoff.
        frame.frame_number = self.mirror_frames.wrapping_add(self.game_frames);
        let count = match source {
            Route::WebTransport => &mut self.mirror_frames,
            Route::GameStream => &mut self.game_frames,
        };
        *count = count.wrapping_add(1);
        if let Some(on_first_submit) = self.on_first_submit.take() {
            self.first_submit = Some(now);
            on_first_submit();
        }
        self.sink.submit(frame)
    }
}

struct GameVideo {
    video: SharedVideo,
    ready: Option<oneshot::Sender<()>>,
}

impl VideoSink for GameVideo {
    fn set_hevc_dolby_vision(&mut self, enabled: bool) {
        lock(&self.video).sink.set_hevc_dolby_vision(enabled);
    }

    fn prepare_format(
        &mut self,
        format: VideoFormat,
        width: u32,
        height: u32,
        fps: u32,
        dolby: bool,
    ) -> Result<(), String> {
        lock(&self.video).sink.prepare_format(format, width, height, fps, dolby)
    }

    fn setup(&mut self, format: VideoFormat, width: u32, height: u32, fps: u32) -> Result<(), String> {
        lock(&self.video).sink.setup(format, width, height, fps)?;
        if let Some(ready) = self.ready.take() {
            let _ = ready.send(());
        }
        Ok(())
    }

    fn attach_keyframe_requester(&mut self, requester: KeyframeRequester) {
        lock(&self.video).sink.attach_keyframe_requester(requester);
    }

    fn attach_hdr_metadata(&mut self, source: HdrMetadataSource) {
        lock(&self.video).sink.attach_hdr_metadata(source);
    }

    fn attach_failure_handler(&mut self, handler: Box<dyn Fn(String) + Send>) {
        lock(&self.video).sink.attach_failure_handler(handler);
    }

    fn submit(&mut self, frame: EncodedFrame) -> SubmitResult {
        lock(&self.video).submit(Route::GameStream, frame)
    }

    fn cleanup(&mut self) {
        let mut video = lock(&self.video);
        video.closed = true;
        video.sink.cleanup();
    }
}

struct RoutedAudio {
    sink: Box<dyn AudioSink>,
    handoff: AudioHandoff,
    mirror_packets: u64,
    game_packets: u64,
    ready: bool,
    mirror_compatible: bool,
    closed: bool,
}

impl RoutedAudio {
    fn submit(&mut self, route: Route, packet: &[u8], video_route: VideoRoute, had_mirror_video: bool) {
        if self.closed || !self.ready {
            return;
        }
        let now = Instant::now();
        if !self.mirror_compatible {
            if route == Route::GameStream {
                self.game_packets += u64::from(!packet.is_empty());
                self.sink.submit(packet);
            }
            return;
        }
        if !self.handoff.accepts(video_route, had_mirror_video, route, now) {
            return;
        }
        match (route, packet.is_empty()) {
            (Route::WebTransport, false) => {
                self.handoff.note_mirror_packet(now);
                self.mirror_packets += 1;
            }
            (Route::GameStream, false) => {
                if self.handoff.start_game_stream(now)
                    && let Err(error) = self.sink.reset_decoder()
                {
                    log::warn!("unable to reset Opus at the GameStream handoff: {error}");
                }
                self.game_packets += 1;
            }
            (Route::WebTransport, true) if self.mirror_packets > 0 => {}
            (Route::GameStream, true) if self.handoff.first_game_packet().is_some() => {}
            _ => return,
        }
        self.sink.submit(packet);
    }

    fn uses_game_stream(&self) -> bool {
        !self.ready || !self.mirror_compatible || self.handoff.first_game_packet().is_some()
    }
}

struct GameAudio {
    audio: SharedAudio,
    video: SharedVideo,
}

impl AudioSink for GameAudio {
    fn setup(&mut self, format: &AudioFormat) -> Result<(), String> {
        let mut audio = lock(&self.audio);
        audio.ready = false;
        audio.sink.setup(format)?;
        audio.ready = true;
        audio.mirror_compatible = *format == AudioFormat::stereo();
        if !audio.mirror_compatible {
            log::info!("The negotiated audio format uses the direct GameStream path");
        }
        Ok(())
    }

    fn submit(&mut self, packet: &[u8]) {
        submit_audio(&self.audio, &self.video, Route::GameStream, packet);
    }

    fn cleanup(&mut self) {
        let mut audio = lock(&self.audio);
        audio.ready = false;
        audio.sink.cleanup();
    }
}

fn submit_audio(audio: &SharedAudio, video: &SharedVideo, route: Route, packet: &[u8]) {
    let (video_route, had_mirror_video) = {
        let video = lock(video);
        (video.route, video.mirror_frames > 0)
    };
    lock(audio).submit(route, packet, video_route, had_mirror_video);
}

pub(super) struct MirrorPlayback {
    audio: Option<SharedAudio>,
    video: SharedVideo,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl MirrorPlayback {
    pub(super) fn start(
        client: NvHttpClient,
        offer: WebTransportMediaOffer,
        sink: Box<dyn VideoSink>,
        audio_sink: Box<dyn AudioSink>,
        mirror_audio: bool,
        on_first_submit: impl FnOnce() + Send + 'static,
    ) -> (Box<dyn VideoSink>, Box<dyn AudioSink>, Self) {
        let video = Arc::new(Mutex::new(RoutedVideo {
            sink,
            route: VideoRoute::new(true),
            mirror_frames: 0,
            game_frames: 0,
            first_submit: None,
            game_handoff: None,
            on_first_submit: Some(Box::new(on_first_submit)),
            closed: false,
        }));
        let (audio_sink, audio) = if mirror_audio {
            let audio = Arc::new(Mutex::new(RoutedAudio {
                sink: audio_sink,
                handoff: AudioHandoff::default(),
                mirror_packets: 0,
                game_packets: 0,
                ready: false,
                mirror_compatible: false,
                closed: false,
            }));
            let game_audio = GameAudio {
                audio: audio.clone(),
                video: video.clone(),
            };
            (Box::new(game_audio) as Box<dyn AudioSink>, Some(audio))
        } else {
            (audio_sink, None)
        };
        let worker_audio = audio.clone();
        let (ready, sink_ready) = oneshot::channel();
        let (stop, stopping) = oneshot::channel();
        let worker_video = video.clone();
        let thread = std::thread::Builder::new()
            .name("hestia-webtransport-media".into())
            .spawn(move || {
                let result = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|error| -> Box<dyn std::error::Error + Send + Sync> { error.into() })
                    .and_then(|runtime| {
                        runtime.block_on(async {
                            tokio::select! {
                                _ = stopping => Ok(()),
                                result = receive(client, offer, sink_ready, &worker_video, worker_audio.as_ref()) => result,
                            }
                        })
                    });
                if let Err(error) = result {
                    log::warn!("WebTransport media switched to GameStream: {error}");
                }
                lock(&worker_video).route.mirror_ended();
            });
        let thread = match thread {
            Ok(thread) => Some(thread),
            Err(error) => {
                log::warn!("WebTransport media worker could not start: {error}");
                lock(&video).route.mirror_ended();
                None
            }
        };
        (
            Box::new(GameVideo {
                video: video.clone(),
                ready: Some(ready),
            }),
            audio_sink,
            Self {
                audio,
                video,
                stop: Some(stop),
                thread,
            },
        )
    }

    pub(super) fn record(&self, report: &mut StreamReport, startup: Instant) {
        let video = lock(&self.video);
        report.field("Media route", "WebTransport pictures submitted", video.mirror_frames);
        report.field("Media route", "GameStream pictures submitted", video.game_frames);
        if let Some(first) = video.first_submit {
            report.field(
                "Media route",
                "first routed picture submitted",
                format!("{:.2} ms", first.duration_since(startup).as_secs_f64() * 1000.0),
            );
        }
        eprintln!(
            "video sink inputs: {} WebTransport, {} GameStream",
            video.mirror_frames, video.game_frames
        );
        let video_handoff = video.game_handoff;
        drop(video);
        if let Some(audio) = &self.audio {
            let audio = lock(audio);
            report.field(
                "Media route",
                "WebTransport Opus packets submitted",
                audio.mirror_packets,
            );
            report.field("Media route", "GameStream Opus packets submitted", audio.game_packets);
            if let Some(first) = audio.handoff.first_game_packet() {
                report.field(
                    "Media route",
                    "first GameStream Opus submitted",
                    format!("{:.2} ms", first.duration_since(startup).as_secs_f64() * 1000.0),
                );
            }
            if let Some(gap) = audio.handoff.gap() {
                report.field(
                    "Media route",
                    "Opus switch gap",
                    format!("{:.2} ms", gap.as_secs_f64() * 1000.0),
                );
            }
            let lead = video_handoff.and_then(|video| {
                audio
                    .handoff
                    .first_game_packet()
                    .and_then(|opus| video.checked_duration_since(opus))
            });
            if let Some(lead) = lead {
                report.field(
                    "Media route",
                    "Opus resumed before GameStream video",
                    format!("{:.2} ms", lead.as_secs_f64() * 1000.0),
                );
            }
            eprintln!(
                "audio sink inputs: {} WebTransport, {} GameStream",
                audio.mirror_packets, audio.game_packets
            );
        }
    }

    /// Ends playback. GameStream keeps sending until its own session stops, so
    /// both tracks close first: packets from the teardown aren't a fallback.
    pub(super) fn stop(&mut self) {
        lock(&self.video).closed = true;
        if let Some(audio) = &self.audio {
            lock(audio).closed = true;
        }
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for MirrorPlayback {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn receive(
    client: NvHttpClient,
    offer: WebTransportMediaOffer,
    sink_ready: oneshot::Receiver<()>,
    video: &SharedVideo,
    audio: Option<&SharedAudio>,
) -> WorkerResult<()> {
    // Connect alongside RTSP. Claim the encoder only when the negotiated sink is ready.
    let session = timeout(ATTACH_TIMEOUT, connect_paired(&client, offer.endpoint)).await??;
    sink_ready.await?;
    if lock(video).route == VideoRoute::GameStream {
        return Ok(());
    }
    if !timeout(
        ATTACH_TIMEOUT,
        attach_media(&session, MediaTicket::from_bytes(offer.ticket)),
    )
    .await??
    {
        return Err("media offer declined".into());
    }

    let mut assembler = VideoFrameAssembler::waiting_for_keyframe();
    let mut opus = OpusReorderBuffer::for_live_stream();
    let mut keyframes = KeyframeRequests::after_attach();
    let mut decoder_needs_keyframe = false;
    loop {
        let (closed, game_video) = {
            let video = lock(video);
            (video.closed, video.route == VideoRoute::GameStream)
        };
        if closed || (game_video && audio.is_none_or(|audio| lock(audio).uses_game_stream())) {
            break;
        }
        keyframes.set_needed(!game_video && (decoder_needs_keyframe || assembler.needs_keyframe()));
        tokio::select! {
            sent = keyframes.advance(&session) => {
                if sent {
                    decoder_needs_keyframe = false;
                }
            }
            data = session.recv_datagram() => {
                let packet = data?;
                if packet.first() == Some(&OPUS_DATAGRAM) {
                    if let Some(audio) = audio
                        && let Ok((sequence, timestamp, payload)) = parse_opus_datagram(&packet)
                        && opus.insert(sequence, timestamp, payload).is_ok()
                    {
                        while let Some(playout) = opus.take_next() {
                            match playout {
                                AudioPlayout::Opus { packet, .. } => {
                                    submit_audio(audio, video, Route::WebTransport, &packet);
                                }
                                AudioPlayout::Gap { .. } => submit_audio(audio, video, Route::WebTransport, &[]),
                            }
                        }
                    }
                    continue;
                }
                if packet.first() != Some(&VIDEO_DATAGRAM) || assembler.insert_recovering(&packet).is_err() {
                    continue;
                }
                let keyframe = |bytes: &[u8]| is_keyframe_bitstream(bytes, VideoCodec::H264);
                while let Some(picture) = assembler.take_next_recovering(keyframe) {
                    let is_keyframe = keyframe(&picture.bytes);
                    if is_keyframe {
                        decoder_needs_keyframe = false;
                    }
                    let frame = EncodedFrame {
                        frame_number: picture.number,
                        keyframe: is_keyframe,
                        data: picture.bytes.into(),
                        received_at: Instant::now(),
                        idr_requested_at: None,
                        loss_detected_at: None,
                        host_latency: None,
                    };
                    // This path spaces its requests evenly, whatever the cause.
                    if let SubmitResult::NeedKeyframe(_) = lock(video).submit(Route::WebTransport, frame) {
                        decoder_needs_keyframe = true;
                    }
                }
            }
        }
    }
    session.close(0, "GameStream media selected");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct NullVideo;
    impl VideoSink for NullVideo {
        fn setup(&mut self, _: VideoFormat, _: u32, _: u32, _: u32) -> Result<(), String> {
            Ok(())
        }
        fn submit(&mut self, _: EncodedFrame) -> SubmitResult {
            SubmitResult::Ok
        }
    }

    struct NullAudio;
    impl AudioSink for NullAudio {
        fn setup(&mut self, _: &AudioFormat) -> Result<(), String> {
            Ok(())
        }
        fn submit(&mut self, _: &[u8]) {}
    }

    /// Playback whose picture and Opus packet last arrived over WebTransport,
    /// long enough ago for either track to fall back.
    fn playback_on_webtransport() -> MirrorPlayback {
        let mut handoff = AudioHandoff::default();
        let last = Instant::now().checked_sub(Duration::from_secs(1)).unwrap();
        handoff.note_mirror_packet(last);
        MirrorPlayback {
            audio: Some(Arc::new(Mutex::new(RoutedAudio {
                sink: Box::new(NullAudio),
                handoff,
                mirror_packets: 1,
                game_packets: 0,
                ready: true,
                mirror_compatible: true,
                closed: false,
            }))),
            video: Arc::new(Mutex::new(RoutedVideo {
                sink: Box::new(NullVideo),
                route: VideoRoute::WebTransport(last),
                mirror_frames: 1,
                game_frames: 0,
                first_submit: None,
                game_handoff: None,
                on_first_submit: None,
                closed: false,
            })),
            stop: None,
            thread: None,
        }
    }

    /// Ends the mirror as its worker does, then delivers one GameStream
    /// picture and packet. Returns the GameStream counts and the switch gap.
    fn gamestream_after_the_mirror_ends(playback: &MirrorPlayback) -> (u32, u64, Option<Duration>) {
        let audio = playback.audio.as_ref().unwrap();
        lock(&playback.video).route.mirror_ended();
        lock(&playback.video).submit(
            Route::GameStream,
            EncodedFrame {
                frame_number: 1,
                keyframe: true,
                data: Vec::new().into(),
                received_at: Instant::now(),
                idr_requested_at: None,
                loss_detected_at: None,
                host_latency: None,
            },
        );
        submit_audio(audio, &playback.video, Route::GameStream, &[1]);
        let audio = lock(audio);
        (
            lock(&playback.video).game_frames,
            audio.game_packets,
            audio.handoff.gap(),
        )
    }

    #[test]
    fn stopping_does_not_count_the_teardown_as_a_fallback() {
        let mut playback = playback_on_webtransport();
        playback.stop();
        assert_eq!(gamestream_after_the_mirror_ends(&playback), (0, 0, None));
    }

    #[test]
    fn a_mirror_lost_during_playback_still_falls_back() {
        let playback = playback_on_webtransport();
        let (pictures, packets, gap) = gamestream_after_the_mirror_ends(&playback);
        assert_eq!((pictures, packets), (1, 1));
        assert!(gap.is_some_and(|gap| gap >= Duration::from_secs(1)));
    }
}
