//! Finds the Vulkan device behind a DRM render node: DMA-BUFs are shared
//! only within one GPU, so decoders open the one the window draws with.

use std::os::unix::fs::MetadataExt as _;
use std::path::Path;

use ash::vk;

/// A Vulkan device of the current drivers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RenderDevice {
    /// Its position in `vkEnumeratePhysicalDevices`.
    #[cfg_attr(not(feature = "vulkan-video"), allow(dead_code))]
    pub(crate) index: usize,
    pub(crate) device_uuid: [u8; vk::UUID_SIZE],
    pub(crate) driver_uuid: [u8; vk::UUID_SIZE],
}

/// The Vulkan device whose render node is `node`, if one says so.
pub(crate) fn find(entry: &ash::Entry, node: &Path) -> Result<Option<RenderDevice>, String> {
    let rdev = std::fs::metadata(node)
        .map_err(|e| format!("{}: {e}", node.display()))?
        .rdev();
    let (major, minor) = dev_major_minor(rdev);
    let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_3);
    let instance = unsafe { entry.create_instance(&vk::InstanceCreateInfo::default().application_info(&app), None) }
        .map_err(|e| format!("Vulkan instance: {e}"))?;
    let found = (|| {
        let devices = unsafe { instance.enumerate_physical_devices() }.ok()?;
        devices.iter().enumerate().find_map(|(index, &physical)| {
            let has_drm = unsafe { instance.enumerate_device_extension_properties(physical) }
                .unwrap_or_default()
                .iter()
                .any(|e| e.extension_name_as_c_str() == Ok(ash::ext::physical_device_drm::NAME));
            if !has_drm {
                return None;
            }
            let mut drm = vk::PhysicalDeviceDrmPropertiesEXT::default();
            let mut ids = vk::PhysicalDeviceIDProperties::default();
            let mut properties = vk::PhysicalDeviceProperties2::default()
                .push_next(&mut drm)
                .push_next(&mut ids);
            unsafe { instance.get_physical_device_properties2(physical, &mut properties) };
            (drm.has_render == vk::TRUE && drm.render_major as u64 == major && drm.render_minor as u64 == minor)
                .then_some(RenderDevice {
                    index,
                    device_uuid: ids.device_uuid,
                    driver_uuid: ids.driver_uuid,
                })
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_node_numbers_split_like_glibc() {
        // makedev(226, 128) for /dev/dri/renderD128.
        let rdev = (226u64 << 8) | 128;
        assert_eq!(dev_major_minor(rdev), (226, 128));
    }
}
