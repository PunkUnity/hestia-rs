#![cfg(debug_assertions)]

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use hestia_app::{AppCard, AppWindow, HostCard};
use slint::platform::{Key, WindowEvent};
use slint::{ComponentHandle, LogicalSize, ModelRc, VecModel};

fn tv_window() -> AppWindow {
    i_slint_backend_testing::init_no_event_loop();
    let ui = AppWindow::new().unwrap();
    ui.set_is_android(true);
    ui.set_has_touch_input(false);
    ui.set_starting(false);
    ui.window().set_size(LogicalSize::new(1280.0, 720.0));
    ui.show().unwrap();
    ui
}

fn settle() {
    slint::platform::update_timers_and_animations();
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(400));
    slint::platform::update_timers_and_animations();
}

fn press(ui: &AppWindow, key: Key) {
    ui.window().dispatch_event(WindowEvent::KeyPressed { text: key.into() });
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text: key.into() });
    settle();
}

#[test]
fn remote_can_open_a_host_after_discovery_replaces_the_empty_page() {
    let ui = tv_window();
    let opened = Rc::new(Cell::new(false));
    let result = opened.clone();
    ui.on_open_host(move |id| result.set(id == "pc"));

    settle();
    press(&ui, Key::DownArrow);
    ui.set_hosts(ModelRc::new(VecModel::from(vec![HostCard {
        id: "pc".into(),
        name: "PC".into(),
        ..Default::default()
    }])));
    settle();
    press(&ui, Key::Return);

    assert!(opened.get());
}

#[test]
fn remote_can_launch_after_disconnect_refreshes_the_running_app() {
    let ui = tv_window();
    let app = |running| AppCard {
        id: 42,
        title: "Desktop".into(),
        running,
        ..Default::default()
    };
    ui.set_apps(ModelRc::new(VecModel::from(vec![app(true)])));
    ui.set_app_running(true);
    ui.set_screen(4);
    ui.set_stream_menu_open(true);
    let weak = ui.as_weak();
    ui.on_stream_disconnect(move || weak.unwrap().set_screen(1));
    let launched = Rc::new(Cell::new(None));
    let result = launched.clone();
    ui.on_launch_app(move |id| result.set(Some(id)));

    settle();
    press(&ui, Key::DownArrow);
    press(&ui, Key::Return);
    assert_eq!(ui.get_screen(), 1);

    ui.set_apps(ModelRc::new(VecModel::from(vec![app(false)])));
    ui.set_app_running(false);
    settle();
    press(&ui, Key::Return);

    assert_eq!(launched.get(), Some(42));
}
