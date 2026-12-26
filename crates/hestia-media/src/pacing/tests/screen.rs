//! The schedule against a simulated display: a compositor that takes, at a
//! fixed time before each refresh, the newest released picture that is due,
//! and reports afterwards when it was on screen.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use super::super::*;
use crate::direct_video_stats::DirectVideoStats;

const MS: i64 = 1_000_000;
const PERIOD: i64 = 16_666_667;
const PICTURES: i64 = 60 * 60;

struct Screen {
    /// How long before a refresh a picture must be released to make it.
    lead: i64,
    /// How far the vsync timestamps are after the real refreshes.
    vsync_late: i64,
    /// Added to the render times it reports; `None`: it reports none.
    render_error: Option<i64>,
    /// The lead during the first second.
    first_lead: i64,
}

#[derive(Debug, Default)]
struct Shown {
    lost_percent: f64,
    /// Decoded to on screen, median.
    delay: i64,
}

/// 47 pictures per second from a 60 Hz source, decoded in 10 to 22 ms.
fn show(screen: &Screen) -> Shown {
    let mut random = 1u64;
    let mut draw = |range: i64| {
        random = random.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        ((random >> 33) as i64) % range
    };
    let mut decoded = VecDeque::new();
    let mut captured = 1_000 * MS;
    for _ in 0..PICTURES {
        captured += if draw(100) < 28 { 2 * PERIOD } else { PERIOD };
        let earliest = decoded.back().map_or(0, |last| last + 4 * MS);
        decoded.push_back((captured + 10 * MS + draw(5 * MS) + draw(5 * MS) + draw(2 * MS)).max(earliest));
    }

    let mut schedule = ReleaseSchedule::default();
    let mut waiting: VecDeque<(i64, i64, i64)> = VecDeque::new();
    let mut reports = VecDeque::new();
    let mut delays = Vec::new();
    let mut last_timestamp = 0;
    let mut refresh = 1_000 * MS;
    let end = decoded.back().unwrap() + 200 * MS;
    let mut now = refresh;
    while now < end {
        now += 2 * MS;
        let lead = |refresh| {
            if refresh < 2_000 * MS {
                screen.first_lead
            } else {
                screen.lead
            }
        };
        while refresh - lead(refresh) <= now {
            let mut taken = None;
            while let Some(picture) = waiting.pop_front_if(|(_, _, timestamp)| *timestamp <= refresh) {
                taken = Some(picture);
            }
            if let Some((pts, decoded, _)) = taken {
                delays.push(refresh - decoded);
                if let Some(error) = screen.render_error {
                    reports.push_back((refresh + 10 * MS, pts, refresh + error));
                }
            }
            refresh += PERIOD;
        }
        let vsync = now - (now - screen.vsync_late - 1_000 * MS).rem_euclid(PERIOD);
        while let Some((_, pts, render)) = reports.pop_front_if(|(at, _, _)| *at <= now) {
            schedule.rendered(pts, render, vsync, PERIOD);
        }
        while let Some(at) = decoded.pop_front_if(|at| *at <= now) {
            let slot = schedule.next(now, vsync, PERIOD).unwrap().slot;
            assert!(slot.timestamp_ns > last_timestamp, "a release out of order");
            last_timestamp = slot.timestamp_ns;
            let pts = decoded.len() as i64;
            waiting.push_back((pts, at, slot.timestamp_ns));
            schedule.released(slot);
            schedule.expect_render(pts, now, slot);
        }
    }
    assert_eq!(schedule.restarts(), 0);
    delays.sort_unstable();
    Shown {
        lost_percent: 100.0 - delays.len() as f64 * 100.0 / PICTURES as f64,
        delay: delays[delays.len() / 2],
    }
}

#[test]
fn a_tv_that_needs_a_whole_refresh_loses_almost_nothing() {
    for vsync_late in [0, 1, 4, 8, 12] {
        let shown = show(&Screen {
            lead: 15_700_000,
            vsync_late: vsync_late * MS,
            render_error: Some(0),
            first_lead: 15_700_000,
        });
        assert!(shown.lost_percent < 1.5, "vsync {vsync_late} ms late: {shown:?}");
        assert!(shown.delay < 33 * MS, "vsync {vsync_late} ms late: {shown:?}");
    }
}

#[test]
fn a_slow_first_second_does_not_end_the_learning() {
    for first_lead in [45, 50, 60] {
        let shown = show(&Screen {
            lead: 15_700_000,
            vsync_late: 4 * MS,
            render_error: Some(0),
            first_lead: first_lead * MS,
        });
        assert!(shown.lost_percent < 2.5, "first {first_lead} ms: {shown:?}");
    }
}

#[test]
fn a_phone_keeps_its_low_delay() {
    for vsync_late in [0, 2] {
        let shown = show(&Screen {
            lead: 4 * MS,
            vsync_late: vsync_late * MS,
            render_error: Some(0),
            first_lead: 4 * MS,
        });
        assert!(shown.lost_percent < 0.2, "vsync {vsync_late} ms late: {shown:?}");
        assert!(shown.delay < 21 * MS, "vsync {vsync_late} ms late: {shown:?}");
    }
}

#[test]
fn render_times_that_explain_nothing_are_ignored() {
    let phone = |render_error| {
        show(&Screen {
            lead: 4 * MS,
            vsync_late: MS,
            render_error,
            first_lead: 4 * MS,
        })
    };
    let without = phone(None);
    // Reported so late that a picture timed by them misses its refresh.
    for error in [10 * MS, 5_000 * MS] {
        let shown = phone(Some(error));
        assert!((shown.delay - without.delay).abs() <= MS, "{shown:?}, {without:?}");
        assert!(
            shown.lost_percent <= without.lost_percent + 0.5,
            "{shown:?}, {without:?}"
        );
    }
}

/// A codec that calls back at once with the time it was given (AOSP's default)
/// must not move the releases. It comes through the same accounting as on a
/// device. Five minutes at 60 fps, each picture `after_vsync(pts)` after a
/// vsync timestamp; then real times. Returns how many pictures were not
/// released by the start values.
fn moved_by_repeats(after_vsync: impl Fn(i64) -> i64) -> i32 {
    let begin = Instant::now();
    let stats = DirectVideoStats::default();
    stats.begin_codec(1, 60, begin);
    stats.enable_callbacks(1);
    stats.set_clock(begin, 1_000 * MS);
    let mut schedule = ReleaseSchedule::default();
    let mut moved = 0;
    let mut show = |pts: i64, repeats: bool| {
        let now = 1_000 * MS + pts * PERIOD + after_vsync(pts);
        let vsync = now - (now - 1_000 * MS).rem_euclid(PERIOD);
        for (pts, render_ns) in stats.take_rendered(1) {
            schedule.rendered(pts, render_ns, vsync, PERIOD);
        }
        if stats.repeats_requested_times() {
            schedule.forget_renders();
        }
        let slot = schedule.next(now, vsync, PERIOD).unwrap().slot;
        schedule.released(slot);
        schedule.expect_render(pts, now, slot);
        let at = |ns: i64| begin + Duration::from_nanos((ns - 1_000 * MS) as u64);
        stats.expect_callback(1, pts, at(now), slot.timestamp_ns, Some((pts * 1_500) as u32));
        // Refreshes are 3 ms after the vsync timestamps.
        let real = slot.timestamp_ns + (vsync + 3 * MS - slot.timestamp_ns).rem_euclid(PERIOD);
        let (render_ns, arrival) = if repeats {
            (slot.timestamp_ns, now + MS)
        } else {
            (real, real + MS)
        };
        stats.callback(1, pts, render_ns, at(arrival));
        schedule.display.timing(PERIOD)
    };
    for pts in 0..5 * PICTURES {
        moved += i32::from(show(pts, true) != (0, PERIOD / 2));
    }
    // None of the repeated times is left in the statistics.
    let kept = stats.report(begin + Duration::from_secs(300));
    let kept = |label: &str| kept.iter().any(|(at, _)| *at == label);
    assert!(kept("real display times"));
    assert!(!kept("codec render timestamp intervals"));
    assert!(!kept("visible buffer release to render (system clock)"));
    assert_eq!(stats.rendered.over(Duration::from_millis(1)), (0, 0));
    // Real ones that come later are learned from.
    let mut timing = (0, 0);
    for pts in 5 * PICTURES..5 * PICTURES + 100 {
        timing = show(pts, false);
    }
    assert!((timing.0 - 3 * MS).abs() < MS / 10, "{timing:?}");
    moved
}

#[test]
fn render_times_that_repeat_the_release_time_teach_nothing() {
    assert_eq!(moved_by_repeats(|pts| 5 * MS + pts * 7 % 6 * MS), 0);
    // Soon after a vsync a wrong offset would stay: the times it leads to are
    // before the release, and those are not learned from.
    for after in [MS, 3 * MS] {
        assert_eq!(moved_by_repeats(|_| after), 0);
    }
    // The time asked for is just after the release, so the first repeats look
    // possible and are learned from. That moves one picture and gives them away.
    assert_eq!(moved_by_repeats(|pts| 7_600_000 + pts * 7 % 5 * 100_000), 1);
}
