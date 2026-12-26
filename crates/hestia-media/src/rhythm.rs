//! Where motion becomes uneven: compares the gaps between pictures by the
//! host's frame times with the gaps between the same pictures as they
//! arrived, were decoded and were shown.
//!
//! The host puts a time on each picture: the RTP timestamp, on a 90 kHz clock
//! that wraps every 13 hours. Only differences are used, so its clock needs no
//! relation to this one. Each stage compares a picture with the one before it
//! *at that stage*: when pacing skips a picture, both gaps span the skip.
//!
//! The host's times aren't the game's. Hermes takes them at capture, and 0.8.1
//! and older move one within a quarter of a frame of a steady beat onto it.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::decode::LatencyHistogram;

/// Ticks of the 90 kHz clock in the longest gap compared, 250 ms. A longer
/// one is a pause, a loss or a restart, not a rhythm.
const LONGEST_GAP: u32 = 90_000 / 4;
/// Fewer gaps than this say nothing about a stream.
const ENOUGH: u64 = 30;

fn micros(ticks: u32) -> u64 {
    u64::from(ticks) * 100 / 9
}

/// The time from one picture to the next by the host.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HostGap {
    Ticks(u32),
    /// Too long to be part of a rhythm.
    Pause,
    /// The time stood still or ran backwards.
    Odd,
}

impl HostGap {
    fn between(then: u32, now: u32) -> Self {
        match now.wrapping_sub(then) {
            0 => Self::Odd,
            ticks if ticks <= LONGEST_GAP => Self::Ticks(ticks),
            ticks if ticks <= i32::MAX as u32 => Self::Pause,
            _ => Self::Odd,
        }
    }
}

/// The last new picture at one stage: the host's time for it, and when it got
/// there.
#[derive(Clone, Copy, Debug, Default)]
pub struct LastPicture(Option<(u32, Instant)>);

/// How far the gaps at one stage are from the host's.
#[derive(Debug, Default)]
pub struct GapStats {
    off_host: LatencyHistogram,
}

impl GapStats {
    /// A picture reached this stage. One without a host time (a repeat of the
    /// picture before it) shows no motion and is passed over.
    pub fn record(&self, last: &mut LastPicture, host_time: Option<u32>, at: Instant) {
        let Some(now) = host_time else { return };
        if let Some((then, then_at)) = last.0.replace((now, at)) {
            self.record_gap(then, now, at.saturating_duration_since(then_at));
        }
    }

    /// Two pictures with these host times were `between` apart at this stage.
    pub(crate) fn record_gap(&self, then: u32, now: u32, between: Duration) {
        if let HostGap::Ticks(ticks) = HostGap::between(then, now) {
            self.off_host
                .record(between.abs_diff(Duration::from_micros(micros(ticks))));
        }
    }

    /// Forgets every gap: the times they came from were wrong.
    pub fn clear(&self) {
        self.off_host.clear();
    }

    /// How many gaps were off by more than `limit` (a multiple of 250 µs, at
    /// most 64 ms), and how many were compared.
    pub fn over(&self, limit: Duration) -> (u64, u64) {
        self.off_host.over(limit)
    }

    fn uneven(&self, limit: Duration) -> Uneven {
        Uneven::of(&self.off_host, limit)
    }
}

/// How even the host's own times are, over every new picture that arrived.
#[derive(Debug, Default)]
struct HostTimes {
    /// How much each gap differs from the one before it.
    change: LatencyHistogram,
    odd: AtomicU64,
    /// The compared gaps added up by the host's times, and as they arrived:
    /// about the same when the host's times are on a 90 kHz clock.
    host_us: AtomicU64,
    arrived_us: AtomicU64,
}

/// One stream's pictures up to the decoder's output. [`Self::report`] adds
/// the stage that shows them.
#[derive(Debug, Default)]
pub struct FrameRhythm {
    pub(crate) fps: AtomicU32,
    host: HostTimes,
    arrived: GapStats,
    pub(crate) decoded: GapStats,
}

/// The receive thread's side of [`FrameRhythm`].
#[derive(Debug, Default)]
pub(crate) struct Arrivals {
    last: LastPicture,
    last_number: Option<u32>,
    /// A picture was lost since the last new one.
    lost: bool,
    /// The host's gap before the last new picture, unless one was lost in it.
    last_gap: Option<u32>,
}

impl Arrivals {
    pub(crate) fn record(&mut self, rhythm: &FrameRhythm, number: u32, host_time: Option<u32>, at: Instant) {
        let previous_number = self.last_number.replace(number);
        self.lost |= previous_number.is_some_and(|previous| previous.wrapping_add(1) != number);
        let Some(now) = host_time else { return };
        // The gap over a lost picture isn't one the host made, but it is
        // still the same pair of pictures here as there.
        let lost = std::mem::take(&mut self.lost);
        let before = self.last_gap.take();
        if let Some((then, then_at)) = self.last.0 {
            match HostGap::between(then, now) {
                HostGap::Ticks(ticks) => {
                    let host = &rhythm.host;
                    let arrived = at.saturating_duration_since(then_at);
                    host.host_us.fetch_add(micros(ticks), Ordering::Relaxed);
                    host.arrived_us.fetch_add(arrived.as_micros() as u64, Ordering::Relaxed);
                    if !lost {
                        if let Some(before) = before {
                            host.change
                                .record(Duration::from_micros(micros(ticks.abs_diff(before))));
                        }
                        self.last_gap = Some(ticks);
                    }
                }
                HostGap::Pause => {}
                HostGap::Odd => {
                    rhythm.host.odd.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        rhythm.arrived.record(&mut self.last, host_time, at);
    }
}

#[derive(Clone, Copy, Debug)]
struct Uneven {
    gaps: u64,
    of: u64,
}

impl Uneven {
    fn of(histogram: &LatencyHistogram, limit: Duration) -> Self {
        let (gaps, of) = histogram.over(limit);
        Self { gaps, of }
    }

    fn enough(self) -> bool {
        self.of >= ENOUGH
    }

    /// More than one gap in a hundred, which is a hitch every second or two.
    fn notable(self) -> bool {
        self.gaps * 100 > self.of
    }

    /// At least half as large a share as `other`'s.
    fn explains(self, other: Self) -> bool {
        self.enough()
            && 2 * u128::from(self.gaps) * u128::from(other.of) >= u128::from(other.gaps) * u128::from(self.of)
    }
}

impl FrameRhythm {
    /// Half a frame, up to the next quarter of a millisecond (the histogram's
    /// step). Hermes can move two times a quarter of a frame each, so a
    /// smaller difference may be its rounding; and a display that isn't at a
    /// multiple of the stream's rate has to be off by a little.
    fn limit(&self) -> Duration {
        let fps = match self.fps.load(Ordering::Relaxed) {
            0 => 60,
            fps => fps.max(10),
        };
        Duration::from_micros((500_000 / u64::from(fps) + 1).next_multiple_of(250))
    }

    /// Why the host's times can't be used, if they can't.
    fn unusable(&self) -> Option<&'static str> {
        let gaps = self.arrived.uneven(self.limit());
        let odd = self.host.odd.load(Ordering::Relaxed);
        if odd >= ENOUGH && odd * 4 > gaps.of {
            return Some("the host's frame times stand still or run backwards");
        }
        if !gaps.enough() {
            return Some("too few pictures with a frame time from the host");
        }
        let host = self.host.host_us.load(Ordering::Relaxed);
        let arrived = self.host.arrived_us.load(Ordering::Relaxed);
        // Over a whole stream both add up to the time it took.
        if host * 4 < arrived * 3 || arrived * 4 < host * 3 {
            return Some("the host's frame times don't run at the expected speed");
        }
        None
    }

    /// For the stream report. `shown` is the stage that puts pictures on the
    /// screen; `not_shown` says why when it has nothing to tell.
    pub fn report(&self, shown: &GapStats, not_shown: &str) -> Vec<(&'static str, String)> {
        if let Some(why) = self.unusable() {
            return vec![("uneven motion", format!("cannot tell ({why})"))];
        }
        let limit = self.limit();
        let ms = limit.as_secs_f64() * 1000.0;
        let host = Uneven::of(&self.host.change, limit);
        let (arrived, decoded, on_screen) = (
            self.arrived.uneven(limit),
            self.decoded.uneven(limit),
            shown.uneven(limit),
        );
        let not_shown = if on_screen.of > 0 {
            "too few pictures with a time on screen"
        } else {
            not_shown
        };
        let mut summary = verdict(host, arrived, decoded, on_screen, not_shown);
        // A skipped picture leaves the gaps true to the host's times, but it
        // is missing from the motion all the same.
        let missing = Uneven {
            gaps: arrived.of.saturating_sub(on_screen.of),
            of: arrived.of,
        };
        if on_screen.enough() && missing.notable() {
            summary += &format!(
                "; {} of {} new pictures were skipped or have no time on screen",
                missing.gaps, missing.of
            );
        }
        let mut rows = vec![("uneven motion", summary)];
        rows.push((
            "host's frame times",
            format!(
                "uneven gaps (more than {ms:.2} ms longer or shorter than the one before): {} of {}{}",
                host.gaps,
                host.of,
                percentiles(&self.host.change)
            ),
        ));
        for (label, stats, uneven) in [
            ("as pictures arrive", &self.arrived, arrived),
            ("as they are decoded", &self.decoded, decoded),
            ("as they are shown", shown, on_screen),
        ] {
            rows.push((
                label,
                if uneven.of == 0 && label == "as they are shown" {
                    format!("cannot tell ({not_shown})")
                } else {
                    format!(
                        "uneven gaps (more than {ms:.2} ms off the host's rhythm): {} of {}{}",
                        uneven.gaps,
                        uneven.of,
                        percentiles(&stats.off_host)
                    )
                },
            ));
        }
        rows.push((
            "note",
            "the host's times are not the game's: Hermes 0.8.1 and older move those close to a steady beat onto \
             it, which can hide unevenness of the game"
                .to_owned(),
        ));
        rows
    }
}

fn percentiles(histogram: &LatencyHistogram) -> String {
    histogram
        .summary()
        .map_or_else(String::new, |summary| format!("; off by {summary}"))
}

/// The one line that says where unevenness comes from.
fn verdict(host: Uneven, arrived: Uneven, decoded: Uneven, shown: Uneven, not_shown: &str) -> String {
    // The last stage that can tell is what reached the user.
    let (last, whole_way) = if shown.enough() {
        (shown, true)
    } else if decoded.enough() {
        (decoded, false)
    } else {
        (arrived, false)
    };
    let place = if arrived.explains(last) {
        "already there when the pictures arrive (host encoding, sending or the network)"
    } else if decoded.explains(last) || !whole_way {
        "there once they are decoded"
    } else {
        "between decoding and the screen"
    };
    let text = match (host.notable(), last.notable()) {
        (false, false) => "little, both in the host's times and after them".to_owned(),
        (true, false) => "already in the host's times, little is added after them".to_owned(),
        (false, true) => format!("added after the host's times, {place}"),
        (true, true) => format!("already in the host's times, and more is added after them, {place}"),
    };
    if whole_way {
        text
    } else {
        format!("{text}; cannot tell what the way to the screen adds ({not_shown})")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feeds a 60 fps stream. Each picture: the host's time in ms, and when
    /// it was shown in ms (`None`: skipped). They arrive and are decoded in
    /// the host's rhythm.
    struct Stream {
        rhythm: FrameRhythm,
        shown: GapStats,
    }

    impl Stream {
        fn new(first: u32, pictures: impl IntoIterator<Item = (f64, Option<f64>)>) -> Self {
            Self::arriving(first, pictures.into_iter().map(|(host, shown)| (host, host, shown)))
        }

        fn arriving(first: u32, pictures: impl IntoIterator<Item = (f64, f64, Option<f64>)>) -> Self {
            let stream = Self {
                rhythm: FrameRhythm::default(),
                shown: GapStats::default(),
            };
            stream.rhythm.fps.store(60, Ordering::Relaxed);
            let start = Instant::now();
            let at = |ms: f64| start + Duration::from_secs_f64((ms + 5.0) / 1000.0);
            let mut arrivals = Arrivals::default();
            let (mut decoded, mut shown_last) = Default::default();
            for (number, (host, arrived, shown)) in (0..).zip(pictures) {
                let time = Some(first.wrapping_add((host * 90.0).round() as u32));
                arrivals.record(&stream.rhythm, number, time, at(arrived));
                stream.rhythm.decoded.record(&mut decoded, time, at(arrived + 3.0));
                if let Some(shown) = shown {
                    stream.shown.record(&mut shown_last, time, at(shown));
                }
            }
            stream
        }

        fn row(&self, label: &str) -> String {
            let rows = self.rhythm.report(&self.shown, "no compositor feedback");
            let row = rows.into_iter().find(|(name, _)| *name == label);
            row.unwrap_or_else(|| panic!("no row {label}")).1
        }
    }

    const FRAME: f64 = 1000.0 / 60.0;

    fn beat(number: u32) -> f64 {
        f64::from(number) * FRAME
    }

    #[test]
    fn the_clock_wraps_and_odd_or_long_gaps_are_not_compared() {
        assert_eq!(HostGap::between(u32::MAX - 499, 1000), HostGap::Ticks(1500));
        assert_eq!(HostGap::between(7, 7), HostGap::Odd);
        assert_eq!(HostGap::between(1500, 0), HostGap::Odd);
        assert_eq!(HostGap::between(0, LONGEST_GAP), HostGap::Ticks(LONGEST_GAP));
        assert_eq!(HostGap::between(0, LONGEST_GAP + 1), HostGap::Pause);
        assert_eq!(micros(1500), 16_666);
    }

    #[test]
    fn an_even_stream_is_even_across_the_wrap() {
        let stream = Stream::new(u32::MAX - 150_000, (0..200).map(|n| (beat(n), Some(beat(n) + 9.0))));
        assert_eq!(
            stream.row("uneven motion"),
            "little, both in the host's times and after them"
        );
        assert_eq!(
            stream.row("host's frame times"),
            "uneven gaps (more than 8.50 ms longer or shorter than the one before): 0 of 198; \
             off by p50 0.00 / p95 0.00 / p99 0.00 ms (198 samples)"
        );
        assert!(
            stream
                .row("as they are shown")
                .starts_with("uneven gaps (more than 8.50 ms off the host's rhythm): 0 of 199;")
        );
        assert!(stream.row("note").contains("not the game's"));
    }

    #[test]
    fn a_steady_host_with_an_uneven_display_is_blamed_on_the_way_to_the_screen() {
        // Every tenth picture is shown a refresh late: a long and a short gap.
        let late = |n: u32| if n % 10 == 5 { FRAME } else { 0.0 };
        let stream = Stream::new(0, (0..201).map(|n| (beat(n), Some(beat(n) + late(n)))));
        assert_eq!(
            stream.row("uneven motion"),
            "added after the host's times, between decoding and the screen"
        );
        assert!(stream.row("host's frame times").contains(": 0 of 199;"));
        assert!(stream.row("as pictures arrive").contains(": 0 of 200;"));
        assert!(stream.row("as they are shown").contains(": 40 of 200;"));
    }

    #[test]
    fn an_uneven_host_shown_faithfully_is_blamed_on_the_host() {
        // 16.7 and 33.3 ms in turn, shown just like that.
        let time = |n: u32| beat(n + n / 2);
        let stream = Stream::new(0, (0..200).map(|n| (time(n), Some(time(n) + 9.0))));
        assert_eq!(
            stream.row("uneven motion"),
            "already in the host's times, little is added after them"
        );
        assert!(stream.row("host's frame times").contains(": 198 of 198;"));
        assert!(stream.row("as they are shown").contains(": 0 of 199;"));
    }

    #[test]
    fn an_uneven_host_and_an_uneven_display_are_both_named() {
        let time = |n: u32| beat(n + n / 2);
        let late = |n: u32| if n % 10 == 5 { FRAME } else { 0.0 };
        let stream = Stream::new(0, (0..200).map(|n| (time(n), Some(time(n) + late(n)))));
        assert_eq!(
            stream.row("uneven motion"),
            "already in the host's times, and more is added after them, between decoding and the screen"
        );
    }

    #[test]
    fn unevenness_that_arrives_is_not_blamed_on_the_display() {
        let late = |n: u32| if n % 10 == 5 { 12.0 } else { 0.0 };
        let stream = Stream::arriving(
            0,
            (0..200).map(|n| (beat(n), beat(n) + late(n), Some(beat(n) + late(n) + 9.0))),
        );
        assert_eq!(
            stream.row("uneven motion"),
            "added after the host's times, already there when the pictures arrive \
             (host encoding, sending or the network)"
        );
        // Pacing that evens it out again leaves nothing to blame.
        let stream = Stream::arriving(0, (0..200).map(|n| (beat(n), beat(n) + late(n), Some(beat(n) + FRAME))));
        assert_eq!(
            stream.row("uneven motion"),
            "little, both in the host's times and after them"
        );
    }

    #[test]
    fn a_skipped_picture_is_compared_over_the_same_pair() {
        // Every third picture is never shown; the others are shown in time.
        let stream = Stream::new(0, (0..200).map(|n| (beat(n), (n % 3 != 1).then_some(beat(n) + 9.0))));
        assert!(stream.row("as they are shown").contains(": 0 of 132;"));
        assert_eq!(
            stream.row("uneven motion"),
            "little, both in the host's times and after them; \
             67 of 199 new pictures were skipped or have no time on screen"
        );
    }

    #[test]
    fn repeats_pauses_and_losses_are_not_the_hosts_unevenness() {
        let rhythm = FrameRhythm::default();
        let mut arrivals = Arrivals::default();
        let start = Instant::now();
        let mut record = |number: u32, host_ms: f64, repeat: bool| {
            let time = (!repeat).then_some((host_ms * 90.0).round() as u32);
            let at = start + Duration::from_secs_f64(host_ms / 1000.0);
            arrivals.record(&rhythm, number, time, at);
        };
        record(0, 0.0, false);
        record(1, 16.0, false);
        // The host repeats a picture on its own clock, then goes on.
        record(2, 25.0, true);
        record(3, 32.0, false);
        // Pictures 4 and 5 are lost.
        record(6, 80.0, false);
        record(7, 96.0, false);
        // Nothing moves for a while.
        record(8, 1096.0, false);
        record(9, 1112.0, false);
        record(10, 1128.0, false);
        let limit = rhythm.limit();
        let change = Uneven::of(&rhythm.host.change, limit);
        assert_eq!((change.gaps, change.of), (0, 2));
        let arrived = rhythm.arrived.uneven(limit);
        assert_eq!((arrived.gaps, arrived.of), (0, 6));
        assert_eq!(rhythm.host.odd.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn odd_host_times_cannot_tell() {
        let shown = |n: u32| Some(beat(n));
        // Always the same time, as hosts without frame times send.
        let stream = Stream::arriving(0, (0..200).map(|n| (0.0, beat(n), shown(n))));
        assert_eq!(
            stream.row("uneven motion"),
            "cannot tell (the host's frame times stand still or run backwards)"
        );
        // Milliseconds instead of 90 kHz.
        let stream = Stream::arriving(0, (0..200).map(|n| (beat(n) / 90.0, beat(n), shown(n))));
        assert_eq!(
            stream.row("uneven motion"),
            "cannot tell (the host's frame times don't run at the expected speed)"
        );
        // Nanoseconds: every gap looks like a pause.
        let stream = Stream::arriving(0, (0..100).map(|n| (beat(n) * 1e6 / 90.0, beat(n), shown(n))));
        assert_eq!(
            stream.row("uneven motion"),
            "cannot tell (too few pictures with a frame time from the host)"
        );
        // A stream that only just began.
        let stream = Stream::new(0, (0..20).map(|n| (beat(n), shown(n))));
        assert_eq!(stream.rhythm.report(&stream.shown, "").len(), 1);
    }

    #[test]
    fn without_shown_times_the_line_stops_at_the_decoder() {
        let stream = Stream::new(0, (0..200).map(|n| (beat(n), None)));
        assert_eq!(
            stream.row("uneven motion"),
            "little, both in the host's times and after them; \
             cannot tell what the way to the screen adds (no compositor feedback)"
        );
        assert_eq!(stream.row("as they are shown"), "cannot tell (no compositor feedback)");
        let stream = Stream::new(0, (0..200).map(|n| (beat(n), (n < 9).then_some(beat(n)))));
        assert!(
            stream
                .row("uneven motion")
                .ends_with("(too few pictures with a time on screen)")
        );
    }

    #[test]
    fn the_limit_follows_the_frame_rate() {
        let rhythm = FrameRhythm::default();
        for (fps, us) in [
            (0, 8_500),
            (30, 16_750),
            (60, 8_500),
            (120, 4_250),
            (240, 2_250),
            (1, 50_250),
        ] {
            rhythm.fps.store(fps, Ordering::Relaxed);
            assert_eq!(rhythm.limit(), Duration::from_micros(us), "{fps} fps");
        }
    }
}
