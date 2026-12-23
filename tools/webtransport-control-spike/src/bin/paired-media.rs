//! Observe the optional Hermes media mirror alongside the same GameStream launch.

#[path = "paired-media/failover.rs"]
mod failover;

#[path = "paired-media/opus_probe.rs"]
mod opus_probe;

#[path = "paired-media/udp_relay.rs"]
mod udp_relay;

use std::ffi::OsString;
use std::io::{self, Write};
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use hestia_core::nvhttp::NvHttpClient;
use hestia_core::nvhttp::launch::{BrowserMediaOffer, MediaMirrorRequest, WebTransportMediaOffer};
use hestia_core::stream::{
    AudioFormat, AudioSink, EncodedFrame, KeyframeRequester, SessionListener, StreamEvent, SubmitResult, VideoCodec,
    VideoFormat, VideoSink,
};
use hestia_core::{AudioLayout, CodecPreference, DeviceInfo, HestiaClient, StreamSettings, VideoRange};
use hestia_webtransport::browser_auth::PUBLIC_KEY_LEN;
use hestia_webtransport::browser_listener::BROWSER_CONTROL_PATH;
use hestia_webtransport::media::{
    AudioPlayout, OPUS_DATAGRAM, OpusReorderBuffer, VIDEO_DATAGRAM, VIDEO_REPAIR_DATAGRAM, VideoFrameAssembler,
    parse_opus_datagram,
};
use hestia_webtransport::native::KeyframeRequests;
use hestia_webtransport::{MediaTicket, attach_media, attach_media_with_video_repair};
use serde_json::json;
use tokio::sync::{Notify, oneshot};
use webtransport_control_spike::paired_endpoint::{Result, connect};

use failover::{Playback, Route};
use opus_probe::OpusProbe;
use udp_relay::{Mode as RelayMode, Relay};

const WIDTH: u32 = 1920;
const HEIGHT: u32 = 1080;
const FPS: u32 = 60;

const ATTACH_BUDGET: Duration = Duration::from_millis(750);
const FORMAT: VideoFormat = VideoFormat {
    codec: VideoCodec::H264,
    ten_bit: false,
    yuv444: false,
};

const GAP_BUCKET_LIMIT_MS: usize = 1_000;

struct SampleWindow {
    start: Instant,
    length: Duration,
}

impl SampleWindow {
    fn contains(&self, observed: Instant) -> bool {
        observed
            .checked_duration_since(self.start)
            .is_some_and(|elapsed| elapsed < self.length)
    }
}

struct Cadence {
    units: u64,
    bytes: u64,
    first: Option<Instant>,
    last: Option<Instant>,
    gaps: [u64; GAP_BUCKET_LIMIT_MS + 1],
    longest: Option<Duration>,
    gaps_ge_50_ms: u64,
    gaps_ge_100_ms: u64,
}

impl Default for Cadence {
    fn default() -> Self {
        Self {
            units: 0,
            bytes: 0,
            first: None,
            last: None,
            gaps: [0; GAP_BUCKET_LIMIT_MS + 1],
            longest: None,
            gaps_ge_50_ms: 0,
            gaps_ge_100_ms: 0,
        }
    }
}

impl Cadence {
    fn record(&mut self, bytes: usize, observed: Instant) {
        self.units += 1;
        self.bytes += bytes as u64;
        self.first.get_or_insert(observed);
        if let Some(last) = self.last.replace(observed) {
            let gap = observed.duration_since(last);
            let bucket = gap.as_nanos().div_ceil(1_000_000).min(GAP_BUCKET_LIMIT_MS as u128) as usize;
            self.gaps[bucket] += 1;
            self.longest = self.longest.max(Some(gap));
            self.gaps_ge_50_ms += u64::from(gap >= Duration::from_millis(50));
            self.gaps_ge_100_ms += u64::from(gap >= Duration::from_millis(100));
        }
    }

    fn percentile(&self, percentile: u64) -> Option<Duration> {
        let samples = self.units.saturating_sub(1);
        if samples == 0 {
            return None;
        }
        let rank = (samples * percentile).div_ceil(100);
        let mut total = 0;
        for (millis, count) in self.gaps.iter().enumerate() {
            total += count;
            if total >= rank {
                return Some(Duration::from_millis(millis as u64));
            }
        }
        None
    }

    fn print(&self, prefix: &str, steady: Option<(Instant, Instant)>) {
        let edges = steady.zip(self.first.zip(self.last));
        let lead = edges.map(|((start, _), (first, _))| first - start);
        let tail = edges.map(|((_, end), (_, last))| end.saturating_duration_since(last));
        println!("{prefix}_sample_units={}", self.units);
        println!("{prefix}_sample_bytes={}", self.bytes);
        println!("{prefix}_sample_start_to_first_ms={}", elapsed_ms(lead));
        println!("{prefix}_sample_last_to_end_ms={}", elapsed_ms(tail));
        println!("{prefix}_sample_gap_count={}", self.units.saturating_sub(1));
        for percentile in [50, 95, 99] {
            println!(
                "{prefix}_sample_gap_p{percentile}_ms={}",
                elapsed_ms(self.percentile(percentile))
            );
        }
        println!("{prefix}_sample_gap_max_ms={}", elapsed_ms(self.longest));
        println!("{prefix}_sample_gaps_ge_50_ms={}", self.gaps_ge_50_ms);
        println!("{prefix}_sample_gaps_ge_100_ms={}", self.gaps_ge_100_ms);
    }
}

#[derive(Default)]
struct TrackStats {
    first: Option<Duration>,
    units: u64,
    bytes: u64,
    cadence: Cadence,
}

#[derive(Default)]
struct Track(Mutex<TrackStats>);

impl Track {
    fn units(&self) -> u64 {
        self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).units
    }

    fn record(&self, bytes: usize, launch: Instant, window: &OnceLock<SampleWindow>) {
        self.record_at(bytes, Instant::now(), launch, window.get());
    }

    fn record_at(&self, bytes: usize, observed: Instant, launch: Instant, window: Option<&SampleWindow>) {
        let mut stats = self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        stats.first.get_or_insert_with(|| observed.duration_since(launch));
        stats.units += 1;
        stats.bytes += bytes as u64;
        if window.is_some_and(|window| window.contains(observed)) {
            stats.cadence.record(bytes, observed);
        }
    }

    fn print(&self, prefix: &str, steady: Option<(Instant, Instant)>) {
        let stats = self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        println!("{prefix}_first_ms={}", elapsed_ms(stats.first));
        println!("{prefix}_units={}", stats.units);
        println!("{prefix}_bytes={}", stats.bytes);
        stats.cadence.print(prefix, steady);
    }
}

fn elapsed_ms(duration: Option<Duration>) -> String {
    duration.map_or_else(
        || "unavailable".into(),
        |duration| format!("{:.3}", duration.as_secs_f64() * 1000.0),
    )
}

struct CountSink {
    stats: Arc<Track>,
    launch: Instant,
    stopped: Arc<AtomicBool>,
    window: Arc<OnceLock<SampleWindow>>,
}

impl CountSink {
    fn record(&self, bytes: usize) {
        if !self.stopped.load(Ordering::Relaxed) {
            self.stats.record(bytes, self.launch, &self.window);
        }
    }
}

struct VideoProbe {
    counter: CountSink,
    decoder: Option<Box<dyn VideoSink>>,
    playback: Option<Playback>,
}

impl VideoSink for VideoProbe {
    fn prepare_format(
        &mut self,
        format: VideoFormat,
        width: u32,
        height: u32,
        fps: u32,
        dolby: bool,
    ) -> std::result::Result<(), String> {
        self.decoder.as_mut().map_or(Ok(()), |decoder| {
            decoder.prepare_format(format, width, height, fps, dolby)
        })
    }

    fn setup(&mut self, format: VideoFormat, width: u32, height: u32, fps: u32) -> std::result::Result<(), String> {
        self.decoder
            .as_mut()
            .map_or(Ok(()), |decoder| decoder.setup(format, width, height, fps))
    }

    fn attach_keyframe_requester(&mut self, requester: KeyframeRequester) {
        if let Some(playback) = &self.playback {
            playback.set_keyframe_requester(requester);
        } else if let Some(decoder) = self.decoder.as_mut() {
            decoder.attach_keyframe_requester(requester);
        }
    }

    fn submit(&mut self, frame: EncodedFrame) -> SubmitResult {
        if self.counter.stopped.load(Ordering::Relaxed) {
            return SubmitResult::Ok;
        }
        self.counter.record(frame.data.len());
        if let Some(playback) = &self.playback {
            return playback.video(Route::GameStream, frame);
        }
        self.decoder
            .as_mut()
            .map_or(SubmitResult::Ok, |decoder| decoder.submit(frame))
    }

    fn cleanup(&mut self) {
        if let Some(decoder) = self.decoder.as_mut() {
            decoder.cleanup();
        }
    }
}

type DecodeReport = Box<dyn FnOnce(&str)>;

#[derive(Default)]
struct SoftwareDecode {
    sink: Option<Box<dyn VideoSink>>,
    report: Option<DecodeReport>,
}

impl SoftwareDecode {
    fn new(_mode: MediaMirrorRequest) -> Result<Self> {
        #[cfg(feature = "software-decode")]
        if _mode == MediaMirrorRequest::Native {
            use hestia_media::{Colorimetry, DecodedFrame, DecodingSink, software_h264::OpenH264Decoder};

            let decoder = OpenH264Decoder::new(Colorimetry::default())?;
            let sink = DecodingSink::new(Box::new(decoder), Box::new(|_: &DecodedFrame| {}));
            let stats = sink.stats();
            let report = move |prefix: &str| {
                println!("{prefix}_decoded_pictures={}", stats.decoded.load(Ordering::Relaxed));
                if let Some(codec) = stats.codec.summary() {
                    println!("{prefix}_codec_latency={codec}");
                }
                if let Some(conversion) = stats.frame_conversion.summary() {
                    println!("{prefix}_frame_conversion_latency={conversion}");
                }
                println!("{prefix}_decoder_errors={}", stats.errors.load(Ordering::Relaxed));
                println!("{prefix}_decoder_drops={}", stats.dropped.load(Ordering::Relaxed));
                println!(
                    "{prefix}_decoder_backlog_drops={}",
                    stats.dropped_backlog.load(Ordering::Relaxed)
                );
            };
            return Ok(Self {
                sink: Some(Box::new(sink)),
                report: Some(Box::new(report)),
            });
        }
        Ok(Self::default())
    }
}

struct AudioProbe {
    counter: CountSink,
    decoder: OpusProbe,
    playback: Option<Playback>,
}

impl AudioSink for AudioProbe {
    fn setup(&mut self, format: &AudioFormat) -> std::result::Result<(), String> {
        if self.playback.is_some() && *format != AudioFormat::stereo() {
            return Err("the failover probe requires matching stereo Opus on both routes".into());
        }
        self.decoder.setup(format)
    }

    fn submit(&mut self, opus: &[u8]) {
        if !opus.is_empty() && !self.counter.stopped.load(Ordering::Relaxed) {
            self.counter.record(opus.len());
            if let Some(playback) = &self.playback {
                playback.opus(Route::GameStream, opus);
            } else {
                self.decoder.record(opus);
            }
        }
    }
}

struct GameEvents(Mutex<Option<oneshot::Sender<()>>>);

impl SessionListener for GameEvents {
    fn on_event(&self, event: StreamEvent) {
        if matches!(event, StreamEvent::Terminated { .. })
            && let Some(done) = self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take()
        {
            let _ = done.send(());
        }
    }
}

#[derive(Default)]
struct Mirror {
    video: Track,
    opus: Track,
    attached: Option<Duration>,
    ended: bool,
    invalid: u64,
    recovery_windows: u64,
    repaired_fragments: u64,
    keyframe_requests: u64,
    opus_gaps: u64,
    video_source_us: Option<u64>,
    opus_source_us: Option<u64>,
    decoder: Option<Box<dyn VideoSink>>,
    decoder_keyframe_pending: Arc<Notify>,
    opus_decoder: OpusProbe,
    playback: Option<Playback>,
    relay: Option<udp_relay::Stats>,
    rebind_previous_inputs: Option<(u64, u64)>,
}

impl Mirror {
    fn print(&self, steady: Option<(Instant, Instant)>) {
        println!("webtransport_attach_ms={}", elapsed_ms(self.attached));
        println!("webtransport_closed_early={}", self.ended);
        println!("webtransport_invalid_datagrams={}", self.invalid);
        println!("webtransport_video_recovery_windows={}", self.recovery_windows);
        println!("webtransport_video_repaired_fragments={}", self.repaired_fragments);
        println!("webtransport_keyframe_requests={}", self.keyframe_requests);
        println!("webtransport_opus_gap_intervals={}", self.opus_gaps);
        if let Some(timestamp) = self.video_source_us {
            println!("webtransport_video_first_source_us={timestamp}");
        }
        if let Some(timestamp) = self.opus_source_us {
            println!("webtransport_opus_first_source_us={timestamp}");
        }
        self.video.print("webtransport_video", steady);
        self.opus.print("webtransport_opus", steady);
        if let Some(metrics) = self.opus_decoder.metrics() {
            metrics.print("webtransport_opus");
        }
        if let Some(relay) = &self.relay {
            relay.print();
        }
        if let Some((video, opus)) = self.rebind_previous_inputs {
            println!("rebind_previous_video_units={video}");
            println!("rebind_previous_opus_units={opus}");
            println!("rebind_new_path_video_units={}", self.video.units() - video);
            println!("rebind_new_path_opus_units={}", self.opus.units() - opus);
        }
    }

    fn record(
        &mut self,
        assembler: &mut VideoFrameAssembler,
        audio: &mut OpusReorderBuffer,
        datagram: &[u8],
        launch: Instant,
        window: &OnceLock<SampleWindow>,
    ) {
        match datagram.first() {
            Some(&VIDEO_DATAGRAM | &VIDEO_REPAIR_DATAGRAM) => match assembler.insert_recovering(datagram) {
                Ok(new_gap) => {
                    self.recovery_windows += u64::from(new_gap);
                    self.repaired_fragments = assembler.repaired_fragments();
                    while let Some(frame) = assembler.take_next_recovering(|bytes| {
                        hestia_core::stream::video::is_keyframe_bitstream(bytes, FORMAT.codec)
                    }) {
                        self.video_source_us.get_or_insert(frame.timestamp_us);
                        self.video.record(frame.bytes.len(), launch, window);
                        if self.decoder.is_some() || self.playback.is_some() {
                            let keyframe =
                                hestia_core::stream::video::is_keyframe_bitstream(&frame.bytes, FORMAT.codec);
                            let frame = EncodedFrame {
                                frame_number: frame.number,
                                keyframe,
                                data: frame.bytes,
                                received_at: Instant::now(),
                                idr_requested_at: None,
                                loss_detected_at: None,
                                host_latency: None,
                            };
                            let result = if let Some(playback) = &self.playback {
                                playback.video(Route::WebTransport, frame)
                            } else {
                                self.decoder
                                    .as_mut()
                                    .map_or(SubmitResult::Ok, |decoder| decoder.submit(frame))
                            };
                            if result == SubmitResult::NeedKeyframe {
                                self.decoder_keyframe_pending.notify_one();
                            }
                        }
                    }
                }
                Err(_) => self.invalid += 1,
            },
            Some(&OPUS_DATAGRAM) => {
                let inserted = parse_opus_datagram(datagram)
                    .and_then(|(sequence, timestamp, packet)| audio.insert(sequence, timestamp, packet));
                if inserted.is_err() {
                    self.invalid += 1;
                    return;
                }
                while let Some(interval) = audio.take_next() {
                    match interval {
                        AudioPlayout::Opus {
                            timestamp_us, packet, ..
                        } => {
                            self.opus_source_us.get_or_insert(timestamp_us);
                            self.opus.record(packet.len(), launch, window);
                            if let Some(playback) = &self.playback {
                                playback.opus(Route::WebTransport, &packet);
                            } else {
                                self.opus_decoder.record(&packet);
                            }
                        }
                        AudioPlayout::Gap { .. } => self.opus_gaps += 1,
                    }
                }
            }
            _ => self.invalid += 1,
        }
    }
}

async fn observe_mirror(
    client: NvHttpClient,
    offer: Option<WebTransportMediaOffer>,
    launch: Instant,
    window: Arc<OnceLock<SampleWindow>>,
    mut stop: oneshot::Receiver<()>,
    mut decoder: Option<Box<dyn VideoSink>>,
    playback: Option<Playback>,
    relay_mode: Option<RelayMode>,
    video_repair: bool,
) -> (&'static str, Mirror) {
    let mut stats = Mirror {
        opus_decoder: OpusProbe::new(decoder.is_some()),
        playback,
        ..Mirror::default()
    };
    let Some(offer) = offer else {
        return ("no offer", stats);
    };
    let relay = if let Some(mode) = relay_mode
        && let Some(playback) = &stats.playback
    {
        match Relay::start(offer.endpoint, playback.mirror_ready(), mode).await {
            Ok(relay) => Some(relay),
            Err(error) => {
                eprintln!("WebTransport test relay: {error}");
                return ("test relay setup failed", stats);
            }
        }
    } else {
        None
    };
    let endpoint = relay.as_ref().map_or(offer.endpoint, Relay::endpoint);
    let attach = async {
        let session = connect(&client, endpoint).await?;
        let ticket = MediaTicket::from_bytes(offer.ticket);
        let accepted = if video_repair {
            attach_media_with_video_repair(&session, ticket).await?
        } else {
            attach_media(&session, ticket).await?
        };
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(accepted.then_some(session))
    };
    let session = tokio::select! {
        biased;
        _ = &mut stop => return ("observation ended during attach", stats),
        result = tokio::time::timeout(ATTACH_BUDGET, attach) => match result {
            Ok(Ok(Some(session))) => session,
            Ok(Ok(None)) => return ("denied", stats),
            Ok(Err(_)) => return ("unavailable", stats),
            Err(_) => return ("attach timeout", stats),
        },
    };
    stats.attached = Some(launch.elapsed());
    if let Some(decoder) = decoder.as_mut() {
        let pending = stats.decoder_keyframe_pending.clone();
        decoder.attach_keyframe_requester(KeyframeRequester::new(move || pending.notify_one()));
        if let Err(error) = decoder.setup(FORMAT, WIDTH, HEIGHT, FPS) {
            eprintln!("WebTransport decoder setup: {error}");
            return ("decoder setup failed", stats);
        }
    }
    stats.decoder = decoder;
    if let Err(error) = stats.opus_decoder.setup(&AudioFormat::stereo()) {
        eprintln!("WebTransport Opus decoder setup: {error}");
        return ("decoder setup failed", stats);
    }
    let mut assembler = VideoFrameAssembler::waiting_for_keyframe();
    let mut audio = OpusReorderBuffer::for_live_stream();
    let mut keyframes = KeyframeRequests::after_attach();
    let decoder_feedback = stats.decoder_keyframe_pending.clone();
    let mut decoder_needs_keyframe = false;
    loop {
        keyframes.set_needed(decoder_needs_keyframe || assembler.needs_keyframe());
        tokio::select! {
            biased;
            _ = &mut stop => break,
            sent = keyframes.advance(&session) => {
                if sent {
                    decoder_needs_keyframe = false;
                    stats.keyframe_requests += 1;
                }
            }
            _ = decoder_feedback.notified() => decoder_needs_keyframe = true,
            data = session.recv_datagram() => match data {
                Ok(datagram) => {
                    if stats.rebind_previous_inputs.is_none() && relay.as_ref().is_some_and(Relay::has_rebound) {
                        stats.rebind_previous_inputs = Some((stats.video.units(), stats.opus.units()));
                    }
                    stats.record(&mut assembler, &mut audio, &datagram, launch, &window);
                }
                Err(_) => {
                    stats.ended = true;
                    break;
                }
            },
        }
    }
    drop(keyframes);
    if let Some(mut decoder) = stats.decoder.take() {
        decoder.cleanup();
    }
    session.close(0, "media probe complete");
    if let Some(relay) = relay {
        match relay.finish().await {
            Ok(result) => stats.relay = Some(result),
            Err(error) => {
                eprintln!("WebTransport test relay: {error}");
                return ("test relay failed", stats);
            }
        }
    }
    ("attached", stats)
}

type ProbeOptions = (
    u64,
    MediaMirrorRequest,
    Option<NonZeroU32>,
    bool,
    Option<RelayMode>,
    bool,
);

fn parse_probe_options(args: impl Iterator<Item = OsString>) -> Result<ProbeOptions> {
    let mut args = args.peekable();
    let seconds = match args.next_if(|arg| !arg.as_encoded_bytes().starts_with(b"--")) {
        Some(arg) => arg.to_str().ok_or("invalid observation length")?.parse::<u64>()?,
        None => 5,
    };
    if seconds == 0 {
        return Err("provide a positive observation length".into());
    }

    let mut mirror = MediaMirrorRequest::Native;
    let mut bitrate = None;
    let mut failover = false;
    let mut relay_mode = None;
    let mut video_repair = true;
    while let Some(option) = args.next() {
        match option.to_str() {
            Some("--failover") if !failover => failover = true,
            Some("--no-video-repair") if video_repair => video_repair = false,
            Some("--rebind-webtransport") if relay_mode.is_none() => relay_mode = Some(RelayMode::Rebind),
            Some("--interrupt-webtransport-ms") if relay_mode.is_none() => {
                let value = args.next().ok_or("missing WebTransport interruption duration")?;
                let milliseconds: NonZeroU32 = value
                    .to_str()
                    .ok_or("invalid WebTransport interruption duration")?
                    .parse()?;
                relay_mode = Some(RelayMode::Interrupt(Duration::from_millis(milliseconds.get().into())));
            }
            Some("--bitrate-kbps") if bitrate.is_none() => {
                let value = args.next().ok_or("missing bitrate in kbps")?;
                bitrate = Some(value.to_str().ok_or("invalid bitrate in kbps")?.parse()?);
            }
            Some("--browser" | "--browser-gamepad") if mirror == MediaMirrorRequest::Native => {
                let key = args.next().ok_or("missing browser public key")?;
                let key = key.to_str().ok_or("invalid browser public key")?;
                let key: [u8; PUBLIC_KEY_LEN] = hestia_crypto::hex::decode(key)
                    .and_then(|value| value.try_into().ok())
                    .filter(|value: &[u8; PUBLIC_KEY_LEN]| value[0] == 4)
                    .ok_or("expected an uncompressed P-256 browser public key in hex")?;
                mirror = if option == "--browser-gamepad" {
                    MediaMirrorRequest::BrowserGamepad(key)
                } else {
                    MediaMirrorRequest::Browser(key)
                };
            }
            _ => return Err(format!("unexpected or repeated option {}", option.to_string_lossy()).into()),
        }
    }
    if failover && mirror != MediaMirrorRequest::Native {
        return Err("--failover requires the native media probe".into());
    }
    if relay_mode.is_some() && !failover {
        return Err("WebTransport relay options require --failover".into());
    }
    if !video_repair && mirror != MediaMirrorRequest::Native {
        return Err("--no-video-repair requires the native media probe".into());
    }
    Ok((seconds, mirror, bitrate, failover, relay_mode, video_repair))
}

fn write_browser_offer(mut output: impl Write, offer: Option<&BrowserMediaOffer>) -> io::Result<()> {
    let offer = offer.map(|offer| {
        let mut json = json!({
            "endpoint": format!("https://{}{BROWSER_CONTROL_PATH}", offer.media.endpoint),
            "certificate_sha256": hestia_crypto::hex::encode(&offer.certificate_sha256),
            "ticket": hestia_crypto::hex::encode(&offer.media.ticket),
        });
        if let Some(url) = &offer.websocket_url {
            json["websocket_url"] = json!(url.as_str());
        }
        json
    });
    writeln!(output, "{}", json!({ "browser_offer": offer }))?;
    output.flush()
}

fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let (Some(data_dir), Some(host_id), Some(app_id)) = (args.next(), args.next(), args.next()) else {
        return Err(
            "usage: paired-media HESTIA_DATA_DIR HOST_ID APP_ID [SECONDS] [--bitrate-kbps KBPS] [--no-video-repair] [--failover [--interrupt-webtransport-ms MS | --rebind-webtransport]] [--browser|--browser-gamepad PUBLIC_KEY_HEX]"
                .into(),
        );
    };
    let (seconds, mirror, bitrate, failover, relay_mode, video_repair) = parse_probe_options(args)?;
    if failover && !cfg!(feature = "software-decode") {
        return Err("--failover requires a build with the software-decode feature".into());
    }
    let mut game_decode = SoftwareDecode::new(mirror)?;
    let mirror_decode = if failover {
        SoftwareDecode::default()
    } else {
        SoftwareDecode::new(mirror)?
    };
    let data_dir = PathBuf::from(data_dir);
    if !data_dir.join("identity.json").is_file() {
        return Err("Hestia data directory has no existing paired-client identity".into());
    }
    let host_id = host_id.to_str().ok_or("host ID must be UTF-8")?;
    let app_id = app_id.to_str().ok_or("app ID must be numeric")?.parse()?;
    let client = HestiaClient::open(data_dir)?;
    let mut settings = StreamSettings {
        width: WIDTH,
        height: HEIGHT,
        fps: FPS,
        codec: CodecPreference::H264,
        audio: AudioLayout::Stereo,
        video_range: VideoRange::Sdr,
        ..client.settings()
    };
    if let Some(bitrate) = bitrate {
        settings.bitrate_kbps = bitrate.get();
    }
    let requested_bitrate_kbps = settings.bitrate_kbps;
    let launch = Instant::now();
    let device = DeviceInfo::default();
    let launched = match mirror {
        MediaMirrorRequest::Browser(key) => {
            client.launch_with_browser_media_mirror(host_id, app_id, &device, settings, key)?
        }
        MediaMirrorRequest::BrowserGamepad(key) => {
            client.launch_with_browser_gamepad_mirror(host_id, app_id, &device, settings, key)?
        }
        _ => client.launch_with_media_mirror(host_id, app_id, &device, settings)?,
    };
    let launch_ready = launch.elapsed();
    let host = client.stream_host(&launched);
    let config = launched.stream_config(&[FORMAT])?;
    let browser_status = if matches!(
        mirror,
        MediaMirrorRequest::Browser(_) | MediaMirrorRequest::BrowserGamepad(_)
    ) {
        let offer = launched.response.browser_media.as_ref();
        write_browser_offer(io::stdout().lock(), offer)?;
        Some(if offer.is_some() {
            "browser offer issued"
        } else {
            "no browser offer"
        })
    } else {
        None
    };
    if mirror == MediaMirrorRequest::Native {
        println!("webtransport_video_repair_requested={video_repair}");
    }
    println!("launch_ready_ms={}", elapsed_ms(Some(launch_ready)));
    println!("launch_resumed={}", launched.response.resumed);
    println!("requested_bitrate_kbps={requested_bitrate_kbps}");
    println!("stream_bitrate_kbps={}", config.bitrate_kbps);
    let control = client.nvhttp(&launched.host);
    let offer = launched.response.webtransport_media;
    if relay_mode.is_some() && !offer.as_ref().is_some_and(|offer| offer.endpoint.ip().is_loopback()) {
        return Err("WebTransport relay options require a loopback WebTransport offer".into());
    }
    let playback = if failover {
        let decoder = game_decode.sink.take().ok_or("no native software decoder")?;
        Some(Playback::new(decoder, offer.is_some())?)
    } else {
        None
    };
    let video = Arc::new(Track::default());
    let opus = Arc::new(Track::default());
    let stopped = Arc::new(AtomicBool::new(false));
    let window = Arc::new(OnceLock::new());
    let video_sink = VideoProbe {
        counter: CountSink {
            stats: video.clone(),
            launch,
            stopped: stopped.clone(),
            window: window.clone(),
        },
        decoder: game_decode.sink,
        playback: playback.clone(),
    };
    let opus_decoder = OpusProbe::new(video_sink.decoder.is_some());
    let opus_metrics = opus_decoder.metrics();
    let audio_sink = AudioProbe {
        counter: CountSink {
            stats: opus.clone(),
            launch,
            stopped: stopped.clone(),
            window: window.clone(),
        },
        decoder: opus_decoder,
        playback: playback.clone(),
    };

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let sampled_from = Instant::now();
            let (stop, stopping) = oneshot::channel();
            let mirror = browser_status.is_none().then(|| {
                let window = window.clone();
                let playback = playback.clone();
                tokio::spawn(async move {
                    let report = observe_mirror(
                        control,
                        offer,
                        launch,
                        window,
                        stopping,
                        mirror_decode.sink,
                        playback.clone(),
                        relay_mode,
                        video_repair,
                    )
                    .await;
                    if let Some(playback) = playback {
                        playback.mirror_ended();
                    }
                    report
                })
            });
            let (terminated, ended) = oneshot::channel();
            let game = tokio::task::spawn_blocking(move || {
                host.connect(
                    config,
                    Box::new(video_sink),
                    Box::new(audio_sink),
                    Arc::new(GameEvents(Mutex::new(Some(terminated)))),
                )
            })
            .await
            .map_err(|error| -> Box<dyn std::error::Error + Send + Sync> { error.into() })
            .and_then(|result| result.map_err(Into::into));
            let game_ready = game.as_ref().ok().map(|_| launch.elapsed());
            let game_ended_early = if game_ready.is_some() {
                let window = window.get_or_init(|| SampleWindow {
                    start: Instant::now(),
                    length: Duration::from_secs(seconds),
                });
                tokio::time::timeout(window.length, ended).await.is_ok()
            } else {
                false
            };
            let sampled_until = Instant::now();
            stopped.store(true, Ordering::Relaxed);
            let _ = stop.send(());
            println!(
                "observation_window_ms={}",
                elapsed_ms(Some(sampled_until - sampled_from))
            );
            let steady = window.get().map(|window| {
                let duration = (sampled_until - window.start).min(window.length);
                (window.start, window.start + duration)
            });
            println!(
                "steady_window_ms={}",
                elapsed_ms(steady.map(|(start, end)| end - start))
            );
            if let Some(mirror) = mirror {
                let (status, stats) = mirror.await?;
                println!("webtransport_status={status}");
                stats.print(steady);
            } else if let Some(status) = browser_status {
                println!("webtransport_status={status}");
            }
            println!("gamestream_rtsp_ready_ms={}", elapsed_ms(game_ready));
            println!("gamestream_closed_early={game_ended_early}");
            video.print("gamestream_video", steady);
            opus.print("gamestream_opus", steady);
            let game = game?;
            tokio::task::spawn_blocking(move || game.stop()).await?;
            if let Some(metrics) = opus_metrics {
                metrics.print("gamestream_opus");
            }
            if let Some(playback) = &playback {
                playback.finish();
            }
            if let Some(report) = game_decode.report {
                report(if failover { "playback_video" } else { "gamestream_video" });
            }
            if let Some(report) = mirror_decode.report {
                report("webtransport_video");
            }
            Ok(())
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_probe_accepts_an_enrolled_key_with_or_without_a_duration() {
        let key = format!("04{}", "12".repeat(64));
        let sample = |values: &[&str]| parse_probe_options(values.iter().map(OsString::from));
        assert_eq!(
            sample(&[]).unwrap(),
            (5, MediaMirrorRequest::Native, None, false, None, true)
        );
        assert_eq!(
            sample(&["7"]).unwrap(),
            (7, MediaMirrorRequest::Native, None, false, None, true)
        );
        let mut expected = [0x12; PUBLIC_KEY_LEN];
        expected[0] = 4;
        assert_eq!(
            sample(&["--browser", &key]).unwrap(),
            (5, MediaMirrorRequest::Browser(expected), None, false, None, true)
        );
        assert_eq!(
            sample(&["7", "--browser", &key]).unwrap(),
            (7, MediaMirrorRequest::Browser(expected), None, false, None, true)
        );
        assert_eq!(
            sample(&["--browser-gamepad", &key]).unwrap(),
            (5, MediaMirrorRequest::BrowserGamepad(expected), None, false, None, true)
        );
        assert!(sample(&["--browser"]).is_err());
        assert!(sample(&["--browser", "04"]).is_err());
        assert!(sample(&["--browser", &"12".repeat(65)]).is_err());
        assert!(sample(&["0", "--browser", &key]).is_err());
        assert!(sample(&["7", "--browser", &key, "extra"]).is_err());
        assert!(sample(&["--browser", &key, "--browser-gamepad", &key]).is_err());
    }

    #[test]
    fn bitrate_can_be_selected_with_native_and_browser_launches() {
        let key = format!("04{}", "12".repeat(64));
        let parse = |values: &[&str]| parse_probe_options(values.iter().map(OsString::from));
        assert_eq!(
            parse(&["--bitrate-kbps", "6000"]).unwrap(),
            (5, MediaMirrorRequest::Native, NonZeroU32::new(6000), false, None, true)
        );
        let mut browser = [0x12; PUBLIC_KEY_LEN];
        browser[0] = 4;
        assert_eq!(
            parse(&["15", "--bitrate-kbps", "16000", "--browser", &key]).unwrap(),
            (
                15,
                MediaMirrorRequest::Browser(browser),
                NonZeroU32::new(16000),
                false,
                None,
                true
            )
        );
        assert!(parse(&["--bitrate-kbps", "0"]).is_err());
        assert!(parse(&["--bitrate-kbps", "-1"]).is_err());
        assert!(parse(&["--bitrate-kbps"]).is_err());
        assert!(parse(&["--bitrate-kbps", "6000", "--bitrate-kbps", "16000"]).is_err());
    }

    #[test]
    fn failover_is_opt_in_and_only_available_for_the_native_probe() {
        let parse = |values: &[&str]| parse_probe_options(values.iter().map(OsString::from));
        let key = format!("04{}", "12".repeat(64));
        assert_eq!(
            parse(&["--failover"]).unwrap(),
            (5, MediaMirrorRequest::Native, None, true, None, true)
        );
        assert!(parse(&["--failover", "--failover"]).is_err());
        assert!(parse(&["--failover", "--browser", &key]).is_err());
        assert!(parse(&["--browser", &key, "--failover"]).is_err());
    }

    #[test]
    fn original_video_claim_is_available_only_for_native_comparisons() {
        let parse = |options: &[&str]| parse_probe_options(options.iter().map(OsString::from));
        let key = format!("04{}", "12".repeat(64));
        assert_eq!(
            parse(&["--no-video-repair"]).unwrap(),
            (5, MediaMirrorRequest::Native, None, false, None, false)
        );
        assert!(parse(&["--no-video-repair", "--no-video-repair"]).is_err());
        assert!(parse(&["--no-video-repair", "--browser", &key]).is_err());
        assert!(parse(&["--browser-gamepad", &key, "--no-video-repair"]).is_err());
    }

    #[test]
    fn rebind_requires_failover_and_excludes_interruption() {
        let parse = |options: &[&str]| parse_probe_options(options.iter().map(OsString::from));
        assert_eq!(
            parse(&["--failover", "--rebind-webtransport"]).unwrap(),
            (5, MediaMirrorRequest::Native, None, true, Some(RelayMode::Rebind), true)
        );
        assert!(parse(&["--rebind-webtransport"]).is_err());
        assert!(
            parse(&[
                "--failover",
                "--rebind-webtransport",
                "--interrupt-webtransport-ms",
                "500"
            ])
            .is_err()
        );
        assert!(
            parse(&[
                "--failover",
                "--interrupt-webtransport-ms",
                "500",
                "--rebind-webtransport"
            ])
            .is_err()
        );
    }

    #[test]
    fn interruption_requires_failover_and_a_positive_duration() {
        let parse = |options: &[&str]| parse_probe_options(options.iter().map(OsString::from));
        assert_eq!(
            parse(&["--failover", "--interrupt-webtransport-ms", "350"]).unwrap(),
            (
                5,
                MediaMirrorRequest::Native,
                None,
                true,
                Some(RelayMode::Interrupt(Duration::from_millis(350))),
                true
            )
        );
        assert!(parse(&["--interrupt-webtransport-ms", "350"]).is_err());
        assert!(parse(&["--failover", "--interrupt-webtransport-ms", "0"]).is_err());
        assert!(parse(&["--failover", "--interrupt-webtransport-ms"]).is_err());
        assert!(
            parse(&[
                "--failover",
                "--interrupt-webtransport-ms",
                "350",
                "--interrupt-webtransport-ms",
                "500"
            ])
            .is_err()
        );
    }

    #[test]
    fn browser_handoff_keeps_the_pinned_address_and_serializes_an_absent_offer() {
        let mut output = Vec::new();
        write_browser_offer(&mut output, None).unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&output).unwrap(),
            json!({"browser_offer": null})
        );
        output.clear();
        let offer = BrowserMediaOffer {
            media: WebTransportMediaOffer {
                endpoint: "[2001:db8::1]:47990".parse().unwrap(),
                ticket: [0xab; 16],
            },
            certificate_sha256: [0x34; 32],
            websocket_url: None,
        };
        write_browser_offer(&mut output, Some(&offer)).unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&output).unwrap(),
            json!({"browser_offer": {
                "endpoint": "https://[2001:db8::1]:47990/hestia/browser/control",
                "certificate_sha256": "34".repeat(32),
                "ticket": "ab".repeat(16)
            }})
        );

        let offer = BrowserMediaOffer {
            websocket_url: "wss://fallback.example:8443/hestia/browser/control".parse().ok(),
            ..offer
        };
        output.clear();
        write_browser_offer(&mut output, Some(&offer)).unwrap();
        let record: serde_json::Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(
            record["browser_offer"]["websocket_url"],
            "wss://fallback.example:8443/hestia/browser/control"
        );
    }

    #[test]
    fn cadence_uses_only_the_shared_sampling_window() {
        let launch = Instant::now();
        let window = SampleWindow {
            start: launch + Duration::from_millis(100),
            length: Duration::from_millis(300),
        };
        let track = Track::default();
        for millis in [20, 99, 100, 116, 166, 266, 400, 410] {
            track.record_at(10, launch + Duration::from_millis(millis), launch, Some(&window));
        }
        let stats = track.0.lock().unwrap();
        assert_eq!(stats.first, Some(Duration::from_millis(20)));
        assert_eq!(stats.units, 8);
        assert_eq!(stats.bytes, 80);
        assert_eq!(stats.cadence.units, 4);
        assert_eq!(stats.cadence.bytes, 40);
        assert_eq!(stats.cadence.first, Some(window.start));
        assert_eq!(stats.cadence.last, Some(launch + Duration::from_millis(266)));
        assert_eq!(stats.cadence.percentile(50), Some(Duration::from_millis(50)));
        assert_eq!(stats.cadence.percentile(95), Some(Duration::from_millis(100)));
        assert_eq!(stats.cadence.gaps_ge_50_ms, 2);
        assert_eq!(stats.cadence.gaps_ge_100_ms, 1);
    }

    #[test]
    fn native_mirror_counts_video_from_the_first_keyframe_and_reorders_opus() {
        use hestia_webtransport::media::{frame_datagrams, opus_datagram};

        let mut mirror = Mirror::default();
        let mut video = VideoFrameAssembler::waiting_for_keyframe();
        let mut opus = OpusReorderBuffer::for_live_stream();
        let launch = Instant::now();
        let window = OnceLock::new();
        for (sequence, nal) in [(10, 0x41), (11, 0x65), (12, 0x41)] {
            let frame = [0, 0, 1, nal, 1];
            let packets = frame_datagrams(sequence, u64::from(sequence) * 1_000, &frame).unwrap();
            for packet in packets {
                mirror.record(&mut video, &mut opus, &packet, launch, &window);
            }
        }
        assert_eq!(mirror.video.0.lock().unwrap().units, 2);
        assert_eq!(mirror.video_source_us, Some(11_000));

        for sequence in [40, 40, 42, 41, 44, 45, 46] {
            let packet = opus_datagram(sequence, u64::from(sequence) * 1_000, &[1]).unwrap();
            mirror.record(&mut video, &mut opus, &packet, launch, &window);
        }
        assert_eq!(mirror.opus.0.lock().unwrap().units, 6);
        assert_eq!(mirror.opus_source_us, Some(40_000));
        assert_eq!(mirror.opus_gaps, 1);
        assert_eq!(mirror.invalid, 0);
    }

    #[test]
    fn cadence_handles_empty_samples_and_retains_the_exact_longest_gap() {
        let mut stats = Cadence::default();
        assert_eq!(stats.percentile(95), None);
        let start = Instant::now();
        stats.record(3, start);
        assert_eq!(stats.percentile(95), None);
        let longest = Duration::from_micros(1_510_500);
        stats.record(7, start + longest);
        assert_eq!(stats.percentile(95), Some(Duration::from_secs(1)));
        assert_eq!(stats.longest, Some(longest));
        assert_eq!(stats.gaps_ge_100_ms, 1);
    }
}
