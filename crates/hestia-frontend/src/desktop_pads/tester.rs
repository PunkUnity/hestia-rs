//! Offline diagnostics on the existing evdev reader. Only verified gamepads
//! reach this module. The tester never opens input nodes or owns stream slots.
use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write;
use std::os::fd::AsRawFd;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use hestia_core::settings::ControllerDeadzones;
use hestia_core::stream::input::GamepadState;

use super::{Pad, abs_info};
use crate::padmap;
use crate::platform::controller_diagnostics::{ControllerPreview, MAX_DEVICES, MAX_HISTORY, Window, button_names};

static SESSION: Mutex<Option<Session>> = Mutex::new(None);
// Keep the input thread off the diagnostic mutex outside the tester.
static ENABLED: AtomicBool = AtomicBool::new(false);

pub(super) fn enabled() -> bool {
    ENABLED.load(Ordering::Acquire)
}

fn session() -> std::sync::MutexGuard<'static, Option<Session>> {
    SESSION.lock().unwrap_or_else(|p| p.into_inner())
}

pub fn controller_tester_active(active: bool) {
    let mut guard = session();
    let active = active && !crate::platform::streaming();
    *guard = active.then(Session::default);
    ENABLED.store(active, Ordering::Release);
}

pub fn controller_tester_preview() -> ControllerPreview {
    session().as_ref().map(Session::preview).unwrap_or_default()
}

pub fn controller_tester_report() -> String {
    // Take the stream lock before the tester lock, as at stream startup.
    let zones = crate::platform::controller_deadzones();
    session().as_ref().map(|s| s.report(zones)).unwrap_or_default()
}

// Already connected, idle controllers need a snapshot too. The poll loop
// visits them even without EV_KEY/EV_ABS, including after a tester restart.
pub(super) fn inventory(pads: &[Pad], scan: &str) {
    if ENABLED.load(Ordering::Acquire)
        && let Some(s) = session().as_mut()
    {
        if s.scan != scan {
            scan.clone_into(&mut s.scan);
        }
        for pad in pads {
            s.attach(pad);
        }
    }
}

pub(super) enum Event {
    Key(u16, bool),
    Axis(u16, i32),
    Report,
    Resync,
    Disconnected,
}

pub(super) fn record(pad: &Pad, event: Event) {
    if ENABLED.load(Ordering::Acquire)
        && let Some(s) = session().as_mut()
    {
        s.record(pad, event);
    }
}

#[derive(Default)]
struct Session {
    scan: String,
    active: Option<i32>,
    devices: BTreeMap<i32, Device>,
    keys: VecDeque<String>,
}

struct Device {
    connected: bool,
    name: String,
    playstation: bool,
    dualshock4: bool,
    details: String,
    state: GamepadState,
    last_key: String,
    axes: BTreeMap<u16, Axis>,
    reports: u64,
    resyncs: u64,
    last_report: Option<Instant>,
    intervals: Window,
}

struct Axis {
    value: i32,
    min: i32,
    max: i32,
}

fn axis_name(code: u16) -> &'static str {
    match code {
        padmap::ABS_X => "ABS_X",
        padmap::ABS_Y => "ABS_Y",
        padmap::ABS_Z => "ABS_Z",
        padmap::ABS_RX => "ABS_RX",
        padmap::ABS_RY => "ABS_RY",
        padmap::ABS_RZ => "ABS_RZ",
        padmap::ABS_BRAKE => "ABS_BRAKE",
        padmap::ABS_GAS => "ABS_GAS",
        padmap::ABS_HAT0X => "ABS_HAT0X",
        padmap::ABS_HAT0Y => "ABS_HAT0Y",
        padmap::ABS_HAT2X => "ABS_HAT2X",
        padmap::ABS_HAT2Y => "ABS_HAT2Y",
        _ => "ABS",
    }
}

fn mapped(pad: &Pad) -> GamepadState {
    let (buttons, left_stick, right_stick, (left_trigger, right_trigger)) = pad.state.snapshot();
    GamepadState {
        buttons,
        left_stick,
        right_stick,
        left_trigger,
        right_trigger,
        ..Default::default()
    }
}

// Sony reports the same generic "Wireless Controller" name for multiple
// models. Prefer the hardware IDs, as in Android's controller profile.
fn is_dualshock4(vendor: u16, product: u16, name: &str) -> bool {
    if vendor == 0x054c {
        return matches!(product, 0x05c4 | 0x09cc | 0x0ba0);
    }
    name.contains("dualshock 4") || name.contains("dualshock4")
}

impl Device {
    fn new(pad: &Pad) -> Self {
        let (vendor, product) = pad.identity.map_or((0, 0), |id| (id.vendor, id.product));
        let mut details = format!("  {} | rumble: {}\n", pad.path.display(), pad.can_rumble);
        if let Some(id) = pad.identity {
            let _ = writeln!(
                details,
                "  VID:PID {:04x}:{:04x} | bus 0x{:04x}",
                id.vendor, id.product, id.bustype
            );
        }
        for code in padmap::AXES {
            if let Some((min, max)) = pad.ranges[usize::from(code)] {
                let _ = writeln!(details, "  {} range [{min}, {max}]", axis_name(code));
            }
        }
        let name = pad.name.to_ascii_lowercase();
        let mut device = Self {
            connected: true,
            name: pad.name.clone(),
            dualshock4: is_dualshock4(vendor, product, &name),
            playstation: vendor == 0x054c
                || ["dualshock", "dualsense", "playstation"]
                    .iter()
                    .any(|s| name.contains(s)),
            details,
            state: mapped(pad),
            last_key: String::new(),
            axes: BTreeMap::new(),
            reports: 0,
            resyncs: 0,
            last_report: None,
            intervals: Window::default(),
        };
        device.sync_axes(pad);
        device
    }

    fn sync_axes(&mut self, pad: &Pad) {
        for code in padmap::AXES {
            if pad.ranges[usize::from(code)].is_some()
                && let Ok(info) = abs_info(pad.file.as_raw_fd(), code)
            {
                self.axis(code, info.value);
            }
        }
    }

    fn axis(&mut self, code: u16, value: i32) {
        let axis = self.axes.entry(code).or_insert(Axis {
            value,
            min: value,
            max: value,
        });
        axis.value = value;
        axis.min = axis.min.min(value);
        axis.max = axis.max.max(value);
    }

    fn report(&self, out: &mut String, zones: ControllerDeadzones) {
        let state = crate::gamepad::apply_deadzones(self.state, zones);
        let _ = writeln!(
            out,
            "  Gamepad buttons {} (0x{:08x})",
            button_names(state.buttons),
            state.buttons
        );
        let _ = writeln!(
            out,
            "  LS {:?}  RS {:?}  LT {}  RT {}",
            state.left_stick, state.right_stick, state.left_trigger, state.right_trigger
        );
        let _ = writeln!(out, "  SYN_REPORT: {} | resyncs: {}", self.reports, self.resyncs);
        if let Some(rate) = self.intervals.rate() {
            let _ = writeln!(out, "  Observed delivery: {rate:.1} Hz | {}", self.intervals.summary());
        }
        out.push_str("  Raw axes: current [observed min, max]\n");
        for (&code, axis) in &self.axes {
            let _ = writeln!(
                out,
                "  {} ({code}) {} [{}, {}]",
                axis_name(code),
                axis.value,
                axis.min,
                axis.max
            );
        }
        out.push_str(&self.details);
    }
}

impl Session {
    fn attach(&mut self, pad: &Pad) {
        if self.devices.contains_key(&pad.id) {
            return;
        }
        if self.devices.len() >= MAX_DEVICES {
            let Some((&old, _)) = self.devices.iter().find(|(_, d)| !d.connected) else {
                return;
            };
            self.devices.remove(&old);
        }
        self.devices.insert(pad.id, Device::new(pad));
    }

    fn record(&mut self, pad: &Pad, event: Event) {
        // Opening the tester can race the end of poll().
        self.attach(pad);
        let Some(d) = self.devices.get_mut(&pad.id) else { return };
        match event {
            Event::Key(code, down) => {
                let action = if down { "DOWN" } else { "UP" };
                let target = match code {
                    padmap::BTN_TL2 => "LT".into(),
                    padmap::BTN_TR2 => "RT".into(),
                    _ => pad.layout.button(code).map_or_else(|| "unmapped".into(), button_names),
                };
                d.last_key = format!("{action}  ·  EV_KEY {code}  →  {target}");
                if self.keys.len() == MAX_HISTORY {
                    self.keys.pop_front();
                }
                self.keys
                    .push_back(format!("id {} {} (0x{code:03x})", pad.id, d.last_key));
                self.active = Some(pad.id);
            }
            Event::Axis(code, value) => d.axis(code, value),
            Event::Report => {
                let now = Instant::now();
                if let Some(last) = d.last_report.replace(now) {
                    let delta = now.duration_since(last);
                    if delta <= Duration::from_millis(250) {
                        d.intervals.push(delta.as_nanos() as u64);
                    }
                }
                d.reports += 1;
                let state = mapped(pad);
                // Suppress idle stick jitter only for device selection. Always
                // display the exact values returned by the stream mapper.
                let moved = |now: i16, last: i16| {
                    // Require a crossing of 15% travel or a change above
                    // normal jitter on a stick that was already off centre.
                    const THRESHOLD: u16 = (i16::MAX as u32 * 15 / 100) as u16;
                    now.unsigned_abs() > THRESHOLD && (last.unsigned_abs() <= THRESHOLD || now.abs_diff(last) > 512)
                };
                let stick_moved = |now: (i16, i16), last: (i16, i16)| moved(now.0, last.0) || moved(now.1, last.1);
                if state.buttons != d.state.buttons
                    || stick_moved(state.left_stick, d.state.left_stick)
                    || stick_moved(state.right_stick, d.state.right_stick)
                    || (state.left_trigger > 8 && state.left_trigger != d.state.left_trigger)
                    || (state.right_trigger > 8 && state.right_trigger != d.state.right_trigger)
                {
                    self.active = Some(pad.id);
                }
                d.state = state;
            }
            Event::Resync => {
                d.state = mapped(pad);
                d.sync_axes(pad);
                d.last_report = None;
                d.resyncs += 1;
            }
            Event::Disconnected => {
                d.connected = false;
                if self.active == Some(pad.id) {
                    self.active = None;
                }
            }
        }
    }

    fn preview(&self) -> ControllerPreview {
        let Some((&id, d)) = self
            .devices
            .iter()
            .filter(|(_, d)| d.connected)
            .min_by_key(|&(&id, _)| self.active != Some(id))
        else {
            return ControllerPreview::default();
        };
        ControllerPreview {
            device: format!("{}  ·  ID {id}", d.name),
            playstation: d.playstation,
            dualshock4: d.dualshock4,
            state: d.state,
            buttons: button_names(d.state.buttons),
            last_key: d.last_key.clone(),
            touch_click: false,
        }
    }

    fn report(&self, zones: ControllerDeadzones) -> String {
        let mut out = String::from("Hestia controller tester — Linux evdev\n");
        out.push_str(&crate::platform::controller_diagnostics::describe_deadzones(zones));
        if !self.scan.is_empty() {
            let _ = writeln!(out, "{}", self.scan);
        }
        if !self.devices.values().any(|d| d.connected) {
            out.push_str("No gamepads detected. Check the connection and access to /dev/input/event*.\n");
        }
        if let Some(last) = self.keys.back() {
            let _ = writeln!(out, "Last key: {last}");
        }
        for (id, d) in &self.devices {
            let status = if d.connected { "" } else { " (disconnected)" };
            let _ = writeln!(out, "\nDevice {id}{status}: {}", d.name);
            d.report(&mut out, zones);
        }
        out.push_str("\nDelivery intervals exclude idle gaps over 250 ms and measure reader activity, not HID polling rate.\n\nRecent key events (newest first)\n");
        for event in self.keys.iter().rev() {
            let _ = writeln!(out, "{event}");
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::pad;
    use super::*;
    use crate::padmap::{ABS_X, ABS_Z, BTN_SOUTH, BTN_TR2};

    #[test]
    fn distinguishes_dualshock4_from_dualsense_and_generic_pads() {
        for product in [0x05c4, 0x09cc, 0x0ba0] {
            assert!(is_dualshock4(0x054c, product, "wireless controller"));
        }
        assert!(!is_dualshock4(0x054c, 0x0ce6, "wireless controller"));
        assert!(!is_dualshock4(0x1234, 0x09cc, "wireless controller"));
        let mut s = Session::default();
        s.attach(&pad(2, "DualShock 4"));
        assert!(s.preview().dualshock4 && s.preview().playstation);
    }

    #[test]
    fn idle_controller_is_visible_on_open_and_stream_start_clears_the_session() {
        let _no_streams = crate::platform::TEST_STREAMS.write().unwrap_or_else(|p| p.into_inner());
        let mut pad = pad(1, "DualSense");
        pad.state.key(&pad.layout, BTN_SOUTH, true);
        controller_tester_active(true);
        inventory(&[], "2 nodes denied");
        assert!(controller_tester_report().contains("2 nodes denied"));
        inventory(std::slice::from_ref(&pad), "1 gamepad");
        assert!(!controller_tester_report().contains("2 nodes denied"));
        let preview = controller_tester_preview();
        assert!(preview.playstation);
        assert_eq!(preview.buttons, "A");
        record(&pad, Event::Key(BTN_SOUTH, true));
        assert!(controller_tester_report().contains("EV_KEY 304"));
        controller_tester_active(false);
        record(&pad, Event::Key(BTN_SOUTH, false));
        assert!(controller_tester_report().is_empty());
        controller_tester_active(true);
        inventory(std::slice::from_ref(&pad), "1 gamepad");
        assert!(controller_tester_preview().last_key.is_empty());
        super::super::stream_started();
        assert!(controller_tester_preview().device.is_empty());
        assert!(controller_tester_report().is_empty());
    }

    #[test]
    fn preview_tracks_activity_ignores_stick_noise_and_falls_back_on_unplug() {
        let mut s = Session::default();
        let mut first = pad(1, "First");
        let mut second = pad(2, "Second");
        s.attach(&first);
        s.attach(&second);
        assert!(s.preview().device.starts_with("First"));
        second.state.key(&second.layout, BTN_TR2, true);
        s.record(&second, Event::Key(BTN_TR2, true));
        s.record(&second, Event::Report);
        first.state.axis(&first.layout, ABS_X, 3726, (-32768, 32767));
        s.record(&first, Event::Report);
        let preview = s.preview();
        assert!(preview.device.starts_with("Second"));
        assert_eq!(preview.state.right_trigger, 255);
        assert!(preview.last_key.contains("EV_KEY 313"));
        assert!(preview.last_key.ends_with("RT"));
        first.state.axis(&first.layout, ABS_X, 18000, (-32768, 32767));
        s.record(&first, Event::Report);
        assert!(s.preview().device.starts_with("First"));
        s.record(&second, Event::Report);
        assert!(
            s.preview().device.starts_with("First"),
            "a held trigger is not a new press"
        );
        s.record(&second, Event::Key(BTN_SOUTH, true));
        first.state.axis(&first.layout, ABS_X, 18100, (-32768, 32767));
        s.record(&first, Event::Report);
        assert!(s.preview().device.starts_with("Second"));
        s.record(&second, Event::Disconnected);
        assert!(s.preview().device.starts_with("First"));
        assert_eq!(s.preview().state.right_trigger, 0);
        s.record(&first, Event::Disconnected);
        assert!(s.preview().device.is_empty());
        assert!(
            s.report(ControllerDeadzones::OFF)
                .contains("Device 2 (disconnected): Second")
        );
    }

    #[test]
    fn report_retains_raw_extrema_and_unmapped_keys_with_bounded_history() {
        let mut s = Session::default();
        let mut p = pad(4, "Gamepad");
        s.attach(&p);
        for raw in [0, 1023, 512] {
            p.state.axis(&p.layout, ABS_Z, raw, (0, 1023));
            s.record(&p, Event::Axis(ABS_Z, raw));
            s.record(&p, Event::Report);
        }
        assert_eq!(s.preview().state.left_trigger, 128);
        p.state.key(&p.layout, BTN_SOUTH, true);
        s.record(&p, Event::Resync);
        assert_eq!(s.preview().buttons, "A");
        for _ in 0..=MAX_HISTORY {
            s.record(&p, Event::Key(0x2c0, true));
        }
        assert_eq!(s.keys.len(), MAX_HISTORY);
        let report = s.report(ControllerDeadzones::OFF);
        assert!(report.contains("ABS_Z (2) 512 [0, 1023]"));
        assert!(report.contains("SYN_REPORT: 3 | resyncs: 1"));
        assert!(report.contains("EV_KEY 704  →  unmapped"));
    }
}
