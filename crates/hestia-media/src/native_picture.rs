//! Pictures the window's own renderer draws, and that renderer's availability.
//!
//! A decoded frame either carries RGBA pixels, which the UI toolkit uploads
//! as an image, or a [`NativePicture`], which the window's GPU renderer takes
//! at draw time: a hardware buffer on Android, 4:2:0 planes from a software
//! decoder on the desktop, or a hardware decoder's DMA-BUF on Linux (the GPU
//! converts both to RGB). Dropping an unused picture releases it: the
//! hardware image goes back to its reader, planes go back to the decoder's
//! pool, the DMA-BUF back to the hardware decoder.

#[cfg(target_os = "linux")]
use std::os::fd::RawFd;
#[cfg(target_os = "linux")]
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::Colorimetry;

/// The decoder transfers ownership to the renderer.
pub enum NativePicture {
    #[cfg(target_os = "android")]
    Android(crate::gpu_video::GpuPicture),
    /// 4:2:0 planes in CPU memory, converted to RGB by the renderer.
    Planar(PlanarPicture),
    /// An NV12 picture in GPU memory, shared as a DMA-BUF (VA-API).
    #[cfg(target_os = "linux")]
    Dmabuf(DmabufPicture),
}

/// One plane of a [`DmabufPicture`].
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DmabufPlane {
    /// The DMA-BUF holding the plane; valid while the picture lives.
    pub fd: RawFd,
    pub offset: u32,
    pub pitch: u32,
    /// DRM format modifier (tiling, compression) of the buffer.
    pub modifier: u64,
}

/// An NV12 picture decoded into GPU memory, for the renderer to import as
/// EGL images (`R8` luma, `GR88` chroma) without copying it.
#[cfg(target_os = "linux")]
pub struct DmabufPicture {
    /// Y, then interleaved UV. Compressed buffers (Intel CCS) have their two
    /// compression planes after these, in the same order (4 planes).
    pub planes: Vec<DmabufPlane>,
    /// The buffer's size; the picture is its top-left `width` × `height`.
    pub coded_width: u32,
    pub coded_height: u32,
    pub width: u32,
    pub height: u32,
    pub colorimetry: Colorimetry,
    /// The same for every picture decoded into the same buffer, so a
    /// renderer can keep its imports.
    pub buffer_id: u64,
    /// Keeps the memory out of the decoder's reach while the picture lives.
    _owner: Arc<dyn std::any::Any + Send + Sync>,
}

#[cfg(target_os = "linux")]
impl DmabufPicture {
    pub fn new(
        owner: Arc<dyn std::any::Any + Send + Sync>,
        planes: Vec<DmabufPlane>,
        (coded_width, coded_height): (u32, u32),
        (width, height): (u32, u32),
        colorimetry: Colorimetry,
        buffer_id: u64,
    ) -> Self {
        Self {
            planes,
            coded_width,
            coded_height,
            width,
            height,
            colorimetry,
            buffer_id,
            _owner: owner,
        }
    }

    /// The luma and chroma planes with their compression planes, if any:
    /// `(Y, Y-CCS)`, `(UV, UV-CCS)`.
    pub fn luma_chroma(&self) -> Option<[(DmabufPlane, Option<DmabufPlane>); 2]> {
        match self.planes[..] {
            [y, uv] => Some([(y, None), (uv, None)]),
            [y, uv, y_aux, uv_aux] => Some([(y, Some(y_aux)), (uv, Some(uv_aux))]),
            _ => None,
        }
    }
}

/// Spare plane buffers kept for reuse: one being decoded into, one pending,
/// one being drawn.
const POOL_SIZE: usize = 3;

/// Plane storage that circulates between a decoder and the renderer, so
/// steady-state streaming allocates nothing.
#[derive(Default)]
pub struct PlanePool {
    spare: Mutex<Vec<Vec<u8>>>,
}

impl PlanePool {
    /// A buffer of exactly `len` bytes (contents unspecified).
    fn take(&self, len: usize) -> Vec<u8> {
        let reused = self.spare.lock().unwrap_or_else(|e| e.into_inner()).pop();
        let mut data = reused.unwrap_or_default();
        data.resize(len, 0);
        data
    }

    fn put(&self, data: Vec<u8>) {
        if data.capacity() == 0 {
            return;
        }
        let mut spare = self.spare.lock().unwrap_or_else(|e| e.into_inner());
        if spare.len() < POOL_SIZE {
            spare.push(data);
        }
    }
}

/// An I420 picture: the Y plane, then U, then V, each tightly packed
/// (chroma `ceil(width / 2)` × `ceil(height / 2)`).
pub struct PlanarPicture {
    data: Vec<u8>,
    pool: Arc<PlanePool>,
    pub width: u32,
    pub height: u32,
    pub colorimetry: Colorimetry,
}

impl PlanarPicture {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub(crate) fn allocate(pool: &Arc<PlanePool>, width: u32, height: u32, colorimetry: Colorimetry) -> Self {
        let (w, h) = (width as usize, height as usize);
        Self {
            data: pool.take(w * h + 2 * w.div_ceil(2) * h.div_ceil(2)),
            pool: pool.clone(),
            width,
            height,
            colorimetry,
        }
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub(crate) fn bytes_mut(&mut self) -> &mut [u8] {
        &mut self.data
    }

    /// Copies a picture out of a decoder's (strided) planes into pooled
    /// storage. Fails, rather than panicking, when a plane is shorter than
    /// the size and strides imply.
    pub fn copy_from(
        pool: &Arc<PlanePool>,
        (y, u, v): (&[u8], &[u8], &[u8]),
        (y_stride, u_stride, v_stride): (usize, usize, usize),
        width: usize,
        height: usize,
        colorimetry: Colorimetry,
    ) -> Result<Self, String> {
        let (cw, ch) = (width.div_ceil(2), height.div_ceil(2));
        let mut data = pool.take(width * height + 2 * cw * ch);
        let (dy, chroma) = data.split_at_mut(width * height);
        let (du, dv) = chroma.split_at_mut(cw * ch);
        let copied =
            copy_plane(y, y_stride, width, dy) && copy_plane(u, u_stride, cw, du) && copy_plane(v, v_stride, cw, dv);
        if !copied {
            pool.put(data);
            return Err(format!("decoder planes too short for {width}x{height}"));
        }
        Ok(Self {
            data,
            pool: pool.clone(),
            width: width as u32,
            height: height as u32,
            colorimetry,
        })
    }

    /// Copies an NV12 picture (interleaved chroma, as hardware decoders
    /// write it) into pooled I420 storage.
    pub fn copy_from_nv12(
        pool: &Arc<PlanePool>,
        (y, uv): (&[u8], &[u8]),
        (y_stride, uv_stride): (usize, usize),
        width: usize,
        height: usize,
        colorimetry: Colorimetry,
    ) -> Result<Self, String> {
        let (cw, ch) = (width.div_ceil(2), height.div_ceil(2));
        let mut data = pool.take(width * height + 2 * cw * ch);
        let (dy, chroma) = data.split_at_mut(width * height);
        let (du, dv) = chroma.split_at_mut(cw * ch);
        let copied = copy_plane(y, y_stride, width, dy) && split_chroma(uv, uv_stride, cw, du, dv);
        if !copied {
            pool.put(data);
            return Err(format!("NV12 planes too short for {width}x{height}"));
        }
        Ok(Self {
            data,
            pool: pool.clone(),
            width: width as u32,
            height: height as u32,
            colorimetry,
        })
    }

    /// The Y, U and V planes.
    pub fn planes(&self) -> (&[u8], &[u8], &[u8]) {
        let luma = self.width as usize * self.height as usize;
        let chroma = (self.width as usize).div_ceil(2) * (self.height as usize).div_ceil(2);
        let (y, rest) = self.data.split_at(luma);
        let (u, v) = rest.split_at(chroma);
        (y, u, &v[..chroma])
    }
}

/// Copies `dst.len() / width` rows of `width` bytes from a strided plane.
fn copy_plane(src: &[u8], stride: usize, width: usize, dst: &mut [u8]) -> bool {
    if width == 0 {
        return true;
    }
    for (row, out) in dst.chunks_exact_mut(width).enumerate() {
        let Some(line) = src.get(row * stride..row * stride + width) else {
            return false;
        };
        out.copy_from_slice(line);
    }
    true
}

/// Splits rows of interleaved UV pairs into separate U and V planes of
/// `width` samples per row.
fn split_chroma(src: &[u8], stride: usize, width: usize, u: &mut [u8], v: &mut [u8]) -> bool {
    if width == 0 {
        return true;
    }
    for (row, (u_row, v_row)) in u.chunks_exact_mut(width).zip(v.chunks_exact_mut(width)).enumerate() {
        let Some(line) = src.get(row * stride..row * stride + 2 * width) else {
            return false;
        };
        for (&[cb, cr], (u, v)) in line
            .as_chunks::<2>()
            .0
            .iter()
            .zip(u_row.iter_mut().zip(v_row.iter_mut()))
        {
            *u = cb;
            *v = cr;
        }
    }
    true
}

impl Drop for PlanarPicture {
    fn drop(&mut self) {
        self.pool.put(std::mem::take(&mut self.data));
    }
}

/// DRM modifiers the EGL display can sample as regular 2D textures.
#[cfg(target_os = "linux")]
#[derive(Clone)]
pub struct Nv12Modifiers {
    pub luma: Vec<u64>,
    pub chroma: Vec<u64>,
}

#[cfg(target_os = "linux")]
impl Nv12Modifiers {
    pub fn supports(&self, luma: u64, chroma: u64) -> bool {
        self.luma.contains(&luma) && self.chroma.contains(&chroma)
    }
}

#[cfg(target_os = "linux")]
#[derive(Default)]
struct DmabufRenderer {
    render_node: Option<PathBuf>,
    nv12_modifiers: Option<Nv12Modifiers>,
}

/// Availability of a window's native video renderer. Carries no frames.
#[derive(Default)]
pub struct GpuRendererStatus {
    ready: AtomicBool,
    failure: Mutex<Option<String>>,
    /// The renderer imports DMA-BUF pictures (Linux, EGL).
    #[cfg(target_os = "linux")]
    dmabuf: AtomicBool,
    #[cfg(target_os = "linux")]
    dmabuf_renderer: Mutex<DmabufRenderer>,
}

impl GpuRendererStatus {
    /// The renderer can draw [`DmabufPicture`]s from buffers on its GPU
    /// (`render_node`, when known: a hardware decoder there shares them).
    #[cfg(target_os = "linux")]
    pub fn set_dmabuf(&self, render_node: Option<PathBuf>, nv12_modifiers: Option<Nv12Modifiers>) {
        *self.dmabuf_renderer.lock().unwrap_or_else(|p| p.into_inner()) = DmabufRenderer {
            render_node,
            nv12_modifiers,
        };
        self.dmabuf.store(true, Ordering::Release);
    }

    /// Importing DMA-BUFs failed: decoders read their pictures back instead.
    /// The rest of the GPU path stays.
    #[cfg(target_os = "linux")]
    pub fn dmabuf_failed(&self, why: String) {
        if self.dmabuf.swap(false, Ordering::AcqRel) {
            log::warn!("DMA-BUF video import failed, decoded pictures are copied instead: {why}");
        }
    }

    pub fn ready(&self) {
        *self.failure.lock().unwrap_or_else(|p| p.into_inner()) = None;
        self.ready.store(true, Ordering::Release);
    }

    pub fn pause(&self) {
        self.ready.store(false, Ordering::Release);
        #[cfg(target_os = "linux")]
        {
            self.dmabuf.store(false, Ordering::Release);
            *self.dmabuf_renderer.lock().unwrap_or_else(|p| p.into_inner()) = DmabufRenderer::default();
        }
    }

    pub fn fail(&self, why: String) {
        let mut failure = self.failure.lock().unwrap_or_else(|p| p.into_inner());
        if failure.is_none() {
            log::warn!("GPU video path failed: {why}");
            *failure = Some(why);
        }
        self.pause();
    }
}

/// One stream's native output. Retiring it stops presentation of pending
/// native frames when the decoder falls back to CPU output.
pub struct GpuOutput {
    renderer: Arc<GpuRendererStatus>,
    retired: AtomicBool,
}

impl GpuOutput {
    pub fn new(renderer: Arc<GpuRendererStatus>) -> Self {
        Self {
            renderer,
            retired: AtomicBool::new(false),
        }
    }

    pub fn available(&self) -> bool {
        !self.retired.load(Ordering::Acquire) && self.renderer.ready.load(Ordering::Acquire)
    }

    /// The renderer draws [`DmabufPicture`]s now.
    #[cfg(target_os = "linux")]
    pub fn dmabuf(&self) -> bool {
        self.available() && self.renderer.dmabuf.load(Ordering::Acquire)
    }

    /// Vulkan needs the renderer's GPU and explicit support for both plane formats.
    #[cfg(target_os = "linux")]
    pub fn vulkan_dmabuf_renderer(&self) -> Option<(PathBuf, Nv12Modifiers)> {
        if !self.dmabuf() {
            return None;
        }
        let renderer = self.renderer.dmabuf_renderer.lock().unwrap_or_else(|p| p.into_inner());
        Some((renderer.render_node.clone()?, renderer.nv12_modifiers.clone()?))
    }

    /// The renderer's GPU, as a DRM render node, when it knows it.
    #[cfg(target_os = "linux")]
    pub fn render_node(&self) -> Option<PathBuf> {
        self.renderer
            .dmabuf_renderer
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .render_node
            .clone()
    }

    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub(crate) fn failure(&self) -> Option<String> {
        self.renderer.failure.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub(crate) fn retire(&self) {
        self.retired.store(true, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn planes_are_packed_and_storage_is_reused() {
        let pool = Arc::new(PlanePool::default());
        // 3x3 picture in padded planes (stride 4, chroma 2x2 in stride 4).
        let y: Vec<u8> = (0..12).collect();
        let u = [100, 101, 0, 0, 102, 103];
        let v = [200, 201, 0, 0, 202, 203];
        let picture = PlanarPicture::copy_from(&pool, (&y, &u, &v), (4, 4, 4), 3, 3, Colorimetry::default()).unwrap();
        let (py, pu, pv) = picture.planes();
        assert_eq!(py, [0, 1, 2, 4, 5, 6, 8, 9, 10]);
        assert_eq!(pu, [100, 101, 102, 103]);
        assert_eq!(pv, [200, 201, 202, 203]);
        let storage = picture.data.as_ptr();
        drop(picture);
        let again = PlanarPicture::copy_from(&pool, (&y, &u, &v), (4, 4, 4), 3, 3, Colorimetry::default()).unwrap();
        assert_eq!(again.data.as_ptr(), storage, "the dropped picture's storage is reused");
    }

    #[test]
    fn nv12_chroma_is_split_into_planes() {
        let pool = Arc::new(PlanePool::default());
        // 3x3 picture: luma stride 4, chroma 2x2 pairs in stride 6.
        let y: Vec<u8> = (0..12).collect();
        let uv = [100, 200, 101, 201, 0, 0, 102, 202, 103, 203, 0, 0];
        let picture = PlanarPicture::copy_from_nv12(&pool, (&y, &uv), (4, 6), 3, 3, Colorimetry::default()).unwrap();
        let (py, pu, pv) = picture.planes();
        assert_eq!(py, [0, 1, 2, 4, 5, 6, 8, 9, 10]);
        assert_eq!(pu, [100, 101, 102, 103]);
        assert_eq!(pv, [200, 201, 202, 203]);
        assert!(PlanarPicture::copy_from_nv12(&pool, (&y, &uv[..8]), (4, 6), 3, 3, Colorimetry::default()).is_err());
    }

    #[test]
    fn short_planes_are_an_error() {
        let pool = Arc::new(PlanePool::default());
        let y = [0u8; 8];
        let picture = PlanarPicture::copy_from(&pool, (&y, &y, &y), (4, 2, 2), 4, 4, Colorimetry::default());
        assert!(picture.is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn vulkan_uses_modifiers_for_the_current_renderer() {
        let status = Arc::new(GpuRendererStatus::default());
        let output = GpuOutput::new(status.clone());
        let node = PathBuf::from("/dev/dri/renderD128");
        status.set_dmabuf(Some(node.clone()), None);
        status.ready();
        assert!(output.dmabuf());
        assert!(output.vulkan_dmabuf_renderer().is_none());

        status.set_dmabuf(
            Some(node.clone()),
            Some(Nv12Modifiers {
                luma: vec![0],
                chroma: vec![1],
            }),
        );
        let (selected, modifiers) = output.vulkan_dmabuf_renderer().unwrap();
        assert_eq!(selected, node);
        assert!(modifiers.supports(0, 1));
        assert!(!modifiers.supports(1, 0));
        status.pause();
        status.ready();
        assert!(!output.dmabuf());
        assert!(output.vulkan_dmabuf_renderer().is_none());
    }

    #[test]
    fn availability_follows_the_renderer_and_retirement() {
        let status = Arc::new(GpuRendererStatus::default());
        let output = GpuOutput::new(status.clone());
        assert!(!output.available());
        status.ready();
        assert!(output.available());
        output.retire();
        assert!(!output.available());
        let other = GpuOutput::new(status.clone());
        status.fail("lost".into());
        assert!(!other.available());
        assert_eq!(other.failure().as_deref(), Some("lost"));
    }
}
