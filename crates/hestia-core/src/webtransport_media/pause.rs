//! When the host may pause its GameStream copy, when that copy is needed
//! again, and when WebTransport is too bad to stay on.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::stream::sink::{MediaPause, PausedTracks};

/// How long a track plays from WebTransport before its other copy is paused.
/// Doubles each time that copy was wanted back for nothing.
const PAUSE_AFTER: Duration = Duration::from_secs(2);
const MAX_PAUSE_AFTER: Duration = Duration::from_secs(60);
/// A pause that lasted this long was right.
const GOOD_PAUSE: Duration = Duration::from_secs(60);
/// Without any packet for this long the route counts as dead. Sound comes every
/// 5 ms. Without it, a still screen sets the pace, and one picture may be lost.
const SILENCE: Duration = Duration::from_millis(150);
const OPUS_SILENCE: Duration = Duration::from_millis(80);
/// Packets come, but no usable picture. A keyframe should be here by now.
const NO_PICTURE: Duration = Duration::from_millis(500);
/// How much later than the quickest pictures one may be.
const LATE: Duration = Duration::from_millis(100);
/// This many troubles within [`TROUBLE_WINDOW`] are too many. One is a gap in
/// the pictures, or a second in which a quarter of them was late. Links that lost
/// less than 0.5% of the pictures had at most one, those that lost 2.5% or more
/// had four to ten.
const MAX_TROUBLES: usize = 3;
/// An outage can cause more than one gap, but counts once.
const TROUBLE_SPACING: Duration = Duration::from_secs(1);
const TROUBLE_WINDOW: Duration = Duration::from_secs(10);

/// Why GameStream is needed again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Alarm {
    /// Nothing comes any more. It may only be a short outage.
    Silent,
    NoPicture,
}

#[derive(Debug)]
struct Track {
    paused: Option<Instant>,
    /// Since when it plays from WebTransport without an alarm.
    steady: Option<Instant>,
    pause_after: Duration,
}

impl Track {
    const NEW: Self = Self {
        paused: None,
        steady: None,
        pause_after: PAUSE_AFTER,
    };

    fn plays(&mut self, on_webtransport: bool, now: Instant) {
        if !on_webtransport {
            self.paused = None;
            self.steady = None;
            return;
        }
        let steady = *self.steady.get_or_insert(now);
        match self.paused {
            Some(paused) if now - paused >= GOOD_PAUSE => self.pause_after = PAUSE_AFTER,
            None if now - steady >= self.pause_after => self.paused = Some(now),
            _ => {}
        }
    }

    fn resume(&mut self) {
        self.steady = None;
        if self.paused.take().is_some() {
            self.pause_after = (self.pause_after * 2).min(MAX_PAUSE_AFTER);
        }
    }
}

/// Tells the host. Whatever ends the player, both tracks are sent again.
struct Host {
    pause: MediaPause,
    told: PausedTracks,
}

impl Host {
    fn tell(&mut self, tracks: PausedTracks) {
        if tracks != self.told {
            self.told = tracks;
            self.pause.set(tracks);
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.tell(PausedTracks::default());
    }
}

/// The GameStream copy of one WebTransport session.
pub(super) struct CopyPause {
    host: Host,
    video: Track,
    audio: Track,
    /// The host's longest time between two pictures.
    longest_gap: Duration,
    /// When the last packet and the last Opus packet came.
    packet: Instant,
    opus: Option<Instant>,
    /// Since when a missing picture stops the video.
    stuck: Option<Instant>,
    quality: Quality,
}

impl CopyPause {
    pub fn new(pause: MediaPause, longest_gap: Duration, now: Instant) -> Self {
        Self {
            host: Host {
                pause,
                told: PausedTracks::default(),
            },
            video: Track::NEW,
            audio: Track::NEW,
            longest_gap,
            packet: now,
            opus: None,
            stuck: None,
            quality: Quality::new(now),
        }
    }

    /// The longest silence that is still normal.
    fn silence(&self) -> Duration {
        let had_sound = self.opus.is_some_and(|opus| self.packet - opus < OPUS_SILENCE);
        if had_sound {
            SILENCE
        } else {
            SILENCE.max(self.longest_gap * 5 / 2)
        }
    }

    pub fn packet(&mut self, opus: bool, now: Instant) {
        if now - self.packet >= self.silence() {
            // The keyframe after an outage gets its time from here.
            self.stuck = None;
        }
        self.packet = now;
        if opus {
            self.opus = Some(now);
        }
    }

    pub fn picture(&mut self, number: u32, timestamp_us: u64, now: Instant) {
        self.quality.picture(number, timestamp_us, now);
    }

    /// Notes whether a missing picture stops the video.
    pub fn stuck(&mut self, stuck: bool, now: Instant) {
        self.stuck = stuck.then(|| self.stuck.unwrap_or(now));
    }

    /// Whether packets come now.
    pub fn is_alive(&self, now: Instant) -> bool {
        now - self.packet < SILENCE
    }

    /// Pauses the tracks that play from WebTransport now, if they do so
    /// steadily, and resumes the others. Returns why a pause of the video ended.
    pub fn check(&mut self, video: bool, audio: bool, now: Instant) -> Option<Alarm> {
        let alarm = if now - self.packet >= self.silence() {
            Some(Alarm::Silent)
        } else {
            let limit = NO_PICTURE.max(self.longest_gap * 5 / 2);
            let stuck = self.stuck.is_some_and(|since| now - since >= limit);
            stuck.then_some(Alarm::NoPicture)
        };
        if self.opus.is_none_or(|opus| now - opus >= OPUS_SILENCE) {
            self.audio.resume();
        } else {
            self.audio.plays(audio, now);
        }
        let was_paused = self.video.paused.is_some();
        if alarm.is_some() {
            self.resume();
        } else {
            self.video.plays(video, now);
            self.tell();
        }
        alarm.filter(|_| was_paused)
    }

    pub fn resume(&mut self) {
        self.video.resume();
        self.audio.resume();
        self.tell();
    }

    fn tell(&mut self) {
        // Audio follows the video to GameStream, so it must not be missing there.
        let video = self.video.paused.is_some();
        self.host.tell(PausedTracks {
            video,
            audio: video && self.audio.paused.is_some(),
        });
    }

    pub fn too_lossy(&mut self, now: Instant) -> bool {
        self.quality.too_lossy(now)
    }

    pub fn forgive(&mut self) {
        self.quality.troubles.clear();
    }
}

/// How well the pictures come over WebTransport.
struct Quality {
    started: Instant,
    last: Option<u32>,
    /// The lowest age of a picture in nanoseconds. The clocks of host and
    /// client differ, so only what is above it counts.
    lowest_age: Option<i128>,
    last_age: Instant,
    /// The running second, its pictures and how many were late.
    second: Instant,
    pictures: u32,
    late: u32,
    troubles: VecDeque<Instant>,
}

impl Quality {
    fn new(now: Instant) -> Self {
        Self {
            started: now,
            last: None,
            lowest_age: None,
            last_age: now,
            second: now,
            pictures: 0,
            late: 0,
            troubles: VecDeque::new(),
        }
    }

    fn picture(&mut self, number: u32, timestamp_us: u64, now: Instant) {
        if self
            .last
            .replace(number)
            .is_some_and(|last| number != last.wrapping_add(1))
        {
            self.trouble(now);
        }
        if now - self.second >= Duration::from_secs(1) {
            if self.late * 4 >= self.pictures.max(1) {
                self.trouble(now);
            }
            (self.second, self.pictures, self.late) = (now, 0, 0);
        }
        self.pictures += 1;
        if self.is_late(timestamp_us, now) {
            self.late += 1;
        }
    }

    fn trouble(&mut self, now: Instant) {
        if self.troubles.back().is_none_or(|&last| now - last >= TROUBLE_SPACING) {
            self.troubles.push_back(now);
        }
    }

    fn is_late(&mut self, timestamp_us: u64, now: Instant) -> bool {
        let age = (now - self.started).as_nanos() as i128 - i128::from(timestamp_us) * 1_000;
        // Clocks drift apart by up to about 100 us a second.
        let drift = (now - self.last_age).as_nanos() as i128 / 10_000;
        self.last_age = now;
        let lowest = self.lowest_age.map_or(age, |lowest| age.min(lowest + drift));
        self.lowest_age = Some(lowest);
        age - lowest > LATE.as_nanos() as i128
    }

    fn too_lossy(&mut self, now: Instant) -> bool {
        while self.troubles.front().is_some_and(|&at| now - at >= TROUBLE_WINDOW) {
            self.troubles.pop_front();
        }
        self.troubles.len() >= MAX_TROUBLES
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    const MS: Duration = Duration::from_millis(1);
    const S: Duration = Duration::from_secs(1);
    const BOTH: PausedTracks = PausedTracks {
        video: true,
        audio: true,
    };
    const VIDEO: PausedTracks = PausedTracks {
        video: true,
        audio: false,
    };
    const NONE: PausedTracks = PausedTracks {
        video: false,
        audio: false,
    };

    /// A stream that plays from WebTransport, on a clock of its own.
    struct Stream {
        pause: CopyPause,
        told: Arc<Mutex<Vec<PausedTracks>>>,
        now: Instant,
        start: Instant,
        /// Time between pictures.
        period: Duration,
        sound: bool,
        next_picture: u32,
        alarms: Vec<Alarm>,
    }

    impl Stream {
        fn new(longest_gap: Duration, period: Duration, sound: bool) -> Self {
            let told = Arc::new(Mutex::new(Vec::new()));
            let log = told.clone();
            let start = Instant::now();
            let pause = MediaPause::new(move |tracks| log.lock().unwrap().push(tracks));
            Self {
                pause: CopyPause::new(pause, longest_gap, start),
                told,
                now: start,
                start,
                period,
                sound,
                next_picture: 0,
                alarms: Vec::new(),
            }
        }

        /// Plays for `time`. `late` gives how late a picture comes, if it does.
        fn play(&mut self, time: Duration, late: impl Fn(u32) -> Option<Duration>) {
            let end = self.now + time;
            while self.now < end {
                self.now += 5 * MS;
                if self.sound {
                    self.pause.packet(true, self.now);
                }
                while self.start + self.period * self.next_picture <= self.now {
                    let number = self.next_picture;
                    self.next_picture += 1;
                    if let Some(late) = late(number) {
                        let sent = self.start + self.period * number;
                        self.pause.packet(false, self.now);
                        let timestamp = (sent - self.start).as_micros() as u64;
                        self.pause.picture(number, timestamp, self.now + late);
                    }
                }
                self.check();
            }
        }

        fn silence(&mut self, time: Duration) {
            let end = self.now + time;
            while self.now < end {
                self.now += 5 * MS;
                self.check();
            }
            self.next_picture = ((self.now - self.start).as_micros() / self.period.as_micros()) as u32 + 1;
        }

        fn check(&mut self) {
            self.alarms.extend(self.pause.check(true, true, self.now));
        }

        fn told(&self) -> Vec<PausedTracks> {
            std::mem::take(&mut self.told.lock().unwrap())
        }
    }

    #[test]
    fn a_still_screen_keeps_the_copy_paused() {
        // The host's longest gap, how long after each other pictures come, sound.
        for (gap, sound) in [(84, true), (84, false), (100, true), (100, false), (1_000, false)] {
            let mut stream = Stream::new(gap * MS, gap * MS, sound);
            // One picture in ten seconds is lost.
            let every = 10_000 / gap;
            stream.play(60 * S, |number| (number % every != every / 2).then_some(Duration::ZERO));
            let expected = if sound { BOTH } else { VIDEO };
            assert_eq!(stream.told(), [expected], "every {gap} ms, sound {sound}");
            assert_eq!(stream.alarms, []);
        }
    }

    #[test]
    fn silence_brings_the_copy_back_and_each_time_the_next_pause_waits_longer() {
        let mut stream = Stream::new(84 * MS, 16 * MS, true);
        let steady = |_| Some(Duration::ZERO);
        for wait in [2, 4, 8] {
            stream.play(wait * S - 100 * MS, steady);
            assert_eq!(stream.told(), [], "{wait} s");
            stream.play(200 * MS, steady);
            assert_eq!(stream.told(), [BOTH]);
            // Sound first, because its buffer is short.
            stream.silence(100 * MS);
            assert_eq!(stream.told(), [VIDEO]);
            stream.silence(100 * MS);
            assert_eq!(stream.told(), [NONE]);
            assert_eq!(std::mem::take(&mut stream.alarms), [Alarm::Silent]);
            // It is not paused again while nothing comes.
            stream.silence(20 * S);
            assert_eq!(stream.told(), []);
        }
        // A pause that held for a minute counts as right.
        stream.play(90 * S, steady);
        assert_eq!(stream.told(), [BOTH]);
        stream.silence(200 * MS);
        assert_eq!(stream.told(), [VIDEO, NONE]);
        stream.play(4 * S + 100 * MS, steady);
        assert_eq!(stream.told(), [BOTH]);
    }

    #[test]
    fn sound_is_not_paused_while_gamestream_carries_the_video() {
        let mut stream = Stream::new(84 * MS, 16 * MS, true);
        for (video, expected) in [(false, vec![]), (true, vec![BOTH]), (false, vec![NONE])] {
            for _ in 0..600 {
                stream.now += 5 * MS;
                stream.pause.packet(true, stream.now);
                assert_eq!(stream.pause.check(video, true, stream.now), None);
            }
            assert_eq!(stream.told(), expected);
        }
    }

    #[test]
    fn packets_without_a_usable_picture_bring_the_copy_back() {
        let mut stream = Stream::new(84 * MS, 16 * MS, true);
        stream.play(3 * S, |_| Some(Duration::ZERO));
        for _ in 0..120 {
            stream.pause.stuck(true, stream.now);
            stream.play(5 * MS, |_| None);
        }
        assert_eq!(stream.told(), [BOTH, NONE]);
        assert_eq!(stream.alarms, [Alarm::NoPicture]);
        // An encoder that stops for a while is no fault of the route.
        let mut stream = Stream::new(84 * MS, 16 * MS, true);
        stream.play(3 * S, |_| Some(Duration::ZERO));
        stream.play(3 * S, |_| None);
        assert_eq!(stream.told(), [BOTH]);
    }

    #[test]
    fn a_route_is_too_lossy_after_three_troubles_in_ten_seconds() {
        let lossy = |time: Duration, late: &dyn Fn(u32) -> Option<Duration>| {
            let mut stream = Stream::new(84 * MS, 16 * MS, true);
            let end = stream.now + time;
            while stream.now < end {
                stream.play(100 * MS, late);
                if stream.pause.too_lossy(stream.now) {
                    return Some((stream.now - stream.start).as_secs());
                }
            }
            None
        };
        // A gap each 6 s, however many pictures it takes.
        assert_eq!(lossy(60 * S, &|n| (n % 375 >= 13).then_some(Duration::ZERO)), None);
        // An outage each 6 s that causes two gaps.
        let twice = |n: u32| ![100, 130].contains(&(n % 375));
        assert_eq!(lossy(60 * S, &|n| twice(n).then_some(Duration::ZERO)), None);
        // A gap every 3 s.
        assert!(lossy(60 * S, &|n| (n % 187 != 100).then_some(Duration::ZERO)).is_some_and(|at| at < 10));
        // Every picture comes, but the queue on the way grows and shrinks.
        assert!(lossy(60 * S, &|n| Some(n % 60 * 8 * MS)).is_some_and(|at| at < 5));
        // Short Wi-Fi stalls.
        assert_eq!(lossy(60 * S, &|n| Some(if n % 187 < 6 { 150 } else { 5 } * MS)), None);
    }

    #[test]
    fn clocks_that_drift_apart_do_not_make_pictures_late() {
        let start = Instant::now();
        let mut quality = Quality::new(start);
        for second in 0..36_000_u32 {
            let now = start + second * S + second * Duration::from_micros(80);
            assert!(!quality.is_late(u64::from(second) * 1_000_000, now), "after {second} s");
        }
        assert!(quality.is_late(36_000_000_000, start + 36_003 * S));
        // The same at 120 pictures a second.
        let mut quality = Quality::new(start);
        for number in 0..864_000_u32 {
            let sent = Duration::from_micros(8_333) * number;
            let now = start + sent + sent * 8 / 100_000;
            assert!(!quality.is_late(sent.as_micros() as u64, now), "after {sent:?}");
        }
    }
}
