//! Game controllers: turns Android key codes and joystick axes into the
//! GameStream controller state (`GamepadState`), one slot per physical
//! controller (up to four), the way Moonlight/Artemis map them.
//!
//! Pure logic; the platform glue feeds it events and sends what it returns.

#![cfg_attr(not(target_os = "android"), allow(dead_code))]

use hestia_core::settings::ControllerDeadzones;
use hestia_core::shortcuts::{GamepadAction, GamepadShortcuts};
use hestia_core::stream::input::{GamepadState, MotionSensor, buttons};

/// Most controllers GameStream addresses.
pub const MAX_CONTROLLERS: usize = 4;

/// Device id used for the on-screen controller's slot.
pub const ON_SCREEN: i32 = i32::MIN;

/// Trigger hysteresis keeps small axis changes from repeating a command.
fn shortcut_buttons(state: GamepadState, previous: u32) -> u32 {
    let mut held = state.buttons;
    for (bit, value) in [
        (GamepadShortcuts::LT, state.left_trigger),
        (GamepadShortcuts::RT, state.right_trigger),
    ] {
        let threshold = if previous & bit == 0 { 160 } else { 96 };
        if value >= threshold {
            held |= bit;
        }
    }
    held
}

/// Tracks one controller while recording. Remember the largest simultaneous
/// combination, then wait for neutral so releases cannot navigate Settings.
#[derive(Default)]
pub(crate) struct Recording {
    index: Option<u8>,
    previous: u32,
    combination: u32,
}

impl Recording {
    pub fn update(&mut self, state: GamepadState) -> Option<u32> {
        if self.index.is_some_and(|index| index != state.index) {
            return None;
        }
        if state.active_mask & (1 << state.index) == 0 {
            *self = Self::default();
            return None;
        }
        self.previous = shortcut_buttons(state, self.previous);
        if self.previous == 0 {
            return (self.combination != 0).then_some(self.combination);
        }
        self.index = Some(state.index);
        if self.previous.count_ones() > self.combination.count_ones() {
            self.combination = self.previous;
        }
        None
    }
}

/// Per controller, per stream. A combination fires only on a new press.
/// Release buttons already forwarded to the host when the chord completes,
/// and keep them released there until they are physically released.
#[derive(Default)]
pub(crate) struct ShortcutState {
    previous: u32,
    consumed: u32,
}

impl ShortcutState {
    pub fn route(
        &mut self,
        state: &mut GamepadState,
        bindings: GamepadShortcuts,
        focused: bool,
    ) -> Option<GamepadAction> {
        let held = shortcut_buttons(*state, self.previous);
        let pressed = held & !self.previous;
        self.previous = held;
        // A releasing trigger still has travel below its digital threshold.
        // Keep that tail local until the trigger returns to rest.
        let mut down = held;
        if state.left_trigger > 8 {
            down |= GamepadShortcuts::LT;
        }
        if state.right_trigger > 8 {
            down |= GamepadShortcuts::RT;
        }
        self.consumed &= down;
        let action = if focused && pressed != 0 {
            bindings.action(held)
        } else {
            None
        };
        if action.is_some() {
            self.consumed |= held;
        }
        state.buttons &= !self.consumed;
        if self.consumed & GamepadShortcuts::LT != 0 {
            state.left_trigger = 0;
        }
        if self.consumed & GamepadShortcuts::RT != 0 {
            state.right_trigger = 0;
        }
        action
    }
}

/// Apply once to a normalized physical sample. The tester can re-evaluate
/// a stationary controller with different settings without another event.
pub fn apply_deadzones(mut state: GamepadState, zones: ControllerDeadzones) -> GamepadState {
    fn stick((x, y): (i16, i16), percent: u8) -> (i16, i16) {
        if percent == 0 {
            return (x, y);
        }
        let (fx, fy) = (f32::from(x), f32::from(y));
        let radius = fx.hypot(fy);
        let full = f32::from(i16::MAX);
        let edge = full * f32::from(percent) / 100.0;
        if radius <= edge {
            return (0, 0);
        }
        // Preserve direction, including the corners of square-range pads.
        if radius >= full {
            return (x, y);
        }
        let scale = (radius - edge) * full / ((full - edge) * radius);
        ((fx * scale).round() as i16, (fy * scale).round() as i16)
    }
    fn trigger(value: u8, percent: u8) -> u8 {
        let remaining = 100 - u32::from(percent);
        let distance = (u32::from(value) * 100).saturating_sub(255 * u32::from(percent));
        ((distance + remaining / 2) / remaining) as u8
    }
    let zones = zones.bounded();
    state.left_stick = stick(state.left_stick, zones.left_stick);
    state.right_stick = stick(state.right_stick, zones.right_stick);
    state.left_trigger = trigger(state.left_trigger, zones.left_trigger);
    state.right_trigger = trigger(state.right_trigger, zones.right_trigger);
    state
}

/// Android source bits.
pub const SOURCE_GAMEPAD: u32 = 0x0000_0401;
pub const SOURCE_JOYSTICK: u32 = 0x0100_0010;
pub const SOURCE_DPAD: u32 = 0x0000_0201;

/// Whether an event's source is a game controller (gamepad buttons, a
/// joystick, or a controller's d-pad).
pub fn is_controller_source(source: u32) -> bool {
    source & SOURCE_GAMEPAD == SOURCE_GAMEPAD || source & SOURCE_JOYSTICK == SOURCE_JOYSTICK
}

/// What an Android key code means on a controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Control {
    Button(u32),
    LeftTrigger,
    RightTrigger,
}

pub fn control_for_keycode(keycode: u32) -> Option<Control> {
    use Control::*;
    Some(match keycode {
        19 => Button(buttons::UP),
        20 => Button(buttons::DOWN),
        21 => Button(buttons::LEFT),
        22 => Button(buttons::RIGHT),
        96 => Button(buttons::A),
        97 => Button(buttons::B),
        99 => Button(buttons::X),
        100 => Button(buttons::Y),
        102 => Button(buttons::LB),
        103 => Button(buttons::RB),
        104 => LeftTrigger,
        105 => RightTrigger,
        106 => Button(buttons::LS_CLICK),
        107 => Button(buttons::RS_CLICK),
        108 => Button(buttons::PLAY),
        109 => Button(buttons::BACK),
        110 => Button(buttons::SPECIAL),
        _ => return None,
    })
}

/// One joystick motion sample (Android axis values).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Axes {
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub rz: f32,
    pub rx: f32,
    pub ry: f32,
    pub ltrigger: f32,
    pub rtrigger: f32,
    pub brake: f32,
    pub gas: f32,
    pub hat_x: f32,
    pub hat_y: f32,
}

fn stick(x: f32, y: f32) -> (i16, i16) {
    let magnitude = x.hypot(y);
    // Convert Android's unit circle before applying the shared deadzones.
    let scale = 1.0 / magnitude.max(1.0);
    let to_i16 = |v: f32| (v * scale * 32767.0).round().clamp(-32767.0, 32767.0) as i16;
    // GameStream's Y axis points up; Android's down.
    (to_i16(x), to_i16(-y))
}

fn trigger(v: f32) -> u8 {
    (v.clamp(0.0, 1.0) * 255.0).round() as u8
}

/// A phone or handheld's motion reading, as a controller held with it: the
/// sensors keep to the device's natural orientation, the player to what the
/// screen shows. `rotation` is Android's `Display.getRotation`.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn held_motion([x, y, z]: [f32; 3], rotation: i32) -> [f32; 3] {
    let (right, up) = match rotation {
        1 => (-y, x),
        2 => (-x, -y),
        3 => (y, -x),
        _ => (x, y),
    };
    [right, z, -up]
}

#[derive(Debug, Clone, Copy)]
struct Slot {
    device: i32,
    state: GamepadState,
    /// D-pad from the hat axes and from key events, kept apart so one
    /// doesn't release the other.
    hat: u32,
    keys: u32,
    analog_triggers: (bool, bool),
    /// Motion sensor readings a second the host wants.
    motion: [u16; 2],
}

/// Every controller seen in this stream.
#[derive(Debug)]
pub struct Controllers {
    slots: Vec<Slot>,
    pub(crate) deadzones: ControllerDeadzones,
}

impl Default for Controllers {
    fn default() -> Self {
        Self::new()
    }
}

impl Controllers {
    pub const fn new() -> Self {
        Self {
            slots: Vec::new(),
            deadzones: ControllerDeadzones::OFF,
        }
    }

    pub(crate) fn mask(&self) -> u16 {
        self.slots.iter().fold(0u16, |m, s| m | 1 << s.state.index)
    }

    /// The slot for `device`, assigning the next free one.
    fn slot(&mut self, device: i32) -> Option<(&mut Slot, bool)> {
        if let Some(i) = self.slots.iter().position(|s| s.device == device) {
            return Some((&mut self.slots[i], false));
        }
        if self.slots.len() >= MAX_CONTROLLERS {
            return None;
        }
        let index = (0..MAX_CONTROLLERS as u8).find(|i| self.slots.iter().all(|s| s.state.index != *i))?;
        self.slots.push(Slot {
            device,
            state: GamepadState {
                index,
                ..Default::default()
            },
            hat: 0,
            keys: 0,
            analog_triggers: (false, false),
            motion: [0; 2],
        });
        let mask = self.mask();
        for s in &mut self.slots {
            s.state.active_mask = mask;
        }
        self.slots.last_mut().map(|slot| (slot, true))
    }

    /// A newly connected controller must arrive before its first button.
    pub fn connect(&mut self, device: i32) -> Option<GamepadState> {
        let (slot, joining) = self.slot(device)?;
        joining.then_some(slot.state)
    }

    /// The host wants `sensor` of controller `index`, `hz` times a second
    /// (0: no more). Lasts until the controller goes away. Its device, if
    /// that changed anything.
    pub fn set_motion_rate(&mut self, index: u8, sensor: MotionSensor, hz: u16) -> Option<i32> {
        let slot = self.slots.iter_mut().find(|s| s.state.index == index)?;
        let rate = &mut slot.motion[sensor as usize - 1];
        (std::mem::replace(rate, hz) != hz).then_some(slot.device)
    }

    /// What the host wants from `device`, in [`MotionSensor::ALL`] order.
    pub fn motion_rates(&self, device: i32) -> [u16; 2] {
        self.slots
            .iter()
            .find(|s| s.device == device)
            .map_or([0; 2], |s| s.motion)
    }

    pub fn index_of(&self, device: i32) -> Option<u8> {
        self.slots.iter().find(|s| s.device == device).map(|s| s.state.index)
    }

    /// Android device id of controller `index`, for rumble.
    pub fn device_of(&self, index: u8) -> Option<i32> {
        self.slots.iter().find(|s| s.state.index == index).map(|s| s.device)
    }

    pub fn reset(&mut self) {
        self.slots.clear();
    }

    /// A controller key went down or up; the new state if it changed.
    pub fn key(&mut self, device: i32, keycode: u32, pressed: bool) -> Option<GamepadState> {
        let control = control_for_keycode(keycode)?;
        let (slot, joining) = self.slot(device)?;
        let before = slot.state;
        match control {
            Control::Button(bit) => {
                if pressed {
                    slot.keys |= bit;
                } else {
                    slot.keys &= !bit;
                }
            }
            Control::LeftTrigger if !slot.analog_triggers.0 => slot.state.left_trigger = if pressed { 255 } else { 0 },
            Control::RightTrigger if !slot.analog_triggers.1 => {
                slot.state.right_trigger = if pressed { 255 } else { 0 }
            }
            Control::LeftTrigger | Control::RightTrigger => {}
        }
        Self::apply_buttons(slot);
        (joining || slot.state != before).then_some(slot.state)
    }

    /// Complete evdev or on-screen sample, emitted only when the output changes.
    pub fn set(
        &mut self,
        device: i32,
        buttons: u32,
        left_stick: (i16, i16),
        right_stick: (i16, i16),
        triggers: (u8, u8),
    ) -> Option<GamepadState> {
        let zones = self.deadzones;
        let (slot, joining) = self.slot(device)?;
        let before = slot.state;
        slot.keys = buttons;
        slot.hat = 0;
        Self::apply_buttons(slot);
        slot.state.left_stick = left_stick;
        slot.state.right_stick = right_stick;
        (slot.state.left_trigger, slot.state.right_trigger) = triggers;
        if device != ON_SCREEN {
            slot.state = apply_deadzones(slot.state, zones);
        }
        (joining || slot.state != before).then_some(slot.state)
    }

    /// Releases this controller's host slot, even if its buttons are neutral.
    pub fn remove(&mut self, device: i32) -> Option<GamepadState> {
        let i = self.slots.iter().position(|s| s.device == device)?;
        let index = self.slots.remove(i).state.index;
        let mask = self.mask();
        for s in &mut self.slots {
            s.state.active_mask = mask;
        }
        Some(GamepadState {
            index,
            active_mask: mask,
            ..Default::default()
        })
    }

    /// New joystick axes; the new state if it changed.
    pub fn motion(&mut self, device: i32, a: Axes) -> Option<GamepadState> {
        let zones = self.deadzones;
        let (slot, joining) = self.slot(device)?;
        let before = slot.state;
        slot.state.left_stick = stick(a.x, a.y);
        // Most controllers put the right stick on Z/RZ; some on RX/RY.
        let (rx, ry) = if a.z != 0.0 || a.rz != 0.0 || (a.rx == 0.0 && a.ry == 0.0) {
            (a.z, a.rz)
        } else {
            (a.rx, a.ry)
        };
        slot.state.right_stick = stick(rx, ry);
        // Android returns zero for missing axes. Once a side reports analog
        // travel, ignore its duplicate L2/R2 key events, including on release.
        let left = trigger(a.ltrigger.max(a.brake));
        let right = trigger(a.rtrigger.max(a.gas));
        slot.analog_triggers.0 |= left != 0;
        slot.analog_triggers.1 |= right != 0;
        if slot.analog_triggers.0 {
            slot.state.left_trigger = left;
        }
        if slot.analog_triggers.1 {
            slot.state.right_trigger = right;
        }
        slot.state = apply_deadzones(slot.state, zones);
        slot.hat = 0;
        if a.hat_x < -0.5 {
            slot.hat |= buttons::LEFT;
        } else if a.hat_x > 0.5 {
            slot.hat |= buttons::RIGHT;
        }
        if a.hat_y < -0.5 {
            slot.hat |= buttons::UP;
        } else if a.hat_y > 0.5 {
            slot.hat |= buttons::DOWN;
        }
        Self::apply_buttons(slot);
        (joining || slot.state != before).then_some(slot.state)
    }

    fn apply_buttons(slot: &mut Slot) {
        slot.state.buttons = slot.keys | slot.hat;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hestia_core::shortcuts::ShortcutAction;

    #[test]
    fn recording_requires_simultaneous_buttons_on_one_connected_pad() {
        let mut rec = Recording::default();
        let mut pads = Controllers::new();
        assert_eq!(rec.update(pads.key(1, 96, true).unwrap()), None);
        assert_eq!(rec.update(pads.key(2, 97, true).unwrap()), None);
        assert_eq!(rec.update(pads.remove(1).unwrap()), None);
        assert_eq!(rec.update(pads.key(2, 97, false).unwrap()), None);
        assert_eq!(rec.update(pads.key(2, 109, true).unwrap()), None);
        assert_eq!(rec.update(pads.key(2, 104, true).unwrap()), None);
        assert_eq!(rec.update(pads.key(2, 109, false).unwrap()), None);
        assert_eq!(
            rec.update(pads.key(2, 104, false).unwrap()),
            Some(buttons::BACK | GamepadShortcuts::LT)
        );
    }

    #[test]
    fn shortcuts_fire_on_press_and_filter_only_the_consumed_buttons() {
        let mut shortcuts = GamepadShortcuts::default();
        let combo = buttons::BACK | buttons::Y;
        shortcuts
            .assign(GamepadAction::Shortcut(ShortcutAction::Stats), combo)
            .unwrap();
        let mut pad = ShortcutState::default();
        let mut route = |buttons, focused| {
            let mut state = GamepadState {
                buttons,
                left_trigger: 42,
                right_stick: (1, 2),
                ..Default::default()
            };
            let action = pad.route(&mut state, shortcuts, focused);
            assert_eq!((state.left_trigger, state.right_stick), (42, (1, 2)));
            (action, state.buttons)
        };
        assert_eq!(route(buttons::BACK, true), (None, buttons::BACK));
        assert_eq!(
            route(combo, true),
            (Some(GamepadAction::Shortcut(ShortcutAction::Stats)), 0)
        );
        assert_eq!(route(combo, true), (None, 0));
        assert_eq!(route(combo | buttons::X, true), (None, buttons::X));
        assert_eq!(route(combo, true), (None, 0));
        assert_eq!(route(buttons::Y, true), (None, 0));
        assert_eq!(route(0, true), (None, 0));
        assert_eq!(route(combo, false), (None, combo));
        assert_eq!(route(combo, true), (None, combo));
        assert_eq!(route(0, true), (None, 0));
        assert_eq!(
            route(combo, true),
            (Some(GamepadAction::Shortcut(ShortcutAction::Stats)), 0)
        );
    }

    #[test]
    fn trigger_noise_does_not_repeat_shortcuts() {
        let mut shortcuts = GamepadShortcuts::default();
        shortcuts
            .assign(
                GamepadAction::Shortcut(ShortcutAction::MouseCapture),
                buttons::Y | GamepadShortcuts::RT,
            )
            .unwrap();
        let mut pad = ShortcutState::default();
        for (value, expected) in [
            (200, true),
            (150, false),
            (170, false),
            (70, false),
            (0, false),
            (255, true),
        ] {
            let mut state = GamepadState {
                buttons: buttons::Y,
                right_trigger: value,
                ..Default::default()
            };
            assert_eq!(pad.route(&mut state, shortcuts, true).is_some(), expected);
            assert_eq!((state.buttons, state.right_trigger), (0, 0));
        }
    }

    #[test]
    fn sources() {
        assert!(is_controller_source(SOURCE_GAMEPAD));
        assert!(is_controller_source(SOURCE_GAMEPAD | SOURCE_DPAD | 0x101));
        assert!(is_controller_source(SOURCE_JOYSTICK));
        assert!(!is_controller_source(0x101), "keyboard");
        assert!(!is_controller_source(SOURCE_DPAD), "TV remote d-pad");
        assert!(!is_controller_source(0x1002), "touchscreen");
    }

    #[test]
    fn a_handheld_moves_like_a_controller() {
        const G: f32 = 9.8;
        for rotation in 0..4 {
            assert_eq!(held_motion([0.0, 0.0, G], rotation), [0.0, G, 0.0], "flat on a table");
        }
        // Upright, whichever edge is at the top: what points at the player
        // on a controller lying flat points down.
        for (gravity, rotation) in [
            ([0.0, G, 0.0], 0),
            ([G, 0.0, 0.0], 1),
            ([0.0, -G, 0.0], 2),
            ([-G, 0.0, 0.0], 3),
        ] {
            assert_eq!(held_motion(gravity, rotation), [0.0, 0.0, -G], "rotation {rotation}");
        }
    }

    #[test]
    fn motion_requests_end_with_the_controller() {
        let mut pads = Controllers::new();
        pads.connect(17);
        pads.connect(18);
        assert_eq!(pads.set_motion_rate(1, MotionSensor::Gyroscope, 100), Some(18));
        assert_eq!(pads.set_motion_rate(1, MotionSensor::Gyroscope, 100), None);
        assert_eq!(pads.set_motion_rate(2, MotionSensor::Gyroscope, 100), None);
        assert_eq!((pads.motion_rates(17), pads.motion_rates(18)), ([0, 0], [0, 100]));
        // The next controller in the slot gets its own request.
        pads.remove(18);
        pads.connect(19);
        assert_eq!(pads.index_of(19), Some(1));
        assert_eq!(pads.motion_rates(19), [0, 0]);
    }

    #[test]
    fn connection_precedes_input_and_reconnection_reuses_a_released_slot() {
        let mut pads = Controllers::new();
        let first = pads.connect(17).unwrap();
        assert_eq!((first.index, first.active_mask, first.buttons), (0, 1, 0));
        assert_eq!(pads.connect(17), None);
        assert_eq!(pads.key(17, 96, true).unwrap().index, first.index);
        let second = pads.connect(18).unwrap();
        assert_eq!((second.index, second.active_mask), (1, 3));
        assert_eq!(pads.remove(17).unwrap().active_mask, 2);
        let replacement = pads.connect(19).unwrap();
        assert_eq!(
            (replacement.index, replacement.active_mask, replacement.buttons),
            (0, 3, 0)
        );
        pads.reset();
        assert_eq!(pads.connect(18).unwrap().index, 0);
    }

    #[test]
    fn buttons_and_slots() {
        let mut c = Controllers::default();
        let s = c.key(7, 96, true).unwrap();
        assert_eq!((s.index, s.buttons, s.active_mask), (0, buttons::A, 0b1));
        assert!(c.key(7, 96, true).is_none(), "no change, nothing to send");
        let s = c.key(9, 100, true).unwrap();
        assert_eq!((s.index, s.buttons, s.active_mask), (1, buttons::Y, 0b11));
        assert_eq!(c.key(7, 96, false).unwrap().buttons, 0);
        assert_eq!(c.device_of(1), Some(9));
        assert!(c.key(7, 4, true).is_none(), "BACK isn't a controller button here");
    }

    #[test]
    fn radial_deadzones_keep_direction_and_full_travel() {
        let zones = ControllerDeadzones {
            left_stick: 20,
            right_stick: 40,
            left_trigger: 20,
            right_trigger: 60,
        };
        let raw = GamepadState {
            left_stick: (9830, -13107), // 50% travel, 3:4 diagonal
            right_stick: (9000, 9000),  // 38.8%
            left_trigger: 51,
            right_trigger: 204,
            buttons: buttons::A,
            ..Default::default()
        };
        assert_eq!(apply_deadzones(raw, ControllerDeadzones::OFF), raw);
        let result = apply_deadzones(raw, zones);
        assert_eq!(result.left_stick, (7373, -9830));
        assert_eq!(result.right_stick, (0, 0));
        assert_eq!((result.left_trigger, result.right_trigger), (0, 128));
        assert_eq!(result.buttons, buttons::A);
        let full = GamepadState {
            left_stick: (i16::MIN, i16::MAX),
            right_stick: (0, i16::MAX),
            left_trigger: 255,
            right_trigger: 255,
            ..raw
        };
        assert_eq!(apply_deadzones(full, zones), full);
        // Both components are inside 30%, but the diagonal is outside.
        let diagonal = apply_deadzones(
            raw,
            ControllerDeadzones {
                right_stick: 30,
                ..zones
            },
        );
        assert!(diagonal.right_stick.0 > 0);
        assert_eq!(diagonal.right_stick.0, diagonal.right_stick.1);
    }

    #[test]
    fn controller_filtering_is_applied_once_and_skips_touch_controls() {
        let mut pads = Controllers::new();
        pads.deadzones = ControllerDeadzones {
            left_stick: 20,
            right_stick: 10,
            left_trigger: 20,
            right_trigger: 10,
        };
        let axes = Axes {
            x: 0.6,
            ry: 0.05,
            brake: 0.6,
            gas: 0.05,
            ..Default::default()
        };
        let android = pads.motion(2, axes).unwrap();
        assert_eq!(android.left_stick, (16383, 0));
        assert_eq!(android.right_stick, (0, 0));
        assert_eq!((android.left_trigger, android.right_trigger), (128, 0));
        let key = pads.key(2, 96, true).unwrap();
        assert_eq!(key.left_stick, android.left_stick);
        assert_eq!(key.left_trigger, 128);
        assert!(pads.key(2, 105, true).is_none(), "duplicate key bypassed the deadzone");
        assert!(pads.key(2, 105, false).is_none());
        assert!(
            pads.key(2, 104, true).is_none(),
            "duplicate key replaced a partial pull"
        );
        assert!(pads.key(2, 104, false).is_none());
        let desktop = pads.set(3, 0, (19660, 0), (0, -1638), (153, 13)).unwrap();
        assert_eq!(desktop.left_stick, android.left_stick);
        assert_eq!(desktop.right_stick, android.right_stick);
        assert_eq!((desktop.left_trigger, desktop.right_trigger), (128, 0));
        assert!(pads.set(3, 0, (19660, 0), (10, -5), (153, 0)).is_none());
        let touch = pads.set(ON_SCREEN, 0, (500, 100), (0, 0), (25, 1)).unwrap();
        assert_eq!(touch.left_stick, (500, 100));
        assert_eq!((touch.left_trigger, touch.right_trigger), (25, 1));
    }

    #[test]
    fn sticks_triggers_and_hat() {
        let mut c = Controllers::default();
        c.deadzones = ControllerDeadzones {
            left_stick: 7,
            right_stick: 7,
            ..ControllerDeadzones::OFF
        };
        let s = c
            .motion(
                1,
                Axes {
                    x: 1.0,
                    y: 0.0,
                    z: 0.0,
                    rz: 1.0,
                    ltrigger: 0.5,
                    gas: 1.0,
                    hat_x: -1.0,
                    hat_y: 1.0,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(s.left_stick, (32767, 0));
        assert_eq!(s.right_stick, (0, -32767), "down on Android is negative here");
        assert_eq!((s.left_trigger, s.right_trigger), (128, 255));
        assert_eq!(s.buttons, buttons::LEFT | buttons::DOWN);

        // Inside the deadzone: centred.
        let s = c
            .motion(
                1,
                Axes {
                    x: 0.03,
                    y: 0.03,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!((s.left_stick, s.buttons), ((0, 0), 0));

        // Right stick on RX/RY when Z/RZ stay at rest.
        let s = c
            .motion(
                1,
                Axes {
                    rx: -1.0,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(s.right_stick, (-32767, 0));
    }

    #[test]
    fn hat_and_key_dpad_dont_release_each_other() {
        let mut c = Controllers::default();
        c.key(1, 19, true); // d-pad up as a key
        let s = c
            .motion(
                1,
                Axes {
                    hat_x: 1.0,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(s.buttons, buttons::UP | buttons::RIGHT);
        let s = c.motion(1, Axes::default()).unwrap();
        assert_eq!(s.buttons, buttons::UP);
    }

    #[test]
    fn digital_triggers() {
        let mut c = Controllers::default();
        assert_eq!(c.key(1, 104, true).unwrap().left_trigger, 255);
        assert!(
            c.motion(1, Axes::default()).is_none(),
            "analog 0 doesn't release a held digital trigger"
        );
        assert_eq!(c.key(1, 104, false).unwrap().left_trigger, 0);
    }

    #[test]
    fn whole_state_and_removal() {
        let mut c = Controllers::default();
        c.key(5, 96, true);
        let s = c.set(ON_SCREEN, buttons::B, (100, -100), (0, 0), (0, 255)).unwrap();
        assert_eq!(
            (s.index, s.buttons, s.active_mask, s.right_trigger),
            (1, buttons::B, 0b11, 255)
        );
        assert!(c.set(ON_SCREEN, buttons::B, (100, -100), (0, 0), (0, 255)).is_none());
        assert_eq!(
            c.remove(ON_SCREEN),
            Some(GamepadState {
                index: 1,
                active_mask: 0b1,
                ..Default::default()
            })
        );
        assert_eq!(c.remove(ON_SCREEN), None);
        assert_eq!(c.key(5, 96, false).unwrap().active_mask, 0b1);
        let neutral = c.set(9, 0, (0, 0), (0, 0), (0, 0)).unwrap();
        assert_eq!((neutral.index, neutral.active_mask), (1, 0b11));
        assert_eq!(c.remove(9).unwrap().active_mask, 0b1);
    }

    #[test]
    fn at_most_four_controllers() {
        let mut c = Controllers::default();
        for d in 0..4 {
            assert!(c.key(d, 96, true).is_some());
        }
        assert!(c.key(99, 96, true).is_none());
        c.reset();
        assert_eq!(c.key(99, 96, true).unwrap().index, 0);
    }
}
