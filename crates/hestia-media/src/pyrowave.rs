//! Narrow bindings to the Hermes-pinned PyroWave 0.5 C API. The runtime is
//! loaded only for an explicit PyroWave stream. All calls for one device are
//! serialized, first by session setup and then by the decode worker.
use std::ffi::{c_int, c_void};
use std::ptr;
use std::sync::Arc;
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
use crate::pyrowave_dmabuf::{GpuApi, GpuDecode, Ring, SdkDevice};
use crate::{DecodedFrame, DecoderChoice, EncodedFrame, FrameBuffer, FrameDecoder, VideoCodec, VideoFormat};

type Handle = *mut c_void;
type Destroy = unsafe extern "C" fn(Handle);
const FORMAT: VideoFormat = VideoFormat {
    codec: VideoCodec::PyroWave,
    ten_bit: false,
    yuv444: false,
};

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
            if let Some(ring) = &mut self.shared.ring {
                ring.destroy();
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

pub(crate) fn open(width: u32, height: u32, gpu: Option<Arc<GpuOutput>>) -> Result<DecoderChoice, String> {
    open_device(width, height, gpu, false)
}

fn open_device(
    width: u32,
    height: u32,
    gpu: Option<Arc<GpuOutput>>,
    allow_software_icd: bool,
) -> Result<DecoderChoice, String> {
    let decoder = Decoder::new(width, height, gpu, allow_software_icd)?;
    Ok((Box::new(decoder), vec![FORMAT]))
}

impl Decoder {
    fn new(width: u32, height: u32, gpu: Option<Arc<GpuOutput>>, allow_software_icd: bool) -> Result<Self, String> {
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
        if !output.planar_dmabuf() {
            return Err("the window could not import PyroWave pictures before".into());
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
        let (entry, instance, physical, device) = self.vulkan()?;
        let sdk = SdkDevice {
            entry: &entry,
            instance: &instance,
            physical,
            device,
            sdk: self.device,
        };
        // SAFETY: the handles are this session's own, on this thread only.
        let ring = unsafe { Ring::new(api, &sdk, (self.width, self.height), vk::Format::R8_UNORM) }?;
        self.shared.ring = Some(ring);
        self.shared.in_use = true;
        Ok(())
    }

    /// Decodes the pushed frame into GPU memory; `None` when it has to be
    /// copied instead.
    #[cfg(target_os = "linux")]
    fn decode_shared(
        &mut self,
        out: &mut DecodedFrame,
        timing: &mut FrameTiming,
    ) -> Option<Result<Option<FrameTiming>, String>> {
        let imports = self.gpu.as_ref().is_some_and(|gpu| gpu.planar_dmabuf());
        // Read after `imports`: a renderer that pauses in between is away,
        // not unable to show the picture.
        let available = self.gpu.as_ref().is_some_and(|gpu| gpu.available());
        let shared = &mut self.shared;
        if imports
            && shared.copy_reason.is_none()
            && let Some(ring) = &mut shared.ring
        {
            // SAFETY: the ring was made for this decoder, on its device.
            match unsafe { ring.decode(self.decoder, Colorimetry::Bt709Limited) } {
                GpuDecode::Picture(picture) => {
                    timing.codec_output_at = Instant::now();
                    shared.in_use = true;
                    out.width = self.width;
                    out.height = self.height;
                    out.buffer = FrameBuffer::Native(NativePicture::Dmabuf(picture));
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
        "PyroWave (Vulkan, I420 readback)"
    }

    #[cfg(target_os = "linux")]
    fn attach_stats(&mut self, stats: Arc<DecodeStats>) {
        self.shared.stats = Some(stats);
    }

    #[cfg(target_os = "linux")]
    fn terminal_error(&self) -> Option<&str> {
        self.shared.failed.as_deref()
    }

    #[cfg(target_os = "linux")]
    fn require_gpu_output(&mut self) -> Result<(), String> {
        let Some(gpu) = &self.gpu else {
            return Err("Strict GPU-only needs GPU video. Turn on GPU video in stream settings.".into());
        };
        let why = match &self.shared.copy_reason {
            Some(why) => why.as_str(),
            None if !gpu.planar_dmabuf() => "the window cannot import PyroWave pictures",
            None => {
                self.shared.strict = true;
                return Ok(());
            }
        };
        Err(format!(
            "Strict GPU-only is on, and PyroWave would copy pictures through CPU memory here: {why}"
        ))
    }

    fn supports(&self, format: VideoFormat) -> bool {
        format == FORMAT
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
        if let Some(result) = self.decode_shared(out, &mut timing) {
            return result;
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
                data: include_bytes!("../tests/data/luma-bars-128x96.pw").to_vec(),
                frame_number: 1,
                keyframe: true,
                received_at: Instant::now(),
                idr_requested_at: None,
                loss_detected_at: None,
                host_latency: None,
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
            data: include_bytes!("../tests/data/luma-bars-128x96.pw").to_vec(),
            frame_number,
            keyframe: true,
            received_at: Instant::now(),
            idr_requested_at: None,
            loss_detected_at: None,
            host_latency: None,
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
        let open = || Decoder::new(128, 96, Some(Arc::new(GpuOutput::new(status.clone()))), true).unwrap();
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
}
