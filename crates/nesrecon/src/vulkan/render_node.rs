//! Which Vulkan physical device is behind a DRM render node.
//!
//! VA-API is opened by render node and Vulkan by physical device, and a
//! decoded picture only stays on one GPU when the two are the same hardware.
//! Neither API names the other's handle, so this matches them by the identity
//! both can report: the node's device number, or failing that its PCI address.

use std::path::Path;

use ash::vk;

/// Whether `pdevice` is the GPU behind the render node at `node`.
///
/// `false` whenever it cannot be established, so an unknown reads as a
/// different GPU and the caller looks elsewhere rather than trusting a guess.
pub fn drives(instance: &ash::Instance, pdevice: vk::PhysicalDevice, node: &Path) -> bool {
    let extensions =
        unsafe { instance.enumerate_device_extension_properties(pdevice) }.unwrap_or_default();
    let has = |name: &std::ffi::CStr| {
        extensions
            .iter()
            .any(|e| e.extension_name_as_c_str().is_ok_and(|n| n == name))
    };

    // The device number is exact: it is the node itself, not something next to
    // it.
    if has(ash::ext::physical_device_drm::NAME) {
        let mut drm = vk::PhysicalDeviceDrmPropertiesEXT::default();
        // By hand: this ash revision generates no extends trait for the query
        // side, so there is no `push_next` to do it. `drm` outlives the call.
        let mut props = vk::PhysicalDeviceProperties2 {
            p_next: (&mut drm as *mut vk::PhysicalDeviceDrmPropertiesEXT).cast(),
            ..Default::default()
        };
        unsafe { instance.get_physical_device_properties2(pdevice, &mut props) };
        if drm.has_render == vk::TRUE {
            return node_device_number(node).is_some_and(|rdev| {
                rdev == libc::makedev(drm.render_major as u32, drm.render_minor as u32)
            });
        }
    }

    // The PCI address names the card the node belongs to, which is as good on
    // every machine that has one node per card.
    if has(ash::ext::pci_bus_info::NAME) {
        let mut pci = vk::PhysicalDevicePCIBusInfoPropertiesEXT::default();
        let mut props = vk::PhysicalDeviceProperties2 {
            p_next: (&mut pci as *mut vk::PhysicalDevicePCIBusInfoPropertiesEXT).cast(),
            ..Default::default()
        };
        unsafe { instance.get_physical_device_properties2(pdevice, &mut props) };
        let address = format!(
            "{:04x}:{:02x}:{:02x}.{:x}",
            pci.pci_domain, pci.pci_bus, pci.pci_device, pci.pci_function
        );
        return node_pci_address(node).is_some_and(|a| a == address);
    }

    false
}

fn node_device_number(node: &Path) -> Option<libc::dev_t> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(node)
        .ok()
        .map(|m| m.rdev() as libc::dev_t)
}

/// The PCI address of the card behind `node`, as sysfs spells it:
/// `0000:01:00.0`.
fn node_pci_address(node: &Path) -> Option<String> {
    let device = Path::new("/sys/class/drm")
        .join(node.file_name()?)
        .join("device");
    let resolved = std::fs::canonicalize(device).ok()?;
    Some(resolved.file_name()?.to_string_lossy().into_owned())
}
