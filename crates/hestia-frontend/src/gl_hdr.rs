//! A 10-bit EGL window surface for HDR video on Linux: the GL side of the
//! video subsurface the app puts below its window (the Wayland side, with
//! the surface's colour description, is the app's).
//!
//! It has an OpenGL ES 3 context of its own on the window's EGL display,
//! with a 10-bit (`RGB10_A2`) window config, so the toolkit's context, its
//! config and its GL state are never touched. Each picture: the window's
//! context is put aside, this one made current, the picture converted with
//! [`YuvPass::draw_p010`] and copied into the surface placed as the video scale says, the
//! buffer swapped (which commits the subsurface), and the window's context
//! put back. The swap never waits for a refresh (swap interval 0): the
//! subsurface is desynchronised, so the compositor takes its buffer on its
//! own.
//!
//! Sample values stay as the stream encodes them (PQ, BT.2020); the
//! compositor is told so through the surface's colour description.

use std::ffi::{CStr, c_void};
use std::ptr::{self, NonNull};

use crate::gl_dmabuf::symbol;
use crate::gl_yuv::{Nv12Images, P010Planes, VideoScale, YuvPass};

type EglDisplay = *mut c_void;
type EglConfig = *mut c_void;
type EglContext = *mut c_void;
type EglSurface = *mut c_void;
type EglInt = i32;
type EglBoolean = u32;
type EglEnum = u32;

const EGL_NONE: EglInt = 0x3038;
const EGL_RED_SIZE: EglInt = 0x3024;
const EGL_GREEN_SIZE: EglInt = 0x3023;
const EGL_BLUE_SIZE: EglInt = 0x3022;
const EGL_ALPHA_SIZE: EglInt = 0x3021;
const EGL_SURFACE_TYPE: EglInt = 0x3033;
const EGL_WINDOW_BIT: EglInt = 0x0004;
const EGL_RENDERABLE_TYPE: EglInt = 0x3040;
const EGL_OPENGL_ES3_BIT: EglInt = 0x0040;
const EGL_CONTEXT_MAJOR_VERSION: EglInt = 0x3098;
const EGL_OPENGL_ES_API: EglEnum = 0x30A0;
const EGL_DRAW: EglInt = 0x3059;
const EGL_READ: EglInt = 0x305A;

/// The EGL and libwayland-egl entry points used here.
#[derive(Clone, Copy)]
struct Fns {
    get_current_display: unsafe extern "C" fn() -> EglDisplay,
    get_current_context: unsafe extern "C" fn() -> EglContext,
    get_current_surface: unsafe extern "C" fn(EglInt) -> EglSurface,
    query_api: unsafe extern "C" fn() -> EglEnum,
    bind_api: unsafe extern "C" fn(EglEnum) -> EglBoolean,
    choose_config: unsafe extern "C" fn(EglDisplay, *const EglInt, *mut EglConfig, EglInt, *mut EglInt) -> EglBoolean,
    get_config_attrib: unsafe extern "C" fn(EglDisplay, EglConfig, EglInt, *mut EglInt) -> EglBoolean,
    create_context: unsafe extern "C" fn(EglDisplay, EglConfig, EglContext, *const EglInt) -> EglContext,
    destroy_context: unsafe extern "C" fn(EglDisplay, EglContext) -> EglBoolean,
    create_window_surface: unsafe extern "C" fn(EglDisplay, EglConfig, *mut c_void, *const EglInt) -> EglSurface,
    destroy_surface: unsafe extern "C" fn(EglDisplay, EglSurface) -> EglBoolean,
    make_current: unsafe extern "C" fn(EglDisplay, EglSurface, EglSurface, EglContext) -> EglBoolean,
    swap_buffers: unsafe extern "C" fn(EglDisplay, EglSurface) -> EglBoolean,
    swap_interval: unsafe extern "C" fn(EglDisplay, EglInt) -> EglBoolean,
    get_proc_address: unsafe extern "C" fn(*const std::ffi::c_char) -> *const c_void,
    get_error: unsafe extern "C" fn() -> EglInt,
    window_create: unsafe extern "C" fn(*mut c_void, i32, i32) -> *mut c_void,
    window_resize: unsafe extern "C" fn(*mut c_void, i32, i32, i32, i32),
    window_destroy: unsafe extern "C" fn(*mut c_void),
}

impl Fns {
    fn load() -> Result<Self, String> {
        // SAFETY: dlopen/dlsym with NUL-terminated names; each symbol is
        // typed with its C signature. The libraries stay loaded (never
        // closed), so the pointers stay valid.
        unsafe {
            let egl = libc::dlopen(c"libEGL.so.1".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
            if egl.is_null() {
                return Err("libEGL.so.1 is not available".into());
            }
            let wl = libc::dlopen(c"libwayland-egl.so.1".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
            if wl.is_null() {
                return Err("libwayland-egl.so.1 is not available".into());
            }
            macro_rules! load {
                ($lib:expr, $name:literal) => {
                    symbol($lib, $name).ok_or_else(|| format!("{:?} is missing", $name))?
                };
            }
            Ok(Self {
                get_current_display: load!(egl, c"eglGetCurrentDisplay"),
                get_current_context: load!(egl, c"eglGetCurrentContext"),
                get_current_surface: load!(egl, c"eglGetCurrentSurface"),
                query_api: load!(egl, c"eglQueryAPI"),
                bind_api: load!(egl, c"eglBindAPI"),
                choose_config: load!(egl, c"eglChooseConfig"),
                get_config_attrib: load!(egl, c"eglGetConfigAttrib"),
                create_context: load!(egl, c"eglCreateContext"),
                destroy_context: load!(egl, c"eglDestroyContext"),
                create_window_surface: load!(egl, c"eglCreateWindowSurface"),
                destroy_surface: load!(egl, c"eglDestroySurface"),
                make_current: load!(egl, c"eglMakeCurrent"),
                swap_buffers: load!(egl, c"eglSwapBuffers"),
                swap_interval: load!(egl, c"eglSwapInterval"),
                get_proc_address: load!(egl, c"eglGetProcAddress"),
                get_error: load!(egl, c"eglGetError"),
                window_create: load!(wl, c"wl_egl_window_create"),
                window_resize: load!(wl, c"wl_egl_window_resize"),
                window_destroy: load!(wl, c"wl_egl_window_destroy"),
            })
        }
    }
}

/// Whatever was current on this thread, put back on drop.
struct Current {
    fns: Fns,
    display: EglDisplay,
    draw: EglSurface,
    read: EglSurface,
    context: EglContext,
    api: EglEnum,
}

impl Current {
    fn save(fns: Fns) -> Self {
        // SAFETY: plain queries of this thread's EGL state.
        unsafe {
            Self {
                fns,
                display: (fns.get_current_display)(),
                draw: (fns.get_current_surface)(EGL_DRAW),
                read: (fns.get_current_surface)(EGL_READ),
                context: (fns.get_current_context)(),
                api: (fns.query_api)(),
            }
        }
    }
}

impl Drop for Current {
    fn drop(&mut self) {
        // SAFETY: the objects were current on this thread a moment ago and
        // are still alive (the toolkit owns them). With none current there
        // is no display to restore on.
        unsafe {
            (self.fns.bind_api)(self.api);
            if !self.display.is_null() {
                (self.fns.make_current)(self.display, self.draw, self.read, self.context);
            }
        }
    }
}

/// A 10-bit picture for [`TenBitSurface::show`].
pub enum TenBitPicture<'a> {
    /// Copied into memory.
    Planes(&'a P010Planes<'a>),
    /// A decoder's 10-bit planes as EGL images (`R16` and `GR1616`, or three
    /// `R16`): no copy.
    Images(&'a Nv12Images),
}

/// A 10-bit EGL window surface on a Wayland surface, with its own GL
/// context and video pass. Use it on the thread that made it, with the
/// window's EGL display alive.
pub struct TenBitSurface {
    fns: Fns,
    display: EglDisplay,
    context: EglContext,
    surface: EglSurface,
    window: NonNull<c_void>,
    size: (u32, u32),
    pass: Option<YuvPass>,
    /// The config's bits per channel, for the log.
    pub bits: (EglInt, EglInt, EglInt, EglInt),
}

impl TenBitSurface {
    /// On the EGL display current on this thread (the window's).
    ///
    /// # Safety
    ///
    /// `wl_surface` must be a live `wl_surface` of the Wayland display that
    /// EGL display is on, outliving this; nothing else may attach buffers
    /// to it while this lives.
    pub unsafe fn new(wl_surface: NonNull<c_void>, size: (u32, u32)) -> Result<Self, String> {
        let fns = Fns::load()?;
        let saved = Current::save(fns);
        let display = saved.display;
        if display.is_null() {
            return Err("the window does not render through EGL".into());
        }
        let (w, h) = (size.0.max(1) as i32, size.1.max(1) as i32);
        // SAFETY: EGL calls on a live display; every pointer passed is a
        // local array or an object created here. On failure, what was made
        // is destroyed before returning.
        unsafe {
            let wanted = [
                EGL_SURFACE_TYPE,
                EGL_WINDOW_BIT,
                EGL_RENDERABLE_TYPE,
                EGL_OPENGL_ES3_BIT,
                EGL_RED_SIZE,
                10,
                EGL_GREEN_SIZE,
                10,
                EGL_BLUE_SIZE,
                10,
                EGL_NONE,
            ];
            let mut configs = [ptr::null_mut(); 64];
            let mut count = 0;
            if (fns.choose_config)(display, wanted.as_ptr(), configs.as_mut_ptr(), 64, &mut count) == 0 {
                return Err(format!("eglChooseConfig failed ({:#x})", (fns.get_error)()));
            }
            let attrib = |config, name| {
                let mut v = 0;
                (fns.get_config_attrib)(display, config, name, &mut v);
                v
            };
            // Exactly 10 bits per colour (eglChooseConfig also lists wider
            // ones, sorted first): the buffer is then 2101010.
            let Some(&config) = configs[..count.max(0) as usize].iter().find(|&&c| {
                attrib(c, EGL_RED_SIZE) == 10 && attrib(c, EGL_GREEN_SIZE) == 10 && attrib(c, EGL_BLUE_SIZE) == 10
            }) else {
                return Err("no 10-bit window config for OpenGL ES 3 on this EGL display".into());
            };
            let bits = (
                attrib(config, EGL_RED_SIZE),
                attrib(config, EGL_GREEN_SIZE),
                attrib(config, EGL_BLUE_SIZE),
                attrib(config, EGL_ALPHA_SIZE),
            );
            if (fns.bind_api)(EGL_OPENGL_ES_API) == 0 {
                return Err("EGL has no OpenGL ES".into());
            }
            let context_attributes = [EGL_CONTEXT_MAJOR_VERSION, 3, EGL_NONE];
            let context = (fns.create_context)(display, config, ptr::null_mut(), context_attributes.as_ptr());
            if context.is_null() {
                return Err(format!(
                    "creating an OpenGL ES 3 context failed ({:#x})",
                    (fns.get_error)()
                ));
            }
            let window = (fns.window_create)(wl_surface.as_ptr(), w, h);
            let Some(window) = NonNull::new(window) else {
                (fns.destroy_context)(display, context);
                return Err("wl_egl_window_create failed".into());
            };
            let surface = (fns.create_window_surface)(display, config, window.as_ptr(), [EGL_NONE].as_ptr());
            if surface.is_null() {
                let error = (fns.get_error)();
                (fns.window_destroy)(window.as_ptr());
                (fns.destroy_context)(display, context);
                return Err(format!("creating the 10-bit window surface failed ({error:#x})"));
            }
            let mut this = Self {
                fns,
                display,
                context,
                surface,
                window,
                size: (w as u32, h as u32),
                pass: None,
                bits,
            };
            if (fns.make_current)(display, surface, surface, context) == 0 {
                return Err(format!(
                    "making the 10-bit context current failed ({:#x})",
                    (fns.get_error)()
                ));
            }
            // Never wait for a refresh in the swap: the subsurface is
            // desynchronised and the compositor latches it on its own.
            (fns.swap_interval)(display, 0);
            let get = |name: &CStr| (fns.get_proc_address)(name.as_ptr());
            let pass = YuvPass::new(&get)?;
            if !pass.draws_ten_bit() {
                return Err("the 10-bit context has no 16-bit textures".into());
            }
            this.pass = Some(pass);
            drop(saved);
            Ok(this)
        }
    }

    /// Converts `picture` and shows it in a `window`-sized buffer (pixels),
    /// placed as `scale` says; the swap commits the surface. `after_draw`
    /// runs with this surface's context current once the picture is drawn
    /// (a DMA-BUF's read fence goes there); its result is returned. Puts back
    /// whatever context was current.
    pub fn show<R>(
        &mut self,
        picture: TenBitPicture<'_>,
        window: (u32, u32),
        scale: VideoScale,
        after_draw: impl FnOnce() -> R,
    ) -> Result<R, String> {
        let _saved = Current::save(self.fns);
        let window = self.start(window)?;
        let pass = self.pass.as_mut().ok_or("no 10-bit video pass")?;
        match picture {
            TenBitPicture::Planes(planes) => pass.draw_p010(planes)?,
            TenBitPicture::Images(images) => pass.draw_p010_images(images)?,
        };
        pass.present_ten_bit(window, scale)?;
        let after = after_draw();
        self.swap()?;
        Ok(after)
    }

    /// Shows the last picture again, for a window whose size or `scale`
    /// changed.
    pub fn show_again(&mut self, window: (u32, u32), scale: VideoScale) -> Result<(), String> {
        let _saved = Current::save(self.fns);
        let window = self.start(window)?;
        self.pass
            .as_ref()
            .ok_or("no 10-bit video pass")?
            .present_ten_bit(window, scale)?;
        self.swap()
    }

    /// Makes this surface's context current with a `window`-sized buffer, and
    /// returns that size (never zero).
    fn start(&mut self, window: (u32, u32)) -> Result<(u32, u32), String> {
        let window = (window.0.max(1), window.1.max(1));
        let fns = self.fns;
        // SAFETY: this surface's own objects, alive while it is.
        unsafe {
            if window != self.size {
                (fns.window_resize)(self.window.as_ptr(), window.0 as i32, window.1 as i32, 0, 0);
                self.size = window;
            }
            if (fns.make_current)(self.display, self.surface, self.surface, self.context) == 0 {
                return Err(format!(
                    "making the 10-bit context current failed ({:#x})",
                    (fns.get_error)()
                ));
            }
        }
        Ok(window)
    }

    /// Commits what was drawn since [`Self::start`].
    fn swap(&self) -> Result<(), String> {
        let fns = self.fns;
        // SAFETY: this surface's own objects, alive while it is.
        unsafe {
            if (fns.swap_buffers)(self.display, self.surface) == 0 {
                return Err(format!("swapping the 10-bit surface failed ({:#x})", (fns.get_error)()));
            }
        }
        Ok(())
    }
}

impl Drop for TenBitSurface {
    fn drop(&mut self) {
        let _saved = Current::save(self.fns);
        let fns = self.fns;
        // SAFETY: this surface's own objects; the pass's GL names are
        // deleted with its context current, then the context released
        // before the objects go.
        unsafe {
            if (fns.make_current)(self.display, self.surface, self.surface, self.context) != 0
                && let Some(mut pass) = self.pass.take()
            {
                pass.delete();
            }
            (fns.make_current)(self.display, ptr::null_mut(), ptr::null_mut(), ptr::null_mut());
            (fns.destroy_surface)(self.display, self.surface);
            (fns.window_destroy)(self.window.as_ptr());
            (fns.destroy_context)(self.display, self.context);
        }
    }
}
