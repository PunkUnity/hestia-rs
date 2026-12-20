//! Opt-in video routing for a paired H.264 mirror and its GameStream fallback.

use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use hestia_core::nvhttp::NvHttpClient;
use hestia_core::nvhttp::launch::WebTransportMediaOffer;
use hestia_core::report::StreamReport;
use hestia_core::stream::media_route::{Route, VideoAction, VideoRoute};
use hestia_core::stream::sink::HdrMetadataSource;
use hestia_core::stream::video::is_keyframe_bitstream;
use hestia_core::stream::{EncodedFrame, KeyframeRequester, SubmitResult, VideoCodec, VideoFormat, VideoSink};
use hestia_webtransport::media::{VIDEO_DATAGRAM, VideoFrameAssembler};
use hestia_webtransport::native::connect_paired;
use hestia_webtransport::{MediaTicket, attach_media, request_keyframe};
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use tokio::time::{MissedTickBehavior, interval_at, timeout};

pub(super) const MIRROR_FORMAT: VideoFormat = VideoFormat {
    codec: VideoCodec::H264,
    ten_bit: false,
    yuv444: false,
};
const ATTACH_TIMEOUT: Duration = Duration::from_millis(750);
const KEYFRAME_RETRY: Duration = Duration::from_millis(500);

type Shared = Arc<Mutex<RoutedVideo>>;
type WorkerResult<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn lock(video: &Shared) -> MutexGuard<'_, RoutedVideo> {
    video.lock().unwrap_or_else(|error| error.into_inner())
}

struct RoutedVideo {
    sink: Box<dyn VideoSink>,
    route: VideoRoute,
    mirror_frames: u32,
    game_frames: u32,
    first_submit: Option<Instant>,
    on_first_submit: Option<Box<dyn FnOnce(Instant) + Send>>,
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
            VideoAction::RequestKeyframe => return SubmitResult::NeedKeyframe,
            VideoAction::Decode => {}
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
            on_first_submit(now);
        }
        self.sink.submit(frame)
    }
}

struct GameVideo {
    video: Shared,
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

pub(super) struct MirrorVideo {
    video: Shared,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl MirrorVideo {
    pub(super) fn start(
        client: NvHttpClient,
        offer: WebTransportMediaOffer,
        sink: Box<dyn VideoSink>,
        on_first_submit: impl FnOnce(Instant) + Send + 'static,
    ) -> (Box<dyn VideoSink>, Self) {
        let video = Arc::new(Mutex::new(RoutedVideo {
            sink,
            route: VideoRoute::new(true),
            mirror_frames: 0,
            game_frames: 0,
            first_submit: None,
            on_first_submit: Some(Box::new(on_first_submit)),
            closed: false,
        }));
        let (ready, sink_ready) = oneshot::channel();
        let (stop, stopping) = oneshot::channel();
        let worker_video = video.clone();
        let thread = std::thread::Builder::new()
            .name("hestia-webtransport-video".into())
            .spawn(move || {
                let result = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|error| -> Box<dyn std::error::Error + Send + Sync> { error.into() })
                    .and_then(|runtime| {
                        runtime.block_on(async {
                            tokio::select! {
                                _ = stopping => Ok(()),
                                result = receive(client, offer, sink_ready, &worker_video) => result,
                            }
                        })
                    });
                if let Err(error) = result {
                    log::warn!("WebTransport video switched to GameStream: {error}");
                }
                lock(&worker_video).route.mirror_ended();
            });
        let thread = match thread {
            Ok(thread) => Some(thread),
            Err(error) => {
                log::warn!("WebTransport video worker could not start: {error}");
                lock(&video).route.mirror_ended();
                None
            }
        };
        (
            Box::new(GameVideo {
                video: video.clone(),
                ready: Some(ready),
            }),
            Self {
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
    }

    pub(super) fn stop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for MirrorVideo {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn receive(
    client: NvHttpClient,
    offer: WebTransportMediaOffer,
    sink_ready: oneshot::Receiver<()>,
    video: &Shared,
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
    let mut requests = JoinSet::new();
    let mut retry = interval_at(tokio::time::Instant::now() + KEYFRAME_RETRY, KEYFRAME_RETRY);
    retry.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut decoder_needs_keyframe = false;
    loop {
        {
            let video = lock(video);
            if video.closed || video.route == VideoRoute::GameStream {
                break;
            }
        }
        tokio::select! {
            _ = requests.join_next(), if !requests.is_empty() => {}
            _ = retry.tick() => {
                if requests.is_empty() && (decoder_needs_keyframe || assembler.needs_keyframe()) {
                    decoder_needs_keyframe = false;
                    let session = session.clone();
                    requests.spawn(async move {
                        let _ = timeout(KEYFRAME_RETRY, request_keyframe(&session)).await;
                    });
                }
            }
            data = session.recv_datagram() => {
                let packet = data?;
                if packet.first() != Some(&VIDEO_DATAGRAM) || assembler.insert_recovering(&packet).is_err() {
                    continue;
                }
                let keyframe = |bytes: &[u8]| is_keyframe_bitstream(bytes, VideoCodec::H264);
                while let Some(picture) = assembler.take_next_recovering(keyframe) {
                    let frame = EncodedFrame {
                        frame_number: picture.number,
                        keyframe: keyframe(&picture.bytes),
                        data: picture.bytes,
                        received_at: Instant::now(),
                        idr_requested_at: None,
                        loss_detected_at: None,
                        host_latency: None,
                    };
                    if lock(video).submit(Route::WebTransport, frame) == SubmitResult::NeedKeyframe {
                        decoder_needs_keyframe = true;
                    }
                }
            }
        }
    }
    session.close(0, "GameStream video selected");
    Ok(())
}
