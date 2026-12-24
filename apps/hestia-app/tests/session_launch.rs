#![cfg(debug_assertions)]

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use hestia_app::AppWindow;
use i_slint_backend_testing::ElementHandle;
use slint::ComponentHandle;
use slint::platform::{Key, WindowEvent};

#[test]
fn launch_can_be_cancelled_and_its_artwork_leaves_the_stream() {
    i_slint_backend_testing::init_no_event_loop();
    let ui = AppWindow::new().unwrap();
    ui.set_starting(false);
    ui.show().unwrap();
    let cancelled = Rc::new(Cell::new(false));
    let signal = cancelled.clone();
    ui.on_back_to_apps(move || signal.set(true));
    ui.set_is_android(true);
    let small_window = Rc::new(Cell::new(false));
    let wanted = small_window.clone();
    ui.on_stream_pip_config(move |on, _| wanted.set(on));

    let has_art = || {
        ElementHandle::find_by_accessible_label(&ui, "Cancel launch")
            .next()
            .is_some()
    };
    ui.set_screen(7);
    slint::platform::update_timers_and_animations();
    assert!(has_art());
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Escape.into(),
    });
    assert!(cancelled.get());

    // A failed launch returns directly to its details page.
    ui.set_screen(2);
    slint::platform::update_timers_and_animations();
    assert!(!has_art());

    ui.set_screen(7);
    slint::platform::update_timers_and_animations();
    assert!(has_art());
    ui.set_screen(4);
    slint::platform::update_timers_and_animations();
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(200));
    slint::platform::update_timers_and_animations();
    assert!(!has_art());
    assert!(small_window.get());

    // In picture-in-picture, a stream that starts again keeps the small
    // window open: turning it off would close the app.
    let text_in_window = || {
        let size = ui.window().size();
        let mut texts = ElementHandle::find_by_element_id(&ui, "AppWindow::resume-text");
        texts.next().is_some_and(|text| {
            assert_eq!(text.accessible_label().as_deref(), Some("Reconnecting…"));
            assert_eq!(text.size().height, size.height as f32);
            assert!(text.size().width > 0.0 && text.size().width < size.width as f32);
            true
        })
    };
    let toast = || {
        ElementHandle::find_by_element_id(&ui, "AppWindow::toast-box")
            .next()
            .is_some()
    };
    ui.set_session_lines([slint::SharedString::from("Reconnecting…")].into());
    ui.set_stream_picture_in_picture(true);
    slint::platform::update_timers_and_animations();
    ui.set_toast("Something else".into());
    assert!(!text_in_window() && !toast());
    ui.set_toast("".into());
    ui.set_screen(7);
    slint::platform::update_timers_and_animations();
    assert!(small_window.get());
    assert!(text_in_window());
    // It is back: only its own toast is shown there.
    ui.set_screen(4);
    slint::platform::update_timers_and_animations();
    ui.set_toast("The stream started again.".into());
    slint::platform::update_timers_and_animations();
    assert!(!text_in_window() && toast());
    ui.set_toast("".into());
    slint::platform::update_timers_and_animations();
    ui.set_toast("Something else".into());
    slint::platform::update_timers_and_animations();
    assert!(!toast());
    ui.set_toast("".into());
    ui.set_screen(7);
    slint::platform::update_timers_and_animations();
    // Expanded meanwhile, it is a launch like any other.
    ui.set_stream_picture_in_picture(false);
    slint::platform::update_timers_and_animations();
    assert!(!small_window.get());
    ui.set_screen(4);
    slint::platform::update_timers_and_animations();
    assert!(small_window.get());
    // A report never stays in the small window.
    ui.set_stream_picture_in_picture(true);
    ui.set_screen(6);
    slint::platform::update_timers_and_animations();
    assert!(!small_window.get());
}
