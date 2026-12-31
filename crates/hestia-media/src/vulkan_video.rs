//! Vulkan Video decoding through Hestia's own static FFmpeg (Linux, beta).
//!
//! FFmpeg creates one Vulkan device on the renderer's GPU and decodes H.264,
//! HEVC or AV1 into Vulkan images with its Vulkan hwaccels. Each picture is
//! then copied, on that same device and without the CPU touching a pixel,
//! into one of a few linear buffers exported as DMA-BUFs. Those go to the
//! window's renderer as ordinary NV12 [`DmabufPicture`]s, which it already
//! imports as EGL images. The copy is a GPU copy; nothing is read back.
//!
//! This is the route for NVIDIA, whose VA-API driver has to copy every
//! picture through CPU memory, and it works the same on AMD and Intel.
//!
//! HEVC Main10 and AV1 10-bit (HDR10) decode the same way into P010
//! buffers, offered only when the window shows 10-bit DMA-BUFs on an HDR
//! screen; the renderer imports them as `R16` + `GR1616`.
//!
//! The copy is waited for on the decoder thread before the picture is handed
//! over, so the renderer never samples a buffer the GPU is still writing.
//! NVIDIA's EGL ignores implicit DMA-BUF fences, so this keeps every driver
//! correct; a later change can pass the fence to EGL instead.

use std::collections::VecDeque;
use std::ffi::{CStr, CString, c_int};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use ash::vk::{self, Handle};
use hestia_ffmpeg_sys as ff;
use hestia_stream::sink::{HdrMetadataSource, HostHdr};
use log::{info, warn};

use crate::decode::FrameTiming;
use crate::native_picture::{DmabufPicture, DmabufPlane, GpuOutput, NativePicture};
use crate::{
    Colorimetry, DecodeStats, DecodedFrame, DecoderChoice, EncodedFrame, FrameBuffer, FrameDecoder, VideoCodec,
    VideoFormat,
};

const NAME: &str = "Vulkan Video (FFmpeg, hardware)";
/// Output buffers in flight: one being written, one on screen, one queued,
/// one spare.
const RING: usize = 4;
/// Row pitch alignment every driver accepts for linear DMA-BUF import.
const PITCH_ALIGN: u32 = 256;
const DRM_FORMAT_MOD_LINEAR: u64 = 0;
/// `VkVideoCodecOperationFlagBitsKHR` decode bits.
const DECODE_H264: u32 = 0x1;
const DECODE_H265: u32 = 0x2;
const DECODE_AV1: u32 = 0x4;

/// [`DmabufPicture::buffer_id`]s apart from VA-API's.
static NEXT_BUFFER_ID: AtomicU64 = AtomicU64::new(1 << 56);

/// Why this client does or doesn't offer HDR10 through Vulkan Video, for
/// the stream report; `None` until a probe ran.
static TEN_BIT_OFFER: Mutex<Option<String>> = Mutex::new(None);

/// The last probe's HDR10 answer ("offered in [..]" / "not offered: why").
pub fn ten_bit_offer() -> Option<String> {
    TEN_BIT_OFFER.lock().unwrap_or_else(|p| p.into_inner()).clone()
}

/// Before a launch, which may not probe Vulkan Video at all.
pub fn forget_ten_bit_offer() {
    *TEN_BIT_OFFER.lock().unwrap_or_else(|p| p.into_inner()) = None;
}

/// Opens FFmpeg's Vulkan device on the renderer's GPU and offers the codecs
/// it decodes. `None` (with the reason logged) when there is no renderer to
/// take DMA-BUFs, no Vulkan driver, or no Vulkan Video decode.
pub fn probe(colorimetry: Colorimetry, output: Option<Arc<GpuOutput>>) -> Option<DecoderChoice> {
    open(colorimetry, output, false, Device::open)
}

/// Like [`probe`] for `hestia check-decode`: 10-bit is offered whenever the
/// device decodes it, with no window or HDR screen to show it on.
pub fn probe_for_check(colorimetry: Colorimetry, output: Arc<GpuOutput>) -> Option<DecoderChoice> {
    open(colorimetry, Some(output), true, Device::open)
}

/// The device [`probe`] opens for `window`, by name, and the codecs it decodes
/// in 10 bits, whether or not HDR can be shown. The error is why there is none.
pub fn ten_bit_device(window: &GpuOutput) -> Result<(String, Vec<VideoCodec>), String> {
    let device = Device::open(window.render_node().as_deref())?;
    Ok((format!("Vulkan Video on {}", device.name), device.ten_bit.clone()))
}

fn open(
    colorimetry: Colorimetry,
    output: Option<Arc<GpuOutput>>,
    check: bool,
    device: impl FnOnce(Option<&Path>) -> Result<Device, String>,
) -> Option<DecoderChoice> {
    let output = output?;
    if !output.dmabuf() {
        // This decoder never copies through CPU memory; the others can.
        info!("Vulkan Video unavailable: the window's GPU renderer doesn't import DMA-BUFs");
        return None;
    }
    match device(output.render_node().as_deref()) {
        Ok(device) => {
            let formats = device
                .codecs
                .iter()
                .map(|&codec| VideoFormat {
                    codec,
                    ten_bit: false,
                    yuv444: false,
                })
                .collect::<Vec<_>>();
            if formats.is_empty() {
                info!("Vulkan Video: {} decodes none of H.264, HEVC or AV1", device.name);
                return None;
            }
            info!("Vulkan Video decoding on {} ({:?})", device.name, device.codecs);
            let shown = if check && !device.ten_bit.is_empty() {
                Ok(())
            } else {
                can_show_ten_bit(&device.ten_bit, &output)
            };
            let answer = match &shown {
                Ok(()) => format!("offered in {:?} (zero-copy)", device.ten_bit),
                Err(missing) => format!("not offered: {missing}"),
            };
            info!("HDR video (Vulkan Video): {answer}");
            if !check {
                *TEN_BIT_OFFER.lock().unwrap_or_else(|p| p.into_inner()) = Some(answer);
            }
            let offer_ten_bit = shown.is_ok();
            let formats = ten_bit_formats(&device.ten_bit, offer_ten_bit).chain(formats).collect();
            let mut decoder = VulkanDecoder::new(Arc::new(device), colorimetry, output);
            decoder.offer_ten_bit = offer_ten_bit;
            decoder.check = check;
            Some((Box::new(decoder), formats))
        }
        Err(e) => {
            info!("Vulkan Video unavailable: {e}");
            None
        }
    }
}

/// Whether 10-bit pictures from Vulkan Video can be shown as HDR here: a
/// 10-bit decode, the window importing 10-bit DMA-BUFs (Vulkan Video never
/// copies through CPU memory), an HDR screen, and a surface for it.
fn can_show_ten_bit(ten_bit: &[VideoCodec], output: &GpuOutput) -> Result<(), String> {
    if ten_bit.is_empty() {
        Err("the Vulkan driver decodes no codec in 10 bits".into())
    } else if !output.ten_bit() {
        Err("the window's GPU renderer doesn't draw 10-bit pictures".into())
    } else if !output.ten_bit_dmabuf() {
        Err("the window's GPU renderer doesn't import 10-bit DMA-BUFs".into())
    } else {
        output.hdr_shown().map(|_| ())
    }
}

/// The 10-bit formats to offer (before the 8-bit ones), when offered.
fn ten_bit_formats(ten_bit: &[VideoCodec], offered: bool) -> impl Iterator<Item = VideoFormat> + '_ {
    ten_bit.iter().filter(move |_| offered).map(|&codec| VideoFormat {
        codec,
        ten_bit: true,
        yuv444: false,
    })
}

/// FFmpeg's Vulkan device and what this module needs from it.
struct Device {
    /// `AVBufferRef` of the `AVHWDeviceContext`; unreferenced last.
    hw: *mut ff::AVBufferRef,
    device: ash::Device,
    memory_fd: ash::khr::external_memory_fd::Device,
    memory: vk::PhysicalDeviceMemoryProperties,
    /// A queue family that can copy, and FFmpeg's lock for its queue 0.
    family: u32,
    queue: vk::Queue,
    codecs: Vec<VideoCodec>,
    /// Of `codecs`, those it decodes in 10 bits (HEVC Main10, AV1 Main
    /// 10-bit).
    ten_bit: Vec<VideoCodec>,
    name: String,
    driver_version: u32,
}

// SAFETY: the raw `AVBufferRef` is only unreferenced in `Drop`, and every
// queue use goes through FFmpeg's queue lock. ash's tables are plain data.
unsafe impl Send for Device {}
unsafe impl Sync for Device {}

impl Device {
    fn open(render_node: Option<&Path>) -> Result<Self, String> {
        let entry = unsafe { ash::Entry::load() }.map_err(|e| format!("no Vulkan loader ({e})"))?;
        // FFmpeg enumerates physical devices in the loader's order, so an
        // index chosen here names the same device there.
        let index = match render_node {
            Some(node) => crate::vk_gpu::for_window(&entry, node)?.map(|gpu| gpu.index),
            None => None,
        };
        let selector = index.map(|i| CString::new(i.to_string()).expect("digits"));
        let mut hw = ptr::null_mut();
        // SAFETY: FFmpeg fills `hw` on success; the selector outlives the call.
        let status = unsafe {
            ff::av_hwdevice_ctx_create(
                &mut hw,
                ff::AVHWDeviceType::AV_HWDEVICE_TYPE_VULKAN,
                selector.as_ref().map_or(ptr::null(), |s| s.as_ptr()),
                ptr::null_mut(),
                0,
            )
        };
        if status < 0 || hw.is_null() {
            return Err(format!(
                "FFmpeg could not create a Vulkan device ({})",
                av_error(status)
            ));
        }
        // From here `hw` is released by `Device::drop` or by the error path.
        let release = |mut hw: *mut ff::AVBufferRef| unsafe { ff::av_buffer_unref(&mut hw) };
        // SAFETY: a Vulkan AVHWDeviceContext's hwctx is an AVVulkanDeviceContext.
        let ctx =
            unsafe { &*((*((*hw).data as *mut ff::AVHWDeviceContext)).hwctx as *const ff::AVVulkanDeviceContext) };
        let extensions = unsafe { enabled(ctx.enabled_dev_extensions, ctx.nb_enabled_dev_extensions) };
        for needed in ["VK_KHR_external_memory_fd", "VK_EXT_external_memory_dma_buf"] {
            if !extensions.iter().any(|e| e == needed) {
                release(hw);
                return Err(format!("the Vulkan device lacks {needed}"));
            }
        }
        let instance = unsafe { ash::Instance::load(entry.static_fn(), vk::Instance::from_raw(ctx.inst as u64)) };
        let physical = vk::PhysicalDevice::from_raw(ctx.phys_dev as u64);
        let device = unsafe { ash::Device::load(instance.fp_v1_0(), vk::Device::from_raw(ctx.act_dev as u64)) };
        let memory_fd = ash::khr::external_memory_fd::Device::new(&instance, &device);
        let memory = unsafe { instance.get_physical_device_memory_properties(physical) };
        let properties = unsafe { instance.get_physical_device_properties(physical) };
        let name = properties
            .device_name_as_c_str()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "Vulkan device".into());
        let families = &ctx.qf[..ctx.nb_qf.clamp(0, ctx.qf.len() as c_int) as usize];
        let mut decode = 0u32;
        for family in families {
            decode |= family.video_caps;
        }
        let copy_flags = (vk::QueueFlags::GRAPHICS | vk::QueueFlags::COMPUTE | vk::QueueFlags::TRANSFER).as_raw();
        let Some(family) = families
            .iter()
            .find(|f| f.num > 0 && f.flags & copy_flags != 0)
            .map(|f| f.idx as u32)
        else {
            release(hw);
            return Err(format!("{name} has no queue that can copy"));
        };
        // FFmpeg may create its queues with flags (internally synchronised
        // queues, where the driver has them); such a queue must be fetched
        // with vkGetDeviceQueue2 and the same flags, or the handle is invalid.
        let queue_info = vk::DeviceQueueInfo2::default()
            .flags(vk::DeviceQueueCreateFlags::from_raw(ctx.queue_flags))
            .queue_family_index(family)
            .queue_index(0);
        let queue = unsafe { device.get_device_queue2(&queue_info) };
        if queue == vk::Queue::null() {
            release(hw);
            return Err(format!("{name} gave no queue {family}:0"));
        }
        // HEVC first, as with VA-API: Auto keeps this order on a tie.
        let codecs = [
            (DECODE_H265, VideoCodec::Hevc),
            (DECODE_H264, VideoCodec::H264),
            (DECODE_AV1, VideoCodec::Av1),
        ]
        .into_iter()
        .filter(|(bit, _)| decode & bit != 0)
        .map(|(_, codec)| codec)
        .collect::<Vec<_>>();
        let ten_bit = ten_bit_codecs(&entry, ctx.inst, physical, &codecs);
        Ok(Self {
            hw,
            device,
            memory_fd,
            memory,
            family,
            queue,
            codecs,
            ten_bit,
            name,
            driver_version: properties.driver_version,
        })
    }

    fn context(&self) -> *mut ff::AVHWDeviceContext {
        // SAFETY: `hw` stays referenced for as long as `self` lives.
        unsafe { (*self.hw).data as *mut ff::AVHWDeviceContext }
    }

    /// Runs `submit` with FFmpeg's lock on the copy queue held.
    fn with_queue<T>(&self, submit: impl FnOnce(vk::Queue) -> T) -> T {
        let ctx = self.context();
        // SAFETY: FFmpeg sets both lock callbacks on every Vulkan device.
        let vk_ctx = unsafe { &*((*ctx).hwctx as *const ff::AVVulkanDeviceContext) };
        if let Some(lock) = vk_ctx.lock_queue {
            unsafe { lock(ctx, self.family, 0) };
        }
        let result = submit(self.queue);
        if let Some(unlock) = vk_ctx.unlock_queue {
            unsafe { unlock(ctx, self.family, 0) };
        }
        result
    }

    fn memory_type(&self, bits: u32) -> Option<u32> {
        let types = &self.memory.memory_types[..self.memory.memory_type_count as usize];
        let fits = |i: usize| bits & (1 << i) != 0;
        (0..types.len())
            .find(|&i| fits(i) && types[i].property_flags.contains(vk::MemoryPropertyFlags::DEVICE_LOCAL))
            .or_else(|| (0..types.len()).find(|&i| fits(i)))
            .map(|i| i as u32)
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        // The device belongs to FFmpeg; this only drops our reference.
        unsafe { ff::av_buffer_unref(&mut self.hw) };
    }
}

/// Of `codecs`, those `physical` decodes as 4:2:0 10-bit (HEVC Main10, AV1
/// Main), asked through `vkGetPhysicalDeviceVideoCapabilitiesKHR`. Empty
/// when the driver doesn't have the query.
fn ten_bit_codecs(
    entry: &ash::Entry,
    instance: ff::VkInstance,
    physical: vk::PhysicalDevice,
    codecs: &[VideoCodec],
) -> Vec<VideoCodec> {
    let instance = vk::Instance::from_raw(instance as u64);
    // SAFETY: a valid instance and a NUL-terminated name.
    let query = unsafe { entry.get_instance_proc_addr(instance, c"vkGetPhysicalDeviceVideoCapabilitiesKHR".as_ptr()) };
    let Some(query) = query else {
        return Vec::new();
    };
    // SAFETY: the loader returned this function under that name.
    let query: vk::PFN_vkGetPhysicalDeviceVideoCapabilitiesKHR = unsafe { std::mem::transmute(query) };
    codecs
        .iter()
        .copied()
        .filter(|&codec| {
            let decodes = unsafe { decodes_ten_bit(query, physical, codec) };
            if let Err(e) = decodes {
                info!("Vulkan Video: no 10-bit {codec:?} ({e})");
            }
            decodes.is_ok()
        })
        .collect()
}

/// # Safety
/// `query` must be the instance's `vkGetPhysicalDeviceVideoCapabilitiesKHR`.
unsafe fn decodes_ten_bit(
    query: vk::PFN_vkGetPhysicalDeviceVideoCapabilitiesKHR,
    physical: vk::PhysicalDevice,
    codec: VideoCodec,
) -> Result<(), vk::Result> {
    let mut h265 = vk::VideoDecodeH265ProfileInfoKHR::default()
        .std_profile_idc(vk::native::StdVideoH265ProfileIdc_STD_VIDEO_H265_PROFILE_IDC_MAIN_10);
    let mut av1 = vk::VideoDecodeAV1ProfileInfoKHR::default()
        .std_profile(vk::native::StdVideoAV1Profile_STD_VIDEO_AV1_PROFILE_MAIN);
    let mut h265_caps = vk::VideoDecodeH265CapabilitiesKHR::default();
    let mut av1_caps = vk::VideoDecodeAV1CapabilitiesKHR::default();
    let mut decode_caps = vk::VideoDecodeCapabilitiesKHR::default();
    let profile = vk::VideoProfileInfoKHR::default()
        .chroma_subsampling(vk::VideoChromaSubsamplingFlagsKHR::TYPE_420)
        .luma_bit_depth(vk::VideoComponentBitDepthFlagsKHR::TYPE_10)
        .chroma_bit_depth(vk::VideoComponentBitDepthFlagsKHR::TYPE_10);
    let caps = vk::VideoCapabilitiesKHR::default().push_next(&mut decode_caps);
    let (profile, mut caps) = match codec {
        VideoCodec::Hevc => (
            profile
                .video_codec_operation(vk::VideoCodecOperationFlagsKHR::DECODE_H265)
                .push_next(&mut h265),
            caps.push_next(&mut h265_caps),
        ),
        VideoCodec::Av1 => (
            profile
                .video_codec_operation(vk::VideoCodecOperationFlagsKHR::DECODE_AV1)
                .push_next(&mut av1),
            caps.push_next(&mut av1_caps),
        ),
        // H.264 High 10 isn't part of the stream protocol; PyroWave isn't
        // decoded here.
        _ => return Err(vk::Result::ERROR_VIDEO_PROFILE_CODEC_NOT_SUPPORTED_KHR),
    };
    // SAFETY: both chains live on this stack frame for the call.
    unsafe { query(physical, &profile, &mut caps) }.result()?;
    if decode_caps.flags.is_empty() {
        // Neither a shared nor a separate output image: can't decode.
        return Err(vk::Result::ERROR_VIDEO_PROFILE_FORMAT_NOT_SUPPORTED_KHR);
    }
    Ok(())
}

unsafe fn enabled(list: *const *const std::ffi::c_char, count: c_int) -> Vec<String> {
    if list.is_null() {
        return Vec::new();
    }
    (0..count.max(0) as usize)
        .filter_map(|i| {
            let name = unsafe { *list.add(i) };
            (!name.is_null()).then(|| unsafe { CStr::from_ptr(name) }.to_string_lossy().into_owned())
        })
        .collect()
}

fn av_error(code: c_int) -> String {
    let mut buf = [0 as std::ffi::c_char; 128];
    unsafe { ff::av_strerror(code, buf.as_mut_ptr(), buf.len()) };
    unsafe { CStr::from_ptr(buf.as_ptr()) }.to_string_lossy().into_owned()
}

/// NV12 or P010 layout of an output buffer: luma rows, then interleaved
/// chroma rows, both `pitch` bytes apart. P010 samples are 16 bits with the
/// 10 used in the high bits, which is how Vulkan's `X6` formats store them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Layout {
    width: u32,
    height: u32,
    pitch: u32,
    chroma_offset: u64,
    size: u64,
    ten_bit: bool,
}

impl Layout {
    #[cfg(test)]
    fn nv12(width: u32, height: u32) -> Self {
        Self::new(width, height, false)
    }

    #[cfg(test)]
    fn p010(width: u32, height: u32) -> Self {
        Self::new(width, height, true)
    }

    fn new(width: u32, height: u32, ten_bit: bool) -> Self {
        let width = width.next_multiple_of(2);
        let height = height.next_multiple_of(2);
        // A chroma row (width/2 pairs of two samples) is as long as a luma row.
        let pitch = (width * Self::sample_bytes(ten_bit)).next_multiple_of(PITCH_ALIGN);
        let chroma_offset = u64::from(pitch) * u64::from(height);
        Self {
            width,
            height,
            pitch,
            chroma_offset,
            size: chroma_offset + u64::from(pitch) * u64::from(height / 2),
            ten_bit,
        }
    }

    fn sample_bytes(ten_bit: bool) -> u32 {
        if ten_bit { 2 } else { 1 }
    }

    /// Bytes per texel of the luma plane (one sample) and the chroma plane
    /// (a Cb/Cr pair).
    fn texel_bytes(&self) -> (u32, u32) {
        let sample = Self::sample_bytes(self.ten_bit);
        (sample, 2 * sample)
    }

    /// The buffer's width in luma texels, as the renderer imports it.
    fn coded_width(&self) -> u32 {
        self.pitch / Self::sample_bytes(self.ten_bit)
    }
}

/// One exported output buffer. Lives as long as any picture shows it.
struct Slot {
    device: Arc<Device>,
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    fd: OwnedFd,
    layout: Layout,
    buffer_id: u64,
}

impl Slot {
    fn new(device: &Arc<Device>, layout: Layout) -> Result<Self, String> {
        let d = &device.device;
        let mut external =
            vk::ExternalMemoryBufferCreateInfo::default().handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let info = vk::BufferCreateInfo::default()
            .size(layout.size)
            .usage(vk::BufferUsageFlags::TRANSFER_DST)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .push_next(&mut external);
        let buffer = unsafe { d.create_buffer(&info, None) }.map_err(|e| format!("output buffer: {e}"))?;
        let requirements = unsafe { d.get_buffer_memory_requirements(buffer) };
        let Some(memory_type) = device.memory_type(requirements.memory_type_bits) else {
            unsafe { d.destroy_buffer(buffer, None) };
            return Err("no memory type for an exported buffer".into());
        };
        let mut export =
            vk::ExportMemoryAllocateInfo::default().handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().buffer(buffer);
        let allocate = vk::MemoryAllocateInfo::default()
            .allocation_size(requirements.size)
            .memory_type_index(memory_type)
            .push_next(&mut export)
            .push_next(&mut dedicated);
        let memory = match unsafe { d.allocate_memory(&allocate, None) } {
            Ok(memory) => memory,
            Err(e) => {
                unsafe { d.destroy_buffer(buffer, None) };
                return Err(format!("output memory: {e}"));
            }
        };
        let exported = unsafe { d.bind_buffer_memory(buffer, memory, 0) }.and_then(|()| {
            let info = vk::MemoryGetFdInfoKHR::default()
                .memory(memory)
                .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
            unsafe { device.memory_fd.get_memory_fd(&info) }
        });
        match exported {
            Ok(fd) => Ok(Self {
                device: device.clone(),
                buffer,
                memory,
                // SAFETY: vkGetMemoryFdKHR hands us a new descriptor.
                fd: unsafe { OwnedFd::from_raw_fd(fd) },
                layout,
                buffer_id: NEXT_BUFFER_ID.fetch_add(1, Ordering::Relaxed),
            }),
            Err(e) => {
                unsafe {
                    d.free_memory(memory, None);
                    d.destroy_buffer(buffer, None);
                }
                Err(format!("exporting the output buffer: {e}"))
            }
        }
    }

    fn picture(self: &Arc<Self>, (width, height): (u32, u32), colorimetry: Colorimetry) -> DmabufPicture {
        let plane = |offset: u64| DmabufPlane {
            fd: self.fd.as_raw_fd(),
            offset: offset as u32,
            pitch: self.layout.pitch,
            modifier: DRM_FORMAT_MOD_LINEAR,
        };
        let mut picture = DmabufPicture::new(
            self.clone(),
            vec![plane(0), plane(self.layout.chroma_offset)],
            (self.layout.coded_width(), self.layout.height),
            (width, height),
            colorimetry,
            self.buffer_id,
        );
        picture.ten_bit = self.layout.ten_bit;
        picture
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        // An importer that still holds the DMA-BUF keeps its pages alive.
        unsafe {
            self.device.device.destroy_buffer(self.buffer, None);
            self.device.device.free_memory(self.memory, None);
        }
    }
}

/// The copy command buffer and its fence.
struct Copier {
    device: Arc<Device>,
    pool: vk::CommandPool,
    commands: vk::CommandBuffer,
    fence: vk::Fence,
    /// A copy was submitted and `fence` has not been seen signalled yet.
    /// Only then will a wait for the fence end.
    pending: bool,
}

impl Copier {
    fn new(device: &Arc<Device>) -> Result<Self, String> {
        let d = &device.device;
        let pool = unsafe {
            d.create_command_pool(
                &vk::CommandPoolCreateInfo::default()
                    .queue_family_index(device.family)
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                None,
            )
        }
        .map_err(|e| format!("command pool: {e}"))?;
        let commands = unsafe {
            d.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(pool)
                    .level(vk::CommandBufferLevel::PRIMARY)
                    .command_buffer_count(1),
            )
        }
        .map(|b| b[0]);
        let fence = unsafe { d.create_fence(&vk::FenceCreateInfo::default(), None) };
        match (commands, fence) {
            (Ok(commands), Ok(fence)) => Ok(Self {
                device: device.clone(),
                pool,
                commands,
                fence,
                pending: false,
            }),
            (commands, fence) => {
                unsafe {
                    if let Ok(fence) = fence {
                        d.destroy_fence(fence, None);
                    }
                    d.destroy_command_pool(pool, None);
                }
                Err(format!("copy commands: {:?}", commands.err().or(fence.err())))
            }
        }
    }

    /// Copies the decoded NV12 or P010 image of `frame` into `slot` and waits for
    /// the copy, keeping FFmpeg's view of the image (layout, access,
    /// timeline value) up to date.
    ///
    /// # Safety
    /// `frame` must be a decoded `AV_PIX_FMT_VULKAN` frame from this device.
    unsafe fn copy(&mut self, frame: *const ff::AVFrame, slot: &Slot) -> Result<(), String> {
        let d = &self.device.device;
        let frames = unsafe { (*(*frame).hw_frames_ctx).data as *mut ff::AVHWFramesContext };
        let vk_frames = unsafe { &*((*frames).hwctx as *const ff::AVVulkanFramesContext) };
        let vkf = unsafe { (*frame).data[0] as *mut ff::AVVkFrame };
        if let Some(lock) = vk_frames.lock_frame {
            unsafe { lock(frames, vkf) };
        }
        let result = unsafe { self.record_and_submit(&mut *vkf, slot) };
        if let Some(unlock) = vk_frames.unlock_frame {
            unsafe { unlock(frames, vkf) };
        }
        result?;
        self.pending = true;
        // After a failed wait the fence stays as it is, for `drop` to wait on.
        unsafe { d.wait_for_fences(&[self.fence], true, 1_000_000_000) }
            .map_err(|e| format!("waiting for the picture copy: {e}"))?;
        self.pending = false;
        unsafe { d.reset_fences(&[self.fence]) }.map_err(|e| format!("fence reset: {e}"))
    }

    unsafe fn record_and_submit(&self, vkf: &mut ff::AVVkFrame, slot: &Slot) -> Result<(), String> {
        let d = &self.device.device;
        let image = vk::Image::from_raw(vkf.img[0] as u64);
        let semaphore = vk::Semaphore::from_raw(vkf.sem[0] as u64);
        let old_layout = vk::ImageLayout::from_raw(vkf.layout[0] as i32);
        let old_access = vk::AccessFlags2::from_raw(vkf.access[0]);
        let wait_value = vkf.sem_value[0];
        let layout = slot.layout;
        unsafe {
            d.reset_command_buffer(self.commands, vk::CommandBufferResetFlags::empty())
                .and_then(|()| {
                    d.begin_command_buffer(
                        self.commands,
                        &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                    )
                })
                .map_err(|e| format!("recording the copy: {e}"))?;
            let to_source = vk::ImageMemoryBarrier2::default()
                .src_stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)
                .src_access_mask(old_access)
                .dst_stage_mask(vk::PipelineStageFlags2::COPY)
                .dst_access_mask(vk::AccessFlags2::TRANSFER_READ)
                .old_layout(old_layout)
                .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(image)
                .subresource_range(
                    vk::ImageSubresourceRange::default()
                        .aspect_mask(vk::ImageAspectFlags::COLOR)
                        .level_count(1)
                        .layer_count(1),
                );
            d.cmd_pipeline_barrier2(
                self.commands,
                &vk::DependencyInfo::default().image_memory_barriers(std::slice::from_ref(&to_source)),
            );
            let region = |aspect, offset: u64, texel_bytes: u32, (w, h): (u32, u32)| {
                vk::BufferImageCopy::default()
                    .buffer_offset(offset)
                    .buffer_row_length(layout.pitch / texel_bytes)
                    .buffer_image_height(h)
                    .image_subresource(vk::ImageSubresourceLayers::default().aspect_mask(aspect).layer_count(1))
                    .image_extent(vk::Extent3D {
                        width: w,
                        height: h,
                        depth: 1,
                    })
            };
            let (luma_bytes, chroma_bytes) = layout.texel_bytes();
            let regions = [
                region(
                    vk::ImageAspectFlags::PLANE_0,
                    0,
                    luma_bytes,
                    (layout.width, layout.height),
                ),
                region(
                    vk::ImageAspectFlags::PLANE_1,
                    layout.chroma_offset,
                    chroma_bytes,
                    (layout.width / 2, layout.height / 2),
                ),
            ];
            d.cmd_copy_image_to_buffer(
                self.commands,
                image,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                slot.buffer,
                &regions,
            );
            d.end_command_buffer(self.commands)
                .map_err(|e| format!("recording the copy: {e}"))?;
            let wait = vk::SemaphoreSubmitInfo::default()
                .semaphore(semaphore)
                .value(wait_value)
                .stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS);
            let signal = vk::SemaphoreSubmitInfo::default()
                .semaphore(semaphore)
                .value(wait_value + 1)
                .stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS);
            let commands = vk::CommandBufferSubmitInfo::default().command_buffer(self.commands);
            let submit = vk::SubmitInfo2::default()
                .wait_semaphore_infos(std::slice::from_ref(&wait))
                .command_buffer_infos(std::slice::from_ref(&commands))
                .signal_semaphore_infos(std::slice::from_ref(&signal));
            self.device
                .with_queue(|queue| d.queue_submit2(queue, std::slice::from_ref(&submit), self.fence))
                .map_err(|e| format!("submitting the copy: {e}"))?;
        }
        // FFmpeg's next use of the image starts from what this left.
        vkf.sem_value[0] = wait_value + 1;
        vkf.layout[0] = vk::ImageLayout::TRANSFER_SRC_OPTIMAL.as_raw() as _;
        vkf.access[0] = vk::AccessFlags2::TRANSFER_READ.as_raw() as _;
        Ok(())
    }
}

impl Drop for Copier {
    fn drop(&mut self) {
        let d = &self.device.device;
        unsafe {
            if self.pending {
                let _ = d.wait_for_fences(&[self.fence], true, 1_000_000_000);
            }
            d.destroy_fence(self.fence, None);
            d.destroy_command_pool(self.pool, None);
        }
    }
}

/// An open FFmpeg decoder on the device.
struct Session {
    context: *mut ff::AVCodecContext,
    packet: *mut ff::AVPacket,
    frame: *mut ff::AVFrame,
}

impl Session {
    fn open(device: &Device, codec: VideoCodec) -> Result<Self, String> {
        let id = match codec {
            VideoCodec::H264 => ff::AVCodecID::AV_CODEC_ID_H264,
            VideoCodec::Hevc => ff::AVCodecID::AV_CODEC_ID_HEVC,
            VideoCodec::Av1 => ff::AVCodecID::AV_CODEC_ID_AV1,
            VideoCodec::PyroWave => return Err("Vulkan Video does not decode PyroWave".into()),
        };
        unsafe {
            let decoder = ff::avcodec_find_decoder(id);
            if decoder.is_null() {
                return Err(format!("FFmpeg has no {codec:?} decoder"));
            }
            let session = Self {
                context: ff::avcodec_alloc_context3(decoder),
                packet: ff::av_packet_alloc(),
                frame: ff::av_frame_alloc(),
            };
            if session.context.is_null() || session.packet.is_null() || session.frame.is_null() {
                return Err("FFmpeg allocation failed".into());
            }
            let ctx = &mut *session.context;
            ctx.hw_device_ctx = ff::av_buffer_ref(device.hw);
            ctx.get_format = Some(vulkan_format);
            ctx.flags |= ff::AV_CODEC_FLAG_LOW_DELAY as c_int;
            ctx.thread_count = 1;
            let status = ff::avcodec_open2(session.context, decoder, ptr::null_mut());
            if status < 0 {
                return Err(format!(
                    "FFmpeg could not open the {codec:?} decoder ({})",
                    av_error(status)
                ));
            }
            Ok(session)
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        unsafe {
            ff::av_frame_free(&mut self.frame);
            ff::av_packet_free(&mut self.packet);
            ff::avcodec_free_context(&mut self.context);
        }
    }
}

/// Takes the Vulkan output FFmpeg offers; anything else would be a software
/// decode, which this decoder never does.
unsafe extern "C" fn vulkan_format(
    _ctx: *mut ff::AVCodecContext,
    formats: *const ff::AVPixelFormat,
) -> ff::AVPixelFormat {
    let mut at = formats;
    unsafe {
        while !at.is_null() && *at != ff::AVPixelFormat::AV_PIX_FMT_NONE {
            if *at == ff::AVPixelFormat::AV_PIX_FMT_VULKAN {
                return *at;
            }
            at = at.add(1);
        }
    }
    ff::AVPixelFormat::AV_PIX_FMT_NONE
}

fn colorimetry_of(frame: &ff::AVFrame, fallback: Colorimetry, ten_bit: bool) -> Colorimetry {
    use ff::AVColorSpace::*;
    let full = frame.color_range == ff::AVColorRange::AVCOL_RANGE_JPEG;
    // HDR10 is BT.2020 whatever the bitstream says (as for VA-API).
    if ten_bit {
        let full = full
            || (frame.color_range == ff::AVColorRange::AVCOL_RANGE_UNSPECIFIED
                && matches!(
                    fallback,
                    Colorimetry::Bt601Full | Colorimetry::Bt709Full | Colorimetry::Bt2020Full
                ));
        return if full {
            Colorimetry::Bt2020Full
        } else {
            Colorimetry::Bt2020Limited
        };
    }
    match frame.colorspace {
        AVCOL_SPC_BT709 => {
            if full {
                Colorimetry::Bt709Full
            } else {
                Colorimetry::Bt709Limited
            }
        }
        AVCOL_SPC_BT470BG | AVCOL_SPC_SMPTE170M => {
            if full {
                Colorimetry::Bt601Full
            } else {
                Colorimetry::Bt601Limited
            }
        }
        _ => fallback,
    }
}

pub struct VulkanDecoder {
    device: Arc<Device>,
    colorimetry: Colorimetry,
    output: Arc<GpuOutput>,
    format: Option<VideoFormat>,
    session: Option<Session>,
    copier: Option<Copier>,
    slots: Vec<Arc<Slot>>,
    /// Timings of frames sent to FFmpeg, by frame number, oldest first.
    pending: VecDeque<FrameTiming>,
    failed: Option<String>,
    stats: Option<Arc<DecodeStats>>,
    /// HDR10 offered at probe (see [`can_show_ten_bit`]).
    offer_ten_bit: bool,
    /// Made for `hestia check-decode`: no window takes the pictures.
    check: bool,
    hdr_metadata: Option<HdrMetadataSource>,
}

// SAFETY: the FFmpeg contexts are only used by whichever thread holds the
// decoder, one at a time (FrameDecoder is used from one thread at once).
unsafe impl Send for VulkanDecoder {}

impl VulkanDecoder {
    fn new(device: Arc<Device>, colorimetry: Colorimetry, output: Arc<GpuOutput>) -> Self {
        Self {
            device,
            colorimetry,
            output,
            format: None,
            session: None,
            copier: None,
            slots: Vec::new(),
            pending: VecDeque::new(),
            failed: None,
            stats: None,
            offer_ten_bit: false,
            check: false,
            hdr_metadata: None,
        }
    }

    fn host_hdr(&self) -> HostHdr {
        self.hdr_metadata
            .as_ref()
            .map(|source| *source.lock().unwrap_or_else(|p| p.into_inner()))
            .unwrap_or_default()
    }

    fn fail(&mut self, why: String) -> String {
        warn!("Vulkan Video decoder stopped: {why}");
        self.failed = Some(why.clone());
        why
    }

    /// A free output buffer of `layout`, made when none is free.
    fn slot(&mut self, layout: Layout) -> Result<Arc<Slot>, String> {
        self.slots.retain(|slot| slot.layout == layout);
        if let Some(free) = self.slots.iter().find(|slot| Arc::strong_count(slot) == 1) {
            return Ok(free.clone());
        }
        if self.slots.len() >= RING {
            return Err("every output buffer is still on screen".into());
        }
        let slot = Arc::new(Slot::new(&self.device, layout)?);
        self.slots.push(slot.clone());
        Ok(slot)
    }

    /// Hands FFmpeg's latest picture to the renderer through a copy.
    fn present(&mut self, out: &mut DecodedFrame) -> Result<bool, String> {
        let session = self.session.as_ref().ok_or("not configured")?;
        let frame = unsafe { &*session.frame };
        if frame.format != ff::AVPixelFormat::AV_PIX_FMT_VULKAN as c_int {
            return Err("FFmpeg returned a picture outside Vulkan".into());
        }
        if !self.output.dmabuf() {
            // No renderer that imports DMA-BUFs (yet): nowhere to show it
            // without a CPU copy, which this decoder does not make.
            if self.output.available() {
                return Err(self.fail("the window cannot show DMA-BUF pictures".into()));
            }
            return Ok(false);
        }
        if frame.hw_frames_ctx.is_null() {
            return Err(self.fail("FFmpeg returned a Vulkan picture without its frames context".into()));
        }
        // SAFETY: checked non-null; it holds the frames context.
        let sw_format = unsafe { (*((*frame.hw_frames_ctx).data as *const ff::AVHWFramesContext)).sw_format };
        let ten_bit = match sw_format {
            ff::AVPixelFormat::AV_PIX_FMT_NV12 => false,
            ff::AVPixelFormat::AV_PIX_FMT_P010LE => true,
            other => return Err(self.fail(format!("FFmpeg decoded into {other:?}, not NV12 or P010"))),
        };
        if ten_bit && !self.check && !self.output.ten_bit_dmabuf() {
            // Offered only when the window took 10-bit DMA-BUFs; it has
            // stopped (a failed import), and there is no other way.
            return Err(self.fail("the window cannot show 10-bit DMA-BUF pictures".into()));
        }
        let (width, height) = (frame.width as u32, frame.height as u32);
        let layout = Layout::new(width, height, ten_bit);
        let slot = match self.slot(layout) {
            Ok(slot) => slot,
            Err(e) => {
                if let Some(stats) = &self.stats {
                    stats.copies_skipped.fetch_add(1, Ordering::Relaxed);
                }
                log::debug!("Vulkan Video: picture dropped ({e})");
                return Ok(false);
            }
        };
        let copier = self.copier.as_mut().ok_or("not configured")?;
        unsafe { copier.copy(frame, &slot) }.map_err(|e| self.fail(e))?;
        let host = self.host_hdr();
        // FFmpeg gives each picture the transfer function of its own headers.
        let sdr = ten_bit && !host.pq_for(frame.color_trc as u32);
        // SDR in a 10-bit stream has the colours the bitstream signals, as
        // 8-bit video does.
        let colorimetry = colorimetry_of(frame, self.colorimetry, ten_bit && !sdr);
        let mut picture = slot.picture((width, height), colorimetry);
        if ten_bit {
            picture.sdr = sdr;
            picture.hdr_metadata = host.metadata;
        }
        out.width = width;
        out.height = height;
        out.buffer = FrameBuffer::Native(NativePicture::Dmabuf(picture));
        Ok(true)
    }
}

impl FrameDecoder for VulkanDecoder {
    fn name(&self) -> &'static str {
        NAME
    }

    fn driver(&self) -> String {
        format!(
            "Vulkan Video on {} (driver {:#x})",
            self.device.name, self.device.driver_version
        )
    }

    fn supports(&self, format: VideoFormat) -> bool {
        if format.ten_bit {
            return !format.yuv444 && self.offer_ten_bit && self.device.ten_bit.contains(&format.codec);
        }
        !format.yuv444 && self.device.codecs.contains(&format.codec)
    }

    fn configure(&mut self, format: VideoFormat, _width: u32, _height: u32, _fps: u32) -> Result<(), String> {
        if !self.supports(format) {
            return Err(format!(
                "Vulkan Video on {} does not decode {format:?}",
                self.device.name
            ));
        }
        self.session = Some(Session::open(&self.device, format.codec)?);
        self.copier = Some(Copier::new(&self.device)?);
        self.format = Some(format);
        self.pending.clear();
        self.failed = None;
        Ok(())
    }

    fn decode(&mut self, frame: &EncodedFrame, out: &mut DecodedFrame) -> Result<bool, String> {
        let timing = FrameTiming::new(frame, Instant::now(), Instant::now());
        Ok(self.decode_timed(frame, out, timing)?.is_some())
    }

    fn decode_timed(
        &mut self,
        frame: &EncodedFrame,
        out: &mut DecodedFrame,
        mut timing: FrameTiming,
    ) -> Result<Option<FrameTiming>, String> {
        if let Some(why) = &self.failed {
            return Err(why.clone());
        }
        let session = self.session.as_ref().ok_or("used before configure")?;
        timing.codec_input_at = Instant::now();
        let status = unsafe {
            let packet = session.packet;
            let size = c_int::try_from(frame.data.len()).map_err(|_| "access unit too large")?;
            let status = ff::av_new_packet(packet, size);
            if status < 0 {
                return Err(format!("packet allocation ({})", av_error(status)));
            }
            ptr::copy_nonoverlapping(frame.data.as_ptr(), (*packet).data, frame.data.len());
            (*packet).pts = i64::from(frame.frame_number);
            let status = ff::avcodec_send_packet(session.context, packet);
            ff::av_packet_unref(packet);
            status
        };
        if status < 0 && status != ff::AVERROR_EAGAIN {
            // A damaged access unit: the decode queue asks for a keyframe.
            return Err(format!(
                "Vulkan Video could not decode frame {} ({})",
                frame.frame_number,
                av_error(status)
            ));
        }
        self.pending.push_back(timing);
        let received = unsafe { ff::avcodec_receive_frame(session.context, session.frame) };
        if received == ff::AVERROR_EAGAIN || received == ff::AVERROR_EOF_ {
            return Ok(None);
        }
        if received < 0 {
            return Err(format!("Vulkan Video decoding failed ({})", av_error(received)));
        }
        let pts = unsafe { (*session.frame).pts };
        // The frame's own timing; frames FFmpeg dropped before it go too.
        let mut matched = None;
        while let Some(front) = self.pending.front() {
            if i64::from(front.frame_number) > pts {
                break;
            }
            matched = self.pending.pop_front();
        }
        let shown = self.present(out);
        unsafe { ff::av_frame_unref(self.session.as_ref().expect("configured").frame) };
        if !shown? {
            return Ok(None);
        }
        let Some(mut timing) = matched else {
            return Ok(None);
        };
        timing.codec_output_at = Instant::now();
        Ok(Some(timing))
    }

    fn reset(&mut self) -> Result<(), String> {
        if let Some(session) = &self.session {
            unsafe { ff::avcodec_flush_buffers(session.context) };
        }
        self.pending.clear();
        Ok(())
    }

    fn attach_stats(&mut self, stats: Arc<DecodeStats>) {
        self.stats = Some(stats);
    }

    fn attach_hdr_metadata(&mut self, source: HdrMetadataSource) {
        self.hdr_metadata = Some(source);
    }

    fn terminal_error(&self) -> Option<&str> {
        self.failed.as_deref()
    }

    fn require_gpu_output(&mut self) -> Result<(), String> {
        // Every picture leaves as a DMA-BUF, or not at all.
        Ok(())
    }
}

impl Drop for VulkanDecoder {
    fn drop(&mut self) {
        // FFmpeg's frames first, then our copy objects; the device last.
        self.session = None;
        self.copier = None;
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::native_picture::GpuRendererStatus;

    #[test]
    fn a_window_without_dmabuf_import_leaves_the_stream_to_another_decoder() {
        let status = Arc::new(GpuRendererStatus::default());
        let device_asked = || {
            let mut asked = false;
            let output = Arc::new(GpuOutput::new(status.clone()));
            let choice = open(Colorimetry::default(), Some(output), false, |_| {
                asked = true;
                Err("no device in this test".into())
            });
            assert!(choice.is_none());
            asked
        };
        assert!(!device_asked(), "no GPU renderer, as with the software one");
        status.ready();
        assert!(!device_asked(), "a renderer without DMA-BUF import, as on X11 with GLX");
        status.set_dmabuf(None);
        assert!(device_asked());
        status.dmabuf_failed("test".into());
        assert!(!device_asked(), "an import failed earlier");
    }

    #[test]
    fn nv12_layout_keeps_rows_aligned_and_chroma_after_luma() {
        let layout = Layout::nv12(1920, 1080);
        assert_eq!(layout.pitch, 2048);
        assert_eq!(layout.chroma_offset, 2048 * 1080);
        assert_eq!(layout.size, 2048 * 1080 + 2048 * 540);
        let odd = Layout::nv12(1365, 767);
        assert_eq!((odd.width, odd.height), (1366, 768));
        assert_eq!(odd.pitch % PITCH_ALIGN, 0);
        assert_eq!(layout.texel_bytes(), (1, 2));
        assert_eq!(layout.coded_width(), 2048);
    }

    #[test]
    fn p010_layout_has_two_byte_samples_and_matching_rows() {
        let layout = Layout::p010(3840, 2160);
        // 3840 samples of 2 bytes; a chroma row is 1920 pairs of 4 bytes.
        assert_eq!(layout.pitch, 7680);
        assert_eq!(layout.texel_bytes(), (2, 4));
        assert_eq!(layout.chroma_offset, 7680 * 2160);
        assert_eq!(layout.size, 7680 * 2160 + 7680 * 1080);
        assert_eq!(layout.coded_width(), 3840);
        let odd = Layout::p010(1365, 767);
        assert_eq!((odd.width, odd.height), (1366, 768));
        assert_eq!(odd.pitch, 2816);
        assert_eq!(odd.coded_width(), 1408);
        // Buffers of the two depths never stand in for each other.
        assert_ne!(Layout::p010(1920, 1080), Layout::nv12(1920, 1080));
    }

    /// Without a GPU: FFmpeg has no software AV1 decoder, but reads the
    /// headers before it asks for a hardware one.
    #[test]
    fn ffmpeg_reads_the_transfer_function_of_the_ten_bit_clips() {
        for (codec, id) in [
            (VideoCodec::Hevc, ff::AVCodecID::AV_CODEC_ID_HEVC),
            (VideoCodec::Av1, ff::AVCodecID::AV_CODEC_ID_AV1),
        ] {
            let unit = crate::benchmark::ten_bit_reference_access_units(codec).unwrap()[0];
            unsafe {
                let decoder = ff::avcodec_find_decoder(id);
                let mut context = ff::avcodec_alloc_context3(decoder);
                (*context).thread_count = 1;
                assert_eq!(ff::avcodec_open2(context, decoder, ptr::null_mut()), 0);
                let mut packet = ff::av_packet_alloc();
                assert_eq!(ff::av_new_packet(packet, unit.len() as c_int), 0);
                ptr::copy_nonoverlapping(unit.as_ptr(), (*packet).data, unit.len());
                ff::avcodec_send_packet(context, packet);
                let mut frame = ff::av_frame_alloc();
                if codec == VideoCodec::Hevc {
                    ff::avcodec_send_packet(context, ptr::null());
                    assert_eq!(ff::avcodec_receive_frame(context, frame), 0);
                    assert_eq!((*frame).color_trc as u32, 16);
                }
                assert_eq!((*context).color_trc as u32, 16, "{codec:?}");
                ff::av_frame_free(&mut frame);
                ff::av_packet_free(&mut packet);
                ff::avcodec_free_context(&mut context);
            }
        }
    }

    #[test]
    fn ten_bit_formats_come_only_when_offered() {
        let codecs = [VideoCodec::Hevc, VideoCodec::Av1];
        assert_eq!(ten_bit_formats(&codecs, false).count(), 0);
        let offered = ten_bit_formats(&codecs, true).collect::<Vec<_>>();
        assert_eq!(offered.len(), 2);
        assert!(offered.iter().all(|f| f.ten_bit && !f.yuv444));
    }

    /// Needs a Vulkan driver: opening must either find the decode codecs
    /// or refuse with a reason, never crash.
    #[test]
    #[ignore = "needs a Vulkan driver"]
    fn opening_the_device_succeeds_or_refuses_cleanly() {
        match Device::open(None) {
            Ok(device) => println!("{}: {:?}", device.name, device.codecs),
            Err(why) => println!("refused: {why}"),
        }
    }

    /// An NV12 Vulkan frame of `device`, as the decoders return them.
    unsafe fn vulkan_frame(device: &Device, width: u32, height: u32) -> *mut ff::AVFrame {
        unsafe {
            let mut frames = ff::av_hwframe_ctx_alloc(device.hw);
            let context = &mut *((*frames).data as *mut ff::AVHWFramesContext);
            context.format = ff::AVPixelFormat::AV_PIX_FMT_VULKAN;
            context.sw_format = ff::AVPixelFormat::AV_PIX_FMT_NV12;
            context.width = width as c_int;
            context.height = height as c_int;
            assert_eq!(ff::av_hwframe_ctx_init(frames), 0);
            let frame = ff::av_frame_alloc();
            assert_eq!(ff::av_hwframe_get_buffer(frames, frame, 0), 0);
            ff::av_buffer_unref(&mut frames);
            frame
        }
    }

    /// A slot in ordinary memory: software drivers often cannot export it.
    unsafe fn plain_slot(device: &Arc<Device>, layout: Layout) -> Slot {
        let d = &device.device;
        let info = vk::BufferCreateInfo::default()
            .size(layout.size)
            .usage(vk::BufferUsageFlags::TRANSFER_DST);
        unsafe {
            let buffer = d.create_buffer(&info, None).unwrap();
            let needs = d.get_buffer_memory_requirements(buffer);
            let allocate = vk::MemoryAllocateInfo::default()
                .allocation_size(needs.size)
                .memory_type_index(device.memory_type(needs.memory_type_bits).unwrap());
            let memory = d.allocate_memory(&allocate, None).unwrap();
            d.bind_buffer_memory(buffer, memory, 0).unwrap();
            Slot {
                device: device.clone(),
                buffer,
                memory,
                fd: std::fs::File::open("/dev/null").unwrap().into(),
                layout,
                buffer_id: 0,
            }
        }
    }

    #[test]
    #[ignore = "needs a Vulkan driver"]
    fn dropping_the_copier_waits_only_for_an_unfinished_copy() {
        let device = Arc::new(Device::open(None).unwrap());
        let slot = unsafe { plain_slot(&device, Layout::nv12(256, 128)) };
        let drop_time = |copier: Copier| {
            let started = Instant::now();
            drop(copier);
            started.elapsed()
        };
        let quick = Duration::from_millis(100);
        assert!(drop_time(Copier::new(&device).unwrap()) < quick, "never used");
        unsafe {
            let mut frame = vulkan_frame(&device, 256, 128);
            let mut copier = Copier::new(&device).unwrap();
            copier.copy(frame, &slot).unwrap();
            copier.copy(frame, &slot).unwrap();
            assert!(drop_time(copier) < quick, "every copy finished");

            // A picture whose decoding ends only after the copy's time limit.
            let vkf = (*frame).data[0] as *mut ff::AVVkFrame;
            let semaphore = vk::Semaphore::from_raw((*vkf).sem[0] as u64);
            (*vkf).sem_value[0] += 1;
            let decoded = (*vkf).sem_value[0];
            let mut copier = Copier::new(&device).unwrap();
            copier.copy(frame, &slot).unwrap_err();
            let d = &device.device;
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    std::thread::sleep(Duration::from_millis(300));
                    let signal = vk::SemaphoreSignalInfo::default().semaphore(semaphore).value(decoded);
                    d.signal_semaphore(&signal).unwrap();
                });
                drop(copier);
                let reached = d.get_semaphore_counter_value(semaphore);
                assert_eq!(reached, Ok(decoded + 1), "copy still running");
            });
            ff::av_frame_free(&mut frame);
        }
    }
}
