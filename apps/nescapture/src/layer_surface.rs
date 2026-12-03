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
use nesprotocol::v4::layer_ipc::{LayerSurfaceKey, LayerSurfaceKind};
use once_cell::sync::Lazy;
use std::os::raw::{c_int, c_void};
use std::sync::Arc;

/// `VkSurfaceKHR` raw handle → the native window it presents to.
///
/// Keyed by the handle because that is all a swapchain carries: the surface
/// descriptor is not passed to `vkCreateSwapchainKHR`, only the handle.
static SURFACE_KEYS: Lazy<DashMap<u64, LayerSurfaceKey>> = Lazy::new(DashMap::new);

/// Record that `surface` presents to the native window `key` names.
///
/// Called from the surface-creation hooks only after the next layer reports
/// success, so a surface that was never created is never named.
pub fn remember_surface(surface: vk::SurfaceKHR, key: LayerSurfaceKey) {
    SURFACE_KEYS.insert(surface.as_raw(), key);
}

/// The native window `surface` presents to, if it was created through one of
/// the hooked entry points.
pub fn surface_key(surface: vk::SurfaceKHR) -> Option<LayerSurfaceKey> {
    SURFACE_KEYS.get(&surface.as_raw()).map(|entry| *entry)
}

/// Forget `surface`'s name, returning it.
///
/// Called from `vkDestroySurfaceKHR` after the next layer destroys it: the
/// handle may be reused, and a stale name would attach a new window's surface
/// to an old window in the catalog.
pub fn forget_surface(surface: vk::SurfaceKHR) -> Option<LayerSurfaceKey> {
    SURFACE_KEYS.remove(&surface.as_raw()).map(|(_, key)| key)
}

// ── Native ids ────────────────────────────────────────────────────────────────

/// A Wayland object id, or `None` when it names no object.
///
/// `wl_proxy_get_id` returns a signed int. Zero is the null object and a
/// negative value cannot be a protocol id; neither is a window, and the wire's
/// id is unsigned 32 bits, so both are refused rather than cast into some
/// unrelated window's number.
fn wayland_key(id: c_int) -> Option<LayerSurfaceKey> {
    let id = u32::try_from(id).ok()?;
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

#[link(name = "wayland-client")]
unsafe extern "C" {
    fn wl_proxy_get_id(proxy: *mut wl_proxy) -> c_int;
}

/// The object id of a Wayland surface, or `None` for a null surface.
///
/// A null `p_surface` has no proxy behind it and no id; calling
/// `wl_proxy_get_id` on it would dereference null. Vulkan rejects a null
/// surface in `vkCreateWaylandSurfaceKHR`, but the layer runs in processes
/// with validation off.
fn wayland_surface_id(surface: *mut c_void) -> Option<c_int> {
    if surface.is_null() {
        return None;
    }
    Some(unsafe { wl_proxy_get_id(surface.cast::<wl_proxy>()) })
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
        remember_surface(surface, key);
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
        remember_surface(surface, key);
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
            remember_surface(surface, key);
            log::debug!(
                "layer surface — xlib window {:#x} for {:?}",
                key.id,
                surface
            );
        }
        // The surface itself is valid and the application will use it; only
        // the catalog name is refused. Destroying it here would break a
        // process the layer exists to serve.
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
    forget_surface(surface);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wayland_surface_key_round_trips() {
        let key = LayerSurfaceKey {
            kind: LayerSurfaceKind::Wayland,
            id: 42,
        };
        remember_surface(vk::SurfaceKHR::from_raw(7), key);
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
        remember_surface(vk::SurfaceKHR::from_raw(0x2a), key);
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
        remember_surface(vk::SurfaceKHR::from_raw(0x51), first);
        remember_surface(vk::SurfaceKHR::from_raw(0x51), second);
        assert_eq!(surface_key(vk::SurfaceKHR::from_raw(0x51)), Some(second));
        forget_surface(vk::SurfaceKHR::from_raw(0x51));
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

    /// A Wayland proxy id is a signed int; zero names no object, and a
    /// negative one cannot be a key.
    #[test]
    fn a_wayland_id_that_names_no_object_has_no_key() {
        assert_eq!(wayland_key(0), None);
        assert_eq!(wayland_key(-1), None);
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
}
