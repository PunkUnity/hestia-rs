//! What the render callbacks say about the display: when its refreshes
//! really are, and how long before one a picture must be released to make it.
//!
//! The vsync clock alone is not enough. Its timestamps can be milliseconds
//! away from the refreshes pictures appear on, and the time a picture needs
//! ranges from a few milliseconds on a phone to about a whole refresh on some
//! TVs. Without render callbacks, or when those only repeat the time asked for
//! (`direct_video_stats.rs` keeps such times back), both keep their start
//! values: refreshes at the vsync timestamps, half a refresh of lead.

use std::collections::VecDeque;

/// Margins are sorted into slices of a refresh this fine.
const SLICES: usize = 16;
/// The lead is at least a quarter of a refresh and at most two.
const MIN_LEAD: usize = SLICES / 4;
const MAX_LEAD: usize = 2 * SLICES;
/// How much of the evidence one more picture replaces: at 60 fps half of it
/// is about six seconds old, so a wrong lead is forgotten.
const FORGET: f32 = 1.0 / 512.0;
/// More misses than hits it takes to believe in a longer lead.
const MIN_EVIDENCE: f32 = 3.0;
/// Render times needed before their refreshes are used.
const MIN_RENDERS: u32 = 8;
/// Render times after which their scatter has settled.
const SETTLED_RENDERS: u32 = 32;
/// This many misses that no lead explains: the render times are not when
/// pictures appear.
const UNEXPLAINED: f32 = 16.0;
/// How long the start values then apply before learning starts over: it may
/// have been a slow moment, as when the display changes its mode. Each time in
/// a row doubles it, up to 64 s.
const RETRY_AFTER_NS: i64 = 2_000_000_000;
const MAX_DOUBLINGS: u32 = 5;
/// Render times that made sense for this long end the row.
const TRUSTED_AFTER_NS: i64 = 30_000_000_000;
const MAX_PENDING: usize = 64;
/// A render time further than this from its release is on another clock.
const PLAUSIBLE_DELAY_NS: i64 = 1_000_000_000;

/// A released picture awaiting its render time.
struct Released {
    pts: i64,
    released_ns: i64,
    timestamp_ns: i64,
}

#[derive(Default)]
pub(super) struct Display {
    period_ns: i64,
    pending: VecDeque<Released>,
    renders: u32,
    /// From a vsync timestamp to the refresh pictures appear on.
    offset_ns: i64,
    /// Smoothed distance of render times from the refreshes they should be on.
    scatter_ns: i64,
    /// The same two for a display with twice the refreshes.
    half_offset_ns: i64,
    half_scatter_ns: i64,
    /// Refreshes made and missed, by how long before them the picture was
    /// released.
    hits: [f32; MAX_LEAD],
    misses: [f32; MAX_LEAD],
    /// The render times made no sense: keep to the start values until one at
    /// or after this, then learn anew.
    learn_from: Option<i64>,
    /// When learning last started over, and how often in a row it had to.
    learning_since: i64,
    distrusts: u32,
}

/// `value` as the nearest distance to a multiple of `period`.
fn wrapped(value: i64, period: i64) -> i64 {
    (value + period / 2).rem_euclid(period) - period / 2
}

impl Display {
    pub(super) fn set_period(&mut self, period: i64) {
        if (period - self.period_ns).abs() > period / 20 {
            // Another refresh rate: nothing learned applies.
            *self = Self {
                period_ns: period,
                ..Self::default()
            };
        }
    }

    /// Nothing learned holds. Pictures on their way may still teach something.
    pub(super) fn start_over(&mut self) {
        *self = Self {
            period_ns: self.period_ns,
            pending: std::mem::take(&mut self.pending),
            ..Self::default()
        };
    }

    pub(super) fn forget_pending(&mut self) {
        self.pending.clear();
    }

    pub(super) fn released(&mut self, pts: i64, released_ns: i64, timestamp_ns: i64) {
        if self.pending.len() == MAX_PENDING {
            self.pending.pop_front();
        }
        self.pending.push_back(Released {
            pts,
            released_ns,
            timestamp_ns,
        });
    }

    pub(super) fn rendered(&mut self, pts: i64, render_ns: i64, vsync: i64, period: i64) {
        self.set_period(period);
        let Some(index) = self.pending.iter().position(|released| released.pts == pts) else {
            return;
        };
        let released = self.pending.remove(index).expect("found above");
        let margin = render_ns - released.released_ns;
        if !(0..=PLAUSIBLE_DELAY_NS).contains(&margin) {
            return;
        }
        if self.renders == 0 {
            self.learning_since = render_ns;
            self.offset_ns = wrapped(render_ns - vsync, period);
            self.scatter_ns = period / 2;
            self.half_offset_ns = wrapped(render_ns - vsync, period / 2);
            self.half_scatter_ns = period / 4;
        }
        self.renders = self.renders.saturating_add(1);
        let error = wrapped(render_ns - vsync - self.offset_ns, period);
        self.offset_ns = wrapped(self.offset_ns + error / 8, period);
        self.scatter_ns += (error.abs() - self.scatter_ns) / 8;
        let error = wrapped(render_ns - vsync - self.half_offset_ns, period / 2);
        self.half_offset_ns = wrapped(self.half_offset_ns + error / 8, period / 2);
        self.half_scatter_ns += (error.abs() - self.half_scatter_ns) / 8;

        if let Some(from) = self.learn_from {
            if render_ns < from {
                return;
            }
            self.learn_from = None;
            self.learning_since = render_ns;
        }
        for weight in self.hits.iter_mut().chain(&mut self.misses) {
            *weight *= 1.0 - FORGET;
        }
        let slice = |margin: i64| ((margin * SLICES as i64 / period) as usize).min(MAX_LEAD - 1);
        self.hits[slice(margin)] += 1.0;
        // It was due a refresh earlier too, and did not make that one.
        let earlier = render_ns - period;
        if earlier - released.timestamp_ns >= period / 4 && margin >= period {
            self.misses[slice(margin - period)] += 1.0;
        }
        if self.renders >= SETTLED_RENDERS && self.twice_the_refreshes(period) {
            self.distrust(render_ns);
            return;
        }
        if self.renders >= MIN_RENDERS {
            let lead = self.lead_slices(self.start_lead(period));
            let missed: f32 = self.misses[lead.min(MAX_LEAD - 1)..].iter().sum();
            let made: f32 = self.hits[lead.min(MAX_LEAD - 1)..].iter().sum();
            if missed > UNEXPLAINED && missed > made / 2.0 {
                self.distrust(render_ns);
            }
        }
    }

    /// Whether pictures appear halfway between the refreshes too: Android can
    /// give an app every second vsync of a faster display. Both halves would
    /// pull the offset their way, and the pictures would move with it.
    fn twice_the_refreshes(&self, period: i64) -> bool {
        self.scatter_ns > period / 8 && self.half_scatter_ns < period / 16
    }

    /// What was learned is wrong: back to the start values for a while.
    fn distrust(&mut self, render_ns: i64) {
        if render_ns - self.learning_since >= TRUSTED_AFTER_NS {
            self.distrusts = 0;
        }
        self.learn_from = Some(render_ns + (RETRY_AFTER_NS << self.distrusts.min(MAX_DOUBLINGS)));
        self.distrusts += 1;
        self.hits = Default::default();
        self.misses = Default::default();
    }

    /// The offset of the real refreshes from the vsync timestamps, and the
    /// time before one a picture must be released to make it.
    pub(super) fn timing(&self, period: i64) -> (i64, i64) {
        if self.learn_from.is_some() || self.renders < MIN_RENDERS || self.scatter_ns > period / 8 {
            return (0, period / 2);
        }
        (
            self.offset_ns,
            self.lead_slices(self.start_lead(period)) as i64 * period / SLICES as i64,
        )
    }

    /// The lead that applies without evidence: half a refresh before a vsync
    /// timestamp, which is less before a refresh that comes ahead of it.
    fn start_lead(&self, period: i64) -> usize {
        let lead = period / 2 + self.offset_ns.min(0);
        ((lead * SLICES as i64 / period) as usize).max(MIN_LEAD)
    }

    /// The lead that explains the most: misses released earlier than it and
    /// hits released later than it speak against it.
    fn lead_slices(&self, start: usize) -> usize {
        let mut against: f32 = self.misses[start..].iter().sum();
        let shortest = against;
        let mut best = (start, shortest - MIN_EVIDENCE);
        for lead in start + 1..=MAX_LEAD {
            against += self.hits[lead - 1] - self.misses[lead - 1];
            if against < best.1 {
                best = (lead, against);
            }
        }
        best.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: i64 = 1_000_000;
    const PERIOD: i64 = 16_000_000;
    const VSYNC: i64 = 1_000 * MS;

    /// Pictures released at every point of a refresh, on a display that needs
    /// `lead`, whose refreshes are 3 ms after the vsync timestamps.
    fn watch(display: &mut Display, lead: i64, pictures: std::ops::Range<i64>) {
        let refresh = |after: i64| {
            let first = VSYNC + 3 * MS;
            first + (after - first + PERIOD - 1).div_euclid(PERIOD) * PERIOD
        };
        for pts in pictures {
            let (offset, assumed) = display.timing(PERIOD);
            let now = VSYNC + pts * PERIOD + (pts * 5 % 16) * MS;
            let from = VSYNC + offset;
            let target = from + (now + assumed - from + PERIOD - 1).div_euclid(PERIOD) * PERIOD;
            let timestamp = target - PERIOD / 2;
            display.released(pts, now, timestamp);
            let shown = refresh((now + lead).max(timestamp));
            display.rendered(pts, shown, VSYNC, PERIOD);
        }
    }

    #[test]
    fn the_lead_follows_the_display_within_bounds() {
        for (lead, learned) in [(2, 8), (12, 12), (15, 15), (24, 24)] {
            let mut display = Display::default();
            display.set_period(PERIOD);
            assert_eq!(display.timing(PERIOD), (0, PERIOD / 2));
            watch(&mut display, lead * MS, 0..300);
            assert_eq!(display.timing(PERIOD), (3 * MS, learned * MS), "{lead} ms");
        }
    }

    #[test]
    fn times_no_lead_explains_are_ignored_for_a_while() {
        // Longer than two refreshes.
        let mut display = Display::default();
        watch(&mut display, 40 * MS, 0..60);
        assert_eq!(display.timing(PERIOD), (0, PERIOD / 2));
        // It was a slow moment: the real lead is learned after it.
        watch(&mut display, 15 * MS, 60..500);
        assert_eq!(display.timing(PERIOD), (3 * MS, 15 * MS));
        // It stays that way: each try comes later than the one before.
        let mut display = Display::default();
        let mut tries = 0;
        let mut ignored = false;
        for pts in 0..7_500 {
            watch(&mut display, 40 * MS, pts..pts + 1);
            tries += i32::from(display.learn_from.is_some() && !ignored);
            ignored = display.learn_from.is_some();
        }
        assert!((5..=7).contains(&tries), "{tries}");
    }

    /// Android can give an app every second vsync of a faster display. Now and
    /// then pictures then appear halfway between two of them.
    #[test]
    fn a_display_with_twice_the_refreshes_does_not_move_the_grid() {
        let mut display = Display::default();
        let mut changes = 0;
        let mut before = display.timing(PERIOD);
        for pts in 0..3_000 {
            let halfway = pts / 60 % 2 == 1 && pts % 2 == 1;
            let shown = VSYNC + pts * PERIOD + 2 * MS + if halfway { PERIOD / 2 } else { 0 };
            display.released(pts, shown - 10 * MS, shown - 9 * MS);
            display.rendered(pts, shown, VSYNC, PERIOD);
            let (offset, lead) = display.timing(PERIOD);
            changes += i32::from((offset - before.0).abs() > MS || lead != before.1);
            before = (offset, lead);
        }
        assert!(changes <= 20, "{changes}");
    }

    #[test]
    fn a_longer_lead_is_forgotten_and_a_new_refresh_rate_starts_over() {
        let mut display = Display::default();
        watch(&mut display, 15 * MS, 0..300);
        watch(&mut display, 2 * MS, 300..3_300);
        assert_eq!(display.timing(PERIOD).1, PERIOD / 2);
        watch(&mut display, 15 * MS, 3_300..3_600);
        display.set_period(PERIOD / 2);
        assert_eq!(display.timing(PERIOD / 2), (0, PERIOD / 4));
    }
}
