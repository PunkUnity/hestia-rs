//! Video route selection for clients that keep a mirrored stream on standby.

use std::collections::VecDeque;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::time::{Duration, Instant};

use crate::sink::EncodedFrame;

const VIDEO_TIMEOUT: Duration = Duration::from_millis(250);
const OPUS_STALL_TIMEOUT: Duration = Duration::from_millis(120);
/// How many pictures the mirror may be behind when it takes over. GameStream
/// is dropped from then on, so this is also the longest pause in pictures.
const MAX_MIRROR_LAG: i32 = 2;
/// Recent packets kept to line up the two audio routes (120 ms of 5 ms packets).
const OPUS_HISTORY: usize = 24;
/// The most packets either route may be behind when audio moves to the mirror.
const MAX_OPUS_SHIFT: usize = 8;
/// Packets both routes must agree on before audio moves to the mirror.
const OPUS_MATCHES: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    WebTransport,
    GameStream,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoRoute {
    /// GameStream plays until the mirror has a keyframe and has caught up.
    Starting(GameStart),
    /// The mirror has taken over and skips what GameStream already played,
    /// up to this mirror frame number.
    CatchingUp(Instant, u32),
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

/// The pictures GameStream has played before the mirror takes over. The routes
/// number the encoder's output from different origins, and their timestamps use
/// different clocks. The encoded bytes are the same, so a keyframe seen on both
/// gives the difference between the numbers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GameStart {
    last: Option<u32>,
    /// Hash and number of the latest keyframes, newest first.
    keyframes: [Option<(u64, u32)>; 4],
    /// When GameStream last continued after losing pictures, or started late.
    resumed: Option<Instant>,
    /// GameStream's number for a picture minus the mirror's.
    offset: Option<u32>,
}

impl GameStart {
    fn play(&mut self, frame: &EncodedFrame, now: Instant) {
        // GameStream numbers its pictures from 1.
        if frame.frame_number != self.last.map_or(1, |last| last.wrapping_add(1)) {
            self.resumed = Some(now);
        }
        self.last = Some(frame.frame_number);
        if frame.keyframe {
            self.keyframes.rotate_right(1);
            self.keyframes[0] = Some((content_hash(&frame.data), frame.frame_number));
        }
    }

    /// How many pictures the mirror is behind GameStream. Negative when this
    /// one is new, and `None` when that is unknown.
    fn mirror_lag(&mut self, frame: &EncodedFrame, now: Instant) -> Option<i32> {
        let Some(last) = self.last else {
            return frame.keyframe.then_some(-1);
        };
        if frame.keyframe {
            let hash = content_hash(&frame.data);
            if let Some((_, number)) = self.keyframes.iter().flatten().find(|played| played.0 == hash) {
                self.offset = Some(number.wrapping_sub(frame.frame_number));
            }
        }
        if let Some(offset) = self.offset {
            return Some(last.wrapping_sub(frame.frame_number.wrapping_add(offset)) as i32);
        }
        // GameStream hasn't played this keyframe. It is new, unless GameStream
        // lost it and has just continued with a later one.
        let maybe_lost = self
            .resumed
            .is_some_and(|resumed| now.saturating_duration_since(resumed) < VIDEO_TIMEOUT);
        (frame.keyframe && !maybe_lost).then_some(-1)
    }
}

fn content_hash(data: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    data.hash(&mut hasher);
    hasher.finish()
}

impl VideoRoute {
    pub fn new(has_offer: bool) -> Self {
        if has_offer {
            Self::Starting(GameStart::default())
        } else {
            Self::FallbackPending
        }
    }

    pub fn select(&mut self, route: Route, frame: &EncodedFrame, now: Instant) -> VideoAction {
        let keyframe = frame.keyframe;
        match (&mut *self, route) {
            (Self::Starting(game), Route::GameStream) => {
                if game.last.is_none() && !keyframe {
                    return VideoAction::RequestKeyframe;
                }
                game.play(frame, now);
                VideoAction::Decode
            }
            (Self::Starting(game), Route::WebTransport) => match game.mirror_lag(frame, now) {
                None if keyframe => VideoAction::RequestKeyframe,
                // Later pictures can follow GameStream's last one directly.
                Some(lag) if lag == -1 || (lag < 0 && keyframe) => {
                    *self = Self::WebTransport(now);
                    VideoAction::Decode
                }
                Some(lag @ 0..=MAX_MIRROR_LAG) => {
                    *self = Self::CatchingUp(now, frame.frame_number.wrapping_add(lag as u32));
                    VideoAction::Skip
                }
                _ => VideoAction::Skip,
            },
            (Self::CatchingUp(since, last), Route::WebTransport) => {
                if frame.frame_number.wrapping_sub(*last) as i32 <= 0 {
                    *since = now;
                    return VideoAction::Skip;
                }
                *self = Self::WebTransport(now);
                VideoAction::Decode
            }
            (Self::CatchingUp(since, _) | Self::WebTransport(since), Route::GameStream)
                if now.saturating_duration_since(*since) >= VIDEO_TIMEOUT =>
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
        match self {
            // GameStream is playing, so it needs no keyframe to go on.
            Self::Starting(game) if game.last.is_some() => *self = Self::GameStream,
            Self::Starting(_) | Self::CatchingUp(..) | Self::WebTransport(_) => *self = Self::FallbackPending,
            _ => {}
        }
    }
}

/// Chooses the audio route. GameStream plays until the mirror can continue at
/// the exact next packet, and plays again for good once the mirror fails.
#[derive(Default)]
pub struct AudioHandoff {
    /// The latest packets of each route while GameStream plays, oldest first.
    /// A lost packet is empty.
    game: VecDeque<Vec<u8>>,
    mirror: VecDeque<Vec<u8>>,
    on_mirror: bool,
    /// Mirror packets still to skip because GameStream played them.
    skip: usize,
    last_mirror_packet: Option<Instant>,
    first_game_packet: Option<Instant>,
    gap: Option<Duration>,
}

impl AudioHandoff {
    /// Whether to play this packet now.
    pub fn accepts(&mut self, video: VideoRoute, route: Route, now: Instant) -> bool {
        if !self.on_mirror {
            return route == Route::GameStream;
        }
        match video {
            VideoRoute::GameStream => route == Route::GameStream,
            VideoRoute::FallbackPending | VideoRoute::WaitingForGameStreamKeyframe if route == Route::GameStream => {
                // Keep mirror Opus while it is healthy, even when video needs a keyframe.
                self.last_mirror_packet
                    .is_none_or(|last| now.duration_since(last) >= OPUS_STALL_TIMEOUT)
            }
            _ if route == Route::GameStream => false,
            _ if self.skip > 0 => {
                self.skip -= 1;
                self.last_mirror_packet = Some(now);
                false
            }
            _ => true,
        }
    }

    /// Records a packet of either route while GameStream plays. Once the mirror
    /// carries video and both routes line up, the mirror plays from then on.
    /// Returns the mirror packets that already follow GameStream's last one.
    pub fn join_mirror(&mut self, video: VideoRoute, route: Route, packet: &[u8], now: Instant) -> Vec<Vec<u8>> {
        if self.on_mirror || self.first_game_packet.is_some() || video == VideoRoute::GameStream {
            return Vec::new();
        }
        let history = match route {
            Route::GameStream => &mut self.game,
            Route::WebTransport => &mut self.mirror,
        };
        if history.len() == OPUS_HISTORY {
            history.pop_front();
        }
        history.push_back(packet.to_vec());
        if !matches!(video, VideoRoute::CatchingUp(..) | VideoRoute::WebTransport(_)) {
            return Vec::new();
        }
        let silent = self.only_silence();
        let Some((lag, lead)) = (0..=MAX_OPUS_SHIFT)
            .flat_map(|shift| [(shift, 0), (0, shift)])
            .find(|&(lag, lead)| lines_up(&self.game, lag, &self.mirror, lead, silent))
        else {
            return Vec::new();
        };
        self.on_mirror = true;
        self.skip = lag;
        self.last_mirror_packet = Some(now);
        self.game.clear();
        let ahead = self.mirror.len() - lead;
        std::mem::take(&mut self.mirror).split_off(ahead).into()
    }

    /// Whether every recent packet is the same one, as in digital silence.
    fn only_silence(&self) -> bool {
        let mut packets = self.game.iter().chain(&self.mirror).filter(|packet| !packet.is_empty());
        let first = packets.next();
        self.game.len() == OPUS_HISTORY && packets.all(|packet| Some(packet) == first)
    }

    pub fn on_mirror(&self) -> bool {
        self.on_mirror
    }

    pub fn note_mirror_packet(&mut self, now: Instant) {
        self.last_mirror_packet = Some(now);
    }

    /// The first packet GameStream played after the mirror.
    pub fn first_game_packet(&self) -> Option<Instant> {
        self.first_game_packet
    }

    pub fn gap(&self) -> Option<Duration> {
        self.gap
    }

    /// Returns true when Opus decoder state must be reset for the new route.
    pub fn start_game_stream(&mut self, now: Instant) -> bool {
        if !std::mem::take(&mut self.on_mirror) {
            return false;
        }
        self.first_game_packet = Some(now);
        self.gap = self.last_mirror_packet.take().map(|last| now - last);
        true
    }
}

/// Whether both routes carry the same packets once the newest `skip_game` and
/// `skip_mirror` are left out. Packets lost on either route match anything.
/// A repeated packet alone lines up in many ways, so it takes two different
/// ones, unless there is only `silent` audio and any way is right.
fn lines_up(
    game: &VecDeque<Vec<u8>>,
    skip_game: usize,
    mirror: &VecDeque<Vec<u8>>,
    skip_mirror: usize,
    silent: bool,
) -> bool {
    let game = game.iter().rev().skip(skip_game);
    let mirror = mirror.iter().rev().skip(skip_mirror);
    let mut pairs = game
        .zip(mirror)
        .filter(|(game, mirror)| !game.is_empty() && !mirror.is_empty());
    let first = pairs.clone().next().map(|pair| pair.0);
    pairs.clone().count() >= OPUS_MATCHES
        && (silent || pairs.clone().any(|pair| Some(pair.0) != first))
        && pairs.all(|(game, mirror)| game == mirror)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: bool = true;

    /// A picture whose bytes are its number in encoder order.
    fn picture(route: Route, number: u32, keyframe: bool) -> EncodedFrame {
        EncodedFrame {
            // The routes number the same pictures from different origins.
            frame_number: match route {
                Route::GameStream => number + 1,
                Route::WebTransport => number.wrapping_add(u32::MAX - 2),
            },
            keyframe,
            data: number.to_be_bytes().to_vec().into(),
            received_at: Instant::now(),
            idr_requested_at: None,
            loss_detected_at: None,
            host_latency: None,
            host_time: None,
        }
    }

    fn select(choice: &mut VideoRoute, route: Route, number: u32, keyframe: bool, now: Instant) -> VideoAction {
        choice.select(route, &picture(route, number, keyframe), now)
    }

    /// Plays these arrivals and returns the pictures decoded.
    fn play(choice: &mut VideoRoute, arrivals: &[(Route, u32, bool)]) -> Vec<(Route, u32)> {
        let now = Instant::now();
        arrivals
            .iter()
            .filter(|&&(route, number, keyframe)| select(choice, route, number, keyframe, now) == VideoAction::Decode)
            .map(|&(route, number, _)| (route, number))
            .collect()
    }

    use Route::{GameStream as Game, WebTransport as Mirror};

    #[test]
    fn a_new_mirror_keyframe_takes_over_from_gamestream() {
        let mut choice = VideoRoute::new(true);
        let arrivals = [
            (Game, 0, KEY),
            (Game, 1, false),
            (Mirror, 2, KEY),
            (Game, 2, KEY),
            (Mirror, 3, false),
        ];
        let played = play(&mut choice, &arrivals);
        assert_eq!(played, [(Game, 0), (Game, 1), (Mirror, 2), (Mirror, 3)]);
        assert!(matches!(choice, VideoRoute::WebTransport(_)));
    }

    #[test]
    fn a_mirror_slightly_behind_takes_over_without_repeating_a_picture() {
        let mut choice = VideoRoute::new(true);
        let arrivals = [
            (Game, 0, KEY),
            (Game, 1, false),
            (Mirror, 0, KEY),
            (Game, 2, false),
            (Mirror, 1, false),
            (Mirror, 2, false),
        ];
        assert_eq!(play(&mut choice, &arrivals), [(Game, 0), (Game, 1), (Mirror, 2)]);
    }

    #[test]
    fn gamestream_plays_on_until_a_late_mirror_has_caught_up() {
        let mut choice = VideoRoute::new(true);
        let mut arrivals = vec![(Game, 0, KEY)];
        arrivals.extend((1..=9).map(|number| (Game, number, false)));
        arrivals.push((Mirror, 0, KEY));
        arrivals.push((Game, 10, false));
        arrivals.extend((1..=11).map(|number| (Mirror, number, false)));
        let mut expected: Vec<_> = (0..=10).map(|number| (Game, number)).collect();
        expected.push((Mirror, 11));
        assert_eq!(play(&mut choice, &arrivals), expected);
    }

    #[test]
    fn a_mirror_keyframe_older_than_what_played_is_not_shown() {
        let now = Instant::now();
        let mut choice = VideoRoute::new(true);
        assert_eq!(select(&mut choice, Game, 0, KEY, now), VideoAction::Decode);
        // GameStream lost keyframe 1 and pictures up to 5, which the mirror still delivers.
        assert_eq!(select(&mut choice, Game, 5, KEY, now), VideoAction::Decode);
        assert_eq!(select(&mut choice, Mirror, 1, KEY, now), VideoAction::RequestKeyframe);
        assert_eq!(select(&mut choice, Mirror, 2, false, now), VideoAction::Skip);
        assert_eq!(select(&mut choice, Mirror, 5, KEY, now), VideoAction::Skip);
        assert_eq!(select(&mut choice, Mirror, 6, false, now), VideoAction::Decode);
    }

    #[test]
    fn a_mirror_keyframe_that_gamestream_lost_at_the_start_is_not_shown() {
        let mut choice = VideoRoute::new(true);
        // Keyframe 0 is lost on GameStream and arrives late on the mirror.
        let arrivals = [
            (Game, 5, KEY),
            (Mirror, 0, KEY),
            (Mirror, 1, false),
            (Game, 6, false),
            (Mirror, 5, KEY),
            (Mirror, 6, false),
            (Mirror, 7, false),
        ];
        assert_eq!(play(&mut choice, &arrivals), [(Game, 5), (Game, 6), (Mirror, 7)]);
    }

    #[test]
    fn a_mirror_silence_switches_at_a_fresh_gamestream_keyframe() {
        let start = Instant::now();
        let silent = start + VIDEO_TIMEOUT;
        for behind in [false, true] {
            let mut choice = VideoRoute::new(true);
            if behind {
                assert_eq!(select(&mut choice, Game, 1, KEY, start), VideoAction::Decode);
            }
            assert_eq!(select(&mut choice, Mirror, 0, false, start), VideoAction::Skip);
            let mirror = select(&mut choice, Mirror, 1, KEY, start);
            assert_eq!(mirror == VideoAction::Skip, behind);
            assert_eq!(select(&mut choice, Game, 2, KEY, start), VideoAction::Skip);
            assert_eq!(
                select(&mut choice, Game, 3, false, silent),
                VideoAction::RequestKeyframe
            );
            assert_eq!(select(&mut choice, Game, 4, false, silent), VideoAction::Skip);
            assert_eq!(select(&mut choice, Mirror, 5, KEY, silent), VideoAction::Skip);
            assert_eq!(select(&mut choice, Game, 5, KEY, silent), VideoAction::Decode);
            assert_eq!(select(&mut choice, Mirror, 6, KEY, silent), VideoAction::Skip);
            assert_eq!(select(&mut choice, Game, 6, false, silent), VideoAction::Decode);
        }
    }

    #[test]
    fn missing_or_closed_mirror_can_use_the_next_gamestream_keyframe() {
        let now = Instant::now();
        for state in [
            VideoRoute::new(true),
            VideoRoute::CatchingUp(now, 3),
            VideoRoute::WebTransport(now),
        ] {
            let mut choice = state;
            choice.mirror_ended();
            assert_eq!(select(&mut choice, Game, 1, false, now), VideoAction::RequestKeyframe);
            assert_eq!(select(&mut choice, Game, 2, KEY, now), VideoAction::Decode);
        }
    }

    #[test]
    fn a_mirror_that_never_yields_video_does_not_interrupt_gamestream() {
        let now = Instant::now();
        let mut choice = VideoRoute::new(true);
        assert_eq!(select(&mut choice, Game, 0, KEY, now), VideoAction::Decode);
        assert_eq!(
            select(&mut choice, Game, 1, false, now + VIDEO_TIMEOUT),
            VideoAction::Decode
        );
        choice.mirror_ended();
        assert_eq!(choice, VideoRoute::GameStream);
        assert_eq!(select(&mut choice, Game, 2, false, now), VideoAction::Decode);
    }

    const ON_MIRROR: fn(Instant) -> VideoRoute = VideoRoute::WebTransport;

    /// Plays these arrivals and returns the packets heard.
    fn hear(audio: &mut AudioHandoff, arrivals: impl IntoIterator<Item = (Route, u8)>) -> Vec<u8> {
        let now = Instant::now();
        let mut heard = Vec::new();
        for (route, packet) in arrivals {
            let packet = if packet == LOST { vec![] } else { vec![packet] };
            if audio.accepts(ON_MIRROR(now), route, now) {
                heard.extend(&packet);
            }
            heard.extend(audio.join_mirror(ON_MIRROR(now), route, &packet, now).concat());
        }
        heard
    }
    const LOST: u8 = u8::MAX;

    #[test]
    fn audio_moves_to_the_mirror_at_the_exact_next_packet() {
        for shift in 0..=MAX_OPUS_SHIFT as u8 {
            // One route runs `shift` packets behind the other.
            for (first, second) in [(Game, Mirror), (Mirror, Game)] {
                let mut audio = AudioHandoff::default();
                let arrivals =
                    (0..60u8).flat_map(|at| [Some((first, at)), at.checked_sub(shift).map(|late| (second, late))]);
                let heard = hear(&mut audio, arrivals.flatten());
                assert!(audio.on_mirror(), "{first:?} ahead by {shift}");
                let expected: Vec<_> = (0..heard.len() as u8).collect();
                assert_eq!(heard, expected, "{first:?} ahead by {shift}");
                assert!(heard.len() >= 50);
            }
        }
    }

    #[test]
    fn silence_and_a_lost_packet_do_not_misalign_audio() {
        // Sounds between silences, starting at different points of the history.
        for (silence, late) in (0..30).flat_map(|silence| (0..=MAX_OPUS_SHIFT).map(move |late| (silence, late))) {
            let sound: Vec<_> = [
                &vec![0; silence][..],
                &[7, 8, 0, 0, 0, 0, 0, 0, 9, 10],
                &[0; 40],
                &[11, 12],
            ]
            .concat();
            for (first, second) in [(Game, Mirror), (Mirror, Game)] {
                let mut audio = AudioHandoff::default();
                let arrivals = (0..sound.len() + late).flat_map(|at| {
                    let of = |route, at: usize| {
                        let packet = *sound.get(at)?;
                        // The mirror loses one silent packet.
                        let lost = route == Mirror && at == silence + 3;
                        Some((route, if lost { LOST } else { packet }))
                    };
                    [of(first, at), at.checked_sub(late).and_then(|at| of(second, at))]
                });
                let heard = hear(&mut audio, arrivals.flatten());
                assert!(audio.on_mirror());
                let sounds: Vec<_> = heard.into_iter().filter(|&packet| packet != 0).collect();
                assert_eq!(
                    sounds,
                    [7, 8, 9, 10, 11, 12],
                    "{silence} silent, {second:?} {late} late"
                );
            }
        }
    }

    #[test]
    fn audio_stays_on_gamestream_until_the_mirror_carries_video() {
        let now = Instant::now();
        let mut audio = AudioHandoff::default();
        for packet in 0..8 {
            for route in [Game, Mirror] {
                assert_eq!(audio.accepts(VideoRoute::new(true), route, now), route == Game);
                assert!(
                    audio
                        .join_mirror(VideoRoute::new(true), route, &[packet], now)
                        .is_empty()
                );
            }
        }
        assert!(!audio.on_mirror());
        assert!(!audio.start_game_stream(now), "nothing to reset");
        hear(&mut audio, [(Game, 8)]);
        assert!(audio.on_mirror());
    }

    /// Audio that moved to the mirror, which last delivered a packet at `last`.
    fn audio_on_mirror(last: Instant) -> AudioHandoff {
        AudioHandoff {
            on_mirror: true,
            last_mirror_packet: Some(last),
            ..AudioHandoff::default()
        }
    }

    #[test]
    fn healthy_mirror_audio_keeps_playing_while_video_waits_for_a_keyframe() {
        let start = Instant::now();
        let mut audio = audio_on_mirror(start);
        let video = VideoRoute::WaitingForGameStreamKeyframe;
        let now = start + Duration::from_millis(40);
        assert!(audio.accepts(video, Mirror, now));
        assert!(!audio.accepts(video, Game, now));
        assert!(audio.accepts(VideoRoute::GameStream, Game, now));
        assert!(!audio.accepts(VideoRoute::GameStream, Mirror, now));
    }

    #[test]
    fn stale_mirror_audio_switches_once_before_the_game_stream_keyframe() {
        let start = Instant::now();
        let mut audio = audio_on_mirror(start);
        let video = VideoRoute::WaitingForGameStreamKeyframe;
        let now = start + OPUS_STALL_TIMEOUT;
        assert!(!audio.accepts(VideoRoute::WebTransport(start), Game, now));
        assert!(audio.accepts(video, Game, now));
        assert!(audio.start_game_stream(now));
        assert_eq!(audio.gap, Some(OPUS_STALL_TIMEOUT));
        assert!(!audio.accepts(video, Mirror, now));
        assert!(!audio.start_game_stream(now + Duration::from_millis(5)));
        assert_eq!(audio.first_game_packet, Some(now));
        // The mirror can't take over again.
        assert!(hear(&mut audio, (0..8).flat_map(|at| [(Game, at), (Mirror, at)])).len() == 8);
        assert!(!audio.on_mirror());
    }
}
