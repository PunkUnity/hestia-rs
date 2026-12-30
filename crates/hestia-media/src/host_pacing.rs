//! Shows pictures in the host's rhythm on a screen with variable refresh.
//!
//! Such a screen refreshes when a picture comes, so every difference in how
//! long pictures travel and decode shows as uneven motion. [`HostPacer`] lets
//! each picture wait until the same time after the host captured it: long
//! enough for most of them, and never longer than [`LONGEST_WAIT`]. A picture
//! that comes later than that is shown at once, as without this.
//!
//! The host's times are the ones [`crate::rhythm`] describes. Only their
//! differences count, so the two clocks need no relation.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::decode::LatencyHistogram;

/// The most a picture waits. More would hide more of a bad network, but
/// answers to input come later by as much.
pub const LONGEST_WAIT: Duration = Duration::from_millis(4);
/// How many pictures the wait is learned from: two seconds at 120 a second.
const REMEMBERED: usize = 240;
/// Before that many, pictures are shown at once.
const ENOUGH: usize = 30;
/// Of these pictures, this share (in percent) should make it in time.
const IN_TIME: usize = 90;
/// The earliest few don't set the pace: a wait is measured from here.
const EARLY: usize = 2;
/// How far the wait may move from one picture to the next, so that learning
/// is no unevenness of its own.
const STEP_US: i64 = 50;
/// The longest gap that still belongs to a rhythm (see [`crate::rhythm`]).
const LONGEST_GAP: u32 = 90_000 / 4;
/// The stream has to be this much slower than the screen's top rate, in
/// thousandths. Faster, the pictures queue for the screen instead, and
/// waiting adds to that queue.
const START_BELOW: i64 = 1_025;
const STOP_BELOW: i64 = 1_010;

/// What became of a picture.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Pacing {
    /// In the host's rhythm: show it then.
    At(Instant),
    /// At once: the screen doesn't use variable refresh, or can't tell.
    FixedRefresh,
    /// At once: the stream is about as fast as the screen.
    TooFast,
    /// At once: the host sent no time for it, or too few so far.
    NoTime,
}

/// For the stream report.
#[derive(Debug, Default)]
pub struct PacingStats {
    followed: AtomicU64,
    fixed: AtomicU64,
    too_fast: AtomicU64,
    no_time: AtomicU64,
    /// Of the followed ones, those that came too late to wait.
    late: AtomicU64,
    waited: LatencyHistogram,
}

impl PacingStats {
    pub fn record(&self, pacing: Pacing, ready: Instant) {
        let counter = match pacing {
            Pacing::At(due) => {
                let wait = due.saturating_duration_since(ready);
                self.waited.record(wait);
                if wait.is_zero() {
                    self.late.fetch_add(1, Ordering::Relaxed);
                }
                &self.followed
            }
            Pacing::FixedRefresh => &self.fixed,
            Pacing::TooFast => &self.too_fast,
            Pacing::NoTime => &self.no_time,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }

    /// Why no picture at all was shown in the host's rhythm:
    /// [`Pacing::FixedRefresh`] or [`Pacing::TooFast`]. `None` when some were,
    /// or when there were too few pictures to tell.
    pub fn never_followed(&self) -> Option<Pacing> {
        let of = |n: &AtomicU64| n.load(Ordering::Relaxed);
        let (fixed, fast) = (of(&self.fixed), of(&self.too_fast));
        if of(&self.followed) > 0 || fixed + fast < ENOUGH as u64 {
            return None;
        }
        Some(if fast > fixed {
            Pacing::TooFast
        } else {
            Pacing::FixedRefresh
        })
    }

    /// `None` when no picture came this way.
    pub fn report(&self) -> Option<String> {
        let of = |n: &AtomicU64| n.load(Ordering::Relaxed);
        let (followed, fixed, fast, untimed) = (
            of(&self.followed),
            of(&self.fixed),
            of(&self.too_fast),
            of(&self.no_time),
        );
        let all = followed + fixed + fast + untimed;
        if all == 0 {
            return None;
        }
        let mut text = format!("{followed} of {all} pictures");
        if let Some(waited) = self.waited.summary() {
            text += &format!(", {} of them too late to wait; waited {waited}", of(&self.late));
        }
        for (count, why) in [
            (fixed, "without variable refresh reported"),
            (fast, "with the stream about as fast as the screen"),
            (untimed, "without enough times from the host"),
        ] {
            if count > 0 {
                text += &format!("; {count} at once {why}");
            }
        }
        Some(text)
    }
}

/// Decides when each picture of one stream is shown.
#[derive(Debug)]
pub struct HostPacer {
    epoch: Instant,
    /// The last picture's time by the host, and the same counted on from the
    /// first one without the wrap.
    last: Option<(u32, i64)>,
    /// For each picture: when it was ready minus the host's time, in µs, and
    /// the host's gap before it.
    ready: VecDeque<(i64, i64)>,
    /// How long after the host's time pictures are shown, in µs.
    target: Option<i64>,
    /// When the last picture is shown. The next one is never before it.
    due: Option<Instant>,
    slow_enough: bool,
    scratch: Vec<i64>,
}

impl HostPacer {
    pub fn new(now: Instant) -> Self {
        Self {
            epoch: now,
            last: None,
            ready: VecDeque::with_capacity(REMEMBERED),
            target: None,
            due: None,
            slow_enough: false,
            scratch: Vec::with_capacity(REMEMBERED),
        }
    }

    /// When to show a picture that is `ready` now. `variable`: the screen uses
    /// variable refresh. `top_rate`: its highest, in Hz, 0 if not known.
    ///
    /// It learns from every picture, also from those it doesn't hold back.
    pub fn show(&mut self, host_time: Option<u32>, ready: Instant, variable: bool, top_rate: u32) -> Pacing {
        let pacing = self.decide(host_time, ready, variable, top_rate);
        self.due = match pacing {
            Pacing::At(due) => Some(due),
            _ => None,
        };
        pacing
    }

    fn decide(&mut self, host_time: Option<u32>, ready: Instant, variable: bool, top_rate: u32) -> Pacing {
        let Some(host_time) = host_time else {
            // A repeat shows nothing new, but it must not overtake.
            return match self.due {
                Some(due) if due > ready && variable => Pacing::At(due),
                _ => Pacing::NoTime,
            };
        };
        let ready_us = ready.saturating_duration_since(self.epoch).as_micros() as i64;
        let Some(host_us) = self.learn(host_time, ready_us) else {
            return Pacing::NoTime;
        };
        if self.ready.len() < ENOUGH {
            return Pacing::NoTime;
        }
        let gap_us = self.ready.iter().map(|(_, gap)| gap).sum::<i64>() / self.ready.len() as i64;
        let longest = (LONGEST_WAIT.as_micros() as i64).min(gap_us / 2);
        let wanted = self.wanted(longest);
        // From the start, and after a change it could only follow slowly.
        let target = match self.target {
            Some(target) if (target - wanted).abs() <= longest => target + (wanted - target).clamp(-STEP_US, STEP_US),
            _ => wanted,
        };
        self.target = Some(target);
        if !variable {
            return Pacing::FixedRefresh;
        }
        let refresh_us = 1_000_000 / i64::from(top_rate.max(1));
        let below = if self.slow_enough { STOP_BELOW } else { START_BELOW };
        self.slow_enough = top_rate > 0 && gap_us * 1_000 >= refresh_us * below;
        if !self.slow_enough {
            return Pacing::TooFast;
        }
        let wait = (host_us + target - ready_us).clamp(0, longest);
        let due = ready + Duration::from_micros(wait as u64);
        Pacing::At(self.due.map_or(due, |before| due.max(before.min(ready + LONGEST_WAIT))))
    }

    /// Takes in a picture; its time by the host in µs. `None` when that time
    /// doesn't follow the one before it.
    fn learn(&mut self, host_time: u32, ready_us: i64) -> Option<i64> {
        let ticks = match self.last {
            None => 0,
            Some((then, ticks)) => match host_time.wrapping_sub(then) {
                gap @ 1..=LONGEST_GAP => {
                    let now = ticks + i64::from(gap);
                    let gap_us = i64::from(gap) * 100 / 9;
                    if self.ready.len() == REMEMBERED {
                        self.ready.pop_front();
                    }
                    self.ready.push_back((ready_us - now * 100 / 9, gap_us));
                    now
                }
                0 => return None,
                // A pause or a new clock.
                _ => {
                    self.ready.clear();
                    self.target = None;
                    0
                }
            },
        };
        self.last = Some((host_time, ticks));
        Some(ticks * 100 / 9)
    }

    /// The time after the host's by which most pictures were ready lately.
    fn wanted(&mut self, longest: i64) -> i64 {
        self.scratch.clear();
        self.scratch.extend(self.ready.iter().map(|(after, _)| after));
        self.scratch.sort_unstable();
        let at = |percent: usize| self.scratch[(self.scratch.len() - 1) * percent / 100];
        at(IN_TIME).min(at(EARLY) + longest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Random(u64);

    impl Random {
        /// From 0 to 1.
        fn next(&mut self) -> f64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (self.0 >> 33) as f64 / (1u64 << 31) as f64
        }

        fn exponential(&mut self, mean: f64) -> f64 {
            -mean * (1.0 - self.next()).ln()
        }
    }

    /// When the host captured each picture and when it was ready here, in ms.
    /// A picture is never ready before the one ahead of it.
    fn stream(seconds: f64, fps: f64, game_ms: f64, jitter_ms: f64, spikes: Option<(f64, f64)>) -> Vec<(f64, f64)> {
        let mut random = Random(1);
        let (mut host, mut ready) = (0.0f64, 0.0f64);
        let mut pictures = Vec::new();
        while host < seconds * 1e3 {
            let spike = match spikes {
                Some((share, ms)) if random.next() < share => random.next() * ms,
                _ => 0.0,
            };
            ready = ready.max(host + 8.0 + random.exponential(jitter_ms) + spike);
            pictures.push((host, ready));
            host += 1e3 / fps + (random.next() - 0.5) * 2.0 * game_ms;
        }
        pictures
    }

    #[derive(Debug, Clone, Copy)]
    struct Shown {
        /// Gaps more than 1 ms off the host's, in percent.
        uneven: f64,
        /// Mean time from the host's capture to the screen, in ms.
        delay: f64,
    }

    /// Shows a stream on a screen with variable refresh up to `hz`.
    fn on_screen(pictures: &[(f64, f64)], hz: u32, variable: bool, follow: bool) -> Shown {
        let start = Instant::now();
        let mut pacer = HostPacer::new(start);
        let mut random = Random(7);
        let at = |ms: f64| start + Duration::from_secs_f64(ms / 1e3);
        let (mut shown, mut uneven, mut delay) = (f64::MIN, 0, 0.0);
        let mut before: Option<(f64, f64)> = None;
        for &(host, ready) in pictures {
            let due = match pacer.show(Some((host * 90.0) as u32), at(ready), variable, hz) {
                Pacing::At(due) if follow => {
                    assert!(due >= at(ready) && due <= at(ready) + LONGEST_WAIT);
                    due.duration_since(start).as_secs_f64() * 1e3
                }
                _ => ready,
            };
            // Waking up and drawing take a little time, never quite the same.
            shown = (due + 0.6 + random.next() * 0.4).max(shown + 1e3 / f64::from(hz));
            if let Some((then, then_shown)) = before.replace((host, shown)) {
                uneven += u32::from(((shown - then_shown) - (host - then)).abs() > 1.0);
            }
            delay += shown - host;
        }
        let count = pictures.len() as f64;
        Shown {
            uneven: f64::from(uneven) * 100.0 / count,
            delay: delay / count,
        }
    }

    /// Run with `--nocapture` for the table the constants come from.
    #[test]
    fn motion_follows_the_host_for_a_small_wait() {
        let scenarios = [
            // name, fps, how much the game's own gaps vary, jitter, spikes, screen
            ("60 fps, wired", 60.0, 1.0, 0.3, None, 144),
            ("60 fps, Wi-Fi", 60.0, 1.0, 1.0, Some((0.02, 15.0)), 144),
            ("60 fps, bad Wi-Fi", 60.0, 1.0, 2.5, Some((0.05, 25.0)), 144),
            ("83 fps game, Wi-Fi", 83.0, 2.0, 1.0, Some((0.02, 15.0)), 144),
            ("116 fps on 120 Hz, wired", 116.0, 0.1, 0.3, None, 120),
            ("116 fps on 120 Hz, Wi-Fi", 116.0, 0.1, 1.0, Some((0.02, 15.0)), 120),
            ("138 fps on 144 Hz, Wi-Fi", 138.0, 0.1, 1.0, Some((0.02, 15.0)), 144),
            ("40 fps, wired", 40.0, 3.0, 0.3, None, 144),
        ];
        println!("uneven gaps %, delay ms:   at once | in the host's rhythm");
        for (name, fps, game_ms, jitter_ms, spikes, hz) in scenarios {
            let pictures = stream(120.0, fps, game_ms, jitter_ms, spikes);
            let now = on_screen(&pictures, hz, true, false);
            let paced = on_screen(&pictures, hz, true, true);
            println!(
                "{name:26} {:5.1} {:5.2} | {:5.1} {:5.2}  {:+.2} ms",
                now.uneven,
                now.delay,
                paced.uneven,
                paced.delay,
                paced.delay - now.delay
            );
            assert!(paced.uneven < now.uneven * 0.55, "{name}: more even");
            assert!(paced.delay < now.delay + 2.0, "{name}: for a small wait");
        }
    }

    #[test]
    fn it_leaves_the_pictures_alone_where_waiting_does_not_help() {
        let start = Instant::now();
        // 60 a second, every third 3 ms late; the time wraps on the way.
        let run = |pictures: u64, variable: bool, hz: u32| {
            let mut pacer = HostPacer::new(start);
            let mut last = Pacing::NoTime;
            for n in 0..pictures {
                let late = if n % 3 == 0 { 3_000 } else { 0 };
                let ready = start + Duration::from_micros(n * 1_000_000 / 60 + late);
                last = pacer.show(
                    Some((u32::MAX - 9_000).wrapping_add(n as u32 * 1_500)),
                    ready,
                    variable,
                    hz,
                );
                if let Pacing::At(due) = last {
                    assert!(due >= ready && due <= ready + LONGEST_WAIT);
                }
            }
            (last, pacer)
        };
        assert!(matches!(run(101, true, 144).0, Pacing::At(_)));
        assert_eq!(run(101, false, 144).0, Pacing::FixedRefresh);
        assert_eq!(run(101, true, 60).0, Pacing::TooFast);
        assert_eq!(run(101, true, 0).0, Pacing::TooFast, "rate not known");
        assert_eq!(run(20, true, 144).0, Pacing::NoTime);

        // Picture 101 comes early and waits; its repeat may not overtake it.
        let (_, mut pacer) = run(101, true, 144);
        let time = |n: u32| Some((u32::MAX - 9_000).wrapping_add(n * 1_500));
        let ready = start + Duration::from_micros(101 * 1_000_000 / 60);
        let Pacing::At(due) = pacer.show(time(101), ready, true, 144) else {
            panic!("not followed");
        };
        assert!(due > ready + Duration::from_millis(2));
        assert_eq!(pacer.show(None, ready, true, 144), Pacing::At(due));
        assert_eq!(pacer.show(None, due, true, 144), Pacing::NoTime);
        // The host's clock starts over: learn again.
        assert_eq!(pacer.show(Some(5), due, true, 144), Pacing::NoTime);
    }

    #[test]
    fn it_says_why_it_never_followed() {
        let now = Instant::now();
        let after = |pictures: &[(Pacing, usize)]| {
            let stats = PacingStats::default();
            for &(pacing, times) in pictures {
                (0..times).for_each(|_| stats.record(pacing, now));
            }
            stats.never_followed()
        };
        assert_eq!(after(&[]), None);
        assert_eq!(after(&[(Pacing::NoTime, 500)]), None);
        assert_eq!(after(&[(Pacing::FixedRefresh, 29)]), None, "a still picture");
        assert_eq!(after(&[(Pacing::FixedRefresh, 30)]), Some(Pacing::FixedRefresh));
        // The first pictures come before the compositor's first answer.
        assert_eq!(
            after(&[(Pacing::NoTime, 30), (Pacing::FixedRefresh, 3), (Pacing::TooFast, 500)]),
            Some(Pacing::TooFast)
        );
        assert_eq!(after(&[(Pacing::FixedRefresh, 500), (Pacing::At(now), 1)]), None);
    }

    /// The connection gets 20 ms slower for good, then as fast as before.
    #[test]
    fn a_change_of_route_never_adds_more_than_the_longest_wait() {
        let start = Instant::now();
        let mut pacer = HostPacer::new(start);
        for n in 0..3_000u64 {
            let route = if (1_000..2_000).contains(&n) { 20_000 } else { 0 };
            let ready = start + Duration::from_micros(n * 10_000 + route);
            let Pacing::At(due) = pacer.show(Some(n as u32 * 900), ready, true, 144) else {
                assert!(n <= ENOUGH as u64, "picture {n}");
                continue;
            };
            assert!(due <= ready + LONGEST_WAIT);
            if n % 1_000 > 900 {
                assert!(due <= ready + Duration::from_micros(100), "nothing to even out at {n}");
            }
        }
    }
}
