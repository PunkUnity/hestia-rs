//! Read-only Linux Vulkan Video capability probe for SDR and HDR decode profiles.
//! Run from the Hestia workspace with:
//! cargo run -p hestia-media --no-default-features --example vulkan_video_probe

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("This probe is for Linux.");
}

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    match linux::probe() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Vulkan probe unavailable: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::{error::Error, ffi::CStr};

    use ash::{Entry, Instance, ext, khr, vk};

    pub fn probe() -> Result<(), Box<dyn Error>> {
        // The loader is used only for enumeration and physical-device queries.
        let entry = unsafe { Entry::load() }?;
        if unsafe { entry.try_enumerate_instance_version() }?.unwrap_or(vk::API_VERSION_1_0) < vk::API_VERSION_1_3 {
            return Err("Vulkan 1.3 is required by this probe".into());
        }
        let app = vk::ApplicationInfo::default()
            .application_name(c"hestia-vulkan-video-probe")
            .api_version(vk::API_VERSION_1_3);
        let create = vk::InstanceCreateInfo::default().application_info(&app);
        let instance = unsafe { entry.create_instance(&create, None) }?;
        let result = probe_devices(&entry, &instance);
        // There are no logical devices or other live Vulkan objects.
        unsafe { instance.destroy_instance(None) };
        result
    }

    fn probe_devices(entry: &Entry, instance: &Instance) -> Result<(), Box<dyn Error>> {
        let devices = unsafe { instance.enumerate_physical_devices() }?;
        if devices.is_empty() {
            return Err("no Vulkan physical devices found".into());
        }

        let video = khr::video_queue::Instance::new(entry, instance);
        println!("Vulkan Video decode, 4:2:0, 3840×2160");
        println!("Capability queries only. Decode, presentation and interop are untested.");
        for device in devices {
            if let Err(error) = probe_device(instance, &video, device) {
                println!("  query failed: {error}");
            }
        }
        Ok(())
    }

    fn probe_device(
        instance: &Instance,
        video: &khr::video_queue::Instance,
        device: vk::PhysicalDevice,
    ) -> Result<(), vk::Result> {
        let props = unsafe { instance.get_physical_device_properties(device) };
        let name = unsafe { CStr::from_ptr(props.device_name.as_ptr()) }.to_string_lossy();
        println!(
            "\n{name} (PCI vendor {:04x}, device {:04x})",
            props.vendor_id, props.device_id
        );
        if props.api_version < vk::API_VERSION_1_3 {
            println!("  Vulkan 1.3 unavailable");
            return Ok(());
        }

        let mut driver = vk::PhysicalDeviceDriverProperties::default();
        let mut properties = vk::PhysicalDeviceProperties2::default().push_next(&mut driver);
        unsafe { instance.get_physical_device_properties2(device, &mut properties) };
        let driver_info = unsafe { CStr::from_ptr(driver.driver_info.as_ptr()) }.to_string_lossy();
        println!("  driver {driver_info}");

        let extensions = unsafe { instance.enumerate_device_extension_properties(device) }?;
        let has_extension = |name| {
            extensions.iter().any(|extension| {
                let available = unsafe { CStr::from_ptr(extension.extension_name.as_ptr()) };
                available == name
            })
        };
        for name in [khr::video_queue::NAME, khr::video_decode_queue::NAME] {
            if !has_extension(name) {
                println!("  missing {}", name.to_string_lossy());
                return Ok(());
            }
        }

        let dma_buf_export = [
            ext::external_memory_dma_buf::NAME,
            ext::image_drm_format_modifier::NAME,
            khr::external_memory_fd::NAME,
        ]
        .into_iter()
        .all(has_extension);

        let queue_count = unsafe { instance.get_physical_device_queue_family_properties2_len(device) };
        let mut video_props = vec![vk::QueueFamilyVideoPropertiesKHR::default(); queue_count];
        let mut queues: Vec<_> = video_props
            .iter_mut()
            .map(|properties| vk::QueueFamilyProperties2::default().push_next(properties))
            .collect();
        unsafe { instance.get_physical_device_queue_family_properties2(device, &mut queues) };
        let decode_families: Vec<_> = queues
            .iter()
            .enumerate()
            .filter(|(_, queue)| {
                queue.queue_family_properties.queue_count > 0
                    && queue
                        .queue_family_properties
                        .queue_flags
                        .contains(vk::QueueFlags::VIDEO_DECODE_KHR)
            })
            .map(|(index, _)| index)
            .collect();
        let mut h264 = vk::VideoDecodeH264ProfileInfoKHR::default()
            .std_profile_idc(vk::native::StdVideoH264ProfileIdc_STD_VIDEO_H264_PROFILE_IDC_HIGH)
            .picture_layout(vk::VideoDecodeH264PictureLayoutFlagsKHR::PROGRESSIVE);
        let mut hevc_main = vk::VideoDecodeH265ProfileInfoKHR::default()
            .std_profile_idc(vk::native::StdVideoH265ProfileIdc_STD_VIDEO_H265_PROFILE_IDC_MAIN);
        let mut hevc_main10 = vk::VideoDecodeH265ProfileInfoKHR::default()
            .std_profile_idc(vk::native::StdVideoH265ProfileIdc_STD_VIDEO_H265_PROFILE_IDC_MAIN_10);
        let mut av1_main = vk::VideoDecodeAV1ProfileInfoKHR::default()
            .std_profile(vk::native::StdVideoAV1Profile_STD_VIDEO_AV1_PROFILE_MAIN);
        let mut av1_main10 = av1_main;

        let profiles = [
            (
                "H.264 High 8-bit",
                khr::video_decode_h264::NAME,
                profile(vk::VideoCodecOperationFlagsKHR::DECODE_H264, false).push_next(&mut h264),
            ),
            (
                "HEVC Main 8-bit",
                khr::video_decode_h265::NAME,
                profile(vk::VideoCodecOperationFlagsKHR::DECODE_H265, false).push_next(&mut hevc_main),
            ),
            (
                "HEVC Main10 10-bit",
                khr::video_decode_h265::NAME,
                profile(vk::VideoCodecOperationFlagsKHR::DECODE_H265, true).push_next(&mut hevc_main10),
            ),
            (
                "AV1 Main 8-bit",
                khr::video_decode_av1::NAME,
                profile(vk::VideoCodecOperationFlagsKHR::DECODE_AV1, false).push_next(&mut av1_main),
            ),
            (
                "AV1 Main 10-bit",
                khr::video_decode_av1::NAME,
                profile(vk::VideoCodecOperationFlagsKHR::DECODE_AV1, true).push_next(&mut av1_main10),
            ),
        ];

        for (name, extension, profile) in profiles {
            if !has_extension(extension) {
                println!("  {name}: missing {}", extension.to_string_lossy());
                continue;
            }
            let families: Vec<_> = decode_families
                .iter()
                .copied()
                .filter(|&index| {
                    video_props[index]
                        .video_codec_operations
                        .contains(profile.video_codec_operation)
                })
                .collect();
            println!("  {name}: decode queue families {families:?}");
            if !families.is_empty()
                && let Err(error) = probe_profile(instance, video, device, profile, dma_buf_export)
            {
                println!("    profile query failed: {error}");
            }
        }
        Ok(())
    }

    fn profile(operation: vk::VideoCodecOperationFlagsKHR, ten_bit: bool) -> vk::VideoProfileInfoKHR<'static> {
        let bit_depth = if ten_bit {
            vk::VideoComponentBitDepthFlagsKHR::TYPE_10
        } else {
            vk::VideoComponentBitDepthFlagsKHR::TYPE_8
        };
        vk::VideoProfileInfoKHR::default()
            .video_codec_operation(operation)
            .chroma_subsampling(vk::VideoChromaSubsamplingFlagsKHR::TYPE_420)
            .luma_bit_depth(bit_depth)
            .chroma_bit_depth(bit_depth)
    }

    fn probe_profile(
        instance: &Instance,
        video: &khr::video_queue::Instance,
        device: vk::PhysicalDevice,
        profile: vk::VideoProfileInfoKHR<'_>,
        dma_buf_export: bool,
    ) -> Result<(), vk::Result> {
        let mut decode_caps = vk::VideoDecodeCapabilitiesKHR::default();
        let mut h264 = vk::VideoDecodeH264CapabilitiesKHR::default();
        let mut h265 = vk::VideoDecodeH265CapabilitiesKHR::default();
        let mut av1 = vk::VideoDecodeAV1CapabilitiesKHR::default();
        let mut caps = vk::VideoCapabilitiesKHR::default().push_next(&mut decode_caps);
        caps = match profile.video_codec_operation {
            vk::VideoCodecOperationFlagsKHR::DECODE_H264 => caps.push_next(&mut h264),
            vk::VideoCodecOperationFlagsKHR::DECODE_H265 => caps.push_next(&mut h265),
            vk::VideoCodecOperationFlagsKHR::DECODE_AV1 => caps.push_next(&mut av1),
            _ => return Err(vk::Result::ERROR_VIDEO_PROFILE_OPERATION_NOT_SUPPORTED_KHR),
        };

        let query = video.fp().get_physical_device_video_capabilities_khr;
        unsafe { query(device, &profile, &mut caps) }.result()?;

        let min = caps.min_coded_extent;
        let max = caps.max_coded_extent;
        let four_k = (min.width..=max.width).contains(&3840) && (min.height..=max.height).contains(&2160);
        println!(
            "    coded extent {}×{} to {}×{} (4K in range {four_k})",
            min.width, min.height, max.width, max.height
        );
        println!(
            "    DPB slots {}, active references {}",
            caps.max_dpb_slots, caps.max_active_reference_pictures
        );

        let dst = vk::ImageUsageFlags::VIDEO_DECODE_DST_KHR;
        let sampled = vk::ImageUsageFlags::SAMPLED;
        if decode_caps
            .flags
            .contains(vk::VideoDecodeCapabilityFlagsKHR::DPB_AND_OUTPUT_DISTINCT)
        {
            print_sampled_formats(video, device, profile, dst | sampled, "separate decode output")?;
            if dma_buf_export && four_k {
                print_exportable_formats(instance, video, device, profile, dst, "separate decode output")?;
            }
        }
        if decode_caps
            .flags
            .contains(vk::VideoDecodeCapabilityFlagsKHR::DPB_AND_OUTPUT_COINCIDE)
        {
            let shared = dst | vk::ImageUsageFlags::VIDEO_DECODE_DPB_KHR;
            let label = "shared reference and output image";
            print_sampled_formats(video, device, profile, shared | sampled, label)?;
            if dma_buf_export && four_k {
                print_exportable_formats(instance, video, device, profile, shared, label)?;
            }
        }
        if !dma_buf_export {
            println!("    DMA-BUF export extensions unavailable");
        }
        Ok(())
    }

    fn video_output_formats(
        video: &khr::video_queue::Instance,
        device: vk::PhysicalDevice,
        profile: vk::VideoProfileInfoKHR<'_>,
        usage: vk::ImageUsageFlags,
    ) -> Result<Vec<vk::VideoFormatPropertiesKHR<'static>>, vk::Result> {
        let mut profiles = vk::VideoProfileListInfoKHR::default().profiles(std::slice::from_ref(&profile));
        let info = vk::PhysicalDeviceVideoFormatInfoKHR::default()
            .push_next(&mut profiles)
            .image_usage(usage);
        let query = video.fp().get_physical_device_video_format_properties_khr;
        let mut count = 0;
        match unsafe { query(device, &info, &mut count, std::ptr::null_mut()) } {
            vk::Result::SUCCESS => {}
            vk::Result::ERROR_FORMAT_NOT_SUPPORTED => return Ok(Vec::new()),
            error => return Err(error),
        }

        let mut formats = vec![vk::VideoFormatPropertiesKHR::default(); count as usize];
        if count > 0 {
            unsafe { query(device, &info, &mut count, formats.as_mut_ptr()) }.result()?;
        }
        formats.truncate(count as usize);
        Ok(formats)
    }

    fn print_sampled_formats(
        video: &khr::video_queue::Instance,
        device: vk::PhysicalDevice,
        profile: vk::VideoProfileInfoKHR<'_>,
        usage: vk::ImageUsageFlags,
        label: &str,
    ) -> Result<(), vk::Result> {
        let optimal: Vec<_> = video_output_formats(video, device, profile, usage)?
            .into_iter()
            .filter(|properties| {
                properties.image_type == vk::ImageType::TYPE_2D
                    && properties.image_tiling == vk::ImageTiling::OPTIMAL
                    && properties.image_usage_flags.contains(usage)
            })
            .map(|properties| properties.format.as_raw())
            .collect();
        println!("    {label} sampled optimal 2D VkFormat IDs {optimal:?}");
        Ok(())
    }

    fn print_exportable_formats(
        instance: &Instance,
        video: &khr::video_queue::Instance,
        device: vk::PhysicalDevice,
        profile: vk::VideoProfileInfoKHR<'_>,
        usage: vk::ImageUsageFlags,
        label: &str,
    ) -> Result<(), vk::Result> {
        let mut formats = video_output_formats(video, device, profile, usage)?;
        formats
            .retain(|format| format.image_type == vk::ImageType::TYPE_2D && format.image_usage_flags.contains(usage));
        let key =
            |format: &vk::VideoFormatPropertiesKHR<'_>| (format.format.as_raw(), format.image_create_flags.as_raw());
        formats.sort_unstable_by_key(key);
        formats.dedup_by_key(|format| key(format));
        let mut exportable = Vec::new();
        for format in formats {
            let mut list = vk::DrmFormatModifierPropertiesListEXT::default();
            let mut properties = vk::FormatProperties2::default().push_next(&mut list);
            unsafe { instance.get_physical_device_format_properties2(device, format.format, &mut properties) };
            let mut modifiers =
                vec![vk::DrmFormatModifierPropertiesEXT::default(); list.drm_format_modifier_count as usize];
            let mut list =
                vk::DrmFormatModifierPropertiesListEXT::default().drm_format_modifier_properties(&mut modifiers);
            let mut properties = vk::FormatProperties2::default().push_next(&mut list);
            unsafe { instance.get_physical_device_format_properties2(device, format.format, &mut properties) };
            let count = list.drm_format_modifier_count as usize;
            modifiers.truncate(count);

            for modifier in modifiers {
                let mut profiles = vk::VideoProfileListInfoKHR::default().profiles(std::slice::from_ref(&profile));
                let mut drm = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
                    .drm_format_modifier(modifier.drm_format_modifier)
                    .sharing_mode(vk::SharingMode::EXCLUSIVE);
                let mut handle = vk::PhysicalDeviceExternalImageFormatInfo::default()
                    .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
                let info = vk::PhysicalDeviceImageFormatInfo2::default()
                    .format(format.format)
                    .ty(vk::ImageType::TYPE_2D)
                    .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
                    .usage(usage)
                    .flags(format.image_create_flags)
                    .push_next(&mut profiles)
                    .push_next(&mut drm)
                    .push_next(&mut handle);
                let mut external = vk::ExternalImageFormatProperties::default();
                let mut result = vk::ImageFormatProperties2::default().push_next(&mut external);
                if unsafe { instance.get_physical_device_image_format_properties2(device, &info, &mut result) }.is_err()
                {
                    continue;
                }
                let extent = result.image_format_properties.max_extent;
                if extent.width >= 3840
                    && extent.height >= 2160
                    && external
                        .external_memory_properties
                        .external_memory_features
                        .contains(vk::ExternalMemoryFeatureFlags::EXPORTABLE)
                {
                    exportable.push((format.format.as_raw(), modifier.drm_format_modifier));
                }
            }
        }
        exportable.sort_unstable();
        exportable.dedup();
        println!("    {label} exportable 4K DMA-BUF candidates (VkFormat, modifier): {exportable:?}");
        Ok(())
    }
}
