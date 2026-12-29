//! Narrow bindings to the Hermes-pinned PyroWave 0.5 C API. The runtime is
//! loaded only for an explicit PyroWave stream. All calls for one device are
//! serialized, first by session setup and then by the decode worker.
use std::ffi::{c_int, c_void};
use std::ptr;
use std::sync::Arc;
#[cfg(target_os = "linux")]
use std::sync::Mutex;
#[cfg(target_os = "linux")]
use std::sync::atomic::Ordering;
use std::time::Instant;

use ash::vk;
use libloading::Library;

use crate::color::{Colorimetry, I420, i420_to_rgba};
#[cfg(target_os = "linux")]
use crate::decode::DecodeStats;
use crate::decode::FrameTiming;
use crate::native_picture::{GpuOutput, NativePicture, PlanarPicture, PlanePool};
#[cfg(target_os = "linux")]
use crate::pyrowave_dmabuf::{Colour, GpuApi, GpuDecode, Ring, SdkDevice};
#[cfg(target_os = "linux")]
use crate::pyrowave_readback::ReadBack;
use crate::{DecodedFrame, DecoderChoice, EncodedFrame, FrameBuffer, FrameDecoder, VideoCodec, VideoFormat};
#[cfg(target_os = "linux")]
use hestia_stream::sink::HdrMetadataSource;

type Handle = *mut c_void;
type Destroy = unsafe extern "C" fn(Handle);
const FORMAT: VideoFormat = VideoFormat {
    codec: VideoCodec::PyroWave,
    ten_bit: false,
    yuv444: false,
};
/// HDR10, or SDR from a host whose screen isn't in HDR mode (Linux).
#[cfg(target_os = "linux")]
const TEN_BIT: VideoFormat = VideoFormat {
    ten_bit: true,
    ..FORMAT
};

/// Whether the last HDR launch could offer 10 bits, for the stream report.
#[cfg(target_os = "linux")]
static TEN_BIT_OFFER: Mutex<Option<String>> = Mutex::new(None);

#[cfg(target_os = "linux")]
pub(crate) fn ten_bit_offer() -> Option<String> {
    TEN_BIT_OFFER.lock().unwrap_or_else(|p| p.into_inner()).clone()
}

#[repr(C)]
struct DecoderInfo {
    device: Handle,
    width: c_int,
    height: c_int,
    chroma: c_int,
    fragment_path: bool,
}

#[repr(C)]
struct CpuBuffer {
    data: [*mut u8; 3],
    strides: [usize; 3],
    sizes: [usize; 3],
    width: c_int,
    height: c_int,
    format: c_int,
}

struct Api {
    device_create: unsafe extern "C" fn(*mut Handle) -> c_int,
    device_destroy: Destroy,
    vk_handles: unsafe extern "C" fn(Handle, *mut vk::Instance, *mut vk::PhysicalDevice, *mut vk::Device),
    prefers_fragment: unsafe extern "C" fn(Handle) -> bool,
    decoder_create: unsafe extern "C" fn(*const DecoderInfo, *mut Handle) -> c_int,
    decoder_destroy: Destroy,
    clear: unsafe extern "C" fn(Handle),
    push: unsafe extern "C" fn(Handle, *const u8, usize) -> c_int,
    ready: unsafe extern "C" fn(Handle, bool) -> bool,
    decode: unsafe extern "C" fn(Handle, *const CpuBuffer) -> c_int,
    /// GPU output; without it pictures are read back.
    #[cfg(target_os = "linux")]
    gpu: Result<GpuApi, String>,
    _library: Library,
}

impl Api {
    fn load() -> Result<Self, String> {
        #[cfg(target_os = "linux")]
        let library = {
            let name = "libpyrowave-shared.so.0";
            let bundled = std::env::current_exe()
                .map_err(|e| e.to_string())?
                .with_file_name("lib")
                .join(name);
            // SAFETY: load the packaged SDK, or a system installation by SONAME.
            if bundled.is_file() {
                unsafe { Library::new(&bundled) }.map_err(|e| format!("Cannot load {}: {e}", bundled.display()))
            } else {
                unsafe { Library::new(name) }.map_err(|e| {
                    format!(
                        "PyroWave needs {name}. Use the Linux AppImage or extract the whole tarball with lib/ beside the executable. Expected {}. System loader: {e}",
                        bundled.display()
                    )
                })
            }
        }?;
        #[cfg(target_os = "android")]
        let library = unsafe { Library::new("libpyrowave-shared.so") }
            .map_err(|e| format!("Cannot load the PyroWave runtime: {e}"))?;
        // SAFETY: get_api_version is the stable entry point. All other types
        // below mirror pyrowave.h at the checked 0.5 ABI. Keep the library
        // alive until after both native handles are destroyed.
        unsafe {
            let version = library
                .get::<unsafe extern "C" fn(*mut u32, *mut u32, *mut u32)>(b"pyrowave_get_api_version\0")
                .map_err(|e| e.to_string())?;
            let (mut major, mut minor, mut patch) = (0, 0, 0);
            version(&mut major, &mut minor, &mut patch);
            if (major, minor) != (0, 5) {
                return Err(format!(
                    "PyroWave runtime {major}.{minor}.{patch} is incompatible (need 0.5.x)"
                ));
            }
            macro_rules! symbol {
                ($name:literal) => {
                    *library
                        .get(concat!("pyrowave_", $name, "\0").as_bytes())
                        .map_err(|e| e.to_string())?
                };
            }
            Ok(Self {
                device_create: symbol!("create_default_device"),
                device_destroy: symbol!("device_destroy"),
                vk_handles: symbol!("device_get_vk_device_handles"),
                prefers_fragment: symbol!("decoder_device_prefers_fragment_path"),
                decoder_create: symbol!("decoder_create"),
                decoder_destroy: symbol!("decoder_destroy"),
                clear: symbol!("decoder_clear"),
                push: symbol!("decoder_push_packet"),
                ready: symbol!("decoder_decode_is_ready"),
                decode: symbol!("decoder_decode_cpu_buffer_synchronous"),
                #[cfg(target_os = "linux")]
                gpu: GpuApi::load(&library),
                _library: library,
            })
        }
    }
}

struct Decoder {
    api: Arc<Api>,
    device: Handle,
    decoder: Handle,
    format: VideoFormat,
    width: u32,
    height: u32,
    gpu: Option<Arc<GpuOutput>>,
    pool: Arc<PlanePool>,
    #[cfg(target_os = "linux")]
    shared: SharedOutput,
}

/// The zero-copy output's state.
#[cfg(target_os = "linux")]
#[derive(Default)]
struct SharedOutput {
    /// Pictures the window imports; without them every picture is copied.
    ring: Option<Ring>,
    /// 10-bit pictures to copy: the SDK's own read-back has 8 bits.
    copies: Option<ReadBack>,
    hdr: Option<HdrMetadataSource>,
    /// Why pictures are copied for the whole stream.
    copy_reason: Option<String>,
    /// The last picture stayed in GPU memory.
    in_use: bool,
    /// Strict GPU-only: stop rather than copy.
    strict: bool,
    /// Why the stream has to end.
    failed: Option<String>,
    /// The GPU is stuck, and any further call could wait for it forever.
    abandoned: bool,
    stats: Option<Arc<DecodeStats>>,
}

// SAFETY: native handles have exclusive ownership and no thread affinity.
// The synchronous API finishes all work using the caller's buffers before
// returning, and pictures in GPU memory are waited for before they are handed
// over.
unsafe impl Send for Decoder {}

impl Drop for Decoder {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        if self.shared.abandoned {
            // Tearing down waits for the GPU. Leaking the runtime beats
            // hanging the end of the stream.
            std::mem::forget(self.api.clone());
            return;
        }
        unsafe {
            if !self.decoder.is_null() {
                (self.api.decoder_destroy)(self.decoder);
            }
            #[cfg(target_os = "linux")]
            {
                if let Some(ring) = &mut self.shared.ring {
                    ring.destroy();
                }
                if let Some(copies) = &mut self.shared.copies {
                    copies.destroy();
                }
            }
            if !self.device.is_null() {
                (self.api.device_destroy)(self.device);
            }
        }
    }
}

fn check(status: c_int, operation: &str) -> Result<(), String> {
    if status == 0 {
        Ok(())
    } else {
        Err(format!("PyroWave {operation} failed ({status})"))
    }
}

/// Probes whether this device can create a PyroWave Vulkan device, without
/// opening a decoder or touching frame memory. This is the same device
/// creation a stream performs first, so its failure modes (missing runtime,
/// Vulkan loader too old for the SDK, no hardware GPU) are the ones a real
/// stream would hit — the settings UI uses it to mark the codec unsupported
/// before the user can pick it.
pub fn probe() -> Result<(), String> {
    if !crate::video_decoder::PYROWAVE_SUPPORTED {
        return Err("PyroWave needs a 64-bit Android app and Vulkan GPU".into());
    }
    let api = Api::load()?;
    let mut device = ptr::null_mut();
    // SAFETY: device_create initializes the handle only on success.
    let status = unsafe { (api.device_create)(&mut device) };
    // SAFETY: destroy only a handle the create call initialized, and keep the
    // library alive until after the destroy.
    unsafe {
        if !device.is_null() {
            (api.device_destroy)(device);
        }
    }
    check(status, "Vulkan device creation")
}

pub(crate) fn open(width: u32, height: u32, gpu: Option<Arc<GpuOutput>>) -> Result<DecoderChoice, String> {
    open_device(width, height, gpu, false)
}

fn open_device(
    width: u32,
    height: u32,
    gpu: Option<Arc<GpuOutput>>,
    allow_software_icd: bool,
) -> Result<DecoderChoice, String> {
    let decoder = Decoder::new(FORMAT, width, height, gpu, allow_software_icd)?;
    Ok((Box::new(decoder), vec![FORMAT]))
}

/// Like [`open`], for an HDR launch: only 10 bits. The error is what is
/// missing for that. `host`: it sends 10 bits. `strict`: a copy through CPU
/// memory counts as missing.
#[cfg(target_os = "linux")]
pub(crate) fn open_ten_bit(
    width: u32,
    height: u32,
    gpu: Option<Arc<GpuOutput>>,
    host: bool,
    strict: bool,
) -> Result<DecoderChoice, String> {
    let opened = host
        .then_some(())
        .ok_or_else(|| "this host has no 10-bit PyroWave".to_owned())
        .and_then(|()| can_draw_ten_bit(gpu.as_deref()))
        .and_then(GpuOutput::hdr_shown)
        .and_then(|_| new_ten_bit(width, height, gpu, strict));
    let answer = match &opened {
        Ok(decoder) => format!("offered ({})", decoder.name()),
        Err(missing) => format!("not offered: {missing}"),
    };
    log::info!("HDR video (PyroWave): {answer}");
    *TEN_BIT_OFFER.lock().unwrap_or_else(|p| p.into_inner()) = Some(answer);
    opened.map(|decoder| (Box::new(decoder) as Box<dyn FrameDecoder>, vec![TEN_BIT]))
}

#[cfg(target_os = "linux")]
fn new_ten_bit(width: u32, height: u32, gpu: Option<Arc<GpuOutput>>, strict: bool) -> Result<Decoder, String> {
    let mut decoder = Decoder::new(TEN_BIT, width, height, gpu, false)?;
    if strict {
        decoder.require_gpu_output()?;
    }
    Ok(decoder)
}

/// Whether [`open_ten_bit`]'s decoder opens, whether or not HDR can be shown.
#[cfg(target_os = "linux")]
pub(crate) fn check_ten_bit(width: u32, height: u32, gpu: Option<Arc<GpuOutput>>, strict: bool) -> Result<(), String> {
    new_ten_bit(width, height, gpu, strict).map(|_| ())
}

#[cfg(target_os = "linux")]
fn can_draw_ten_bit(gpu: Option<&GpuOutput>) -> Result<&GpuOutput, String> {
    gpu.filter(|gpu| gpu.ten_bit())
        .ok_or_else(|| "the window's GPU renderer doesn't draw 10-bit pictures".into())
}

/// Whether Strict GPU-only can be kept: nothing makes the decoder copy, and
/// the window imports its pictures.
#[cfg(target_os = "linux")]
fn keeps_in_gpu_memory(gpu_video: bool, copy_reason: Option<&str>, imports: bool) -> Result<(), String> {
    if !gpu_video {
        return Err("Strict GPU-only needs GPU video. Turn on GPU video in stream settings.".into());
    }
    let why = match copy_reason {
        Some(why) => why,
        None if !imports => "the window cannot import PyroWave pictures",
        None => return Ok(()),
    };
    Err(format!(
        "Strict GPU-only is on, and PyroWave would copy pictures through CPU memory here: {why}"
    ))
}

/// Whether a 10-bit frame is SDR. Hermes says so in each frame: byte 7, the
/// end of the start-of-frame header, has colour bits that the 0.5 decoder
/// doesn't read.
#[cfg(target_os = "linux")]
fn ten_bit_frame_is_sdr(data: &[u8]) -> Result<bool, String> {
    match data.get(7) {
        // BT.2020 primaries, PQ, BT.2020 matrix, limited range.
        Some(0x78) => Ok(false),
        // BT.709, limited range.
        Some(0x40) => Ok(true),
        Some(other) => Err(format!(
            "The host sent 10-bit PyroWave video in colours this client doesn't know ({other:#04x})"
        )),
        None => Err("The host sent a 10-bit PyroWave frame without a header".into()),
    }
}

impl Decoder {
    fn new(
        format: VideoFormat,
        width: u32,
        height: u32,
        gpu: Option<Arc<GpuOutput>>,
        allow_software_icd: bool,
    ) -> Result<Self, String> {
        if !crate::video_decoder::PYROWAVE_SUPPORTED {
            return Err("PyroWave needs a 64-bit Android app and Vulkan GPU".into());
        }
        if ![width, height]
            .into_iter()
            .all(|d| (2..=8192).contains(&d) && d % 2 == 0)
        {
            return Err("PyroWave needs even dimensions between 2 and 8192".into());
        }
        let api = Arc::new(Api::load()?);
        let closed = |gpu| Self {
            api: api.clone(),
            device: ptr::null_mut(),
            decoder: ptr::null_mut(),
            format,
            width,
            height,
            gpu,
            pool: Arc::default(),
            #[cfg(target_os = "linux")]
            shared: SharedOutput::default(),
        };
        // The window's GPU is used only when pictures can stay on it, and not
        // if it is a built-in one next to a graphics card. If anything there
        // fails, the graphics card decodes and copies.
        #[cfg(target_os = "linux")]
        let copy_reason = {
            let shared = |card_failed| {
                let output = gpu.as_ref()?;
                let mut session = closed(gpu.clone());
                let opened = session.open_shared(output, card_failed, allow_software_icd);
                Some(opened.map(|()| session))
            };
            let copy_reason = match shared(false) {
                Some(Ok(session)) => return Ok(session.announce()),
                Some(Err(why)) => Some(why),
                None => None,
            };
            let mut session = closed(gpu.clone());
            match session.open_graphics_card(allow_software_icd) {
                Ok(true) => {
                    session.shared.copy_reason = copy_reason;
                    return Ok(session.announce());
                }
                Ok(false) => copy_reason,
                Err(why) => {
                    log::warn!("PyroWave cannot use the graphics card: {why}");
                    match shared(true) {
                        Some(Ok(session)) => return Ok(session.announce()),
                        Some(Err(why)) => Some(why),
                        None => None,
                    }
                }
            }
        };
        let mut session = closed(gpu);
        // SAFETY: initializes our handle on success.
        check(
            unsafe { (api.device_create)(&mut session.device) },
            "Vulkan device creation",
        )?;
        session.open_decoder(allow_software_icd)?;
        #[cfg(target_os = "linux")]
        {
            session.prepare_copies()?;
            session.shared.copy_reason = copy_reason;
        }
        Ok(session.announce())
    }

    /// Logs the GPU this decoder ended up on, and why it copies.
    fn announce(self) -> Self {
        if let Ok((_entry, instance, physical, _)) = self.vulkan() {
            // SAFETY: the device lives, and with it its instance.
            let properties = unsafe { instance.get_physical_device_properties(physical) };
            let name = properties.device_name_as_c_str().unwrap_or_default();
            log::info!("PyroWave decodes on {}", name.to_string_lossy());
        }
        #[cfg(target_os = "linux")]
        if let Some(why) = &self.shared.copy_reason {
            log::info!("PyroWave pictures are copied through CPU memory: {why}");
        }
        self
    }

    /// The Vulkan objects behind the SDK's device.
    fn vulkan(&self) -> Result<(ash::Entry, ash::Instance, vk::PhysicalDevice, vk::Device), String> {
        let mut instance = vk::Instance::null();
        let mut physical = vk::PhysicalDevice::null();
        let mut device = vk::Device::null();
        // SAFETY: the SDK device lives, and with it these handles.
        unsafe {
            (self.api.vk_handles)(self.device, &mut instance, &mut physical, &mut device);
            let entry = ash::Entry::load().map_err(|e| format!("Cannot query the Vulkan device: {e}"))?;
            let instance = ash::Instance::load(entry.static_fn(), instance);
            Ok((entry, instance, physical, device))
        }
    }

    /// Opens the graphics card, wherever the driver lists it. False when
    /// there is none, and the default device is as good.
    #[cfg(target_os = "linux")]
    fn open_graphics_card(&mut self, allow_software_icd: bool) -> Result<bool, String> {
        let api = self.api.gpu.clone()?;
        let entry = unsafe { ash::Entry::load() }.map_err(|e| format!("Vulkan loader: {e}"))?;
        let Some(card) = crate::vk_gpu::graphics_card(&crate::vk_gpu::list(&entry)?) else {
            return Ok(false);
        };
        self.device = api.open_device(&card);
        if self.device.is_null() {
            return Err("PyroWave could not open it".into());
        }
        self.open_decoder(allow_software_icd)?;
        self.prepare_copies()?;
        Ok(true)
    }

    /// Creates the decoder on the open device.
    fn open_decoder(&mut self, allow_software_icd: bool) -> Result<(), String> {
        // Software ICDs can support device creation yet fail during the SDK's
        // shader dispatch. Interactive streams require hardware decoding.
        let (_entry, instance, physical, _) = self.vulkan()?;
        // SAFETY: the create call initializes our handle on success. Only the
        // decoder borrows the Vulkan device, and Drop destroys it first.
        unsafe {
            let props = instance.get_physical_device_properties(physical);
            if props.device_type == vk::PhysicalDeviceType::CPU && !allow_software_icd {
                return Err(
                    "PyroWave requires a hardware Vulkan GPU. The Vulkan driver selected a CPU renderer.".into(),
                );
            }
            let info = DecoderInfo {
                device: self.device,
                width: self.width as c_int,
                height: self.height as c_int,
                chroma: 0, // PYROWAVE_CHROMA_SUBSAMPLING_420
                fragment_path: (self.api.prefers_fragment)(self.device),
            };
            check(
                (self.api.decoder_create)(&info, &mut self.decoder),
                "Vulkan decoder creation",
            )
        }
    }

    /// Opens the window's GPU with pictures it can import. The error is why
    /// they have to be copied. A built-in GPU is only taken when there is no
    /// graphics card, or `card_failed`. `any_device` (tests) takes the default
    /// device.
    #[cfg(target_os = "linux")]
    fn open_shared(&mut self, output: &GpuOutput, card_failed: bool, any_device: bool) -> Result<(), String> {
        if !output.dmabuf() {
            return Err("the window cannot import DMA-BUF pictures".into());
        }
        if !self.window_imports() {
            return Err(if self.format.ten_bit {
                "the window cannot import linear R16 images".into()
            } else {
                "the window could not import PyroWave pictures before".into()
            });
        }
        let api = self.api.gpu.clone()?;
        if any_device {
            // SAFETY: initializes our handle on success.
            check(
                unsafe { (self.api.device_create)(&mut self.device) },
                "Vulkan device creation",
            )?;
        } else {
            let node = output.render_node().ok_or("the window's GPU is unknown")?;
            let entry = unsafe { ash::Entry::load() }.map_err(|e| format!("Vulkan loader: {e}"))?;
            let devices = crate::vk_gpu::list(&entry)?;
            let gpu = crate::vk_gpu::behind(&devices, &node)?
                .ok_or_else(|| format!("no Vulkan driver for the window's GPU ({})", node.display()))?;
            // Decoding stays on the graphics card, and the slower GPU has
            // only the drawing to do.
            if !card_failed && gpu.outclassed(&devices) {
                return Err("the window is drawn by the built-in GPU, not by the graphics card".into());
            }
            self.device = api.open_device(&gpu);
            if self.device.is_null() {
                return Err("PyroWave could not open the window's GPU".into());
            }
        }
        // SAFETY: a live device.
        if unsafe { (self.api.prefers_fragment)(self.device) } {
            return Err("PyroWave draws its pictures on this GPU, which needs a copy".into());
        }
        self.open_decoder(any_device)?;
        let format = if self.format.ten_bit {
            vk::Format::R16_UNORM
        } else {
            vk::Format::R8_UNORM
        };
        let size = (self.width, self.height);
        // SAFETY: the handles are this session's own, on this thread only.
        let ring = self.with_sdk_device(|sdk| unsafe { Ring::new(api, sdk, size, format) })?;
        self.shared.ring = Some(ring);
        self.shared.in_use = true;
        Ok(())
    }

    /// Whether the window takes this stream's pictures from GPU memory now.
    #[cfg(target_os = "linux")]
    fn window_imports(&self) -> bool {
        self.gpu.as_ref().is_some_and(|gpu| {
            if self.format.ten_bit {
                gpu.planar_ten_bit_dmabuf()
            } else {
                gpu.planar_dmabuf()
            }
        })
    }

    #[cfg(target_os = "linux")]
    fn with_sdk_device<T>(&self, make: impl FnOnce(&SdkDevice<'_>) -> Result<T, String>) -> Result<T, String> {
        let (entry, instance, physical, device) = self.vulkan()?;
        make(&SdkDevice {
            entry: &entry,
            instance: &instance,
            physical,
            device,
            sdk: self.device,
        })
    }

    /// Makes what copying 10-bit pictures takes; 8-bit ones need nothing.
    #[cfg(target_os = "linux")]
    fn prepare_copies(&mut self) -> Result<(), String> {
        if !self.format.ten_bit || self.shared.copies.is_some() {
            return Ok(());
        }
        // SAFETY: a live device.
        if unsafe { (self.api.prefers_fragment)(self.device) } {
            return Err("PyroWave decodes only 8-bit video on this GPU".into());
        }
        let (api, size) = (self.api.gpu.clone()?, (self.width, self.height));
        // SAFETY: the handles are this session's own, on this thread only.
        let copies = self.with_sdk_device(|sdk| unsafe { ReadBack::new(api, sdk, size) })?;
        self.shared.copies = Some(copies);
        Ok(())
    }

    /// Decodes the pushed 10-bit frame and copies it out as 16-bit samples.
    #[cfg(target_os = "linux")]
    fn copy_ten_bit(
        &mut self,
        colour: Colour,
        out: &mut DecodedFrame,
        mut timing: FrameTiming,
    ) -> Result<Option<FrameTiming>, String> {
        let gpu = self.gpu.as_ref();
        // Read on both sides of `ten_bit`: see `decode_shared`.
        let was_available = gpu.is_some_and(|gpu| gpu.available());
        if !gpu.is_some_and(|gpu| gpu.ten_bit()) {
            if gpu.is_some_and(|gpu| !(was_available && gpu.available()) && gpu.failure().is_none()) {
                // The renderer is away and may come back.
                return Ok(None);
            }
            return self.stop("The window can no longer draw 10-bit video".into());
        }
        // The first picture that can't stay in GPU memory after all.
        if let Err(why) = self.prepare_copies() {
            return self.stop(format!("PyroWave cannot copy 10-bit pictures here: {why}"));
        }
        let Some(copies) = &mut self.shared.copies else {
            return Ok(None);
        };
        // SAFETY: made for this decoder, on its device.
        match unsafe { copies.decode(self.decoder, colour, &self.pool) } {
            GpuDecode::Picture(picture) => {
                timing.codec_output_at = Instant::now();
                out.width = self.width;
                out.height = self.height;
                out.buffer = FrameBuffer::Native(picture);
                Ok(Some(timing))
            }
            GpuDecode::Busy => Ok(None),
            GpuDecode::Unusable(why) => self.stop(why),
            GpuDecode::Fatal(why) => {
                self.shared.abandoned = true;
                self.stop(why)
            }
        }
    }

    /// Ends the stream.
    #[cfg(target_os = "linux")]
    fn stop<T>(&mut self, why: String) -> Result<T, String> {
        log::warn!("PyroWave decoder stopped: {why}");
        self.shared.failed = Some(why.clone());
        Err(why)
    }

    /// Decodes the pushed frame into GPU memory; `None` when it has to be
    /// copied instead.
    #[cfg(target_os = "linux")]
    fn decode_shared(
        &mut self,
        colour: Colour,
        out: &mut DecodedFrame,
        timing: &mut FrameTiming,
    ) -> Option<Result<Option<FrameTiming>, String>> {
        // Read on both sides of `imports`: a renderer that pauses or comes back
        // in between is away, not unable to show the picture.
        let was_available = self.gpu.as_ref().is_some_and(|gpu| gpu.available());
        let imports = self.window_imports();
        let available = was_available && self.gpu.as_ref().is_some_and(|gpu| gpu.available());
        let shared = &mut self.shared;
        if imports
            && shared.copy_reason.is_none()
            && let Some(ring) = &mut shared.ring
        {
            // SAFETY: the ring was made for this decoder, on its device.
            match unsafe { ring.decode(self.decoder, colour) } {
                GpuDecode::Picture(picture) => {
                    timing.codec_output_at = Instant::now();
                    shared.in_use = true;
                    out.width = self.width;
                    out.height = self.height;
                    out.buffer = FrameBuffer::Native(picture);
                    return Some(Ok(Some(*timing)));
                }
                GpuDecode::Busy => {
                    if let Some(stats) = &shared.stats {
                        stats.copies_skipped.fetch_add(1, Ordering::Relaxed);
                    }
                    log::debug!("PyroWave: picture dropped (every output buffer is still on screen)");
                    return Some(Ok(None));
                }
                GpuDecode::Unusable(why) => {
                    log::warn!("PyroWave pictures are copied through CPU memory from now on: {why}");
                    shared.copy_reason = Some(why);
                }
                GpuDecode::Fatal(why) => {
                    log::warn!("PyroWave decoder stopped: {why}");
                    shared.failed = Some(why.clone());
                    shared.abandoned = true;
                    return Some(Err(why));
                }
            }
        }
        if shared.strict {
            if !available {
                // No renderer (yet): nowhere to show it without a copy.
                return Some(Ok(None));
            }
            let why = match &shared.copy_reason {
                Some(why) => format!("Strict GPU-only is on, and PyroWave would have to copy pictures: {why}"),
                None => "Strict GPU-only is on, and the window can no longer show PyroWave pictures from GPU memory"
                    .to_owned(),
            };
            shared.failed = Some(why.clone());
            return Some(Err(why));
        }
        shared.in_use = false;
        None
    }
}

impl FrameDecoder for Decoder {
    fn name(&self) -> &'static str {
        #[cfg(target_os = "linux")]
        if self.shared.in_use {
            return "PyroWave (Vulkan, zero-copy)";
        }
        if self.format.ten_bit {
            return "PyroWave (Vulkan, 16-bit readback)";
        }
        "PyroWave (Vulkan, I420 readback)"
    }

    #[cfg(target_os = "linux")]
    fn attach_stats(&mut self, stats: Arc<DecodeStats>) {
        self.shared.stats = Some(stats);
    }

    #[cfg(target_os = "linux")]
    fn attach_hdr_metadata(&mut self, source: HdrMetadataSource) {
        self.shared.hdr = Some(source);
    }

    #[cfg(target_os = "linux")]
    fn terminal_error(&self) -> Option<&str> {
        self.shared.failed.as_deref()
    }

    #[cfg(target_os = "linux")]
    fn require_gpu_output(&mut self) -> Result<(), String> {
        let gpu_video = self.gpu.is_some();
        keeps_in_gpu_memory(gpu_video, self.shared.copy_reason.as_deref(), self.window_imports())?;
        self.shared.strict = true;
        Ok(())
    }

    fn supports(&self, format: VideoFormat) -> bool {
        format == self.format
    }
    fn configure(&mut self, format: VideoFormat, width: u32, height: u32, _: u32) -> Result<(), String> {
        if !self.supports(format) || (width, height) != (self.width, self.height) {
            return Err("PyroWave decoder and negotiated video mode differ".into());
        }
        Ok(())
    }

    fn decode(&mut self, frame: &EncodedFrame, out: &mut DecodedFrame) -> Result<bool, String> {
        let now = Instant::now();
        self.decode_timed(frame, out, FrameTiming::new(frame, now, now))
            .map(|result| result.is_some())
    }

    fn decode_timed(
        &mut self,
        frame: &EncodedFrame,
        out: &mut DecodedFrame,
        mut timing: FrameTiming,
    ) -> Result<Option<FrameTiming>, String> {
        #[cfg(target_os = "linux")]
        if let Some(why) = &self.shared.failed {
            return Err(why.clone());
        }
        if frame.data.is_empty() || frame.data.len() > 64 * 1024 * 1024 {
            return Err("Invalid PyroWave frame length".into());
        }
        #[cfg(target_os = "linux")]
        let colour = if self.format.ten_bit {
            let sdr = match ten_bit_frame_is_sdr(&frame.data) {
                Ok(sdr) => sdr,
                Err(why) => return self.stop(why),
            };
            let host = self.shared.hdr.as_ref();
            Colour {
                colorimetry: Colorimetry::Bt709Limited.for_ten_bit(sdr),
                sdr,
                metadata: host.and_then(|host| host.lock().unwrap_or_else(|p| p.into_inner()).metadata),
            }
        } else {
            Colour {
                colorimetry: Colorimetry::Bt709Limited,
                sdr: false,
                metadata: None,
            }
        };
        // SAFETY: complete owned access unit; the SDK copies the packet.
        unsafe {
            (self.api.clear)(self.decoder);
            check(
                (self.api.push)(self.decoder, frame.data.as_ptr(), frame.data.len()),
                "packet submission",
            )?;
            if !(self.api.ready)(self.decoder, false) {
                return Err("Incomplete PyroWave frame".into());
            }
        }
        #[cfg(target_os = "linux")]
        if let Some(result) = self.decode_shared(colour, out, &mut timing) {
            return result;
        }
        #[cfg(target_os = "linux")]
        if self.format.ten_bit {
            return self.copy_ten_bit(colour, out, timing);
        }
        let (w, h) = (self.width as usize, self.height as usize);
        let color = Colorimetry::Bt709Limited;
        let mut picture = PlanarPicture::allocate(&self.pool, self.width, self.height, color);
        let (y, chroma) = picture.bytes_mut().split_at_mut(w * h);
        let (u, v) = chroma.split_at_mut(w * h / 4);
        let target = CpuBuffer {
            data: [y.as_mut_ptr(), u.as_mut_ptr(), v.as_mut_ptr()],
            sizes: [y.len(), u.len(), v.len()],
            strides: [w, w / 2, w / 2],
            width: w as c_int,
            height: h as c_int,
            format: 1, // PYROWAVE_CPU_BUFFER_FORMAT_YUV420P
        };
        // SAFETY: non-overlapping, tightly packed I420 planes of exactly the
        // configured size. The SDK completes the writes before returning.
        check(unsafe { (self.api.decode)(self.decoder, &target) }, "Vulkan decode")?;
        timing.codec_output_at = Instant::now();
        if self.gpu.as_ref().is_some_and(|gpu| gpu.available()) {
            out.width = self.width;
            out.height = self.height;
            out.buffer = FrameBuffer::Native(NativePicture::Planar(picture));
        } else {
            i420_to_rgba(
                &I420 {
                    y,
                    u,
                    v,
                    y_stride: w,
                    uv_stride: w / 2,
                    width: w,
                    height: h,
                },
                color,
                out.reshape(self.width, self.height),
            );
        }
        Ok(Some(timing))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_picture::GpuRendererStatus;

    #[test]
    fn rejects_invalid_dimensions_before_opening_a_device() {
        for size in [(0, 720), (1279, 720), (1280, 721), (8194, 2)] {
            assert!(open(size.0, size.1, None).is_err());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn ten_bit_frames_name_their_colours() {
        let frame = |tag| [0, 0, 0, 0x80, 1, 0, 0, tag, 9];
        assert_eq!(ten_bit_frame_is_sdr(&frame(0x78)), Ok(false));
        assert_eq!(ten_bit_frame_is_sdr(&frame(0x40)), Ok(true));
        // 8-bit streams leave it at 0; the rest are mixtures, full range or
        // 4:4:4.
        for tag in [0, 0x08, 0x38, 0x48, 0x58, 0x68, 0x7c, 0xc0, 0xf8, 0xff] {
            let why = ten_bit_frame_is_sdr(&frame(tag)).unwrap_err();
            assert!(why.contains(&format!("{tag:#04x}")), "{why}");
        }
        assert!(ten_bit_frame_is_sdr(&frame(0x78)[..7]).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn strict_gpu_only_takes_no_copied_pictures() {
        assert!(keeps_in_gpu_memory(true, None, true).is_ok());
        let copied = keeps_in_gpu_memory(true, Some("the window cannot import linear R16 images"), false);
        assert!(copied.unwrap_err().ends_with("linear R16 images"));
        assert!(keeps_in_gpu_memory(true, None, false).is_err());
        assert!(keeps_in_gpu_memory(false, None, true).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn ten_bit_needs_a_renderer_that_draws_it() {
        assert!(can_draw_ten_bit(None).is_err());
        let status = Arc::new(GpuRendererStatus::default());
        let output = GpuOutput::new(status.clone());
        status.ready();
        assert!(can_draw_ten_bit(Some(&output)).is_err());
        status.set_ten_bit(true);
        assert!(can_draw_ten_bit(Some(&output)).is_ok());
    }

    // Packet produced by the pinned Hermes encoder API, neutral chroma and
    // two vertical stripes of limited-range luma (40 and 200).
    #[test]
    #[ignore = "requires the PyroWave 0.5 runtime and a Vulkan ICD"]
    fn decodes_reference_frame_on_vulkan() {
        let status = Arc::new(GpuRendererStatus::default());
        let (mut decoder, formats) =
            open_device(128, 96, Some(Arc::new(GpuOutput::new(status.clone()))), true).unwrap();
        assert_eq!(formats, [FORMAT]);
        // Setup happens on the launch thread. The decode worker owns the
        // handles for all frame submissions and destroys them on exit.
        std::thread::spawn(move || {
            let mut frame = EncodedFrame {
                data: include_bytes!("../tests/data/luma-bars-128x96.pw").to_vec().into(),
                frame_number: 1,
                keyframe: true,
                received_at: Instant::now(),
                idr_requested_at: None,
                loss_detected_at: None,
                host_latency: None,
                host_time: None,
            };
            let mut out = DecodedFrame::default();
            status.ready();
            assert!(decoder.decode(&frame, &mut out).unwrap());
            let FrameBuffer::Native(NativePicture::Planar(picture)) = &out.buffer else {
                panic!("expected planar output")
            };
            let (y, u, v) = picture.planes();
            for (i, &luma) in y.iter().enumerate() {
                assert!(luma.abs_diff(if i % 128 < 64 { 40 } else { 200 }) <= 2);
            }
            assert!(u.iter().chain(v).all(|n| n.abs_diff(128) <= 2));
            let packet = std::mem::take(&mut frame.data);
            assert!(decoder.decode(&frame, &mut out).is_err());
            frame.frame_number += 2;
            frame.data = packet;
            status.pause();
            assert!(decoder.decode(&frame, &mut out).unwrap());
            assert_eq!((out.width, out.height), (128, 96));
            let rgba = out.rgba().unwrap();
            assert!(rgba[0].abs_diff(28) <= 3 && rgba[64 * 4].abs_diff(214) <= 3);
        })
        .join()
        .unwrap();
    }

    #[cfg(target_os = "linux")]
    fn encoded(frame_number: u32) -> EncodedFrame {
        EncodedFrame {
            data: include_bytes!("../tests/data/luma-bars-128x96.pw").to_vec().into(),
            frame_number,
            keyframe: true,
            received_at: Instant::now(),
            idr_requested_at: None,
            loss_detected_at: None,
            host_latency: None,
            host_time: None,
        }
    }

    /// One plane's rows, read through a mapping of its DMA-BUF. Only for
    /// software drivers, whose memory needs no cache maintenance.
    #[cfg(target_os = "linux")]
    fn read_plane(plane: crate::native_picture::DmabufPlane, width: usize, height: usize) -> Vec<u8> {
        unsafe extern "C" {
            fn mmap(addr: *mut c_void, len: usize, prot: c_int, flags: c_int, fd: c_int, offset: i64) -> *mut c_void;
            fn munmap(addr: *mut c_void, len: usize) -> c_int;
        }
        let (offset, pitch) = (plane.offset as usize, plane.pitch as usize);
        let len = offset + pitch * height;
        unsafe {
            let map = mmap(ptr::null_mut(), len, 1, 1, plane.fd, 0);
            assert!(map as isize != -1, "mmap: {}", std::io::Error::last_os_error());
            let bytes = std::slice::from_raw_parts(map.cast::<u8>(), len);
            let rows = (0..height)
                .flat_map(|y| bytes[offset + y * pitch..][..width].iter().copied())
                .collect();
            munmap(map, len);
            rows
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires the PyroWave 0.5 runtime and a Vulkan ICD"]
    fn decodes_reference_frame_on_vulkan_zero_copy() {
        let status = Arc::new(GpuRendererStatus::default());
        status.set_dmabuf(None);
        status.ready();
        let open = || Decoder::new(FORMAT, 128, 96, Some(Arc::new(GpuOutput::new(status.clone()))), true).unwrap();
        let mut decoder = open();
        if let Some(why) = decoder.shared.copy_reason.clone() {
            // Set where the GPU can do it (CI's software driver can't), so
            // that a skip doesn't hide a broken path.
            assert!(std::env::var_os("HESTIA_EXPECT_ZERO_COPY").is_none(), "{why}");
            eprintln!("zero copy not checked: {why}");
            assert!(decoder.require_gpu_output().unwrap_err().contains(why.as_str()));
            return;
        }
        let (_entry, instance, physical, _) = decoder.vulkan().unwrap();
        let software =
            unsafe { instance.get_physical_device_properties(physical) }.device_type == vk::PhysicalDeviceType::CPU;
        let mut held = Vec::new();
        for n in 1..=4 {
            let mut out = DecodedFrame::default();
            assert!(decoder.decode(&encoded(n), &mut out).unwrap(), "picture {n}");
            assert_eq!(decoder.name(), "PyroWave (Vulkan, zero-copy)");
            let FrameBuffer::Native(NativePicture::Dmabuf(picture)) = &out.buffer else {
                panic!("expected a picture in GPU memory")
            };
            let [y, u, v] = picture.split_planes().expect("three planes");
            if software {
                for (i, luma) in read_plane(y, 128, 96).into_iter().enumerate() {
                    let want = if i % 128 < 64 { 40 } else { 200 };
                    assert!(luma.abs_diff(want) <= 2, "picture {n}, luma {i}: {luma}");
                }
                for plane in [u, v] {
                    assert!(read_plane(plane, 64, 48).into_iter().all(|c| c.abs_diff(128) <= 2));
                }
            }
            held.push(out);
        }
        // Every slot is on screen: the next picture is skipped, and one that
        // leaves the screen makes room again.
        let mut out = DecodedFrame::default();
        assert!(!decoder.decode(&encoded(5), &mut out).unwrap());
        assert!(decoder.terminal_error().is_none());
        held.remove(0);
        assert!(decoder.decode(&encoded(6), &mut out).unwrap());

        // The window stops taking them: copied from then on.
        status.planar_dmabuf_failed("test".into());
        assert!(decoder.decode(&encoded(7), &mut out).unwrap());
        assert!(matches!(&out.buffer, FrameBuffer::Native(NativePicture::Planar(_))));
        assert_eq!(decoder.name(), "PyroWave (Vulkan, I420 readback)");
        // Pictures may outlive the decoder.
        drop(decoder);
        drop(held);

        // The next stream knows before it starts.
        let mut decoder = open();
        assert!(decoder.shared.ring.is_none());
        assert!(decoder.require_gpu_output().is_err());
        assert!(decoder.decode(&encoded(1), &mut out).unwrap());

        // Strict GPU-only never copies: it waits for a renderer, and ends
        // the stream when the window can't take pictures.
        status.set_dmabuf(None);
        let mut decoder = open();
        decoder.require_gpu_output().unwrap();
        status.pause();
        assert!(!decoder.decode(&encoded(1), &mut out).unwrap());
        assert!(decoder.terminal_error().is_none());
        status.ready();
        assert!(decoder.decode(&encoded(2), &mut out).unwrap());
        status.planar_dmabuf_failed("test".into());
        assert!(decoder.decode(&encoded(3), &mut out).is_err());
        assert!(decoder.terminal_error().unwrap().contains("Strict GPU-only"));
    }

    /// The 8-bit fixture, marked as Hermes marks 10-bit video: decoded into
    /// 16-bit planes it has the same levels, as fractions of the range.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires the PyroWave 0.5 runtime and a Vulkan ICD"]
    fn decodes_reference_frame_on_vulkan_in_ten_bits() {
        let status = Arc::new(GpuRendererStatus::default());
        status.set_dmabuf(None);
        status.set_ten_bit(true);
        status.set_planar_ten_bit_dmabuf(true);
        status.ready();
        let output = Arc::new(GpuOutput::new(status.clone()));
        // CI's software driver can't share pictures, but it can copy them.
        let mut decoder = Decoder::new(TEN_BIT, 128, 96, Some(output), true).unwrap();
        assert!(decoder.supports(TEN_BIT) && !decoder.supports(FORMAT));
        let tagged = |frame_number, tag| {
            let mut frame = encoded(frame_number);
            frame.data[7] = tag;
            frame
        };
        let mut out = DecodedFrame::default();
        if decoder.shared.ring.is_some() {
            assert!(decoder.decode(&tagged(1, 0x78), &mut out).unwrap());
            let FrameBuffer::Native(NativePicture::Dmabuf(picture)) = &out.buffer else {
                panic!("expected a picture in GPU memory")
            };
            assert!(picture.ten_bit && !picture.sdr && picture.split_planes().is_some());
            assert_eq!(picture.colorimetry, Colorimetry::Bt2020Limited);
        }
        if let Some(why) = &decoder.shared.copy_reason {
            assert!(std::env::var_os("HESTIA_EXPECT_ZERO_COPY").is_none(), "{why}");
        }
        // The window stops importing R16: copied, still in 16 bits.
        status.planar_ten_bit_dmabuf_failed("test".into());
        assert!(decoder.decode(&tagged(2, 0x40), &mut out).unwrap());
        assert_eq!(decoder.name(), "PyroWave (Vulkan, 16-bit readback)");
        let FrameBuffer::Native(NativePicture::P010(picture)) = &out.buffer else {
            panic!("expected 16-bit planes")
        };
        assert!(picture.sdr);
        assert_eq!(picture.colorimetry, Colorimetry::Bt709Limited);
        let (y, uv) = picture.planes();
        for (i, &luma) in y.iter().enumerate() {
            let want = if i % 128 < 64 { 40 } else { 200 } * 257;
            assert!(luma.abs_diff(want) <= 2 * 257, "luma {i}: {luma}");
        }
        assert!(uv.iter().all(|c| c.abs_diff(128 * 257) <= 2 * 257));
        // Without a renderer it waits; colours it doesn't know end it.
        status.pause();
        assert!(!decoder.decode(&tagged(3, 0x78), &mut out).unwrap());
        assert!(decoder.terminal_error().is_none());
        status.ready();
        assert!(decoder.decode(&tagged(4, 0), &mut out).is_err());
        assert!(decoder.terminal_error().unwrap().contains("0x00"));
    }
}
