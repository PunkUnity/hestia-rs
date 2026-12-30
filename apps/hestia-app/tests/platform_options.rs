#![cfg(debug_assertions)]

use hestia_app::{AppWindow, Theme};
use i_slint_backend_testing::ElementHandle;
use slint::ComponentHandle;

fn row(ui: &AppWindow, label: &str, expected: bool) {
    assert_eq!(
        ElementHandle::find_by_accessible_label(ui, label).next().is_some(),
        expected,
        "{label}"
    );
}

#[test]
fn android_pairing_keeps_both_fields_and_submit_above_the_keyboard() {
    use slint::platform::{PointerEventButton, WindowEvent};
    use slint::{LogicalPosition, LogicalSize};
    use std::{cell::Cell, rc::Rc, time::Duration};

    i_slint_backend_testing::init_no_event_loop();
    let ui = AppWindow::new().unwrap();
    ui.set_is_android(true);
    ui.set_starting(false);
    ui.show().unwrap();
    ui.window().set_size(LogicalSize::new(412.0, 915.0));
    ui.set_pair_visible(true);
    ui.set_pair_otp_mode(true);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(20));
    slint::platform::update_timers_and_animations();
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(400));
    slint::platform::update_timers_and_animations();

    let element = |id| {
        ElementHandle::find_by_element_id(&ui, id)
            .next()
            .unwrap_or_else(|| panic!("Missing element {id}"))
    };
    let pin = element("AppWindow::otp-pin");
    let passphrase = element("AppWindow::otp-passphrase");
    let pair = element("AppWindow::submit-otp");
    let bottom = |field: &ElementHandle| field.absolute_position().y + field.size().height;
    let pair_bottom = bottom(&pair);
    let set_keyboard = |top| {
        ui.window().set_virtual_keyboard(
            LogicalPosition::new(0.0, if top == 915.0 { 0.0 } else { top }),
            LogicalSize::new(412.0, 915.0 - top),
            i_slint_core::InternalToken,
        );
        slint::platform::update_timers_and_animations();
    };
    let type_text = |value: &str| {
        for character in value.chars() {
            ui.window().dispatch_event(WindowEvent::KeyPressed {
                text: character.to_string().into(),
            });
            ui.window().dispatch_event(WindowEvent::KeyReleased {
                text: character.to_string().into(),
            });
        }
    };

    pin.mock_single_click(PointerEventButton::Left);
    set_keyboard(590.0);
    assert!(bottom(&pin) < 590.0);
    type_text("1234");
    assert_eq!(ui.get_otp_pin(), "1234");

    passphrase.mock_single_click(PointerEventButton::Left);
    set_keyboard(500.0);
    assert!(bottom(&passphrase) < 500.0);
    assert!(bottom(&pair) < 500.0);
    type_text("pair word");
    assert_eq!(ui.get_otp_passphrase(), "pair word");

    let submitted = Rc::new(Cell::new(false));
    let result = submitted.clone();
    ui.on_pair_submit_otp(move |pin, passphrase| {
        assert_eq!(pin, "1234");
        assert_eq!(passphrase, "pair word");
        result.set(true);
    });
    pair.mock_single_click(PointerEventButton::Left);
    assert!(submitted.get());

    // A short IME viewport can show the active field or the footer. Scrolling
    // reaches the footer while leaving the keyboard open.
    passphrase.mock_single_click(PointerEventButton::Left);
    set_keyboard(170.0);
    assert!(passphrase.absolute_position().y >= 24.0);
    assert!(bottom(&passphrase) <= 170.0);
    assert!(bottom(&pair) > 170.0);
    ui.window().dispatch_event(WindowEvent::PointerScrolled {
        position: LogicalPosition::new(206.0, 90.0),
        delta_x: 0.0,
        delta_y: -300.0,
    });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(400));
    slint::platform::update_timers_and_animations();
    assert!(bottom(&pair) <= 170.0);

    set_keyboard(915.0);
    assert_eq!(bottom(&pair), pair_bottom);
}

#[test]
fn android_host_forms_stay_above_the_keyboard() {
    use slint::{LogicalPosition, LogicalSize};
    use std::time::Duration;

    i_slint_backend_testing::init_no_event_loop();
    let ui = AppWindow::new().unwrap();
    ui.set_is_android(true);
    ui.set_starting(false);
    ui.show().unwrap();
    ui.window().set_size(LogicalSize::new(412.0, 915.0));

    for (edit_host, id) in [(false, "AppWindow::add-address"), (true, "AppWindow::host-address")] {
        ui.set_add_visible(!edit_host);
        ui.set_host_edit_visible(edit_host);
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(20));
        slint::platform::update_timers_and_animations();
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(400));
        slint::platform::update_timers_and_animations();
        let address = ElementHandle::find_by_element_id(&ui, id).next().unwrap();
        let bottom = || address.absolute_position().y + address.size().height;
        assert!(bottom() > 590.0);
        ui.window().set_virtual_keyboard(
            LogicalPosition::new(0.0, 590.0),
            LogicalSize::new(412.0, 325.0),
            i_slint_core::InternalToken,
        );
        assert!(bottom() < 590.0);
        ui.window().set_virtual_keyboard(
            LogicalPosition::default(),
            LogicalSize::default(),
            i_slint_core::InternalToken,
        );
        assert!(bottom() > 590.0);
    }
}

#[test]
fn host_editor_saves_a_named_connection_on_the_existing_card() {
    use slint::{LogicalSize, ModelRc, VecModel};
    use std::{cell::RefCell, rc::Rc};

    i_slint_backend_testing::init_no_event_loop();
    let ui = AppWindow::new().unwrap();
    ui.set_is_android(true);
    ui.set_starting(false);
    ui.window().set_size(LogicalSize::new(412.0, 915.0));
    ui.show().unwrap();
    ui.set_host_edit_connections(ModelRc::new(VecModel::from(vec![
        "Home · 192.168.1.10:47989 (last used)".into(),
    ])));
    ui.set_host_edit_visible(true);
    ui.set_host_edit_name("Haven".into());
    ui.set_host_edit_address("haven.example.net".into());
    ui.set_host_edit_connection_name("Public Wi-Fi".into());
    for elapsed in [20, 400] {
        i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(elapsed));
        slint::platform::update_timers_and_animations();
    }

    row(&ui, "Home · 192.168.1.10:47989 (last used)", true);
    row(&ui, "Add connection", true);
    row(&ui, "Connection name (optional)", true);
    let saved = Rc::new(RefCell::new(None));
    let result = saved.clone();
    ui.on_save_host_edit(move |name, address, label| {
        result.replace(Some((name.to_string(), address.to_string(), label.to_string())));
    });
    ElementHandle::find_by_accessible_label(&ui, "Save host")
        .next()
        .unwrap()
        .mock_single_click(slint::platform::PointerEventButton::Left);
    assert_eq!(
        saved.borrow().as_ref().unwrap(),
        &("Haven".into(), "haven.example.net".into(), "Public Wi-Fi".into())
    );
}

#[test]
fn holding_an_offline_host_offers_edit_and_confirmed_delete() {
    use hestia_app::HostCard;
    use slint::platform::{PointerEventButton, WindowEvent};
    use slint::{LogicalPosition, LogicalSize, ModelRc, VecModel};
    use std::{cell::Cell, rc::Rc, time::Duration};

    i_slint_backend_testing::init_no_event_loop();
    let ui = AppWindow::new().unwrap();
    ui.set_is_android(true);
    ui.set_starting(false);
    ui.window().set_size(LogicalSize::new(412.0, 915.0));
    ui.set_hosts(ModelRc::new(VecModel::from(vec![HostCard {
        id: "offline".into(),
        name: "Offline PC".into(),
        address: "192.168.1.111:47989".into(),
        ..Default::default()
    }])));
    ui.show().unwrap();

    let opened = Rc::new(Cell::new(false));
    let result = opened.clone();
    ui.on_open_host(move |_| result.set(true));
    let deleted = Rc::new(Cell::new(false));
    let result = deleted.clone();
    ui.on_delete_host(move |id| result.set(id == "offline"));
    let edited = Rc::new(Cell::new(false));
    let result = edited.clone();
    let weak = ui.as_weak();
    ui.on_edit_host(move |id| {
        result.set(id == "offline");
        let ui = weak.upgrade().unwrap();
        ui.set_host_edit_name("Offline PC".into());
        ui.set_host_edit_address("192.168.1.111:47989".into());
        ui.set_host_edit_visible(true);
    });

    let advance = |ms| {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(ms));
        slint::platform::update_timers_and_animations();
    };
    let animation_finished = || {
        advance(20);
        advance(400);
    };
    animation_finished();
    let card = ElementHandle::find_by_accessible_label(&ui, "Offline PC")
        .next()
        .unwrap();
    let origin = card.absolute_position();
    let size = card.size();
    let position = LogicalPosition::new(origin.x + size.width / 2.0, origin.y + size.height / 2.0);
    let button = PointerEventButton::Left;
    ui.window()
        .dispatch_event(WindowEvent::PointerPressed { position, button });
    advance(150);
    advance(550);
    ui.window()
        .dispatch_event(WindowEvent::PointerReleased { position, button });
    animation_finished();

    assert!(!opened.get());
    row(&ui, "Edit host and connections", true);
    let press_delete = || {
        ElementHandle::find_by_accessible_label(&ui, "Delete")
            .next()
            .unwrap()
            .mock_single_click(button);
    };
    press_delete();
    assert!(!deleted.get());
    animation_finished();
    press_delete();
    assert!(deleted.get());

    ElementHandle::find_by_accessible_label(&ui, "Options for Offline PC")
        .next()
        .unwrap()
        .mock_single_click(button);
    animation_finished();
    ElementHandle::find_by_accessible_label(&ui, "Edit host and connections")
        .next()
        .unwrap()
        .mock_single_click(button);
    assert!(edited.get());
    assert!(!opened.get());
    animation_finished();
    row(&ui, "Name", true);
    row(&ui, "Add connection", true);
}

#[test]
fn settings_follow_the_decoder_and_platform() {
    i_slint_backend_testing::init_no_event_loop();
    let ui = AppWindow::new().unwrap();
    ui.set_starting(false);
    ui.set_screen(3);
    ui.show().unwrap();
    // Slint excludes clipped controls from accessibility queries.
    ui.window().set_size(slint::LogicalSize::new(1180.0, 3600.0));
    row(&ui, "Orientation", false);
    row(&ui, "Direct video", false);
    row(&ui, "Zero-copy video", false);
    row(&ui, "GPU colour conversion", true);
    row(&ui, "Allow tearing", true);
    row(&ui, "Follow the game's rhythm (beta)", true);
    row(&ui, "HDR10 game tone mapping", true);
    row(&ui, "HDR10+", false);
    row(&ui, "Gamescope session", true);

    ui.set_is_android(true);
    row(&ui, "Orientation", true);
    row(&ui, "Direct video", true);
    row(&ui, "Zero-copy video", true);
    row(&ui, "GPU colour conversion", false);
    row(&ui, "Allow tearing", false);
    row(&ui, "Follow the game's rhythm (beta)", false);
    row(&ui, "Gamescope session", true);

    // The model picker must update the property read by the settings form.
    for android in [false, true] {
        ui.set_is_android(android);
        ui.set_desktop_gamepads(!android);
        row(&ui, "Use this device's motion sensors", android);
        for (label, expected) in [("DualShock 4", 5), ("Xbox 360", 2), ("Automatic", 0)] {
            for selected in ["Virtual controller", label] {
                // The open list comes after the page, where other rows can
                // show the same value.
                ElementHandle::find_by_accessible_label(&ui, selected)
                    .last()
                    .unwrap_or_else(|| panic!("missing {selected}"))
                    .mock_single_click(slint::platform::PointerEventButton::Left);
                i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(400));
                slint::platform::update_timers_and_animations();
            }
            assert_eq!(ui.get_cfg_controller_model(), expected);
        }
    }

    ui.set_cfg_codec(4); // PyroWave uses a Vulkan decoder with planar output.
    row(&ui, "Direct video", false);
    row(&ui, "Zero-copy video", false);
    row(&ui, "GPU colour conversion", true);

    ui.set_cfg_hardware_decoding(false);
    row(&ui, "GPU colour conversion", false);
    ui.set_is_android(false);
    row(&ui, "GPU colour conversion", true); // Also used by Linux software decode.
}

#[test]
fn hdr_switches_share_one_selection_and_leave_audio_independent() {
    use slint::platform::PointerEventButton;
    use std::time::Duration;

    i_slint_backend_testing::init_no_event_loop();
    let ui = AppWindow::new().unwrap();
    ui.set_starting(false);
    ui.set_is_android(true);
    ui.set_screen(3);
    ui.show().unwrap();
    ui.window().set_size(slint::LogicalSize::new(1180.0, 3400.0));
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(400));
    slint::platform::update_timers_and_animations();
    ui.set_cfg_audio(1);

    let control = |label| ElementHandle::find_by_accessible_label(&ui, label).next().unwrap();
    let check = |range| {
        assert_eq!(ui.get_cfg_video_range(), range);
        assert_eq!(control("HDR").accessible_checked(), Some(range == 1));
        assert_eq!(control("HDR10+").accessible_checked(), Some(range == 2));
        assert_eq!(ui.get_cfg_audio(), 1);
    };
    check(0);
    let mapping = control("HDR10 game tone mapping");
    assert_eq!(mapping.accessible_checked(), Some(true));
    // It stays usable whatever is set here: a host's profile can use HDR.
    for (range, mapped) in [(0, false), (2, true), (3, false), (1, true)] {
        ui.set_cfg_video_range(range);
        assert_eq!(mapping.accessible_enabled(), Some(true), "range {range}");
        mapping.mock_single_click(PointerEventButton::Left);
        assert_eq!(ui.get_cfg_hdr_game_mapping(), mapped, "range {range}");
    }
    mapping.mock_single_click(PointerEventButton::Left);
    ui.set_cfg_video_range(0);
    check(0);
    for (switch, range) in [
        ("HDR", 1),
        ("HDR10+", 2),
        ("HDR", 1),
        ("HDR", 0),
        ("HDR10+", 2),
        ("HDR10+", 0),
    ] {
        control(switch).mock_single_click(PointerEventButton::Left);
        check(range);
        assert_eq!(mapping.accessible_checked(), Some(false));
    }
}

#[test]
fn linux_reaches_game_tone_mapping_between_hdr_and_speakers() {
    use slint::platform::{Key, WindowEvent};
    use std::time::Duration;

    i_slint_backend_testing::init_no_event_loop();
    let ui = AppWindow::new().unwrap();
    ui.set_starting(false);
    ui.set_screen(3);
    ui.show().unwrap();
    ui.window().set_size(slint::LogicalSize::new(1180.0, 3200.0));
    ui.window().dispatch_event(WindowEvent::WindowActiveChanged(true));
    let settle = || {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(400));
        slint::platform::update_timers_and_animations();
    };
    let press = |key: Key| {
        ui.window().dispatch_event(WindowEvent::KeyPressed { text: key.into() });
        ui.window()
            .dispatch_event(WindowEvent::KeyReleased { text: key.into() });
        settle();
    };
    settle();
    press(Key::DownArrow);
    // To Decoding, then up into High Definition Media from below.
    for _ in 0..3 {
        press(Key::PageDown);
    }
    press(Key::UpArrow);
    press(Key::RightArrow);
    assert_eq!(ui.get_cfg_audio(), 1, "Speakers");
    press(Key::UpArrow);
    press(Key::Return);
    assert!(!ui.get_cfg_hdr_game_mapping(), "HDR10 game tone mapping");
    press(Key::Return);
    assert!(ui.get_cfg_hdr_game_mapping());
    press(Key::UpArrow);
    press(Key::Return);
    assert_eq!(ui.get_cfg_video_range(), 1, "HDR");
    // And down again.
    press(Key::DownArrow);
    press(Key::Return);
    assert!(!ui.get_cfg_hdr_game_mapping());
    press(Key::DownArrow);
    press(Key::LeftArrow);
    assert_eq!(ui.get_cfg_audio(), 0, "Speakers");
}

#[test]
fn failed_save_keeps_the_decoder_edit_and_allows_retry() {
    use slint::platform::PointerEventButton;
    use std::{cell::Cell, rc::Rc, time::Duration};

    i_slint_backend_testing::init_no_event_loop();
    let ui = AppWindow::new().unwrap();
    ui.set_starting(false);
    ui.show().unwrap();
    ui.window().set_size(slint::LogicalSize::new(1100.0, 2200.0));
    ui.set_screen(3);

    let attempts = Rc::new(Cell::new(0));
    let calls = attempts.clone();
    let window = ui.as_weak();
    ui.on_save_settings(move || {
        assert!(!window.unwrap().get_cfg_hardware_decoding());
        calls.set(calls.get() + 1);
        if calls.get() == 1 {
            "Could not save device settings".into()
        } else {
            "".into()
        }
    });
    let settle = || {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(400));
        slint::platform::update_timers_and_animations();
    };
    let tap = |label: &str| {
        ElementHandle::find_by_accessible_label(&ui, label)
            .next()
            .unwrap_or_else(|| panic!("missing {label}"))
            .mock_single_click(PointerEventButton::Left);
        settle();
    };
    settle();
    tap("Hardware decoding");
    assert!(!ui.get_cfg_hardware_decoding());
    tap("Save");
    assert_eq!(ui.get_screen(), 3);
    assert!(!ui.get_cfg_hardware_decoding());
    tap("Save");
    assert_eq!(attempts.get(), 2);
    assert_eq!(ui.get_screen(), 0);
}

#[test]
fn host_settings_expose_profiles_even_before_the_first_is_created() {
    use slint::platform::PointerEventButton;
    use slint::{LogicalSize, ModelRc, SharedString, VecModel};
    use std::time::Duration;

    i_slint_backend_testing::init_no_event_loop();
    let ui = AppWindow::new().unwrap();
    ui.set_starting(false);
    ui.show().unwrap();
    ui.window().set_size(LogicalSize::new(412.0, 915.0));
    ui.set_is_android(true);
    ui.set_screen(1);
    ui.set_cfg_host_name("Desktop".into());
    ui.set_apps_profile_options(ModelRc::new(VecModel::from(vec![SharedString::from("Host defaults")])));
    let settle = || {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(400));
        slint::platform::update_timers_and_animations();
    };
    settle();
    let manage = ElementHandle::find_by_accessible_label(&ui, "Manage profiles")
        .next()
        .unwrap();
    manage.mock_single_click(PointerEventButton::Left);
    settle();
    assert_eq!(ui.get_screen(), 3);
    let host_defaults = ElementHandle::find_by_accessible_label(&ui, "Host defaults")
        .next()
        .unwrap();
    assert!(host_defaults.absolute_position().y < 400.0);
    row(&ui, "Delete", false);
}

#[test]
fn android_toast_respects_bottom_inset_and_keyboard() {
    use i_slint_core::{lengths::LogicalEdges, window::WindowInner};
    use slint::{LogicalPosition, LogicalSize};
    use std::time::Duration;

    i_slint_backend_testing::init_no_event_loop();
    let ui = AppWindow::new().unwrap();
    ui.set_is_android(true);
    ui.set_starting(false);
    ui.show().unwrap();
    ui.window().set_size(LogicalSize::new(412.0, 915.0));
    ui.set_screen(3);
    WindowInner::from_pub(ui.window()).set_window_item_safe_area(LogicalEdges {
        bottom: 56.0,
        ..Default::default()
    });
    ui.set_toast("Settings saved".into());
    let settle = || {
        for millis in [20, 400] {
            i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(millis));
            slint::platform::update_timers_and_animations();
        }
    };
    settle();
    let toast = ElementHandle::find_by_element_id(&ui, "AppWindow::toast-box")
        .next()
        .unwrap();
    let bottom = || toast.absolute_position().y + toast.size().height;
    assert!(bottom() <= 915.0 - 56.0 - 48.0);
    ui.window().set_virtual_keyboard(
        LogicalPosition::new(0.0, 595.0),
        LogicalSize::new(412.0, 320.0),
        i_slint_core::InternalToken,
    );
    settle();
    assert!(bottom() <= 595.0 - 48.0);
}

#[test]
fn appearance_previews_and_only_persists_on_save() {
    use slint::platform::{Key, PointerEventButton, WindowEvent};
    use std::{cell::Cell, rc::Rc, time::Duration};

    i_slint_backend_testing::init_no_event_loop();
    let ui = AppWindow::new().unwrap();
    ui.set_starting(false);
    ui.show().unwrap();
    ui.window().set_size(slint::LogicalSize::new(1180.0, 900.0));

    let saved = Rc::new(Cell::new(None));
    let saved_from_ui = saved.clone();
    ui.on_save_theme(move |index, _, _| {
        saved_from_ui.set(Some(index));
        index
    });
    let settle = || {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(400));
        slint::platform::update_timers_and_animations();
    };
    let tap = |label: &str| {
        ElementHandle::find_by_accessible_label(&ui, label)
            .next()
            .unwrap_or_else(|| panic!("missing {label}"))
            .mock_single_click(PointerEventButton::Left);
        settle();
    };

    ui.set_screen(3);
    settle();
    for (index, label) in [
        "Daylight (light)",
        "Midnight",
        "Electric",
        "Frosted Glass",
        "Blue",
        "Dark Rainbow",
    ]
    .into_iter()
    .enumerate()
    {
        tap("Theme");
        tap(label);
        assert_eq!(ui.global::<Theme>().get_selection(), index as i32 + 1);
        assert_eq!(ui.global::<Theme>().get_electric_effects(), label == "Electric");
        assert_eq!(ui.global::<Theme>().get_frost_effects(), label == "Frosted Glass");
        assert_eq!(ui.global::<Theme>().get_rainbow_effects(), label == "Dark Rainbow");
    }
    assert_eq!(saved.get(), None);
    tap("Back");
    assert_eq!(ui.global::<Theme>().get_selection(), 0);
    assert_eq!(ui.get_saved_theme(), 0);

    ui.set_screen(3);
    settle();
    for key in [Key::DownArrow, Key::RightArrow, Key::UpArrow, Key::Return] {
        ui.window().dispatch_event(WindowEvent::KeyPressed { text: key.into() });
        ui.window()
            .dispatch_event(WindowEvent::KeyReleased { text: key.into() });
        settle();
    }
    assert_eq!(saved.get(), Some(1));
    assert_eq!(ui.get_saved_theme(), 1);
    assert_eq!(ui.global::<Theme>().get_selection(), 1);

    ui.set_screen(1);
    settle();
    tap("Host settings");
    tap("Theme");
    tap("Frosted Glass");
    tap("Save");
    assert_eq!(ui.get_screen(), 1);
    assert_eq!(ui.get_saved_theme(), 4);
    assert_eq!(ui.global::<Theme>().get_selection(), 4);
}

#[test]
fn theme_picker_imports_and_loading_screen_is_previewed_before_saving() {
    use slint::platform::PointerEventButton;
    use slint::{Model, ModelRc, SharedString, VecModel};
    use std::{cell::Cell, rc::Rc, time::Duration};

    i_slint_backend_testing::init_no_event_loop();
    let ui = AppWindow::new().unwrap();
    ui.set_starting(false);
    ui.show().unwrap();
    ui.window().set_size(slint::LogicalSize::new(432.0, 880.0));
    let mut menu: Vec<SharedString> = ui.get_theme_names().iter().collect();
    menu.push("Load Theme Pack from File".into());
    ui.set_theme_menu(ModelRc::new(VecModel::from(menu)));
    let import = Rc::new(Cell::new(None));
    let called = import.clone();
    ui.on_import_theme(move |session| called.set(Some(session)));
    ui.on_save_theme(|index, _, _| index);
    let settle = || {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(400));
        slint::platform::update_timers_and_animations();
    };
    let tap = |label: &str| {
        ElementHandle::find_by_accessible_label(&ui, label)
            .next()
            .unwrap_or_else(|| panic!("missing {label}"))
            .mock_single_click(PointerEventButton::Left);
        settle();
    };
    ui.set_screen(3);
    settle();
    tap("Theme");
    tap("Load Theme Pack from File");
    assert_eq!(import.get(), Some(ui.get_appearance_session()));
    assert_eq!(ui.get_saved_theme(), 0);

    tap("Animation");
    tap("Pulse");
    tap("Preview loading screen");
    assert_eq!(ui.get_saved_launch_style(), 0);
    tap("Cancel launch");
    tap("Back");
    assert_eq!(ui.get_saved_launch_style(), 0);

    ui.set_screen(3);
    settle();
    tap("Animation");
    tap("Orbit");
    tap("Save");
    assert_eq!(ui.get_saved_launch_style(), 2);
}

#[test]
fn stream_menu_distinguishes_touch_from_window_controls() {
    i_slint_backend_testing::init_no_event_loop();
    let ui = AppWindow::new().unwrap();
    ui.set_starting(false);
    ui.set_screen(4);
    ui.set_stream_menu_open(true);
    ui.show().unwrap();
    for android in [false, true] {
        ui.set_is_android(android);
        ui.set_stream_pointer_capture_available(!android);
        row(&ui, "Full screen", !android);
        row(&ui, "Capture mouse", !android);
        for host_takes_it in [false, true] {
            ui.set_stream_microphone_available(host_takes_it);
            row(&ui, "Microphone", host_takes_it);
        }
        for touch in [false, true] {
            ui.set_has_touch_input(touch);
            row(&ui, "Touch", touch);
            row(&ui, "On-screen controller", touch);
            row(&ui, "Zoom", touch);
            row(&ui, "Picture", true);
        }
    }
}

#[test]
fn remote_skips_absent_clipboard_and_touch_rows() {
    use slint::platform::{Key, WindowEvent};
    use std::{cell::Cell, rc::Rc, time::Duration};

    i_slint_backend_testing::init_no_event_loop();
    for (android, microphone) in [(false, false), (true, false), (true, true)] {
        let ui = AppWindow::new().unwrap();
        ui.set_is_android(android);
        ui.set_stream_pointer_capture_available(!android);
        ui.set_stream_microphone_available(microphone);
        ui.set_starting(false);
        ui.set_screen(4);
        ui.show().unwrap();
        ui.set_stream_menu_open(true);
        let selected = Rc::new(Cell::new(""));
        let result = selected.clone();
        ui.on_stream_toggle_mouse_capture(move || result.set("mouse"));
        let result = selected.clone();
        ui.on_stream_toggle_microphone(move || result.set("microphone"));
        let result = selected.clone();
        ui.on_stream_cycle_scale(move || result.set("picture"));

        // Disconnect, keyboard, then the first available input or picture action.
        for key in [Key::DownArrow, Key::DownArrow, Key::DownArrow, Key::Return] {
            i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(400));
            slint::platform::update_timers_and_animations();
            ui.window().dispatch_event(WindowEvent::KeyPressed { text: key.into() });
            ui.window()
                .dispatch_event(WindowEvent::KeyReleased { text: key.into() });
        }
        let expected = match (android, microphone) {
            (false, _) => "mouse",
            (true, true) => "microphone",
            (true, false) => "picture",
        };
        assert_eq!(selected.get(), expected);
        ui.hide().unwrap();
    }
}

#[test]
fn controller_shortcuts_work_without_a_keyboard_and_follow_pointer_support() {
    use slint::platform::PointerEventButton;
    use std::{cell::Cell, rc::Rc, time::Duration};

    i_slint_backend_testing::init_no_event_loop();
    let ui = AppWindow::new().unwrap();
    ui.set_starting(false);
    ui.set_screen(3);
    ui.set_is_android(true);
    ui.show().unwrap();
    ui.window().set_size(slint::LogicalSize::new(1180.0, 5000.0));
    let recording = Rc::new(Cell::new(-1));
    let result = recording.clone();
    ui.on_settings_record_gamepad(move |which| result.set(which));
    let cleared = Rc::new(Cell::new(-1));
    let result = cleared.clone();
    ui.on_settings_clear_gamepad(move |which| result.set(which));
    let settle = || {
        for ms in [20, 400] {
            i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(ms));
            slint::platform::update_timers_and_animations();
        }
    };
    let tap = |label| {
        ElementHandle::find_by_accessible_label(&ui, label)
            .next()
            .unwrap_or_else(|| panic!("missing {label}"))
            .mock_single_click(PointerEventButton::Left);
        settle();
    };
    settle();
    row(&ui, "Toggle mouse capture", false);
    tap("Disconnect");
    assert_eq!(recording.get(), 0);
    tap("Cancel");
    assert_eq!(recording.get(), -1);
    tap("Toggle statistics");
    assert_eq!(recording.get(), 1);
    tap("Cancel");
    tap("Toggle controller mouse");
    assert_eq!(recording.get(), 2);
    tap("Cancel");
    tap("Open the stream menu");
    assert_eq!(recording.get(), 3);
    ui.set_gamepad_recording(-1);
    ui.set_cfg_gamepad_shortcuts(
        Rc::new(slint::VecModel::from(vec![
            "".into(),
            "Back+X".into(),
            "".into(),
            "".into(),
            "".into(),
        ]))
        .into(),
    );
    settle();
    tap("Toggle statistics");
    tap("Disable shortcut");
    assert_eq!(cleared.get(), 1);
    ui.set_is_android(false);
    ui.set_stream_pointer_capture_available(true);
    settle();
    tap("Toggle mouse capture");
    assert_eq!(recording.get(), 4);
    ui.set_screen(0);
    settle();
    assert_eq!(recording.get(), -1);
}

#[test]
fn controller_tester_is_available_only_on_supported_platforms_and_independent_of_debug() {
    use slint::{LogicalSize, platform::PointerEventButton};
    use std::time::Duration;

    i_slint_backend_testing::init_no_event_loop();
    let ui = AppWindow::new().unwrap();
    ui.set_starting(false);
    ui.show().unwrap();
    let settle = || {
        for ms in [20, 400] {
            i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(ms));
            slint::platform::update_timers_and_animations();
        }
    };
    ui.window().set_size(LogicalSize::new(360.0, 780.0));
    settle();
    row(&ui, "Controller tester", false);
    ui.set_is_android(true);
    settle();
    ElementHandle::find_by_accessible_label(&ui, "Controller tester")
        .next()
        .expect("gamepad button on a small phone")
        .mock_single_click(PointerEventButton::Left);
    settle();
    assert!(ui.get_controller_tester());
    assert_eq!(ui.get_screen(), 0);
    ui.set_controller_tester(false);
    settle();

    ui.set_is_android(false);
    ui.set_screen(3);
    ui.window().set_size(LogicalSize::new(1180.0, 8000.0));
    settle();
    row(&ui, "Controller tester", false);
    row(&ui, "Controller deadzones", false);
    row(&ui, "Controller source", false);
    ui.set_is_android(true);
    settle();
    row(&ui, "Controller source", false);
    ui.set_is_android(false);
    ui.set_desktop_gamepads(true);
    for debug in [false, true, false] {
        ui.set_debug_options(debug);
        settle();
        row(&ui, "Hide debug options", debug);
        row(&ui, "Controller deadzones", true);
        assert_eq!(
            ElementHandle::find_by_accessible_label(&ui, "Controller tester")
                .filter(|item| item.accessible_role() == Some(i_slint_backend_testing::AccessibleRole::Button))
                .count(),
            1
        );
    }
}

#[test]
fn android_motion_sensors_can_be_lent_with_a_gamepad() {
    use slint::platform::{Key, WindowEvent};
    use std::time::Duration;

    i_slint_backend_testing::init_no_event_loop();
    let ui = AppWindow::new().unwrap();
    ui.set_starting(false);
    ui.set_is_android(true);
    ui.set_screen(3);
    ui.show().unwrap();
    ui.window().set_size(slint::LogicalSize::new(1180.0, 760.0));
    ui.window().dispatch_event(WindowEvent::WindowActiveChanged(true));
    let press = |key: Key| {
        ui.window().dispatch_event(WindowEvent::KeyPressed { text: key.into() });
        ui.window()
            .dispatch_event(WindowEvent::KeyReleased { text: key.into() });
        for ms in [32, 400] {
            i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(ms));
            slint::platform::update_timers_and_animations();
        }
    };
    press(Key::DownArrow);
    // To Diagnostics, whose first row follows this one.
    for _ in 0..10 {
        press(Key::PageDown);
    }
    press(Key::UpArrow);
    press(Key::Return);
    assert!(ui.get_cfg_device_motion());
    // Above it is the rumble switch, then the virtual controller, then back.
    assert!(ui.get_cfg_controller_rumble());
    press(Key::UpArrow);
    press(Key::Return);
    assert!(!ui.get_cfg_controller_rumble());
    press(Key::UpArrow);
    press(Key::RightArrow);
    assert_eq!(ui.get_cfg_controller_model(), 1);
    press(Key::DownArrow);
    press(Key::DownArrow);
    press(Key::Return);
    assert!(!ui.get_cfg_device_motion());
}

#[test]
fn linux_controller_source_can_be_changed_with_a_gamepad_and_saved() {
    use hestia_core::settings::GamepadSource;
    use slint::platform::{Key, PointerEventButton, WindowEvent};
    use std::{cell::Cell, rc::Rc, time::Duration};

    i_slint_backend_testing::init_no_event_loop();
    let ui = AppWindow::new().unwrap();
    ui.set_starting(false);
    ui.set_desktop_gamepads(true);
    ui.set_cfg_physical_keyboard(true);
    ui.set_stream_pointer_capture_available(true);
    ui.set_screen(3);
    ui.show().unwrap();
    ui.window().set_size(slint::LogicalSize::new(1180.0, 760.0));
    ui.window().dispatch_event(WindowEvent::WindowActiveChanged(true));
    let settle = || {
        for ms in [32, 400] {
            i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(ms));
            slint::platform::update_timers_and_animations();
        }
    };
    let press = |key: Key| {
        ui.window().dispatch_event(WindowEvent::KeyPressed { text: key.into() });
        ui.window()
            .dispatch_event(WindowEvent::KeyReleased { text: key.into() });
        settle();
    };
    let saved = Rc::new(Cell::new(None));
    let result = saved.clone();
    let weak = ui.as_weak();
    ui.on_save_settings(move || {
        result.set(Some(weak.unwrap().get_cfg_gamepad_source()));
        "".into()
    });
    settle();
    assert_eq!(ui.get_cfg_gamepad_source(), GamepadSource::Direct.index());
    press(Key::DownArrow);
    // Jump to Controllers, then move past the tester, the deadzones, the
    // virtual controller and the rumble switch.
    for _ in 0..10 {
        press(Key::PageDown);
    }
    for _ in 0..4 {
        press(Key::DownArrow);
    }
    row(&ui, "Controller source", true);
    press(Key::Return);
    for name in ["Direct", "Auto", "Steam Input", "All"] {
        row(&ui, name, true);
    }
    press(Key::DownArrow);
    press(Key::Return);
    assert_eq!(ui.get_cfg_gamepad_source(), GamepadSource::Auto.index());
    press(Key::RightArrow);
    assert_eq!(ui.get_cfg_gamepad_source(), GamepadSource::Steam.index());
    press(Key::DownArrow);
    press(Key::UpArrow);
    press(Key::RightArrow);
    assert_eq!(ui.get_cfg_gamepad_source(), GamepadSource::All.index());
    assert_eq!(saved.get(), None);
    ElementHandle::find_by_accessible_label(&ui, "Save")
        .next()
        .unwrap()
        .mock_single_click(PointerEventButton::Left);
    settle();
    assert_eq!(saved.get(), Some(GamepadSource::All.index()));
}

#[test]
fn system_keys_follow_the_keyboard_shortcuts_on_the_desktop_only() {
    use slint::platform::{Key, WindowEvent};
    use std::time::Duration;

    i_slint_backend_testing::init_no_event_loop();
    let ui = AppWindow::new().unwrap();
    ui.set_starting(false);
    ui.set_cfg_physical_keyboard(true);
    ui.set_screen(3);
    ui.show().unwrap();
    ui.window().set_size(slint::LogicalSize::new(1180.0, 6000.0));
    ui.window().dispatch_event(WindowEvent::WindowActiveChanged(true));
    let press = |key: Key| {
        ui.window().dispatch_event(WindowEvent::KeyPressed { text: key.into() });
        ui.window()
            .dispatch_event(WindowEvent::KeyReleased { text: key.into() });
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(400));
        slint::platform::update_timers_and_animations();
    };
    row(&ui, "Open the stream menu", true);
    row(&ui, "Send system keys to the host", true);
    assert!(ui.get_cfg_system_keys());

    // To Keyboard shortcuts, then past its four fields.
    press(Key::DownArrow);
    for _ in 0..8 {
        press(Key::PageDown);
    }
    for _ in 0..4 {
        press(Key::DownArrow);
    }
    press(Key::Return);
    assert!(!ui.get_cfg_system_keys());
    // The controller shortcuts are next, by arrow and by page.
    press(Key::DownArrow);
    press(Key::UpArrow);
    press(Key::Return);
    assert!(ui.get_cfg_system_keys());
    press(Key::PageDown);
    press(Key::UpArrow);
    press(Key::Return);
    assert!(!ui.get_cfg_system_keys());

    // Android's system keys cannot be handed over.
    ui.set_is_android(true);
    row(&ui, "Open the stream menu", true);
    row(&ui, "Send system keys to the host", false);
}

#[test]
fn the_microphone_is_off_until_turned_on_and_reachable_with_a_gamepad() {
    use slint::platform::{Key, WindowEvent};
    use std::time::Duration;

    i_slint_backend_testing::init_no_event_loop();
    let ui = AppWindow::new().unwrap();
    ui.set_starting(false);
    ui.set_screen(3);
    ui.show().unwrap();
    ui.window().set_size(slint::LogicalSize::new(1180.0, 760.0));
    ui.window().dispatch_event(WindowEvent::WindowActiveChanged(true));
    let settle = || {
        for ms in [32, 400] {
            i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(ms));
            slint::platform::update_timers_and_animations();
        }
    };
    let press = |key: Key| {
        ui.window().dispatch_event(WindowEvent::KeyPressed { text: key.into() });
        ui.window()
            .dispatch_event(WindowEvent::KeyReleased { text: key.into() });
        settle();
    };
    settle();
    assert!(!ui.get_cfg_microphone());
    press(Key::DownArrow);
    // Jump to Host options, which starts with the host's own audio.
    for _ in 0..6 {
        press(Key::PageDown);
    }
    press(Key::DownArrow);
    row(&ui, "Send this device's microphone", true);
    press(Key::Return);
    assert!(ui.get_cfg_microphone());
    assert!(!ui.get_cfg_host_audio());
    // Between the rows it was put between, in both directions.
    press(Key::DownArrow);
    press(Key::RightArrow);
    assert_eq!(ui.get_cfg_media_encryption(), 1);
    press(Key::UpArrow);
    press(Key::Return);
    assert!(!ui.get_cfg_microphone());
    press(Key::UpArrow);
    press(Key::Return);
    assert!(ui.get_cfg_host_audio());
}

#[test]
fn a_remote_reaches_the_streaming_protocol_between_its_neighbours() {
    use slint::platform::{Key, WindowEvent};
    use std::time::Duration;

    i_slint_backend_testing::init_no_event_loop();
    // What comes after it: a keyboard's shortcuts, or a controller's.
    for (android, keyboard, host) in [
        (false, true, ""),
        (false, false, "Desktop"),
        (true, false, ""),
        (true, true, "Desktop"),
    ] {
        let ui = AppWindow::new().unwrap();
        ui.set_starting(false);
        ui.set_is_android(android);
        ui.set_cfg_physical_keyboard(keyboard);
        ui.set_cfg_host_name(host.into());
        ui.set_screen(3);
        ui.show().unwrap();
        ui.window().set_size(slint::LogicalSize::new(960.0, 540.0));
        ui.window().dispatch_event(WindowEvent::WindowActiveChanged(true));
        let press = |keys: &[Key]| {
            for key in keys.iter().copied() {
                ui.window().dispatch_event(WindowEvent::KeyPressed { text: key.into() });
                ui.window()
                    .dispatch_event(WindowEvent::KeyReleased { text: key.into() });
                for ms in [32, 400] {
                    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(ms));
                    slint::platform::update_timers_and_animations();
                }
            }
        };
        // The arrows change its value only where it has the focus.
        let focused = |expected: bool, at: &str| {
            assert_eq!(ui.get_cfg_streaming_protocol(), 0);
            press(&[Key::RightArrow]);
            let changed = ui.get_cfg_streaming_protocol() == 1;
            press(&[Key::LeftArrow]);
            assert_eq!(changed, expected, "{at}, Android {android}, keyboard {keyboard}");
        };

        press(&[Key::DownArrow]);
        // Host options, then Network. A host's page starts with its profiles.
        let sections = if host.is_empty() { 7 } else { 8 };
        press(&vec![Key::PageDown; sections - 1]);
        focused(false, "Host options");
        press(&[Key::Return]);
        assert!(ui.get_cfg_host_audio());
        press(&[Key::PageDown]);
        focused(true, "a page down from Host options");
        row(&ui, "Streaming protocol (all hosts)", true);

        // Up to the switch before it, and back.
        press(&[Key::UpArrow, Key::Return]);
        assert!(!ui.get_cfg_optimize());
        press(&[Key::DownArrow]);
        focused(true, "down from the row above");
        // Down to the shortcuts, and back by arrow and by page.
        press(&[Key::DownArrow]);
        focused(false, "the row below");
        press(&[Key::UpArrow]);
        focused(true, "up from the row below");
        press(&[Key::PageDown]);
        focused(false, "the section below");
        press(&[Key::PageUp]);
        focused(true, "a page up from the section below");
        press(&[Key::PageUp, Key::Return]);
        assert!(!ui.get_cfg_host_audio(), "a page up goes to Host options");

        // The list, with the focus on the current choice and back on the row.
        press(&[Key::PageDown, Key::Return]);
        for name in ["GameStream", "WebTransport (experimental)"] {
            row(&ui, name, true);
        }
        press(&[Key::DownArrow, Key::Return]);
        assert_eq!(ui.get_cfg_streaming_protocol(), 1);
        press(&[Key::Return, Key::UpArrow, Key::Return]);
        focused(true, "the row after its list");
        ui.hide().unwrap();
    }
}

#[test]
fn a_tap_chooses_the_streaming_protocol() {
    use slint::platform::PointerEventButton;

    i_slint_backend_testing::init_no_event_loop();
    let ui = AppWindow::new().unwrap();
    ui.set_starting(false);
    ui.set_is_android(true);
    ui.set_screen(3);
    ui.show().unwrap();
    // Slint excludes clipped controls from accessibility queries.
    ui.window().set_size(slint::LogicalSize::new(412.0, 6000.0));
    let tap = |label: &str| {
        i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(400));
        slint::platform::update_timers_and_animations();
        // The open list comes after the page.
        ElementHandle::find_by_accessible_label(&ui, label)
            .last()
            .unwrap_or_else(|| panic!("missing {label}"))
            .mock_single_click(PointerEventButton::Left);
        slint::platform::update_timers_and_animations();
    };
    assert_eq!(ui.get_cfg_streaming_protocol(), 0);
    for (choice, expected) in [("WebTransport (experimental)", 1), ("GameStream", 0)] {
        tap("Streaming protocol (all hosts)");
        tap(choice);
        assert_eq!(ui.get_cfg_streaming_protocol(), expected);
    }
}

#[test]
fn only_an_older_hermes_is_said_to_need_twice_the_data() {
    i_slint_backend_testing::init_no_event_loop();
    let ui = AppWindow::new().unwrap();
    ui.set_starting(false);
    ui.set_is_android(true);
    ui.set_cfg_streaming_protocol(1);
    ui.set_screen(3);
    ui.show().unwrap();
    ui.window().set_size(slint::LogicalSize::new(412.0, 6000.0));
    let texts = || -> Vec<String> {
        i_slint_backend_testing::ElementQuery::from_root(&ui)
            .match_predicate(|element| {
                element
                    .accessible_label()
                    .is_some_and(|text| text.contains("twice the data"))
            })
            .find_all()
            .iter()
            .map(|element| element.accessible_label().unwrap().to_string())
            .collect()
    };
    let hint = texts();
    assert_eq!(hint.len(), 1, "{hint:?}");
    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(400));
    slint::platform::update_timers_and_animations();
    ElementHandle::find_by_accessible_label(&ui, "Streaming protocol (all hosts)")
        .last()
        .unwrap()
        .mock_single_click(slint::platform::PointerEventButton::Left);
    slint::platform::update_timers_and_animations();
    let both = texts();
    assert_eq!(both.len(), 2, "{both:?}");
    assert!(both.iter().all(|text| text.contains("older Hermes")), "{both:?}");
}
