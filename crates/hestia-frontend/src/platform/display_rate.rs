//! Which refresh rate an Android display really ran at during a stream, for
//! the report.
//!
//! Two rates count. The panel's is `Display.getMode()`'s. The app's is
//! `Display.getRefreshRate()`'s, which is also the rate of the vsync
//! callbacks an app gets. Since Android 12 the system can run them apart: a
//! 120 Hz panel, with every second refresh for the app.

use std::time::Instant;

/// Changes that go to the report's events; more are only counted. A phone can
/// switch each time the screen is touched.
const LISTED_CHANGES: usize = 100;

/// A rate in hundredths of a hertz: 5994 for 59.94 Hz.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Hz(u32);

impl Hz {
    fn new(hz: f64) -> Option<Self> {
        (hz.is_finite() && (1.0..=10_000.0).contains(&hz)).then(|| Self((hz * 100.0).round() as u32))
    }

    /// The same rate, by what a measurement can tell: 59.94 and 60 Hz are.
    fn is(self, other: Self) -> bool {
        self.0.abs_diff(other.0) * 100 <= self.0.max(other.0) * 3
    }

    /// 2 when `slower` is every second refresh of this one.
    fn every(self, slower: Self) -> Option<u32> {
        let n = (f64::from(self.0) / f64::from(slower.0)).round() as u32;
        (n >= 2 && self.is(Self(slower.0 * n))).then_some(n)
    }
}

impl std::fmt::Display for Hz {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text = format!("{}.{:02}", self.0 / 100, self.0 % 100);
        f.write_str(text.trim_end_matches('0').trim_end_matches('.'))
    }
}

/// What the display runs at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Rates {
    size: (u32, u32),
    panel: Hz,
    app: Hz,
}

impl std::fmt::Display for Rates {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { size, panel, app } = self;
        write!(f, "{}x{} at {panel} Hz, {app} Hz for the app", size.0, size.1)
    }
}

/// What the app's own window asks for during a stream of `fps`, 0 for nothing.
/// Android 15 holds a game that asks for nothing to 60 Hz. Up to that rate a
/// stream needs no more, and a display that runs faster by itself may.
pub(super) fn window_rate(fps: u32) -> u32 {
    if fps > 60 { fps } else { 0 }
}

/// One answer of HestiaHelper's `displayRates`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Reading {
    /// What `Surface.setFrameRate` was given: 0 when it wasn't called, below
    /// that when it refused.
    asked: f32,
    rates: Rates,
    /// The modes the display offers.
    modes: Vec<((u32, u32), Hz)>,
}

impl Reading {
    /// `values`: the rate asked for, then width, height and rate of the active
    /// mode, the app's rate, and width, height and rate of each mode.
    pub(crate) fn new(values: &[f32]) -> Option<Self> {
        let (&[asked, width, height, panel, app], modes) = values.split_first_chunk()?;
        let size = |width: f32, height: f32| (width as u32, height as u32);
        Some(Self {
            asked,
            rates: Rates {
                size: size(width, height),
                panel: Hz::new(panel.into())?,
                app: Hz::new(app.into())?,
            },
            modes: modes
                .chunks_exact(3)
                .filter_map(|mode| Some((size(mode[0], mode[1]), Hz::new(mode[2].into())?)))
                .collect(),
        })
    }

    /// The panel rate that shows a stream of `fps` soonest: the highest whole
    /// multiple of it at the active size. A picture then waits less for the
    /// next refresh, and each one still stays for as many refreshes.
    /// `fps` itself when there is none.
    fn soonest_for(&self, fps: u32) -> u32 {
        let Some(stream) = Hz::new(fps.into()) else {
            return fps;
        };
        self.modes
            .iter()
            .filter(|(size, _)| *size == self.rates.size)
            .filter_map(|(_, hz)| hz.every(stream))
            .max()
            .map_or(fps, |times| fps * times)
    }

    fn asked(&self) -> String {
        if self.asked > 0.0 {
            format!("{} Hz (Surface.setFrameRate, a hint)", self.asked)
        } else if self.asked < 0.0 {
            "refused by Surface.setFrameRate".into()
        } else {
            "nothing (that needs Android 11, and direct video or more than 60 fps)".into()
        }
    }

    /// The rates at the active size, and a faster one that another size has.
    fn offered(&self) -> String {
        let (width, height) = self.rates.size;
        let mut here: Vec<Hz> = self
            .modes
            .iter()
            .filter(|(size, _)| *size == self.rates.size)
            .map(|(_, hz)| *hz)
            .collect();
        here.sort();
        here.dedup();
        let list = here.iter().map(Hz::to_string).collect::<Vec<_>>().join(", ");
        let mut text = if list.is_empty() {
            "not known".to_owned()
        } else {
            format!("{list} Hz at {width}x{height}")
        };
        if let Some(((width, height), hz)) = self.modes.iter().max_by_key(|(_, hz)| *hz)
            && here.last().is_none_or(|fastest| hz > fastest)
        {
            text += &format!("; fastest {hz} Hz at {width}x{height}");
        }
        text
    }
}

/// Rates the display had for some of the stream.
struct Spell {
    rates: Rates,
    seconds: u32,
    /// The vsync rates the frame pacing measured in it, and how often.
    pacing: Vec<(Hz, u32)>,
}

impl Spell {
    fn measured(&mut self, pacing: Hz) {
        match self.pacing.iter_mut().find(|(hz, _)| hz.is(pacing)) {
            Some((_, times)) => *times += 1,
            None => self.pacing.push((pacing, 1)),
        }
    }

    /// The vsync rate the frame pacing had most of the time.
    fn pacing(&self) -> Option<Hz> {
        self.pacing.iter().max_by_key(|(_, times)| *times).map(|(hz, _)| *hz)
    }

    fn differs(&self) -> bool {
        !self.rates.panel.is(self.rates.app) || self.pacing().is_some_and(|pacing| !pacing.is(self.rates.panel))
    }

    fn text(&self) -> String {
        let Rates { panel, app, .. } = self.rates;
        let share = |slower: Hz| match panel.every(slower) {
            Some(2) => format!("only every 2nd refresh ({slower} Hz)"),
            Some(3) => format!("only every 3rd refresh ({slower} Hz)"),
            Some(n) => format!("only every {n}th refresh ({slower} Hz)"),
            None => format!("{slower} Hz"),
        };
        match self.pacing() {
            None if panel.is(app) => format!("the same, {panel} Hz (no vsync rate measured by the pacing)"),
            Some(pacing) if panel.is(app) && pacing.is(panel) => {
                format!("the same, {panel} Hz, also for the pacing")
            }
            Some(pacing) if panel.is(app) => format!(
                "DIFFERENT: the panel runs at {panel} Hz and Android says the app does too, but the pacing gets {}",
                share(pacing)
            ),
            pacing => {
                let pacing = match pacing {
                    None => " (no vsync rate measured by the pacing)".into(),
                    Some(pacing) if pacing.is(app) => ", and so does the pacing".into(),
                    Some(pacing) if pacing.is(panel) => ", but the pacing gets every one".into(),
                    Some(pacing) => format!(", and the pacing gets {pacing} Hz"),
                };
                format!(
                    "DIFFERENT: the panel runs at {panel} Hz, the app gets {}{pacing}",
                    share(app)
                )
            }
        }
    }
}

/// The display through one stream.
#[derive(Default)]
pub(crate) struct DisplayLog {
    start: Option<Rates>,
    now: Option<Reading>,
    changes: usize,
    /// Not in the report's events yet.
    pending: Vec<(Instant, String)>,
    spells: Vec<Spell>,
    /// The rates changed since the last tick.
    changed: bool,
    /// The last tick's spell and pacing rate. They only count once the next
    /// tick finds the display unchanged.
    held: Option<(usize, Hz)>,
}

impl DisplayLog {
    /// The display's answer now. Returns what is worth logging.
    pub(crate) fn record(&mut self, at: Instant, reading: Reading) -> Option<String> {
        let rates = reading.rates;
        let before = self.now.replace(reading).map(|before| before.rates);
        let text = match before {
            None => {
                self.start = Some(rates);
                format!("display at the start: {rates}")
            }
            Some(before) if before == rates => return None,
            Some(before) => {
                self.changes += 1;
                self.changed = true;
                if self.changes > LISTED_CHANGES {
                    return None;
                }
                format!("display changed to {rates} (was {before})")
            }
        };
        self.pending.push((at, text.clone()));
        Some(text)
    }

    /// Once a second, with the vsync period the pacing measured since the last
    /// time (0: none). Returns what is new for the report's events.
    ///
    /// The pacing and Android don't tell of a change at the same moment, so a
    /// period measured next to one says nothing about whether they agree.
    pub(crate) fn tick(&mut self, pacing_ns: u64) -> Vec<(Instant, String)> {
        if let Some(Reading { rates, .. }) = self.now {
            let index = self
                .spells
                .iter()
                .position(|spell| spell.rates == rates)
                .unwrap_or_else(|| {
                    self.spells.push(Spell {
                        rates,
                        seconds: 0,
                        pacing: Vec::new(),
                    });
                    self.spells.len() - 1
                });
            self.spells[index].seconds += 1;
            self.settle();
            if !std::mem::take(&mut self.changed) {
                self.held = Hz::new(1e9 / pacing_ns as f64).map(|pacing| (index, pacing));
            }
        }
        self.take_events()
    }

    /// Counts the held pacing rate, unless the display changed after it.
    fn settle(&mut self) {
        if let Some((index, pacing)) = self.held.take()
            && !self.changed
        {
            self.spells[index].measured(pacing);
        }
    }

    /// What is new for the report's events, with its time.
    pub(crate) fn take_events(&mut self) -> Vec<(Instant, String)> {
        std::mem::take(&mut self.pending)
    }

    /// The rates the display had longest, not the last ones: the touch that
    /// ends a stream can change them.
    fn verdict(&self) -> Option<String> {
        let longest = self.spells.iter().max_by_key(|spell| spell.seconds)?;
        let total: u32 = self.spells.iter().map(|spell| spell.seconds).sum();
        let mut text = longest.text();
        if longest.seconds < total {
            text += &format!(" (for {} of {total} s)", longest.seconds);
        }
        if !longest.differs()
            && let Some(other) = self
                .spells
                .iter()
                .filter(|spell| spell.differs())
                .max_by_key(|spell| spell.seconds)
        {
            text += &format!("; for {} s {}", other.seconds, other.text());
        }
        Some(text)
    }

    /// The report's lines, once the stream is over. `pacing_ns` as in `tick`.
    pub(crate) fn report(&mut self, pacing_ns: u64) -> Vec<(&'static str, String)> {
        // Over within its first second.
        if self.spells.is_empty() {
            self.pending = self.tick(pacing_ns);
        }
        self.settle();
        let (Some(verdict), Some(start), Some(now)) = (self.verdict(), self.start, &self.now) else {
            return vec![("panel and app", "not known, Android gave no display mode".into())];
        };
        let changes = match self.changes {
            0 => "none".to_owned(),
            n if n > LISTED_CHANGES => format!("{n} (the first {LISTED_CHANGES} are in the events)"),
            n => format!("{n} (in the events)"),
        };
        vec![
            ("panel and app", verdict),
            ("at the start", start.to_string()),
            ("changes during the stream", changes),
            ("at the end", now.rates.to_string()),
            ("rate asked for", now.asked()),
            ("rates the panel has", now.offered()),
        ]
    }
}

#[cfg(target_os = "android")]
pub(crate) use watch::{DisplayRates, DisplayWatch, native_display_rates, soonest_rate_for};

#[cfg(target_os = "android")]
mod watch {
    use std::sync::{Arc, Mutex, MutexGuard};
    use std::time::Instant;

    use jni::objects::{JClass, JFloatArray, JValue};

    use super::super::android::with_helper;
    use super::{DisplayLog, Reading};

    /// The watch's log, shared with the display listener.
    pub(crate) struct DisplayRates(Mutex<DisplayLog>);

    impl DisplayRates {
        pub(crate) fn lock(&self) -> MutexGuard<'_, DisplayLog> {
            self.0.lock().unwrap_or_else(|p| p.into_inner())
        }

        fn record(&self, env: &jni::JNIEnv<'_>, values: &JFloatArray<'_>) -> jni::errors::Result<()> {
            if let Some(reading) = reading(env, values)?
                && let Some(text) = self.lock().record(Instant::now(), reading)
            {
                log::info!("{text}");
            }
            Ok(())
        }
    }

    fn reading(env: &jni::JNIEnv<'_>, values: &JFloatArray<'_>) -> jni::errors::Result<Option<Reading>> {
        if values.is_null() {
            return Ok(None);
        }
        let mut floats = vec![0f32; env.get_array_length(values)? as usize];
        env.get_float_array_region(values, 0, &mut floats)?;
        Ok(Reading::new(&floats))
    }

    /// See [`Reading::soonest_for`]. `fps` when Android can't tell.
    pub(crate) fn soonest_rate_for(fps: u32) -> u32 {
        let mut rate = fps;
        let result = with_helper(|env, activity, helper| {
            let values = env
                .call_static_method(
                    helper,
                    "displayRates",
                    "(Landroid/app/Activity;)[F",
                    &[JValue::Object(activity)],
                )?
                .l()?;
            if let Some(reading) = reading(env, &JFloatArray::from(values))? {
                rate = reading.soonest_for(fps);
            }
            Ok(())
        });
        if let Err(e) = result {
            log::warn!("reading the display's refresh rates failed: {e}");
        }
        rate
    }

    /// The stream whose display is watched. One at a time: a new stream's
    /// watch replaces the last one's.
    static WATCHED: Mutex<Option<(i32, Arc<DisplayRates>)>> = Mutex::new(None);

    fn watched() -> MutexGuard<'static, Option<(i32, Arc<DisplayRates>)>> {
        WATCHED.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Follows the display's refresh rate until dropped.
    pub(crate) struct DisplayWatch {
        stream: i32,
        log: Arc<DisplayRates>,
    }

    impl DisplayWatch {
        pub(crate) fn start(generation: u64) -> Self {
            let watch = Self {
                stream: generation as i32,
                log: Arc::new(DisplayRates(Mutex::default())),
            };
            *watched() = Some((watch.stream, watch.log.clone()));
            watch.listen(true);
            watch
        }

        pub(crate) fn rates(&self) -> Arc<DisplayRates> {
            self.log.clone()
        }

        /// Reads the display a last time and stops watching.
        pub(crate) fn finish(self) -> Arc<DisplayRates> {
            let result = with_helper(|env, activity, helper| {
                let values = env
                    .call_static_method(
                        helper,
                        "displayRates",
                        "(Landroid/app/Activity;)[F",
                        &[JValue::Object(activity)],
                    )?
                    .l()?;
                self.log.record(env, &JFloatArray::from(values))
            });
            if let Err(e) = result {
                log::warn!("reading the display's refresh rate failed: {e}");
            }
            self.rates()
        }

        fn listen(&self, on: bool) {
            let result = with_helper(|env, activity, helper| {
                env.call_static_method(
                    helper,
                    "watchDisplay",
                    "(Landroid/app/Activity;IZ)V",
                    &[
                        JValue::Object(activity),
                        JValue::Int(self.stream),
                        JValue::Bool(u8::from(on)),
                    ],
                )?;
                Ok(())
            });
            if let Err(e) = result {
                log::warn!("watching the display's refresh rate failed: {e}");
            }
        }
    }

    impl Drop for DisplayWatch {
        fn drop(&mut self) {
            watched().take_if(|(stream, _)| *stream == self.stream);
            self.listen(false);
        }
    }

    /// From the display listener, on the UI thread.
    pub(crate) extern "system" fn native_display_rates(
        env: jni::JNIEnv<'_>,
        _class: JClass<'_>,
        stream: jni::sys::jint,
        values: JFloatArray<'_>,
    ) {
        let log = watched()
            .as_ref()
            .filter(|(watched, _)| *watched == stream)
            .map(|(_, log)| log.clone());
        if let Some(log) = log {
            let _ = log.record(&env, &values);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    const PHONE: &[f32] = &[
        1080.0, 2400.0, 60.000004, 1080.0, 2400.0, 90.0, 1080.0, 2400.0, 120.00001,
    ];

    fn reading(asked: f32, panel: f32, app: f32) -> Reading {
        let values = [&[asked, 1080.0, 2400.0, panel, app], PHONE].concat();
        Reading::new(&values).unwrap()
    }

    fn period(hz: f64) -> u64 {
        if hz == 0.0 { 0 } else { (1e9 / hz) as u64 }
    }

    /// The verdict after `seconds` at each pair of rates, with what the
    /// pacing measured.
    fn verdict(spells: &[(u32, f32, f32, f64)]) -> String {
        let mut log = DisplayLog::default();
        for &(seconds, panel, app, pacing) in spells {
            log.record(Instant::now(), reading(60.0, panel, app));
            for _ in 0..seconds {
                log.tick(period(pacing));
            }
        }
        log.report(0)[0].1.clone()
    }

    #[test]
    fn a_120_hz_panel_that_gives_the_app_60_is_called_different() {
        assert_eq!(
            verdict(&[(60, 120.00001, 60.000004, 60.0)]),
            "DIFFERENT: the panel runs at 120 Hz, the app gets only every 2nd refresh (60 Hz), and so does the pacing"
        );
        // Lowest latency has no vsync clock.
        assert_eq!(
            verdict(&[(60, 120.0, 60.0, 0.0)]),
            "DIFFERENT: the panel runs at 120 Hz, the app gets only every 2nd refresh (60 Hz) \
             (no vsync rate measured by the pacing)"
        );
        assert_eq!(
            verdict(&[(60, 120.0, 60.0, 119.9)]),
            "DIFFERENT: the panel runs at 120 Hz, the app gets only every 2nd refresh (60 Hz), \
             but the pacing gets every one"
        );
        assert!(verdict(&[(1, 120.0, 40.0, 0.0)]).contains("only every 3rd refresh (40 Hz)"));
        assert!(verdict(&[(1, 120.0, 30.0, 0.0)]).contains("only every 4th refresh (30 Hz)"));
        assert!(verdict(&[(1, 120.0, 90.0, 60.0)]).ends_with("the app gets 90 Hz, and the pacing gets 60 Hz"));
    }

    #[test]
    fn pacing_at_half_the_panels_rate_is_told_when_android_does_not() {
        assert_eq!(
            verdict(&[(60, 120.0, 120.0, 60.02)]),
            "DIFFERENT: the panel runs at 120 Hz and Android says the app does too, \
             but the pacing gets only every 2nd refresh (60.02 Hz)"
        );
    }

    #[test]
    fn equal_rates_are_called_the_same() {
        assert_eq!(
            verdict(&[(60, 59.94, 59.94, 60.0)]),
            "the same, 59.94 Hz, also for the pacing"
        );
        assert_eq!(
            verdict(&[(60, 60.0, 60.0, 0.0)]),
            "the same, 60 Hz (no vsync rate measured by the pacing)"
        );
        // 48 and 50 Hz are two rates.
        assert!(verdict(&[(60, 50.0, 48.0, 0.0)]).starts_with("DIFFERENT"));
        // Over before the first second.
        assert!(verdict(&[(0, 60.0, 60.0, 0.0)]).starts_with("the same"));
    }

    #[test]
    fn the_verdict_is_about_most_of_the_stream() {
        // Touching the menu's Disconnect woke the app's rate up.
        assert_eq!(
            verdict(&[
                (3, 120.0, 120.0, 0.0),
                (55, 120.0, 60.0, 60.0),
                (2, 120.0, 120.0, 120.0)
            ]),
            "DIFFERENT: the panel runs at 120 Hz, the app gets only every 2nd refresh (60 Hz), \
             and so does the pacing (for 55 of 60 s)"
        );
        assert_eq!(
            verdict(&[(40, 60.0, 60.0, 60.0), (20, 120.0, 60.0, 60.0)]),
            "the same, 60 Hz, also for the pacing (for 40 of 60 s); for 20 s DIFFERENT: the panel runs at 120 Hz, \
             the app gets only every 2nd refresh (60 Hz), and so does the pacing"
        );
    }

    #[test]
    fn no_pacing_while_the_picture_is_hidden() {
        // In the background the panel goes back to its own rate, and no
        // picture is paced.
        assert_eq!(
            verdict(&[(60, 60.0, 60.0, 60.0), (30, 120.0, 120.0, 0.0)]),
            "the same, 60 Hz, also for the pacing (for 60 of 90 s)"
        );
        assert_eq!(
            verdict(&[(60, 60.0, 60.0, 60.0), (90, 120.0, 120.0, 0.0)]),
            "the same, 120 Hz (no vsync rate measured by the pacing) (for 90 of 150 s)"
        );
        // Hidden for a while at the same rate.
        assert_eq!(
            verdict(&[(60, 60.0, 60.0, 60.0), (90, 60.0, 60.0, 0.0)]),
            "the same, 60 Hz, also for the pacing"
        );
    }

    #[test]
    fn pacing_measured_next_to_a_change_does_not_count() {
        // The pacing still has the old rate a moment after a change.
        assert_eq!(
            verdict(&[
                (600, 60.0, 60.0, 60.0),
                (3, 120.0, 120.0, 120.0),
                (1, 60.0, 60.0, 120.0)
            ]),
            "the same, 60 Hz, also for the pacing (for 601 of 604 s)"
        );
        assert_eq!(
            verdict(&[(5, 60.0, 60.0, 60.0), (1, 120.0, 120.0, 60.0)]),
            "the same, 60 Hz, also for the pacing (for 5 of 6 s)"
        );
        // Or has the new one before Android tells.
        assert_eq!(
            verdict(&[(1, 120.0, 120.0, 60.0), (5, 60.0, 60.0, 60.0)]),
            "the same, 60 Hz, also for the pacing (for 5 of 6 s)"
        );
        // Changed and back between two ticks.
        let mut log = DisplayLog::default();
        for hz in [60.0, 120.0, 60.0] {
            log.record(Instant::now(), reading(60.0, hz, hz));
        }
        log.tick(period(120.0));
        assert!(log.report(0)[0].1.contains("no vsync rate measured"));
    }

    #[test]
    fn the_pacings_usual_rate_counts() {
        assert_eq!(
            verdict(&[(60, 60.0, 60.0, 60.0), (2, 60.0, 60.0, 120.0)]),
            "the same, 60 Hz, also for the pacing"
        );
        assert!(verdict(&[(2, 120.0, 120.0, 120.0), (60, 120.0, 120.0, 60.0)]).starts_with("DIFFERENT"));
    }

    #[test]
    fn the_window_asks_only_for_what_a_game_does_not_get_by_itself() {
        assert_eq!([0, 30, 60].map(window_rate), [0; 3]);
        assert_eq!([90, 120, 144].map(window_rate), [90, 120, 144]);
    }

    #[test]
    fn changes_come_with_their_time_and_once() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut log = DisplayLog::default();
        assert!(log.record(at(0), reading(0.0, 120.0, 120.0)).is_some());
        // The surface came: only the rate asked for is new.
        assert_eq!(log.record(at(1), reading(60.0, 120.0, 120.0)), None);
        log.record(at(2), reading(60.0, 60.0, 60.0));
        assert_eq!(
            log.tick(0),
            [
                (
                    at(0),
                    "display at the start: 1080x2400 at 120 Hz, 120 Hz for the app".to_owned()
                ),
                (
                    at(2),
                    "display changed to 1080x2400 at 60 Hz, 60 Hz for the app \
                     (was 1080x2400 at 120 Hz, 120 Hz for the app)"
                        .to_owned()
                )
            ]
        );
        assert_eq!(log.tick(0), []);
        assert_eq!(
            log.report(0)[1..],
            [
                ("at the start", "1080x2400 at 120 Hz, 120 Hz for the app".to_owned()),
                ("changes during the stream", "1 (in the events)".to_owned()),
                ("at the end", "1080x2400 at 60 Hz, 60 Hz for the app".to_owned()),
                ("rate asked for", "60 Hz (Surface.setFrameRate, a hint)".to_owned()),
                ("rates the panel has", "60, 90, 120 Hz at 1080x2400".to_owned()),
            ]
        );
    }

    #[test]
    fn what_a_short_stream_saw_still_reaches_the_events() {
        let mut log = DisplayLog::default();
        log.record(Instant::now(), reading(60.0, 60.0, 60.0));
        log.report(0);
        assert_eq!(log.take_events().len(), 1);
    }

    #[test]
    fn a_display_that_keeps_switching_does_not_fill_the_report() {
        let mut log = DisplayLog::default();
        for i in 0..=150 {
            let hz = if i % 2 == 0 { 60.0 } else { 120.0 };
            log.record(Instant::now(), reading(60.0, hz, hz));
        }
        assert_eq!(log.tick(0).len(), 1 + LISTED_CHANGES);
        assert_eq!(log.report(0)[2].1, "150 (the first 100 are in the events)");
    }

    #[test]
    fn a_tv_changing_its_hdmi_mode() {
        let uhd = [3840.0, 2160.0];
        let hd = [1920.0, 1080.0];
        let modes = [uhd[0], uhd[1], 60.0, hd[0], hd[1], 60.0, hd[0], hd[1], 120.0];
        let tv = |size: [f32; 2], hz: f32| {
            Reading::new(&[&[60.0, size[0], size[1], hz, hz], modes.as_slice()].concat()).unwrap()
        };
        let mut log = DisplayLog::default();
        log.record(Instant::now(), tv(uhd, 60.0));
        assert_eq!(
            tv(uhd, 60.0).offered(),
            "60 Hz at 3840x2160; fastest 120 Hz at 1920x1080"
        );
        assert_eq!(
            log.record(Instant::now(), tv(hd, 60.0)).as_deref(),
            Some(
                "display changed to 1920x1080 at 60 Hz, 60 Hz for the app (was 3840x2160 at 60 Hz, 60 Hz for the app)"
            )
        );
    }

    #[test]
    fn lowest_latency_asks_for_the_fastest_multiple() {
        let asks = |panel: &[f32], fps| {
            let size = [1080.0, 2400.0];
            let mut values = vec![0.0, size[0], size[1], panel[0], panel[0]];
            for &hz in panel {
                values.extend([size[0], size[1], hz]);
            }
            // A faster mode of another size would need a mode switch.
            values.extend([720.0, 1600.0, 240.0]);
            Reading::new(&values).unwrap().soonest_for(fps)
        };
        let phone = [60.0, 90.0, 120.00001];
        assert_eq!(asks(&phone, 60), 120);
        assert_eq!(asks(&phone, 30), 120);
        assert_eq!(asks(&phone, 40), 120);
        assert_eq!(asks(&phone, 90), 90);
        assert_eq!(asks(&phone, 120), 120);
        assert_eq!(asks(&phone, 50), 50, "no multiple");
        assert_eq!(asks(&[60.0, 90.0], 60), 60, "90 Hz would be uneven");
        assert_eq!(asks(&[59.94, 119.88], 60), 120);
        assert_eq!(asks(&[60.0, 144.0], 60), 60);
        assert_eq!(asks(&[60.0, 144.0], 72), 144);
        assert_eq!(asks(&[60.0], 120), 120, "slower than the stream");
        assert_eq!(asks(&[60.0], 0), 0);
    }

    #[test]
    fn odd_answers() {
        assert_eq!(Reading::new(&[]), None);
        assert_eq!(Reading::new(&[60.0, 1920.0, 1080.0, 0.0, 60.0]), None);
        assert_eq!(Reading::new(&[60.0, 1920.0, 1080.0, 60.0, f32::NAN]), None);
        let mut log = DisplayLog::default();
        log.tick(0);
        assert_eq!(log.report(0).len(), 1);
        let mut bare = Reading::new(&[0.0, 1920.0, 1080.0, 60.0, 60.0]).unwrap();
        assert_eq!(bare.offered(), "not known");
        assert!(bare.asked().starts_with("nothing"));
        bare.asked = -1.0;
        assert!(bare.asked().starts_with("refused"));
    }
}
