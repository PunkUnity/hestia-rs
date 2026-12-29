//! Desktop input below Slint, from winit: keys by their position on the
//! keyboard, every finger of a touch screen, and relative mouse motion with
//! a locked pointer for mouse capture. Slint's key events only carry the
//! text a key types (none for dead keys, the US layout's keys for others),
//! it forwards only the first finger of a touch, and it has no relative
//! motion; the controller's intents take what it can't carry.
//!
//! Slint's winit backend runs [`Handler`] before it handles each event, so
//! keys the stream takes never reach the UI. The UI hit-tests touches in
//! the stream, while Linux menus use one pointer per tap or drag.

#[cfg(target_os = "linux")]
pub(crate) mod game_mode;
#[cfg(target_os = "linux")]
mod menu_keys;

use std::sync::{Arc, OnceLock};

use hestia_frontend::Controller;
use hestia_frontend::input::{PointerPhase, RawPointer};
use log::warn;
use slint::winit_030::winit::event::{DeviceEvent, DeviceId, ElementState, TouchPhase, WindowEvent};
use slint::winit_030::winit::event_loop::ActiveEventLoop;
use slint::winit_030::winit::keyboard::Key;
use slint::winit_030::winit::platform::modifier_supplement::KeyEventExtModifierSupplement;
use slint::winit_030::winit::platform::scancode::PhysicalKeyExtScancode;
use slint::winit_030::winit::window::{CursorGrabMode, Window, WindowId};
use slint::winit_030::{CustomApplicationHandler, EventResult, WinitWindowAccessor};

/// The controller the handler feeds; the window (and so the event loop)
/// exists before it does.
static CONTROLLER: OnceLock<Arc<Controller>> = OnceLock::new();

/// Selects Slint's winit backend with [`Handler`]. Call before the first
/// window is created; without it (another backend) keys go by the text
/// they type and the mouse can't be captured.
pub(crate) fn install() {
    if let Err(e) = slint::BackendSelector::new()
        .with_winit_custom_application_handler(Handler::default())
        .select()
    {
        warn!("winit input handler unavailable ({e}): keys go by character, no mouse capture");
    }
}

/// Starts feeding `controller`.
pub(crate) fn connect(controller: &Arc<Controller>) {
    let _ = CONTROLLER.set(controller.clone());
}

#[cfg(target_os = "linux")]
pub(crate) fn start_gamepads(ui: &crate::AppWindow) {
    use hestia_frontend::desktop_pads::Navigation;
    use slint::ComponentHandle;
    hestia_frontend::desktop_pads::set_window_focused(
        ui.window().with_winit_window(Window::has_focus).unwrap_or(false),
    );
    let weak = ui.as_weak();
    hestia_frontend::desktop_pads::start_with_navigation(move |action| {
        let queued = std::time::Instant::now();
        // evdev is global. Check focus on the UI thread just before dispatch.
        let _ = weak.upgrade_in_event_loop(move |ui| {
            let focused = ui.window().with_winit_window(Window::has_focus).unwrap_or(false);
            match action {
                Navigation::ExitTester if focused && ui.get_controller_tester() => {
                    if ui.invoke_go_back() {
                        ui.global::<crate::Nav>().invoke_activated(true);
                    }
                }
                Navigation::Press(button) => navigate(&ui, focused, button, false),
                Navigation::OfferSteam => {
                    hestia_frontend::desktop_pads::show_steam_offer(|| ui.invoke_offer_steam_controller());
                }
                Navigation::Repeat(button) if queued.elapsed() < std::time::Duration::from_millis(100) => {
                    navigate(&ui, focused, button, true);
                }
                _ => {}
            }
        });
    });
}

#[cfg(target_os = "linux")]
fn navigate(ui: &crate::AppWindow, focused: bool, pressed: u32, repeat: bool) {
    use hestia_core::stream::input::buttons;
    use hestia_frontend::ui::Screen;

    if !focused
        || ui.get_starting()
        || (ui.get_controller_tester() && (!ui.get_tuning_controller() || pressed == buttons::B))
        || ui.get_gamepad_recording() >= 0
    {
        return;
    }
    match Screen::from_index(ui.get_screen()) {
        Screen::Stream => return,
        // Only B, to cancel: the page's one button has the focus, and another
        // press of the A that started the app would hit it.
        Screen::Launching if repeat || pressed != buttons::B => return,
        _ => {}
    }
    let Some(key) = crate::slint_ui::menu_key(pressed) else {
        return;
    };
    if !repeat && menu_keys::duplicate_pad(pressed) {
        return;
    }
    crate::slint_ui::tap_key(ui, key);
}

/// Whether the stream's menu takes this press: its window is in front, and a
/// desktop layout didn't already type the same thing.
#[cfg(target_os = "linux")]
pub(crate) fn menu_hears_pad(ui: &crate::AppWindow, button: u32, repeat: bool) -> bool {
    use slint::ComponentHandle;

    ui.window().with_winit_window(Window::has_focus).unwrap_or(false) && (repeat || !menu_keys::duplicate_pad(button))
}

/// Whether the stream view may take the input. A resumed stream can start with
/// mouse capture on, behind another window: Slint gives its view the focus all
/// the same, and again when the window gets it. The pointer must wait for that.
pub(crate) fn may_take_input(ui: &crate::AppWindow) -> bool {
    use slint::ComponentHandle;

    !ui.get_stream_mouse_capture() || ui.window().with_winit_window(Window::has_focus).unwrap_or(true)
}

/// Locks the pointer where it is (Wayland pointer constraints; confines it
/// to the window where locking isn't supported) or frees it. The stream
/// view hides the cursor itself.
pub(crate) fn set_pointer_capture(window: &slint::Window, on: bool) -> bool {
    window
        .with_winit_window(|w: &Window| {
            let result = if on {
                w.set_cursor_grab(CursorGrabMode::Locked)
                    .or_else(|_| w.set_cursor_grab(CursorGrabMode::Confined))
            } else {
                w.set_cursor_grab(CursorGrabMode::None)
            };
            if let Err(e) = result {
                warn!("pointer capture {}: {e}", if on { "on" } else { "off" });
                return false;
            }
            true
        })
        .unwrap_or(false)
}

/// Stable small ids for winit's touch ids.
fn finger_id(id: u64) -> i32 {
    (id % i32::MAX as u64) as i32
}

#[derive(Default)]
pub(crate) struct Handler {
    #[cfg(target_os = "linux")]
    menu: MenuTouch,
    /// Game mode: the scale matches the window's size.
    #[cfg(target_os = "linux")]
    fitted: bool,
}

// On X11 winit sends CursorMoved alongside the first touch. Drive menus
// from one contact in logical coordinates so small finger movements don't
// turn taps into flicks. Leave the stream's multi-touch router untouched.
#[cfg(target_os = "linux")]
#[derive(Default)]
struct MenuTouch {
    contact: Option<(u64, slint::LogicalPosition)>,
    dragging: bool,
}

#[cfg(target_os = "linux")]
impl MenuTouch {
    fn cancel(&mut self, window: &slint::Window) {
        if self.contact.take().is_some() {
            window.dispatch_event(slint::platform::WindowEvent::PointerExited);
        }
    }

    fn dispatch(&mut self, window: &slint::Window, touch: &slint::winit_030::winit::event::Touch) {
        use slint::platform::{PointerEventButton, WindowEvent};
        let point = touch.location.to_logical::<f32>(f64::from(window.scale_factor()));
        let position = slint::LogicalPosition::new(point.x, point.y);
        let button = PointerEventButton::Left;
        if touch.phase == TouchPhase::Started {
            if self.contact.is_some() {
                // A second finger cancels a pending tap, it never clicks it.
                self.cancel(window);
                return;
            }
            self.contact = Some((touch.id, position));
            self.dragging = false;
            window.dispatch_event(WindowEvent::PointerMoved { position });
            window.dispatch_event(WindowEvent::PointerPressed { position, button });
            return;
        }
        let Some((id, origin)) = self.contact else { return };
        if id != touch.id {
            return;
        }
        let moved = (position.x - origin.x).hypot(position.y - origin.y) > 12.0;
        if moved && !self.dragging && touch.phase == TouchPhase::Ended {
            // A fast swipe may arrive as down/up with no intermediate sample.
            self.cancel(window);
            return;
        }
        self.dragging |= moved;
        match touch.phase {
            TouchPhase::Moved if self.dragging => window.dispatch_event(WindowEvent::PointerMoved { position }),
            TouchPhase::Ended => {
                self.contact = None;
                let position = if self.dragging { position } else { origin };
                window.dispatch_event(WindowEvent::PointerReleased { position, button });
                window.dispatch_event(WindowEvent::PointerExited);
            }
            TouchPhase::Cancelled => self.cancel(window),
            _ => {}
        }
    }
}

impl CustomApplicationHandler for Handler {
    #[cfg(target_os = "linux")]
    fn about_to_wait(&mut self, _event_loop: &ActiveEventLoop) -> EventResult {
        menu_keys::finish_batch();
        EventResult::Propagate
    }

    fn window_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        _winit_window: Option<&Window>,
        _slint_window: Option<&slint::Window>,
        event: &WindowEvent,
    ) -> EventResult {
        // Wayland tells of no move to another screen; what follows it does.
        #[cfg(target_os = "linux")]
        if let Some(window) = _winit_window {
            let screen = window.current_monitor().and_then(|screen| screen.name());
            hestia_frontend::platform::set_window_screen(screen);
        }
        #[cfg(target_os = "linux")]
        if game_mode::scales()
            && let Some(window) = _slint_window
        {
            match event {
                WindowEvent::Resized(size) => {
                    game_mode::fit(window, *size);
                    self.fitted = true;
                }
                // The first frame may take the window's size without a Resized.
                WindowEvent::RedrawRequested if !self.fitted => {
                    if let Some(window_size) = _winit_window.map(Window::inner_size) {
                        game_mode::fit(window, window_size);
                        self.fitted = true;
                    }
                }
                // The screen's density would undo it.
                WindowEvent::ScaleFactorChanged { .. } => return EventResult::PreventDefault,
                _ => {}
            }
        }
        #[cfg(target_os = "linux")]
        if let (WindowEvent::Resized(_), Some(window)) = (event, _winit_window) {
            crate::wl_inhibit::set_fullscreen(window.fullscreen().is_some());
        }
        let Some(controller) = CONTROLLER.get() else {
            return EventResult::Propagate;
        };
        match event {
            WindowEvent::KeyboardInput {
                event, is_synthetic, ..
            } => {
                #[cfg(target_os = "linux")]
                crate::wl_inhibit::log_answers();
                if *is_synthetic {
                    // Keys already held when the window gets the focus back
                    // (the Alt of an Alt+Tab): not pressed in the stream.
                    return if controller.stream_has_keyboard() {
                        EventResult::PreventDefault
                    } else {
                        EventResult::Propagate
                    };
                }
                #[cfg(target_os = "linux")]
                if !controller.stream_has_keyboard()
                    && menu_keys::duplicate_key(&event.logical_key, event.state == ElementState::Pressed, event.repeat)
                {
                    return EventResult::PreventDefault;
                }
                let Some(code) = event.physical_key.to_scancode() else {
                    return EventResult::Propagate;
                };
                let pressed = event.state == ElementState::Pressed;
                let printed = match event.key_without_modifiers() {
                    Key::Character(text) => text.chars().next(),
                    _ => None,
                };
                if controller.stream_physical_key(code, printed, pressed, event.repeat) {
                    EventResult::PreventDefault
                } else {
                    EventResult::Propagate
                }
            }
            #[cfg(target_os = "linux")]
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                ..
            } => {
                // Distinguish mouse emulation from native touch in handheld logs.
                static FIRST: std::sync::Once = std::sync::Once::new();
                FIRST.call_once(|| log::info!("winit received a mouse button press"));
                EventResult::Propagate
            }
            #[cfg(target_os = "linux")]
            WindowEvent::CursorMoved { .. } if self.menu.contact.is_some() => EventResult::PreventDefault,
            #[cfg(target_os = "linux")]
            WindowEvent::Focused(focused) => {
                hestia_frontend::desktop_pads::set_window_focused(*focused);
                if *focused {
                    hestia_frontend::platform::window_in_front();
                }
                menu_keys::reset();
                if !focused && let Some(window) = _slint_window {
                    self.menu.cancel(window);
                }
                EventResult::Propagate
            }
            WindowEvent::Touch(touch) => {
                #[cfg(target_os = "linux")]
                if touch.phase == TouchPhase::Started {
                    static FIRST: std::sync::Once = std::sync::Once::new();
                    FIRST.call_once(|| log::info!("winit received native touchscreen input"));
                }
                let phase = match touch.phase {
                    TouchPhase::Started => PointerPhase::Down,
                    TouchPhase::Moved => PointerPhase::Move,
                    TouchPhase::Ended => PointerPhase::Up,
                    TouchPhase::Cancelled => PointerPhase::Cancel,
                };
                let mut pointer = RawPointer::finger(
                    finger_id(touch.id),
                    phase,
                    touch.location.x as f32,
                    touch.location.y as f32,
                );
                pointer.pressure = touch.force.map(|f| f.normalized() as f32);
                if controller.stream_raw_pointer(pointer) {
                    return EventResult::PreventDefault;
                }
                #[cfg(target_os = "linux")]
                if let Some(window) = _slint_window
                    && (self.menu.contact.is_some() || !controller.stream_active())
                {
                    self.menu.dispatch(window, touch);
                    return EventResult::PreventDefault;
                }
                EventResult::Propagate
            }
            _ => EventResult::Propagate,
        }
    }

    fn device_event(&mut self, _event_loop: &ActiveEventLoop, _device_id: DeviceId, event: DeviceEvent) -> EventResult {
        if let DeviceEvent::MouseMotion { delta: (dx, dy) } = event
            && let Some(controller) = CONTROLLER.get()
        {
            controller.stream_mouse_motion(dx, dy);
        }
        EventResult::Propagate
    }
}

#[cfg(test)]
mod tests {
    use super::finger_id;

    #[cfg(all(target_os = "linux", debug_assertions))]
    #[test]
    fn menu_touch_launches_once_at_scaled_coordinates_and_ignores_cancel_and_drag() {
        use crate::{AppCard, AppWindow};
        use hestia_frontend::ui::Screen;
        use i_slint_backend_testing::ElementHandle;
        use slint::platform::WindowEvent;
        use slint::winit_030::winit::event::{DeviceId, Touch, TouchPhase::*};
        use slint::{ComponentHandle, LogicalSize, ModelRc, VecModel};
        use std::cell::RefCell;
        use std::rc::Rc;

        i_slint_backend_testing::init_no_event_loop();
        let ui = AppWindow::new().unwrap();
        ui.set_starting(false);
        ui.set_apps(ModelRc::new(VecModel::from(
            (1..=24)
                .map(|id| AppCard {
                    id,
                    title: format!("App {id}").into(),
                    ..Default::default()
                })
                .collect::<Vec<_>>(),
        )));
        ui.show().unwrap();
        let window = ui.window();
        window.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 2.0 });
        window.set_size(LogicalSize::new(1280.0, 720.0));
        window.dispatch_event(WindowEvent::WindowActiveChanged(true));
        ui.set_screen(Screen::Apps.index());
        let launched = Rc::new(RefCell::new(Vec::new()));
        let calls = launched.clone();
        ui.on_launch_app(move |id| calls.borrow_mut().push(id));
        let advance = |ms| {
            i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(ms));
            slint::platform::update_timers_and_animations();
        };
        advance(20);
        advance(400);
        let tile = ElementHandle::find_by_accessible_label(&ui, "App 2").next().unwrap();
        let center = tile.absolute_position();
        let x = center.x + tile.size().width / 2.0;
        let y = center.y + tile.size().height / 2.0;
        let mut menu = super::MenuTouch::default();
        let mut touch = |id, phase, dy: f32| {
            menu.dispatch(
                window,
                &Touch {
                    device_id: DeviceId::dummy(),
                    phase,
                    id,
                    force: None,
                    location: (2.0 * x, 2.0 * (y + dy)).into(),
                },
            );
            advance(16);
        };
        touch(1, Started, 0.0);
        touch(1, Moved, 10.0);
        touch(1, Ended, 10.0);
        assert_eq!(*launched.borrow(), [2]);
        touch(2, Started, 0.0);
        touch(2, Cancelled, 0.0);
        touch(3, Started, 0.0);
        touch(4, Started, 0.0);
        touch(4, Ended, 0.0);
        touch(3, Ended, 0.0);
        touch(6, Started, 0.0);
        touch(6, Ended, -50.0);
        assert_eq!(*launched.borrow(), [2]);
        touch(7, Started, 0.0);
        touch(7, Ended, 0.0);
        assert_eq!(*launched.borrow(), [2, 2]);
        touch(5, Started, 0.0);
        touch(5, Moved, -70.0);
        touch(5, Ended, -70.0);
        advance(500);
        assert_eq!(*launched.borrow(), [2, 2]);
        assert!(tile.absolute_position().y < center.y);
    }

    #[cfg(all(target_os = "linux", debug_assertions))]
    #[test]
    fn gamepad_can_launch_an_app_and_go_back_only_in_focused_menus() {
        use crate::{AppCard, AppWindow, MenuSound, Nav};
        use hestia_core::stream::input::buttons;
        use hestia_frontend::ui::Screen;
        use slint::platform::WindowEvent;
        use slint::winit_030::winit::keyboard::{Key, NamedKey};
        use slint::{ComponentHandle, LogicalSize, ModelRc, VecModel};
        use std::cell::Cell;
        use std::rc::Rc;
        use std::time::Duration;

        i_slint_backend_testing::init_no_event_loop();
        let ui = AppWindow::new().unwrap();
        ui.set_starting(false);
        ui.window().set_size(LogicalSize::new(1280.0, 720.0));
        ui.set_apps(ModelRc::new(VecModel::from(vec![
            AppCard {
                id: 1,
                title: "First".into(),
                ..Default::default()
            },
            AppCard {
                id: 2,
                title: "Second".into(),
                ..Default::default()
            },
            AppCard {
                id: 3,
                title: "Third".into(),
                ..Default::default()
            },
        ])));
        ui.show().unwrap();
        ui.window().dispatch_event(WindowEvent::WindowActiveChanged(true));
        ui.set_screen(Screen::Apps.index());
        let sounds = Rc::new(std::cell::RefCell::new(Vec::new()));
        let recorded = sounds.clone();
        ui.global::<Nav>()
            .on_play_sound(move |sound| recorded.borrow_mut().push(sound));
        let launched = Rc::new(Cell::new(0));
        let last = launched.clone();
        ui.on_launch_app(move |id| {
            assert_eq!(last.replace(id), 0, "one activation per press");
        });
        let back = Rc::new(Cell::new(false));
        let called = back.clone();
        ui.on_back_to_hosts(move || called.set(true));
        let settle = || {
            i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(400));
            slint::platform::update_timers_and_animations();
        };
        settle();
        super::navigate(&ui, true, buttons::DOWN, false);
        settle();
        // Some desktop layouts deliver the keyboard arrow first.
        let right = Key::Named(NamedKey::ArrowRight);
        assert!(!super::menu_keys::duplicate_key(&right, true, false));
        let text = slint::platform::Key::RightArrow.into();
        ui.window().dispatch_event(WindowEvent::KeyPressed { text });
        super::navigate(&ui, true, buttons::RIGHT, false);
        assert!(!super::menu_keys::duplicate_key(&right, false, false));
        ui.window().dispatch_event(WindowEvent::KeyReleased {
            text: slint::platform::Key::RightArrow.into(),
        });
        settle();
        super::navigate(&ui, false, buttons::A, false);
        ui.set_gamepad_recording(0);
        super::navigate(&ui, true, buttons::A, false);
        ui.set_gamepad_recording(-1);
        assert_eq!(launched.get(), 0);
        super::navigate(&ui, true, buttons::A, false);
        let enter = Key::Named(NamedKey::Enter);
        assert!(super::menu_keys::duplicate_key(&enter, true, false));
        assert!(super::menu_keys::duplicate_key(&enter, false, false));
        assert_eq!(launched.get(), 2);
        super::navigate(&ui, true, buttons::B, false);
        assert!(back.get());

        // While the app starts, B cancels and nothing else does.
        let cancelled = Rc::new(Cell::new(0));
        let called = cancelled.clone();
        ui.on_back_to_apps(move || called.set(called.get() + 1));
        let heard = sounds.borrow().len();
        ui.set_screen(Screen::Launching.index());
        settle();
        super::navigate(&ui, true, buttons::A, false);
        super::navigate(&ui, true, buttons::B, true);
        assert_eq!(cancelled.get(), 0);
        super::navigate(&ui, true, buttons::B, false);
        assert_eq!(cancelled.get(), 1);
        // The report's B is its Done: the library then asks what is running.
        ui.set_screen(Screen::Report.index());
        settle();
        super::navigate(&ui, true, buttons::B, false);
        assert_eq!(cancelled.get(), 2);
        sounds.borrow_mut().truncate(heard);
        assert_eq!(
            *sounds.borrow(),
            [
                MenuSound::Navigate,
                MenuSound::Navigate,
                MenuSound::Confirm,
                MenuSound::Back
            ]
        );
    }

    #[cfg(all(target_os = "linux", debug_assertions))]
    #[test]
    fn gamepad_walks_the_stream_menu_and_leaves_it() {
        use crate::AppWindow;
        use crate::slint_ui::press_stream_menu;
        use hestia_core::stream::input::buttons;
        use hestia_frontend::ui::Screen;
        use slint::platform::WindowEvent;
        use slint::{ComponentHandle, LogicalSize};
        use std::cell::RefCell;
        use std::rc::Rc;

        i_slint_backend_testing::init_no_event_loop();
        let ui = AppWindow::new().unwrap();
        ui.set_starting(false);
        ui.window().set_size(LogicalSize::new(1280.0, 720.0));
        ui.set_screen(Screen::Stream.index());
        ui.show().unwrap();
        ui.window().dispatch_event(WindowEvent::WindowActiveChanged(true));
        let calls = Rc::new(RefCell::new(Vec::new()));
        let log = calls.clone();
        ui.on_stream_input_focus(move |on| log.borrow_mut().push(("focus", on)));
        let log = calls.clone();
        ui.on_stream_menu_changed(move |open| log.borrow_mut().push(("menu", open)));
        let log = calls.clone();
        ui.on_stream_key(move |_, pressed, _, _, _, _, _| log.borrow_mut().push(("key", pressed)));
        let log = calls.clone();
        ui.on_stream_disconnect(move || log.borrow_mut().push(("disconnect", true)));
        let press = |button| {
            press_stream_menu(&ui, button);
            i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(400));
            slint::platform::update_timers_and_animations();
        };
        let open = || {
            ui.set_stream_menu_open(true);
            press(0);
        };
        press(0);
        calls.take();

        // Closed, the stream has the controller.
        press(buttons::A);
        super::navigate(&ui, true, buttons::A, false);
        assert_eq!(calls.take(), []);

        open();
        assert_eq!(calls.take(), [("focus", false), ("menu", true)]);
        press(buttons::B);
        assert!(!ui.get_stream_menu_open());
        // The stream has its input back before the controllers return to it.
        assert_eq!(calls.take(), [("focus", true), ("menu", false), ("key", false)]);

        // Nothing typed in the menu reaches the host, with no entry focused
        // either: its Alt would stay down after an Alt+Tab.
        open();
        calls.take();
        for text in [
            "a".into(),
            slint::platform::Key::Alt.into(),
            slint::platform::Key::Tab.into(),
        ] {
            ui.window().dispatch_event(WindowEvent::KeyPressed { text });
        }
        assert_eq!(calls.take(), []);
        assert!(ui.get_stream_menu_open());
        press(buttons::B);

        open();
        calls.take();
        press(buttons::DOWN);
        press(buttons::A);
        assert!(!ui.get_stream_menu_open());
        assert!(calls.take().contains(&("disconnect", true)));
    }

    #[cfg(all(target_os = "linux", debug_assertions))]
    #[test]
    fn steam_offer_waits_for_home_and_one_button_answers_it() {
        use crate::AppWindow;
        use hestia_core::stream::input::buttons;
        use hestia_frontend::ui::Screen;
        use slint::platform::WindowEvent;
        use slint::{ComponentHandle, LogicalSize};
        use std::cell::RefCell;
        use std::rc::Rc;

        i_slint_backend_testing::init_no_event_loop();
        let ui = AppWindow::new().unwrap();
        ui.window().set_size(LogicalSize::new(1280.0, 720.0));
        ui.show().unwrap();
        ui.window().dispatch_event(WindowEvent::WindowActiveChanged(true));
        let answers = Rc::new(RefCell::new(Vec::new()));
        let calls = answers.clone();
        ui.on_steam_offer_answered(move |switch| calls.borrow_mut().push(switch));
        let settle = || {
            i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(400));
            slint::platform::update_timers_and_animations();
        };
        assert!(!ui.invoke_offer_steam_controller(), "still starting");
        ui.set_starting(false);
        ui.set_screen(Screen::Apps.index());
        assert!(!ui.invoke_offer_steam_controller(), "not on Home");
        ui.set_screen(Screen::Hosts.index());
        ui.set_add_visible(true);
        assert!(!ui.invoke_offer_steam_controller(), "another dialog is open");
        ui.set_add_visible(false);
        settle();

        let answer = |keys: &[u32]| {
            assert!(ui.invoke_offer_steam_controller());
            assert!(!ui.invoke_offer_steam_controller(), "already showing");
            settle();
            for key in keys {
                super::navigate(&ui, true, *key, false);
                settle();
            }
            assert!(!ui.get_steam_offer_visible());
            answers.take()
        };
        assert_eq!(answer(&[buttons::A]), [true]);
        assert_eq!(answer(&[buttons::B]), [false]);
        assert_eq!(answer(&[buttons::LEFT, buttons::A]), [false]);
    }

    #[test]
    fn finger_ids_fit() {
        assert_eq!(finger_id(3), 3);
        assert!(finger_id(u64::MAX) >= 0);
    }
}
