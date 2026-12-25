//! DMA-BUF pictures into EGL images, for the desktop GL renderer (Linux).
//!
//! A hardware decoder (VA-API) hands over NV12 pictures in GPU memory as
//! DMA-BUFs ([`DmabufPicture`]). Each becomes two EGL images on the window's
//! EGL display, `R8` for luma and `GR88` for the interleaved chroma (with
//! their format modifiers, and compression planes when the driver has
//! them), which [`YuvPass::draw_nv12`](crate::gl_yuv::YuvPass::draw_nv12)
//! samples like any texture. Nothing is copied.
//!
//! EGL is loaded at run time from `libEGL.so.1` (the library the toolkit's
//! EGL context already uses), so building needs no EGL development files.
//! A window that does not render through EGL (X11 with GLX) has no importer:
//! hardware-decoded pictures are copied instead.

use std::ffi::{CStr, c_char, c_void};
use std::path::PathBuf;
use std::ptr;

use hestia_media::native_picture::{DmabufPicture, DmabufPlane};

type EglDisplay = *mut c_void;
type EglImage = *mut c_void;
type EglSync = *mut c_void;
type EglInt = i32;
type EglAttrib = isize;

const EGL_NONE: EglInt = 0x3038;
const EGL_HEIGHT: EglInt = 0x3056;
const EGL_WIDTH: EglInt = 0x3057;
const EGL_EXTENSIONS: EglInt = 0x3055;
const EGL_DEVICE_EXT: EglInt = 0x322C;
const EGL_LINUX_DMA_BUF_EXT: u32 = 0x3270;
const EGL_SYNC_FENCE_KHR: u32 = 0x30F9;
const EGL_SYNC_FLUSH_COMMANDS_BIT_KHR: EglInt = 0x0001;
const EGL_CONDITION_SATISFIED_KHR: EglInt = 0x30F6;
const EGL_TIMEOUT_EXPIRED_KHR: EglInt = 0x30F5;
const EGL_LINUX_DRM_FOURCC_EXT: EglInt = 0x3271;
const EGL_DRM_RENDER_NODE_FILE_EXT: EglInt = 0x3377;

/// `EGL_DMA_BUF_PLANEn_{FD, OFFSET, PITCH, MODIFIER_LO, MODIFIER_HI}_EXT`
/// for planes 0 and 1 (the main plane and its compression plane).
const PLANE_ATTRIBS: [[EglInt; 5]; 2] = [
    [0x3272, 0x3273, 0x3274, 0x3443, 0x3444],
    [0x3275, 0x3276, 0x3277, 0x3445, 0x3446],
];

const DRM_FORMAT_R8: u32 = u32::from_le_bytes(*b"R8  ");
const DRM_FORMAT_GR88: u32 = u32::from_le_bytes(*b"GR88");
/// 10-bit planes: 16-bit luma (and U and V on their own), and P010's 16-bit
/// chroma pairs (U low, V high).
const DRM_FORMAT_R16: u32 = u32::from_le_bytes(*b"R16 ");
const DRM_FORMAT_GR1616: u32 = u32::from_le_bytes(*b"GR32");
const DRM_FORMAT_MOD_LINEAR: u64 = 0;
const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

type GetCurrentDisplay = unsafe extern "C" fn() -> EglDisplay;
type QueryString = unsafe extern "C" fn(EglDisplay, EglInt) -> *const c_char;
type GetProcAddress = unsafe extern "C" fn(*const c_char) -> *mut c_void;
type GetError = unsafe extern "C" fn() -> EglInt;
type CreateImage = unsafe extern "C" fn(EglDisplay, *mut c_void, u32, *mut c_void, *const EglInt) -> EglImage;
type DestroyImage = unsafe extern "C" fn(EglDisplay, EglImage) -> u32;
type CreateSync = unsafe extern "C" fn(EglDisplay, u32, *const EglInt) -> EglSync;
type ClientWaitSync = unsafe extern "C" fn(EglDisplay, EglSync, EglInt, u64) -> EglInt;
type DestroySync = unsafe extern "C" fn(EglDisplay, EglSync) -> u32;
type QueryModifiers = unsafe extern "C" fn(EglDisplay, EglInt, EglInt, *mut u64, *mut u32, *mut EglInt) -> u32;
type QueryDisplayAttrib = unsafe extern "C" fn(EglDisplay, EglInt, *mut EglAttrib) -> u32;
type QueryDeviceString = unsafe extern "C" fn(*mut c_void, EglInt) -> *const c_char;

/// Imports DMA-BUF pictures on the EGL display current when it was made.
pub struct DmabufImporter {
    display: EglDisplay,
    create_image: CreateImage,
    destroy_image: DestroyImage,
    create_sync: CreateSync,
    wait_sync: ClientWaitSync,
    destroy_sync: DestroySync,
    get_error: GetError,
    /// `EGL_EXT_image_dma_buf_import_modifiers`: tiled and compressed
    /// buffers can be imported.
    modifiers: bool,
    /// Linear `R16` images can be imported and sampled as ordinary textures:
    /// 10-bit pictures with separate chroma planes.
    pub linear_r16: bool,
    /// The display's GPU, for decoding on the same one.
    pub render_node: Option<PathBuf>,
}

fn has_extension(list: *const c_char, name: &str) -> bool {
    if list.is_null() {
        return false;
    }
    // SAFETY: EGL extension strings are NUL-terminated and static.
    unsafe { CStr::from_ptr(list) }
        .to_string_lossy()
        .split_whitespace()
        .any(|e| e == name)
}

/// Looks `name` up in an already loaded `libEGL.so.1`.
pub(crate) unsafe fn symbol<T: Copy>(lib: *mut c_void, name: &CStr) -> Option<T> {
    // SAFETY: `lib` is a dlopen handle; the caller names the right type.
    let p = unsafe { libc::dlsym(lib, name.as_ptr()) };
    (!p.is_null()).then(|| unsafe { std::mem::transmute_copy::<*mut c_void, T>(&p) })
}

impl DmabufImporter {
    /// Checks the current EGL display; call with the window's GL context
    /// current.
    pub fn new() -> Result<Self, String> {
        // SAFETY: dlopen/dlsym with NUL-terminated names; every function is
        // called with the signature the EGL specification gives it.
        unsafe {
            let lib = libc::dlopen(c"libEGL.so.1".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
            if lib.is_null() {
                return Err("libEGL.so.1 is not available".into());
            }
            let missing = |name: &str| format!("{name} is unavailable");
            let get_current_display: GetCurrentDisplay =
                symbol(lib, c"eglGetCurrentDisplay").ok_or_else(|| missing("eglGetCurrentDisplay"))?;
            let query_string: QueryString = symbol(lib, c"eglQueryString").ok_or_else(|| missing("eglQueryString"))?;
            let get_proc_address: GetProcAddress =
                symbol(lib, c"eglGetProcAddress").ok_or_else(|| missing("eglGetProcAddress"))?;
            let get_error: GetError = symbol(lib, c"eglGetError").ok_or_else(|| missing("eglGetError"))?;
            let display = get_current_display();
            if display.is_null() {
                return Err("the window does not render through EGL".into());
            }
            let extensions = query_string(display, EGL_EXTENSIONS);
            if !has_extension(extensions, "EGL_EXT_image_dma_buf_import") {
                return Err("EGL_EXT_image_dma_buf_import is missing".into());
            }
            if !has_extension(extensions, "EGL_KHR_fence_sync") {
                return Err("EGL_KHR_fence_sync is missing".into());
            }
            let modifiers = has_extension(extensions, "EGL_EXT_image_dma_buf_import_modifiers");
            let proc_address = |name: &CStr| {
                let p = get_proc_address(name.as_ptr());
                (!p.is_null()).then_some(p)
            };
            let create_image = proc_address(c"eglCreateImageKHR").ok_or_else(|| missing("eglCreateImageKHR"))?;
            let destroy_image = proc_address(c"eglDestroyImageKHR").ok_or_else(|| missing("eglDestroyImageKHR"))?;
            let create_sync = proc_address(c"eglCreateSyncKHR").ok_or_else(|| missing("eglCreateSyncKHR"))?;
            let wait_sync = proc_address(c"eglClientWaitSyncKHR").ok_or_else(|| missing("eglClientWaitSyncKHR"))?;
            let destroy_sync = proc_address(c"eglDestroySyncKHR").ok_or_else(|| missing("eglDestroySyncKHR"))?;
            let render_node = render_node(display, query_string, &proc_address);
            let linear_r16 = modifiers
                && proc_address(c"eglQueryDmaBufModifiersEXT").is_some_and(|query| {
                    let query = std::mem::transmute::<*mut c_void, QueryModifiers>(query);
                    let found = texture_modifiers(display, query, DRM_FORMAT_R16);
                    found.contains(&DRM_FORMAT_MOD_LINEAR)
                });
            Ok(Self {
                display,
                create_image: std::mem::transmute::<*mut c_void, CreateImage>(create_image),
                destroy_image: std::mem::transmute::<*mut c_void, DestroyImage>(destroy_image),
                create_sync: std::mem::transmute::<*mut c_void, CreateSync>(create_sync),
                wait_sync: std::mem::transmute::<*mut c_void, ClientWaitSync>(wait_sync),
                destroy_sync: std::mem::transmute::<*mut c_void, DestroySync>(destroy_sync),
                get_error,
                modifiers,
                linear_r16,
                render_node,
            })
        }
    }

    /// The picture's luma and chroma as EGL images, for this frame's draw.
    pub fn import(&self, picture: &DmabufPicture) -> Result<ImportedNv12<'_>, String> {
        let (w, h) = (picture.coded_width, picture.coded_height);
        let chroma_size = (w.div_ceil(2), h.div_ceil(2));
        // On a failure, dropping this destroys the images made so far.
        let mut imported = ImportedNv12 {
            importer: self,
            images: [ptr::null_mut(); 2],
            v: None,
        };
        if let Some([y, u, v]) = picture.split_planes() {
            let format = if picture.ten_bit { DRM_FORMAT_R16 } else { DRM_FORMAT_R8 };
            imported.images[0] = self.image(format, (w, h), y, None)?;
            imported.images[1] = self.image(format, chroma_size, u, None)?;
            imported.v = Some(self.image(format, chroma_size, v, None)?);
            return Ok(imported);
        }
        let [(y, y_aux), (uv, uv_aux)] = picture
            .luma_chroma()
            .ok_or_else(|| format!("a DMA-BUF picture with {} planes", picture.planes.len()))?;
        let (luma_format, chroma_format) = if picture.ten_bit {
            (DRM_FORMAT_R16, DRM_FORMAT_GR1616)
        } else {
            (DRM_FORMAT_R8, DRM_FORMAT_GR88)
        };
        imported.images[0] = self.image(luma_format, (w, h), y, y_aux)?;
        imported.images[1] = self.image(chroma_format, chroma_size, uv, uv_aux)?;
        Ok(imported)
    }

    /// Inserts a fence after the draw that sampled the imported video frame.
    pub fn read_fence(&self) -> Result<DmabufReadFence, String> {
        // SAFETY: the draw's EGL context is still current on this thread.
        let sync = unsafe { (self.create_sync)(self.display, EGL_SYNC_FENCE_KHR, ptr::null()) };
        if sync.is_null() {
            return Err("eglCreateSyncKHR failed for the video read fence".into());
        }
        Ok(DmabufReadFence {
            display: self.display,
            sync,
            wait: self.wait_sync,
            destroy: self.destroy_sync,
        })
    }

    fn image(
        &self,
        fourcc: u32,
        (width, height): (u32, u32),
        main: DmabufPlane,
        aux: Option<DmabufPlane>,
    ) -> Result<EglImage, String> {
        let mut attribs = vec![
            EGL_WIDTH,
            width as EglInt,
            EGL_HEIGHT,
            height as EglInt,
            EGL_LINUX_DRM_FOURCC_EXT,
            fourcc as EglInt,
        ];
        for (plane, names) in std::iter::once(main).chain(aux).zip(PLANE_ATTRIBS) {
            attribs.extend([
                names[0],
                plane.fd,
                names[1],
                plane.offset as EglInt,
                names[2],
                plane.pitch as EglInt,
            ]);
            if plane.modifier != DRM_FORMAT_MOD_INVALID {
                if self.modifiers {
                    attribs.extend([
                        names[3],
                        plane.modifier as u32 as EglInt,
                        names[4],
                        (plane.modifier >> 32) as u32 as EglInt,
                    ]);
                } else if plane.modifier != DRM_FORMAT_MOD_LINEAR {
                    return Err(format!(
                        "a tiled picture (modifier {:#x}) without EGL_EXT_image_dma_buf_import_modifiers",
                        plane.modifier
                    ));
                }
            }
        }
        attribs.push(EGL_NONE);
        // SAFETY: the attribute list is EGL_NONE-terminated; the fds are
        // valid while the picture lives (EGL duplicates what it keeps).
        let image = unsafe {
            (self.create_image)(
                self.display,
                ptr::null_mut(),
                EGL_LINUX_DMA_BUF_EXT,
                ptr::null_mut(),
                attribs.as_ptr(),
            )
        };
        if image.is_null() {
            // SAFETY: a plain query.
            let error = unsafe { (self.get_error)() };
            return Err(format!(
                "eglCreateImageKHR failed ({error:#x}) for a {width}x{height} {:?} plane, modifier {:#x}",
                String::from_utf8_lossy(&fourcc.to_le_bytes()),
                main.modifier
            ));
        }
        Ok(image)
    }
}

/// The modifiers EGL imports `fourcc` with as an ordinary texture; none when
/// it doesn't take the format. The renderer can't sample the external-only
/// ones.
unsafe fn texture_modifiers(display: EglDisplay, query: QueryModifiers, fourcc: u32) -> Vec<u64> {
    let fourcc = fourcc as EglInt;
    let mut count = 0;
    // SAFETY: with no room for any, EGL only counts them; then the arrays
    // have room for `count`.
    unsafe {
        if query(display, fourcc, 0, ptr::null_mut(), ptr::null_mut(), &mut count) == 0 || count <= 0 {
            return Vec::new();
        }
        let (mut modifiers, mut external_only) = (vec![0; count as usize], vec![1; count as usize]);
        let room = count;
        if query(
            display,
            fourcc,
            room,
            modifiers.as_mut_ptr(),
            external_only.as_mut_ptr(),
            &mut count,
        ) == 0
        {
            return Vec::new();
        }
        let found = modifiers.into_iter().zip(external_only).take(count.max(0) as usize);
        found.filter(|&(_, external)| external == 0).map(|(m, _)| m).collect()
    }
}

/// The display's DRM render node (`EGL_EXT_device_query` and
/// `EGL_EXT_device_drm_render_node`), if EGL tells.
unsafe fn render_node(
    display: EglDisplay,
    query_string: QueryString,
    proc_address: &dyn Fn(&CStr) -> Option<*mut c_void>,
) -> Option<PathBuf> {
    // SAFETY: client extensions are queried on EGL_NO_DISPLAY; the device
    // functions are called with their specified signatures.
    unsafe {
        let client = query_string(ptr::null_mut(), EGL_EXTENSIONS);
        if !has_extension(client, "EGL_EXT_device_query") && !has_extension(client, "EGL_EXT_device_base") {
            return None;
        }
        let query_display: QueryDisplayAttrib =
            std::mem::transmute::<*mut c_void, QueryDisplayAttrib>(proc_address(c"eglQueryDisplayAttribEXT")?);
        let query_device: QueryDeviceString =
            std::mem::transmute::<*mut c_void, QueryDeviceString>(proc_address(c"eglQueryDeviceStringEXT")?);
        let mut device: EglAttrib = 0;
        if query_display(display, EGL_DEVICE_EXT, &mut device) == 0 || device == 0 {
            return None;
        }
        let device = device as *mut c_void;
        if !has_extension(query_device(device, EGL_EXTENSIONS), "EGL_EXT_device_drm_render_node") {
            return None;
        }
        let node = query_device(device, EGL_DRM_RENDER_NODE_FILE_EXT);
        (!node.is_null()).then(|| PathBuf::from(CStr::from_ptr(node).to_string_lossy().into_owned()))
    }
}

/// Completion of an EGL context's reads from a decoded frame.
pub struct DmabufReadFence {
    display: EglDisplay,
    sync: EglSync,
    wait: ClientWaitSync,
    destroy: DestroySync,
}

impl DmabufReadFence {
    /// Flushes queued work if needed and polls the fence without waiting for it.
    pub fn signaled(&self) -> Result<bool, String> {
        // SAFETY: the sync belongs to this display and has not been destroyed.
        let result = unsafe { (self.wait)(self.display, self.sync, EGL_SYNC_FLUSH_COMMANDS_BIT_KHR, 0) };
        match result {
            EGL_CONDITION_SATISFIED_KHR => Ok(true),
            EGL_TIMEOUT_EXPIRED_KHR => Ok(false),
            _ => Err("eglClientWaitSyncKHR failed for the video read fence".into()),
        }
    }

    /// Waits up to `timeout` for the reads to finish (for a fence of a
    /// context whose work a `glFinish` in another context doesn't cover).
    pub fn wait(&self, timeout: std::time::Duration) -> Result<bool, String> {
        let nanos = u64::try_from(timeout.as_nanos()).unwrap_or(u64::MAX);
        // SAFETY: as in `signaled`.
        let result = unsafe { (self.wait)(self.display, self.sync, EGL_SYNC_FLUSH_COMMANDS_BIT_KHR, nanos) };
        match result {
            EGL_CONDITION_SATISFIED_KHR => Ok(true),
            EGL_TIMEOUT_EXPIRED_KHR => Ok(false),
            _ => Err("eglClientWaitSyncKHR failed for the video read fence".into()),
        }
    }
}

impl Drop for DmabufReadFence {
    fn drop(&mut self) {
        // SAFETY: created on this display and destroyed once.
        unsafe { (self.destroy)(self.display, self.sync) };
    }
}

/// A picture's EGL images; destroyed when dropped (textures they were
/// bound to keep the memory until they are respecified).
pub struct ImportedNv12<'a> {
    importer: &'a DmabufImporter,
    /// Luma (`R8`), chroma (`GR88`); for 10-bit pictures `R16`, `GR1616`, or
    /// `R16` luma and U when `v` is separate.
    pub images: [*mut c_void; 2],
    /// V on its own (`R16`), for 10-bit planar pictures.
    pub v: Option<*mut c_void>,
}

impl Drop for ImportedNv12<'_> {
    fn drop(&mut self) {
        for image in self.images.into_iter().chain(self.v).filter(|i| !i.is_null()) {
            // SAFETY: images this importer created, destroyed once.
            unsafe { (self.importer.destroy_image)(self.importer.display, image) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_modifiers_for_ordinary_textures_count() {
        /// R16: a tiled modifier, and linear ones for external textures
        /// only. Anything else: linear.
        unsafe extern "C" fn query(
            _: EglDisplay,
            fourcc: EglInt,
            room: EglInt,
            modifiers: *mut u64,
            external_only: *mut u32,
            count: *mut EglInt,
        ) -> u32 {
            let known: &[(u64, u32)] = match fourcc as u32 {
                DRM_FORMAT_R16 => &[(7, 0), (DRM_FORMAT_MOD_LINEAR, 1)],
                DRM_FORMAT_R8 => &[(DRM_FORMAT_MOD_LINEAR, 0)],
                _ => return 0,
            };
            unsafe {
                *count = known.len() as EglInt;
                for (i, &(modifier, external)) in known.iter().enumerate().take(room as usize) {
                    *modifiers.add(i) = modifier;
                    *external_only.add(i) = external;
                }
            }
            1
        }
        let found = |fourcc| unsafe { texture_modifiers(ptr::null_mut(), query, fourcc) };
        assert_eq!(found(DRM_FORMAT_R16), [7]);
        assert_eq!(found(DRM_FORMAT_R8), [DRM_FORMAT_MOD_LINEAR]);
        assert!(found(DRM_FORMAT_GR1616).is_empty());
    }

    #[test]
    fn drm_fourccs_match_the_kernel_codes() {
        assert_eq!(DRM_FORMAT_R8, 0x2020_3852);
        assert_eq!(DRM_FORMAT_GR88, 0x3838_5247);
        // drm_fourcc.h: R16 is 'R16 ', GR1616 is 'GR32'.
        assert_eq!(DRM_FORMAT_R16, 0x2036_3152);
        assert_eq!(DRM_FORMAT_GR1616, 0x3233_5247);
    }
}

/// Whether the current EGL display (the window's) has the config that
/// [`TenBitSurface`](crate::gl_hdr::TenBitSurface) needs: exactly 10 bits per
/// colour channel, for windows and OpenGL ES 3. Call with the window's GL
/// context current. `Ok` describes the first one.
pub fn ten_bit_window_configs() -> Result<String, String> {
    type ChooseConfig = unsafe extern "C" fn(EglDisplay, *const EglInt, *mut *mut c_void, EglInt, *mut EglInt) -> u32;
    type GetConfigAttrib = unsafe extern "C" fn(EglDisplay, *mut c_void, EglInt, *mut EglInt) -> u32;
    const EGL_ALPHA_SIZE: EglInt = 0x3021;
    const EGL_BLUE_SIZE: EglInt = 0x3022;
    const EGL_GREEN_SIZE: EglInt = 0x3023;
    const EGL_RED_SIZE: EglInt = 0x3024;
    const EGL_SURFACE_TYPE: EglInt = 0x3033;
    const EGL_WINDOW_BIT: EglInt = 0x0004;
    const EGL_RENDERABLE_TYPE: EglInt = 0x3040;
    const EGL_OPENGL_ES3_BIT: EglInt = 0x0040;
    // SAFETY: dlopen/dlsym with NUL-terminated names; each function is
    // called with its EGL signature, on the display current on this thread.
    unsafe {
        let lib = libc::dlopen(c"libEGL.so.1".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
        if lib.is_null() {
            return Err("libEGL.so.1 is not available".into());
        }
        let (Some(current), Some(choose), Some(attrib)) = (
            symbol::<GetCurrentDisplay>(lib, c"eglGetCurrentDisplay"),
            symbol::<ChooseConfig>(lib, c"eglChooseConfig"),
            symbol::<GetConfigAttrib>(lib, c"eglGetConfigAttrib"),
        ) else {
            return Err("EGL config functions are unavailable".into());
        };
        let display = current();
        if display.is_null() {
            return Err("the window does not render through EGL".into());
        }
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
        if choose(
            display,
            wanted.as_ptr(),
            configs.as_mut_ptr(),
            configs.len() as EglInt,
            &mut count,
        ) == 0
        {
            return Err("eglChooseConfig failed".into());
        }
        let size = |config, name| {
            let mut v = 0;
            attrib(display, config, name, &mut v);
            v
        };
        // Wider ones are listed too.
        let mut found = configs[..count.max(0) as usize]
            .iter()
            .copied()
            .filter(|&c| [EGL_RED_SIZE, EGL_GREEN_SIZE, EGL_BLUE_SIZE].map(|name| size(c, name)) == [10; 3]);
        let Some(first) = found.next() else {
            return Err("no 10-bit window configs on this EGL display".into());
        };
        let count = 1 + found.count();
        Ok(format!(
            "{count} config(s) with 10-bit colour for windows (first: R{} G{} B{} A{})",
            size(first, EGL_RED_SIZE),
            size(first, EGL_GREEN_SIZE),
            size(first, EGL_BLUE_SIZE),
            size(first, EGL_ALPHA_SIZE)
        ))
    }
}
