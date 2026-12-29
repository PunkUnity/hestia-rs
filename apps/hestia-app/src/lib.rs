//! Hestia's graphical client, drawn with Slint.
//!
//! This crate is the UI shell only: the screens (`ui/*.slint`), the Slint
//! side of the UI port (`slint_ui`), and the GPU video renderers that hook
//! into Slint's rendering (`gl_video` on the desktop, `gpu_render` on
//! Android). Everything else — the controller, input, system services, video
//! presentation — is `hestia-frontend`, which knows no toolkit; see
//! `docs/FRONTENDS.md` for writing another shell.

#[cfg(target_os = "android")]
mod android_pip;
#[cfg(target_os = "linux")]
mod app_menu;
mod appearance;
#[cfg(not(target_os = "android"))]
mod desktop_input;
#[cfg(not(target_os = "android"))]
mod gl_video;
#[cfg(target_os = "android")]
mod gpu_render;
#[cfg(target_os = "linux")]
mod hdr_layer;
mod menu_sounds;
mod slint_ui;
mod theme_file;
#[cfg(target_os = "linux")]
mod wl_inhibit;
#[cfg(target_os = "linux")]
mod wl_surface;

use std::path::PathBuf;
use std::sync::Arc;

use hestia_frontend::Controller;
use hestia_frontend::presentation::GpuWindow;
use slint::ComponentHandle;

slint::include_modules!();

/// The on-screen controller, untouched, for a `width`×`height` stream view
/// (the screenshot example draws it).
#[doc(hidden)]
pub fn pad_preview(width: f32, height: f32) -> Vec<PadControl> {
    hestia_frontend::pad_preview(width, height)
        .into_iter()
        .map(slint_ui::pad_control)
        .collect()
}

/// Builds the window and runs the event loop until it closes.
#[cfg(not(target_os = "android"))]
pub fn run(data_dir: PathBuf) -> Result<(), slint::PlatformError> {
    run_window(data_dir)
}

fn run_window(
    data_dir: PathBuf,
    #[cfg(target_os = "android")] app: &slint::android::AndroidApp,
) -> Result<(), slint::PlatformError> {
    // Desktop: keys by position, every finger, mouse capture (winit, below
    // Slint). Must come before the window.
    #[cfg(not(target_os = "android"))]
    desktop_input::install();
    // Wayland compositors find the window's icon and name through the
    // desktop file named after its app id (packaging/linux/hestia-rs.desktop);
    // without one, KDE shows a generic "W".
    #[cfg(target_os = "linux")]
    if let Err(e) = slint::set_xdg_app_id("hestia-rs") {
        log::debug!("window app id not set: {e}");
    }
    let ui = AppWindow::new()?;
    #[cfg(target_os = "linux")]
    if desktop_input::game_mode::active() {
        ui.window().set_fullscreen(true);
    }
    #[cfg(target_os = "android")]
    let picker = theme_file::Picker::new(app);
    #[cfg(not(target_os = "android"))]
    let picker = theme_file::Picker::new();
    appearance::install(&ui, data_dir.clone(), picker);
    menu_sounds::install(&ui);
    ui.set_is_android(cfg!(target_os = "android"));
    #[cfg(target_os = "android")]
    ui.set_has_touch_input(!matches!(
        app.config().touchscreen(),
        slint::android::android_activity::ndk::configuration::Touchscreen::NoTouch
    ));
    // The renderer that draws native pictures inside Slint's rendering.
    let gpu_window = Arc::new(GpuWindow::default());
    #[cfg(target_os = "android")]
    gpu_render::install(&ui, gpu_window.clone());
    #[cfg(not(target_os = "android"))]
    gl_video::install(&ui, gpu_window.clone());
    let controller = Controller::new(Arc::new(slint_ui::SlintUi::new(&ui)), gpu_window);
    slint_ui::wire(&ui, &controller);
    #[cfg(target_os = "android")]
    CONTROLLER.set(Arc::downgrade(&controller));
    #[cfg(target_os = "android")]
    let _pip = android_pip::install(app, &ui, &controller);
    #[cfg(not(target_os = "android"))]
    desktop_input::connect(&controller);
    #[cfg(target_os = "linux")]
    app_menu::register(data_dir.clone());
    controller.start(data_dir);
    let result = ui.run();
    #[cfg(target_os = "linux")]
    wl_inhibit::release();
    #[cfg(target_os = "linux")]
    hestia_frontend::desktop_pads::set_window_focused(false);
    #[cfg(any(target_os = "android", target_os = "linux"))]
    hestia_frontend::platform::controller_tester_active(false);
    #[cfg(target_os = "android")]
    controller.stream_disconnect();
    #[cfg(not(target_os = "android"))]
    controller.shutdown_desktop();
    result
}

// For Android's news that the app left the screen or is back. Each activity
// has a thread of its own, and a new one can start before the last has stopped.
#[cfg(target_os = "android")]
thread_local! {
    static CONTROLLER: std::cell::RefCell<std::sync::Weak<Controller>> = const { std::cell::RefCell::new(std::sync::Weak::new()) };
}

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
fn android_main(app: slint::android::AndroidApp) {
    use slint::android::android_activity::{MainEvent, PollEvent};

    // logcat as before; the capture keeps lines for stream reports.
    let logcat = android_logger::AndroidLogger::new(
        android_logger::Config::default()
            .with_max_level(log::LevelFilter::Info)
            .with_tag("hestia"),
    );
    let _ = hestia_core::logcapture::install(Box::new(logcat), log::LevelFilter::Info);
    hestia_frontend::platform::set_android_app(app.clone());
    // Reach LAN hosts over Wi-Fi even when Android prefers mobile data.
    hestia_core::nvhttp::http::set_route_hook(hestia_frontend::platform::route_for);
    // Game controllers, keyboards by position, every finger and pens reach
    // the host through the (patched) backend's hook.
    i_slint_backend_android_activity::set_input_hook(|event| {
        android_pip::blocks_input() || hestia_frontend::platform::android_input_hook(event)
    });
    i_slint_backend_android_activity::set_pre_ime_key_hook(|scan_code, source, device_id, pressed, repeat| {
        !android_pip::blocks_input()
            && hestia_frontend::platform::android_physical_key(scan_code, source, device_id, pressed, repeat)
    });
    let data_dir = app
        .internal_data_path()
        .unwrap_or_else(|| PathBuf::from("/data/local/tmp/hestia-rs"));
    let listener = |event: &PollEvent<'_>| {
        let visible = match event {
            PollEvent::Main(MainEvent::Start) => true,
            PollEvent::Main(MainEvent::Stop) => false,
            PollEvent::Main(MainEvent::InitWindow { .. }) => {
                return hestia_frontend::platform::android_window_created();
            }
            _ => return,
        };
        let controller = CONTROLLER.with_borrow(std::sync::Weak::upgrade);
        if let Some(controller) = controller {
            controller.app_visible(visible);
        }
    };
    if let Err(e) = slint::android::init_with_event_listener(app.clone(), listener) {
        log::error!("failed to initialise Slint on Android: {e}");
        return;
    }
    if let Err(e) = run_window(data_dir, &app) {
        log::error!("Hestia exited with an error: {e}");
    }
}
