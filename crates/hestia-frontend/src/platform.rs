//! System services used by the graphical client (none of them depends on
//! the UI toolkit; the shell only hands over the Android activity).

#[cfg(target_os = "android")]
mod android;
mod clipboard;
#[cfg(any(target_os = "android", test))]
mod controller_device;
#[cfg(any(target_os = "android", target_os = "linux", test))]
pub(crate) mod controller_diagnostics;
#[cfg(any(target_os = "android", test))]
mod controller_tester;
mod display;
#[cfg(any(target_os = "android", test))]
mod display_rate;
mod gamepads;
mod input;
mod keyboard;
#[cfg(target_os = "android")]
mod network;
mod radio;
mod reports;

#[cfg(target_os = "linux")]
pub use crate::desktop_pads::tester::{controller_tester_active, controller_tester_preview, controller_tester_report};
#[cfg(target_os = "android")]
pub(crate) use android::set_pointer_hidden;
#[cfg(target_os = "android")]
pub use android::{android_window_created, set_android_app, video_decoders};
#[cfg(target_os = "android")]
pub(crate) use android::{
    compressed_audio_summary, display_supports_hdr10, hdr_display_luminance, held_debug_active, stream_video_decoders,
};
/// Cursor mode off other platforms: the toolkit draws its own cursor, and
/// there is no platform pointer to hide behind the stream.
#[cfg(not(target_os = "android"))]
pub(crate) fn set_pointer_hidden(_hidden: bool) {}
pub use clipboard::{clipboard_stamp, clipboard_text, set_clipboard_text, window_in_front};
#[cfg(target_os = "android")]
pub use controller_tester::{controller_tester_active, controller_tester_preview, controller_tester_report};

pub use crate::gamepad::apply_deadzones;
#[cfg(target_os = "android")]
pub(crate) use android::hdr_display_peak_nits;
#[cfg(target_os = "android")]
pub(crate) use android::{microphone_allowed, request_microphone};
#[cfg(test)]
pub(crate) use display::TEST_SCREEN;
pub use display::{
    device_summary, hold_bandwidth_test_wifi, native_display, set_direct_video, set_stream_mode, set_window_screen,
};
pub(crate) use display::{
    display_hint_source, minimal_processing_support, native_rate_known, on_native_display_change,
    refresh_native_display, set_direct_video_scale, system_build,
};
#[cfg(target_os = "android")]
pub(crate) use display_rate::{DisplayRates, DisplayWatch, soonest_rate_for};
#[cfg(test)]
pub(crate) use gamepads::TEST_STREAMS;
pub use gamepads::controller_deadzones;
#[cfg(target_os = "android")]
pub(crate) use gamepads::release_android_gamepads;
pub(crate) use gamepads::set_controller_rumble;
#[cfg(target_os = "linux")]
pub(crate) use gamepads::streaming;
pub use gamepads::{
    gamepad_gone, gamepad_state, onscreen_gamepad, onscreen_gamepad_off, rumble, set_gamepad_sink,
    set_gamepads_streaming, set_motion_rate, set_motion_sink,
};
#[cfg(target_os = "linux")]
pub(crate) use gamepads::{gamepad_motion, gamepad_state_with_info, motion_rates};
pub(crate) use gamepads::{record_gamepad, set_controller_deadzones, set_device_motion};
#[cfg(target_os = "linux")]
pub(crate) use hestia_media::wayland_colour::video_peak_nits as hdr_display_peak_nits;
#[cfg(target_os = "android")]
pub use input::{android_input_hook, android_physical_key};
pub use input::{has_pointer_capture, set_key_sink, set_pointer_sink};
pub use keyboard::{has_physical_keyboard, has_soft_keyboard, set_ime_sink, set_keyboard_visible};
#[cfg(target_os = "android")]
pub use network::route_for;
#[cfg(target_os = "android")]
pub(crate) use network::{configure_stream_network, stream_network_metered};
pub use radio::{audio_output_name, radio_summary, radio_value, shared_band_warning, wifi_band};
pub use reports::{export_label, export_report, open_url, reports_dir};

/// Only Android has apps ask for the microphone.
#[cfg(not(target_os = "android"))]
pub(crate) fn microphone_allowed() -> bool {
    true
}

#[cfg(not(target_os = "android"))]
pub(crate) fn request_microphone() {}

#[cfg(target_os = "android")]
pub(crate) use android::dolby_vision81_decoder;
