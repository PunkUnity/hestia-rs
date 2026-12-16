//! Hardware video decoding on Linux through VA-API (feature `vaapi`).
//!
//! Bitstream parsing and reference handling come from cros-codecs (ChromeOS'
//! stateless decoders, vendored in `third_party/cros-codecs` with a
//! low-delay mode); the GPU decodes through libva. H.264, HEVC and AV1,
//! 8-bit 4:2:0.
//!
//! **Memory.** The driver allocates NV12 surfaces for the stream's coded
//! size, and each one is exported once as a DMA-BUF. cros-codecs decodes
//! into frames it gets from us, which import those DMA-BUFs back as VA
//! surfaces, so every picture lives in memory that both libva and the
//! window's renderer can reach. A frame returns to the pool when the decoder
//! no longer needs it as a reference *and* the renderer has let it go.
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
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use cros_codecs::backend::vaapi::decoder::{VaapiBackend, VaapiDecodedHandle};
use cros_codecs::decoder::stateless::av1::Av1;
use cros_codecs::decoder::stateless::h264::H264;
use cros_codecs::decoder::stateless::h265::H265;
use cros_codecs::decoder::stateless::{DecodeError, StatelessDecoder, StatelessVideoDecoder};
use cros_codecs::decoder::{DecodedHandle, DecoderEvent};
use cros_codecs::libva::{
    self, Display, DrmPrimeSurfaceDescriptorLayer, ExternalBufferDescriptor, MemoryType, Surface, UsageHint,
    VADRMPRIMESurfaceDescriptor, VADRMPRIMESurfaceDescriptorLayer, VADRMPRIMESurfaceDescriptorObject,
};
use cros_codecs::video_frame::{ReadMapping, VideoFrame, WriteMapping};
use cros_codecs::{BlockingMode, Fourcc, Resolution};
use hestia_stream::{EncodedFrame, VideoCodec, VideoFormat};
use log::{info, warn};

use crate::color::{Colorimetry, Yuv420, yuv420_to_rgba};
use crate::decode::{DecodeStats, DecodedFrame, FrameBuffer, FrameDecoder, FrameTiming};
use crate::native_picture::{DmabufPicture, DmabufPlane, GpuOutput, NativePicture, PlanarPicture, PlanePool};
use crate::video_decoder::DecoderChoice;

/// `DRM_FORMAT_NV12` (the same code as `VA_FOURCC_NV12`).
const DRM_FORMAT_NV12: u32 = u32::from_le_bytes(*b"NV12");
/// The single-plane layers of a one-layer-per-plane NV12 export.
const DRM_FORMAT_R8: u32 = u32::from_le_bytes(*b"R8  ");
const DRM_FORMAT_GR88: u32 = u32::from_le_bytes(*b"GR88");
const DRM_FORMAT_RG88: u32 = u32::from_le_bytes(*b"RG88");

/// Frames beyond the codec's minimum: one being decoded into, one waiting
/// for the renderer, one being drawn, one the renderer keeps until the next
/// draw has replaced it.
const EXTRA_FRAMES: usize = 4;

thread_local! {
    /// The VA surface each frame memory is decoded through, by
    /// `FrameMemory::buffer_id`, on the decoder thread (see
    /// [`FrameMemory::shared_surface`]).
    static IMPORTED: RefCell<HashMap<u64, Rc<Surface<VaImport>>>> = RefCell::new(HashMap::new());
}

/// Forgets the shared surfaces of earlier allocations. Pictures that still
/// use one keep it alive until they are dropped.
fn forget_imported_surfaces() {
    IMPORTED.with(|imported| imported.borrow_mut().clear());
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

/// A driver-allocated NV12 surface, exported as DMA-BUFs.
#[derive(Debug)]
struct FrameMemory {
    /// The session allocation it belongs to.
    generation: u64,
    buffer_id: u64,
    /// DMA-BUF, size and format modifier of each memory object.
    objects: Vec<(OwnedFd, u32, u64)>,
    /// Y and UV, then their compression planes if the driver compresses.
    planes: Vec<PlaneLayout>,
    /// The surface's size (the coded size).
    coded: Resolution,
}

impl FrameMemory {
    fn export(surface: &Surface<()>, generation: u64) -> Result<Self, String> {
        // One NV12 layer first; the NVIDIA VA-API driver refuses that and
        // only exports one layer per plane.
        let desc = match surface.export_prime() {
            Ok(desc) => desc,
            Err(composed) => surface.export_prime_separate_layers().map_err(|separate| {
                format!(
                    "exporting a surface as DMA-BUF: {composed} (as one layer), {separate} (as one layer per plane)"
                )
            })?,
        };
        let planes = nv12_planes(&desc.layers)?;
        if planes.iter().any(|p| p.object >= desc.objects.len()) || desc.objects.len() > 4 {
            return Err("exported surface names a missing memory object".into());
        }
        Ok(Self {
            generation,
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
        })
    }

    /// The VA surface cros-codecs decodes into: imported the first time, the
    /// same surface after that. The NVIDIA VA-API driver's releases (through
    /// 0.0.15) give each new surface one of the decoder's 32 picture slots
    /// and never hand it back, so a surface imported anew for every picture
    /// failed every decode after about 31 pictures
    /// (`VA_STATUS_ERROR_MAX_NUM_EXCEEDED`).
    fn shared_surface(self: &Arc<Self>, display: &Rc<Display>) -> Result<Surface<VaImport>, String> {
        let owner = IMPORTED.with(|imported| -> Result<_, String> {
            if let Some(owner) = imported.borrow().get(&self.buffer_id) {
                return Ok(owner.clone());
            }
            let owner = Rc::new(self.import(display)?);
            imported.borrow_mut().insert(self.buffer_id, owner.clone());
            Ok(owner)
        })?;
        let (width, height) = owner.size();
        let id = owner.id();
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
                libva::VA_RT_FORMAT_YUV420,
                Some(libva::VA_FOURCC_NV12),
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

/// Where Y and UV lie in an exported NV12 surface, then their compression
/// planes if the driver compresses. Takes one NV12 layer, or the
/// one-layer-per-plane form: an R8 layer for Y and a GR88 (or RG88) layer
/// for UV, each with the same number of planes.
fn nv12_planes(layers: &[DrmPrimeSurfaceDescriptorLayer]) -> Result<Vec<PlaneLayout>, String> {
    let plane = |layer: &DrmPrimeSurfaceDescriptorLayer, i: usize| PlaneLayout {
        object: usize::from(layer.object_index[i]),
        offset: layer.offset[i],
        pitch: layer.pitch[i],
    };
    match layers {
        [layer] if layer.drm_format == DRM_FORMAT_NV12 && matches!(layer.num_planes, 2 | 4) => {
            Ok((0..layer.num_planes as usize).map(|i| plane(layer, i)).collect())
        }
        [y, uv]
            if y.drm_format == DRM_FORMAT_R8
                && matches!(uv.drm_format, DRM_FORMAT_GR88 | DRM_FORMAT_RG88)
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
            "exported surface is {}, expected NV12",
            layers
                .iter()
                .map(|l| format!("{:?} with {} planes", Fourcc::from(l.drm_format), l.num_planes))
                .collect::<Vec<_>>()
                .join(" + ")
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
    shared: Option<Rc<Surface<VaImport>>>,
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
            drm_format: DRM_FORMAT_NV12,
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
            fourcc: libva::VA_FOURCC_NV12,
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
        DmabufPicture::new(
            self.clone(),
            planes,
            (memory.coded.width, memory.coded.height),
            (self.visible.width, self.visible.height),
            colorimetry,
            memory.buffer_id,
        )
    }
}

impl VideoFrame for VaFrame {
    type MemDescriptor = VaImport;
    type NativeHandle = Surface<VaImport>;

    fn fourcc(&self) -> Fourcc {
        Fourcc::from(DRM_FORMAT_NV12)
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

/// What one VA-API device decodes.
struct Capabilities {
    vendor: String,
    codecs: Vec<VideoCodec>,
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
        let mut codecs = Vec::new();
        if decodes(libva::VAProfile::VAProfileH264Main) || decodes(libva::VAProfile::VAProfileH264High) {
            codecs.push(VideoCodec::H264);
        }
        if decodes(libva::VAProfile::VAProfileHEVCMain) {
            codecs.push(VideoCodec::Hevc);
        }
        if decodes(libva::VAProfile::VAProfileAV1Profile0) {
            codecs.push(VideoCodec::Av1);
        }
        if codecs.is_empty() {
            return Err(format!("{vendor}: no supported hardware profiles"));
        }
        Self::check_surface(&display, &vendor, 64, 64)?;
        Ok(Self { vendor, codecs })
    }

    fn check_surface(display: &Rc<Display>, vendor: &str, width: u32, height: u32) -> Result<(), String> {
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
        let memory = Arc::new(FrameMemory::export(&surfaces[0], 0).map_err(|e| format!("{vendor}: {e}"))?);
        memory.import(display).map_err(|e| format!("{vendor}: {e}"))?;
        Ok(())
    }
}

/// Opens VA-API on the window renderer's GPU, or the first render node that
/// works, and checks which codecs it decodes and that decoding into shared
/// memory works there. `None` when nothing does: the caller uses software.
pub fn probe(colorimetry: Colorimetry, output: Option<Arc<GpuOutput>>) -> Option<DecoderChoice> {
    let preferred = output.as_ref().and_then(|o| o.render_node());
    for node in render_nodes(preferred) {
        match catch_unwind(|| Capabilities::query(&node)) {
            Ok(Ok(caps)) => {
                info!(
                    "VA-API on {}: {} decodes {:?}",
                    node.display(),
                    caps.vendor,
                    caps.codecs
                );
                let decoder = VaapiDecoder::new(node, caps, colorimetry, output);
                let formats = decoder.formats();
                return Some((Box::new(decoder), formats));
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

/// Everything that holds libva objects; lives on the decoder thread.
struct Session {
    thread: ThreadId,
    display: Rc<Display>,
    codec: Codec,
    pool: Arc<FramePool>,
    /// The allocation the pool's memory was exported from; kept while the
    /// memory is in use.
    surfaces: Vec<Surface<()>>,
    generation: u64,
    /// Coded size and frame count of the current allocation.
    allocation: Option<(Resolution, usize)>,
    visible: Resolution,
    nv12: Option<libva::VAImageFormat>,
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
        forget_imported_surfaces();
    }
}

impl Session {
    fn open(node: &Path, codec: VideoCodec) -> Result<Self, String> {
        let display = Display::open_drm_display(node).map_err(|e| e.to_string())?;
        let blocking = BlockingMode::Blocking;
        let codec = match codec {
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
            display,
            codec,
            pool: Arc::default(),
            surfaces: Vec::new(),
            generation: 0,
            allocation: None,
            visible: Resolution::default(),
            nv12: None,
            read_image: None,
            ready: Vec::new(),
            last_read_back: None,
        })
    }

    /// Feeds one access unit; returns the newest picture it completed.
    fn feed(&mut self, timestamp: u64, data: &[u8]) -> Result<Option<Output>, String> {
        let mut rest = data;
        let mut waits = 0;
        while !rest.is_empty() {
            let pool = self.pool.clone();
            let visible = self.visible;
            let mut alloc = move || pool.take(visible);
            match with_decoder!(&mut self.codec, d => d.decode(timestamp, rest, &mut alloc)) {
                Ok(0) => break,
                Ok(n) => rest = rest.get(n..).unwrap_or_default(),
                Err(DecodeError::CheckEvents) => {
                    waits += 1;
                    if waits > MAX_EVENT_WAITS {
                        return Err("the decoder keeps waiting for events".into());
                    }
                    self.drain_events()?;
                }
                Err(DecodeError::NotEnoughOutputBuffers(_)) => {
                    self.drain_events()?;
                    return Err("no free output frame (all are held as references or for display)".into());
                }
                Err(e) => return Err(e.to_string()),
            }
        }
        let ended = match &mut self.codec {
            Codec::H264(d) => d.end_access_unit(),
            Codec::H265(d) => d.end_access_unit(),
            Codec::Av1(_) => Ok(()),
        };
        ended.map_err(|e| e.to_string())?;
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
                Some(Event::Frame(output)) => self.ready.push(output),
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
        let wanted = (info.coded_resolution, count);
        if self.allocation == Some(wanted) {
            return Ok(());
        }
        let coded = info.coded_resolution;
        let surfaces = self
            .display
            .create_surfaces::<()>(
                libva::VA_RT_FORMAT_YUV420,
                Some(libva::VA_FOURCC_NV12),
                coded.width,
                coded.height,
                Some(UsageHint::USAGE_HINT_DECODER),
                vec![(); count],
            )
            .map_err(|e| format!("allocating {count} {}x{} surfaces: {e}", coded.width, coded.height))?;
        self.generation += 1;
        forget_imported_surfaces();
        let pool = Arc::new(FramePool::default());
        for surface in &surfaces {
            pool.put(Arc::new(FrameMemory::export(surface, self.generation)?));
        }
        info!(
            "VA-API: {count} frames of {}x{} ({}x{} shown)",
            coded.width, coded.height, self.visible.width, self.visible.height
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
        with_decoder!(&mut self.codec, d => d.flush()).map_err(|e| e.to_string())?;
        self.drain_events()?;
        self.ready.clear();
        Ok(())
    }

    /// Reads a picture back as NV12 and hands its planes to `f`:
    /// `(y, y_stride, uv, uv_stride)`.
    fn read_back<R>(&mut self, output: &Output, f: impl FnOnce(&[u8], usize, &[u8], usize) -> R) -> Result<R, String> {
        let frame = &output.frame;
        if frame.memory.generation != self.generation {
            return Err("picture from an earlier allocation".into());
        }
        let format = match self.nv12 {
            Some(format) => format,
            None => {
                let format = self
                    .display
                    .query_image_formats()
                    .map_err(|e| format!("listing image formats: {e}"))?
                    .into_iter()
                    .find(|f| f.fourcc == libva::VA_FOURCC_NV12)
                    .ok_or("the driver has no NV12 images")?;
                *self.nv12.insert(format)
            }
        };
        // The surface the picture was decoded into, not the one its memory was
        // exported from: that one never had a decoding context, and NVIDIA's
        // driver refuses to read it ("invalid VAContextID").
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
        if self.read_image.as_ref().is_none_or(|image| image.size() != coded) {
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
    colorimetry: Colorimetry,
    output: Option<Arc<GpuOutput>>,
    planes: Arc<PlanePool>,
    format: Option<VideoFormat>,
    session: Option<Session>,
    mode: OutputMode,
    failed: Option<String>,
    /// Pictures are always read back, never handed over as DMA-BUFs (see
    /// [`copies_only`]).
    copy_only: bool,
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

// SAFETY: the only non-`Send` state is `session` (libva objects counted with
// `Rc`). It is created by the first `decode_timed` call, which `DecodingSink`
// makes on its decoder thread after moving the decoder there, and it is only
// touched on the thread that created it: `session_on_this_thread` refuses
// any other, and `Drop` leaks a session found on another thread instead of
// dropping it there. Everything else is `Send`.
unsafe impl Send for VaapiDecoder {}

impl VaapiDecoder {
    fn new(node: PathBuf, caps: Capabilities, colorimetry: Colorimetry, output: Option<Arc<GpuOutput>>) -> Self {
        let copy_only = copies_only(&caps.vendor);
        if copy_only {
            info!(
                "VA-API ({}): pictures are copied, not shown from their DMA-BUFs",
                caps.vendor
            );
        }
        Self {
            copy_only,
            strict: false,
            newer_waiting: false,
            last_copy: None,
            stats: None,
            node,
            vendor: caps.vendor,
            codecs: caps.codecs,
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
    /// decodes.
    pub fn formats(&self) -> Vec<VideoFormat> {
        self.codecs
            .iter()
            .map(|&codec| VideoFormat {
                codec,
                ten_bit: false,
                yuv444: false,
            })
            .collect()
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

    /// Whether pictures leave by a copy rather than as DMA-BUFs.
    fn copies(&self) -> bool {
        self.copy_only || !self.output.as_ref().is_some_and(|gpu| gpu.dmabuf())
    }

    /// Hands `output` on the way the renderer can take it.
    fn present(&mut self, output: Output, out: &mut DecodedFrame) -> Result<(), String> {
        let frame = output.frame.clone();
        let (width, height) = (frame.visible.width, frame.visible.height);
        let colorimetry = self.colorimetry;
        let gpu = self.output.as_ref();
        if !self.copy_only && gpu.is_some_and(|gpu| gpu.dmabuf()) {
            out.width = width;
            out.height = height;
            out.buffer = FrameBuffer::Native(NativePicture::Dmabuf(frame.dmabuf(colorimetry)));
            self.mode = OutputMode::ZeroCopy;
            return Ok(());
        }
        let session = self.session.as_mut().ok_or("no VA-API session")?;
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
        if let Some(session) = self.session.take()
            && session.thread != std::thread::current().id()
        {
            // Its `Rc`s must not be touched here; leaking it is the safe choice.
            std::mem::forget(session);
        }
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

    fn supports(&self, format: VideoFormat) -> bool {
        self.codecs.contains(&format.codec) && !format.ten_bit && !format.yuv444
    }

    fn configure(&mut self, format: VideoFormat, width: u32, height: u32, fps: u32) -> Result<(), String> {
        if !self.supports(format) {
            return Err(format!("VA-API ({}) cannot decode {format:?}", self.vendor));
        }
        // RTSP can still reject a candidate here. Driver profile lists
        // alone do not guarantee that the requested size can be imported.
        catch_unwind(AssertUnwindSafe(|| -> Result<(), String> {
            let mut trial = Session::open(&self.node, format.codec)?;
            Capabilities::check_surface(&trial.display, &self.vendor, width, height)?;
            if format.codec != VideoCodec::H264 {
                let sample = crate::benchmark::reference_access_units(format.codec, width, height)?[0];
                trial.feed(1, sample)?.ok_or("no output from VA-API reference frame")?;
            }
            Ok(())
        }))
        .map_err(|p| format!("VA-API setup: {}", panic_message(p.as_ref())))??;
        info!("VA-API: {format:?} {width}x{height}@{fps} on {}", self.node.display());
        self.format = Some(format);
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

    fn set_newer_frame_waiting(&mut self, waiting: bool) {
        self.newer_waiting = waiting;
    }

    fn require_gpu_output(&mut self) -> Result<(), String> {
        if self.copy_only {
            return Err(format!(
                "Strict GPU-only is on, and the {} VA-API driver copies every picture through CPU memory",
                self.vendor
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
        let planes = nv12_planes(&[layer(DRM_FORMAT_NV12, &[(0, 0, 2048), (0, 2_211_840, 2048)])]).unwrap();
        assert_eq!(layout(&planes), [(0, 0, 2048), (0, 2_211_840, 2048)]);
    }

    #[test]
    fn one_layer_per_plane_is_merged_into_y_then_uv() {
        // What the NVIDIA VA-API driver exports: Y and UV as separate objects.
        let planes = nv12_planes(&[
            layer(DRM_FORMAT_R8, &[(0, 0, 4096)]),
            layer(DRM_FORMAT_GR88, &[(1, 0, 4096)]),
        ])
        .unwrap();
        assert_eq!(layout(&planes), [(0, 0, 4096), (1, 0, 4096)]);

        let compressed = nv12_planes(&[
            layer(DRM_FORMAT_R8, &[(0, 0, 4096), (0, 8_847_360, 512)]),
            layer(DRM_FORMAT_RG88, &[(0, 9_000_000, 4096), (0, 13_000_000, 512)]),
        ])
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
    fn other_layouts_are_refused() {
        let p010 = u32::from_le_bytes(*b"P010");
        assert!(nv12_planes(&[layer(p010, &[(0, 0, 4096), (0, 1, 4096)])]).is_err());
        assert!(nv12_planes(&[layer(DRM_FORMAT_NV12, &[(0, 0, 4096)])]).is_err());
        assert!(
            nv12_planes(&[
                layer(DRM_FORMAT_GR88, &[(0, 0, 4096)]),
                layer(DRM_FORMAT_R8, &[(1, 0, 4096)])
            ])
            .is_err()
        );
        assert!(
            nv12_planes(&[
                layer(DRM_FORMAT_R8, &[(0, 0, 4096)]),
                layer(DRM_FORMAT_GR88, &[(1, 0, 4096), (1, 9, 512)])
            ])
            .is_err()
        );
        assert!(nv12_planes(&[]).is_err());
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
}
