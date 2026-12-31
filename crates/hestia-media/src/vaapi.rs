//! Hardware video decoding on Linux through VA-API (feature `vaapi`).
//!
//! Bitstream parsing and reference handling come from cros-codecs (ChromeOS'
//! stateless decoders, vendored in `third_party/cros-codecs` with a
//! low-delay mode); the GPU decodes through libva. H.264, HEVC and AV1,
//! 8-bit 4:2:0; HEVC Main10 and AV1 10-bit 4:2:0 when the window can show it
//! (see [`VaapiDecoder::formats`]).
//!
//! **Memory.** The driver allocates NV12 surfaces (P010 for 10-bit streams)
//! for the stream's coded size, and each one is exported once as a DMA-BUF. cros-codecs decodes
//! into frames it gets from us, which import those DMA-BUFs back as VA
//! surfaces, so every picture lives in memory that both libva and the
//! window's renderer can reach. Where a driver cannot decode into imported
//! memory, frames decode into the driver's own surfaces instead, the ones
//! their DMA-BUFs were exported from (see [`SurfaceMode`]). A frame returns
//! to the pool when the decoder no longer needs it as a reference *and* the
//! renderer has let it go.
//!
//! **Output**, chosen per picture like the software decoder does:
//! * **zero-copy** (the window's renderer imports DMA-BUFs, Linux EGL): the
//!   picture goes to the renderer as a [`DmabufPicture`] and the GPU converts
//!   it to RGB while drawing;
//! * **GPU colour**: the renderer draws planes but cannot import (X11/GLX,
//!   an import failure): the picture is read back and copied as I420;
//! * **CPU colour**: no GPU renderer (CLI, software renderer): read back and
//!   converted to RGBA.
//!
//! **Latency.** Each access unit is fed whole and finished at once, and
//! pictures leave in decoding order as soon as they are decoded (hosts send
//! no B-frames), so a picture comes out of the call that fed it.
//!
//! **Threads.** libva objects here are reference counted with `Rc`. The
//! decoding session is created on the first decode, on the decoder thread,
//! and never leaves it (see the `Send` impl).

use std::any::Any;
use std::cell::RefCell;
use std::collections::HashMap;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::MetadataExt as _;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use cros_codecs::backend::vaapi::decoder::{VaapiBackend, VaapiDecodedHandle};
use cros_codecs::codec::{av1::parser as av1, h265::parser as h265};
use cros_codecs::decoder::stateless::av1::Av1;
use cros_codecs::decoder::stateless::h264::H264;
use cros_codecs::decoder::stateless::h265::H265;
use cros_codecs::decoder::stateless::{DecodeError, StatelessBackendError, StatelessDecoder, StatelessVideoDecoder};
use cros_codecs::decoder::{DecodedHandle, DecoderEvent};
use cros_codecs::libva::{
    self, Display, DrmPrimeSurfaceDescriptorLayer, ExternalBufferDescriptor, MemoryType, Surface, UsageHint,
    VADRMPRIMESurfaceDescriptor, VADRMPRIMESurfaceDescriptorLayer, VADRMPRIMESurfaceDescriptorObject, VaError,
};
use cros_codecs::video_frame::{ReadMapping, VideoFrame, WriteMapping};
use cros_codecs::{BlockingMode, DecodedFormat, Fourcc, Resolution};
use hestia_stream::sink::{HdrMetadataSource, HostHdr};
use hestia_stream::{EncodedFrame, VideoCodec, VideoFormat};
use log::{info, warn};

use crate::color::{Colorimetry, Yuv420, yuv420_to_rgba};
use crate::decode::{DecodeStats, DecodedFrame, FrameBuffer, FrameDecoder, FrameTiming};
use crate::native_picture::{
    DmabufPicture, DmabufPlane, GpuOutput, NativePicture, P010Picture, PlanarPicture, PlanePool,
};
use crate::video_decoder::DecoderChoice;

/// `DRM_FORMAT_NV12` (the same code as `VA_FOURCC_NV12`).
const DRM_FORMAT_NV12: u32 = u32::from_le_bytes(*b"NV12");
/// The single-plane layers of a one-layer-per-plane NV12 export.
const DRM_FORMAT_R8: u32 = u32::from_le_bytes(*b"R8  ");
const DRM_FORMAT_GR88: u32 = u32::from_le_bytes(*b"GR88");
const DRM_FORMAT_RG88: u32 = u32::from_le_bytes(*b"RG88");
/// `DRM_FORMAT_P010` (the same code as `VA_FOURCC_P010`): NV12 with 16-bit
/// samples, the value in their top 10 bits.
const DRM_FORMAT_P010: u32 = u32::from_le_bytes(*b"P010");
/// The single-plane layers of a one-layer-per-plane P010 export.
const DRM_FORMAT_R16: u32 = u32::from_le_bytes(*b"R16 ");
const DRM_FORMAT_GR1616: u32 = u32::from_le_bytes(*b"GR32");
const DRM_FORMAT_RG1616: u32 = u32::from_le_bytes(*b"RG32");

/// Bits per sample of a stream's pictures, and so of its surfaces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Depth {
    /// NV12 surfaces.
    Eight,
    /// P010 surfaces.
    Ten,
}

impl Depth {
    fn rt_format(self) -> u32 {
        match self {
            Self::Eight => libva::VA_RT_FORMAT_YUV420,
            Self::Ten => libva::VA_RT_FORMAT_YUV420_10,
        }
    }

    /// The VA fourcc, also the DRM format of the surface as one layer.
    fn fourcc(self) -> u32 {
        match self {
            Self::Eight => libva::VA_FOURCC_NV12,
            Self::Ten => libva::VA_FOURCC_P010,
        }
    }
}

/// Frames beyond the codec's minimum: one being decoded into, one waiting
/// for the renderer, one being drawn, one the renderer keeps until the next
/// draw has replaced it.
const EXTRA_FRAMES: usize = 4;

thread_local! {
    /// The VA surface each frame memory is decoded through, by
    /// `FrameMemory::buffer_id`, on the decoder thread (see
    /// [`FrameMemory::shared_surface`]).
    static DECODE_SURFACES: RefCell<HashMap<u64, Owner>> = RefCell::new(HashMap::new());
}

/// Forgets the shared surfaces of earlier allocations. Pictures that still
/// use one keep it alive until they are dropped.
fn forget_decode_surfaces() {
    DECODE_SURFACES.with(|surfaces| surfaces.borrow_mut().clear());
}

/// Which VA surface cros-codecs decodes a frame's memory through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SurfaceMode {
    /// The memory imported back as a surface of its own (Mesa, NVIDIA).
    Imported,
    /// The driver's own surface, the one the memory was exported from: how
    /// most VA-API players decode. Used once decoding into imported memory
    /// has failed on a device. With the Intel iHD driver 26.3.5 every
    /// picture of every codec failed in `vaSyncSurface` that way.
    Driver,
}

/// Render nodes whose pictures decode into the driver's own surfaces, for
/// the rest of the process: the benchmark finds out, and the stream that
/// follows starts in that mode.
static DRIVER_SURFACE_NODES: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// `HESTIA_VAAPI_SURFACES=driver` or `=imported` fixes the mode (and turns
/// off the switch from imported memory).
fn forced_surface_mode() -> Option<SurfaceMode> {
    match std::env::var("HESTIA_VAAPI_SURFACES").ok()?.as_str() {
        "driver" => Some(SurfaceMode::Driver),
        "imported" => Some(SurfaceMode::Imported),
        _ => None,
    }
}

fn surface_mode(node: &Path) -> SurfaceMode {
    forced_surface_mode().unwrap_or_else(|| {
        let nodes = DRIVER_SURFACE_NODES.lock().unwrap_or_else(|p| p.into_inner());
        if nodes.iter().any(|n| n == node) {
            SurfaceMode::Driver
        } else {
            SurfaceMode::Imported
        }
    })
}

fn use_driver_surfaces(node: &Path) {
    let mut nodes = DRIVER_SURFACE_NODES.lock().unwrap_or_else(|p| p.into_inner());
    if !nodes.iter().any(|n| n == node) {
        nodes.push(node.to_owned());
    }
}

/// The surface frame memory is decoded through (see [`SurfaceMode`]).
#[derive(Clone)]
enum Owner {
    Driver(Rc<Surface<()>>),
    Imported(Rc<Surface<VaImport>>),
}

impl Owner {
    fn id(&self) -> libva::VASurfaceID {
        match self {
            Self::Driver(surface) => surface.id(),
            Self::Imported(surface) => surface.id(),
        }
    }

    fn size(&self) -> (u32, u32) {
        match self {
            Self::Driver(surface) => surface.size(),
            Self::Imported(surface) => surface.size(),
        }
    }
}

type Cause<'a> = &'a (dyn std::error::Error + 'static);

/// What went wrong in `error`, outermost first, each cause once: cros-codecs
/// wraps its errors again on the way out (a `DecodeError` in an
/// `anyhow::Error` in a `DecodeError`), and their transparent `source()`
/// skips the wrapped error, so the libva status is only found by looking
/// inside each wrapper.
fn decode_causes<'a>(error: &'a DecodeError, out: &mut Vec<Cause<'a>>) {
    match error {
        DecodeError::DecoderError(inner) | DecodeError::BackendError(StatelessBackendError::Other(inner)) => {
            push_causes(inner.chain(), out);
        }
        _ => out.push(error),
    }
}

fn push_causes<'a>(chain: impl Iterator<Item = Cause<'a>>, out: &mut Vec<Cause<'a>>) {
    for cause in chain {
        if let Some(error) = cause.downcast_ref::<DecodeError>() {
            decode_causes(error, out);
        } else if let Some(StatelessBackendError::Other(inner)) = cause.downcast_ref::<StatelessBackendError>() {
            push_causes(inner.chain(), out);
        } else if !out.iter().any(|seen| std::ptr::addr_eq(*seen, cause)) {
            out.push(cause);
        }
    }
}

/// `error` as one message, and whether a libva call failed.
fn describe(error: &DecodeError) -> (String, bool) {
    let mut causes = Vec::new();
    decode_causes(error, &mut causes);
    let why = causes.iter().map(ToString::to_string).collect::<Vec<_>>().join(": ");
    (why, causes.iter().any(|cause| cause.is::<VaError>()))
}

/// How often one access unit may stop for decoder events (a format change,
/// a resolution change flush) before the decoder counts as stuck.
const MAX_EVENT_WAITS: usize = 4;

/// Identities for [`DmabufPicture::buffer_id`].
static NEXT_BUFFER_ID: AtomicU64 = AtomicU64::new(1);

/// The renderer's GPU first (DMA-BUFs import only within one GPU), then
/// every render node.
fn render_nodes(preferred: Option<PathBuf>) -> Vec<PathBuf> {
    let mut nodes: Vec<PathBuf> = std::fs::read_dir("/dev/dri")
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("renderD"))
        })
        .collect();
    nodes.sort();
    if let Some(preferred) = preferred {
        nodes.retain(|node| *node != preferred);
        nodes.insert(0, preferred);
    }
    nodes
}

fn panic_message(payload: &(dyn Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".to_owned())
}

/// Where a plane lies in an exported surface.
#[derive(Debug, Clone, Copy)]
struct PlaneLayout {
    object: usize,
    offset: u32,
    pitch: u32,
}

/// A driver-allocated NV12 (or P010) surface, exported as DMA-BUFs.
#[derive(Debug)]
struct FrameMemory {
    /// The session allocation it belongs to.
    generation: u64,
    depth: Depth,
    buffer_id: u64,
    /// DMA-BUF, size and format modifier of each memory object.
    objects: Vec<(OwnedFd, u32, u64)>,
    /// Y and UV, then their compression planes if the driver compresses.
    planes: Vec<PlaneLayout>,
    /// The surface's size (the coded size).
    coded: Resolution,
    mode: SurfaceMode,
}

impl FrameMemory {
    fn export(surface: &Surface<()>, generation: u64, mode: SurfaceMode, depth: Depth) -> Result<Self, String> {
        // One NV12 (P010) layer first; the NVIDIA VA-API driver refuses that and
        // only exports one layer per plane.
        let desc = match surface.export_prime() {
            Ok(desc) => desc,
            Err(composed) => surface.export_prime_separate_layers().map_err(|separate| {
                format!(
                    "exporting a surface as DMA-BUF: {composed} (as one layer), {separate} (as one layer per plane)"
                )
            })?,
        };
        let planes = plane_layout(depth, &desc.layers)?;
        if planes.iter().any(|p| p.object >= desc.objects.len()) || desc.objects.len() > 4 {
            return Err("exported surface names a missing memory object".into());
        }
        Ok(Self {
            generation,
            depth,
            buffer_id: NEXT_BUFFER_ID.fetch_add(1, Ordering::Relaxed),
            objects: desc
                .objects
                .into_iter()
                .map(|o| (o.fd, o.size, o.drm_format_modifier))
                .collect(),
            planes,
            coded: Resolution {
                width: desc.width,
                height: desc.height,
            },
            mode,
        })
    }

    /// The VA surface cros-codecs decodes into: the driver's own surface
    /// (registered when it was allocated), or with imported memory a surface
    /// imported the first time and the same one after that. The NVIDIA
    /// VA-API driver's releases (through 0.0.15) give each new surface one of
    /// the decoder's 32 picture slots and never hand it back, so a surface
    /// imported anew for every picture failed every decode after about 31
    /// pictures (`VA_STATUS_ERROR_MAX_NUM_EXCEEDED`).
    fn shared_surface(self: &Arc<Self>, display: &Rc<Display>) -> Result<Surface<VaImport>, String> {
        let owner = DECODE_SURFACES.with(|surfaces| -> Result<_, String> {
            if let Some(owner) = surfaces.borrow().get(&self.buffer_id) {
                return Ok(owner.clone());
            }
            if self.mode == SurfaceMode::Driver {
                return Err("frame memory without its driver surface".into());
            }
            let owner = Owner::Imported(Rc::new(self.import(display)?));
            surfaces.borrow_mut().insert(self.buffer_id, owner.clone());
            Ok(owner)
        })?;
        let (width, height) = owner.size();
        let id = owner.id();
        // A driver that cannot decode into imported memory: every libva
        // call on the picture fails.
        #[cfg(test)]
        let id = match owner {
            Owner::Imported(_) if tests::FAIL_IMPORTED_DECODES.get() => libva::VA_INVALID_SURFACE,
            _ => id,
        };
        let descriptor = VaImport {
            fds: Vec::new(),
            memory: self.clone(),
            shared: Some(owner),
        };
        // SAFETY: `id` is a surface of `display` of this size; the descriptor
        // holds its owner, so it outlives this handle, which doesn't destroy
        // it (`destroy_on_drop` is false with `shared`).
        Ok(unsafe { Surface::from_raw_parts(display.clone(), id, descriptor, width, height) })
    }

    /// A new VA surface over this memory.
    fn import(self: &Arc<Self>, display: &Rc<Display>) -> Result<Surface<VaImport>, String> {
        let fds = self
            .objects
            .iter()
            .map(|(fd, _, _)| fd.try_clone())
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("duplicating a DMA-BUF: {e}"))?;
        let import = VaImport {
            fds,
            memory: self.clone(),
            shared: None,
        };
        let mut surfaces = display
            .create_surfaces(
                self.depth.rt_format(),
                Some(self.depth.fourcc()),
                self.coded.width,
                self.coded.height,
                Some(UsageHint::USAGE_HINT_DECODER),
                vec![import],
            )
            .map_err(|e| format!("importing a DMA-BUF as a surface: {e}"))?;
        surfaces
            .pop()
            .ok_or_else(|| "importing a DMA-BUF made no surface".into())
    }
}

/// Where Y and UV lie in an exported NV12 (P010) surface, then their
/// compression planes if the driver compresses. Takes one NV12 (P010) layer,
/// or the one-layer-per-plane form: an R8 (R16) layer for Y and a GR88 or
/// RG88 (GR1616 or RG1616) layer for UV, each with the same number of planes.
fn plane_layout(depth: Depth, layers: &[DrmPrimeSurfaceDescriptorLayer]) -> Result<Vec<PlaneLayout>, String> {
    let (whole, y_format, uv_formats) = match depth {
        Depth::Eight => (DRM_FORMAT_NV12, DRM_FORMAT_R8, [DRM_FORMAT_GR88, DRM_FORMAT_RG88]),
        Depth::Ten => (DRM_FORMAT_P010, DRM_FORMAT_R16, [DRM_FORMAT_GR1616, DRM_FORMAT_RG1616]),
    };
    let plane = |layer: &DrmPrimeSurfaceDescriptorLayer, i: usize| PlaneLayout {
        object: usize::from(layer.object_index[i]),
        offset: layer.offset[i],
        pitch: layer.pitch[i],
    };
    match layers {
        [layer] if layer.drm_format == whole && matches!(layer.num_planes, 2 | 4) => {
            Ok((0..layer.num_planes as usize).map(|i| plane(layer, i)).collect())
        }
        [y, uv]
            if y.drm_format == y_format
                && uv_formats.contains(&uv.drm_format)
                && matches!(y.num_planes, 1 | 2)
                && uv.num_planes == y.num_planes =>
        {
            let mut planes = vec![plane(y, 0), plane(uv, 0)];
            if y.num_planes == 2 {
                planes.extend([plane(y, 1), plane(uv, 1)]);
            }
            Ok(planes)
        }
        _ => Err(format!(
            "exported surface is {}, expected {:?}",
            layers
                .iter()
                .map(|l| format!("{:?} with {} planes", Fourcc::from(l.drm_format), l.num_planes))
                .collect::<Vec<_>>()
                .join(" + "),
            Fourcc::from(whole)
        )),
    }
}

/// The DRM PRIME descriptor libva imports a [`FrameMemory`] from.
struct VaImport {
    /// Duplicates of the memory's DMA-BUFs, owned by the surface (none for a
    /// shared surface's handle: the owner has them).
    fds: Vec<OwnedFd>,
    memory: Arc<FrameMemory>,
    /// For a handle on a shared surface (see [`FrameMemory::shared_surface`]),
    /// the surface that owns it, kept alive while the handle is in use.
    shared: Option<Owner>,
}

impl ExternalBufferDescriptor for VaImport {
    const MEMORY_TYPE: MemoryType = MemoryType::DrmPrime2;
    type DescriptorAttribute = VADRMPRIMESurfaceDescriptor;

    fn destroy_on_drop(&self) -> bool {
        self.shared.is_none()
    }

    fn va_surface_attribute(&mut self) -> VADRMPRIMESurfaceDescriptor {
        let memory = &self.memory;
        let mut objects: [VADRMPRIMESurfaceDescriptorObject; 4] = Default::default();
        for (object, (fd, (_, size, modifier))) in objects.iter_mut().zip(self.fds.iter().zip(&memory.objects)) {
            *object = VADRMPRIMESurfaceDescriptorObject {
                fd: fd.as_raw_fd(),
                size: *size,
                drm_format_modifier: *modifier,
            };
        }
        let mut layer = VADRMPRIMESurfaceDescriptorLayer {
            drm_format: memory.depth.fourcc(),
            num_planes: memory.planes.len() as u32,
            object_index: [0; 4],
            offset: [0; 4],
            pitch: [0; 4],
        };
        for (i, plane) in memory.planes.iter().enumerate() {
            layer.object_index[i] = plane.object as u32;
            layer.offset[i] = plane.offset;
            layer.pitch[i] = plane.pitch;
        }
        VADRMPRIMESurfaceDescriptor {
            fourcc: memory.depth.fourcc(),
            width: memory.coded.width,
            height: memory.coded.height,
            num_objects: self.fds.len() as u32,
            objects,
            num_layers: 1,
            layers: [layer, Default::default(), Default::default(), Default::default()],
        }
    }
}

/// Free frame memory of one allocation.
#[derive(Debug, Default)]
struct FramePool {
    free: Mutex<Vec<Arc<FrameMemory>>>,
}

impl FramePool {
    fn put(&self, memory: Arc<FrameMemory>) {
        self.free.lock().unwrap_or_else(|p| p.into_inner()).push(memory);
    }

    fn take(self: &Arc<Self>, visible: Resolution) -> Option<VaFrame> {
        let memory = self.free.lock().unwrap_or_else(|p| p.into_inner()).pop()?;
        Some(VaFrame {
            memory,
            visible,
            pool: Arc::downgrade(self),
        })
    }
}

/// A frame cros-codecs decodes into. Dropping it (when neither the decoder
/// nor the renderer holds it any more) returns its memory to the pool.
#[derive(Debug)]
struct VaFrame {
    memory: Arc<FrameMemory>,
    visible: Resolution,
    pool: Weak<FramePool>,
}

impl Drop for VaFrame {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.upgrade() {
            pool.put(self.memory.clone());
        }
    }
}

impl VaFrame {
    fn dmabuf(self: &Arc<Self>, colorimetry: Colorimetry) -> DmabufPicture {
        let memory = &self.memory;
        let planes = memory
            .planes
            .iter()
            .map(|p| {
                let (fd, _, modifier) = &memory.objects[p.object];
                DmabufPlane {
                    fd: fd.as_raw_fd(),
                    offset: p.offset,
                    pitch: p.pitch,
                    modifier: *modifier,
                }
            })
            .collect();
        let mut picture = DmabufPicture::new(
            self.clone(),
            planes,
            (memory.coded.width, memory.coded.height),
            (self.visible.width, self.visible.height),
            colorimetry,
            memory.buffer_id,
        );
        picture.ten_bit = memory.depth == Depth::Ten;
        picture
    }
}

impl VideoFrame for VaFrame {
    type MemDescriptor = VaImport;
    type NativeHandle = Surface<VaImport>;

    fn fourcc(&self) -> Fourcc {
        Fourcc::from(self.memory.depth.fourcc())
    }

    fn resolution(&self) -> Resolution {
        self.visible
    }

    fn get_plane_size(&self) -> Vec<usize> {
        let rows = [self.memory.coded.height, self.memory.coded.height.div_ceil(2)];
        self.memory.planes[..2]
            .iter()
            .zip(rows)
            .map(|(p, rows)| p.pitch as usize * rows as usize)
            .collect()
    }

    fn get_plane_pitch(&self) -> Vec<usize> {
        self.memory.planes[..2].iter().map(|p| p.pitch as usize).collect()
    }

    fn map<'a>(&'a self) -> Result<Box<dyn ReadMapping<'a> + 'a>, String> {
        Err("VA-API frames are read back through their surface".into())
    }

    fn map_mut<'a>(&'a mut self) -> Result<Box<dyn WriteMapping<'a> + 'a>, String> {
        Err("VA-API frames are written by the decoder only".into())
    }

    fn to_native_handle(&self, display: &Rc<Display>) -> Result<Self::NativeHandle, String> {
        self.memory.shared_surface(display)
    }
}

/// The codecs a device with these profiles decodes, HEVC first: Auto keeps
/// this order when they are about as fast, and HEVC looks better than H.264
/// at the same bitrate. (Android's order is the same.)
fn eight_bit_codecs(decodes: impl Fn(libva::VAProfile::Type) -> bool) -> Vec<VideoCodec> {
    let mut codecs = Vec::new();
    if decodes(libva::VAProfile::VAProfileHEVCMain) {
        codecs.push(VideoCodec::Hevc);
    }
    if decodes(libva::VAProfile::VAProfileH264Main) || decodes(libva::VAProfile::VAProfileH264High) {
        codecs.push(VideoCodec::H264);
    }
    if decodes(libva::VAProfile::VAProfileAV1Profile0) {
        codecs.push(VideoCodec::Av1);
    }
    codecs
}

/// What one VA-API device decodes.
struct Capabilities {
    vendor: String,
    codecs: Vec<VideoCodec>,
    /// Codecs it also decodes in 10 bits into P010 surfaces (HEVC Main10,
    /// AV1 profile 0).
    ten_bit: Vec<VideoCodec>,
}

impl Capabilities {
    fn query(node: &Path) -> Result<Self, String> {
        let display = Display::open_drm_display(node).map_err(|e| e.to_string())?;
        let vendor = display
            .query_vendor_string()
            .unwrap_or_else(|_| "unknown driver".to_owned());
        let profiles = display
            .query_config_profiles()
            .map_err(|e| format!("listing profiles: {e}"))?;
        let decodes = |profile| {
            profiles.contains(&profile)
                && display
                    .query_config_entrypoints(profile)
                    .is_ok_and(|e| e.contains(&libva::VAEntrypoint::VAEntrypointVLD))
        };
        let codecs = eight_bit_codecs(decodes);
        if codecs.is_empty() {
            return Err(format!("{vendor}: no supported hardware profiles"));
        }
        Self::check_node_surface(&display, &vendor, node, 64, 64)?;
        let ten_bit = Self::ten_bit(&display, &decodes);
        Ok(Self {
            vendor,
            codecs,
            ten_bit,
        })
    }

    /// The codecs `display` decodes in 10 bits: the profile with the
    /// decoding entry point, 10-bit 4:2:0 among its render target formats,
    /// and a P010 surface that can be made.
    fn ten_bit(display: &Rc<Display>, decodes: &dyn Fn(libva::VAProfile::Type) -> bool) -> Vec<VideoCodec> {
        let ten_bit_target = |profile| {
            let mut attributes = [libva::VAConfigAttrib {
                type_: libva::VAConfigAttribType::VAConfigAttribRTFormat,
                value: 0,
            }];
            decodes(profile)
                && display
                    .get_config_attributes(profile, libva::VAEntrypoint::VAEntrypointVLD, &mut attributes)
                    .is_ok()
                && attributes[0].value != libva::VA_ATTRIB_NOT_SUPPORTED
                && attributes[0].value & libva::VA_RT_FORMAT_YUV420_10 != 0
        };
        let mut codecs = Vec::new();
        if ten_bit_target(libva::VAProfile::VAProfileHEVCMain10) {
            codecs.push(VideoCodec::Hevc);
        }
        if ten_bit_target(libva::VAProfile::VAProfileAV1Profile0) {
            codecs.push(VideoCodec::Av1);
        }
        if !codecs.is_empty()
            && display
                .create_surfaces::<()>(
                    libva::VA_RT_FORMAT_YUV420_10,
                    Some(libva::VA_FOURCC_P010),
                    64,
                    64,
                    Some(UsageHint::USAGE_HINT_DECODER),
                    vec![()],
                )
                .is_err()
        {
            codecs.clear();
        }
        codecs
    }

    /// [`Self::check_surface`] in the node's mode. When imported memory fails
    /// there and the driver's own surfaces pass, the node switches to those.
    fn check_node_surface(
        display: &Rc<Display>,
        vendor: &str,
        node: &Path,
        width: u32,
        height: u32,
    ) -> Result<SurfaceMode, String> {
        let mode = surface_mode(node);
        match Self::check_surface(display, vendor, width, height, mode) {
            Err(imported) if mode == SurfaceMode::Imported && forced_surface_mode().is_none() => {
                Self::check_surface(display, vendor, width, height, SurfaceMode::Driver)
                    .map_err(|_| imported.clone())?;
                info!(
                    "VA-API on {}: {imported}; decoding into the driver's own surfaces",
                    node.display()
                );
                use_driver_surfaces(node);
                Ok(SurfaceMode::Driver)
            }
            result => result.map(|()| mode),
        }
    }

    /// Whether a surface of this size exports as DMA-BUFs, and with imported
    /// memory, whether those import back.
    fn check_surface(
        display: &Rc<Display>,
        vendor: &str,
        width: u32,
        height: u32,
        mode: SurfaceMode,
    ) -> Result<(), String> {
        let surfaces = display
            .create_surfaces::<()>(
                libva::VA_RT_FORMAT_YUV420,
                Some(libva::VA_FOURCC_NV12),
                width,
                height,
                Some(UsageHint::USAGE_HINT_DECODER),
                vec![()],
            )
            .map_err(|e| format!("{vendor}: creating a surface: {e}"))?;
        let memory =
            Arc::new(FrameMemory::export(&surfaces[0], 0, mode, Depth::Eight).map_err(|e| format!("{vendor}: {e}"))?);
        if mode == SurfaceMode::Imported {
            memory.import(display).map_err(|e| format!("{vendor}: {e}"))?;
        }
        Ok(())
    }
}

/// The 10-bit codecs of the device [`probe`] chose, once it has.
static TEN_BIT: std::sync::OnceLock<Vec<VideoCodec>> = std::sync::OnceLock::new();

/// The codecs the chosen VA-API device decodes in 10 bits, once [`probe`]
/// picked one (for reports).
pub fn ten_bit_codecs() -> Option<&'static [VideoCodec]> {
    TEN_BIT.get().map(Vec::as_slice)
}

/// Whether the last decoder [`probe`] made offers 10-bit (HDR10) formats,
/// and if not, why.
static TEN_BIT_OFFER: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// [`TEN_BIT_OFFER`], for reports: "offered (...)" or "not offered: why".
pub fn ten_bit_offer() -> Option<String> {
    TEN_BIT_OFFER.lock().unwrap_or_else(|p| p.into_inner()).clone()
}

/// Every render node's VA-API driver and its 8- and 10-bit decoding, one
/// line each (`hestia check-hdr`).
pub fn describe_devices() -> Vec<String> {
    let nodes = render_nodes(None);
    if nodes.is_empty() {
        return vec!["no GPU render nodes in /dev/dri".into()];
    }
    nodes
        .into_iter()
        .map(|node| match catch_unwind(|| Capabilities::query(&node)) {
            Ok(Ok(caps)) => format!(
                "{}: {}: decodes {:?}; in 10 bits (P010): {}",
                node.display(),
                caps.vendor,
                caps.codecs,
                if caps.ten_bit.is_empty() {
                    "none".to_owned()
                } else {
                    format!("{:?}", caps.ten_bit)
                }
            ),
            Ok(Err(e)) => format!("{}: {e}", node.display()),
            Err(panic) => format!(
                "{}: probing panicked: {}",
                node.display(),
                panic_message(panic.as_ref())
            ),
        })
        .collect()
}

/// The device [`probe`] would choose for `window`, by name, and the codecs it
/// decodes in 10 bits, whether or not HDR can be shown.
pub fn ten_bit_device(window: Option<&GpuOutput>) -> Option<(String, Vec<VideoCodec>)> {
    let (node, caps) = choose_device(window)?;
    Some((format!("VA-API on {} ({})", node.display(), caps.vendor), caps.ten_bit))
}

/// Opens VA-API on the window renderer's GPU, or the first render node that
/// works, and checks which codecs it decodes and that decoding into shared
/// memory works there. `None` when nothing does: the caller uses software.
pub fn probe(colorimetry: Colorimetry, output: Option<Arc<GpuOutput>>) -> Option<DecoderChoice> {
    let (node, caps) = choose_device(output.as_deref())?;
    let _ = TEN_BIT.set(caps.ten_bit.clone());
    let mut decoder = VaapiDecoder::new(node, caps, colorimetry, output);
    decoder.offer_ten_bit = decoder.can_show_ten_bit();
    let formats = decoder.formats();
    Some((Box::new(decoder), formats))
}

fn choose_device(window: Option<&GpuOutput>) -> Option<(PathBuf, Capabilities)> {
    let preferred = window.and_then(GpuOutput::render_node);
    for node in render_nodes(preferred) {
        match catch_unwind(|| Capabilities::query(&node)) {
            Ok(Ok(caps)) => {
                info!(
                    "VA-API on {}: {} decodes {:?}; in 10 bits: {:?}",
                    node.display(),
                    caps.vendor,
                    caps.codecs,
                    caps.ten_bit
                );
                return Some((node, caps));
            }
            Ok(Err(e)) => info!("VA-API on {}: {e}", node.display()),
            Err(panic) => warn!(
                "VA-API on {}: probing panicked: {}",
                node.display(),
                panic_message(panic.as_ref())
            ),
        }
    }
    None
}

/// The codec-specific cros-codecs decoder.
enum Codec {
    H264(Box<StatelessDecoder<H264, VaapiBackend<VaFrame>>>),
    H265(Box<StatelessDecoder<H265, VaapiBackend<VaFrame>>>),
    Av1(Box<StatelessDecoder<Av1, VaapiBackend<VaFrame>>>),
}

macro_rules! with_decoder {
    ($codec:expr, $decoder:ident => $body:expr) => {
        match $codec {
            Codec::H264($decoder) => $body,
            Codec::H265($decoder) => $body,
            Codec::Av1($decoder) => $body,
        }
    };
}

/// A decoded picture, ready.
struct Output {
    frame: Arc<VaFrame>,
    /// The decoder's handle on it, holding the surface it was decoded into.
    handle: Rc<RefCell<VaapiDecodedHandle<VaFrame>>>,
}

enum Event {
    Frame(Output),
    FormatChanged,
}

/// Why an access unit was not decoded.
enum FeedError {
    /// A libva call failed.
    Va(String),
    Other(String),
}

impl From<FeedError> for String {
    fn from(error: FeedError) -> Self {
        match error {
            FeedError::Va(why) | FeedError::Other(why) => why,
        }
    }
}

impl From<String> for FeedError {
    fn from(why: String) -> Self {
        Self::Other(why)
    }
}

impl From<DecodeError> for FeedError {
    fn from(error: DecodeError) -> Self {
        // With every cause: cros-codecs puts its context ("while syncing
        // picture") in front of the libva status.
        match describe(&error) {
            (why, true) => Self::Va(why),
            (why, false) => Self::Other(why),
        }
    }
}

/// Everything that holds libva objects; lives on the decoder thread.
struct Session {
    thread: ThreadId,
    node: PathBuf,
    kind: VideoCodec,
    mode: SurfaceMode,
    /// A picture came out of this session.
    decoded: bool,
    display: Rc<Display>,
    codec: Codec,
    pool: Arc<FramePool>,
    /// The allocation the pool's memory was exported from; kept while the
    /// memory is in use.
    surfaces: Vec<Rc<Surface<()>>>,
    generation: u64,
    /// Coded size, frame count and sample depth of the current allocation.
    allocation: Option<(Resolution, usize, Depth)>,
    visible: Resolution,
    /// The driver's image formats, listed on the first read-back.
    image_formats: Vec<libva::VAImageFormat>,
    /// The image pictures are read back into, kept between pictures: the
    /// NVIDIA driver allocates a fresh buffer for every new image, so
    /// creating one per picture costs an allocation and page faults each time.
    read_image: Option<libva::ReusableImage>,
    ready: Vec<Output>,
    /// How long the last read-back took: reading the picture into the
    /// read-back image and mapping it, then the CPU work on its planes (a plane copy, or colour
    /// conversion without the GPU renderer).
    last_read_back: Option<(Duration, Duration)>,
}

impl Drop for Session {
    fn drop(&mut self) {
        forget_decode_surfaces();
    }
}

impl Session {
    fn open(node: &Path, codec: VideoCodec) -> Result<Self, String> {
        Self::open_in(node, codec, surface_mode(node))
    }

    fn open_in(node: &Path, kind: VideoCodec, mode: SurfaceMode) -> Result<Self, String> {
        let display = Display::open_drm_display(node).map_err(|e| e.to_string())?;
        let blocking = BlockingMode::Blocking;
        let codec = match kind {
            VideoCodec::H264 => {
                let mut decoder = StatelessDecoder::<H264, VaapiBackend<VaFrame>>::new_vaapi(display.clone(), blocking)
                    .map_err(|e| e.to_string())?;
                decoder.set_low_delay(true);
                Codec::H264(Box::new(decoder))
            }
            VideoCodec::Hevc => {
                let mut decoder = StatelessDecoder::<H265, VaapiBackend<VaFrame>>::new_vaapi(display.clone(), blocking)
                    .map_err(|e| e.to_string())?;
                decoder.set_low_delay(true);
                Codec::H265(Box::new(decoder))
            }
            VideoCodec::PyroWave => return Err("PyroWave requires the Vulkan decoder".into()),
            VideoCodec::Av1 => Codec::Av1(Box::new(
                StatelessDecoder::<Av1, VaapiBackend<VaFrame>>::new_vaapi(display.clone(), blocking)
                    .map_err(|e| e.to_string())?,
            )),
        };
        Ok(Self {
            thread: std::thread::current().id(),
            node: node.to_owned(),
            kind,
            mode,
            decoded: false,
            display,
            codec,
            pool: Arc::default(),
            surfaces: Vec::new(),
            generation: 0,
            allocation: None,
            visible: Resolution::default(),
            image_formats: Vec::new(),
            read_image: None,
            ready: Vec::new(),
            last_read_back: None,
        })
    }

    /// Feeds one access unit; returns the newest picture it completed. When
    /// a libva call fails before any picture came out of imported memory,
    /// the node switches to the driver's own surfaces (see [`SurfaceMode`])
    /// and the access unit goes to a new session in that mode.
    fn feed(&mut self, timestamp: u64, data: &[u8]) -> Result<Option<Output>, String> {
        match self.feed_unit(timestamp, data) {
            Err(FeedError::Va(why))
                if self.mode == SurfaceMode::Imported && !self.decoded && forced_surface_mode().is_none() =>
            {
                warn!(
                    "VA-API on {}: decoding into imported memory failed ({why}); \
                     decoding into the driver's own surfaces",
                    self.node.display()
                );
                use_driver_surfaces(&self.node);
                *self = Self::open_in(&self.node, self.kind, SurfaceMode::Driver)?;
                Ok(self.feed_unit(timestamp, data)?)
            }
            result => Ok(result?),
        }
    }

    fn feed_unit(&mut self, timestamp: u64, data: &[u8]) -> Result<Option<Output>, FeedError> {
        let mut rest = data;
        let mut waits = 0;
        // Zero bytes after the last NAL unit are padding (Annex B
        // `trailing_zero_8bits`), not a unit to decode.
        while rest.iter().any(|&b| b != 0) {
            let pool = self.pool.clone();
            let visible = self.visible;
            let mut alloc = move || pool.take(visible);
            match with_decoder!(&mut self.codec, d => d.decode(timestamp, rest, &mut alloc)) {
                Ok(0) => break,
                Ok(n) => rest = rest.get(n..).unwrap_or_default(),
                Err(DecodeError::CheckEvents) => {
                    waits += 1;
                    if waits > MAX_EVENT_WAITS {
                        return Err(FeedError::Other("the decoder keeps waiting for events".into()));
                    }
                    self.drain_events()?;
                }
                Err(DecodeError::NotEnoughOutputBuffers(_)) => {
                    self.drain_events()?;
                    return Err(FeedError::Other(
                        "no free output frame (all are held as references or for display)".into(),
                    ));
                }
                Err(e) => return Err(e.into()),
            }
        }
        let ended = match &mut self.codec {
            Codec::H264(d) => d.end_access_unit(),
            Codec::H265(d) => d.end_access_unit(),
            Codec::Av1(_) => Ok(()),
        };
        ended?;
        self.drain_events()?;
        // Older pictures still in the queue (none in low-delay mode) are
        // superseded by the newest.
        let newest = self.ready.pop();
        self.ready.clear();
        Ok(newest)
    }

    /// Takes the decoder's pending events: pictures into `ready`, format
    /// changes into a new allocation.
    fn drain_events(&mut self) -> Result<(), String> {
        loop {
            let event = with_decoder!(&mut self.codec, d => d.next_event().map(|e| match e {
                DecoderEvent::FrameReady(handle) => Event::Frame(Output {
                    frame: handle.video_frame(),
                    handle,
                }),
                DecoderEvent::FormatChanged => Event::FormatChanged,
            }));
            match event {
                None => return Ok(()),
                Some(Event::Frame(output)) => {
                    self.decoded = true;
                    self.ready.push(output);
                }
                Some(Event::FormatChanged) => self.allocate()?,
            }
        }
    }

    /// (Re)allocates the frames for the stream's current parameters; keeps
    /// the current ones when they still fit.
    fn allocate(&mut self) -> Result<(), String> {
        let info = with_decoder!(&self.codec, d => d.stream_info().cloned())
            .ok_or("no stream information after a format change")?;
        self.visible = info.display_resolution;
        let count = info.min_num_frames + EXTRA_FRAMES;
        let depth = match info.format {
            DecodedFormat::NV12 => Depth::Eight,
            // P010 surfaces (cros-codecs names 10-bit 4:2:0 `I010`).
            DecodedFormat::I010 => Depth::Ten,
            other => return Err(format!("the stream decodes to {other:?}, not 8- or 10-bit 4:2:0")),
        };
        let wanted = (info.coded_resolution, count, depth);
        if self.allocation == Some(wanted) {
            return Ok(());
        }
        let coded = info.coded_resolution;
        let surfaces = self
            .display
            .create_surfaces::<()>(
                depth.rt_format(),
                Some(depth.fourcc()),
                coded.width,
                coded.height,
                Some(UsageHint::USAGE_HINT_DECODER),
                vec![(); count],
            )
            .map_err(|e| format!("allocating {count} {}x{} surfaces: {e}", coded.width, coded.height))?;
        let surfaces: Vec<_> = surfaces.into_iter().map(Rc::new).collect();
        self.generation += 1;
        forget_decode_surfaces();
        let pool = Arc::new(FramePool::default());
        for surface in &surfaces {
            let memory = Arc::new(FrameMemory::export(surface, self.generation, self.mode, depth)?);
            if self.mode == SurfaceMode::Driver {
                DECODE_SURFACES.with(|surfaces| {
                    surfaces
                        .borrow_mut()
                        .insert(memory.buffer_id, Owner::Driver(surface.clone()))
                });
            }
            pool.put(memory);
        }
        info!(
            "VA-API: {count} {} frames of {}x{} ({}x{} shown{})",
            match depth {
                Depth::Eight => "8-bit",
                Depth::Ten => "10-bit",
            },
            coded.width,
            coded.height,
            self.visible.width,
            self.visible.height,
            match self.mode {
                SurfaceMode::Imported => "",
                SurfaceMode::Driver => ", decoded in the driver's own surfaces",
            }
        );
        // Frames of the previous allocation still on screen keep their own
        // memory; they just don't come back to the new pool.
        self.pool = pool;
        self.surfaces = surfaces;
        self.allocation = Some(wanted);
        Ok(())
    }

    /// Drops pending output and references; decoding resumes at the next
    /// keyframe.
    fn flush(&mut self) -> Result<(), String> {
        with_decoder!(&mut self.codec, d => d.flush()).map_err(|e| describe(&e).0)?;
        self.drain_events()?;
        self.ready.clear();
        Ok(())
    }

    /// Reads a picture back as NV12 (P010 for a 10-bit picture: 16-bit
    /// little-endian samples) and hands its planes' bytes to `f`:
    /// `(y, y_stride, uv, uv_stride)`.
    fn read_back<R>(&mut self, output: &Output, f: impl FnOnce(&[u8], usize, &[u8], usize) -> R) -> Result<R, String> {
        let frame = &output.frame;
        if frame.memory.generation != self.generation {
            return Err("picture from an earlier allocation".into());
        }
        if self.image_formats.is_empty() {
            self.image_formats = self
                .display
                .query_image_formats()
                .map_err(|e| format!("listing image formats: {e}"))?;
        }
        let fourcc = frame.memory.depth.fourcc();
        let format = *self
            .image_formats
            .iter()
            .find(|f| f.fourcc == fourcc)
            .ok_or_else(|| format!("the driver has no {:?} images", Fourcc::from(fourcc)))?;
        // The surface the picture was decoded into. With imported memory that
        // is not the one the memory was exported from, which never had a
        // decoding context: NVIDIA's driver refuses to read that one
        // ("invalid VAContextID").
        let handle = output.handle.borrow();
        let surface = handle.surface();
        let visible = (frame.visible.width, frame.visible.height);
        let coded = surface.size();
        if coded.0 < visible.0 || coded.1 < visible.1 {
            return Err(format!(
                "picture {coded:?} is smaller than its visible area {visible:?}"
            ));
        }
        let started = Instant::now();
        if self
            .read_image
            .as_ref()
            .is_none_or(|image| image.size() != coded || image.image().format.fourcc != fourcc)
        {
            self.read_image = None;
            let image = libva::ReusableImage::new(&self.display, format, coded)
                .map_err(|e| format!("creating the read-back image: {e}"))?;
            self.read_image = Some(image);
        }
        let Some(image) = self.read_image.as_mut() else {
            return Err("no read-back image".into());
        };
        let va = *image.image();
        let mapped = image
            .read_from(surface)
            .map_err(|e| format!("reading the picture back: {e}"))?;
        let read_back = started.elapsed();
        let data = mapped.as_ref();
        let (y_offset, uv_offset) = (va.offsets[0] as usize, va.offsets[1] as usize);
        let (Some(y), Some(uv)) = (data.get(y_offset..), data.get(uv_offset..)) else {
            return Err("read-back image is shorter than its planes".into());
        };
        let copy_started = Instant::now();
        let result = f(y, va.pitches[0] as usize, uv, va.pitches[1] as usize);
        drop(mapped);
        self.last_read_back = Some((read_back, copy_started.elapsed()));
        Ok(result)
    }
}

/// The top byte of each 16-bit little-endian sample in `rows` rows of
/// `samples` samples, `stride` bytes apart: P010 as 8-bit, tightly packed.
fn top_bytes(plane: &[u8], stride: usize, samples: usize, rows: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples * rows);
    for row in 0..rows {
        let start = (row * stride).min(plane.len());
        let line = plane
            .get(start..(start + 2 * samples).min(plane.len()))
            .unwrap_or_default();
        out.extend(line.chunks_exact(2).map(|sample| sample[1]));
        // A short read-back image: pad rather than shift later rows.
        out.resize((row + 1) * samples, 0);
    }
    out
}

/// How the last picture went out (for the decoder's name).
#[derive(Clone, Copy, PartialEq, Eq)]
enum OutputMode {
    None,
    ZeroCopy,
    GpuColour,
    CpuColour,
}

/// The VA-API [`FrameDecoder`].
pub struct VaapiDecoder {
    node: PathBuf,
    vendor: String,
    codecs: Vec<VideoCodec>,
    /// The codecs it decodes in 10 bits too.
    ten_bit: Vec<VideoCodec>,
    /// 10-bit (HDR10) formats are offered: the window shows them as HDR.
    offer_ten_bit: bool,
    colorimetry: Colorimetry,
    output: Option<Arc<GpuOutput>>,
    planes: Arc<PlanePool>,
    format: Option<VideoFormat>,
    session: Option<Session>,
    mode: OutputMode,
    failed: Option<String>,
    /// Why pictures are always read back, never handed over as DMA-BUFs
    /// (see [`copy_reason`]).
    copy_only: Option<String>,
    /// Strict GPU-only: never read a picture back (see
    /// [`FrameDecoder::require_gpu_output`]).
    strict: bool,
    /// A newer frame is already queued (see
    /// [`FrameDecoder::set_newer_frame_waiting`]).
    newer_waiting: bool,
    /// When a picture last left by a copy. A copy is skipped only within
    /// [`MAX_SKIPPED_COPIES`] of it, so a queue that never empties still
    /// shows pictures.
    last_copy: Option<Instant>,
    stats: Option<Arc<DecodeStats>>,
    /// The host's HDR10 static metadata (10-bit streams).
    hdr_metadata: Option<HdrMetadataSource>,
    /// The transfer function of the last keyframe (10-bit streams), and so
    /// of the pictures up to the next one.
    transfer: u32,
}

/// H.273 transfer_characteristics when the stream doesn't say.
const TRANSFER_UNSPECIFIED: u32 = 2;

/// The H.273 transfer_characteristics code in the stream headers of a
/// keyframe; `None` without headers that can be read.
fn header_transfer(codec: VideoCodec, data: &[u8]) -> Option<u32> {
    match codec {
        VideoCodec::Hevc => {
            let mut cursor = std::io::Cursor::new(data);
            loop {
                let nalu = h265::Nalu::next(&mut cursor).ok()?;
                if nalu.header.type_ == h265::NaluType::SpsNut {
                    let mut parser = h265::Parser::default();
                    let sps = parser.parse_sps(&nalu).ok()?;
                    return Some(sps.vui_parameters.transfer_characteristics);
                }
            }
        }
        VideoCodec::Av1 => {
            let mut parser = av1::Parser::default();
            let mut rest = data;
            loop {
                let used = match parser.read_obu(rest).ok()? {
                    av1::ObuAction::Drop(n) => n as usize,
                    av1::ObuAction::Process(obu) if obu.header.obu_type == av1::ObuType::SequenceHeader => {
                        parser.parse_obu(obu).ok()?;
                        let header = parser.sequence_header.as_ref()?;
                        return Some(header.color_config.transfer_characteristics as u32);
                    }
                    av1::ObuAction::Process(obu) => obu.bytes_used,
                };
                rest = rest.get(used..)?;
            }
        }
        VideoCodec::H264 | VideoCodec::PyroWave => None,
    }
}

/// Longest time pictures may go uncopied because newer frames are waiting:
/// about three refreshes of a 60 Hz display.
const MAX_SKIPPED_COPIES: Duration = Duration::from_millis(50);

/// Whether to skip copying a picture decoded at `now`: only while a newer
/// frame is waiting and a picture was copied within [`MAX_SKIPPED_COPIES`].
/// The first picture, and the first after a reset, is always copied.
fn skip_copy(newer_waiting: bool, last_copy: Option<Instant>, now: Instant) -> bool {
    newer_waiting && last_copy.is_some_and(|at| now.saturating_duration_since(at) < MAX_SKIPPED_COPIES)
}

/// Whether a driver's pictures must be read back rather than shown from
/// their DMA-BUFs. The NVIDIA VA-API driver (nvidia-vaapi-driver) ignores
/// imported memory before 0.0.18 and decodes into memory of its own, so the
/// DMA-BUFs never get the picture; later versions can still show a picture
/// before its copy has finished (nvidia-vaapi-driver#482). Reading back
/// from the decoded surface is right with every version.
fn copies_only(vendor: &str) -> bool {
    vendor.contains("NVDEC")
}

/// Why pictures decoded on `node` can't be shown from their DMA-BUFs:
/// because of the driver, or because `window`, the GPU that draws, is known
/// to be another one. Its driver could refuse the pictures or show garbage.
fn copy_reason(vendor: &str, node: &Path, window: Option<&Path>) -> Option<String> {
    if copies_only(vendor) {
        return Some(format!("the {vendor} VA-API driver needs it"));
    }
    // The same device can have two names.
    let device = |path: &Path| Some(std::fs::metadata(path).ok()?.rdev());
    let window = window.filter(|window| {
        *window != node && !matches!((device(window), device(node)), (Some(a), Some(b)) if a == b && a != 0)
    })?;
    Some(format!(
        "{} decodes, but the window is drawn by {}",
        node.display(),
        window.display()
    ))
}

// SAFETY: the only non-`Send` state is `session` (libva objects counted with
// `Rc`). It is created by the first `decode_timed` call, which `DecodingSink`
// makes on its decoder thread after moving the decoder there, and it is only
// touched on the thread that created it: `session_on_this_thread` refuses
// any other, and `Drop` leaks a session found on another thread instead of
// dropping it there. Everything else is `Send`.
unsafe impl Send for VaapiDecoder {}

impl VaapiDecoder {
    fn new(node: PathBuf, caps: Capabilities, colorimetry: Colorimetry, output: Option<Arc<GpuOutput>>) -> Self {
        let window = output.as_ref().and_then(|gpu| gpu.render_node());
        let copy_only = copy_reason(&caps.vendor, &node, window.as_deref());
        if let Some(why) = &copy_only {
            info!(
                "VA-API ({}): pictures are copied, not shown from their DMA-BUFs: {why}",
                caps.vendor
            );
        }
        Self {
            copy_only,
            strict: false,
            newer_waiting: false,
            last_copy: None,
            stats: None,
            hdr_metadata: None,
            transfer: TRANSFER_UNSPECIFIED,
            node,
            vendor: caps.vendor,
            codecs: caps.codecs,
            ten_bit: caps.ten_bit,
            offer_ten_bit: false,
            colorimetry,
            output,
            planes: Arc::new(PlanePool::default()),
            format: None,
            session: None,
            mode: OutputMode::None,
            failed: None,
        }
    }

    /// The formats to offer the host: 8-bit 4:2:0 in every codec the device
    /// decodes, and 10-bit in those it decodes in 10 bits when the window
    /// shows them as HDR (see [`Self::can_show_ten_bit`]). The host only gets
    /// 10-bit ones when HDR is on in the stream settings.
    pub fn formats(&self) -> Vec<VideoFormat> {
        let eight = self.codecs.iter().map(|&codec| VideoFormat {
            codec,
            ten_bit: false,
            yuv444: false,
        });
        let ten = self
            .ten_bit
            .iter()
            .filter(|_| self.offer_ten_bit)
            .filter(|codec| self.codecs.contains(codec))
            .map(|&codec| VideoFormat {
                codec,
                ten_bit: true,
                yuv444: false,
            });
        eight.chain(ten).collect()
    }

    /// Whether 10-bit pictures would be shown as HDR: the device decodes
    /// 10 bits, the window's renderer draws them, the compositor has a screen
    /// in HDR mode, and the window can have a surface for it. (A screen that
    /// isn't in HDR mode stays on SDR video, which the host renders better than
    /// a tone map here.) Logs what is missing.
    fn can_show_ten_bit(&self) -> bool {
        let missing = if self.ten_bit.is_empty() {
            format!("the {} VA-API driver decodes no codec in 10 bits", self.vendor)
        } else if let Some(gpu) = self.output.as_ref().filter(|gpu| gpu.ten_bit()) {
            match gpu.hdr_shown() {
                Ok(_) => {
                    let copies = !gpu.ten_bit_dmabuf() || self.copy_only.is_some();
                    let offer = format!(
                        "offered in {:?} ({})",
                        self.ten_bit,
                        if copies { "pictures copied" } else { "zero-copy" }
                    );
                    info!("HDR video: {offer}");
                    *TEN_BIT_OFFER.lock().unwrap_or_else(|p| p.into_inner()) = Some(offer);
                    return true;
                }
                Err(e) => e,
            }
        } else {
            "the window's GPU renderer doesn't draw 10-bit pictures".into()
        };
        info!("HDR video: not offered: {missing}");
        *TEN_BIT_OFFER.lock().unwrap_or_else(|p| p.into_inner()) = Some(format!("not offered: {missing}"));
        false
    }

    fn close_session(&mut self) {
        if let Some(session) = self.session.take()
            && session.thread != std::thread::current().id()
        {
            // Its `Rc`s must not be touched here; leaking it is the safe choice.
            std::mem::forget(session);
        }
    }

    fn fail(&mut self, why: String) {
        warn!("VA-API decoder stopped: {why}");
        self.failed = Some(why);
    }

    /// The session, created on the first call; `None` (after recording a
    /// failure) if it cannot be opened or belongs to another thread.
    fn session_on_this_thread(&mut self) -> Option<&mut Session> {
        if self.failed.is_some() {
            return None;
        }
        if self.session.is_none() {
            let Some(format) = self.format else {
                self.fail("used before configure".into());
                return None;
            };
            let node = self.node.clone();
            match catch_unwind(|| Session::open(&node, format.codec)) {
                Ok(Ok(session)) => {
                    info!(
                        "VA-API decoding {:?} on {} ({})",
                        format.codec,
                        node.display(),
                        self.vendor
                    );
                    self.session = Some(session);
                }
                Ok(Err(e)) => {
                    self.fail(format!("VA-API: {e}"));
                    return None;
                }
                Err(panic) => {
                    self.fail(format!(
                        "VA-API panicked opening the decoder: {}",
                        panic_message(panic.as_ref())
                    ));
                    return None;
                }
            }
        }
        if self
            .session
            .as_ref()
            .is_some_and(|s| s.thread != std::thread::current().id())
        {
            self.fail("VA-API decoder used from two threads".into());
            return None;
        }
        self.session.as_mut()
    }

    /// Whether pictures leave by a copy rather than as DMA-BUFs: where the
    /// renderer doesn't import NV12, or P010 for 10-bit pictures.
    fn copies(&self) -> bool {
        let ten_bit = self.format.is_some_and(|f| f.ten_bit);
        self.copy_only.is_some()
            || !self
                .output
                .as_ref()
                .is_some_and(|gpu| if ten_bit { gpu.ten_bit_dmabuf() } else { gpu.dmabuf() })
    }

    /// The host's HDR mode and static metadata as they are now.
    fn host_hdr(&self) -> HostHdr {
        self.hdr_metadata
            .as_ref()
            .map(|source| *source.lock().unwrap_or_else(|p| p.into_inner()))
            .unwrap_or_default()
    }

    /// Reads the transfer function from a 10-bit keyframe's headers. A new
    /// encode session, which a switch to or from HDR takes, starts with one.
    fn note_transfer(&mut self, frame: &EncodedFrame) {
        let Some(format) = self.format.filter(|format| format.ten_bit && frame.keyframe) else {
            return;
        };
        // The parsers can panic on malformed input. Without readable headers
        // the previous ones still apply.
        if let Ok(Some(transfer)) = catch_unwind(|| header_transfer(format.codec, &frame.data)) {
            self.transfer = transfer;
        }
    }

    /// Hands `output` on the way the renderer can take it.
    fn present(&mut self, output: Output, out: &mut DecodedFrame) -> Result<(), String> {
        let frame = output.frame.clone();
        let (width, height) = (frame.visible.width, frame.visible.height);
        let colorimetry = self.colorimetry;
        let host = self.host_hdr();
        let hdr_metadata = host.metadata;
        let gpu = self.output.as_ref();
        let session = self.session.as_mut().ok_or("no VA-API session")?;
        if frame.memory.depth == Depth::Ten {
            let sdr = !host.pq_for(self.transfer);
            let colorimetry = colorimetry.for_ten_bit(sdr);
            if self.copy_only.is_none() && gpu.is_some_and(|gpu| gpu.ten_bit_dmabuf()) {
                let mut picture = frame.dmabuf(colorimetry);
                picture.sdr = sdr;
                picture.hdr_metadata = hdr_metadata;
                out.width = width;
                out.height = height;
                out.buffer = FrameBuffer::Native(NativePicture::Dmabuf(picture));
                self.mode = OutputMode::ZeroCopy;
                return Ok(());
            }
            if gpu.is_some_and(|gpu| gpu.ten_bit()) {
                let pool = &self.planes;
                let mut picture = session.read_back(&output, |y, y_stride, uv, uv_stride| {
                    P010Picture::copy_from_p010(
                        pool,
                        (y, uv),
                        (y_stride, uv_stride),
                        width as usize,
                        height as usize,
                        colorimetry,
                    )
                })??;
                picture.sdr = sdr;
                picture.hdr_metadata = hdr_metadata;
                out.width = width;
                out.height = height;
                out.buffer = FrameBuffer::Native(NativePicture::P010(picture));
                self.mode = OutputMode::GpuColour;
                return Ok(());
            }
            // Without a renderer that draws 10-bit pictures: the top 8 bits
            // of each sample, converted on the CPU. The values stay as the
            // stream encodes them (PQ for HDR10), so HDR looks washed out;
            // this is for checking the decoder, not for watching.
            let pixels = out.reshape(width, height);
            session.read_back(&output, |y, y_stride, uv, uv_stride| {
                let (w, h) = (width as usize, height as usize);
                let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
                let y8 = top_bytes(y, y_stride, w, h);
                let uv8 = top_bytes(uv, uv_stride, 2 * cw, ch);
                let source = Yuv420 {
                    y: &y8,
                    u: &uv8,
                    v: uv8.get(1..).unwrap_or_default(),
                    y_stride: w,
                    u_stride: 2 * cw,
                    v_stride: 2 * cw,
                    uv_pixel_stride: 2,
                    width: w,
                    height: h,
                };
                yuv420_to_rgba(&source, colorimetry, pixels);
            })?;
            self.mode = OutputMode::CpuColour;
            return Ok(());
        }
        if self.copy_only.is_none() && gpu.is_some_and(|gpu| gpu.dmabuf()) {
            out.width = width;
            out.height = height;
            out.buffer = FrameBuffer::Native(NativePicture::Dmabuf(frame.dmabuf(colorimetry)));
            self.mode = OutputMode::ZeroCopy;
            return Ok(());
        }
        if gpu.is_some_and(|gpu| gpu.available()) {
            let pool = &self.planes;
            let picture = session.read_back(&output, |y, y_stride, uv, uv_stride| {
                PlanarPicture::copy_from_nv12(
                    pool,
                    (y, uv),
                    (y_stride, uv_stride),
                    width as usize,
                    height as usize,
                    colorimetry,
                )
            })??;
            out.width = width;
            out.height = height;
            out.buffer = FrameBuffer::Native(NativePicture::Planar(picture));
            self.mode = OutputMode::GpuColour;
            return Ok(());
        }
        let pixels = out.reshape(width, height);
        session.read_back(&output, |y, y_stride, uv, uv_stride| {
            let source = Yuv420 {
                y,
                u: uv,
                v: uv.get(1..).unwrap_or_default(),
                y_stride,
                u_stride: uv_stride,
                v_stride: uv_stride,
                uv_pixel_stride: 2,
                width: width as usize,
                height: height as usize,
            };
            yuv420_to_rgba(&source, colorimetry, pixels);
        })?;
        self.mode = OutputMode::CpuColour;
        Ok(())
    }
}

impl Drop for VaapiDecoder {
    fn drop(&mut self) {
        self.close_session();
    }
}

impl FrameDecoder for VaapiDecoder {
    fn name(&self) -> &'static str {
        match self.mode {
            OutputMode::None => "VA-API (hardware)",
            OutputMode::ZeroCopy => "VA-API (hardware, zero-copy)",
            OutputMode::GpuColour => "VA-API (hardware, copied, GPU colour)",
            OutputMode::CpuColour => "VA-API (hardware, copied, CPU colour)",
        }
    }

    fn driver(&self) -> String {
        format!("VA-API on {} ({})", self.node.display(), self.vendor)
    }

    fn supports(&self, format: VideoFormat) -> bool {
        self.codecs.contains(&format.codec)
            && !format.yuv444
            && (!format.ten_bit
                || (self.ten_bit.contains(&format.codec)
                    // Strict GPU-only: only when they aren't copied.
                    && (!self.strict || self.output.as_ref().is_some_and(|gpu| gpu.ten_bit_dmabuf()))))
    }

    fn configure(&mut self, format: VideoFormat, width: u32, height: u32, fps: u32) -> Result<(), String> {
        if !self.supports(format) {
            return Err(format!("VA-API ({}) cannot decode {format:?}", self.vendor));
        }
        // RTSP can still reject a candidate here. Driver profile lists
        // alone do not guarantee that the requested size can be imported.
        catch_unwind(AssertUnwindSafe(|| -> Result<(), String> {
            let mut trial = Session::open(&self.node, format.codec)?;
            // Before the first allocation, so the trial decodes in the mode
            // this size works in.
            trial.mode = Capabilities::check_node_surface(&trial.display, &self.vendor, &self.node, width, height)?;
            if format.codec != VideoCodec::H264 {
                let sample = if format.ten_bit {
                    crate::benchmark::ten_bit_reference_access_units(format.codec)?[0]
                } else {
                    crate::benchmark::reference_access_units(format.codec, width, height)?[0]
                };
                trial.feed(1, sample)?.ok_or("no output from VA-API reference frame")?;
            }
            Ok(())
        }))
        .map_err(|p| format!("VA-API setup: {}", panic_message(p.as_ref())))??;
        info!("VA-API: {format:?} {width}x{height}@{fps} on {}", self.node.display());
        self.close_session();
        self.failed = None;
        self.format = Some(format);
        self.transfer = TRANSFER_UNSPECIFIED;
        Ok(())
    }

    fn decode(&mut self, frame: &EncodedFrame, out: &mut DecodedFrame) -> Result<bool, String> {
        let now = Instant::now();
        self.decode_timed(frame, out, FrameTiming::new(frame, now, now))
            .map(|t| t.is_some())
    }

    fn reset(&mut self) -> Result<(), String> {
        // The first picture after a reset is always shown.
        self.last_copy = None;
        let Some(session) = self.session_on_this_thread() else {
            return Ok(());
        };
        match catch_unwind(AssertUnwindSafe(|| session.flush())) {
            Ok(result) => result,
            Err(panic) => {
                self.fail(format!("VA-API panicked resetting: {}", panic_message(panic.as_ref())));
                Ok(())
            }
        }
    }

    fn terminal_error(&self) -> Option<&str> {
        self.failed.as_deref()
    }

    fn attach_stats(&mut self, stats: Arc<DecodeStats>) {
        self.stats = Some(stats);
    }

    fn attach_hdr_metadata(&mut self, source: HdrMetadataSource) {
        self.hdr_metadata = Some(source);
    }

    fn set_newer_frame_waiting(&mut self, waiting: bool) {
        self.newer_waiting = waiting;
    }

    fn require_gpu_output(&mut self) -> Result<(), String> {
        if let Some(why) = &self.copy_only {
            return Err(format!(
                "Strict GPU-only is on, and VA-API would copy every picture through CPU memory: {why}"
            ));
        }
        if self.output.is_none() {
            return Err("Strict GPU-only needs GPU video. Turn on GPU video in stream settings.".into());
        }
        self.strict = true;
        Ok(())
    }

    fn decode_timed(
        &mut self,
        frame: &EncodedFrame,
        out: &mut DecodedFrame,
        mut timing: FrameTiming,
    ) -> Result<Option<FrameTiming>, String> {
        // Before decoding: a picture comes out of the call that fed it.
        self.note_transfer(frame);
        let Some(session) = self.session_on_this_thread() else {
            return Ok(None);
        };
        timing.codec_input_at = Instant::now();
        let fed = catch_unwind(AssertUnwindSafe(|| {
            session.feed(u64::from(frame.frame_number), &frame.data)
        }));
        let picture = match fed {
            Ok(result) => result?,
            Err(panic) => {
                self.fail(format!("VA-API panicked decoding: {}", panic_message(panic.as_ref())));
                return Ok(None);
            }
        };
        let Some(picture) = picture else {
            return Ok(None);
        };
        timing.codec_output_at = Instant::now();
        if self.strict && self.copies() {
            // Never read back. Until the window's renderer is up there is
            // nowhere to show a picture; after that, a renderer that cannot
            // import DMA-BUFs (or has stopped) means a copy, so stop.
            drop(picture);
            if self.output.as_ref().is_some_and(|gpu| gpu.available()) {
                self.fail(
                    "Strict GPU-only is on, and the window cannot show VA-API pictures from GPU memory \
                     (DMA-BUF import is unavailable or failed)"
                        .into(),
                );
            }
            return Ok(None);
        }
        if self.copies() && skip_copy(self.newer_waiting, self.last_copy, timing.codec_output_at) {
            // The next frame's picture would replace this one before it was
            // shown. The copy costs more than decoding at high resolutions,
            // so skipping it lets a slow copy fall behind by whole pictures
            // instead of building a backlog that ends in a keyframe request.
            drop(picture);
            if let Some(stats) = &self.stats {
                stats.copies_skipped.fetch_add(1, Ordering::Relaxed);
            }
            return Ok(None);
        }
        match catch_unwind(AssertUnwindSafe(|| self.present(picture, out))) {
            Ok(result) => {
                // Taken whatever the result, so a failed read-back's timings
                // are never recorded for a later picture.
                let timings = self.session.as_mut().and_then(|s| s.last_read_back.take());
                result?;
                if self.mode != OutputMode::ZeroCopy {
                    self.last_copy = Some(timing.codec_output_at);
                }
                if let (Some((read_back, copy)), Some(stats)) = (timings, &self.stats) {
                    stats.picture_download.record(read_back);
                    stats.picture_copy.record(copy);
                }
            }
            Err(panic) => {
                self.fail(format!(
                    "VA-API panicked reading a picture: {}",
                    panic_message(panic.as_ref())
                ));
                return Ok(None);
            }
        }
        Ok(Some(timing))
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    #[test]
    fn skipped_copies_are_bounded() {
        use super::{MAX_SKIPPED_COPIES, skip_copy};
        let now = Instant::now();
        let recent = now - Duration::from_millis(10);
        let stale = now - MAX_SKIPPED_COPIES;
        // Nothing waiting: always copy.
        assert!(!skip_copy(false, Some(recent), now));
        // A newer frame is waiting and a picture went out recently: skip.
        assert!(skip_copy(true, Some(recent), now));
        // The queue never emptied for too long: copy anyway.
        assert!(!skip_copy(true, Some(stale), now));
        // First picture, or the first after a reset: copy.
        assert!(!skip_copy(true, None, now));
    }

    #[test]
    fn nvidia_driver_pictures_are_copied() {
        assert!(super::copies_only("VA-API NVDEC driver [direct backend]"));
        assert!(!super::copies_only(
            "Mesa Gallium driver 25.2.0 for AMD Radeon RX 9070 XT"
        ));
        assert!(!super::copies_only(
            "Intel iHD driver for Intel(R) Gen Graphics - 25.2.0"
        ));
    }

    #[test]
    fn pictures_from_another_gpu_than_the_windows_are_copied() {
        const AMD: &str = "Mesa Gallium driver 26.3.2 for AMD Radeon RX 9070 XT";
        // Any two character devices will do.
        let [decoder, other] = ["/dev/null", "/dev/zero"].map(Path::new);
        assert_eq!(copy_reason(AMD, decoder, Some(decoder)), None);
        let same = Path::new("/dev/../dev/null");
        assert_eq!(copy_reason(AMD, decoder, Some(same)), None);
        // Not known: as on a computer whose EGL doesn't name its GPU.
        assert_eq!(copy_reason(AMD, decoder, None), None);
        let why = copy_reason(AMD, decoder, Some(other)).unwrap();
        assert!(why.contains("/dev/null") && why.contains("/dev/zero"), "{why}");
        let why = copy_reason("VA-API NVDEC driver", decoder, Some(decoder)).unwrap();
        assert!(why.contains("NVDEC"), "{why}");
    }

    use super::*;

    fn layer(drm_format: u32, planes: &[(u8, u32, u32)]) -> DrmPrimeSurfaceDescriptorLayer {
        let mut layer = DrmPrimeSurfaceDescriptorLayer {
            drm_format,
            num_planes: planes.len() as u32,
            object_index: [0; 4],
            offset: [0; 4],
            pitch: [0; 4],
        };
        for (i, &(object, offset, pitch)) in planes.iter().enumerate() {
            layer.object_index[i] = object;
            layer.offset[i] = offset;
            layer.pitch[i] = pitch;
        }
        layer
    }

    fn layout(planes: &[PlaneLayout]) -> Vec<(usize, u32, u32)> {
        planes.iter().map(|p| (p.object, p.offset, p.pitch)).collect()
    }

    #[test]
    fn one_nv12_layer_gives_its_planes_in_order() {
        let planes = plane_layout(
            Depth::Eight,
            &[layer(DRM_FORMAT_NV12, &[(0, 0, 2048), (0, 2_211_840, 2048)])],
        )
        .unwrap();
        assert_eq!(layout(&planes), [(0, 0, 2048), (0, 2_211_840, 2048)]);
    }

    #[test]
    fn one_layer_per_plane_is_merged_into_y_then_uv() {
        // What the NVIDIA VA-API driver exports: Y and UV as separate objects.
        let planes = plane_layout(
            Depth::Eight,
            &[
                layer(DRM_FORMAT_R8, &[(0, 0, 4096)]),
                layer(DRM_FORMAT_GR88, &[(1, 0, 4096)]),
            ],
        )
        .unwrap();
        assert_eq!(layout(&planes), [(0, 0, 4096), (1, 0, 4096)]);

        let compressed = plane_layout(
            Depth::Eight,
            &[
                layer(DRM_FORMAT_R8, &[(0, 0, 4096), (0, 8_847_360, 512)]),
                layer(DRM_FORMAT_RG88, &[(0, 9_000_000, 4096), (0, 13_000_000, 512)]),
            ],
        )
        .unwrap();
        assert_eq!(
            layout(&compressed),
            [
                (0, 0, 4096),
                (0, 9_000_000, 4096),
                (0, 8_847_360, 512),
                (0, 13_000_000, 512)
            ]
        );
    }

    #[test]
    fn p010_layouts_give_y_then_uv() {
        let one = plane_layout(
            Depth::Ten,
            &[layer(DRM_FORMAT_P010, &[(0, 0, 2560), (0, 1_843_200, 2560)])],
        )
        .unwrap();
        assert_eq!(layout(&one), [(0, 0, 2560), (0, 1_843_200, 2560)]);
        // NVIDIA's form: Y as R16, UV as GR1616, in separate objects.
        let separate = plane_layout(
            Depth::Ten,
            &[
                layer(DRM_FORMAT_R16, &[(0, 0, 2560)]),
                layer(DRM_FORMAT_GR1616, &[(1, 0, 2560)]),
            ],
        )
        .unwrap();
        assert_eq!(layout(&separate), [(0, 0, 2560), (1, 0, 2560)]);
    }

    #[test]
    fn p010_samples_keep_their_top_byte() {
        // Two rows of three samples, stride 8 bytes (two bytes of padding).
        let code = |c: u16| (c << 6).to_le_bytes();
        let mut plane = Vec::new();
        for row in [[64u16, 512, 940], [1023, 0, 4]] {
            for c in row {
                plane.extend(code(c));
            }
            plane.extend([0xAA, 0xAA]);
        }
        // 10-bit code c becomes 8-bit c / 4.
        assert_eq!(top_bytes(&plane, 8, 3, 2), [16, 128, 235, 255, 0, 1]);
        // Short planes are padded, not read out of bounds.
        assert_eq!(top_bytes(&plane[..10], 8, 3, 2), [16, 128, 235, 255, 0, 0]);
    }

    fn decoder(ten_bit: Vec<VideoCodec>) -> VaapiDecoder {
        VaapiDecoder::new(
            PathBuf::from("/dev/dri/renderD128"),
            Capabilities {
                vendor: "test".into(),
                codecs: eight_bit_codecs(|_| true),
                ten_bit,
            },
            Colorimetry::Bt709Limited,
            None,
        )
    }

    #[test]
    fn hevc_is_offered_before_h264() {
        let codecs = |formats: Vec<VideoFormat>| formats.into_iter().map(|f| f.codec).collect::<Vec<_>>();
        assert_eq!(
            codecs(decoder(vec![]).formats()),
            [VideoCodec::Hevc, VideoCodec::H264, VideoCodec::Av1]
        );
        // A device without HEVC keeps H.264 first.
        let old = eight_bit_codecs(|p| p == libva::VAProfile::VAProfileH264High);
        assert_eq!(old, [VideoCodec::H264]);
        assert!(eight_bit_codecs(|_| false).is_empty());
    }

    #[test]
    fn ten_bit_formats_are_offered_only_when_shown_as_hdr() {
        let mut decoder = decoder(vec![VideoCodec::Hevc, VideoCodec::Av1]);
        assert!(decoder.formats().iter().all(|f| !f.ten_bit));
        // No window renderer here: not shown as HDR, so not offered.
        assert!(!decoder.can_show_ten_bit());
        assert!(ten_bit_offer().is_some_and(|o| o.starts_with("not offered")));
        decoder.offer_ten_bit = true;
        let ten: Vec<_> = decoder.formats().into_iter().filter(|f| f.ten_bit).collect();
        assert_eq!(ten.len(), 2);
        assert!(ten.iter().all(|&f| decoder.supports(f)));
        // Strict GPU-only takes 10-bit only when it isn't copied (it would
        // be here: there is no renderer).
        decoder.strict = true;
        assert!(ten.iter().all(|&f| !decoder.supports(f)));
        assert!(decoder.supports(VideoFormat {
            codec: VideoCodec::Hevc,
            ten_bit: false,
            yuv444: false,
        }));
    }

    /// The keyframe with BT.2020 PQ colours (9, 16, 9) signalled as
    /// `transfer` instead.
    fn with_transfer(keyframe: &[u8], transfer: u8) -> Vec<u8> {
        let mut data = keyframe.to_vec();
        let bit = |data: &[u8], at: usize| u32::from(data[at / 8] >> (7 - at % 8) & 1);
        let at = (0..8 * 256)
            .find(|&at| (at..at + 24).fold(0, |code, i| code << 1 | bit(&data, i)) == 0x09_10_09)
            .expect("the clip signals BT.2020 PQ");
        for i in 0..8 {
            let (byte, shift) = ((at + 8 + i) / 8, 7 - (at + 8 + i) % 8);
            data[byte] = data[byte] & !(1 << shift) | (transfer >> (7 - i) & 1) << shift;
        }
        data
    }

    #[test]
    fn keyframes_say_whether_their_pictures_are_pq() {
        for codec in [VideoCodec::Hevc, VideoCodec::Av1] {
            let pq = crate::benchmark::ten_bit_reference_access_units(codec).unwrap()[0];
            assert_eq!(header_transfer(codec, pq), Some(16), "{codec:?}");
            assert_eq!(header_transfer(codec, &[]), None);
            // Cut short anywhere in the headers, it never gives a wrong code.
            for len in 0..pq.len().min(200) {
                let cut = catch_unwind(|| header_transfer(codec, &pq[..len])).unwrap_or(None);
                assert!(matches!(cut, None | Some(16)), "{codec:?} {len}: {cut:?}");
            }

            let mut decoder = decoder(vec![codec]);
            decoder.format = Some(VideoFormat {
                codec,
                ten_bit: true,
                yuv444: false,
            });
            assert_eq!(decoder.transfer, TRANSFER_UNSPECIFIED);
            let mut note = |data: Vec<u8>, keyframe| {
                decoder.note_transfer(&EncodedFrame {
                    frame_number: 1,
                    keyframe,
                    data: data.into(),
                    received_at: Instant::now(),
                    idr_requested_at: None,
                    loss_detected_at: None,
                    host_latency: None,
                    host_time: None,
                });
                decoder.transfer
            };
            assert_eq!(note(pq.to_vec(), true), 16);
            // Only a keyframe with headers changes it.
            assert_eq!(note(with_transfer(pq, 1), false), 16);
            assert_eq!(note(Vec::new(), true), 16);
            assert_eq!(note(with_transfer(pq, 1), true), 1);
            // Unspecified again: the host's message decides.
            assert_eq!(note(with_transfer(pq, 2), true), TRANSFER_UNSPECIFIED);
        }
    }

    #[test]
    fn no_ten_bit_decoding_offers_no_ten_bit() {
        let mut decoder = decoder(Vec::new());
        decoder.offer_ten_bit = true;
        assert!(decoder.formats().iter().all(|f| !f.ten_bit));
        assert!(!decoder.can_show_ten_bit());
    }

    #[test]
    fn other_layouts_are_refused() {
        assert!(plane_layout(Depth::Eight, &[layer(DRM_FORMAT_P010, &[(0, 0, 4096), (0, 1, 4096)])]).is_err());
        assert!(plane_layout(Depth::Ten, &[layer(DRM_FORMAT_NV12, &[(0, 0, 4096), (0, 1, 4096)])]).is_err());
        assert!(
            plane_layout(
                Depth::Ten,
                &[
                    layer(DRM_FORMAT_R8, &[(0, 0, 4096)]),
                    layer(DRM_FORMAT_GR88, &[(1, 0, 4096)])
                ]
            )
            .is_err()
        );
        assert!(plane_layout(Depth::Eight, &[layer(DRM_FORMAT_NV12, &[(0, 0, 4096)])]).is_err());
        assert!(
            plane_layout(
                Depth::Eight,
                &[
                    layer(DRM_FORMAT_GR88, &[(0, 0, 4096)]),
                    layer(DRM_FORMAT_R8, &[(1, 0, 4096)])
                ]
            )
            .is_err()
        );
        assert!(
            plane_layout(
                Depth::Eight,
                &[
                    layer(DRM_FORMAT_R8, &[(0, 0, 4096)]),
                    layer(DRM_FORMAT_GR88, &[(1, 0, 4096), (1, 9, 512)])
                ]
            )
            .is_err()
        );
        assert!(plane_layout(Depth::Eight, &[]).is_err());
    }

    // Run explicitly on a Linux machine with a VA-API-capable render node.
    #[test]
    #[ignore = "requires a VA-API render node"]
    fn opens_supported_codecs_without_a_dummy_context() {
        let (node, caps) = render_nodes(None)
            .into_iter()
            .find_map(|node| Capabilities::query(&node).ok().map(|caps| (node, caps)))
            .expect("no usable VA-API render node");
        for codec in caps.codecs {
            let session = Session::open(&node, codec).expect("opening decoder before first sequence");
            assert!(with_decoder!(&session.codec, d => d.stream_info().is_none()));
        }
    }

    thread_local! {
        /// See [`FrameMemory::shared_surface`].
        pub(super) static FAIL_IMPORTED_DECODES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    #[test]
    fn only_libva_failures_switch_surfaces() {
        let parse = FeedError::from(DecodeError::ParseFrameError("bad slice".into()));
        assert!(matches!(parse, FeedError::Other(_)));
        let other = FeedError::from(DecodeError::DecoderError(
            std::io::Error::other("invalid stream").into(),
        ));
        assert!(matches!(other, FeedError::Other(why) if why == "invalid stream"));
    }

    #[test]
    fn rewrapped_errors_read_once_with_their_context() {
        use anyhow::Context;
        // How a failed vaSyncSurface leaves cros-codecs' H.264 decoder.
        let synced: Result<(), _> = Err(std::io::Error::other("operation failed"));
        let inner = DecodeError::DecoderError(synced.context("while syncing picture").unwrap_err());
        let outer = DecodeError::DecoderError(anyhow::Error::from(inner));
        assert_eq!(outer.to_string(), "while syncing picture");
        assert_eq!(
            describe(&outer),
            ("while syncing picture: operation failed".to_owned(), false)
        );
    }

    fn va_node() -> (PathBuf, Capabilities) {
        render_nodes(None)
            .into_iter()
            .find_map(|node| Capabilities::query(&node).ok().map(|caps| (node, caps)))
            .expect("no usable VA-API render node")
    }

    /// Another name for `node`, so a test's switch to the driver's surfaces
    /// (remembered by node path) never reaches tests running beside it.
    fn private_name(node: &Path) -> PathBuf {
        Path::new("/dev/../dev/dri").join(node.file_name().unwrap())
    }

    fn checksum(session: &mut Session, output: &Output) -> u64 {
        let (width, height) = (
            output.frame.visible.width as usize,
            output.frame.visible.height as usize,
        );
        session
            .read_back(output, |y, y_stride, uv, uv_stride| {
                let mut hash = 0xcbf2_9ce4_8422_2325_u64;
                let rows = (0..height).map(|r| &y[r * y_stride..][..width]);
                let uv_rows = (0..height.div_ceil(2)).map(|r| &uv[r * uv_stride..][..width.div_ceil(2) * 2]);
                for byte in rows.chain(uv_rows).flatten() {
                    hash = (hash ^ u64::from(*byte)).wrapping_mul(0x100_0000_01b3);
                }
                hash
            })
            .unwrap()
    }

    fn inodes(memory: &FrameMemory) -> Vec<u64> {
        use std::os::unix::fs::MetadataExt;
        memory
            .objects
            .iter()
            .map(|(fd, _, _)| std::fs::File::from(fd.try_clone().unwrap()).metadata().unwrap().ino())
            .collect()
    }

    // Run explicitly on a Linux machine with a VA-API-capable render node.
    #[test]
    #[ignore = "requires a VA-API render node"]
    fn driver_surfaces_decode_what_imported_memory_does() {
        let (node, caps) = va_node();
        for codec in caps.codecs {
            let clip = crate::benchmark::reference_access_units(codec, 1280, 720).unwrap();
            let mut pictures = Vec::new();
            for mode in [SurfaceMode::Imported, SurfaceMode::Driver] {
                let mut session = Session::open_in(&node, codec, mode).unwrap();
                let mut sums = Vec::new();
                for (i, unit) in clip.iter().enumerate() {
                    let output = session
                        .feed(i as u64, unit)
                        .unwrap_or_else(|e| panic!("{codec:?} {mode:?} unit {i}: {e}"));
                    let Some(output) = output else { continue };
                    sums.push(checksum(&mut session, &output));
                    if mode == SurfaceMode::Driver {
                        // The renderer is handed the DMA-BUFs exported at
                        // allocation: the driver must still decode into them.
                        let owner = DECODE_SURFACES.with(|s| s.borrow().get(&output.frame.memory.buffer_id).cloned());
                        let Some(Owner::Driver(surface)) = owner else {
                            panic!("{codec:?}: picture without its driver surface");
                        };
                        assert_eq!(output.handle.borrow().surface().id(), surface.id());
                        let again = FrameMemory::export(&surface, 0, mode, Depth::Eight).unwrap();
                        assert_eq!(inodes(&again), inodes(&output.frame.memory), "{codec:?}: memory moved");
                    }
                }
                assert!(
                    sums.len() >= clip.len() / 2,
                    "{codec:?} {mode:?}: {} pictures",
                    sums.len()
                );
                assert_eq!(session.mode, mode);
                pictures.push(sums);
            }
            assert_eq!(pictures[0], pictures[1], "{codec:?}");
            println!("{codec:?}: {} pictures match", pictures[1].len());
        }
    }

    #[test]
    #[ignore = "requires a VA-API render node"]
    fn switches_to_driver_surfaces_when_imported_memory_fails() {
        let (node, caps) = va_node();
        let node = private_name(&node);
        for codec in caps.codecs {
            FAIL_IMPORTED_DECODES.set(true);
            let mut session = Session::open_in(&node, codec, SurfaceMode::Imported).unwrap();
            let clip = crate::benchmark::reference_access_units(codec, 1280, 720).unwrap();
            // The first picture fails in imported memory and comes out of
            // the driver's surfaces, from the same call.
            let first = session.feed(0, clip[0]).unwrap_or_else(|e| panic!("{codec:?}: {e}"));
            assert!(first.is_some(), "{codec:?}: no first picture");
            assert_eq!(session.mode, SurfaceMode::Driver);
            assert_eq!(surface_mode(&node), SurfaceMode::Driver);
            drop(first);
            for (i, unit) in clip.iter().enumerate().skip(1) {
                session
                    .feed(i as u64, unit)
                    .unwrap_or_else(|e| panic!("{codec:?} unit {i}: {e}"));
            }
            FAIL_IMPORTED_DECODES.set(false);
            DRIVER_SURFACE_NODES.lock().unwrap().retain(|n| *n != node);

            // Once a picture came out of imported memory, a failure is the
            // stream's: no switch.
            let mut session = Session::open_in(&node, codec, SurfaceMode::Imported).unwrap();
            assert!(session.feed(0, clip[0]).unwrap().is_some());
            FAIL_IMPORTED_DECODES.set(true);
            let mut failure = None;
            for (i, unit) in clip.iter().enumerate().skip(1) {
                if let Err(e) = session.feed(i as u64, unit) {
                    failure.get_or_insert(e);
                }
            }
            FAIL_IMPORTED_DECODES.set(false);
            let failure = failure.unwrap_or_else(|| panic!("{codec:?}: no failure injected"));
            println!("{codec:?} after a picture: {failure}");
            assert_eq!(session.mode, SurfaceMode::Imported);
            assert_eq!(surface_mode(&node), SurfaceMode::Imported);
        }
    }
}
