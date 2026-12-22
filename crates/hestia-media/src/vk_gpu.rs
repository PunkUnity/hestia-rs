//! Finds the Vulkan device behind a DRM render node: DMA-BUFs are shared
//! only within one GPU, so decoders open the one the window draws with.

use std::os::unix::fs::MetadataExt as _;
use std::path::Path;

use ash::vk;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Card,
    /// Part of the processor.
    BuiltIn,
    /// Drawn by the processor itself.
    Software,
    Other,
}

/// A Vulkan device of the current drivers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RenderDevice {
    /// Its position in `vkEnumeratePhysicalDevices`.
    #[cfg_attr(not(feature = "vulkan-video"), allow(dead_code))]
    pub(crate) index: usize,
    pub(crate) device_uuid: [u8; vk::UUID_SIZE],
    pub(crate) driver_uuid: [u8; vk::UUID_SIZE],
    kind: Kind,
    /// Major and minor number of the render node, when the driver tells.
    node: Option<(i64, i64)>,
}

/// Every Vulkan device, in the driver's order.
pub(crate) fn list(entry: &ash::Entry) -> Result<Vec<RenderDevice>, String> {
    let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_3);
    let instance = unsafe { entry.create_instance(&vk::InstanceCreateInfo::default().application_info(&app), None) }
        .map_err(|e| format!("Vulkan instance: {e}"))?;
    let describe = |(index, &physical): (usize, &vk::PhysicalDevice)| {
        let basic = unsafe { instance.get_physical_device_properties(physical) };
        // PyroWave and Vulkan Video need at least this.
        if basic.api_version < vk::API_VERSION_1_2 {
            return None;
        }
        let has_drm = unsafe { instance.enumerate_device_extension_properties(physical) }
            .unwrap_or_default()
            .iter()
            .any(|e| e.extension_name_as_c_str() == Ok(ash::ext::physical_device_drm::NAME));
        let mut drm = vk::PhysicalDeviceDrmPropertiesEXT::default();
        let mut ids = vk::PhysicalDeviceIDProperties::default();
        let mut properties = vk::PhysicalDeviceProperties2::default().push_next(&mut ids);
        if has_drm {
            properties = properties.push_next(&mut drm);
        }
        unsafe { instance.get_physical_device_properties2(physical, &mut properties) };
        Some(RenderDevice {
            index,
            device_uuid: ids.device_uuid,
            driver_uuid: ids.driver_uuid,
            kind: match basic.device_type {
                vk::PhysicalDeviceType::DISCRETE_GPU => Kind::Card,
                vk::PhysicalDeviceType::INTEGRATED_GPU => Kind::BuiltIn,
                vk::PhysicalDeviceType::CPU => Kind::Software,
                _ => Kind::Other,
            },
            node: (drm.has_render == vk::TRUE).then_some((drm.render_major, drm.render_minor)),
        })
    };
    let devices = unsafe { instance.enumerate_physical_devices() }.unwrap_or_default();
    let found = devices.iter().enumerate().filter_map(describe).collect();
    unsafe { instance.destroy_instance(None) };
    Ok(found)
}

/// The device among `devices` whose render node is `node`, if one says so.
pub(crate) fn behind(devices: &[RenderDevice], node: &Path) -> Result<Option<RenderDevice>, String> {
    let rdev = std::fs::metadata(node)
        .map_err(|e| format!("{}: {e}", node.display()))?
        .rdev();
    let (major, minor) = dev_major_minor(rdev);
    let number = Some((major as i64, minor as i64));
    Ok(devices.iter().find(|device| device.node == number).copied())
}

/// The device to decode on for a window drawn by `node`. `None` leaves the
/// choice to the driver; an error means that could be another GPU, whose
/// pictures the window can't be expected to show.
#[cfg_attr(not(feature = "vulkan-video"), allow(dead_code))]
pub(crate) fn for_window(entry: &ash::Entry, node: &Path) -> Result<Option<RenderDevice>, String> {
    let devices = list(entry)?;
    match behind(&devices, node)? {
        Some(device) => Ok(Some(device)),
        None if may_be_another(&devices) => Err(format!("no Vulkan driver for the window's GPU ({})", node.display())),
        None => Ok(None),
    }
}

/// Whether a device picked from `devices`, none of which reports the
/// window's render node, could be another GPU. A single one that reports no
/// node at all is the window's own, with a driver that doesn't tell.
#[cfg_attr(not(feature = "vulkan-video"), allow(dead_code))]
fn may_be_another(devices: &[RenderDevice]) -> bool {
    let mut hardware = devices.iter().filter(|device| device.kind != Kind::Software);
    match (hardware.next(), hardware.next()) {
        (Some(only), None) => only.node.is_some(),
        (Some(_), Some(_)) => true,
        (None, _) => false,
    }
}

/// The computer's graphics card, if it has one: drivers may well list a GPU
/// built into the processor first.
pub(crate) fn graphics_card(devices: &[RenderDevice]) -> Option<RenderDevice> {
    let card = |device: &&RenderDevice| device.kind == Kind::Card;
    devices.iter().find(card).copied()
}

impl RenderDevice {
    /// It is built into the processor, and there is a graphics card too.
    pub(crate) fn outclassed(&self, devices: &[RenderDevice]) -> bool {
        self.kind == Kind::BuiltIn && graphics_card(devices).is_some()
    }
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
    fn a_graphics_card_goes_before_a_built_in_gpu() {
        let device = |index, kind| RenderDevice {
            index,
            device_uuid: [index as u8; vk::UUID_SIZE],
            driver_uuid: [0; vk::UUID_SIZE],
            kind,
            node: None,
        };
        let built_in = device(0, Kind::BuiltIn);
        let card = device(1, Kind::Card);
        let software = device(2, Kind::Software);
        let both = [built_in, card, software];
        assert_eq!(graphics_card(&both), Some(card));
        assert!(built_in.outclassed(&both));
        assert!(!card.outclassed(&both));
        // The only GPU of a laptop or handheld.
        assert_eq!(graphics_card(&[built_in, software]), None);
        assert!(!built_in.outclassed(&[built_in, software]));
    }

    #[test]
    fn only_a_lone_gpu_without_a_node_is_taken_for_the_windows() {
        let device = |kind, node| RenderDevice {
            index: 0,
            device_uuid: [0; vk::UUID_SIZE],
            driver_uuid: [0; vk::UUID_SIZE],
            kind,
            node,
        };
        let silent = device(Kind::Card, None);
        let named = device(Kind::BuiltIn, Some((226, 129)));
        let software = device(Kind::Software, None);
        assert!(!may_be_another(&[silent, software]));
        assert!(may_be_another(&[named, software]));
        assert!(may_be_another(&[silent, named]));
        assert!(!may_be_another(&[software]));
        assert!(!may_be_another(&[]));
    }

    #[test]
    fn render_node_numbers_split_like_glibc() {
        // makedev(226, 128) for /dev/dri/renderD128.
        let rdev = (226u64 << 8) | 128;
        assert_eq!(dev_major_minor(rdev), (226, 128));
    }
}
