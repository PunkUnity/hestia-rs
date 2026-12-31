//! Opt-in routing for paired WebTransport media and its GameStream fallback.

use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use hestia_webtransport::media::{
    AudioPlayout, OPUS_DATAGRAM, OpusReorderBuffer, VIDEO_DATAGRAM, VIDEO_REPAIR_DATAGRAM, VideoFrameAssembler,
    parse_opus_datagram,
};
use hestia_webtransport::native::{KeyframeRequests, NetworkPath, connect_paired_with_path};
use hestia_webtransport::{MediaTicket, attach_media_with_video_repair};
use tokio::sync::oneshot;
use tokio::time::timeout;

use crate::nvhttp::NvHttpClient;
use crate::nvhttp::launch::WebTransportMediaOffer;
use crate::report::StreamReport;
use crate::stream::media_route::{AudioHandoff, GameStart, OtherRoute, Route, VideoAction, VideoRoute};
use crate::stream::sink::{HdrMetadataSource, MediaOffer, MediaOfferRequester, MediaPause};
use crate::stream::thread_priority;
use crate::stream::video::is_keyframe_bitstream;
use crate::stream::{
    AudioFormat, AudioSink, EncodedFrame, KeyframeCause, KeyframeRequester, SubmitResult, VideoCodec, VideoFormat,
    VideoSink,
};

mod pause;

use pause::{Alarm, CopyPause};

/// GameStream plays meanwhile. Enough to send a lost handshake packet three times.
const ATTACH_TIMEOUT: Duration = Duration::from_secs(3);
/// How long the mirror may take to replace GameStream before it is given up.
/// A host that has no picture yet doesn't count against it.
const TAKEOVER_TIMEOUT: Duration = Duration::from_secs(2);
const ROUTE_CHECK_INTERVAL: Duration = Duration::from_millis(20);
/// How long GameStream may take to replace a WebTransport that loses too much.
const LEAVE_TIMEOUT: Duration = Duration::from_secs(3);
/// How long GameStream plays at least before WebTransport may continue on the
/// same connection.
const REJOIN_AFTER: Duration = Duration::from_secs(1);
/// The host ends a connection that was silent for two seconds.
const REJOIN_TIMEOUT: Duration = Duration::from_secs(3);
/// How long after GameStream took over the host is asked for a new ticket. An
/// attempt that fails, or doesn't last as long as the last wait, moves on to the
/// next one, and after all of them GameStream plays for good.
const RETRY_AFTER: [Duration; 3] = [Duration::from_secs(5), Duration::from_secs(15), Duration::from_secs(60)];

/// Whether the mirror supports `format`. The transport has no keyframe flag,
/// so AV1 and PyroWave can't start.
pub fn can_mirror(format: VideoFormat) -> bool {
    matches!(format.codec, VideoCodec::H264 | VideoCodec::Hevc) && !format.ten_bit && !format.yuv444
}

/// Why GameStream plays although WebTransport was asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GameStreamReason {
    /// The host made no offer, so there is no [`MirrorPlayback`].
    NotOffered,
    /// Nothing answered on the offered UDP port in time.
    NoAnswer { port: u16 },
    /// The transport doesn't carry the negotiated video format.
    UnsupportedFormat,
    /// The attempt ended before WebTransport played: refused, too far behind
    /// or disconnected.
    NotReady,
    /// WebTransport played, then GameStream took over.
    FellBack,
    /// WebTransport played, but lost or delayed too many pictures.
    TooLossy,
}

/// What came over WebTransport. The session's `StreamStats` count GameStream.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WebTransportCounters {
    /// Pictures handed to the decoder.
    pub pictures: u32,
    /// Video datagrams' bytes, also while GameStream played.
    pub bytes: u64,
    /// Pictures that neither route showed: lost, or unusable until the next
    /// keyframe. Not those lost while GameStream played, which counts its own.
    pub lost: u64,
    /// Lost video fragments that were rebuilt.
    pub repaired: u64,
    pub keyframe_requests: u64,
    /// When the first picture went to the decoder.
    pub first_picture: Option<Instant>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RouteStatus {
    /// The route of the latest picture; GameStream before the first one.
    pub playing: Route,
    /// `None` while WebTransport plays or may still take over.
    pub reason: Option<GameStreamReason>,
    /// WebTransport won't be tried again in this stream.
    pub gave_up: bool,
    /// GameStream's pictures handed to the decoder.
    pub gamestream_pictures: u32,
    pub webtransport: WebTransportCounters,
}

/// Reads the [`RouteStatus`] of a [`MirrorPlayback`] without keeping it alive.
#[derive(Clone)]
pub struct RouteMonitor(Weak<Mutex<RoutedVideo>>);

impl RouteMonitor {
    /// `None` once the stream is gone. Waits while a picture is handed to the
    /// decoder, so not for drawing code.
    pub fn status(&self) -> Option<RouteStatus> {
        self.0.upgrade().map(|video| lock(&video).status())
    }
}

type SharedVideo = Arc<Mutex<RoutedVideo>>;
type SharedAudio = Arc<Mutex<RoutedAudio>>;
type WorkerResult<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn lock<T>(shared: &Mutex<T>) -> MutexGuard<'_, T> {
    shared.lock().unwrap_or_else(|error| error.into_inner())
}

struct RoutedVideo {
    sink: Box<dyn VideoSink>,
    route: VideoRoute,
    /// What GameStream has played since it took over.
    game: GameStart,
    /// Tells the GameStream session when WebTransport plays.
    mirror: Arc<OtherRoute>,
    /// Has the host pause its GameStream copy.
    pause: Option<MediaPause>,
    /// Asks the host for a new ticket.
    offers: Option<MediaOfferRequester>,
    /// Once the stream is negotiated.
    format: Option<VideoFormat>,
    /// WebTransport loses too much, so GameStream shall take over.
    leaving: bool,
    playing: Route,
    /// Why WebTransport hasn't played.
    reason: Option<GameStreamReason>,
    gave_up: bool,
    mirror_frames: u32,
    mirror_bytes: u64,
    mirror_lost: u64,
    /// Since WebTransport took over, until GameStream plays again: its number
    /// for the next picture that isn't shown or counted as lost yet.
    next_mirror: Option<u32>,
    /// GameStream's number for a picture minus WebTransport's, if known.
    offset: Option<u32>,
    first_mirror: Option<Instant>,
    repaired_fragments: u64,
    keyframe_requests: u64,
    game_frames: u32,
    /// GameStream pictures played before the first WebTransport one.
    start_frames: u32,
    first_submit: Option<Instant>,
    game_handoff: Option<Instant>,
    /// How often GameStream took over, and when it last did.
    fallbacks: u32,
    fell_back: Option<Instant>,
    on_first_submit: Option<Box<dyn FnOnce() + Send>>,
    closed: bool,
}

impl RoutedVideo {
    fn status(&self) -> RouteStatus {
        RouteStatus {
            playing: self.playing,
            reason: match self.playing {
                Route::WebTransport => None,
                Route::GameStream if self.mirror_frames != 0 && self.leaving => Some(GameStreamReason::TooLossy),
                Route::GameStream if self.mirror_frames != 0 => Some(GameStreamReason::FellBack),
                Route::GameStream => self.reason,
            },
            gave_up: self.gave_up,
            gamestream_pictures: self.game_frames,
            webtransport: WebTransportCounters {
                pictures: self.mirror_frames,
                bytes: self.mirror_bytes,
                lost: self.mirror_lost,
                repaired: self.repaired_fragments,
                keyframe_requests: self.keyframe_requests,
                first_picture: self.first_mirror,
            },
        }
    }

    fn mirror_ended(&mut self) {
        self.route.mirror_ended();
        self.mirror.ended();
        if !self.closed {
            self.reason.get_or_insert(GameStreamReason::NotReady);
        }
    }

    /// No attempt follows.
    fn give_up(&mut self) {
        self.mirror_ended();
        self.gave_up = !self.closed;
    }

    /// Neither route showed WebTransport's pictures before `next` that are
    /// still open.
    fn missing_before(&mut self, next: u32) {
        if let Some(open) = &mut self.next_mirror {
            let missing = next.wrapping_sub(*open) as i32;
            if missing > 0 {
                self.mirror_lost += missing as u64;
                *open = next;
            }
        }
    }

    fn submit(&mut self, source: Route, mut frame: EncodedFrame) -> SubmitResult {
        if self.closed {
            return SubmitResult::Ok;
        }
        let now = Instant::now();
        let before = self.route;
        let action = self.route.select(source, &frame, now);
        self.offset = self.route.offset().or(self.offset);
        if let (VideoRoute::Starting(_), VideoRoute::CatchingUp(_, last)) = (before, self.route) {
            // GameStream is dropped from here on.
            self.next_mirror = Some(last.wrapping_add(1));
        }
        match action {
            VideoAction::Skip => return SubmitResult::Ok,
            VideoAction::RequestKeyframe => return SubmitResult::NeedKeyframe(KeyframeCause::Error),
            VideoAction::Decode => {}
        }
        if source == Route::WebTransport {
            // GameStream asks for keyframes itself when it shall take over.
            if !self.leaving {
                self.mirror.played(frame.keyframe, now);
            }
            self.first_mirror.get_or_insert(now);
            if self.playing == Route::GameStream {
                self.offset = self.route.offset();
            }
            self.missing_before(frame.frame_number);
            self.next_mirror = Some(frame.frame_number.wrapping_add(1));
        } else {
            if let Some(offset) = self.offset {
                self.missing_before(frame.frame_number.wrapping_sub(offset));
            }
            self.next_mirror = None;
        }
        match source {
            Route::WebTransport if self.mirror_frames == 0 => self.start_frames = self.game_frames,
            Route::GameStream if self.playing == Route::WebTransport => {
                self.game_handoff.get_or_insert(now);
                self.fallbacks += 1;
                self.fell_back = Some(now);
                self.game = GameStart::after(before);
            }
            _ => {}
        }
        if source == Route::GameStream {
            self.game.play(&frame, now);
        }
        self.playing = source;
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
    ready: Option<oneshot::Sender<VideoFormat>>,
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
        let mut video = lock(&self.video);
        video.sink.setup(format, width, height, fps)?;
        video.format = Some(format);
        if !can_mirror(format) {
            video.reason = Some(GameStreamReason::UnsupportedFormat);
        }
        drop(video);
        if let Some(ready) = self.ready.take() {
            let _ = ready.send(format);
        }
        Ok(())
    }

    fn attach_keyframe_requester(&mut self, requester: KeyframeRequester) {
        lock(&self.video).sink.attach_keyframe_requester(requester);
    }

    fn attach_hdr_metadata(&mut self, source: HdrMetadataSource) {
        lock(&self.video).sink.attach_hdr_metadata(source);
    }

    fn attach_media_pause(&mut self, pause: MediaPause) {
        lock(&self.video).pause = Some(pause);
    }

    fn attach_media_offers(&mut self, requester: MediaOfferRequester) {
        lock(&self.video).offers = Some(requester);
    }

    fn attach_failure_handler(&mut self, handler: Box<dyn Fn(String) + Send>) {
        lock(&self.video).sink.attach_failure_handler(handler);
    }

    fn other_route(&self) -> Option<Arc<OtherRoute>> {
        Some(lock(&self.video).mirror.clone())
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
    /// GameStream packets played before the first WebTransport one.
    start_packets: u64,
    first_submit: Option<Instant>,
    ready: bool,
    mirror_compatible: bool,
    closed: bool,
}

impl RoutedAudio {
    fn submit(&mut self, route: Route, packet: &[u8], video_route: VideoRoute) {
        if self.closed || !self.ready {
            return;
        }
        let now = Instant::now();
        if !self.mirror_compatible {
            if route == Route::GameStream {
                self.play(route, packet, now);
            }
            return;
        }
        if self.handoff.accepts(video_route, route, now) {
            match (route, packet.is_empty()) {
                (Route::WebTransport, false) => self.handoff.note_mirror_packet(now),
                (Route::GameStream, false) => {
                    if self.handoff.start_game_stream(now) {
                        if let Err(error) = self.sink.reset_decoder() {
                            log::warn!("unable to reset Opus at the GameStream handoff: {error}");
                        }
                        for packet in self.handoff.take_missed() {
                            self.play(route, &packet, now);
                        }
                    }
                }
                // A packet lost on GameStream can't replace the mirror.
                (Route::GameStream, true) if self.handoff.on_mirror() => return,
                _ => {}
            }
            self.play(route, packet, now);
        } else if route == Route::GameStream {
            self.handoff.keep_game_packet(packet, now);
        }
        for packet in self.handoff.join_mirror(video_route, route, packet, now) {
            self.play(Route::WebTransport, &packet, now);
        }
    }

    fn play(&mut self, route: Route, packet: &[u8], now: Instant) {
        if !packet.is_empty() {
            self.first_submit.get_or_insert(now);
            match route {
                Route::WebTransport => {
                    if self.mirror_packets == 0 {
                        self.start_packets = self.game_packets;
                    }
                    self.mirror_packets += 1;
                }
                Route::GameStream => self.game_packets += 1,
            }
        } else if self.first_submit.is_none() {
            return;
        }
        self.sink.submit(packet);
    }

    fn uses_game_stream(&self) -> bool {
        !self.ready || !self.mirror_compatible || !self.handoff.on_mirror()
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
    let video_route = lock(video).route;
    lock(audio).submit(route, packet, video_route);
}

pub struct MirrorPlayback {
    audio: Option<SharedAudio>,
    video: SharedVideo,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl MirrorPlayback {
    pub fn start(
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
            game: GameStart::default(),
            mirror: Arc::default(),
            pause: None,
            offers: None,
            format: None,
            leaving: false,
            playing: Route::GameStream,
            reason: None,
            gave_up: false,
            mirror_frames: 0,
            mirror_bytes: 0,
            mirror_lost: 0,
            next_mirror: None,
            offset: None,
            first_mirror: None,
            repaired_fragments: 0,
            keyframe_requests: 0,
            game_frames: 0,
            start_frames: 0,
            first_submit: None,
            game_handoff: None,
            fallbacks: 0,
            fell_back: None,
            on_first_submit: Some(Box::new(on_first_submit)),
            closed: false,
        }));
        let (audio_sink, audio) = if mirror_audio {
            let audio = Arc::new(Mutex::new(RoutedAudio {
                sink: audio_sink,
                handoff: AudioHandoff::default(),
                mirror_packets: 0,
                game_packets: 0,
                start_packets: 0,
                first_submit: None,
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
                // It carries both tracks, so it runs like the audio receiver.
                thread_priority::raise_current("hestia-webtransport-media", thread_priority::Role::Audio);
                let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
                match runtime {
                    Ok(runtime) => runtime.block_on(async {
                        tokio::select! {
                            _ = stopping => {}
                            () = play(client, offer, sink_ready, &worker_video, worker_audio.as_ref()) => {}
                        }
                    }),
                    Err(error) => log::warn!("WebTransport media could not start: {error}"),
                }
                lock(&worker_video).give_up();
            });
        let thread = match thread {
            Ok(thread) => Some(thread),
            Err(error) => {
                log::warn!("WebTransport media worker could not start: {error}");
                lock(&video).give_up();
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

    pub fn status(&self) -> RouteStatus {
        lock(&self.video).status()
    }

    pub fn monitor(&self) -> RouteMonitor {
        RouteMonitor(Arc::downgrade(&self.video))
    }

    /// What the decoders got from each route, a line per track.
    pub fn sink_inputs(&self) -> Vec<String> {
        let video = lock(&self.video);
        let mut lines = vec![format!(
            "video sink inputs: {} WebTransport, {} GameStream",
            video.mirror_frames, video.game_frames
        )];
        drop(video);
        if let Some(audio) = &self.audio {
            let audio = lock(audio);
            lines.push(format!(
                "audio sink inputs: {} WebTransport, {} GameStream",
                audio.mirror_packets, audio.game_packets
            ));
        }
        lines
    }

    pub fn record(&self, report: &mut StreamReport, startup: Instant) {
        let video = lock(&self.video);
        report.field("Media route", "WebTransport pictures submitted", video.mirror_frames);
        report.field(
            "Media route",
            "WebTransport video fragments repaired",
            video.repaired_fragments,
        );
        report.field("Media route", "GameStream pictures submitted", video.game_frames);
        report.field("Media route", "GameStream pictures at the start", video.start_frames);
        report.field("Media route", "changes to GameStream", video.fallbacks);
        if let Some(first) = video.first_submit {
            report.field(
                "Media route",
                "first routed picture submitted",
                format!("{:.2} ms", first.duration_since(startup).as_secs_f64() * 1000.0),
            );
        }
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
            report.field(
                "Media route",
                "GameStream Opus packets at the start",
                audio.start_packets,
            );
            if let Some(first) = audio.first_submit {
                report.field(
                    "Media route",
                    "first routed Opus submitted",
                    format!("{:.2} ms", first.duration_since(startup).as_secs_f64() * 1000.0),
                );
            }
            if let Some(first) = audio.handoff.first_game_packet() {
                report.field(
                    "Media route",
                    "GameStream Opus resumed",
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
        }
    }

    /// Ends playback. GameStream keeps sending until its own session stops, so
    /// both tracks close first: packets from the teardown aren't a fallback.
    pub fn stop(&mut self) {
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

/// Logs the connection's path when the stream leaves it, however that happens.
struct PathLog(NetworkPath);

impl Drop for PathLog {
    fn drop(&mut self) {
        log::info!("WebTransport path at the end: {}", self.0);
    }
}

/// The transport's timestamp on the 90 kHz clock of [`EncodedFrame::host_time`].
fn host_time(timestamp_us: u64) -> u32 {
    (timestamp_us * 9 / 100) as u32
}

/// Why WebTransport plays only until GameStream can take over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Yielding {
    /// Until the next packet.
    Silent,
    /// Until the next picture.
    NoPicture,
    /// It loses too much. GameStream has until then.
    Leaving(Instant),
}

/// Pauses or resumes the GameStream copy and prepares a change of the route.
fn check_routes(
    pause: &mut CopyPause,
    yielding: Option<Yielding>,
    video: &SharedVideo,
    audio: Option<&SharedAudio>,
    now: Instant,
) -> Option<Yielding> {
    let on_webtransport = matches!(lock(video).route, VideoRoute::WebTransport(_));
    if let Some(Yielding::Leaving(until)) = yielding {
        if now < until || !on_webtransport {
            return yielding;
        }
        log::warn!("GameStream did not take over from WebTransport in time");
        pause.forgive();
        let mut video = lock(video);
        video.leaving = false;
        video.route.yield_to_game_stream(false);
        return None;
    }
    if on_webtransport && pause.too_lossy(now) {
        log::warn!("WebTransport loses or delays too many pictures");
        let mut video = lock(video);
        video.leaving = true;
        video.mirror.ended();
        video.route.yield_to_game_stream(true);
        drop(video);
        pause.resume();
        return Some(Yielding::Leaving(now + LEAVE_TIMEOUT));
    }
    let audio = audio.is_some_and(|audio| !lock(audio).uses_game_stream());
    let alarm = match pause.check(on_webtransport, audio, now) {
        None => return yielding,
        Some(Alarm::Silent) => Yielding::Silent,
        Some(Alarm::NoPicture) => Yielding::NoPicture,
    };
    log::info!("WebTransport is quiet ({alarm:?}), GameStream resumes");
    lock(video).route.yield_to_game_stream(true);
    Some(alarm)
}

/// When to try WebTransport again.
#[derive(Default)]
struct Retries {
    tried: usize,
}

impl Retries {
    /// WebTransport ended after it `played` that long.
    fn next(&mut self, played: Duration, too_lossy: bool) -> Option<Duration> {
        let last = RETRY_AFTER.len() - 1;
        if played >= RETRY_AFTER[last] {
            self.tried = 0;
        }
        if too_lossy {
            // The link won't be better in a few seconds.
            self.tried = self.tried.max(last);
        }
        let wait = RETRY_AFTER.get(self.tried).copied();
        self.tried += 1;
        wait
    }
}

/// Plays from WebTransport, again with a new ticket when it failed. That needs
/// a host that can pause its GameStream copy: others give no second ticket.
async fn play(
    client: NvHttpClient,
    mut offer: WebTransportMediaOffer,
    mut sink_ready: oneshot::Receiver<VideoFormat>,
    video: &SharedVideo,
    audio: Option<&SharedAudio>,
) {
    let mut started = Instant::now();
    let mut result = receive(&client, &offer, &mut sink_ready, video, audio).await;
    if result.is_err() && !sink_ready.is_terminated() {
        // It failed before the stream was negotiated, which the next attempt needs.
        lock(video).mirror_ended();
        let _ = sink_ready.await;
    }
    let mut pictures = 0;
    let mut retries = Retries::default();
    loop {
        if let Err(error) = result {
            log::warn!("WebTransport media switched to GameStream: {error}");
        }
        let (offers, format, ended, wait) = {
            let mut video = lock(video);
            video.mirror_ended();
            let played = if video.mirror_frames == pictures {
                Duration::ZERO
            } else {
                started.elapsed()
            };
            pictures = video.mirror_frames;
            let ended = video.fell_back.filter(|&at| at > started).unwrap_or_else(Instant::now);
            (
                video.offers.clone().filter(|_| offer.pause.is_some()),
                video.format.filter(|&format| can_mirror(format)),
                ended,
                retries.next(played, video.leaving),
            )
        };
        let (Some(offers), Some(format), Some(wait)) = (offers, format, wait) else {
            return;
        };
        tokio::time::sleep_until((ended + wait).into()).await;
        // Both routes may be down. The session ends if that lasts.
        while lock(video).route != VideoRoute::GameStream {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if lock(video).closed {
            return;
        }
        started = Instant::now();
        result = match new_offer(&offers).await {
            Some(new) => {
                offer.endpoint.set_port(new.port);
                offer.ticket = new.ticket;
                offer.pause = Some(new.longest_gap);
                {
                    let mut video = lock(video);
                    video.game.expect_new_mirror();
                    video.route = VideoRoute::Starting(video.game);
                }
                receive(&client, &offer, std::future::ready(Ok(format)), video, audio).await
            }
            None => Err("the host gave no new ticket".into()),
        };
    }
}

async fn new_offer(offers: &MediaOfferRequester) -> Option<MediaOffer> {
    offers.request();
    let answer = async {
        loop {
            if let Some(offer) = offers.answer() {
                break offer;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    timeout(ATTACH_TIMEOUT, answer).await.ok()
}

async fn receive(
    client: &NvHttpClient,
    offer: &WebTransportMediaOffer,
    sink_ready: impl Future<Output = Result<VideoFormat, oneshot::error::RecvError>>,
    video: &SharedVideo,
    audio: Option<&SharedAudio>,
) -> WorkerResult<()> {
    // Connect alongside RTSP. Claim the encoder only when the negotiated sink is ready.
    let connected = timeout(ATTACH_TIMEOUT, connect_paired_with_path(client, offer.endpoint)).await;
    if connected.is_err() {
        let port = offer.endpoint.port();
        lock(video).reason.get_or_insert(GameStreamReason::NoAnswer { port });
    }
    let (session, path) = connected??;
    let _path_log = PathLog(path);
    let format = sink_ready.await?;
    if !can_mirror(format) {
        session.close(0, "unsupported video format");
        session.closed().await;
        return Ok(());
    }
    if lock(video).route == VideoRoute::GameStream {
        return Ok(());
    }
    if !timeout(
        ATTACH_TIMEOUT,
        attach_media_with_video_repair(&session, MediaTicket::from_bytes(offer.ticket)),
    )
    .await??
    {
        return Err("media offer declined".into());
    }

    let mut assembler = VideoFrameAssembler::waiting_for_keyframe();
    let mut opus = OpusReorderBuffer::for_live_stream();
    let mut keyframes = KeyframeRequests::after_attach();
    let mut decoder_needs_keyframe = false;
    let mut reported_repairs = 0;
    // Earlier connections of this stream count too.
    let before = lock(video).status().webtransport;
    let (mut bytes, mut requests) = (before.bytes, before.keyframe_requests);
    lock(video).leaving = false;
    let mut attached = Instant::now();
    let mut pause = lock(video)
        .pause
        .clone()
        .zip(offer.pause)
        .map(|(pause, longest_gap)| CopyPause::new(pause, longest_gap, attached));
    let mut yielding = None;
    let mut next_check = attached;
    let mut fell_back = None;
    loop {
        let now = Instant::now();
        if let Some(pause) = &mut pause
            && now >= next_check
        {
            next_check = now + ROUTE_CHECK_INTERVAL;
            yielding = check_routes(pause, yielding, video, audio, now);
        }
        let (closed, game_video, started) = {
            let mut video = lock(video);
            video.mirror_bytes = bytes;
            // Also while nothing plays because a keyframe is missing.
            video.missing_before(assembler.next_picture() as u32);
            video.keyframe_requests = requests;
            (
                video.closed,
                video.route == VideoRoute::GameStream,
                video
                    .first_submit
                    .filter(|_| matches!(video.route, VideoRoute::Starting(_))),
            )
        };
        let game_audio = || audio.is_none_or(|audio| lock(audio).uses_game_stream());
        if closed || (game_video && pause.is_none() && game_audio()) {
            break;
        }
        if let Some(pause) = pause.as_mut().filter(|_| game_video) {
            // After a short outage the connection may work again.
            let since = now - *fell_back.get_or_insert(now);
            let mut video = lock(video);
            video.leaving |= pause.too_lossy(now);
            if video.leaving || since >= REJOIN_TIMEOUT {
                break;
            }
            if since >= REJOIN_AFTER && pause.is_alive(now) {
                log::info!("WebTransport works again");
                // A keyframe that came while GameStream played was not compared.
                decoder_needs_keyframe |= video.game.needs_keyframe();
                video.route = VideoRoute::Starting(video.game);
                (fell_back, yielding, attached) = (None, None, now);
                continue;
            }
        }
        let takeover = started.map_or(attached, |first| first.max(attached)) + TAKEOVER_TIMEOUT;
        if game_video {
            keyframes.set_needed(false);
        } else {
            keyframes.follow(&assembler, decoder_needs_keyframe);
        }
        tokio::select! {
            _ = tokio::time::sleep_until(takeover.into()), if started.is_some() => {
                log::warn!("WebTransport media did not catch up with GameStream in time");
                break;
            }
            // GameStream can take over while the mirror is silent.
            _ = tokio::time::sleep_until((now + ROUTE_CHECK_INTERVAL).into()) => {}
            sent = keyframes.advance(&session) => {
                if sent {
                    requests += 1;
                    decoder_needs_keyframe = false;
                }
            }
            data = session.recv_datagram() => {
                let packet = data?;
                if let Some(pause) = &mut pause {
                    pause.packet(packet.first() == Some(&OPUS_DATAGRAM), Instant::now());
                    if yielding == Some(Yielding::Silent) {
                        // It was only an outage. The next keyframe comes here too.
                        yielding = None;
                        lock(video).route.yield_to_game_stream(false);
                    }
                }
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
                if !matches!(packet.first(), Some(&VIDEO_DATAGRAM | &VIDEO_REPAIR_DATAGRAM)) {
                    continue;
                }
                bytes += packet.len() as u64;
                if assembler.insert_recovering(&packet).is_err() {
                    continue;
                }
                let repaired = assembler.repaired_fragments();
                if repaired != reported_repairs {
                    lock(video).repaired_fragments = before.repaired + repaired;
                    reported_repairs = repaired;
                }
                let keyframe = |bytes: &[u8]| is_keyframe_bitstream(bytes, format.codec);
                while let Some(picture) = assembler.take_next_recovering(keyframe) {
                    if let Some(pause) = &mut pause {
                        pause.picture(picture.number, picture.timestamp_us, Instant::now());
                        if yielding == Some(Yielding::NoPicture) {
                            yielding = None;
                            lock(video).route.yield_to_game_stream(false);
                        }
                    }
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
                        host_time: Some(host_time(picture.timestamp_us)),
                    };
                    // This path spaces its requests evenly, whatever the cause.
                    if let SubmitResult::NeedKeyframe(_) = lock(video).submit(Route::WebTransport, frame) {
                        decoder_needs_keyframe = true;
                    }
                }
                if let Some(pause) = &mut pause {
                    let stuck = assembler.needs_keyframe() || assembler.late_picture().is_some();
                    pause.stuck(stuck, Instant::now());
                }
            }
        }
    }
    session.close(0, "GameStream media selected");
    // The close is only sent while this runtime runs, so wait for the host's
    // answer. The transport gives up after three round trips, or 100 ms if longer.
    session.closed().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    mod copies;

    use std::net::{Ipv4Addr, SocketAddr};
    use std::sync::atomic::{AtomicBool, Ordering};

    use hestia_crypto::ClientIdentity;
    use hestia_webtransport::encoded::{EncodedSource, EnqueueError};
    use hestia_webtransport::media::MAX_DATAGRAM_BYTES;
    use hestia_webtransport::native::Listener;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    use tokio::net::UdpSocket;

    use super::*;
    use crate::stream::media_route::OnMirror;
    use crate::stream::video::{VideoConfig, VideoFeedback, VideoReceiver};

    const H264: VideoFormat = eight_bit(VideoCodec::H264);

    const fn eight_bit(codec: VideoCodec) -> VideoFormat {
        VideoFormat {
            codec,
            ten_bit: false,
            yuv444: false,
        }
    }

    /// The start code and first NAL header byte of a picture.
    fn nal_header(codec: VideoCodec, keyframe: bool) -> Vec<u8> {
        let header = match (codec, keyframe) {
            (VideoCodec::Hevc, true) => 0x26,
            (VideoCodec::Hevc, false) => 0x02,
            (_, true) => 0x65,
            (_, false) => 0x41,
        };
        vec![0, 0, 0, 1, header]
    }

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
        for route in [Route::GameStream, Route::WebTransport] {
            for packet in 0..4 {
                handoff.join_mirror(VideoRoute::WebTransport(OnMirror::new(last)), route, &[packet], last);
            }
        }
        assert!(handoff.on_mirror());
        MirrorPlayback {
            audio: Some(Arc::new(Mutex::new(RoutedAudio {
                sink: Box::new(NullAudio),
                handoff,
                mirror_packets: 1,
                game_packets: 0,
                start_packets: 0,
                first_submit: None,
                ready: true,
                mirror_compatible: true,
                closed: false,
            }))),
            video: Arc::new(Mutex::new(RoutedVideo {
                sink: Box::new(NullVideo),
                route: VideoRoute::WebTransport(OnMirror::new(last)),
                game: GameStart::default(),
                mirror: Arc::default(),
                pause: None,
                offers: None,
                format: None,
                leaving: false,
                playing: Route::WebTransport,
                reason: None,
                gave_up: false,
                mirror_frames: 1,
                mirror_bytes: 0,
                mirror_lost: 0,
                next_mirror: Some(0),
                offset: None,
                first_mirror: None,
                repaired_fragments: 0,
                keyframe_requests: 0,
                game_frames: 0,
                start_frames: 0,
                first_submit: None,
                game_handoff: None,
                fallbacks: 0,
                fell_back: None,
                on_first_submit: None,
                closed: false,
            })),
            stop: None,
            thread: None,
        }
    }

    fn picture_of(frame_number: u32, keyframe: bool, data: &[u8]) -> EncodedFrame {
        EncodedFrame {
            frame_number,
            keyframe,
            data: data.to_vec().into(),
            received_at: Instant::now(),
            idr_requested_at: None,
            loss_detected_at: None,
            host_latency: None,
            host_time: None,
        }
    }

    /// Ends the mirror as its worker does, then delivers one GameStream
    /// picture and packet. Returns the GameStream counts and the switch gap.
    fn gamestream_after_the_mirror_ends(playback: &MirrorPlayback) -> (u32, u64, Option<Duration>) {
        let audio = playback.audio.as_ref().unwrap();
        lock(&playback.video).mirror_ended();
        lock(&playback.video).submit(Route::GameStream, picture_of(1, true, &[]));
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
        assert_eq!(playback.status().reason, None);
    }

    #[test]
    fn a_mirror_lost_during_playback_still_falls_back() {
        let playback = playback_on_webtransport();
        let (pictures, packets, gap) = gamestream_after_the_mirror_ends(&playback);
        assert_eq!((pictures, packets), (1, 1));
        let status = playback.status();
        assert_eq!(
            (status.playing, status.reason),
            (Route::GameStream, Some(GameStreamReason::FellBack))
        );
        assert!(gap.is_some_and(|gap| gap >= Duration::from_secs(1)));
    }

    struct SavedVideo(std::sync::mpsc::Sender<Vec<u8>>);
    impl VideoSink for SavedVideo {
        fn setup(&mut self, _: VideoFormat, _: u32, _: u32, _: u32) -> Result<(), String> {
            Ok(())
        }
        fn submit(&mut self, frame: EncodedFrame) -> SubmitResult {
            self.0.send(frame.data.to_vec()).unwrap();
            SubmitResult::Ok
        }
    }

    /// Forwards one client's datagrams, losing the first one from the host
    /// that is the size of a full video fragment once `lose` is set.
    async fn lossy_relay(outer: UdpSocket, host: SocketAddr, lose: Arc<AtomicBool>) {
        let inner = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        inner.connect(host).await.unwrap();
        let (mut up, mut down) = ([0; 2048], [0; 2048]);
        let mut client = None;
        loop {
            tokio::select! {
                Ok((size, from)) = outer.recv_from(&mut up) => {
                    client = Some(from);
                    let _ = inner.send(&up[..size]).await;
                }
                Ok(size) = inner.recv(&mut down) => {
                    let fragment = (MAX_DATAGRAM_BYTES..1200).contains(&size);
                    if fragment && lose.swap(false, Ordering::Relaxed) {
                        continue;
                    }
                    let _ = outer.send_to(&down[..size], client.unwrap()).await;
                }
            }
        }
    }

    #[test]
    fn pictures_count_as_lost_while_a_keyframe_is_awaited() {
        let mut assembler = VideoFrameAssembler::waiting_for_keyframe();
        let playback = playback_on_webtransport();
        let mut video = lock(&playback.video);
        (video.playing, video.next_mirror) = (Route::GameStream, None);
        let mut arrive = |number: u32, picture: &[u8]| {
            for packet in hestia_webtransport::media::frame_datagrams(number, 0, picture).unwrap() {
                assembler.insert_recovering(&packet).unwrap();
            }
            while let Some(picture) = assembler.take_next_recovering(|bytes| bytes[0] == 5) {
                video.submit(
                    Route::WebTransport,
                    picture_of(picture.number, picture.bytes[0] == 5, &picture.bytes),
                );
            }
            video.missing_before(assembler.next_picture() as u32);
            video.mirror_lost
        };
        // What was sent before the first keyframe isn't lost.
        assert_eq!(arrive(7, &[1]), 0);
        assert_eq!(arrive(9, &[5]), 0);
        assert_eq!(arrive(10, &[1]), 0);
        // Picture 11 never comes. The next ones can't be shown without it, and
        // the window still holds the last four.
        assert_eq!(arrive(12, &[1]), 0);
        assert_eq!(arrive(20, &[1]), 6);
        assert_eq!(arrive(30, &[1]), 16);
        assert_eq!(arrive(31, &[5]), 20);
        assert_eq!(arrive(32, &[1]), 20);
    }

    #[test]
    fn only_pictures_that_neither_route_showed_count_as_lost() {
        let playback = playback_on_webtransport();
        let mut video = lock(&playback.video);
        (video.playing, video.next_mirror) = (Route::GameStream, None);
        video.route = VideoRoute::new(true);
        // GameStream's number is one higher. It has the first keyframe first.
        video.submit(Route::GameStream, picture_of(1, true, &[5]));
        video.submit(Route::WebTransport, picture_of(0, true, &[5]));
        video.submit(Route::WebTransport, picture_of(1, false, &[1]));
        assert_eq!((video.playing, video.mirror_lost), (Route::WebTransport, 0));
        // Two are known to be missing when WebTransport ends, and twelve more
        // go by before GameStream has a keyframe.
        video.missing_before(4);
        assert_eq!(video.mirror_lost, 2);
        video.mirror_ended();
        video.submit(Route::GameStream, picture_of(10, false, &[1]));
        assert_eq!(video.mirror_lost, 2);
        video.submit(Route::GameStream, picture_of(17, true, &[5]));
        assert_eq!((video.playing, video.mirror_lost), (Route::GameStream, 14));
        // GameStream counts its own, and WebTransport's hidden losses are none.
        video.submit(Route::GameStream, picture_of(20, false, &[1]));
        video.missing_before(100);
        assert_eq!(video.mirror_lost, 14);
    }

    #[test]
    fn pictures_count_as_lost_when_webtransport_fails_before_its_first_one() {
        let playback = playback_on_webtransport();
        let mut video = lock(&playback.video);
        (video.playing, video.next_mirror) = (Route::GameStream, None);
        video.route = VideoRoute::new(true);
        video.submit(Route::GameStream, picture_of(1, true, &[5]));
        video.submit(Route::GameStream, picture_of(2, false, &[1]));
        // From here on GameStream's pictures are dropped.
        video.submit(Route::WebTransport, picture_of(0, true, &[5]));
        video.submit(Route::GameStream, picture_of(3, false, &[1]));
        assert_eq!((video.playing, video.mirror_lost), (Route::GameStream, 0));
        video.mirror_ended();
        video.submit(Route::GameStream, picture_of(4, false, &[1]));
        video.submit(Route::GameStream, picture_of(9, true, &[5]));
        assert_eq!((video.game_frames, video.mirror_lost), (3, 6));
    }

    #[test]
    fn webtransport_is_given_up_only_when_no_attempt_follows() {
        let playback = playback_on_webtransport();
        lock(&playback.video).mirror_ended();
        assert!(!playback.status().gave_up);
        lock(&playback.video).give_up();
        assert!(playback.status().gave_up);
        // The end of the stream is no failure.
        let mut playback = playback_on_webtransport();
        playback.stop();
        lock(&playback.video).give_up();
        assert!(!playback.status().gave_up);
    }

    #[test]
    fn a_new_ticket_is_asked_for_after_5_15_and_60_seconds() {
        const S: Duration = Duration::from_secs(1);
        let mut retries = Retries::default();
        let mut next = |played, too_lossy| retries.next(played * S, too_lossy).map(|wait| wait.as_secs());
        assert_eq!(next(3600, false), Some(5));
        assert_eq!(next(0, false), Some(15));
        // It played, but not for long.
        assert_eq!(next(20, false), Some(60));
        // Then long enough to start over.
        assert_eq!(next(61, false), Some(5));
        // A link that loses too much gets one more chance, a minute later.
        assert_eq!(next(10, true), Some(60));
        assert_eq!(next(10, true), None);
        assert_eq!(next(0, false), None);
    }

    #[test]
    fn the_host_time_wraps_with_the_90_khz_clock() {
        assert_eq!(host_time(1_000_000), 90_000);
        let wrap = (1_u64 << 32) * 100 / 9 + 1;
        assert_eq!(host_time(wrap), 0);
    }

    #[tokio::test]
    async fn a_picture_missing_one_packet_is_repaired() {
        let host = ClientIdentity::generate().unwrap();
        let client = Arc::new(ClientIdentity::generate().unwrap());
        let listener = Listener::bind(
            (Ipv4Addr::LOCALHOST, 0).into(),
            vec![CertificateDer::from(host.cert_der().to_vec())],
            PrivateKeyDer::try_from(host.key_der().to_vec()).unwrap(),
            |_, _| true,
        )
        .unwrap();
        let (ticket, source) = listener.media_offers().prepare(client.cert_der()).unwrap();
        let relay = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let offer = WebTransportMediaOffer {
            endpoint: relay.local_addr().unwrap(),
            ticket: ticket.to_bytes(),
            pause: None,
        };
        let lose = Arc::new(AtomicBool::new(false));
        tokio::spawn(lossy_relay(relay, listener.local_addr().unwrap(), lose.clone()));
        tokio::spawn(listener.run(std::future::pending()));

        let (saved, pictures) = std::sync::mpsc::channel();
        let (mut video, _audio, playback) = MirrorPlayback::start(
            NvHttpClient::new("127.0.0.1", 0, client).with_server_cert(Some(host.cert_der().to_vec())),
            offer,
            Box::new(SavedVideo(saved)),
            Box::new(NullAudio),
            false,
            || {},
        );
        video.setup(H264, 1280, 720, 60).unwrap();
        timeout(Duration::from_secs(5), async {
            while !source.take_keyframe_request() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the mirror was not claimed");

        let mut picture = vec![0, 0, 0, 1, 0x65];
        picture.extend((0..5_000).map(|index| (index % 251) as u8 | 1));
        lose.store(true, Ordering::Relaxed);
        source.try_video(0, 0, picture.clone()).unwrap();
        let received = tokio::task::spawn_blocking(move || pictures.recv_timeout(Duration::from_secs(2)))
            .await
            .unwrap();
        assert!(!lose.load(Ordering::Relaxed), "no packet was lost");
        assert_eq!(received, Ok(picture));
        let status = playback.status();
        assert_eq!((status.playing, status.reason), (Route::WebTransport, None));
        let counters = status.webtransport;
        assert_eq!((counters.pictures, counters.lost, counters.repaired), (1, 0, 1));
        assert!(counters.first_picture.is_some());
    }

    #[derive(Default)]
    struct Played {
        pictures: Vec<(u32, Instant)>,
        host_times: Vec<Option<u32>>,
        opus: Vec<(u32, Instant)>,
        decoder_resets: u32,
    }
    #[derive(Clone, Default)]
    struct Recorder(Arc<Mutex<Played>>);

    /// The number a test picture or packet ends with.
    fn number(media: &[u8]) -> u32 {
        u32::from_be_bytes(*media.last_chunk().unwrap())
    }

    impl VideoSink for Recorder {
        fn setup(&mut self, _: VideoFormat, _: u32, _: u32, _: u32) -> Result<(), String> {
            Ok(())
        }
        fn submit(&mut self, frame: EncodedFrame) -> SubmitResult {
            let mut played = lock(&self.0);
            played.pictures.push((number(&frame.data), Instant::now()));
            played.host_times.push(frame.host_time);
            SubmitResult::Ok
        }
    }

    impl AudioSink for Recorder {
        fn setup(&mut self, _: &AudioFormat) -> Result<(), String> {
            Ok(())
        }
        fn submit(&mut self, packet: &[u8]) {
            let mut played = lock(&self.0);
            // An empty packet conceals the next one, which was lost.
            let concealed = played.opus.last().map_or(0, |last| last.0 + 1);
            let number = if packet.is_empty() { concealed } else { number(packet) };
            played.opus.push((number, Instant::now()));
        }
        fn reset_decoder(&mut self) -> Result<(), String> {
            lock(&self.0).decoder_resets += 1;
            Ok(())
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Link {
        Blocked,
        /// Nothing the client sends arrives, as when its socket fails to send.
        Mute,
        /// The client's address changes, as with another network.
        Moved,
        /// The mirror's packets from the host arrive this much later.
        Delayed(Duration),
        /// The host's packets share 1 Mbps.
        Slow,
        /// So many of 1000 packets from the host are lost.
        Lossy(u32),
    }

    const OPEN: Link = Link::Delayed(Duration::ZERO);

    /// Forwards one client's datagrams as the link allows.
    async fn relay(outer: UdpSocket, host: SocketAddr, link: Arc<Mutex<Link>>) {
        let connected = || async {
            let inner = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            inner.connect(host).await.unwrap();
            inner
        };
        let (mut inner, mut moved) = (connected().await, false);
        let (mut up, mut down) = ([0; 2048], [0; 2048]);
        let (mut client, mut late) = (None, std::collections::VecDeque::new());
        let mut random = 1_u32;
        loop {
            if *lock(&link) == Link::Moved && !moved {
                (inner, moved) = (connected().await, true);
            }
            let due = late.front().map_or(Instant::now(), |&(due, _)| due);
            tokio::select! {
                Ok((size, from)) = outer.recv_from(&mut up) => {
                    client = Some(from);
                    if !matches!(*lock(&link), Link::Blocked | Link::Mute) {
                        let _ = inner.send(&up[..size]).await;
                    }
                }
                Ok(size) = inner.recv(&mut down) => {
                    let link = *lock(&link);
                    let delay = match link {
                        Link::Blocked => continue,
                        Link::Delayed(delay) => delay,
                        Link::Mute | Link::Moved => Duration::ZERO,
                        Link::Lossy(share) => {
                            random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                            if (random >> 8) % 1000 < share {
                                continue;
                            }
                            Duration::ZERO
                        }
                        Link::Slow => {
                            tokio::time::sleep(Duration::from_micros(8 * size as u64)).await;
                            Duration::ZERO
                        }
                    };
                    late.push_back((Instant::now() + delay, down[..size].to_vec()));
                }
                _ = tokio::time::sleep_until(due.into()), if !late.is_empty() => {
                    let (_, packet) = late.pop_front().unwrap();
                    let _ = outer.send_to(&packet, client.unwrap()).await;
                }
            }
        }
    }

    struct Mirror {
        source: EncodedSource,
        /// Makes another offer for the same client.
        offer_again: Box<dyn Fn() -> (MediaTicket, EncodedSource)>,
        port: u16,
        link: Arc<Mutex<Link>>,
        video: Box<dyn VideoSink>,
        audio: Box<dyn AudioSink>,
        playback: MirrorPlayback,
        /// Whether the encoder's next picture is a keyframe.
        keyframe: bool,
        /// Keyframes the mirror asked for.
        requests: u32,
    }

    async fn start_mirror(
        format: VideoFormat,
        link: Link,
        video: Box<dyn VideoSink>,
        audio: Box<dyn AudioSink>,
    ) -> Mirror {
        start_mirror_of(format, link, video, audio, None, Duration::ZERO).await
    }

    /// `pause` has the host's longest picture gap, if it can pause its GameStream
    /// copy, and what the session gives the sink. RTSP takes `negotiated_after`.
    async fn start_mirror_of(
        format: VideoFormat,
        link: Link,
        video: Box<dyn VideoSink>,
        audio: Box<dyn AudioSink>,
        pause: Option<(Option<Duration>, MediaPause, MediaOfferRequester)>,
        negotiated_after: Duration,
    ) -> Mirror {
        let host = ClientIdentity::generate().unwrap();
        let client = Arc::new(ClientIdentity::generate().unwrap());
        let listener = Listener::bind(
            (Ipv4Addr::LOCALHOST, 0).into(),
            vec![CertificateDer::from(host.cert_der().to_vec())],
            PrivateKeyDer::try_from(host.key_der().to_vec()).unwrap(),
            |_, _| true,
        )
        .unwrap();
        let (ticket, source) = listener.media_offers().prepare(client.cert_der()).unwrap();
        let port = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let offer = WebTransportMediaOffer {
            endpoint: port.local_addr().unwrap(),
            ticket: ticket.to_bytes(),
            pause: pause.as_ref().and_then(|(longest_gap, ..)| *longest_gap),
        };
        let port_number = offer.endpoint.port();
        let link = Arc::new(Mutex::new(link));
        tokio::spawn(relay(port, listener.local_addr().unwrap(), link.clone()));
        let (offers, certificate) = (listener.media_offers(), client.cert_der().to_vec());
        tokio::spawn(listener.run(std::future::pending()));
        let (mut video, mut audio, playback) = MirrorPlayback::start(
            NvHttpClient::new("127.0.0.1", 0, client).with_server_cert(Some(host.cert_der().to_vec())),
            offer,
            video,
            audio,
            true,
            || {},
        );
        tokio::time::sleep(negotiated_after).await;
        audio.setup(&AudioFormat::stereo()).unwrap();
        if let Some((_, pause, offers)) = pause {
            video.attach_media_pause(pause);
            video.attach_media_offers(offers);
        }
        video.setup(format, 1280, 720, 60).unwrap();
        Mirror {
            source,
            offer_again: Box::new(move || offers.prepare(&certificate).unwrap()),
            port: port_number,
            link,
            video,
            audio,
            playback,
            keyframe: true,
            requests: 0,
        }
    }

    struct Start {
        first_picture: Duration,
        first_opus: Duration,
        /// Keyframes the encoder made after the one that opens the stream.
        requested_keyframes: u32,
        played: Played,
        /// Pictures and packets that came over WebTransport.
        mirrored: (u32, u64),
        status: RouteStatus,
    }

    /// Streams one second of 60 fps video and 5 ms Opus over both routes.
    /// GameStream copies arrive `game_delay` packets of Opus time late, and the
    /// host captures its first picture `host_delay` after the client is ready.
    async fn start_stream(format: VideoFormat, link: Link, game_delay: usize, host_delay: Duration) -> Start {
        let recorder = Recorder::default();
        let Mirror {
            source,
            mut video,
            mut audio,
            playback,
            ..
        } = start_mirror(format, link, Box::new(recorder.clone()), Box::new(recorder.clone())).await;
        tokio::time::sleep(host_delay).await;

        let (mut pictures, mut requested_keyframes, mut keyframe) = (0, 0, true);
        let mut in_flight = std::collections::VecDeque::new();
        let start = Instant::now();
        let mut ticks = tokio::time::interval(Duration::from_millis(5));
        // A host doesn't send what it missed in one burst after a stall.
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        for packet in 0u32..200 {
            ticks.tick().await;
            let opus = [&[0xfc; 60], &packet.to_be_bytes()[..]].concat();
            let _ = source.try_opus(packet, u64::from(packet) * 5_000, opus.clone());
            let picture = (packet * 60 / 200 == pictures).then(|| {
                let requested = source.take_keyframe_request();
                requested_keyframes += u32::from(pictures > 0 && (requested || keyframe));
                keyframe |= requested;
                let mut data = nal_header(format.codec, keyframe);
                data.resize(if keyframe { 20_000 } else { 3_000 }, 1);
                data.extend(pictures.to_be_bytes());
                let _ = source.try_video(pictures, u64::from(packet) * 5_000, data.clone());
                pictures += 1;
                EncodedFrame {
                    // GameStream numbers the same pictures from 1.
                    frame_number: pictures,
                    keyframe: std::mem::take(&mut keyframe),
                    data: data.into(),
                    received_at: Instant::now(),
                    idr_requested_at: None,
                    loss_detected_at: None,
                    host_latency: None,
                    host_time: None,
                }
            });
            in_flight.push_back((opus, picture));
            if in_flight.len() > game_delay {
                let (opus, picture) = in_flight.pop_front().unwrap();
                audio.submit(&opus);
                if let Some(picture) = picture {
                    keyframe |= matches!(video.submit(picture), SubmitResult::NeedKeyframe(_));
                }
            }
        }
        let played = std::mem::take(&mut *lock(&recorder.0));
        let mirrored = (
            lock(&playback.video).mirror_frames,
            lock(playback.audio.as_ref().unwrap()).mirror_packets,
        );
        let start = Start {
            first_picture: played.pictures[0].1 - start,
            first_opus: played.opus[0].1 - start,
            requested_keyframes,
            played,
            mirrored,
            status: playback.status(),
        };
        println!(
            "{link:?}, GameStream {game_delay} late: first picture {} at {:.1?}, first Opus {} at {:.1?}, \
             {} more keyframes, {:?} over WebTransport",
            start.played.pictures[0].0,
            start.first_picture,
            start.played.opus[0].0,
            start.first_opus,
            start.requested_keyframes,
            start.mirrored,
        );
        start
    }

    fn assert_prompt_and_continuous(start: &Start, game_delay: usize) {
        let limit = Duration::from_millis(50 + 5 * game_delay as u64);
        assert!(
            start.first_picture < limit,
            "first picture at {:?}",
            start.first_picture
        );
        assert!(start.first_opus < limit, "first Opus at {:?}", start.first_opus);
        let pictures: Vec<_> = start.played.pictures.iter().map(|picture| picture.0).collect();
        assert_eq!(pictures[0], 0);
        assert!(pictures.is_sorted_by(|a, b| a < b), "{pictures:?}");
        let opus: Vec<_> = start.played.opus.iter().map(|packet| packet.0).collect();
        assert!(opus.iter().copied().eq(0..opus.len() as u32), "{opus:?}");
        assert_eq!(start.played.decoder_resets, 0);
    }

    #[tokio::test]
    async fn a_stream_starts_on_gamestream_and_moves_to_webtransport() {
        for (mirror_delay, game_delay) in [(0, 0), (0, 3), (20, 0)] {
            let start = start_stream(
                H264,
                Link::Delayed(Duration::from_millis(mirror_delay)),
                game_delay,
                Duration::ZERO,
            )
            .await;
            assert_prompt_and_continuous(&start, game_delay);
            assert!(start.mirrored.0 > 30 && start.mirrored.1 > 100, "{:?}", start.mirrored);
        }
    }

    #[tokio::test]
    async fn a_host_that_is_slow_to_start_still_moves_to_webtransport() {
        let host_delay = TAKEOVER_TIMEOUT + Duration::from_millis(500);
        let start = start_stream(H264, OPEN, 0, host_delay).await;
        assert_prompt_and_continuous(&start, 0);
        assert!(start.mirrored.0 > 30 && start.mirrored.1 > 100, "{:?}", start.mirrored);
    }

    #[tokio::test]
    async fn hevc_moves_to_webtransport() {
        let start = start_stream(eight_bit(VideoCodec::Hevc), OPEN, 0, Duration::ZERO).await;
        assert_prompt_and_continuous(&start, 0);
        // The host's clock reaches the decoder: pictures every 15 or 20 ms.
        let times: Vec<u32> = start.played.host_times.iter().copied().flatten().collect();
        assert_eq!(times.len() as u32, start.mirrored.0);
        assert!(
            times.windows(2).all(|t| [1350, 1800].contains(&(t[1] - t[0]))),
            "{times:?}"
        );
        assert!(start.mirrored.0 > 30 && start.mirrored.1 > 100, "{:?}", start.mirrored);
    }

    #[tokio::test]
    async fn unsupported_formats_stay_on_gamestream() {
        let hdr = VideoFormat {
            ten_bit: true,
            ..eight_bit(VideoCodec::Hevc)
        };
        for format in [hdr, eight_bit(VideoCodec::Av1), eight_bit(VideoCodec::PyroWave)] {
            let start = start_stream(format, OPEN, 0, Duration::ZERO).await;
            assert_prompt_and_continuous(&start, 0);
            assert_eq!((start.requested_keyframes, start.mirrored), (0, (0, 0)), "{format:?}");
            assert_eq!(start.status.reason, Some(GameStreamReason::UnsupportedFormat));
            assert_eq!((start.played.pictures.len(), start.played.opus.len()), (60, 200));
        }
    }

    #[tokio::test]
    async fn gamestream_plays_on_when_webtransport_stays_far_behind() {
        let start = start_stream(H264, Link::Delayed(Duration::from_millis(100)), 0, Duration::ZERO).await;
        assert_prompt_and_continuous(&start, 0);
        assert_eq!(start.mirrored, (0, 0));
        assert_eq!((start.played.pictures.len(), start.played.opus.len()), (60, 200));
    }

    #[tokio::test]
    async fn a_blocked_webtransport_port_does_not_delay_the_start() {
        let start = start_stream(H264, Link::Blocked, 0, Duration::ZERO).await;
        assert_prompt_and_continuous(&start, 0);
        assert_eq!((start.requested_keyframes, start.mirrored), (0, (0, 0)));
        // It gives up later than this.
        assert_eq!(start.status.reason, None);
        assert_eq!(start.played.pictures.len(), 60);
        assert_eq!(start.played.opus.len(), 200);
    }

    impl Mirror {
        /// Sends one Opus packet and a picture of 40 kB over both routes.
        fn send(&mut self, number: u32) -> Result<(), EnqueueError> {
            let (sent, keyframe, data) = self.send_mirror(number);
            let result = self.video.submit(EncodedFrame {
                // GameStream numbers the same pictures from 1.
                frame_number: number + 1,
                keyframe,
                data: data.into(),
                received_at: Instant::now(),
                idr_requested_at: None,
                loss_detected_at: None,
                host_latency: None,
                host_time: None,
            });
            self.keyframe |= matches!(result, SubmitResult::NeedKeyframe(_));
            self.audio.submit(&number.to_be_bytes());
            sent
        }

        fn send_mirror(&mut self, number: u32) -> (Result<(), EnqueueError>, bool, Vec<u8>) {
            let requested = self.source.take_keyframe_request();
            self.requests += u32::from(requested);
            let keyframe = std::mem::take(&mut self.keyframe) || requested;
            let mut picture = vec![0, 0, 0, 1, if keyframe { 0x65 } else { 0x41 }];
            picture.resize(40_000, 1);
            picture.extend(number.to_be_bytes());
            let _ = self.source.try_opus(number, 0, number.to_be_bytes());
            (self.source.try_video(number, 0, picture.clone()), keyframe, picture)
        }

        fn mirror_frames(&self) -> u32 {
            lock(&self.playback.video).mirror_frames
        }

        fn audio_uses_game_stream(&self) -> bool {
            lock(self.playback.audio.as_ref().unwrap()).uses_game_stream()
        }

        /// Sends both routes, or the mirror alone, until ten more pictures
        /// came over the mirror and it carries audio.
        async fn play(&mut self, numbers: std::ops::Range<u32>, both: bool) {
            let before = self.mirror_frames();
            for number in numbers {
                if both {
                    let _ = self.send(number);
                } else {
                    let _ = self.send_mirror(number);
                }
                tokio::time::sleep(Duration::from_millis(16)).await;
                if self.mirror_frames() >= before + 10 && !self.audio_uses_game_stream() {
                    return;
                }
            }
            panic!("the mirror did not play");
        }

        fn client_ended(&self) -> bool {
            self.playback.thread.as_ref().unwrap().is_finished()
        }

        fn is_open(&self) -> bool {
            !self.client_ended() && self.source.try_opus(0, 0, [1]) != Err(EnqueueError::Closed)
        }
    }

    /// Plays both routes, impairs the mirror's link, and keeps both sources
    /// running. Returns the keyframe requests after the fallback, and how long
    /// after it the client's worker and the host's sender ended.
    async fn after_fallback(impaired: Link) -> (u32, Option<Duration>, Option<Duration>) {
        const OBSERVED: Duration = Duration::from_secs(5);
        let mut mirror = start_mirror(H264, OPEN, Box::new(NullVideo), Box::new(NullAudio)).await;
        let (mut client_ended, mut host_ended) = (None, None);
        let (mut playing, mut fallback) = (None, None::<Instant>);
        let mut ticks = tokio::time::interval(Duration::from_micros(16_667));
        for number in 0u32.. {
            ticks.tick().await;
            let sent = mirror.send(number);
            let Some(fallback) = fallback else {
                if mirror.mirror_frames() > 0
                    && !mirror.audio_uses_game_stream()
                    && playing.get_or_insert_with(Instant::now).elapsed() >= Duration::from_millis(500)
                {
                    *lock(&mirror.link) = impaired;
                }
                if playing.is_some()
                    && lock(&mirror.playback.video).route == VideoRoute::GameStream
                    && mirror.audio_uses_game_stream()
                {
                    assert_eq!(*lock(&mirror.link), impaired, "fell back on a healthy link");
                    fallback = Some(Instant::now());
                    mirror.requests = 0;
                }
                assert!(playing.is_some() || number < 300, "the mirror never started");
                assert!(number < 900, "the client never fell back");
                continue;
            };
            if mirror.client_ended() {
                client_ended.get_or_insert_with(|| fallback.elapsed());
            }
            if sent == Err(EnqueueError::Closed) {
                host_ended.get_or_insert_with(|| fallback.elapsed());
            }
            if fallback.elapsed() >= OBSERVED {
                break;
            }
        }
        let requests = mirror.requests;
        println!("{impaired:?}: {requests} requests, client {client_ended:?}, host {host_ended:?}");
        (requests, client_ended, host_ended)
    }

    #[tokio::test]
    async fn a_fallback_on_a_slow_link_ends_the_mirror() {
        let (requests, client, host) = after_fallback(Link::Slow).await;
        assert!(client.is_some_and(|ended| ended < Duration::from_secs(1)), "{client:?}");
        assert!(host.is_some_and(|ended| ended < Duration::from_secs(1)), "{host:?}");
        assert!(requests <= 4, "{requests} keyframe requests");
    }

    #[tokio::test]
    async fn a_fallback_on_a_dropped_link_ends_the_mirror() {
        let (requests, client, host) = after_fallback(Link::Blocked).await;
        assert!(client.is_some_and(|ended| ended < Duration::from_secs(1)), "{client:?}");
        assert!(host.is_some_and(|ended| ended < Duration::from_secs(3)), "{host:?}");
        assert!(requests <= 10, "{requests} keyframe requests");
    }

    #[tokio::test]
    async fn a_mirror_that_cannot_catch_up_is_closed() {
        let far_behind = Link::Delayed(Duration::from_millis(100));
        let mut mirror = start_mirror(H264, far_behind, Box::new(NullVideo), Box::new(NullAudio)).await;
        let start = Instant::now();
        let mut number = 0;
        while mirror.send(number) != Err(EnqueueError::Closed) {
            let elapsed = start.elapsed();
            assert!(elapsed < TAKEOVER_TIMEOUT + Duration::from_millis(1_300), "still open");
            tokio::time::sleep(Duration::from_millis(16)).await;
            number += 1;
        }
        assert!(start.elapsed() >= TAKEOVER_TIMEOUT);
        assert_eq!(mirror.mirror_frames(), 0);
        // The worker ends once the host has answered the close.
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(mirror.playback.status().reason, Some(GameStreamReason::NotReady));
    }

    #[tokio::test]
    async fn a_paused_source_or_a_short_outage_keeps_the_mirror() {
        let mut mirror = start_mirror(H264, OPEN, Box::new(NullVideo), Box::new(NullAudio)).await;
        mirror.play(0..300, true).await;
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(mirror.is_open(), "ended while paused");
        mirror.play(1_000..1_300, false).await;

        *lock(&mirror.link) = Link::Blocked;
        for number in 2_000..2_060 {
            let _ = mirror.send_mirror(number);
            tokio::time::sleep(Duration::from_millis(16)).await;
        }
        *lock(&mirror.link) = OPEN;
        assert!(mirror.is_open(), "ended during a short outage");
        mirror.play(3_000..3_300, false).await;
    }

    #[tokio::test]
    async fn a_pause_on_both_routes_keeps_playing_webtransport() {
        let mut mirror = start_mirror(H264, OPEN, Box::new(NullVideo), Box::new(NullAudio)).await;
        let mut numbers = 0..;
        // GameStream's copy of each picture arrives first.
        for pause in [0, 260, 400, 1_000] {
            tokio::time::sleep(Duration::from_millis(pause)).await;
            let before = mirror.mirror_frames();
            for number in numbers.by_ref().take(30) {
                mirror.send(number).unwrap();
                tokio::time::sleep(Duration::from_millis(16)).await;
            }
            let route = lock(&mirror.playback.video).route;
            assert!(
                matches!(route, VideoRoute::WebTransport(_)),
                "after {pause} ms: {route:?}"
            );
            assert!(mirror.mirror_frames() >= before + 15);
        }
    }

    #[tokio::test]
    async fn one_lost_picture_at_a_low_frame_rate_keeps_webtransport() {
        const PERIOD: Duration = Duration::from_millis(66);
        let recorder = Recorder::default();
        let mut mirror = start_mirror(H264, OPEN, Box::new(recorder.clone()), Box::new(NullAudio)).await;
        let mut ticks = tokio::time::interval(PERIOD);
        for number in 0..40 {
            ticks.tick().await;
            if number == 20 {
                *lock(&mirror.link) = Link::Blocked;
            }
            let _ = mirror.send(number);
            if number == 20 {
                tokio::time::sleep(PERIOD / 4).await;
                *lock(&mirror.link) = OPEN;
            }
        }
        let route = lock(&mirror.playback.video).route;
        assert!(matches!(route, VideoRoute::WebTransport(_)), "{route:?}");
        let pictures: Vec<_> = lock(&recorder.0).pictures.iter().map(|picture| picture.0).collect();
        assert!(!pictures.contains(&20), "no picture was lost");
        assert!(pictures.contains(&22), "{pictures:?}");
        // Pictures up to the next keyframe are missing too.
        let counters = mirror.playback.status().webtransport;
        assert!((1..10).contains(&counters.lost), "{counters:?}");
        assert!(counters.bytes > 40_000 * u64::from(counters.pictures), "{counters:?}");
    }

    #[tokio::test]
    async fn a_video_fallback_keeps_the_mirror_while_audio_uses_it() {
        let mut mirror = start_mirror(H264, OPEN, Box::new(NullVideo), Box::new(NullAudio)).await;
        mirror.play(0..300, true).await;
        lock(&mirror.playback.video).route = VideoRoute::WaitingForGameStreamKeyframe;
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(mirror.is_open());
        lock(&mirror.playback.video).route = VideoRoute::GameStream;
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(mirror.is_open());
    }

    #[tokio::test]
    async fn webtransport_keeps_the_session_while_gamestream_video_is_blocked() {
        let mut mirror = start_mirror(H264, OPEN, Box::new(NullVideo), Box::new(NullAudio)).await;
        let host = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let config = VideoConfig {
            report_fec: false,
            remote: host.local_addr().unwrap(),
            local: None,
            ping_payload: None,
            packet_size: 1392,
            format: H264,
            hdr10plus: false,
            hevc_dolby_vision: false,
            width: 1280,
            height: 720,
            fps: 60,
            decrypt_key: None,
            round_trip: Arc::default(),
            show_through_loss: false,
        };
        let sink = std::mem::replace(&mut mirror.video, Box::new(NullVideo));
        let (feedback, reported) = std::sync::mpsc::channel();
        let receiver = VideoReceiver::start(config, sink, feedback).unwrap();
        let (_, client) = host.recv_from(&mut [0; 64]).await.unwrap();
        // One of the two packets of GameStream's first picture, and no more.
        let mut packet = [0; 64];
        packet[0] = 0x90;
        packet[20] = 1;
        packet[24] = 0x5;
        packet[28..32].copy_from_slice(&(2u32 << 22).to_le_bytes());
        host.send_to(&packet, client).await.unwrap();

        let start = Instant::now();
        let mut number = 0;
        while start.elapsed() < Duration::from_secs(8) {
            let _ = mirror.send_mirror(number);
            tokio::time::sleep(Duration::from_millis(50)).await;
            number += 1;
        }
        assert!(mirror.mirror_frames() > 100);
        assert_eq!(reported.try_iter().collect::<Vec<_>>(), []);

        // Without pictures on either route, the session still ends.
        let stopped = Instant::now();
        let ended = loop {
            let mut events = reported.try_iter();
            if let Some(event) = events.find(|event| !matches!(event, VideoFeedback::NeedIdr { .. })) {
                break event;
            }
            assert!(stopped.elapsed() < Duration::from_secs(7), "still waiting for video");
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert_eq!(ended, VideoFeedback::VideoStalled);
        assert!(stopped.elapsed() > Duration::from_secs(5), "{:?}", stopped.elapsed());
        receiver.stop();
    }
}
