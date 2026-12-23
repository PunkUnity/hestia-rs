//! 10-bit PyroWave pictures copied to CPU memory, for a window that can't
//! import them (Linux). The SDK's own read-back has 8 bits.
//!
//! The SDK records its decode into a command buffer made here, on its own
//! Vulkan device, which goes on to copy the three images into a buffer the
//! CPU reads. Nothing is shared between devices or APIs.

use std::sync::Arc;

use ash::vk;

use crate::native_picture::{NativePicture, P010Picture, PlanePool};
use crate::pyrowave_dmabuf::{
    Colour, DECODE_TIMEOUT_NS, GpuApi, GpuBuffers, GpuDecode, Handle, SdkDevice, memory_type,
};

const FORMAT: vk::Format = vk::Format::R16_UNORM;

/// One picture's images and the buffer it is copied to.
/// [`ReadBack::destroy`] frees them.
pub(crate) struct ReadBack {
    api: GpuApi,
    /// Keeps the Vulkan loader, and so the function pointers, alive.
    _entry: ash::Entry,
    device: ash::Device,
    /// The `pyrowave_device`.
    sdk: Handle,
    queue: vk::Queue,
    pool: vk::CommandPool,
    commands: vk::CommandBuffer,
    fence: vk::Fence,
    timeout_ns: u64,
    /// Y, U and V, with their sizes.
    planes: [(vk::Image, (u32, u32)); 3],
    /// The planes one after the other, without padding.
    buffer: vk::Buffer,
    /// `buffer`'s memory, first, and the images'.
    memory: Vec<vk::DeviceMemory>,
    mapped: *const u8,
}

impl ReadBack {
    /// Makes everything for pictures of `size`. The error is why this GPU
    /// can't.
    ///
    /// SAFETY: `sdk` holds live handles of one PyroWave device, used by
    /// nothing else during the call.
    pub(crate) unsafe fn new(api: GpuApi, sdk: &SdkDevice<'_>, size: (u32, u32)) -> Result<Self, String> {
        check_support(sdk, size)?;
        let device = unsafe { ash::Device::load(sdk.instance.fp_v1_0(), sdk.device) };
        let chroma = (size.0 / 2, size.1 / 2);
        // A software driver (tests only) compiles its shaders on first use.
        let kind = unsafe { sdk.instance.get_physical_device_properties(sdk.physical) }.device_type;
        let patience = if kind == vk::PhysicalDeviceType::CPU { 60 } else { 1 };
        let mut copies = Self {
            api,
            _entry: sdk.entry.clone(),
            device,
            sdk: sdk.sdk,
            queue: vk::Queue::null(),
            pool: vk::CommandPool::null(),
            commands: vk::CommandBuffer::null(),
            fence: vk::Fence::null(),
            timeout_ns: patience * DECODE_TIMEOUT_NS,
            planes: [size, chroma, chroma].map(|size| (vk::Image::null(), size)),
            buffer: vk::Buffer::null(),
            memory: Vec::with_capacity(4),
            mapped: std::ptr::null(),
        };
        let made = unsafe { copies.create(sdk) };
        if let Err(e) = made {
            // SAFETY: nothing was submitted.
            unsafe { copies.destroy() };
            return Err(e);
        }
        Ok(copies)
    }

    /// SAFETY: as for [`Self::new`]; called once.
    unsafe fn create(&mut self, sdk: &SdkDevice<'_>) -> Result<(), String> {
        let failed = |what: &'static str| move |e: vk::Result| format!("{what} for copied pictures: {e}");
        unsafe {
            let families = sdk.instance.get_physical_device_queue_family_properties(sdk.physical);
            let family = sdk_queue_family(&families).ok_or("the GPU has no queue that draws and computes")?;
            let types = sdk.instance.get_physical_device_memory_properties(sdk.physical);
            let d = &self.device;
            self.queue = d.get_device_queue(family, 0);
            let info = vk::CommandPoolCreateInfo::default().queue_family_index(family);
            self.pool = d.create_command_pool(&info, None).map_err(failed("commands"))?;
            let info = vk::CommandBufferAllocateInfo::default()
                .command_pool(self.pool)
                .level(vk::CommandBufferLevel::PRIMARY)
                .command_buffer_count(1);
            self.commands = d.allocate_command_buffers(&info).map_err(failed("commands"))?[0];
            let info = vk::FenceCreateInfo::default();
            self.fence = d.create_fence(&info, None).map_err(failed("a fence"))?;

            let info = vk::BufferCreateInfo::default()
                .size(self.planes.iter().map(|&(_, size)| plane_bytes(size) as u64).sum())
                .usage(vk::BufferUsageFlags::TRANSFER_DST);
            self.buffer = d.create_buffer(&info, None).map_err(failed("a buffer"))?;
            let needs = d.get_buffer_memory_requirements(self.buffer);
            let kind =
                readable_memory_type(&types, needs.memory_type_bits).ok_or("the GPU has no memory the CPU can read")?;
            let info = vk::MemoryAllocateInfo::default()
                .allocation_size(needs.size)
                .memory_type_index(kind);
            let memory = d.allocate_memory(&info, None).map_err(failed("memory"))?;
            self.memory.push(memory);
            d.bind_buffer_memory(self.buffer, memory, 0).map_err(failed("memory"))?;
            self.mapped = d
                .map_memory(memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())
                .map_err(failed("memory"))?
                .cast_const()
                .cast();

            for (image, size) in &mut self.planes {
                *image = d.create_image(&plane_info(*size), None).map_err(failed("an image"))?;
                let needs = d.get_image_memory_requirements(*image);
                let kind = memory_type(&types, needs.memory_type_bits).ok_or("no memory type for an image")?;
                let info = vk::MemoryAllocateInfo::default()
                    .allocation_size(needs.size)
                    .memory_type_index(kind);
                let memory = d.allocate_memory(&info, None).map_err(failed("memory"))?;
                self.memory.push(memory);
                d.bind_image_memory(*image, memory, 0).map_err(failed("memory"))?;
            }
        }
        Ok(())
    }

    /// Decodes the frame pushed to `decoder`, waits for the GPU and copies
    /// the picture out.
    ///
    /// SAFETY: `decoder` is a live, compute-path decoder on this device, of
    /// this size, used by nothing else during the call.
    pub(crate) unsafe fn decode(&mut self, decoder: Handle, colour: Colour, pool: &Arc<PlanePool>) -> GpuDecode {
        match unsafe { self.record(decoder) } {
            Ok(()) => {}
            Err(why) => return GpuDecode::Unusable(why),
        }
        let d = &self.device;
        let commands = [self.commands];
        let submit = vk::SubmitInfo::default().command_buffers(&commands);
        // The SDK submits only inside its own calls, on this thread.
        if let Err(e) = unsafe { d.queue_submit(self.queue, &[submit], self.fence) } {
            return GpuDecode::Fatal(format!("The GPU did not take a PyroWave picture ({e})"));
        }
        if let Err(e) = unsafe { d.wait_for_fences(&[self.fence], true, self.timeout_ns) } {
            return GpuDecode::Fatal(format!("The GPU did not finish a PyroWave picture ({e})"));
        }
        match unsafe { self.copy_out(colour, pool) } {
            Ok(picture) => GpuDecode::Picture(NativePicture::P010(picture)),
            Err(why) => GpuDecode::Unusable(why),
        }
    }

    /// SAFETY: as for [`Self::decode`]; the last submission has finished.
    unsafe fn record(&self, decoder: Handle) -> Result<(), String> {
        let d = &self.device;
        let failed = |e: vk::Result| format!("recording a PyroWave picture: {e}");
        let whole = vk::ImageSubresourceRange::default()
            .aspect_mask(vk::ImageAspectFlags::COLOR)
            .level_count(1)
            .layer_count(1);
        // The old picture isn't needed.
        let writable = self.planes.map(|(image, _)| {
            vk::ImageMemoryBarrier::default()
                .dst_access_mask(vk::AccessFlags::SHADER_WRITE)
                .old_layout(vk::ImageLayout::UNDEFINED)
                .new_layout(vk::ImageLayout::GENERAL)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(image)
                .subresource_range(whole)
        });
        let decoded = vk::MemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::SHADER_WRITE)
            .dst_access_mask(vk::AccessFlags::TRANSFER_READ);
        let copied = vk::MemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
            .dst_access_mask(vk::AccessFlags::HOST_READ);
        let (top, compute) = (
            vk::PipelineStageFlags::TOP_OF_PIPE,
            vk::PipelineStageFlags::COMPUTE_SHADER,
        );
        let (transfer, host) = (vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::HOST);
        let none = vk::DependencyFlags::empty();
        unsafe {
            d.reset_fences(&[self.fence]).map_err(failed)?;
            d.reset_command_pool(self.pool, vk::CommandPoolResetFlags::empty())
                .map_err(failed)?;
            let begin = vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
            d.begin_command_buffer(self.commands, &begin).map_err(failed)?;
            d.cmd_pipeline_barrier(self.commands, top, compute, none, &[], &[], &writable);
            let views = GpuBuffers::sixteen_bit(self.planes);
            let status = self.api.record_decode(self.sdk, decoder, self.commands, &views);
            if status != 0 {
                return Err(format!("PyroWave could not decode into 16-bit images ({status})"));
            }
            d.cmd_pipeline_barrier(self.commands, compute, transfer, none, &[decoded], &[], &[]);
            let mut offset = 0;
            for (image, size) in self.planes {
                let region = vk::BufferImageCopy::default()
                    .buffer_offset(offset)
                    .image_subresource(
                        vk::ImageSubresourceLayers::default()
                            .aspect_mask(vk::ImageAspectFlags::COLOR)
                            .layer_count(1),
                    )
                    .image_extent(extent(size));
                let general = vk::ImageLayout::GENERAL;
                d.cmd_copy_image_to_buffer(self.commands, image, general, self.buffer, &[region]);
                offset += plane_bytes(size) as u64;
            }
            d.cmd_pipeline_barrier(self.commands, transfer, host, none, &[copied], &[], &[]);
            d.end_command_buffer(self.commands).map_err(failed)
        }
    }

    /// SAFETY: the GPU has finished writing the buffer.
    unsafe fn copy_out(&self, colour: Colour, pool: &Arc<PlanePool>) -> Result<P010Picture, String> {
        let range = vk::MappedMemoryRange::default()
            .memory(self.memory[0])
            .size(vk::WHOLE_SIZE);
        // Needed for memory that isn't coherent, harmless for memory that is.
        unsafe { self.device.invalidate_mapped_memory_ranges(&[range]) }
            .map_err(|e| format!("reading a PyroWave picture: {e}"))?;
        let [luma, chroma, _] = self.planes.map(|(_, size)| plane_bytes(size));
        let bytes = unsafe { std::slice::from_raw_parts(self.mapped, luma + 2 * chroma) };
        let (y, rest) = bytes.split_at(luma);
        let (u, v) = rest.split_at(chroma);
        let (width, height) = self.planes[0].1;
        let strides = self.planes.map(|(_, (width, _))| 2 * width as usize);
        let mut picture = P010Picture::copy_from_split(
            pool,
            [y, u, v],
            strides,
            width as usize,
            height as usize,
            colour.colorimetry,
        )?;
        picture.sdr = colour.sdr;
        picture.hdr_metadata = colour.metadata;
        Ok(picture)
    }

    /// Frees everything.
    ///
    /// SAFETY: the SDK device still lives, and nothing uses it or this
    /// afterwards except to destroy the device.
    pub(crate) unsafe fn destroy(&mut self) {
        let d = &self.device;
        // Null handles, from a failed `create`, are ignored.
        unsafe {
            let _ = d.device_wait_idle();
            d.destroy_command_pool(self.pool, None);
            d.destroy_fence(self.fence, None);
            d.destroy_buffer(self.buffer, None);
            for (image, _) in self.planes {
                d.destroy_image(image, None);
            }
            for memory in self.memory.drain(..) {
                d.free_memory(memory, None);
            }
        }
    }
}

/// The queue family the SDK decodes on, whose first queue it makes: the
/// first that both draws and computes.
fn sdk_queue_family(families: &[vk::QueueFamilyProperties]) -> Option<u32> {
    let needed = vk::QueueFlags::GRAPHICS | vk::QueueFlags::COMPUTE;
    families
        .iter()
        .position(|family| family.queue_count > 0 && family.queue_flags.contains(needed))
        .map(|i| i as u32)
}

/// Memory the CPU reads through its cache; any it can read otherwise.
fn readable_memory_type(memory: &vk::PhysicalDeviceMemoryProperties, allowed: u32) -> Option<u32> {
    let types = memory.memory_types_as_slice();
    let find = |needed| (0..types.len()).find(|&i| allowed & (1 << i) != 0 && types[i].property_flags.contains(needed));
    find(vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_CACHED)
        .or_else(|| find(vk::MemoryPropertyFlags::HOST_VISIBLE))
        .map(|i| i as u32)
}

fn plane_bytes((width, height): (u32, u32)) -> usize {
    2 * width as usize * height as usize
}

fn extent((width, height): (u32, u32)) -> vk::Extent3D {
    vk::Extent3D {
        width,
        height,
        depth: 1,
    }
}

fn plane_info(size: (u32, u32)) -> vk::ImageCreateInfo<'static> {
    vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(FORMAT)
        .extent(extent(size))
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::OPTIMAL)
        .usage(vk::ImageUsageFlags::STORAGE | vk::ImageUsageFlags::TRANSFER_SRC)
}

/// Whether compute shaders can write 16-bit images of this size.
fn check_support(sdk: &SdkDevice<'_>, size: (u32, u32)) -> Result<(), String> {
    let info = plane_info(size);
    let limits = unsafe {
        sdk.instance.get_physical_device_image_format_properties(
            sdk.physical,
            info.format,
            info.image_type,
            info.tiling,
            info.usage,
            info.flags,
        )
    };
    match limits {
        Ok(limits) if limits.max_extent.width >= size.0 && limits.max_extent.height >= size.1 => Ok(()),
        _ => Err("this GPU cannot decode into 16-bit images".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_go_to_memory_the_cpu_reads() {
        use vk::MemoryPropertyFlags as Flags;
        let mut memory = vk::PhysicalDeviceMemoryProperties {
            memory_type_count: 3,
            ..Default::default()
        };
        memory.memory_types[0].property_flags = Flags::DEVICE_LOCAL;
        memory.memory_types[1].property_flags = Flags::DEVICE_LOCAL | Flags::HOST_VISIBLE;
        memory.memory_types[2].property_flags = Flags::HOST_VISIBLE | Flags::HOST_CACHED;
        assert_eq!(readable_memory_type(&memory, 0b111), Some(2));
        assert_eq!(readable_memory_type(&memory, 0b011), Some(1));
        assert_eq!(readable_memory_type(&memory, 0b001), None);
    }

    #[test]
    fn copies_run_on_the_queue_the_sdk_decodes_on() {
        use vk::QueueFlags as Flags;
        let family = |queue_flags| vk::QueueFamilyProperties {
            queue_flags,
            queue_count: 1,
            ..Default::default()
        };
        let (transfer, compute) = (family(Flags::TRANSFER), family(Flags::COMPUTE));
        let graphics = family(Flags::GRAPHICS | Flags::COMPUTE | Flags::TRANSFER);
        assert_eq!(sdk_queue_family(&[transfer, compute, graphics, graphics]), Some(2));
        assert_eq!(sdk_queue_family(&[transfer, compute]), None);
    }
}
