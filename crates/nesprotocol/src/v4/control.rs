//! Control messages and the window catalog.
//!
//! Everything that is not media travels here: the handshake's `Hello`, catalog
//! updates (`WindowOpened`, `WindowChanged`, `WindowClosed`, `PrimaryChanged`),
//! subscriptions, stream assignments, receiver reports, bitrate requests,
//! keyframe requests, clock probes, typed errors, and the Plan 3B input and
//! control-lease messages. It is the reliable side of the session; no media
//! payload belongs in any of it.
//!
//! # Envelope
//!
//! A control message is one [`Envelope`] whose `kind` is the message's
//! discriminator from `0x0100..=0x01FF` and whose body is a TLV list:
//!
//! ```text
//! kind = 0x0100..=0x01FF      one per ControlMessage variant
//! flags                       request/response, set by the caller
//! body                        tag: u16, length: u16, value
//! ```
//!
//! A request and its response share a kind and differ in the envelope's
//! [`FLAG_REQUEST`](super::wire::FLAG_REQUEST) /
//! [`FLAG_RESPONSE`](super::wire::FLAG_RESPONSE) bits. That is why
//! [`encode_control_message`] writes flags 0 and returns the envelope: whether
//! a message is a request or an answer is the caller's question, not a
//! property of the body.
//!
//! A message kind this build does not define is not an error:
//! [`decode_control_message`] returns [`DecodedControl::Unknown`] carrying the
//! kind and flags, and the caller decides whether it answers a request it made.
//! A *known* message with a malformed body is still refused.
//!
//! # Tag blocks
//!
//! Every top-level body field is in the general control block
//! `0x0262..=0x7FFF`. The values `0x0100..=0x01FF` above are envelope kinds,
//! not tags, and reserve no tags. Nested records keep their own tags inside one
//! length-delimited value, so nothing from a descriptor, report or audio block
//! is ever spliced into the outer body:
//!
//! ```text
//! 0x0262  Hello::version (u16)
//! 0x0263  Hello::features (u64)
//! 0x0264  Hello::profile (one 20-byte fixed record)
//! 0x026D  WindowInfo (one nested TAG_WINDOW_INFO TLV list)
//! 0x026E  WindowInfo::id (u64)
//! 0x026F  WindowInfo::title (UTF-8)
//! 0x0270  WindowInfo::app_id (UTF-8, absent for none)
//! 0x0271  WindowInfo::role (u8)
//! 0x0272  WindowInfo::width (u32)
//! 0x0273  WindowInfo::height (u32)
//! 0x0274  WindowInfo::focused (flag)
//! 0x0275  WindowInfo::fullscreen (flag)
//! 0x0276  WindowInfo::primary (flag)
//! 0x0277  WindowInfo::sources (u8 bitmask)
//! 0x0278  WindowInfo::has_overlays (flag)
//! 0x0279  PrimaryChanged::window (u64, absent for none)
//! 0x027A  the window a message is about (u64)
//! 0x027B  Subscribe::profile (one 20-byte fixed record)
//! 0x027C  the stream a message is about (u16)
//! 0x027D  StreamAssigned::descriptor (nested StreamDescriptor)
//! 0x027E  BitrateUpdate::bitrate_kbps (u32)
//! 0x027F  Error::code (u16)
//! 0x0280  Error::message (UTF-8)
//! 0x0281  ReceiverReport (nested body from `v4::report`)
//! 0x0282  ClockProbe (fixed 40-byte value from `v4::clock`)
//! 0x0283  InputHello/KeyInput::mode (u8, an `InputMode`)
//! 0x0284  InputHello::capabilities (u16 bitmask)
//! 0x0285  InputHello::client_layout (UTF-8, absent for none)
//! 0x0286  KeyInput::action (u8, a `KeyAction`)
//! 0x0287  KeyInput::symbol (u32, XKB keysym)
//! 0x0288  KeyInput::usage (u16, USB HID usage)
//! 0x0289  KeyInput::modifiers (u16 bitmask)
//! 0x028A  KeyInput::text (UTF-8, absent when nothing is committed)
//! 0x028B  PointerInput::x (u32, millionths)
//! 0x028C  PointerInput::y (u32, millionths)
//! 0x028D  PointerInput::kind (u8, a `PointerKind`)
//! 0x028E  PointerInput::button (u8)
//! 0x028F  PointerInput::amount (i32, thousandths of a scroll step)
//! 0x0290  ControlRequested::request_id (u64, assigned by the host)
//! 0x0291  ControlRequested::requester_label (UTF-8, absent for none)
//! 0x0292  ControlGranted::controller_label (UTF-8, absent for none)
//! 0x0293  ControlGranted::lease (u64)
//! 0x0294  ControlReleased::reason (u16)
//! 0x0295  InputRejected::reason (u16)
//! 0x0296  ControlDecision::accept (flag)
//! 0x0297  ControlRejected::reason (u16)
//! 0x0298  CursorPresence::connection (u64, host-assigned; 0 from a client)
//! 0x0299  CursorPresence::window (u32)
//! 0x029A  CursorPresence::x (u32, millionths)
//! 0x029B  CursorPresence::y (u32, millionths)
//! 0x029C  CursorPresence::buttons (u8 bitmask)
//! 0x029D  CursorPresence::removed (flag)
//! ```
//!
//! [`ClientProfile`] is **fixed-layout**: the value of `0x0264` / `0x027B` is
//! exactly [`CLIENT_PROFILE_LEN`] bytes with no TLV tags of its own:
//!
//! ```text
//! offset  0  codec_id u16
//! offset  2  bit_depth u8
//! offset  3  chroma u8
//! offset  4  width u32
//! offset  8  height u32
//! offset 12  fps u16
//! offset 14  initial_bitrate_kbps u32
//! offset 18  audio_layouts u16
//! ```
//!
//! [`TAG_STREAM_DESCRIPTOR`] is one length-delimited TLV value holding the
//! descriptor's own TLV list. The descriptor's wrapper tags
//! (`0x0260..=0x0261`) and its audio/video fields stay inside that value; a
//! reader that flattened them into this body would let a descriptor field
//! collide with a control field.
//!
//! # What is refused
//!
//! Window id 0 and stream id 0 name nothing, so a message that carries either
//! is refused on encode and decode. A [`ClientProfile`] with zero codec, bit
//! depth, width, height, frame rate or initial bitrate describes no picture and
//! is refused. A stream assignment whose
//! descriptor names a different stream, or a video descriptor whose window is
//! not the message's window, is contradictory and refused. Flags are 0 or 1
//! only. A pointer coordinate above
//! [`POINTER_COORDINATE_MAX`] is outside
//! the window and refused rather than clamped. An input mode, key action or
//! pointer kind byte this build does not name is refused rather than read as
//! the first variant, since the fields mean different things per mode. The
//! reserved bit 0 of `audio_layouts` is masked off rather than refused.
//!
//! Unknown *tags* are still skipped: a later peer's field is not a reason to
//! refuse a message whose known fields are all present.

use super::WireError;
use super::audio::{
    LAYOUT_ID_CUSTOM, LAYOUT_ID_STEREO, LAYOUT_ID_SURROUND_51, LAYOUT_ID_SURROUND_71,
};
use super::clock::{CLOCK_PROBE_LEN, ClockProbe, decode_clock_probe, encode_clock_probe};
use super::ids::{StreamId, WindowId};
use super::input::{
    CursorPresence, InputMode, KeyAction, KeyInput, POINTER_COORDINATE_MAX, PointerInput,
    PointerKind,
};
use super::media::{StreamDescriptor, decode_stream_descriptor, encode_stream_descriptor};
use super::report::{ReceiverReport, decode_receiver_report, encode_receiver_report};
use super::wire::{Envelope, MAX_CONTROL_BODY, Tlv, find_tlv, put_tlv, read_tlvs};

// ── Stream assignment sentinels ─────────────────────────────────

/// The window id that names the session audio mix, not a window.
///
/// A [`ControlMessage::StreamAssigned`] carries this id when it assigns the one
/// session-scoped audio stream: there is no window to subscribe to, and the
/// client stores the route with no window. It is a sentinel, not a catalog id —
/// no `WindowInfo` is ever opened for it — and only an audio descriptor may use
/// it. A video descriptor at this id is carried by the wire but rejected by the
/// client and counted as an ignored assignment.
pub const AUDIO_WINDOW: WindowId = 0;

// ── Message kinds (envelope discriminators), 0x0100..=0x01FF ────

/// `Hello`: the handshake's version, feature mask and decode profile.
pub const KIND_HELLO: u16 = 0x0100;
/// `WindowOpened`: a window entered the catalog.
pub const KIND_WINDOW_OPENED: u16 = 0x0101;
/// `WindowChanged`: a catalogued window's metadata changed.
pub const KIND_WINDOW_CHANGED: u16 = 0x0102;
/// `WindowClosed`: a window left the catalog.
pub const KIND_WINDOW_CLOSED: u16 = 0x0103;
/// `PrimaryChanged`: the host's primary-window hint moved or cleared.
pub const KIND_PRIMARY_CHANGED: u16 = 0x0104;
/// `Subscribe`: a client wants a window at a profile.
pub const KIND_SUBSCRIBE: u16 = 0x0105;
/// `Unsubscribe`: a client no longer wants a window.
pub const KIND_UNSUBSCRIBE: u16 = 0x0106;
/// `StreamAssigned`: a window's stream and its descriptor.
pub const KIND_STREAM_ASSIGNED: u16 = 0x0107;
/// `ReceiverReport`: measured per-stream levels.
pub const KIND_RECEIVER_REPORT: u16 = 0x0108;
/// `BitrateUpdate`: a new bitrate target for one window's stream.
pub const KIND_BITRATE_UPDATE: u16 = 0x0109;
/// `ClockProbe`: four timestamps for a one-way delay bound.
pub const KIND_CLOCK_PROBE: u16 = 0x010A;
/// `Error`: a typed refusal with a human-readable message.
pub const KIND_ERROR: u16 = 0x010B;
/// `RequestKeyframe`: a client asks for a keyframe on one assigned stream.
pub const KIND_REQUEST_KEYFRAME: u16 = 0x010C;
/// `InputHello`: a client's key mode, capabilities and layout tag.
pub const KIND_INPUT_HELLO: u16 = 0x010D;
/// `ControlRequest`: a viewer asks for a window's input lease.
pub const KIND_CONTROL_REQUEST: u16 = 0x010E;
/// `ControlRequested`: the host relays a request to the current controller.
pub const KIND_CONTROL_REQUESTED: u16 = 0x010F;
/// `ControlDecision`: the controller accepts or declines a relayed request.
pub const KIND_CONTROL_DECISION: u16 = 0x0110;
/// `ControlGranted`: a window's lease now belongs to one client.
pub const KIND_CONTROL_GRANTED: u16 = 0x0111;
/// `ControlReleased`: a lease ended, with its reason.
pub const KIND_CONTROL_RELEASED: u16 = 0x0112;
/// `KeyInput`: one keyboard event for a window.
pub const KIND_KEY_INPUT: u16 = 0x0113;
/// `PointerInput`: one pointer event for a window.
pub const KIND_POINTER_INPUT: u16 = 0x0114;
/// `InputRejected`: the host refused input and names why.
pub const KIND_INPUT_REJECTED: u16 = 0x0115;
/// `ControlRejected`: the host refused a lease request and names why.
pub const KIND_CONTROL_REJECTED: u16 = 0x0116;
/// `CursorPresence`: one connection's pointer position on one window.
pub const KIND_CURSOR_PRESENCE: u16 = 0x0117;

// ── General control fields, 0x0262..=0x7FFF ─────────────────────

/// Tag for [`ControlMessage::Hello`]'s wire version (`u16`).
pub const TAG_HELLO_VERSION: u16 = 0x0262;
/// Tag for `Hello`'s required-feature mask (`u64`).
pub const TAG_HELLO_FEATURES: u16 = 0x0263;
/// Tag carrying the handshake's [`ClientProfile`] as one fixed 20-byte value.
pub const TAG_HELLO_PROFILE: u16 = 0x0264;

/// The wire length of a [`ClientProfile`] record.
///
/// Fixed-layout: `codec(2) + depth(1) + chroma(1) + width(4) + height(4) +
/// fps(2) + bitrate(4) + layouts(2)`. A value of any other length is refused;
/// it is not a shorter profile.
pub const CLIENT_PROFILE_LEN: usize = 20;

/// Tag wrapping one [`WindowInfo`] as a nested TLV list.
///
/// Both `WindowOpened` and `WindowChanged` carry the record this way, so the
/// catalog's fields cannot be mistaken for the fields of the message around
/// them. The value is a TLV list of the `TAG_WINDOW_*` fields below.
pub const TAG_WINDOW_INFO: u16 = 0x026D;
/// Tag for [`WindowInfo::id`] (`u64`). Never zero.
pub const TAG_WINDOW_ID: u16 = 0x026E;
/// Tag for [`WindowInfo::title`] (UTF-8).
pub const TAG_WINDOW_TITLE: u16 = 0x026F;
/// Tag for [`WindowInfo::app_id`] (UTF-8; absent when the host has none).
pub const TAG_WINDOW_APP_ID: u16 = 0x0270;
/// Tag for [`WindowInfo::role`] (`u8`, a [`WindowRole`]).
pub const TAG_WINDOW_ROLE: u16 = 0x0271;
/// Tag for [`WindowInfo::width`] (`u32`).
pub const TAG_WINDOW_WIDTH: u16 = 0x0272;
/// Tag for [`WindowInfo::height`] (`u32`).
pub const TAG_WINDOW_HEIGHT: u16 = 0x0273;
/// Tag for [`WindowInfo::focused`] (flag).
pub const TAG_WINDOW_FOCUSED: u16 = 0x0274;
/// Tag for [`WindowInfo::fullscreen`] (flag).
pub const TAG_WINDOW_FULLSCREEN: u16 = 0x0275;
/// Tag for [`WindowInfo::primary`] (flag).
pub const TAG_WINDOW_PRIMARY: u16 = 0x0276;
/// Tag for [`WindowInfo::sources`] (`u8` bitmask).
pub const TAG_WINDOW_SOURCES: u16 = 0x0277;
/// Tag for [`WindowInfo::has_overlays`] (flag).
pub const TAG_WINDOW_HAS_OVERLAYS: u16 = 0x0278;

/// Tag for the window `PrimaryChanged` points at (`u64`).
///
/// Absent means "no primary hint", which is [`ControlMessage::PrimaryChanged`]
/// with `None`. An absent tag is not window 0.
pub const TAG_PRIMARY_WINDOW: u16 = 0x0279;

/// Tag for the window a subscription or stream message is about (`u64`).
pub const TAG_MESSAGE_WINDOW: u16 = 0x027A;
/// Tag wrapping a subscribe request's [`ClientProfile`] as one fixed 20-byte
/// value.
pub const TAG_SUBSCRIBE_PROFILE: u16 = 0x027B;

/// Tag for [`ControlMessage::StreamAssigned`]'s stream id (`u16`). Never zero.
pub const TAG_MESSAGE_STREAM: u16 = 0x027C;
/// Tag wrapping a [`StreamDescriptor`] as one nested, length-delimited TLV list.
pub const TAG_STREAM_DESCRIPTOR: u16 = 0x027D;

/// Tag for `BitrateUpdate`'s target (`u32`, kbit/s).
pub const TAG_BITRATE_KBPS: u16 = 0x027E;
/// Tag for `Error`'s code (`u16`).
pub const TAG_ERROR_CODE: u16 = 0x027F;
/// Tag for `Error`'s human-readable message (UTF-8).
pub const TAG_ERROR_MESSAGE: u16 = 0x0280;

/// Tag wrapping a [`ReceiverReport`] as one nested TLV list.
pub const TAG_RECEIVER_REPORT: u16 = 0x0281;
/// Tag carrying a [`ClockProbe`]'s fixed 40-byte value.
pub const TAG_CLOCK_PROBE: u16 = 0x0282;

/// Tag for an input message's [`InputMode`] (`u8`).
pub const TAG_INPUT_MODE: u16 = 0x0283;
/// Tag for `InputHello`'s capability bitmask (`u16`).
pub const TAG_INPUT_CAPABILITIES: u16 = 0x0284;
/// Tag for `InputHello`'s diagnostic layout tag (UTF-8, absent for none).
///
/// Free-form and for diagnostics only: the host routes by keysym or HID usage,
/// never by trusting this string.
pub const TAG_INPUT_CLIENT_LAYOUT: u16 = 0x0285;
/// Tag for a key's [`KeyAction`] (`u8`).
pub const TAG_INPUT_ACTION: u16 = 0x0286;
/// Tag for [`KeyInput::symbol`] (`u32`, XKB
/// keysym).
pub const TAG_KEY_SYMBOL: u16 = 0x0287;
/// Tag for [`KeyInput::usage`] (`u16`, USB HID
/// usage).
pub const TAG_KEY_USAGE: u16 = 0x0288;
/// Tag for a key's modifier bitmask (`u16`).
pub const TAG_INPUT_MODIFIERS: u16 = 0x0289;
/// Tag for [`KeyInput::text`] (UTF-8; absent
/// when the key commits nothing).
pub const TAG_KEY_TEXT: u16 = 0x028A;
/// Tag for a pointer's horizontal position (`u32`, millionths).
pub const TAG_POINTER_X: u16 = 0x028B;
/// Tag for a pointer's vertical position (`u32`, millionths).
pub const TAG_POINTER_Y: u16 = 0x028C;
/// Tag for a pointer's [`PointerKind`] (`u8`).
pub const TAG_POINTER_KIND: u16 = 0x028D;
/// Tag for a pointer's button number (`u8`).
pub const TAG_POINTER_BUTTON: u16 = 0x028E;
/// Tag for a pointer's scroll amount (`i32`, thousandths of a step).
pub const TAG_POINTER_AMOUNT: u16 = 0x028F;
/// Tag for a control request's id (`u64`), assigned by the host.
pub const TAG_REQUEST_ID: u16 = 0x0290;
/// Tag for the requester's display label (UTF-8, absent for none).
pub const TAG_REQUESTER_LABEL: u16 = 0x0291;
/// Tag for the controller's display label (UTF-8, absent for none).
pub const TAG_CONTROLLER_LABEL: u16 = 0x0292;
/// Tag for a grant's lease number (`u64`).
pub const TAG_CONTROL_LEASE: u16 = 0x0293;
/// Tag for a release's reason (`u16`).
pub const TAG_RELEASE_REASON: u16 = 0x0294;
/// Tag for an input rejection's reason (`u16`).
pub const TAG_REJECT_REASON: u16 = 0x0295;
/// Tag for a control decision's verdict (flag: 1 accept, 0 decline).
pub const TAG_DECISION_ACCEPT: u16 = 0x0296;
/// Tag for a control rejection's reason (`u16`).
pub const TAG_REQUEST_REJECT_REASON: u16 = 0x0297;
/// Tag for [`CursorPresence::connection`] (`u64`).
pub const TAG_CURSOR_CONNECTION: u16 = 0x0298;
/// Tag for [`CursorPresence::window`] (`u32`).
pub const TAG_CURSOR_WINDOW: u16 = 0x0299;
/// Tag for [`CursorPresence::x`] (`u32`, millionths).
pub const TAG_CURSOR_X: u16 = 0x029A;
/// Tag for [`CursorPresence::y`] (`u32`, millionths).
pub const TAG_CURSOR_Y: u16 = 0x029B;
/// Tag for [`CursorPresence::buttons`] (`u8` bitmask).
pub const TAG_CURSOR_BUTTONS: u16 = 0x029C;
/// Tag for [`CursorPresence::removed`] (flag: 1 means the cursor left).
pub const TAG_CURSOR_REMOVED: u16 = 0x029D;

// ── Audio layout capabilities ───────────────────────────────────

/// [`ClientProfile::audio_layouts`] bit for layout id 1 (stereo).
///
/// The mask's bit N (1..=15) means "layout id N is supported". Bit 15 also
/// stands for the custom layout (`0xFFFF`), which has no id-shaped bit of its
/// own. Bit 0 is reserved: it names no layout and is masked off, never refused,
/// so an all-ones mask is accepted.
pub const AUDIO_LAYOUT_STEREO: u16 = 1 << LAYOUT_ID_STEREO;
/// Bit for layout id 2 (5.1).
pub const AUDIO_LAYOUT_SURROUND_51: u16 = 1 << LAYOUT_ID_SURROUND_51;
/// Bit for layout id 3 (7.1).
pub const AUDIO_LAYOUT_SURROUND_71: u16 = 1 << LAYOUT_ID_SURROUND_71;
/// Bit 15: the client can decode the custom speaker layout (`0xFFFF`).
pub const AUDIO_LAYOUT_CUSTOM: u16 = 1 << 15;
/// Bit 0: reserved. It names no layout and is masked off on encode and decode.
pub const AUDIO_LAYOUT_RESERVED: u16 = 1 << 0;

/// The mask bit for a speaker-layout id, or `None` when no bit exists.
///
/// Layout ids are 1-based. Ids 1..=15 use bit N; the custom layout
/// ([`LAYOUT_ID_CUSTOM`]) uses bit 15, the same bit as id 15. Layout id 0 has
/// no bit.
pub const fn audio_layout_bit(layout_id: u16) -> Option<u16> {
    if layout_id == LAYOUT_ID_CUSTOM {
        Some(AUDIO_LAYOUT_CUSTOM)
    } else if layout_id == 0 || layout_id > 15 {
        None
    } else {
        Some(1 << layout_id)
    }
}

/// Whether a client's `audio_layouts` mask includes the given layout id.
pub const fn supports_audio_layout(mask: u16, layout_id: u16) -> bool {
    match audio_layout_bit(layout_id) {
        Some(bit) => mask & bit != 0,
        None => false,
    }
}

/// A mask with the reserved bit cleared, as it travels and as it decodes.
const fn canonical_audio_layouts(mask: u16) -> u16 {
    mask & !AUDIO_LAYOUT_RESERVED
}

// ── Catalog types ───────────────────────────────────────────────

/// Where a window's pixels can be captured from.
///
/// A bitmask because a window may offer both sources and the broker chooses by
/// completeness. Bits this build does not know are preserved rather than
/// cleared: a future source must survive a client that does not use it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct CaptureSources(u8);

impl CaptureSources {
    /// No usable source. A catalogued window can still be in this state.
    pub const NONE: Self = Self(0);
    /// The compositor holds a committed buffer for the window.
    pub const COMPOSITOR: Self = Self(0b0000_0001);
    /// The implicit capture layer can intercept the window's swapchain.
    pub const LAYER: Self = Self(0b0000_0010);
    /// Every source this build names.
    pub const KNOWN: Self = Self(Self::COMPOSITOR.0 | Self::LAYER.0);

    /// A mask from its wire byte. Unknown bits are kept.
    pub const fn from_bits(bits: u8) -> Self {
        Self(bits)
    }

    /// The mask as its wire byte.
    pub const fn bits(self) -> u8 {
        self.0
    }

    /// Whether every bit of `other` is set here.
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// Whether any bit of `other` is set here.
    pub const fn intersects(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }

    /// Whether no source is set.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// The union of two masks.
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// This mask without the bits `other` names.
    pub const fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }
}

impl core::ops::BitOr for CaptureSources {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        self.union(rhs)
    }
}

/// A window's role, as the compositor reports it.
///
/// Roles this build does not name decode as [`WindowRole::Unknown`] carrying
/// the original byte. A later role is therefore visible to a forwarding peer
/// instead of being dropped or guessed into `Regular`.
///
/// Decoded roles are always canonical: `from_byte` maps 0, 1 and 2 to the
/// named variants and every other byte to `Unknown(byte)`. The enum can still
/// hold `Unknown(0)`, `Unknown(1)` or `Unknown(2)`, but encode normalizes those
/// to the named role, so they are not stable states.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WindowRole {
    /// An ordinary application window.
    Regular,
    /// A dialog owned by another window.
    Dialog,
    /// A popup, menu or tooltip.
    Popup,
    /// A role this build does not name, as its wire byte.
    Unknown(u8),
}

impl WindowRole {
    /// The role's wire byte: 0 regular, 1 dialog, 2 popup, otherwise verbatim.
    pub const fn to_byte(self) -> u8 {
        match self {
            Self::Regular => 0,
            Self::Dialog => 1,
            Self::Popup => 2,
            Self::Unknown(byte) => byte,
        }
    }

    /// The role a byte names; 0, 1 and 2 are named, everything else is
    /// [`WindowRole::Unknown`] with that byte.
    pub const fn from_byte(byte: u8) -> Self {
        match byte {
            0 => Self::Regular,
            1 => Self::Dialog,
            2 => Self::Popup,
            other => Self::Unknown(other),
        }
    }
}

/// One catalog entry: identity, display metadata and capture availability.
///
/// This is a hint for selection and a source of titles. Pixels never travel on
/// it; the catalog says which sources exist, not what they contain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowInfo {
    /// Stable for the session. Never zero, never reused.
    pub id: WindowId,
    /// The window's title, as UTF-8. May be empty before the first frame.
    pub title: String,
    /// The application id, when the host has one.
    pub app_id: Option<String>,
    /// The window's role.
    pub role: WindowRole,
    /// The window's logical width in pixels.
    pub width: u32,
    /// The window's logical height in pixels.
    pub height: u32,
    /// Whether the window currently has focus.
    pub focused: bool,
    /// Whether the window is fullscreen.
    pub fullscreen: bool,
    /// Whether the host currently considers this its primary candidate.
    pub primary: bool,
    /// Which capture sources are available.
    pub sources: CaptureSources,
    /// Whether the window has subsurfaces, popups or overlays.
    ///
    /// When true the compositor buffer is the complete picture and the layer
    /// path must not be chosen for the main surface alone.
    pub has_overlays: bool,
}

/// What a client can decode, negotiated once per session.
///
/// This is a **fixed-layout** record: on the wire it is exactly
/// [`CLIENT_PROFILE_LEN`] bytes, one TLV value with no tags of its own. A
/// value of any other length is refused rather than reinterpreted. Codec, bit
/// depth and chroma are ids, not interpretations: this module does not know
/// what a codec id means.
///
/// The profile is fixed for the session once negotiated. Only the bitrate
/// target moves, and it moves through [`ControlMessage::BitrateUpdate`], never
/// by re-sending a profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientProfile {
    /// The client's chosen codec id.
    pub codec_id: u16,
    /// Bits per component the client decodes: 8, 10, 12.
    pub bit_depth: u8,
    /// The chroma format id the client decodes, opaque here.
    pub chroma: u8,
    /// Decode width in pixels. Never zero.
    pub width: u32,
    /// Decode height in pixels. Never zero.
    pub height: u32,
    /// Decode frame rate. Never zero.
    pub fps: u16,
    /// The bitrate the client proposes to start at, in kbit/s.
    pub initial_bitrate_kbps: u32,
    /// A bitmask of supported audio layout ids: bit N (1..=15) means layout id
    /// N, and bit 15 also means the custom layout.
    ///
    /// Bit 0 is reserved and is masked off when the profile is encoded and
    /// decoded, so `0xFFFF` (all layouts) is accepted and reads back as
    /// `0xFFFE`. The host picks a layout from this mask instead of downmixing
    /// silently.
    pub audio_layouts: u16,
}

/// One control message.
///
/// Media never travels in one of these. The variants cover the handshake, the
/// window catalog, subscriptions, assignments, measurements, bitrate requests,
/// clock probes and typed errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlMessage {
    /// The handshake's opening message: version, required features, profile.
    Hello {
        /// The wire version the client speaks.
        version: u16,
        /// The feature mask the client implements.
        features: u64,
        /// The client's decode profile.
        profile: ClientProfile,
    },
    /// A window entered the catalog.
    WindowOpened(WindowInfo),
    /// A catalogued window's metadata changed.
    WindowChanged(WindowInfo),
    /// A window left the catalog.
    WindowClosed(WindowId),
    /// The host's primary-window hint moved, or was cleared.
    PrimaryChanged(Option<WindowId>),
    /// A client wants a window encoded at a profile.
    Subscribe {
        /// The window to subscribe to.
        window: WindowId,
        /// The profile to encode it at.
        profile: ClientProfile,
    },
    /// A client no longer wants a window.
    Unsubscribe {
        /// The window to stop.
        window: WindowId,
    },
    /// A window's stream and the descriptor that describes it.
    StreamAssigned {
        /// The window the stream shows, or [`AUDIO_WINDOW`] for the session
        /// audio mix. Audio at a non-zero window is a window route; video may
        /// not use the sentinel.
        window: WindowId,
        /// The stream id the client should expect in media headers.
        stream: StreamId,
        /// The stream's codec, profile and FEC, as one nested value.
        descriptor: StreamDescriptor,
    },
    /// Measured per-stream levels. Never a decision.
    ReceiverReport(ReceiverReport),
    /// A new bitrate target for one window's stream.
    ///
    /// The profile — codec, depth, chroma, resolution, FPS — does not move with
    /// it. There is no variant here that changes a profile mid-session.
    BitrateUpdate {
        /// The window whose stream changes.
        window: WindowId,
        /// The new target in kbit/s.
        bitrate_kbps: u32,
    },
    /// Four timestamps for a one-way delay bound.
    ClockProbe(ClockProbe),
    /// A typed refusal with a human-readable message.
    Error {
        /// The refusal's code.
        code: u16,
        /// The message, as UTF-8.
        message: String,
    },
    /// A client asks the host to emit a keyframe for one assigned stream.
    ///
    /// The stream is named in full — `(window, stream)` — so the host routes
    /// the request to exactly one encode session and never to a sibling on the
    /// same window. It changes no profile and no target.
    RequestKeyframe {
        /// The window whose stream should start with a keyframe.
        window: WindowId,
        /// The assigned stream id the request is about. Never zero.
        stream: StreamId,
    },
    /// How this connection will send keys, and what it can do.
    ///
    /// Sent once per connection. It grants nothing: a client is still a viewer
    /// until a `ControlGranted` names it. The layout tag is diagnostics — the
    /// host routes by keysym or HID usage, never by parsing it.
    InputHello {
        /// Logical keysyms or physical HID usages.
        mode: InputMode,
        /// A bitmask of [`INPUT_CAP_TEXT`](super::input::INPUT_CAP_TEXT) and
        /// its siblings.
        capabilities: u16,
        /// The client's own layout tag, for a human reading a log. Absent when
        /// the client has none.
        client_layout: Option<String>,
    },
    /// A viewer asks for one window's input lease.
    ControlRequest {
        /// The window the requester wants to drive.
        window: WindowId,
    },
    /// The host relays a request to the window's current controller.
    ///
    /// This is the only message that tells a controller somebody else is
    /// asking; the requester never addresses the controller directly.
    ControlRequested {
        /// The window the request is about.
        window: WindowId,
        /// The id the host assigned to this request, echoed in the decision.
        request_id: u64,
        /// A display label for the requester, when it has one.
        requester_label: Option<String>,
    },
    /// The current controller accepts or declines a relayed request.
    ControlDecision {
        /// The `request_id` from the `ControlRequested` this answers.
        request_id: u64,
        /// True to hand the lease over, false to keep it.
        accept: bool,
    },
    /// A window's lease now belongs to one client.
    ///
    /// The lease number is monotonic per grant, so a late message naming an
    /// older lease is recognizably stale rather than applied to the window
    /// whoever holds it now.
    ControlGranted {
        /// The window the lease is for.
        window: WindowId,
        /// A display label for the new controller, when it has one.
        controller_label: Option<String>,
        /// The lease number this grant creates.
        lease: u64,
    },
    /// A lease ended.
    ControlReleased {
        /// The window whose lease ended.
        window: WindowId,
        /// Why: one of [`CONTROL_RELEASE_RELEASED`](super::input::CONTROL_RELEASE_RELEASED)
        /// and its siblings.
        reason: u16,
    },
    /// One keyboard event, for exactly one window.
    KeyInput(super::input::KeyInput),
    /// One pointer event, for exactly one window.
    PointerInput(super::input::PointerInput),
    /// The host refused input and names why.
    ///
    /// Refusing is a message, not silence: a viewer's key that vanishes leaves
    /// it unable to tell a lost lease from a lost connection.
    InputRejected {
        /// The window the refused input was for.
        window: WindowId,
        /// Why: one of [`INPUT_REJECT_NOT_CONTROLLER`](super::input::INPUT_REJECT_NOT_CONTROLLER)
        /// and its siblings.
        reason: u16,
    },
    /// The host refused a viewer's request for a window's lease.
    ///
    /// A request is answered even when the answer is no: silence would leave
    /// the viewer unable to tell a busy window from a lost connection. The
    /// `request_id` is the host-assigned id from the `ControlRequested` or the
    /// request's own id, echoed so the viewer can correlate it.
    ControlRejected {
        /// The window the refused request was for.
        window: WindowId,
        /// The id the host assigned to the request.
        request_id: u64,
        /// Why: one of [`CONTROL_REJECT_BUSY`](super::input::CONTROL_REJECT_BUSY)
        /// and its siblings.
        reason: u16,
    },
    /// One connection's pointer presence on one window.
    ///
    /// Not input: a viewer may send it without a lease, and the host relays it
    /// to the window's other viewers without applying it. `connection` is 0 on
    /// a client's outgoing message; the host fills its own connection id.
    CursorPresence(super::input::CursorPresence),
}

impl ControlMessage {
    /// This message's envelope kind, from `0x0100..=0x01FF`.
    pub const fn kind(&self) -> u16 {
        match self {
            Self::Hello { .. } => KIND_HELLO,
            Self::WindowOpened(_) => KIND_WINDOW_OPENED,
            Self::WindowChanged(_) => KIND_WINDOW_CHANGED,
            Self::WindowClosed(_) => KIND_WINDOW_CLOSED,
            Self::PrimaryChanged(_) => KIND_PRIMARY_CHANGED,
            Self::Subscribe { .. } => KIND_SUBSCRIBE,
            Self::Unsubscribe { .. } => KIND_UNSUBSCRIBE,
            Self::StreamAssigned { .. } => KIND_STREAM_ASSIGNED,
            Self::ReceiverReport(_) => KIND_RECEIVER_REPORT,
            Self::BitrateUpdate { .. } => KIND_BITRATE_UPDATE,
            Self::ClockProbe(_) => KIND_CLOCK_PROBE,
            Self::Error { .. } => KIND_ERROR,
            Self::RequestKeyframe { .. } => KIND_REQUEST_KEYFRAME,
            Self::InputHello { .. } => KIND_INPUT_HELLO,
            Self::ControlRequest { .. } => KIND_CONTROL_REQUEST,
            Self::ControlRequested { .. } => KIND_CONTROL_REQUESTED,
            Self::ControlDecision { .. } => KIND_CONTROL_DECISION,
            Self::ControlGranted { .. } => KIND_CONTROL_GRANTED,
            Self::ControlReleased { .. } => KIND_CONTROL_RELEASED,
            Self::KeyInput(_) => KIND_KEY_INPUT,
            Self::PointerInput(_) => KIND_POINTER_INPUT,
            Self::InputRejected { .. } => KIND_INPUT_REJECTED,
            Self::ControlRejected { .. } => KIND_CONTROL_REJECTED,
            Self::CursorPresence(_) => KIND_CURSOR_PRESENCE,
        }
    }

    /// Encode this message into an envelope with flags 0.
    ///
    /// Set [`FLAG_REQUEST`](super::wire::FLAG_REQUEST) or
    /// [`FLAG_RESPONSE`](super::wire::FLAG_RESPONSE) on the returned envelope
    /// to say which side of a request this is.
    pub fn encode(&self) -> Result<Envelope, WireError> {
        encode_control_message(self)
    }

    /// Decode this envelope into a known message or an unknown kind.
    pub fn decode(envelope: &Envelope) -> Result<DecodedControl, WireError> {
        decode_control_message(envelope)
    }
}

/// What [`decode_control_message`] found.
///
/// A kind this build does not define is not an error: the wire says an unknown
/// message type is ignored unless it answers a pending request. Whether this
/// one does is the caller's question, so the kind and flags are handed back
/// untouched and Task 9's request table decides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodedControl {
    /// A message this build defines and decoded.
    Message(ControlMessage),
    /// A kind this build does not define. `kind` and `flags` are the
    /// envelope's, unmodified.
    Unknown { kind: u16, flags: u16 },
}

/// Encode one control message into an envelope.
///
/// The envelope's kind is the message discriminator and its flags are 0: a
/// request and its response carry the same kind and are told apart by the
/// flags the caller sets. Nothing about direction is in the body.
///
/// # Errors
///
/// Any refusal from the variant's encoder — a zero window or stream id, a
/// profile with no picture, an invalid audio-layout mask, a descriptor the
/// media codec refuses, a contradictory stream assignment, a text field too
/// long for one TLV — or a body that would exceed the control-message ceiling.
/// A refused message returns no envelope at all.
pub fn encode_control_message(message: &ControlMessage) -> Result<Envelope, WireError> {
    let body = message_body(message)?;
    if body.len() > MAX_CONTROL_BODY {
        return Err(WireError::BodyTooLarge {
            len: body.len(),
            max: MAX_CONTROL_BODY,
        });
    }
    Ok(Envelope {
        kind: message.kind(),
        flags: 0,
        body,
    })
}

/// Decode one control message from an envelope.
///
/// The kind selects the variant; unknown tags inside a known message are
/// skipped. A kind this build does not define is returned as
/// [`DecodedControl::Unknown`] with the envelope's kind and flags — the wire
/// ignores an unknown message type unless it answers a request the receiver
/// made, and only the caller knows whether this one does. A *known* message
/// whose body is malformed is an error.
///
/// # Errors
///
/// Every refusal of the selected variant: missing or wrong-width fields, zero
/// window or stream ids, invalid flags, invalid UTF-8, a contradictory stream
/// assignment, and the nested descriptor/report/probe codecs' refusals.
pub fn decode_control_message(envelope: &Envelope) -> Result<DecodedControl, WireError> {
    let tlvs = read_tlvs(&envelope.body)?;
    let message = match envelope.kind {
        KIND_HELLO => ControlMessage::Hello {
            version: u16_field(&tlvs, TAG_HELLO_VERSION, "version")?,
            features: u64_field(&tlvs, TAG_HELLO_FEATURES, "features")?,
            profile: decode_profile(nested(&tlvs, TAG_HELLO_PROFILE, "profile")?)?,
        },
        KIND_WINDOW_OPENED => ControlMessage::WindowOpened(decode_window_info(nested(
            &tlvs,
            TAG_WINDOW_INFO,
            "window info",
        )?)?),
        KIND_WINDOW_CHANGED => ControlMessage::WindowChanged(decode_window_info(nested(
            &tlvs,
            TAG_WINDOW_INFO,
            "window info",
        )?)?),
        KIND_WINDOW_CLOSED => {
            ControlMessage::WindowClosed(window_field(&tlvs, TAG_MESSAGE_WINDOW, "window")?)
        }
        KIND_PRIMARY_CHANGED => match find_tlv(&tlvs, TAG_PRIMARY_WINDOW) {
            None => ControlMessage::PrimaryChanged(None),
            Some(_) => ControlMessage::PrimaryChanged(Some(window_field(
                &tlvs,
                TAG_PRIMARY_WINDOW,
                "primary window",
            )?)),
        },
        KIND_SUBSCRIBE => ControlMessage::Subscribe {
            window: window_field(&tlvs, TAG_MESSAGE_WINDOW, "window")?,
            profile: decode_profile(nested(&tlvs, TAG_SUBSCRIBE_PROFILE, "profile")?)?,
        },
        KIND_UNSUBSCRIBE => ControlMessage::Unsubscribe {
            window: window_field(&tlvs, TAG_MESSAGE_WINDOW, "window")?,
        },
        KIND_STREAM_ASSIGNED => {
            // Window 0 is AUDIO_WINDOW for an assignment, so it is read raw
            // and validated by `check_stream_window` together with the
            // descriptor: the sentinel names no window, and the client decides
            // by descriptor whether the assignment is audio or contradictory.
            let window = u64_field(&tlvs, TAG_MESSAGE_WINDOW, "window")?;
            let stream = u16_field(&tlvs, TAG_MESSAGE_STREAM, "stream")?;
            if stream == 0 {
                return Err(WireError::ZeroStreamId);
            }
            let descriptor =
                decode_stream_descriptor(nested(&tlvs, TAG_STREAM_DESCRIPTOR, "descriptor")?)?;
            check_stream_match(stream, &descriptor)?;
            check_stream_window(window, &descriptor)?;
            ControlMessage::StreamAssigned {
                window,
                stream,
                descriptor,
            }
        }
        KIND_RECEIVER_REPORT => ControlMessage::ReceiverReport(decode_receiver_report(nested(
            &tlvs,
            TAG_RECEIVER_REPORT,
            "receiver report",
        )?)?),
        KIND_BITRATE_UPDATE => ControlMessage::BitrateUpdate {
            window: window_field(&tlvs, TAG_MESSAGE_WINDOW, "window")?,
            bitrate_kbps: u32_field(&tlvs, TAG_BITRATE_KBPS, "bitrate_kbps")?,
        },
        KIND_CLOCK_PROBE => ControlMessage::ClockProbe(decode_clock_probe(nested(
            &tlvs,
            TAG_CLOCK_PROBE,
            "clock probe",
        )?)?),
        KIND_ERROR => ControlMessage::Error {
            code: u16_field(&tlvs, TAG_ERROR_CODE, "code")?,
            message: text_field(&tlvs, TAG_ERROR_MESSAGE, "message")?,
        },
        KIND_REQUEST_KEYFRAME => {
            let window = window_field(&tlvs, TAG_MESSAGE_WINDOW, "window")?;
            let stream = u16_field(&tlvs, TAG_MESSAGE_STREAM, "stream")?;
            if stream == 0 {
                return Err(WireError::ZeroStreamId);
            }
            ControlMessage::RequestKeyframe { window, stream }
        }
        KIND_INPUT_HELLO => ControlMessage::InputHello {
            mode: input_mode_field(&tlvs, "mode")?,
            capabilities: u16_field(&tlvs, TAG_INPUT_CAPABILITIES, "capabilities")?,
            client_layout: optional_text_field(&tlvs, TAG_INPUT_CLIENT_LAYOUT, "client_layout")?,
        },
        KIND_CONTROL_REQUEST => ControlMessage::ControlRequest {
            window: window_field(&tlvs, TAG_MESSAGE_WINDOW, "window")?,
        },
        KIND_CONTROL_REQUESTED => ControlMessage::ControlRequested {
            window: window_field(&tlvs, TAG_MESSAGE_WINDOW, "window")?,
            request_id: u64_field(&tlvs, TAG_REQUEST_ID, "request_id")?,
            requester_label: optional_text_field(&tlvs, TAG_REQUESTER_LABEL, "requester_label")?,
        },
        KIND_CONTROL_DECISION => ControlMessage::ControlDecision {
            request_id: u64_field(&tlvs, TAG_REQUEST_ID, "request_id")?,
            accept: flag_field(&tlvs, TAG_DECISION_ACCEPT, "accept")?,
        },
        KIND_CONTROL_GRANTED => ControlMessage::ControlGranted {
            window: window_field(&tlvs, TAG_MESSAGE_WINDOW, "window")?,
            controller_label: optional_text_field(&tlvs, TAG_CONTROLLER_LABEL, "controller_label")?,
            lease: u64_field(&tlvs, TAG_CONTROL_LEASE, "lease")?,
        },
        KIND_CONTROL_RELEASED => ControlMessage::ControlReleased {
            window: window_field(&tlvs, TAG_MESSAGE_WINDOW, "window")?,
            reason: u16_field(&tlvs, TAG_RELEASE_REASON, "reason")?,
        },
        KIND_KEY_INPUT => ControlMessage::KeyInput(decode_key_input(&tlvs)?),
        KIND_POINTER_INPUT => ControlMessage::PointerInput(decode_pointer_input(&tlvs)?),
        KIND_INPUT_REJECTED => ControlMessage::InputRejected {
            window: window_field(&tlvs, TAG_MESSAGE_WINDOW, "window")?,
            reason: u16_field(&tlvs, TAG_REJECT_REASON, "reason")?,
        },
        KIND_CONTROL_REJECTED => ControlMessage::ControlRejected {
            window: window_field(&tlvs, TAG_MESSAGE_WINDOW, "window")?,
            request_id: u64_field(&tlvs, TAG_REQUEST_ID, "request_id")?,
            reason: u16_field(&tlvs, TAG_REQUEST_REJECT_REASON, "reason")?,
        },
        KIND_CURSOR_PRESENCE => ControlMessage::CursorPresence(decode_cursor_presence(&tlvs)?),
        kind => {
            return Ok(DecodedControl::Unknown {
                kind,
                flags: envelope.flags,
            });
        }
    };
    Ok(DecodedControl::Message(message))
}

/// One variant's body, before the envelope frames it.
fn message_body(message: &ControlMessage) -> Result<Vec<u8>, WireError> {
    let mut body = Vec::new();
    match message {
        ControlMessage::Hello {
            version,
            features,
            profile,
        } => {
            let profile = client_profile_value(profile)?;
            put_tlv(&mut body, TAG_HELLO_VERSION, &version.to_le_bytes());
            put_tlv(&mut body, TAG_HELLO_FEATURES, &features.to_le_bytes());
            put_nested(&mut body, TAG_HELLO_PROFILE, "profile", &profile)?;
        }
        ControlMessage::WindowOpened(info) | ControlMessage::WindowChanged(info) => {
            let record = window_info_value(info)?;
            put_nested(&mut body, TAG_WINDOW_INFO, "window info", &record)?;
        }
        ControlMessage::WindowClosed(window) => {
            check_window_id(*window)?;
            put_tlv(&mut body, TAG_MESSAGE_WINDOW, &window.to_le_bytes());
        }
        ControlMessage::PrimaryChanged(window) => {
            if let Some(window) = window {
                check_window_id(*window)?;
                put_tlv(&mut body, TAG_PRIMARY_WINDOW, &window.to_le_bytes());
            }
        }
        ControlMessage::Subscribe { window, profile } => {
            check_window_id(*window)?;
            let profile = client_profile_value(profile)?;
            put_tlv(&mut body, TAG_MESSAGE_WINDOW, &window.to_le_bytes());
            put_nested(&mut body, TAG_SUBSCRIBE_PROFILE, "profile", &profile)?;
        }
        ControlMessage::Unsubscribe { window } => {
            check_window_id(*window)?;
            put_tlv(&mut body, TAG_MESSAGE_WINDOW, &window.to_le_bytes());
        }
        ControlMessage::StreamAssigned {
            window,
            stream,
            descriptor,
        } => {
            // `check_stream_window` owns the window rule: a video descriptor
            // must name the same window, and AUDIO_WINDOW is carried through so
            // the client can reject and count a video descriptor there.
            if *stream == 0 {
                return Err(WireError::ZeroStreamId);
            }
            check_stream_match(*stream, descriptor)?;
            check_stream_window(*window, descriptor)?;
            let descriptor = descriptor_value(descriptor)?;
            put_tlv(&mut body, TAG_MESSAGE_WINDOW, &window.to_le_bytes());
            put_tlv(&mut body, TAG_MESSAGE_STREAM, &stream.to_le_bytes());
            put_nested(&mut body, TAG_STREAM_DESCRIPTOR, "descriptor", &descriptor)?;
        }
        ControlMessage::ReceiverReport(report) => {
            let report = report_value(report)?;
            put_nested(&mut body, TAG_RECEIVER_REPORT, "receiver report", &report)?;
        }
        ControlMessage::BitrateUpdate {
            window,
            bitrate_kbps,
        } => {
            check_window_id(*window)?;
            put_tlv(&mut body, TAG_MESSAGE_WINDOW, &window.to_le_bytes());
            put_tlv(&mut body, TAG_BITRATE_KBPS, &bitrate_kbps.to_le_bytes());
        }
        ControlMessage::ClockProbe(probe) => {
            let mut value = Vec::new();
            encode_clock_probe(&mut value, probe)?;
            debug_assert_eq!(value.len(), CLOCK_PROBE_LEN);
            put_tlv(&mut body, TAG_CLOCK_PROBE, &value);
        }
        ControlMessage::Error { code, message } => {
            check_text_len("message", message)?;
            put_tlv(&mut body, TAG_ERROR_CODE, &code.to_le_bytes());
            put_tlv(&mut body, TAG_ERROR_MESSAGE, message.as_bytes());
        }
        ControlMessage::RequestKeyframe { window, stream } => {
            check_window_id(*window)?;
            if *stream == 0 {
                return Err(WireError::ZeroStreamId);
            }
            put_tlv(&mut body, TAG_MESSAGE_WINDOW, &window.to_le_bytes());
            put_tlv(&mut body, TAG_MESSAGE_STREAM, &stream.to_le_bytes());
        }
        ControlMessage::InputHello {
            mode,
            capabilities,
            client_layout,
        } => {
            put_tlv(&mut body, TAG_INPUT_MODE, &[mode.to_byte()]);
            put_tlv(
                &mut body,
                TAG_INPUT_CAPABILITIES,
                &capabilities.to_le_bytes(),
            );
            if let Some(client_layout) = client_layout {
                check_text_len("client_layout", client_layout)?;
                put_tlv(&mut body, TAG_INPUT_CLIENT_LAYOUT, client_layout.as_bytes());
            }
        }
        ControlMessage::ControlRequest { window } => {
            check_window_id(*window)?;
            put_tlv(&mut body, TAG_MESSAGE_WINDOW, &window.to_le_bytes());
        }
        ControlMessage::ControlRequested {
            window,
            request_id,
            requester_label,
        } => {
            check_window_id(*window)?;
            if let Some(label) = requester_label {
                check_text_len("requester_label", label)?;
            }
            put_tlv(&mut body, TAG_MESSAGE_WINDOW, &window.to_le_bytes());
            put_tlv(&mut body, TAG_REQUEST_ID, &request_id.to_le_bytes());
            if let Some(label) = requester_label {
                put_tlv(&mut body, TAG_REQUESTER_LABEL, label.as_bytes());
            }
        }
        ControlMessage::ControlDecision { request_id, accept } => {
            put_tlv(&mut body, TAG_REQUEST_ID, &request_id.to_le_bytes());
            put_tlv(&mut body, TAG_DECISION_ACCEPT, &[u8::from(*accept)]);
        }
        ControlMessage::ControlGranted {
            window,
            controller_label,
            lease,
        } => {
            check_window_id(*window)?;
            if let Some(label) = controller_label {
                check_text_len("controller_label", label)?;
            }
            put_tlv(&mut body, TAG_MESSAGE_WINDOW, &window.to_le_bytes());
            if let Some(label) = controller_label {
                put_tlv(&mut body, TAG_CONTROLLER_LABEL, label.as_bytes());
            }
            put_tlv(&mut body, TAG_CONTROL_LEASE, &lease.to_le_bytes());
        }
        ControlMessage::ControlReleased { window, reason } => {
            check_window_id(*window)?;
            put_tlv(&mut body, TAG_MESSAGE_WINDOW, &window.to_le_bytes());
            put_tlv(&mut body, TAG_RELEASE_REASON, &reason.to_le_bytes());
        }
        ControlMessage::KeyInput(input) => {
            let value = key_input_value(input)?;
            body.extend_from_slice(&value);
        }
        ControlMessage::PointerInput(input) => {
            let value = pointer_input_value(input)?;
            body.extend_from_slice(&value);
        }
        ControlMessage::InputRejected { window, reason } => {
            check_window_id(*window)?;
            put_tlv(&mut body, TAG_MESSAGE_WINDOW, &window.to_le_bytes());
            put_tlv(&mut body, TAG_REJECT_REASON, &reason.to_le_bytes());
        }
        ControlMessage::ControlRejected {
            window,
            request_id,
            reason,
        } => {
            check_window_id(*window)?;
            put_tlv(&mut body, TAG_MESSAGE_WINDOW, &window.to_le_bytes());
            put_tlv(&mut body, TAG_REQUEST_ID, &request_id.to_le_bytes());
            put_tlv(&mut body, TAG_REQUEST_REJECT_REASON, &reason.to_le_bytes());
        }
        ControlMessage::CursorPresence(presence) => {
            let value = cursor_presence_value(presence)?;
            body.extend_from_slice(&value);
        }
    }
    Ok(body)
}

/// Build one key event's fields.
///
/// Both the logical symbol and the physical usage travel in either mode so the
/// message round-trips field for field; the field the mode does not use is
/// zero. The text tag is absent when nothing was committed.
fn key_input_value(input: &KeyInput) -> Result<Vec<u8>, WireError> {
    check_window_id(input.window)?;
    if let Some(text) = &input.text {
        check_text_len("text", text)?;
    }

    let mut value = Vec::new();
    put_tlv(&mut value, TAG_MESSAGE_WINDOW, &input.window.to_le_bytes());
    put_tlv(&mut value, TAG_INPUT_MODE, &[input.mode.to_byte()]);
    put_tlv(&mut value, TAG_INPUT_ACTION, &[input.action.to_byte()]);
    put_tlv(&mut value, TAG_KEY_SYMBOL, &input.symbol.to_le_bytes());
    put_tlv(&mut value, TAG_KEY_USAGE, &input.usage.to_le_bytes());
    put_tlv(
        &mut value,
        TAG_INPUT_MODIFIERS,
        &input.modifiers.to_le_bytes(),
    );
    if let Some(text) = &input.text {
        put_tlv(&mut value, TAG_KEY_TEXT, text.as_bytes());
    }
    Ok(value)
}

/// Build one pointer event's fields.
fn pointer_input_value(input: &PointerInput) -> Result<Vec<u8>, WireError> {
    check_window_id(input.window)?;
    check_pointer_coordinate("x", input.x)?;
    check_pointer_coordinate("y", input.y)?;

    let mut value = Vec::new();
    put_tlv(&mut value, TAG_MESSAGE_WINDOW, &input.window.to_le_bytes());
    put_tlv(&mut value, TAG_POINTER_X, &input.x.to_le_bytes());
    put_tlv(&mut value, TAG_POINTER_Y, &input.y.to_le_bytes());
    put_tlv(&mut value, TAG_POINTER_KIND, &[input.kind.to_byte()]);
    put_tlv(&mut value, TAG_POINTER_BUTTON, &[input.button]);
    put_tlv(&mut value, TAG_POINTER_AMOUNT, &input.amount.to_le_bytes());
    Ok(value)
}

/// Build one pointer-presence message's fields.
///
/// `connection` may be zero: that is a client's own message, which the host
/// rewrites before relaying. The window may not be zero, and both coordinates
/// use the pointer range.
fn cursor_presence_value(presence: &CursorPresence) -> Result<Vec<u8>, WireError> {
    if presence.window == 0 {
        return Err(WireError::ZeroWindowId);
    }
    check_pointer_coordinate("x", presence.x)?;
    check_pointer_coordinate("y", presence.y)?;

    let mut value = Vec::new();
    put_tlv(
        &mut value,
        TAG_CURSOR_CONNECTION,
        &presence.connection.to_le_bytes(),
    );
    put_tlv(
        &mut value,
        TAG_CURSOR_WINDOW,
        &presence.window.to_le_bytes(),
    );
    put_tlv(&mut value, TAG_CURSOR_X, &presence.x.to_le_bytes());
    put_tlv(&mut value, TAG_CURSOR_Y, &presence.y.to_le_bytes());
    put_tlv(&mut value, TAG_CURSOR_BUTTONS, &[presence.buttons]);
    put_tlv(
        &mut value,
        TAG_CURSOR_REMOVED,
        &[u8::from(presence.removed)],
    );
    Ok(value)
}

/// Read one pointer-presence message's fields.
fn decode_cursor_presence(tlvs: &[Tlv<'_>]) -> Result<CursorPresence, WireError> {
    let window = u32_field(tlvs, TAG_CURSOR_WINDOW, "window")?;
    if window == 0 {
        return Err(WireError::ZeroWindowId);
    }
    // Absent is false: an older peer that has no removal flag never sent one,
    // and a presence update is the only other meaning.
    let removed = match find_tlv(tlvs, TAG_CURSOR_REMOVED) {
        None => false,
        Some(_) => flag_field(tlvs, TAG_CURSOR_REMOVED, "removed")?,
    };
    Ok(CursorPresence {
        connection: u64_field(tlvs, TAG_CURSOR_CONNECTION, "connection")?,
        window,
        x: pointer_coordinate_field(tlvs, TAG_CURSOR_X, "x")?,
        y: pointer_coordinate_field(tlvs, TAG_CURSOR_Y, "y")?,
        buttons: u8_field(tlvs, TAG_CURSOR_BUTTONS, "buttons")?,
        removed,
    })
}

/// Read one key event's fields.
fn decode_key_input(tlvs: &[Tlv<'_>]) -> Result<KeyInput, WireError> {
    Ok(KeyInput {
        window: window_field(tlvs, TAG_MESSAGE_WINDOW, "window")?,
        mode: input_mode_field(tlvs, "mode")?,
        action: key_action_field(tlvs, "action")?,
        symbol: u32_field(tlvs, TAG_KEY_SYMBOL, "symbol")?,
        usage: u16_field(tlvs, TAG_KEY_USAGE, "usage")?,
        modifiers: u16_field(tlvs, TAG_INPUT_MODIFIERS, "modifiers")?,
        text: optional_text_field(tlvs, TAG_KEY_TEXT, "text")?,
    })
}

/// Read one pointer event's fields.
fn decode_pointer_input(tlvs: &[Tlv<'_>]) -> Result<PointerInput, WireError> {
    Ok(PointerInput {
        window: window_field(tlvs, TAG_MESSAGE_WINDOW, "window")?,
        x: pointer_coordinate_field(tlvs, TAG_POINTER_X, "x")?,
        y: pointer_coordinate_field(tlvs, TAG_POINTER_Y, "y")?,
        kind: pointer_kind_field(tlvs, "pointer kind")?,
        button: u8_field(tlvs, TAG_POINTER_BUTTON, "button")?,
        amount: i32_field(tlvs, TAG_POINTER_AMOUNT, "amount")?,
    })
}

/// A required [`InputMode`], refusing a byte with no meaning.
fn input_mode_field(tlvs: &[Tlv<'_>], field: &'static str) -> Result<InputMode, WireError> {
    let value = u8_field(tlvs, TAG_INPUT_MODE, field)?;
    InputMode::from_byte(value).ok_or(WireError::BadControlField {
        field,
        value: u64::from(value),
    })
}

/// A required [`KeyAction`], refusing a byte with no meaning.
fn key_action_field(tlvs: &[Tlv<'_>], field: &'static str) -> Result<KeyAction, WireError> {
    let value = u8_field(tlvs, TAG_INPUT_ACTION, field)?;
    KeyAction::from_byte(value).ok_or(WireError::BadControlField {
        field,
        value: u64::from(value),
    })
}

/// A required [`PointerKind`], refusing a byte with no meaning.
fn pointer_kind_field(tlvs: &[Tlv<'_>], field: &'static str) -> Result<PointerKind, WireError> {
    let value = u8_field(tlvs, TAG_POINTER_KIND, field)?;
    PointerKind::from_byte(value).ok_or(WireError::BadControlField {
        field,
        value: u64::from(value),
    })
}

/// A coordinate must be inside the window's normalized range.
///
/// Out of range is refused on encode and decode rather than clamped: a
/// position past the window is a sender bug, and clamping would make it look
/// like a deliberate move to the edge.
fn check_pointer_coordinate(field: &'static str, value: u32) -> Result<(), WireError> {
    if value > POINTER_COORDINATE_MAX {
        return Err(WireError::BadControlField {
            field,
            value: u64::from(value),
        });
    }
    Ok(())
}

/// A required pointer coordinate, refused when it is outside the window.
fn pointer_coordinate_field(
    tlvs: &[Tlv<'_>],
    tag: u16,
    field: &'static str,
) -> Result<u32, WireError> {
    let value = u32_field(tlvs, tag, field)?;
    check_pointer_coordinate(field, value)?;
    Ok(value)
}

/// Build one [`WindowInfo`]'s nested value.
///
/// Shared with `v4::window_ipc`, which frames the same record with its own
/// body length instead of the [`TAG_WINDOW_INFO`] wrapper: the two wires
/// describe one catalog, so the field tags are defined once, here.
pub(crate) fn window_info_value(info: &WindowInfo) -> Result<Vec<u8>, WireError> {
    check_window_id(info.id)?;
    check_text_len("title", &info.title)?;
    if let Some(app_id) = &info.app_id {
        check_text_len("app_id", app_id)?;
    }

    let mut value = Vec::new();
    put_tlv(&mut value, TAG_WINDOW_ID, &info.id.to_le_bytes());
    put_tlv(&mut value, TAG_WINDOW_TITLE, info.title.as_bytes());
    if let Some(app_id) = &info.app_id {
        put_tlv(&mut value, TAG_WINDOW_APP_ID, app_id.as_bytes());
    }
    put_tlv(&mut value, TAG_WINDOW_ROLE, &[info.role.to_byte()]);
    put_tlv(&mut value, TAG_WINDOW_WIDTH, &info.width.to_le_bytes());
    put_tlv(&mut value, TAG_WINDOW_HEIGHT, &info.height.to_le_bytes());
    put_tlv(&mut value, TAG_WINDOW_FOCUSED, &[u8::from(info.focused)]);
    put_tlv(
        &mut value,
        TAG_WINDOW_FULLSCREEN,
        &[u8::from(info.fullscreen)],
    );
    put_tlv(&mut value, TAG_WINDOW_PRIMARY, &[u8::from(info.primary)]);
    put_tlv(&mut value, TAG_WINDOW_SOURCES, &[info.sources.bits()]);
    put_tlv(
        &mut value,
        TAG_WINDOW_HAS_OVERLAYS,
        &[u8::from(info.has_overlays)],
    );
    Ok(value)
}

/// Build one [`ClientProfile`]'s fixed 20-byte value.
fn client_profile_value(profile: &ClientProfile) -> Result<Vec<u8>, WireError> {
    check_profile(profile)?;

    let mut value = Vec::with_capacity(CLIENT_PROFILE_LEN);
    value.extend_from_slice(&profile.codec_id.to_le_bytes());
    value.push(profile.bit_depth);
    value.push(profile.chroma);
    value.extend_from_slice(&profile.width.to_le_bytes());
    value.extend_from_slice(&profile.height.to_le_bytes());
    value.extend_from_slice(&profile.fps.to_le_bytes());
    value.extend_from_slice(&profile.initial_bitrate_kbps.to_le_bytes());
    value.extend_from_slice(&canonical_audio_layouts(profile.audio_layouts).to_le_bytes());
    debug_assert_eq!(value.len(), CLIENT_PROFILE_LEN);
    Ok(value)
}

/// The [`StreamDescriptor`] codec's own body, as one value.
fn descriptor_value(descriptor: &StreamDescriptor) -> Result<Vec<u8>, WireError> {
    let mut value = Vec::new();
    encode_stream_descriptor(&mut value, descriptor)?;
    Ok(value)
}

/// The [`ReceiverReport`] codec's own body, as one value.
fn report_value(report: &ReceiverReport) -> Result<Vec<u8>, WireError> {
    let mut value = Vec::new();
    encode_receiver_report(&mut value, report)?;
    Ok(value)
}

/// A profile must describe a picture and a picture budget.
///
/// A stream with no codec, no bit depth, no width, height or frame rate, or no
/// initial bitrate is not a profile anyone negotiated and cannot be encoded.
fn check_profile(profile: &ClientProfile) -> Result<(), WireError> {
    if profile.codec_id == 0 {
        return Err(WireError::ZeroProfileField { field: "codec_id" });
    }
    if profile.bit_depth == 0 {
        return Err(WireError::ZeroProfileField { field: "bit_depth" });
    }
    if profile.width == 0 {
        return Err(WireError::ZeroProfileField { field: "width" });
    }
    if profile.height == 0 {
        return Err(WireError::ZeroProfileField { field: "height" });
    }
    if profile.fps == 0 {
        return Err(WireError::ZeroProfileField { field: "fps" });
    }
    if profile.initial_bitrate_kbps == 0 {
        return Err(WireError::ZeroProfileField {
            field: "initial_bitrate_kbps",
        });
    }
    Ok(())
}

/// Window id 0 names no window.
///
/// `StreamAssigned` uses 0 as [`AUDIO_WINDOW`], so it validates its window with
/// [`check_stream_window`] rather than this helper. Other messages share this
/// check with `v4::window_ipc`, which refuses the same id on its own wire.
pub(crate) fn check_window_id(window: WindowId) -> Result<(), WireError> {
    if window == 0 {
        Err(WireError::ZeroWindowId)
    } else {
        Ok(())
    }
}

/// The assignment and the descriptor must name the same stream.
fn check_stream_match(stream: StreamId, descriptor: &StreamDescriptor) -> Result<(), WireError> {
    let named = match descriptor {
        StreamDescriptor::Video(video) => video.stream_id,
        StreamDescriptor::Audio(audio) => audio.stream_id,
    };
    if named != stream {
        return Err(WireError::StreamAssignmentMismatch {
            stream,
            descriptor: named,
        });
    }
    Ok(())
}

/// A video descriptor must show the window the assignment names.
///
/// An audio descriptor has no window of its own (one mix per session), so only
/// the video branch is checked. [`AUDIO_WINDOW`] is a legal assignment window:
/// only an audio descriptor can use it, and the client rejects and counts a
/// video descriptor there. The wire only requires the descriptor and the
/// assignment to agree, so that contradiction reaches the session that owns the
/// sentinel's meaning. Any real assignment window must also be non-zero; the
/// disagreement is reported first so the error names the wrong side.
fn check_stream_window(window: WindowId, descriptor: &StreamDescriptor) -> Result<(), WireError> {
    if let StreamDescriptor::Video(video) = descriptor {
        if video.window != window {
            return Err(WireError::StreamAssignmentWindowMismatch {
                window,
                descriptor: video.window,
            });
        }
        if window != AUDIO_WINDOW {
            check_window_id(window)?;
        }
    }
    Ok(())
}

/// A text field longer than one TLV can carry has no wire form.
fn check_text_len(field: &'static str, text: &str) -> Result<(), WireError> {
    if text.len() > u16::MAX as usize {
        return Err(WireError::ControlValueTooLong {
            field,
            len: text.len(),
            max: u16::MAX as usize,
        });
    }
    Ok(())
}

/// Wrap a nested value, refusing one that no TLV can carry.
fn put_nested(
    out: &mut Vec<u8>,
    tag: u16,
    field: &'static str,
    value: &[u8],
) -> Result<(), WireError> {
    if value.len() > u16::MAX as usize {
        return Err(WireError::ControlValueTooLong {
            field,
            len: value.len(),
            max: u16::MAX as usize,
        });
    }
    put_tlv(out, tag, value);
    Ok(())
}

/// Read one [`WindowInfo`] from its nested value.
///
/// The window IPC reads the same record without the [`TAG_WINDOW_INFO`]
/// wrapper; the refusal rules are therefore the control wire's own.
pub(crate) fn decode_window_info(value: &[u8]) -> Result<WindowInfo, WireError> {
    let tlvs = read_tlvs(value)?;
    let id = u64_field(&tlvs, TAG_WINDOW_ID, "window id")?;
    check_window_id(id)?;

    Ok(WindowInfo {
        id,
        title: text_field(&tlvs, TAG_WINDOW_TITLE, "title")?,
        app_id: match find_tlv(&tlvs, TAG_WINDOW_APP_ID) {
            Some(value) => Some(text("app_id", value)?),
            None => None,
        },
        role: WindowRole::from_byte(u8_field(&tlvs, TAG_WINDOW_ROLE, "role")?),
        width: u32_field(&tlvs, TAG_WINDOW_WIDTH, "width")?,
        height: u32_field(&tlvs, TAG_WINDOW_HEIGHT, "height")?,
        focused: flag_field(&tlvs, TAG_WINDOW_FOCUSED, "focused")?,
        fullscreen: flag_field(&tlvs, TAG_WINDOW_FULLSCREEN, "fullscreen")?,
        primary: flag_field(&tlvs, TAG_WINDOW_PRIMARY, "primary")?,
        sources: CaptureSources::from_bits(u8_field(&tlvs, TAG_WINDOW_SOURCES, "sources")?),
        has_overlays: flag_field(&tlvs, TAG_WINDOW_HAS_OVERLAYS, "has_overlays")?,
    })
}

/// Read one [`ClientProfile`] from its fixed 20-byte value.
fn decode_profile(value: &[u8]) -> Result<ClientProfile, WireError> {
    if value.len() != CLIENT_PROFILE_LEN {
        return Err(WireError::BadControlFieldLength {
            field: "profile",
            len: value.len(),
            expected: CLIENT_PROFILE_LEN,
        });
    }

    let profile = ClientProfile {
        codec_id: u16::from_le_bytes([value[0], value[1]]),
        bit_depth: value[2],
        chroma: value[3],
        width: u32::from_le_bytes([value[4], value[5], value[6], value[7]]),
        height: u32::from_le_bytes([value[8], value[9], value[10], value[11]]),
        fps: u16::from_le_bytes([value[12], value[13]]),
        initial_bitrate_kbps: u32::from_le_bytes([value[14], value[15], value[16], value[17]]),
        audio_layouts: canonical_audio_layouts(u16::from_le_bytes([value[18], value[19]])),
    };
    check_profile(&profile)?;
    Ok(profile)
}

/// The value of a required fixed-width field.
fn fixed<'a>(
    tlvs: &[Tlv<'a>],
    tag: u16,
    field: &'static str,
    expected: usize,
) -> Result<&'a [u8], WireError> {
    let value = find_tlv(tlvs, tag).ok_or(WireError::MissingControlField { field })?;
    if value.len() != expected {
        return Err(WireError::BadControlFieldLength {
            field,
            len: value.len(),
            expected,
        });
    }
    Ok(value)
}

fn u8_field(tlvs: &[Tlv<'_>], tag: u16, field: &'static str) -> Result<u8, WireError> {
    Ok(fixed(tlvs, tag, field, 1)?[0])
}

fn u16_field(tlvs: &[Tlv<'_>], tag: u16, field: &'static str) -> Result<u16, WireError> {
    let value = fixed(tlvs, tag, field, 2)?;
    Ok(u16::from_le_bytes([value[0], value[1]]))
}

fn u32_field(tlvs: &[Tlv<'_>], tag: u16, field: &'static str) -> Result<u32, WireError> {
    let value = fixed(tlvs, tag, field, 4)?;
    Ok(u32::from_le_bytes([value[0], value[1], value[2], value[3]]))
}

fn i32_field(tlvs: &[Tlv<'_>], tag: u16, field: &'static str) -> Result<i32, WireError> {
    let value = fixed(tlvs, tag, field, 4)?;
    Ok(i32::from_le_bytes([value[0], value[1], value[2], value[3]]))
}

fn u64_field(tlvs: &[Tlv<'_>], tag: u16, field: &'static str) -> Result<u64, WireError> {
    let value = fixed(tlvs, tag, field, 8)?;
    Ok(u64::from_le_bytes([
        value[0], value[1], value[2], value[3], value[4], value[5], value[6], value[7],
    ]))
}

/// A required flag, which is exactly 0 or 1.
fn flag_field(tlvs: &[Tlv<'_>], tag: u16, field: &'static str) -> Result<bool, WireError> {
    match u8_field(tlvs, tag, field)? {
        0 => Ok(false),
        1 => Ok(true),
        value => Err(WireError::BadControlField {
            field,
            value: u64::from(value),
        }),
    }
}

/// A required window id. Zero names no window.
fn window_field(tlvs: &[Tlv<'_>], tag: u16, field: &'static str) -> Result<WindowId, WireError> {
    let window = u64_field(tlvs, tag, field)?;
    check_window_id(window)?;
    Ok(window)
}

/// A required nested value.
fn nested<'a>(tlvs: &[Tlv<'a>], tag: u16, field: &'static str) -> Result<&'a [u8], WireError> {
    find_tlv(tlvs, tag).ok_or(WireError::MissingControlField { field })
}

/// A required UTF-8 text field.
fn text_field(tlvs: &[Tlv<'_>], tag: u16, field: &'static str) -> Result<String, WireError> {
    let value = find_tlv(tlvs, tag).ok_or(WireError::MissingControlField { field })?;
    text(field, value)
}

fn text(field: &'static str, value: &[u8]) -> Result<String, WireError> {
    core::str::from_utf8(value)
        .map(str::to_owned)
        .map_err(|_| WireError::BadControlText { field })
}

/// An optional UTF-8 text field: an absent tag is `None`, not an empty string.
fn optional_text_field(
    tlvs: &[Tlv<'_>],
    tag: u16,
    field: &'static str,
) -> Result<Option<String>, WireError> {
    match find_tlv(tlvs, tag) {
        Some(value) => Ok(Some(text(field, value)?)),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v4::audio::{
        AudioStreamDescriptor, CODEC_OPUS, ChannelLayout, LAYOUT_ID_CUSTOM, LAYOUT_ID_STEREO,
        LAYOUT_ID_SURROUND_51, LAYOUT_ID_SURROUND_71,
    };
    use crate::v4::clock::ClockProbe;
    use crate::v4::fec::{FEC_SCHEME_RS, FecParams};
    use crate::v4::ids::{StreamId, WIRE_VERSION, WindowId};
    use crate::v4::input::{
        CONTROL_REJECT_BUSY, CONTROL_RELEASE_DISCONNECT, CursorPresence, INPUT_REJECT_STALE_LEASE,
        InputMode, KeyAction, KeyInput, PointerInput, PointerKind,
    };
    use crate::v4::media::{StreamDescriptor, VideoStreamDescriptor};
    use crate::v4::report::{PathKind, ReceiverReport, StreamSample};
    use crate::v4::wire::{Envelope, FLAG_REQUEST, read_tlvs};

    /// The wire's block for general control-message fields. A top-level body
    /// tag outside it would be a field from a narrower block spliced flat into
    /// a message that does not own it.
    const OUTER_TAG_MIN: u16 = 0x0262;
    const OUTER_TAG_MAX: u16 = 0x7FFF;

    /// The wire's block for control-message discriminators.
    const KIND_MIN: u16 = 0x0100;
    const KIND_MAX: u16 = 0x01FF;

    fn body_of(entries: &[(u16, &[u8])]) -> Vec<u8> {
        let mut body = Vec::new();
        for (tag, value) in entries {
            put_tlv(&mut body, *tag, value);
        }
        body
    }

    fn encoded(message: &ControlMessage) -> Envelope {
        encode_control_message(message).expect("message encodes")
    }

    fn round_trip(message: &ControlMessage) -> ControlMessage {
        match decode_control_message(&encoded(message)).expect("message decodes") {
            DecodedControl::Message(message) => message,
            other => panic!("a known message decoded as {other:?}"),
        }
    }

    fn profile() -> ClientProfile {
        ClientProfile {
            codec_id: 1,
            bit_depth: 10,
            chroma: 1,
            width: 2560,
            height: 1440,
            fps: 120,
            initial_bitrate_kbps: 25_000,
            audio_layouts: AUDIO_LAYOUT_STEREO | AUDIO_LAYOUT_SURROUND_51,
        }
    }

    fn profile_with(change: impl FnOnce(&mut ClientProfile)) -> ClientProfile {
        let mut profile = profile();
        change(&mut profile);
        profile
    }

    fn window(id: WindowId) -> WindowInfo {
        WindowInfo {
            id,
            title: "Blender".to_string(),
            app_id: Some("org.blender.Blender".to_string()),
            role: WindowRole::Regular,
            width: 1920,
            height: 1080,
            focused: true,
            fullscreen: false,
            primary: true,
            sources: CaptureSources::COMPOSITOR | CaptureSources::LAYER,
            has_overlays: true,
        }
    }

    fn video_descriptor(window: WindowId, stream: StreamId) -> StreamDescriptor {
        StreamDescriptor::Video(VideoStreamDescriptor {
            stream_id: stream,
            window,
            session_id: 0x1122_3344_5566_7788,
            codec_id: 7,
            bit_depth: 10,
            chroma: 1,
            width: 2560,
            height: 1440,
            fps: 120,
            bitrate_kbps: 25_000,
            fec: FecParams {
                scheme_id: FEC_SCHEME_RS,
                data_packets: 24,
                repair_packets: 4,
                group: 0,
                group_count: 1,
                group_index: 0,
            },
        })
    }

    fn audio_descriptor(stream: StreamId) -> StreamDescriptor {
        StreamDescriptor::Audio(AudioStreamDescriptor {
            stream_id: stream,
            codec_id: CODEC_OPUS,
            sample_rate: 48_000,
            channels: 2,
            layout: ChannelLayout::Stereo,
            frame_duration_us: 20_000,
            config: vec![0x01, 0x00, 0x02],
            fec: vec![0x01, 0x0A],
        })
    }

    fn report() -> ReceiverReport {
        ReceiverReport {
            sample_seq: 0x0102_0304_0506_0708,
            samples: vec![
                StreamSample {
                    stream_id: 3,
                    frames: 90,
                    bytes: 4_500_000,
                    lost_packets: 3,
                    repaired_packets: 2,
                    received_packets: 87,
                    longest_burst: 4,
                    unrecoverable_frames: 1,
                    queue_delay_us: 1_250,
                    rtt_us: 18_000,
                    path: PathKind::Direct,
                    decode_fps: 60,
                },
                StreamSample {
                    stream_id: 4,
                    frames: 10,
                    bytes: 2_000,
                    lost_packets: 0,
                    repaired_packets: 0,
                    received_packets: 2,
                    longest_burst: 0,
                    unrecoverable_frames: 0,
                    queue_delay_us: 400,
                    rtt_us: 19_000,
                    path: PathKind::Relay,
                    decode_fps: 0,
                },
            ],
        }
    }

    fn clock_probe() -> ClockProbe {
        ClockProbe {
            nonce: 0x0102_0304_0506_0708,
            client_send_us: 1_700_000_000_000_001,
            host_recv_us: 1_700_000_000_012_345,
            host_send_us: 1_700_000_000_012_999,
            client_recv_us: 1_700_000_000_045_678,
        }
    }

    /// One of every variant. `StreamAssigned` appears twice because its
    /// descriptor has two branches; `PrimaryChanged` twice because the hint can
    /// be absent.
    fn every_message() -> Vec<ControlMessage> {
        vec![
            ControlMessage::Hello {
                version: WIRE_VERSION,
                features: 0x0000_0000_0000_00A5,
                profile: profile(),
            },
            ControlMessage::WindowOpened(window(0x0102_0304_0506_0708)),
            ControlMessage::WindowChanged(WindowInfo {
                role: WindowRole::Unknown(9),
                app_id: None,
                focused: false,
                fullscreen: true,
                primary: false,
                sources: CaptureSources::LAYER,
                has_overlays: false,
                ..window(7)
            }),
            ControlMessage::WindowClosed(9),
            ControlMessage::PrimaryChanged(Some(11)),
            ControlMessage::PrimaryChanged(None),
            ControlMessage::Subscribe {
                window: 7,
                profile: profile(),
            },
            ControlMessage::Unsubscribe { window: 7 },
            ControlMessage::StreamAssigned {
                window: 7,
                stream: 9,
                descriptor: video_descriptor(7, 9),
            },
            ControlMessage::StreamAssigned {
                window: 7,
                stream: 11,
                descriptor: audio_descriptor(11),
            },
            ControlMessage::ReceiverReport(report()),
            ControlMessage::BitrateUpdate {
                window: 7,
                bitrate_kbps: 8_000,
            },
            ControlMessage::ClockProbe(clock_probe()),
            ControlMessage::Error {
                code: 0x0007,
                message: "encoder budget exhausted".to_string(),
            },
            ControlMessage::RequestKeyframe {
                window: 7,
                stream: 9,
            },
            ControlMessage::InputHello {
                mode: InputMode::Logical,
                capabilities: 0,
                client_layout: Some("us".to_string()),
            },
            ControlMessage::ControlRequest { window: 7 },
            ControlMessage::ControlRequested {
                window: 7,
                request_id: 1,
                requester_label: Some("viewer".to_string()),
            },
            ControlMessage::ControlDecision {
                request_id: 1,
                accept: true,
            },
            ControlMessage::ControlGranted {
                window: 7,
                controller_label: None,
                lease: 1,
            },
            ControlMessage::ControlReleased {
                window: 7,
                reason: CONTROL_RELEASE_DISCONNECT,
            },
            ControlMessage::KeyInput(KeyInput {
                window: 7,
                mode: InputMode::Logical,
                action: KeyAction::Down,
                symbol: 0x61,
                usage: 0,
                modifiers: 0,
                text: Some("a".to_string()),
            }),
            ControlMessage::PointerInput(PointerInput {
                window: 7,
                x: 500_000,
                y: 500_000,
                kind: PointerKind::ButtonDown,
                button: 1,
                amount: 0,
            }),
            ControlMessage::InputRejected {
                window: 7,
                reason: INPUT_REJECT_STALE_LEASE,
            },
            ControlMessage::ControlRejected {
                window: 7,
                request_id: 1,
                reason: CONTROL_REJECT_BUSY,
            },
        ]
    }

    /// Hand-built window info fields, so decode is exercised without going
    /// through encode.
    fn window_record(info: &WindowInfo) -> Vec<u8> {
        body_of(&[
            (TAG_WINDOW_ID, &info.id.to_le_bytes()),
            (TAG_WINDOW_TITLE, info.title.as_bytes()),
            (TAG_WINDOW_ROLE, &[info.role.to_byte()]),
            (TAG_WINDOW_WIDTH, &info.width.to_le_bytes()),
            (TAG_WINDOW_HEIGHT, &info.height.to_le_bytes()),
            (TAG_WINDOW_FOCUSED, &[u8::from(info.focused)]),
            (TAG_WINDOW_FULLSCREEN, &[u8::from(info.fullscreen)]),
            (TAG_WINDOW_PRIMARY, &[u8::from(info.primary)]),
            (TAG_WINDOW_SOURCES, &[info.sources.bits()]),
            (TAG_WINDOW_HAS_OVERLAYS, &[u8::from(info.has_overlays)]),
        ])
    }

    fn profile_record(profile: &ClientProfile) -> Vec<u8> {
        let mut value = Vec::with_capacity(CLIENT_PROFILE_LEN);
        value.extend_from_slice(&profile.codec_id.to_le_bytes());
        value.push(profile.bit_depth);
        value.push(profile.chroma);
        value.extend_from_slice(&profile.width.to_le_bytes());
        value.extend_from_slice(&profile.height.to_le_bytes());
        value.extend_from_slice(&profile.fps.to_le_bytes());
        value.extend_from_slice(&profile.initial_bitrate_kbps.to_le_bytes());
        value.extend_from_slice(&profile.audio_layouts.to_le_bytes());
        value
    }

    #[test]
    fn every_control_message_round_trips() {
        let messages = every_message();
        assert_eq!(messages.len(), 25, "one of every variant and branch");

        for message in &messages {
            let envelope = encoded(message);
            assert!(
                (KIND_MIN..=KIND_MAX).contains(&envelope.kind),
                "{message:?} used kind {:#06x}, outside the control block",
                envelope.kind
            );
            assert_eq!(envelope.flags, 0, "flags are the caller's, not the body's");

            for tlv in read_tlvs(&envelope.body).expect("body is a TLV list") {
                assert!(
                    (OUTER_TAG_MIN..=OUTER_TAG_MAX).contains(&tlv.tag),
                    "{message:?} put tag {:#06x} in its top-level body",
                    tlv.tag
                );
            }

            match decode_control_message(&envelope).expect("message decodes") {
                DecodedControl::Message(got) => {
                    assert_eq!(&got, message, "every field of {message:?} survives");
                }
                other => panic!("{message:?} decoded as {other:?}"),
            }
        }
    }

    #[test]
    fn a_stream_descriptor_is_one_length_delimited_value() {
        let message = ControlMessage::StreamAssigned {
            window: 7,
            stream: 9,
            descriptor: video_descriptor(7, 9),
        };
        let envelope = encoded(&message);
        let outer = read_tlvs(&envelope.body).expect("body is a list");

        assert!(
            outer
                .iter()
                .all(|tlv| tlv.tag != 0x0260 && tlv.tag != 0x0261),
            "descriptor-scoped wrapper tags never reach the outer body"
        );
        let descriptor = find_tlv(&outer, TAG_STREAM_DESCRIPTOR).expect("descriptor is carried");
        let inner = read_tlvs(descriptor).expect("descriptor value is its own TLV list");
        assert_eq!(
            inner[0].tag, 0x0260,
            "the discriminator is inside the descriptor value"
        );
        assert!(
            inner
                .iter()
                .all(|tlv| (0x0220..=0x023F).contains(&tlv.tag)
                    || (0x0260..=0x0261).contains(&tlv.tag)),
            "the descriptor's own wrapper and video fields are the only tags inside its value"
        );
        assert_eq!(round_trip(&message), message);
    }

    #[test]
    fn a_window_info_is_one_nested_record() {
        let envelope = encoded(&ControlMessage::WindowOpened(window(5)));
        let outer = read_tlvs(&envelope.body).expect("body is a TLV list");

        assert_eq!(outer.len(), 1, "the body is exactly one nested record");
        assert_eq!(outer[0].tag, TAG_WINDOW_INFO);

        let inner = read_tlvs(outer[0].value).expect("the record is a TLV list");
        assert_eq!(
            find_tlv(&inner, TAG_WINDOW_ID),
            Some(&5u64.to_le_bytes()[..]),
            "the id field lives inside the record"
        );
        assert!(
            inner.iter().all(|tlv| (0x026E..=0x0278).contains(&tlv.tag)),
            "record fields stay in their assigned range"
        );
    }

    #[test]
    fn a_window_id_of_zero_is_refused() {
        for message in [
            ControlMessage::WindowOpened(window(0)),
            ControlMessage::WindowChanged(window(0)),
            ControlMessage::WindowClosed(0),
            ControlMessage::PrimaryChanged(Some(0)),
            ControlMessage::Subscribe {
                window: 0,
                profile: profile(),
            },
            ControlMessage::Unsubscribe { window: 0 },
            // StreamAssigned is absent: 0 is AUDIO_WINDOW there, and the
            // session decides by descriptor whether the assignment is usable.
            ControlMessage::BitrateUpdate {
                window: 0,
                bitrate_kbps: 8_000,
            },
            ControlMessage::RequestKeyframe {
                window: 0,
                stream: 9,
            },
        ] {
            assert_eq!(
                encode_control_message(&message),
                Err(WireError::ZeroWindowId),
                "{message:?}"
            );
        }

        // The decode side refuses it too, both flat and inside the record.
        let flat = Envelope {
            kind: KIND_WINDOW_CLOSED,
            flags: 0,
            body: body_of(&[(TAG_MESSAGE_WINDOW, &0u64.to_le_bytes())]),
        };
        assert_eq!(decode_control_message(&flat), Err(WireError::ZeroWindowId));

        let record = window_record(&window(0));
        let nested = Envelope {
            kind: KIND_WINDOW_OPENED,
            flags: 0,
            body: body_of(&[(TAG_WINDOW_INFO, &record)]),
        };
        assert_eq!(
            decode_control_message(&nested),
            Err(WireError::ZeroWindowId)
        );

        // A window that does exist is accepted.
        assert!(encode_control_message(&ControlMessage::WindowClosed(1)).is_ok());
    }

    #[test]
    fn a_profile_with_zero_codec_depth_size_fps_or_bitrate_is_refused() {
        let cases: [(&'static str, ClientProfile); 6] = [
            ("codec_id", profile_with(|profile| profile.codec_id = 0)),
            ("bit_depth", profile_with(|profile| profile.bit_depth = 0)),
            ("width", profile_with(|profile| profile.width = 0)),
            ("height", profile_with(|profile| profile.height = 0)),
            ("fps", profile_with(|profile| profile.fps = 0)),
            (
                "initial_bitrate_kbps",
                profile_with(|profile| profile.initial_bitrate_kbps = 0),
            ),
        ];

        for (field, broken) in cases {
            for message in [
                ControlMessage::Hello {
                    version: WIRE_VERSION,
                    features: 0,
                    profile: broken.clone(),
                },
                ControlMessage::Subscribe {
                    window: 7,
                    profile: broken.clone(),
                },
            ] {
                assert_eq!(
                    encode_control_message(&message),
                    Err(WireError::ZeroProfileField { field }),
                    "{message:?}"
                );
            }

            let envelope = Envelope {
                kind: KIND_SUBSCRIBE,
                flags: 0,
                body: body_of(&[
                    (TAG_MESSAGE_WINDOW, &7u64.to_le_bytes()),
                    (TAG_SUBSCRIBE_PROFILE, &profile_record(&broken)),
                ]),
            };
            assert_eq!(
                decode_control_message(&envelope),
                Err(WireError::ZeroProfileField { field }),
                "decode names {field}"
            );
        }

        assert!(
            encode_control_message(&ControlMessage::Subscribe {
                window: 7,
                profile: profile(),
            })
            .is_ok()
        );
    }

    #[test]
    fn a_client_profile_is_a_fixed_twenty_byte_record() {
        let profile = profile();
        let message = ControlMessage::Hello {
            version: WIRE_VERSION,
            features: 0,
            profile: profile.clone(),
        };
        let envelope = encoded(&message);
        let tlvs = read_tlvs(&envelope.body).expect("body is a TLV list");
        let value = find_tlv(&tlvs, TAG_HELLO_PROFILE).expect("profile is carried");

        assert_eq!(CLIENT_PROFILE_LEN, 20);
        assert_eq!(value.len(), CLIENT_PROFILE_LEN, "not a nested TLV list");
        assert_eq!(&value[0..2], &profile.codec_id.to_le_bytes());
        assert_eq!(value[2], profile.bit_depth);
        assert_eq!(value[3], profile.chroma);
        assert_eq!(&value[4..8], &profile.width.to_le_bytes());
        assert_eq!(&value[8..12], &profile.height.to_le_bytes());
        assert_eq!(&value[12..14], &profile.fps.to_le_bytes());
        assert_eq!(&value[14..18], &profile.initial_bitrate_kbps.to_le_bytes());
        assert_eq!(&value[18..20], &profile.audio_layouts.to_le_bytes());

        assert_eq!(round_trip(&message), message);

        // A shorter value is not a shorter profile.
        let mut short = value.to_vec();
        short.pop();
        let envelope = Envelope {
            kind: KIND_HELLO,
            flags: 0,
            body: body_of(&[
                (TAG_HELLO_VERSION, &WIRE_VERSION.to_le_bytes()),
                (TAG_HELLO_FEATURES, &0u64.to_le_bytes()),
                (TAG_HELLO_PROFILE, &short),
            ]),
        };
        assert_eq!(
            decode_control_message(&envelope),
            Err(WireError::BadControlFieldLength {
                field: "profile",
                len: 19,
                expected: CLIENT_PROFILE_LEN,
            })
        );
    }

    #[test]
    fn an_unknown_window_role_survives_as_unknown() {
        let info = WindowInfo {
            role: WindowRole::Unknown(42),
            ..window(5)
        };
        let message = ControlMessage::WindowOpened(info.clone());
        assert_eq!(round_trip(&message), message);

        // The byte travels verbatim, not normalized to a named role.
        let envelope = encoded(&message);
        let outer = read_tlvs(&envelope.body).expect("body is a list");
        let record = read_tlvs(find_tlv(&outer, TAG_WINDOW_INFO).expect("window info"))
            .expect("window info");
        assert_eq!(
            find_tlv(&record, TAG_WINDOW_ROLE),
            Some(&[42u8][..]),
            "an unnameable role is preserved byte for byte"
        );

        for (byte, role) in [
            (0u8, WindowRole::Regular),
            (1, WindowRole::Dialog),
            (2, WindowRole::Popup),
            (3, WindowRole::Unknown(3)),
            (255, WindowRole::Unknown(255)),
        ] {
            assert_eq!(WindowRole::from_byte(byte), role, "byte {byte}");
            let info = WindowInfo { role, ..window(5) };
            let message = ControlMessage::WindowChanged(info.clone());
            assert_eq!(round_trip(&message), message, "role {role:?}");
        }
    }

    #[test]
    fn an_unknown_control_kind_decodes_as_unknown() {
        let envelope = Envelope {
            kind: 0x7E01,
            flags: FLAG_REQUEST,
            body: Vec::new(),
        };
        assert_eq!(
            decode_control_message(&envelope),
            Ok(DecodedControl::Unknown {
                kind: 0x7E01,
                flags: FLAG_REQUEST,
            })
        );

        // The body of an unknown kind is not guessed at, but it must still be
        // a TLV list: the envelope's framing is not waived.
        let envelope = Envelope {
            kind: 0x7E01,
            flags: 0,
            body: vec![0x01, 0x00, 0xFF, 0x00],
        };
        assert_eq!(
            decode_control_message(&envelope),
            Err(WireError::TlvValueTruncated {
                offset: 0,
                tag: 1,
                len: 255,
                remaining: 0,
            })
        );
    }

    #[test]
    fn a_missing_or_missized_control_field_is_named() {
        let missing = Envelope {
            kind: KIND_HELLO,
            flags: 0,
            body: body_of(&[(TAG_HELLO_VERSION, &1u16.to_le_bytes())]),
        };
        assert_eq!(
            decode_control_message(&missing),
            Err(WireError::MissingControlField { field: "features" })
        );

        let missized = Envelope {
            kind: KIND_HELLO,
            flags: 0,
            body: body_of(&[
                (TAG_HELLO_VERSION, &[1, 0, 0]),
                (TAG_HELLO_FEATURES, &0u64.to_le_bytes()),
                (TAG_HELLO_PROFILE, &profile_record(&profile())),
            ]),
        };
        assert_eq!(
            decode_control_message(&missized),
            Err(WireError::BadControlFieldLength {
                field: "version",
                len: 3,
                expected: 2,
            })
        );
    }

    #[test]
    fn a_control_flag_accepts_only_zero_or_one() {
        let record = window_record(&window(5));
        let fields = read_tlvs(&record).expect("record");
        let mut rewritten = Vec::new();
        for tlv in &fields {
            let value: &[u8] = if tlv.tag == TAG_WINDOW_FOCUSED {
                &[2]
            } else {
                tlv.value
            };
            put_tlv(&mut rewritten, tlv.tag, value);
        }

        let envelope = Envelope {
            kind: KIND_WINDOW_OPENED,
            flags: 0,
            body: body_of(&[(TAG_WINDOW_INFO, &rewritten)]),
        };
        assert_eq!(
            decode_control_message(&envelope),
            Err(WireError::BadControlField {
                field: "focused",
                value: 2,
            })
        );
    }

    #[test]
    fn a_control_text_field_that_is_not_utf8_is_refused() {
        let record = body_of(&[
            (TAG_WINDOW_ID, &5u64.to_le_bytes()),
            (TAG_WINDOW_TITLE, &[0xFF, 0xFE]),
            (TAG_WINDOW_ROLE, &[0]),
            (TAG_WINDOW_WIDTH, &100u32.to_le_bytes()),
            (TAG_WINDOW_HEIGHT, &100u32.to_le_bytes()),
            (TAG_WINDOW_FOCUSED, &[0]),
            (TAG_WINDOW_FULLSCREEN, &[0]),
            (TAG_WINDOW_PRIMARY, &[0]),
            (TAG_WINDOW_SOURCES, &[1]),
            (TAG_WINDOW_HAS_OVERLAYS, &[0]),
        ]);
        let envelope = Envelope {
            kind: KIND_WINDOW_OPENED,
            flags: 0,
            body: body_of(&[(TAG_WINDOW_INFO, &record)]),
        };
        assert_eq!(
            decode_control_message(&envelope),
            Err(WireError::BadControlText { field: "title" })
        );
    }

    #[test]
    fn a_stream_assignment_requires_a_nonzero_matching_stream() {
        let zero = ControlMessage::StreamAssigned {
            window: 7,
            stream: 0,
            descriptor: video_descriptor(7, 9),
        };
        assert_eq!(encode_control_message(&zero), Err(WireError::ZeroStreamId));

        let mismatched = ControlMessage::StreamAssigned {
            window: 7,
            stream: 5,
            descriptor: video_descriptor(7, 6),
        };
        assert_eq!(
            encode_control_message(&mismatched),
            Err(WireError::StreamAssignmentMismatch {
                stream: 5,
                descriptor: 6,
            })
        );
    }

    #[test]
    fn a_stream_assignment_window_mismatch_is_refused() {
        let message = ControlMessage::StreamAssigned {
            window: 7,
            stream: 9,
            descriptor: video_descriptor(8, 9),
        };
        assert_eq!(
            encode_control_message(&message),
            Err(WireError::StreamAssignmentWindowMismatch {
                window: 7,
                descriptor: 8,
            })
        );

        // Decode side: the same contradiction, hand-built so encode cannot be
        // the only check.
        let descriptor = descriptor_value(&video_descriptor(8, 9)).expect("descriptor");
        let envelope = Envelope {
            kind: KIND_STREAM_ASSIGNED,
            flags: 0,
            body: body_of(&[
                (TAG_MESSAGE_WINDOW, &7u64.to_le_bytes()),
                (TAG_MESSAGE_STREAM, &9u16.to_le_bytes()),
                (TAG_STREAM_DESCRIPTOR, &descriptor),
            ]),
        };
        assert_eq!(
            decode_control_message(&envelope),
            Err(WireError::StreamAssignmentWindowMismatch {
                window: 7,
                descriptor: 8,
            })
        );

        // An audio descriptor has no window of its own; only its stream has to
        // match the assignment.
        assert!(
            encode_control_message(&ControlMessage::StreamAssigned {
                window: 7,
                stream: 11,
                descriptor: audio_descriptor(11),
            })
            .is_ok(),
            "audio is one mix per session and carries no window"
        );
    }

    #[test]
    fn the_audio_window_carries_windowless_audio() {
        let windowless = ControlMessage::StreamAssigned {
            window: AUDIO_WINDOW,
            stream: 11,
            descriptor: audio_descriptor(11),
        };
        assert_eq!(
            round_trip(&windowless),
            windowless,
            "windowless audio needs no window and survives the wire"
        );

        // The wire carries a video descriptor at the sentinel too. The client
        // owns the sentinel's meaning and rejects that assignment; keeping it
        // decodable is what lets the rejection be counted instead of ending
        // the session with a wire error.
        let video = ControlMessage::StreamAssigned {
            window: AUDIO_WINDOW,
            stream: 9,
            descriptor: video_descriptor(AUDIO_WINDOW, 9),
        };
        assert_eq!(
            round_trip(&video),
            video,
            "the descriptor/assignment window pair is consistent"
        );
    }

    #[test]
    fn a_request_keyframe_needs_a_real_stream_and_window() {
        assert_eq!(
            encode_control_message(&ControlMessage::RequestKeyframe {
                window: 7,
                stream: 0,
            }),
            Err(WireError::ZeroStreamId),
            "stream 0 names no stream to key"
        );

        let message = ControlMessage::RequestKeyframe {
            window: 7,
            stream: 9,
        };
        assert_eq!(message.kind(), KIND_REQUEST_KEYFRAME);
        assert_eq!(round_trip(&message), message);

        let envelope = encoded(&message);
        let tlvs = read_tlvs(&envelope.body).expect("body is a TLV list");
        assert_eq!(
            find_tlv(&tlvs, TAG_MESSAGE_WINDOW),
            Some(&7u64.to_le_bytes()[..])
        );
        assert_eq!(
            find_tlv(&tlvs, TAG_MESSAGE_STREAM),
            Some(&9u16.to_le_bytes()[..])
        );
    }

    #[test]
    fn a_primary_change_carries_a_window_only_when_it_has_one() {
        let none = encoded(&ControlMessage::PrimaryChanged(None));
        let tlvs = read_tlvs(&none.body).expect("body");
        assert!(
            find_tlv(&tlvs, TAG_PRIMARY_WINDOW).is_none(),
            "an absent primary hint is an absent tag"
        );

        let some = encoded(&ControlMessage::PrimaryChanged(Some(11)));
        let tlvs = read_tlvs(&some.body).expect("body");
        assert_eq!(
            find_tlv(&tlvs, TAG_PRIMARY_WINDOW),
            Some(&11u64.to_le_bytes()[..])
        );

        // Decoding an absent tag is `None`, not window 0.
        assert_eq!(
            round_trip(&ControlMessage::PrimaryChanged(None)),
            ControlMessage::PrimaryChanged(None)
        );
    }

    #[test]
    fn an_audio_layout_mask_names_layout_ids_not_bit_positions() {
        assert_eq!(AUDIO_LAYOUT_STEREO, 1 << LAYOUT_ID_STEREO);
        assert_eq!(AUDIO_LAYOUT_SURROUND_51, 1 << LAYOUT_ID_SURROUND_51);
        assert_eq!(AUDIO_LAYOUT_SURROUND_71, 1 << LAYOUT_ID_SURROUND_71);
        assert_eq!(AUDIO_LAYOUT_CUSTOM, 1 << 15);
        assert!(supports_audio_layout(AUDIO_LAYOUT_STEREO, 1));
        assert!(supports_audio_layout(
            AUDIO_LAYOUT_STEREO | AUDIO_LAYOUT_SURROUND_51,
            2
        ));
        assert!(!supports_audio_layout(AUDIO_LAYOUT_STEREO, 3));
        assert!(!supports_audio_layout(0, 1));
        assert!(supports_audio_layout(AUDIO_LAYOUT_CUSTOM, LAYOUT_ID_CUSTOM));
        assert_eq!(
            audio_layout_bit(LAYOUT_ID_CUSTOM),
            Some(AUDIO_LAYOUT_CUSTOM)
        );
        assert_eq!(audio_layout_bit(0), None);
    }

    #[test]
    fn an_all_layouts_profile_is_accepted() {
        // Bit 0 names no layout, but a client that sends all ones is accepted:
        // the reserved bit is masked off on the wire, not refused.
        let all = profile_with(|profile| profile.audio_layouts = 0xFFFF);
        let message = ControlMessage::Hello {
            version: WIRE_VERSION,
            features: 0,
            profile: all,
        };
        let envelope = encoded(&message);
        let tlvs = read_tlvs(&envelope.body).expect("body");
        let value = find_tlv(&tlvs, TAG_HELLO_PROFILE).expect("profile is carried");
        assert_eq!(value.len(), CLIENT_PROFILE_LEN);
        assert_eq!(
            u16::from_le_bytes([value[18], value[19]]),
            0xFFFE,
            "bit 0 is reserved and does not travel"
        );

        match round_trip(&message) {
            ControlMessage::Hello { profile, .. } => {
                assert_eq!(profile.audio_layouts, 0xFFFE, "0xFFFF is accepted");
                assert!(supports_audio_layout(profile.audio_layouts, 1));
                assert!(supports_audio_layout(profile.audio_layouts, 2));
                assert!(supports_audio_layout(profile.audio_layouts, 3));
                assert!(supports_audio_layout(
                    profile.audio_layouts,
                    LAYOUT_ID_CUSTOM
                ));
            }
            other => panic!("{other:?}"),
        }

        // A mask that is only the reserved bit is accepted too, and reads back
        // as an empty capability set.
        let reserved = profile_with(|profile| profile.audio_layouts = AUDIO_LAYOUT_RESERVED);
        match round_trip(&ControlMessage::Subscribe {
            window: 7,
            profile: reserved,
        }) {
            ControlMessage::Subscribe { profile, .. } => {
                assert_eq!(profile.audio_layouts, 0);
                assert!(!supports_audio_layout(profile.audio_layouts, 1));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_nested_report_is_still_validated() {
        let empty = body_of(&[(0x0240, &0u64.to_le_bytes())]);
        let envelope = Envelope {
            kind: KIND_RECEIVER_REPORT,
            flags: 0,
            body: body_of(&[(TAG_RECEIVER_REPORT, &empty)]),
        };
        assert_eq!(
            decode_control_message(&envelope),
            Err(WireError::EmptyReceiverReport)
        );
    }

    #[test]
    fn a_cursor_presence_round_trips_with_its_host_connection() {
        let presence = CursorPresence {
            connection: 42,
            window: 7,
            x: 250_000,
            y: 750_000,
            buttons: 0b0000_0101,
            removed: false,
        };
        let message = ControlMessage::CursorPresence(presence);

        assert_eq!(message.kind(), KIND_CURSOR_PRESENCE);
        assert_eq!(KIND_CURSOR_PRESENCE, 0x0117);
        assert_eq!(round_trip(&message), message);
        let envelope = encoded(&message);
        let tlvs = read_tlvs(&envelope.body).expect("body is a TLV list");
        assert_eq!(
            find_tlv(&tlvs, TAG_CURSOR_CONNECTION),
            Some(&42u64.to_le_bytes()[..])
        );
        assert_eq!(
            find_tlv(&tlvs, TAG_CURSOR_WINDOW),
            Some(&7u32.to_le_bytes()[..])
        );
        assert_eq!(
            find_tlv(&tlvs, TAG_CURSOR_X),
            Some(&250_000u32.to_le_bytes()[..])
        );
        assert_eq!(
            find_tlv(&tlvs, TAG_CURSOR_Y),
            Some(&750_000u32.to_le_bytes()[..])
        );
        assert_eq!(
            find_tlv(&tlvs, TAG_CURSOR_BUTTONS),
            Some(&[0b0000_0101][..])
        );
        assert_eq!(find_tlv(&tlvs, TAG_CURSOR_REMOVED), Some(&[0][..]));
    }

    #[test]
    fn a_cursor_presence_removal_is_its_own_flag_and_buttons_stay_pure() {
        let removal = CursorPresence {
            connection: 3,
            window: 7,
            x: 0,
            y: 1_000_000,
            buttons: 0b0000_0010,
            removed: true,
        };
        let message = ControlMessage::CursorPresence(removal);
        let envelope = encoded(&message);
        let tlvs = read_tlvs(&envelope.body).expect("body is a TLV list");
        assert_eq!(find_tlv(&tlvs, TAG_CURSOR_REMOVED), Some(&[1][..]));
        assert_eq!(
            find_tlv(&tlvs, TAG_CURSOR_BUTTONS),
            Some(&[0b0000_0010][..]),
            "buttons carries the held mask, never a removal bit"
        );
        assert_eq!(round_trip(&message), message);
    }

    #[test]
    fn an_absent_cursor_removed_flag_is_a_presence_update() {
        let body = body_of(&[
            (TAG_CURSOR_CONNECTION, &9u64.to_le_bytes()),
            (TAG_CURSOR_WINDOW, &7u32.to_le_bytes()),
            (TAG_CURSOR_X, &0u32.to_le_bytes()),
            (TAG_CURSOR_Y, &0u32.to_le_bytes()),
            (TAG_CURSOR_BUTTONS, &[0]),
        ]);
        let envelope = Envelope {
            kind: KIND_CURSOR_PRESENCE,
            flags: 0,
            body,
        };
        match decode_control_message(&envelope).expect("a known message") {
            DecodedControl::Message(ControlMessage::CursorPresence(presence)) => {
                assert!(!presence.removed, "absence is an update, not a removal");
            }
            other => panic!("expected cursor presence, got {other:?}"),
        }
    }

    #[test]
    fn a_cursor_presence_coordinate_is_refused_outside_the_window() {
        let outside = ControlMessage::CursorPresence(CursorPresence {
            connection: 1,
            window: 7,
            x: POINTER_COORDINATE_MAX + 1,
            y: 0,
            buttons: 0,
            removed: false,
        });
        assert!(encode_control_message(&outside).is_err());
    }
}
