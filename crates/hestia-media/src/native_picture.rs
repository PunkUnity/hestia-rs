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

use rayon::prelude::*;

use crate::Colorimetry;
use crate::color::{Yuv420, yuv420_to_rgba};
use crate::decode::{DecodedFrame, FrameBuffer};

/// The decoder transfers ownership to the renderer.
pub enum NativePicture {
    #[cfg(target_os = "android")]
    Android(crate::gpu_video::GpuPicture),
    /// 4:2:0 planes in CPU memory, converted to RGB by the renderer.
    Planar(PlanarPicture),
    /// The same planes a [`PlanarPicture`] holds, but still in the decoder's
    /// image reader: the renderer uploads them where they lie.
    #[cfg(target_os = "android")]
    Reader(crate::gpu_video::ReaderPicture),
    /// An NV12 picture in GPU memory, shared as a DMA-BUF (VA-API).
    #[cfg(target_os = "linux")]
    Dmabuf(DmabufPicture),
    /// A 10-bit 4:2:0 picture (P010) in CPU memory, read back from a
    /// hardware decoder (Linux).
    #[cfg(target_os = "linux")]
    P010(P010Picture),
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

/// A picture decoded into GPU memory, for the renderer to import as EGL
/// images without copying it: NV12 (`R8` luma, `GR88` chroma), P010 (`R16`,
/// `GR1616`), or planar (three `R8` planes, `R16` in 10 bits).
#[cfg(target_os = "linux")]
pub struct DmabufPicture {
    /// Y, then interleaved UV. Compressed buffers (Intel CCS) have their two
    /// compression planes after these, in the same order (4 planes). Exactly
    /// three planes are Y, U and V on their own.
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
    /// 16-bit samples with the 10-bit value in the top bits (P010 or
    /// planar) instead of NV12.
    pub ten_bit: bool,
    /// 10-bit video the host sent as SDR (its HDR mode is off): drawn with
    /// `colorimetry`'s matrix like 8-bit video, never as PQ.
    pub sdr: bool,
    /// The host's HDR10 static metadata when the picture was decoded.
    pub hdr_metadata: Option<hestia_stream::sink::HdrStaticMetadata>,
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
            ten_bit: false,
            sdr: false,
            hdr_metadata: None,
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

    /// The planes of a picture whose chroma isn't interleaved: Y, U, V.
    pub fn split_planes(&self) -> Option<[DmabufPlane; 3]> {
        match self.planes[..] {
            [y, u, v] => Some([y, u, v]),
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

/// A 10-bit 4:2:0 picture in P010 layout: 16-bit little-endian samples
/// with the value in their top 10 bits, the Y plane then interleaved UV,
/// each tightly packed (chroma `ceil(width / 2)` pairs ×
/// `ceil(height / 2)` rows). Its storage comes from, and goes back to, a
/// [`PlanePool`].
#[cfg(target_os = "linux")]
pub struct P010Picture {
    data: Vec<u8>,
    pool: Arc<PlanePool>,
    pub width: u32,
    pub height: u32,
    pub colorimetry: Colorimetry,
    /// 10-bit video the host sent as SDR (its HDR mode is off): drawn with
    /// `colorimetry`'s matrix like 8-bit video, never as PQ.
    pub sdr: bool,
    /// The host's HDR10 static metadata when the picture was decoded.
    pub hdr_metadata: Option<hestia_stream::sink::HdrStaticMetadata>,
}

#[cfg(target_os = "linux")]
impl P010Picture {
    /// Copies a P010 picture out of a decoder's strided planes (bytes).
    /// Fails, rather than panicking, when a plane is shorter than the size
    /// and strides imply.
    pub fn copy_from_p010(
        pool: &Arc<PlanePool>,
        (y, uv): (&[u8], &[u8]),
        (y_stride, uv_stride): (usize, usize),
        width: usize,
        height: usize,
        colorimetry: Colorimetry,
    ) -> Result<Self, String> {
        let (cw, ch) = (width.div_ceil(2), height.div_ceil(2));
        let (luma, chroma) = (2 * width * height, 4 * cw * ch);
        let mut data = pool.take(luma + chroma);
        let (dy, duv) = data.split_at_mut(luma);
        if !(copy_plane(y, y_stride, 2 * width, dy) && copy_plane(uv, uv_stride, 4 * cw, duv)) {
            pool.put(data);
            return Err(format!("P010 planes too short for {width}x{height}"));
        }
        Ok(Self {
            data,
            pool: pool.clone(),
            width: width as u32,
            height: height as u32,
            colorimetry,
            sdr: false,
            hdr_metadata: None,
        })
    }

    /// Interleaves the U and V of a picture in three planes of 16-bit
    /// samples (PyroWave's), all with their own stride (bytes).
    pub(crate) fn copy_from_split(
        pool: &Arc<PlanePool>,
        [y, u, v]: [&[u8]; 3],
        [y_stride, u_stride, v_stride]: [usize; 3],
        width: usize,
        height: usize,
        colorimetry: Colorimetry,
    ) -> Result<Self, String> {
        let (cw, ch) = (width.div_ceil(2), height.div_ceil(2));
        let (luma, chroma) = (2 * width * height, 4 * cw * ch);
        let mut data = pool.take(luma + chroma);
        let (dy, duv) = data.split_at_mut(luma);
        if !(copy_plane(y, y_stride, 2 * width, dy) && join_chroma((u, v), (u_stride, v_stride), cw, duv)) {
            pool.put(data);
            return Err(format!("16-bit planes too short for {width}x{height}"));
        }
        Ok(Self {
            data,
            pool: pool.clone(),
            width: width as u32,
            height: height as u32,
            colorimetry,
            sdr: false,
            hdr_metadata: None,
        })
    }

    /// The Y and interleaved UV planes as samples.
    pub fn planes(&self) -> (std::borrow::Cow<'_, [u16]>, std::borrow::Cow<'_, [u16]>) {
        let luma = 2 * self.width as usize * self.height as usize;
        let (y, uv) = self.data.split_at(luma);
        (samples(y), samples(uv))
    }
}

/// Little-endian 16-bit samples, borrowed in place where the bytes are
/// aligned for it on a little-endian machine, copied otherwise.
#[cfg(target_os = "linux")]
fn samples(bytes: &[u8]) -> std::borrow::Cow<'_, [u16]> {
    // SAFETY: any bytes are valid u16s; `align_to` only hands out the
    // aligned middle.
    let (head, middle, tail) = unsafe { bytes.align_to::<u16>() };
    if cfg!(target_endian = "little") && head.is_empty() && tail.is_empty() {
        return std::borrow::Cow::Borrowed(middle);
    }
    std::borrow::Cow::Owned(
        bytes
            .chunks_exact(2)
            .map(|s| u16::from_le_bytes([s[0], s[1]]))
            .collect(),
    )
}

#[cfg(target_os = "linux")]
impl Drop for P010Picture {
    fn drop(&mut self) {
        self.pool.put(std::mem::take(&mut self.data));
    }
}

/// Rows per parallel task: enough work to outweigh scheduling.
const ROWS_PER_TASK: usize = 64;

/// Whether `src` holds `rows` rows of `width` bytes, `stride` apart.
fn holds_rows(src: &[u8], stride: usize, width: usize, rows: usize) -> bool {
    rows == 0
        || (rows - 1)
            .checked_mul(stride)
            .and_then(|n| n.checked_add(width))
            .is_some_and(|n| n <= src.len())
}

/// Copies `dst.len() / width` rows of `width` bytes from a strided plane.
/// Rows are copied in parallel: a 4K picture is too much for one core to
/// copy within a 120 Hz frame.
fn copy_plane(src: &[u8], stride: usize, width: usize, dst: &mut [u8]) -> bool {
    if width == 0 {
        return true;
    }
    if !holds_rows(src, stride, width, dst.len() / width) {
        return false;
    }
    dst.par_chunks_exact_mut(width)
        .with_min_len(ROWS_PER_TASK)
        .enumerate()
        .for_each(|(row, out)| out.copy_from_slice(&src[row * stride..row * stride + width]));
    true
}

/// Splits rows of interleaved UV pairs into separate U and V planes of
/// `width` samples per row, in parallel like [`copy_plane`].
fn split_chroma(src: &[u8], stride: usize, width: usize, u: &mut [u8], v: &mut [u8]) -> bool {
    if width == 0 {
        return true;
    }
    let rows = (u.len() / width).min(v.len() / width);
    if !holds_rows(src, stride, 2 * width, rows) {
        return false;
    }
    u.par_chunks_exact_mut(width)
        .zip(v.par_chunks_exact_mut(width))
        .with_min_len(ROWS_PER_TASK)
        .enumerate()
        .for_each(|(row, (u_row, v_row))| {
            let line = &src[row * stride..row * stride + 2 * width];
            for (&[cb, cr], (u, v)) in line
                .as_chunks::<2>()
                .0
                .iter()
                .zip(u_row.iter_mut().zip(v_row.iter_mut()))
            {
                *u = cb;
                *v = cr;
            }
        });
    true
}

/// Interleaves separate U and V planes of 16-bit samples, `width` per row,
/// in parallel like [`copy_plane`].
#[cfg(target_os = "linux")]
fn join_chroma((u, v): (&[u8], &[u8]), (u_stride, v_stride): (usize, usize), width: usize, dst: &mut [u8]) -> bool {
    if width == 0 {
        return true;
    }
    let (row_bytes, rows) = (2 * width, dst.len() / (4 * width));
    if !holds_rows(u, u_stride, row_bytes, rows) || !holds_rows(v, v_stride, row_bytes, rows) {
        return false;
    }
    dst.par_chunks_exact_mut(2 * row_bytes)
        .with_min_len(ROWS_PER_TASK)
        .enumerate()
        .for_each(|(row, out)| {
            let u = u[row * u_stride..][..row_bytes].as_chunks::<2>().0;
            let v = v[row * v_stride..][..row_bytes].as_chunks::<2>().0;
            for (pair, (&[u0, u1], &[v0, v1])) in out.as_chunks_mut::<4>().0.iter_mut().zip(u.iter().zip(v)) {
                *pair = [u0, u1, v0, v1];
            }
        });
    true
}

impl Drop for PlanarPicture {
    fn drop(&mut self) {
        self.pool.put(std::mem::take(&mut self.data));
    }
}

/// Availability of a window's native video renderer. Carries no frames.
#[derive(Default)]
pub struct GpuRendererStatus {
    ready: AtomicBool,
    failure: Mutex<Option<String>>,
    /// The renderer's EGL cannot import a decoder's own hardware buffer. It
    /// still draws the planes a decoder reads back into memory.
    no_imports: AtomicBool,
    /// Uploading a decoder's planes where they lie failed once, so the
    /// renderer wants them copied into a buffer it can upload. The colour
    /// conversion stays on the GPU; only the copy-free route is off.
    copies_planes: AtomicBool,
    /// The renderer imports DMA-BUF pictures (Linux, EGL).
    #[cfg(target_os = "linux")]
    dmabuf: AtomicBool,
    /// It imports 8-bit ones with separate chroma planes too (Linux).
    #[cfg(target_os = "linux")]
    planar_dmabuf: AtomicBool,
    /// It imports linear `R16` images: 10-bit pictures with separate chroma
    /// planes (Linux).
    #[cfg(target_os = "linux")]
    planar_ten_bit_dmabuf: AtomicBool,
    /// The DRM render node of the renderer's GPU, when it knows it.
    #[cfg(target_os = "linux")]
    render_node: Mutex<Option<PathBuf>>,
    /// What the window has for a 10-bit (HDR) surface below it, or why it
    /// can't have one, as the renderer found it (Linux).
    #[cfg(target_os = "linux")]
    ten_bit_window: Mutex<Option<Result<String, String>>>,
    /// The renderer draws [`P010Picture`]s (Linux).
    #[cfg(target_os = "linux")]
    ten_bit: AtomicBool,
    /// The renderer draws 10-bit [`DmabufPicture`]s too (Linux).
    #[cfg(target_os = "linux")]
    ten_bit_dmabuf: AtomicBool,
}

impl GpuRendererStatus {
    /// Records what the renderer found for 10-bit window surfaces.
    #[cfg(target_os = "linux")]
    pub fn set_ten_bit_window(&self, found: Result<String, String>) {
        *self.ten_bit_window.lock().unwrap_or_else(|p| p.into_inner()) = Some(found);
    }

    /// What the renderer found for 10-bit window surfaces, once it looked.
    #[cfg(target_os = "linux")]
    pub fn ten_bit_window(&self) -> Option<Result<String, String>> {
        self.ten_bit_window.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// The renderer draws [`P010Picture`]s (or no longer does).
    #[cfg(target_os = "linux")]
    pub fn set_ten_bit(&self, draws: bool) {
        self.ten_bit.store(draws, Ordering::Release);
    }

    /// The renderer draws 10-bit [`DmabufPicture`]s (P010 planes imported
    /// as `R16` and `GR1616`), with no copy.
    #[cfg(target_os = "linux")]
    pub fn set_ten_bit_dmabuf(&self, draws: bool) {
        self.ten_bit_dmabuf.store(draws, Ordering::Release);
    }

    /// Importing a 10-bit DMA-BUF failed: decoders read 10-bit pictures back
    /// instead. 8-bit ones stay zero-copy.
    #[cfg(target_os = "linux")]
    pub fn ten_bit_dmabuf_failed(&self, why: String) {
        if self.ten_bit_dmabuf.swap(false, Ordering::AcqRel) {
            log::warn!("10-bit DMA-BUF video import failed, 10-bit pictures are copied instead: {why}");
        }
    }

    /// The renderer imports 10-bit [`DmabufPicture`]s with separate chroma
    /// planes (three linear `R16` images), with no copy.
    #[cfg(target_os = "linux")]
    pub fn set_planar_ten_bit_dmabuf(&self, imports: bool) {
        self.planar_ten_bit_dmabuf.store(imports, Ordering::Release);
    }

    /// Importing one of those failed: only their decoder reads its pictures
    /// back instead.
    #[cfg(target_os = "linux")]
    pub fn planar_ten_bit_dmabuf_failed(&self, why: String) {
        if self.planar_ten_bit_dmabuf.swap(false, Ordering::AcqRel) {
            log::warn!("10-bit PyroWave DMA-BUF import failed, its pictures are copied instead: {why}");
        }
    }

    /// The renderer can draw [`DmabufPicture`]s from buffers on its GPU
    /// (`render_node`, when known: a hardware decoder there shares them).
    #[cfg(target_os = "linux")]
    pub fn set_dmabuf(&self, render_node: Option<PathBuf>) {
        *self.render_node.lock().unwrap_or_else(|p| p.into_inner()) = render_node;
        self.planar_dmabuf.store(true, Ordering::Release);
        self.dmabuf.store(true, Ordering::Release);
    }

    /// Importing an 8-bit DMA-BUF picture with separate chroma planes failed:
    /// its decoder reads pictures back instead. Others stay zero-copy.
    #[cfg(target_os = "linux")]
    pub fn planar_dmabuf_failed(&self, why: String) {
        if self.planar_dmabuf.swap(false, Ordering::AcqRel) {
            log::warn!("PyroWave DMA-BUF import failed, its pictures are copied instead: {why}");
        }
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
    }

    /// The renderer's EGL lacks the entry points that import a decoder's own
    /// hardware buffer. Decoders keep their pictures in memory instead, and
    /// the renderer uploads them; only the direct buffer route is off.
    pub fn no_imports(&self) {
        self.no_imports.store(true, Ordering::Release);
    }

    /// Whether a decoder may hand over a hardware buffer for the renderer to
    /// import, as opposed to the planes it reads back.
    pub fn imports_hardware_buffers(&self) -> bool {
        !self.no_imports.load(Ordering::Acquire)
    }

    /// The renderer refused a picture whose planes it would have uploaded
    /// where they lie. Decoders copy the planes instead; that is a shape the
    /// renderer will not sample, not a broken GPU path, so colour conversion
    /// on the shader goes on working.
    pub fn copies_planes_instead(&self, why: String) {
        if !self.copies_planes.swap(true, Ordering::AcqRel) {
            log::warn!("renderer cannot upload the codec's planes where they lie, copying them instead: {why}");
        }
    }

    /// Whether a decoder may hand the renderer its planes to upload in place.
    pub fn uploads_planes_in_place(&self) -> bool {
        !self.copies_planes.load(Ordering::Acquire)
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

/// A decoder's 4:2:0 picture in its own memory: separate U and V planes, or
/// interleaved UV (NV12).
#[derive(Clone, Copy)]
pub(crate) enum Yuv420Planes<'a> {
    I420 {
        y: &'a [u8],
        u: &'a [u8],
        v: &'a [u8],
        y_stride: usize,
        u_stride: usize,
        v_stride: usize,
    },
    Nv12 {
        y: &'a [u8],
        uv: &'a [u8],
        y_stride: usize,
        uv_stride: usize,
    },
}

/// Where a decoder that ends with 4:2:0 planes in its own memory puts each
/// picture: copied into pooled planes for the window's GPU renderer while
/// that is available, converted to RGBA on the CPU otherwise. Chosen per
/// picture, so the stream carries on (on the CPU) if the GPU path goes away.
pub(crate) struct PlanarOutput {
    colorimetry: Colorimetry,
    gpu: Option<(Arc<GpuOutput>, Arc<PlanePool>)>,
}

impl PlanarOutput {
    pub(crate) fn new(colorimetry: Colorimetry, output: Option<Arc<GpuOutput>>) -> Self {
        Self {
            colorimetry,
            gpu: output.map(|output| (output, Arc::new(PlanePool::default()))),
        }
    }

    /// Returns whether the GPU converts this picture.
    pub(crate) fn write(
        &self,
        planes: Yuv420Planes<'_>,
        width: usize,
        height: usize,
        out: &mut DecodedFrame,
    ) -> Result<bool, String> {
        let colorimetry = self.colorimetry;
        if let Some((output, pool)) = &self.gpu
            && output.available()
        {
            let picture = match planes {
                Yuv420Planes::I420 {
                    y,
                    u,
                    v,
                    y_stride,
                    u_stride,
                    v_stride,
                } => PlanarPicture::copy_from(
                    pool,
                    (y, u, v),
                    (y_stride, u_stride, v_stride),
                    width,
                    height,
                    colorimetry,
                )?,
                Yuv420Planes::Nv12 {
                    y,
                    uv,
                    y_stride,
                    uv_stride,
                } => PlanarPicture::copy_from_nv12(pool, (y, uv), (y_stride, uv_stride), width, height, colorimetry)?,
            };
            out.width = width as u32;
            out.height = height as u32;
            out.buffer = FrameBuffer::Native(NativePicture::Planar(picture));
            return Ok(true);
        }
        let pixels = out.reshape(width as u32, height as u32);
        let source = match planes {
            Yuv420Planes::I420 {
                y,
                u,
                v,
                y_stride,
                u_stride,
                v_stride,
            } => Yuv420 {
                y,
                u,
                v,
                y_stride,
                u_stride,
                v_stride,
                uv_pixel_stride: 1,
                width,
                height,
            },
            Yuv420Planes::Nv12 {
                y,
                uv,
                y_stride,
                uv_stride,
            } => Yuv420 {
                y,
                u: uv,
                v: uv.get(1..).unwrap_or_default(),
                y_stride,
                u_stride: uv_stride,
                v_stride: uv_stride,
                uv_pixel_stride: 2,
                width,
                height,
            },
        };
        yuv420_to_rgba(&source, colorimetry, pixels);
        Ok(false)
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

    /// A decoder may hand this output a picture the renderer imports itself.
    pub fn available(&self) -> bool {
        !self.retired.load(Ordering::Acquire)
            && self.renderer.ready.load(Ordering::Acquire)
            && self.renderer.imports_hardware_buffers()
    }

    /// The window's renderer is drawing, so a picture copied to it in memory
    /// is worth producing even where the buffer import above is not available
    /// or this output was retired for it.
    pub fn renderer_up(&self) -> bool {
        self.renderer.ready.load(Ordering::Acquire)
    }

    /// The renderer will upload this output's planes where they lie, rather
    /// than asking for a copy of them first.
    pub fn uploads_planes_in_place(&self) -> bool {
        self.renderer.uploads_planes_in_place()
    }

    /// The renderer draws [`DmabufPicture`]s now.
    #[cfg(target_os = "linux")]
    pub fn dmabuf(&self) -> bool {
        self.available() && self.renderer.dmabuf.load(Ordering::Acquire)
    }

    /// The renderer draws 8-bit [`DmabufPicture`]s with separate chroma
    /// planes now.
    #[cfg(target_os = "linux")]
    pub fn planar_dmabuf(&self) -> bool {
        self.dmabuf() && self.renderer.planar_dmabuf.load(Ordering::Acquire)
    }

    /// The renderer draws [`P010Picture`]s now.
    #[cfg(target_os = "linux")]
    pub fn ten_bit(&self) -> bool {
        self.available() && self.renderer.ten_bit.load(Ordering::Acquire)
    }

    /// The renderer draws 10-bit [`DmabufPicture`]s now: no copy.
    #[cfg(target_os = "linux")]
    pub fn ten_bit_dmabuf(&self) -> bool {
        self.dmabuf() && self.ten_bit() && self.renderer.ten_bit_dmabuf.load(Ordering::Acquire)
    }

    /// How HDR video would be shown in this window now. `Err` says what is
    /// missing.
    #[cfg(target_os = "linux")]
    pub fn hdr_shown(&self) -> Result<crate::wayland_colour::HdrShown, String> {
        crate::wayland_colour::hdr_shown()?.in_window(self.renderer.ten_bit_window().as_ref())
    }

    /// The renderer draws 10-bit [`DmabufPicture`]s with separate chroma
    /// planes now.
    #[cfg(target_os = "linux")]
    pub fn planar_ten_bit_dmabuf(&self) -> bool {
        self.dmabuf() && self.ten_bit() && self.renderer.planar_ten_bit_dmabuf.load(Ordering::Acquire)
    }

    /// The renderer's GPU, as a DRM render node, when it knows it.
    #[cfg(target_os = "linux")]
    pub fn render_node(&self) -> Option<PathBuf> {
        self.renderer
            .render_node
            .lock()
            .unwrap_or_else(|p| p.into_inner())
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

    #[cfg(target_os = "linux")]
    #[test]
    fn three_planes_are_split_chroma() {
        let plane = |offset| DmabufPlane {
            fd: -1,
            offset,
            pitch: 256,
            modifier: 0,
        };
        let picture = |count: u32, ten_bit| {
            let planes = (0..count).map(plane).collect();
            let mut picture = DmabufPicture::new(Arc::new(()), planes, (64, 64), (64, 64), Colorimetry::default(), 0);
            picture.ten_bit = ten_bit;
            picture
        };
        assert_eq!(picture(3, true).split_planes(), Some([plane(0), plane(1), plane(2)]));
        assert_eq!(picture(3, true).luma_chroma(), None);
        assert_eq!(picture(3, false).split_planes(), Some([plane(0), plane(1), plane(2)]));
        // Two planes, and four (with compression planes), are interleaved.
        for count in [2, 4] {
            assert_eq!(picture(count, true).split_planes(), None);
            assert!(picture(count, true).luma_chroma().is_some());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_failed_planar_import_leaves_other_dmabufs_alone() {
        let status = Arc::new(GpuRendererStatus::default());
        let output = GpuOutput::new(status.clone());
        status.set_dmabuf(None);
        assert!(!output.planar_dmabuf(), "not ready yet");
        status.ready();
        assert!(output.dmabuf() && output.planar_dmabuf());
        status.planar_dmabuf_failed("test".into());
        assert!(output.dmabuf() && !output.planar_dmabuf());
        // A new renderer gets a new try.
        status.set_dmabuf(None);
        assert!(output.planar_dmabuf());
        status.dmabuf_failed("test".into());
        assert!(!output.planar_dmabuf());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linear_r16_import_is_a_capability_of_its_own() {
        let status = Arc::new(GpuRendererStatus::default());
        let output = GpuOutput::new(status.clone());
        status.set_dmabuf(None);
        status.set_ten_bit(true);
        status.set_ten_bit_dmabuf(true);
        status.ready();
        assert!(output.planar_dmabuf() && output.ten_bit_dmabuf());
        assert!(!output.planar_ten_bit_dmabuf(), "R8 and P010 say nothing about it");
        status.set_planar_ten_bit_dmabuf(true);
        assert!(output.planar_ten_bit_dmabuf());
        status.planar_dmabuf_failed("test".into());
        assert!(output.planar_ten_bit_dmabuf());
        status.planar_ten_bit_dmabuf_failed("test".into());
        assert!(!output.planar_ten_bit_dmabuf());
        assert!(output.ten_bit_dmabuf(), "other 10-bit pictures stay zero-copy");
    }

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

    #[cfg(target_os = "linux")]
    #[test]
    fn p010_planes_are_packed_as_samples() {
        let pool = Arc::new(PlanePool::default());
        let le = |samples: &[u16], pad: usize| {
            let mut row: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
            row.resize(row.len() + pad, 0xEE);
            row
        };
        // 3x3: luma rows of 3 samples (6 bytes) at stride 8; chroma 2 rows
        // of 2 pairs (8 bytes) at stride 10.
        let y = [
            le(&[64 << 6, 1 << 6, 2 << 6], 2),
            le(&[3 << 6, 4 << 6, 5 << 6], 2),
            le(&[6 << 6, 7 << 6, 940 << 6], 2),
        ]
        .concat();
        let uv = [le(&[512 << 6, 512 << 6, 100 << 6, 900 << 6], 2), le(&[1, 2, 3, 4], 2)].concat();
        let picture = P010Picture::copy_from_p010(&pool, (&y, &uv), (8, 10), 3, 3, Colorimetry::Bt2020Limited).unwrap();
        let (py, puv) = picture.planes();
        assert_eq!(
            *py,
            [
                64 << 6,
                1 << 6,
                2 << 6,
                3 << 6,
                4 << 6,
                5 << 6,
                6 << 6,
                7 << 6,
                940 << 6
            ]
        );
        assert_eq!(*puv, [512 << 6, 512 << 6, 100 << 6, 900 << 6, 1, 2, 3, 4]);
        assert!(
            P010Picture::copy_from_p010(&pool, (&y, &uv[..12]), (8, 10), 3, 3, Colorimetry::Bt2020Limited).is_err()
        );
        // Misaligned bytes are copied rather than borrowed.
        let odd = [0u8, 0x40, 0x10, 0x80, 0x3A];
        assert_eq!(*samples(&odd[1..]), [0x1040, 0x3A80]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn split_16_bit_planes_become_p010() {
        let pool = Arc::new(PlanePool::default());
        let le = |samples: &[u16]| samples.iter().flat_map(|s| s.to_le_bytes()).collect::<Vec<u8>>();
        // 4x2: luma rows of 4 samples at stride 10, one chroma row.
        let y = le(&[1, 2, 3, 0x1234, 0xEEEE, 5, 6, 7, 0xFFFF]);
        let (u, v) = (le(&[0x8000, 0x0102]), le(&[0x4000, 0x0304]));
        let copy = |v: &[u8]| {
            let color = Colorimetry::Bt2020Limited;
            P010Picture::copy_from_split(&pool, [&y, &u, v], [10, 4, 4], 4, 2, color)
        };
        let picture = copy(&v).unwrap();
        let (py, puv) = picture.planes();
        assert_eq!(*py, [1, 2, 3, 0x1234, 5, 6, 7, 0xFFFF]);
        assert_eq!(*puv, [0x8000, 0x4000, 0x0102, 0x0304]);
        assert!(copy(&v[..3]).is_err());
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

    #[test]
    fn planes_only_renderers_stay_up_for_read_back_pictures() {
        // A driver that cannot import a decoder's buffer can still be shown
        // the planes the decoder read back, and for as long as its renderer
        // draws: retirement is about the buffer route.
        let status = Arc::new(GpuRendererStatus::default());
        let output = GpuOutput::new(status.clone());
        status.ready();
        status.no_imports();
        assert!(!output.available());
        assert!(output.renderer_up());
        output.retire();
        assert!(output.renderer_up());
        status.pause();
        assert!(!output.renderer_up());
    }
}
