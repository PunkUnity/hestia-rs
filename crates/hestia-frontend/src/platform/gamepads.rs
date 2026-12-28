//! Controller slots, gamepad dispatch and platform rumble.

use hestia_core::stream::input::{GamepadInfo, GamepadState, MotionSensor, capabilities};

#[cfg(target_os = "android")]
use super::android::with_helper;
use hestia_core::settings::ControllerDeadzones;

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
mod controllers {
    use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
    use std::sync::{Mutex, RwLock};

    use super::{GamepadInfo, GamepadState, MotionSensor, capabilities};
    use hestia_core::stream::input::ControllerModel;

    use crate::gamepad::{Controllers, Recording};

    // Settings has its own slots so a recording never joins the next stream.
    pub(super) struct Recorder {
        pub pads: Controllers,
        pub recording: Recording,
        pub done: Option<Box<dyn FnOnce(u32) + Send>>,
    }
    pub(super) static RECORDER: Mutex<Option<Recorder>> = Mutex::new(None);

    pub(super) static ACTIVE: AtomicBool = AtomicBool::new(false);
    pub(super) static STATE: Mutex<Controllers> = Mutex::new(Controllers::new());
    type GamepadSink = Box<dyn Fn(GamepadState, Option<GamepadInfo>) + Send + Sync>;
    pub(super) static SINK: RwLock<Option<GamepadSink>> = RwLock::new(None);
    type MotionSink = Box<dyn Fn(u8, MotionSensor, [f32; 3]) + Send + Sync>;
    pub(super) static MOTION_SINK: RwLock<Option<MotionSink>> = RwLock::new(None);

    pub(super) fn state() -> std::sync::MutexGuard<'static, Controllers> {
        STATE.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(super) fn send(update: Option<GamepadState>, arrival: Option<GamepadInfo>) {
        if let (Some(state), Some(sink)) = (update, SINK.read().unwrap().as_ref()) {
            sink(state, arrival);
        }
    }

    pub(super) fn dispatch(info: GamepadInfo, change: impl FnOnce(&mut Controllers) -> Option<GamepadState>) {
        let mut controllers = state();
        if active() {
            // Queue this update before another device can reuse the slot.
            let before = controllers.mask();
            if let Some(update) = change(&mut controllers) {
                let joined = update.active_mask & !before != 0;
                send(
                    Some(update),
                    joined.then(|| borrow_motion(info, DEVICE_MOTION.load(Ordering::Relaxed))),
                );
            }
            return;
        }
        drop(controllers);
        let mut slot = RECORDER.lock().unwrap();
        let Some(recorder) = slot.as_mut() else { return };
        if let Some(state) = change(&mut recorder.pads)
            && let Some(mask) = recorder.recording.update(state)
            && let Some(done) = recorder.done.take()
        {
            drop(slot);
            done(mask);
        }
    }

    /// The motion sensors of this device that controllers without their own
    /// may use, as capability bits.
    pub(super) static DEVICE_MOTION: AtomicU16 = AtomicU16::new(0);

    pub(super) fn borrow_motion(mut info: GamepadInfo, device: u16) -> GamepadInfo {
        if device == 0 || info.capabilities & (capabilities::ACCELEROMETER | capabilities::GYROSCOPE) != 0 {
            return info;
        }
        info.capabilities |= device;
        // An Xbox controller has no motion sensors, so a host that copies the
        // controller's type would make one and drop the readings. Without a
        // type, the host picks a controller with motion (Hermes and Sunshine:
        // a DualSense). A model chosen in settings still wins.
        let xbox = matches!(
            info.model,
            Some(ControllerModel::Xbox360 | ControllerModel::XboxOne | ControllerModel::XboxSeries)
        ) || (info.model.is_none() && info.family == XBOX_FAMILY);
        if xbox {
            info.model = None;
            info.family = 0;
        }
        info
    }

    /// Moonlight's LI_CTYPE_XBOX.
    const XBOX_FAMILY: u8 = 1;

    pub(super) fn active() -> bool {
        ACTIVE.load(Ordering::Relaxed)
    }
}

pub fn controller_deadzones() -> ControllerDeadzones {
    controllers::state().deadzones
}

pub(crate) fn set_controller_deadzones(zones: ControllerDeadzones) {
    controllers::state().deadzones = zones.bounded();
}

/// Intercept gamepad input outside a stream only while the dialog is open.
pub(crate) fn record_gamepad(done: Option<Box<dyn FnOnce(u32) + Send>>) {
    let mut pads = crate::gamepad::Controllers::new();
    pads.deadzones = controller_deadzones();
    *controllers::RECORDER.lock().unwrap() = done.map(|done| controllers::Recorder {
        pads,
        recording: Default::default(),
        done: Some(done),
    });
}

/// Where controller state goes (the controller sends it to the stream).
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn set_gamepad_sink(sink: impl Fn(GamepadState, Option<GamepadInfo>) + Send + Sync + 'static) {
    *controllers::SINK.write().unwrap() = Some(Box::new(sink));
}

/// Where motion sensor readings go: controller index, sensor and value.
pub fn set_motion_sink(sink: impl Fn(u8, MotionSensor, [f32; 3]) + Send + Sync + 'static) {
    *controllers::MOTION_SINK.write().unwrap() = Some(Box::new(sink));
}

/// The host wants a motion sensor of controller `index`, `hz` times a second.
pub fn set_motion_rate(index: u8, sensor: MotionSensor, hz: u16) {
    let mut controllers = controllers::state();
    let Some(device) = controllers.set_motion_rate(index, sensor, hz) else {
        return;
    };
    log::info!("the host wants the {sensor:?} of controller {index} at {hz} Hz");
    #[cfg(target_os = "android")]
    {
        let rates = controllers.motion_rates(device);
        drop(controllers);
        android_devices::follow_motion(device, rates);
    }
    // Elsewhere the thread that reads the controllers looks the rates up.
    #[cfg(not(target_os = "android"))]
    let _ = device;
}

/// Lets controllers without motion sensors use this device's, for the next
/// stream. They are on the device or held with it.
pub(crate) fn set_device_motion(on: bool) {
    #[cfg(target_os = "android")]
    {
        let sensors = if on { android_devices::own_motion_sensors() } else { 0 };
        controllers::DEVICE_MOTION.store(sensors, std::sync::atomic::Ordering::Relaxed);
    }
    #[cfg(not(target_os = "android"))]
    let _ = on;
}

/// A reading from Android, where `rotation` is the display's, or negative
/// for a controller's own sensors.
#[cfg(target_os = "android")]
pub(super) fn android_motion(device: i32, gyroscope: bool, value: [f32; 3], rotation: i32) {
    let (sensor, value) = if gyroscope {
        (MotionSensor::Gyroscope, value.map(f32::to_degrees))
    } else {
        (MotionSensor::Accelerometer, value)
    };
    let value = if rotation < 0 {
        value
    } else {
        crate::gamepad::held_motion(value, rotation)
    };
    gamepad_motion(device, sensor, value);
}

/// Readings a second the host wants from `device`, in [`MotionSensor::ALL`]
/// order. Zeros outside a stream.
#[cfg(target_os = "linux")]
pub(crate) fn motion_rates(device: i32) -> [u16; 2] {
    controllers::state().motion_rates(device)
}

/// A motion sensor reading of `device`, for the host.
#[cfg_attr(not(any(target_os = "android", target_os = "linux")), allow(dead_code))]
pub(crate) fn gamepad_motion(device: i32, sensor: MotionSensor, value: [f32; 3]) {
    // Held while sending: nothing may reach a slot that changed hands.
    let controllers = controllers::state();
    let wanted = controllers.motion_rates(device)[sensor as usize - 1] > 0;
    if let (true, Some(index), Some(sink)) = (
        wanted,
        controllers.index_of(device),
        controllers::MOTION_SINK.read().unwrap().as_ref(),
    ) {
        sink(index, sensor, value);
    }
}

/// Releases controller buttons and frees their slots when Android enters PiP.
#[cfg(target_os = "android")]
pub(crate) fn release_android_gamepads() {
    let mut controllers = controllers::state();
    let devices: Vec<_> = (0..crate::gamepad::MAX_CONTROLLERS as u8)
        .filter_map(|index| controllers.device_of(index))
        .collect();
    for &device in &devices {
        controllers::send(controllers.remove(device), None);
    }
    drop(controllers);
    for device in devices {
        rumble_device(device, 0, 0);
        android_devices::follow_motion(device, [0; 2]);
    }
}

/// Controllers drive the host only while streaming; otherwise their d-pad
/// and B button navigate the app as usual. Ending clears them and stops
/// any rumble.
pub fn set_gamepads_streaming(on: bool) {
    let mut controllers = controllers::state();
    controllers::ACTIVE.store(on, std::sync::atomic::Ordering::Relaxed);
    if !on {
        let devices: Vec<i32> = (0..crate::gamepad::MAX_CONTROLLERS as u8)
            .filter_map(|i| controllers.device_of(i))
            .collect();
        controllers.reset();
        drop(controllers);
        for device in devices {
            rumble_device(device, 0, 0);
            #[cfg(target_os = "android")]
            android_devices::follow_motion(device, [0; 2]);
        }
        #[cfg(target_os = "linux")]
        rumble_device(-1, 0, 0);
    } else {
        drop(controllers);
    }
    #[cfg(target_os = "android")]
    android_devices::watch(on);
    #[cfg(target_os = "linux")]
    if on {
        crate::desktop_pads::stream_started();
    }
}

/// A controller's whole state, by its own `device` key: the on-screen
/// one, or a desktop controller. It takes a slot like a physical one;
/// nothing is sent unless a stream runs.
pub fn gamepad_state(device: i32, buttons: u32, left_stick: (i16, i16), right_stick: (i16, i16), triggers: (u8, u8)) {
    gamepad_state_with_info(
        device,
        GamepadInfo::default(),
        buttons,
        left_stick,
        right_stick,
        triggers,
    );
}

pub(crate) fn gamepad_state_with_info(
    device: i32,
    info: GamepadInfo,
    buttons: u32,
    left_stick: (i16, i16),
    right_stick: (i16, i16),
    triggers: (u8, u8),
) {
    controllers::dispatch(info, |controllers| {
        controllers.set(device, buttons, left_stick, right_stick, triggers)
    });
}

/// Controller `device` went away: release everything, free its slot.
pub fn gamepad_gone(device: i32) {
    controllers::dispatch(GamepadInfo::default(), |controllers| controllers.remove(device));
    #[cfg(target_os = "android")]
    android_devices::follow_motion(device, [0; 2]);
}

/// The on-screen controller's state.
pub fn onscreen_gamepad(buttons: u32, left_stick: (i16, i16), right_stick: (i16, i16), triggers: (u8, u8)) {
    gamepad_state(crate::gamepad::ON_SCREEN, buttons, left_stick, right_stick, triggers);
}

/// The on-screen controller went away.
pub fn onscreen_gamepad_off() {
    gamepad_gone(crate::gamepad::ON_SCREEN);
}

static RUMBLE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Whether controllers rumble in the next stream.
pub(crate) fn set_controller_rumble(on: bool) {
    RUMBLE.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// Rumble for controller `index` from the host. It can still arrive just
/// after that controller went away; then it is for nobody.
pub fn rumble(index: u8, low: u16, high: u16) {
    let Some(device) = controllers::state().device_of(index) else {
        return;
    };
    rumble_device(device, low, high);
}

fn rumble_device(device: i32, low: u16, high: u16) {
    // Not even a stop: nothing rumbles, and some TVs crash on any call into
    // Android's vibrator.
    if !RUMBLE.load(std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    #[cfg(target_os = "android")]
    {
        if device < 0 {
            return;
        }
        let result = with_helper(|env, _, helper| {
            use jni::objects::JValue;
            env.call_static_method(
                helper,
                "rumble",
                "(III)V",
                &[
                    JValue::Int(device),
                    JValue::Int(i32::from(low)),
                    JValue::Int(i32::from(high)),
                ],
            )?;
            Ok(())
        });
        if let Err(e) = result {
            log::debug!("rumble failed: {e}");
        }
    }
    #[cfg(target_os = "linux")]
    crate::desktop_pads::rumble(device, low, high);
    #[cfg(not(any(target_os = "android", target_os = "linux")))]
    let _ = (device, low, high);
}

/// Whether a stream is running (controllers then drive the host).
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn streaming() -> bool {
    controllers::active()
}

/// Controller input while streaming or recording a shortcut. True when taken.
/// Part of [`super::android_input_hook`].
#[cfg(target_os = "android")]
pub(super) fn android_gamepad_event(event: &android_activity::input::InputEvent<'_>) -> bool {
    use android_activity::input::{InputEvent, KeyAction, MotionAction};

    use crate::gamepad;

    if !controllers::active() && controllers::RECORDER.lock().unwrap().is_none() {
        return false;
    }
    match event {
        InputEvent::KeyEvent(key) => {
            if !gamepad::is_controller_source(u32::from(key.source())) {
                return false;
            }
            let code = u32::from(key.key_code());
            if gamepad::control_for_keycode(code).is_none() {
                return false; // e.g. BACK, which opens the stream menu
            }
            let pressed = match key.action() {
                KeyAction::Down => true,
                KeyAction::Up => false,
                _ => return true,
            };
            if pressed && key.repeat_count() > 0 {
                return true;
            }
            android_devices::event(key.device_id(), |pads| pads.key(key.device_id(), code, pressed))
        }
        InputEvent::MotionEvent(motion) => {
            let source = u32::from(motion.source());
            if source & gamepad::SOURCE_JOYSTICK != gamepad::SOURCE_JOYSTICK || motion.action() != MotionAction::Move {
                return false;
            }
            let axes = android_axes(&motion);
            android_devices::event(motion.device_id(), |pads| pads.motion(motion.device_id(), axes))
        }
        _ => false,
    }
}

#[cfg(target_os = "android")]
pub(super) mod android_devices {
    use super::super::controller_device::{Device, profiles};
    use super::*;
    use crate::gamepad::Controllers;
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    // Includes rejected OEM devices. Never make a JNI call per motion sample.
    static DEVICES: Mutex<BTreeMap<i32, Option<GamepadInfo>>> = Mutex::new(BTreeMap::new());

    fn lookup(id: i32) -> Result<Option<GamepadInfo>, String> {
        Ok(profiles::<Option<Device>>(Some(id))?.and_then(|device| device.gamepad_info()))
    }

    pub(super) fn event(id: i32, change: impl FnOnce(&mut Controllers) -> Option<GamepadState>) -> bool {
        let mut devices = DEVICES.lock().unwrap_or_else(|p| p.into_inner());
        let info = match devices.entry(id) {
            std::collections::btree_map::Entry::Occupied(entry) => *entry.get(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                let Ok(info) = lookup(id) else { return false };
                *entry.insert(info)
            }
        };
        let Some(info) = info else { return false };
        controllers::dispatch(info, change);
        true
    }

    pub(in crate::platform) fn changed(id: i32, removed: bool) {
        let mut devices = DEVICES.lock().unwrap_or_else(|p| p.into_inner());
        if !controllers::active() {
            return;
        }
        if removed {
            devices.remove(&id);
            gamepad_gone(id);
            return;
        }
        let Ok(info) = lookup(id) else { return };
        if devices.insert(id, info).is_some_and(|old| old != info) {
            gamepad_gone(id);
        }
        if let Some(info) = info {
            controllers::dispatch(info, |pads| pads.connect(id));
        }
    }

    /// This device's own motion sensors, as capability bits.
    pub(super) fn own_motion_sensors() -> u16 {
        let mut sensors = 0;
        let result = with_helper(|env, activity, helper| {
            use jni::objects::JValue;
            sensors = env
                .call_static_method(
                    helper,
                    "deviceMotionSensors",
                    "(Landroid/app/Activity;)I",
                    &[JValue::Object(activity)],
                )?
                .i()?;
            Ok(())
        });
        if let Err(error) = result {
            log::warn!("motion sensors unavailable: {error}");
        }
        sensors as u16
    }

    /// `rates` are readings a second, in [`MotionSensor::ALL`] order.
    pub(super) fn follow_motion(id: i32, [accelerometer, gyroscope]: [u16; 2]) {
        let borrow = controllers::DEVICE_MOTION.load(std::sync::atomic::Ordering::Relaxed) != 0;
        if let Err(error) = with_helper(|env, activity, helper| {
            use jni::objects::JValue;
            env.call_static_method(
                helper,
                "followMotion",
                "(Landroid/app/Activity;IZII)V",
                &[
                    JValue::Object(activity),
                    JValue::Int(id),
                    JValue::Bool(borrow.into()),
                    JValue::Int(i32::from(accelerometer)),
                    JValue::Int(i32::from(gyroscope)),
                ],
            )?;
            Ok(())
        }) {
            log::warn!("cannot follow the motion sensors: {error}");
        }
    }

    pub(super) fn watch(on: bool) {
        DEVICES.lock().unwrap_or_else(|p| p.into_inner()).clear();
        if let Err(error) = with_helper(|env, activity, helper| {
            use jni::objects::JValue;
            env.call_static_method(
                helper,
                "watchControllers",
                "(Landroid/app/Activity;Z)V",
                &[JValue::Object(activity), JValue::Bool(on.into())],
            )?;
            Ok(())
        }) {
            log::warn!("Controller hotplug unavailable: {error}");
        }
    }
}

/// Shared sampling: the controller tester must inspect exactly the same axes as streaming.
#[cfg(target_os = "android")]
pub(super) fn android_axes(motion: &android_activity::input::MotionEvent<'_>) -> crate::gamepad::Axes {
    use crate::gamepad::Axes;
    use android_activity::input::Axis;
    let p = motion.pointer_at_index(0);
    Axes {
        x: p.axis_value(Axis::X),
        y: p.axis_value(Axis::Y),
        z: p.axis_value(Axis::Z),
        rz: p.axis_value(Axis::Rz),
        rx: p.axis_value(Axis::Rx),
        ry: p.axis_value(Axis::Ry),
        ltrigger: p.axis_value(Axis::Ltrigger),
        rtrigger: p.axis_value(Axis::Rtrigger),
        brake: p.axis_value(Axis::Brake),
        gas: p.axis_value(Axis::Gas),
        hat_x: p.axis_value(Axis::HatX),
        hat_y: p.axis_value(Axis::HatY),
    }
}

/// The controllers and their tester are global. Tests that stream hold this
/// for reading, tests that need those untouched hold it for writing.
#[cfg(test)]
pub(crate) static TEST_STREAMS: std::sync::RwLock<()> = std::sync::RwLock::new(());

#[test]
fn recording_is_one_shot_and_keeps_the_stream_slots_free() {
    use hestia_core::stream::input::buttons;

    let _no_streams = TEST_STREAMS.write().unwrap_or_else(|p| p.into_inner());
    let (tx, rx) = std::sync::mpsc::channel();
    record_gamepad(Some(Box::new(move |mask| tx.send(mask).unwrap())));
    let update = |buttons| gamepad_state(12, buttons, (0, 0), (0, 0), (0, 0));
    let combo = buttons::LB | buttons::RB;
    update(buttons::LB);
    update(combo);
    update(buttons::RB);
    assert!(rx.try_recv().is_err());
    update(0);
    update(combo);
    update(0);
    record_gamepad(None);
    assert_eq!(rx.try_iter().collect::<Vec<_>>(), [combo]);
    assert_eq!(controllers::state().device_of(0), None);
}

#[test]
fn a_controller_keeps_its_own_motion_sensors() {
    let device = capabilities::ACCELEROMETER | capabilities::GYROSCOPE;
    let controller = |capabilities| GamepadInfo {
        capabilities,
        ..GamepadInfo::default()
    };
    let claims = |capabilities, device| controllers::borrow_motion(controller(capabilities), device).capabilities;
    assert_eq!(claims(capabilities::RUMBLE, device), capabilities::RUMBLE | device);
    assert_eq!(claims(capabilities::GYROSCOPE, device), capabilities::GYROSCOPE);
    assert_eq!(claims(capabilities::RUMBLE, 0), capabilities::RUMBLE);
}

#[test]
fn an_xbox_controller_borrowing_motion_lets_the_host_pick_a_motion_controller() {
    use hestia_core::stream::input::ControllerModel;
    let device = capabilities::ACCELEROMETER | capabilities::GYROSCOPE;
    let borrow = |model, family| {
        let info = controllers::borrow_motion(
            GamepadInfo {
                model,
                family,
                ..GamepadInfo::default()
            },
            device,
        );
        (info.model, info.family)
    };
    // Xbox by model or by vendor: no type, so the host's motion rule applies.
    assert_eq!(borrow(Some(ControllerModel::XboxSeries), 1), (None, 0));
    assert_eq!(borrow(None, 1), (None, 0));
    // Others keep theirs.
    assert_eq!(
        borrow(Some(ControllerModel::DualSense), 2),
        (Some(ControllerModel::DualSense), 2)
    );
    assert_eq!(borrow(None, 3), (None, 3));
    // Nothing lent: unchanged.
    let kept = controllers::borrow_motion(
        GamepadInfo {
            family: 1,
            ..GamepadInfo::default()
        },
        0,
    );
    assert_eq!(kept.family, 1);
}
