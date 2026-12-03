//! What a layer-captured surface is named by.
//!
//! The implicit layer sees a native surface — a `wl_surface`, an X11 window —
//! and nothing else that identifies the window it belongs to. The compositor
//! owns the catalog and can only match a surface to a window it already knows
//! by the same `(protocol, id)` pair, so that pair is the shared name. It
//! travels on the layer registry socket, so its representation is fixed here
//! rather than in either end.
//!
//! The variants' discriminants are the wire values. They are separate from the
//! ids because a Wayland object id and an X11 window id occupy different
//! namespaces and may collide numerically.

/// Which native window system a surface belongs to.
///
/// Only the two that have a 32-bit window id are named. A Wayland object id is
/// the protocol-level `wl_surface` id, not a pointer: it is stable for the
/// surface's lifetime, unique within its client's connection, and is what the
/// compositor already holds for the window it catalogued.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum LayerSurfaceKind {
    Wayland = 1,
    X11 = 2,
}

/// A native surface named as its window system and that system's id.
///
/// The pair, not the id alone: a Wayland object id and an X11 window id can
/// carry the same number and name different windows, and the compositor must
/// not resolve one against the other's namespace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LayerSurfaceKey {
    pub kind: LayerSurfaceKind,
    pub id: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_two_kinds_carry_their_wire_values() {
        assert_eq!(LayerSurfaceKind::Wayland as u8, 1);
        assert_eq!(LayerSurfaceKind::X11 as u8, 2);
    }

    #[test]
    fn a_key_equals_the_same_kind_and_id() {
        assert_eq!(
            LayerSurfaceKey {
                kind: LayerSurfaceKind::Wayland,
                id: 42,
            },
            LayerSurfaceKey {
                kind: LayerSurfaceKind::Wayland,
                id: 42,
            }
        );
    }

    /// A Wayland object id and an X11 window id with the same number are
    /// different surfaces, not the same one.
    #[test]
    fn keys_differ_by_kind_or_id() {
        let wayland = LayerSurfaceKey {
            kind: LayerSurfaceKind::Wayland,
            id: 7,
        };
        assert_ne!(
            wayland,
            LayerSurfaceKey {
                kind: LayerSurfaceKind::X11,
                id: 7,
            }
        );
        assert_ne!(
            wayland,
            LayerSurfaceKey {
                kind: LayerSurfaceKind::Wayland,
                id: 8,
            }
        );
    }

    /// Keys are used as map keys by the compositor, so both fields must take
    /// part in the hash.
    #[test]
    fn a_key_can_key_a_map() {
        let mut seen = std::collections::HashMap::new();
        seen.insert(
            LayerSurfaceKey {
                kind: LayerSurfaceKind::Wayland,
                id: 7,
            },
            "wayland",
        );
        seen.insert(
            LayerSurfaceKey {
                kind: LayerSurfaceKind::X11,
                id: 7,
            },
            "x11",
        );
        assert_eq!(seen.len(), 2);
        assert_eq!(
            seen.get(&LayerSurfaceKey {
                kind: LayerSurfaceKind::X11,
                id: 7,
            }),
            Some(&"x11")
        );
    }
}
