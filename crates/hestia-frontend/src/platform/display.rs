//! Display capabilities and the system window mode used for streaming.

#[cfg(target_os = "android")]
use super::android::{with_activity, with_helper};

#[derive(Clone, Copy, Debug, PartialEq)]
struct DisplayHint {
    mode: (u32, u32, u32),
    source: &'static str,
}

/// [`DisplayHint::source`] of a mode the compositor says the screen is in.
const COMPOSITOR: &str = "Compositor's current mode";

/// This device's display as `(width, height, refresh)`, landscape, for the
/// streaming presets. As of the start or the last
/// [`refresh_native_display`]; `None` when it can't be told.
pub fn native_display() -> Option<(u32, u32, u32)> {
    native_display_hint().map(|hint| hint.mode)
}

pub(crate) fn display_hint_source() -> &'static str {
    native_display_hint().map_or("Window dimensions or defaults, assumed 60 Hz", |hint| hint.source)
}

/// Looks again, for a screen plugged in or set to another mode since. True
/// if that changed [`native_display`]. Asks the compositor: not for the UI
/// thread.
pub(crate) fn refresh_native_display() -> bool {
    NATIVE.refresh(detect_display)
}

fn native_display_hint() -> Option<DisplayHint> {
    NATIVE.get(detect_display)
}

static NATIVE: NativeDisplay = NativeDisplay(std::sync::Mutex::new(None));

/// The display found last; `None` before the first look.
struct NativeDisplay(std::sync::Mutex<Option<Option<DisplayHint>>>);

impl NativeDisplay {
    fn get(&self, detect: impl FnOnce() -> Option<DisplayHint>) -> Option<DisplayHint> {
        let mut known = self.0.lock().unwrap_or_else(|p| p.into_inner());
        *known.get_or_insert_with(|| {
            let found = detect().map(landscape);
            log::info!("native display: {found:?}");
            found
        })
    }

    fn refresh(&self, detect: impl FnOnce() -> Option<DisplayHint>) -> bool {
        // Without the lock: the UI thread reads the last answer meanwhile.
        // No screen at all is a moment between two.
        let Some(found) = detect().map(landscape) else {
            return false;
        };
        let mut known = self.0.lock().unwrap_or_else(|p| p.into_inner());
        // A compositor too busy to answer leaves the EDID's rate, which is
        // no news about a screen of that size.
        let guess = |old: &DisplayHint| {
            old.source == COMPOSITOR
                && found.source != COMPOSITOR
                && (old.mode.0, old.mode.1) == (found.mode.0, found.mode.1)
        };
        if *known == Some(Some(found)) || known.flatten().as_ref().is_some_and(guess) {
            return false;
        }
        log::info!("native display is now {found:?}");
        *known = Some(Some(found));
        true
    }
}

fn landscape(mut hint: DisplayHint) -> DisplayHint {
    let (w, h, hz) = hint.mode;
    hint.mode = (w.max(h), w.min(h), hz);
    hint
}

/// The largest connected screen's native size, at the refresh rate the
/// compositor runs it at when that is known.
#[cfg(target_os = "linux")]
fn detect_display() -> Option<DisplayHint> {
    let outputs = hestia_media::wayland_output::current_modes().unwrap_or_else(|e| {
        log::info!("screen modes: {e}");
        Vec::new()
    });
    with_current_refresh(drm_display(), &outputs)
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn detect_display() -> Option<DisplayHint> {
    None
}

/// `drm` (from [`drm_display`]) at its current refresh rate. The size stays:
/// a desktop run below the panel's size says nothing about the rate at that
/// size, so only a screen in that very mode counts. Without a DRM connector,
/// the largest of the compositor's screens.
#[cfg(target_os = "linux")]
fn with_current_refresh(
    drm: Option<(DisplayHint, String)>,
    outputs: &[hestia_media::wayland_output::OutputMode],
) -> Option<DisplayHint> {
    let current = |w, h, hz| DisplayHint {
        mode: (w, h, hz),
        source: COMPOSITOR,
    };
    let known = || outputs.iter().filter(|o| o.refresh > 0);
    let Some((hint, connector)) = drm else {
        return known()
            .max_by_key(|o| u64::from(o.width) * u64::from(o.height))
            .map(|o| current(o.width, o.height, o.refresh));
    };
    let (w, h, _) = hint.mode;
    // GNOME calls the kernel's "HDMI-A-1" "HDMI-1".
    let plain = |name: &str| name.replacen("HDMI-A-", "HDMI-", 1);
    let is_connector = |o: &hestia_media::wayland_output::OutputMode| plain(&o.name) == plain(&connector);
    let named = outputs.iter().any(is_connector);
    let refresh = known()
        .filter(|o| !named || is_connector(o))
        // Some compositors turn the mode with the screen.
        .filter(|o| (o.width, o.height) == (w, h) || (o.height, o.width) == (w, h))
        .map(|o| o.refresh)
        // Can't tell which of several is meant: one they can all show.
        .min();
    Some(refresh.map_or(hint, |hz| current(w, h, hz)))
}

/// Largest connected screen and its connector's name, from the kernel's DRM
/// connectors: the EDID's preferred mode, or the first listed mode at 60 Hz
/// without one.
#[cfg(target_os = "linux")]
fn drm_display() -> Option<(DisplayHint, String)> {
    let mut best: Option<(DisplayHint, String)> = None;
    for entry in std::fs::read_dir("/sys/class/drm").ok()?.flatten() {
        let dir = entry.path();
        let connected = std::fs::read_to_string(dir.join("status")).is_ok_and(|s| s.trim() == "connected");
        if !connected {
            continue;
        }
        let from_edid = std::fs::read(dir.join("edid"))
            .ok()
            .and_then(|edid| hestia_core::presets::edid_preferred_mode(&edid))
            .map(|mode| DisplayHint {
                mode,
                source: "DRM connector EDID preferred mode",
            });
        let mode = from_edid.or_else(|| {
            let modes = std::fs::read_to_string(dir.join("modes")).ok()?;
            let (w, h) = modes.lines().next()?.split_once('x')?;
            Some(DisplayHint {
                mode: (w.trim().parse().ok()?, h.trim().trim_end_matches('i').parse().ok()?, 60),
                source: "DRM connector mode list, assumed 60 Hz",
            })
        });
        if let Some(hint) = mode {
            let (w, h, _) = hint.mode;
            if best
                .as_ref()
                .is_none_or(|(b, _)| u64::from(w) * u64::from(h) > u64::from(b.mode.0) * u64::from(b.mode.1))
            {
                // "card0-DSI-1" is the compositor's "DSI-1".
                let entry = entry.file_name();
                let entry = entry.to_string_lossy();
                let connector = entry.split_once('-').map_or("", |(_, name)| name).to_owned();
                best = Some((hint, connector));
            }
        }
    }
    best
}

/// `Display.getMode()`: the physical panel size, with the highest refresh
/// rate the panel offers at that size.
#[cfg(target_os = "android")]
fn detect_display() -> Option<DisplayHint> {
    let mut found = None;
    let result = with_activity(|env, activity| {
        let wm = env
            .call_method(activity, "getWindowManager", "()Landroid/view/WindowManager;", &[])?
            .l()?;
        let display = env
            .call_method(&wm, "getDefaultDisplay", "()Landroid/view/Display;", &[])?
            .l()?;
        let mode = env
            .call_method(&display, "getMode", "()Landroid/view/Display$Mode;", &[])?
            .l()?;
        let width = env.call_method(&mode, "getPhysicalWidth", "()I", &[])?.i()?;
        let height = env.call_method(&mode, "getPhysicalHeight", "()I", &[])?.i()?;
        let mut refresh = env.call_method(&mode, "getRefreshRate", "()F", &[])?.f()?;
        let modes = env
            .call_method(&display, "getSupportedModes", "()[Landroid/view/Display$Mode;", &[])?
            .l()?;
        let modes = jni::objects::JObjectArray::from(modes);
        for i in 0..env.get_array_length(&modes)? {
            let other = env.get_object_array_element(&modes, i)?;
            let w = env.call_method(&other, "getPhysicalWidth", "()I", &[])?.i()?;
            let h = env.call_method(&other, "getPhysicalHeight", "()I", &[])?.i()?;
            if w == width && h == height {
                refresh = refresh.max(env.call_method(&other, "getRefreshRate", "()F", &[])?.f()?);
            }
            env.delete_local_ref(other)?;
        }
        if width > 0 && height > 0 {
            found = Some((width as u32, height as u32, refresh.round().max(1.0) as u32));
        }
        Ok(())
    });
    if let Err(e) = result {
        log::warn!("reading the display mode failed: {e}");
    }
    found.map(|mode| DisplayHint {
        mode,
        source: "Android panel dimensions and highest matching supported refresh",
    })
}

/// An Android system property, empty when it isn't set.
#[cfg(target_os = "android")]
fn prop(name: &str) -> String {
    use std::ffi::{CStr, CString, c_char, c_int};
    unsafe extern "C" {
        fn __system_property_get(name: *const c_char, value: *mut c_char) -> c_int;
    }
    let Ok(name) = CString::new(name) else {
        return String::new();
    };
    // PROP_VALUE_MAX is 92 bytes, terminator included.
    let mut value = [0 as c_char; 92];
    // SAFETY: a NUL-terminated name and a PROP_VALUE_MAX buffer.
    let len = unsafe { __system_property_get(name.as_ptr(), value.as_mut_ptr()) };
    if len <= 0 {
        return String::new();
    }
    // SAFETY: bionic NUL-terminates the value within the buffer.
    unsafe { CStr::from_ptr(value.as_ptr()) }
        .to_string_lossy()
        .trim()
        .to_owned()
}

/// The phone or tablet, for reports: "samsung SM-X710, Android 14 (SDK 34),
/// SoC QTI SM8550 (kalama)". None off Android.
pub fn device_summary() -> Option<String> {
    #[cfg(target_os = "android")]
    {
        let join = |parts: &[String]| {
            parts
                .iter()
                .filter(|p| !p.is_empty())
                .cloned()
                .collect::<Vec<_>>()
                .join(" ")
        };
        let device = join(&[prop("ro.product.manufacturer"), prop("ro.product.model")]);
        let soc = join(&[prop("ro.soc.manufacturer"), prop("ro.soc.model")]);
        let board = prop("ro.board.platform");
        let soc = match (soc.is_empty(), board.is_empty()) {
            (false, false) => format!(", SoC {soc} ({board})"),
            (false, true) => format!(", SoC {soc}"),
            (true, false) => format!(", SoC {board}"),
            (true, true) => String::new(),
        };
        Some(format!(
            "{device}, Android {} (SDK {}){soc}",
            prop("ro.build.version.release"),
            prop("ro.build.version.sdk")
        ))
    }
    #[cfg(not(target_os = "android"))]
    None
}

/// The system build, which brings the video drivers: Android's build number,
/// or the kernel and NVIDIA's module. Changes with every system update.
pub(crate) fn system_build() -> String {
    #[cfg(target_os = "android")]
    {
        format!(
            "{}, build {} {}",
            device_summary().unwrap_or_default(),
            prop("ro.build.id"),
            prop("ro.build.version.incremental")
        )
    }
    #[cfg(not(target_os = "android"))]
    {
        let line = |path| std::fs::read_to_string(path).unwrap_or_default().trim().to_owned();
        format!(
            "kernel {}, NVIDIA {}",
            line("/proc/sys/kernel/osrelease"),
            line("/sys/module/nvidia/version")
        )
    }
}

/// Whether the display has the minimal picture processing (a TV's game or low
/// latency mode) that [`set_stream_mode`] asks for. None off Android.
pub(crate) fn minimal_processing_support() -> Option<String> {
    #[cfg(target_os = "android")]
    {
        let mut support = None;
        let result = with_helper(|env, activity, helper| {
            use jni::objects::{JString, JValue};
            let value = env
                .call_static_method(
                    helper,
                    "minimalProcessingSupport",
                    "(Landroid/app/Activity;)Ljava/lang/String;",
                    &[JValue::Object(activity)],
                )?
                .l()?;
            support = Some(env.get_string(&JString::from(value))?.into());
            Ok(())
        });
        match (&support, result) {
            (_, Err(e)) => log::warn!("asking about minimal picture processing failed: {e}"),
            (Some(support), _) => log::info!("minimal picture processing: {support}"),
            _ => {}
        }
        support
    }
    #[cfg(not(target_os = "android"))]
    None
}

/// Streaming on/off: on Android, the chosen orientation, system bars
/// hidden, screen kept on, minimal picture processing, Wi-Fi out of power
/// save. Nothing on desktop (the window's full screen is its own toggle).
pub fn set_stream_mode(on: bool, orientation: hestia_core::StreamOrientation) {
    #[cfg(target_os = "android")]
    {
        let result = with_helper(|env, activity, helper| {
            use jni::objects::JValue;
            let orientation = match orientation {
                hestia_core::StreamOrientation::Landscape => 0,
                hestia_core::StreamOrientation::Portrait => 1,
                hestia_core::StreamOrientation::Auto => 2,
            };
            env.call_static_method(
                helper,
                "setStreamMode",
                "(Landroid/app/Activity;ZI)V",
                &[
                    JValue::Object(activity),
                    JValue::Bool(u8::from(on)),
                    JValue::Int(orientation),
                ],
            )?;
            if let Some(wifi) = call_wifi_locks(env, activity, helper, "setWifiLowLatency", on)? {
                log::info!("Wi-Fi for the stream: {wifi}");
            }
            Ok(())
        });
        if let Err(e) = result {
            log::warn!("switching stream mode failed: {e}");
        }
    }
    #[cfg(not(target_os = "android"))]
    let _ = (on, orientation);
}

/// The stream's Wi-Fi locks, held for a media bandwidth test so the test
/// sees the radio a stream gets instead of one in power save. The test has
/// its own locks and never releases a running stream's. Dropping this
/// releases them.
pub struct BandwidthTestWifi {
    #[cfg(target_os = "android")]
    _session: std::sync::MutexGuard<'static, ()>,
    /// What Android did, for the report; `None` off Android.
    pub status: Option<String>,
}

pub fn hold_bandwidth_test_wifi() -> BandwidthTestWifi {
    // A second controller invocation must wait for the first to release its
    // bandwidth-test locks. Streaming uses a separate pair of Android locks.
    #[cfg(target_os = "android")]
    static SESSION: std::sync::Mutex<()> = std::sync::Mutex::new(());
    #[cfg(target_os = "android")]
    let session = SESSION.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    BandwidthTestWifi {
        #[cfg(target_os = "android")]
        _session: session,
        status: set_bandwidth_test_wifi(true),
    }
}

impl Drop for BandwidthTestWifi {
    fn drop(&mut self) {
        if self.status.is_some() {
            set_bandwidth_test_wifi(false);
        }
    }
}

fn set_bandwidth_test_wifi(on: bool) -> Option<String> {
    #[cfg(target_os = "android")]
    {
        let mut status = None;
        if let Err(e) = with_helper(|env, activity, helper| {
            status = call_wifi_locks(env, activity, helper, "setBandwidthTestWifiLowLatency", on)?;
            Ok(())
        }) {
            log::warn!("could not change Wi-Fi locks for the bandwidth test: {e}");
            return Some(format!("unavailable ({e})"));
        }
        status
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = on;
        None
    }
}

#[cfg(target_os = "android")]
fn call_wifi_locks(
    env: &mut jni::JNIEnv<'_>,
    activity: &jni::objects::JObject<'_>,
    helper: &jni::objects::JClass<'_>,
    method: &str,
    on: bool,
) -> jni::errors::Result<Option<String>> {
    use jni::objects::{JString, JValue};
    let status = env
        .call_static_method(
            helper,
            method,
            "(Landroid/app/Activity;Z)Ljava/lang/String;",
            &[JValue::Object(activity), JValue::Bool(u8::from(on))],
        )?
        .l()?;
    if status.is_null() {
        return Ok(None);
    }
    Ok(Some(env.get_string(&JString::from(status))?.into()))
}

/// Android direct video on/off: the helper adds (or removes) the surface
/// behind the window that the decoder renders to, sized to the stream.
pub fn set_direct_video(on: bool, width: u32, height: u32, fps: u32, scale: hestia_core::VideoScale) {
    #[cfg(target_os = "android")]
    {
        let result = with_helper(|env, activity, helper| {
            use jni::objects::JValue;
            env.call_static_method(
                helper,
                "setDirectVideo",
                "(Landroid/app/Activity;ZIIII)V",
                &[
                    JValue::Object(activity),
                    JValue::Bool(u8::from(on)),
                    JValue::Int(width as i32),
                    JValue::Int(height as i32),
                    JValue::Int(fps as i32),
                    JValue::Int(scale.index()),
                ],
            )?;
            Ok(())
        });
        if let Err(e) = result {
            log::warn!("switching direct video failed: {e}");
        }
    }
    #[cfg(not(target_os = "android"))]
    let _ = (on, width, height, fps, scale);
}

/// Resize the current Android direct-video surface in place.
pub(crate) fn set_direct_video_scale(scale: hestia_core::VideoScale) {
    #[cfg(target_os = "android")]
    if let Err(e) = with_helper(|env, activity, helper| {
        use jni::objects::JValue;
        env.call_static_method(
            helper,
            "setDirectVideoScale",
            "(Landroid/app/Activity;I)V",
            &[JValue::Object(activity), JValue::Int(scale.index())],
        )?;
        Ok(())
    }) {
        log::warn!("changing direct video scale failed: {e}");
    }
    #[cfg(not(target_os = "android"))]
    let _ = scale;
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use hestia_media::wayland_output::OutputMode;

    use super::*;

    const ASSUMED: &str = "DRM connector mode list, assumed 60 Hz";

    fn drm(w: u32, h: u32, hz: u32, connector: &str) -> Option<(DisplayHint, String)> {
        let hint = DisplayHint {
            mode: (w, h, hz),
            source: ASSUMED,
        };
        Some((hint, connector.into()))
    }

    fn output(name: &str, width: u32, height: u32, refresh: u32) -> OutputMode {
        OutputMode {
            name: name.into(),
            width,
            height,
            refresh,
        }
    }

    fn mode(drm: Option<(DisplayHint, String)>, outputs: &[OutputMode]) -> Option<(u32, u32, u32)> {
        with_current_refresh(drm, outputs).map(|hint| hint.mode)
    }

    #[test]
    fn another_screen_is_found_on_the_next_look() {
        let from = |source, mode| Some(DisplayHint { mode, source });
        let hint = |w, h, hz| from(COMPOSITOR, (w, h, hz));
        let display = NativeDisplay(std::sync::Mutex::new(None));
        let known = || display.get(|| panic!("looked already")).map(|h| h.mode);
        assert_eq!(display.get(|| hint(1920, 1080, 60)), hint(1920, 1080, 60));
        assert!(!display.refresh(|| hint(1920, 1080, 60)));
        assert!(display.refresh(|| hint(2160, 3840, 144)));
        assert_eq!(known(), Some((3840, 2160, 144)));
        // Between two screens there may be none.
        assert!(!display.refresh(|| None));
        // Or a compositor that doesn't answer in time.
        assert!(!display.refresh(|| from(ASSUMED, (3840, 2160, 60))));
        assert_eq!(known(), Some((3840, 2160, 144)));
        assert!(display.refresh(|| from(ASSUMED, (1920, 1080, 60))));
        assert!(display.refresh(|| hint(1920, 1080, 120)));
        assert_eq!(known(), Some((1920, 1080, 120)));
    }

    #[test]
    fn a_120_hz_panel_is_not_taken_for_60() {
        let panel = || drm(1752, 2800, 60, "DSI-1");
        let hint = with_current_refresh(panel(), &[output("DSI-1", 1752, 2800, 120)]).unwrap();
        assert_eq!(hint.mode, (1752, 2800, 120));
        assert!(!hint.source.contains("assumed"));
        // Reported the way it is turned.
        assert_eq!(
            mode(panel(), &[output("DSI-1", 2800, 1752, 120)]),
            Some((1752, 2800, 120))
        );
    }

    #[test]
    fn the_drm_hint_stays_without_a_known_rate_at_its_size() {
        for outputs in [
            vec![],
            vec![output("DSI-1", 1752, 2800, 0)],
            // A TV at 1080p120 may not do its own 4K at 120.
            vec![output("DSI-1", 1920, 1080, 120)],
            // Another screen of that size says nothing about this one.
            vec![output("DSI-1", 1920, 1080, 120), output("DP-1", 1752, 2800, 144)],
        ] {
            let hint = with_current_refresh(drm(1752, 2800, 60, "DSI-1"), &outputs).unwrap();
            assert_eq!((hint.mode, hint.source), ((1752, 2800, 60), ASSUMED), "{outputs:?}");
        }
    }

    #[test]
    fn the_rate_is_the_chosen_screens() {
        let outputs = [
            output("HDMI-A-1", 2560, 1440, 60),
            output("DP-1", 2560, 1440, 144),
            output("eDP-1", 1920, 1200, 165),
        ];
        assert_eq!(mode(drm(2560, 1440, 60, "DP-1"), &outputs), Some((2560, 1440, 144)));
        // GNOME's name for "HDMI-A-1".
        let gnome = [output("HDMI-1", 2560, 1440, 144), output("DP-1", 2560, 1440, 60)];
        assert_eq!(mode(drm(2560, 1440, 60, "HDMI-A-1"), &gnome), Some((2560, 1440, 144)));
        // Names that don't match (or none): a rate both screens can show.
        assert_eq!(mode(drm(2560, 1440, 75, "DP-9"), &outputs), Some((2560, 1440, 60)));
        // No DRM: the largest.
        assert_eq!(
            mode(None, &[output("a", 1280, 720, 60), output("b", 1920, 1080, 75)]),
            Some((1920, 1080, 75))
        );
        assert_eq!(mode(None, &[]), None);
    }
}
