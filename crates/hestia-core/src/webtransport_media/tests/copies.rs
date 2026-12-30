//! A host that pauses its GameStream copy when the player asks for it.

use super::*;
use crate::stream::sink::PausedTracks;

/// How long a control message takes.
const CONTROL_DELAY: Duration = Duration::from_millis(10);

/// What the links of both routes do for a while.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Links {
    web: Link,
    game: bool,
    /// The host's sound reaches WebTransport.
    web_opus: bool,
}

const UP: Links = Links {
    web: OPEN,
    game: true,
    web_opus: true,
};
const WEB_DOWN: Links = Links {
    web: Link::Blocked,
    ..UP
};
const BOTH_DOWN: Links = Links {
    game: false,
    ..WEB_DOWN
};

struct Host {
    mirror: Mirror,
    recorder: Recorder,
    asked: Arc<Mutex<Vec<(Instant, PausedTracks)>>>,
    started: Instant,
    /// Pause messages applied so far.
    applied: usize,
    paused: PausedTracks,
    /// GameStream waits for a keyframe: after a pause at the host, or after a
    /// loss at the client.
    held: bool,
    broken: bool,
    fps: u32,
    sound: bool,
    packet: u32,
    picture: u32,
    keyframes: Vec<u32>,
    game_pictures: Vec<u32>,
    game_opus: u32,
}

impl Host {
    async fn start(longest_gap: Option<Duration>, fps: u32, sound: bool) -> Self {
        let recorder = Recorder::default();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let messages = asked.clone();
        let pause = MediaPause::new(move |tracks| lock(&messages).push((Instant::now(), tracks)));
        let mirror = start_mirror_of(
            H264,
            OPEN,
            Box::new(recorder.clone()),
            Box::new(recorder.clone()),
            Some((longest_gap, pause)),
        )
        .await;
        Self {
            mirror,
            recorder,
            asked,
            started: Instant::now(),
            applied: 0,
            paused: PausedTracks::default(),
            held: false,
            broken: false,
            fps,
            sound,
            packet: 0,
            picture: 0,
            keyframes: Vec::new(),
            game_pictures: Vec::new(),
            game_opus: 0,
        }
    }

    /// The host sends for `time` over these links.
    async fn run(&mut self, time: Duration, links: Links) {
        *lock(&self.mirror.link) = links.web;
        let end = Instant::now() + time;
        while Instant::now() < end {
            let due = self.started + Duration::from_millis(5) * self.packet;
            tokio::time::sleep_until(due.into()).await;
            self.tick(links);
        }
    }

    fn tick(&mut self, links: Links) {
        let packet = self.packet;
        self.packet += 1;
        let now = Instant::now();
        let timestamp = u64::from(packet) * 5_000;
        let opus = [&[0xfc; 60], &packet.to_be_bytes()[..]].concat();
        let mut closed = false;
        if self.sound && links.web_opus {
            closed = self.mirror.source.try_opus(packet, timestamp, opus.clone()) == Err(EnqueueError::Closed);
        }

        if links.game {
            let asked = lock(&self.asked);
            for &(at, tracks) in &asked[self.applied..] {
                if at + CONTROL_DELAY > now {
                    break;
                }
                self.applied += 1;
                self.mirror.keyframe |= self.paused.video && !tracks.video;
                self.paused = tracks;
            }
        }
        if closed && self.paused != PausedTracks::default() {
            self.mirror.keyframe |= self.paused.video;
            self.paused = PausedTracks::default();
        }
        if self.sound && links.game && !self.paused.audio {
            self.game_opus += 1;
            self.mirror.audio.submit(&opus);
        }

        if u64::from(packet) * u64::from(self.fps) / 200 < u64::from(self.picture) {
            return;
        }
        let number = self.picture;
        self.picture += 1;
        let keyframe = std::mem::take(&mut self.mirror.keyframe) | self.mirror.source.take_keyframe_request();
        if keyframe {
            self.keyframes.push(number);
        }
        let mut data = nal_header(VideoCodec::H264, keyframe);
        data.resize(if keyframe { 60_000 } else { 20_000 }, 1);
        data.extend(number.to_be_bytes());
        let _ = self.mirror.source.try_video(number, timestamp, data.clone());

        self.held = (self.held || self.paused.video) && (self.paused.video || !keyframe);
        if self.held {
            return;
        }
        self.game_pictures.push(number);
        self.broken |= !links.game;
        if !links.game {
            return;
        }
        if self.broken && !keyframe {
            // As GameStream's receiver does while the other route plays.
            let played = lock(&self.mirror.playback.video).mirror.last_picture();
            self.mirror.keyframe |= played.is_none_or(|at| at.elapsed() >= Duration::from_millis(250));
            return;
        }
        self.broken = false;
        let answer = self.mirror.video.submit(EncodedFrame {
            // GameStream numbers the same pictures from 1.
            frame_number: number + 1,
            keyframe,
            data: data.into(),
            received_at: now,
            idr_requested_at: None,
            loss_detected_at: None,
            host_latency: None,
            host_time: None,
        });
        self.mirror.keyframe |= matches!(answer, SubmitResult::NeedKeyframe(_));
    }

    async fn until_paused(&mut self) {
        for _ in 0..200 {
            self.run(Duration::from_millis(50), UP).await;
            if self.paused.video && (self.paused.audio || !self.sound) {
                return;
            }
        }
        panic!("never paused: {:?}", self.asked());
    }

    fn asked(&self) -> Vec<(Duration, PausedTracks)> {
        lock(&self.asked)
            .iter()
            .map(|&(at, tracks)| (at - self.started, tracks))
            .collect()
    }

    /// The longest time without a new picture and without sound since `from`.
    fn gaps(&self, from: Instant) -> (Duration, Duration) {
        let played = lock(&self.recorder.0);
        let longest = |times: &[(u32, Instant)]| {
            let times: Vec<_> = times.iter().map(|played| played.1).filter(|&at| at >= from).collect();
            let all = [from].into_iter().chain(times).chain([Instant::now()]);
            let all: Vec<_> = all.collect();
            all.windows(2).map(|pair| pair[1] - pair[0]).max().unwrap()
        };
        (longest(&played.pictures), longest(&played.opus))
    }

    fn assert_in_order(&self) {
        let pictures: Vec<_> = lock(&self.recorder.0)
            .pictures
            .iter()
            .map(|picture| picture.0)
            .collect();
        assert!(pictures.is_sorted_by(|a, b| a < b), "{pictures:?}");
    }

    fn playing(&self) -> (Route, bool) {
        (
            self.mirror.playback.status().playing,
            self.mirror.audio_uses_game_stream(),
        )
    }
}

const GAP: Duration = Duration::from_millis(84);
const S: Duration = Duration::from_secs(1);
const ON_WEBTRANSPORT: (Route, bool) = (Route::WebTransport, false);
const ON_GAMESTREAM: (Route, bool) = (Route::GameStream, true);

#[tokio::test]
async fn the_gamestream_copy_stops_while_webtransport_plays() {
    let mut host = Host::start(Some(GAP), 60, true).await;
    host.until_paused().await;
    let (pictures, opus, from) = (host.game_pictures.len(), host.game_opus, Instant::now());
    host.run(4 * S, UP).await;
    assert_eq!((host.game_pictures.len(), host.game_opus), (pictures, opus));
    assert_eq!(host.playing(), ON_WEBTRANSPORT);
    assert!(host.asked().len() <= 2, "{:?}", host.asked());
    let (video, sound) = host.gaps(from);
    assert!(
        video < Duration::from_millis(80) && sound < Duration::from_millis(80),
        "{video:?} {sound:?}"
    );
    let played: Vec<_> = lock(&host.recorder.0)
        .pictures
        .iter()
        .map(|picture| picture.0)
        .collect();
    assert!(played.iter().copied().eq(0..played.len() as u32), "{played:?}");
    // Whatever ends the player, the host sends both tracks again.
    host.mirror.playback.stop();
    assert_eq!(host.asked().last().unwrap().1, PausedTracks::default());
}

#[tokio::test]
async fn a_host_that_cannot_pause_is_not_asked_to() {
    let mut host = Host::start(None, 60, true).await;
    host.run(5 * S, UP).await;
    assert_eq!(host.playing(), ON_WEBTRANSPORT);
    assert_eq!(host.asked(), []);
}

#[tokio::test]
async fn surround_sound_is_not_paused() {
    let mut host = Host::start(Some(GAP), 60, true).await;
    let surround = AudioFormat {
        channels: 6,
        streams: 4,
        coupled_streams: 2,
        ..AudioFormat::stereo()
    };
    host.mirror.audio.setup(&surround).unwrap();
    host.run(5 * S, UP).await;
    assert_eq!(
        host.paused,
        PausedTracks {
            video: true,
            audio: false
        }
    );
    assert_eq!(host.playing(), (Route::WebTransport, true));
}

#[tokio::test]
async fn gamestream_comes_back_when_webtransport_goes_silent() {
    let mut host = Host::start(Some(GAP), 60, true).await;
    host.until_paused().await;
    let (from, keyframes) = (Instant::now(), host.keyframes.len());
    host.run(3 * S, WEB_DOWN).await;
    let (video, sound) = host.gaps(from);
    println!("picture gap {video:?}, sound gap {sound:?}, asked {:?}", host.asked());
    assert_eq!(host.playing(), ON_GAMESTREAM);
    assert!(video < Duration::from_millis(600), "{video:?}");
    assert!(sound < Duration::from_millis(300), "{sound:?}");
    println!("{} keyframes", host.keyframes.len() - keyframes);
    host.assert_in_order();
}

#[tokio::test]
async fn webtransport_plays_on_after_a_short_outage() {
    let mut host = Host::start(Some(GAP), 60, true).await;
    for outage in [200, 400] {
        host.until_paused().await;
        let from = Instant::now();
        host.run(Duration::from_millis(outage), BOTH_DOWN).await;
        host.run(3 * S, UP).await;
        let (video, sound) = host.gaps(from);
        println!(
            "{outage} ms: picture gap {video:?}, sound gap {sound:?}, {:?}",
            host.mirror.playback.status()
        );
        let limit = Duration::from_millis(outage + 100);
        assert!(video < limit && sound < limit, "{outage} ms: {video:?} {sound:?}");
        // GameStream may have filled in for a second.
        assert_eq!(host.playing().0, Route::WebTransport);
    }
    host.assert_in_order();
}

#[tokio::test]
async fn sound_alone_goes_to_gamestream_and_back() {
    let mut host = Host::start(Some(GAP), 60, true).await;
    host.until_paused().await;
    let from = Instant::now();
    host.run(4 * S, Links { web_opus: false, ..UP }).await;
    let (video, sound) = host.gaps(from);
    println!("picture gap {video:?}, sound gap {sound:?}, asked {:?}", host.asked());
    assert_eq!(host.playing(), (Route::WebTransport, true));
    assert!(sound < Duration::from_millis(300), "{sound:?}");
    assert!(video < Duration::from_millis(80), "{video:?}");
    assert_eq!(
        host.paused,
        PausedTracks {
            video: true,
            audio: false
        }
    );
    // Only what plays from WebTransport is paused.
    host.until_paused().await;
    assert_eq!(host.playing(), ON_WEBTRANSPORT);
}

#[tokio::test]
async fn a_link_that_keeps_losing_pictures_is_left() {
    let mut host = Host::start(Some(GAP), 60, true).await;
    host.until_paused().await;
    let lossy = Links {
        web: Link::Lossy(20),
        ..UP
    };
    host.run(10 * S, lossy).await;
    println!("asked {:?}, {:?}", host.asked(), host.mirror.playback.status());
    assert_eq!(host.playing(), ON_GAMESTREAM);
    assert_eq!(host.mirror.playback.status().reason, Some(GameStreamReason::TooLossy));
    let (from, keyframes) = (Instant::now(), host.keyframes.len());
    host.run(3 * S, lossy).await;
    let (video, sound) = host.gaps(from);
    assert!(
        video < Duration::from_millis(80) && sound < Duration::from_millis(80),
        "{video:?} {sound:?}"
    );
    assert_eq!(host.keyframes.len(), keyframes);
    host.assert_in_order();
}
