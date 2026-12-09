#![cfg(debug_assertions)]

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use hestia_app::AppWindow;
use i_slint_backend_testing::ElementHandle;
use slint::platform::{PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalSize};

fn settle() {
    for delay in [20, 500] {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(delay));
        slint::platform::update_timers_and_animations();
    }
}

fn find<'a>(ui: &'a AppWindow, label: &'a str) -> Option<ElementHandle> {
    ElementHandle::find_by_accessible_label(ui, label).next()
}

#[test]
fn hdr_offer_switches_or_steps_aside_without_taking_the_keyboard() {
    i_slint_backend_testing::init_no_event_loop();
    let ui = AppWindow::new().unwrap();
    ui.set_is_android(true);
    ui.set_starting(false);
    ui.set_screen(4);
    ui.window().set_size(LogicalSize::new(640.0, 360.0));
    ui.show().unwrap();
    ui.window().dispatch_event(WindowEvent::WindowActiveChanged(true));

    let focus = Rc::new(RefCell::new(Vec::new()));
    let seen = focus.clone();
    ui.on_stream_input_focus(move |on| seen.borrow_mut().push(on));
    let switched = Rc::new(Cell::new(0));
    let switch_calls = switched.clone();
    ui.on_stream_switch_to_hdr(move || switch_calls.set(switch_calls.get() + 1));
    let dismissed = Rc::new(Cell::new(0));
    let dismiss_calls = dismissed.clone();
    ui.on_stream_dismiss_hdr_offer(move || dismiss_calls.set(dismiss_calls.get() + 1));

    ui.set_stream_banner("Hermes: capture ok".into());
    settle();
    assert!(find(&ui, "Hermes: capture ok").is_some());
    assert!(find(&ui, "Switch to HDR").is_none());

    // The offer takes the banner's place, inside the view.
    ui.set_stream_hdr_offer(true);
    settle();
    assert!(find(&ui, "Hermes: capture ok").is_none());
    assert!(find(&ui, "HDR is available now").is_some());
    let switch = find(&ui, "Switch to HDR").unwrap();
    let right = switch.absolute_position().x + switch.size().width;
    let bottom = switch.absolute_position().y + switch.size().height;
    assert!(
        right <= 640.0 && bottom <= 360.0,
        "offer outside the view: {right}x{bottom}"
    );

    focus.borrow_mut().clear();
    find(&ui, "Not now")
        .unwrap()
        .mock_single_click(PointerEventButton::Left);
    assert_eq!(dismissed.get(), 1);
    switch.mock_single_click(PointerEventButton::Left);
    assert_eq!(switched.get(), 1);
    // Keys keep going to the host.
    assert!(
        !focus.borrow().contains(&false),
        "input focus changed: {:?}",
        focus.borrow()
    );

    ui.set_stream_hdr_offer(false);
    settle();
    assert!(find(&ui, "Switch to HDR").is_none());
    assert!(find(&ui, "Hermes: capture ok").is_some());
}
