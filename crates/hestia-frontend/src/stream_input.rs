//! Translates stream input and gestures without depending on the frontend.

use std::time::{Duration, Instant};

use hestia_core::stream::InputEvent;
use hestia_core::stream::input::{Modifiers, MotionSensor, MouseButton, PenTool, TouchPhase, vk};

use crate::input::{PointerPhase, PointerTool, RawPointer, TouchRouter};
use crate::keymap::{self, Mapped};
use crate::touch::{self, Trackpad};
use crate::typing;
use crate::virtual_pad::{PadState, VirtualPad};

/// Shortest gap between two mouse motion packets. Short enough that
/// every frame of a fast game gets motion, long enough that a 1000 Hz mouse
/// costs half as many packets: each is acknowledged and injected on its own.
const MOTION_INTERVAL: Duration = Duration::from_millis(2);
/// A press this soon after the stream got the input back is the click that
/// gave it back: which of the two is reported first depends on the desktop.
const FOCUS_CLICK: Duration = Duration::from_millis(150);

const TOUCH_SCROLL_SPEED: f32 = 2.0;
const TRACKPAD_SPEED: f32 = 1.4;
const MAX_ZOOM: f32 = 4.0;

/// Geometry of the video relative to the stream view, in logical pixels.
pub(crate) struct Picture {
    pub(crate) centre: (f32, f32),
    pub(crate) size: (f32, f32),
}

struct PinchStart {
    distance: f32,
    mid: (f32, f32),
    zoom: f32,
    pan: (f32, f32),
    centre: (f32, f32),
    size: (f32, f32),
}

struct Zoom {
    on: bool,
    factor: f32,
    pan: (f32, f32),
    pinch: Option<PinchStart>,
}

impl Default for Zoom {
    fn default() -> Self {
        Self {
            on: false,
            factor: 1.0,
            pan: (0.0, 0.0),
            pinch: None,
        }
    }
}

pub(crate) enum GestureAction {
    Pointer,
    Consumed,
    Zoom(f32, (f32, f32)),
    ToggleKeyboard,
}

/// What a platform's soft keyboard sent outside ordinary key events.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) enum ImeEvent {
    Text(String),
    DeleteBefore(usize),
}

/// Keys and mouse buttons the host holds down because of us. When the
/// stream loses the keyboard (another window, the menu) their releases go
/// elsewhere, so they are all let go at once instead of repeating or
/// staying pressed on the host.
#[derive(Debug, Default)]
pub(crate) struct Held {
    keys: Vec<u16>,
    buttons: Vec<MouseButton>,
    /// Controllers whose gyroscope last said they were turning. The host
    /// keeps the last reading, so it would go on turning.
    turning: Vec<u8>,
}

impl Held {
    /// Notes what `event` presses or releases.
    pub(crate) fn track(&mut self, event: &InputEvent) {
        match *event {
            InputEvent::Key { key, pressed, .. } => {
                self.keys.retain(|&k| k != key);
                if pressed {
                    self.keys.push(key);
                }
            }
            InputEvent::MouseButton { button, pressed } => {
                self.buttons.retain(|&b| b != button);
                if pressed {
                    self.buttons.push(button);
                }
            }
            InputEvent::GamepadMotion {
                index,
                sensor: MotionSensor::Gyroscope,
                value,
            } => {
                self.turning.retain(|&i| i != index);
                if value != [0.0; 3] {
                    self.turning.push(index);
                }
            }
            _ => {}
        }
    }

    /// Whether the host has `key` down.
    pub(crate) fn holds(&self, key: u16) -> bool {
        self.keys.contains(&key)
    }

    /// The modifiers held right now.
    pub(crate) fn modifiers(&self) -> Modifiers {
        let held = |keys: &[u16]| self.keys.iter().any(|k| keys.contains(k));
        Modifiers {
            shift: held(&[vk::SHIFT, vk::LSHIFT, vk::RSHIFT]),
            ctrl: held(&[vk::CONTROL, vk::LCONTROL, vk::RCONTROL]),
            alt: held(&[vk::MENU, vk::LMENU, vk::RMENU]),
            meta: held(&[vk::LWIN, vk::RWIN]),
        }
    }

    /// Releases for everything held: keys, then modifiers, then buttons, then
    /// the gyroscopes.
    pub(crate) fn release_all(&mut self) -> Vec<InputEvent> {
        let mut keys = std::mem::take(&mut self.keys);
        keys.sort_by_key(|&k| vk::is_modifier(k));
        let buttons = std::mem::take(&mut self.buttons);
        keys.into_iter()
            .map(|key| InputEvent::Key {
                key,
                pressed: false,
                modifiers: Modifiers::default(),
            })
            .chain(
                buttons
                    .into_iter()
                    .map(|button| InputEvent::MouseButton { button, pressed: false }),
            )
            .chain(
                std::mem::take(&mut self.turning)
                    .into_iter()
                    .map(|index| InputEvent::GamepadMotion {
                        index,
                        sensor: MotionSensor::Gyroscope,
                        value: [0.0; 3],
                    }),
            )
            .collect()
    }
}

/// Where the video is in the stream view, in logical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(crate) struct VideoRect {
    pub(crate) origin: (f32, f32),
    pub(crate) size: (f32, f32),
}

impl VideoRect {
    /// `point` (in the view) relative to the video.
    pub(crate) fn local(&self, (x, y): (f32, f32)) -> (f32, f32) {
        (x - self.origin.0, y - self.origin.1)
    }

    pub(crate) fn picture(&self) -> Picture {
        Picture {
            centre: (self.origin.0 + self.size.0 / 2.0, self.origin.1 + self.size.1 / 2.0),
            size: self.size,
        }
    }
}

pub(crate) struct StreamInput {
    width: u32,
    trackpad: Trackpad,
    touch_id: u64,
    fingers: touch::FingerTaps,
    /// A finger holds the left button in [`TouchMode::Mouse`](hestia_core::TouchMode::Mouse).
    touch_pressed: bool,
    pad: VirtualPad,
    pad_visible: bool,
    view: (f32, f32),
    zoom: Zoom,
    /// Logical pixels to physical ones (raw pointers come in physical).
    scale: f32,
    video: VideoRect,
    /// The platform hands over every finger itself ([`RawPointer`]s); the
    /// toolkit's touches only say which touch is the stream's.
    pub(crate) raw_touch: bool,
    pub(crate) router: TouchRouter,
    /// The stream view has the keyboard (window focused, menu closed).
    pub(crate) focused: bool,
    /// When the stream last got the keyboard.
    focused_at: Option<Instant>,
    /// Mouse buttons whose press stayed here (a bit each): so does their
    /// release.
    kept_buttons: u8,
    /// Pointer capture asked for: the host gets relative motion.
    pub(crate) capture: bool,
    motion_remainder: (f64, f64),
    /// Captured-pointer deltas waiting for the next motion packet.
    pending_motion: (i32, i32),
    /// Where the free mouse is, waiting for the next motion packet.
    pending_position: Option<InputEvent>,
    last_motion: Option<Instant>,
    /// A [`flush_motion`](Self::flush_motion) is on its way.
    flush_scheduled: bool,
    /// The host takes pen and touch events.
    pub(crate) pen_and_touch: bool,
}

impl StreamInput {
    pub(crate) fn new(width: u32, view: (f32, f32), pad_visible: bool) -> Self {
        let mut pad = VirtualPad::default();
        pad.resize(view.0, view.1);
        Self {
            width,
            trackpad: Trackpad::new(),
            touch_id: 0,
            fingers: touch::FingerTaps::default(),
            touch_pressed: false,
            pad,
            pad_visible,
            view,
            zoom: Zoom::default(),
            scale: 1.0,
            video: VideoRect {
                origin: (0.0, 0.0),
                size: view,
            },
            raw_touch: false,
            router: TouchRouter::default(),
            focused: true,
            focused_at: None,
            kept_buttons: 0,
            capture: false,
            motion_remainder: (0.0, 0.0),
            pending_position: None,
            pending_motion: (0, 0),
            last_motion: None,
            flush_scheduled: false,
            pen_and_touch: false,
        }
    }

    pub(crate) fn view_size(&self) -> (f32, f32) {
        self.view
    }

    pub(crate) fn scale(&self) -> f32 {
        self.scale
    }

    pub(crate) fn resize(&mut self, width: f32, height: f32, scale: f32) -> bool {
        if scale.is_finite() && scale > 0.0 {
            self.scale = scale;
        }
        if self.view == (width, height) {
            return false;
        }
        self.view = (width, height);
        self.pad.resize(width, height);
        self.pad_visible
    }

    /// The toolkit's latest word on where the video is.
    pub(crate) fn set_video(&mut self, video: VideoRect) {
        self.video = video;
    }

    pub(crate) fn video(&self) -> VideoRect {
        self.video
    }

    /// A raw pointer's position in the stream view (logical pixels).
    pub(crate) fn view_point(&self, pointer: &RawPointer) -> (f32, f32) {
        (pointer.x / self.scale, pointer.y / self.scale)
    }

    /// Pointer capture is on and the stream has the input: relative motion.
    pub(crate) fn captured(&self) -> bool {
        self.capture && self.focused
    }

    /// The stream got (`true`) or lost the keyboard and mouse.
    pub(crate) fn set_focused(&mut self, focused: bool, now: Instant) {
        self.focused = focused;
        self.focused_at = focused.then_some(now);
    }

    /// Mouse capture is on but another window or the menu has the input: the
    /// mouse is only passing over the picture, and the host must not notice.
    pub(crate) fn capture_waits(&self) -> bool {
        self.capture && !self.focused
    }

    /// Whether a mouse event stays here because of [`Self::capture_waits`].
    /// So does the click that brings a captured stream back: it chose a
    /// window here, and in the game it would be a shot. `kind` and `button`
    /// as in `Controller::stream_pointer`.
    pub(crate) fn keeps_mouse(&mut self, kind: i32, button: i32, now: Instant) -> bool {
        let bit = u32::try_from(button).ok().and_then(|b| 1u8.checked_shl(b)).unwrap_or(0);
        match kind {
            0 => {
                let just_focused = self.focused_at.is_some_and(|at| now.duration_since(at) < FOCUS_CLICK);
                let keep = self.capture_waits() || (self.captured() && just_focused);
                if keep {
                    self.kept_buttons |= bit;
                } else {
                    self.kept_buttons &= !bit;
                }
                keep
            }
            1 if self.kept_buttons & bit != 0 => {
                self.kept_buttons &= !bit;
                true
            }
            _ => self.capture_waits(),
        }
    }

    /// Relative mouse motion while captured, one packet per `MOTION_INTERVAL`.
    /// A high-rate mouse reports a sample every 1 ms or less and each one would
    /// otherwise be its own control packet, so the deltas add up and go out
    /// together. What a glide leaves behind goes out by itself after
    /// [`Self::flush_delay`].
    pub(crate) fn relative_motion(&mut self, dx: f64, dy: f64, now: Instant) -> Option<InputEvent> {
        self.collect_motion(dx, dy);
        if self
            .last_motion
            .is_some_and(|sent| now.duration_since(sent) < MOTION_INTERVAL)
        {
            return None;
        }
        self.take_motion(now)
    }

    /// The free mouse's position, one packet per `MOTION_INTERVAL` as well: a
    /// newer position replaces the one that waits.
    pub(crate) fn absolute_motion(&mut self, position: InputEvent, now: Instant) -> Option<InputEvent> {
        self.pending_position = Some(position);
        if self
            .last_motion
            .is_some_and(|sent| now.duration_since(sent) < MOTION_INTERVAL)
        {
            return None;
        }
        self.take_motion(now)
    }

    /// Adds one sample to the pending motion, carrying the fraction over.
    fn collect_motion(&mut self, dx: f64, dy: f64) {
        let (fx, fy) = (dx + self.motion_remainder.0, dy + self.motion_remainder.1);
        let (ix, iy) = (fx.trunc(), fy.trunc());
        self.motion_remainder = (fx - ix, fy - iy);
        self.pending_motion.0 += ix as i32;
        self.pending_motion.1 += iy as i32;
    }

    /// How long until the motion [`Self::relative_motion`] or
    /// [`Self::absolute_motion`] kept back is due,
    /// when nothing is set to send it yet: the caller then calls
    /// [`Self::flush_motion`] after that long.
    pub(crate) fn flush_delay(&mut self, now: Instant) -> Option<Duration> {
        if self.flush_scheduled || (self.pending_motion == (0, 0) && self.pending_position.is_none()) {
            return None;
        }
        self.flush_scheduled = true;
        let sent = self
            .last_motion
            .map_or(MOTION_INTERVAL, |sent| now.duration_since(sent));
        Some(MOTION_INTERVAL.saturating_sub(sent))
    }

    /// The motion still waiting, once it is due. A packet may have left since
    /// the flush was set, with more waiting now: ask
    /// [`Self::flush_delay`] again after this.
    pub(crate) fn flush_motion(&mut self, now: Instant) -> Option<InputEvent> {
        self.flush_scheduled = false;
        let due = self
            .last_motion
            .is_none_or(|sent| now.duration_since(sent) >= MOTION_INTERVAL);
        due.then(|| self.take_motion(now)).flatten()
    }

    /// What has collected since the last packet, now: before a click, or
    /// before the mouse goes elsewhere.
    pub(crate) fn take_motion(&mut self, now: Instant) -> Option<InputEvent> {
        let motion = self.pending_position.take().or_else(|| {
            let (dx, dy) = std::mem::take(&mut self.pending_motion);
            let clamp = |v: i32| v.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
            let (dx, dy) = (clamp(dx), clamp(dy));
            (dx != 0 || dy != 0).then_some(InputEvent::MouseMove { dx, dy })
        });
        if motion.is_some() {
            self.last_motion = Some(now);
        }
        motion
    }

    pub(crate) fn toggle_pad(&mut self) -> bool {
        self.pad_visible = !self.pad_visible;
        self.pad.resize(self.view.0, self.view.1);
        self.pad_visible
    }

    pub(crate) fn pad(&self) -> &VirtualPad {
        &self.pad
    }

    #[cfg(target_os = "android")]
    pub(crate) fn reset_pad(&mut self) {
        self.pad.resize(self.view.0, self.view.1);
        self.pad.take_click();
    }

    pub(crate) fn visible_pad_state(&self) -> Option<PadState> {
        self.pad_visible.then(|| self.pad.state())
    }

    /// Returns the on-screen controller state and its pending stick click.
    pub(crate) fn pad_event(
        &mut self,
        kind: i32,
        finger: i32,
        (x, y): (f32, f32),
        now: Instant,
    ) -> Option<(PadState, u32)> {
        if !self.pad_visible {
            return None;
        }
        match kind {
            0 if self.pad.down(finger, x, y, now) => {}
            2 if self.pad.owns(finger) => self.pad.moved(finger, x, y),
            1 | 3 if self.pad.owns(finger) => self.pad.up(finger, now),
            _ => return None,
        }
        Some((self.pad.state(), self.pad.take_click()))
    }

    pub(crate) fn toggle_zoom(&mut self) -> bool {
        self.zoom = Zoom {
            on: !self.zoom.on,
            ..Zoom::default()
        };
        self.zoom.on
    }

    /// The trackpad and direct pointer only follow the first finger. A second
    /// finger cancels a pending click or drag and starts a gesture.
    pub(crate) fn multi_finger(
        &mut self,
        kind: i32,
        finger: i32,
        (x, y): (f32, f32),
        picture: Picture,
        now: Instant,
        mut emit: impl FnMut(InputEvent),
    ) -> GestureAction {
        let consumed = match kind {
            0 => {
                let was_multi = self.fingers.multi();
                self.fingers.down(finger, x, y, now);
                if self.fingers.multi() && !was_multi {
                    self.touch_id += 1;
                    trackpad_events(self.trackpad.cancel()).for_each(&mut emit);
                    self.release_touch(&mut emit);
                }
                self.fingers.multi()
            }
            2 => {
                let (dx, dy) = self.fingers.moved(finger, x, y);
                if self.zoom.on && self.fingers.count() == 2 {
                    return match self.pinch(picture) {
                        Some((factor, pan)) => GestureAction::Zoom(factor, pan),
                        None => GestureAction::Consumed,
                    };
                }
                // The first finger leads the two-finger scroll gesture.
                if self.fingers.count() == 2 && self.fingers.primary() == Some(finger) {
                    let amount = |v: f32| (v * TOUCH_SCROLL_SPEED).round().clamp(-32767.0, 32767.0) as i16;
                    let (horizontal, vertical) = (amount(-dx), amount(dy));
                    if horizontal != 0 || vertical != 0 {
                        emit(InputEvent::Scroll { vertical, horizontal });
                    }
                }
                self.fingers.multi() || self.fingers.primary() != Some(finger)
            }
            1 | 3 => {
                self.zoom.pinch = None;
                let secondary = self.fingers.multi() || self.fingers.primary() != Some(finger);
                let tap = if kind == 1 {
                    self.fingers.up(finger, now)
                } else {
                    self.fingers.reset();
                    None
                };
                match tap {
                    Some(2) => {
                        for pressed in [true, false] {
                            emit(InputEvent::MouseButton {
                                button: MouseButton::Right,
                                pressed,
                            });
                        }
                    }
                    Some(3..) => return GestureAction::ToggleKeyboard,
                    _ => {}
                }
                secondary || tap.is_some()
            }
            _ => false,
        };
        if consumed {
            GestureAction::Consumed
        } else {
            GestureAction::Pointer
        }
    }

    /// Zooms about the midpoint between two fingers and pans with it.
    fn pinch(&mut self, picture: Picture) -> Option<(f32, (f32, f32))> {
        let ((ax, ay), (bx, by)) = self.fingers.pair()?;
        let distance = (bx - ax).hypot(by - ay).max(1.0);
        let mid = ((ax + bx) / 2.0, (ay + by) / 2.0);
        let z = &mut self.zoom;
        let start = z.pinch.get_or_insert(PinchStart {
            distance,
            mid,
            zoom: z.factor,
            pan: z.pan,
            centre: picture.centre,
            size: (picture.size.0 / z.factor, picture.size.1 / z.factor),
        });
        let factor = (start.zoom * distance / start.distance).clamp(1.0, MAX_ZOOM);
        // The picture point under the fingers stays under them.
        let anchor = (
            (start.mid.0 - start.centre.0) / start.zoom,
            (start.mid.1 - start.centre.1) / start.zoom,
        );
        let base = (start.centre.0 - start.pan.0, start.centre.1 - start.pan.1);
        let limit = |size: f32| size * (factor - 1.0) / 2.0;
        let pan = (
            (mid.0 - anchor.0 * factor - base.0).clamp(-limit(start.size.0), limit(start.size.0)),
            (mid.1 - anchor.1 * factor - base.1).clamp(-limit(start.size.1), limit(start.size.1)),
        );
        if (factor, pan) == (z.factor, z.pan) {
            return None;
        }
        (z.factor, z.pan) = (factor, pan);
        Some((factor, pan))
    }

    /// Applies a trackpad action and returns a token if a long press should
    /// be scheduled by the frontend.
    pub(crate) fn trackpad_event(
        &mut self,
        kind: i32,
        (x, y): (f32, f32),
        video_width: f32,
        now: Instant,
        emit: impl FnMut(InputEvent),
    ) -> Option<u64> {
        let outputs = match kind {
            0 => {
                self.touch_id += 1;
                self.trackpad.down(x, y, now)
            }
            1 => self.trackpad.up(now),
            2 => {
                let scale = TRACKPAD_SPEED * self.width as f32 / video_width.max(1.0);
                self.trackpad.moved(x, y, scale)
            }
            _ => self.trackpad.cancel(),
        };
        trackpad_events(outputs).for_each(emit);
        (kind == 0).then_some(self.touch_id)
    }

    pub(crate) fn long_press(&mut self, touch_id: u64, now: Instant, emit: impl FnMut(InputEvent)) {
        if self.touch_id == touch_id {
            trackpad_events(self.trackpad.long_press(now)).for_each(emit);
        }
    }

    pub(crate) fn reset_touch(&mut self, mut emit: impl FnMut(InputEvent)) {
        trackpad_events(self.trackpad.cancel()).for_each(&mut emit);
        self.release_touch(emit);
        self.fingers.reset();
    }

    /// A finger as the mouse: the pointer goes where it is, and the left
    /// button is down while it is.
    pub(crate) fn direct_touch(
        &mut self,
        kind: i32,
        at: (f32, f32),
        size: (f32, f32),
        mut emit: impl FnMut(InputEvent),
    ) {
        for event in absolute_pointer(if kind == 0 { 0 } else { 2 }, 0, at, size, true) {
            self.touch_pressed |= matches!(event, InputEvent::MouseButton { .. });
            emit(event);
        }
        // Lifted, or taken away by the system.
        if matches!(kind, 1 | 3) {
            self.release_touch(emit);
        }
    }

    fn release_touch(&mut self, mut emit: impl FnMut(InputEvent)) {
        if std::mem::take(&mut self.touch_pressed) {
            emit(InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: false,
            });
        }
    }
}

fn trackpad_events(outputs: Vec<touch::Output>) -> impl Iterator<Item = InputEvent> {
    outputs.into_iter().map(|o| match o {
        touch::Output::Move { dx, dy } => InputEvent::MouseMove { dx, dy },
        touch::Output::Button { button, pressed } => InputEvent::MouseButton { button, pressed },
    })
}

pub(crate) fn key(text: &str, pressed: bool, repeat: bool, mut modifiers: Modifiers) -> Option<InputEvent> {
    match keymap::map(text) {
        // The host repeats a held key. Text packets contain a complete input
        // event, so repeated text needs to be forwarded for each press.
        Some(Mapped::Key { code, implied_shift }) if !repeat => {
            // A printable fallback can arrive without the Shift that produced it.
            // For shortcuts, use the modifiers the toolkit actually reported.
            modifiers.shift |= implied_shift && !(modifiers.ctrl || modifiers.alt || modifiers.meta);
            Some(InputEvent::Key {
                key: code,
                pressed,
                modifiers,
            })
        }
        Some(Mapped::Text(text)) if pressed => Some(InputEvent::Text(text)),
        _ => None,
    }
}

/// The frontend coordinates are relative to the video rather than the screen.
pub(crate) fn absolute_pointer(
    kind: i32,
    button: i32,
    (x, y): (f32, f32),
    (width, height): (f32, f32),
    touch: bool,
) -> impl Iterator<Item = InputEvent> {
    if width < 1.0 || height < 1.0 {
        return [None, None].into_iter().flatten();
    }
    let clamp = |v: f32, max: f32| v.clamp(0.0, max - 1.0).round() as i16;
    let position = InputEvent::MousePosition {
        x: clamp(x, width),
        y: clamp(y, height),
        width: width.round().min(i16::MAX as f32) as i16,
        height: height.round().min(i16::MAX as f32) as i16,
    };
    let button = match button {
        _ if touch => Some(MouseButton::Left),
        button => mouse_button(button),
    };
    let click = match (button, kind) {
        (Some(button), 0 | 1) => Some(InputEvent::MouseButton {
            button,
            pressed: kind == 0,
        }),
        _ => None,
    };
    [Some(position), click].into_iter().flatten()
}

/// A mouse button by the number the frontend gives it: 1 left, 2 middle,
/// 3 right, 4 back, 5 forward.
pub(crate) fn mouse_button(button: i32) -> Option<MouseButton> {
    Some(match button {
        1 => MouseButton::Left,
        2 => MouseButton::Middle,
        3 => MouseButton::Right,
        4 => MouseButton::X1,
        5 => MouseButton::X2,
        _ => return None,
    })
}

/// A captured mouse's button (no position: the host's cursor is where the
/// relative motion put it).
pub(crate) fn captured_button(kind: i32, button: i32) -> Option<InputEvent> {
    match (mouse_button(button), kind) {
        (Some(button), 0 | 1) => Some(InputEvent::MouseButton {
            button,
            pressed: kind == 0,
        }),
        _ => None,
    }
}

pub(crate) fn native_touch(
    kind: i32,
    finger: i32,
    (x, y): (f32, f32),
    (width, height): (f32, f32),
    pressure: Option<f32>,
) -> Option<InputEvent> {
    if width < 1.0 || height < 1.0 {
        return None;
    }
    let phase = match kind {
        0 => TouchPhase::Down,
        1 => TouchPhase::Up,
        2 => TouchPhase::Move,
        _ => TouchPhase::Cancel,
    };
    let pressure = match kind {
        1 => 0.0,
        // Some screens report 0 for a light touch: a touch is never weightless.
        _ => pressure.map_or(1.0, |p| p.clamp(0.01, 1.0)),
    };
    Some(InputEvent::Touch {
        pointer_id: finger as u32,
        phase,
        x: (x / width).clamp(0.0, 1.0),
        y: (y / height).clamp(0.0, 1.0),
        pressure,
    })
}

/// A pen on (or over) the video. `(x, y)` is relative to the video.
pub(crate) fn pen(pointer: &RawPointer, (x, y): (f32, f32), (width, height): (f32, f32)) -> Option<InputEvent> {
    if width < 1.0 || height < 1.0 || !pointer.tool.is_pen() {
        return None;
    }
    let phase = match pointer.phase {
        PointerPhase::Down => TouchPhase::Down,
        PointerPhase::Move => TouchPhase::Move,
        PointerPhase::Up => TouchPhase::Up,
        PointerPhase::Cancel => TouchPhase::Cancel,
        PointerPhase::Hover => TouchPhase::Hover,
        PointerPhase::HoverLeave => TouchPhase::HoverLeave,
    };
    let pressure = match pointer.phase {
        PointerPhase::Down | PointerPhase::Move => pointer.pressure.map_or(1.0, |p| p.clamp(0.01, 1.0)),
        PointerPhase::Hover => pointer.distance.unwrap_or(0.0).clamp(0.0, 1.0),
        _ => 0.0,
    };
    Some(InputEvent::Pen {
        tool: if pointer.tool == PointerTool::Eraser {
            PenTool::Eraser
        } else {
            PenTool::Pen
        },
        phase,
        x: (x / width).clamp(0.0, 1.0),
        y: (y / height).clamp(0.0, 1.0),
        pressure,
        tilt: pointer.tilt.filter(|t| t.is_finite()).map(|t| t.clamp(0.0, 90.0)),
        rotation: pointer.rotation.filter(|r| r.is_finite()).map(|r| r.rem_euclid(360.0)),
        buttons: pointer.buttons,
    })
}

pub(crate) fn ime(event: ImeEvent, hermes: bool, mut emit: impl FnMut(InputEvent)) {
    match event {
        ImeEvent::Text(text) if hermes && text.bytes().all(|byte| (b' '..=b'~').contains(&byte)) => {
            // Hermes' Linux keyboard can inject UTF-8 via Ctrl+Shift+U and
            // Return. A greeter can see the Return as a submit. Use the same
            // US-layout key mapping as the soft keyboard's ordinary keys.
            for (key, shift) in text.chars().filter_map(vk::from_char) {
                for pressed in [true, false] {
                    emit(InputEvent::Key {
                        key,
                        pressed,
                        modifiers: Modifiers {
                            shift,
                            ..Modifiers::default()
                        },
                    });
                }
            }
        }
        ImeEvent::Text(text) => typing::edit_events("", &text).into_iter().for_each(emit),
        ImeEvent::DeleteBefore(count) => {
            for _ in 0..count.min(256) {
                typing::special_key_events("backspace").into_iter().for_each(&mut emit);
            }
        }
    }
}

/// About 60 logical pixels per wheel notch on the frontend, 120 units on the host.
pub(crate) fn scroll(dx: f32, dy: f32) -> Option<InputEvent> {
    let amount = |v: f32| (v * 2.0).round().clamp(i16::MIN as f32, i16::MAX as f32) as i16;
    let (horizontal, vertical) = (amount(dx), amount(dy));
    (horizontal != 0 || vertical != 0).then_some(InputEvent::Scroll { vertical, horizontal })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn character_fallback_preserves_shifted_text_and_shortcut_modifiers() {
        let none = Modifiers::default();
        let ctrl = Modifiers { ctrl: true, ..none };
        let shift = Modifiers { shift: true, ..none };
        for (text, code, modifiers, expected) in [
            ("!", b'1' as u16, none, shift),
            ("A", b'A' as u16, none, shift),
            ("a", b'A' as u16, none, none),
            ("C", b'C' as u16, ctrl, ctrl),
            ("\t", vk::TAB, shift, shift),
        ] {
            for pressed in [true, false] {
                assert_eq!(
                    super::key(text, pressed, false, modifiers),
                    Some(InputEvent::Key {
                        key: code,
                        pressed,
                        modifiers: expected,
                    })
                );
            }
        }
    }

    #[test]
    fn repeated_character_fallback_sends_text_without_repeating_held_keys() {
        let modifiers = Modifiers::default();
        for repeat in [false, true] {
            assert_eq!(
                super::key("é", true, repeat, modifiers),
                Some(InputEvent::Text("é".into()))
            );
        }
        assert_eq!(super::key("a", true, true, modifiers), None);
        assert_eq!(super::key("é", false, false, modifiers), None);
    }

    #[test]
    fn hermes_ime_commits_ascii_as_key_taps_with_implied_shift() {
        let mut keys = Vec::new();
        ime(ImeEvent::Text("aA! ".into()), true, |event| match event {
            InputEvent::Key {
                key,
                pressed,
                modifiers,
            } => keys.push((key, pressed, modifiers.shift)),
            _ => panic!("expected keyboard events"),
        });
        assert_eq!(
            keys,
            [
                (b'A' as u16, true, false),
                (b'A' as u16, false, false),
                (b'A' as u16, true, true),
                (b'A' as u16, false, true),
                (b'1' as u16, true, true),
                (b'1' as u16, false, true),
                (vk::SPACE, true, false),
                (vk::SPACE, false, false),
            ]
        );
    }

    #[test]
    fn ime_preserves_utf8_for_other_hosts_and_non_ascii_text() {
        for (text, hermes) in [("A!", false), ("café", true), ("a\nb", true)] {
            let mut events = Vec::new();
            ime(ImeEvent::Text(text.into()), hermes, |event| events.push(event));
            assert!(matches!(&events[..], [InputEvent::Text(actual)] if actual == text));
        }
    }

    #[test]
    fn hermes_ime_never_submits_printable_ascii() {
        let text: String = (' '..='~').collect();
        let mut events = Vec::new();
        ime(ImeEvent::Text(text.clone()), true, |event| events.push(event));
        assert_eq!(events.len(), text.len() * 2);
        for pair in events.chunks_exact(2) {
            let [
                InputEvent::Key {
                    key,
                    pressed: true,
                    modifiers,
                },
                InputEvent::Key {
                    key: released,
                    pressed: false,
                    modifiers: released_modifiers,
                },
            ] = pair
            else {
                panic!("expected a key press and release for each printable character");
            };
            assert_ne!(*key, vk::RETURN);
            assert_eq!(key, released);
            assert_eq!(modifiers, released_modifiers);
        }

        events.clear();
        ime(ImeEvent::DeleteBefore(1), true, |event| events.push(event));
        assert_eq!(events, typing::special_key_events("backspace"));
        assert!(matches!(
            &typing::special_key_events("enter")[..],
            [
                InputEvent::Key {
                    key: vk::RETURN,
                    pressed: true,
                    ..
                },
                InputEvent::Key {
                    key: vk::RETURN,
                    pressed: false,
                    ..
                }
            ]
        ));
    }

    #[test]
    fn direct_touch_sends_position_before_click_and_clamps_to_video() {
        let mut events = absolute_pointer(0, 0, (-5.0, 150.0), (200.0, 100.0), true);
        assert!(matches!(
            events.next(),
            Some(InputEvent::MousePosition {
                x: 0,
                y: 99,
                width: 200,
                height: 100
            })
        ));
        assert!(matches!(
            events.next(),
            Some(InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true
            })
        ));
        assert!(events.next().is_none());
        assert!(absolute_pointer(0, 1, (0.0, 0.0), (0.0, 0.0), false).next().is_none());
    }

    #[test]
    fn a_second_finger_invalidates_the_pending_long_press() {
        let mut input = StreamInput::new(1920, (200.0, 100.0), false);
        let now = Instant::now();
        let picture = || Picture {
            centre: (100.0, 50.0),
            size: (200.0, 100.0),
        };
        input.multi_finger(0, 1, (20.0, 20.0), picture(), now, |_| {});
        let token = input.trackpad_event(0, (20.0, 20.0), 200.0, now, |_| {}).unwrap();

        assert!(matches!(
            input.multi_finger(0, 2, (50.0, 20.0), picture(), now, |_| {}),
            GestureAction::Consumed
        ));
        input.long_press(token, now + touch::LONG_PRESS, |_| panic!("stale click"));
    }

    fn key(key: u16, pressed: bool) -> InputEvent {
        InputEvent::Key {
            key,
            pressed,
            modifiers: Modifiers::default(),
        }
    }

    #[test]
    fn held_keys_and_buttons_are_released_together() {
        let mut held = Held::default();
        for e in [
            key(vk::LSHIFT, true),
            key(b'W' as u16, true),
            key(b'A' as u16, true),
            key(b'A' as u16, false),
            InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            },
            InputEvent::MouseMove { dx: 1, dy: 1 },
        ] {
            held.track(&e);
        }
        assert!(held.modifiers().shift);
        assert!(!held.modifiers().ctrl);
        let released = held.release_all();
        assert_eq!(
            released,
            vec![
                key(b'W' as u16, false),
                key(vk::LSHIFT, false),
                InputEvent::MouseButton {
                    button: MouseButton::Left,
                    pressed: false
                },
            ]
        );
        assert!(held.release_all().is_empty(), "nothing twice");
        assert_eq!(held.modifiers(), Modifiers::default());
    }

    #[test]
    fn a_turning_controller_stops_with_the_rest() {
        let gyro = |index, value| InputEvent::GamepadMotion {
            index,
            sensor: MotionSensor::Gyroscope,
            value,
        };
        let mut held = Held::default();
        held.track(&gyro(0, [0.0, 90.0, 0.0]));
        held.track(&gyro(1, [1.0, 0.0, 0.0]));
        held.track(&gyro(1, [0.0; 3]));
        held.track(&InputEvent::GamepadMotion {
            index: 2,
            sensor: MotionSensor::Accelerometer,
            value: [0.0, 9.8, 0.0],
        });
        assert_eq!(held.release_all(), [gyro(0, [0.0; 3])]);
        assert!(held.release_all().is_empty(), "nothing twice");
    }

    #[test]
    fn right_alt_counts_as_alt() {
        let mut held = Held::default();
        held.track(&key(vk::RMENU, true));
        held.track(&key(vk::RCONTROL, true));
        let m = held.modifiers();
        assert!(m.alt && m.ctrl && !m.shift && !m.meta);
    }

    #[test]
    fn relative_motion_keeps_fractions() {
        let mut input = StreamInput::new(1920, (200.0, 100.0), false);
        input.collect_motion(0.6, -0.4);
        assert_eq!(input.take_motion(Instant::now()), None);
        input.collect_motion(0.6, -0.8);
        assert_eq!(
            input.take_motion(Instant::now()),
            Some(InputEvent::MouseMove { dx: 1, dy: -1 })
        );
        input.collect_motion(1e9, 0.0);
        assert_eq!(
            input.take_motion(Instant::now()),
            Some(InputEvent::MouseMove { dx: i16::MAX, dy: 0 })
        );
    }

    #[test]
    fn fast_motion_travels_as_one_packet() {
        let mut input = StreamInput::new(1920, (200.0, 100.0), false);
        let now = Instant::now();
        // The first sample goes at once; the ones inside the interval wait and
        // arrive together with it once the interval has passed.
        assert_eq!(
            input.relative_motion(2.0, 0.0, now),
            Some(InputEvent::MouseMove { dx: 2, dy: 0 })
        );
        assert_eq!(input.relative_motion(1.0, 0.0, now), None);
        assert_eq!(input.relative_motion(0.5, 3.0, now), None);
        assert_eq!(
            input.relative_motion(0.5, 0.0, now + MOTION_INTERVAL),
            Some(InputEvent::MouseMove { dx: 2, dy: 3 })
        );
    }

    #[test]
    fn the_end_of_a_glide_does_not_wait_for_the_next_move() {
        let mut input = StreamInput::new(1920, (200.0, 100.0), false);
        let now = Instant::now();
        // Eight steps are one interval.
        let step = |n: u32| MOTION_INTERVAL * n / 8;
        let moved = |dx, dy| Some(InputEvent::MouseMove { dx, dy });
        assert_eq!(input.relative_motion(2.0, 0.0, now), moved(2, 0));
        assert_eq!(input.flush_delay(now), None, "nothing waits");
        assert_eq!(input.relative_motion(3.0, 0.0, now + step(3)), None);
        assert_eq!(input.flush_delay(now + step(3)), Some(MOTION_INTERVAL - step(3)));
        assert_eq!(input.relative_motion(3.0, 1.0, now + step(5)), None);
        assert_eq!(input.flush_delay(now + step(5)), None, "one flush at a time");
        assert_eq!(input.flush_motion(now + MOTION_INTERVAL), moved(6, 1));
        assert_eq!(input.flush_delay(now + MOTION_INTERVAL), None);

        // A sample sent a packet meanwhile: what came after it waits its turn.
        let now = now + step(100);
        assert_eq!(input.relative_motion(1.0, 0.0, now), moved(1, 0));
        assert_eq!(input.relative_motion(1.0, 0.0, now + step(7)), None);
        assert!(input.flush_delay(now + step(7)).is_some());
        assert_eq!(input.relative_motion(1.0, 0.0, now + step(8)), moved(2, 0));
        assert_eq!(input.relative_motion(4.0, 0.0, now + step(9)), None);
        assert_eq!(input.flush_motion(now + step(9)), None);
        assert_eq!(input.flush_delay(now + step(9)), Some(step(7)));
        assert_eq!(input.flush_motion(now + step(16)), moved(4, 0));
    }

    #[test]
    fn a_fast_free_mouse_sends_its_newest_position() {
        let mut input = StreamInput::new(1920, (200.0, 100.0), false);
        let now = Instant::now();
        let step = |n: u32| MOTION_INTERVAL * n / 8;
        let at = |x| InputEvent::MousePosition {
            x,
            y: 5,
            width: 200,
            height: 100,
        };
        assert_eq!(input.absolute_motion(at(1), now), Some(at(1)));
        assert_eq!(input.flush_delay(now), None, "nothing waits");
        assert_eq!(input.absolute_motion(at(2), now + step(2)), None);
        assert_eq!(input.flush_delay(now + step(2)), Some(step(6)));
        assert_eq!(input.absolute_motion(at(3), now + step(4)), None);
        assert_eq!(input.flush_delay(now + step(4)), None, "one flush at a time");
        assert_eq!(input.flush_motion(now + step(8)), Some(at(3)));
        assert_eq!(input.flush_delay(now + step(8)), None);

        // A click carries its own position, so the one that waits goes first.
        assert_eq!(input.absolute_motion(at(4), now + step(9)), None);
        assert_eq!(input.take_motion(now + step(10)), Some(at(4)));
        assert_eq!(input.flush_motion(now + step(20)), None, "nothing old comes after it");

        // Nothing waited, so the next move does not wait either.
        assert_eq!(input.take_motion(now + step(40)), None);
        assert_eq!(input.absolute_motion(at(5), now + step(41)), Some(at(5)));
    }

    #[test]
    fn a_fast_mouse_waits_little_and_shares_packets() {
        let mut input = StreamInput::new(1920, (200.0, 100.0), false);
        let start = Instant::now();
        let mut flush_at = None;
        let mut waiting: Vec<Instant> = Vec::new();
        let (mut longest, mut packets, mut travelled) = (Duration::ZERO, 0, 0);
        // A 1000 Hz mouse for 0.2 s, then only the flush is left to run.
        for tick in 0..2200 {
            let now = start + Duration::from_micros(100) * tick;
            let mut sent = Vec::new();
            if tick < 2000 && tick % 10 == 0 {
                waiting.push(now);
                sent.extend(input.relative_motion(3.0, 0.0, now));
            }
            if flush_at.is_some_and(|at| at <= now) {
                flush_at = None;
                sent.extend(input.flush_motion(now));
            }
            for event in sent {
                let InputEvent::MouseMove { dx, .. } = event else {
                    panic!("{event:?}");
                };
                packets += 1;
                travelled += i32::from(dx);
                for sample in waiting.drain(..) {
                    longest = longest.max(now - sample);
                }
            }
            if let Some(delay) = input.flush_delay(now) {
                flush_at = Some(now + delay);
            }
        }
        assert!(waiting.is_empty());
        assert!(longest <= Duration::from_millis(2), "a sample waited {longest:?}");
        assert!(packets <= 101, "{packets} packets for 200 samples");
        assert_eq!(travelled, 600, "no motion is lost");
    }

    #[test]
    fn a_captured_stream_keeps_the_click_that_brings_it_back() {
        const LEFT: i32 = 1;
        const RIGHT: i32 = 3;
        let (down, up, moved) = (0, 1, 2);
        let now = Instant::now();
        let ms = Duration::from_millis;
        let mut input = StreamInput::new(1920, (200.0, 100.0), false);

        // Without capture the host follows the pointer wherever the focus is.
        input.set_focused(false, now);
        assert!(!input.keeps_mouse(moved, 0, now));
        assert!(!input.keeps_mouse(down, LEFT, now));
        input.set_focused(true, now);
        assert!(!input.keeps_mouse(up, LEFT, now));
        assert!(!input.keeps_mouse(down, LEFT, now));
        assert!(!input.keeps_mouse(up, LEFT, now));

        // With it, nothing reaches the host from under another window. The
        // press can come before the focus…
        input.capture = true;
        input.set_focused(false, now);
        assert!(input.keeps_mouse(moved, 0, now));
        assert!(input.keeps_mouse(down, LEFT, now));
        input.set_focused(true, now);
        assert!(!input.keeps_mouse(down, RIGHT, now + ms(400)), "another button plays");
        assert!(input.keeps_mouse(up, LEFT, now + ms(500)), "however long it was held");
        assert!(!input.keeps_mouse(up, RIGHT, now + ms(500)));
        assert!(!input.keeps_mouse(down, LEFT, now + ms(600)));
        assert!(!input.keeps_mouse(up, LEFT, now + ms(650)));

        // …or right after it.
        input.set_focused(false, now);
        input.set_focused(true, now + ms(1000));
        assert!(input.keeps_mouse(down, LEFT, now + ms(1005)));
        assert!(input.keeps_mouse(up, LEFT, now + ms(1060)));
        assert!(!input.keeps_mouse(down, LEFT, now + ms(1200)));
    }

    #[test]
    fn a_finger_as_the_mouse_never_leaves_the_button_down() {
        const DOWN: i32 = 0;
        const UP: i32 = 1;
        const MOVE: i32 = 2;
        const CANCEL: i32 = 3;
        let press = |button, pressed| InputEvent::MouseButton { button, pressed };
        let click = [press(MouseButton::Left, true), press(MouseButton::Left, false)];
        let right = [press(MouseButton::Right, true), press(MouseButton::Right, false)];
        let picture = || Picture {
            centre: (50.0, 50.0),
            size: (100.0, 100.0),
        };
        // (what a finger does, which one); the buttons the host gets.
        let run = |touches: &[(i32, i32)]| {
            let mut input = StreamInput::new(1920, (100.0, 100.0), false);
            let (mut events, now) = (Vec::new(), Instant::now());
            for &(kind, finger) in touches {
                let at = (10.0 * finger as f32, 20.0);
                let action = input.multi_finger(kind, finger, at, picture(), now, |event| events.push(event));
                if matches!(action, GestureAction::Pointer) {
                    input.direct_touch(kind, at, (100.0, 100.0), |event| events.push(event));
                }
            }
            events.retain(|event| matches!(event, InputEvent::MouseButton { .. }));
            events
        };
        assert_eq!(run(&[(DOWN, 1), (MOVE, 1), (UP, 1)]), click);
        assert_eq!(run(&[(DOWN, 1), (MOVE, 1), (CANCEL, 1)]), click);
        let two = run(&[(DOWN, 1), (DOWN, 2), (UP, 2), (UP, 1)]);
        assert_eq!(two, [click.clone(), right.clone()].concat());
        let two = run(&[(DOWN, 1), (DOWN, 2), (UP, 1), (UP, 2)]);
        assert_eq!(two, [click.clone(), right].concat());
        let three = run(&[(DOWN, 1), (DOWN, 2), (DOWN, 3), (UP, 3), (UP, 2), (UP, 1)]);
        assert_eq!(three, click);
        let cancelled = run(&[(DOWN, 1), (DOWN, 2), (CANCEL, 2), (CANCEL, 1)]);
        assert_eq!(cancelled, click);

        // Another touch mode, or the stream losing the keyboard.
        let mut input = StreamInput::new(1920, (100.0, 100.0), false);
        input.direct_touch(DOWN, (1.0, 1.0), (100.0, 100.0), |_| {});
        let mut events = Vec::new();
        input.reset_touch(|event| events.push(event));
        assert_eq!(events, click[1..]);
        input.reset_touch(|event| events.push(event));
        assert_eq!(events.len(), 1, "nothing twice");
    }

    #[test]
    fn captured_flags_need_focus() {
        let mut input = StreamInput::new(1920, (200.0, 100.0), false);
        input.capture = true;
        assert!(input.captured());
        input.focused = false;
        assert!(!input.captured());
    }

    #[test]
    fn raw_pointers_are_scaled_to_the_view() {
        let mut input = StreamInput::new(1920, (200.0, 100.0), false);
        input.resize(200.0, 100.0, 2.0);
        let p = RawPointer::finger(0, PointerPhase::Down, 50.0, 30.0);
        assert_eq!(input.view_point(&p), (25.0, 15.0));
        input.resize(200.0, 100.0, f32::NAN);
        assert_eq!(input.scale(), 2.0, "a bad scale is ignored");
        let video = VideoRect {
            origin: (20.0, 10.0),
            size: (160.0, 90.0),
        };
        assert_eq!(video.local((25.0, 15.0)), (5.0, 5.0));
        assert_eq!(video.picture().centre, (100.0, 55.0));
    }

    #[test]
    fn pens_carry_pressure_tilt_and_buttons() {
        let mut p = RawPointer {
            tool: PointerTool::Pen,
            pressure: Some(0.4),
            tilt: Some(120.0),
            rotation: Some(-30.0),
            buttons: hestia_core::stream::input::pen_buttons::PRIMARY,
            ..RawPointer::finger(3, PointerPhase::Move, 0.0, 0.0)
        };
        let event = pen(&p, (50.0, 25.0), (100.0, 100.0)).unwrap();
        assert_eq!(
            event,
            InputEvent::Pen {
                tool: PenTool::Pen,
                phase: TouchPhase::Move,
                x: 0.5,
                y: 0.25,
                pressure: 0.4,
                tilt: Some(90.0),
                rotation: Some(330.0),
                buttons: 1,
            }
        );
        p.phase = PointerPhase::Hover;
        p.distance = Some(0.3);
        p.tool = PointerTool::Eraser;
        assert!(matches!(
            pen(&p, (0.0, 0.0), (100.0, 100.0)),
            Some(InputEvent::Pen {
                tool: PenTool::Eraser,
                phase: TouchPhase::Hover,
                pressure: 0.3,
                ..
            })
        ));
        p.tool = PointerTool::Finger;
        assert!(pen(&p, (0.0, 0.0), (100.0, 100.0)).is_none(), "fingers aren't pens");
    }

    #[test]
    fn native_touches_carry_pressure() {
        let t = |kind, pressure| match native_touch(kind, 1, (10.0, 10.0), (100.0, 100.0), pressure) {
            Some(InputEvent::Touch { pressure, .. }) => pressure,
            _ => panic!("no touch"),
        };
        assert_eq!(t(0, None), 1.0);
        assert_eq!(t(2, Some(0.5)), 0.5);
        assert_eq!(t(2, Some(0.0)), 0.01);
        assert_eq!(t(1, Some(0.7)), 0.0, "lifted");
    }

    #[test]
    fn back_and_forward_buttons() {
        assert_eq!(mouse_button(4), Some(MouseButton::X1));
        assert_eq!(mouse_button(5), Some(MouseButton::X2));
        assert_eq!(mouse_button(0), None);
        assert_eq!(
            captured_button(0, 3),
            Some(InputEvent::MouseButton {
                button: MouseButton::Right,
                pressed: true
            })
        );
        assert_eq!(captured_button(2, 1), None, "moves don't click");
        let mut events = absolute_pointer(1, 5, (1.0, 1.0), (10.0, 10.0), false);
        events.next();
        assert_eq!(
            events.next(),
            Some(InputEvent::MouseButton {
                button: MouseButton::X2,
                pressed: false
            })
        );
    }
}
