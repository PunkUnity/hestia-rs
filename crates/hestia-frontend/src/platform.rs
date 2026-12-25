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
pub(crate) use android::{compressed_audio_summary, hdr_display_luminance, stream_video_decoders};
#[cfg(target_os = "android")]
pub use android::{set_android_app, video_decoders};
/// Cursor mode off other platforms: the toolkit draws its own cursor, and
/// there is no platform pointer to hide behind the stream.
#[cfg(not(target_os = "android"))]
pub(crate) fn set_pointer_hidden(_hidden: bool) {}
pub use clipboard::{clipboard_stamp, clipboard_text, set_clipboard_text};
#[cfg(target_os = "android")]
pub use controller_tester::{controller_tester_active, controller_tester_preview, controller_tester_report};

pub use crate::gamepad::apply_deadzones;
#[cfg(target_os = "android")]
pub(crate) use android::hdr_luminance;
#[cfg(target_os = "android")]
pub(crate) use android::{microphone_allowed, request_microphone};
pub use display::{device_summary, hold_bandwidth_test_wifi, native_display, set_direct_video, set_stream_mode};
pub(crate) use display::{display_hint_source, minimal_processing_support, set_direct_video_scale};
#[cfg(test)]
pub(crate) use gamepads::TEST_STREAMS;
pub use gamepads::controller_deadzones;
#[cfg(target_os = "android")]
pub(crate) use gamepads::release_android_gamepads;
#[cfg(target_os = "linux")]
pub(crate) use gamepads::streaming;
pub use gamepads::{
    gamepad_gone, gamepad_state, onscreen_gamepad, onscreen_gamepad_off, rumble, set_gamepad_sink,
    set_gamepads_streaming, set_motion_rate, set_motion_sink,
};
#[cfg(target_os = "linux")]
pub(crate) use gamepads::{gamepad_motion, gamepad_state_with_info, motion_rates};
pub(crate) use gamepads::{record_gamepad, set_controller_deadzones, set_device_motion};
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

/// What HDR video may look like on this device's screen now. Asks the
/// compositor, so not on the UI thread.
#[cfg(all(target_os = "linux", not(test)))]
pub(crate) fn hdr_luminance() -> Option<hestia_core::nvhttp::HdrLuminance> {
    let video = hestia_media::wayland_colour::video_luminance()?;
    hestia_core::nvhttp::HdrLuminance::new(video.peak, video.frame_average, video.min)
}

#[cfg(not(any(target_os = "android", target_os = "linux", test)))]
pub(crate) fn hdr_luminance() -> Option<hestia_core::nvhttp::HdrLuminance> {
    None
}

/// The same screen for every test, whatever this machine has.
#[cfg(all(test, not(target_os = "android")))]
pub(crate) fn hdr_luminance() -> Option<hestia_core::nvhttp::HdrLuminance> {
    hestia_core::nvhttp::HdrLuminance::new(1300, Some(800), Some(5))
}

/// Android's peak, highest frame-average and minimum luminance, in cd/m².
#[cfg(any(target_os = "android", test))]
fn hdr_luminance_from_nits([peak, frame_average, min]: [f32; 3]) -> Option<hestia_core::nvhttp::HdrLuminance> {
    let bright = |nits: f32| if nits.is_finite() { nits.round() as u32 } else { 0 };
    let min = Some(min).filter(|min| min.is_finite() && *min >= 0.0);
    hestia_core::nvhttp::HdrLuminance::new(
        bright(peak),
        Some(bright(frame_average)),
        min.map(|min| (min * 10_000.0).round() as u32),
    )
}

/// Only Android has apps ask for the microphone.
#[cfg(not(target_os = "android"))]
pub(crate) fn microphone_allowed() -> bool {
    true
}

#[cfg(not(target_os = "android"))]
pub(crate) fn request_microphone() {}

#[cfg(target_os = "android")]
pub(crate) use android::dolby_vision81_decoder;

#[cfg(test)]
mod tests {
    use super::hdr_luminance_from_nits;
    use hestia_core::nvhttp::HdrLuminance;

    #[test]
    fn takes_androids_hdr_luminance() {
        let screen = |peak, frame_average, min| {
            Some(HdrLuminance {
                peak,
                frame_average,
                min,
            })
        };
        assert_eq!(
            hdr_luminance_from_nits([1300.0, 800.4, 0.0005]),
            screen(1300, Some(800), Some(5))
        );
        // What Android fills in where the vendor says nothing.
        assert_eq!(
            hdr_luminance_from_nits([500.0, 500.0, 0.0]),
            screen(500, Some(500), Some(0))
        );
        assert_eq!(
            hdr_luminance_from_nits([600.0, f32::NAN, -1.0]),
            screen(600, None, None)
        );
        assert_eq!(
            hdr_luminance_from_nits([600.0, -1.0, f32::NAN]),
            screen(600, None, None)
        );
        // `hdrLuminance` gave nothing, or no number.
        assert_eq!(hdr_luminance_from_nits([0.0; 3]), None);
        for peak in [f32::NAN, f32::INFINITY, -1.0] {
            assert_eq!(hdr_luminance_from_nits([peak, 400.0, 0.0]), None);
        }
    }
}
