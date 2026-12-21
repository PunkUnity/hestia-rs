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
//! The copy is waited for on the decoder thread before the picture is handed
//! over, so the renderer never samples a buffer the GPU is still writing.
//! NVIDIA's EGL ignores implicit DMA-BUF fences, so this keeps every driver
//! correct; a later change can pass the fence to EGL instead.

use std::collections::VecDeque;
use std::ffi::{CStr, CString, c_int};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use ash::vk::{self, Handle};
use hestia_ffmpeg_sys as ff;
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

/// Opens FFmpeg's Vulkan device on the renderer's GPU and offers the codecs
/// it decodes. `None` (with the reason logged) when there is no renderer to
/// take DMA-BUFs, no Vulkan driver, or no Vulkan Video decode.
pub fn probe(colorimetry: Colorimetry, output: Option<Arc<GpuOutput>>) -> Option<DecoderChoice> {
    let output = output?;
    match Device::open(output.render_node().as_deref()) {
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
            Some((
                Box::new(VulkanDecoder::new(Arc::new(device), colorimetry, output)),
                formats,
            ))
        }
        Err(e) => {
            info!("Vulkan Video unavailable: {e}");
            None
        }
    }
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
    name: String,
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
            Some(node) => device_index(&entry, node)?,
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
        let codecs = [
            (DECODE_H264, VideoCodec::H264),
            (DECODE_H265, VideoCodec::Hevc),
            (DECODE_AV1, VideoCodec::Av1),
        ]
        .into_iter()
        .filter(|(bit, _)| decode & bit != 0)
        .map(|(_, codec)| codec)
        .collect();
        Ok(Self {
            hw,
            device,
            memory_fd,
            memory,
            family,
            queue,
            codecs,
            name,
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

/// The index, in the loader's order, of the physical device whose DRM
/// render node is `node`; `None` when no device says.
fn device_index(entry: &ash::Entry, node: &Path) -> Result<Option<usize>, String> {
    let rdev = std::fs::metadata(node)
        .map_err(|e| format!("{}: {e}", node.display()))?
        .rdev();
    let (major, minor) = dev_major_minor(rdev);
    let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_3);
    let instance = unsafe { entry.create_instance(&vk::InstanceCreateInfo::default().application_info(&app), None) }
        .map_err(|e| format!("Vulkan instance: {e}"))?;
    let found = (|| {
        let devices = unsafe { instance.enumerate_physical_devices() }.ok()?;
        devices.iter().position(|&physical| {
            let has_drm = unsafe { instance.enumerate_device_extension_properties(physical) }
                .unwrap_or_default()
                .iter()
                .any(|e| e.extension_name_as_c_str() == Ok(ash::ext::physical_device_drm::NAME));
            if !has_drm {
                return false;
            }
            let mut drm = vk::PhysicalDeviceDrmPropertiesEXT::default();
            let mut properties = vk::PhysicalDeviceProperties2::default().push_next(&mut drm);
            unsafe { instance.get_physical_device_properties2(physical, &mut properties) };
            drm.has_render == vk::TRUE && drm.render_major as u64 == major && drm.render_minor as u64 == minor
        })
    })();
    unsafe { instance.destroy_instance(None) };
    Ok(found)
}

/// glibc's `gnu_dev_major` / `gnu_dev_minor`.
fn dev_major_minor(rdev: u64) -> (u64, u64) {
    let major = ((rdev >> 8) & 0xfff) | ((rdev >> 32) & !0xfff);
    let minor = (rdev & 0xff) | ((rdev >> 12) & !0xff);
    (major, minor)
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

/// NV12 layout of an output buffer: luma rows, then interleaved chroma rows,
/// both `pitch` bytes apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Layout {
    width: u32,
    height: u32,
    pitch: u32,
    chroma_offset: u64,
    size: u64,
}

impl Layout {
    fn nv12(width: u32, height: u32) -> Self {
        let width = width.next_multiple_of(2);
        let height = height.next_multiple_of(2);
        let pitch = width.next_multiple_of(PITCH_ALIGN);
        let chroma_offset = u64::from(pitch) * u64::from(height);
        Self {
            width,
            height,
            pitch,
            chroma_offset,
            size: chroma_offset + u64::from(pitch) * u64::from(height / 2),
        }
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
        DmabufPicture::new(
            self.clone(),
            vec![plane(0), plane(self.layout.chroma_offset)],
            (self.layout.pitch, self.layout.height),
            (width, height),
            colorimetry,
            self.buffer_id,
        )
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

    /// Copies the decoded NV12 image of `frame` into `slot` and waits for
    /// the copy, keeping FFmpeg's view of the image (layout, access,
    /// timeline value) up to date.
    ///
    /// # Safety
    /// `frame` must be a decoded `AV_PIX_FMT_VULKAN` frame from this device.
    unsafe fn copy(&self, frame: *const ff::AVFrame, slot: &Slot) -> Result<(), String> {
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
        let waited = unsafe { d.wait_for_fences(&[self.fence], true, 1_000_000_000) };
        unsafe { d.reset_fences(&[self.fence]) }.map_err(|e| format!("fence reset: {e}"))?;
        waited.map_err(|e| format!("waiting for the picture copy: {e}"))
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
            let regions = [
                region(vk::ImageAspectFlags::PLANE_0, 0, 1, (layout.width, layout.height)),
                region(
                    vk::ImageAspectFlags::PLANE_1,
                    layout.chroma_offset,
                    2,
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
            let _ = d.wait_for_fences(&[self.fence], true, 1_000_000_000);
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

fn colorimetry_of(frame: &ff::AVFrame, fallback: Colorimetry) -> Colorimetry {
    use ff::AVColorSpace::*;
    let full = frame.color_range == ff::AVColorRange::AVCOL_RANGE_JPEG;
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
        }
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
        let (width, height) = (frame.width as u32, frame.height as u32);
        let layout = Layout::nv12(width, height);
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
        let copier = self.copier.as_ref().ok_or("not configured")?;
        unsafe { copier.copy(frame, &slot) }.map_err(|e| self.fail(e))?;
        let colorimetry = colorimetry_of(frame, self.colorimetry);
        out.width = width;
        out.height = height;
        out.buffer = FrameBuffer::Native(NativePicture::Dmabuf(slot.picture((width, height), colorimetry)));
        Ok(true)
    }
}

impl FrameDecoder for VulkanDecoder {
    fn name(&self) -> &'static str {
        NAME
    }

    fn supports(&self, format: VideoFormat) -> bool {
        !format.ten_bit && !format.yuv444 && self.device.codecs.contains(&format.codec)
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
    use super::*;

    #[test]
    fn nv12_layout_keeps_rows_aligned_and_chroma_after_luma() {
        let layout = Layout::nv12(1920, 1080);
        assert_eq!(layout.pitch, 2048);
        assert_eq!(layout.chroma_offset, 2048 * 1080);
        assert_eq!(layout.size, 2048 * 1080 + 2048 * 540);
        let odd = Layout::nv12(1365, 767);
        assert_eq!((odd.width, odd.height), (1366, 768));
        assert_eq!(odd.pitch % PITCH_ALIGN, 0);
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

    #[test]
    fn render_node_numbers_split_like_glibc() {
        // makedev(226, 128) for /dev/dri/renderD128.
        let rdev = (226u64 << 8) | 128;
        assert_eq!(dev_major_minor(rdev), (226, 128));
    }
}
