//! Per-stream accounting for the Android direct MediaCodec output.
//!
//! A missing callback is not proof that a frame was dropped. Keep outstanding
//! releases separate from explicit discards and time decoder-output gaps even
//! when there are no render timestamps.

use std::collections::VecDeque;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use log::warn;

use crate::decode::LatencyHistogram;
use crate::rhythm::GapStats;

const MAX_PENDING: usize = 1024;
/// Render times kept for the pacing to collect.
const MAX_RENDERED: usize = 64;
const CALLBACK_GRACE: Duration = Duration::from_secs(5);
/// A release gap at least this long is a visible hitch: the log names the
/// moment so a report can be matched against the host log.
const HITCH_INTERVAL: Duration = Duration::from_millis(100);
/// A render time further than this from its release time is on another
/// clock (some devices' codecs report one), not a measurement.
const PLAUSIBLE_RENDER_DELAY: Duration = Duration::from_secs(1);

/// A visible release awaiting its render callback.
#[derive(Clone, Copy, Debug)]
struct Pending {
    pts: i64,
    released_at: Instant,
    /// The system time (CLOCK_MONOTONIC, ns) the picture was released for,
    /// 0 when the release named none.
    target_ns: i64,
    /// See `EncodedFrame::host_time`.
    host_time: Option<u32>,
}

#[derive(Debug, Default)]
pub struct DirectVideoStats {
    state: Mutex<State>,
    /// The gaps between rendered pictures against the host's.
    pub rendered: GapStats,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct DirectVideoCounts {
    pub visible_outputs: Option<u64>,
    pub visible_releases: Option<u64>,
    pub discarded: u64,
}

#[derive(Debug, Default)]
struct State {
    codec: Option<usize>,
    callbacks: bool,
    ever_active: bool,
    ever_measured: bool,
    period_ns: u64,
    output_transfer: Option<i32>,
    pending: VecDeque<Pending>,
    /// Pictures and their render times since the pacing last asked.
    rendered: VecDeque<(i64, i64)>,
    outputs: u64,
    released: u64,
    tracked: u64,
    discarded: u64,
    hidden: u64,
    failed: u64,
    matched: u64,
    aged_out: u64,
    retired: u64,
    unmatched: u64,
    last_visible_release: Option<Instant>,
    visible_release_intervals: LatencyHistogram,
    longest_visible_release_interval: Duration,
    visible_release_intervals_over_100ms: u64,
    last_render_ns: Option<i64>,
    /// The host's time and the render time of the last new picture.
    last_new: Option<(u32, i64)>,
    intervals: LatencyHistogram,
    interval_count: u64,
    uneven: u64,
    worst: Duration,
    callback_delay: LatencyHistogram,
    release_to_render: LatencyHistogram,
    implausible_render_times: u64,
    last_output: Option<Instant>,
    worst_output_gap: Duration,
}

impl State {
    fn observe_output_gap(&mut self, now: Instant) {
        if let Some(previous) = self.last_output {
            self.worst_output_gap = self.worst_output_gap.max(now.saturating_duration_since(previous));
        }
    }

    fn reset_render(&mut self, now: Instant) {
        self.last_render_ns = None;
        self.last_new = None;
        self.expire(now);
        self.retired += self.pending.len() as u64;
        self.pending.clear();
        self.rendered.clear();
    }

    fn finish_output(&mut self, now: Instant) {
        self.observe_output_gap(now);
        self.last_output = None;
        self.last_visible_release = None;
        self.reset_render(now);
    }

    fn expire(&mut self, now: Instant) {
        while self
            .pending
            .front()
            .is_some_and(|pending| now.saturating_duration_since(pending.released_at) > CALLBACK_GRACE)
        {
            self.pending.pop_front();
            self.aged_out += 1;
        }
    }
}

impl DirectVideoStats {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(crate) fn begin_codec(&self, id: usize, fps: u32, now: Instant) {
        let mut s = self.lock();
        s.finish_output(now);
        s.codec = Some(id);
        s.output_transfer = None;
        s.callbacks = false;
        s.ever_active = true;
        s.period_ns = 1_000_000_000 / u64::from(fps.max(1));
    }

    pub(crate) fn report_output_transfer(&self, id: usize, transfer: Option<i32>) {
        let mut s = self.lock();
        if s.codec == Some(id) {
            s.output_transfer = transfer.filter(|&value| value != 0);
        }
    }

    pub(crate) fn enable_callbacks(&self, id: usize) {
        let mut s = self.lock();
        if s.codec == Some(id) {
            s.callbacks = true;
            s.ever_measured = true;
        }
    }

    pub(crate) fn surface_changed(&self, id: usize, now: Instant) {
        let mut s = self.lock();
        if s.codec == Some(id) {
            // The decoder may have noticed the change after the surface
            // disappeared. Do not treat that period as visible output time.
            s.last_output = None;
            s.last_visible_release = None;
            s.reset_render(now);
        }
    }

    pub(crate) fn codec_flushed(&self, id: usize, now: Instant) {
        let mut s = self.lock();
        if s.codec == Some(id) {
            // PTS associations are reset, but any continuing decoder-output
            // gap on this surface must still be included in the report.
            s.reset_render(now);
        }
    }

    pub(crate) fn end_codec(&self, id: usize, now: Instant) {
        let mut s = self.lock();
        if s.codec == Some(id) {
            s.finish_output(now);
            s.codec = None;
            s.callbacks = false;
        }
    }

    pub(crate) fn output(&self, id: usize, now: Instant) {
        let mut s = self.lock();
        if s.codec == Some(id) {
            s.outputs += 1;
            s.observe_output_gap(now);
            s.last_output = Some(now);
        }
    }

    /// Called before release: a callback can race the successful return.
    /// `target_ns` is the system time the picture is released for, 0 for none.
    pub(crate) fn expect_callback(&self, id: usize, pts: i64, now: Instant, target_ns: i64, host_time: Option<u32>) {
        let mut s = self.lock();
        if s.codec != Some(id) || !s.callbacks {
            return;
        }
        s.expire(now);
        if s.pending.len() == MAX_PENDING {
            s.pending.pop_front();
            s.aged_out += 1;
        }
        s.pending.push_back(Pending {
            pts,
            released_at: now,
            target_ns,
            host_time,
        });
    }

    pub(crate) fn release_result(&self, id: usize, pts: i64, visible: bool, ok: bool, now: Instant) {
        let mut hitch_ms: Option<u128> = None;
        {
            let mut s = self.lock();
            if s.codec != Some(id) {
                return;
            }
            match (visible, ok) {
                (true, true) => {
                    s.released += 1;
                    if let Some(previous) = s.last_visible_release.replace(now) {
                        let interval = now.saturating_duration_since(previous);
                        s.visible_release_intervals.record(interval);
                        s.longest_visible_release_interval = s.longest_visible_release_interval.max(interval);
                        let hitch = interval >= HITCH_INTERVAL;
                        s.visible_release_intervals_over_100ms += u64::from(hitch);
                        hitch_ms = hitch.then(|| interval.as_millis());
                    }
                    if s.callbacks {
                        s.tracked += 1;
                    }
                }
                (false, true) => {
                    s.hidden += 1;
                    s.last_visible_release = None;
                }
                (_, false) => {
                    s.failed += 1;
                    if visible {
                        s.pending.retain(|pending| pending.pts != pts);
                    }
                }
            }
        }
        if let Some(ms) = hitch_ms {
            // The line's own UTC time pins the hitch so the report can be
            // matched against the host log; logged outside the lock.
            warn!("video hitch: no picture on the display for {ms} ms (picture {pts} ends the gap)");
        }
    }

    pub(crate) fn discard_older(&self, id: usize, visible: bool) {
        let mut s = self.lock();
        if s.codec == Some(id) {
            if visible {
                s.discarded += 1;
            } else {
                s.hidden += 1;
            }
        }
    }

    pub(crate) fn callback(&self, id: usize, pts: i64, render_ns: i64, arrival: Instant) {
        let mut s = self.lock();
        if s.codec != Some(id) || !s.callbacks {
            return;
        }
        let Some(index) = s.pending.iter().position(|pending| pending.pts == pts) else {
            s.unmatched += 1;
            return;
        };
        let pending = s.pending.remove(index).expect("matched pending release");
        s.matched += 1;
        // The codec timestamp can have a different origin on some devices.
        // Use the app clock for release-to-callback and the codec clock only
        // for differences between consecutive render timestamps, and for the
        // release-to-render time when it is plausibly on the release's clock.
        s.callback_delay
            .record(arrival.saturating_duration_since(pending.released_at));
        if render_ns <= 0 {
            return;
        }
        if s.rendered.len() == MAX_RENDERED {
            s.rendered.pop_front();
        }
        s.rendered.push_back((pts, render_ns));
        if pending.target_ns > 0 {
            let delay = render_ns - pending.target_ns;
            if (0..=PLAUSIBLE_RENDER_DELAY.as_nanos() as i64).contains(&delay) {
                s.release_to_render.record(Duration::from_nanos(delay as u64));
            } else {
                s.implausible_render_times += 1;
            }
        }
        if let Some(previous) = s.last_render_ns {
            // An older timestamp can be delivered after a newer one. Keep
            // the latest timestamp as the predecessor for interval sampling.
            if render_ns <= previous {
                return;
            }
            let ns = (render_ns - previous) as u64;
            let interval = Duration::from_nanos(ns);
            s.intervals.record(interval);
            s.interval_count += 1;
            s.uneven += u64::from(u128::from(ns.abs_diff(s.period_ns)) * 10 > u128::from(s.period_ns) * 3);
            s.worst = s.worst.max(interval);
        }
        s.last_render_ns = Some(render_ns);
        if let Some(host_time) = pending.host_time
            && let Some((then, then_ns)) = s.last_new.replace((host_time, render_ns))
        {
            let between = Duration::from_nanos((render_ns - then_ns) as u64);
            self.rendered.record_gap(then, host_time, between);
        }
    }

    /// The pictures shown since the last call, with their render times.
    pub(crate) fn take_rendered(&self, id: usize) -> VecDeque<(i64, i64)> {
        let mut s = self.lock();
        if s.codec != Some(id) {
            return VecDeque::new();
        }
        std::mem::take(&mut s.rendered)
    }

    /// Snapshot decoder outputs, releases, and explicit discards together.
    /// Render callbacks do not determine the discard count.
    pub fn counts(&self) -> DirectVideoCounts {
        let s = self.lock();
        DirectVideoCounts {
            visible_outputs: s.codec.map(|_| s.outputs),
            visible_releases: s.codec.map(|_| s.released),
            discarded: s.discarded,
        }
    }

    pub fn report(&self, now: Instant) -> Vec<(&'static str, String)> {
        let mut s = self.lock();
        if !s.ever_active {
            return Vec::new();
        }
        s.expire(now);
        s.observe_output_gap(now);
        let mut rows = vec![
            ("visible decoder outputs", s.outputs.to_string()),
            ("visible releases", s.released.to_string()),
            ("older output discarded", s.discarded.to_string()),
            ("output discarded while surface was hidden", s.hidden.to_string()),
            ("release failures", s.failed.to_string()),
            (
                "longest visible decoder-output gap, including tail",
                if s.worst_output_gap.is_zero() {
                    "no gap samples".to_owned()
                } else {
                    format!("{:.2} ms", s.worst_output_gap.as_secs_f64() * 1000.0)
                },
            ),
        ];
        if let Some(transfer) = s.output_transfer {
            rows.push(("decoder color transfer", transfer.to_string()));
        }
        if let Some(intervals) = s.visible_release_intervals.summary() {
            rows.push((
                "visible buffer release intervals (app clock)",
                format!(
                    "{intervals}; worst {:.2} ms; {} intervals at least 100 ms",
                    s.longest_visible_release_interval.as_secs_f64() * 1000.0,
                    s.visible_release_intervals_over_100ms,
                ),
            ));
        }
        if s.ever_measured {
            rows.extend([
                ("visible releases with callback tracking", s.tracked.to_string()),
                ("matched render callbacks", s.matched.to_string()),
                (
                    "released but not confirmed on screen",
                    not_confirmed(s.aged_out, s.tracked),
                ),
                ("awaiting callback", s.pending.len().to_string()),
                ("callback tracking expired or full", s.aged_out.to_string()),
                ("unconfirmed at surface, codec or stream end", s.retired.to_string()),
                ("callback without a tracked release", s.unmatched.to_string()),
            ]);
            if let Some(intervals) = s.intervals.summary() {
                rows.push((
                    "codec render timestamp intervals",
                    format!(
                        "{intervals}; worst {:.2} ms; {:.1}% uneven (outside ±30%)",
                        s.worst.as_secs_f64() * 1000.0,
                        s.uneven as f64 * 100.0 / s.interval_count as f64
                    ),
                ));
            }
            if let Some(delay) = s.callback_delay.summary() {
                rows.push(("visible buffer release to callback arrival", delay));
            }
            if let Some(delay) = s.release_to_render.summary() {
                rows.push(("visible buffer release to render (system clock)", delay));
            }
            if s.implausible_render_times > 0 {
                rows.push((
                    "render times on another clock than the release",
                    s.implausible_render_times.to_string(),
                ));
            }
        } else {
            rows.push(("render callbacks", "unavailable".to_owned()));
        }
        rows
    }
}

/// Releases whose render callback never came. Most were replaced by a newer
/// picture for the same refresh, but a callback can also get lost.
fn not_confirmed(expired: u64, tracked: u64) -> String {
    if tracked == 0 {
        return expired.to_string();
    }
    format!(
        "{expired} of {tracked} ({:.1}%)",
        expired as f64 * 100.0 / tracked as f64
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_intervals_capture_a_stall_without_relying_on_codec_timestamps() {
        let stats = DirectVideoStats::default();
        let start = Instant::now();
        stats.begin_codec(1, 60, start);
        stats.enable_callbacks(1);
        for (pts, elapsed_ms) in [(1, 0), (2, 17), (3, 1017)] {
            let now = start + Duration::from_millis(elapsed_ms);
            stats.expect_callback(1, pts, now, 0, None);
            stats.release_result(1, pts, true, true, now);
            stats.callback(1, pts, pts * 16_666_667, now);
        }
        let rows = stats.report(start + Duration::from_millis(1017));
        assert!(rows.iter().any(|(label, value)| {
            *label == "visible buffer release intervals (app clock)"
                && value.contains("(2 samples); worst 1000.00 ms; 1 intervals at least 100 ms")
        }));
        assert!(rows.iter().any(|(label, value)| {
            *label == "codec render timestamp intervals" && value.contains("worst 16.67 ms")
        }));
    }

    #[test]
    fn release_intervals_restart_after_surface_changes() {
        let stats = DirectVideoStats::default();
        let start = Instant::now();
        let later = start + Duration::from_secs(2);
        stats.begin_codec(1, 60, start);
        stats.release_result(1, 1, true, true, start);
        stats.surface_changed(1, later);
        stats.release_result(1, 2, true, true, later);
        stats.release_result(1, 3, true, false, later + Duration::from_millis(1));
        stats.release_result(1, 4, true, true, later + Duration::from_millis(17));
        assert!(stats.report(later).iter().any(|(label, value)| {
            *label == "visible buffer release intervals (app clock)"
                && value.contains("(1 samples); worst 17.00 ms; 0 intervals at least 100 ms")
        }));
    }

    #[test]
    fn late_callbacks_and_failures_do_not_become_display_drops() {
        let stats = DirectVideoStats::default();
        let now = Instant::now();
        stats.begin_codec(1, 60, now);
        stats.enable_callbacks(1);
        for pts in 0..3 {
            stats.expect_callback(1, pts, now, 0, None);
            stats.release_result(1, pts, true, true, now);
        }
        stats.expect_callback(1, 4, now, 0, None);
        stats.release_result(1, 4, true, false, now);
        stats.release_result(1, 5, false, true, now);
        assert_eq!(stats.counts().discarded, 0);
        assert!(
            stats
                .report(now + Duration::from_secs(1))
                .contains(&("awaiting callback", "3".into()))
        );
        let not_confirmed = |value: &str| ("released but not confirmed on screen", value.to_owned());
        // They may still come.
        let soon = stats.report(now + Duration::from_secs(1));
        assert!(soon.contains(&not_confirmed("0 of 3 (0.0%)")));
        for pts in 0..3 {
            stats.callback(
                1,
                pts,
                1_000_000_000 + pts * 16_666_667,
                now + Duration::from_millis(20),
            );
        }
        let s = stats.lock();
        assert_eq!((s.released, s.matched, s.failed, s.hidden), (3, 3, 1, 1));
        assert_eq!(s.interval_count, 2);
        assert_eq!(
            s.callback_delay.summary().as_deref(),
            Some("p50 20.00 / p95 20.00 / p99 20.00 ms (3 samples)")
        );
        assert!(s.pending.is_empty());
        drop(s);
        stats.discard_older(1, true);
        stats.discard_older(1, false);
        assert_eq!(stats.counts().discarded, 1);
        assert_eq!(stats.lock().hidden, 2);
    }

    #[test]
    fn rendered_gaps_are_compared_with_the_hosts_for_the_same_pair() {
        let stats = DirectVideoStats::default();
        let now = Instant::now();
        stats.begin_codec(1, 60, now);
        stats.enable_callbacks(1);
        let render = |pts: i64, host_time: Option<u32>, render_ms: i64| {
            stats.expect_callback(1, pts, now, 0, host_time);
            stats.callback(1, pts, (1_000 + render_ms) * 1_000_000, now);
        };
        render(1, Some(u32::MAX - 899), 0);
        // Picture 2 was discarded; 3 is a repeat; 4 comes 40 ms after 1.
        render(3, None, 20);
        render(4, Some(2_700), 40);
        assert_eq!(stats.rendered.over(Duration::from_millis(1)), (0, 1));
        render(5, Some(4_140), 90);
        assert_eq!(stats.rendered.over(Duration::from_millis(1)), (1, 2));
        // A new surface starts over.
        stats.surface_changed(1, now);
        render(6, Some(5_580), 500);
        assert_eq!(stats.rendered.over(Duration::from_millis(1)), (1, 2));
    }

    #[test]
    fn output_stall_and_tail_are_measured_without_callbacks() {
        let stats = DirectVideoStats::default();
        let now = Instant::now();
        stats.begin_codec(1, 60, now);
        stats.output(1, now);
        stats.codec_flushed(1, now + Duration::from_millis(100));
        stats.output(1, now + Duration::from_secs(2));
        assert_eq!(stats.counts().visible_outputs, Some(2));
        assert_eq!(stats.counts().visible_releases, Some(0));
        assert_eq!(stats.lock().worst_output_gap, Duration::from_secs(2));
        stats.end_codec(1, now + Duration::from_secs(5));
        let s = stats.lock();
        assert_eq!(s.worst_output_gap, Duration::from_secs(3));
        assert_eq!(s.interval_count, 0);
    }

    #[test]
    fn surface_and_codec_boundaries_keep_callbacks_separate() {
        let stats = DirectVideoStats::default();
        let now = Instant::now();
        stats.begin_codec(1, 60, now);
        stats.enable_callbacks(1);
        stats.expect_callback(1, 7, now, 0, None);
        stats.output(1, now);
        stats.surface_changed(1, now + Duration::from_secs(1));
        stats.callback(1, 7, 100, now);
        stats.begin_codec(2, 60, now);
        stats.enable_callbacks(2);
        stats.expect_callback(2, 7, now, 0, None);
        stats.callback(1, 7, 200, now);
        stats.callback(2, 7, 300, now);
        let s = stats.lock();
        assert_eq!((s.retired, s.unmatched, s.matched, s.interval_count), (1, 1, 1, 0));
        assert!(s.worst_output_gap.is_zero());
    }

    #[test]
    fn interval_histogram_keeps_late_samples_and_tracking_is_bounded() {
        let stats = DirectVideoStats::default();
        let now = Instant::now();
        stats.begin_codec(1, 120, now);
        stats.enable_callbacks(1);
        for pts in 0..=65_536 {
            stats.expect_callback(1, pts, now, 0, None);
            stats.callback(1, pts, 1_000_000_000 + pts * 8_333_333, now);
        }
        stats.expect_callback(1, 65_537, now, 0, None);
        stats.callback(1, 65_537, 3_000_000_000 + 65_536 * 8_333_333, now);
        for pts in 100_000..100_000 + MAX_PENDING as i64 + 1 {
            stats.expect_callback(1, pts, now, 0, None);
        }
        assert!(
            stats
                .report(now + CALLBACK_GRACE + Duration::from_millis(1))
                .contains(&("callback tracking expired or full", (MAX_PENDING + 1).to_string()))
        );
        assert!(
            stats
                .report(now)
                .contains(&("released but not confirmed on screen", (MAX_PENDING + 1).to_string()))
        );
        assert!(stats.take_rendered(2).is_empty());
        assert_eq!(stats.take_rendered(1).len(), MAX_RENDERED);
        assert!(stats.take_rendered(1).is_empty());
        let s = stats.lock();
        assert_eq!(s.interval_count, 65_537);
        assert_eq!(s.worst, Duration::from_secs(2));
        assert!(s.pending.is_empty());
    }

    #[test]
    fn unconfirmed_releases_are_given_as_a_share() {
        assert_eq!(not_confirmed(0, 40), "0 of 40 (0.0%)");
        assert_eq!(not_confirmed(4, 40), "4 of 40 (10.0%)");
        assert_eq!(not_confirmed(3, 0), "3");
    }

    #[test]
    fn release_to_render_is_measured_on_the_release_clock_only() {
        let stats = DirectVideoStats::default();
        let now = Instant::now();
        stats.begin_codec(1, 60, now);
        stats.enable_callbacks(1);
        // Released for 5 s on the system clock, rendered 21 ms later.
        stats.expect_callback(1, 1, now, 5_000_000_000, None);
        stats.callback(1, 1, 5_021_000_000, now + Duration::from_millis(25));
        // A codec whose render times are on another clock is not a sample.
        stats.expect_callback(1, 2, now, 5_016_000_000, None);
        stats.callback(1, 2, 90_000_000_000, now + Duration::from_millis(25));
        // Nor is a render before the time it was released for.
        stats.expect_callback(1, 3, now, 5_032_000_000, None);
        stats.callback(1, 3, 5_000_000_000, now + Duration::from_millis(25));
        // A release that named no time gives no sample.
        stats.expect_callback(1, 4, now, 0, None);
        stats.callback(1, 4, 5_050_000_000, now + Duration::from_millis(25));
        let s = stats.lock();
        assert_eq!(
            s.release_to_render.summary().as_deref(),
            Some("p50 21.00 / p95 21.00 / p99 21.00 ms (1 samples)")
        );
        assert_eq!((s.implausible_render_times, s.matched), (2, 4));
    }
}
