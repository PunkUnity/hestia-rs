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

    use ash::{Entry, Instance, khr, vk};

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
                && let Err(error) = probe_profile(video, device, profile)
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
        video: &khr::video_queue::Instance,
        device: vk::PhysicalDevice,
        profile: vk::VideoProfileInfoKHR<'_>,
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
        }
        if decode_caps
            .flags
            .contains(vk::VideoDecodeCapabilityFlagsKHR::DPB_AND_OUTPUT_COINCIDE)
        {
            print_sampled_formats(
                video,
                device,
                profile,
                dst | vk::ImageUsageFlags::VIDEO_DECODE_DPB_KHR | sampled,
                "shared reference and output image",
            )?;
        }
        Ok(())
    }

    fn print_sampled_formats(
        video: &khr::video_queue::Instance,
        device: vk::PhysicalDevice,
        profile: vk::VideoProfileInfoKHR<'_>,
        usage: vk::ImageUsageFlags,
        label: &str,
    ) -> Result<(), vk::Result> {
        let mut profiles = vk::VideoProfileListInfoKHR::default().profiles(std::slice::from_ref(&profile));
        let info = vk::PhysicalDeviceVideoFormatInfoKHR::default()
            .push_next(&mut profiles)
            .image_usage(usage);
        let query = video.fp().get_physical_device_video_format_properties_khr;
        let mut count = 0;
        match unsafe { query(device, &info, &mut count, std::ptr::null_mut()) } {
            vk::Result::SUCCESS => {}
            vk::Result::ERROR_FORMAT_NOT_SUPPORTED => {
                println!("    {label} has no sampled format");
                return Ok(());
            }
            error => return Err(error),
        }

        let mut formats = vec![vk::VideoFormatPropertiesKHR::default(); count as usize];
        if count > 0 {
            unsafe { query(device, &info, &mut count, formats.as_mut_ptr()) }.result()?;
        }
        let optimal: Vec<_> = formats[..count as usize]
            .iter()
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
}
