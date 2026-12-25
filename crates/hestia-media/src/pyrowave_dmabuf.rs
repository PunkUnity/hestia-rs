//! PyroWave's GPU output on Linux: a ring of pictures in linear DMA-BUFs
//! (one image each for Y, U and V) that the window's renderer imports, so
//! pixels never pass through CPU memory.
//!
//! The SDK can import images but not export them. Each plane is therefore
//! made and exported here, on the SDK's own Vulkan device, and imported back
//! into the SDK; the exporting image goes at once, and the memory lives on
//! in the SDK's import and in the descriptor the renderer uses. Only the
//! decoder's thread touches SDK or Vulkan objects: a picture on screen holds
//! descriptors and nothing else, so it may outlive the decoder.

use std::ffi::{c_int, c_void};
use std::os::fd::{AsRawFd as _, FromRawFd as _, IntoRawFd as _, OwnedFd};
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use ash::vk;
use hestia_stream::sink::HdrStaticMetadata;
use libloading::Library;

use crate::color::Colorimetry;
use crate::native_picture::{DmabufPicture, DmabufPlane, NativePicture};
use crate::vk_gpu::RenderDevice;

pub(crate) type Handle = *mut c_void;

/// Pictures in the ring. The renderer holds at most three (the newest, an
/// earlier one that Balanced or Smoothest pacing keeps, and one the GPU
/// still reads); one more is being decoded into.
const RING: usize = 4;
/// How long a decode may take before the GPU counts as stuck.
pub(crate) const DECODE_TIMEOUT_NS: u64 = 1_000_000_000;
const DRM_FORMAT_MOD_LINEAR: u64 = 0;
const DMA_BUF: vk::ExternalMemoryHandleTypeFlags = vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT;
/// Buffer ids apart from VA-API's (from 1) and Vulkan Video's (from 1 << 56).
static NEXT_BUFFER_ID: AtomicU64 = AtomicU64::new(1 << 57);

/// `pyrowave_image_view`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ImageView {
    image: vk::Image,
    width: u32,
    height: u32,
    image_format: vk::Format,
    view_format: vk::Format,
    mip_level: u32,
    layer: u32,
    aspect: vk::ImageAspectFlags,
    swizzle: vk::ComponentSwizzle,
    layout: vk::ImageLayout,
}

/// `pyrowave_gpu_buffers`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct GpuBuffers {
    planes: [ImageView; 3],
}

impl GpuBuffers {
    /// Whole `R16_UNORM` images in the general layout: Y, U, V.
    pub(crate) fn sixteen_bit(images: [(vk::Image, (u32, u32)); 3]) -> Self {
        Self {
            planes: images.map(|(image, (width, height))| ImageView {
                image,
                width,
                height,
                image_format: vk::Format::R16_UNORM,
                view_format: vk::Format::R16_UNORM,
                mip_level: 0,
                layer: 0,
                aspect: vk::ImageAspectFlags::COLOR,
                swizzle: vk::ComponentSwizzle::IDENTITY,
                layout: vk::ImageLayout::GENERAL,
            }),
        }
    }
}

/// `pyrowave_image_create_info`.
#[repr(C)]
struct ImageInfo<'a> {
    device: Handle,
    external_handle: usize,
    handle_type: vk::ExternalMemoryHandleTypeFlags,
    image_create_info: *const vk::ImageCreateInfo<'a>,
}

/// `pyrowave_gpu_external_reference`.
#[repr(C)]
#[derive(Clone, Copy)]
struct ExternalReference {
    image: Handle,
    queue_family_index: u32,
}

/// `pyrowave_gpu_sync_operation`, with its `pyrowave_sync_point`.
#[repr(C)]
struct SyncOperation {
    images: *const ExternalReference,
    num_images: usize,
    semaphore: vk::Semaphore,
    value: u64,
}

// The sizes of the C structs on a 64-bit system.
#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(size_of::<ImageView>() == 48);
    assert!(size_of::<GpuBuffers>() == 144);
    assert!(size_of::<ImageInfo<'_>>() == 32);
    assert!(size_of::<ExternalReference>() == 16);
    assert!(size_of::<SyncOperation>() == 32);
};

/// The SDK's entry points for GPU output.
#[derive(Clone, Copy)]
pub(crate) struct GpuApi {
    create_by_compat: unsafe extern "C" fn(
        u32,
        u32,
        *const [u8; vk::UUID_SIZE],
        *const [u8; vk::UUID_SIZE],
        *const [u8; vk::LUID_SIZE],
        *mut Handle,
    ) -> c_int,
    image_create: unsafe extern "C" fn(*const ImageInfo<'_>, *mut Handle) -> c_int,
    image_view: unsafe extern "C" fn(Handle, vk::ImageAspectFlags, vk::ImageUsageFlags, *mut ImageView) -> c_int,
    image_destroy: unsafe extern "C" fn(Handle),
    set_command_buffer: unsafe extern "C" fn(Handle, vk::CommandBuffer),
    decode: unsafe extern "C" fn(Handle, *const SyncOperation, *const SyncOperation, *const GpuBuffers) -> c_int,
}

impl GpuApi {
    /// SAFETY: `library` is a PyroWave 0.5 runtime that outlives the result.
    pub(crate) unsafe fn load(library: &Library) -> Result<Self, String> {
        macro_rules! symbol {
            ($name:literal) => {
                *unsafe { library.get(concat!("pyrowave_", $name, "\0").as_bytes()) }.map_err(|e| e.to_string())?
            };
        }
        Ok(Self {
            create_by_compat: symbol!("create_device_by_compat"),
            image_create: symbol!("image_create"),
            image_view: symbol!("image_get_image_view"),
            image_destroy: symbol!("image_destroy"),
            set_command_buffer: symbol!("device_set_command_buffer"),
            decode: symbol!("decoder_decode_gpu_buffer"),
        })
    }

    /// Opens the SDK's device on `gpu`; null when it can't.
    pub(crate) fn open_device(&self, gpu: &RenderDevice) -> Handle {
        let mut device = ptr::null_mut();
        // SAFETY: the UUIDs outlive the call; `device` is only set on success.
        let status =
            unsafe { (self.create_by_compat)(0, 0, &gpu.device_uuid, &gpu.driver_uuid, ptr::null(), &mut device) };
        if status == 0 { device } else { ptr::null_mut() }
    }

    /// Records the decode of the frame pushed to `decoder` into `commands`,
    /// for the caller to submit. The result is the SDK's status.
    ///
    /// SAFETY: `decoder` is a live, compute-path decoder on the device `sdk`,
    /// of the size of `views`, used by nothing else during the call.
    /// `commands` is being recorded, for a queue that computes, and has made
    /// the images writable by compute shaders.
    pub(crate) unsafe fn record_decode(
        &self,
        sdk: Handle,
        decoder: Handle,
        commands: vk::CommandBuffer,
        views: &GpuBuffers,
    ) -> c_int {
        unsafe {
            (self.set_command_buffer)(sdk, commands);
            let status = (self.decode)(decoder, ptr::null(), ptr::null(), views);
            (self.set_command_buffer)(sdk, vk::CommandBuffer::null());
            status
        }
    }
}

/// What a picture on screen keeps alive.
struct SlotFds {
    fds: [OwnedFd; 3],
    /// Offset and pitch of each plane, as the driver laid it out.
    layout: [(u32, u32); 3],
    buffer_id: u64,
}

struct Slot {
    images: [Handle; 3],
    views: GpuBuffers,
    shared: Arc<SlotFds>,
}

/// How a decode into the ring went.
pub(crate) enum GpuDecode {
    Picture(NativePicture),
    /// Every slot is still on screen: this picture is skipped.
    Busy,
    /// Nothing reached the GPU: the frame can still be decoded another way.
    Unusable(String),
    /// The GPU didn't finish. The slot, and the SDK, can't be used again.
    Fatal(String),
}

/// How to show a picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Colour {
    pub(crate) colorimetry: Colorimetry,
    /// 10-bit video that isn't PQ.
    pub(crate) sdr: bool,
    pub(crate) metadata: Option<HdrStaticMetadata>,
}

/// The ring, on the SDK's device. [`Ring::destroy`] frees it.
pub(crate) struct Ring {
    api: GpuApi,
    /// Keeps the Vulkan loader, and so the function pointers, alive.
    _entry: ash::Entry,
    device: ash::Device,
    /// Timeline: the value of the last decode that finished.
    semaphore: vk::Semaphore,
    value: u64,
    slots: Vec<Slot>,
    size: (u32, u32),
    format: vk::Format,
}

/// The SDK device's own Vulkan handles.
pub(crate) struct SdkDevice<'a> {
    pub(crate) entry: &'a ash::Entry,
    pub(crate) instance: &'a ash::Instance,
    pub(crate) physical: vk::PhysicalDevice,
    pub(crate) device: vk::Device,
    /// The `pyrowave_device`.
    pub(crate) sdk: Handle,
}

impl Ring {
    /// Checks that the GPU can decode into shared images and makes them all.
    /// The error is why it can't. `format` is `R8_UNORM`, or `R16_UNORM` for
    /// 10-bit video.
    ///
    /// SAFETY: `sdk` holds live handles of one PyroWave device, used by
    /// nothing else during the call.
    pub(crate) unsafe fn new(
        api: GpuApi,
        sdk: &SdkDevice<'_>,
        size: (u32, u32),
        format: vk::Format,
    ) -> Result<Self, String> {
        check_support(sdk, size, format)?;
        let device = unsafe { ash::Device::load(sdk.instance.fp_v1_0(), sdk.device) };
        let mut timeline = vk::SemaphoreTypeCreateInfo::default().semaphore_type(vk::SemaphoreType::TIMELINE);
        let info = vk::SemaphoreCreateInfo::default().push_next(&mut timeline);
        let semaphore = unsafe { device.create_semaphore(&info, None) }.map_err(|e| format!("semaphore: {e}"))?;
        let mut ring = Self {
            api,
            _entry: sdk.entry.clone(),
            device,
            semaphore,
            value: 0,
            slots: Vec::with_capacity(RING),
            size,
            format,
        };
        for _ in 0..RING {
            match ring.new_slot(sdk) {
                Ok(slot) => ring.slots.push(slot),
                Err(e) => {
                    unsafe { ring.destroy() };
                    return Err(e);
                }
            }
        }
        Ok(ring)
    }

    fn new_slot(&self, sdk: &SdkDevice<'_>) -> Result<Slot, String> {
        let (w, h) = self.size;
        let mut images = [ptr::null_mut(); 3];
        let mut views = GpuBuffers::default();
        let made: Result<Vec<_>, String> = [(w, h), (w / 2, h / 2), (w / 2, h / 2)]
            .into_iter()
            .enumerate()
            .map(|(i, size)| {
                let (fd, layout) = self.export_plane(sdk, size)?;
                images[i] = self.import_plane(sdk, size, &fd, layout)?;
                // Single-component images: the aspect says nothing but must
                // name a plane. SAFETY: a live image of this SDK.
                let status = unsafe {
                    (self.api.image_view)(
                        images[i],
                        vk::ImageAspectFlags::PLANE_0,
                        vk::ImageUsageFlags::STORAGE,
                        &mut views.planes[i],
                    )
                };
                if status != 0 {
                    return Err(format!("PyroWave refused to write its shared image ({status})"));
                }
                Ok((fd, layout))
            })
            .collect();
        let shared = made.and_then(|planes| {
            let planes: [_; 3] = planes.try_into().map_err(|_| "a picture has three planes".to_owned())?;
            let layout = [planes[0].1, planes[1].1, planes[2].1];
            Ok(Arc::new(SlotFds {
                fds: planes.map(|(fd, _)| fd),
                layout,
                buffer_id: NEXT_BUFFER_ID.fetch_add(1, Ordering::Relaxed),
            }))
        });
        match shared {
            Ok(shared) => Ok(Slot { images, views, shared }),
            Err(e) => {
                for image in images.into_iter().filter(|i| !i.is_null()) {
                    // SAFETY: made above, never used by the GPU.
                    unsafe { (self.api.image_destroy)(image) };
                }
                Err(e)
            }
        }
    }

    /// Makes the memory of one plane: its DMA-BUF, offset and pitch.
    fn export_plane(&self, sdk: &SdkDevice<'_>, size: (u32, u32)) -> Result<(OwnedFd, (u32, u32)), String> {
        let d = &self.device;
        let linear = [DRM_FORMAT_MOD_LINEAR];
        let mut modifiers = vk::ImageDrmFormatModifierListCreateInfoEXT::default().drm_format_modifiers(&linear);
        let mut external = vk::ExternalMemoryImageCreateInfo::default().handle_types(DMA_BUF);
        let info = plane_info(size, self.format)
            .push_next(&mut external)
            .push_next(&mut modifiers);
        let image = unsafe { d.create_image(&info, None) }.map_err(|e| format!("shared image: {e}"))?;
        let requirements = unsafe { d.get_image_memory_requirements(image) };
        let memory = unsafe { sdk.instance.get_physical_device_memory_properties(sdk.physical) };
        let exported = memory_type(&memory, requirements.memory_type_bits)
            .ok_or_else(|| "no memory type for a shared image".to_owned())
            .and_then(|memory_type| {
                let mut export = vk::ExportMemoryAllocateInfo::default().handle_types(DMA_BUF);
                let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
                let allocate = vk::MemoryAllocateInfo::default()
                    .allocation_size(requirements.size)
                    .memory_type_index(memory_type)
                    .push_next(&mut export)
                    .push_next(&mut dedicated);
                let memory =
                    unsafe { d.allocate_memory(&allocate, None) }.map_err(|e| format!("shared memory: {e}"))?;
                let fd = unsafe { d.bind_image_memory(image, memory, 0) }.and_then(|()| {
                    let info = vk::MemoryGetFdInfoKHR::default().memory(memory).handle_type(DMA_BUF);
                    let memory_fd = ash::khr::external_memory_fd::Device::new(sdk.instance, d);
                    unsafe { memory_fd.get_memory_fd(&info) }
                });
                let layout = fd.is_ok().then(|| {
                    let plane = vk::ImageSubresource::default().aspect_mask(vk::ImageAspectFlags::MEMORY_PLANE_0_EXT);
                    unsafe { d.get_image_subresource_layout(image, plane) }
                });
                // The descriptor keeps the pages. SAFETY: never submitted.
                unsafe { d.free_memory(memory, None) };
                // SAFETY: vkGetMemoryFdKHR hands us a new descriptor.
                let fd = fd
                    .map(|fd| unsafe { OwnedFd::from_raw_fd(fd) })
                    .map_err(|e| format!("exporting a shared image: {e}"))?;
                let layout = layout.unwrap_or_default();
                match (u32::try_from(layout.offset), u32::try_from(layout.row_pitch)) {
                    (Ok(offset), Ok(pitch)) => Ok((fd, (offset, pitch))),
                    _ => Err("a shared image too large to describe".into()),
                }
            });
        unsafe { d.destroy_image(image, None) };
        exported
    }

    /// Gives the SDK its own image over the same memory.
    fn import_plane(
        &self,
        sdk: &SdkDevice<'_>,
        size: (u32, u32),
        fd: &OwnedFd,
        (offset, pitch): (u32, u32),
    ) -> Result<Handle, String> {
        let duplicate = fd
            .try_clone()
            .map_err(|e| format!("a shared image's descriptor: {e}"))?;
        let plane = [vk::SubresourceLayout::default()
            .offset(offset.into())
            .row_pitch(pitch.into())];
        // The SDK adds the external memory part itself.
        let mut modifier = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
            .drm_format_modifier(DRM_FORMAT_MOD_LINEAR)
            .plane_layouts(&plane);
        let create = plane_info(size, self.format).push_next(&mut modifier);
        let info = ImageInfo {
            device: sdk.sdk,
            // The SDK owns it from here. If the import fails it may or may
            // not have been closed: a leak is safer than closing it twice.
            external_handle: duplicate.into_raw_fd() as usize,
            handle_type: DMA_BUF,
            image_create_info: &create,
        };
        let mut image = ptr::null_mut();
        // SAFETY: everything `info` points at outlives the call.
        match unsafe { (self.api.image_create)(&info, &mut image) } {
            0 => Ok(image),
            status => Err(format!("PyroWave could not import a shared image ({status})")),
        }
    }

    /// Decodes the frame pushed to `decoder` into a free slot and waits for
    /// the GPU.
    ///
    /// SAFETY: `decoder` is a live, compute-path decoder on this ring's
    /// device, of its size, used by nothing else during the call.
    pub(crate) unsafe fn decode(&mut self, decoder: Handle, colour: Colour) -> GpuDecode {
        let Some(slot) = free_slot(&mut self.slots, |slot| &mut slot.shared) else {
            return GpuDecode::Busy;
        };
        let references = |queue_family_index| {
            slot.images.map(|image| ExternalReference {
                image,
                queue_family_index,
            })
        };
        // The old picture isn't needed, so there is nothing to take over
        // from the renderer: it has finished reading (its fence was waited
        // on before it let go of the slot).
        let before = references(vk::QUEUE_FAMILY_IGNORED);
        let after = references(vk::QUEUE_FAMILY_EXTERNAL);
        let acquire = SyncOperation {
            images: before.as_ptr(),
            num_images: before.len(),
            semaphore: vk::Semaphore::null(),
            value: 0,
        };
        let release = SyncOperation {
            images: after.as_ptr(),
            num_images: after.len(),
            semaphore: self.semaphore,
            value: self.value + 1,
        };
        let status = unsafe { (self.api.decode)(decoder, &acquire, &release, &slot.views) };
        if status != 0 {
            return GpuDecode::Unusable(format!("PyroWave could not decode into a shared image ({status})"));
        }
        self.value += 1;
        let (semaphores, values) = ([self.semaphore], [self.value]);
        let wait = vk::SemaphoreWaitInfo::default().semaphores(&semaphores).values(&values);
        // This also catches a failed submission, which the SDK doesn't report.
        if let Err(e) = unsafe { self.device.wait_semaphores(&wait, DECODE_TIMEOUT_NS) } {
            return GpuDecode::Fatal(format!("The GPU did not finish a PyroWave picture ({e})"));
        }
        let shared = &slot.shared;
        let planes = shared
            .fds
            .iter()
            .zip(shared.layout)
            .map(|(fd, (offset, pitch))| DmabufPlane {
                fd: fd.as_raw_fd(),
                offset,
                pitch,
                modifier: DRM_FORMAT_MOD_LINEAR,
            })
            .collect();
        let mut picture = DmabufPicture::new(
            shared.clone(),
            planes,
            self.size,
            self.size,
            colour.colorimetry,
            shared.buffer_id,
        );
        picture.ten_bit = self.format == vk::Format::R16_UNORM;
        picture.sdr = colour.sdr;
        picture.hdr_metadata = colour.metadata;
        GpuDecode::Picture(NativePicture::Dmabuf(picture))
    }

    /// Frees the SDK's images and the semaphore. Pictures still on screen
    /// keep their memory.
    ///
    /// SAFETY: the SDK device still lives, and nothing uses it or the ring
    /// afterwards except to destroy the device.
    pub(crate) unsafe fn destroy(&mut self) {
        unsafe {
            for image in self.slots.drain(..).flat_map(|slot| slot.images) {
                (self.api.image_destroy)(image);
            }
            // Only the decode's own signal could still use it.
            let _ = self.device.device_wait_idle();
            self.device.destroy_semaphore(self.semaphore, None);
        }
    }
}

/// The first slot no picture holds. `Arc::get_mut` rather than a count: it
/// also orders this thread after the renderer's last use.
fn free_slot<S, T>(slots: &mut [S], shared: impl Fn(&mut S) -> &mut Arc<T>) -> Option<&mut S> {
    let free = slots.iter_mut().position(|slot| Arc::get_mut(shared(slot)).is_some())?;
    slots.get_mut(free)
}

/// One plane's image, the same for making and importing it.
fn plane_info((width, height): (u32, u32), format: vk::Format) -> vk::ImageCreateInfo<'static> {
    vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(format)
        .extent(vk::Extent3D {
            width,
            height,
            depth: 1,
        })
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
        .usage(vk::ImageUsageFlags::STORAGE)
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
}

/// GPU memory when the image can live there, any memory it can otherwise.
pub(crate) fn memory_type(memory: &vk::PhysicalDeviceMemoryProperties, allowed: u32) -> Option<u32> {
    let types = memory.memory_types_as_slice();
    let usable = |i: &usize| allowed & (1 << i) != 0;
    (0..types.len())
        .filter(usable)
        .find(|&i| types[i].property_flags.contains(vk::MemoryPropertyFlags::DEVICE_LOCAL))
        .or_else(|| (0..types.len()).find(usable))
        .map(|i| i as u32)
}

/// Whether the GPU's compute shaders can write linear images of `format`
/// that can be exported and imported as DMA-BUFs.
fn check_support(sdk: &SdkDevice<'_>, size: (u32, u32), format: vk::Format) -> Result<(), String> {
    let (instance, physical) = (sdk.instance, sdk.physical);
    let found = unsafe { instance.enumerate_device_extension_properties(physical) }.unwrap_or_default();
    // The SDK enables each of these when the driver has it, and the memory
    // ones only together with the semaphore one.
    for needed in [
        ash::khr::external_memory_fd::NAME,
        ash::khr::external_semaphore_fd::NAME,
        ash::ext::external_memory_dma_buf::NAME,
        ash::ext::image_drm_format_modifier::NAME,
    ] {
        if !found.iter().any(|e| e.extension_name_as_c_str() == Ok(needed)) {
            return Err(format!("the Vulkan driver has no {}", needed.to_string_lossy()));
        }
    }
    let name = if format == vk::Format::R16_UNORM { "R16" } else { "R8" };
    let unsupported = || format!("this GPU cannot write linear {name} DMA-BUF images");

    let mut list = vk::DrmFormatModifierPropertiesList2EXT::default();
    let mut properties = vk::FormatProperties2::default().push_next(&mut list);
    unsafe { instance.get_physical_device_format_properties2(physical, format, &mut properties) };
    let mut modifiers = vec![vk::DrmFormatModifierProperties2EXT::default(); list.drm_format_modifier_count as usize];
    let mut list = vk::DrmFormatModifierPropertiesList2EXT::default().drm_format_modifier_properties(&mut modifiers);
    let mut properties = vk::FormatProperties2::default().push_next(&mut list);
    unsafe { instance.get_physical_device_format_properties2(physical, format, &mut properties) };
    // The SDK's shader names no format for its output image.
    let needed = vk::FormatFeatureFlags2::STORAGE_IMAGE | vk::FormatFeatureFlags2::STORAGE_WRITE_WITHOUT_FORMAT;
    if !modifiers.iter().any(|m| {
        m.drm_format_modifier == DRM_FORMAT_MOD_LINEAR
            && m.drm_format_modifier_plane_count == 1
            && m.drm_format_modifier_tiling_features.contains(needed)
    }) {
        return Err(unsupported());
    }

    let mut modifier = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
        .drm_format_modifier(DRM_FORMAT_MOD_LINEAR)
        .sharing_mode(vk::SharingMode::EXCLUSIVE);
    let mut external = vk::PhysicalDeviceExternalImageFormatInfo::default().handle_type(DMA_BUF);
    let info = vk::PhysicalDeviceImageFormatInfo2::default()
        .format(format)
        .ty(vk::ImageType::TYPE_2D)
        .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
        .usage(vk::ImageUsageFlags::STORAGE)
        .push_next(&mut modifier)
        .push_next(&mut external);
    let mut sharing = vk::ExternalImageFormatProperties::default();
    let mut limits = vk::ImageFormatProperties2::default().push_next(&mut sharing);
    unsafe { instance.get_physical_device_image_format_properties2(physical, &info, &mut limits) }
        .map_err(|_| unsupported())?;
    let extent = limits.image_format_properties.max_extent;
    let both = vk::ExternalMemoryFeatureFlags::EXPORTABLE | vk::ExternalMemoryFeatureFlags::IMPORTABLE;
    if extent.width < size.0
        || extent.height < size.1
        || !sharing
            .external_memory_properties
            .external_memory_features
            .contains(both)
    {
        return Err(unsupported());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slot_is_free_once_no_picture_holds_it() {
        let mut slots = [Arc::new(0), Arc::new(1)];
        let first = free_slot(&mut slots, |s| s).unwrap().clone();
        assert_eq!(*first, 0);
        let second = free_slot(&mut slots, |s| s).unwrap().clone();
        assert_eq!(*second, 1);
        assert!(free_slot(&mut slots, |s| s).is_none());
        drop(first);
        assert_eq!(**free_slot(&mut slots, |s| s).unwrap(), 0);
    }

    #[test]
    fn shared_images_prefer_gpu_memory() {
        let mut memory = vk::PhysicalDeviceMemoryProperties {
            memory_type_count: 3,
            ..Default::default()
        };
        memory.memory_types[1].property_flags = vk::MemoryPropertyFlags::DEVICE_LOCAL;
        assert_eq!(memory_type(&memory, 0b111), Some(1));
        assert_eq!(memory_type(&memory, 0b101), Some(0));
        assert_eq!(memory_type(&memory, 0), None);
    }

    #[test]
    fn ten_bit_planes_are_16_bit_storage_images() {
        let info = plane_info((960, 540), vk::Format::R16_UNORM);
        assert!(info.format == vk::Format::R16_UNORM);
        assert_eq!((info.extent.width, info.extent.height), (960, 540));
        assert!(info.usage == vk::ImageUsageFlags::STORAGE);
        assert!(info.tiling == vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT);
    }
}
