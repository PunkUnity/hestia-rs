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
/// A render time this close to the requested one repeats it. A real one never
/// stays within a microsecond of it for long.
const REPEAT_TOLERANCE_NS: i64 = 1_000;
/// This many repeats in a row are looked at together.
const ENOUGH_REPEATS: usize = 30;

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
    /// The same moment on this module's clock and on CLOCK_MONOTONIC.
    clock: Option<(Instant, i64)>,
    /// The latest render times when they all repeat the requested ones, kept
    /// back until it is clear whether they are real.
    repeats: VecDeque<(Pending, i64)>,
    /// One of `repeats` can't be real.
    impossible: bool,
    /// The render times only repeat the requested ones.
    repeating: bool,
    /// Some render time differed from the requested one.
    differed: bool,
    repeated: u64,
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
        self.repeats.clear();
        self.impossible = false;
        self.rendered.clear();
    }

    fn finish_output(&mut self, now: Instant) {
        self.observe_output_gap(now);
        self.last_output = None;
        self.last_visible_release = None;
        self.reset_render(now);
    }

    /// Whether a picture can't have been on screen at `render_ns`: not before
    /// it was released, and not after the system reported it.
    fn cannot_be_real(&self, pending: &Pending, render_ns: i64, arrival: Instant) -> bool {
        self.clock.is_some_and(|(at, at_ns)| {
            let ns = |time: Instant| at_ns + time.saturating_duration_since(at).as_nanos() as i64;
            render_ns <= ns(pending.released_at) || render_ns >= ns(arrival)
        })
    }

    /// The render times that can be used now that this one came. Android's
    /// codecs may call back as soon as a picture is queued and give the time
    /// it was released for (AOSP does unless `render_metrics_enabled` is set).
    /// Such times say nothing about the display. A run of them counts as that
    /// only when at least one can't be real. Until then the 31st and later ones
    /// are passed on; [`DirectVideoStats::callback`] takes them back.
    fn real_times(&mut self, pending: Pending, render_ns: i64, arrival: Instant) -> VecDeque<(Pending, i64)> {
        let repeats = pending.target_ns > 0 && (render_ns - pending.target_ns).abs() <= REPEAT_TOLERANCE_NS;
        if !repeats {
            self.differed = true;
            self.repeating = false;
            self.impossible = false;
            let mut real = std::mem::take(&mut self.repeats);
            real.push_back((pending, render_ns));
            return real;
        }
        if self.repeating {
            self.repeated += 1;
            return VecDeque::new();
        }
        self.impossible |= self.cannot_be_real(&pending, render_ns, arrival);
        self.repeats.push_back((pending, render_ns));
        if self.repeats.len() < ENOUGH_REPEATS {
            return VecDeque::new();
        }
        if self.impossible {
            self.repeating = true;
            self.repeated += self.repeats.len() as u64;
            self.repeats.clear();
        }
        self.repeats.pop_front().into_iter().collect()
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

    /// `now` is `now_ns` on CLOCK_MONOTONIC, the clock of the render times.
    pub(crate) fn set_clock(&self, now: Instant, now_ns: i64) {
        self.lock().clock = Some((now, now_ns));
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
        let repeating = s.repeating;
        for (pending, render_ns) in s.real_times(pending, render_ns, arrival) {
            self.shown(&mut s, pending, render_ns);
        }
        if s.repeating && !repeating {
            self.take_back(&mut s);
        }
    }

    /// The render times turned out to be repeats. Some may have been used
    /// already, when the first ones looked possible.
    fn take_back(&self, s: &mut State) {
        s.rendered.clear();
        // The next real time is not compared with one from before.
        s.last_render_ns = None;
        s.last_new = None;
        if s.differed {
            // Real times are among them.
            return;
        }
        s.repeated = s.matched;
        s.intervals.clear();
        s.interval_count = 0;
        s.uneven = 0;
        s.worst = Duration::ZERO;
        s.release_to_render.clear();
        s.implausible_render_times = 0;
        self.rendered.clear();
    }

    /// The system says `pending` was on screen at `render_ns`.
    fn shown(&self, s: &mut State, pending: Pending, render_ns: i64) {
        if s.rendered.len() == MAX_RENDERED {
            s.rendered.pop_front();
        }
        s.rendered.push_back((pending.pts, render_ns));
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

    /// Whether the render times only repeat the times pictures were released
    /// for. [`Self::take_rendered`] then leaves them out.
    pub(crate) fn repeats_requested_times(&self) -> bool {
        self.lock().repeating
    }

    /// Why [`Self::rendered`] has nothing to tell, when it hasn't.
    pub fn not_shown(&self) -> &'static str {
        if self.lock().repeated > 0 {
            "this device doesn't report when pictures were really shown"
        } else {
            "no render times from the system"
        }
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
            if s.repeated > 0 {
                rows.push((
                    "real display times",
                    format!(
                        "not reported by this device for {} of {} pictures: their callbacks only repeat the time \
                         they were released for",
                        s.repeated, s.matched
                    ),
                ));
            }
            rows.extend([
                ("visible releases with callback tracking", s.tracked.to_string()),
                ("matched render callbacks", s.matched.to_string()),
                (
                    "released but not confirmed on screen",
                    if s.repeated > 0 {
                        "cannot tell (no real display times)".to_owned()
                    } else {
                        not_confirmed(s.aged_out, s.tracked)
                    },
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

    const MS: i64 = 1_000_000;
    const PERIOD: i64 = 16 * MS;

    /// 100 pictures released `ahead_ns` before their target and reported
    /// `reported_ns` after the release, on screen `shown_ns` after the target.
    /// Returns how many render times the pacing got.
    fn watch(stats: &DirectVideoStats, from: i64, ahead_ns: i64, reported_ns: i64, shown_ns: i64) -> usize {
        let (start, clock) = *stats.lock().clock.get_or_insert((Instant::now(), 1_000 * MS));
        let mut times = 0;
        for pts in from..from + 100 {
            let after = Duration::from_nanos((pts * PERIOD) as u64);
            let target = clock + pts * PERIOD + ahead_ns;
            let released = start + after;
            stats.expect_callback(1, pts, released, target, Some((pts * 1_440) as u32));
            stats.release_result(1, pts, true, true, released);
            let arrival = released + Duration::from_nanos(reported_ns as u64);
            stats.callback(1, pts, target + shown_ns, arrival);
            times += stats.take_rendered(1).len();
        }
        times
    }

    fn measured() -> DirectVideoStats {
        let stats = DirectVideoStats::default();
        stats.begin_codec(1, 60, Instant::now());
        stats.enable_callbacks(1);
        stats
    }

    #[test]
    fn repeated_release_times_are_not_reported_as_shown() {
        // Paced: reported before the time. Prefer lowest latency: released for
        // right now, or a moment before the release was noted.
        for ahead in [9 * MS, 0, -2_000] {
            let stats = measured();
            assert_eq!(watch(&stats, 0, ahead, MS, 0), 0, "{ahead}");
            assert!(stats.repeats_requested_times());
            assert_eq!(stats.rendered.over(Duration::from_millis(1)), (0, 0));
            assert!(stats.not_shown().contains("doesn't report"));
            let rows = stats.report(Instant::now());
            let row = |label: &str| {
                rows.iter()
                    .find(|(at, _)| *at == label)
                    .map(|(_, value)| value.as_str())
            };
            assert!(
                row("real display times")
                    .unwrap()
                    .starts_with("not reported by this device for 100 of 100 pictures")
            );
            assert!(
                row("released but not confirmed on screen")
                    .unwrap()
                    .starts_with("cannot tell")
            );
            assert_eq!(row("codec render timestamp intervals"), None);
            assert_eq!(row("visible buffer release to render (system clock)"), None);
            // Real times are used from the first one on.
            assert_eq!(watch(&stats, 100, ahead, 30 * MS, 8 * MS), 100);
            assert!(!stats.repeats_requested_times());
        }
    }

    /// While the time asked for lies between release and callback, a repeated
    /// one looks possible.
    #[test]
    fn repeats_that_looked_possible_are_taken_back() {
        let stats = measured();
        assert!(watch(&stats, 0, MS, 2 * MS, 0) > 0);
        assert!(!stats.repeats_requested_times());
        assert_eq!(watch(&stats, 100, 9 * MS, 2 * MS, 0), 0);
        assert!(stats.repeats_requested_times());
        assert_eq!(stats.rendered.over(Duration::from_millis(1)), (0, 0));
        let rows = stats.report(Instant::now());
        assert!(
            rows.iter()
                .any(|(at, value)| *at == "real display times" && value.contains("for 200 of 200 pictures"))
        );
        for label in [
            "codec render timestamp intervals",
            "visible buffer release to render (system clock)",
            "render times on another clock than the release",
        ] {
            assert!(!rows.iter().any(|(at, _)| *at == label), "{label}");
        }
        // Real times stay, and the gap over the repeats is not one of theirs.
        let stats = measured();
        watch(&stats, 0, 9 * MS, 30 * MS, 8 * MS);
        watch(&stats, 100, 9 * MS, MS, 0);
        watch(&stats, 200, 9 * MS, 30 * MS, 8 * MS);
        let s = stats.lock();
        assert_eq!((s.interval_count, s.worst), (198, Duration::from_nanos(PERIOD as u64)));
    }

    #[test]
    fn a_real_display_is_never_taken_for_one_that_repeats() {
        // On screen some time after the release, in both kinds of pacing.
        for (ahead, shown) in [(9 * MS, 8 * MS), (9 * MS, 2_000), (0, 4 * MS), (0, 300_000)] {
            let stats = measured();
            assert_eq!(watch(&stats, 0, ahead, 30 * MS, shown), 100);
            assert!(!stats.repeats_requested_times());
        }
        // Always exactly when asked, but reported afterwards: possible.
        let stats = measured();
        let times = watch(&stats, 0, 9 * MS, 30 * MS, 0);
        assert!(!stats.repeats_requested_times());
        assert_eq!(times + ENOUGH_REPEATS - 1, 100);
        // The next one that differs releases those kept back.
        assert_eq!(watch(&stats, 100, 9 * MS, 30 * MS, MS), 100 + ENOUGH_REPEATS - 1);
        assert_eq!(stats.lock().interval_count, 199);
        assert_eq!(stats.not_shown(), "no render times from the system");
        assert!(
            !stats
                .report(Instant::now())
                .iter()
                .any(|(label, _)| *label == "real display times")
        );
    }
}
