//! What a layer-captured surface is named by, and how that name reaches the
//! compositor.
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
//!
//! # The registry message
//!
//! ```text
//! offset  0  magic u32 LE    0x4C59_5231, "LYR1"
//! offset  4  kind u8         LayerSurfaceKind: 1 Wayland, 2 X11
//! offset  5  state u8        1 added, 2 removed, 3 format
//! offset  6  reserved u16    must be 0
//! offset  8  id u32 LE       the native surface id
//! ```
//!
//! Twelve bytes for `Added` and `Removed`: a surface entered the compositor's
//! registry or left it. `Format` is twenty-eight bytes — the same twelve-byte
//! header followed by the picture the surface's encoder produces:
//!
//! ```text
//! offset 12  codec u16 LE    the v4 codec id
//! offset 14  reserved u16    must be 0
//! offset 16  width u32 LE
//! offset 20  height u32 LE
//! offset 24  fps u16 LE
//! offset 26  bit_depth u8    bits per component
//! offset 27  chroma u8       the chroma format id
//! ```
//!
//! There is no pid in the message. The
//! sending process is named by the kernel's `SCM_CREDENTIALS`, which a socket
//! with `SO_PASSCRED` attaches to every datagram it receives, because a pid a
//! sender writes for itself is a claim and the compositor attributes frames to
//! it.
//!
//! The state is separate from the kind rather than folded into it: a kind
//! answers "which window system names this surface" and a state answers "did
//! it arrive or leave", and a wire that mixed them would need a new kind byte
//! for every event a later version adds.
//!
//! [`default_socket_path`] is the one definition of where the socket lives, so
//! the compositor that binds it and the layer that dials it cannot disagree.

use std::path::{Path, PathBuf};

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

/// The picture the encoder behind a layer surface produces.
///
/// Every field is the encoder's own: the codec it emits, the picture size it
/// was configured for, the frame rate it runs at, and the component depth and
/// chroma format it writes. A compositor does not derive any of this from a
/// client's profile — the layer may encode for a different client, or for no
/// client at all — and a default would advertise a picture that is not the one
/// on the wire. The type's wire form is shared with [`super::window_ipc`] so
/// the registry and the window IPC cannot describe the picture differently.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LayerFormat {
    /// The v4 codec id the encoder emits. Zero names no codec.
    pub codec_id: u16,
    /// Encoded picture width in pixels.
    pub width: u32,
    /// Encoded picture height in pixels.
    pub height: u32,
    /// Frames per second the encoder is configured to produce.
    pub fps: u16,
    /// Bits per component the encoder writes: 8, 10 or 12.
    pub bit_depth: u8,
    /// The chroma format id the encoder writes.
    pub chroma: u8,
}

// ── The wire ──────────────────────────────────────────────────────────────────

/// `"LYR1"` little-endian: the first four bytes of every registry datagram.
pub const LAYER_IPC_MAGIC: u32 = 0x4C59_5231;

/// The fixed width of an `Added` or `Removed` message: `magic(4) + kind(1) +
/// state(1) + reserved(2) + id(4)`.
///
/// A datagram of any other length for those states is refused. There is no
/// body and so no body length: the header is the message.
pub const LAYER_IPC_HEADER_LEN: usize = 12;

/// The fixed width of a `Format` message: the twelve-byte header followed by
/// `codec(2) + reserved(2) + width(4) + height(4) + fps(2) + bit_depth(1) +
/// chroma(1)`.
pub const LAYER_FORMAT_LEN: usize = LAYER_IPC_HEADER_LEN + 16;

/// A surface entered the registry.
pub const LAYER_STATE_ADDED: u8 = 1;
/// A surface left the registry.
pub const LAYER_STATE_REMOVED: u8 = 2;
/// A surface's encoder announced the picture it produces.
pub const LAYER_STATE_FORMAT: u8 = 3;

/// The file name of the layer registry socket.
pub const LAYER_SOCKET_FILE: &str = "nestri-layer.sock";

/// The registry socket the compositor binds and the capture layer dials.
///
/// `$XDG_RUNTIME_DIR/nestri-layer.sock`, or `/tmp/nestri-layer.sock` for a
/// process with no runtime directory. Both ends name this function rather than
/// spelling the path themselves: a path each side derived on its own would be
/// two facts that can disagree, and the failure would be a registry nothing
/// ever joins.
pub fn default_socket_path() -> PathBuf {
    socket_path_in(std::env::var_os("XDG_RUNTIME_DIR"))
}

/// [`default_socket_path`] with the environment injected, for the test.
fn socket_path_in(runtime_dir: Option<std::ffi::OsString>) -> PathBuf {
    match runtime_dir {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir).join(LAYER_SOCKET_FILE),
        _ => Path::new("/tmp").join(LAYER_SOCKET_FILE),
    }
}

/// One registry event: a named surface arrived, left, or reported the picture
/// its encoder produces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayerMessage {
    /// The surface now exists and its frames belong to the window that owns it.
    Added(LayerSurfaceKey),
    /// The surface is gone; the window keeps any other capture source it has.
    Removed(LayerSurfaceKey),
    /// The encoder that produces this surface's frames announced what it
    /// produces. Sent after `Added`, and again whenever the encoder re-inits
    /// with a different picture.
    Format(LayerSurfaceKey, LayerFormat),
}

impl LayerMessage {
    /// The surface this message is about.
    ///
    /// Every state names one surface, and the key is the same in each, so a
    /// reader that has already matched the state does not need to destructure
    /// the variant to find it.
    pub const fn key(&self) -> LayerSurfaceKey {
        match self {
            Self::Added(key) | Self::Removed(key) | Self::Format(key, _) => *key,
        }
    }

    /// This message's state byte.
    pub const fn state(&self) -> u8 {
        match self {
            Self::Added(_) => LAYER_STATE_ADDED,
            Self::Removed(_) => LAYER_STATE_REMOVED,
            Self::Format(_, _) => LAYER_STATE_FORMAT,
        }
    }
}

/// Encode one message into its fixed bytes.
///
/// Infallible: every message this type can hold has a form. The one value the
/// decoder refuses — an id of zero, which names no surface — is still written
/// here rather than made an error, because the capture layer's client refuses
/// to send it and a sender that bypasses the client must not be able to
/// produce a message this build would accept.
pub fn encode_layer_message(message: &LayerMessage) -> Vec<u8> {
    let key = message.key();
    let mut bytes = vec![0u8; LAYER_IPC_HEADER_LEN];
    bytes[0..4].copy_from_slice(&LAYER_IPC_MAGIC.to_le_bytes());
    bytes[4] = key.kind as u8;
    bytes[5] = message.state();
    // Bytes 6..8 are reserved and are already zero.
    bytes[8..12].copy_from_slice(&key.id.to_le_bytes());
    if let LayerMessage::Format(_, format) = message {
        bytes.resize(LAYER_FORMAT_LEN, 0);
        bytes[12..14].copy_from_slice(&format.codec_id.to_le_bytes());
        // Bytes 14..16 are reserved and are already zero.
        bytes[16..20].copy_from_slice(&format.width.to_le_bytes());
        bytes[20..24].copy_from_slice(&format.height.to_le_bytes());
        bytes[24..26].copy_from_slice(&format.fps.to_le_bytes());
        bytes[26] = format.bit_depth;
        bytes[27] = format.chroma;
    }
    bytes
}

/// Decode exactly one registry datagram.
///
/// `None` for every refusal: a length that is not the one its state defines (a
/// short message is not a smaller one, and trailing bytes are a second message
/// nobody framed), a magic that is not [`LAYER_IPC_MAGIC`], a kind or state
/// this build does not define, a nonzero reserved word, and an id of zero.
///
/// A registry treats a refusal as a dropped datagram, not as a failed socket:
/// the sender is another process's capture layer, and one malformed message
/// must not cost the compositor every surface announced after it.
pub fn decode_layer_message(bytes: &[u8]) -> Option<LayerMessage> {
    if bytes.len() < LAYER_IPC_HEADER_LEN {
        return None;
    }
    let magic = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    if magic != LAYER_IPC_MAGIC {
        return None;
    }
    let kind = match bytes[4] {
        1 => LayerSurfaceKind::Wayland,
        2 => LayerSurfaceKind::X11,
        _ => return None,
    };
    let state = bytes[5];
    if bytes[6] != 0 || bytes[7] != 0 {
        return None;
    }
    let id = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    if id == 0 {
        return None;
    }
    let key = LayerSurfaceKey { kind, id };
    match state {
        LAYER_STATE_ADDED => {
            (bytes.len() == LAYER_IPC_HEADER_LEN).then_some(LayerMessage::Added(key))
        }
        LAYER_STATE_REMOVED => {
            (bytes.len() == LAYER_IPC_HEADER_LEN).then_some(LayerMessage::Removed(key))
        }
        LAYER_STATE_FORMAT => {
            if bytes.len() != LAYER_FORMAT_LEN || bytes[14] != 0 || bytes[15] != 0 {
                return None;
            }
            let format = LayerFormat {
                codec_id: u16::from_le_bytes([bytes[12], bytes[13]]),
                width: u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]),
                height: u32::from_le_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]),
                fps: u16::from_le_bytes([bytes[24], bytes[25]]),
                bit_depth: bytes[26],
                chroma: bytes[27],
            };
            // A picture has a codec, a width and a height. Zero in any of them
            // names nothing a decoder could be attached to, so it is refused
            // here rather than stored as a binding the hub must guess around.
            if format.codec_id == 0 || format.width == 0 || format.height == 0 {
                return None;
            }
            Some(LayerMessage::Format(key, format))
        }
        _ => None,
    }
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

    // ── Message codec ─────────────────────────────────────────────────────

    /// Both states, both kinds, and every field at its documented offset: a
    /// round trip alone would pass with two fields swapped.
    #[test]
    fn a_layer_message_round_trips() {
        let added = LayerMessage::Added(LayerSurfaceKey {
            kind: LayerSurfaceKind::Wayland,
            id: 42,
        });
        let removed = LayerMessage::Removed(LayerSurfaceKey {
            kind: LayerSurfaceKind::X11,
            id: 7,
        });

        for message in [added, removed] {
            let bytes = encode_layer_message(&message);
            assert_eq!(bytes.len(), LAYER_IPC_HEADER_LEN);
            assert_eq!(
                decode_layer_message(&bytes),
                Some(message),
                "{message:?} survives the wire"
            );
        }

        let bytes = encode_layer_message(&added);
        assert_eq!(&bytes[0..4], &LAYER_IPC_MAGIC.to_le_bytes());
        assert_eq!(bytes[4], LayerSurfaceKind::Wayland as u8, "kind");
        assert_eq!(bytes[5], LAYER_STATE_ADDED, "state added");
        assert_eq!(&bytes[6..8], &[0, 0], "reserved is zero");
        assert_eq!(&bytes[8..12], &42u32.to_le_bytes(), "id");

        let bytes = encode_layer_message(&removed);
        assert_eq!(bytes[4], LayerSurfaceKind::X11 as u8, "kind");
        assert_eq!(bytes[5], LAYER_STATE_REMOVED, "state removed");
        assert_eq!(&bytes[8..12], &7u32.to_le_bytes(), "id");

        // The magic, byte for byte. The constant spells "LYR1" read as a word,
        // so on the wire — little-endian, like every field here — it reads in
        // the other order; the window IPC's "N4W1" has the same shape.
        assert_eq!(
            &encode_layer_message(&added)[0..4],
            &[0x31, 0x52, 0x59, 0x4C]
        );
    }

    /// The datagram is exactly one header. A short one has no id, and a longer
    /// one is a second message nobody framed.
    #[test]
    fn a_short_or_trailing_layer_message_is_refused() {
        let good = encode_layer_message(&LayerMessage::Added(LayerSurfaceKey {
            kind: LayerSurfaceKind::Wayland,
            id: 42,
        }));

        assert_eq!(decode_layer_message(&[]), None);
        for len in 1..LAYER_IPC_HEADER_LEN {
            assert_eq!(
                decode_layer_message(&good[..len]),
                None,
                "{len} bytes is short of the {LAYER_IPC_HEADER_LEN}-byte header"
            );
        }

        let mut trailing = good.to_vec();
        trailing.push(0x00);
        assert_eq!(decode_layer_message(&trailing), None, "a byte past the id");
        let mut long = good.to_vec();
        long.extend_from_slice(&good);
        assert_eq!(decode_layer_message(&long), None, "two messages in one");

        let mut bad_magic = good.clone();
        bad_magic[0] ^= 0xFF;
        assert_eq!(decode_layer_message(&bad_magic), None, "bad magic");

        // The untouched message still decodes: the refusals above are about
        // framing, not about the message shape.
        assert_eq!(
            decode_layer_message(&good),
            Some(LayerMessage::Added(LayerSurfaceKey {
                kind: LayerSurfaceKind::Wayland,
                id: 42,
            }))
        );
    }

    /// A kind, a state, or a reserved byte this build does not define. Each is
    /// refused rather than read as the nearest value it resembles.
    #[test]
    fn an_undefined_kind_state_or_reserved_byte_is_refused() {
        let good = encode_layer_message(&LayerMessage::Added(LayerSurfaceKey {
            kind: LayerSurfaceKind::Wayland,
            id: 42,
        }));

        for kind in [0u8, 3, 0xFF] {
            let mut bytes = good.clone();
            bytes[4] = kind;
            assert_eq!(decode_layer_message(&bytes), None, "kind {kind}");
        }

        for state in [0u8, 3, 4, 0xFF] {
            let mut bytes = good.clone();
            bytes[5] = state;
            assert_eq!(decode_layer_message(&bytes), None, "state {state}");
        }

        // Reserved bytes are the wire's promise that a later version can
        // define them; a value this build would ignore is not free to set.
        for at in [6usize, 7] {
            let mut bytes = good.clone();
            bytes[at] = 1;
            assert_eq!(decode_layer_message(&bytes), None, "reserved byte {at}");
        }
    }

    /// Surface id 0 names no surface on this wire, as on the control wire.
    #[test]
    fn a_layer_message_naming_no_surface_is_refused() {
        let mut bytes = encode_layer_message(&LayerMessage::Added(LayerSurfaceKey {
            kind: LayerSurfaceKind::X11,
            id: 7,
        }));
        bytes[8..12].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(decode_layer_message(&bytes), None);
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

    fn format() -> LayerFormat {
        LayerFormat {
            codec_id: 1,
            width: 1920,
            height: 1080,
            fps: 60,
            bit_depth: 8,
            chroma: 0,
        }
    }

    /// A `Format` names its surface and the encoder's picture, at the
    /// documented offsets. Its datagram is the header plus a sixteen-byte
    /// body; a short one is not a message with fewer fields.
    #[test]
    fn a_format_message_round_trips_and_refuses_a_short_body() {
        let key = LayerSurfaceKey {
            kind: LayerSurfaceKind::X11,
            id: 0x2a,
        };
        let message = LayerMessage::Format(key, format());
        let bytes = encode_layer_message(&message);

        assert_eq!(bytes.len(), LAYER_FORMAT_LEN);
        assert_eq!(bytes.len(), 28, "the documented datagram width");
        assert_eq!(&bytes[0..4], &LAYER_IPC_MAGIC.to_le_bytes());
        assert_eq!(bytes[4], LayerSurfaceKind::X11 as u8, "kind");
        assert_eq!(bytes[5], LAYER_STATE_FORMAT, "state format");
        assert_eq!(&bytes[6..8], &[0, 0], "header reserved is zero");
        assert_eq!(&bytes[8..12], &0x2au32.to_le_bytes(), "surface id");
        assert_eq!(&bytes[12..14], &1u16.to_le_bytes(), "codec id");
        assert_eq!(&bytes[14..16], &[0, 0], "body reserved is zero");
        assert_eq!(&bytes[16..20], &1920u32.to_le_bytes(), "width");
        assert_eq!(&bytes[20..24], &1080u32.to_le_bytes(), "height");
        assert_eq!(&bytes[24..26], &60u16.to_le_bytes(), "fps");
        assert_eq!(bytes[26], 8, "bit depth");
        assert_eq!(bytes[27], 0, "chroma");
        assert_eq!(decode_layer_message(&bytes), Some(message));

        // Every width other than the whole message is refused, in either
        // direction: a short body has no picture and a longer one is a second
        // message nobody framed.
        for len in (0..LAYER_FORMAT_LEN).chain(std::iter::once(LAYER_FORMAT_LEN + 1)) {
            let mut cut = bytes.clone();
            cut.resize(len, 0);
            if len < LAYER_IPC_HEADER_LEN {
                cut.truncate(len);
            }
            assert_eq!(
                decode_layer_message(&cut),
                None,
                "{len} bytes is not a {LAYER_FORMAT_LEN}-byte format message"
            );
        }

        // A nonzero body reserved word is refused: it is the wire's promise
        // that a later version can define it.
        for at in [14usize, 15] {
            let mut bad = bytes.clone();
            bad[at] = 1;
            assert_eq!(decode_layer_message(&bad), None, "reserved byte {at}");
        }

        // A format message naming no surface is refused, as every other state
        // is.
        let mut no_surface = bytes.clone();
        no_surface[8..12].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(decode_layer_message(&no_surface), None);
    }

    /// A format must name a codec and a picture. Zero in any of those is not a
    /// smaller picture — it is a binding with nothing behind it — so it is
    /// refused, not stored.
    #[test]
    fn a_zero_codec_or_extent_is_refused() {
        let key = LayerSurfaceKey {
            kind: LayerSurfaceKind::Wayland,
            id: 42,
        };

        for (codec_id, width, height) in [(0u16, 1920u32, 1080u32), (1, 0, 1080), (1, 1920, 0)] {
            let bytes = encode_layer_message(&LayerMessage::Format(
                key,
                LayerFormat {
                    codec_id,
                    width,
                    height,
                    fps: 60,
                    bit_depth: 8,
                    chroma: 0,
                },
            ));
            assert_eq!(
                decode_layer_message(&bytes),
                None,
                "codec {codec_id}, {width}x{height} names no picture"
            );
        }

        // The same fields, all non-zero, still decode: the refusals above are
        // about the zero, not about the message shape.
        let good = encode_layer_message(&LayerMessage::Format(key, format()));
        assert_eq!(
            decode_layer_message(&good),
            Some(LayerMessage::Format(key, format()))
        );
    }

    /// A message names its surface and its state without the reader having to
    /// re-derive either from the variant.
    #[test]
    fn a_message_names_its_key_and_state() {
        let key = LayerSurfaceKey {
            kind: LayerSurfaceKind::Wayland,
            id: 42,
        };
        assert_eq!(LayerMessage::Added(key).key(), key);
        assert_eq!(LayerMessage::Removed(key).key(), key);
        assert_eq!(LayerMessage::Format(key, format()).key(), key);
        assert_eq!(LayerMessage::Added(key).state(), LAYER_STATE_ADDED);
        assert_eq!(LayerMessage::Removed(key).state(), LAYER_STATE_REMOVED);
        assert_eq!(
            LayerMessage::Format(key, format()).state(),
            LAYER_STATE_FORMAT
        );
    }

    /// The socket lives in the per-user runtime directory; `/tmp` is only for
    /// a process that has no runtime directory. Both ends derive it here.
    #[test]
    fn the_registry_socket_lives_in_the_runtime_directory() {
        assert_eq!(
            socket_path_in(Some("/run/user/1000".into())),
            PathBuf::from("/run/user/1000/nestri-layer.sock")
        );
        assert_eq!(
            socket_path_in(None),
            PathBuf::from("/tmp/nestri-layer.sock")
        );
        assert_eq!(
            socket_path_in(Some("".into())),
            PathBuf::from("/tmp/nestri-layer.sock"),
            "an empty variable names no runtime directory"
        );
    }
}
