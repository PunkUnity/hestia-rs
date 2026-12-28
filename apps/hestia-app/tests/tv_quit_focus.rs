#![cfg(debug_assertions)]

use std::{cell::Cell, rc::Rc, time::Duration};

use hestia_app::{AppCard, AppWindow};
use slint::platform::{Key, WindowEvent};
use slint::{ComponentHandle, LogicalSize, Model, ModelRc, VecModel};

fn settle() {
    for delay in [20, 400] {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(delay));
        slint::platform::update_timers_and_animations();
    }
}

fn press(ui: &AppWindow, key: Key) {
    ui.window().dispatch_event(WindowEvent::KeyPressed { text: key.into() });
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text: key.into() });
    settle();
}

fn tv_window() -> AppWindow {
    i_slint_backend_testing::init_no_event_loop();
    let ui = AppWindow::new().unwrap();
    ui.set_is_android(true);
    ui.set_has_touch_input(false);
    ui.set_starting(false);
    ui.window().set_size(LogicalSize::new(3840.0, 2160.0));
    ui.show().unwrap();
    ui.window().dispatch_event(WindowEvent::WindowActiveChanged(true));
    ui
}

#[test]
fn dpad_can_open_an_app_after_quitting_the_running_app() {
    let ui = tv_window();
    let apps = Rc::new(VecModel::from(vec![
        AppCard {
            id: 1,
            title: "Desktop".into(),
            running: true,
            ..Default::default()
        },
        AppCard {
            id: 2,
            title: "Other app".into(),
            ..Default::default()
        },
    ]));
    ui.set_apps(ModelRc::from(apps.clone()));
    ui.set_app_running(true);
    ui.set_screen(4);
    settle();
    ui.set_screen(1);
    settle();

    let quit = Rc::new(Cell::new(false));
    let quit_called = quit.clone();
    ui.on_quit_app(move || quit_called.set(true));
    let launched = Rc::new(Cell::new(0));
    let last_launched = launched.clone();
    ui.on_launch_app(move |id| last_launched.set(id));

    // Focus Resume, move to Quit, then confirm Quit in the modal.
    for key in [
        Key::DownArrow,
        Key::RightArrow,
        Key::Return,
        Key::RightArrow,
        Key::Return,
    ] {
        press(&ui, key);
    }
    assert!(quit.get(), "fixture should have called Quit");
    assert_eq!(launched.get(), 0, "fixture should not have called Resume");

    // Model the asynchronous host refresh after Quit.
    ui.set_app_running(false);
    let mut desktop = apps.row_data(0).unwrap();
    desktop.running = false;
    apps.set_row_data(0, desktop);
    settle();

    press(&ui, Key::DownArrow);
    press(&ui, Key::Return);
    assert_eq!(launched.get(), 1, "the D-pad should reach the Desktop tile after Quit");
}

fn focus_deadzones(ui: &AppWindow) {
    // Jump from About to Diagnostics and Controllers, then down from the tester.
    for _ in 0..60 {
        press(ui, Key::DownArrow);
    }
    press(ui, Key::PageUp);
    press(ui, Key::PageUp);
    press(ui, Key::DownArrow);
}

#[test]
fn tester_opens_from_home_without_hosts_and_returns_focus() {
    let ui = tv_window();
    settle();
    // Empty state, then Refresh, Settings, Controller tester.
    for key in [
        Key::DownArrow,
        Key::UpArrow,
        Key::RightArrow,
        Key::RightArrow,
        Key::Return,
    ] {
        press(&ui, key);
    }
    assert!(ui.get_controller_tester());
    assert!(!ui.get_debug_options());
    press(&ui, Key::Back);
    assert_eq!(ui.get_screen(), 0);
    assert!(!ui.get_controller_tester());
    press(&ui, Key::Return);
    assert!(ui.get_controller_tester());
    press(&ui, Key::Escape);
    press(&ui, Key::RightArrow);
    press(&ui, Key::Return);
    assert!(ui.get_add_visible());
}

#[test]
fn android_controller_tester_is_remote_navigable_and_stops_polling_on_exit() {
    exercise_controller_tester(true);
}

#[test]
fn desktop_controller_tester_is_keyboard_navigable_and_stops_polling_on_exit() {
    exercise_controller_tester(false);
}

fn exercise_controller_tester(android: bool) {
    let ui = tv_window();
    ui.set_is_android(android);
    ui.set_desktop_gamepads(!android);
    ui.set_cfg_physical_keyboard(!android);
    ui.set_stream_pointer_capture_available(!android);
    let size = if android { (960.0, 540.0) } else { (1280.0, 720.0) };
    ui.window().set_size(LogicalSize::new(size.0, size.1));
    let active = Rc::new(Cell::new(false));
    let capture = active.clone();
    ui.on_controller_tester_toggle(move |enabled| capture.set(enabled));
    let previews = Rc::new(Cell::new(0));
    let frames = previews.clone();
    ui.on_controller_tester_preview(move |_| {
        frames.set(frames.get() + 1);
        hestia_app::ControllerPreview {
            device: "Wireless Controller".into(),
            playstation: true,
            a: true,
            buttons: "A".into(),
            ..Default::default()
        }
    });
    let reports = Rc::new(Cell::new(0));
    let reads = reports.clone();
    ui.on_controller_tester_read(move || {
        reads.set(reads.get() + 1);
        "Controller report\n".repeat(100).into()
    });
    let exported = Rc::new(Cell::new(false));
    let copy = exported.clone();
    ui.on_controller_tester_copy(move |report| {
        copy.set(report.lines().count() == 100);
        "Copied".into()
    });

    let saved = Rc::new(Cell::new(false));
    let save = saved.clone();
    ui.on_controller_tester_share(move |report| {
        save.set(report.lines().count() == 100);
        "Exported".into()
    });
    ui.set_screen(3);
    settle();
    // The tester is directly above deadzones, without unlocking Debug.
    focus_deadzones(&ui);
    press(&ui, Key::UpArrow);
    press(&ui, Key::Return);
    assert!(active.get());
    assert!(previews.get() > 0);
    assert_eq!(reports.get(), 0);
    let label = if android {
        "Share report"
    } else {
        "Save report and open folder"
    };
    assert!(
        i_slint_backend_testing::ElementHandle::find_by_accessible_label(&ui, label)
            .next()
            .is_some()
    );
    press(&ui, Key::RightArrow);
    press(&ui, Key::Return);
    assert!(reports.get() > 0);
    let count = previews.get();
    press(&ui, Key::DownArrow);
    press(&ui, Key::RightArrow);
    press(&ui, Key::Return);
    assert!(exported.get());
    press(&ui, Key::RightArrow);
    press(&ui, Key::Return);
    assert!(saved.get());
    press(&ui, Key::LeftArrow);
    assert_eq!(previews.get(), count);
    press(&ui, Key::LeftArrow);
    press(&ui, Key::Return);
    assert!(previews.get() > count);
    press(&ui, Key::Escape);
    assert!(!active.get());
    assert_eq!(ui.get_screen(), 3);
    let count = previews.get();
    settle();
    assert_eq!(previews.get(), count);
    // Focus returns to the row we opened, with the same scroll position.
    press(&ui, Key::Return);
    assert!(active.get());
    ui.set_screen(0);
    settle();
    assert!(!active.get());
}

#[test]
fn deadzones_preview_a_draft_and_discard_it_on_back() {
    let ui = tv_window();
    let preview = Rc::new(Cell::new(0));
    let current = preview.clone();
    ui.on_controller_tester_preview(move |zones| {
        current.set(zones.left_stick);
        Default::default()
    });
    ui.on_controller_deadzones(|defaults| hestia_app::ControllerDeadzones {
        left_stick: if defaults { 7 } else { 12 },
        ..Default::default()
    });
    let saved = Rc::new(Cell::new(false));
    let save = saved.clone();
    ui.on_save_controller_deadzones(move |_| {
        save.set(true);
        Default::default()
    });
    ui.set_screen(3);
    ui.set_controller_tester(true);
    settle();
    for _ in 0..4 {
        press(&ui, Key::RightArrow);
    }
    press(&ui, Key::Return);
    assert!(ui.get_tuning_controller());
    press(&ui, Key::RightArrow);
    assert_eq!(preview.get(), 13);
    press(&ui, Key::UpArrow);
    press(&ui, Key::LeftArrow);
    press(&ui, Key::Return);
    assert_eq!(preview.get(), 7);
    press(&ui, Key::Escape);
    assert!(ui.get_controller_tester());
    assert!(!ui.get_tuning_controller());
    assert_eq!(preview.get(), 12);
    assert!(!saved.get());
}

#[test]
fn controller_deadzones_can_be_saved_without_debug_or_a_connected_pad() {
    let ui = tv_window();
    ui.set_is_android(false);
    ui.set_desktop_gamepads(true);
    ui.set_screen(3);
    let saved = Rc::new(Cell::new([0; 4]));
    let save = saved.clone();
    ui.on_save_controller_deadzones(move |z| {
        save.set([z.left_stick, z.right_stick, z.left_trigger, z.right_trigger]);
        Default::default()
    });
    settle();
    focus_deadzones(&ui);
    press(&ui, Key::Return);
    assert!(ui.get_tuning_controller());
    for i in 1..=4 {
        for _ in 0..i {
            press(&ui, Key::RightArrow);
        }
        press(&ui, Key::DownArrow);
    }
    press(&ui, Key::Return);
    press(&ui, Key::Return);
    assert_eq!(saved.get(), [1, 2, 3, 4]);
    assert!(!ui.get_controller_tester());
    press(&ui, Key::Return);
    assert!(ui.get_tuning_controller(), "focus returned to the deadzones row");
}

#[test]
fn host_settings_can_leave_the_profile_section_and_jump_between_groups() {
    let ui = tv_window();
    ui.set_is_android(false);
    ui.set_desktop_gamepads(true);
    ui.set_cfg_host_name("Gaming PC".into());
    ui.set_screen(3);
    settle();
    // Start on Create profile. With no saved profiles, Down must reach Theme.
    press(&ui, Key::DownArrow);
    press(&ui, Key::DownArrow);
    press(&ui, Key::RightArrow);
    assert_eq!(ui.global::<hestia_app::Theme>().get_selection(), 1);
    // Theme -> Loading screen -> Stream quality -> Decoding.
    for _ in 0..3 {
        press(&ui, Key::PageDown);
    }
    press(&ui, Key::Return);
    assert!(!ui.get_cfg_hardware_decoding());
    press(&ui, Key::PageUp);
    press(&ui, Key::DownArrow);
    press(&ui, Key::RightArrow);
    assert_eq!(ui.get_cfg_resolution(), 2);
}

#[test]
fn host_profile_list_does_not_pull_focus_back_from_theme() {
    let ui = tv_window();
    ui.set_cfg_host_name("Gaming PC".into());
    ui.set_apps_profile_options(ModelRc::new(VecModel::from(vec!["Host defaults".into(), "TV".into()])));
    ui.set_screen(3);
    settle();
    for _ in 0..4 {
        press(&ui, Key::DownArrow);
    }
    press(&ui, Key::RightArrow);
    assert_eq!(ui.global::<hestia_app::Theme>().get_selection(), 1);
}

#[test]
fn app_grid_takes_focus_after_loading_and_remembers_the_launched_tile() {
    let ui = tv_window();
    ui.set_is_android(false);
    ui.window().set_size(LogicalSize::new(1280.0, 720.0));
    let launched = Rc::new(Cell::new(0));
    let last = launched.clone();
    ui.on_launch_app(move |id| last.set(id));
    settle();
    press(&ui, Key::DownArrow);
    ui.set_apps_loading(true);
    ui.set_screen(1);
    settle();
    ui.set_apps(ModelRc::new(VecModel::from(
        (1..=30)
            .map(|id| AppCard {
                id,
                title: format!("App {id}").into(),
                ..Default::default()
            })
            .collect::<Vec<_>>(),
    )));
    ui.set_apps_loading(false);
    settle();
    press(&ui, Key::RightArrow);
    press(&ui, Key::Return);
    assert_eq!(launched.replace(0), 2);
    ui.set_screen(2);
    settle();
    ui.set_screen(1);
    settle();
    press(&ui, Key::Return);
    assert_eq!(launched.replace(0), 2);
    press(&ui, Key::PageDown);
    press(&ui, Key::Return);
    assert!(launched.replace(0) > 2);
    press(&ui, Key::PageUp);
    press(&ui, Key::Return);
    assert_eq!(launched.get(), 2);
}

#[test]
fn grid_edges_do_not_wrap_and_host_actions_restore_the_same_tile() {
    use hestia_app::HostCard;
    let ui = tv_window();
    ui.set_is_android(false);
    // A narrow window forces one column. Left and right must stay on this host.
    ui.window().set_size(LogicalSize::new(480.0, 720.0));
    ui.set_hosts(ModelRc::new(VecModel::from(
        (0..14)
            .map(|id| HostCard {
                id: id.to_string().into(),
                name: format!("Host {id}").into(),
                ..Default::default()
            })
            .collect::<Vec<_>>(),
    )));
    let chosen = Rc::new(Cell::new(-1));
    let last = chosen.clone();
    ui.on_open_host(move |id| last.set(id.parse::<i32>().unwrap()));
    settle();
    press(&ui, Key::DownArrow);
    press(&ui, Key::RightArrow);
    press(&ui, Key::Return);
    assert_eq!(chosen.replace(-1), 0);
    for _ in 0..11 {
        press(&ui, Key::DownArrow);
    }
    press(&ui, Key::Menu);
    assert!(
        i_slint_backend_testing::ElementHandle::find_by_accessible_label(&ui, "Edit host and connections")
            .next()
            .is_some()
    );
    press(&ui, Key::Escape);
    press(&ui, Key::Return);
    assert_eq!(chosen.replace(-1), 11);
    ui.set_screen(1);
    settle();
    ui.set_screen(0);
    settle();
    press(&ui, Key::Return);
    assert_eq!(chosen.get(), 11);
}

#[test]
fn add_host_dialog_restores_the_header_button() {
    let ui = tv_window();
    settle();
    // Empty state -> refresh -> settings -> tester -> add.
    for key in [
        Key::DownArrow,
        Key::UpArrow,
        Key::RightArrow,
        Key::RightArrow,
        Key::RightArrow,
        Key::Return,
    ] {
        press(&ui, key);
    }
    assert!(ui.get_add_visible());
    ui.set_add_visible(false);
    settle();
    press(&ui, Key::Return);
    assert!(ui.get_add_visible());
}

#[test]
fn trying_to_pair_again_leaves_the_remote_on_cancel() {
    let ui = tv_window();
    let retried = Rc::new(Cell::new(0));
    let retries = retried.clone();
    ui.on_pair_retry(move || retries.set(retries.get() + 1));
    let cancelled = Rc::new(Cell::new(false));
    let cancel = cancelled.clone();
    ui.on_pair_cancel(move || cancel.set(true));
    settle();
    // With a remote, not by touch.
    press(&ui, Key::DownArrow);
    ui.set_pair_visible(true);
    ui.set_pair_busy(true);
    settle();
    ui.set_pair_busy(false);
    ui.set_pair_failed(true);
    settle();
    press(&ui, Key::Return);
    assert_eq!(retried.get(), 1, "a failure puts the focus on Try again");
    ui.set_pair_failed(false);
    ui.set_pair_busy(true);
    settle();
    press(&ui, Key::Return);
    assert!(cancelled.get(), "Cancel is all there is while it tries");
}

#[test]
fn quitting_an_app_after_a_stream_leaves_the_remote_on_cancel() {
    let ui = tv_window();
    let quit = Rc::new(Cell::new(0));
    let quits = quit.clone();
    ui.on_quit_app(move || quits.set(quits.get() + 1));
    let left = Rc::new(Cell::new(0));
    let back = left.clone();
    ui.on_back_to_apps(move || back.set(back.get() + 1));
    ui.set_session_busy(false);
    ui.set_screen(2);
    settle();
    for key in [Key::DownArrow, Key::RightArrow, Key::Return] {
        press(&ui, key);
    }
    assert_eq!((quit.get(), left.get()), (1, 0));
    ui.set_session_busy(true);
    settle();
    press(&ui, Key::Return);
    assert_eq!((quit.get(), left.get()), (1, 1));
}

#[test]
fn the_remote_stays_on_the_server_commands_when_they_arrive() {
    let ui = tv_window();
    ui.set_screen(5);
    let ran = Rc::new(Cell::new(0));
    let last = ran.clone();
    ui.on_tools_run_command(move |id| last.set(id));
    settle();
    // Status, web UI, report, HDR check, recover, bandwidth, "Checking…".
    for _ in 0..7 {
        press(&ui, Key::DownArrow);
    }
    let command = |id: i32| hestia_app::CommandRow {
        id,
        name: format!("Command {id}").into(),
        ..Default::default()
    };
    ui.set_tools_commands(ModelRc::new(VecModel::from(vec![command(7), command(8)])));
    settle();
    press(&ui, Key::Return);
    assert_eq!(ran.replace(0), 7);
    // The last one goes away.
    press(&ui, Key::DownArrow);
    ui.set_tools_commands(ModelRc::new(VecModel::from(vec![command(7)])));
    settle();
    press(&ui, Key::Return);
    assert_eq!(ran.get(), 7);
}
