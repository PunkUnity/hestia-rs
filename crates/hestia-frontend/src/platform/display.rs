//! Display capabilities and the system window mode used for streaming.

use std::sync::Mutex;

#[cfg(target_os = "android")]
use super::android::{with_activity, with_helper};

#[derive(Clone, Debug, PartialEq)]
struct DisplayHint {
    mode: (u32, u32, u32),
    source: &'static str,
    /// "HDMI-A-1", empty where that isn't known.
    connector: String,
}

/// [`DisplayHint::source`] of a mode the compositor says the screen is in.
const COMPOSITOR: &str = "Compositor's current mode";

/// This device's display as `(width, height, refresh)`, landscape, for the
/// streaming presets. `None` when it can't be told. On Wayland it follows
/// screens plugged in or set to another mode, and the window to another
/// screen; elsewhere it is as of the last [`refresh_native_display`].
pub fn native_display() -> Option<(u32, u32, u32)> {
    native_display_hint().map(|hint| hint.mode)
}

/// Whether the refresh rate of [`native_display`] is the screen's own. Linux
/// without a Wayland compositor has only the EDID's preferred one, or none.
pub(crate) fn native_rate_known() -> bool {
    cfg!(target_os = "android") || native_display_hint().is_some_and(|hint| hint.source == COMPOSITOR)
}

pub(crate) fn display_hint_source() -> String {
    match native_display_hint() {
        Some(DisplayHint { source, connector, .. }) if connector.is_empty() => source.to_owned(),
        Some(DisplayHint { source, connector, .. }) => format!("{source} ({connector})"),
        None => "Window dimensions or defaults, assumed 60 Hz".to_owned(),
    }
}

/// The screen the tests are on, instead of this PC's.
#[cfg(test)]
pub(crate) static TEST_SCREEN: Mutex<Option<(u32, u32, u32)>> = Mutex::new(None);

/// Looks again. True if that changed [`native_display`]. May wait for the
/// compositor: not for the UI thread.
pub(crate) fn refresh_native_display() -> bool {
    NATIVE.refresh(look)
}

/// Runs `changed` whenever [`native_display`] changed by itself.
pub(crate) fn on_native_display_change(changed: impl Fn() + Send + Sync + 'static) {
    let _ = CHANGED.set(Box::new(changed));
}

/// The connector of the screen the window is on, from the desktop shell.
/// Cheap to repeat.
pub fn set_window_screen(connector: Option<String>) {
    let mut window = WINDOW_SCREEN.lock().unwrap_or_else(|p| p.into_inner());
    // Between two screens it is on none.
    if connector.is_none() || *window == connector {
        return;
    }
    *window = connector;
    drop(window);
    let look = std::thread::Builder::new().name("hestia-display".into());
    if let Err(e) = look.spawn(look_again) {
        log::warn!("could not look at the display: {e}");
    }
}

fn look_again() {
    if refresh_native_display()
        && let Some(changed) = CHANGED.get()
    {
        changed();
    }
}

fn native_display_hint() -> Option<DisplayHint> {
    NATIVE.get(look)
}

fn look() -> Option<DisplayHint> {
    #[cfg(test)]
    if let Some(mode) = *TEST_SCREEN.lock().unwrap_or_else(|p| p.into_inner()) {
        return Some(DisplayHint {
            mode,
            source: COMPOSITOR,
            connector: "TEST-1".into(),
        });
    }
    detect_display()
}

static CHANGED: std::sync::OnceLock<Box<dyn Fn() + Send + Sync>> = std::sync::OnceLock::new();
static WINDOW_SCREEN: Mutex<Option<String>> = Mutex::new(None);
static NATIVE: NativeDisplay = NativeDisplay::new();

struct NativeDisplay {
    /// The display found last; `None` before the first look.
    known: Mutex<Option<Option<DisplayHint>>>,
    /// Held for a whole look, so an older answer can't replace a newer one.
    looking: Mutex<()>,
}

impl NativeDisplay {
    const fn new() -> Self {
        Self {
            known: Mutex::new(None),
            looking: Mutex::new(()),
        }
    }

    fn get(&self, detect: impl FnOnce() -> Option<DisplayHint>) -> Option<DisplayHint> {
        let mut known = self.known.lock().unwrap_or_else(|p| p.into_inner());
        known
            .get_or_insert_with(|| {
                let found = detect().map(landscape);
                log::info!("native display: {found:?}");
                found
            })
            .clone()
    }

    fn refresh(&self, detect: impl FnOnce() -> Option<DisplayHint>) -> bool {
        let _looking = self.looking.lock().unwrap_or_else(|p| p.into_inner());
        // Without the other lock: the UI thread reads the last answer
        // meanwhile. No screen at all is a moment between two.
        let Some(found) = detect().map(landscape) else {
            return false;
        };
        let mut known = self.known.lock().unwrap_or_else(|p| p.into_inner());
        // A compositor too busy to answer leaves the EDID's rate, which is
        // no news about a screen of that size.
        let guess = |old: &DisplayHint| {
            old.source == COMPOSITOR
                && found.source != COMPOSITOR
                && (old.mode.0, old.mode.1) == (found.mode.0, found.mode.1)
        };
        let old = known.as_ref().and_then(Option::as_ref);
        if old == Some(&found) || old.is_some_and(guess) {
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

/// The screen the window is on, else the largest, in its current mode.
#[cfg(target_os = "linux")]
fn detect_display() -> Option<DisplayHint> {
    static SCREENS: std::sync::OnceLock<hestia_media::wayland_output::Screens> = std::sync::OnceLock::new();
    let screens = SCREENS.get_or_init(|| hestia_media::wayland_output::Screens::watch(look_again));
    let outputs = screens.modes().unwrap_or_else(|e| {
        log::info!("screen modes: {e}");
        Vec::new()
    });
    let window = WINDOW_SCREEN.lock().unwrap_or_else(|p| p.into_inner()).clone();
    let connected = connected_screens(std::path::Path::new("/sys/class/drm"));
    choose_display(connected, &outputs, window.as_deref())
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn detect_display() -> Option<DisplayHint> {
    None
}

/// Of the `connected` screens, the one the window is on, else the largest
/// that is switched on. The mode it is in counts when the compositor tells:
/// a TV run at 1080p120 shows no more than that, whatever its panel has.
#[cfg(target_os = "linux")]
fn choose_display(
    mut connected: Vec<DisplayHint>,
    outputs: &[hestia_media::wayland_output::OutputMode],
    window: Option<&str>,
) -> Option<DisplayHint> {
    use hestia_media::wayland_output::{OutputMode, same_connector};

    let pixels = |w: u32, h: u32| u64::from(w) * u64::from(h);
    let shown = |connector: &str| outputs.iter().find(|o| same_connector(&o.name, connector));
    let current = |o: &OutputMode| {
        (o.refresh > 0).then(|| DisplayHint {
            mode: (o.width, o.height, o.refresh),
            source: COMPOSITOR,
            connector: o.name.clone(),
        })
    };

    // A closed laptop's screen is connected, but no output.
    if connected.iter().any(|c| shown(&c.connector).is_some()) {
        connected.retain(|c| shown(&c.connector).is_some());
    }
    // X11 numbers its connectors differently: only a name the compositor has.
    if let Some(output) = window.filter(|w| !w.is_empty()).and_then(shown) {
        let connector = || connected.iter().find(|c| same_connector(&c.connector, &output.name));
        if let Some(hint) = current(output).or_else(|| connector().cloned()) {
            return Some(hint);
        }
    }
    let Some(mut largest) = connected
        .into_iter()
        .max_by_key(|c| (pixels(c.mode.0, c.mode.1), c.mode.2))
    else {
        return outputs
            .iter()
            .filter(|o| o.refresh > 0)
            .max_by_key(|o| pixels(o.width, o.height))
            .and_then(current);
    };
    if let Some(output) = shown(&largest.connector) {
        return Some(current(output).unwrap_or(largest));
    }
    // Can't tell which output it is: a rate that all of its size can show.
    let (w, h, _) = largest.mode;
    let refresh = outputs
        .iter()
        // Some compositors turn the mode with the screen.
        .filter(|o| o.refresh > 0 && ((o.width, o.height) == (w, h) || (o.height, o.width) == (w, h)))
        .map(|o| o.refresh)
        .min();
    if let Some(refresh) = refresh {
        largest.mode.2 = refresh;
        largest.source = COMPOSITOR;
    }
    Some(largest)
}

/// The connected screens, from the kernel's DRM connectors: the EDID's
/// preferred mode, or the first listed mode at 60 Hz without one. Those that
/// show no picture count only when all say so, as some drivers have it.
#[cfg(target_os = "linux")]
fn connected_screens(drm: &std::path::Path) -> Vec<DisplayHint> {
    let Ok(connectors) = std::fs::read_dir(drm) else {
        return Vec::new();
    };
    let screen = |entry: std::fs::DirEntry| {
        let dir = entry.path();
        let says = |file, what| std::fs::read_to_string(dir.join(file)).is_ok_and(|s| s.trim() == what);
        if !says("status", "connected") {
            return None;
        }
        let on = says("enabled", "enabled");
        // "card0-DSI-1" is the compositor's "DSI-1".
        let connector = entry.file_name().to_string_lossy().split_once('-')?.1.to_owned();
        if let Some(mode) = std::fs::read(dir.join("edid"))
            .ok()
            .and_then(|edid| hestia_core::presets::edid_preferred_mode(&edid))
        {
            let source = "DRM connector EDID preferred mode";
            return Some((
                on,
                DisplayHint {
                    mode,
                    source,
                    connector,
                },
            ));
        }
        let modes = std::fs::read_to_string(dir.join("modes")).ok()?;
        let (w, h) = modes.lines().next()?.split_once('x')?;
        let hint = DisplayHint {
            mode: (w.trim().parse().ok()?, h.trim().trim_end_matches('i').parse().ok()?, 60),
            source: "DRM connector mode list, assumed 60 Hz",
            connector,
        };
        Some((on, hint))
    };
    let mut screens: Vec<_> = connectors.flatten().filter_map(screen).collect();
    if screens.iter().any(|(on, _)| *on) {
        screens.retain(|(on, _)| *on);
    }
    screens.into_iter().map(|(_, hint)| hint).collect()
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
        connector: String::new(),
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
/// hidden, screen kept on, minimal picture processing, input without waiting
/// for the next refresh (Android 11 and newer), Wi-Fi out of power save, a display rate for `fps` (0
/// when off). Nothing on desktop (the window's full screen is its own toggle).
pub fn set_stream_mode(on: bool, orientation: hestia_core::StreamOrientation, fps: u32) {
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
        super::android::set_stream_fps(fps);
    }
    #[cfg(not(target_os = "android"))]
    let _ = (on, orientation, fps);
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
/// behind the window that the decoder renders to, sized to the stream. `rate`
/// is the display rate to ask for.
pub fn set_direct_video(on: bool, width: u32, height: u32, rate: u32, scale: hestia_core::VideoScale) {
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
                    JValue::Int(rate as i32),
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
    let _ = (on, width, height, rate, scale);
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

    fn hint(source: &'static str, connector: &str, mode: (u32, u32, u32)) -> DisplayHint {
        DisplayHint {
            mode,
            source,
            connector: connector.into(),
        }
    }

    fn drm(connector: &str, w: u32, h: u32, hz: u32) -> DisplayHint {
        hint(ASSUMED, connector, (w, h, hz))
    }

    fn output(name: &str, width: u32, height: u32, refresh: u32) -> OutputMode {
        OutputMode {
            name: name.into(),
            width,
            height,
            refresh,
        }
    }

    fn mode(connected: &[DisplayHint], outputs: &[OutputMode], window: Option<&str>) -> Option<(u32, u32, u32)> {
        choose_display(connected.to_vec(), outputs, window).map(|hint| hint.mode)
    }

    #[test]
    fn another_screen_is_found_on_the_next_look() {
        let at = |w, h, hz| Some(hint(COMPOSITOR, "", (w, h, hz)));
        let assumed = |w, h, hz| Some(hint(ASSUMED, "", (w, h, hz)));
        let display = NativeDisplay::new();
        let known = || display.get(|| panic!("looked already")).map(|h| h.mode);
        assert_eq!(display.get(|| at(1920, 1080, 60)), at(1920, 1080, 60));
        assert!(!display.refresh(|| at(1920, 1080, 60)));
        assert!(display.refresh(|| at(2160, 3840, 144)));
        assert_eq!(known(), Some((3840, 2160, 144)));
        // Between two screens there may be none.
        assert!(!display.refresh(|| None));
        // Or a compositor that doesn't answer in time.
        assert!(!display.refresh(|| assumed(3840, 2160, 60)));
        assert_eq!(known(), Some((3840, 2160, 144)));
        assert!(display.refresh(|| assumed(1920, 1080, 60)));
        assert!(display.refresh(|| at(1920, 1080, 120)));
        assert_eq!(known(), Some((1920, 1080, 120)));
    }

    #[test]
    fn a_120_hz_panel_is_not_taken_for_60() {
        let panel = [drm("DSI-1", 1752, 2800, 60)];
        let hint = choose_display(panel.to_vec(), &[output("DSI-1", 1752, 2800, 120)], None).unwrap();
        assert_eq!((hint.mode, hint.source), ((1752, 2800, 120), COMPOSITOR));
        // Without a rate from the compositor the kernel's answer stays.
        for outputs in [vec![], vec![output("DSI-1", 1752, 2800, 0)]] {
            let hint = choose_display(panel.to_vec(), &outputs, Some("DSI-1")).unwrap();
            assert_eq!((hint.mode, hint.source), ((1752, 2800, 60), ASSUMED), "{outputs:?}");
        }
    }

    #[test]
    fn the_windows_screen_counts_not_the_largest() {
        let connected = [
            drm("eDP-1", 2880, 1800, 120),
            drm("HDMI-A-1", 1920, 1080, 60),
            drm("DP-2", 3840, 2160, 60),
        ];
        let outputs = [
            output("eDP-1", 2880, 1800, 120),
            output("HDMI-A-1", 1920, 1080, 60),
            output("DP-2", 3840, 2160, 144),
        ];
        assert_eq!(mode(&connected, &outputs, Some("eDP-1")), Some((2880, 1800, 120)));
        assert_eq!(mode(&connected, &outputs, Some("HDMI-A-1")), Some((1920, 1080, 60)));
        assert_eq!(mode(&connected, &outputs, Some("DP-2")), Some((3840, 2160, 144)));
        // Not known yet, or a name of X11's: the largest.
        for window in [None, Some(""), Some("DP-0")] {
            assert_eq!(mode(&connected, &outputs, window), Some((3840, 2160, 144)));
        }
        // GNOME's name for "HDMI-A-1".
        let gnome = [output("eDP-1", 2880, 1800, 120), output("HDMI-1", 1920, 1080, 75)];
        assert_eq!(mode(&connected, &gnome, Some("HDMI-1")), Some((1920, 1080, 75)));
    }

    #[test]
    fn the_mode_the_screen_is_in_counts() {
        // A 4K TV that the desktop runs at 1080p120.
        let tv = [drm("HDMI-A-1", 3840, 2160, 60)];
        let outputs = [output("HDMI-A-1", 1920, 1080, 120)];
        assert_eq!(mode(&tv, &outputs, None), Some((1920, 1080, 120)));
    }

    #[test]
    fn a_screen_that_is_off_does_not_count() {
        // A laptop with its lid closed on a 1080p TV.
        let connected = [drm("eDP-1", 2880, 1800, 120), drm("HDMI-A-1", 1920, 1080, 60)];
        let outputs = [output("HDMI-A-1", 1920, 1080, 60)];
        assert_eq!(mode(&connected, &outputs, None), Some((1920, 1080, 60)));
    }

    #[test]
    fn a_connected_screen_without_a_picture_does_not_count() {
        // A handheld in Steam's game mode on a TV: no compositor to ask.
        let drm = std::env::temp_dir().join(format!("hestia-drm-{}", std::process::id()));
        let connector = |name: &str, status: &str, enabled: &str, mode: &str| {
            let dir = drm.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            for (file, text) in [("status", status), ("enabled", enabled), ("modes", mode)] {
                std::fs::write(dir.join(file), format!("{text}\n")).unwrap();
            }
        };
        let found = || {
            let mut names: Vec<_> = connected_screens(&drm).into_iter().map(|c| c.connector).collect();
            names.sort();
            names
        };
        std::fs::create_dir_all(drm.join("renderD128")).unwrap();
        connector("card0-DP-1", "disconnected", "disabled", "");
        connector("card0-eDP-1", "connected", "disabled", "2560x1600");
        connector("card0-HDMI-A-1", "connected", "enabled", "1920x1080");
        assert_eq!(found(), ["HDMI-A-1"]);
        assert_eq!(mode(&connected_screens(&drm), &[], None), Some((1920, 1080, 60)));
        // A driver that doesn't tell.
        connector("card0-HDMI-A-1", "connected", "disabled", "1920x1080");
        assert_eq!(found(), ["HDMI-A-1", "eDP-1"]);
        std::fs::remove_dir_all(&drm).unwrap();
    }

    #[test]
    fn screens_without_matching_names() {
        let outputs = [
            output("a", 2560, 1440, 60),
            output("b", 1440, 2560, 144),
            output("c", 1920, 1200, 165),
        ];
        // A rate both screens of that size can show.
        assert_eq!(
            mode(&[drm("DP-9", 2560, 1440, 75)], &outputs, None),
            Some((2560, 1440, 60))
        );
        // Another size says nothing about it.
        assert_eq!(
            mode(&[drm("DP-9", 3840, 2160, 75)], &outputs, None),
            Some((3840, 2160, 75))
        );
        // No DRM: the largest.
        let nested = [output("a", 1280, 720, 60), output("b", 1920, 1080, 75)];
        assert_eq!(mode(&[], &nested, None), Some((1920, 1080, 75)));
        assert_eq!(mode(&[], &nested, Some("a")), Some((1280, 720, 60)));
        assert_eq!(mode(&[], &[], None), None);
    }
}
