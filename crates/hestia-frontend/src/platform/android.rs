//! Android activity, JNI, and the shared Java helper.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{OnceLock, RwLock};

use hestia_media::VideoCodec;

use super::keyboard::ime_event;
use crate::stream_input::ImeEvent;

static ANDROID_APP: RwLock<Option<android_activity::AndroidApp>> = RwLock::new(None);

/// The activity every Android service here goes through (JNI, the Java
/// helper); the shell hands it over before starting the controller.
pub fn set_android_app(app: android_activity::AndroidApp) {
    *ANDROID_APP.write().unwrap() = Some(app);
}

pub(super) fn android_app() -> Option<android_activity::AndroidApp> {
    ANDROID_APP.read().unwrap().clone()
}

/// Runs `f` with a JNI environment and the Activity, clearing any Java
/// exception it leaves behind (a pending one would abort the next JNI call).
pub(super) fn with_activity(
    f: impl FnOnce(&mut jni::JNIEnv<'_>, &jni::objects::JObject<'_>) -> jni::errors::Result<()>,
) -> Result<(), String> {
    use jni::JavaVM;
    use jni::objects::JObject;

    let app = android_app().ok_or("Android context not available")?;
    // SAFETY: android-activity hands out the process' JavaVM and a global
    // reference to the Activity, both valid for the life of the app.
    let vm = unsafe { JavaVM::from_raw(app.vm_as_ptr().cast()) }.map_err(|e| e.to_string())?;
    let mut env = vm.attach_current_thread().map_err(|e| e.to_string())?;
    let activity = unsafe { JObject::from_raw(app.activity_as_ptr().cast()) };
    let result = f(&mut *env, &activity);
    if result.is_err() && env.exception_check().unwrap_or(false) {
        let _ = env.exception_describe();
        let _ = env.exception_clear();
    }
    result.map_err(|e| e.to_string())
}

static HELPER: OnceLock<jni::objects::GlobalRef> = OnceLock::new();

/// Runs `f` with HestiaHelper's class, loading it on first use.
pub(super) fn with_helper(
    f: impl FnOnce(&mut jni::JNIEnv<'_>, &jni::objects::JObject<'_>, &jni::objects::JClass<'_>) -> jni::errors::Result<()>,
) -> Result<(), String> {
    with_activity(|env, activity| {
        if HELPER.get().is_none() {
            let class = load_helper(env, activity)?;
            let _ = HELPER.set(class);
        }
        let Some(global) = HELPER.get() else {
            return Ok(());
        };
        let class = jni::objects::JClass::from(env.new_local_ref(global.as_obj())?);
        f(env, activity, &class)
    })
}

pub(crate) fn compressed_audio_summary() -> Result<String, String> {
    use jni::objects::{JString, JValue};

    let mut summary = String::new();
    with_helper(|env, activity, helper| {
        let result = env
            .call_static_method(
                helper,
                "compressedAudioSummary",
                "(Landroid/app/Activity;)Ljava/lang/String;",
                &[JValue::Object(activity)],
            )?
            .l()?;
        summary = env.get_string(&JString::from(result))?.into();
        Ok(())
    })?;
    Ok(summary)
}

/// Cursor mode: hides or restores the Android system pointer while the
/// client draws the host's cursor itself — otherwise the platform arrow is a
/// second cursor on top of the drawn one. The stock `NativeActivity` of a
/// cargo-apk quick build has no such method; the failed call is ignored.
pub(crate) fn set_pointer_hidden(hidden: bool) {
    use jni::objects::JValue;

    let _ = with_activity(|env, activity| {
        env.call_method(
            activity,
            "setPointerHidden",
            "(Z)V",
            &[JValue::Bool(hidden as jni::sys::jboolean)],
        )?;
        Ok(())
    });
}

pub(crate) fn hdr_display_peak_nits() -> Option<u16> {
    let mut peak = None;
    with_helper(|env, activity, class| {
        let nits = env
            .call_static_method(
                class,
                "hdrDisplayPeakNits",
                "(Landroid/app/Activity;)I",
                &[jni::objects::JValue::Object(activity)],
            )?
            .i()?;
        peak = u16::try_from(nits).ok().filter(|v| (100..=10_000).contains(v));
        Ok(())
    })
    .ok()?;
    peak
}

/// Whether the user lets Hestia use the microphone.
pub(crate) fn microphone_allowed() -> bool {
    let mut allowed = false;
    let result = with_helper(|env, activity, class| {
        allowed = env
            .call_static_method(
                class,
                "microphoneAllowed",
                "(Landroid/app/Activity;)Z",
                &[jni::objects::JValue::Object(activity)],
            )?
            .z()?;
        Ok(())
    });
    if let Err(e) = result {
        log::warn!("reading the microphone permission failed: {e}");
    }
    allowed
}

/// Has Android ask the user for the microphone. It shows nothing once they
/// refused for good; a stream then says what to do.
pub(crate) fn request_microphone() {
    let result = with_helper(|env, activity, class| {
        env.call_static_method(
            class,
            "requestMicrophone",
            "(Landroid/app/Activity;)V",
            &[jni::objects::JValue::Object(activity)],
        )?;
        Ok(())
    });
    if let Err(e) = result {
        log::warn!("asking for the microphone failed: {e}");
    }
}

type VideoDecoders = Vec<(VideoCodec, String)>;

pub(crate) fn hdr_display_luminance() -> String {
    use jni::objects::{JString, JValue};

    let mut luminance = "unavailable".to_owned();
    let _ = with_helper(|env, activity, helper| {
        let value = env
            .call_static_method(
                helper,
                "describeHdrLuminance",
                "(Landroid/app/Activity;)Ljava/lang/String;",
                &[JValue::Object(activity)],
            )?
            .l()?;
        luminance = env.get_string(&JString::from(value))?.into();
        Ok(())
    });
    luminance
}

/// Whether the display shows HDR10 in its current mode; true when unknown.
pub(crate) fn display_supports_hdr10() -> bool {
    let mut supported = true;
    let _ = with_helper(|env, activity, helper| {
        supported = env
            .call_static_method(
                helper,
                "displaySupportsHdr10",
                "(Landroid/app/Activity;)Z",
                &[jni::objects::JValue::Object(activity)],
            )?
            .z()?;
        Ok(())
    });
    supported
}

/// SDR candidates in Auto order, checked for the requested size and frame rate.
pub fn video_decoders(width: u32, height: u32, fps: u32) -> Result<VideoDecoders, String> {
    stream_video_decoders(width, height, fps, false).map(|(decoders, _, _)| decoders)
}

/// Prefer an HDR10 decoder for each codec when the stream and display support HDR10.
/// Return the chosen components and the codecs that support HDR10 and HDR10+.
pub(crate) fn stream_video_decoders(
    width: u32,
    height: u32,
    fps: u32,
    hdr: bool,
) -> Result<(VideoDecoders, Vec<VideoCodec>, Vec<VideoCodec>), String> {
    use jni::objects::{JString, JValue};

    let mut decoders = Vec::new();
    let mut ten_bit = Vec::new();
    let mut hdr10plus = Vec::new();
    with_helper(|env, activity, helper| {
        let hdr10 = hdr
            && env
                .call_static_method(
                    helper,
                    "displaySupportsHdr10",
                    "(Landroid/app/Activity;)Z",
                    &[JValue::Object(activity)],
                )?
                .z()?;
        for (codec, mime) in [
            (VideoCodec::Hevc, "video/hevc"),
            (VideoCodec::H264, "video/avc"),
            (VideoCodec::Av1, "video/av01"),
        ] {
            let mime = env.new_string(mime)?;
            let try_hdr10 = hdr10 && matches!(codec, VideoCodec::Hevc | VideoCodec::Av1);
            for require_hdr10 in [true, false].into_iter().filter(|&require| !require || try_hdr10) {
                let name = env
                    .call_static_method(
                        helper,
                        "findVideoDecoder",
                        "(Ljava/lang/String;IIIZ)Ljava/lang/String;",
                        &[
                            JValue::Object(&mime),
                            JValue::Int(width as i32),
                            JValue::Int(height as i32),
                            JValue::Int(fps as i32),
                            JValue::Bool(require_hdr10.into()),
                        ],
                    )?
                    .l()?;
                if !name.is_null() {
                    let name = JString::from(name);
                    decoders.push((codec, env.get_string(&name)?.into()));
                    if require_hdr10 {
                        ten_bit.push(codec);
                        if env
                            .call_static_method(
                                helper,
                                "supportsHdr10Plus",
                                "(Landroid/app/Activity;Ljava/lang/String;Ljava/lang/String;)Z",
                                &[JValue::Object(activity), JValue::Object(&mime), JValue::Object(&name)],
                            )?
                            .z()?
                        {
                            hdr10plus.push(codec);
                        }
                    }
                    break;
                }
            }
        }
        Ok(())
    })?;
    Ok((decoders, ten_bit, hdr10plus))
}

pub(crate) fn dolby_vision81_decoder(width: u32, height: u32, fps: u32) -> Option<(String, u8)> {
    use jni::objects::{JString, JValue};

    let level = hestia_core::stream::dolby_vision::level(width, height, fps)?;
    let mut decoder = None;
    if let Err(error) = with_helper(|env, activity, helper| {
        let name = env
            .call_static_method(
                helper,
                "findDolbyVision81Decoder",
                "(Landroid/app/Activity;IIII)Ljava/lang/String;",
                &[
                    JValue::Object(activity),
                    JValue::Int(width as i32),
                    JValue::Int(height as i32),
                    JValue::Int(fps as i32),
                    JValue::Int(i32::from(level)),
                ],
            )?
            .l()?;
        if !name.is_null() {
            decoder = Some((env.get_string(&JString::from(name))?.into(), level));
        }
        Ok(())
    }) {
        log::warn!("could not check Android Dolby Vision Profile 8.1: {error}");
    }
    decoder
}

/// Loads HestiaHelper from the dex built by build.rs (embedded here) and
/// registers its native methods.
fn load_helper(
    env: &mut jni::JNIEnv<'_>,
    activity: &jni::objects::JObject<'_>,
) -> jni::errors::Result<jni::objects::GlobalRef> {
    use jni::objects::{JClass, JValue};

    static DEX: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/classes.dex"));
    // SAFETY: DEX is static and never written; the class loader only reads it.
    let buffer = unsafe { env.new_direct_byte_buffer(DEX.as_ptr().cast_mut(), DEX.len())? };
    let parent = env
        .call_method(activity, "getClassLoader", "()Ljava/lang/ClassLoader;", &[])?
        .l()?;
    let loader = env.new_object(
        "dalvik/system/InMemoryDexClassLoader",
        "(Ljava/nio/ByteBuffer;Ljava/lang/ClassLoader;)V",
        &[JValue::Object(&buffer), JValue::Object(&parent)],
    )?;
    let name = env.new_string("com.mroz59.hestia.HestiaHelper")?;
    let class = env
        .call_method(
            &loader,
            "loadClass",
            "(Ljava/lang/String;)Ljava/lang/Class;",
            &[JValue::Object(&name)],
        )?
        .l()?;
    let class = JClass::from(class);
    let methods = [
        jni::NativeMethod {
            name: "nativeControllerChanged".into(),
            sig: "(IZ)V".into(),
            fn_ptr: native_controller_changed as *mut std::ffi::c_void,
        },
        jni::NativeMethod {
            name: "nativeControllerMotion".into(),
            sig: "(IZFFFI)V".into(),
            fn_ptr: native_controller_motion as *mut std::ffi::c_void,
        },
        jni::NativeMethod {
            name: "nativeCommitText".into(),
            sig: "(Ljava/lang/String;)V".into(),
            fn_ptr: native_commit_text as *mut std::ffi::c_void,
        },
        jni::NativeMethod {
            name: "nativeDeleteBefore".into(),
            sig: "(I)V".into(),
            fn_ptr: native_delete_before as *mut std::ffi::c_void,
        },
        jni::NativeMethod {
            name: "nativeVideoSurface".into(),
            sig: "(Landroid/view/Surface;)V".into(),
            fn_ptr: native_video_surface as *mut std::ffi::c_void,
        },
        jni::NativeMethod {
            name: "nativeDisplayRates".into(),
            sig: "(I[F)V".into(),
            fn_ptr: super::display_rate::native_display_rates as *mut std::ffi::c_void,
        },
    ];
    env.register_native_methods(&class, &methods)?;
    log::info!("Android helper loaded");
    env.new_global_ref(class)
}

extern "system" fn native_controller_changed(
    _env: jni::JNIEnv<'_>,
    _class: jni::objects::JClass<'_>,
    id: jni::sys::jint,
    removed: jni::sys::jboolean,
) {
    super::gamepads::android_devices::changed(id, removed != 0);
}

#[allow(clippy::too_many_arguments)]
extern "system" fn native_controller_motion(
    _env: jni::JNIEnv<'_>,
    _class: jni::objects::JClass<'_>,
    id: jni::sys::jint,
    gyroscope: jni::sys::jboolean,
    x: jni::sys::jfloat,
    y: jni::sys::jfloat,
    z: jni::sys::jfloat,
    rotation: jni::sys::jint,
) {
    super::gamepads::android_motion(id, gyroscope != 0, [x, y, z], rotation);
}

extern "system" fn native_commit_text(
    mut env: jni::JNIEnv<'_>,
    _class: jni::objects::JClass<'_>,
    text: jni::objects::JString<'_>,
) {
    if let Ok(text) = env.get_string(&text) {
        ime_event(ImeEvent::Text(text.into()));
    }
}

extern "system" fn native_delete_before(
    _env: jni::JNIEnv<'_>,
    _class: jni::objects::JClass<'_>,
    count: jni::sys::jint,
) {
    if count > 0 {
        ime_event(ImeEvent::DeleteBefore(count as usize));
    }
}

/// The rate the app's window asks for while a stream runs, 0 for none.
static WINDOW_RATE: AtomicU32 = AtomicU32::new(0);

/// Also with Direct video on, which can fall back to the window while a
/// stream runs. Its surface asks for itself.
pub(super) fn set_stream_fps(fps: u32) {
    let rate = super::display_rate::window_rate(fps);
    WINDOW_RATE.store(rate, Ordering::Relaxed);
    ask_window_rate(rate);
}

/// The app has a new window (it came back from the background), which has not
/// asked for a rate yet.
pub fn android_window_created() {
    let rate = WINDOW_RATE.load(Ordering::Relaxed);
    if rate > 0 {
        ask_window_rate(rate);
    }
}

fn ask_window_rate(rate: u32) {
    use jni::objects::{JObject, JValue};

    let Some(window) = android_app().and_then(|app| app.native_window()) else {
        return;
    };
    let result = with_helper(|env, _, helper| {
        // SAFETY: the environment is this thread's, and the call returns a new
        // local reference to a Surface.
        let surface = unsafe { JObject::from_raw(window.to_surface(env.get_raw().cast()).cast()) };
        env.call_static_method(
            helper,
            "askFrameRate",
            "(Landroid/view/Surface;I)V",
            &[JValue::Object(&surface), JValue::Int(rate as i32)],
        )?;
        env.call_method(&surface, "release", "()V", &[])?;
        Ok(())
    });
    if let Err(e) = result {
        log::warn!("asking for a display rate failed: {e}");
    }
}

/// The direct video surface appeared or went away (UI thread; the decoder
/// thread picks it up).
extern "system" fn native_video_surface(
    env: jni::JNIEnv<'_>,
    _class: jni::objects::JClass<'_>,
    surface: jni::objects::JObject<'_>,
) {
    // SAFETY: called by the VM on this thread with its JNIEnv and a local
    // reference to a Surface, or null.
    unsafe {
        hestia_media::direct_video::set_surface_from_java(env.get_raw().cast(), surface.as_raw().cast());
    }
}
