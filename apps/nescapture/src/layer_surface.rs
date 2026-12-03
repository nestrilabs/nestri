// ─────────────────────────────────────────────────────────────────────────────
//  layer_surface.rs — name the Vulkan surfaces the layer captures
//
//  The compositor identifies a window by its native surface id: a Wayland
//  object id, or an X11 window id. Vulkan tells this layer nothing about
//  either when a surface is created, so the native entry points are hooked and
//  the name is recorded against the `VkSurfaceKHR` they produce. A swapchain
//  created on that surface then carries the window's name to the rest of the
//  layer.
// ─────────────────────────────────────────────────────────────────────────────

use crate::dispatch_key;
use crate::state::INSTANCE_STATE;
use ash::vk::{self, Handle};
use dashmap::DashMap;
use nesprotocol::v4::layer_ipc::{LayerMessage, LayerSurfaceKey, LayerSurfaceKind};
use once_cell::sync::Lazy;
use std::os::raw::c_void;
use std::sync::{Arc, OnceLock};

/// `VkSurfaceKHR` raw handle → (owning `VkInstance`, the native window it
/// presents to).
///
/// Keyed by the handle because that is all a swapchain carries: the surface
/// descriptor is not passed to `vkCreateSwapchainKHR`, only the handle. The
/// owner is stored so destroying the instance can purge its names: a later
/// instance may be handed the same surface address, and it must not inherit
/// the old window.
static SURFACE_KEYS: Lazy<DashMap<u64, (u64, LayerSurfaceKey)>> = Lazy::new(DashMap::new);

/// Record that `surface`, owned by `instance`, presents to the native window
/// `key` names.
///
/// Called from the surface-creation hooks only after the next layer reports
/// success, so a surface that was never created is never named.
pub fn remember_surface(instance: vk::Instance, surface: vk::SurfaceKHR, key: LayerSurfaceKey) {
    SURFACE_KEYS.insert(surface.as_raw(), (instance.as_raw(), key));
}

/// The native window `surface` presents to, if it was created through one of
/// the hooked entry points.
pub fn surface_key(surface: vk::SurfaceKHR) -> Option<LayerSurfaceKey> {
    SURFACE_KEYS.get(&surface.as_raw()).map(|entry| entry.1)
}

/// Forget `surface`'s name, returning it.
///
/// Called from `vkDestroySurfaceKHR` after the next layer destroys it: the
/// handle may be reused, and a stale name would attach a new window's surface
/// to an old window in the catalog.
pub fn forget_surface(surface: vk::SurfaceKHR) -> Option<LayerSurfaceKey> {
    SURFACE_KEYS
        .remove(&surface.as_raw())
        .map(|(_, (_, key))| key)
}

/// Drop every surface name belonging to `instance`.
///
/// Called from `vkDestroyInstance` before its state is removed. The handles a
/// destroyed instance owned may be reused by a later instance in the same
/// process, so leaving their names behind would misattribute a new window.
/// Their compositor entries go with them: an instance cannot be destroyed
/// before the surfaces it owns, so a name still recorded here is one the
/// application never destroyed, and the catalog must stop attributing it.
pub fn forget_instance(instance: vk::Instance) {
    let owner = instance.as_raw();
    let mut orphaned = Vec::new();
    SURFACE_KEYS.retain(|_, (instance, key)| {
        if *instance != owner {
            return true;
        }
        orphaned.push(*key);
        false
    });
    for key in orphaned {
        announce_removed(key);
    }
}

// ── Native ids ────────────────────────────────────────────────────────────────

/// A Wayland object id, or `None` when it names no object.
///
/// `wl_proxy_get_id` returns the protocol id as an unsigned 32-bit value, so
/// the only value that names nothing is zero. A non-zero id is already in the
/// wire's form.
fn wayland_key(id: u32) -> Option<LayerSurfaceKey> {
    (id != 0).then_some(LayerSurfaceKey {
        kind: LayerSurfaceKind::Wayland,
        id,
    })
}

/// An X11 window id, or `None` when it names no window or does not fit the
/// wire's 32 bits.
///
/// `Window` is an `unsigned long`; XIDs are 32-bit in practice but the type is
/// wider on LP64. Truncating a wider value would name a different window, so
/// the key is refused instead. Zero is `None`, which names no window.
fn xlib_key(window: u64) -> Option<LayerSurfaceKey> {
    let id = u32::try_from(window).ok()?;
    (id != 0).then_some(LayerSurfaceKey {
        kind: LayerSurfaceKind::X11,
        id,
    })
}

/// An XCB window id. `xcb_window_t` is already 32 bits.
fn xcb_key(window: vk::xcb_window_t) -> Option<LayerSurfaceKey> {
    (window != 0).then_some(LayerSurfaceKey {
        kind: LayerSurfaceKind::X11,
        id: window,
    })
}

// ── Wayland FFI ───────────────────────────────────────────────────────────────

/// Opaque `struct wl_proxy` from libwayland-client. A `wl_surface` is a
/// `wl_proxy` with a surface implementation, and `wl_proxy_get_id` only reads
/// the proxy header, so the surface pointer is the pointer it takes.
#[repr(C)]
struct wl_proxy {
    _private: [u8; 0],
}

/// The real prototype: `uint32_t wl_proxy_get_id(struct wl_proxy *)`.
type WlProxyGetId = unsafe extern "C" fn(*mut wl_proxy) -> u32;

/// `wl_proxy_get_id` resolved on first use; `None` when this image has no
/// libwayland-client.
///
/// Deliberately not a `#[link]`: an implicit layer is loaded into every Vulkan
/// process that enables it, so a hard dependency would make the whole layer
/// fail to load on an X11-only or minimal image — disabling compositor capture
/// along with surface naming. A missing library costs only the name.
static WL_PROXY_GET_ID: OnceLock<Option<WlProxyGetId>> = OnceLock::new();

fn wl_proxy_get_id() -> Option<WlProxyGetId> {
    *WL_PROXY_GET_ID.get_or_init(|| {
        const LIBRARY: &[u8] = b"libwayland-client.so.0\0";
        const SYMBOL: &[u8] = b"wl_proxy_get_id\0";

        let handle = unsafe {
            libc::dlopen(
                LIBRARY.as_ptr().cast(),
                libc::RTLD_NOW | libc::RTLD_LOCAL,
            )
        };
        if handle.is_null() {
            log::warn!(
                "layer surface — libwayland-client.so.0 is unavailable; Wayland surfaces cannot be named"
            );
            return None;
        }

        let symbol = unsafe { libc::dlsym(handle, SYMBOL.as_ptr().cast()) };
        if symbol.is_null() {
            log::warn!(
                "layer surface — libwayland-client.so.0 has no wl_proxy_get_id; Wayland surfaces cannot be named"
            );
            return None;
        }

        // The handle is intentionally never closed: the cached pointer lives
        // for the rest of the process, so closing would unmap the code it
        // points at.
        Some(unsafe { std::mem::transmute::<*mut c_void, WlProxyGetId>(symbol) })
    })
}

/// The object id of a Wayland surface, or `None` for a null surface or a
/// process without libwayland-client.
///
/// A null `p_surface` has no proxy behind it and no id; calling
/// `wl_proxy_get_id` on it would dereference null. Vulkan rejects a null
/// surface in `vkCreateWaylandSurfaceKHR`, but the layer runs in processes
/// with validation off.
fn wayland_surface_id(surface: *mut c_void) -> Option<u32> {
    if surface.is_null() {
        return None;
    }
    let get_id = wl_proxy_get_id()?;
    Some(unsafe { get_id(surface.cast::<wl_proxy>()) })
}

// ── Hooks ─────────────────────────────────────────────────────────────────────

fn instance_state(instance: vk::Instance) -> Option<Arc<crate::dispatch::NextInstanceFn>> {
    let key = unsafe { dispatch_key(instance.as_raw() as *const c_void) };
    INSTANCE_STATE
        .get(&key)
        .map(|entry| Arc::clone(entry.value()))
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn vkCreateWaylandSurfaceKHR(
    instance: vk::Instance,
    p_create_info: *const vk::WaylandSurfaceCreateInfoKHR<'_>,
    p_allocator: *const vk::AllocationCallbacks,
    p_surface: *mut vk::SurfaceKHR,
) -> vk::Result {
    let Some(state) = instance_state(instance) else {
        return vk::Result::ERROR_INITIALIZATION_FAILED;
    };
    let Some(create) = state.create_wayland_surface_khr else {
        return vk::Result::ERROR_EXTENSION_NOT_PRESENT;
    };

    let result = unsafe { create(instance, p_create_info, p_allocator, p_surface) };
    if result != vk::Result::SUCCESS || p_create_info.is_null() || p_surface.is_null() {
        return result;
    }

    let info = unsafe { &*p_create_info };
    if let Some(key) = wayland_surface_id(info.surface).and_then(wayland_key) {
        let surface = unsafe { *p_surface };
        remember_surface(instance, surface, key);
        announce_added(key);
        log::debug!("layer surface — wayland id {} for {:?}", key.id, surface);
    } else {
        log::warn!(
            "layer surface — wayland surface has no usable id; it cannot be named in the catalog"
        );
    }
    result
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn vkCreateXcbSurfaceKHR(
    instance: vk::Instance,
    p_create_info: *const vk::XcbSurfaceCreateInfoKHR<'_>,
    p_allocator: *const vk::AllocationCallbacks,
    p_surface: *mut vk::SurfaceKHR,
) -> vk::Result {
    let Some(state) = instance_state(instance) else {
        return vk::Result::ERROR_INITIALIZATION_FAILED;
    };
    let Some(create) = state.create_xcb_surface_khr else {
        return vk::Result::ERROR_EXTENSION_NOT_PRESENT;
    };

    let result = unsafe { create(instance, p_create_info, p_allocator, p_surface) };
    if result != vk::Result::SUCCESS || p_create_info.is_null() || p_surface.is_null() {
        return result;
    }

    let info = unsafe { &*p_create_info };
    if let Some(key) = xcb_key(info.window) {
        let surface = unsafe { *p_surface };
        remember_surface(instance, surface, key);
        announce_added(key);
        log::debug!("layer surface — xcb window {:#x} for {:?}", key.id, surface);
    } else {
        log::warn!("layer surface — xcb window id 0 names no window; surface left unnamed");
    }
    result
}

#[unsafe(no_mangle)]
// `u64::from(info.window)` is identity on LP64 and a widening on a 32-bit
// `Window`; keeping it lets the helper and its tests be written once.
#[allow(clippy::useless_conversion)]
pub unsafe extern "system" fn vkCreateXlibSurfaceKHR(
    instance: vk::Instance,
    p_create_info: *const vk::XlibSurfaceCreateInfoKHR<'_>,
    p_allocator: *const vk::AllocationCallbacks,
    p_surface: *mut vk::SurfaceKHR,
) -> vk::Result {
    let Some(state) = instance_state(instance) else {
        return vk::Result::ERROR_INITIALIZATION_FAILED;
    };
    let Some(create) = state.create_xlib_surface_khr else {
        return vk::Result::ERROR_EXTENSION_NOT_PRESENT;
    };

    let result = unsafe { create(instance, p_create_info, p_allocator, p_surface) };
    if result != vk::Result::SUCCESS || p_create_info.is_null() || p_surface.is_null() {
        return result;
    }

    let info = unsafe { &*p_create_info };
    match xlib_key(u64::from(info.window)) {
        Some(key) => {
            let surface = unsafe { *p_surface };
            remember_surface(instance, surface, key);
            announce_added(key);
            log::debug!(
                "layer surface — xlib window {:#x} for {:?}",
                key.id,
                surface
            );
        }
        // The surface itself is valid and the application will use it; only
        // the catalog name is refused. Destroying it here would break a
        // process the layer exists to serve.
        None if info.window == 0 => {
            log::warn!("layer surface — xlib window 0 names no window; surface left unnamed")
        }
        None => log::warn!(
            "layer surface — xlib window {:#x} does not fit 32 bits; surface left unnamed",
            info.window
        ),
    }
    result
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn vkDestroySurfaceKHR(
    instance: vk::Instance,
    surface: vk::SurfaceKHR,
    p_allocator: *const vk::AllocationCallbacks,
) {
    if let Some(state) = instance_state(instance)
        && let Some(destroy) = state.destroy_surface_khr
    {
        unsafe { destroy(instance, surface, p_allocator) };
    }
    if let Some(key) = forget_surface(surface) {
        announce_removed(key);
    }
}

/// Tell the compositor a surface it can now attribute exists.
///
/// Best effort by construction: a compositor that is not listening costs the
/// catalog this one window's layer source, never the surface.
fn announce_added(key: LayerSurfaceKey) {
    crate::layer_ipc::announce(&LayerMessage::Added(key));
}

/// Tell the compositor a surface it could attribute is gone.
fn announce_removed(key: LayerSurfaceKey) {
    crate::layer_ipc::announce(&LayerMessage::Removed(key));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dispatch::{
        NextInstanceFn, PFN_vkCreateDevice, PFN_vkCreateXcbSurfaceKHR, PFN_vkDestroyInstance,
        PFN_vkGetInstanceProcAddr, PFN_vkGetPhysicalDeviceMemoryProperties, RawFn,
    };
    use std::os::raw::c_char;

    // ── Hook fixtures ─────────────────────────────────────────────────────

    unsafe extern "system" fn stub_get_instance_proc_addr(
        _: vk::Instance,
        _: *const c_char,
    ) -> Option<RawFn> {
        None
    }

    unsafe extern "system" fn stub_destroy_instance(
        _: vk::Instance,
        _: *const vk::AllocationCallbacks,
    ) {
    }

    unsafe extern "system" fn stub_memory_properties(
        _: vk::PhysicalDevice,
        _: *mut vk::PhysicalDeviceMemoryProperties,
    ) {
    }

    unsafe extern "system" fn stub_create_device(
        _: vk::PhysicalDevice,
        _: *const vk::DeviceCreateInfo,
        _: *const vk::AllocationCallbacks,
        _: *mut vk::Device,
    ) -> vk::Result {
        vk::Result::ERROR_INITIALIZATION_FAILED
    }

    /// A synthetic dispatchable instance: its first word is the key under
    /// which the state is registered, exactly as `dispatch_key` reads it.
    fn test_instance(key: usize, create_xcb: Option<PFN_vkCreateXcbSurfaceKHR>) -> vk::Instance {
        let first_word = Box::leak(Box::new(key));
        let instance = vk::Instance::from_raw(first_word as *mut usize as u64);
        INSTANCE_STATE.insert(
            key,
            Arc::new(NextInstanceFn {
                instance,
                api_version: vk::API_VERSION_1_0,
                get_instance_proc_addr: stub_get_instance_proc_addr as PFN_vkGetInstanceProcAddr,
                destroy_instance: stub_destroy_instance as PFN_vkDestroyInstance,
                get_physical_device_memory_properties: stub_memory_properties
                    as PFN_vkGetPhysicalDeviceMemoryProperties,
                get_physical_device_properties: None,
                get_physical_device_queue_family_properties: None,
                create_device: stub_create_device as PFN_vkCreateDevice,
                create_wayland_surface_khr: None,
                create_xcb_surface_khr: create_xcb,
                create_xlib_surface_khr: None,
                destroy_surface_khr: None,
            }),
        );
        instance
    }

    fn cleanup(instance: vk::Instance, key: usize) {
        INSTANCE_STATE.remove(&key);
        forget_instance(instance);
    }

    #[test]
    fn a_wayland_surface_key_round_trips() {
        let key = LayerSurfaceKey {
            kind: LayerSurfaceKind::Wayland,
            id: 42,
        };
        remember_surface(vk::Instance::from_raw(3), vk::SurfaceKHR::from_raw(7), key);
        assert_eq!(surface_key(vk::SurfaceKHR::from_raw(7)), Some(key));
        assert_eq!(forget_surface(vk::SurfaceKHR::from_raw(7)), Some(key));
        assert_eq!(surface_key(vk::SurfaceKHR::from_raw(7)), None);
    }

    #[test]
    fn an_x11_surface_key_round_trips() {
        let key = LayerSurfaceKey {
            kind: LayerSurfaceKind::X11,
            id: 0x2a,
        };
        remember_surface(
            vk::Instance::from_raw(3),
            vk::SurfaceKHR::from_raw(0x2a),
            key,
        );
        assert_eq!(surface_key(vk::SurfaceKHR::from_raw(0x2a)), Some(key));
        assert_eq!(forget_surface(vk::SurfaceKHR::from_raw(0x2a)), Some(key));
        assert_eq!(surface_key(vk::SurfaceKHR::from_raw(0x2a)), None);
    }

    #[test]
    fn an_unknown_surface_has_no_key() {
        assert_eq!(surface_key(vk::SurfaceKHR::from_raw(99)), None);
    }

    #[test]
    fn forgetting_an_unknown_surface_names_nothing() {
        assert_eq!(forget_surface(vk::SurfaceKHR::from_raw(0xdead)), None);
    }

    /// A surface handle can be reused after the old one is destroyed; the new
    /// surface must not inherit the old name.
    #[test]
    fn remembering_again_replaces_the_key() {
        let first = LayerSurfaceKey {
            kind: LayerSurfaceKind::X11,
            id: 1,
        };
        let second = LayerSurfaceKey {
            kind: LayerSurfaceKind::X11,
            id: 2,
        };
        remember_surface(
            vk::Instance::from_raw(3),
            vk::SurfaceKHR::from_raw(0x51),
            first,
        );
        remember_surface(
            vk::Instance::from_raw(3),
            vk::SurfaceKHR::from_raw(0x51),
            second,
        );
        assert_eq!(surface_key(vk::SurfaceKHR::from_raw(0x51)), Some(second));
        forget_surface(vk::SurfaceKHR::from_raw(0x51));
    }

    /// A destroyed instance takes its surface names with it. A later instance
    /// that happens to receive the same handle must not inherit them.
    #[test]
    fn destroying_the_instance_forgets_its_surfaces() {
        let doomed = vk::Instance::from_raw(5);
        let survivor = vk::Instance::from_raw(6);
        let key = LayerSurfaceKey {
            kind: LayerSurfaceKind::X11,
            id: 0x71,
        };
        remember_surface(doomed, vk::SurfaceKHR::from_raw(0x71), key);
        remember_surface(doomed, vk::SurfaceKHR::from_raw(0x72), key);
        remember_surface(survivor, vk::SurfaceKHR::from_raw(0x73), key);

        forget_instance(doomed);

        assert_eq!(surface_key(vk::SurfaceKHR::from_raw(0x71)), None);
        assert_eq!(surface_key(vk::SurfaceKHR::from_raw(0x72)), None);
        assert_eq!(surface_key(vk::SurfaceKHR::from_raw(0x73)), Some(key));
        forget_instance(survivor);
    }

    /// `Window` is an `unsigned long`; an id past 32 bits cannot be named on a
    /// wire whose id is 32 bits, and truncating it would name some other
    /// window. The key is refused instead.
    #[test]
    fn an_xlib_window_wider_than_32_bits_has_no_key() {
        assert_eq!(
            xlib_key(u64::from(u32::MAX)),
            Some(LayerSurfaceKey {
                kind: LayerSurfaceKind::X11,
                id: u32::MAX,
            })
        );
        assert_eq!(xlib_key(u64::from(u32::MAX) + 1), None);
        assert_eq!(xlib_key(u64::MAX), None);
        assert_eq!(xlib_key(0), None);
    }

    /// A Wayland proxy id is unsigned and zero names no object.
    #[test]
    fn a_wayland_id_that_names_no_object_has_no_key() {
        assert_eq!(wayland_key(0), None);
        assert_eq!(
            wayland_key(42),
            Some(LayerSurfaceKey {
                kind: LayerSurfaceKind::Wayland,
                id: 42,
            })
        );
    }

    /// A null surface has no proxy and must never reach `wl_proxy_get_id`.
    #[test]
    fn a_null_wayland_surface_has_no_id() {
        assert_eq!(wayland_surface_id(std::ptr::null_mut()), None);
    }

    /// An xcb window id is already 32 bits, and zero names no window.
    #[test]
    fn an_xcb_window_zero_has_no_key() {
        assert_eq!(xcb_key(0), None);
        assert_eq!(
            xcb_key(0x2a),
            Some(LayerSurfaceKey {
                kind: LayerSurfaceKind::X11,
                id: 0x2a,
            })
        );
    }

    // ── Hook dispatch ─────────────────────────────────────────────────────

    const SUCCESS_INSTANCE_KEY: usize = 0x51c0_ff01;
    const FAILURE_INSTANCE_KEY: usize = 0x51c0_ff02;
    const CREATED_SURFACE: u64 = 0xabc0_0001;
    const FAILED_SURFACE: u64 = 0xabc0_0002;

    /// The next layer's create, succeeding and handing back a surface.
    unsafe extern "system" fn create_xcb_succeeds(
        _: vk::Instance,
        _: *const vk::XcbSurfaceCreateInfoKHR<'_>,
        _: *const vk::AllocationCallbacks,
        p_surface: *mut vk::SurfaceKHR,
    ) -> vk::Result {
        unsafe { *p_surface = vk::SurfaceKHR::from_raw(CREATED_SURFACE) };
        vk::Result::SUCCESS
    }

    /// The next layer's create, failing. It writes a handle anyway, as a
    /// driver is free to, so a hook that recorded before checking the result
    /// would be caught.
    unsafe extern "system" fn create_xcb_fails(
        _: vk::Instance,
        _: *const vk::XcbSurfaceCreateInfoKHR<'_>,
        _: *const vk::AllocationCallbacks,
        p_surface: *mut vk::SurfaceKHR,
    ) -> vk::Result {
        unsafe { *p_surface = vk::SurfaceKHR::from_raw(FAILED_SURFACE) };
        vk::Result::ERROR_INITIALIZATION_FAILED
    }

    fn create_xcb(instance: vk::Instance, window: u32) -> (vk::Result, vk::SurfaceKHR) {
        let info = vk::XcbSurfaceCreateInfoKHR::default().window(window);
        let mut surface = vk::SurfaceKHR::null();
        let result =
            unsafe { vkCreateXcbSurfaceKHR(instance, &info, std::ptr::null(), &mut surface) };
        (result, surface)
    }

    #[test]
    fn a_surface_is_named_only_when_the_next_create_succeeds() {
        let instance = test_instance(SUCCESS_INSTANCE_KEY, Some(create_xcb_succeeds));
        let (result, surface) = create_xcb(instance, 0x2a);

        assert_eq!(result, vk::Result::SUCCESS);
        assert_eq!(surface, vk::SurfaceKHR::from_raw(CREATED_SURFACE));
        assert_eq!(
            surface_key(surface),
            Some(LayerSurfaceKey {
                kind: LayerSurfaceKind::X11,
                id: 0x2a,
            })
        );
        cleanup(instance, SUCCESS_INSTANCE_KEY);
    }

    #[test]
    fn a_surface_whose_create_failed_is_not_named() {
        let instance = test_instance(FAILURE_INSTANCE_KEY, Some(create_xcb_fails));
        let (result, surface) = create_xcb(instance, 0x2b);

        assert_eq!(result, vk::Result::ERROR_INITIALIZATION_FAILED);
        assert_eq!(surface, vk::SurfaceKHR::from_raw(FAILED_SURFACE));
        assert_eq!(surface_key(vk::SurfaceKHR::from_raw(FAILED_SURFACE)), None);
        cleanup(instance, FAILURE_INSTANCE_KEY);
    }
}
