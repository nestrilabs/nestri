//! The v4 host: a compositor catalog (or Plan 2A's synthetic layer window).
//!
//! Plan 2A was a single window over a single connection: the implicit layer
//! captured one Vulkan surface, `neshub` advertised it as
//! [`super::capture::SYNTHETIC_WINDOW`], and one client reached it over
//! [`ALPN_V4`]. Plan 2B keeps that host for its loopback tests and adds the
//! production one: the compositor publishes a catalog over the window IPC, the
//! host imports each requested window's committed buffer, and one pixelforge
//! encoder per client session reads it.
//!
//! This module is the seam between those connections and
//! [`nessession::HostSession`]. It owns no transport policy beyond framing.
//! [`V4Host::handle`] turns one event into control envelopes, media datagrams
//! and window IPC messages; [`V4Server`] moves those bytes onto one iroh
//! connection. That split is what makes the host testable without a socket:
//! every decision is an input record and its outputs are bytes.
//!
//! # The slot rule and the ack rule
//!
//! A 2A captured frame and the bytes it was encoded into arrive together as
//! [`V4Event::Frame`]; both the publish into the window's [`EncodedSlot`] and
//! the [`HostInput::Frame`] happen in one call, with no await between them.
//!
//! A 2B frame arrives as [`V4Event::CompositorFrame`] with its descriptors.
//! The host imports it into the [`CompositorFrameStore`] its encoders read,
//! calls [`HostSession::handle`] in the same call, and emits
//! [`WindowIpc::BufferAck`] when the frame's last reader releases it. The ack
//! is what releases nescope's held `wl_buffer`, so every path — including a
//! failed import, a window with no subscriber and a frame no session took —
//! acknowledges; withholding one stalls that window's export forever, and
//! sending two would release a buffer another frame is still being encoded
//! from.
//!
//! # Who reads a frame, and when it is acked
//!
//! The compositor path encodes on one worker per session, so the frame's
//! readers outlive the call that imported it. Each session reports
//! [`HostOutput::EncodeQueued`] when its worker took the frame and
//! [`HostOutput::EncodeReleased`] when that worker is done with it (encoded,
//! failed, replaced or stopped). [`FrameHolds`] tracks those holds per
//! `(window, seq)`; the host releases the store entry and emits exactly one
//! [`WindowIpc::BufferAck`] when the last holder is gone
//! ([`V4Host::poll_encode_results`]). A frame nobody took — no subscriber, an
//! inline encode, every worker refusing it — is acked in the call that
//! dispatched it. [`V4Server::run`] selects on
//! [`V4Host::encode_ready`] so a completion drains without a polling tick.
//!
//! Layer frames never take this path: they arrive already encoded, are handled
//! synchronously, and no compositor buffer is held for them, so they keep
//! their existing path and emit no `BufferAck`.

use std::collections::{BTreeMap, BTreeSet};
use std::os::fd::OwnedFd;
use std::sync::Arc;
use std::time::{Duration, Instant};

use iroh::endpoint::{Connection, RecvStream, SendStream};
use nesprotocol::audio_ipc::AudioConfig;
use nesprotocol::v4::audio::{AudioStreamDescriptor, CODEC_OPUS, ChannelLayout};
use nesprotocol::v4::control::{
    CaptureSources, ControlMessage, DecodedControl, WindowInfo, WindowRole, decode_control_message,
    encode_control_message,
};
use nesprotocol::v4::errors;
use nesprotocol::v4::ids::{ClientId, StreamId, WindowId};
use nesprotocol::v4::input::CursorPresence;
use nesprotocol::v4::layer_ipc::LayerFormat;
use nesprotocol::v4::media::{
    MEDIA_HEADER_LEN, MEDIA_VERSION, MediaHeader, MediaKind, encode_media_header,
};
use nesprotocol::v4::window_ipc::{BufferFrame, WindowIpc};
use nesprotocol::v4::wire::{
    CONTROL_FRAME_PREFIX_LEN, FLAG_REQUEST, control_frame_len, decode_envelope,
    encode_control_frame, encode_envelope,
};
use nessession::{
    CapturedFrame, EncodeWorkerFactory, EncodedFrame, HostError, HostInput, HostOutput, HostSession,
};
use tokio::sync::{Notify, broadcast, mpsc};

use super::audio_ipc::{AudioEvent, AudioFrame};
use super::capture::UNMAPPED_WINDOW;
use super::capture_loop::LayerCapture;
use super::compositor_import::{ImportError, ImportedWindow};
use super::encode_worker::WorkerDispatchFactory;
use super::encoded::{CaptureFormat, EncodedSlot, PreEncodedFactory};
use super::frame_holds::{FrameHolds, Released};
use super::frame_store::{CompositorFrameStore, StoredFrame};
use super::hybrid_factory::{SourceEntry, SourceMap};
use super::input_lease::{InputLeases, InputMessage, LeaseEvent, LeaseOutcome};
use super::multi_client::{
    CLIENT_CONTROL_QUEUE, CLIENT_MEDIA_FRAMES, ClientHandle, ClientTable, serve_client,
};
use super::window_ipc::WindowIpcServer;

/// The one ALPN a Plan 2A connection speaks.
///
/// Declared once in `nesprotocol::v4` so the client and host cannot drift, and
/// re-exported here for the host binary.
pub use nesprotocol::v4::ALPN_V4;

/// The id Plan 2A gave its one client.
///
/// `ClientId` is the host's own name for a client; iroh names connections by
/// endpoint id. [`ClientTable`] hands this id to the first accepted connection
/// and counts upward, so a single client is still client 1 — the session
/// layer's statements about it, and every Plan 2A test that names it, stay
/// true.
pub const V4_CLIENT: ClientId = 1;

/// How long the control stream may fail to make progress before the session
/// ends.
///
/// Control is a reliable stream sitting in the same sequential loop as media.
/// An unbounded `write_all` to a client that stopped reading would hold that
/// loop and every datagram behind it, so each control write and the initial
/// stream accept are bounded. Five seconds is far longer than a healthy write
/// and far shorter than a client would wait before deciding the host is dead.
pub(super) const CONTROL_STREAM_TIMEOUT: Duration = Duration::from_secs(5);

/// The application close code for a control stream this host cannot read.
///
/// The stream's length framing was intact, so the peer spoke the wire badly
/// rather than slowly; there is no message to answer and no way to resynchronise
/// a stream whose contents are unknown. Non-zero on purpose: 0 is a clean end,
/// and a client that logged "clean close" after sending nonsense would hide the
/// bug it needs to fix.
const CLOSE_UNREADABLE_CONTROL: u32 = 0x10;

/// How long one window IPC write may fail to make progress.
///
/// The compositor is local and its socket has room for many requests; a write
/// that blocks means it stopped reading. The client session is already waiting
/// behind this write, so it is bounded rather than allowed to stall the
/// connection indefinitely.
const WINDOW_IPC_SEND_TIMEOUT: Duration = Duration::from_secs(2);

/// How often the server retries a window IPC message that failed to send.
///
/// A failed `BufferAck` is the only copy of the release for a held `wl_buffer`.
/// Waiting for the next catalog event can mean waiting forever on a static
/// window, so the idle loops wake on this interval and try again. Half a second
/// bounds the extra hold a compositor stall can cause without making a healthy
/// connection do any work.
const WINDOW_IPC_RETRY_INTERVAL: Duration = Duration::from_millis(500);

/// How many accepted connections may wait for the owner to name one.
///
/// Accepting is decoupled from naming so a handshake in progress never delays
/// the owner; the depth only has to hold a burst of dials.
const ACCEPT_QUEUE: usize = 8;

/// How many connection events may wait for the owner.
///
/// Control envelopes and departures from every connection share this channel
/// with the host's own producers (capture, the compositor reader). It is the
/// owner's input backlog, not a per-client budget: a full channel slows every
/// connection's sender, which is the backpressure the wire already has.
const OWNER_EVENT_QUEUE: usize = 64;

/// How many consecutive compositor frame imports may fail before the window's
/// sessions are retired.
///
/// One failure can be a transient fence or a buffer the device cannot import
/// yet; three in a row is a window whose source this host cannot encode. The
/// sessions are retired with `CAPTURE_UNAVAILABLE` and every frame is still
/// acked, so the compositor is not stalled and the client is told why.
const IMPORT_FAILURE_LIMIT: u32 = 3;

/// How long a shutdown waits for encode workers to finish.
///
/// A worker inside a GPU encode cannot be interrupted, so joining it can take
/// arbitrarily long — a hung encoder would keep the hub from ever exiting.
/// The shutdown asks every worker to stop first and waits this long for all of
/// them together. A worker that misses it is detached, and the frames it still
/// reads are left unacknowledged: acknowledging a buffer an encoder is still
/// reading would let the compositor reuse it, and closing the compositor
/// connection (`cancel_all` on its side) is what releases those holds.
const ENCODE_SHUTDOWN_BOUND: Duration = Duration::from_millis(250);

/// The application close code for a connection that did not speak [`ALPN_V4`].
///
/// The endpoint advertises one ALPN; a peer that negotiated another one asked
/// this host for a protocol it does not serve. Non-zero so the refusal is not
/// mistaken for a clean end of a v4 session.
const CLOSE_NOT_V4: u32 = 0x12;

/// What the synthetic window claims about itself.
///
/// The layer IPC has no window identity, so the host advertises the one surface
/// it captures under [`super::capture::SYNTHETIC_WINDOW`]. The size and rate
/// are the values the capture was configured with, not measurements.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct V4HostConfig {
    /// The synthetic window's id.
    pub window: WindowId,
    /// Its logical width in pixels.
    pub width: u32,
    /// Its logical height in pixels.
    pub height: u32,
    /// The frame rate capture is configured to produce.
    pub fps: u16,
    /// The v4 codec id the layer encodes with.
    ///
    /// The layer's IPC carries a codec per frame, and `nescapture` defaults to
    /// AV1. A host that advertises one codec while consuming another hands the
    /// client bytes for a decoder it did not negotiate, so this is pinned at
    /// construction and every frame is checked against it.
    pub codec_id: u16,
}

impl V4HostConfig {
    fn window_info(self) -> WindowInfo {
        WindowInfo {
            id: self.window,
            title: "Layer capture".to_owned(),
            app_id: None,
            role: WindowRole::Regular,
            width: self.width,
            height: self.height,
            focused: true,
            fullscreen: false,
            primary: true,
            // Plan 2A is the implicit-layer path. The compositor is not
            // consulted, so claiming a compositor buffer would be a lie.
            sources: CaptureSources::LAYER,
            has_overlays: false,
        }
    }
}

/// One input to the v4 host.
#[derive(Debug)]
pub enum V4Event {
    /// Envelope bytes from a client's reliable control stream.
    Control {
        /// Who sent them.
        client: ClientId,
        /// One complete envelope, without the stream's length prefix.
        bytes: Vec<u8>,
    },
    /// One capture event and the frame it was already encoded into.
    ///
    /// Both halves travel together so the slot publish and the session's frame
    /// handling can happen without an await between them. The capture loop
    /// ([`super::capture_loop::CaptureLoop`]) is the only producer.
    Frame {
        /// What capture produced.
        captured: CapturedFrame,
        /// What the layer encoded for it.
        encoded: EncodedFrame,
        /// The v4 codec id the IPC frame named.
        ///
        /// Carried per frame rather than inferred from the host: the layer is
        /// the authority on what it encoded, and a mismatch must be dropped
        /// before it reaches a client that negotiated a different codec.
        codec_id: u16,
    },
    /// One client's connection is gone.
    ClientGone(ClientId),
    /// One message from the compositor's window IPC.
    ///
    /// The compositor dials the hub; a hub that is not listening is not an
    /// error on either side. The catalog, the primary hint and the buffer
    /// answers all arrive through this variant.
    Window(WindowIpc),
    /// The compositor's window IPC connection ended.
    ///
    /// Not fatal: the mirror and the frame store are cleared so no client is
    /// told about a catalog that no longer has a producer, and the server
    /// accepts a fresh connection when the compositor comes back.
    CompositorGone,
    /// One committed compositor buffer, with its descriptors and the capture
    /// record to hand the sessions once it is imported.
    ///
    /// The descriptors are the wire's list: one per plane, in order, then the
    /// mandatory sync fd. The host imports them into the store its encoders
    /// read, handles `captured` in the same task, and only then acknowledges
    /// `(frame.window, frame.seq)`.
    CompositorFrame {
        /// The buffer and its geometry.
        frame: BufferFrame,
        /// The plane descriptors followed by the sync fd.
        fds: Vec<OwnedFd>,
        /// The capture record the sessions encode for this frame.
        captured: CapturedFrame,
    },
    /// One layer-encoded frame and the process that sent it.
    ///
    /// The catalog host reads layer datagrams with `SO_PASSCRED`, so the pid is
    /// the kernel's, not the payload's. The capture names no window: the host
    /// replaces it with whatever `WindowIpc::LayerStream` bound the pid to.
    LayerFrame(LayerCapture),
    /// One event from the encoder's audio IPC, already admitted as part of a
    /// 48 kHz stereo Opus stream.
    ///
    /// [`super::audio_ipc::AudioIpcReader`] produces these over a bounded
    /// channel and a forwarding task hands them to the host loop in arrival
    /// order. The description becomes the session's one audio assignment and
    /// every packet becomes one datagram for each stereo client.
    Audio(AudioEvent),
}

/// Imports one compositor plane list into the frame a store holds.
///
/// Production is [`super::compositor_import::CompositorImporter`], which owns
/// the process's [`pixelforge::vulkan::VideoContext`](pixelforge::vulkan::VideoContext);
/// the host does not know how a DMA-BUF becomes an image. The seam is a trait
/// so the frame path's ordering — import, store, encode, ack — is testable
/// without a GPU.
pub trait FrameImporter<F: StoredFrame> {
    /// Import `frame`, whose descriptors are `fds` (planes in order, then the
    /// sync fd).
    ///
    /// The returned frame is shared: the store and every encode reading it hold
    /// the same `Arc`.
    fn import(&self, frame: &BufferFrame, fds: &[OwnedFd]) -> Result<Arc<F>, ImportError>;
}

/// One output from the v4 host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum V4Output {
    /// One control envelope for a client.
    Control {
        /// Who should receive it.
        client: ClientId,
        /// One complete envelope, without the stream's length prefix.
        bytes: Vec<u8>,
    },
    /// One complete media datagram for a client.
    Video {
        /// Who should receive it.
        client: ClientId,
        /// The datagram, header included.
        datagram: Vec<u8>,
    },
    /// One complete audio datagram for a client.
    ///
    /// One Opus packet, already wrapped in a [`MediaHeader`] with
    /// [`MediaKind::Audio`]. The same bytes go to every client that advertised
    /// stereo: the encoder ran once, not once per client.
    Audio {
        /// Who should receive it.
        client: ClientId,
        /// The datagram, header included.
        datagram: Vec<u8>,
    },
    /// The connection must be closed with a non-zero application code.
    ///
    /// Only an unreadable control frame produces one: the stream's framing was
    /// intact, so the peer is speaking this wire badly rather than merely
    /// slowly, and there is no request to answer. Everything else ends with a
    /// normal close so a client can tell a protocol refusal from a session that
    /// finished.
    Close {
        /// Whose connection to close: the peer that sent the unreadable frame.
        client: ClientId,
        /// The application close code; never zero.
        code: u32,
        /// Why, for the peer's log and ours.
        reason: &'static str,
    },
    /// One message for the compositor's window IPC, not for a client.
    ///
    /// `BufferRequest` when a client subscribes, `BufferCancel` when the last
    /// subscription for a window ends, and `BufferAck` after the sessions have
    /// finished with an exported frame.
    WindowIpc(WindowIpc),
    /// One input frame for nescope's input IPC, already targeted at its window.
    ///
    /// Only a connection holding the window's lease produces one. The host
    /// publishes [`TargetedInput::encode`]'s bytes to its input sink before
    /// returning this record, so the frame reaches nescope even though no
    /// client connection carries it. The owner does not route it again.
    Input(TargetedInput),
}

/// The input IPC's version byte, distinct from v2's unversioned event.
///
/// Task 5's nescope decoder reads a frame beginning with this byte as targeted
/// input; the old `[type][payload]` frame keeps its v2 meaning.
pub const INPUT_IPC_VERSION: u8 = 1;

/// The targeted-input payload is one keyboard event.
pub const INPUT_IPC_KIND_KEY: u8 = 0;

/// The targeted-input payload is one pointer event.
pub const INPUT_IPC_KIND_POINTER: u8 = 1;

/// One input event addressed to the host window it belongs to.
///
/// The input IPC is shared by every window, so the frame carries the window
/// explicitly. Its layout is:
///
/// ```text
/// [version u8 = 1][window u32 LE][kind u8][payload]
/// ```
///
/// `kind` is [`INPUT_IPC_KIND_KEY`] or [`INPUT_IPC_KIND_POINTER`]. A key's
/// payload is `[mode u8][action u8][symbol u32][usage u16][modifiers u16]`
/// followed by `[text_present u8]` and, when present, `[len u16][utf8 bytes]`.
/// A pointer's payload is `[x u32][y u32][kind u8][button u8][amount i32]`.
///
/// The window is 32 bits on this IPC, the width nescope's catalog uses; a v4
/// window id above that cannot be addressed by it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetedInput {
    /// The host window the event belongs to.
    pub window: WindowId,
    /// The event itself.
    pub event: InputMessage,
}

impl TargetedInput {
    /// Encode one frame for nescope's input IPC.
    pub fn encode(&self) -> Vec<u8> {
        debug_assert!(
            self.window <= u64::from(u32::MAX),
            "the input IPC addresses windows with 32 bits"
        );
        let mut bytes = Vec::with_capacity(64);
        bytes.push(INPUT_IPC_VERSION);
        bytes.extend_from_slice(&(self.window as u32).to_le_bytes());
        match &self.event {
            InputMessage::Key(key) => {
                bytes.push(INPUT_IPC_KIND_KEY);
                bytes.push(key.mode.to_byte());
                bytes.push(key.action.to_byte());
                bytes.extend_from_slice(&key.symbol.to_le_bytes());
                bytes.extend_from_slice(&key.usage.to_le_bytes());
                bytes.extend_from_slice(&key.modifiers.to_le_bytes());
                match &key.text {
                    Some(text) => {
                        bytes.push(1);
                        // A v4 key commit came off a u16-length TLV, so it
                        // already fits. Clamp against a hand-built message
                        // rather than write a length that would desynchronise
                        // the frame.
                        let mut len = text.len().min(u16::MAX as usize);
                        while !text.is_char_boundary(len) {
                            len -= 1;
                        }
                        bytes.extend_from_slice(&(len as u16).to_le_bytes());
                        bytes.extend_from_slice(&text.as_bytes()[..len]);
                    }
                    None => bytes.push(0),
                }
            }
            InputMessage::Pointer(pointer) => {
                bytes.push(INPUT_IPC_KIND_POINTER);
                bytes.extend_from_slice(&pointer.x.to_le_bytes());
                bytes.extend_from_slice(&pointer.y.to_le_bytes());
                bytes.push(pointer.kind.to_byte());
                bytes.push(pointer.button);
                bytes.extend_from_slice(&pointer.amount.to_le_bytes());
            }
        }
        bytes
    }
}

/// One host output as the connection it addresses sees it.
///
/// The address is gone because the connection already knows whose it is: a
/// connection task writes only the outputs [`client_output`] returned for its
/// own [`ClientId`]. Splitting here keeps the host's output list flat — one
/// `Vec<V4Output>` per event, as before — while a connection never has to
/// inspect a `client` field or guess whether a message is its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientOutput {
    /// One complete control envelope, without the stream's length prefix.
    Control(Vec<u8>),
    /// One whole frame's datagrams, in packet order.
    ///
    /// A frame is queued as a unit — one media slot whatever its packet count —
    /// because a decoder needs every packet of a frame to use any of it. A
    /// per-packet queue would overflow inside one keyframe for a healthy client
    /// and make large frames undeliverable.
    VideoFrame(Vec<Vec<u8>>),
    /// One audio datagram: one Opus packet, header included.
    ///
    /// Audio is one datagram per packet, not a multi-packet frame, but it
    /// travels the same datagram path and takes one media slot.
    Audio(Vec<u8>),
    /// Close this client's connection with a non-zero application code.
    Close {
        /// The application close code; never zero.
        code: u32,
        /// Why, for the peer's log and ours.
        reason: &'static str,
    },
}

/// Split one host output into the client it addresses and what that client's
/// connection should handle.
///
/// `None` only for [`V4Output::WindowIpc`], which belongs to the compositor,
/// and [`V4Output::Input`], which the host already published to nescope's
/// input IPC. Every client-addressed output is returned, so a router that uses
/// this cannot silently drop a client's control, media or close. A lone
/// [`V4Output::Video`] is a one-packet frame; the owner coalesces a frame's
/// packets into one [`ClientOutput::VideoFrame`] before routing.
/// [`V4Output::Audio`] is one Opus packet and becomes
/// [`ClientOutput::Audio`], which the owner routes as a one-datagram media
/// slot.
pub fn client_output(output: V4Output) -> Option<(ClientId, ClientOutput)> {
    match output {
        V4Output::Control { client, bytes } => Some((client, ClientOutput::Control(bytes))),
        V4Output::Video { client, datagram } => {
            Some((client, ClientOutput::VideoFrame(vec![datagram])))
        }
        V4Output::Audio { client, datagram } => Some((client, ClientOutput::Audio(datagram))),
        V4Output::Close {
            client,
            code,
            reason,
        } => Some((client, ClientOutput::Close { code, reason })),
        V4Output::WindowIpc(_) | V4Output::Input(_) => None,
    }
}

/// Which producer a window's next session would use.
///
/// This is the same choice [`super::hybrid_factory::HybridFactory`] makes from
/// the [`SourceMap`] entry: the compositor whenever its bit is set, the layer
/// only when it is the sole source and the window has no overlays, and nothing
/// otherwise. The host compares it before and after a catalog change to know
/// whether a live session's producer has been replaced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SelectedSource {
    /// The compositor's committed buffer.
    Compositor,
    /// The layer's already-encoded datagrams.
    Layer,
    /// No producer the factory would accept.
    None,
}

impl SelectedSource {
    /// The source `entry` selects, if the map has one.
    fn of(entry: Option<SourceEntry>) -> Self {
        match entry.map(|entry| entry.selected()) {
            Some(selected) if selected == CaptureSources::COMPOSITOR => Self::Compositor,
            Some(selected) if selected == CaptureSources::LAYER => Self::Layer,
            _ => Self::None,
        }
    }

    /// The name this source has in the host's one switch log line.
    fn name(self) -> &'static str {
        match self {
            Self::Compositor => "compositor",
            Self::Layer => "layer",
            Self::None => "none",
        }
    }
}

/// The fastest rate at which the host relays one connection's motion.
///
/// A mouse can report far faster than a viewer can read or the network needs
/// to carry, and presence has no acknowledgement to make every sample matter.
/// Coalescing to the latest position at 30 Hz keeps a viewer from multiplying
/// its traffic by the number of watchers at input rate; the idle retry path
/// flushes the last position even when the motion has stopped.
const CURSOR_RELAY_INTERVAL: Duration = Duration::from_millis(33);

/// One connection's last presence on one window, and what was last relayed.
///
/// `latest` is the coalescing point: a newer motion replaces it and is sent
/// only when the rate allows. `relayed` says whether the latest position has
/// reached the window's other viewers, so the idle flush can finish a burst.
#[derive(Debug)]
struct CursorRelay {
    latest: CursorPresence,
    relayed: Option<CursorPresence>,
    last: Option<Instant>,
}

/// The host side of one v4 session: a catalog, sessions and the slot they read.
pub struct V4Host<F: StoredFrame + 'static = ImportedWindow> {
    host: HostSession,
    config: V4HostConfig,
    /// The layer's slot, for a Plan 2A host. A catalog host has none: its
    /// frames arrive through the compositor import path, not the layer.
    slot: Option<EncodedSlot>,
    /// The per-window source statement the encoder factory chooses from.
    ///
    /// The host is its only writer: every catalog `Opened`/`Changed`/`Closed`
    /// and every layer `LayerStream`/`LayerGone` lands here. The factory holds
    /// the same `Arc`, so the next subscription sees the source change without
    /// any encoder being swapped under a live session.
    source_map: Arc<SourceMap>,
    /// The windows the compositor has been asked for buffers of.
    ///
    /// The catalog is not a subscription list. A window enters this set only
    /// after a client's subscription is accepted, and leaves it when the last
    /// subscription for that window ends. Keeping the set here — rather than
    /// re-deriving it from the sessions on every message — is what makes the
    /// request and the cancel each happen exactly once.
    requested: BTreeSet<WindowId>,
    /// Windows a refused subscription asked the compositor to rebind.
    ///
    /// A selected `LAYER` with no registered entry sends one `BufferRequest`,
    /// because that is what makes nescope re-send the `LayerStream` a lost
    /// datagram took. The set keeps a client retrying a refusal from producing
    /// one request per attempt; the binding clears it.
    layer_refresh_requested: BTreeSet<WindowId>,
    /// Which catalog entries the compositor published.
    ///
    /// Plan 2A's synthetic window lives in the same catalog and must survive a
    /// compositor disconnect: it was not the compositor's to close. Only these
    /// ids are cleared when the window IPC connection ends.
    compositor_windows: BTreeSet<WindowId>,
    /// The imported compositor frames, for a catalog host.
    ///
    /// The same store the factory's encoders read, so a frame the host imports
    /// is the frame they encode. `None` for a 2A layer host: its frames are
    /// already encoded when they arrive, and there is nothing to import.
    frame_store: Option<Arc<CompositorFrameStore<F>>>,
    /// How a committed buffer becomes the frame this host stores.
    ///
    /// `None` for a 2A layer host. A catalog host is built with one, so it
    /// never has to guess what raw descriptors mean.
    importer: Option<Box<dyn FrameImporter<F>>>,
    /// The compositor frames this host holds, and who is still reading each.
    ///
    /// The encode runs on a worker, so "may this buffer be acknowledged" is
    /// not known when the frame is imported. Every `EncodeQueued` and
    /// `EncodeReleased` the session layer reports lands here; the store entry
    /// is released and exactly one ack emitted when the last holder is gone.
    frames: FrameHolds,
    /// Raised when an encode worker posts a completion.
    ///
    /// One signal for the whole host: the owner loop waits on it and drains
    /// every session, so a completion never has to be attributed to the worker
    /// that produced it. `Notify` keeps one permit, which is what makes a
    /// completion that arrives while the loop is dispatching an earlier one
    /// visible on the next iteration instead of being lost.
    encode_wake: Arc<Notify>,
    /// Encode results that named a frame or a holder this host no longer had.
    ///
    /// Counted rather than logged per result: a frame acked by a close or a
    /// source switch still has a worker that reports its release, and a refused
    /// submit reports a release the tracker never counted in. Both are
    /// expected, and neither may panic or free a frame twice.
    ignored_encode_results: u64,
    /// Encode workers a shutdown detached instead of joining.
    ///
    /// Counted, not logged per worker: each one was inside an encode that
    /// outlived [`ENCODE_SHUTDOWN_BOUND`], so its frame was left
    /// unacknowledged for the compositor's own `cancel_all` to release. A
    /// non-zero count is how an operator sees that the bound was hit.
    abandoned_encode_workers: u64,
    /// Compositor frames whose import failed, since start.
    import_failures: u64,
    /// `(window, modifier)` pairs already reported at `warn`.
    ///
    /// An unsupported buffer fails on every frame; logging each one at warn
    /// would bury the first and only actionable line. The count above keeps the
    /// rate visible.
    import_warned: BTreeSet<(WindowId, u64)>,
    /// Consecutive import failures per window.
    ///
    /// Reset by a successful import. A window whose buffers never import is
    /// retired after [`IMPORT_FAILURE_LIMIT`], so an unsupported modifier
    /// cannot leave a session holding an encoder slot over a frozen stream.
    import_streaks: BTreeMap<WindowId, u32>,
    /// The last committed buffer size per window, once one has arrived.
    ///
    /// This is the pixel size the catalog promises and encoders are made for.
    /// It is cleared when the window closes or the compositor leaves; a catalog
    /// message never discards it, because only a frame proves a new size.
    buffer_sizes: BTreeMap<WindowId, (u32, u32)>,
    /// Buffer acknowledgements whose window IPC write failed, per window.
    ///
    /// An ack is the only thing that releases nescope's held `wl_buffer`. A
    /// failed send used to drop it, which left that buffer held for the life of
    /// the compositor session. Keeping the sequence here lets the next
    /// reconcile — and the server's idle retry — deliver it again. Duplicates
    /// are harmless: nescope only releases a hold whose sequence matches.
    pending_acks: BTreeMap<WindowId, BTreeSet<u32>>,
    /// Windows whose buffers this host gave up importing.
    ///
    /// Set after [`IMPORT_FAILURE_LIMIT`] consecutive failures and cleared only
    /// when the compositor session ends. nescope keeps publishing `COMPOSITOR`
    /// for the same buffers, so without this a later `Changed` would restore the
    /// source, the client would re-subscribe, and the next frame would fail the
    /// same way. A compositor restart is the only thing that can change the
    /// importer's verdict here.
    unimportable: BTreeSet<WindowId>,
    /// The pid-to-window bindings the compositor published.
    ///
    /// `WindowIpc::LayerStream` is a binding, not a source claim: it says whose
    /// layer datagrams carry a window, and the catalog's `sources` still decide
    /// whether the window has a layer at all. A frame whose sender is not here
    /// names no window and is dropped.
    ///
    /// One entry per pid, because one process's layer captures one surface; a
    /// repeated binding for the same pair is the same entry. Cleared with the
    /// compositor session, whose window ids do not outlive it.
    layer_windows: BTreeMap<u32, WindowId>,
    /// Layer frames refused because their sender had no binding.
    ///
    /// Counted, not logged per frame: a layer that starts before its
    /// `LayerStream` (or one whose binding was lost) would otherwise fill the
    /// log at frame rate, and the count is what says it happened.
    dropped_unknown_layer_pid: u64,
    /// Layer frames refused because their codec was not the window's entry.
    ///
    /// Rate-limited the same way as the unknown-pid drops: a layer configured
    /// against its catalog entry emits every frame with the wrong codec, and
    /// one warn line plus a count is what makes that visible without burying
    /// the log.
    dropped_layer_codec: u64,
    /// Layer frames refused because their picture was not the window's entry.
    ///
    /// A layer that restarted at another size keeps sending the old one until
    /// its catalog entry catches up; counted and rate-limited for the same
    /// reason as the codec drops.
    dropped_layer_picture: u64,
    /// Layer bindings a catalog change removed because the window stopped
    /// advertising `LAYER`.
    ///
    /// A `LayerGone` is the normal retraction. This counts the times the hub had
    /// to remove a binding the compositor did not retract, so a lost message is
    /// visible rather than leaving a pid pointed at a window nothing supplies.
    healed_layer_bindings: u64,
    /// Layer windows a `LayerGone` retired because the layer was their selected
    /// source.
    ///
    /// This is the lost-`Changed` backstop: when the catalog never said the
    /// layer left, the binding retraction is the only signal that a layer
    /// session has no publisher. Counted so the backstop firing is visible
    /// rather than indistinguishable from a quiet retraction.
    retired_layer_windows: u64,
    /// The one controller per window, and the keys each connection holds.
    ///
    /// The host applies control messages and connection lifecycle to this
    /// table; the table owns every decision about who may input. The server
    /// ticks it once a second so its grace, pending and idle timers run even
    /// when no message arrives.
    input_leases: InputLeases,
    /// Where a targeted input frame goes, when an input IPC is listening.
    ///
    /// `None` in a host built without one (every test host that does not need
    /// input, and any future embedding that drives input another way). The
    /// host still returns [`V4Output::Input`] either way, so the decision is
    /// observable without a socket.
    input_sink: Option<broadcast::Sender<Vec<u8>>>,
    /// The next request id the host will hand a viewer's `ControlRequest`.
    ///
    /// One counter for every window, as the protocol requires: a decision
    /// names only the id, so two pending requests may never share one.
    next_request_id: u64,
    /// The last cursor presence one connection sent for one window.
    ///
    /// Presence is relayed, not applied to a seat, so this is not lease state.
    /// It exists so a disconnect or unsubscribe can tell the window's
    /// remaining viewers that the cursor left, and so a new viewer can be
    /// shown a stationary pointer. Each entry coalesces motion to the latest
    /// position; `relayed` and `last` cap the relay rate.
    cursor_relays: BTreeMap<(ClientId, WindowId), CursorRelay>,
    /// The audio stream description the encoder last sent, if one has arrived.
    ///
    /// Plan 3C Task 4 turns this into the session's one `StreamAssigned` and
    /// wraps each packet in a [`MediaHeader`] for every stereo client. The
    /// description is kept so a packet can be timestamped at the stream's own
    /// rate and so the test can read what was admitted.
    audio_config: Option<AudioConfig>,
    /// Audio frames the host loop has received since start.
    ///
    /// Counted as well as forwarded: a log line without a count cannot say
    /// whether a silent client was never sent audio or received it and dropped
    /// it. The frames themselves are not queued — each is fanned out as it
    /// arrives.
    audio_frames: u64,
}

impl V4Host<ImportedWindow> {
    /// A host offering one synthetic window.
    ///
    /// # Panics
    ///
    /// When `factory` does not capture `config.window`, when the config names
    /// no window, codec, picture or frame rate, or when the config's codec is
    /// not the codec the factory's layer encodes. Those are construction bugs:
    /// there would be no slot to publish into, a catalog entry describing a
    /// window that cannot exist, or every frame would be dropped as a codec
    /// mismatch, and all would look like a capture gap later.
    pub fn new(factory: PreEncodedFactory, config: V4HostConfig) -> Self {
        assert_ne!(config.window, 0, "window id 0 names no window");
        assert_ne!(config.codec_id, 0, "codec id 0 names no codec");
        assert_eq!(
            factory.codec_id(config.window),
            Some(config.codec_id),
            "the host must pin the codec the factory's layer actually encodes"
        );
        let picture = factory.format(config.window).unwrap_or_else(|| {
            panic!(
                "the factory has no layer entry for window {}; the host would advertise a window it cannot publish",
                config.window
            )
        });
        assert!(
            picture.width == config.width
                && picture.height == config.height
                && picture.fps == config.fps,
            "the catalog must describe the picture the layer actually produces: \
             config {}x{}@{} but the layer captures {}x{}@{}",
            config.width,
            config.height,
            config.fps,
            picture.width,
            picture.height,
            picture.fps
        );
        assert!(
            config.width > 0 && config.height > 0 && config.fps > 0,
            "the synthetic window must name a picture and a frame rate"
        );
        let slot = factory.slot(config.window).unwrap_or_else(|| {
            panic!(
                "the factory does not capture window {}; the host would advertise a window it cannot publish",
                config.window
            )
        });
        let mut host = HostSession::new(factory);
        // No client is connected yet, so this addresses nobody. The catalog is
        // replayed from `on_hello` when one arrives.
        let info = config.window_info();
        let synthetic_sources = info.sources;
        let synthetic_overlays = info.has_overlays;
        let _ = host.window_opened(info);
        let source_map = SourceMap::new();
        source_map.set(config.window, synthetic_sources, synthetic_overlays);
        tracing::info!(
            window = config.window,
            width = config.width,
            height = config.height,
            fps = config.fps,
            "advertising the synthetic layer-capture window"
        );
        Self {
            host,
            config,
            slot: Some(slot),
            source_map: Arc::new(source_map),
            requested: BTreeSet::new(),
            layer_refresh_requested: BTreeSet::new(),
            compositor_windows: BTreeSet::new(),
            frame_store: None,
            importer: None,
            frames: FrameHolds::new(),
            encode_wake: Arc::new(Notify::new()),
            ignored_encode_results: 0,
            abandoned_encode_workers: 0,
            import_failures: 0,
            import_warned: BTreeSet::new(),
            import_streaks: BTreeMap::new(),
            buffer_sizes: BTreeMap::new(),
            pending_acks: BTreeMap::new(),
            unimportable: BTreeSet::new(),
            layer_windows: BTreeMap::new(),
            dropped_unknown_layer_pid: 0,
            dropped_layer_codec: 0,
            dropped_layer_picture: 0,
            healed_layer_bindings: 0,
            retired_layer_windows: 0,
            input_leases: InputLeases::new(),
            input_sink: None,
            next_request_id: 0,
            cursor_relays: BTreeMap::new(),
            audio_config: None,
            audio_frames: 0,
        }
    }
}

/// The production worker wiring, for a host whose frames a GPU encodes.
///
/// Separate from the main impl because a worker thread holds an `Arc` of the
/// stored frame, so the store it reads must be shareable across threads. A
/// layer host never satisfies this and never needs to: it encodes inline.
impl<F: StoredFrame + Send + Sync + 'static> V4Host<F> {
    /// Run compositor encodes on one worker per session.
    ///
    /// The one production call site for [`Self::enable_async_encode`]: it
    /// builds the real factory over this host's frame store and gives it this
    /// host's [`Self::encode_wake`], so a completion always reaches the loop
    /// that is waiting for it.
    ///
    /// It does not make every session a worker: the session factory decides per
    /// window ([`nessession::EncoderFactory::wants_worker`]), and the hybrid
    /// factory answers `false` for a layer window, whose frames never enter the
    /// store a worker dispatch reads.
    ///
    /// # Panics
    ///
    /// When this host has no frame store. That is a layer host, whose frames
    /// arrive already encoded; the building bug is calling this for one.
    pub fn enable_worker_encodes(&mut self) {
        let Some(store) = &self.frame_store else {
            panic!(
                "only a compositor host encodes frames on workers; this host has no frame store"
            );
        };
        let factory = WorkerDispatchFactory::new(Arc::clone(store), self.encode_wake());
        self.host.enable_async_encode(factory);
    }
}

impl<F: StoredFrame + 'static> V4Host<F> {
    /// A host whose catalog comes from the compositor, starting empty.
    ///
    /// Plan 2A's [`V4Host::new`] advertises one synthetic window the layer
    /// captures. A 2B host has no such window: the compositor publishes the
    /// catalog over the window IPC, and until it does there is nothing to
    /// advertise. A missing compositor is therefore an empty catalog, not a
    /// construction failure.
    ///
    /// `store` is where the frame path imports compositor frames, and it is
    /// the same store the factory's encoders read. One `Arc` for both is what
    /// makes "the frame the host imported" and "the frame an encoder read" the
    /// same object.
    ///
    /// `importer` turns one committed buffer into the frame `store` holds.
    /// Production is [`super::compositor_import::CompositorImporter`]; tests
    /// use a stand-in so the import/store/encode/ack order is provable without
    /// a GPU.
    ///
    /// `config` still names the pinned codec; its window and picture describe
    /// the 2A layer slot and are unused here, because the compositor's records
    /// are the authority for every catalog field.
    ///
    /// `sources` is the map this host writes and the encoder factory chooses
    /// from. It is an explicit argument rather than a fresh map because a
    /// hybrid factory holds the same `Arc`: a host that made its own would
    /// leave that factory reading an empty map and refusing every subscription.
    /// A caller with no source-selecting factory still passes a map; it costs
    /// one allocation and keeps the constructor's contract single.
    ///
    /// # Panics
    ///
    /// When `config.codec_id` is zero. That is a construction bug: every frame
    /// would be dropped as a codec mismatch.
    pub fn new_with_catalog(
        factory: impl nessession::EncoderFactory + 'static,
        store: Arc<CompositorFrameStore<F>>,
        importer: Box<dyn FrameImporter<F>>,
        sources: Arc<SourceMap>,
        config: V4HostConfig,
    ) -> Self {
        assert_ne!(config.codec_id, 0, "codec id 0 names no codec");
        let host = HostSession::new(factory);
        tracing::info!(
            codec_id = config.codec_id,
            "v4 host starting with an empty compositor catalog"
        );
        Self {
            host,
            config,
            slot: None,
            source_map: sources,
            requested: BTreeSet::new(),
            layer_refresh_requested: BTreeSet::new(),
            compositor_windows: BTreeSet::new(),
            frame_store: Some(store),
            importer: Some(importer),
            frames: FrameHolds::new(),
            encode_wake: Arc::new(Notify::new()),
            ignored_encode_results: 0,
            abandoned_encode_workers: 0,
            import_failures: 0,
            import_warned: BTreeSet::new(),
            import_streaks: BTreeMap::new(),
            buffer_sizes: BTreeMap::new(),
            pending_acks: BTreeMap::new(),
            unimportable: BTreeSet::new(),
            layer_windows: BTreeMap::new(),
            dropped_unknown_layer_pid: 0,
            dropped_layer_codec: 0,
            dropped_layer_picture: 0,
            healed_layer_bindings: 0,
            retired_layer_windows: 0,
            input_leases: InputLeases::new(),
            input_sink: None,
            next_request_id: 0,
            cursor_relays: BTreeMap::new(),
            audio_config: None,
            audio_frames: 0,
        }
    }

    /// Give this host the input IPC it publishes targeted frames to.
    ///
    /// The sender is the one the input listener subscribed a receiver from. A
    /// host without one still routes input and returns [`V4Output::Input`];
    /// only the socket write is skipped.
    pub fn with_input_sink(mut self, sink: Option<broadcast::Sender<Vec<u8>>>) -> Self {
        self.input_sink = sink;
        self
    }

    /// The wake this host raises when an encode worker finishes a frame.
    ///
    /// The same `Arc` the workers hold. [`Self::encode_ready`] is the waiting
    /// form and is what the owner loop selects on; this is exposed for a
    /// caller that builds its own worker factory and must give it this host's
    /// signal.
    pub fn encode_wake(&self) -> Arc<Notify> {
        Arc::clone(&self.encode_wake)
    }

    /// Resolve when an encode worker has a completion waiting.
    ///
    /// The owner loop selects on this instead of polling: a completion raises
    /// the host's one wake, and `Notify` keeps a permit when there is no
    /// waiter yet, so a result posted while the loop was dispatching an
    /// earlier one is taken on the next iteration. Draining is
    /// [`Self::poll_encode_results`]'s job; this only says there may be
    /// something to drain.
    ///
    /// The future owns its `Arc`, so it borrows nothing from this host and can
    /// sit in a `select!` whose other branches call `&mut self`.
    pub fn encode_ready(&self) -> impl std::future::Future<Output = ()> + Send + 'static {
        let wake = Arc::clone(&self.encode_wake);
        async move { wake.notified().await }
    }

    /// Take every finished encode without blocking.
    ///
    /// Every completion ends one session's hold on one frame: an encode that
    /// produced packets, one that failed, one whose frame a replacement
    /// dropped, or one a stopping worker handed back. The first is turned into
    /// the same media the inline path produced; all of them release the
    /// session's hold, and the frame is acknowledged when it was the last.
    ///
    /// A frame whose last holder is gone here releases its store entry in the
    /// same call, so nothing an encode read outlives the read.
    pub fn poll_encode_results(&mut self) -> Vec<V4Output> {
        let results = self.host.drain_encode_results();
        self.session_outputs(results)
    }

    /// End every session, release every frame whose readers are done, and
    /// acknowledge each of those once.
    ///
    /// Called when the host stops serving. Every worker is asked to stop and
    /// they are waited for together, for at most [`ENCODE_SHUTDOWN_BOUND`]; a
    /// worker that misses the bound is detached rather than joined, because the
    /// encode it is inside cannot be interrupted and a hung encoder must not
    /// keep the hub alive. What a finished worker still held is released and
    /// acknowledged exactly as a close would; what an abandoned one may still
    /// be reading is **not** acknowledged, and closing the compositor
    /// connection is what releases those buffers.
    ///
    /// A frame already acked is not acked again: the tracker forgets it when
    /// its last holder releases it, and a release that arrives afterwards is
    /// ignored and counted.
    pub fn shutdown(&mut self) -> Vec<V4Output> {
        let ended = self.host.shutdown_workers(ENCODE_SHUTDOWN_BOUND);
        let mut outputs = self.session_outputs(ended.releases);
        if ended.abandoned > 0 {
            self.abandoned_encode_workers += ended.abandoned as u64;
            tracing::warn!(
                workers = ended.abandoned,
                bound_ms = ENCODE_SHUTDOWN_BOUND.as_millis(),
                "abandoned encode workers at shutdown; their frames are left to the compositor's cancel_all"
            );
        }
        outputs.extend(self.release_free_frames());
        outputs
    }

    /// Compositor frames this host still holds a buffer for.
    ///
    /// A frame leaves this set when its last reader releases it and it is
    /// acked, or when a close, a source switch or a restart gives up on it.
    /// Tests read it to prove a refused submit left no phantom holder.
    #[allow(dead_code)] // Read by the frame-hold tests; the frame path uses the tracker.
    pub fn frames_in_flight(&self) -> usize {
        self.frames.len()
    }

    /// Encode results that named a frame or a holder this host no longer had.
    ///
    /// Expected after a close or a source switch (a worker still reports the
    /// frame it was holding) and after a refused submit (which reports a
    /// release without a queue). Counted, never fatal.
    #[allow(dead_code)] // Read by the frame-hold tests; the count is also logged.
    pub fn ignored_encode_results(&self) -> u64 {
        self.ignored_encode_results
    }

    /// Encode workers a shutdown detached instead of joining.
    ///
    /// Each one missed [`ENCODE_SHUTDOWN_BOUND`] inside an encode, so the frame
    /// it was reading was left unacknowledged. Read by the shutdown tests; the
    /// count is also logged.
    #[allow(dead_code)]
    pub fn abandoned_encode_workers(&self) -> u64 {
        self.abandoned_encode_workers
    }

    /// Apply one batch of session outputs to the frame holds.
    ///
    /// `EncodeQueued`/`EncodeReleased` are bookkeeping, not wire messages: a
    /// queue adds the reporting client as a holder, and a release removes that
    /// one holder and acknowledges the frame if it was the last. Everything
    /// else is a wire output, translated exactly as before.
    ///
    /// Every call the host makes into the session layer goes through this, not
    /// just the frame path: a session that a close, a retirement or a failed
    /// retry ended reports its held frames in the same batch, and dropping one
    /// of those would leak the buffer until the window closed.
    fn session_outputs(&mut self, outputs: Vec<HostOutput>) -> Vec<V4Output> {
        let mut wire = Vec::with_capacity(outputs.len());
        for output in outputs {
            match output {
                HostOutput::EncodeQueued {
                    client,
                    window,
                    seq,
                } => {
                    if !self.frames.hold(window, seq, client) {
                        self.ignored_encode_results += 1;
                        tracing::debug!(
                            %client,
                            window,
                            seq,
                            ignored = self.ignored_encode_results,
                            "ignoring an encode queue for a frame this host no longer holds"
                        );
                    }
                }
                HostOutput::EncodeReleased {
                    client,
                    window,
                    seq,
                } => {
                    match self.frames.release(window, seq, client) {
                        Released::StillHeld => {}
                        Released::Last => {
                            // The tracker already dropped the entry with its
                            // last holder, so the ack is built without looking
                            // it up again.
                            wire.push(self.ack_frame(window, seq));
                        }
                        stale => {
                            debug_assert!(stale.is_stale());
                            self.ignored_encode_results += 1;
                            tracing::debug!(
                                %client,
                                window,
                                seq,
                                stale = ?stale,
                                ignored = self.ignored_encode_results,
                                "ignoring a release for a frame this host already finished"
                            );
                        }
                    }
                }
                other => wire.extend(encode_output(other)),
            }
        }
        wire
    }

    /// Apply one session-layer input and translate its outputs through the
    /// frame holds.
    fn session(&mut self, input: HostInput) -> Vec<V4Output> {
        let outputs = self.host.handle(input);
        self.session_outputs(outputs)
    }

    /// Apply the releases a session queued when it ended outside a call that
    /// returns outputs.
    ///
    /// `HostSession::retire_window` (and its picture variant) returns only a
    /// count; the frames its workers still held are queued for the next batch.
    /// The compositor frame path retires sessions in the middle of an event and
    /// can then return early — no subscriber, no store, a mismatched capture
    /// record — so it drains them here, through the same funnel as every other
    /// session output, and the last release acknowledges the frame.
    fn drain_session_releases(&mut self) -> Vec<V4Output> {
        let releases = self.host.drain_pending_releases();
        self.session_outputs(releases)
    }

    /// Give up one frame: drop its entry, release the store and ack it.
    ///
    /// Exactly once, because the tracker entry goes with it: a frame this
    /// answers `None` for is one another path already finished.
    fn finish_frame(&mut self, window: WindowId, seq: u32) -> Option<V4Output> {
        if !self.frames.finish(window, seq) {
            return None;
        }
        Some(self.ack_frame(window, seq))
    }

    /// Release one frame's store entry and build its ack.
    ///
    /// The caller has already removed the frame from the tracker — by taking
    /// its last holder or by giving the window up — so this must not check it
    /// again: the entry is exactly what makes the ack single.
    fn ack_frame(&mut self, window: WindowId, seq: u32) -> V4Output {
        if let Some(store) = &self.frame_store {
            store.release(window, seq);
        }
        V4Output::WindowIpc(WindowIpc::BufferAck { window, seq })
    }

    /// Give up every frame of `window`, acking each exactly once.
    ///
    /// The window is closing, changing source or losing its producer: no
    /// session can finish reading a frame whose window is gone, and the
    /// compositor still holds the buffers. A release that arrives later for
    /// one of these frames is ignored and counted.
    fn release_window_frames(&mut self, window: WindowId) -> Vec<V4Output> {
        let mut outputs = Vec::new();
        for seq in self.frames.take_window(window) {
            outputs.push(self.ack_frame(window, seq));
        }
        outputs
    }

    /// Give up every frame this host holds, acking each exactly once.
    ///
    /// Used when the compositor that exported them restarts. Every session on
    /// those windows has been closed first, so no worker still reads any of
    /// these frames and acknowledging all of them is safe; the next compositor
    /// starts a fresh sequence space, so none may survive the boundary.
    fn release_all_frames(&mut self) -> Vec<V4Output> {
        let held = self.frames.take_all();
        let mut outputs = Vec::with_capacity(held.len());
        for (window, seq) in held {
            outputs.push(self.ack_frame(window, seq));
        }
        outputs
    }

    /// Give up every frame no reader still holds, acking each exactly once.
    ///
    /// Used at shutdown. A frame a finished worker released is free by the time
    /// this runs, and so is one no session ever took; both are acknowledged
    /// here. A frame that still has a holder belongs to a worker the shutdown
    /// abandoned, and is deliberately **not** acknowledged: that worker may
    /// still be reading the pixels, and an ack would let the compositor hand
    /// the buffer to a new frame underneath it. Closing the compositor
    /// connection is what releases those holds, so they are left in the tracker
    /// rather than acked.
    fn release_free_frames(&mut self) -> Vec<V4Output> {
        let free = self.frames.take_free();
        let mut outputs = Vec::with_capacity(free.len());
        for (window, seq) in free {
            outputs.push(self.ack_frame(window, seq));
        }
        let still_held = self.frames.len();
        if still_held > 0 {
            tracing::warn!(
                frames = still_held,
                "leaving compositor frames unacknowledged: an abandoned encode worker may still read them"
            );
        }
        outputs
    }

    /// Run compositor encodes on one worker per session.
    ///
    /// A compositor host calls this once, before any client subscribes. A
    /// session created afterwards runs on a worker only when its factory says
    /// this window's encoder may leave the loop, and reports the hold and the
    /// release through [`Self::poll_encode_results`]. A layer window's factory
    /// answer is `false`, so that path stays synchronous; a session that
    /// already exists keeps the encoder it was born with.
    ///
    /// The factory is the caller's so a test can drive completions itself; a
    /// production host uses [`Self::enable_worker_encodes`], which builds the
    /// real one over this host's store and wake.
    #[allow(dead_code)] // Installed by tests; production uses `enable_worker_encodes`.
    pub fn enable_async_encode(&mut self, factory: impl EncodeWorkerFactory + 'static) {
        self.host.enable_async_encode(factory);
    }

    /// The lease table this host applies control messages to.
    ///
    /// The server only reads it; tests use it to observe the controller and
    /// pending request a message produced.
    #[allow(dead_code)] // Read by the input-routing tests; the server ticks through `tick`.
    pub fn input_leases(&self) -> &InputLeases {
        &self.input_leases
    }

    /// The lease table, for a test that seeds a controller directly.
    #[allow(dead_code)] // Used by the input-routing tests and a future policy hook.
    pub fn input_leases_mut(&mut self) -> &mut InputLeases {
        &mut self.input_leases
    }

    /// Advance the lease table's clock and return what it decided.
    ///
    /// The server calls this **once per second**, not per frame: grace,
    /// pending expiry and the idle timeout are all measured in whole seconds,
    /// and a per-frame tick would both cost work at capture rate and make the
    /// timers depend on the frame rate. The caller dispatches the outputs like
    /// any other event's.
    pub fn tick(&mut self, now_seconds: u64) -> Vec<V4Output> {
        let outcomes = self.input_leases.tick(now_seconds);
        self.apply_lease_outcomes(None, None, 0, outcomes)
    }

    /// The next host-wide request id. Never zero.
    fn next_request_id(&mut self) -> u64 {
        self.next_request_id = self.next_request_id.wrapping_add(1).max(1);
        self.next_request_id
    }

    /// Publish one targeted frame to nescope, when an input IPC is listening.
    ///
    /// `broadcast::Sender::send` fails only when no receiver exists, which is
    /// normal before nescope connects. Input is not buffered for a newcomer:
    /// a press with no listener is stale by the time one arrives, and the
    /// synthetic releases on disconnect are what keep a held key from
    /// surviving.
    fn publish_input(&self, targeted: &TargetedInput) {
        if let Some(sink) = &self.input_sink
            && sink.send(targeted.encode()).is_err()
        {
            tracing::trace!(
                window = targeted.window,
                "no input IPC listener is subscribed; dropping a targeted frame"
            );
        }
    }

    /// Route one input message from `client`, or refuse it.
    ///
    /// The lease table is the only authority: a connection may watch every
    /// window but may input only the one it controls. A refusal is a control
    /// answer (`InputRejected`), never a silent drop, so the client can tell
    /// its key did not land.
    fn route_input(&mut self, client: ClientId, input: InputMessage) -> Vec<V4Output> {
        let window = input.window();
        if !self.input_leases.may_input(client, window) {
            let reason = if self.input_leases.controller(window).is_some() {
                nesprotocol::v4::input::INPUT_REJECT_NOT_CONTROLLER
            } else {
                nesprotocol::v4::input::INPUT_REJECT_NO_LEASE
            };
            return encode_output(HostOutput::Control {
                client,
                message: ControlMessage::InputRejected { window, reason },
            })
            .into_iter()
            .collect();
        }

        // Held state is recorded before the frame is emitted so a disconnect
        // that races this call still has a key to release.
        self.input_leases
            .remember_input(client, window, input.clone());
        let targeted = TargetedInput {
            window,
            event: input,
        };
        self.publish_input(&targeted);
        vec![V4Output::Input(targeted)]
    }

    /// Translate one lease outcome into control replies and input frames.
    ///
    /// `fallback` is the client whose message caused an outcome with no
    /// addressee of its own: [`LeaseOutcome::Rejected`] is host-internal and
    /// names neither a window nor a request, so a client-triggered refusal is
    /// answered with the event's own window and request id when both are
    /// known. A tick has no client to answer and only logs the refusal.
    fn apply_lease_outcomes(
        &mut self,
        fallback: Option<ClientId>,
        window_hint: Option<WindowId>,
        request_id_hint: u64,
        outcomes: Vec<LeaseOutcome>,
    ) -> Vec<V4Output> {
        let mut outputs = Vec::new();
        for outcome in outcomes {
            match outcome {
                LeaseOutcome::Granted {
                    window,
                    connection,
                    lease,
                } => outputs.extend(encode_output(HostOutput::Control {
                    client: connection,
                    message: ControlMessage::ControlGranted {
                        window,
                        controller_label: None,
                        lease,
                    },
                })),
                LeaseOutcome::Relayed { to, event } => match event {
                    LeaseEvent::Request {
                        window, request_id, ..
                    } => outputs.extend(encode_output(HostOutput::Control {
                        client: to,
                        message: ControlMessage::ControlRequested {
                            window,
                            request_id,
                            requester_label: None,
                        },
                    })),
                    other => tracing::debug!(
                        ?other,
                        "a relayed lease event is not a request; nothing to send"
                    ),
                },
                LeaseOutcome::Rejected(reason) => {
                    if let (Some(client), Some(window)) =
                        (fallback, window_hint.filter(|window| *window != 0))
                    {
                        outputs.extend(encode_output(HostOutput::Control {
                            client,
                            message: ControlMessage::ControlRejected {
                                window,
                                request_id: request_id_hint,
                                reason: reason.to_wire(),
                            },
                        }));
                    } else {
                        // No requester to answer: a tick's internal refusal, or
                        // a decision for an id no window knows.
                        tracing::debug!(
                            reason = ?reason,
                            "a host-internal lease refusal changed nothing to send"
                        );
                    }
                }
                LeaseOutcome::RequestRejected {
                    to,
                    window,
                    request_id,
                    reason,
                } => outputs.extend(encode_output(HostOutput::Control {
                    client: to,
                    message: ControlMessage::ControlRejected {
                        window,
                        request_id,
                        reason: reason.to_wire(),
                    },
                })),
                LeaseOutcome::Released {
                    window,
                    connection,
                    reason,
                } => outputs.extend(encode_output(HostOutput::Control {
                    client: connection,
                    message: ControlMessage::ControlReleased {
                        window,
                        reason: reason.to_wire(),
                    },
                })),
                LeaseOutcome::Input { connection, input } => {
                    // The table already cleared the held state; this frame is
                    // the only thing that keeps a key or button from staying
                    // down on the host. It bypasses the lease check on
                    // purpose: the connection may already have lost the lease.
                    tracing::trace!(%connection, window = input.window(), "releasing held input");
                    let targeted = TargetedInput {
                        window: input.window(),
                        event: input,
                    };
                    self.publish_input(&targeted);
                    outputs.push(V4Output::Input(targeted));
                }
                LeaseOutcome::None => {}
            }
        }
        outputs
    }

    /// Apply one control/input message to the lease table, if it is one.
    ///
    /// `None` means the message belongs to the session layer (handshake,
    /// subscribe, media reports). The lease messages never reach
    /// [`HostSession`]: it does not know who controls a window, and forwarding
    /// a `Subscribe`-shaped control message there would be a different
    /// question.
    fn on_input_control(
        &mut self,
        client: ClientId,
        message: &ControlMessage,
    ) -> Option<Vec<V4Output>> {
        let lease_message = matches!(
            message,
            ControlMessage::ControlRequest { .. }
                | ControlMessage::ControlDecision { .. }
                | ControlMessage::ControlReleased { .. }
        );
        let input_message = matches!(
            message,
            ControlMessage::KeyInput(_) | ControlMessage::PointerInput(_)
        );
        let presence_message = matches!(message, ControlMessage::CursorPresence(_));
        if !lease_message && !input_message && !presence_message {
            return None;
        }
        // A lease is a statement about a session, and input is only meaningful
        // under one. Before Hello the host has no profile to hold a session to,
        // so a lease is refused and input is dropped without touching the
        // table. The session layer's `HANDSHAKE_REQUIRED` has the same meaning
        // for a subscription.
        if !self.host.handshake_accepted(client) {
            if input_message || presence_message {
                tracing::debug!(
                    %client,
                    "dropping input or presence from a connection that has not completed its handshake"
                );
                return Some(Vec::new());
            }
            tracing::debug!(%client, "refusing a lease message before the handshake");
            return Some(
                encode_output(HostOutput::Control {
                    client,
                    message: ControlMessage::Error {
                        code: errors::HANDSHAKE_REQUIRED,
                        message: "a lease requires a completed handshake".to_owned(),
                    },
                })
                .into_iter()
                .collect(),
            );
        }
        match message {
            ControlMessage::ControlRequest { window } => {
                // A lease on an id the catalog does not hold can never route
                // input: nescope has no surface to focus. Answer with the same
                // code a subscription uses, and create no per-window state so a
                // client retrying a bad id cannot grow the table.
                if self.host.window(*window).is_none() {
                    tracing::warn!(
                        %client,
                        window,
                        "refusing a lease request for a window the catalog does not hold"
                    );
                    return Some(
                        encode_output(HostOutput::Control {
                            client,
                            message: ControlMessage::Error {
                                code: errors::UNKNOWN_WINDOW,
                                message: format!(
                                    "control request names window {window}, which the catalog does not hold"
                                ),
                            },
                        })
                        .into_iter()
                        .collect(),
                    );
                }
                let request_id = self.next_request_id();
                let outcomes = self.input_leases.apply(LeaseEvent::Request {
                    window: *window,
                    connection: client,
                    request_id,
                });
                Some(self.apply_lease_outcomes(Some(client), Some(*window), request_id, outcomes))
            }
            ControlMessage::ControlDecision { request_id, accept } => {
                let outcomes = self.input_leases.apply(LeaseEvent::Decision {
                    connection: client,
                    request_id: *request_id,
                    accept: *accept,
                });
                Some(self.apply_lease_outcomes(Some(client), None, *request_id, outcomes))
            }
            ControlMessage::ControlReleased { window, .. } => {
                // Only the window's controller may release it. A viewer's
                // release is not a request refusal: there is no request id to
                // name, and answering with one would invent a message the
                // client cannot correlate.
                if !self.input_leases.may_input(client, *window) {
                    tracing::debug!(
                        %client,
                        window,
                        "ignoring a release from a connection that does not control the window"
                    );
                    return Some(Vec::new());
                }
                // A client's reason byte describes what it believes happened;
                // the table knows what it did, so the host sends its own
                // reason in the `ControlReleased` outcome.
                let outcomes = self.input_leases.apply(LeaseEvent::Release {
                    window: *window,
                    connection: client,
                });
                Some(self.apply_lease_outcomes(Some(client), Some(*window), 0, outcomes))
            }
            ControlMessage::KeyInput(key) => {
                Some(self.route_input(client, InputMessage::Key(key.clone())))
            }
            ControlMessage::PointerInput(pointer) => {
                Some(self.route_input(client, InputMessage::Pointer(*pointer)))
            }
            ControlMessage::CursorPresence(presence) => {
                Some(self.relay_cursor_presence(client, presence))
            }
            _ => None,
        }
    }

    /// Record one connection's pointer presence and relay the latest position
    /// to the other viewers of its window.
    ///
    /// Presence is not input: a viewer that holds no lease sends it for a
    /// window it selected, and the host never asks [`InputLeases`] whether it
    /// may input. The host does require that the sender is watching the
    /// window and that the window exists, so a presence message cannot make a
    /// cursor appear on a window the sender is not presenting.
    ///
    /// The client writes `connection` as 0; the id it is broadcast under is
    /// the host's own name for the connection, never the wire's. The sender is
    /// excluded: a client draws other clients' cursors, not its own.
    ///
    /// Motion is coalesced: the newest position replaces the stored one, and
    /// it reaches the wire only when [`CURSOR_RELAY_INTERVAL`] has elapsed
    /// since the last relay (a button change is immediate). The pending latest
    /// is flushed by [`Self::flush_cursor_presence`] on the idle path, so a
    /// stationary pointer still ends up where it stopped.
    fn relay_cursor_presence(
        &mut self,
        client: ClientId,
        presence: &CursorPresence,
    ) -> Vec<V4Output> {
        let window = WindowId::from(presence.window);
        if self.host.window(window).is_none() {
            tracing::debug!(
                %client,
                window,
                "dropping cursor presence for a window the catalog does not hold"
            );
            return Vec::new();
        }
        if !self.host.subscribed_windows(client).contains(&window) {
            tracing::debug!(
                %client,
                window,
                "dropping cursor presence for a window the sender does not watch"
            );
            return Vec::new();
        }

        let relayed = CursorPresence {
            connection: client,
            ..*presence
        };
        if relayed.removed {
            self.cursor_relays.remove(&(client, window));
            return self.broadcast_cursor_presence(Some(client), window, relayed);
        }

        let now = Instant::now();
        let send = match self.cursor_relays.get_mut(&(client, window)) {
            None => {
                self.cursor_relays.insert(
                    (client, window),
                    CursorRelay {
                        latest: relayed,
                        relayed: None,
                        last: None,
                    },
                );
                true
            }
            Some(relay) => {
                let buttons_changed = relay
                    .relayed
                    .is_none_or(|sent| sent.buttons != relayed.buttons);
                let due = relay
                    .last
                    .is_none_or(|last| now.duration_since(last) >= CURSOR_RELAY_INTERVAL);
                relay.latest = relayed;
                due || buttons_changed
            }
        };
        if send && let Some(relay) = self.cursor_relays.get_mut(&(client, window)) {
            relay.relayed = Some(relayed);
            relay.last = Some(now);
            return self.broadcast_cursor_presence(Some(client), window, relayed);
        }
        Vec::new()
    }

    /// Relay every coalesced position that has not reached its viewers yet.
    ///
    /// The server's idle retry calls this, so a burst's last sample is not
    /// lost when the mouse stops between two relay windows. It is also the
    /// only path that makes a pause in motion visible without waiting for
    /// another event from the same client.
    pub fn flush_cursor_presence(&mut self) -> Vec<V4Output> {
        let pending: Vec<(ClientId, WindowId, CursorPresence)> = self
            .cursor_relays
            .iter()
            .filter(|(_, relay)| relay.relayed != Some(relay.latest))
            .map(|((client, window), relay)| (*client, *window, relay.latest))
            .collect();
        let mut outputs = Vec::new();
        for (client, window, presence) in pending {
            if let Some(relay) = self.cursor_relays.get_mut(&(client, window)) {
                relay.relayed = Some(presence);
                relay.last = Some(Instant::now());
            }
            outputs.extend(self.broadcast_cursor_presence(Some(client), window, presence));
        }
        outputs
    }

    /// Show every stored cursor on `window` to one newly subscribed client.
    ///
    /// Without this a viewer that subscribes while another client's pointer is
    /// stationary sees nothing until that pointer moves. The sender's own
    /// entry is skipped: a client never draws its own cursor.
    fn replay_cursor_presence(&self, client: ClientId, window: WindowId) -> Vec<V4Output> {
        self.cursor_relays
            .iter()
            .filter(|((sender, stored), _)| *stored == window && *sender != client)
            .filter_map(|(_, relay)| {
                encode_output(HostOutput::Control {
                    client,
                    message: ControlMessage::CursorPresence(relay.latest),
                })
            })
            .collect()
    }

    /// Forget one connection's cursor on a window and tell its viewers.
    fn forget_cursor_presence(&mut self, client: ClientId, window: WindowId) -> Vec<V4Output> {
        let Some(relay) = self.cursor_relays.remove(&(client, window)) else {
            return Vec::new();
        };
        let removed = CursorPresence {
            removed: true,
            ..relay.latest
        };
        self.broadcast_cursor_presence(Some(client), window, removed)
    }

    /// Send one presence message to every viewer of `window` except `sender`.
    ///
    /// Presence has no request/response pairing, so there is no id to answer:
    /// the sender's own copy is the only one left out, which is what stops a
    /// client from drawing its own pointer back at itself.
    fn broadcast_cursor_presence(
        &self,
        sender: Option<ClientId>,
        window: WindowId,
        presence: CursorPresence,
    ) -> Vec<V4Output> {
        self.clients_watching(window)
            .into_iter()
            .filter(|client| Some(*client) != sender)
            .filter_map(|client| {
                encode_output(HostOutput::Control {
                    client,
                    message: ControlMessage::CursorPresence(presence),
                })
            })
            .collect()
    }

    /// The source map this host writes and the factory chooses from.
    ///
    /// Shared by `Arc`, so a caller that built a [`super::hybrid_factory::HybridFactory`]
    /// with this map observes every catalog and layer-binding change the host
    /// applies.
    #[allow(dead_code)] // Read by the source-map lifecycle test; the frame path holds it directly.
    pub fn source_map(&self) -> &Arc<SourceMap> {
        &self.source_map
    }

    /// The store this host imports compositor frames into.
    ///
    /// The same `Arc` its factory's encoders read, so the frame path has one
    /// place to publish and the encoders have one place to look. `None` for a
    /// layer host, which imports nothing.
    #[allow(dead_code)] // Read by the frame-path tests and the capture broker.
    pub fn frame_store(&self) -> Option<&Arc<CompositorFrameStore<F>>> {
        self.frame_store.as_ref()
    }

    /// How many compositor frames failed to import, since start.
    #[allow(dead_code)] // Read by the frame-path tests; the rate is logged there.
    pub fn import_failures(&self) -> u64 {
        self.import_failures
    }

    /// The audio stream description last delivered to the host loop.
    ///
    /// `None` until `neswire` sends one. The fan-out reads it for the stream's
    /// rate; a test reads it to prove the description was admitted.
    #[allow(dead_code)] // Read by the audio tests; the frame path uses the field directly.
    pub fn audio_config(&self) -> Option<AudioConfig> {
        self.audio_config
    }

    /// Audio frames the host loop has received since start.
    #[allow(dead_code)] // Read by the audio tests; the count is also logged.
    pub fn audio_frames(&self) -> u64 {
        self.audio_frames
    }

    /// How many windows the mirror holds.
    #[allow(dead_code)] // The mirror's read side is exercised by the catalog tests.
    pub fn window_count(&self) -> usize {
        self.host.window_count()
    }

    /// One mirrored catalog entry.
    #[allow(dead_code)] // The mirror's read side is exercised by the catalog tests.
    pub fn window(&self, window: WindowId) -> Option<&WindowInfo> {
        self.host.window(window)
    }

    /// The windows the compositor has been asked for buffers of.
    #[allow(dead_code)] // Read by the request-set tests.
    pub fn requested_windows(&self) -> Vec<WindowId> {
        self.requested.iter().copied().collect()
    }

    /// How many encode sessions exist.
    #[allow(dead_code)] // Read by the catalog and frame-path tests.
    pub fn session_count(&self) -> usize {
        self.host.session_count()
    }

    /// Whether `window` is the 2A layer's own window.
    ///
    /// True only while the host has a layer slot: a catalog host has no layer
    /// window and no id is guarded.
    fn is_layer_window(&self, window: WindowId) -> bool {
        self.slot.is_some() && window == self.config.window
    }

    /// The window whose layer is `pid`, if the compositor bound one.
    ///
    /// The binding is `WindowIpc::LayerStream`, and the pid is the kernel's
    /// sender pid for that layer's datagrams. `None` means no frame from this
    /// process names a window the catalog holds.
    pub fn layer_window(&self, pid: u32) -> Option<WindowId> {
        self.layer_windows.get(&pid).copied()
    }

    /// The sources this host can actually produce for `window`, after its own
    /// import verdict.
    ///
    /// A window whose compositor buffers cannot be imported loses
    /// `COMPOSITOR`, but not a layer source: a bound layer pid is a producer
    /// the compositor's failure says nothing about. Only a window with no layer
    /// left becomes `NONE`. Dropping `LAYER` here would strand a usable layer
    /// fallback permanently, because `unimportable` is sticky until the
    /// compositor restarts and every later catalog message would drop it again.
    fn sources_after_import_verdict(
        &self,
        window: WindowId,
        advertised: CaptureSources,
    ) -> CaptureSources {
        if !self.unimportable.contains(&window) {
            return advertised;
        }
        let layer_bound = self.layer_windows.values().any(|mapped| *mapped == window);
        if layer_bound {
            advertised.without(CaptureSources::COMPOSITOR)
        } else {
            CaptureSources::NONE
        }
    }

    /// The producer the factory would choose for `window` right now.
    fn selected_source(&self, window: WindowId) -> SelectedSource {
        SelectedSource::of(self.source_map.get(window))
    }

    /// Whether the layer is the selected producer for `window`.
    fn layer_selected(&self, window: WindowId) -> bool {
        self.selected_source(window) == SelectedSource::Layer
    }

    /// Replace `info`'s geometry with the registered layer picture.
    ///
    /// The catalog publishes the picture the encoder is made for. The
    /// compositor's buffer size was the previous producer's, so a switch to the
    /// layer must not carry it: the client would build its re-subscribe at a
    /// size the layer cannot encode and be refused. The stale size is dropped
    /// as well, so a later compositor record cannot resurrect it.
    fn publish_layer_picture(&mut self, info: &mut WindowInfo) {
        if let Some((_, picture)) = self.host.layer_entry(info.id) {
            info.width = picture.width;
            info.height = picture.height;
        }
        self.buffer_sizes.remove(&info.id);
    }

    /// Retire `window`'s sessions and return one refusal per watching client.
    ///
    /// This is the one retirement path: the switch, the layer's picture change
    /// and the layer binding's retraction all come through it, so their output
    /// order cannot drift. The refusals are returned, never queued here; the
    /// caller must emit them **before** any catalog broadcast for the same
    /// change. The in-tree client ignores a `WindowChanged` while its local
    /// subscription still exists, so a broadcast first would be a no-op and the
    /// later refusal would suspend a subscription the host has already removed.
    ///
    /// `clear_bytes` drops the old frame from the compositor's store and the
    /// layer's slot. A first source assignment on a window that never had a
    /// session cannot have produced either, so its caller passes `false`.
    ///
    /// When bytes are cleared, every compositor frame this host still holds for
    /// `window` is given up and acked here: the retired sessions' workers may
    /// still be encoding, but no frame of this window can reach a session the
    /// host has just ended, and the compositor must get its buffers back. A
    /// release those workers report later is ignored and counted.
    ///
    /// Returns `(acks and refusals, retired sessions, watching clients)`.
    fn retire_window_sessions(
        &mut self,
        window: WindowId,
        clear_bytes: bool,
    ) -> (Vec<V4Output>, usize, usize) {
        let clients = self.clients_watching(window);
        let retired = self.host.retire_window(window);
        let mut outputs = Vec::new();
        if clear_bytes {
            outputs.extend(self.release_window_frames(window));
            if let Some(store) = &self.frame_store {
                store.remove(window);
            }
            // The layer's slot belongs to the factory, so the session layer
            // asks it to forget the old stream's last frame.
            self.host.clear_layer_frame(window);
        }
        outputs.extend(clients.iter().filter_map(|client| {
            encode_output(HostOutput::Control {
                client: *client,
                message: HostError::CaptureUnavailable.into_message(),
            })
        }));
        (outputs, retired, clients.len())
    }

    /// Retire a live session if the catalog record moved its selected source.
    ///
    /// `previous` must be read before the source map is written. `catalog` is
    /// the `WindowOpened`/`WindowChanged` this event will broadcast; it is
    /// returned **after** the refusals, never before, because the client acts
    /// on the refusal (it suspends the subscription) and only then on the
    /// catalog record (it re-subscribes at the record's new picture). When the
    /// choice did not move, the record is returned unchanged.
    ///
    /// A window's first source assignment (`None` -> a branch) has no session to
    /// retire; it is logged at debug and clears nothing, because neither a
    /// session nor a frame could have existed under the old choice.
    fn retire_for_source_switch(
        &mut self,
        window: WindowId,
        previous: SelectedSource,
        catalog: Vec<HostOutput>,
    ) -> Vec<V4Output> {
        let current = self.selected_source(window);
        if previous == current {
            return catalog.into_iter().filter_map(encode_output).collect();
        }
        let had_session = !self.clients_watching(window).is_empty();
        let (mut outputs, retired, clients) =
            self.retire_window_sessions(window, previous != SelectedSource::None || had_session);
        outputs.extend(catalog.into_iter().filter_map(encode_output));
        if previous != SelectedSource::None || retired > 0 {
            tracing::info!(
                window,
                retired,
                clients,
                from = previous.name(),
                to = current.name(),
                "the window's capture source changed; its session is retired"
            );
        } else {
            tracing::debug!(
                window,
                from = previous.name(),
                to = current.name(),
                "the window gained its first capture source; no session to retire"
            );
        }
        outputs
    }

    /// Layer frames dropped because their sender had no window binding.
    #[allow(dead_code)] // Read by the attribution tests; the count is logged there.
    pub fn dropped_unknown_layer_pid(&self) -> u64 {
        self.dropped_unknown_layer_pid
    }

    /// Layer frames dropped because their codec was not the window's entry.
    #[allow(dead_code)] // Read by the layer frame-path tests; the count is logged too.
    pub fn dropped_layer_codec(&self) -> u64 {
        self.dropped_layer_codec
    }

    /// Layer frames dropped because their picture was not the window's entry.
    #[allow(dead_code)] // Read by the layer frame-path tests; the count is logged too.
    pub fn dropped_layer_picture(&self) -> u64 {
        self.dropped_layer_picture
    }

    /// Layer bindings a catalog change removed because the window lost `LAYER`.
    #[allow(dead_code)] // Read by the binding tests; the heal is logged where it happens.
    pub fn healed_layer_bindings(&self) -> u64 {
        self.healed_layer_bindings
    }

    /// Layer windows a `LayerGone` retired because the layer was their selected
    /// source, with or without a live session.
    #[allow(dead_code)] // Read by the layer retraction test; the count is logged too.
    pub fn retired_layer_windows(&self) -> u64 {
        self.retired_layer_windows
    }

    /// Apply one event and return the bytes it produced.
    pub fn handle(&mut self, event: V4Event) -> Vec<V4Output> {
        match event {
            V4Event::Control { client, bytes } => self.on_control(client, &bytes),
            V4Event::Frame {
                captured,
                encoded,
                codec_id,
            } => self.on_frame(captured, encoded, codec_id),
            V4Event::ClientGone(client) => {
                // A catalog host has no single slot: each layer window's cell
                // belongs to the factory. The windows this client held are
                // read before its sessions go, so a window it leaves with
                // nobody watching starts the next subscriber on the layer's
                // next keyframe instead of the stream that just ended. A window
                // another client still watches keeps its cell: that session is
                // not over.
                let layer_windows: Vec<WindowId> = self
                    .host
                    .subscribed_windows(client)
                    .into_iter()
                    .filter(|window| self.layer_selected(*window))
                    .collect();
                let mut outputs: Vec<V4Output> = self.session(HostInput::ClientGone(client));
                let stale: Vec<WindowId> = layer_windows
                    .into_iter()
                    .filter(|window| self.clients_watching(*window).is_empty())
                    .collect();
                for window in stale {
                    self.host.clear_layer_frame(window);
                }
                // Plan 2A has one slot shared by every client that subscribes
                // to it. Clear it only once retirement left nobody watching:
                // another client's picture must not be blanked because this one
                // left. A frame left there belongs to a session that is over,
                // and a duplicate of the last picture presented as new is worse
                // than a blank first frame.
                if self.clients_watching(self.config.window).is_empty()
                    && let Some(slot) = &self.slot
                {
                    slot.clear();
                }
                // The connection may have been the controller of a window. Its
                // lease ends here, and the releases for keys it held are
                // published to the input IPC even though the connection itself
                // is gone: the seat must not keep a key down for a peer that
                // can no longer send its up.
                let disconnect = self
                    .input_leases
                    .apply(LeaseEvent::Disconnect { connection: client });
                outputs.extend(self.apply_lease_outcomes(None, None, 0, disconnect));
                // A disconnect ends that connection's cursor as well as its
                // lease. The window's remaining viewers are the only ones who
                // ever saw it, and they hear about it only through a presence
                // removal: a relay entry that silently disappears would leave
                // a ghost pointer on their screens.
                let departed: Vec<CursorPresence> = self
                    .cursor_relays
                    .iter()
                    .filter(|((connection, _), _)| *connection == client)
                    .map(|(_, relay)| relay.latest)
                    .collect();
                self.cursor_relays
                    .retain(|(connection, _), _| *connection != client);
                for presence in departed {
                    let removed = CursorPresence {
                        removed: true,
                        ..presence
                    };
                    outputs.extend(self.broadcast_cursor_presence(
                        None,
                        WindowId::from(presence.window),
                        removed,
                    ));
                }
                outputs.extend(self.reconcile_requests());
                outputs
            }
            V4Event::Window(message) => self.on_window(message),
            V4Event::CompositorGone => self.on_compositor_gone(),
            V4Event::CompositorFrame {
                frame,
                fds,
                captured,
            } => self.on_compositor_frame(frame, fds, captured),
            V4Event::LayerFrame(capture) => self.on_layer_frame(capture),
            V4Event::Audio(event) => self.on_audio(event),
        }
    }

    /// One layer-encoded frame, attributed by its sender.
    ///
    /// The pid is the only window handle a layer frame has, so a sender the
    /// compositor never bound to a window names nothing and is dropped, counted
    /// rather than logged per frame.
    ///
    /// For a bound pid the route is the [`SourceMap`]'s: the frame belongs to
    /// the window only when the map selects `LAYER` for it — the same
    /// [`SourceEntry::selected`] rule the factory and the subscription refusal
    /// ask. A window the compositor supplies has a compositor session, which
    /// reads imported buffers; layer bytes are another producer's and must not
    /// be published under it.
    ///
    /// The publish and the session's frame call are deliberately adjacent and
    /// synchronous. The slot is the exact cell the window's encoders were
    /// created with (the factory hands out one handle), so the session reads
    /// the bytes published under this capture sequence, and no await can let a
    /// newer frame replace them in between.
    ///
    /// A layer frame is not a compositor buffer: nescope holds no `wl_buffer`
    /// for it, so no `BufferAck` is emitted.
    fn on_layer_frame(&mut self, capture: LayerCapture) -> Vec<V4Output> {
        let Some(window) = self.layer_window(capture.pid) else {
            self.dropped_unknown_layer_pid += 1;
            // First, then occasionally, like the wrong-codec counter: a layer
            // that started before its binding (or lost it) drops every frame,
            // and one warn line is what makes "layer sending, nothing bound"
            // visible at the default log level.
            if self.dropped_unknown_layer_pid == 1
                || self.dropped_unknown_layer_pid.is_multiple_of(600)
            {
                tracing::warn!(
                    pid = capture.pid,
                    dropped = self.dropped_unknown_layer_pid,
                    "dropping layer frames from a pid no window is bound to; the compositor has \
                     not sent a LayerStream for it"
                );
            } else {
                tracing::debug!(
                    pid = capture.pid,
                    dropped = self.dropped_unknown_layer_pid,
                    "dropping a layer frame from an unbound pid"
                );
            }
            return Vec::new();
        };
        let mut captured = capture.captured;
        debug_assert_eq!(
            captured.window, UNMAPPED_WINDOW,
            "a pid-attributed capture names no window until here"
        );
        captured.window = window;

        if !self.layer_selected(window) {
            tracing::trace!(
                pid = capture.pid,
                window,
                seq = captured.seq,
                "dropping a layer frame for a window the compositor supplies"
            );
            return Vec::new();
        }

        // The entry is the codec and picture the client's profile was checked
        // against. A frame encoded to another codec would be packetised into a
        // session whose decoder cannot read it, and another picture would be
        // sent under the catalog's promise. A selected window with no entry has
        // no encoder either — its subscription was refused — so there is no
        // cell to publish into.
        let Some((codec_id, picture)) = self.host.layer_entry(window) else {
            tracing::debug!(
                window,
                seq = captured.seq,
                "dropping a layer frame for a window the factory has no layer entry for"
            );
            return Vec::new();
        };
        if capture.codec_id != codec_id {
            self.dropped_layer_codec += 1;
            let dropped = self.dropped_layer_codec;
            // Once, then occasionally: a layer configured against its entry
            // sends every frame with the wrong codec.
            if dropped == 1 || dropped.is_multiple_of(600) {
                tracing::warn!(
                    window,
                    codec_id = capture.codec_id,
                    expected = codec_id,
                    dropped,
                    "ignoring layer frames encoded with a codec this window's layer does not promise"
                );
            } else {
                tracing::debug!(
                    window,
                    dropped,
                    "dropping another layer frame encoded with another codec"
                );
            }
            return Vec::new();
        }
        if captured.width != picture.width || captured.height != picture.height {
            self.dropped_layer_picture += 1;
            let dropped = self.dropped_layer_picture;
            if dropped == 1 || dropped.is_multiple_of(600) {
                tracing::warn!(
                    window,
                    width = captured.width,
                    height = captured.height,
                    expected_width = picture.width,
                    expected_height = picture.height,
                    dropped,
                    "ignoring layer frames whose picture size differs from the advertised window"
                );
            } else {
                tracing::debug!(
                    window,
                    dropped,
                    "dropping another layer frame of another picture size"
                );
            }
            return Vec::new();
        }
        let Some(slot) = self.host.layer_slot(window) else {
            tracing::debug!(
                window,
                seq = captured.seq,
                "dropping a layer frame: the factory holds no slot for this window"
            );
            return Vec::new();
        };

        slot.publish(captured.seq, capture.encoded);
        // A layer frame is not a compositor buffer and never takes the frame
        // holds: nescope holds no `wl_buffer` for it, so this path emits no
        // `BufferAck` and stays synchronous.
        self.session(HostInput::Frame(captured))
    }

    /// One event from the encoder's audio IPC.
    ///
    /// [`super::audio_ipc`] has already refused every datagram that cannot
    /// belong to a 48 kHz stereo Opus stream, so what arrives here is either a
    /// complete stream description or one playable packet.
    ///
    /// The description becomes [`HostSession`]'s one audio route: the session
    /// allocates the stream id and assigns it to every client whose profile
    /// advertises stereo. Each packet is wrapped in one media header here — the
    /// encoder ran once — and the same datagram bytes are addressed to every
    /// client that has the route. A client without stereo gets no assignment,
    /// no datagram and no error.
    fn on_audio(&mut self, event: AudioEvent) -> Vec<V4Output> {
        match event {
            AudioEvent::Config(config) => {
                tracing::info!(
                    sample_rate = config.sample_rate,
                    channels = config.channels,
                    frame_duration_us = config.frame_duration_us,
                    bitrate_kbps = config.bitrate_kbps,
                    fec_expected_loss = config.fec_expected_loss,
                    "the v4 host received the encoder's audio stream description"
                );
                self.audio_config = Some(config);
                self.session(HostInput::SetAudio(audio_descriptor(&config)))
            }
            AudioEvent::Frame(frame) => {
                self.audio_frames += 1;
                let Some(stream) = self.host.audio_stream() else {
                    // The reader admits frames only after a description, so a
                    // frame with no route is a caller bug; it addresses nobody
                    // rather than panicking or inventing a stream id.
                    tracing::debug!(
                        frame_seq = frame.frame_seq,
                        "dropping an audio frame: no stream description was set"
                    );
                    return Vec::new();
                };
                let sample_rate = self
                    .audio_config
                    .map_or(nesprotocol::audio_ipc::SAMPLE_RATE, |config| {
                        config.sample_rate
                    });
                let datagram = audio_datagram(stream, sample_rate, &frame);
                let outputs: Vec<V4Output> = self
                    .host
                    .audio_outputs(&datagram)
                    .into_iter()
                    .filter_map(encode_output)
                    .collect();
                if self.audio_frames == 1 {
                    tracing::info!(
                        frame_seq = frame.frame_seq,
                        sample_position = frame.sample_position,
                        bytes = frame.data.len(),
                        clients = outputs.len(),
                        "the v4 host is forwarding audio"
                    );
                } else {
                    tracing::trace!(
                        frame_seq = frame.frame_seq,
                        sample_position = frame.sample_position,
                        bytes = frame.data.len(),
                        "audio frame forwarded"
                    );
                }
                outputs
            }
        }
    }

    /// One committed compositor buffer.
    ///
    /// The order is the contract:
    ///
    /// 1. a buffer whose pixel size differs from the catalog updates the entry
    ///    and broadcasts `WindowChanged` first, retiring the sessions that were
    ///    negotiated for the old picture;
    /// 2. a window with no subscriber is acknowledged without importing
    ///    anything;
    /// 3. otherwise the buffer is imported and published into the store by
    ///    `(window, seq)`, the capture is handed to [`HostSession`] in this same
    ///    call, and every hold the sessions report is recorded. The store entry
    ///    and the ack follow when the last holder releases the frame — here, if
    ///    no session took it, or from [`Self::poll_encode_results`] when the
    ///    last worker finishes.
    ///
    /// Every path acknowledges, including a failed import: nescope holds the
    /// renderer buffer that produced the frame until the ack arrives, so a
    /// withheld ack stalls the compositor's export for that window forever.
    /// Exactly one ack per frame: two would release a buffer a later frame is
    /// still encoding from.
    fn on_compositor_frame(
        &mut self,
        frame: BufferFrame,
        fds: Vec<OwnedFd>,
        captured: CapturedFrame,
    ) -> Vec<V4Output> {
        let window = frame.window;
        let seq = frame.seq;
        let ack = V4Output::WindowIpc(WindowIpc::BufferAck { window, seq });

        let Some(info) = self.host.window(window).cloned() else {
            tracing::warn!(
                window,
                seq,
                "acknowledging a compositor frame for a window the catalog does not hold"
            );
            return vec![ack];
        };

        // The map can give this window to the layer. A layer session is
        // attached to pre-encoded bytes, not to this buffer: importing it would
        // publish the compositor's picture over the layer's and encode it under
        // a session that never asked for it. The buffer is still nescope's to
        // release, so it is dropped unread and acked.
        if self.layer_selected(window) {
            tracing::debug!(
                window,
                seq,
                "acknowledging a compositor frame for a layer-selected window without importing it"
            );
            return vec![ack];
        }

        let mut outputs = Vec::new();
        // The catalog promises the buffer's pixel size, not the compositor's
        // logical size: a HiDPI or scaled window commits more pixels than its
        // logical geometry, and a client cannot negotiate a profile for the
        // wrong one. The record is updated before the frame is handed to any
        // session, so a client that reacts to `WindowChanged` subscribes at the
        // size the next frame will be.
        self.buffer_sizes
            .insert(window, (frame.width, frame.height));
        if info.width != frame.width || info.height != frame.height {
            let resized = WindowInfo {
                width: frame.width,
                height: frame.height,
                ..info
            };
            outputs.extend(
                self.host
                    .window_changed(resized)
                    .into_iter()
                    .filter_map(encode_output),
            );
        }
        // A stored picture of another size would make the next subscription's
        // profile check refuse against a picture no session will encode.
        if let Some(store) = &self.frame_store
            && store.picture(window).is_some_and(|picture| {
                picture.width != frame.width || picture.height != frame.height
            })
        {
            store.remove(window);
        }
        // Sessions are retired by their *negotiated profile* against the buffer,
        // not by a catalog or store value a prior retire may already have
        // cleared: a client that re-subscribed at the new size after an earlier
        // retire keeps its session and receives this frame.
        let retired = self
            .host
            .retire_window_for_picture(window, frame.width, frame.height);
        // A retire stops the retired sessions' workers, and every frame they
        // still held is queued as a release for this host to apply. They are
        // taken here, before the early returns below: the no-subscriber one
        // ends this event without another session call, and a release left
        // queued would keep the old frame's buffer unacknowledged until some
        // later, unrelated event drained it.
        outputs.extend(self.drain_session_releases());
        if retired > 0 {
            tracing::info!(
                window,
                seq,
                width = frame.width,
                height = frame.height,
                retired,
                "catalog geometry follows the committed buffer; sessions for the old picture are retired"
            );
            // A retired session is not a subscriber: if that was the last one,
            // the compositor should stop exporting this window until the client
            // subscribes again at the new size.
            outputs.extend(self.reconcile_requests());
        }

        // The capture record and the buffer must name the same frame: a
        // mismatch would encode one picture under another's timestamp.
        if captured.window != window || captured.seq != seq {
            tracing::error!(
                window,
                seq,
                captured_window = captured.window,
                captured_seq = captured.seq,
                "acknowledging a compositor frame whose capture record names another frame"
            );
            outputs.push(ack);
            return outputs;
        }

        // Nobody is watching this window. There is no media to produce, and the
        // compositor must still get its buffer back.
        if !self
            .host
            .sessions()
            .iter()
            .any(|session| session.window == window)
        {
            tracing::debug!(window, seq, "acknowledging a frame with no subscriber");
            outputs.push(ack);
            return outputs;
        }

        let Some(store) = self.frame_store.as_ref() else {
            tracing::error!(
                window,
                seq,
                "dropping a compositor frame: this host has no frame store"
            );
            outputs.push(ack);
            return outputs;
        };
        let Some(importer) = self.importer.as_ref() else {
            tracing::error!(
                window,
                seq,
                "dropping a compositor frame: this host has no importer"
            );
            self.import_failures += 1;
            outputs.push(ack);
            return outputs;
        };

        match importer.import(&frame, &fds) {
            Ok(imported) => {
                self.import_streaks.remove(&window);
                store.insert(imported);
                tracing::debug!(window, seq, "imported a compositor frame");
            }
            Err(error) => {
                self.import_failures += 1;
                let streak = {
                    let streak = self.import_streaks.entry(window).or_insert(0);
                    *streak += 1;
                    *streak
                };
                // One warning per window and modifier: an unsupported buffer
                // fails on every frame, and the first line is the one that
                // says why. The total keeps the rate visible without a line
                // per frame.
                if self.import_warned.insert((window, frame.modifier)) {
                    tracing::warn!(
                        window,
                        seq,
                        fourcc = format_args!("{:#010x}", frame.fourcc),
                        modifier = format_args!("{:#018x}", frame.modifier),
                        "compositor frame import failed; the window has no picture: {error}"
                    );
                } else {
                    tracing::debug!(window, seq, "compositor frame import failed again: {error}");
                }
                if self.import_failures % 100 == 0 {
                    tracing::info!(
                        failures = self.import_failures,
                        window,
                        streak,
                        "compositor import failures so far"
                    );
                }
                // A window whose buffers cannot be imported is not a stream:
                // after a few consecutive failures, retire what is watching it
                // instead of leaving an encoder slot on a frozen picture. The
                // frame is still acked below, so the compositor keeps running.
                if streak >= IMPORT_FAILURE_LIMIT {
                    let clients = self.clients_watching(window);
                    let retired = self.host.retire_window(window);
                    if let Some(store) = &self.frame_store {
                        store.remove(window);
                    }
                    // No session on this window survives, so any frame this
                    // host still holds for it is given up and acked once here;
                    // the releases the stopped workers report later are
                    // ignored and counted.
                    outputs.extend(self.release_window_frames(window));
                    self.buffer_sizes.remove(&window);
                    self.import_streaks.remove(&window);
                    // The source has to leave the mirrored catalog as well as
                    // the sessions. nescope will keep saying `COMPOSITOR`
                    // (nothing about the buffer changed), so without this the
                    // client is told CAPTURE_UNAVAILABLE while the catalog
                    // still offers the window, and its next catalog-driven
                    // re-subscribe fails the same way. `unimportable` keeps a
                    // later `Changed` from restoring it. A bound layer is a
                    // different producer: only the compositor bit goes.
                    self.unimportable.insert(window);
                    if let Some(mut info) = self.host.window(window).cloned() {
                        info.sources = self.sources_after_import_verdict(window, info.sources);
                        // The factory's next subscription must refuse too, or
                        // it would create an encoder over a store this host
                        // can no longer fill.
                        self.source_map
                            .set(info.id, info.sources, info.has_overlays);
                        outputs.extend(
                            self.host
                                .window_changed(info)
                                .into_iter()
                                .filter_map(encode_output),
                        );
                    }
                    for client in clients {
                        outputs.extend(encode_output(HostOutput::Control {
                            client,
                            message: HostError::CaptureUnavailable.into_message(),
                        }));
                    }
                    outputs.extend(self.reconcile_requests());
                    tracing::warn!(
                        window,
                        streak,
                        retired,
                        "retiring sessions for a window whose buffers keep failing to import"
                    );
                }
                outputs.push(ack);
                return outputs;
            }
        }

        // The store keeps the frame, and the sessions take it, in this call.
        // Which of them are still reading it is not known yet: with async
        // encode the session layer hands the frame to a worker and reports the
        // hold, and the ack waits for the last release. A frame no session took
        // — an inline encode, or a worker that refused it — is free by the time
        // this call returns, and is acked here.
        self.frames.begin(window, seq);
        // Extend, never shadow: the catalog change, the resize retire's
        // releases and its reconciling requests were produced by this same
        // event and belong in its output. A fresh binding here dropped them.
        outputs.extend(self.session(HostInput::Frame(captured)));
        if self.frames.is_free(window, seq) {
            if let Some(ack) = self.finish_frame(window, seq) {
                tracing::debug!(
                    window,
                    seq,
                    outputs = outputs.len(),
                    "no session is still reading the compositor frame; acknowledging it"
                );
                outputs.push(ack);
            }
        } else {
            tracing::debug!(
                window,
                seq,
                holders = self.frames.holders(window, seq).unwrap_or_default(),
                "handed a compositor frame to its sessions; the ack waits for the last release"
            );
        }
        outputs
    }

    /// One message from the compositor's window IPC.
    ///
    /// The catalog messages are applied to [`HostSession`], which owns the
    /// catalog and broadcasts the resulting records to every client. A buffer
    /// message is not a host decision — the compositor only answers requests
    /// this host made — so it is named and dropped rather than changing state.
    fn on_window(&mut self, message: WindowIpc) -> Vec<V4Output> {
        // Plan 2A's layer window and nescope's first window are both id 1.
        // While a layer slot exists, the compositor must not replace, close or
        // re-point that entry: it is the window the layer encodes, and the
        // synthetic catalog record is what the 2A client subscribes to.
        //
        // `new_with_catalog` has no slot, so this guard disappears there: in a
        // catalog-only host every id belongs to the compositor.
        if self.slot.is_some() && matches!(message, WindowIpc::Primary(_)) {
            // Even a hint that names another window (or `None`) would be
            // normalised across the one-entry catalog and clear the layer
            // window's primary flag. In a 2A host the layer window is the only
            // catalog entry and its hint does not come from the compositor.
            tracing::warn!(
                kind = message.kind(),
                "ignoring a compositor primary hint in the 2A layer host"
            );
            return Vec::new();
        }
        let named = match &message {
            WindowIpc::Opened(info) | WindowIpc::Changed(info) => Some(info.id),
            WindowIpc::Closed(window) => Some(*window),
            WindowIpc::Primary(Some(window)) => Some(*window),
            _ => None,
        };
        if let Some(window) = named
            && self.is_layer_window(window)
        {
            tracing::warn!(
                kind = message.kind(),
                window,
                "ignoring a compositor catalog message for the 2A layer window"
            );
            return Vec::new();
        }

        // A closed window has no surface left to focus, so its lease ends and
        // every key/button the controller held on it is released. The table is
        // cleared before the catalog record is removed below: the synthetic ups
        // name their window and must be emitted while that window is still the
        // subject of this event.
        let closed_input = match &message {
            WindowIpc::Closed(window) => {
                let outcomes = self.input_leases.forget_window(*window);
                self.apply_lease_outcomes(None, None, 0, outcomes)
            }
            _ => Vec::new(),
        };

        let mut outputs: Vec<V4Output> = match message {
            WindowIpc::Opened(mut info) => {
                // The source choice before this record. A repeated `Opened`
                // replaces a catalog entry, and a replacement that moves the
                // selected producer owes a live session the same retirement a
                // `Changed` does.
                let previous = self.selected_source(info.id);
                // A fresh entry is a fresh request opportunity: the compositor
                // may have just reconnected and a subscription that predates it
                // must ask again. A repeated `Opened` for an entry already in
                // the catalog is not new, and re-requesting it would duplicate
                // the request the first open produced.
                let is_new = self.host.window(info.id).is_none();
                if is_new {
                    self.requested.remove(&info.id);
                }
                // The catalog entry is the pixel size when a buffer has already
                // established one; a repeated open must not replace it with the
                // compositor's logical geometry. A real resize is established
                // by the next frame, exactly as in `Changed`.
                if let Some(&(width, height)) = self.buffer_sizes.get(&info.id) {
                    info.width = width;
                    info.height = height;
                }
                if self.unimportable.contains(&info.id) {
                    // This host already proved it cannot import this window's
                    // buffers; a compositor that still says COMPOSITOR does not
                    // change that until the compositor session restarts. A
                    // bound layer survives: its producer is unaffected.
                    info.sources = self.sources_after_import_verdict(info.id, info.sources);
                }
                self.source_map
                    .set(info.id, info.sources, info.has_overlays);
                self.compositor_windows.insert(info.id);
                if self.layer_selected(info.id) {
                    self.publish_layer_picture(&mut info);
                }
                let window = info.id;
                let catalog = self.host.window_opened(info);
                self.retire_for_source_switch(window, previous, catalog)
            }
            WindowIpc::Changed(mut info) => {
                // The selection before this change. Read before the layer
                // binding is healed and before the map is rewritten: both can
                // remove a source this change carried, and the old choice is
                // what says the live session's producer has moved.
                let previous = self.selected_source(info.id);
                // nescope's `Changed` carries logical geometry. The catalog
                // this host publishes is the buffer's pixel size. A logical
                // size change is metadata until a buffer of that size actually
                // arrives: discarding the known pixel size here would broadcast
                // the logical size, retire a session that is still correct and
                // force a re-subscribe before there is anything new to show.
                // Keep the pixel size and let `on_compositor_frame` establish
                // the new one from the frame that proves it.
                if let Some(&(width, height)) = self.buffer_sizes.get(&info.id) {
                    info.width = width;
                    info.height = height;
                }
                // A binding is a claim about a window that advertised `LAYER`.
                // A change that no longer does means the layer is gone, and a
                // lost `LayerGone` would otherwise leave a pid pointed at a
                // window nothing supplies. Heal it here — from what nescope
                // said, before this host's own overrides — and let the re-sent
                // `LayerStream` restore it when the layer comes back.
                if !info.sources.intersects(CaptureSources::LAYER) {
                    self.heal_layer_binding(info.id);
                }
                if self.unimportable.contains(&info.id) {
                    // See `Opened`: the importer's refusal outlives a
                    // compositor `Changed`; only a new compositor session can
                    // clear it. The layer bit is preserved when a pid is bound.
                    info.sources = self.sources_after_import_verdict(info.id, info.sources);
                }
                // The factory's next subscription reads this, not the catalog
                // directly: the catalog and the layer binding are two writers
                // and this is where they become one answer. A live session is
                // untouched; Task 6 retires it so the client re-subscribes.
                self.source_map
                    .set(info.id, info.sources, info.has_overlays);

                // The choice the factory would now make. A source that changed
                // under a live session retires it, whether the old branch was
                // lost or the other branch is now preferred.
                let current = self.selected_source(info.id);
                let switched = previous != current;

                // A switch to the layer must publish the layer's own picture.
                // The `buffer_sizes` value above belongs to the compositor that
                // is no longer selected; keeping it would make the client build
                // its re-subscribe at a size the layer cannot encode, and the
                // factory would refuse it.
                if current == SelectedSource::Layer {
                    self.publish_layer_picture(&mut info);
                }

                // A window that gains its compositor source after a session
                // exists needs a request; one that loses it is cancelled below.
                // A switch retires the session instead, so the request belongs
                // to the re-subscribe: forcing one here would ask for a window
                // with no subscriber and lose the cancel.
                let was_unavailable = self
                    .host
                    .window(info.id)
                    .is_none_or(|old| !old.sources.intersects(CaptureSources::COMPOSITOR));
                if !switched
                    && was_unavailable
                    && info.sources.intersects(CaptureSources::COMPOSITOR)
                {
                    self.requested.remove(&info.id);
                }

                // A selected producer that changed is not the stream the live
                // session was created for. A duplicate or metadata `Changed`
                // selects the same source and retires nothing. The refusals
                // come before the catalog broadcast: the client must suspend
                // its old subscription before it is asked to re-subscribe.
                let window = info.id;
                let sources = info.sources;
                let catalog = self.host.window_changed(info);
                let mut outputs = self.retire_for_source_switch(window, previous, catalog);
                if !switched
                    && !sources.intersects(CaptureSources::COMPOSITOR | CaptureSources::LAYER)
                {
                    // The window had no source before this change either. No
                    // session can exist, but a frame or a proven size would be
                    // a stale claim about a window with no producer.
                    outputs.extend(self.release_window_frames(window));
                    if let Some(store) = &self.frame_store {
                        store.remove(window);
                    }
                    tracing::debug!(window, "a sourceless window changed; no session to retire");
                }
                if !sources.intersects(CaptureSources::COMPOSITOR | CaptureSources::LAYER) {
                    // A window with no producer has no pixel size to promise.
                    self.buffer_sizes.remove(&window);
                }

                outputs
            }
            WindowIpc::Closed(window) => {
                // The compositor has already dropped this window; asking it to
                // cancel a request would be a message about a window it no
                // longer knows. Forget the request here instead.
                self.requested.remove(&window);
                self.compositor_windows.remove(&window);
                self.buffer_sizes.remove(&window);
                self.import_streaks.remove(&window);
                self.import_warned.retain(|(id, _)| *id != window);
                self.unimportable.remove(&window);
                // A retry cannot help a closed window: the compositor retired
                // the id with the window. The frames this host still holds are
                // released and acked once from the tracker below, never from a
                // retry.
                self.pending_acks.remove(&window);
                // The layer binding named a window that no longer exists; the
                // pid will be bound again if that layer supplies another one.
                self.layer_windows.retain(|_, mapped| *mapped != window);
                // Cursor presence is kept only so a disconnect can be relayed;
                // a closed window has no remaining viewers for it to help.
                self.cursor_relays
                    .retain(|(_, watched), _| *watched != window);
                // The id is not reused, so its source statement must not
                // outlive the catalog entry it described.
                self.source_map.remove(window);
                // Nor does a layer entry: the factory's answer for `window`
                // must stop being "yes" once nothing can subscribe to it.
                if self.slot.is_none() {
                    self.host.unregister_layer(window);
                }
                self.layer_refresh_requested.remove(&window);
                // A frame left in the store belongs to an image nobody can
                // subscribe to any more; releasing it with the catalog entry
                // keeps a later window with the same id from reading it.
                if let Some(store) = &self.frame_store {
                    store.remove(window);
                }
                // The window is gone, so no session can finish reading a frame
                // it still holds. Closing the sessions reports their releases
                // for this same batch, and anything the tracker still holds is
                // given up here — each frame acked exactly once.
                let closed = self.host.window_closed(window);
                let mut outputs = self.session_outputs(closed);
                outputs.extend(self.release_window_frames(window));
                outputs
            }
            WindowIpc::Primary(window) => self
                .host
                .set_primary(window)
                .into_iter()
                .filter_map(encode_output)
                .collect(),
            // A layer binding is not a catalog change: it names whose
            // datagrams carry a window and produces no client output.
            WindowIpc::LayerStream {
                window,
                pid,
                format,
            } => {
                return self.bind_layer_stream(window, pid, format);
            }
            WindowIpc::LayerGone { window } => {
                return self.on_layer_gone(window);
            }
            other => {
                tracing::warn!(
                    kind = other.kind(),
                    "ignoring a buffer message from the compositor"
                );
                return Vec::new();
            }
        };
        outputs.extend(closed_input);
        outputs.extend(self.reconcile_requests());
        outputs
    }

    /// The compositor's connection ended: clear the mirror, keep serving.
    ///
    /// Every catalog entry belonged to that compositor session and its ids are
    /// not valid for the next one. The sessions encoding those windows are
    /// retired by `window_closed`, and every client is told, so a client does
    /// not keep presenting a window whose producer is gone.
    fn on_compositor_gone(&mut self) -> Vec<V4Output> {
        // Its window ids and sequences are restarted at 1 by the next
        // compositor, and its images must not outlive the session that
        // committed them. Clearing here, before any new catalog is accepted,
        // is what makes a restart indistinguishable from a first start.
        if let Some(store) = &self.frame_store {
            store.clear();
        }
        // The next compositor starts a fresh catalog with fresh window ids and
        // fresh buffers: nothing keyed by the dead session's ids may survive.
        self.import_warned.clear();
        self.import_streaks.clear();
        // The new compositor is a new verdict: its buffers may be importable
        // where the dead session's were not.
        self.unimportable.clear();
        self.buffer_sizes.clear();
        // Layer bindings die with the id space that carried them: the next
        // compositor starts at id 1 and would otherwise inherit a pid that now
        // names a different window.
        self.layer_windows.clear();
        // Presence names windows from the dead compositor's id space.
        self.cursor_relays.clear();
        let windows: Vec<WindowId> = std::mem::take(&mut self.compositor_windows)
            .into_iter()
            .collect();
        tracing::warn!(
            windows = windows.len(),
            "compositor window IPC disconnected; clearing the catalog"
        );
        let mut outputs = Vec::new();
        for window in windows {
            // Its catalog entry is gone, and so is its source statement: the
            // next compositor's ids are a fresh space and must not inherit
            // these claims.
            self.source_map.remove(window);
            // The factory's layer entry belongs to the same id space; a new
            // compositor's id 1 must not inherit it.
            self.host.unregister_layer(window);
            // The window is gone from the catalog, so a lease on it has no
            // surface left to focus. Releasing it here also keeps a restarted
            // compositor's reused id from inheriting the old controller.
            let forgotten = self.input_leases.forget_window(window);
            outputs.extend(self.apply_lease_outcomes(None, None, 0, forgotten));
            // Closing the window reports the frames its sessions still held,
            // and any frame the tracker is still holding for it is given up
            // here: the next compositor starts a fresh sequence space, so none
            // of these may survive the boundary.
            let closed = self.host.window_closed(window);
            outputs.extend(self.session_outputs(closed));
            outputs.extend(self.release_window_frames(window));
        }
        // A refresh request was for the dead compositor's binding; the next
        // session's subscribe asks again on the new id space.
        self.layer_refresh_requested.clear();
        // There is nobody to cancel to: the peer that would have received the
        // cancels is the one that went away. The same is true of any ack that
        // was waiting for a retry.
        self.requested.clear();
        self.pending_acks.clear();
        // A frame of a window the dead compositor never closed is still held.
        // It is acked once here (`take_all` empties the tracker) so the count
        // of acks matches the count of frames; the write cannot reach the
        // compositor that exported it, and a failed ack for a window the
        // catalog no longer holds is not retried.
        outputs.extend(self.release_all_frames());
        outputs
    }

    /// Record that `pid`'s layer supplies `window`, with the picture the
    /// layer's encoder announced.
    ///
    /// Idempotent for a repeated binding: `LayerStream` is re-sent on every
    /// buffer request, so the same pair arrives repeatedly and must not count as
    /// a change. A different pid for the same window replaces the old binding,
    /// because one window has one layer stream and the previous pid's frames
    /// must stop naming it.
    ///
    /// The format is registered with the encoder factory here, before any
    /// subscription can see the `LAYER` bit: the factory is what turns a
    /// selector into an encoder, and a window the map selects without an entry
    /// has no bytes behind it. The values are the layer's own — never a
    /// profile's — so a guessed codec cannot reach the factory.
    ///
    /// A **changed picture is a new stream**. The factory replaces the window's
    /// slot, but a session already created holds the old cell and would wait on
    /// an empty one forever, while the catalog need not change to say so. When
    /// the map selects the layer and the entry moved, the window's sessions are
    /// retired and their clients told `CAPTURE_UNAVAILABLE`; the re-subscribe
    /// creates an encoder on the fresh slot.
    fn bind_layer_stream(
        &mut self,
        window: WindowId,
        pid: u32,
        format: LayerFormat,
    ) -> Vec<V4Output> {
        // 2A has one synthetic surface and no pid attribution: a binding names
        // a window the layer host does not serve, and accepting it would let a
        // compositor re-point the one window this host encodes.
        if self.slot.is_some() {
            tracing::debug!(window, pid, "ignoring a layer binding in the 2A layer host");
            return Vec::new();
        }
        if window == UNMAPPED_WINDOW || pid == 0 {
            tracing::warn!(
                window,
                pid,
                "ignoring a layer binding that names no window or no process"
            );
            return Vec::new();
        }
        // A binding for a window the catalog does not hold is not a source:
        // registering it would leave a factory entry and a pid mapping no
        // subscription could ever name.
        if self.host.window(window).is_none() {
            tracing::warn!(
                window,
                pid,
                "ignoring a layer binding for a window the catalog does not hold"
            );
            return Vec::new();
        }
        // The picture travels with the binding. Registering it is what lets a
        // subscription choose LAYER rather than learn at encode time that no
        // encoder exists.
        let picture = CaptureFormat {
            width: format.width,
            height: format.height,
            fps: format.fps,
            bit_depth: format.bit_depth,
            chroma: format.chroma,
        };
        let previous = self.host.layer_entry(window);
        let changed = previous
            .is_some_and(|(codec_id, previous)| codec_id != format.codec_id || previous != picture);
        // A binding that answers a refusal is the client's only re-subscribe
        // cue: the earlier `CAPTURE_UNAVAILABLE` suspended it and nothing
        // retries on its own.
        let refresh_pending = self.layer_refresh_requested.contains(&window);
        let registered = self.host.register_layer(window, format.codec_id, picture);
        // The binding is the answer the refresh asked for, whatever it says.
        self.layer_refresh_requested.remove(&window);
        tracing::debug!(
            window,
            pid,
            codec_id = format.codec_id,
            ?picture,
            registered,
            changed,
            refresh_pending,
            "bound the layer's picture to its window"
        );
        let stale = self
            .layer_windows
            .iter()
            .find(|(_, mapped)| **mapped == window)
            .map(|(bound, _)| *bound)
            .filter(|bound| *bound != pid);
        if let Some(stale) = stale {
            self.layer_windows.remove(&stale);
            tracing::info!(
                window,
                stale_pid = stale,
                pid,
                "the window's layer stream moved to another pid"
            );
        }
        // A pid has one window. When it moves, the old window's profile is no
        // longer produced by anything: retract it before recording the new
        // binding, so the factory entry and the live session cannot outlive
        // the stream.
        let mut outputs = Vec::new();
        if let Some(previous_window) = self.layer_windows.get(&pid).copied()
            && previous_window != window
        {
            outputs.extend(self.retract_moved_layer_window(previous_window));
        }
        match self.layer_windows.insert(pid, window) {
            Some(previous) if previous == window => {
                tracing::debug!(window, pid, "repeated a layer pid binding");
            }
            Some(previous) => {
                tracing::info!(
                    window,
                    previous,
                    pid,
                    "a layer pid now supplies a different window"
                );
            }
            None => tracing::debug!(window, pid, "bound a layer pid to a window"),
        }
        // A binding is not a source claim, so it cannot turn `LAYER` on for a
        // window the catalog does not already advertise. When it does, the bit
        // is already set and this is idempotent; the write is what records that
        // the claim now has a producer behind it.
        if self
            .host
            .window(window)
            .is_some_and(|info| info.sources.intersects(CaptureSources::LAYER))
        {
            self.source_map.set_layer(window, true);
        }

        if changed && self.layer_selected(window) {
            // The factory swapped the window's slot; every live session holds
            // the old one. Retire them only when this window's sessions are
            // actually on the layer branch — a compositor session is unaffected
            // by a layer re-init. The catalog record carries the new picture,
            // including a same-geometry fps/depth change the geometry alone
            // would hide.
            let Some(mut info) = self.host.window(window).cloned() else {
                return outputs;
            };
            self.publish_layer_picture(&mut info);
            outputs.extend(self.retire_layer_sessions(
                window,
                "the layer's picture changed",
                Some(info),
            ));
        } else if !changed && refresh_pending && self.layer_selected(window) {
            // The binding arrived after a refusal but the picture did not
            // move. The client is still suspended, so the registration itself
            // must be announced or it has no trigger to re-subscribe. If a
            // `Changed` has since added `COMPOSITOR`, that record already
            // reached the client and the layer's picture must not overwrite
            // the compositor geometry the window now promises.
            let Some(mut info) = self.host.window(window).cloned() else {
                return outputs;
            };
            self.publish_layer_picture(&mut info);
            outputs.extend(
                self.host
                    .window_changed(info)
                    .into_iter()
                    .filter_map(encode_output),
            );
        }
        outputs
    }

    /// Retract `window`'s layer producer because its pid moved elsewhere.
    ///
    /// The binding is the producer, and a pid names one window. The old
    /// window's factory entry and `LAYER` bit belonged to that binding, so both
    /// go. Its live sessions are retired only when the layer was the selected
    /// branch: a dual-source window still has a compositor session that the
    /// moved layer never fed. The refusals come before the synthetic catalog
    /// record, the same order every other retirement uses.
    fn retract_moved_layer_window(&mut self, window: WindowId) -> Vec<V4Output> {
        // The branch the old window actually lost. A dual-source window still
        // has its compositor session; only a layer-selected one needs the
        // refusal/re-subscribe treatment.
        let was_layer = self.layer_selected(window);
        self.source_map.set_layer(window, false);
        if self.slot.is_none() {
            self.host.unregister_layer(window);
        }
        self.layer_refresh_requested.remove(&window);
        if !was_layer {
            tracing::debug!(
                window,
                "a moved layer pid left this window on its compositor source; no session is retired"
            );
            return Vec::new();
        }
        let Some(mut info) = self.host.window(window).cloned() else {
            return Vec::new();
        };
        info.sources = info.sources.without(CaptureSources::LAYER);
        self.source_map
            .set(info.id, info.sources, info.has_overlays);
        self.retire_layer_sessions(
            window,
            "the layer's pid moved to another window",
            Some(info),
        )
    }

    /// Retire every session on `window` and tell its clients why.
    ///
    /// The producer behind those sessions is gone or has been replaced: a
    /// retired session cannot keep reading the old slot, and a live one cannot
    /// be moved to the new entry without a re-subscribe. The refusals come
    /// before `changed`, the catalog record for the same event: the in-tree
    /// client ignores a `WindowChanged` while its local subscription still
    /// exists, so the reverse order would suspend the subscription after the
    /// client had already declined to replace it.
    ///
    /// `changed` is `Some` only when the caller owes a synthetic catalog
    /// record; a picture change inside `LayerStream` has none.
    fn retire_layer_sessions(
        &mut self,
        window: WindowId,
        reason: &'static str,
        changed: Option<WindowInfo>,
    ) -> Vec<V4Output> {
        self.retired_layer_windows += 1;
        let (mut outputs, retired, clients) = self.retire_window_sessions(window, true);
        if let Some(info) = changed {
            outputs.extend(
                self.host
                    .window_changed(info)
                    .into_iter()
                    .filter_map(encode_output),
            );
        }
        tracing::info!(
            window,
            retired,
            clients,
            retirements = self.retired_layer_windows,
            reason,
            "a layer session's producer changed; its sessions are retired"
        );
        outputs.extend(self.reconcile_requests());
        outputs
    }

    /// End a layer session's wait when its binding is retracted.
    ///
    /// The binding is the producer. A session created on the `LAYER` branch
    /// cannot receive another frame once the pid is gone, so it is retired and
    /// its clients are told `CAPTURE_UNAVAILABLE`. When the catalog `Changed`
    /// that says the layer left was lost, the entry still advertises `LAYER`;
    /// a synthetic `WindowChanged` without it is emitted so a client does not
    /// re-subscribe into the same refusal.
    ///
    /// A window with a live `COMPOSITOR` source is left alone: its sessions
    /// were created on the compositor branch, which the layer retraction does
    /// not affect. A duplicate `LayerGone` removed no binding and changes
    /// nothing.
    fn on_layer_gone(&mut self, window: WindowId) -> Vec<V4Output> {
        let selected_layer = self.layer_selected(window);
        if !self.unbind_layer_window(window) {
            return Vec::new();
        }
        if self.slot.is_none() {
            // The producer is gone: the next subscription must re-register a
            // `LayerStream` rather than be promised the entry this one leaves.
            self.host.unregister_layer(window);
        }
        self.layer_refresh_requested.remove(&window);
        if !selected_layer {
            return Vec::new();
        }

        // The catalog never saw the layer leave. Publish the retraction so the
        // client's catalog is not left offering a source with no publisher; the
        // map has already lost the bit above. `retire_layer_sessions` emits the
        // refusals before this record.
        let changed = if let Some(mut info) = self.host.window(window).cloned()
            && info.sources.intersects(CaptureSources::LAYER)
        {
            info.sources = info.sources.without(CaptureSources::LAYER);
            self.source_map
                .set(info.id, info.sources, info.has_overlays);
            Some(info)
        } else {
            None
        };
        self.retire_layer_sessions(window, "the layer binding was retracted", changed)
    }

    /// Forget every pid that named `window`.
    ///
    /// A retraction for a window with no binding is ignored: nescope only
    /// retracts a binding the hub was told about, so this is a duplicate rather
    /// than a disagreement. Returns whether a binding was actually removed.
    fn unbind_layer_window(&mut self, window: WindowId) -> bool {
        let bound_before = self.layer_windows.len();
        self.layer_windows.retain(|_, mapped| *mapped != window);
        let removed = bound_before - self.layer_windows.len();
        if removed == 0 {
            tracing::debug!(
                window,
                "ignoring a layer retraction for a window with no binding"
            );
            false
        } else {
            // The producer is gone, so the source bit must go with it even if
            // the catalog `Changed` that says so was lost. A duplicate
            // `LayerGone` after a re-bind removed nothing and must not clear a
            // newer binding's claim.
            self.source_map.set_layer(window, false);
            tracing::debug!(window, "retired a window's layer pid binding");
            true
        }
    }

    /// Remove a binding a catalog change proved stale.
    ///
    /// The normal retraction is `LayerGone`; this is the backstop for one that
    /// was lost. It is counted separately so the loss is visible: a window that
    /// stops advertising `LAYER` while a pid is still bound to it is exactly the
    /// state a dropped retraction leaves behind.
    fn heal_layer_binding(&mut self, window: WindowId) {
        let bound_before = self.layer_windows.len();
        self.layer_windows.retain(|_, mapped| *mapped != window);
        let removed = bound_before - self.layer_windows.len();
        if removed > 0 {
            self.healed_layer_bindings += 1;
            self.source_map.set_layer(window, false);
            if self.slot.is_none() {
                // The binding this change proved stale was the producer behind
                // the factory's entry; it must not outlive it.
                self.host.unregister_layer(window);
            }
            self.layer_refresh_requested.remove(&window);
            tracing::info!(
                window,
                removed,
                healed = self.healed_layer_bindings,
                "a window stopped advertising LAYER without a LayerGone; unbinding its pid"
            );
        }
    }

    /// The clients that currently hold a session on `window`.
    ///
    /// Sorted and deduplicated so a window's watchers are told once each, in a
    /// stable order, when its source disappears.
    fn clients_watching(&self, window: WindowId) -> Vec<ClientId> {
        let mut clients: Vec<ClientId> = self
            .host
            .sessions()
            .iter()
            .filter(|session| session.window == window)
            .map(|session| session.client)
            .collect();
        clients.sort_unstable();
        clients.dedup();
        clients
    }

    /// Bring the compositor's request set in line with the accepted sessions.
    ///
    /// A `BufferRequest` is sent once for each window that gains its first
    /// session, and a `BufferCancel` once for each window that loses its last.
    /// Catalog entries with no subscriber are never requested: the compositor
    /// only exports a window the hub asked for, and asking for everything
    /// would export every window on the desktop.
    ///
    /// A session alone is not enough: only a window that advertises
    /// [`CaptureSources::COMPOSITOR`] or [`CaptureSources::LAYER`] has a
    /// producer. A `LAYER`-only window cannot answer a buffer request, but the
    /// request is still what re-sends its `LayerStream` pid binding, so it is
    /// asked for like any other. Plan 2A's synthetic layer window has the same
    /// id space as the compositor's and has no session here, so it is never
    /// asked for.
    fn reconcile_requests(&mut self) -> Vec<V4Output> {
        // A session wants its window from whichever path exists. For a
        // `LAYER`-only window the compositor has nothing to export, but the
        // request still reaches it — and that is the re-subscribe that
        // re-sends `LayerStream`, the pid binding a lost datagram would
        // otherwise leave the hub without.
        let wanted: BTreeSet<WindowId> = self
            .host
            .sessions()
            .iter()
            .filter(|session| {
                // In a 2A host the layer window's id collides with the
                // compositor's id space. The slot is its producer, so a
                // request would make nescope export one of its own windows
                // under the id the layer owns.
                !self.is_layer_window(session.window)
                    && self.host.window(session.window).is_some_and(|info| {
                        info.sources
                            .intersects(CaptureSources::COMPOSITOR | CaptureSources::LAYER)
                    })
            })
            .map(|session| session.window)
            .collect();
        let mut outputs = self.take_pending_acks();
        for window in wanted.difference(&self.requested) {
            outputs.push(V4Output::WindowIpc(WindowIpc::BufferRequest(*window)));
        }
        for window in self.requested.difference(&wanted) {
            outputs.push(V4Output::WindowIpc(WindowIpc::BufferCancel(*window)));
        }
        self.requested = wanted;
        outputs
    }

    /// Drain the acks whose send failed, as window IPC outputs.
    ///
    /// Draining is what makes the retry safe: a send that succeeds is done, and
    /// a send that fails calls [`Self::window_message_undelivered`] again,
    /// putting the sequence back. The caller must therefore pass these outputs
    /// through that path, which is the only place a window IPC write happens.
    fn take_pending_acks(&mut self) -> Vec<V4Output> {
        let mut outputs = Vec::new();
        for (window, sequences) in std::mem::take(&mut self.pending_acks) {
            for seq in sequences {
                outputs.push(V4Output::WindowIpc(WindowIpc::BufferAck { window, seq }));
            }
        }
        outputs
    }

    /// Retry every window IPC message that did not reach the compositor.
    ///
    /// Called from the server's idle tick as well as from `handle`: a
    /// compositor that stalls for longer than one event interval would
    /// otherwise hold a `wl_buffer` until the next catalog change, which for a
    /// static window may be never. Requests and cancels are left to the next
    /// reconcile — they are rebuildable from the session set and re-asking on a
    /// timer would only add work (and log lines) while no compositor is bound.
    pub fn retry_window_messages(&mut self) -> Vec<V4Output> {
        let mut outputs = self.take_pending_acks();
        // The same idle path finishes a coalesced cursor burst: without it a
        // position that arrived inside the relay window would wait for the
        // next motion, which may never come.
        outputs.extend(self.flush_cursor_presence());
        outputs
    }

    /// Record that one window IPC message did not reach the compositor.
    ///
    /// The request set is the host's statement about what the compositor has
    /// been asked for, so a request that never left must not stay in it: the
    /// next reconcile, on the next host event, asks again. A cancel that did
    /// not leave stays in the set for the same reason, so the next reconcile
    /// sends it again. Idempotent on both sides, so a duplicate is harmless.
    ///
    /// An ack is different: it is not in a set the next reconcile can rebuild
    /// from sessions, and nescope holds its `wl_buffer` until it arrives. The
    /// failed sequence is kept per window and retried by
    /// [`Self::retry_window_messages`].
    fn window_message_undelivered(&mut self, message: &WindowIpc) {
        match message {
            WindowIpc::BufferRequest(window) => {
                self.requested.remove(window);
            }
            WindowIpc::BufferCancel(window) => {
                self.requested.insert(*window);
            }
            WindowIpc::BufferAck { window, seq } => {
                // A window the catalog no longer holds has no buffer left to
                // release: the compositor retired the id with the window, or
                // the session that owned it is gone. Retrying into the next
                // compositor's id space could acknowledge a frame of the same
                // number that is still being read there, so the retry is
                // dropped — the ack itself was already decided and emitted.
                if self.host.window(*window).is_none() {
                    tracing::debug!(
                        window,
                        seq,
                        "not retrying an ack for a window the catalog no longer holds"
                    );
                    return;
                }
                self.pending_acks.entry(*window).or_default().insert(*seq);
            }
            _ => {}
        }
    }

    /// One client's control envelope.
    ///
    /// A kind this build does not define is ignored, as the wire requires: it
    /// may be a newer peer's message and there is nothing to answer.
    ///
    /// A *known* message whose body does not decode is different. If the
    /// envelope carries [`FLAG_REQUEST`], the peer is waiting for an answer —
    /// usually a `StreamAssigned` — and dropping the message in silence leaves
    /// it waiting forever. The host answers with a typed [`ControlMessage::Error`]
    /// naming the kind and the decode failure. A frame whose *envelope* does not
    /// decode is worse: the stream's contents are unknowable, so the connection
    /// is closed with a non-zero application code instead of being read on.
    fn on_control(&mut self, client: ClientId, bytes: &[u8]) -> Vec<V4Output> {
        let envelope = match decode_envelope(bytes) {
            Ok(envelope) => envelope,
            Err(error) => {
                tracing::warn!(
                    %client,
                    "closing the connection: a control frame is not an envelope: {error}"
                );
                return vec![V4Output::Close {
                    client,
                    code: CLOSE_UNREADABLE_CONTROL,
                    reason: "control frame is not an envelope",
                }];
            }
        };
        let decoded = match decode_control_message(&envelope) {
            Ok(decoded) => decoded,
            Err(error) => {
                if envelope.flags & FLAG_REQUEST == 0 {
                    // Nothing is waiting on this one: a report or a response
                    // this build cannot read changes no state and needs no
                    // answer.
                    tracing::debug!(
                        %client,
                        kind = format_args!("{:#06x}", envelope.kind),
                        "ignoring a control message this build cannot read: {error}"
                    );
                    return Vec::new();
                }
                tracing::warn!(
                    %client,
                    kind = format_args!("{:#06x}", envelope.kind),
                    "refusing a malformed control request: {error}"
                );
                let reply = ControlMessage::Error {
                    code: errors::MALFORMED_MESSAGE,
                    message: format!(
                        "control kind {:#06x} does not decode: {error}",
                        envelope.kind
                    ),
                };
                return encode_output(HostOutput::Control {
                    client,
                    message: reply,
                })
                .into_iter()
                .collect();
            }
        };
        let DecodedControl::Message(message) = decoded else {
            // An unknown kind is not an error. The wire's rule is to ignore it
            // unless it answers a request this side made; with one synthetic
            // window and no outstanding request, there is nothing to answer.
            tracing::debug!(
                %client,
                kind = format_args!("{:#06x}", envelope.kind),
                "ignoring an unknown control kind"
            );
            return Vec::new();
        };
        // The lease conversation and input are the host's, not the session
        // layer's: only the host knows which connection controls a window.
        if let Some(outputs) = self.on_input_control(client, &message) {
            return outputs;
        }
        // A subscription to a window no source can supply is refused here,
        // before `HostSession` creates a session: a session with no producer
        // would be assigned a stream and then never carry a frame.
        if let ControlMessage::Subscribe { window, .. } = &message
            && let Some((refusal, refresh)) = self.subscribe_refusal(client, *window)
        {
            tracing::warn!(
                %client,
                window,
                "refusing a subscription no capture source can serve"
            );
            let mut outputs: Vec<V4Output> = Vec::new();
            if let Some(window) = refresh {
                // The map selected LAYER but no entry exists: the binding that
                // would register it was lost. A request is what nescope answers
                // with a fresh `LayerStream`, so a refusal is not a dead end.
                outputs.push(V4Output::WindowIpc(WindowIpc::BufferRequest(window)));
            }
            outputs.extend(encode_output(HostOutput::Control {
                client,
                message: refusal.into_message(),
            }));
            return outputs;
        }
        let cursor_window = match &message {
            ControlMessage::Subscribe { window, .. } => Some((*window, false)),
            ControlMessage::Unsubscribe { window } => Some((*window, true)),
            _ => None,
        };
        let mut outputs: Vec<V4Output> = self.session(HostInput::Control { client, message });
        // Presence follows a subscription. A new viewer is shown any cursor
        // already resting on the window; an unsubscribing viewer's own cursor
        // is retracted from the remaining viewers. Both happen after the
        // session set changed, so the replay/removal addresses the right
        // clients and never the departed one.
        if let Some((window, unsubscribed)) = cursor_window {
            if unsubscribed {
                outputs.extend(self.forget_cursor_presence(client, window));
            } else if self.host.subscribed_windows(client).contains(&window) {
                outputs.extend(self.replay_cursor_presence(client, window));
            }
        }
        // A subscribe may have created the first session on a window, and an
        // unsubscribe may have dropped the last. Either way the compositor is
        // told once, after the session set has changed.
        outputs.extend(self.reconcile_requests());
        outputs
    }

    /// Why this host must refuse a subscription before a session is created,
    /// and whether the refusal asked the compositor to refresh the binding.
    ///
    /// `None` means the target is a source this host can encode, and the
    /// decision belongs to [`HostSession`] (unknown window, profile, budget).
    /// A client that has not completed its handshake is left to the session
    /// layer as well, so `HANDSHAKE_REQUIRED` keeps its precedence.
    ///
    /// The second element is `Some(window)` at most once per missing binding:
    /// the caller sends one `BufferRequest` so the lost `LayerStream` heals,
    /// and the set here keeps a client retrying the refusal from multiplying
    /// requests. A binding clears it.
    fn subscribe_refusal(
        &mut self,
        client: ClientId,
        window: WindowId,
    ) -> Option<(HostError, Option<WindowId>)> {
        let refusal = |error| Some((error, None));
        if !self.host.handshake_accepted(client) {
            return None;
        }
        // An id the catalog does not hold is the session layer's
        // `UNKNOWN_WINDOW`, not a capture refusal: the two say different
        // things, and a client can tell "this window does not exist" from
        // "this window exists but nothing can encode it yet".
        if self.host.window(window).is_none() {
            return refusal(HostError::UnknownWindow);
        }
        if self.slot.is_some() {
            // A 2A host has exactly one source: the layer slot's window. A
            // catalogued compositor window has no encoder in this host.
            if window != self.config.window {
                return refusal(HostError::CaptureUnavailable);
            }
            None
        } else {
            // A catalog host encodes a window the compositor can supply, or one
            // a capture layer inside the client can. The source map is the
            // answer, not `info.sources` alone: the layer bit is cleared when
            // no pid is bound, and an overlay window's layer is incomplete.
            // `SourceEntry::selected` is the same rule `HybridFactory::create`
            // and the host's source switch use, so a refusal here is
            // `CAPTURE_UNAVAILABLE` rather than an encoder refusal after a
            // session was promised.
            let Some(entry) = self.source_map.get(window) else {
                return refusal(HostError::CaptureUnavailable);
            };
            let selected = entry.selected();
            if selected == CaptureSources::NONE {
                return refusal(HostError::CaptureUnavailable);
            }
            // The map can select the layer before the factory can make an
            // encoder for it: the binding and the registration arrive
            // together, but a `Changed` that advertises `LAYER` first (or
            // one whose `LayerStream` was lost) leaves a selected branch
            // with no entry behind it. `CAPTURE_UNAVAILABLE` is the honest
            // answer — the window exists, but nothing can encode it. A
            // registered entry that disagrees with the profile is a
            // different refusal, and is left to the factory.
            if selected == CaptureSources::LAYER && !self.host.layer_registered(window) {
                let refresh = self
                    .layer_refresh_requested
                    .insert(window)
                    .then_some(window);
                return Some((HostError::CaptureUnavailable, refresh));
            }
            None
        }
    }

    /// One capture event and the bytes it was encoded into.
    ///
    /// A frame for another window or another codec is dropped before the slot
    /// is touched: publishing it would let the next matching event packetise
    /// bytes from a different picture or decoder.
    ///
    /// The publish and the session's frame call are deliberately adjacent and
    /// synchronous: an await between them would let the capture loop publish a
    /// newer frame into the same slot and the session would packetise it under
    /// this event's timestamp.
    fn on_frame(
        &mut self,
        captured: CapturedFrame,
        encoded: EncodedFrame,
        codec_id: u16,
    ) -> Vec<V4Output> {
        let Some(slot) = &self.slot else {
            tracing::warn!(
                window = captured.window,
                "ignoring a layer frame: this host's catalog comes from the compositor"
            );
            return Vec::new();
        };
        if captured.window != self.config.window {
            tracing::warn!(
                window = captured.window,
                expected = self.config.window,
                "ignoring a frame for a window this host does not advertise"
            );
            return Vec::new();
        }
        if codec_id != self.config.codec_id {
            tracing::warn!(
                codec_id,
                expected = self.config.codec_id,
                "ignoring a frame encoded with a codec this host did not pin"
            );
            return Vec::new();
        }
        // The catalog promised one picture. A layer reconfigured to another
        // resolution would otherwise be packetised under that promise and the
        // client would scale or crop bytes it was told were 1080p.
        if captured.width != self.config.width || captured.height != self.config.height {
            tracing::warn!(
                width = captured.width,
                height = captured.height,
                expected_width = self.config.width,
                expected_height = self.config.height,
                "ignoring a frame whose picture size differs from the advertised window"
            );
            return Vec::new();
        }
        slot.publish(captured.seq, encoded);
        self.session(HostInput::Frame(captured))
    }
}

/// The Opus mapping bytes a v4 audio descriptor carries:
/// `[version][mapping family][channels]`.
///
/// Opaque to the wire. Stereo uses mapping family 0, whose channel order needs
/// no table; the channel count here is what a decoder builds its output from.
const OPUS_CONFIG_VERSION: u8 = 1;
const OPUS_MAPPING_FAMILY: u8 = 0;

/// The FEC bytes a v4 audio descriptor carries:
/// `[scheme][expected loss percent]`.
///
/// Scheme 1 is Opus's in-band LBRR, which is what `neswire` enables. The loss
/// budget is the encoder's own number, forwarded rather than guessed.
const OPUS_FEC_SCHEME_INBAND: u8 = 1;

/// Build the v4 descriptor the encoder's [`AudioConfig`] describes.
///
/// The stream id is a placeholder: [`HostSession`] owns the id namespace and
/// replaces it on `SetAudio`. Everything else is the encoder's statement,
/// including the frame duration and the FEC loss budget, so the host never
/// repeats a command-line value the sender could have changed.
fn audio_descriptor(config: &AudioConfig) -> AudioStreamDescriptor {
    AudioStreamDescriptor {
        stream_id: 0,
        codec_id: CODEC_OPUS,
        sample_rate: config.sample_rate,
        channels: config.channels,
        layout: ChannelLayout::Stereo,
        frame_duration_us: config.frame_duration_us,
        config: vec![OPUS_CONFIG_VERSION, OPUS_MAPPING_FAMILY, config.channels],
        fec: vec![OPUS_FEC_SCHEME_INBAND, config.fec_expected_loss],
    }
}

/// Wrap one Opus packet in a complete v4 audio datagram.
///
/// One packet is one datagram: audio has no multi-packet frames and no FEC
/// extension at this layer. The media header has no sample-position field, so
/// the audio clock travels in `sent_us` — the frame's sample position converted
/// at the stream rate, which is exact at 48 kHz. `frame_seq` is truncated to
/// the header's `u32`; the client only compares recency, the same rule video
/// has used since Plan 2A.
fn audio_datagram(stream: StreamId, sample_rate: u32, frame: &AudioFrame) -> Vec<u8> {
    let sent_us = if sample_rate == 0 {
        0
    } else {
        (u128::from(frame.sample_position) * 1_000_000 / u128::from(sample_rate)) as u64
    };
    let header = MediaHeader {
        version: MEDIA_VERSION,
        kind: MediaKind::Audio,
        flags: 0,
        reserved: 0,
        stream_id: stream,
        frame_seq: frame.frame_seq as u32,
        packet_index: 0,
        packet_count: 1,
        sent_us,
        ext_len: 0,
    };
    let mut datagram = Vec::with_capacity(MEDIA_HEADER_LEN + frame.data.len());
    encode_media_header(&mut datagram, &header);
    datagram.extend_from_slice(&frame.data);
    datagram
}

/// Turn one session output into the bytes the connection carries.
///
/// Control goes through the envelope encoder; video and audio are already
/// complete datagrams. A control message that cannot be encoded is a host bug
/// and is dropped with a log rather than sent half-built.
fn encode_output(output: HostOutput) -> Option<V4Output> {
    match output {
        HostOutput::Control { client, message } => {
            let envelope = match encode_control_message(&message) {
                Ok(envelope) => envelope,
                Err(error) => {
                    tracing::error!(%client, "dropping a control message that will not encode: {error}");
                    return None;
                }
            };
            let mut bytes = Vec::new();
            if let Err(error) = encode_envelope(&mut bytes, &envelope) {
                tracing::error!(%client, "dropping a control message that will not frame: {error}");
                return None;
            }
            Some(V4Output::Control { client, bytes })
        }
        HostOutput::Video { client, datagram } => Some(V4Output::Video { client, datagram }),
        HostOutput::Audio { client, datagram } => Some(V4Output::Audio { client, datagram }),
        // Encode bookkeeping is not a wire message. `V4Host::session_outputs`
        // consumes both variants for its frame holds before this function is
        // reached, so a host that got here with one has a caller that bypassed
        // the funnel and the frame's ack would leak.
        HostOutput::EncodeQueued { .. } | HostOutput::EncodeReleased { .. } => None,
    }
}

/// Write one `[length u32 LE][envelope]` frame.
///
/// The framing is defined once in [`nesprotocol::v4::wire`] so the client and
/// host cannot drift. The whole frame is built first and written with one call,
/// keeping a prefix and its body adjacent even if a later writer is interleaved.
pub(super) async fn write_control(send: &mut SendStream, bytes: &[u8]) -> anyhow::Result<()> {
    let mut frame = Vec::with_capacity(4 + bytes.len());
    encode_control_frame(&mut frame, bytes)?;
    send.write_all(&frame).await?;
    Ok(())
}

/// Read one `[length u32 LE][envelope]` frame.
///
/// The length is bounded by [`control_frame_len`] before the body is allocated:
/// a peer must not be able to name a 4 GiB frame and make the host reserve it.
pub(super) async fn read_control(recv: &mut RecvStream) -> anyhow::Result<Vec<u8>> {
    let mut prefix = [0u8; CONTROL_FRAME_PREFIX_LEN];
    recv.read_exact(&mut prefix).await?;
    let len = control_frame_len(&prefix)?;
    let mut bytes = vec![0u8; len];
    recv.read_exact(&mut bytes).await?;
    Ok(bytes)
}

/// Write one message to the compositor, bounded and non-fatal.
///
/// Returns whether it was delivered. A missing socket, an error or a peer that
/// stopped reading reports `false`; the caller then leaves the window out of
/// the requested set so the next reconcile tries again. There is no ack for a
/// request on this wire, so a request that was queued to a peer that died
/// without reading it is indistinguishable from one that arrived; this only
/// recovers the send failures the kernel reports.
async fn send_to_compositor(window: Option<&WindowIpcServer>, message: &WindowIpc) -> bool {
    let Some(window) = window else {
        tracing::warn!(
            kind = message.kind(),
            "dropping a window IPC message: no compositor socket is bound"
        );
        return false;
    };
    match tokio::time::timeout(WINDOW_IPC_SEND_TIMEOUT, window.send(message)).await {
        Ok(Ok(())) => true,
        Ok(Err(error)) => {
            tracing::warn!(
                kind = message.kind(),
                "dropping a window IPC message: {error}"
            );
            false
        }
        Err(_) => {
            tracing::warn!(
                kind = message.kind(),
                timeout_ms = WINDOW_IPC_SEND_TIMEOUT.as_millis(),
                "dropping a window IPC message: the compositor did not read it"
            );
            false
        }
    }
}

/// Put the messages that release a compositor resource before client output.
///
/// An ack releases nescope's held buffer and a cancel ends its export; a
/// client's control write can fail or time out and end the session. Sending
/// those two first means a stalled client cannot swallow them for a window
/// other clients (or a later session) may depend on.
///
/// A `BufferRequest` is deliberately **not** hoisted. It is the consequence of
/// a client's `Subscribe`, and moving it above `StreamAssigned` would tell the
/// compositor to export for a stream the client has not been told exists yet.
/// The relative order within each group is kept.
fn window_messages_first(outputs: Vec<V4Output>) -> Vec<V4Output> {
    let (mut window, client): (Vec<V4Output>, Vec<V4Output>) =
        outputs.into_iter().partition(|output| {
            matches!(
                output,
                V4Output::WindowIpc(WindowIpc::BufferAck { .. } | WindowIpc::BufferCancel(_))
            )
        });
    window.extend(client);
    window
}

/// Send one event's outputs where they belong.
///
/// Client outputs go to the owner's [`ClientTable`]; window IPC goes to the
/// compositor. The owner never awaits a client: a queued output is written by
/// that client's own task, and an output that will not queue is decided here,
/// per client.
///
/// Media is coalesced before it is queued. One frame arrives as one
/// `V4Output::Video` per packet, and the queue's item must be the whole frame:
/// a 200-packet keyframe is one `route_media` call and one media slot, never
/// 200 slots it cannot all fit into.
///
/// The ack/cancel hoist is preserved from the single-client loop: a stalled
/// client must not swallow the message that releases a compositor buffer.
///
/// This is the owner's only fan-out point, which also makes it the seam that is
/// testable without an iroh endpoint: give it a table with two clients and one
/// event's outputs, and read the queues.
async fn dispatch_outputs<F: StoredFrame + 'static>(
    host: &mut V4Host<F>,
    clients: &mut ClientTable,
    window: Option<&WindowIpcServer>,
    outputs: Vec<V4Output>,
) {
    // The frame being gathered and whose it is. One event is one captured frame
    // and each client's packets arrive together and in order, so a run is a
    // frame.
    let mut frame: Option<(ClientId, Vec<Vec<u8>>)> = None;

    for output in window_messages_first(outputs) {
        match output {
            V4Output::Video { client, datagram } => match &mut frame {
                Some((owner, packets)) if *owner == client => packets.push(datagram),
                slot => {
                    queue_frame(clients, slot.take());
                    frame = Some((client, vec![datagram]));
                }
            },
            V4Output::WindowIpc(message) => {
                queue_frame(clients, frame.take());
                if !send_to_compositor(window, &message).await {
                    host.window_message_undelivered(&message);
                }
            }
            // The host published this frame to the input IPC when it routed
            // the event; there is no client connection to write it to.
            V4Output::Input(_) => {
                queue_frame(clients, frame.take());
            }
            output => {
                queue_frame(clients, frame.take());
                if let Some((client, output)) = client_output(output) {
                    queue_control(clients, client, output);
                }
            }
        }
    }
    queue_frame(clients, frame.take());
}

/// Queue one gathered frame, logging a drop for that client only.
fn queue_frame(clients: &mut ClientTable, frame: Option<(ClientId, Vec<Vec<u8>>)>) {
    let Some((client, packets)) = frame else {
        return;
    };
    if clients.route_media(client, packets) {
        return;
    }
    if clients.contains(client) {
        tracing::debug!(
            %client,
            "dropping a v4 media frame: the client's media queue is full"
        );
    } else {
        tracing::debug!(%client, "dropping a v4 media frame for a departed v4 client");
    }
}

/// Queue one non-media output on `client`'s control queue.
///
/// [`ClientTable::route`] closes a client whose control queue overflows and
/// records [`CLOSE_OVERLOADED`](super::multi_client::CLOSE_OVERLOADED) for it, so
/// a `false` here is already the decision, not a message to retry.
fn queue_control(clients: &mut ClientTable, client: ClientId, output: ClientOutput) {
    match output {
        // A lone packet the coalescer never saw (a caller splitting by hand):
        // still media, so it goes to the media queue as a one-packet frame.
        ClientOutput::VideoFrame(packets) => queue_frame(clients, Some((client, packets))),
        // Audio is one datagram per Opus packet and takes one media slot.
        ClientOutput::Audio(datagram) => queue_frame(clients, Some((client, vec![datagram]))),
        output => {
            if !clients.route(client, output) {
                tracing::debug!(
                    %client,
                    "dropping a v4 control output: the client is gone or was closed"
                );
            }
        }
    }
}

/// Accept connections and hand them to the owner.
///
/// This runs apart from the owner because a handshake is a network
/// round-trip: a probe, a port scan or a dial that is abandoned halfway must
/// not delay service to connected clients, and its failure is a `warn!` rather
/// than the end of the host. Every connection that speaks another ALPN is
/// closed here, so `run` only ever sees v4 peers.
///
/// Accepting while a session is active is deliberate: every accepted peer is
/// served by its own connection task, so a second client never waits for the
/// first to leave and is never refused.
async fn accept_connections(endpoint: iroh::Endpoint, connections: mpsc::Sender<Connection>) {
    while let Some(incoming) = endpoint.accept().await {
        match incoming.await {
            Ok(connection) => {
                if connection.alpn() != ALPN_V4 {
                    tracing::warn!(
                        alpn = ?connection.alpn(),
                        expected = ?ALPN_V4,
                        "refusing a v4 endpoint's connection on another ALPN"
                    );
                    connection.close(CLOSE_NOT_V4.into(), b"unexpected alpn");
                    continue;
                }
                if connections.send(connection).await.is_err() {
                    // The owner is gone; nothing will serve this peer.
                    return;
                }
            }
            Err(error) => {
                // A failed or aborted handshake says nothing about the host's
                // health. It must not terminate the accept loop, let alone the
                // capture task behind it.
                tracing::warn!("v4 handshake failed; continuing to accept: {error}");
            }
        }
    }
}

/// The v4 host endpoint: one owner task and one connection task per client.
pub struct V4Server<F: StoredFrame + 'static = ImportedWindow> {
    endpoint: iroh::Endpoint,
    host: V4Host<F>,
    events: mpsc::Receiver<V4Event>,
    /// The compositor's window IPC, when one was bound. The owner writes the
    /// host's messages to it; a connection task never does.
    window: Option<Arc<WindowIpcServer>>,
}

impl<F: StoredFrame + 'static> V4Server<F> {
    /// A server for `endpoint`, feeding `events` into `host`.
    pub fn new(endpoint: iroh::Endpoint, host: V4Host<F>, events: mpsc::Receiver<V4Event>) -> Self {
        Self {
            endpoint,
            host,
            events,
            window: None,
        }
    }

    /// Serve the compositor's window IPC from this host as well.
    ///
    /// The reader that fills `events` with [`V4Event::Window`] is the caller's
    /// job: it owns the receive half and the lifetime of the compositor
    /// connection. The server only writes the host's answers to it.
    pub fn with_window_ipc(mut self, window: Arc<WindowIpcServer>) -> Self {
        self.window = Some(window);
        self
    }

    /// Accept clients until the endpoint or the capture side ends.
    ///
    /// One loop owns [`V4Host`]; each accepted connection is served by its own
    /// task ([`serve_client`]). The owner is the only caller of
    /// [`V4Host::handle`], so sessions, the source map, the frame store and the
    /// layer bindings stay single-threaded — no mutex, no shared host. A failed
    /// handshake, a wrong ALPN, a client that leaves and a second client that
    /// dials while the first is streaming are all per-connection events: none of
    /// them stops `neshub` or the capture task.
    ///
    /// The loop ends only when it has nothing left to serve: the event source is
    /// gone, or the accept loop ended because the endpoint closed.
    pub async fn run(self) -> anyhow::Result<()> {
        let Self {
            endpoint,
            mut host,
            mut events,
            window,
        } = self;

        // The accept loop is a separate task so a handshake in progress never
        // delays the owner.
        let (connections, mut incoming) = mpsc::channel::<Connection>(ACCEPT_QUEUE);
        let acceptor = tokio::spawn(accept_connections(endpoint.clone(), connections));

        // Connections report control frames and departures here; the host's own
        // producers (capture, the compositor reader) keep using `events`. The
        // owner holds `event_tx` for its whole life, so this channel cannot close
        // while a new client may still need it.
        let (event_tx, mut client_events) = mpsc::channel::<V4Event>(OWNER_EVENT_QUEUE);
        let mut clients = ClientTable::new();
        let mut tasks: Vec<tokio::task::JoinHandle<()>> = Vec::new();

        let mut retry = tokio::time::interval(WINDOW_IPC_RETRY_INTERVAL);
        retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Coalesced cursor motion gets its own clock: the retry interval is
        // half a second, which would leave a stopped pointer visibly behind.
        // This is the same rate the host already allows a single relay.
        let mut cursor_flush = tokio::time::interval(CURSOR_RELAY_INTERVAL);
        cursor_flush.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // The lease table's timers are whole seconds. Tick it once a second
        // from this loop, not per frame: a request's grace, a pending request's
        // expiry and the idle timeout must not depend on the capture rate, and
        // a 60 Hz loop would do sixty times the work for the same clock.
        let mut leases = tokio::time::interval(Duration::from_secs(1));
        leases.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let started = std::time::Instant::now();

        loop {
            // Reap finished connection tasks so the list stays bounded. Their
            // `ClientGone` is already queued on `client_events`.
            tasks.retain(|task| !task.is_finished());

            tokio::select! {
                connection = incoming.recv() => {
                    let Some(connection) = connection else {
                        // The accept loop ended: the endpoint is closed, so
                        // there is nothing left to serve.
                        break;
                    };
                    let remote = connection.remote_id();
                    let (control_tx, control_rx) = mpsc::channel(CLIENT_CONTROL_QUEUE);
                    let (media_tx, media_rx) = mpsc::channel(CLIENT_MEDIA_FRAMES);
                    let handle = ClientHandle::new(control_tx, media_tx);
                    let close_code = Arc::clone(&handle.close_code);
                    let client = clients.insert(handle);
                    tracing::info!(
                        %client,
                        remote = %remote.fmt_short(),
                        "v4 client connected"
                    );
                    tasks.push(tokio::spawn(serve_client(
                        connection,
                        client,
                        event_tx.clone(),
                        control_rx,
                        media_rx,
                        close_code,
                    )));
                }
                event = events.recv() => {
                    let Some(event) = event else {
                        // The window IPC reader holds a sender for the life of
                        // the process; a closed channel means the host has no
                        // event source left, so there is nothing to serve.
                        break;
                    };
                    let outputs = host.handle(event);
                    dispatch_outputs(&mut host, &mut clients, window.as_deref(), outputs).await;
                }
                event = client_events.recv() => {
                    // `event_tx` is held by this loop, so the channel never
                    // closes while it runs.
                    let Some(event) = event else {
                        break;
                    };
                    // Retire the client before its outputs are routed so nothing
                    // is addressed to a connection that is already closing.
                    if let V4Event::ClientGone(client) = &event {
                        clients.remove(*client);
                    }
                    let outputs = host.handle(event);
                    dispatch_outputs(&mut host, &mut clients, window.as_deref(), outputs).await;
                }
                _ = retry.tick() => {
                    // A failed ack still has a compositor to reach: retry it
                    // here so an idle window's held buffer is not pinned until
                    // the next event.
                    let outputs = host.retry_window_messages();
                    if outputs.is_empty() {
                        continue;
                    }
                    dispatch_outputs(&mut host, &mut clients, window.as_deref(), outputs).await;
                }
                _ = leases.tick() => {
                    // Once a second: grant a request whose grace elapsed,
                    // expire one the controller never answered, and release an
                    // idle controller. Nothing here is per frame.
                    let outputs = host.tick(started.elapsed().as_secs());
                    if outputs.is_empty() {
                        continue;
                    }
                    dispatch_outputs(&mut host, &mut clients, window.as_deref(), outputs).await;
                }
                _ = cursor_flush.tick() => {
                    // Finish a coalesced burst: the latest position of each
                    // connection, at the same rate motion is relayed.
                    let outputs = host.flush_cursor_presence();
                    if outputs.is_empty() {
                        continue;
                    }
                    dispatch_outputs(&mut host, &mut clients, window.as_deref(), outputs).await;
                }
                _ = host.encode_ready() => {
                    // A worker finished a frame. Every completion it posted is
                    // drained here rather than one per session: the session
                    // layer packetises and FEC-protects each result on this
                    // loop, exactly as the inline path did, and acknowledges a
                    // frame whose last reader is now gone. There is no polling
                    // interval behind this: the workers raise the host's one
                    // wake, and `Notify` keeps a permit so a result posted while
                    // this branch was dispatching an earlier one is taken on the
                    // next iteration.
                    let outputs = host.poll_encode_results();
                    if outputs.is_empty() {
                        continue;
                    }
                    dispatch_outputs(&mut host, &mut clients, window.as_deref(), outputs).await;
                }
            }
        }

        // Nothing is left to serve. End the sessions so their workers stop,
        // and acknowledge every compositor frame whose readers are done: a
        // buffer left held outlives this host in nescope's export ring. The
        // stop is bounded — a worker stuck in an encode is detached instead of
        // joined — and a frame that worker may still be reading is deliberately
        // left unacknowledged. Closing the window IPC (dropping `window` with
        // this future) is what releases those holds, through nescope's
        // `cancel_all` for the connection.
        let outputs = host.shutdown();
        if !outputs.is_empty() {
            dispatch_outputs(&mut host, &mut clients, window.as_deref(), outputs).await;
        }
        acceptor.abort();
        // Connection tasks own their sockets; aborting them closes them. The
        // host is dropped with this future.
        for task in tasks {
            task.abort();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use nesprotocol::v4::audio::{AudioStreamDescriptor, CODEC_OPUS};
    use nesprotocol::v4::codec::{CODEC_ID_H264, CODEC_ID_H265};
    use nesprotocol::v4::control::{
        AUDIO_LAYOUT_STEREO, AUDIO_LAYOUT_SURROUND_51, AUDIO_WINDOW, ClientProfile, ControlMessage,
    };
    use nesprotocol::v4::ids::WIRE_VERSION;
    use nesprotocol::v4::input::{
        CONTROL_RELEASE_DISCONNECT, CONTROL_RELEASE_RELEASED, CONTROL_RELEASE_REVOKED,
        CursorPresence, INPUT_MODIFIER_CTRL, INPUT_REJECT_NO_LEASE, INPUT_REJECT_NOT_CONTROLLER,
        InputMode, KeyAction, KeyInput, PointerInput, PointerKind,
    };
    use nesprotocol::v4::media::{
        MediaKind, StreamDescriptor, VideoStreamDescriptor, decode_media_datagram,
    };
    use nesprotocol::v4::wire::Envelope;
    use nessession::EncodeError;

    use crate::v4::input_lease::InputMessage;

    /// A window id that exists only in these tests.
    const WINDOW: WindowId = 1;
    const CLIENT: ClientId = V4_CLIENT;
    const SEQ: u32 = 9;

    #[test]
    fn a_close_names_the_client_it_closes() {
        let output = V4Output::Close {
            client: 7,
            code: 0x20,
            reason: "bad control",
        };
        assert_eq!(
            client_output(output),
            Some((
                7,
                ClientOutput::Close {
                    code: 0x20,
                    reason: "bad control"
                }
            ))
        );
    }

    #[test]
    fn client_and_window_outputs_are_separated() {
        assert_eq!(
            client_output(V4Output::Control {
                client: 3,
                bytes: vec![1]
            }),
            Some((3, ClientOutput::Control(vec![1])))
        );
        assert_eq!(
            client_output(V4Output::Video {
                client: 4,
                datagram: vec![2]
            }),
            Some((4, ClientOutput::VideoFrame(vec![vec![2]]))),
            "a lone datagram is a one-packet frame"
        );
        assert_eq!(
            client_output(V4Output::WindowIpc(WindowIpc::BufferCancel(9))),
            None
        );
    }

    /// The audio assignment one event addressed to `client`, decoded.
    fn assigned_audio(
        outputs: &[V4Output],
        client: ClientId,
    ) -> Option<(StreamId, AudioStreamDescriptor)> {
        outputs.iter().find_map(|output| match output {
            V4Output::Control {
                client: addressed,
                bytes,
            } if *addressed == client => match decode(bytes) {
                ControlMessage::StreamAssigned {
                    window,
                    stream,
                    descriptor: StreamDescriptor::Audio(audio),
                } if window == AUDIO_WINDOW => Some((stream, audio)),
                _ => None,
            },
            _ => None,
        })
    }

    /// Whether one output is the audio assignment for `client`.
    fn is_audio_assignment(output: &V4Output, client: ClientId) -> bool {
        matches!(
            output,
            V4Output::Control { client: addressed, bytes }
                if *addressed == client
                    && matches!(
                        decode(bytes),
                        ControlMessage::StreamAssigned {
                            window: AUDIO_WINDOW,
                            descriptor: StreamDescriptor::Audio(_),
                            ..
                        }
                    )
        )
    }

    /// One Opus packet as the audio IPC reader would deliver it.
    fn audio_frame(frame_seq: u64, sample_position: u64) -> crate::v4::audio_ipc::AudioFrame {
        crate::v4::audio_ipc::AudioFrame {
            data: vec![0xF8, 0xFF, 0x01],
            sample_position,
            frame_seq,
        }
    }

    /// Every audio datagram in `outputs`, with the client it addresses.
    fn audio_datagrams(outputs: &[V4Output]) -> Vec<(ClientId, Vec<u8>)> {
        outputs
            .iter()
            .filter_map(|output| match output {
                V4Output::Audio { client, datagram } => Some((*client, datagram.clone())),
                _ => None,
            })
            .collect()
    }

    /// The encoder's description assigns one stream to every stereo client.
    /// Audio creates no session: the mix is one route, not a window's encoder.
    #[test]
    fn a_description_assigns_audio_to_every_stereo_client() {
        let (mut host, _seen) = host();
        for client in [1, 2] {
            host.handle(control_as(client, &hello()));
        }

        let outputs = host.handle(V4Event::Audio(AudioEvent::Config(AudioConfig::default())));

        let stream = host.host.audio_stream().expect("the mix has a stream");
        assert_ne!(stream, 0);
        for client in [1, 2] {
            let (assigned, descriptor) =
                assigned_audio(&outputs, client).expect("a stereo client is assigned audio");
            assert_eq!(assigned, stream);
            assert_eq!(descriptor.stream_id, stream);
            assert_eq!(descriptor.codec_id, CODEC_OPUS);
            assert_eq!(descriptor.sample_rate, 48_000);
            assert_eq!(descriptor.channels, 2);
            assert_eq!(descriptor.frame_duration_us, 10_000);
            assert_eq!(descriptor.fec, vec![1, 10], "the loss budget is forwarded");
        }
        assert_eq!(outputs.len(), 2, "one assignment per stereo client");
        assert_eq!(
            host.audio_config(),
            Some(AudioConfig::default()),
            "the description is kept for the packet timestamps"
        );
        assert_eq!(
            host.host.session_count(),
            0,
            "audio never takes an encoder session"
        );
        assert_eq!(host.audio_frames(), 0);
    }

    /// A description with no client connected addresses nobody; the client
    /// that handshakes later receives the assignment after the catalog.
    #[test]
    fn a_late_handshake_replays_the_audio_assignment_after_the_catalog() {
        let (mut host, _seen) = host();
        assert!(
            host.handle(V4Event::Audio(AudioEvent::Config(AudioConfig::default())))
                .is_empty(),
            "the description alone addresses no client"
        );

        let outputs = host.handle(control_as(1, &hello()));
        let catalog = outputs
            .iter()
            .position(|output| {
                matches!(
                    output,
                    V4Output::Control { bytes, .. } if matches!(decode(bytes), ControlMessage::WindowOpened(_))
                )
            })
            .expect("the handshake replays the catalog");
        let audio = outputs
            .iter()
            .position(|output| is_audio_assignment(output, 1))
            .expect("the handshake replays the audio assignment");
        assert!(audio > catalog, "audio follows the catalog records");
        assert_eq!(
            outputs
                .iter()
                .filter(|output| is_audio_assignment(output, 1))
                .count(),
            1,
            "the assignment is replayed once"
        );
    }

    /// One packet, one encode: the same bytes reach both stereo clients. A
    /// client without stereo gets neither the assignment nor the datagram and
    /// no error.
    #[test]
    fn one_audio_packet_reaches_every_stereo_client_with_identical_bytes() {
        let (mut host, _seen) = host();
        host.handle(control_as(1, &hello()));
        host.handle(control_as(
            2,
            &ControlMessage::Hello {
                version: WIRE_VERSION,
                features: 0,
                profile: {
                    let mut profile = profile();
                    profile.audio_layouts = AUDIO_LAYOUT_SURROUND_51;
                    profile
                },
            },
        ));
        host.handle(control_as(3, &hello()));

        let outputs = host.handle(V4Event::Audio(AudioEvent::Config(AudioConfig::default())));
        assert!(assigned_audio(&outputs, 1).is_some());
        assert!(assigned_audio(&outputs, 2).is_none());
        assert!(assigned_audio(&outputs, 3).is_some());

        let frame = audio_frame(7, 480);
        let outputs = host.handle(V4Event::Audio(AudioEvent::Frame(frame.clone())));

        let datagrams = audio_datagrams(&outputs);
        assert_eq!(datagrams.len(), 2, "only the stereo clients are addressed");
        assert_eq!(
            outputs
                .iter()
                .filter(|output| matches!(output, V4Output::Control { client: 2, .. }))
                .count(),
            0,
            "a non-stereo client receives no audio error"
        );
        assert_eq!(datagrams[0].0, 1);
        assert_eq!(datagrams[1].0, 3);
        assert_eq!(
            datagrams[0].1, datagrams[1].1,
            "the packet was encoded once and its bytes shared"
        );

        let decoded = decode_media_datagram(&datagrams[0].1).expect("a complete media datagram");
        let stream = host.host.audio_stream().expect("the mix has a stream");
        assert_eq!(decoded.header.kind, MediaKind::Audio);
        assert_eq!(decoded.header.stream_id, stream);
        assert_eq!(decoded.header.frame_seq, 7);
        assert_eq!(decoded.header.packet_index, 0);
        assert_eq!(decoded.header.packet_count, 1);
        assert_eq!(
            decoded.header.sent_us, 10_000,
            "480 samples at 48 kHz is the packet's timestamp"
        );
        assert_eq!(decoded.payload, frame.data.as_slice());
        assert_eq!(host.audio_frames(), 1);
    }

    /// A frame cannot precede its description on the IPC reader; if one ever
    /// does, it names no stream and addresses nobody instead of panicking.
    #[test]
    fn an_audio_frame_without_a_description_addresses_nobody() {
        let (mut host, _seen) = host();
        host.handle(control_as(1, &hello()));

        assert!(
            host.handle(V4Event::Audio(AudioEvent::Frame(audio_frame(1, 0))))
                .is_empty()
        );
        assert_eq!(host.audio_frames(), 1);
        assert_eq!(host.host.audio_stream(), None);
    }

    /// The audio datagram travels the client's media queue, so it is written
    /// as a datagram and never on the reliable control stream.
    #[tokio::test]
    async fn an_audio_datagram_reaches_each_client_media_queue() {
        let (mut host, _seen) = host();
        let mut clients = ClientTable::new();
        let (one, mut one_control, mut one_media) =
            attach(&mut clients, CLIENT_CONTROL_QUEUE, CLIENT_MEDIA_FRAMES);
        let (two, mut two_control, mut two_media) =
            attach(&mut clients, CLIENT_CONTROL_QUEUE, CLIENT_MEDIA_FRAMES);
        for client in [one, two] {
            let outputs = host.handle(control_as(client, &hello()));
            dispatch_outputs(&mut host, &mut clients, None, outputs).await;
        }
        // Each handshake replays the one-window catalog; drain it so the next
        // control message each client sees is the audio assignment.
        for control in [&mut one_control, &mut two_control] {
            assert!(matches!(
                control.recv().await.expect("a catalog record"),
                ClientOutput::Control(_)
            ));
        }

        let outputs = host.handle(V4Event::Audio(AudioEvent::Config(AudioConfig::default())));
        dispatch_outputs(&mut host, &mut clients, None, outputs).await;
        for (client, control) in [(one, &mut one_control), (two, &mut two_control)] {
            let assignment = control.recv().await.expect("the assignment is control");
            let ClientOutput::Control(bytes) = assignment else {
                panic!("client {client} was sent something other than control");
            };
            assert!(matches!(
                decode(&bytes),
                ControlMessage::StreamAssigned {
                    window: AUDIO_WINDOW,
                    ..
                }
            ));
        }

        let frame = audio_frame(0, 0);
        let outputs = host.handle(V4Event::Audio(AudioEvent::Frame(frame.clone())));
        dispatch_outputs(&mut host, &mut clients, None, outputs).await;

        let one_packet = one_media.recv().await.expect("client one gets the packet");
        let two_packet = two_media.recv().await.expect("client two gets the packet");
        assert_eq!(one_packet.len(), 1, "one Opus packet is one media slot");
        assert_eq!(one_packet, vec![two_packet[0].clone()]);
        assert_eq!(
            decode_media_datagram(&one_packet[0])
                .expect("a complete media datagram")
                .payload,
            frame.data.as_slice()
        );
        assert!(
            one_control.try_recv().is_err(),
            "audio never lands on the control queue"
        );
        assert!(two_control.try_recv().is_err());
    }

    /// Add a client to `clients` and hand back its two receivers.
    fn attach(
        clients: &mut ClientTable,
        control: usize,
        media: usize,
    ) -> (
        ClientId,
        mpsc::Receiver<ClientOutput>,
        mpsc::Receiver<Vec<Vec<u8>>>,
    ) {
        let (control_tx, control_rx) = mpsc::channel(control);
        let (media_tx, media_rx) = mpsc::channel(media);
        (
            clients.insert(ClientHandle::new(control_tx, media_tx)),
            control_rx,
            media_rx,
        )
    }

    /// The owner's fan-out: an output goes to the queue of the client it names
    /// and nowhere else. This is the Task 2 seam that replaces the single-client
    /// write loop, and it needs no iroh endpoint.
    #[tokio::test]
    async fn an_event_output_reaches_only_the_client_it_names() {
        let (mut host, _seen) = host();
        let mut clients = ClientTable::new();
        let (one_id, mut one_control, mut one_media) =
            attach(&mut clients, CLIENT_CONTROL_QUEUE, CLIENT_MEDIA_FRAMES);
        let (two_id, mut two_control, _two_media) =
            attach(&mut clients, CLIENT_CONTROL_QUEUE, CLIENT_MEDIA_FRAMES);
        assert_eq!(one_id, CLIENT, "a single client is still client 1");

        let outputs = host.handle(V4Event::Control {
            client: two_id,
            bytes: envelope(&hello()),
        });
        dispatch_outputs(&mut host, &mut clients, None, outputs).await;

        assert!(
            one_control.try_recv().is_err(),
            "client 1's queue never sees client 2's catalog replay"
        );
        assert!(one_media.try_recv().is_err());
        let ClientOutput::Control(bytes) = two_control.try_recv().expect("client 2 is answered")
        else {
            panic!("the catalog replay is control traffic");
        };
        assert!(matches!(decode(&bytes), ControlMessage::WindowOpened(_)));
    }

    /// A 200-packet frame is one media slot, not 200. The packet-slot queue this
    /// replaced overflowed inside a single keyframe for a healthy client, and a
    /// decoder cannot use a frame with packets missing.
    #[tokio::test]
    async fn a_frame_of_two_hundred_packets_takes_one_media_slot() {
        let (mut host, _seen) = host();
        let mut clients = ClientTable::new();
        let (client, mut control, mut media) =
            attach(&mut clients, CLIENT_CONTROL_QUEUE, CLIENT_MEDIA_FRAMES);

        let frame: Vec<V4Output> = (0..200)
            .map(|n| V4Output::Video {
                client,
                datagram: vec![n as u8; 8],
            })
            .collect();
        dispatch_outputs(&mut host, &mut clients, None, frame).await;

        let packets = media.try_recv().expect("the whole frame is one slot");
        assert_eq!(packets.len(), 200, "no packet was dropped");
        for (n, packet) in packets.iter().enumerate() {
            assert_eq!(*packet, vec![n as u8; 8], "packet {n} kept its place");
        }
        assert!(
            media.try_recv().is_err(),
            "the frame took exactly one media slot"
        );
        assert!(control.try_recv().is_err());
        assert!(clients.contains(client));
    }

    /// A full media queue costs one frame and nothing else: the client stays
    /// registered so its next frame can still arrive.
    #[tokio::test]
    async fn a_full_media_queue_drops_one_frame_and_keeps_the_client() {
        let (mut host, _seen) = host();
        let mut clients = ClientTable::new();
        let (client, mut control, mut media) = attach(&mut clients, CLIENT_CONTROL_QUEUE, 1);

        for datagram in [vec![1u8], vec![2u8]] {
            dispatch_outputs(
                &mut host,
                &mut clients,
                None,
                vec![V4Output::Video { client, datagram }],
            )
            .await;
        }

        assert!(
            clients.contains(client),
            "a dropped frame is not a dropped client"
        );
        assert_eq!(media.try_recv().expect("the first frame"), vec![vec![1u8]]);
        assert!(
            media.try_recv().is_err(),
            "the second frame was dropped, not queued"
        );
        assert!(
            control.try_recv().is_err(),
            "a media overflow does not touch control"
        );
    }

    /// Control cannot be dropped: a client whose control queue will not take it
    /// is closed (with a reason its connection reports), and only that client.
    #[tokio::test]
    async fn a_full_control_queue_closes_only_that_client() {
        let (mut host, _seen) = host();
        let mut clients = ClientTable::new();
        let (one_id, mut one_control, mut one_media) = attach(&mut clients, 1, CLIENT_MEDIA_FRAMES);
        let (two_id, mut two_control, _two_media) =
            attach(&mut clients, CLIENT_CONTROL_QUEUE, CLIENT_MEDIA_FRAMES);

        // Fill client 1's one control slot so its catalog replay cannot be
        // queued.
        assert!(clients.route(one_id, ClientOutput::Control(vec![0])));

        let outputs = host.handle(V4Event::Control {
            client: one_id,
            bytes: envelope(&hello()),
        });
        dispatch_outputs(&mut host, &mut clients, None, outputs).await;

        assert!(
            !clients.contains(one_id),
            "a client that cannot take control is closed"
        );
        assert!(clients.contains(two_id), "the other client is untouched");
        assert!(
            two_control.try_recv().is_err(),
            "the other client saw nothing"
        );
        assert!(
            one_media.try_recv().is_err(),
            "control overflow is not media"
        );
        assert_eq!(
            one_control.try_recv().expect("the queued control"),
            ClientOutput::Control(vec![0])
        );
    }

    /// One call the host made on the layer's command sink.
    #[derive(Debug, PartialEq, Eq)]
    enum Command {
        Keyframe,
        Bitrate(u32),
    }

    #[derive(Default)]
    struct RecordingCommands {
        seen: Arc<Mutex<Vec<Command>>>,
    }

    impl RecordingCommands {
        fn new() -> (Self, Arc<Mutex<Vec<Command>>>) {
            let seen = Arc::new(Mutex::new(Vec::new()));
            (
                Self {
                    seen: Arc::clone(&seen),
                },
                seen,
            )
        }
    }

    impl super::super::encoded::CaptureCommands for RecordingCommands {
        fn request_keyframe(&self) -> Result<(), EncodeError> {
            self.seen
                .lock()
                .expect("unpoisoned")
                .push(Command::Keyframe);
            Ok(())
        }

        fn set_bitrate_kbps(&self, kbps: u32) -> Result<(), EncodeError> {
            self.seen
                .lock()
                .expect("unpoisoned")
                .push(Command::Bitrate(kbps));
            Ok(())
        }
    }

    fn config() -> V4HostConfig {
        V4HostConfig {
            window: WINDOW,
            width: 1920,
            height: 1080,
            fps: 60,
            codec_id: CODEC_ID_H264,
        }
    }

    /// The picture the layer produces in these tests: the same 1080p60 the
    /// synthetic window advertises.
    fn capture_format() -> super::super::encoded::CaptureFormat {
        super::super::encoded::CaptureFormat {
            width: 1920,
            height: 1080,
            fps: 60,
            bit_depth: 8,
            chroma: 0,
        }
    }

    /// The picture a layer binding carries in these tests.
    fn layer_format() -> nesprotocol::v4::layer_ipc::LayerFormat {
        nesprotocol::v4::layer_ipc::LayerFormat {
            codec_id: CODEC_ID_H264,
            width: 1920,
            height: 1080,
            fps: 60,
            bit_depth: 8,
            chroma: 0,
        }
    }

    fn host() -> (V4Host, Arc<Mutex<Vec<Command>>>) {
        let (commands, seen) = RecordingCommands::new();
        let factory = PreEncodedFactory::new(WINDOW, CODEC_ID_H264, capture_format(), commands);
        (V4Host::new(factory, config()), seen)
    }

    /// The receiver nescope's input listener would hold for the host's sink.
    type InputSink = tokio::sync::broadcast::Receiver<Vec<u8>>;

    /// A host whose input IPC sink is observable, plus the receiver nescope's
    /// listener would hold.
    fn host_with_input_sink() -> (V4Host, InputSink, Arc<Mutex<Vec<Command>>>) {
        let (commands, seen) = RecordingCommands::new();
        let factory = PreEncodedFactory::new(WINDOW, CODEC_ID_H264, capture_format(), commands);
        let (sink, received) = tokio::sync::broadcast::channel(16);
        (
            V4Host::new(factory, config()).with_input_sink(Some(sink)),
            received,
            seen,
        )
    }

    /// Complete `client`'s handshake, which every lease and input message now
    /// requires. The resulting catalog replay is not part of these tests.
    fn accepted(host: &mut V4Host, client: ClientId) {
        let _ = host.handle(control_as(client, &hello()));
    }

    /// Put `window` in the catalog so a lease request may name it. The window
    /// has no subscriber; only its existence matters here.
    fn open_window(host: &mut V4Host, window: WindowId) {
        let _ = host.handle(V4Event::Window(WindowIpc::Opened(WindowInfo {
            id: window,
            title: "input window".to_owned(),
            app_id: None,
            role: WindowRole::Regular,
            width: 1280,
            height: 720,
            focused: false,
            fullscreen: false,
            primary: false,
            sources: CaptureSources::COMPOSITOR,
            has_overlays: false,
        })));
    }

    /// The control messages one event addressed to `client`, in order.
    fn controls_for(outputs: &[V4Output], client: ClientId) -> Vec<ControlMessage> {
        outputs
            .iter()
            .filter_map(|output| match output {
                V4Output::Control {
                    client: addressed,
                    bytes,
                } if *addressed == client => Some(decode(bytes)),
                _ => None,
            })
            .collect()
    }

    /// The clients one event's outputs are addressed to, in output order.
    fn addressed_clients(outputs: &[V4Output]) -> Vec<ClientId> {
        outputs
            .iter()
            .filter_map(|output| match output {
                V4Output::Control { client, .. }
                | V4Output::Video { client, .. }
                | V4Output::Audio { client, .. }
                | V4Output::Close { client, .. } => Some(*client),
                V4Output::WindowIpc(_) | V4Output::Input(_) => None,
            })
            .collect()
    }

    fn key_at(window: WindowId, action: KeyAction) -> KeyInput {
        KeyInput {
            window,
            mode: InputMode::Logical,
            action,
            symbol: 0x61,
            usage: 0,
            modifiers: INPUT_MODIFIER_CTRL,
            text: Some("a".to_string()),
        }
    }

    fn pointer_at_window(window: WindowId, kind: PointerKind) -> PointerInput {
        PointerInput {
            window,
            x: 250_000,
            y: 500_000,
            kind,
            button: 0,
            amount: 0,
        }
    }

    fn profile() -> ClientProfile {
        ClientProfile {
            codec_id: CODEC_ID_H264,
            bit_depth: 8,
            chroma: 0,
            width: 1920,
            height: 1080,
            fps: 60,
            initial_bitrate_kbps: 8_000,
            audio_layouts: AUDIO_LAYOUT_STEREO,
        }
    }

    fn hello() -> ControlMessage {
        ControlMessage::Hello {
            version: WIRE_VERSION,
            features: 0,
            profile: profile(),
        }
    }

    /// A complete handshake at a picture of the client's own choosing.
    fn hello_at(width: u32, height: u32) -> ControlMessage {
        ControlMessage::Hello {
            version: WIRE_VERSION,
            features: 0,
            profile: profile_at(width, height),
        }
    }

    /// The same negotiated profile at another picture size, for a client that
    /// re-subscribes after a resize.
    fn profile_at(width: u32, height: u32) -> ClientProfile {
        ClientProfile {
            width,
            height,
            ..profile()
        }
    }

    fn subscribe() -> ControlMessage {
        ControlMessage::Subscribe {
            window: WINDOW,
            profile: profile(),
        }
    }

    /// A subscription to `window` at a picture of the client's own choosing.
    fn subscribe_at(window: WindowId, width: u32, height: u32) -> ControlMessage {
        ControlMessage::Subscribe {
            window,
            profile: profile_at(width, height),
        }
    }

    fn envelope(message: &ControlMessage) -> Vec<u8> {
        let envelope = encode_control_message(message).expect("control message encodes");
        let mut bytes = Vec::new();
        encode_envelope(&mut bytes, &envelope).expect("envelope encodes");
        bytes
    }

    fn decode(bytes: &[u8]) -> ControlMessage {
        let envelope = decode_envelope(bytes).expect("a well-formed envelope");
        match decode_control_message(&envelope).expect("a known control message") {
            DecodedControl::Message(message) => message,
            DecodedControl::Unknown { kind, .. } => {
                panic!("control kind {kind:#06x} is not one this build names")
            }
        }
    }

    fn control(bytes: Vec<u8>) -> V4Event {
        V4Event::Control {
            client: CLIENT,
            bytes,
        }
    }

    /// Control bytes from a named client, for tests that must not speak as the
    /// host's default one. A hardcoded single-client path answers `V4_CLIENT`
    /// or nobody, so these tests still see it.
    fn control_as(client: ClientId, message: &ControlMessage) -> V4Event {
        V4Event::Control {
            client,
            bytes: envelope(message),
        }
    }

    /// Every client-addressed output in `outputs` must name `client`.
    fn assert_addressed_to(outputs: &[V4Output], client: ClientId) {
        for output in outputs {
            let addressed = match output {
                V4Output::Control { client, .. }
                | V4Output::Video { client, .. }
                | V4Output::Audio { client, .. }
                | V4Output::Close { client, .. } => *client,
                V4Output::WindowIpc(_) | V4Output::Input(_) => continue,
            };
            assert_eq!(
                addressed, client,
                "an output outside the client it answers: {output:?}"
            );
        }
    }

    /// The one stream assignment an event addressed to `client`, decoded.
    ///
    /// The address is checked before the payload: a host that produced the
    /// right assignment for the wrong queue has not isolated anything.
    fn assigned_video(outputs: &[V4Output], client: ClientId) -> VideoStreamDescriptor {
        assert_addressed_to(outputs, client);
        let mut assigned = Vec::new();
        for output in outputs {
            if let V4Output::Control { bytes, .. } = output
                && let ControlMessage::StreamAssigned { descriptor, .. } = decode(bytes)
            {
                let StreamDescriptor::Video(video) = descriptor else {
                    panic!("a window subscription is assigned a video stream");
                };
                assigned.push(video);
            }
        }
        assert_eq!(assigned.len(), 1, "exactly one stream was assigned");
        assigned.remove(0)
    }

    fn captured(seq: u32) -> CapturedFrame {
        CapturedFrame {
            window: WINDOW,
            seq,
            width: 1920,
            height: 1080,
            sent_us: 1_000_000 + u64::from(seq),
            // Capture already encoded the picture; the payload is the slot's.
            bytes: Vec::new(),
        }
    }

    fn encoded(keyframe: bool) -> EncodedFrame {
        EncodedFrame {
            data: vec![b"packet zero".to_vec(), b"packet one".to_vec()],
            keyframe,
        }
    }

    /// A compositor disconnect clears only what the compositor published. Plan
    /// 2A's synthetic window is in the same catalog and was never the
    /// compositor's to close.
    #[test]
    fn a_compositor_disconnect_leaves_the_synthetic_window_advertised() {
        let (mut host, _seen) = host();
        host.handle(control(envelope(&hello())));
        host.handle(V4Event::Window(WindowIpc::Opened(WindowInfo {
            id: 7,
            title: "compositor window".to_owned(),
            app_id: None,
            role: WindowRole::Regular,
            width: 1280,
            height: 720,
            focused: false,
            fullscreen: false,
            primary: false,
            sources: CaptureSources::COMPOSITOR,
            has_overlays: false,
        })));
        assert_eq!(
            host.window_count(),
            2,
            "the synthetic window plus the catalog's"
        );

        let outputs = host.handle(V4Event::CompositorGone);

        assert_eq!(host.window_count(), 1);
        assert!(
            host.window(WINDOW).is_some(),
            "the layer window was not the compositor's to drop"
        );
        assert!(host.window(7).is_none());
        assert!(outputs.iter().any(|output| matches!(
            output,
            V4Output::Control { bytes, .. }
                if matches!(decode(bytes), ControlMessage::WindowClosed(7))
        )));
    }

    #[test]
    fn the_synthetic_window_is_advertised_after_hello() {
        let (mut host, _seen) = host();

        let outputs = host.handle(control(envelope(&hello())));

        let opened: Vec<WindowInfo> = outputs
            .iter()
            .filter_map(|output| match output {
                V4Output::Control { bytes, .. } => match decode(bytes) {
                    ControlMessage::WindowOpened(info) => Some(info),
                    _ => None,
                },
                V4Output::Video { .. } => None,
                V4Output::Audio { .. } => None,
                V4Output::WindowIpc(_) | V4Output::Input(_) => None,
                V4Output::Close { code, .. } => {
                    panic!("a handshake must not close the connection (code {code:#04x})")
                }
            })
            .collect();
        assert_eq!(opened.len(), 1, "one catalog entry for the one window");
        let info = &opened[0];
        assert_eq!(info.id, WINDOW);
        assert_eq!(info.width, 1920);
        assert_eq!(info.height, 1080);
        assert!(info.primary, "the only window is the primary candidate");
        assert_eq!(
            info.sources,
            CaptureSources::LAYER,
            "2A advertises the implicit-layer source it actually captures"
        );
        assert!(
            !info.sources.contains(CaptureSources::COMPOSITOR),
            "no compositor buffer exists in this slice"
        );
        assert!(
            outputs
                .iter()
                .all(|output| matches!(output, V4Output::Control { .. })),
            "a handshake produces control bytes only"
        );
    }

    #[test]
    fn subscribe_returns_one_stream_assigned_for_window_one() {
        let (mut host, _seen) = host();
        host.handle(control(envelope(&hello())));

        let outputs = host.handle(control(envelope(&subscribe())));

        assert_eq!(outputs.len(), 1, "a subscription is answered once");
        let V4Output::Control { client, bytes } = &outputs[0] else {
            panic!("a subscription must not produce media");
        };
        assert_eq!(*client, CLIENT);
        let ControlMessage::StreamAssigned {
            window,
            stream,
            descriptor,
        } = decode(bytes)
        else {
            panic!("a subscription is answered with a stream assignment");
        };
        assert_eq!(window, WINDOW);
        assert_ne!(stream, 0, "stream id zero names no stream");
        let StreamDescriptor::Video(video) = descriptor else {
            panic!("a window subscription is assigned a video stream");
        };
        assert_eq!(video.stream_id, stream);
        assert_eq!(video.window, WINDOW);
        assert_eq!(video.width, 1920);
        assert_eq!(video.height, 1080);
        assert_eq!(video.fps, 60, "the advertised window rate is the profile's");
        assert_eq!(video.codec_id, CODEC_ID_H264);
    }

    /// Two clients that subscribe to the same window hold two sessions and are
    /// assigned two distinct streams.
    ///
    /// Neither id is `V4_CLIENT`: a writer that still assumes one client would
    /// address the wrong queue or fold both subscriptions into one session, and
    /// asking as ids 2A never used is what makes that visible.
    #[test]
    fn two_clients_keep_separate_sessions_for_one_window() {
        const FIRST: ClientId = 3;
        const SECOND: ClientId = 29;
        assert_ne!(FIRST, V4_CLIENT);
        assert_ne!(SECOND, V4_CLIENT);

        let (mut host, _seen) = host();

        for client in [FIRST, SECOND] {
            let outputs = host.handle(control_as(client, &hello()));
            assert!(
                !outputs.is_empty(),
                "the handshake replays the catalogue to client {client}"
            );
            assert_addressed_to(&outputs, client);
        }

        let first_outputs = host.handle(control_as(FIRST, &subscribe()));
        let second_outputs = host.handle(control_as(SECOND, &subscribe()));

        assert_eq!(host.session_count(), 2, "one session per client per window");
        let first = assigned_video(&first_outputs, FIRST);
        let second = assigned_video(&second_outputs, SECOND);
        assert_ne!(first.stream_id, second.stream_id, "each stream is its own");
        assert_ne!(
            first.session_id, second.session_id,
            "each encode session is its own"
        );
        assert_eq!(first.window, WINDOW);
        assert_eq!(second.window, WINDOW);
        assert!(host.host.session(FIRST, WINDOW).is_some());
        assert!(host.host.session(SECOND, WINDOW).is_some());
    }

    /// A client leaving takes only its own session. The client that stays keeps
    /// its session and the compositor request that session owns: the request
    /// set is per window, not per host, and one departure is not a cancel.
    #[test]
    fn one_client_leaving_keeps_the_other_clients_request() {
        const LEAVING: ClientId = 5;
        const STAYING: ClientId = 17;
        assert_ne!(LEAVING, V4_CLIENT);

        let mut fixture = frame_host();
        open(&mut fixture, 1, 1920, 1080);
        for client in [LEAVING, STAYING] {
            fixture.host.handle(control_as(client, &hello()));
        }
        let leaving = fixture.host.handle(control_as(
            LEAVING,
            &ControlMessage::Subscribe {
                window: 1,
                profile: profile(),
            },
        ));
        assert!(
            leaving
                .iter()
                .any(|output| matches!(output, V4Output::WindowIpc(WindowIpc::BufferRequest(1)))),
            "the first session asks the compositor for the window"
        );
        fixture.host.handle(control_as(
            STAYING,
            &ControlMessage::Subscribe {
                window: 1,
                profile: profile(),
            },
        ));
        assert_eq!(fixture.host.session_count(), 2);

        let outputs = fixture.host.handle(V4Event::ClientGone(LEAVING));

        assert_eq!(
            fixture.host.session_count(),
            1,
            "only the departing session ended"
        );
        assert!(fixture.host.host.session(LEAVING, 1).is_none());
        assert!(
            fixture.host.host.session(STAYING, 1).is_some(),
            "the staying client's session is untouched"
        );
        assert_eq!(
            fixture.host.requested_windows(),
            vec![1],
            "the surviving session's request is still held"
        );
        assert!(
            outputs.is_empty(),
            "no request or cancel is owed while the window is still wanted: {outputs:?}"
        );

        // The surviving session still carries media, addressed to the client
        // that stayed.
        let frame = fixture.host.handle(composer_event(1, 2, 1920, 1080));
        let media: Vec<ClientId> = frame
            .iter()
            .filter_map(|output| match output {
                V4Output::Video { client, .. } => Some(*client),
                _ => None,
            })
            .collect();
        assert_eq!(media, vec![STAYING], "media follows the surviving session");
    }

    /// A refusal belongs to the client that asked. The client with a live
    /// session on another window is told nothing and keeps its session.
    #[test]
    fn a_refusal_is_addressed_only_to_the_requester() {
        const WATCHING: ClientId = 2;
        const REFUSED: ClientId = 31;
        assert_ne!(WATCHING, V4_CLIENT);
        assert_ne!(REFUSED, V4_CLIENT);

        let (mut host, _seen) = host();
        // A compositor window a 2A layer host cannot encode: the refusal is
        // CAPTURE_UNAVAILABLE, not UNKNOWN_WINDOW, so it exercises the
        // requester-addressed path rather than the catalogue lookup.
        host.handle(V4Event::Window(WindowIpc::Opened(catalog_window(
            7, 1280, 720,
        ))));
        host.handle(control_as(WATCHING, &hello()));
        host.handle(control_as(WATCHING, &subscribe()));
        assert_eq!(host.session_count(), 1);
        host.handle(control_as(REFUSED, &hello()));

        let outputs = host.handle(control_as(REFUSED, &subscribe_at(7, 1920, 1080)));

        assert_eq!(
            outputs.len(),
            1,
            "a refusal is one control message: {outputs:?}"
        );
        let V4Output::Control { client, bytes } = &outputs[0] else {
            panic!("a refusal is control traffic");
        };
        assert_eq!(*client, REFUSED, "the refusal names the client that asked");
        assert!(
            matches!(
                decode(bytes),
                ControlMessage::Error { code, .. } if code == errors::CAPTURE_UNAVAILABLE
            ),
            "the requester is told CAPTURE_UNAVAILABLE"
        );
        assert!(
            !outputs.iter().any(|output| matches!(
                output,
                V4Output::Control { client, .. } if *client == WATCHING
            )),
            "the watching client never sees another client's refusal"
        );
        assert_eq!(
            host.session_count(),
            1,
            "the refused subscription created nothing"
        );
        assert!(host.host.session(WATCHING, WINDOW).is_some());
        assert!(host.host.session(REFUSED, 7).is_none());
    }

    /// A profile is per client, not per window: two clients on one window
    /// negotiate different pictures, and each assignment describes the size its
    /// own client asked for.
    #[test]
    fn two_clients_can_stream_windows_of_different_sizes() {
        const SMALL: ClientId = 4;
        const LARGE: ClientId = 23;
        assert_ne!(SMALL, V4_CLIENT);
        assert_ne!(LARGE, V4_CLIENT);

        let mut fixture = frame_host();
        open(&mut fixture, 1, 1920, 1080);

        fixture.host.handle(control_as(SMALL, &hello_at(1280, 720)));
        let small_outputs = fixture
            .host
            .handle(control_as(SMALL, &subscribe_at(1, 1280, 720)));
        fixture
            .host
            .handle(control_as(LARGE, &hello_at(1920, 1080)));
        let large_outputs = fixture
            .host
            .handle(control_as(LARGE, &subscribe_at(1, 1920, 1080)));

        assert_eq!(fixture.host.session_count(), 2);
        let small = assigned_video(&small_outputs, SMALL);
        let large = assigned_video(&large_outputs, LARGE);
        assert_eq!(
            (small.width, small.height),
            (1280, 720),
            "the small client's assignment keeps its own size"
        );
        assert_eq!(
            (large.width, large.height),
            (1920, 1080),
            "the large client's assignment keeps its own size"
        );
        assert_ne!(
            small.stream_id, large.stream_id,
            "different profiles are different streams"
        );
        assert!(
            fixture
                .host
                .host
                .session(SMALL, 1)
                .is_some_and(|session| session.profile.width == 1280),
            "the small client's session keeps the small profile"
        );
        assert!(
            fixture
                .host
                .host
                .session(LARGE, 1)
                .is_some_and(|session| session.profile.width == 1920),
            "the large client's session keeps the large profile"
        );
    }

    #[test]
    fn an_unknown_control_kind_is_ignored() {
        let (mut host, _seen) = host();
        // 0x01FE is inside the control-message block and is not a message this
        // build defines. An empty body is a valid TLV list, so only the kind is
        // unknown.
        let mut bytes = Vec::new();
        encode_envelope(
            &mut bytes,
            &Envelope {
                kind: 0x01FE,
                flags: 0,
                body: Vec::new(),
            },
        )
        .expect("an unknown kind still encodes");

        let outputs = host.handle(control(bytes));

        assert!(
            outputs.is_empty(),
            "an unknown control kind changes nothing and answers nothing"
        );
        // The host is still usable: an unknown message did not poison the
        // connection or its state.
        let outputs = host.handle(control(envelope(&hello())));
        assert!(
            outputs.iter().any(|output| matches!(
                output,
                V4Output::Control { bytes, .. }
                    if matches!(decode(bytes), ControlMessage::WindowOpened(_))
            )),
            "the handshake after an unknown message still answers"
        );
    }

    #[test]
    fn a_video_output_is_a_media_datagram_not_a_control_envelope() {
        let (mut host, _seen) = host();
        host.handle(control(envelope(&hello())));
        let assigned = host.handle(control(envelope(&subscribe())));
        let stream = assigned
            .iter()
            .find_map(|output| match output {
                V4Output::Control { bytes, .. } => match decode(bytes) {
                    ControlMessage::StreamAssigned { stream, .. } => Some(stream),
                    _ => None,
                },
                V4Output::Video { .. } => None,
                V4Output::Audio { .. } => None,
                V4Output::WindowIpc(_) | V4Output::Input(_) => None,
                V4Output::Close { code, .. } => {
                    panic!("a subscription must not close the connection (code {code:#04x})")
                }
            })
            .expect("the subscription was assigned a stream");
        let frame = encoded(true);

        let outputs = host.handle(V4Event::Frame {
            captured: captured(SEQ),
            encoded: frame.clone(),
            codec_id: CODEC_ID_H264,
        });

        assert_eq!(
            outputs.len(),
            frame.data.len(),
            "one datagram per encoded packet"
        );
        for (output, expected) in outputs.iter().zip(&frame.data) {
            let V4Output::Video { client, datagram } = output else {
                panic!("an encoded frame travels as media, never as control");
            };
            assert_eq!(*client, CLIENT);
            let parsed = decode_media_datagram(datagram).expect("the bytes are a media datagram");
            assert_eq!(parsed.header.kind, MediaKind::Video);
            assert_eq!(
                parsed.header.stream_id, stream,
                "the datagram names the stream the client was assigned"
            );
            assert_eq!(parsed.header.frame_seq, 0);
            assert_eq!(
                parsed.header.sent_us,
                captured(SEQ).sent_us,
                "the capture timestamp is carried, not invented"
            );
            assert!(parsed.header.is_keyframe());
            assert_eq!(
                parsed.payload, expected,
                "the datagram carries the encoded bytes, not a control body"
            );
        }
    }

    /// A frame encoded with a codec the host did not pin is dropped before the
    /// slot is touched. `nescapture` defaults to AV1; an H.264 host must never
    /// publish those bytes under its H.264 session.
    #[test]
    fn a_frame_with_the_wrong_codec_produces_no_output() {
        let (mut host, _seen) = host();
        host.handle(control(envelope(&hello())));
        host.handle(control(envelope(&subscribe())));

        let wrong = host.handle(V4Event::Frame {
            captured: captured(SEQ),
            encoded: encoded(true),
            codec_id: CODEC_ID_H265,
        });
        assert!(
            wrong.is_empty(),
            "a frame from a different codec is not published or sent"
        );

        // The slot was not poisoned: a matching frame for the same sequence
        // still produces the session's packets.
        let right = host.handle(V4Event::Frame {
            captured: captured(SEQ),
            encoded: encoded(true),
            codec_id: CODEC_ID_H264,
        });
        assert_eq!(
            right.len(),
            encoded(true).data.len(),
            "the next matching frame still reaches the client"
        );
    }

    /// A frame for a window the catalog does not hold is dropped, not published
    /// into the one slot the host owns.
    #[test]
    fn a_frame_for_an_unadvertised_window_produces_no_output() {
        let (mut host, _seen) = host();
        host.handle(control(envelope(&hello())));
        host.handle(control(envelope(&subscribe())));

        let mut other = captured(SEQ);
        other.window = WINDOW + 1;
        let outputs = host.handle(V4Event::Frame {
            captured: other,
            encoded: encoded(true),
            codec_id: CODEC_ID_H264,
        });

        assert!(
            outputs.is_empty(),
            "a frame for a window the host does not advertise emits nothing"
        );
    }

    /// The catalog promise includes the picture size. A layer that reconfigures
    /// to 720p must not be sent as the advertised 1080p window: the client would
    /// scale a picture the host said it need not scale.
    #[test]
    fn a_720p_frame_for_a_1080p_window_produces_no_output() {
        let (mut host, _seen) = host();
        host.handle(control(envelope(&hello())));
        host.handle(control(envelope(&subscribe())));

        let mut smaller = captured(SEQ);
        smaller.width = 1280;
        smaller.height = 720;
        let outputs = host.handle(V4Event::Frame {
            captured: smaller,
            encoded: encoded(true),
            codec_id: CODEC_ID_H264,
        });

        assert!(
            outputs.is_empty(),
            "a 720p frame is not published or packetised as the 1080p window"
        );

        // The slot was left alone: the next matching frame still arrives.
        let matching = host.handle(V4Event::Frame {
            captured: captured(SEQ + 1),
            encoded: encoded(true),
            codec_id: CODEC_ID_H264,
        });
        assert_eq!(
            matching.len(),
            encoded(true).data.len(),
            "a size mismatch does not poison the slot"
        );
    }

    /// A control frame that is not an envelope leaves the stream's contents
    /// unknowable; the host closes that connection with a non-zero code. The
    /// host itself is untouched, so a later valid handshake is still answered.
    #[test]
    fn an_unreadable_envelope_closes_the_connection_and_hello_is_still_answered() {
        let (mut host, _seen) = host();

        let outputs = host.handle(control(vec![0x01, 0x02, 0x00]));
        assert_eq!(outputs.len(), 1, "one decision: close this connection");
        let V4Output::Close { code, .. } = &outputs[0] else {
            panic!("an unreadable envelope must close the connection, not be ignored");
        };
        assert_ne!(*code, 0, "the close code must be non-zero to be a refusal");
        assert_eq!(*code, CLOSE_UNREADABLE_CONTROL);

        let outputs = host.handle(control(envelope(&hello())));
        assert!(
            outputs.iter().any(|output| matches!(
                output,
                V4Output::Control { bytes, .. }
                    if matches!(decode(bytes), ControlMessage::WindowOpened(_))
            )),
            "the host still answers a valid handshake"
        );
    }

    /// The close a connection task writes is the one addressed to *it*. Task
    /// 1's review found this untested: `on_control` emitted a close whose
    /// client id could have been the constant instead of the event's sender,
    /// and a single-client host would not have noticed. A distinct id makes a
    /// swapped address impossible to miss.
    #[test]
    fn an_unreadable_envelope_closes_only_the_client_that_sent_it() {
        let (mut host, _seen) = host();
        let sender: ClientId = 42;

        let outputs = host.handle(V4Event::Control {
            client: sender,
            bytes: vec![0x01, 0x02, 0x00],
        });

        assert_eq!(outputs.len(), 1, "one decision: close that one connection");
        let V4Output::Close { client, code, .. } = &outputs[0] else {
            panic!("an unreadable envelope must close the sender's connection");
        };
        assert_eq!(*client, sender, "the close carries the event's client id");
        assert_ne!(*code, 0, "the close code must be non-zero to be a refusal");

        // The host is not poisoned: another client is still served, and the
        // catalog replay is addressed to it.
        let outputs = host.handle(V4Event::Control {
            client: sender + 1,
            bytes: envelope(&hello()),
        });
        assert!(
            outputs.iter().any(|output| matches!(
                output,
                V4Output::Control { client, .. } if *client == sender + 1
            )),
            "a later client is still answered"
        );
        assert!(
            !outputs
                .iter()
                .any(|output| matches!(output, V4Output::Close { .. })),
            "one client's unreadable frame does not close another"
        );
    }

    /// A correctly framed request whose body does not decode must not be
    /// dropped: a client waiting for `StreamAssigned` would hang forever. The
    /// host answers with a typed `Error` naming the kind.
    #[test]
    fn a_malformed_control_request_is_answered_with_a_typed_error() {
        use nesprotocol::v4::control::KIND_SUBSCRIBE;

        let (mut host, _seen) = host();
        host.handle(control(envelope(&hello())));

        // The envelope is well formed and asks for an answer, but its body is
        // missing the fields a Subscribe needs: a known kind this build cannot
        // read. (An unknown-only TLV list passes the envelope's own validation,
        // which is exactly the case a client can produce with a newer schema.)
        let mut body = Vec::new();
        nesprotocol::v4::wire::put_tlv(&mut body, 0x7F01, &[0]);
        let mut bytes = Vec::new();
        encode_envelope(
            &mut bytes,
            &Envelope {
                kind: KIND_SUBSCRIBE,
                flags: FLAG_REQUEST,
                body,
            },
        )
        .expect("an envelope with a valid TLV list still encodes");

        let outputs = host.handle(control(bytes));

        assert_eq!(outputs.len(), 1, "one typed refusal and no media");
        let V4Output::Control { bytes, .. } = &outputs[0] else {
            panic!("a malformed request is answered on the control stream");
        };
        match decode(bytes) {
            ControlMessage::Error { code, message } => {
                assert_eq!(
                    code,
                    errors::MALFORMED_MESSAGE,
                    "the refusal uses the stable malformed-message code"
                );
                assert!(
                    message.contains("0105"),
                    "the refusal names the kind the client sent: {message}"
                );
            }
            other => panic!("expected a typed error, got {other:?}"),
        }

        // The session was not poisoned: the client can retry correctly.
        let outputs = host.handle(control(envelope(&subscribe())));
        assert!(
            outputs.iter().any(|output| matches!(
                output,
                V4Output::Control { bytes, .. }
                    if matches!(decode(bytes), ControlMessage::StreamAssigned { .. })
            )),
            "a valid subscription after the refusal still assigns a stream"
        );
    }

    /// The host side for real: one iroh connection, one control stream, one
    /// media datagram. This is the test that proves the framing the client will
    /// use in the next task.
    #[tokio::test]
    async fn one_client_handshakes_and_receives_a_frame_over_iroh() {
        use iroh::endpoint::{RelayMode, presets};

        let server_endpoint = iroh::Endpoint::builder(presets::Minimal)
            .alpns(vec![ALPN_V4.to_vec()])
            .relay_mode(RelayMode::Disabled)
            .bind()
            .await
            .expect("server endpoint");
        let client_endpoint = iroh::Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .bind()
            .await
            .expect("client endpoint");

        let (commands, seen) = RecordingCommands::new();
        let factory = PreEncodedFactory::new(WINDOW, CODEC_ID_H264, capture_format(), commands);
        let (events, events_rx) = mpsc::channel(8);
        let host = V4Host::new(factory, config());
        // `HostSession` holds a boxed encoder factory, which is deliberately not
        // `Send`: encoders may borrow thread-local GPU state. The server and the
        // test client therefore share one task through `join!` rather than a
        // spawned task.
        let server_addr = server_endpoint.addr();
        // `run` now serves clients forever, so the test owns the shutdown: a
        // clone of the endpoint can close it once the client work is done.
        let closer = server_endpoint.clone();
        let server = V4Server::new(server_endpoint, host, events_rx);

        let client = async {
            let timeout = Duration::from_secs(10);
            let connection =
                tokio::time::timeout(timeout, client_endpoint.connect(server_addr, ALPN_V4))
                    .await
                    .expect("the client connects")
                    .expect("a v4 connection");
            let (mut send, mut recv) = tokio::time::timeout(timeout, connection.open_bi())
                .await
                .expect("the client opens its control stream")
                .expect("a control stream");

            // Hello → the synthetic catalog.
            write_control(&mut send, &envelope(&hello()))
                .await
                .expect("hello is written");
            let bytes = tokio::time::timeout(timeout, read_control(&mut recv))
                .await
                .expect("the catalog replay arrives")
                .expect("one envelope");
            match decode(&bytes) {
                ControlMessage::WindowOpened(info) => {
                    assert_eq!(info.id, WINDOW);
                    assert_eq!(info.width, 1920);
                }
                other => panic!("expected a catalog replay, got {other:?}"),
            }
            assert!(
                !contains(&bytes, &encoded(true).data[0]),
                "a control frame carries no media payload"
            );

            // Subscribe → one stream assignment.
            write_control(&mut send, &envelope(&subscribe()))
                .await
                .expect("subscribe is written");
            let bytes = tokio::time::timeout(timeout, read_control(&mut recv))
                .await
                .expect("the assignment arrives")
                .expect("one envelope");
            let ControlMessage::StreamAssigned { stream, .. } = decode(&bytes) else {
                panic!("expected a stream assignment");
            };

            // One capture event → one datagram per packet on the media path.
            let frame = encoded(true);
            events
                .send(V4Event::Frame {
                    captured: captured(SEQ),
                    encoded: frame.clone(),
                    codec_id: CODEC_ID_H264,
                })
                .await
                .expect("the host event loop is alive");
            let mut datagrams = Vec::new();
            for _ in 0..frame.data.len() {
                let datagram = tokio::time::timeout(timeout, connection.read_datagram())
                    .await
                    .expect("a media datagram arrives")
                    .expect("a datagram");
                datagrams.push(datagram);
            }
            datagrams.sort_by_key(|datagram| {
                decode_media_datagram(datagram)
                    .expect("media bytes")
                    .header
                    .packet_index
            });
            for (datagram, expected) in datagrams.iter().zip(&frame.data) {
                let parsed = decode_media_datagram(datagram).expect("media bytes");
                assert_eq!(parsed.header.stream_id, stream);
                assert_eq!(parsed.header.sent_us, captured(SEQ).sent_us);
                assert_eq!(parsed.payload, expected);
            }

            // A bitrate request reaches the layer's command sink and nothing
            // else.
            let update = ControlMessage::BitrateUpdate {
                window: WINDOW,
                bitrate_kbps: 2_500,
            };
            write_control(&mut send, &envelope(&update))
                .await
                .expect("the bitrate request is written");
            let mut reached = false;
            for _ in 0..100 {
                if seen
                    .lock()
                    .expect("unpoisoned")
                    .contains(&Command::Bitrate(2_500))
                {
                    reached = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert!(reached, "the bitrate change reached the command sink");

            connection.close(0u32.into(), b"done");
            // Let the host reap the closed connection and return to `accept`
            // before stopping it, so this test exercises the session end rather
            // than an endpoint closed mid-session.
            tokio::time::sleep(Duration::from_millis(150)).await;
            closer.close().await;
        };

        let (server_result, ()) = tokio::join!(server.run(), client);
        server_result.expect("the server serves one connection cleanly");
    }

    /// Clearing the control stream's send half is enough to end the session.
    /// Before this was handled, the `Some(bytes)` select pattern silently
    /// disabled the control branch and the server would keep "serving" a client
    /// that could no longer send anything.
    #[tokio::test]
    async fn a_closed_control_stream_ends_the_session() {
        use iroh::endpoint::{RelayMode, presets};

        let server_endpoint = iroh::Endpoint::builder(presets::Minimal)
            .alpns(vec![ALPN_V4.to_vec()])
            .relay_mode(RelayMode::Disabled)
            .bind()
            .await
            .expect("server endpoint");
        let client_endpoint = iroh::Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .bind()
            .await
            .expect("client endpoint");

        let (commands, _seen) = RecordingCommands::new();
        let factory = PreEncodedFactory::new(WINDOW, CODEC_ID_H264, capture_format(), commands);
        // Held for the whole test: a closed event channel is a separate reason
        // for the server to end, and this test must exercise control EOF only.
        let (_events, events_rx) = mpsc::channel(8);
        let host = V4Host::new(factory, config());
        let server_addr = server_endpoint.addr();
        let closer = server_endpoint.clone();
        let server = V4Server::new(server_endpoint, host, events_rx);

        let client = async {
            let timeout = Duration::from_secs(10);
            let connection =
                tokio::time::timeout(timeout, client_endpoint.connect(server_addr, ALPN_V4))
                    .await
                    .expect("the client connects")
                    .expect("a v4 connection");
            let (mut send, mut recv) = tokio::time::timeout(timeout, connection.open_bi())
                .await
                .expect("the client opens its control stream")
                .expect("a control stream");

            write_control(&mut send, &envelope(&hello()))
                .await
                .expect("hello is written");
            let bytes = tokio::time::timeout(timeout, read_control(&mut recv))
                .await
                .expect("the catalog replay arrives")
                .expect("one envelope");
            assert!(matches!(decode(&bytes), ControlMessage::WindowOpened(_)));

            send.finish().expect("close the control stream's send half");
            // The server must close this connection once its control half
            // reaches EOF. Observing that close is the assertion: `run` no
            // longer returns when one session ends, it returns to `accept`.
            tokio::time::timeout(timeout, connection.closed())
                .await
                .expect("the server ends the session when control EOF arrives");
            closer.close().await;
            connection
        };

        let (server_result, connection) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(server.run(), client)
        })
        .await
        .expect("the server ends the session when control EOF arrives");
        drop(connection);
        server_result.expect("the server ends the session instead of hanging");
    }

    /// Dial, say `Hello` and read the catalog.
    ///
    /// `None` when the host closed the connection before answering — a busy
    /// host refuses a dial it cannot serve — so the caller can retry a
    /// reconnect the way a real client would.
    async fn try_hello(
        endpoint: &iroh::Endpoint,
        addr: &iroh::EndpointAddr,
    ) -> Option<(Connection, SendStream, RecvStream)> {
        let timeout = Duration::from_secs(5);
        let connection = tokio::time::timeout(timeout, endpoint.connect(addr.clone(), ALPN_V4))
            .await
            .ok()?
            .ok()?;
        let (mut send, mut recv) = tokio::time::timeout(timeout, connection.open_bi())
            .await
            .ok()?
            .ok()?;
        write_control(&mut send, &envelope(&hello())).await.ok()?;
        let bytes = tokio::time::timeout(timeout, read_control(&mut recv))
            .await
            .ok()?
            .ok()?;
        assert!(
            matches!(decode(&bytes), ControlMessage::WindowOpened(_)),
            "the host answered the hello with its catalog"
        );
        Some((connection, send, recv))
    }

    /// Retry [`try_hello`] until the host is free, then hand back the streams.
    ///
    /// A reconnect is not instantaneous: the host may still be tearing down the
    /// previous session when the new dial arrives. Retrying is what a client
    /// does; what this must prove is that the host serves it without a restart.
    async fn reconnect(
        endpoint: &iroh::Endpoint,
        addr: &iroh::EndpointAddr,
    ) -> (Connection, SendStream, RecvStream) {
        for _ in 0..40 {
            if let Some(streams) = try_hello(endpoint, addr).await {
                return streams;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the host did not serve a reconnect");
    }

    /// The host survives everything that is not a valid client: a handshake for
    /// an ALPN it does not offer, a handshake for another offered ALPN, and a
    /// disconnect. Then it serves a reconnect, on the same running `run`.
    #[tokio::test]
    async fn a_failed_handshake_does_not_end_the_host_and_a_reconnect_is_served() {
        use iroh::endpoint::{ConnectionError, RelayMode, presets};

        const OTHER_ALPN: &[u8] = b"/nestri/not-v4/1";
        let server_endpoint = iroh::Endpoint::builder(presets::Minimal)
            .alpns(vec![ALPN_V4.to_vec(), OTHER_ALPN.to_vec()])
            .relay_mode(RelayMode::Disabled)
            .bind()
            .await
            .expect("server endpoint");
        let addr = server_endpoint.addr();
        let closer = server_endpoint.clone();

        let (commands, _seen) = RecordingCommands::new();
        let factory = PreEncodedFactory::new(WINDOW, CODEC_ID_H264, capture_format(), commands);
        // Held so a closed event channel cannot be the reason the host stops.
        let (_events, events_rx) = mpsc::channel(8);
        let server = V4Server::new(server_endpoint, V4Host::new(factory, config()), events_rx);

        let client = async {
            let timeout = Duration::from_secs(10);
            let peer = iroh::Endpoint::builder(presets::Minimal)
                .relay_mode(RelayMode::Disabled)
                .bind()
                .await
                .expect("client endpoint");

            // 1. A dial for an ALPN the endpoint does not offer fails the
            //    handshake itself. Depending on which side observes it first it
            //    is a connect error or a closed connection; either way the host
            //    must keep accepting.
            match tokio::time::timeout(timeout, peer.connect(addr.clone(), b"/nestri/absent/1"))
                .await
            {
                Ok(Ok(connection)) => {
                    let _ = tokio::time::timeout(timeout, connection.closed()).await;
                }
                Ok(Err(_)) => {}
                Err(_) => panic!("a handshake for an unoffered ALPN must fail, not hang"),
            }

            // 2. A handshake that succeeds on another offered ALPN is closed by
            //    the host's accept loop, and the host keeps serving v4.
            let other = tokio::time::timeout(timeout, peer.connect(addr.clone(), OTHER_ALPN))
                .await
                .expect("the other ALPN dials")
                .expect("the endpoint offers that ALPN");
            let reason = tokio::time::timeout(timeout, other.closed())
                .await
                .expect("the host refuses a connection on another ALPN");
            assert!(
                matches!(reason, ConnectionError::ApplicationClosed(_)),
                "a non-v4 peer is closed with an application code, got {reason:?}"
            );

            // 3. The host is still serving v4.
            let (first, _send, _recv) = try_hello(&peer, &addr)
                .await
                .expect("the host serves v4 after a failed handshake");

            // 4. A reconnect after that client leaves is served by the same
            //    running host: no restart, no capture task to respawn.
            first.close(0u32.into(), b"first done");
            let (second, _send, _recv) = reconnect(&peer, &addr).await;
            second.close(0u32.into(), b"second done");

            closer.close().await;
            peer.close().await;
        };

        let (server_result, ()) = tokio::time::timeout(Duration::from_secs(30), async {
            tokio::join!(server.run(), client)
        })
        .await
        .expect("the host served a reconnect without ending");
        server_result.expect("the host ends only when its endpoint closes");
    }

    /// A second client is served, not refused: one owner task, one connection
    /// task per peer. Plan 2A closed the second dial with `CLOSE_BUSY`; that
    /// refusal is gone, and neither client's control stream disturbs the other.
    #[tokio::test]
    async fn a_second_client_is_served_while_the_first_is_active() {
        use iroh::endpoint::{RelayMode, presets};

        let server_endpoint = iroh::Endpoint::builder(presets::Minimal)
            .alpns(vec![ALPN_V4.to_vec()])
            .relay_mode(RelayMode::Disabled)
            .bind()
            .await
            .expect("server endpoint");
        let addr = server_endpoint.addr();
        let closer = server_endpoint.clone();

        let (commands, _seen) = RecordingCommands::new();
        let factory = PreEncodedFactory::new(WINDOW, CODEC_ID_H264, capture_format(), commands);
        // Held for the whole test: a closed event channel is its own reason for
        // the host to end, and this test must exercise two live clients.
        let (_events, events_rx) = mpsc::channel(8);
        let server = V4Server::new(server_endpoint, V4Host::new(factory, config()), events_rx);

        let client = async {
            let timeout = Duration::from_secs(10);
            let peer = iroh::Endpoint::builder(presets::Minimal)
                .relay_mode(RelayMode::Disabled)
                .bind()
                .await
                .expect("client endpoint");

            let (first, mut first_send, mut first_recv) = try_hello(&peer, &addr)
                .await
                .expect("the first client is served");

            // The second dial is answered, not closed.
            let (second, mut second_send, mut second_recv) = try_hello(&peer, &addr)
                .await
                .expect("the second client is served while the first is active");

            // Neither control stream is a casualty of the other: each can
            // subscribe and read the assignment its own connection gets.
            let streams = [
                (&mut first_send, &mut first_recv),
                (&mut second_send, &mut second_recv),
            ];
            for (send, recv) in streams {
                write_control(send, &envelope(&subscribe()))
                    .await
                    .expect("the subscribe is written");
                let bytes = tokio::time::timeout(timeout, read_control(recv))
                    .await
                    .expect("the assignment arrives")
                    .expect("one envelope");
                assert!(
                    matches!(decode(&bytes), ControlMessage::StreamAssigned { .. }),
                    "both clients keep their own control stream"
                );
            }

            first.close(0u32.into(), b"first done");
            second.close(0u32.into(), b"second done");
            closer.close().await;
            peer.close().await;
        };

        let (server_result, ()) = tokio::time::timeout(Duration::from_secs(30), async {
            tokio::join!(server.run(), client)
        })
        .await
        .expect("the host serves two clients at once");
        server_result.expect("the host ends only when its endpoint closes");
    }

    /// The host that imports and the factory that encodes share one store: a
    /// frame published by the host is the frame the encoders read. A layer host
    /// imports nothing and has no store.
    #[test]
    fn the_host_and_its_factory_share_one_frame_store() {
        struct NoFrames;

        impl FrameImporter<ImportedWindow> for NoFrames {
            fn import(
                &self,
                _frame: &BufferFrame,
                _fds: &[OwnedFd],
            ) -> Result<Arc<ImportedWindow>, ImportError> {
                // This test never imports: it checks the store the host and
                // factory share, not the frame path.
                Err(ImportError::NoPlanes)
            }
        }

        let store: Arc<CompositorFrameStore> = Arc::new(CompositorFrameStore::new());
        let (commands, _seen) = RecordingCommands::new();
        let factory = PreEncodedFactory::new(WINDOW, CODEC_ID_H264, capture_format(), commands);
        let catalog = V4Host::new_with_catalog(
            factory,
            Arc::clone(&store),
            Box::new(NoFrames),
            Arc::new(SourceMap::new()),
            config(),
        );

        let shared = catalog
            .frame_store()
            .expect("a catalog host imports compositor frames");
        assert!(
            Arc::ptr_eq(shared, &store),
            "the host imports into the store its encoders read"
        );
        assert_eq!(
            catalog.window_count(),
            0,
            "a catalog host starts with no catalog and no synthetic window"
        );

        let (layer, _seen) = host();
        assert!(
            layer.frame_store().is_none(),
            "a layer host's frames are already encoded; it imports nothing"
        );
    }

    // ── The compositor frame path ────────────────────────────────────────────
    //
    // A catalog host imports a committed buffer, publishes it into the store
    // its encoders read, hands the capture to the session layer, and only then
    // acknowledges the buffer. These tests run that path with a stand-in
    // imported frame and encoder: the GPU is Task 6/7's seam, and the ordering
    // is this module's.

    use std::os::fd::OwnedFd;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use nesprotocol::v4::window_ipc::{BufferFrame, BufferPlane};
    use nessession::{EncoderFactory, FrameEncoder};
    use pf_ash::vk;

    use crate::v4::compositor_import::{ImportError, ImportedWindow, drm_format};
    use crate::v4::frame_store::StoredFrame;

    /// One imported frame without a GPU behind it.
    struct TestImage {
        window: WindowId,
        seq: u32,
        width: u32,
        height: u32,
        /// Cleared when the image is freed, so a test can see the store
        /// release a closed window's frame.
        alive: Arc<AtomicBool>,
    }

    impl Drop for TestImage {
        fn drop(&mut self) {
            self.alive.store(false, Ordering::SeqCst);
        }
    }

    impl StoredFrame for TestImage {
        fn window(&self) -> WindowId {
            self.window
        }

        fn seq(&self) -> u32 {
            self.seq
        }

        fn width(&self) -> u32 {
            self.width
        }

        fn height(&self) -> u32 {
            self.height
        }

        fn format(&self) -> vk::Format {
            vk::Format::B8G8R8A8_UNORM
        }
    }

    #[derive(Default)]
    struct ImportState {
        fail: AtomicBool,
        imports: AtomicUsize,
        descriptors: AtomicUsize,
        last_alive: Mutex<Option<Arc<AtomicBool>>>,
    }

    /// Stands in for `import_window_frame`: records the call and hands back a
    /// frame the store can hold.
    #[derive(Clone, Default)]
    struct TestImporter {
        state: Arc<ImportState>,
    }

    impl FrameImporter<TestImage> for TestImporter {
        fn import(
            &self,
            frame: &BufferFrame,
            fds: &[OwnedFd],
        ) -> Result<Arc<TestImage>, ImportError> {
            self.state.imports.fetch_add(1, Ordering::SeqCst);
            self.state.descriptors.store(fds.len(), Ordering::SeqCst);
            if self.state.fail.load(Ordering::SeqCst) {
                return Err(ImportError::UnknownFourcc {
                    fourcc: frame.fourcc,
                });
            }
            let alive = Arc::new(AtomicBool::new(true));
            *self.state.last_alive.lock().expect("unpoisoned") = Some(Arc::clone(&alive));
            Ok(Arc::new(TestImage {
                window: frame.window,
                seq: frame.seq,
                width: frame.width,
                height: frame.height,
                alive,
            }))
        }
    }

    /// A frame the store holds for an in-flight encode. The host releases its
    /// own handle when a synchronous encode finishes, so a test that checks
    /// close, source-switch or restart release inserts this stand-in.
    fn held_frame(window: WindowId, seq: u32) -> Arc<TestImage> {
        Arc::new(TestImage {
            window,
            seq,
            width: 1920,
            height: 1080,
            alive: Arc::new(AtomicBool::new(true)),
        })
    }

    /// An encoder that encodes exactly the frames its store holds, so a media
    /// output proves the host inserted the frame before the session looked.
    struct StoreEncoder {
        store: Arc<CompositorFrameStore<TestImage>>,
        window: WindowId,
        encodes: Arc<AtomicUsize>,
    }

    impl FrameEncoder for StoreEncoder {
        fn encode(&mut self, frame: &CapturedFrame) -> Result<Vec<EncodedFrame>, EncodeError> {
            if frame.window != self.window
                || self.store.get_matching(frame.window, frame.seq).is_none()
            {
                return Ok(Vec::new());
            }
            self.encodes.fetch_add(1, Ordering::SeqCst);
            Ok(vec![EncodedFrame {
                data: vec![vec![0x11, 0x22, 0x33]],
                keyframe: true,
            }])
        }

        fn set_bitrate_kbps(&mut self, _kbps: u32) -> Result<(), EncodeError> {
            Ok(())
        }
    }

    struct StoreFactory {
        store: Arc<CompositorFrameStore<TestImage>>,
        encodes: Arc<AtomicUsize>,
    }

    impl EncoderFactory for StoreFactory {
        /// The encoder reads the same store the worker dispatch holds, so the
        /// async fixtures may run it on a worker.
        fn wants_worker(&self, _window: WindowId) -> bool {
            true
        }

        fn create(
            &mut self,
            _profile: &ClientProfile,
            window: WindowId,
        ) -> Result<Box<dyn FrameEncoder>, EncodeError> {
            Ok(Box::new(StoreEncoder {
                store: Arc::clone(&self.store),
                window,
                encodes: Arc::clone(&self.encodes),
            }))
        }

        /// This fake host has one window per test and a binding is enough to
        /// make it a layer source: the catalog tests are about the host's
        /// bookkeeping, not about which factory branch encodes the bytes.
        fn register_layer(
            &mut self,
            _window: WindowId,
            _codec_id: u16,
            _format: CaptureFormat,
        ) -> bool {
            true
        }

        fn layer_registered(&self, _window: WindowId) -> bool {
            true
        }
    }

    struct FrameFixture {
        host: V4Host<TestImage>,
        store: Arc<CompositorFrameStore<TestImage>>,
        importer: TestImporter,
        encodes: Arc<AtomicUsize>,
        /// The stub workers, when this fixture runs the async encode path.
        workers: Option<StubWorkers>,
    }

    fn frame_host() -> FrameFixture {
        let store: Arc<CompositorFrameStore<TestImage>> = Arc::new(CompositorFrameStore::new());
        let importer = TestImporter::default();
        let encodes = Arc::new(AtomicUsize::new(0));
        let factory = StoreFactory {
            store: Arc::clone(&store),
            encodes: Arc::clone(&encodes),
        };
        let host = V4Host::new_with_catalog(
            factory,
            Arc::clone(&store),
            Box::new(importer.clone()),
            Arc::new(SourceMap::new()),
            V4HostConfig {
                // Unused by a catalog host: its windows come from the
                // compositor, not from this record.
                window: 0,
                width: 0,
                height: 0,
                fps: 0,
                codec_id: CODEC_ID_H264,
            },
        );
        FrameFixture {
            host,
            store,
            importer,
            encodes,
            workers: None,
        }
    }

    /// The same host, but every session it creates hands its frames to a stub
    /// worker whose completions the test drives.
    fn async_frame_host() -> FrameFixture {
        let mut fixture = frame_host();
        let workers = StubWorkers::default();
        fixture.host.enable_async_encode(workers.clone());
        fixture.workers = Some(workers);
        fixture
    }

    fn catalog_window(id: WindowId, width: u32, height: u32) -> WindowInfo {
        WindowInfo {
            id,
            title: format!("window {id}"),
            app_id: None,
            role: WindowRole::Regular,
            width,
            height,
            focused: false,
            fullscreen: false,
            primary: false,
            sources: CaptureSources::COMPOSITOR,
            has_overlays: false,
        }
    }

    fn open(fixture: &mut FrameFixture, id: WindowId, width: u32, height: u32) {
        fixture
            .host
            .handle(V4Event::Window(WindowIpc::Opened(catalog_window(
                id, width, height,
            ))));
    }

    /// A handshaken client subscribed to `id`.
    fn subscribe_client(fixture: &mut FrameFixture, id: WindowId) {
        fixture.host.handle(control(envelope(&hello())));
        let outputs = fixture
            .host
            .handle(control(envelope(&ControlMessage::Subscribe {
                window: id,
                profile: profile(),
            })));
        assert!(
            outputs.iter().any(|output| matches!(
                output,
                V4Output::Control { bytes, .. }
                    if matches!(decode(bytes), ControlMessage::StreamAssigned { window: assigned, .. } if assigned == id)
            )),
            "the subscription was assigned a stream"
        );
    }

    fn buffer(window: WindowId, seq: u32, width: u32, height: u32) -> BufferFrame {
        BufferFrame {
            window,
            seq,
            width,
            height,
            fourcc: drm_format::ARGB8888,
            modifier: 0,
            planes: vec![BufferPlane {
                offset: 0,
                stride: width * 4,
            }],
        }
    }

    fn descriptors(planes: usize) -> Vec<OwnedFd> {
        // The importer stand-in never reads them; they only have to be real
        // descriptors so the event owns what the wire would have sent.
        (0..=planes)
            .map(|_| OwnedFd::from(std::fs::File::open("/dev/null").expect("a real descriptor")))
            .collect()
    }

    fn composer_event(window: WindowId, seq: u32, width: u32, height: u32) -> V4Event {
        V4Event::CompositorFrame {
            frame: buffer(window, seq, width, height),
            fds: descriptors(1),
            captured: CapturedFrame {
                window,
                seq,
                width,
                height,
                sent_us: 1_000_000 + u64::from(seq),
                bytes: Vec::new(),
            },
        }
    }

    fn ack(window: WindowId, seq: u32) -> V4Output {
        V4Output::WindowIpc(WindowIpc::BufferAck { window, seq })
    }

    fn videos(outputs: &[V4Output]) -> usize {
        outputs
            .iter()
            .filter(|output| matches!(output, V4Output::Video { .. }))
            .count()
    }

    /// The ack releases nescope's held `wl_buffer`, so it must be the last
    /// thing the event produces: the session encoded before it was emitted.
    #[test]
    fn a_compositor_frame_is_encoded_and_acked_after_the_host_handles_it() {
        let mut fixture = frame_host();
        open(&mut fixture, 1, 1920, 1080);
        subscribe_client(&mut fixture, 1);

        let outputs = fixture.host.handle(composer_event(1, 7, 1920, 1080));

        assert_eq!(videos(&outputs), 1, "one subscriber produced one packet");
        assert_eq!(
            outputs.last(),
            Some(&ack(1, 7)),
            "the ack follows the session's media, never precedes it"
        );
        assert_eq!(
            fixture.importer.state.imports.load(Ordering::SeqCst),
            1,
            "the buffer was imported once"
        );
        assert_eq!(
            fixture.importer.state.descriptors.load(Ordering::SeqCst),
            2,
            "one plane descriptor plus the mandatory sync fd"
        );
        assert_eq!(
            fixture.encodes.load(Ordering::SeqCst),
            1,
            "the encoder read the frame the host imported"
        );
        assert!(
            fixture.store.get_matching(1, 7).is_none(),
            "the store released the frame after the session finished reading it"
        );
    }

    /// A failed import must still acknowledge: the ack, not the media, is what
    /// lets the compositor release its held buffer.
    #[test]
    fn a_failed_import_produces_no_media_but_still_acks_the_buffer() {
        let mut fixture = frame_host();
        open(&mut fixture, 1, 1920, 1080);
        subscribe_client(&mut fixture, 1);
        fixture.importer.state.fail.store(true, Ordering::SeqCst);

        let outputs = fixture.host.handle(composer_event(1, 7, 1920, 1080));

        assert_eq!(videos(&outputs), 0, "a failed import emits no media");
        assert_eq!(outputs, vec![ack(1, 7)], "but the buffer is acknowledged");
        assert_eq!(fixture.host.import_failures(), 1, "the failure is counted");
        assert!(
            fixture.store.get_matching(1, 7).is_none(),
            "a failed import left nothing in the store"
        );
        assert_eq!(fixture.encodes.load(Ordering::SeqCst), 0);
    }

    /// The catalog promises the buffer's pixel size. A resize is broadcast
    /// before the frame, and the session made for the old picture is retired so
    /// the client can subscribe again at the new one.
    #[test]
    fn a_buffer_resize_updates_the_catalog_before_the_frame() {
        let mut fixture = frame_host();
        open(&mut fixture, 1, 1920, 1080);
        subscribe_client(&mut fixture, 1);
        assert_eq!(fixture.host.session_count(), 1);
        // The first frame is encoded and released; the catalog keeps its
        // picture from `buffer_sizes`.
        let first = fixture.host.handle(composer_event(1, 1, 1920, 1080));
        assert_eq!(videos(&first), 1);
        assert!(
            fixture.store.get_matching(1, 1).is_none(),
            "the encoded frame was released"
        );

        let outputs = fixture.host.handle(composer_event(1, 2, 1280, 720));

        let V4Output::Control { bytes, .. } = &outputs[0] else {
            panic!("the catalog change is the first thing the event produces");
        };
        match decode(bytes) {
            ControlMessage::WindowChanged(info) => {
                assert_eq!((info.width, info.height), (1280, 720));
            }
            other => panic!("expected WindowChanged, got {other:?}"),
        }
        assert_eq!(
            fixture.host.window(1).map(|info| (info.width, info.height)),
            Some((1280, 720)),
            "the catalog carries the buffer's pixel size, not the logical size"
        );
        assert_eq!(
            fixture.host.session_count(),
            0,
            "the profile negotiated against 1920x1080 is retired"
        );
        assert!(
            outputs.contains(&V4Output::WindowIpc(WindowIpc::BufferCancel(1))),
            "the retired session's request is cancelled"
        );
        assert!(fixture.host.requested_windows().is_empty());
        assert_eq!(
            outputs.last(),
            Some(&ack(1, 2)),
            "the resized buffer is acknowledged too"
        );
        assert_eq!(videos(&outputs), 0, "no session encodes the old profile");
        assert!(
            fixture.store.picture(1).is_none(),
            "the old-picture frame is dropped so the next profile is checked against the new size"
        );

        // A client that re-subscribes at the new picture is accepted and the
        // next frame encodes: the resize is not a dead end.
        let again = fixture
            .host
            .handle(control(envelope(&ControlMessage::Subscribe {
                window: 1,
                profile: profile_at(1280, 720),
            })));
        assert!(
            again.iter().any(|output| matches!(
                output,
                V4Output::Control { bytes, .. }
                    if matches!(decode(bytes), ControlMessage::StreamAssigned { .. })
            )),
            "a subscription at the buffer's size is accepted"
        );
        let outputs = fixture.host.handle(composer_event(1, 3, 1280, 720));
        assert_eq!(videos(&outputs), 1, "the new picture encodes");
        assert_eq!(outputs.last(), Some(&ack(1, 3)));
    }

    /// Every refusal code one event produced.
    fn error_codes(outputs: &[V4Output]) -> Vec<u16> {
        outputs
            .iter()
            .filter_map(|output| match output {
                V4Output::Control { bytes, .. } => match decode(bytes) {
                    ControlMessage::Error { code, .. } => Some(code),
                    _ => None,
                },
                _ => None,
            })
            .collect()
    }

    /// A frame for a window the catalog never opened is still the compositor's
    /// buffer: refuse the media, but release the buffer.
    #[test]
    fn a_frame_for_an_unknown_window_is_still_acked_without_media() {
        let mut fixture = frame_host();

        let outputs = fixture.host.handle(composer_event(9, 1, 1920, 1080));

        assert_eq!(outputs, vec![ack(9, 1)]);
        assert_eq!(videos(&outputs), 0);
        assert_eq!(
            fixture.importer.state.imports.load(Ordering::SeqCst),
            0,
            "nothing was imported for a window the catalog does not hold"
        );
    }

    /// A capture record that names another frame would encode one picture
    /// under another's timestamp. The buffer is still released.
    #[test]
    fn a_capture_record_mismatch_is_acked_without_media() {
        let mut fixture = frame_host();
        open(&mut fixture, 1, 1920, 1080);
        subscribe_client(&mut fixture, 1);
        let mut event = composer_event(1, 7, 1920, 1080);
        let V4Event::CompositorFrame { captured, .. } = &mut event else {
            panic!("the event is a compositor frame");
        };
        captured.seq = 8;

        let outputs = fixture.host.handle(event);

        assert_eq!(outputs, vec![ack(1, 7)]);
        assert_eq!(videos(&outputs), 0);
        assert_eq!(
            fixture.importer.state.imports.load(Ordering::SeqCst),
            0,
            "a mismatched capture record refuses the frame before import"
        );
    }

    /// A failed client write ends the session. The ack for a compositor buffer
    /// is producer traffic and must already have been sent, not swallowed by
    /// the client-facing output ahead of it.
    #[test]
    fn a_failing_client_write_cannot_swallow_the_buffer_ack() {
        use crate::v4::host::window_messages_first;

        let mut fixture = frame_host();
        open(&mut fixture, 1, 1920, 1080);
        subscribe_client(&mut fixture, 1);
        fixture.host.handle(composer_event(1, 1, 1920, 1080));

        // A resize produces a WindowChanged control and a BufferAck together.
        let outputs = fixture.host.handle(composer_event(1, 2, 1280, 720));
        assert!(
            outputs.iter().any(|output| matches!(
                output,
                V4Output::Control { bytes, .. }
                    if matches!(decode(bytes), ControlMessage::WindowChanged(_))
            )),
            "the event has a client-facing control write"
        );
        assert!(outputs.contains(&ack(1, 2)));

        let mut delivered = Vec::new();
        let mut client_write_failed = false;
        for output in window_messages_first(outputs) {
            match output {
                V4Output::WindowIpc(message) => delivered.push(message),
                _ => {
                    // The first client-facing write fails and the session ends.
                    client_write_failed = true;
                    break;
                }
            }
        }
        assert!(client_write_failed, "the simulated client write failed");
        assert!(
            delivered.contains(&WindowIpc::BufferAck { window: 1, seq: 2 }),
            "the ack reached the compositor before the failing client write"
        );
    }

    /// A request is client-driven and must not overtake the assignment that
    /// tells the client its stream exists.
    #[test]
    fn a_subscribe_request_follows_the_stream_assignment() {
        use crate::v4::host::window_messages_first;

        let mut fixture = frame_host();
        open(&mut fixture, 1, 1920, 1080);
        fixture.host.handle(control(envelope(&hello())));

        let outputs = fixture
            .host
            .handle(control(envelope(&ControlMessage::Subscribe {
                window: 1,
                profile: profile(),
            })));
        let ordered = window_messages_first(outputs);
        let assigned = ordered.iter().position(|output| match output {
            V4Output::Control { bytes, .. } => {
                matches!(decode(bytes), ControlMessage::StreamAssigned { .. })
            }
            _ => false,
        });
        let requested = ordered
            .iter()
            .position(|output| *output == V4Output::WindowIpc(WindowIpc::BufferRequest(1)));

        assert!(assigned.is_some(), "the client is told its stream exists");
        assert!(requested.is_some(), "the compositor is asked for a buffer");
        assert!(
            assigned < requested,
            "StreamAssigned must be written before the request it caused"
        );

        // The resource-releasing messages are still hoisted above client
        // output even when a request shares the batch.
        let hoisted = vec![
            V4Output::Control {
                client: CLIENT,
                bytes: Vec::new(),
            },
            V4Output::WindowIpc(WindowIpc::BufferRequest(1)),
            V4Output::WindowIpc(WindowIpc::BufferAck { window: 1, seq: 9 }),
        ];
        assert_eq!(
            window_messages_first(hoisted),
            vec![
                V4Output::WindowIpc(WindowIpc::BufferAck { window: 1, seq: 9 }),
                V4Output::Control {
                    client: CLIENT,
                    bytes: Vec::new(),
                },
                V4Output::WindowIpc(WindowIpc::BufferRequest(1)),
            ],
            "only the ack moves ahead of client output; the request keeps its place"
        );
    }

    /// A failed ack is not lost. The next reconcile and the server's idle
    /// retry both offer it again, so a compositor stall of more than one send
    /// timeout cannot pin a `wl_buffer` for the rest of the session.
    #[test]
    fn a_failed_ack_is_retried_until_it_reaches_the_compositor() {
        let mut fixture = frame_host();
        open(&mut fixture, 1, 1920, 1080);
        subscribe_client(&mut fixture, 1);

        let outputs = fixture.host.handle(composer_event(1, 7, 1920, 1080));
        assert_eq!(outputs.last(), Some(&ack(1, 7)));

        // The write failed: `dispatch_outputs` reports it exactly this way.
        fixture
            .host
            .window_message_undelivered(&WindowIpc::BufferAck { window: 1, seq: 7 });

        // The idle tick retries it.
        let retry = fixture.host.retry_window_messages();
        assert_eq!(
            retry,
            vec![ack(1, 7)],
            "the failed ack is offered again on the idle path"
        );
        assert!(
            fixture.host.retry_window_messages().is_empty(),
            "a successful send drains the pending ack"
        );

        // A second failure is retried by the next reconcile, which every
        // handled event runs.
        fixture
            .host
            .window_message_undelivered(&WindowIpc::BufferAck { window: 1, seq: 7 });
        let reconciled = fixture
            .host
            .handle(V4Event::Window(WindowIpc::Primary(None)));
        assert!(
            reconciled.contains(&ack(1, 7)),
            "the next reconcile resends the failed ack"
        );
        assert!(
            fixture.host.retry_window_messages().is_empty(),
            "the reconcile drained it after the successful retry"
        );
    }

    /// nescope's `Changed` carries logical geometry. A scaled window whose
    /// title or focus changes must keep the pixel size its buffer established.
    #[test]
    fn a_metadata_changed_does_not_overwrite_the_buffer_pixel_size() {
        let mut fixture = frame_host();
        // The compositor described a 1280x720 logical window; the client
        // negotiated the 1920x1080 buffer the window actually commits.
        open(&mut fixture, 1, 1280, 720);
        subscribe_client(&mut fixture, 1);
        let first = fixture.host.handle(composer_event(1, 1, 1920, 1080));
        assert_eq!(videos(&first), 1);
        assert_eq!(
            fixture.host.session_count(),
            1,
            "the session's profile matches the buffer, so it was not retired"
        );
        assert_eq!(
            fixture.host.window(1).map(|info| (info.width, info.height)),
            Some((1920, 1080))
        );

        let outputs = fixture
            .host
            .handle(V4Event::Window(WindowIpc::Changed(WindowInfo {
                title: "renamed".to_owned(),
                focused: true,
                ..catalog_window(1, 1280, 720)
            })));

        let changed = outputs
            .iter()
            .find_map(|output| match output {
                V4Output::Control { bytes, .. } => match decode(bytes) {
                    ControlMessage::WindowChanged(info) => Some(info),
                    _ => None,
                },
                _ => None,
            })
            .expect("the metadata change is broadcast");
        assert_eq!(
            (changed.width, changed.height),
            (1920, 1080),
            "the logical size did not change, so the pixel size stays in the catalog"
        );
        assert_eq!(
            fixture.host.window(1).map(|info| (info.width, info.height)),
            Some((1920, 1080))
        );
        assert_eq!(
            fixture.host.session_count(),
            1,
            "a metadata change does not churn the session"
        );
    }

    /// An unmap takes the source away. The session must be retired and its
    /// client told why, not left holding an encoder slot over no frames.
    #[test]
    fn a_source_that_disappears_retires_the_watching_session() {
        let mut fixture = frame_host();
        open(&mut fixture, 1, 1920, 1080);
        subscribe_client(&mut fixture, 1);
        fixture.host.handle(composer_event(1, 1, 1920, 1080));
        assert_eq!(fixture.host.session_count(), 1);
        // A frame still held by an in-flight encode: the source loss must
        // release it too.
        assert!(fixture.store.insert(held_frame(1, 2)));

        let outputs = fixture
            .host
            .handle(V4Event::Window(WindowIpc::Changed(WindowInfo {
                sources: CaptureSources::NONE,
                ..catalog_window(1, 1920, 1080)
            })));

        assert_eq!(
            fixture.host.session_count(),
            0,
            "a window with no source has no session"
        );
        assert_eq!(
            error_codes(&outputs),
            vec![errors::CAPTURE_UNAVAILABLE],
            "the watching client is told its stream has no source"
        );
        assert_eq!(
            fixture.host.window(1).map(|info| info.sources),
            Some(CaptureSources::NONE)
        );
        assert!(fixture.host.requested_windows().is_empty());
        assert!(
            fixture.store.get_matching(1, 2).is_none(),
            "the source loss released the window's held frame"
        );
        assert!(
            fixture.store.picture(1).is_none(),
            "the unpublishable picture is released"
        );
    }

    /// An unsupported buffer fails every time. After a few consecutive
    /// failures the session is retired with a refusal, while every frame is
    /// still acked so the compositor keeps running.
    #[test]
    fn repeated_import_failures_retire_the_watching_session() {
        let mut fixture = frame_host();
        open(&mut fixture, 1, 1920, 1080);
        subscribe_client(&mut fixture, 1);
        fixture.importer.state.fail.store(true, Ordering::SeqCst);

        for seq in 1..=3 {
            let outputs = fixture.host.handle(composer_event(1, seq, 1920, 1080));
            assert_eq!(
                outputs.last(),
                Some(&ack(1, seq)),
                "every failed frame is still acknowledged"
            );
            assert_eq!(videos(&outputs), 0);
            if seq < 3 {
                assert_eq!(
                    fixture.host.session_count(),
                    1,
                    "one or two failures do not retire the session"
                );
            }
        }

        assert_eq!(fixture.host.session_count(), 0, "three failures retire it");
        assert_eq!(fixture.host.import_failures(), 3, "each failure is counted");
        assert!(fixture.host.requested_windows().is_empty());
        assert_eq!(
            fixture.host.window(1).map(|info| info.sources),
            Some(CaptureSources::NONE),
            "the mirrored catalog no longer offers a source it cannot import"
        );
        let outputs = fixture.host.handle(composer_event(1, 4, 1920, 1080));
        assert_eq!(outputs, vec![ack(1, 4)], "later frames are only acked");
    }

    /// Giving up on a window is host-side and survives nescope's own view.
    ///
    /// nescope keeps publishing `COMPOSITOR` for the same buffer — nothing
    /// about it changed — so a `Changed` must not restore the source, and a
    /// client that reacts to the sourceless catalog must be refused rather than
    /// looped through another subscription. Only a new compositor session
    /// clears the verdict.
    #[test]
    fn an_unimportable_window_stays_sourceless_until_the_compositor_restarts() {
        let mut fixture = frame_host();
        open(&mut fixture, 1, 1920, 1080);
        subscribe_client(&mut fixture, 1);
        fixture.importer.state.fail.store(true, Ordering::SeqCst);

        for seq in 1..=3 {
            fixture.host.handle(composer_event(1, seq, 1920, 1080));
        }
        assert_eq!(
            fixture.host.window(1).map(|info| info.sources),
            Some(CaptureSources::NONE)
        );

        // The compositor's next full record still says it can supply the
        // window. The host has already proved it cannot import it.
        let outputs = fixture
            .host
            .handle(V4Event::Window(WindowIpc::Changed(catalog_window(
                1, 1920, 1080,
            ))));
        assert_eq!(
            fixture.host.window(1).map(|info| info.sources),
            Some(CaptureSources::NONE),
            "a later Changed does not restore a source the importer refused"
        );
        assert!(
            !outputs
                .iter()
                .any(|output| matches!(output, V4Output::WindowIpc(WindowIpc::BufferRequest(1)))),
            "an unimportable window is never requested again"
        );

        // A client following the catalog change re-subscribes; that must be a
        // typed refusal, not a session that never receives a frame.
        let refused = fixture
            .host
            .handle(control(envelope(&ControlMessage::Subscribe {
                window: 1,
                profile: profile_at(1920, 1080),
            })));
        assert_eq!(
            error_codes(&refused),
            vec![errors::CAPTURE_UNAVAILABLE],
            "the catalog change is actionable: the client is told why"
        );
        assert_eq!(fixture.host.session_count(), 0);

        // A restart is a new importer verdict: the same id may be opened with
        // its source again.
        fixture.host.handle(V4Event::CompositorGone);
        open(&mut fixture, 1, 1920, 1080);
        assert_eq!(
            fixture.host.window(1).map(|info| info.sources),
            Some(CaptureSources::COMPOSITOR),
            "a compositor restart clears the unimportable verdict"
        );
    }

    /// An unimportable compositor buffer is not an unimportable window: when a
    /// layer pid is still bound, the layer source survives the verdict and the
    /// catalog/map advertise it instead of `NONE`.
    #[test]
    fn an_unimportable_compositor_keeps_a_bound_layer() {
        let mut fixture = frame_host();
        fixture
            .host
            .handle(V4Event::Window(WindowIpc::Opened(WindowInfo {
                sources: CaptureSources::COMPOSITOR | CaptureSources::LAYER,
                has_overlays: false,
                ..catalog_window(1, 1920, 1080)
            })));
        fixture.host.handle(V4Event::Window(WindowIpc::LayerStream {
            window: 1,
            pid: 9001,
            format: layer_format(),
        }));
        subscribe_client(&mut fixture, 1);
        fixture.importer.state.fail.store(true, Ordering::SeqCst);

        for seq in 1..=3 {
            fixture.host.handle(composer_event(1, seq, 1920, 1080));
        }

        assert_eq!(
            fixture.host.session_count(),
            0,
            "the failed session is retired"
        );
        assert_eq!(
            fixture.host.window(1).map(|info| info.sources),
            Some(CaptureSources::LAYER),
            "the compositor bit goes; the bound layer stays in the catalog"
        );
        assert_eq!(
            fixture
                .host
                .source_map()
                .get(1)
                .expect("the window is still catalogued")
                .sources,
            CaptureSources::LAYER,
            "the map keeps the layer source the factory can choose"
        );

        // nescope will keep advertising COMPOSITOR; the sticky verdict must not
        // restore it, and must not take the layer with it.
        fixture
            .host
            .handle(V4Event::Window(WindowIpc::Changed(WindowInfo {
                sources: CaptureSources::COMPOSITOR | CaptureSources::LAYER,
                ..catalog_window(1, 1920, 1080)
            })));
        assert_eq!(
            fixture.host.window(1).map(|info| info.sources),
            Some(CaptureSources::LAYER),
            "a later Changed preserves the layer while the verdict stands"
        );
        assert_eq!(
            fixture
                .host
                .source_map()
                .get(1)
                .expect("the window is still catalogued")
                .sources,
            CaptureSources::LAYER
        );
    }

    /// A logical resize can land after a client re-subscribed and before the
    /// first buffer of the new size. The session made for the old picture must
    /// still be retired from its profile, then the re-subscribe must succeed.
    #[test]
    fn a_resize_between_resubscribe_and_first_buffer_is_not_missed() {
        let mut fixture = frame_host();
        open(&mut fixture, 1, 1920, 1080);
        subscribe_client(&mut fixture, 1);
        fixture.host.handle(composer_event(1, 1, 1920, 1080));
        // A frame still held by an in-flight encode at the old picture.
        assert!(fixture.store.insert(held_frame(1, 9)));

        // The first resize retires the 1920 session and releases every frame of
        // the old picture.
        fixture.host.handle(composer_event(1, 2, 1280, 720));
        assert_eq!(fixture.host.session_count(), 0);
        assert!(
            fixture.store.get_matching(1, 9).is_none(),
            "the old-picture frame was released"
        );
        assert!(fixture.store.picture(1).is_none());

        // The client re-subscribes at 1280 before any 1280 buffer arrives.
        let again = fixture
            .host
            .handle(control(envelope(&ControlMessage::Subscribe {
                window: 1,
                profile: profile_at(1280, 720),
            })));
        assert!(again.iter().any(|output| matches!(
            output,
            V4Output::Control { bytes, .. }
                if matches!(decode(bytes), ControlMessage::StreamAssigned { .. })
        )));
        assert_eq!(fixture.host.session_count(), 1);

        // A logical resize to 1024 lands before the first 1280 buffer. The
        // catalogue keeps the pixel size of the last frame, because a logical
        // size is metadata until a buffer of that size proves it. The 1280
        // session is therefore not churned before there is anything new to
        // show.
        fixture
            .host
            .handle(V4Event::Window(WindowIpc::Changed(WindowInfo {
                ..catalog_window(1, 1024, 576)
            })));
        assert_eq!(
            fixture.host.window(1).map(|info| (info.width, info.height)),
            Some((1280, 720)),
            "a metadata-only logical change does not discard the known pixel size"
        );
        assert_eq!(
            fixture.host.session_count(),
            1,
            "the 1280 session is still correct for the picture on screen"
        );

        let outputs = fixture.host.handle(composer_event(1, 3, 1024, 576));
        assert_eq!(
            fixture.host.session_count(),
            0,
            "the 1280 profile is retired when the 1024 buffer proves the new size"
        );
        assert_eq!(
            fixture.host.window(1).map(|info| (info.width, info.height)),
            Some((1024, 576)),
            "the frame establishes the new pixel size"
        );
        assert_eq!(videos(&outputs), 0);
        assert_eq!(outputs.last(), Some(&ack(1, 3)));

        // The client re-subscribes at the picture the buffer actually has.
        let again = fixture
            .host
            .handle(control(envelope(&ControlMessage::Subscribe {
                window: 1,
                profile: profile_at(1024, 576),
            })));
        assert!(
            again.iter().any(|output| matches!(
                output,
                V4Output::Control { bytes, .. }
                    if matches!(decode(bytes), ControlMessage::StreamAssigned { .. })
            )),
            "the new profile is accepted after the retirement"
        );
        let outputs = fixture.host.handle(composer_event(1, 4, 1024, 576));
        assert_eq!(videos(&outputs), 1, "the new picture encodes");
        assert_eq!(outputs.last(), Some(&ack(1, 4)));
    }

    /// A factory that records the layer entries the host registers.
    ///
    /// The two facts this test needs are what the factory was told and when:
    /// a `LayerStream` must leave an entry the next subscription can use, and
    /// the host must not create an encoder for a window nobody registered.
    #[derive(Clone, Default)]
    struct RegisteringFactory {
        entries: Arc<Mutex<std::collections::BTreeMap<WindowId, (u16, CaptureFormat)>>>,
        creates: Arc<AtomicUsize>,
    }

    impl RegisteringFactory {
        fn registered(&self, window: WindowId) -> Option<(u16, CaptureFormat)> {
            self.entries
                .lock()
                .expect("unpoisoned")
                .get(&window)
                .copied()
        }
    }

    struct QuietEncoder;

    impl FrameEncoder for QuietEncoder {
        fn encode(&mut self, _frame: &CapturedFrame) -> Result<Vec<EncodedFrame>, EncodeError> {
            Ok(Vec::new())
        }

        fn set_bitrate_kbps(&mut self, _kbps: u32) -> Result<(), EncodeError> {
            Ok(())
        }
    }

    impl EncoderFactory for RegisteringFactory {
        fn create(
            &mut self,
            _profile: &ClientProfile,
            _window: WindowId,
        ) -> Result<Box<dyn FrameEncoder>, EncodeError> {
            self.creates.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(QuietEncoder))
        }

        fn register_layer(
            &mut self,
            window: WindowId,
            codec_id: u16,
            format: CaptureFormat,
        ) -> bool {
            self.entries
                .lock()
                .expect("unpoisoned")
                .insert(window, (codec_id, format));
            true
        }

        fn layer_registered(&self, window: WindowId) -> bool {
            self.entries
                .lock()
                .expect("unpoisoned")
                .contains_key(&window)
        }

        fn layer_entry(&self, window: WindowId) -> Option<(u16, CaptureFormat)> {
            self.registered(window)
        }

        fn unregister_layer(&mut self, window: WindowId) -> bool {
            self.entries
                .lock()
                .expect("unpoisoned")
                .remove(&window)
                .is_some()
        }
    }

    /// A catalog host whose factory is the registering one above.
    fn registering_host() -> (V4Host<TestImage>, RegisteringFactory) {
        let store: Arc<CompositorFrameStore<TestImage>> = Arc::new(CompositorFrameStore::new());
        let factory = RegisteringFactory::default();
        let host = V4Host::new_with_catalog(
            factory.clone(),
            store,
            Box::new(TestImporter::default()),
            Arc::new(SourceMap::new()),
            V4HostConfig {
                window: 0,
                width: 0,
                height: 0,
                fps: 0,
                codec_id: CODEC_ID_H264,
            },
        );
        (host, factory)
    }

    /// A `LayerStream` is the host's one instruction to register the layer's
    /// picture. It must land before any subscription can select the branch:
    /// without it the factory refuses, and with it the subscription is served.
    #[test]
    fn a_layer_stream_registers_before_subscribe() {
        let (mut host, factory) = registering_host();
        host.handle(V4Event::Window(WindowIpc::Opened(WindowInfo {
            sources: CaptureSources::LAYER,
            has_overlays: false,
            ..catalog_window(9, 1920, 1080)
        })));
        host.handle(control(envelope(&hello())));
        assert!(
            !factory.layer_registered(9),
            "nothing has told the factory about the window yet"
        );

        host.handle(V4Event::Window(WindowIpc::LayerStream {
            window: 9,
            pid: 4_242,
            format: layer_format(),
        }));
        assert_eq!(
            factory.registered(9),
            Some((CODEC_ID_H264, capture_format())),
            "the binding's codec and picture reached the factory"
        );

        let outputs = host.handle(control(envelope(&ControlMessage::Subscribe {
            window: 9,
            profile: profile(),
        })));
        assert_eq!(
            error_codes(&outputs),
            Vec::<u16>::new(),
            "the registered layer is a source the subscription can use"
        );
        assert_eq!(host.session_count(), 1);
        assert_eq!(
            factory.creates.load(Ordering::SeqCst),
            1,
            "the session was created on the layer factory"
        );
    }

    /// A catalog can advertise `LAYER` before the layer's binding arrives, or
    /// lose the binding with a datagram. The map then selects a branch no
    /// factory has an entry for; the subscription must say the window is not
    /// capturable rather than promise a session that can never encode.
    #[test]
    fn a_missing_layer_entry_is_capture_unavailable() {
        let (mut host, factory) = registering_host();
        host.handle(V4Event::Window(WindowIpc::Opened(WindowInfo {
            sources: CaptureSources::LAYER,
            has_overlays: false,
            ..catalog_window(9, 1920, 1080)
        })));
        host.handle(control(envelope(&hello())));
        assert!(
            !factory.layer_registered(9),
            "no LayerStream arrived, so the factory has no entry"
        );

        let outputs = host.handle(control(envelope(&ControlMessage::Subscribe {
            window: 9,
            profile: profile(),
        })));

        assert_eq!(
            error_codes(&outputs),
            vec![errors::CAPTURE_UNAVAILABLE],
            "a selected layer branch with no encoder is not capturable"
        );
        assert_eq!(host.session_count(), 0);
    }

    /// A layer that re-initialises its encoder replaces the window's slot. A
    /// session created on the old entry holds the old cell and would wait on an
    /// empty slot forever; it must be retired with `CAPTURE_UNAVAILABLE` so its
    /// client re-subscribes and is attached to the fresh entry.
    #[test]
    fn a_format_change_retires_the_live_layer_session() {
        let (mut host, factory) = registering_host();
        host.handle(V4Event::Window(WindowIpc::Opened(WindowInfo {
            sources: CaptureSources::LAYER,
            has_overlays: false,
            ..catalog_window(9, 1920, 1080)
        })));
        host.handle(control(envelope(&hello())));

        let first = layer_format();
        host.handle(V4Event::Window(WindowIpc::LayerStream {
            window: 9,
            pid: 4_242,
            format: first,
        }));
        host.handle(control(envelope(&ControlMessage::Subscribe {
            window: 9,
            profile: profile(),
        })));
        assert_eq!(host.session_count(), 1, "the layer session is live");

        // The same picture re-announced is the same binding: no re-subscribe.
        let repeated = host.handle(V4Event::Window(WindowIpc::LayerStream {
            window: 9,
            pid: 4_242,
            format: first,
        }));
        assert!(repeated.is_empty(), "a repeated binding changes nothing");
        assert_eq!(host.session_count(), 1);

        // The encoder re-inits at another picture. The old session must not
        // keep reading the slot it was created with.
        let second = LayerFormat {
            codec_id: CODEC_ID_H264,
            width: 1280,
            height: 720,
            fps: 30,
            bit_depth: 10,
            chroma: 0,
        };
        let outputs = host.handle(V4Event::Window(WindowIpc::LayerStream {
            window: 9,
            pid: 4_242,
            format: second,
        }));

        assert_eq!(
            error_codes(&outputs),
            vec![errors::CAPTURE_UNAVAILABLE],
            "the client is told why its session ended"
        );
        assert_eq!(
            host.session_count(),
            0,
            "a session on the old slot must not be left waiting on it"
        );
        assert_eq!(
            factory.registered(9),
            Some((
                CODEC_ID_H264,
                CaptureFormat {
                    width: 1280,
                    height: 720,
                    fps: 30,
                    bit_depth: 10,
                    chroma: 0,
                }
            )),
            "the factory holds the new picture"
        );
        assert!(
            outputs.contains(&V4Output::WindowIpc(WindowIpc::BufferCancel(9))),
            "the retired session's request is cancelled"
        );

        // The re-subscribe creates an encoder on the fresh entry.
        host.handle(control(envelope(&ControlMessage::Subscribe {
            window: 9,
            profile: profile(),
        })));
        assert_eq!(host.session_count(), 1);
    }

    /// A picture change that keeps the geometry still replaces the stream. The
    /// client is refused and then handed the record with the new picture, so a
    /// fps or bit-depth move is not a silent dead end.
    #[test]
    fn a_format_only_change_refuses_then_publishes_window_changed() {
        let (mut host, factory) = registering_host();
        host.handle(V4Event::Window(WindowIpc::Opened(WindowInfo {
            sources: CaptureSources::LAYER,
            has_overlays: false,
            ..catalog_window(9, 1920, 1080)
        })));
        host.handle(control(envelope(&hello())));
        host.handle(V4Event::Window(WindowIpc::LayerStream {
            window: 9,
            pid: 4_242,
            format: layer_format(),
        }));
        host.handle(control(envelope(&ControlMessage::Subscribe {
            window: 9,
            profile: profile(),
        })));
        assert_eq!(host.session_count(), 1, "the layer session is live");

        // Same width and height; only the rate moves. Geometry alone would
        // call this the same picture.
        let changed = LayerFormat {
            fps: 30,
            ..layer_format()
        };
        let outputs = host.handle(V4Event::Window(WindowIpc::LayerStream {
            window: 9,
            pid: 4_242,
            format: changed,
        }));

        assert_eq!(
            error_codes(&outputs),
            vec![errors::CAPTURE_UNAVAILABLE],
            "the live session on the old stream is refused"
        );
        assert!(
            refusal_precedes_catalog(&outputs, 9),
            "the refusal comes before the record that asks for a re-subscribe: {outputs:?}"
        );
        assert!(
            window_changed_to(&outputs, 9, CaptureSources::LAYER),
            "the same geometry still owes a catalog record: {outputs:?}"
        );
        assert_eq!(
            factory.registered(9),
            Some((
                CODEC_ID_H264,
                CaptureFormat {
                    fps: 30,
                    ..capture_format()
                }
            )),
            "the factory holds the new rate"
        );
        assert_eq!(host.session_count(), 0);

        let again = host.handle(control(envelope(&ControlMessage::Subscribe {
            window: 9,
            profile: profile(),
        })));
        assert!(error_codes(&again).is_empty(), "the re-subscribe succeeds");
        assert_eq!(host.session_count(), 1);
    }

    /// A first binding after a refusal must announce itself: the client was
    /// suspended by `CAPTURE_UNAVAILABLE` and has no retry timer, so nothing
    /// would ever make it subscribe again.
    #[test]
    fn a_refused_subscription_resumes_when_the_binding_arrives() {
        let (mut host, _factory) = registering_host();
        host.handle(V4Event::Window(WindowIpc::Opened(WindowInfo {
            sources: CaptureSources::LAYER,
            has_overlays: false,
            ..catalog_window(9, 1920, 1080)
        })));
        host.handle(control(envelope(&hello())));

        let refused = host.handle(control(envelope(&ControlMessage::Subscribe {
            window: 9,
            profile: profile(),
        })));
        assert_eq!(error_codes(&refused), vec![errors::CAPTURE_UNAVAILABLE]);
        assert_eq!(host.session_count(), 0);

        let resumed = host.handle(V4Event::Window(WindowIpc::LayerStream {
            window: 9,
            pid: 4_242,
            format: layer_format(),
        }));
        assert!(
            window_changed_to(&resumed, 9, CaptureSources::LAYER),
            "the binding arrival is the suspended client's re-subscribe cue: {resumed:?}"
        );

        let again = host.handle(control(envelope(&ControlMessage::Subscribe {
            window: 9,
            profile: profile(),
        })));
        assert!(error_codes(&again).is_empty());
        assert_eq!(host.session_count(), 1);
    }

    /// A pid names one window. When the compositor moves it, the old window
    /// loses its layer bit, factory entry and live session before the new
    /// binding is recorded.
    #[test]
    fn a_layer_pid_moving_windows_retracts_the_old_window() {
        let (mut host, factory) = registering_host();
        for id in [9, 10] {
            host.handle(V4Event::Window(WindowIpc::Opened(WindowInfo {
                sources: CaptureSources::LAYER,
                has_overlays: false,
                ..catalog_window(id, 1920, 1080)
            })));
        }
        host.handle(control(envelope(&hello())));
        host.handle(V4Event::Window(WindowIpc::LayerStream {
            window: 9,
            pid: 4_242,
            format: layer_format(),
        }));
        host.handle(control(envelope(&ControlMessage::Subscribe {
            window: 9,
            profile: profile(),
        })));
        assert_eq!(host.session_count(), 1);

        let moved = host.handle(V4Event::Window(WindowIpc::LayerStream {
            window: 10,
            pid: 4_242,
            format: layer_format(),
        }));

        assert_eq!(
            error_codes(&moved),
            vec![errors::CAPTURE_UNAVAILABLE],
            "the old window's watcher is refused"
        );
        assert!(
            refusal_precedes_catalog(&moved, 9),
            "the refusal precedes the old window's record: {moved:?}"
        );
        assert!(
            window_changed_to(&moved, 9, CaptureSources::NONE),
            "the old window's record loses LAYER: {moved:?}"
        );
        assert!(
            !factory.layer_registered(9),
            "the old window's factory entry goes with the binding"
        );
        assert_eq!(host.layer_window(4_242), Some(10), "the pid moved");
        assert_eq!(host.session_count(), 0);
        assert!(
            moved.contains(&V4Output::WindowIpc(WindowIpc::BufferCancel(9))),
            "the retired window's request is cancelled"
        );

        let again = host.handle(control(envelope(&ControlMessage::Subscribe {
            window: 10,
            profile: profile(),
        })));
        assert!(
            error_codes(&again).is_empty(),
            "the new window is subscribable"
        );
        assert_eq!(host.session_count(), 1);
    }

    /// A moved pid only takes away the branch the old window was actually
    /// using. A dual-source window that was on `COMPOSITOR` keeps its live
    /// session: the layer's pid never fed it, so refusing it would force a
    /// needless re-subscribe and keyframe.
    #[test]
    fn a_moved_layer_pid_does_not_retire_a_compositor_session() {
        let (mut host, factory) = registering_host();
        host.handle(V4Event::Window(WindowIpc::Opened(WindowInfo {
            sources: CaptureSources::COMPOSITOR | CaptureSources::LAYER,
            has_overlays: false,
            ..catalog_window(9, 1920, 1080)
        })));
        host.handle(V4Event::Window(WindowIpc::Opened(WindowInfo {
            sources: CaptureSources::LAYER,
            has_overlays: false,
            ..catalog_window(10, 1920, 1080)
        })));
        host.handle(control(envelope(&hello())));
        host.handle(V4Event::Window(WindowIpc::LayerStream {
            window: 9,
            pid: 4_242,
            format: layer_format(),
        }));
        host.handle(control(envelope(&ControlMessage::Subscribe {
            window: 9,
            profile: profile(),
        })));
        assert_eq!(host.session_count(), 1, "the compositor branch is live");
        assert!(host.host.session(CLIENT, 9).is_some());

        let moved = host.handle(V4Event::Window(WindowIpc::LayerStream {
            window: 10,
            pid: 4_242,
            format: layer_format(),
        }));

        assert!(
            error_codes(&moved).is_empty(),
            "the compositor session is not refused: {moved:?}"
        );
        assert!(
            !moved.iter().any(|output| matches!(
                output,
                V4Output::Control { bytes, .. }
                    if matches!(decode(bytes), ControlMessage::WindowChanged(info) if info.id == 9)
            )),
            "no synthetic record is needed when COMPOSITOR still selects the window: {moved:?}"
        );
        assert_eq!(
            host.session_count(),
            1,
            "the old compositor session survives the layer pid's move"
        );
        assert!(
            host.host.session(CLIENT, 9).is_some(),
            "the same session is still attached"
        );
        assert!(
            !moved.contains(&V4Output::WindowIpc(WindowIpc::BufferCancel(9))),
            "the surviving session's request is not cancelled"
        );
        assert!(
            !factory.layer_registered(9),
            "the old window's layer entry is still retracted"
        );
        assert_eq!(
            host.source_map()
                .get(9)
                .expect("the window is still catalogued")
                .sources,
            CaptureSources::COMPOSITOR,
            "the old window keeps only its compositor source"
        );
        assert_eq!(host.layer_window(4_242), Some(10), "the pid moved");
    }

    /// A refusal can be answered after a `Changed` added `COMPOSITOR`. The
    /// window is now on the compositor branch, so the late layer binding must
    /// not rewrite its geometry to the layer's picture.
    #[test]
    fn a_layer_binding_does_not_rewrite_a_compositor_selected_window() {
        let (mut host, _factory) = registering_host();
        host.handle(V4Event::Window(WindowIpc::Opened(WindowInfo {
            sources: CaptureSources::LAYER,
            has_overlays: false,
            ..catalog_window(9, 1920, 1080)
        })));
        host.handle(control(envelope(&hello())));

        let refused = host.handle(control(envelope(&ControlMessage::Subscribe {
            window: 9,
            profile: profile(),
        })));
        assert_eq!(error_codes(&refused), vec![errors::CAPTURE_UNAVAILABLE]);
        assert_eq!(host.session_count(), 0);

        // The compositor offer arrives before the lost binding is re-sent.
        host.handle(V4Event::Window(WindowIpc::Changed(WindowInfo {
            sources: CaptureSources::COMPOSITOR | CaptureSources::LAYER,
            has_overlays: false,
            ..catalog_window(9, 1280, 720)
        })));

        let resumed = host.handle(V4Event::Window(WindowIpc::LayerStream {
            window: 9,
            pid: 4_242,
            format: layer_format(),
        }));

        assert!(
            resumed.is_empty(),
            "a compositor-selected window owes no layer broadcast: {resumed:?}"
        );
        assert_eq!(
            host.window(9).map(|info| (info.width, info.height)),
            Some((1280, 720)),
            "the late binding did not replace the compositor geometry with the layer's"
        );
    }

    /// A selected `LAYER` with no registered entry is a lost binding, not an
    /// empty window. The refusal asks the compositor once for a fresh
    /// `LayerStream`, so a client retrying does not multiply requests.
    #[test]
    fn a_missing_binding_requests_one_binding_refresh() {
        let (mut host, _factory) = registering_host();
        host.handle(V4Event::Window(WindowIpc::Opened(WindowInfo {
            sources: CaptureSources::LAYER,
            has_overlays: false,
            ..catalog_window(9, 1920, 1080)
        })));
        host.handle(control(envelope(&hello())));

        let first = host.handle(control(envelope(&ControlMessage::Subscribe {
            window: 9,
            profile: profile(),
        })));
        assert!(
            first.contains(&V4Output::WindowIpc(WindowIpc::BufferRequest(9))),
            "the refusal asks for the binding it is missing: {first:?}"
        );
        assert_eq!(error_codes(&first), vec![errors::CAPTURE_UNAVAILABLE]);
        assert_eq!(host.session_count(), 0);

        let second = host.handle(control(envelope(&ControlMessage::Subscribe {
            window: 9,
            profile: profile(),
        })));
        assert!(
            !second
                .iter()
                .any(|output| matches!(output, V4Output::WindowIpc(_))),
            "a retry does not ask again: {second:?}"
        );
        assert_eq!(error_codes(&second), vec![errors::CAPTURE_UNAVAILABLE]);

        // The refreshed binding is what makes the next subscription succeed.
        host.handle(V4Event::Window(WindowIpc::LayerStream {
            window: 9,
            pid: 4_242,
            format: layer_format(),
        }));
        let third = host.handle(control(envelope(&ControlMessage::Subscribe {
            window: 9,
            profile: profile(),
        })));
        assert!(error_codes(&third).is_empty());
        assert_eq!(host.session_count(), 1);
    }

    /// A retracted layer or a closed window takes the factory's entry with it:
    /// `layer_registered` must describe what can still produce, not what once
    /// did.
    #[test]
    fn a_layer_gone_unregisters_the_factory_entry() {
        let (mut host, factory) = registering_host();
        host.handle(V4Event::Window(WindowIpc::Opened(WindowInfo {
            sources: CaptureSources::LAYER,
            has_overlays: false,
            ..catalog_window(9, 1920, 1080)
        })));
        host.handle(control(envelope(&hello())));
        host.handle(V4Event::Window(WindowIpc::LayerStream {
            window: 9,
            pid: 4_242,
            format: layer_format(),
        }));
        assert!(factory.layer_registered(9), "the binding registered it");

        host.handle(V4Event::Window(WindowIpc::LayerGone { window: 9 }));
        assert!(
            !factory.layer_registered(9),
            "a retracted binding must not leave an encoder behind"
        );

        // A closed window's entry goes with it too, and the id is not reused.
        host.handle(V4Event::Window(WindowIpc::Opened(WindowInfo {
            sources: CaptureSources::LAYER,
            has_overlays: false,
            ..catalog_window(10, 1920, 1080)
        })));
        host.handle(V4Event::Window(WindowIpc::LayerStream {
            window: 10,
            pid: 5_000,
            format: layer_format(),
        }));
        assert!(factory.layer_registered(10));
        host.handle(V4Event::Window(WindowIpc::Closed(10)));
        assert!(!factory.layer_registered(10));
    }

    #[test]
    fn subscribing_to_a_window_with_no_source_is_refused() {
        let mut fixture = frame_host();
        fixture
            .host
            .handle(V4Event::Window(WindowIpc::Opened(WindowInfo {
                sources: CaptureSources::NONE,
                ..catalog_window(9, 1280, 720)
            })));
        fixture.host.handle(control(envelope(&hello())));

        let outputs = fixture
            .host
            .handle(control(envelope(&ControlMessage::Subscribe {
                window: 9,
                profile: profile(),
            })));

        assert_eq!(
            outputs
                .iter()
                .filter_map(|output| match output {
                    V4Output::Control { bytes, .. } => match decode(bytes) {
                        ControlMessage::Error { code, .. } => Some(code),
                        _ => None,
                    },
                    _ => None,
                })
                .collect::<Vec<_>>(),
            vec![errors::CAPTURE_UNAVAILABLE],
            "a source-less window is a typed refusal, not a frameless session"
        );
        assert_eq!(fixture.host.session_count(), 0);
        assert!(fixture.host.requested_windows().is_empty());
    }

    /// The map the factory chooses from follows the catalog and the layer
    /// binding, and forgets a closed window. The host is its only writer, so
    /// this is the whole lifecycle of a window's source statement.
    #[test]
    fn the_source_map_follows_the_catalog_and_the_layer_binding() {
        let mut fixture = frame_host();
        open(&mut fixture, 1, 1920, 1080);
        let entry = fixture
            .host
            .source_map()
            .get(1)
            .expect("the opened window has a source statement");
        assert_eq!(entry.sources, CaptureSources::COMPOSITOR);
        assert!(!entry.has_overlays);

        // The catalog now advertises a layer too, behind an overlay.
        fixture
            .host
            .handle(V4Event::Window(WindowIpc::Changed(WindowInfo {
                sources: CaptureSources::COMPOSITOR | CaptureSources::LAYER,
                has_overlays: true,
                ..catalog_window(1, 1920, 1080)
            })));
        let entry = fixture.host.source_map().get(1).expect("still catalogued");
        assert_eq!(
            entry.sources,
            CaptureSources::COMPOSITOR | CaptureSources::LAYER
        );
        assert!(
            entry.has_overlays,
            "the overlay fact travels with the entry"
        );

        // A binding records a producer, not a new source claim.
        fixture.host.handle(V4Event::Window(WindowIpc::LayerStream {
            window: 1,
            pid: 4321,
            format: layer_format(),
        }));
        assert_eq!(
            fixture
                .host
                .source_map()
                .get(1)
                .expect("still catalogued")
                .sources,
            CaptureSources::COMPOSITOR | CaptureSources::LAYER
        );

        // `LayerGone` retracts the layer even if a `Changed` saying so was
        // lost; the compositor source is untouched.
        fixture
            .host
            .handle(V4Event::Window(WindowIpc::LayerGone { window: 1 }));
        assert_eq!(
            fixture
                .host
                .source_map()
                .get(1)
                .expect("the compositor source remains")
                .sources,
            CaptureSources::COMPOSITOR
        );

        fixture.host.handle(V4Event::Window(WindowIpc::Closed(1)));
        assert!(
            fixture.host.source_map().get(1).is_none(),
            "a closed window's source statement must not outlive it"
        );
    }

    /// A `LayerGone` is the only signal left when the catalog `Changed` that
    /// says the layer left was lost. The window's layer session must be
    /// retired, its client told why, and the stale catalog bit withdrawn.
    #[test]
    fn a_layer_gone_retires_a_waiting_layer_session() {
        let mut fixture = frame_host();
        fixture
            .host
            .handle(V4Event::Window(WindowIpc::Opened(WindowInfo {
                sources: CaptureSources::LAYER,
                has_overlays: false,
                ..catalog_window(1, 1920, 1080)
            })));
        fixture.host.handle(V4Event::Window(WindowIpc::LayerStream {
            window: 1,
            pid: 7000,
            format: layer_format(),
        }));
        subscribe_client(&mut fixture, 1);
        assert_eq!(fixture.host.session_count(), 1);

        let outputs = fixture
            .host
            .handle(V4Event::Window(WindowIpc::LayerGone { window: 1 }));

        assert_eq!(
            fixture.host.session_count(),
            0,
            "a layer session with no publisher must not be left waiting"
        );
        assert_eq!(
            error_codes(&outputs),
            vec![errors::CAPTURE_UNAVAILABLE],
            "the client is told why its session ended"
        );
        assert_eq!(fixture.host.retired_layer_windows(), 1);
        assert_eq!(
            fixture.host.window(1).map(|info| info.sources),
            Some(CaptureSources::NONE),
            "the stale LAYER bit is withdrawn from the catalog"
        );
        assert_eq!(
            fixture
                .host
                .source_map()
                .get(1)
                .expect("the entry stays until Closed")
                .sources,
            CaptureSources::NONE
        );

        // A duplicate retraction removes nothing and must not retire again.
        let again = fixture
            .host
            .handle(V4Event::Window(WindowIpc::LayerGone { window: 1 }));
        assert!(again.is_empty(), "a duplicate retraction is quiet");
        assert_eq!(fixture.host.retired_layer_windows(), 1);
    }

    /// A window whose only source is a layer behind overlays has no complete
    /// picture. The refusal happens at subscribe, before any session is
    /// promised, and carries `CAPTURE_UNAVAILABLE` rather than the generic
    /// encoder refusal.
    #[test]
    fn subscribing_to_an_overlay_window_with_only_a_layer_is_refused() {
        let mut fixture = frame_host();
        fixture
            .host
            .handle(V4Event::Window(WindowIpc::Opened(WindowInfo {
                sources: CaptureSources::LAYER,
                has_overlays: true,
                ..catalog_window(9, 1280, 720)
            })));
        fixture.host.handle(control(envelope(&hello())));

        let outputs = fixture
            .host
            .handle(control(envelope(&ControlMessage::Subscribe {
                window: 9,
                profile: profile(),
            })));

        assert_eq!(
            outputs
                .iter()
                .filter_map(|output| match output {
                    V4Output::Control { bytes, .. } => match decode(bytes) {
                        ControlMessage::Error { code, .. } => Some(code),
                        _ => None,
                    },
                    _ => None,
                })
                .collect::<Vec<_>>(),
            vec![errors::CAPTURE_UNAVAILABLE],
            "the main swapchain alone is not a complete picture for an overlay window"
        );
        assert_eq!(fixture.host.session_count(), 0);
    }

    #[test]
    fn a_subscribe_requests_the_window_and_the_last_unsubscribe_cancels_it() {
        let mut fixture = frame_host();
        open(&mut fixture, 1, 1920, 1080);
        subscribe_client(&mut fixture, 1);
        assert_eq!(fixture.host.requested_windows(), vec![1]);

        let outputs = fixture
            .host
            .handle(control(envelope(&ControlMessage::Unsubscribe {
                window: 1,
            })));

        assert!(
            outputs.contains(&V4Output::WindowIpc(WindowIpc::BufferCancel(1))),
            "the last subscriber leaving cancels the window"
        );
        assert!(fixture.host.requested_windows().is_empty());
    }

    /// Closing a window retires its sessions and frees the image the store
    /// held for it, so a later window with the same id starts clean.
    #[test]
    fn a_closed_window_retires_its_sessions_and_releases_its_frame() {
        let mut fixture = frame_host();
        open(&mut fixture, 1, 1920, 1080);
        subscribe_client(&mut fixture, 1);
        fixture.host.handle(composer_event(1, 3, 1920, 1080));
        assert_eq!(fixture.host.session_count(), 1);
        assert!(
            fixture.store.get_matching(1, 3).is_none(),
            "the encoded frame was released"
        );

        // Stand in for frames an in-flight encode still holds: the host drops
        // its own handle when the synchronous encode finishes.
        let first = held_frame(1, 4);
        let second = held_frame(1, 5);
        let first_alive = Arc::clone(&first.alive);
        let second_alive = Arc::clone(&second.alive);
        assert!(fixture.store.insert(Arc::clone(&first)));
        assert!(fixture.store.insert(Arc::clone(&second)));
        drop(first);
        drop(second);

        let outputs = fixture.host.handle(V4Event::Window(WindowIpc::Closed(1)));

        assert!(
            outputs.iter().any(|output| matches!(
                output,
                V4Output::Control { bytes, .. }
                    if matches!(decode(bytes), ControlMessage::WindowClosed(1))
            )),
            "the close is broadcast"
        );
        assert_eq!(fixture.host.session_count(), 0, "its session is retired");
        assert_eq!(fixture.host.window_count(), 0);
        assert!(
            fixture.store.get_matching(1, 4).is_none()
                && fixture.store.get_matching(1, 5).is_none(),
            "the store released every frame of the closed window"
        );
        assert!(
            !first_alive.load(Ordering::SeqCst) && !second_alive.load(Ordering::SeqCst),
            "the images were freed once the store dropped its handles"
        );
    }

    /// nescope restarts window ids and sequences at 1. A store that kept the
    /// previous session's images must not let them leak into the new one.
    #[test]
    fn a_compositor_restart_starts_from_a_clean_frame_store() {
        let mut fixture = frame_host();
        open(&mut fixture, 1, 1920, 1080);
        subscribe_client(&mut fixture, 1);
        fixture.host.handle(composer_event(1, 5, 1920, 1080));
        assert!(
            fixture.store.get_matching(1, 5).is_none(),
            "the encoded frame was released"
        );
        // A frame an in-flight encode still holds must not survive the
        // compositor that produced it.
        assert!(fixture.store.insert(held_frame(1, 5)));
        assert!(fixture.store.get_matching(1, 5).is_some());

        fixture.host.handle(V4Event::CompositorGone);
        assert!(
            fixture.store.get_matching(1, 5).is_none(),
            "the dead session's frames are gone"
        );
        assert_eq!(fixture.host.window_count(), 0);
        assert_eq!(fixture.host.session_count(), 0);

        // A fresh compositor publishes the same id and starts at sequence 1.
        open(&mut fixture, 1, 1920, 1080);
        subscribe_client(&mut fixture, 1);
        let outputs = fixture.host.handle(composer_event(1, 1, 1920, 1080));

        assert_eq!(videos(&outputs), 1, "the restarted sequence encodes");
        assert_eq!(outputs.last(), Some(&ack(1, 1)));
        assert!(
            fixture.store.get_matching(1, 1).is_none(),
            "the new session's frame was encoded and released"
        );
    }

    /// With nobody subscribed there is nothing to import, but the buffer still
    /// has to be released.
    #[test]
    fn a_frame_with_no_subscriber_is_acked_without_being_imported() {
        let mut fixture = frame_host();
        open(&mut fixture, 1, 1920, 1080);

        let outputs = fixture.host.handle(composer_event(1, 2, 1920, 1080));

        assert_eq!(outputs, vec![ack(1, 2)]);
        assert_eq!(
            fixture.importer.state.imports.load(Ordering::SeqCst),
            0,
            "an unsubscribed frame costs no import"
        );
    }

    // ── The source switch ───────────────────────────────────────────────────
    //
    // A window's selected producer can change under a live session: the
    // compositor may stop supplying a buffer the layer can still capture, or
    // the compositor may start supplying one that is more complete than the
    // layer. The session cannot switch branches, so the host retires it and the
    // client re-subscribes; the new session starts on a keyframe. These tests
    // drive the real `HybridFactory` and the real pre-encoded adapter with a
    // stand-in compositor backend, so the branch choice and the keyframe gate
    // are the production ones.

    use crate::v4::hybrid_factory::HybridFactory;
    use crate::v4::pixelforge_encoder::{EncodeBackend, EncodedPicture, PixelforgeFactory};
    use nessession::HostInput;

    const SWITCH_WINDOW: WindowId = 9;
    const NEIGHBOUR_WINDOW: WindowId = 10;

    /// The compositor branch's GPU boundary, replaced by a packet.
    struct StubBackend {
        idr_requests: Arc<AtomicUsize>,
    }

    impl EncodeBackend<TestImage> for StubBackend {
        fn encode(&mut self, _frame: &TestImage) -> Result<EncodedPicture, EncodeError> {
            // Always independently decodable: these tests observe which branch
            // ran, not the compositor's own keyframe policy.
            Ok(EncodedPicture {
                data: vec![0x42],
                keyframe: true,
            })
        }

        fn request_idr(&mut self) {
            self.idr_requests.fetch_add(1, Ordering::SeqCst);
        }

        fn set_bitrate_kbps(&mut self, _kbps: u32) -> Result<(), EncodeError> {
            Ok(())
        }
    }

    /// A catalog host whose factory selects between the compositor and the
    /// layer exactly as production does.
    struct SwitchFixture {
        host: V4Host<TestImage>,
        store: Arc<CompositorFrameStore<TestImage>>,
        /// The layer's slot, held the way the capture loop holds it.
        layer_slot: EncodedSlot,
        /// Compositor encoders the pool made.
        compositor_creates: Arc<AtomicUsize>,
        /// IDR requests the compositor branch forwarded.
        idr_requests: Arc<AtomicUsize>,
        /// Commands the layer branch forwarded to its sink.
        layer_commands: Arc<Mutex<Vec<Command>>>,
    }

    fn switch_host() -> SwitchFixture {
        switch_host_with_layer(capture_format())
    }

    fn switch_host_with_layer(layer_picture: CaptureFormat) -> SwitchFixture {
        let store: Arc<CompositorFrameStore<TestImage>> = Arc::new(CompositorFrameStore::new());
        let compositor_creates = Arc::new(AtomicUsize::new(0));
        let idr_requests = Arc::new(AtomicUsize::new(0));
        let makes = Arc::clone(&compositor_creates);
        let idrs = Arc::clone(&idr_requests);
        let compositor = PixelforgeFactory::with_backend(
            Arc::clone(&store),
            4,
            |_profile| Ok(()),
            move |_profile, _picture, _peak_kbps| {
                makes.fetch_add(1, Ordering::SeqCst);
                Ok(StubBackend {
                    idr_requests: Arc::clone(&idrs),
                })
            },
        );

        let (commands, layer_commands) = RecordingCommands::new();
        let layer = PreEncodedFactory::empty(commands);
        let layer_slot = layer.register(SWITCH_WINDOW, CODEC_ID_H264, layer_picture);

        let sources = Arc::new(SourceMap::new());
        let factory = HybridFactory::new(compositor, layer, Arc::clone(&sources));
        let host = V4Host::new_with_catalog(
            factory,
            Arc::clone(&store),
            Box::new(TestImporter::default()),
            sources,
            V4HostConfig {
                window: 0,
                width: 0,
                height: 0,
                fps: 0,
                codec_id: CODEC_ID_H264,
            },
        );
        SwitchFixture {
            host,
            store,
            layer_slot,
            compositor_creates,
            idr_requests,
            layer_commands,
        }
    }

    fn open_with(fixture: &mut SwitchFixture, window: WindowId, sources: CaptureSources) {
        fixture
            .host
            .handle(V4Event::Window(WindowIpc::Opened(WindowInfo {
                sources,
                has_overlays: false,
                ..catalog_window(window, 1920, 1080)
            })));
    }

    fn change_to(
        fixture: &mut SwitchFixture,
        window: WindowId,
        sources: CaptureSources,
    ) -> Vec<V4Output> {
        fixture
            .host
            .handle(V4Event::Window(WindowIpc::Changed(WindowInfo {
                sources,
                has_overlays: false,
                ..catalog_window(window, 1920, 1080)
            })))
    }

    fn subscribe_window(fixture: &mut SwitchFixture, window: WindowId) {
        let outputs = fixture
            .host
            .handle(control(envelope(&ControlMessage::Subscribe {
                window,
                profile: profile(),
            })));
        assert!(
            outputs.iter().any(|output| matches!(
                output,
                V4Output::Control { bytes, .. }
                    if matches!(decode(bytes), ControlMessage::StreamAssigned { window: assigned, .. } if assigned == window)
            )),
            "window {window} was assigned a stream: {outputs:?}"
        );
    }

    /// Drive one layer capture event into the session layer, the way the frame
    /// path will once it is wired, and count the packets it produced.
    fn feed_layer(fixture: &mut SwitchFixture, window: WindowId, seq: u32) -> usize {
        let outputs = fixture.host.host.handle(HostInput::Frame(CapturedFrame {
            window,
            seq,
            width: 1920,
            height: 1080,
            sent_us: 2_000_000 + u64::from(seq),
            bytes: Vec::new(),
        }));
        outputs
            .iter()
            .filter(|output| matches!(output, HostOutput::Video { .. }))
            .count()
    }

    fn window_changed_to(outputs: &[V4Output], window: WindowId, sources: CaptureSources) -> bool {
        outputs.iter().any(|output| {
            matches!(
                output,
                V4Output::Control { bytes, .. }
                    if matches!(
                        decode(bytes),
                        ControlMessage::WindowChanged(info)
                            if info.id == window && info.sources == sources
                    )
            )
        })
    }

    /// The compositor is preferred while it is complete. When it stops offering
    /// the buffer but the layer still does, the selected source changes under a
    /// live session: that session cannot move branches, so it is retired and the
    /// client's re-subscribe creates the layer session.
    #[test]
    fn losing_compositor_with_layer_available_retires_the_session() {
        let mut fixture = switch_host();
        open_with(
            &mut fixture,
            SWITCH_WINDOW,
            CaptureSources::COMPOSITOR | CaptureSources::LAYER,
        );
        fixture.host.handle(control(envelope(&hello())));
        subscribe_window(&mut fixture, SWITCH_WINDOW);
        assert_eq!(fixture.host.session_count(), 1);
        assert_eq!(
            fixture.compositor_creates.load(Ordering::SeqCst),
            1,
            "the preferred source is the compositor"
        );

        // A Changed that keeps the same selection is not a switch: a metadata
        // update must not cost the client its stream.
        let duplicate = change_to(
            &mut fixture,
            SWITCH_WINDOW,
            CaptureSources::COMPOSITOR | CaptureSources::LAYER,
        );
        assert!(
            error_codes(&duplicate).is_empty(),
            "a same-selection Changed retires nothing: {duplicate:?}"
        );
        assert_eq!(
            fixture.host.session_count(),
            1,
            "the compositor session survives a duplicate Changed"
        );

        let outputs = change_to(&mut fixture, SWITCH_WINDOW, CaptureSources::LAYER);

        assert_eq!(
            error_codes(&outputs),
            vec![errors::CAPTURE_UNAVAILABLE],
            "the watching client is told its session ended"
        );
        assert_eq!(
            fixture.host.session_count(),
            0,
            "the compositor session cannot be moved to the layer"
        );
        assert!(
            outputs.contains(&V4Output::WindowIpc(WindowIpc::BufferCancel(SWITCH_WINDOW))),
            "the old request is cancelled: {outputs:?}"
        );
        assert!(
            window_changed_to(&outputs, SWITCH_WINDOW, CaptureSources::LAYER),
            "WindowChanged carries the new sources as the switch signal"
        );

        // The client follows the catalog change and is attached to the layer.
        subscribe_window(&mut fixture, SWITCH_WINDOW);
        assert_eq!(fixture.host.session_count(), 1);
        assert_eq!(
            fixture.compositor_creates.load(Ordering::SeqCst),
            1,
            "the re-subscribe used the layer branch, not a second compositor encoder"
        );
    }

    /// The mirror case: the compositor starts supplying a complete buffer for a
    /// window the layer was encoding. The layer session holds a slot the new
    /// stream does not come from, so it is retired and the next subscription
    /// takes the compositor branch.
    #[test]
    fn gaining_compositor_with_layer_available_retires_the_layer_session() {
        let mut fixture = switch_host();
        open_with(&mut fixture, SWITCH_WINDOW, CaptureSources::LAYER);
        fixture.host.handle(control(envelope(&hello())));
        fixture.host.handle(V4Event::Window(WindowIpc::LayerStream {
            window: SWITCH_WINDOW,
            pid: 4_242,
            format: layer_format(),
        }));
        subscribe_window(&mut fixture, SWITCH_WINDOW);
        assert_eq!(fixture.host.session_count(), 1);
        assert_eq!(
            fixture.compositor_creates.load(Ordering::SeqCst),
            0,
            "a layer-only window starts on the layer branch"
        );
        assert_eq!(
            *fixture.layer_commands.lock().expect("unpoisoned"),
            vec![Command::Keyframe],
            "the layer branch forwarded the new session's keyframe request"
        );

        let outputs = change_to(
            &mut fixture,
            SWITCH_WINDOW,
            CaptureSources::COMPOSITOR | CaptureSources::LAYER,
        );

        assert_eq!(
            error_codes(&outputs),
            vec![errors::CAPTURE_UNAVAILABLE],
            "the layer session is retired"
        );
        assert_eq!(fixture.host.session_count(), 0);
        assert!(
            outputs.contains(&V4Output::WindowIpc(WindowIpc::BufferCancel(SWITCH_WINDOW))),
            "the layer session's request is cancelled"
        );

        subscribe_window(&mut fixture, SWITCH_WINDOW);
        assert_eq!(fixture.host.session_count(), 1);
        assert_eq!(
            fixture.compositor_creates.load(Ordering::SeqCst),
            1,
            "the re-subscribe created a compositor encoder"
        );
        assert_eq!(
            fixture.idr_requests.load(Ordering::SeqCst),
            1,
            "the compositor branch asked its encoder for an IDR"
        );
    }

    /// A switched session is a new stream. The layer's pre-switch bytes must not
    /// reach it, and it must not emit a delta before a keyframe: the client has
    /// no reference picture from the new source yet.
    #[test]
    fn a_switched_session_waits_for_a_keyframe() {
        let mut fixture = switch_host();
        open_with(&mut fixture, SWITCH_WINDOW, CaptureSources::LAYER);
        fixture.host.handle(control(envelope(&hello())));
        fixture.host.handle(V4Event::Window(WindowIpc::LayerStream {
            window: SWITCH_WINDOW,
            pid: 4_242,
            format: layer_format(),
        }));
        subscribe_window(&mut fixture, SWITCH_WINDOW);

        // The old stream leaves a keyframe in the layer's slot.
        fixture.layer_slot.publish(4, encoded(true));
        assert!(
            feed_layer(&mut fixture, SWITCH_WINDOW, 4) > 0,
            "the layer session is live"
        );

        // Switching to the compositor retires the layer session and must drop
        // the bytes its slot still holds.
        change_to(
            &mut fixture,
            SWITCH_WINDOW,
            CaptureSources::COMPOSITOR | CaptureSources::LAYER,
        );
        assert_eq!(fixture.host.session_count(), 0);
        subscribe_window(&mut fixture, SWITCH_WINDOW);
        assert_eq!(
            fixture.compositor_creates.load(Ordering::SeqCst),
            1,
            "the new session is on the compositor branch"
        );
        assert_eq!(
            fixture.idr_requests.load(Ordering::SeqCst),
            1,
            "the compositor branch asked for an IDR"
        );

        // Back to the layer: a new session on a new stream.
        change_to(&mut fixture, SWITCH_WINDOW, CaptureSources::LAYER);
        subscribe_window(&mut fixture, SWITCH_WINDOW);

        assert_eq!(
            feed_layer(&mut fixture, SWITCH_WINDOW, 4),
            0,
            "the pre-switch keyframe must not open the new session"
        );

        fixture.layer_slot.publish(5, encoded(false));
        assert_eq!(
            feed_layer(&mut fixture, SWITCH_WINDOW, 5),
            0,
            "a delta cannot open a switched session"
        );

        fixture.layer_slot.publish(6, encoded(true));
        assert!(
            feed_layer(&mut fixture, SWITCH_WINDOW, 6) > 0,
            "the first keyframe starts the new session"
        );

        fixture.layer_slot.publish(7, encoded(false));
        assert!(
            feed_layer(&mut fixture, SWITCH_WINDOW, 7) > 0,
            "the gate is open after the keyframe"
        );
    }

    /// One switch, counted end to end: exactly one catalog broadcast, exactly
    /// one cancel of the old request, and exactly one assignment after the
    /// client re-subscribes — on a new stream, gated on a keyframe.
    ///
    /// `WindowChanged` is the only switch signal the wire has: it carries the
    /// new source bits, and the client's answer is a fresh `Subscribe`. The
    /// host must not invent a second broadcast (a metadata update is not a
    /// switch) and must not leave the old request alive, or nescope keeps
    /// exporting a buffer nobody reads.
    #[test]
    fn a_source_switch_emits_window_changed_then_one_re_subscribe() {
        let mut fixture = switch_host();
        open_with(
            &mut fixture,
            SWITCH_WINDOW,
            CaptureSources::COMPOSITOR | CaptureSources::LAYER,
        );
        fixture.host.handle(control(envelope(&hello())));
        subscribe_window(&mut fixture, SWITCH_WINDOW);

        // The old branch is live before the switch: one compositor frame is
        // encoded and delivered under the first stream.
        let before = fixture
            .host
            .handle(composer_event(SWITCH_WINDOW, 1, 1920, 1080));
        assert!(
            videos(&before) > 0,
            "the compositor session delivers a frame before the switch: {before:?}"
        );
        let old_stream = fixture
            .host
            .host
            .session(CLIENT, SWITCH_WINDOW)
            .expect("the compositor session exists")
            .stream_id;

        // The compositor loses its buffer; the layer is still complete.
        let switched = change_to(&mut fixture, SWITCH_WINDOW, CaptureSources::LAYER);

        let changes: Vec<_> = switched
            .iter()
            .filter(|output| {
                matches!(
                    output,
                    V4Output::Control { bytes, .. }
                        if matches!(
                            decode(bytes),
                            ControlMessage::WindowChanged(info) if info.id == SWITCH_WINDOW
                        )
                )
            })
            .collect();
        assert_eq!(
            changes.len(),
            1,
            "exactly one WindowChanged is the switch signal: {switched:?}"
        );
        assert!(
            window_changed_to(&switched, SWITCH_WINDOW, CaptureSources::LAYER),
            "the broadcast carries the source the window moved to"
        );
        assert_eq!(
            switched
                .iter()
                .filter(|output| {
                    matches!(
                        output,
                        V4Output::WindowIpc(WindowIpc::BufferCancel(window))
                            if *window == SWITCH_WINDOW
                    )
                })
                .count(),
            1,
            "exactly one cancel retires the old request: {switched:?}"
        );
        assert!(
            !switched.iter().any(|output| matches!(
                output,
                V4Output::Control { bytes, .. }
                    if matches!(decode(bytes), ControlMessage::StreamAssigned { .. })
            )),
            "the host never assigns a stream without a Subscribe: {switched:?}"
        );
        assert_eq!(
            error_codes(&switched),
            vec![errors::CAPTURE_UNAVAILABLE],
            "the watching client is told its session ended"
        );
        assert_eq!(fixture.host.session_count(), 0);

        // The client follows the catalog change with one re-subscribe.
        let re_subscribed = fixture
            .host
            .handle(control(envelope(&ControlMessage::Subscribe {
                window: SWITCH_WINDOW,
                profile: profile(),
            })));
        let assigned: Vec<_> = re_subscribed
            .iter()
            .filter_map(|output| match output {
                V4Output::Control { bytes, .. } => match decode(bytes) {
                    ControlMessage::StreamAssigned { window, stream, .. }
                        if window == SWITCH_WINDOW =>
                    {
                        Some(stream)
                    }
                    _ => None,
                },
                _ => None,
            })
            .collect();
        assert_eq!(
            assigned.len(),
            1,
            "one re-subscribe produces exactly one assignment: {re_subscribed:?}"
        );
        assert_ne!(
            assigned[0], old_stream,
            "the switched session is a new stream, not the retired one"
        );

        // The new session has no reference picture from the layer yet: a delta
        // is dropped and only a keyframe opens it.
        fixture.layer_slot.publish(1, encoded(false));
        assert_eq!(
            feed_layer(&mut fixture, SWITCH_WINDOW, 1),
            0,
            "a delta cannot be the first frame of the new source"
        );

        fixture.layer_slot.publish(2, encoded(true));
        assert!(
            feed_layer(&mut fixture, SWITCH_WINDOW, 2) > 0,
            "the first keyframe from the layer starts the switched session"
        );
    }

    /// A switch is one window's event. Another window's session, request and
    /// stored frame are untouched by it.
    #[test]
    fn a_source_change_does_not_touch_another_window() {
        let mut fixture = switch_host();
        open_with(
            &mut fixture,
            SWITCH_WINDOW,
            CaptureSources::COMPOSITOR | CaptureSources::LAYER,
        );
        open_with(
            &mut fixture,
            NEIGHBOUR_WINDOW,
            CaptureSources::COMPOSITOR | CaptureSources::LAYER,
        );
        fixture.host.handle(control(envelope(&hello())));
        subscribe_window(&mut fixture, SWITCH_WINDOW);
        subscribe_window(&mut fixture, NEIGHBOUR_WINDOW);
        assert_eq!(fixture.host.session_count(), 2);

        // Both windows have a frame and a request of their own. The host
        // released each encoded frame; stand in for frames an in-flight encode
        // still holds so the switch's release is observable.
        fixture
            .host
            .handle(composer_event(SWITCH_WINDOW, 1, 1920, 1080));
        fixture
            .host
            .handle(composer_event(NEIGHBOUR_WINDOW, 1, 1920, 1080));
        assert!(
            fixture.store.get_matching(SWITCH_WINDOW, 1).is_none(),
            "the switched window's encoded frame was released"
        );
        assert!(
            fixture.store.get_matching(NEIGHBOUR_WINDOW, 1).is_none(),
            "the other window's encoded frame was released"
        );
        assert!(fixture.store.insert(held_frame(SWITCH_WINDOW, 1)));
        assert!(fixture.store.insert(held_frame(NEIGHBOUR_WINDOW, 1)));
        assert_eq!(
            fixture.host.requested_windows(),
            vec![SWITCH_WINDOW, NEIGHBOUR_WINDOW]
        );

        let outputs = change_to(&mut fixture, SWITCH_WINDOW, CaptureSources::LAYER);

        assert_eq!(
            fixture.host.session_count(),
            1,
            "only the switched window's session is retired"
        );
        assert!(
            fixture
                .host
                .host
                .session(CLIENT, NEIGHBOUR_WINDOW)
                .is_some(),
            "the other window's session is live"
        );
        assert!(
            fixture.host.host.session(CLIENT, SWITCH_WINDOW).is_none(),
            "the switched window's session is gone"
        );
        assert_eq!(
            fixture.host.requested_windows(),
            vec![NEIGHBOUR_WINDOW],
            "the other window stays requested"
        );
        assert!(
            outputs.contains(&V4Output::WindowIpc(WindowIpc::BufferCancel(SWITCH_WINDOW))),
            "the switched window's request is cancelled"
        );
        assert!(
            !outputs.contains(&V4Output::WindowIpc(WindowIpc::BufferCancel(
                NEIGHBOUR_WINDOW
            ))),
            "the other window's request is not cancelled"
        );
        assert!(
            fixture.store.get_matching(SWITCH_WINDOW, 1).is_none(),
            "the switched window's old frame is released"
        );
        assert!(
            fixture.store.get_matching(NEIGHBOUR_WINDOW, 1).is_some(),
            "the other window's frame is untouched"
        );
    }

    /// One layer binding at a picture other than the compositor's, for the
    /// geometry a switch must publish.
    fn layer_format_at(width: u32, height: u32) -> LayerFormat {
        LayerFormat {
            width,
            height,
            ..layer_format()
        }
    }

    fn window_changed_geometry(outputs: &[V4Output], window: WindowId) -> Option<(u32, u32, bool)> {
        outputs.iter().find_map(|output| match output {
            V4Output::Control { bytes, .. } => match decode(bytes) {
                ControlMessage::WindowChanged(info) if info.id == window => {
                    Some((info.width, info.height, info.has_overlays))
                }
                _ => None,
            },
            _ => None,
        })
    }

    /// Whether the `CAPTURE_UNAVAILABLE` for `window` is written before its
    /// `WindowChanged`. The in-tree client ignores a catalog change while its
    /// subscription still exists, so the reverse order stalls the switch.
    fn refusal_precedes_catalog(outputs: &[V4Output], window: WindowId) -> bool {
        let refusal = outputs.iter().position(|output| {
            matches!(
                output,
                V4Output::Control { bytes, .. }
                    if matches!(
                        decode(bytes),
                        ControlMessage::Error { code, .. } if code == errors::CAPTURE_UNAVAILABLE
                    )
            )
        });
        let changed = outputs.iter().position(|output| {
            matches!(
                output,
                V4Output::Control { bytes, .. }
                    if matches!(
                        decode(bytes),
                        ControlMessage::WindowChanged(info) if info.id == window
                    )
            )
        });
        matches!((refusal, changed), (Some(refusal), Some(changed)) if refusal < changed)
    }

    /// The refusal must reach the client before the catalog record that asks it
    /// to re-subscribe. Both retirement paths — a switch and a layer
    /// retraction — put it first.
    #[test]
    fn a_switch_refusal_precedes_the_catalog_broadcast() {
        let mut fixture = switch_host();
        open_with(
            &mut fixture,
            SWITCH_WINDOW,
            CaptureSources::COMPOSITOR | CaptureSources::LAYER,
        );
        fixture.host.handle(control(envelope(&hello())));
        subscribe_window(&mut fixture, SWITCH_WINDOW);

        let switched = change_to(&mut fixture, SWITCH_WINDOW, CaptureSources::LAYER);
        assert!(
            refusal_precedes_catalog(&switched, SWITCH_WINDOW),
            "a switch must refuse before it broadcasts: {switched:?}"
        );

        // The layer-retraction path has the same ordering.
        fixture.host.handle(V4Event::Window(WindowIpc::LayerStream {
            window: SWITCH_WINDOW,
            pid: 4_242,
            format: layer_format(),
        }));
        subscribe_window(&mut fixture, SWITCH_WINDOW);
        let retracted = fixture.host.handle(V4Event::Window(WindowIpc::LayerGone {
            window: SWITCH_WINDOW,
        }));
        assert!(
            refusal_precedes_catalog(&retracted, SWITCH_WINDOW),
            "a layer retraction must refuse before it broadcasts: {retracted:?}"
        );
    }

    /// A switch to the layer must publish the layer's own picture, not the
    /// retired compositor's buffer size: the client builds its re-subscribe from
    /// the `WindowChanged` geometry, and the layer cannot encode 1080p when it
    /// announced 720p.
    #[test]
    fn a_switch_to_the_layer_advertises_the_layer_picture() {
        let mut fixture = switch_host_with_layer(CaptureFormat {
            width: 1280,
            height: 720,
            ..capture_format()
        });
        open_with(
            &mut fixture,
            SWITCH_WINDOW,
            CaptureSources::COMPOSITOR | CaptureSources::LAYER,
        );
        fixture.host.handle(control(envelope(&hello())));
        fixture.host.handle(V4Event::Window(WindowIpc::LayerStream {
            window: SWITCH_WINDOW,
            pid: 4_242,
            format: layer_format_at(1280, 720),
        }));
        subscribe_window(&mut fixture, SWITCH_WINDOW);

        // The compositor proves a 1080p buffer before the switch.
        fixture
            .host
            .handle(composer_event(SWITCH_WINDOW, 1, 1920, 1080));
        assert_eq!(fixture.host.session_count(), 1);

        let outputs = change_to(&mut fixture, SWITCH_WINDOW, CaptureSources::LAYER);

        let (width, height, _) = window_changed_geometry(&outputs, SWITCH_WINDOW)
            .expect("the switch broadcasts the new catalog record");
        assert_eq!(
            (width, height),
            (1280, 720),
            "the layer's picture, not the retired compositor's buffer size"
        );
        assert!(
            !fixture.host.buffer_sizes.contains_key(&SWITCH_WINDOW),
            "the stale compositor size is dropped"
        );
        assert_eq!(fixture.host.session_count(), 0);
    }

    /// Overlays make the layer incomplete: the selected source becomes `None`,
    /// so the live layer session is retired and a subscription is refused until
    /// the overlays clear. Clearing them is a fresh `None` -> `LAYER` choice.
    #[test]
    fn a_layer_window_that_gains_overlays_retires_its_session() {
        let mut fixture = switch_host();
        open_with(&mut fixture, SWITCH_WINDOW, CaptureSources::LAYER);
        fixture.host.handle(control(envelope(&hello())));
        fixture.host.handle(V4Event::Window(WindowIpc::LayerStream {
            window: SWITCH_WINDOW,
            pid: 4_242,
            format: layer_format(),
        }));
        subscribe_window(&mut fixture, SWITCH_WINDOW);
        assert_eq!(fixture.host.session_count(), 1);

        let outputs = fixture
            .host
            .handle(V4Event::Window(WindowIpc::Changed(WindowInfo {
                sources: CaptureSources::LAYER,
                has_overlays: true,
                ..catalog_window(SWITCH_WINDOW, 1920, 1080)
            })));

        assert_eq!(
            error_codes(&outputs),
            vec![errors::CAPTURE_UNAVAILABLE],
            "an overlay layer has no complete picture"
        );
        assert_eq!(fixture.host.session_count(), 0);
        assert_eq!(
            window_changed_geometry(&outputs, SWITCH_WINDOW).map(|(_, _, overlays)| overlays),
            Some(true),
            "the catalog says why the source is gone"
        );

        let refused = fixture
            .host
            .handle(control(envelope(&ControlMessage::Subscribe {
                window: SWITCH_WINDOW,
                profile: profile(),
            })));
        assert_eq!(error_codes(&refused), vec![errors::CAPTURE_UNAVAILABLE]);
        assert_eq!(fixture.host.session_count(), 0);

        // Clearing the overlays is a source choice again; the client can be
        // served without another catalog event.
        change_to(&mut fixture, SWITCH_WINDOW, CaptureSources::LAYER);
        subscribe_window(&mut fixture, SWITCH_WINDOW);
        assert_eq!(fixture.host.session_count(), 1);
    }

    /// A repeated `Opened` replaces the catalog record, so it can move the
    /// selected source just as a `Changed` can. The live session is retired and
    /// the next subscription takes the new branch.
    #[test]
    fn a_repeated_open_with_a_new_source_retires_the_session() {
        let mut fixture = switch_host();
        open_with(
            &mut fixture,
            SWITCH_WINDOW,
            CaptureSources::COMPOSITOR | CaptureSources::LAYER,
        );
        fixture.host.handle(control(envelope(&hello())));
        subscribe_window(&mut fixture, SWITCH_WINDOW);
        assert_eq!(fixture.host.session_count(), 1);

        let outputs = fixture
            .host
            .handle(V4Event::Window(WindowIpc::Opened(WindowInfo {
                sources: CaptureSources::LAYER,
                has_overlays: false,
                ..catalog_window(SWITCH_WINDOW, 1920, 1080)
            })));

        assert_eq!(
            error_codes(&outputs),
            vec![errors::CAPTURE_UNAVAILABLE],
            "a repeated open that moves the source retires the session"
        );
        assert_eq!(fixture.host.session_count(), 0);
        assert!(
            window_changed_to(&outputs, SWITCH_WINDOW, CaptureSources::LAYER),
            "the replacement record is broadcast"
        );
    }

    // ── The layer frame path ────────────────────────────────────────────────
    //
    // A layer frame names a pid, not a window. `WindowIpc::LayerStream` is the
    // binding that says whose layer that pid is, and the `SourceMap` is what
    // says whether the window's producer is the layer or the compositor. The
    // route is the map's: a layer frame is published into the window's slot and
    // handed to the sessions only when the map selects `LAYER`, and a
    // compositor frame for that same window is dropped (but acked, because
    // nescope is holding the buffer).

    const LAYER_PID: u32 = 4_242;

    /// The compositor's binding of `pid` to `window`.
    fn bind_layer(fixture: &mut SwitchFixture, window: WindowId, pid: u32) {
        fixture.host.handle(V4Event::Window(WindowIpc::LayerStream {
            window,
            pid,
            format: layer_format(),
        }));
    }

    /// One encoded frame as the capture loop sends it: attributed by sender.
    fn layer_event(pid: u32, seq: u32, keyframe: bool) -> V4Event {
        layer_event_as(pid, seq, CODEC_ID_H264, 1920, 1080, keyframe)
    }

    /// The same, with the codec and picture the layer's datagram actually named.
    fn layer_event_as(
        pid: u32,
        seq: u32,
        codec_id: u16,
        width: u32,
        height: u32,
        keyframe: bool,
    ) -> V4Event {
        V4Event::LayerFrame(LayerCapture {
            pid,
            captured: CapturedFrame {
                // The pid path names no window: the host's map is the authority.
                window: 0,
                seq,
                width,
                height,
                sent_us: 3_000_000 + u64::from(seq),
                bytes: Vec::new(),
            },
            encoded: encoded(keyframe),
            codec_id,
        })
    }

    /// The layer is the window's selected producer: its frame is published
    /// into that window's slot — the same cell the session's encoder reads —
    /// and the session produces the layer's bytes under the capture sequence.
    /// There is no compositor buffer for a layer frame, so no ack is invented.
    #[test]
    fn a_layer_frame_is_published_to_its_window_slot() {
        let mut fixture = switch_host();
        open_with(&mut fixture, SWITCH_WINDOW, CaptureSources::LAYER);
        fixture.host.handle(control(envelope(&hello())));
        bind_layer(&mut fixture, SWITCH_WINDOW, LAYER_PID);
        subscribe_window(&mut fixture, SWITCH_WINDOW);
        assert_eq!(fixture.host.session_count(), 1, "the layer session is live");

        let outputs = fixture.host.handle(layer_event(LAYER_PID, 5, true));

        assert_eq!(
            videos(&outputs),
            encoded(true).data.len(),
            "the layer's bytes reached its window's session: {outputs:?}"
        );
        assert_eq!(
            fixture.layer_slot.newest(),
            Some((5, encoded(true))),
            "the publish landed in the cell the session's encoder holds, under its sequence"
        );
        assert!(
            outputs
                .iter()
                .all(|output| !matches!(output, V4Output::WindowIpc(_))),
            "a layer frame has no compositor buffer to acknowledge: {outputs:?}"
        );
    }

    /// A window the map gives to the compositor has a compositor session. The
    /// layer may still be sending for its pid (a retraction in flight, or a
    /// re-subscribe not yet made); those bytes must not be published into the
    /// slot or encoded under the compositor's session.
    #[test]
    fn a_layer_frame_is_not_sent_to_a_compositor_session() {
        let mut fixture = switch_host();
        open_with(
            &mut fixture,
            SWITCH_WINDOW,
            CaptureSources::COMPOSITOR | CaptureSources::LAYER,
        );
        fixture.host.handle(control(envelope(&hello())));
        bind_layer(&mut fixture, SWITCH_WINDOW, LAYER_PID);
        subscribe_window(&mut fixture, SWITCH_WINDOW);
        assert_eq!(
            fixture.compositor_creates.load(Ordering::SeqCst),
            1,
            "the compositor is the window's selected producer"
        );

        let outputs = fixture.host.handle(layer_event(LAYER_PID, 5, true));

        assert!(
            outputs.is_empty(),
            "the compositor session gets no layer media: {outputs:?}"
        );
        assert_eq!(
            fixture.layer_slot.newest(),
            None,
            "a frame the map does not route is not published anywhere"
        );
    }

    /// The mirror case: a layer-selected window's compositor buffer is not its
    /// picture. It must not be imported or encoded — but nescope holds it until
    /// the ack, so the ack is still the one thing this event returns.
    ///
    /// The buffer is deliberately 720p while the layer announced 1080p: a drop
    /// placed after the catalog's geometry update would broadcast
    /// `WindowChanged(1280x720)` and retire the session, which is exactly what
    /// this must not do.
    #[test]
    fn a_compositor_frame_is_not_sent_to_a_layer_session() {
        let mut fixture = switch_host();
        open_with(&mut fixture, SWITCH_WINDOW, CaptureSources::LAYER);
        fixture.host.handle(control(envelope(&hello())));
        bind_layer(&mut fixture, SWITCH_WINDOW, LAYER_PID);
        subscribe_window(&mut fixture, SWITCH_WINDOW);
        assert_eq!(
            fixture.compositor_creates.load(Ordering::SeqCst),
            0,
            "the layer is the window's selected producer"
        );

        let outputs = fixture
            .host
            .handle(composer_event(SWITCH_WINDOW, 7, 1280, 720));

        assert_eq!(
            videos(&outputs),
            0,
            "a layer-selected window gets no compositor media"
        );
        assert_eq!(
            outputs,
            vec![ack(SWITCH_WINDOW, 7)],
            "the held buffer is still released, and nothing else is emitted"
        );
        assert!(
            !outputs.iter().any(|output| matches!(
                output,
                V4Output::Control { bytes, .. }
                    if matches!(
                        decode(bytes),
                        ControlMessage::WindowChanged(info) if info.id == SWITCH_WINDOW
                    )
            )),
            "a compositor buffer for a layer window does not move the catalog: {outputs:?}"
        );
        assert_eq!(
            fixture.host.session_count(),
            1,
            "the layer session was not retired for a picture it does not use"
        );
        assert!(
            !fixture.host.buffer_sizes.contains_key(&SWITCH_WINDOW),
            "the compositor's size did not become the catalog's"
        );
        assert_eq!(
            fixture
                .host
                .window(SWITCH_WINDOW)
                .map(|info| (info.width, info.height)),
            Some((1920, 1080)),
            "the catalog still advertises the layer's picture"
        );
        assert_eq!(
            fixture
                .host
                .host
                .layer_entry(SWITCH_WINDOW)
                .map(|(_codec_id, picture)| (picture.width, picture.height)),
            Some((1920, 1080)),
            "the layer entry is untouched"
        );
        assert!(
            fixture.store.get_matching(SWITCH_WINDOW, 7).is_none(),
            "the frame was dropped before the import, not stored"
        );
        assert_eq!(fixture.host.import_failures(), 0, "a drop is not a failure");
    }

    /// The layer's entry is the codec promise the client's profile was checked
    /// against. A frame encoded to another codec must not be published into the
    /// window's cell: the session would hand the client bytes its decoder
    /// cannot read.
    #[test]
    fn a_layer_frame_with_another_codec_is_not_published() {
        let mut fixture = switch_host();
        open_with(&mut fixture, SWITCH_WINDOW, CaptureSources::LAYER);
        fixture.host.handle(control(envelope(&hello())));
        bind_layer(&mut fixture, SWITCH_WINDOW, LAYER_PID);
        subscribe_window(&mut fixture, SWITCH_WINDOW);

        let outputs = fixture.host.handle(layer_event_as(
            LAYER_PID,
            5,
            CODEC_ID_H265,
            1920,
            1080,
            true,
        ));

        assert!(
            outputs.is_empty(),
            "another codec is not this window's picture: {outputs:?}"
        );
        assert_eq!(
            fixture.layer_slot.newest(),
            None,
            "nothing was published into the slot"
        );
        assert_eq!(fixture.host.session_count(), 1, "the session stays alive");
        assert_eq!(
            fixture.host.dropped_layer_codec(),
            1,
            "the drop is counted, not logged per frame"
        );
    }

    /// The same gate for the picture: the catalog advertises the entry's size,
    /// so bytes of another size must not be sent under that promise.
    #[test]
    fn a_layer_frame_with_another_picture_is_not_published() {
        let mut fixture = switch_host();
        open_with(&mut fixture, SWITCH_WINDOW, CaptureSources::LAYER);
        fixture.host.handle(control(envelope(&hello())));
        bind_layer(&mut fixture, SWITCH_WINDOW, LAYER_PID);
        subscribe_window(&mut fixture, SWITCH_WINDOW);

        let outputs =
            fixture
                .host
                .handle(layer_event_as(LAYER_PID, 5, CODEC_ID_H264, 1280, 720, true));

        assert!(
            outputs.is_empty(),
            "another picture size is not the advertised window: {outputs:?}"
        );
        assert_eq!(
            fixture.layer_slot.newest(),
            None,
            "nothing was published into the slot"
        );
        assert_eq!(fixture.host.session_count(), 1, "the session stays alive");
        assert_eq!(fixture.host.dropped_layer_picture(), 1);
    }

    /// A pid the compositor never bound names no window, so the frame has
    /// nowhere to go: no slot is written, no session encodes, and the drop is
    /// counted rather than logged per frame.
    #[test]
    fn an_unknown_layer_pid_produces_no_media() {
        let mut fixture = switch_host();
        open_with(&mut fixture, SWITCH_WINDOW, CaptureSources::LAYER);
        fixture.host.handle(control(envelope(&hello())));
        bind_layer(&mut fixture, SWITCH_WINDOW, LAYER_PID);
        subscribe_window(&mut fixture, SWITCH_WINDOW);
        assert_eq!(fixture.host.session_count(), 1);

        let outputs = fixture.host.handle(layer_event(LAYER_PID + 1, 5, true));

        assert!(
            outputs.is_empty(),
            "an unbound pid names no window: {outputs:?}"
        );
        assert_eq!(
            fixture.host.dropped_unknown_layer_pid(),
            1,
            "the unknown pid is counted"
        );
        assert_eq!(
            fixture.layer_slot.newest(),
            None,
            "nothing was published into the window's slot"
        );
    }

    /// The cell is the factory's, not the host's, so a catalog host's
    /// `ClientGone` used to leave a layer window's last picture behind: the
    /// next subscriber's encoder starts from the stream that already ended. The
    /// leaving client's layer windows are cleared once nobody watches them; a
    /// window the client never held is untouched.
    #[test]
    fn a_leaving_client_clears_only_the_layer_cells_it_held() {
        let mut fixture = switch_host();
        open_with(&mut fixture, SWITCH_WINDOW, CaptureSources::LAYER);
        open_with(&mut fixture, NEIGHBOUR_WINDOW, CaptureSources::LAYER);
        fixture.host.handle(control(envelope(&hello())));
        bind_layer(&mut fixture, SWITCH_WINDOW, LAYER_PID);
        bind_layer(&mut fixture, NEIGHBOUR_WINDOW, LAYER_PID + 1);
        subscribe_window(&mut fixture, SWITCH_WINDOW);

        // Both windows have a published frame; only one has a subscriber.
        fixture.host.handle(layer_event(LAYER_PID, 5, true));
        let neighbour = fixture
            .host
            .host
            .layer_slot(NEIGHBOUR_WINDOW)
            .expect("the neighbour's binding registered a cell");
        neighbour.publish(5, encoded(true));
        assert_eq!(fixture.layer_slot.newest(), Some((5, encoded(true))));

        fixture.host.handle(V4Event::ClientGone(CLIENT));

        assert_eq!(
            fixture.layer_slot.newest(),
            None,
            "the window the leaving client watched starts the next session clean"
        );
        assert_eq!(
            neighbour.newest(),
            Some((5, encoded(true))),
            "a window the client never held keeps its cell"
        );
    }

    // ── Input routing (Plan 3B Task 4) ────────────────────────────

    /// One window these tests lease, and another to target by mistake. Input is
    /// routed by the lease table, so a window only has to be catalogued when a
    /// `ControlRequest` must name it; `grant_next` seeds a lease directly.
    const INPUT_WINDOW: WindowId = 11;
    const OTHER_WINDOW: WindowId = 12;
    const VIEWER: ClientId = 2;
    const THIRD: ClientId = 3;

    #[test]
    fn a_viewers_key_is_rejected_with_not_controller() {
        let (mut host, mut input, _seen) = host_with_input_sink();
        accepted(&mut host, CLIENT);
        accepted(&mut host, VIEWER);
        host.input_leases_mut().grant_next(INPUT_WINDOW, CLIENT);

        let outputs = host.handle(control_as(
            VIEWER,
            &ControlMessage::KeyInput(key_at(INPUT_WINDOW, KeyAction::Down)),
        ));

        assert_eq!(
            controls_for(&outputs, VIEWER),
            vec![ControlMessage::InputRejected {
                window: INPUT_WINDOW,
                reason: INPUT_REJECT_NOT_CONTROLLER,
            }],
            "a viewer learns why its key was not applied"
        );
        assert!(
            !outputs
                .iter()
                .any(|output| matches!(output, V4Output::Input(_))),
            "a rejected key never becomes an input frame"
        );
        assert!(
            input.try_recv().is_err(),
            "a rejected key never reaches the input IPC"
        );
    }

    #[test]
    fn a_controllers_key_is_forwarded_with_its_window_id() {
        let (mut host, mut input, _seen) = host_with_input_sink();
        accepted(&mut host, CLIENT);
        host.input_leases_mut().grant_next(INPUT_WINDOW, CLIENT);
        let key = key_at(INPUT_WINDOW, KeyAction::Down);

        let outputs = host.handle(control_as(CLIENT, &ControlMessage::KeyInput(key.clone())));

        let V4Output::Input(targeted) = outputs
            .iter()
            .find(|output| matches!(output, V4Output::Input(_)))
            .expect("the controller's key is an input frame")
        else {
            unreachable!()
        };
        assert_eq!(targeted.window, INPUT_WINDOW);
        assert_eq!(targeted.event, InputMessage::Key(key.clone()));

        let encoded = targeted.encode();
        assert_eq!(encoded[0], INPUT_IPC_VERSION);
        assert_eq!(
            &encoded[1..5],
            &(INPUT_WINDOW as u32).to_le_bytes(),
            "the target window is in the frame"
        );
        assert_eq!(encoded[5], INPUT_IPC_KIND_KEY);
        assert_eq!(
            input.try_recv().expect("the key was published"),
            encoded,
            "nescope receives the same frame the host reported"
        );

        // The key is held so a disconnect can release it.
        assert_eq!(
            host.input_leases().held(CLIENT).collect::<Vec<_>>(),
            vec![InputMessage::Key(KeyInput {
                action: KeyAction::Up,
                modifiers: 0,
                text: None,
                ..key
            })]
        );
    }

    #[test]
    fn a_pointer_motion_for_another_window_is_rejected() {
        let (mut host, mut input, _seen) = host_with_input_sink();
        accepted(&mut host, CLIENT);
        host.input_leases_mut().grant_next(INPUT_WINDOW, CLIENT);

        let outputs = host.handle(control_as(
            CLIENT,
            &ControlMessage::PointerInput(pointer_at_window(OTHER_WINDOW, PointerKind::Motion)),
        ));

        assert_eq!(
            controls_for(&outputs, CLIENT),
            vec![ControlMessage::InputRejected {
                window: OTHER_WINDOW,
                reason: INPUT_REJECT_NO_LEASE,
            }],
            "a controller's pointer does not follow it to another window"
        );
        assert!(
            !outputs
                .iter()
                .any(|output| matches!(output, V4Output::Input(_)))
        );
        assert!(input.try_recv().is_err());
    }

    #[test]
    fn a_disconnect_emits_releases_for_that_connections_keys() {
        let (mut host, mut input, _seen) = host_with_input_sink();
        accepted(&mut host, CLIENT);
        host.input_leases_mut().grant_next(INPUT_WINDOW, CLIENT);
        host.handle(control_as(
            CLIENT,
            &ControlMessage::KeyInput(key_at(INPUT_WINDOW, KeyAction::Down)),
        ));
        // The press itself is not part of this assertion.
        while input.try_recv().is_ok() {}

        let outputs = host.handle(V4Event::ClientGone(CLIENT));

        assert_eq!(
            controls_for(&outputs, CLIENT),
            vec![ControlMessage::ControlReleased {
                window: INPUT_WINDOW,
                reason: CONTROL_RELEASE_DISCONNECT,
            }],
            "the departing controller is told its lease ended"
        );
        let released: Vec<&TargetedInput> = outputs
            .iter()
            .filter_map(|output| match output {
                V4Output::Input(targeted) => Some(targeted),
                _ => None,
            })
            .collect();
        assert_eq!(released.len(), 1, "one held key, one synthetic up");
        assert_eq!(released[0].window, INPUT_WINDOW);
        assert_eq!(
            released[0].event,
            InputMessage::Key(KeyInput {
                action: KeyAction::Up,
                modifiers: 0,
                text: None,
                ..key_at(INPUT_WINDOW, KeyAction::Down)
            })
        );
        assert_eq!(
            input.try_recv().expect("the release reached the input IPC"),
            released[0].encode()
        );
        assert_eq!(host.input_leases().controller(INPUT_WINDOW), None);
    }

    #[test]
    fn a_grant_is_sent_only_to_the_requester_and_controller() {
        let (mut host, _input, _seen) = host_with_input_sink();
        open_window(&mut host, INPUT_WINDOW);
        accepted(&mut host, CLIENT);
        accepted(&mut host, VIEWER);
        host.input_leases_mut().grant_next(INPUT_WINDOW, CLIENT);

        // A viewer asks; only the controller is asked to decide.
        let outputs = host.handle(control_as(
            VIEWER,
            &ControlMessage::ControlRequest {
                window: INPUT_WINDOW,
            },
        ));
        assert_eq!(
            addressed_clients(&outputs),
            vec![CLIENT],
            "the relay goes to the controller, not to every viewer"
        );
        let ControlMessage::ControlRequested { request_id, .. } =
            controls_for(&outputs, CLIENT)[0].clone()
        else {
            panic!("the controller was asked to decide");
        };
        assert!(
            controls_for(&outputs, THIRD).is_empty(),
            "a third viewer sees neither the request nor a grant"
        );

        // The controller hands it over; only the two parties hear about it.
        let outputs = host.handle(control_as(
            CLIENT,
            &ControlMessage::ControlDecision {
                request_id,
                accept: true,
            },
        ));
        assert_eq!(
            controls_for(&outputs, CLIENT),
            vec![ControlMessage::ControlReleased {
                window: INPUT_WINDOW,
                reason: CONTROL_RELEASE_RELEASED,
            }]
        );
        assert_eq!(
            controls_for(&outputs, VIEWER),
            vec![ControlMessage::ControlGranted {
                window: INPUT_WINDOW,
                controller_label: None,
                lease: 2,
            }]
        );
        assert!(
            controls_for(&outputs, THIRD).is_empty(),
            "a grant is not broadcast to watchers"
        );
        assert_eq!(
            addressed_clients(&outputs),
            vec![CLIENT, VIEWER],
            "exactly the old controller and the requester"
        );
    }

    #[test]
    fn a_tick_grants_a_request_after_its_grace() {
        let (mut host, _input, _seen) = host_with_input_sink();
        open_window(&mut host, INPUT_WINDOW);
        accepted(&mut host, VIEWER);

        let outputs = host.handle(control_as(
            VIEWER,
            &ControlMessage::ControlRequest {
                window: INPUT_WINDOW,
            },
        ));
        assert!(
            controls_for(&outputs, VIEWER).is_empty(),
            "an uncontested request waits out the grace period"
        );

        assert!(
            host.tick(2).is_empty(),
            "one second short of the grace grants nothing"
        );
        assert_eq!(
            controls_for(&host.tick(3), VIEWER),
            vec![ControlMessage::ControlGranted {
                window: INPUT_WINDOW,
                controller_label: None,
                lease: 1,
            }],
            "the host's one-second tick is what grants the lease"
        );
        assert!(host.input_leases().may_input(VIEWER, INPUT_WINDOW));
    }

    #[test]
    fn a_lease_request_before_hello_is_refused() {
        let (mut host, _input, _seen) = host_with_input_sink();

        let outputs = host.handle(control_as(
            CLIENT,
            &ControlMessage::ControlRequest { window: WINDOW },
        ));

        let controls = controls_for(&outputs, CLIENT);
        assert_eq!(controls.len(), 1, "one answer to the premature request");
        let ControlMessage::Error { code, .. } = &controls[0] else {
            panic!(
                "a lease before the handshake is a typed refusal, got {:?}",
                controls[0]
            );
        };
        assert_eq!(*code, errors::HANDSHAKE_REQUIRED);
        assert_eq!(
            host.input_leases(),
            &InputLeases::new(),
            "a refused request creates no lease state"
        );
    }

    #[test]
    fn a_lease_request_for_a_window_the_catalog_does_not_hold_is_refused() {
        let (mut host, _input, _seen) = host_with_input_sink();
        accepted(&mut host, CLIENT);

        for _ in 0..3 {
            let outputs = host.handle(control_as(
                CLIENT,
                &ControlMessage::ControlRequest { window: 999 },
            ));
            let controls = controls_for(&outputs, CLIENT);
            let ControlMessage::Error { code, .. } = &controls[0] else {
                panic!(
                    "an unknown window is a typed refusal, got {:?}",
                    controls[0]
                );
            };
            assert_eq!(
                *code,
                errors::UNKNOWN_WINDOW,
                "a request for a never-advertised id uses the subscribe code"
            );
        }

        assert_eq!(
            host.input_leases(),
            &InputLeases::new(),
            "a repeated bad id does not grow the lease table"
        );
    }

    #[test]
    fn a_viewers_release_is_a_logged_no_op() {
        let (mut host, _input, _seen) = host_with_input_sink();
        accepted(&mut host, CLIENT);
        accepted(&mut host, VIEWER);
        host.input_leases_mut().grant_next(INPUT_WINDOW, CLIENT);

        let outputs = host.handle(control_as(
            VIEWER,
            &ControlMessage::ControlReleased {
                window: INPUT_WINDOW,
                reason: CONTROL_RELEASE_RELEASED,
            },
        ));

        assert!(
            outputs.is_empty(),
            "a viewer's release is not a request rejection: {outputs:?}"
        );
        assert!(
            host.input_leases().may_input(CLIENT, INPUT_WINDOW),
            "the real controller still holds the lease"
        );
    }

    #[test]
    fn a_closed_window_releases_its_controllers_held_key_and_button() {
        let (mut host, mut input, _seen) = host_with_input_sink();
        open_window(&mut host, INPUT_WINDOW);
        accepted(&mut host, CLIENT);
        host.input_leases_mut().grant_next(INPUT_WINDOW, CLIENT);
        let key = key_at(INPUT_WINDOW, KeyAction::Down);
        let button = pointer_at_window(INPUT_WINDOW, PointerKind::ButtonDown);
        host.handle(control_as(CLIENT, &ControlMessage::KeyInput(key.clone())));
        host.handle(control_as(CLIENT, &ControlMessage::PointerInput(button)));
        while input.try_recv().is_ok() {}

        let outputs = host.handle(V4Event::Window(WindowIpc::Closed(INPUT_WINDOW)));

        assert!(
            controls_for(&outputs, CLIENT).contains(&ControlMessage::ControlReleased {
                window: INPUT_WINDOW,
                reason: CONTROL_RELEASE_REVOKED,
            }),
            "the closed window's controller is released"
        );
        let released: Vec<&TargetedInput> = outputs
            .iter()
            .filter_map(|output| match output {
                V4Output::Input(targeted) => Some(targeted),
                _ => None,
            })
            .collect();
        assert_eq!(
            released
                .iter()
                .map(|targeted| targeted.event.clone())
                .collect::<Vec<_>>(),
            vec![
                InputMessage::Key(KeyInput {
                    action: KeyAction::Up,
                    modifiers: 0,
                    text: None,
                    ..key
                }),
                InputMessage::Pointer(PointerInput {
                    kind: PointerKind::ButtonUp,
                    ..button
                }),
            ],
            "a key and a button held on the closed window both come up"
        );
        assert_eq!(released.len(), 2, "one release frame per held input");
        for (n, targeted) in released.iter().enumerate() {
            assert_eq!(
                input.try_recv().expect("the release reached the input IPC"),
                targeted.encode(),
                "release {n} is the frame nescope receives"
            );
        }
        assert_eq!(host.input_leases().controller(INPUT_WINDOW), None);
        assert_eq!(host.input_leases().held(CLIENT).count(), 0);
    }

    #[test]
    fn one_host_counter_allocates_request_ids() {
        let (mut host, _input, _seen) = host_with_input_sink();
        open_window(&mut host, INPUT_WINDOW);
        open_window(&mut host, OTHER_WINDOW);
        open_window(&mut host, 13);
        accepted(&mut host, VIEWER);
        accepted(&mut host, THIRD);
        accepted(&mut host, CLIENT);

        host.handle(control_as(
            VIEWER,
            &ControlMessage::ControlRequest {
                window: INPUT_WINDOW,
            },
        ));
        host.handle(control_as(
            THIRD,
            &ControlMessage::ControlRequest {
                window: OTHER_WINDOW,
            },
        ));

        let first = host
            .input_leases()
            .pending(INPUT_WINDOW)
            .expect("the first request is pending")
            .request_id;
        let second = host
            .input_leases()
            .pending(OTHER_WINDOW)
            .expect("the second request is pending")
            .request_id;
        assert_eq!((first, second), (1, 2), "one host-wide counter");

        host.handle(control_as(
            CLIENT,
            &ControlMessage::ControlRequest { window: 13 },
        ));
        assert_eq!(
            host.input_leases()
                .pending(13)
                .expect("the third request is pending")
                .request_id,
            3,
            "a different window still takes the host's next id"
        );
    }

    fn contains(haystack: &[u8], needle: &[u8]) -> bool {
        !needle.is_empty()
            && haystack
                .windows(needle.len())
                .any(|window| window == needle)
    }

    /// A cursor presence names the window it is over and the host's own
    /// connection id, not the zero a client writes. Only viewers of that
    /// window hear it, and the sender does not hear its own pointer back.
    #[test]
    fn a_cursor_presence_is_broadcast_only_to_viewers_of_that_window() {
        const SENDER: ClientId = 5;
        const SAME_WINDOW: ClientId = 9;
        const OTHER_WINDOW: ClientId = 13;

        let mut fixture = frame_host();
        open(&mut fixture, 7, 1920, 1080);
        open(&mut fixture, 8, 1280, 720);
        for (client, window) in [(SENDER, 7), (SAME_WINDOW, 7), (OTHER_WINDOW, 8)] {
            fixture.host.handle(control_as(client, &hello()));
            fixture.host.handle(control_as(
                client,
                &ControlMessage::Subscribe {
                    window,
                    profile: profile(),
                },
            ));
        }

        // The sender is a viewer: it holds no lease, and presence is not input.
        assert!(!fixture.host.input_leases().may_input(SENDER, 7));
        let outputs = fixture.host.handle(control_as(
            SENDER,
            &ControlMessage::CursorPresence(CursorPresence {
                connection: 0,
                window: 7,
                x: 250_000,
                y: 500_000,
                buttons: 0,
                removed: false,
            }),
        ));

        let received = controls_for(&outputs, SAME_WINDOW);
        assert_eq!(received.len(), 1, "the same window's viewer hears it");
        assert_eq!(
            received[0],
            ControlMessage::CursorPresence(CursorPresence {
                connection: SENDER,
                window: 7,
                x: 250_000,
                y: 500_000,
                buttons: 0,
                removed: false,
            }),
            "the host fills its own connection id and relays the position"
        );
        assert!(
            controls_for(&outputs, SENDER).is_empty(),
            "a client does not receive its own cursor"
        );
        assert!(
            controls_for(&outputs, OTHER_WINDOW).is_empty(),
            "a viewer of another window must not see this cursor"
        );
        assert!(
            outputs
                .iter()
                .all(|output| !matches!(output, V4Output::Input(_))),
            "presence is relayed as control traffic, never applied to a seat"
        );
    }

    /// A disconnect removes the cursor from the window's remaining viewers.
    /// The relay entry is not enough: without a removal they would keep a
    /// pointer for a connection that no longer exists.
    #[test]
    fn a_leaving_clients_cursor_is_removed() {
        const LEAVING: ClientId = 3;
        const STAYING: ClientId = 11;

        let mut fixture = frame_host();
        open(&mut fixture, 7, 1920, 1080);
        for client in [LEAVING, STAYING] {
            fixture.host.handle(control_as(client, &hello()));
            fixture.host.handle(control_as(
                client,
                &ControlMessage::Subscribe {
                    window: 7,
                    profile: profile(),
                },
            ));
        }
        fixture.host.handle(control_as(
            LEAVING,
            &ControlMessage::CursorPresence(CursorPresence {
                connection: 0,
                window: 7,
                x: 100_000,
                y: 200_000,
                buttons: 1,
                removed: false,
            }),
        ));

        let outputs = fixture.host.handle(V4Event::ClientGone(LEAVING));

        let received = controls_for(&outputs, STAYING);
        assert_eq!(received.len(), 1, "the remaining viewer is told once");
        match &received[0] {
            ControlMessage::CursorPresence(presence) => {
                assert_eq!(presence.connection, LEAVING);
                assert_eq!(presence.window, 7);
                assert!(presence.removed, "the message says the cursor has left");
                assert_eq!(
                    presence.buttons, 1,
                    "the held-button mask is unchanged by the removal"
                );
            }
            other => panic!("expected a presence removal, got {other:?}"),
        }
        assert!(
            controls_for(&outputs, LEAVING).is_empty(),
            "a departed connection is not addressed"
        );
    }

    /// Presence is per window: one connection may watch two windows and its
    /// cursor on one must not reach the viewers of the other.
    #[test]
    fn cursor_presence_is_not_broadcast_across_windows() {
        const WATCHER: ClientId = 4;
        const SENDER: ClientId = 21;

        let mut fixture = frame_host();
        open(&mut fixture, 7, 1920, 1080);
        open(&mut fixture, 8, 1280, 720);
        fixture.host.handle(control_as(WATCHER, &hello()));
        fixture.host.handle(control_as(
            WATCHER,
            &ControlMessage::Subscribe {
                window: 8,
                profile: profile(),
            },
        ));
        fixture.host.handle(control_as(SENDER, &hello()));
        fixture.host.handle(control_as(
            SENDER,
            &ControlMessage::Subscribe {
                window: 7,
                profile: profile(),
            },
        ));

        let outputs = fixture.host.handle(control_as(
            SENDER,
            &ControlMessage::CursorPresence(CursorPresence {
                connection: 0,
                window: 7,
                x: 1,
                y: 2,
                buttons: 0,
                removed: false,
            }),
        ));

        assert!(
            controls_for(&outputs, WATCHER).is_empty(),
            "a cursor on window 7 must not reach a viewer of window 8"
        );
    }

    /// Unsubscribing ends that connection's cursor on the window: the
    /// remaining viewers must not keep drawing a pointer from a client that
    /// no longer watches it.
    #[test]
    fn unsubscribing_removes_the_cursor_from_the_other_viewers() {
        const LEAVING: ClientId = 6;
        const STAYING: ClientId = 14;

        let mut fixture = frame_host();
        open(&mut fixture, 7, 1920, 1080);
        for client in [LEAVING, STAYING] {
            fixture.host.handle(control_as(client, &hello()));
            fixture.host.handle(control_as(
                client,
                &ControlMessage::Subscribe {
                    window: 7,
                    profile: profile(),
                },
            ));
        }
        fixture.host.handle(control_as(
            LEAVING,
            &ControlMessage::CursorPresence(CursorPresence {
                connection: 0,
                window: 7,
                x: 400_000,
                y: 300_000,
                buttons: 0,
                removed: false,
            }),
        ));

        let outputs = fixture.host.handle(control_as(
            LEAVING,
            &ControlMessage::Unsubscribe { window: 7 },
        ));

        let received = controls_for(&outputs, STAYING);
        let removal = received
            .iter()
            .find_map(|message| match message {
                ControlMessage::CursorPresence(presence) if presence.removed => Some(*presence),
                _ => None,
            })
            .expect("the staying viewer is told the cursor left");
        assert_eq!(removal.connection, LEAVING);
        assert_eq!(removal.window, 7);
        assert!(
            controls_for(&outputs, LEAVING).is_empty(),
            "the unsubscribed client is not addressed"
        );

        // A presence that arrives after the unsubscribe names a window the
        // sender no longer watches, so it is dropped rather than re-created.
        let after = fixture.host.handle(control_as(
            LEAVING,
            &ControlMessage::CursorPresence(CursorPresence {
                connection: 0,
                window: 7,
                x: 1,
                y: 2,
                buttons: 0,
                removed: false,
            }),
        ));
        assert!(
            controls_for(&after, STAYING).is_empty(),
            "an unsubscribed sender cannot bring its cursor back"
        );
    }

    /// A viewer that subscribes after another's pointer has stopped must see
    /// it: the stored latest presence is replayed to the newcomer.
    #[test]
    fn a_new_viewer_is_shown_an_already_stationary_cursor() {
        const SENDER: ClientId = 8;
        const NEWCOMER: ClientId = 16;

        let mut fixture = frame_host();
        open(&mut fixture, 7, 1920, 1080);
        fixture.host.handle(control_as(SENDER, &hello()));
        fixture.host.handle(control_as(
            SENDER,
            &ControlMessage::Subscribe {
                window: 7,
                profile: profile(),
            },
        ));
        fixture.host.handle(control_as(
            SENDER,
            &ControlMessage::CursorPresence(CursorPresence {
                connection: 0,
                window: 7,
                x: 620_000,
                y: 330_000,
                buttons: 0,
                removed: false,
            }),
        ));

        fixture.host.handle(control_as(NEWCOMER, &hello()));
        let outputs = fixture.host.handle(control_as(
            NEWCOMER,
            &ControlMessage::Subscribe {
                window: 7,
                profile: profile(),
            },
        ));

        let replayed = controls_for(&outputs, NEWCOMER)
            .into_iter()
            .find_map(|message| match message {
                ControlMessage::CursorPresence(presence) => Some(presence),
                _ => None,
            })
            .expect("the stationary cursor is replayed");
        assert_eq!(replayed.connection, SENDER);
        assert_eq!((replayed.x, replayed.y), (620_000, 330_000));
        assert!(!replayed.removed);
    }

    /// Motion is coalesced: a second position inside the relay window replaces
    /// the first without a frame, and the idle flush delivers the latest one.
    /// A button change is not motion and is relayed immediately.
    #[test]
    fn cursor_motion_is_coalesced_to_the_latest_position() {
        const SENDER: ClientId = 10;
        const VIEWER: ClientId = 18;

        let mut fixture = frame_host();
        open(&mut fixture, 7, 1920, 1080);
        for client in [SENDER, VIEWER] {
            fixture.host.handle(control_as(client, &hello()));
            fixture.host.handle(control_as(
                client,
                &ControlMessage::Subscribe {
                    window: 7,
                    profile: profile(),
                },
            ));
        }

        let first = fixture.host.handle(control_as(
            SENDER,
            &ControlMessage::CursorPresence(CursorPresence {
                connection: 0,
                window: 7,
                x: 100_000,
                y: 100_000,
                buttons: 0,
                removed: false,
            }),
        ));
        assert_eq!(
            controls_for(&first, VIEWER)
                .iter()
                .filter(|message| matches!(message, ControlMessage::CursorPresence(_)))
                .count(),
            1,
            "the first position is relayed immediately"
        );

        let second = fixture.host.handle(control_as(
            SENDER,
            &ControlMessage::CursorPresence(CursorPresence {
                connection: 0,
                window: 7,
                x: 200_000,
                y: 200_000,
                buttons: 0,
                removed: false,
            }),
        ));
        assert!(
            controls_for(&second, VIEWER).is_empty(),
            "a second position inside the window is coalesced, not sent"
        );

        let flushed = fixture.host.flush_cursor_presence();
        let latest = controls_for(&flushed, VIEWER)
            .into_iter()
            .find_map(|message| match message {
                ControlMessage::CursorPresence(presence) => Some(presence),
                _ => None,
            })
            .expect("the idle flush sends the latest position");
        assert_eq!((latest.x, latest.y), (200_000, 200_000));

        let pressed = fixture.host.handle(control_as(
            SENDER,
            &ControlMessage::CursorPresence(CursorPresence {
                connection: 0,
                window: 7,
                x: 300_000,
                y: 300_000,
                buttons: 1,
                removed: false,
            }),
        ));
        assert_eq!(
            controls_for(&pressed, VIEWER)
                .iter()
                .filter(|message| matches!(message, ControlMessage::CursorPresence(_)))
                .count(),
            1,
            "a button change bypasses the motion interval"
        );
    }

    // ── Frame ownership and acks ─────────────────────────────────────────────
    //
    // The compositor path encodes on a worker per session, so the frame's
    // readers outlive the call that imported it. The host holds the frame's
    // store entry and owes exactly one `BufferAck` when the last reader is
    // gone. These tests drive the workers by hand: a stub takes frames, and
    // the test decides when — and whether — each session finishes.

    use std::collections::VecDeque;

    use nessession::{EncodeWorkerFactory, EncodeWorkerHandle, WorkerResult, WorkerSubmit};

    /// One stub session worker: it takes frames and reports completions only
    /// when a test asks, so ack ordering is provable without a GPU or a thread.
    #[derive(Default)]
    struct StubWorkerState {
        /// Frames this worker took and has not finished, newest last.
        pending: Mutex<Vec<CapturedFrame>>,
        /// Completions waiting for the host to drain.
        results: Mutex<VecDeque<WorkerResult>>,
        /// Refuse every submission, as a stopped or finished worker does.
        refuse: AtomicBool,
        /// The worker was asked to stop and has ended.
        stopped: AtomicBool,
        /// The worker is stuck inside an encode: a stop request does not end
        /// it, so a shutdown has to abandon it.
        stuck: AtomicBool,
        /// Keyframe requests this worker was asked for.
        keyframes: AtomicUsize,
    }

    impl StubWorkerState {
        /// Take the frame a worker holds for `seq` out of its pending slot.
        fn take(&self, seq: u32) -> CapturedFrame {
            let mut pending = self.pending.lock().expect("unpoisoned");
            let index = pending
                .iter()
                .position(|frame| frame.seq == seq)
                .unwrap_or_else(|| panic!("the worker holds no frame {seq}"));
            pending.remove(index)
        }

        /// Complete `seq` with one encoded packet, as a finished encode does.
        fn finish(&self, seq: u32) {
            let frame = self.take(seq);
            self.results
                .lock()
                .expect("unpoisoned")
                .push_back(WorkerResult::Encoded {
                    frame,
                    encoded: vec![EncodedFrame {
                        data: vec![vec![0x5a]],
                        keyframe: true,
                    }],
                });
        }

        /// Report `seq` as an encoder failure.
        fn fail(&self, seq: u32) {
            let frame = self.take(seq);
            self.results
                .lock()
                .expect("unpoisoned")
                .push_back(WorkerResult::Failed {
                    frame,
                    error: EncodeError::Failed {
                        reason: "stub encoder failed the frame".to_owned(),
                    },
                });
        }

        /// Post a release for `seq` without taking it: a duplicate or late
        /// completion, which the host must ignore rather than ack twice.
        fn release_late(&self, seq: u32) {
            self.results
                .lock()
                .expect("unpoisoned")
                .push_back(WorkerResult::Released {
                    frame: captured(seq),
                });
        }

        /// Whether the worker still holds `seq`.
        fn holds(&self, seq: u32) -> bool {
            self.pending
                .lock()
                .expect("unpoisoned")
                .iter()
                .any(|frame| frame.seq == seq)
        }

        fn refuse_submits(&self) {
            self.refuse.store(true, Ordering::SeqCst);
        }

        /// Stay inside an encode forever: a stop request does not end this
        /// worker, which is what makes a shutdown hit its deadline.
        fn stick(&self) {
            self.stuck.store(true, Ordering::SeqCst);
        }

        /// How many keyframes this worker was asked for.
        fn keyframes(&self) -> usize {
            self.keyframes.load(Ordering::SeqCst)
        }
    }

    struct StubWorker {
        state: Arc<StubWorkerState>,
    }

    impl EncodeWorkerHandle for StubWorker {
        fn submit(&self, frame: CapturedFrame) -> WorkerSubmit {
            if self.state.refuse.load(Ordering::SeqCst) || self.state.stopped.load(Ordering::SeqCst)
            {
                // A refusal hands the frame back untouched: the session never
                // held it and must report a release, never a queue.
                return WorkerSubmit::Refused(frame);
            }
            let mut pending = self.state.pending.lock().expect("unpoisoned");
            // One in flight and one waiting: a second submission replaces the
            // waiting frame, exactly as `EncodeWorker` does.
            if let Some(replaced) = pending.pop() {
                pending.push(frame);
                return WorkerSubmit::Replaced(replaced);
            }
            pending.push(frame);
            WorkerSubmit::Queued
        }

        fn try_result(&self) -> Option<WorkerResult> {
            self.state.results.lock().expect("unpoisoned").pop_front()
        }

        fn set_bitrate_kbps(&self, _kbps: u32) -> Result<(), EncodeError> {
            Ok(())
        }

        fn request_keyframe(&self) -> Result<(), EncodeError> {
            self.state.keyframes.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn shutdown(&mut self) -> Vec<WorkerResult> {
            self.state.stopped.store(true, Ordering::SeqCst);
            let mut results: Vec<WorkerResult> =
                std::mem::take(&mut *self.state.results.lock().expect("unpoisoned"))
                    .into_iter()
                    .collect();
            for frame in std::mem::take(&mut *self.state.pending.lock().expect("unpoisoned")) {
                results.push(WorkerResult::Released { frame });
            }
            results
        }

        fn request_stop(&mut self) {
            // A stuck worker is the case a deadline exists for: it was asked
            // to stop and is still inside its encode.
            if !self.state.stuck.load(Ordering::SeqCst) {
                self.state.stopped.store(true, Ordering::SeqCst);
            }
        }

        fn is_finished(&self) -> bool {
            self.state.stopped.load(Ordering::SeqCst)
        }
    }

    /// The factory a stub host installs: it records every worker it handed out
    /// so a test can name the session it wants to finish.
    #[derive(Default, Clone)]
    struct StubWorkers {
        workers: Arc<Mutex<Vec<Arc<StubWorkerState>>>>,
    }

    impl StubWorkers {
        /// The worker created for the `index`th session, in subscribe order.
        fn worker(&self, index: usize) -> Arc<StubWorkerState> {
            Arc::clone(
                self.workers
                    .lock()
                    .expect("unpoisoned")
                    .get(index)
                    .unwrap_or_else(|| panic!("no worker {index} was created")),
            )
        }

        fn len(&self) -> usize {
            self.workers.lock().expect("unpoisoned").len()
        }
    }

    impl EncodeWorkerFactory for StubWorkers {
        fn create(
            &mut self,
            _encoder: Box<dyn FrameEncoder>,
            _window: WindowId,
        ) -> Result<Box<dyn EncodeWorkerHandle>, EncodeError> {
            let state = Arc::new(StubWorkerState::default());
            self.workers
                .lock()
                .expect("unpoisoned")
                .push(Arc::clone(&state));
            Ok(Box::new(StubWorker { state }))
        }
    }

    impl FrameFixture {
        /// The stub workers this fixture installed.
        fn workers(&self) -> StubWorkers {
            self.workers
                .clone()
                .expect("this fixture does not run the async encode path")
        }

        /// The `index`th session's worker.
        fn worker(&self, index: usize) -> Arc<StubWorkerState> {
            self.workers().worker(index)
        }
    }

    /// Handshake and subscribe `client` to `window` on a fixture that may hold
    /// more than one client.
    fn subscribe_as(fixture: &mut FrameFixture, client: ClientId, window: WindowId) {
        fixture.host.handle(control_as(client, &hello()));
        let outputs = fixture.host.handle(control_as(
            client,
            &ControlMessage::Subscribe {
                window,
                profile: profile(),
            },
        ));
        assert!(
            outputs.iter().any(|output| matches!(
                output,
                V4Output::Control { bytes, .. }
                    if matches!(decode(bytes), ControlMessage::StreamAssigned { window: assigned, .. } if assigned == window)
            )),
            "client {client} was assigned a stream for window {window}: {outputs:?}"
        );
    }

    /// The acks one event produced, in order.
    fn acks(outputs: &[V4Output]) -> Vec<(WindowId, u32)> {
        outputs
            .iter()
            .filter_map(|output| match output {
                V4Output::WindowIpc(WindowIpc::BufferAck { window, seq }) => Some((*window, *seq)),
                _ => None,
            })
            .collect()
    }

    /// Two sessions encode one frame: neither finish acks it, the first holds
    /// the ack back and the second releases it — once.
    #[test]
    fn a_frame_is_acked_only_after_the_last_holder_releases_it() {
        let mut fixture = async_frame_host();
        open(&mut fixture, 1, 1920, 1080);
        subscribe_as(&mut fixture, CLIENT, 1);
        subscribe_as(&mut fixture, 2, 1);
        assert_eq!(fixture.workers().len(), 2, "one worker per session");

        let dispatched = fixture.host.handle(composer_event(1, 7, 1920, 1080));
        assert!(
            acks(&dispatched).is_empty(),
            "two sessions still hold the frame: {dispatched:?}"
        );
        assert_eq!(videos(&dispatched), 0, "no encode has finished yet");
        assert_eq!(fixture.host.frames_in_flight(), 1);

        fixture.worker(0).finish(7);
        let first = fixture.host.poll_encode_results();
        assert_eq!(videos(&first), 1, "the fast client's frame is sent now");
        assert!(
            acks(&first).is_empty(),
            "one reader is still encoding: {first:?}"
        );
        assert_eq!(
            fixture.host.frames_in_flight(),
            1,
            "the frame stays held for the slow session"
        );
        assert!(
            fixture.store.get_matching(1, 7).is_some(),
            "the store keeps the frame the slow worker still reads"
        );

        fixture.worker(1).finish(7);
        let second = fixture.host.poll_encode_results();
        assert_eq!(videos(&second), 1);
        assert_eq!(
            acks(&second),
            vec![(1, 7)],
            "the last release is what acknowledges the buffer"
        );
        assert_eq!(
            second.last(),
            Some(&ack(1, 7)),
            "and the ack follows the media it released"
        );
        assert_eq!(fixture.host.frames_in_flight(), 0);
        assert!(
            fixture.store.get_matching(1, 7).is_none(),
            "the store drops the frame with its last reader"
        );
    }

    /// A window nobody watches is acknowledged in the call that imported it:
    /// nescope holds the buffer whether or not a client wants the picture.
    #[test]
    fn a_frame_with_no_subscriber_is_acked_at_once() {
        let mut fixture = async_frame_host();
        open(&mut fixture, 1, 1920, 1080);

        let outputs = fixture.host.handle(composer_event(1, 7, 1920, 1080));

        assert_eq!(outputs, vec![ack(1, 7)], "the buffer is released at once");
        assert_eq!(fixture.host.frames_in_flight(), 0);
        assert_eq!(
            fixture.importer.state.imports.load(Ordering::SeqCst),
            0,
            "nothing is imported for a window with no reader"
        );
        assert_eq!(
            fixture.workers().len(),
            0,
            "no session means no worker to dispatch to"
        );
    }

    /// A worker that refuses the frame never held it, so its release must not
    /// leave a holder behind — and must not free a frame twice.
    #[test]
    fn a_refused_submit_leaves_no_phantom_holder() {
        let mut fixture = async_frame_host();
        open(&mut fixture, 1, 1920, 1080);
        subscribe_as(&mut fixture, CLIENT, 1);
        fixture.worker(0).refuse_submits();

        let outputs = fixture.host.handle(composer_event(1, 7, 1920, 1080));

        assert_eq!(
            acks(&outputs),
            vec![(1, 7)],
            "a frame no worker took is free the moment it was dispatched: {outputs:?}"
        );
        assert_eq!(fixture.host.frames_in_flight(), 0);
        assert_eq!(
            fixture.host.ignored_encode_results(),
            1,
            "the refusal's release named a frame the tracker never counted in"
        );
        assert!(fixture.store.get_matching(1, 7).is_none());
    }

    /// A release for a frame that was already acked is ignored and counted: a
    /// duplicate completion cannot acknowledge the buffer a second time.
    #[test]
    fn a_late_release_cannot_ack_a_frame_twice() {
        let mut fixture = async_frame_host();
        open(&mut fixture, 1, 1920, 1080);
        subscribe_as(&mut fixture, CLIENT, 1);

        fixture.host.handle(composer_event(1, 7, 1920, 1080));
        fixture.worker(0).finish(7);
        let finished = fixture.host.poll_encode_results();
        assert_eq!(acks(&finished), vec![(1, 7)]);

        fixture.worker(0).release_late(7);
        let late = fixture.host.poll_encode_results();

        assert!(
            late.is_empty(),
            "the frame is finished; a second release produces nothing: {late:?}"
        );
        assert_eq!(fixture.host.frames_in_flight(), 0);
        assert_eq!(fixture.host.ignored_encode_results(), 1);
    }

    /// A newer frame replaces the one still waiting in the worker, and the
    /// replaced frame is released — and acknowledged — immediately, not when
    /// the replacement finishes.
    #[test]
    fn a_replaced_pending_frame_is_acked_at_once() {
        let mut fixture = async_frame_host();
        open(&mut fixture, 1, 1920, 1080);
        subscribe_as(&mut fixture, CLIENT, 1);

        assert!(acks(&fixture.host.handle(composer_event(1, 7, 1920, 1080))).is_empty());
        let replaced = fixture.host.handle(composer_event(1, 8, 1920, 1080));

        assert_eq!(
            acks(&replaced),
            vec![(1, 7)],
            "the replaced frame's buffer is free at once: {replaced:?}"
        );
        assert_eq!(fixture.host.frames_in_flight(), 1);
        assert!(
            fixture.store.get_matching(1, 7).is_none(),
            "the replaced frame left the store with its ack"
        );
        assert!(
            fixture.worker(0).holds(8),
            "the newer frame is the one the worker is encoding"
        );
    }

    /// Capture runs ahead of a slow session: two more frames arrive while the
    /// worker is still encoding the first, and each one replaces the frame that
    /// was waiting. Only the newest is left, every replaced frame is released
    /// and acknowledged once, and no replacement asks for a keyframe — the
    /// encoder's reference chain only ever sees the frames it encodes.
    #[test]
    fn captures_during_one_encode_leave_only_the_newest_and_ack_each_replaced_frame_once() {
        let mut fixture = async_frame_host();
        open(&mut fixture, 1, 1920, 1080);
        subscribe_as(&mut fixture, CLIENT, 1);
        let keyframes = fixture.worker(0).keyframes();
        assert_eq!(keyframes, 1, "the new session asked for its first keyframe");

        let first = fixture.host.handle(composer_event(1, 7, 1920, 1080));
        assert!(
            acks(&first).is_empty(),
            "the worker took frame 7: {first:?}"
        );
        assert_eq!(fixture.host.frames_in_flight(), 1);

        // Two frames while 7 is in flight: 8 replaces 7, 9 replaces 8.
        let second = fixture.host.handle(composer_event(1, 8, 1920, 1080));
        assert_eq!(
            acks(&second),
            vec![(1, 7)],
            "the replaced frame is free at once: {second:?}"
        );
        let third = fixture.host.handle(composer_event(1, 9, 1920, 1080));
        assert_eq!(
            acks(&third),
            vec![(1, 8)],
            "the second replaced frame is acked once, not twice: {third:?}"
        );

        assert_eq!(
            fixture.host.frames_in_flight(),
            1,
            "only the newest frame is still held"
        );
        assert!(
            fixture.worker(0).holds(9),
            "the newest frame is the one waiting for the encoder"
        );
        assert!(
            !fixture.worker(0).holds(7) && !fixture.worker(0).holds(8),
            "neither replaced frame is still in the worker"
        );
        assert!(
            fixture.store.get_matching(1, 7).is_none()
                && fixture.store.get_matching(1, 8).is_none(),
            "a replaced frame leaves the store with its ack"
        );
        assert!(
            fixture.store.get_matching(1, 9).is_some(),
            "the newest frame stays in the store for its encode"
        );
        assert_eq!(
            fixture.worker(0).keyframes(),
            keyframes,
            "replacing a captured frame never forces a keyframe"
        );

        fixture.worker(0).finish(9);
        let finished = fixture.host.poll_encode_results();
        assert_eq!(videos(&finished), 1, "the newest frame encodes once");
        assert_eq!(
            acks(&finished),
            vec![(1, 9)],
            "the encoded frame is acknowledged after its reader is done"
        );
        assert_eq!(fixture.host.frames_in_flight(), 0);
        assert_eq!(
            fixture.host.ignored_encode_results(),
            0,
            "every release named a frame the tracker still counted"
        );
    }

    /// Two frames during one in-flight encode: the first is replaced and acked
    /// immediately, and the second is what the worker encodes.
    #[test]
    fn two_captures_during_one_encode_ack_the_replaced_frame_once() {
        let mut fixture = async_frame_host();
        open(&mut fixture, 1, 1920, 1080);
        subscribe_as(&mut fixture, CLIENT, 1);

        fixture.host.handle(composer_event(1, 7, 1920, 1080));
        let replaced = fixture.host.handle(composer_event(1, 8, 1920, 1080));

        assert_eq!(acks(&replaced), vec![(1, 7)]);
        assert_eq!(fixture.host.frames_in_flight(), 1);
        assert!(fixture.worker(0).holds(8));

        fixture.worker(0).finish(8);
        let finished = fixture.host.poll_encode_results();
        assert_eq!(videos(&finished), 1);
        assert_eq!(acks(&finished), vec![(1, 8)]);
        assert_eq!(
            fixture.host.frames_in_flight(),
            0,
            "nothing is left held after the newest frame's ack"
        );
    }

    /// A session whose encode fails twice is retired on its own: its hold is
    /// released and the other session's frame is untouched until it finishes.
    #[test]
    fn a_failed_session_releases_only_its_own_hold() {
        let mut fixture = async_frame_host();
        open(&mut fixture, 1, 1920, 1080);
        subscribe_as(&mut fixture, CLIENT, 1);
        subscribe_as(&mut fixture, 2, 1);

        fixture.host.handle(composer_event(1, 7, 1920, 1080));
        assert_eq!(fixture.host.session_count(), 2);

        fixture.worker(0).fail(7);
        let first = fixture.host.poll_encode_results();
        assert!(
            acks(&first).is_empty(),
            "the failing session's retry still holds the frame: {first:?}"
        );
        assert_eq!(
            fixture.host.session_count(),
            2,
            "a first failure replaces the encoder instead of retiring the session"
        );

        // The replacement is the third worker; the retry of the same frame
        // fails there, which is the point of no return for that session.
        assert!(fixture.worker(2).holds(7), "the retry went to a new worker");
        fixture.worker(2).fail(7);
        let second = fixture.host.poll_encode_results();
        assert_eq!(
            fixture.host.session_count(),
            1,
            "only the failing session was retired"
        );
        assert!(
            acks(&second).is_empty(),
            "the other session still reads the frame: {second:?}"
        );
        assert!(
            controls_for(&second, CLIENT)
                .iter()
                .any(|message| matches!(message, ControlMessage::Error { .. })),
            "the retired client is told its encode failed: {second:?}"
        );

        fixture.worker(1).finish(7);
        let last = fixture.host.poll_encode_results();
        assert_eq!(
            acks(&last),
            vec![(1, 7)],
            "the surviving session's release is the one that acks"
        );
    }

    /// A close mid-encode releases the held frame and acks it exactly once;
    /// the stopped worker's own release does not ack it a second time.
    #[test]
    fn a_close_mid_encode_acks_the_frame_once() {
        let mut fixture = async_frame_host();
        open(&mut fixture, 1, 1920, 1080);
        subscribe_as(&mut fixture, CLIENT, 1);
        fixture.host.handle(composer_event(1, 7, 1920, 1080));
        assert_eq!(fixture.host.frames_in_flight(), 1);

        let closed = fixture.host.handle(V4Event::Window(WindowIpc::Closed(1)));

        assert_eq!(
            acks(&closed),
            vec![(1, 7)],
            "a closed window's held buffer is released exactly once: {closed:?}"
        );
        assert_eq!(fixture.host.frames_in_flight(), 0);
        assert!(fixture.store.get_matching(1, 7).is_none());

        // The worker's release was reported by the session's shutdown in the
        // same call; a repeated close has nothing left to acknowledge.
        let again = fixture.host.handle(V4Event::Window(WindowIpc::Closed(1)));
        assert!(acks(&again).is_empty(), "no second ack: {again:?}");
        assert_eq!(fixture.host.ignored_encode_results(), 0);
    }

    /// A source switch releases the frame the old producer's session held: the
    /// retired session cannot finish it, and the compositor must get the buffer
    /// back. The release that session reports later is ignored, not acked
    /// twice.
    #[test]
    fn a_source_switch_acks_the_frame_the_old_producer_held() {
        let mut fixture = async_frame_host();
        open(&mut fixture, 1, 1920, 1080);
        subscribe_as(&mut fixture, CLIENT, 1);
        fixture.host.handle(composer_event(1, 7, 1920, 1080));
        assert_eq!(fixture.host.frames_in_flight(), 1);

        let switched = fixture
            .host
            .handle(V4Event::Window(WindowIpc::Changed(WindowInfo {
                sources: CaptureSources::NONE,
                ..catalog_window(1, 1920, 1080)
            })));

        assert_eq!(
            acks(&switched),
            vec![(1, 7)],
            "the retired session's frame is acked by the switch: {switched:?}"
        );
        assert_eq!(fixture.host.frames_in_flight(), 0);
        assert_eq!(fixture.host.session_count(), 0);
        assert!(fixture.store.get_matching(1, 7).is_none());

        // The retired session's own release reaches the host on the next
        // drain, after the frame was already acked: it is counted, never sent.
        let later = fixture.host.poll_encode_results();
        assert!(acks(&later).is_empty(), "no second ack: {later:?}");
        assert_eq!(fixture.host.ignored_encode_results(), 1);
    }

    /// A compositor restart acknowledges every frame it was holding, once, and
    /// leaves no entry for the next compositor's sequence space.
    #[test]
    fn a_compositor_restart_acks_every_held_frame_once() {
        let mut fixture = async_frame_host();
        open(&mut fixture, 1, 1920, 1080);
        open(&mut fixture, 2, 1920, 1080);
        subscribe_as(&mut fixture, CLIENT, 1);
        subscribe_as(&mut fixture, CLIENT, 2);
        fixture.host.handle(composer_event(1, 7, 1920, 1080));
        fixture.host.handle(composer_event(2, 7, 1920, 1080));
        assert_eq!(
            fixture.host.frames_in_flight(),
            2,
            "one held frame per window, both still encoding"
        );

        let gone = fixture.host.handle(V4Event::CompositorGone);

        let mut acked = acks(&gone);
        acked.sort_unstable();
        assert_eq!(
            acked,
            vec![(1, 7), (2, 7)],
            "every frame of the dead compositor is acked once: {gone:?}"
        );
        assert_eq!(fixture.host.frames_in_flight(), 0);
        assert!(fixture.store.get_matching(1, 7).is_none());
        assert!(fixture.store.get_matching(2, 7).is_none());
    }

    /// Shutdown ends the sessions, releases the frames they still hold and
    /// acks each one exactly once.
    #[test]
    fn shutdown_acks_every_held_frame_once() {
        let mut fixture = async_frame_host();
        open(&mut fixture, 1, 1920, 1080);
        subscribe_as(&mut fixture, CLIENT, 1);
        fixture.host.handle(composer_event(1, 7, 1920, 1080));
        assert_eq!(fixture.host.session_count(), 1);

        let outputs = fixture.host.shutdown();

        assert_eq!(
            acks(&outputs),
            vec![(1, 7)],
            "shutdown releases the buffer it was still holding: {outputs:?}"
        );
        assert_eq!(fixture.host.session_count(), 0);
        assert_eq!(fixture.host.frames_in_flight(), 0);
        assert!(
            acks(&fixture.host.shutdown()).is_empty(),
            "a second shutdown acks nothing"
        );
    }

    /// A worker that finishes inside the shutdown deadline is drained like a
    /// close: its frame is encoded, sent and acknowledged. A worker that is
    /// still inside its encode when the deadline passes is abandoned, and its
    /// frame is deliberately **not** acknowledged — the encoder may still be
    /// reading that buffer, and closing the compositor connection is what
    /// releases it.
    #[test]
    fn shutdown_acks_a_finished_workers_frame_and_leaves_an_abandoned_one_unacked() {
        let mut fixture = async_frame_host();
        open(&mut fixture, 1, 1920, 1080);
        open(&mut fixture, 2, 1920, 1080);
        subscribe_as(&mut fixture, CLIENT, 1);
        subscribe_as(&mut fixture, 2, 2);
        assert_eq!(fixture.workers().len(), 2, "one worker per session");

        fixture.host.handle(composer_event(1, 7, 1920, 1080));
        fixture.host.handle(composer_event(2, 7, 1920, 1080));
        assert_eq!(fixture.host.frames_in_flight(), 2);
        // Window 1's encode is done and its result is waiting; window 2's
        // worker is stuck inside its encode and will never return.
        fixture.worker(0).finish(7);
        fixture.worker(1).stick();

        let started = std::time::Instant::now();
        let outputs = fixture.host.shutdown();
        let elapsed = started.elapsed();

        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "shutdown is bounded, not a join of a stuck encode: {elapsed:?}"
        );
        assert_eq!(
            videos(&outputs),
            0,
            "a closing session's last encode is not sent to a connection that is going away: {outputs:?}"
        );
        assert_eq!(
            acks(&outputs),
            vec![(1, 7)],
            "the finished worker's frame is acked once: {outputs:?}"
        );
        assert_eq!(
            fixture.host.abandoned_encode_workers(),
            1,
            "the stuck worker was detached instead of joined"
        );
        assert_eq!(
            fixture.host.session_count(),
            0,
            "every session ends even when a worker is abandoned"
        );
        assert_eq!(
            fixture.host.frames_in_flight(),
            1,
            "the abandoned frame is still held, so it cannot be acked again"
        );
        assert!(
            fixture.store.get_matching(2, 7).is_some(),
            "the abandoned worker's image is not released under it"
        );
        assert!(
            acks(&fixture.host.shutdown()).is_empty(),
            "a second shutdown does not ack the abandoned frame either"
        );
        assert_eq!(fixture.host.abandoned_encode_workers(), 1);
    }

    /// A completion that arrives after its frame was already acknowledged is
    /// ignored and counted, even when it is drained by the shutdown.
    #[test]
    fn a_late_completion_drained_by_shutdown_is_ignored_and_counted() {
        let mut fixture = async_frame_host();
        open(&mut fixture, 1, 1920, 1080);
        subscribe_as(&mut fixture, CLIENT, 1);

        fixture.host.handle(composer_event(1, 7, 1920, 1080));
        fixture.worker(0).finish(7);
        let finished = fixture.host.poll_encode_results();
        assert_eq!(acks(&finished), vec![(1, 7)]);
        assert_eq!(fixture.host.frames_in_flight(), 0);

        // The worker reports the same frame once more; the shutdown drains it.
        fixture.worker(0).release_late(7);
        let outputs = fixture.host.shutdown();

        assert!(
            acks(&outputs).is_empty(),
            "the frame was already acked: {outputs:?}"
        );
        assert_eq!(
            fixture.host.ignored_encode_results(),
            1,
            "the late release named a frame the tracker had already finished"
        );
        assert_eq!(fixture.host.frames_in_flight(), 0);
        assert_eq!(fixture.host.abandoned_encode_workers(), 0);
    }

    /// A layer host has no worker: shutdown ends its inline sessions at once
    /// and reports nothing, exactly as before the compositor path existed.
    #[test]
    fn a_layer_hosts_shutdown_ends_its_inline_sessions_without_waiting() {
        let (mut host, _seen) = host();
        host.handle(control(envelope(&hello())));
        host.handle(control(envelope(&subscribe())));
        assert_eq!(host.session_count(), 1);

        let started = std::time::Instant::now();
        let outputs = host.shutdown();

        assert!(
            outputs.is_empty(),
            "an inline session holds no buffer to ack: {outputs:?}"
        );
        assert!(
            started.elapsed() < ENCODE_SHUTDOWN_BOUND,
            "no worker means no deadline to wait for"
        );
        assert_eq!(host.session_count(), 0);
        assert_eq!(host.abandoned_encode_workers(), 0);
        assert_eq!(host.frames_in_flight(), 0);
    }

    /// The 2A layer host never installs a worker: its frames arrive already
    /// encoded, are handled inline, and carry no compositor buffer to ack.
    #[test]
    fn the_layer_path_keeps_encoding_inline() {
        let (mut host, _seen) = host();
        assert!(
            !host.host.async_encode(),
            "a layer host encodes on its own loop, not on a worker"
        );
        host.handle(control(envelope(&hello())));
        host.handle(control(envelope(&subscribe())));

        let outputs = host.handle(V4Event::Frame {
            captured: captured(SEQ),
            encoded: encoded(true),
            codec_id: CODEC_ID_H264,
        });

        assert_eq!(videos(&outputs), encoded(true).data.len());
        assert!(
            acks(&outputs).is_empty(),
            "a layer frame holds no compositor buffer: {outputs:?}"
        );
        assert_eq!(host.frames_in_flight(), 0);
    }

    /// An encoder that blocks until the test lets it go, so a completion can be
    /// made to arrive only after the owner loop is already waiting for one.
    struct GateEncoder {
        gate: Arc<(Mutex<bool>, std::sync::Condvar)>,
        encodes: Arc<AtomicUsize>,
    }

    impl FrameEncoder for GateEncoder {
        fn encode(&mut self, _frame: &CapturedFrame) -> Result<Vec<EncodedFrame>, EncodeError> {
            let (lock, wake) = &*self.gate;
            let mut open = lock.lock().expect("unpoisoned");
            while !*open {
                open = wake.wait(open).expect("unpoisoned");
            }
            self.encodes.fetch_add(1, Ordering::SeqCst);
            Ok(vec![EncodedFrame {
                data: vec![vec![0x33]],
                keyframe: true,
            }])
        }

        fn set_bitrate_kbps(&mut self, _kbps: u32) -> Result<(), EncodeError> {
            Ok(())
        }
    }

    struct GateFactory {
        gate: Arc<(Mutex<bool>, std::sync::Condvar)>,
        encodes: Arc<AtomicUsize>,
    }

    impl EncoderFactory for GateFactory {
        /// The worker-wake test moves this encoder to a real worker, so it
        /// must say it may leave the host loop.
        fn wants_worker(&self, _window: WindowId) -> bool {
            true
        }

        fn create(
            &mut self,
            _profile: &ClientProfile,
            _window: WindowId,
        ) -> Result<Box<dyn FrameEncoder>, EncodeError> {
            Ok(Box::new(GateEncoder {
                gate: Arc::clone(&self.gate),
                encodes: Arc::clone(&self.encodes),
            }))
        }
    }

    /// A worker's completion is what wakes the owner loop: the wait does not
    /// complete on its own, and the drain that follows it produces the frame's
    /// media and its ack.
    #[tokio::test(flavor = "current_thread")]
    async fn a_worker_completion_wakes_the_owner_loop() {
        let store: Arc<CompositorFrameStore<TestImage>> = Arc::new(CompositorFrameStore::new());
        let importer = TestImporter::default();
        let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let encodes = Arc::new(AtomicUsize::new(0));
        let mut host = V4Host::new_with_catalog(
            GateFactory {
                gate: Arc::clone(&gate),
                encodes: Arc::clone(&encodes),
            },
            Arc::clone(&store),
            Box::new(importer),
            Arc::new(SourceMap::new()),
            V4HostConfig {
                window: 0,
                width: 0,
                height: 0,
                fps: 0,
                codec_id: CODEC_ID_H264,
            },
        );
        host.enable_worker_encodes();
        host.handle(V4Event::Window(WindowIpc::Opened(catalog_window(
            1, 1920, 1080,
        ))));
        host.handle(control(envelope(&hello())));
        host.handle(control(envelope(&ControlMessage::Subscribe {
            window: 1,
            profile: profile(),
        })));

        let dispatched = host.handle(composer_event(1, 7, 1920, 1080));
        assert!(
            dispatched.is_empty(),
            "the frame is held while its worker encodes: {dispatched:?}"
        );
        assert_eq!(host.frames_in_flight(), 1);

        // A real wake, not a polling interval: nothing has completed, so the
        // wait must not return by itself.
        assert!(
            tokio::time::timeout(Duration::from_millis(50), host.encode_ready())
                .await
                .is_err(),
            "the wake does not fire before a worker has a completion"
        );

        // Let the worker's encode return; it posts the completion and raises
        // the host's wake from its own thread.
        {
            let (lock, wake) = &*gate;
            *lock.lock().expect("unpoisoned") = true;
            wake.notify_all();
        }

        tokio::time::timeout(Duration::from_secs(5), host.encode_ready())
            .await
            .expect("a worker completion wakes the owner loop");

        let outputs = host.poll_encode_results();
        assert_eq!(
            videos(&outputs),
            1,
            "the completion is turned into media on the owner loop: {outputs:?}"
        );
        assert_eq!(acks(&outputs), vec![(1, 7)]);
        assert_eq!(encodes.load(Ordering::SeqCst), 1);
        assert_eq!(host.frames_in_flight(), 0);
    }

    /// A hybrid host with worker encodes must not move a layer window's
    /// encoder off the loop: the worker dispatch reads the compositor store,
    /// and a layer window's frame was never imported there. The layer session
    /// stays direct, sends the bytes it was given, and owes no `BufferAck`
    /// because nescope holds no buffer for a layer frame.
    #[test]
    fn a_layer_window_on_a_worker_host_still_encodes_inline_and_is_never_acked() {
        use crate::v4::hybrid_factory::HybridFactory;
        use crate::v4::pixelforge_encoder::{EncodeBackend, EncodedPicture, PixelforgeFactory};

        const LAYER_WINDOW: WindowId = 21;
        const PID: u32 = 9001;

        /// A compositor backend this test never runs: the window is on the
        /// layer branch.
        struct UnusedBackend;

        impl EncodeBackend<TestImage> for UnusedBackend {
            fn encode(&mut self, _frame: &TestImage) -> Result<EncodedPicture, EncodeError> {
                Ok(EncodedPicture {
                    data: b"compositor packet".to_vec(),
                    keyframe: true,
                })
            }

            fn request_idr(&mut self) {}

            fn set_bitrate_kbps(&mut self, _kbps: u32) -> Result<(), EncodeError> {
                Ok(())
            }
        }

        let store: Arc<CompositorFrameStore<TestImage>> = Arc::new(CompositorFrameStore::new());
        let importer = TestImporter::default();
        let sources = Arc::new(SourceMap::new());
        let factory = HybridFactory::new(
            PixelforgeFactory::with_backend(
                Arc::clone(&store),
                8,
                |_profile| Ok(()),
                |_profile, _picture, _peak| Ok(UnusedBackend),
            ),
            PreEncodedFactory::empty(RecordingCommands::default()),
            Arc::clone(&sources),
        );
        let mut host = V4Host::new_with_catalog(
            factory,
            Arc::clone(&store),
            Box::new(importer),
            sources,
            V4HostConfig {
                window: 0,
                width: 0,
                height: 0,
                fps: 0,
                codec_id: CODEC_ID_H264,
            },
        );
        host.enable_worker_encodes();
        assert!(
            host.host.async_encode(),
            "the host has the worker path installed; only the window decides"
        );

        host.handle(V4Event::Window(WindowIpc::Opened(WindowInfo {
            sources: CaptureSources::LAYER,
            ..catalog_window(LAYER_WINDOW, 1920, 1080)
        })));
        host.handle(V4Event::Window(WindowIpc::LayerStream {
            window: LAYER_WINDOW,
            pid: PID,
            format: layer_format(),
        }));

        host.handle(control(envelope(&hello())));
        let assigned = host.handle(control(envelope(&ControlMessage::Subscribe {
            window: LAYER_WINDOW,
            profile: profile(),
        })));
        assert!(
            assigned.iter().any(|output| matches!(
                output,
                V4Output::Control { bytes, .. }
                    if matches!(decode(bytes), ControlMessage::StreamAssigned { window, .. } if window == LAYER_WINDOW)
            )),
            "the layer window got a stream: {assigned:?}"
        );

        let outputs = host.handle(V4Event::LayerFrame(LayerCapture {
            pid: PID,
            captured: CapturedFrame {
                window: UNMAPPED_WINDOW,
                seq: SEQ,
                width: 1920,
                height: 1080,
                sent_us: 1_000_000 + u64::from(SEQ),
                bytes: Vec::new(),
            },
            encoded: EncodedFrame {
                data: vec![vec![0x77, 0x88]],
                keyframe: true,
            },
            codec_id: CODEC_ID_H264,
        }));

        assert_eq!(
            videos(&outputs),
            1,
            "the layer session encoded its own frame on the host loop: {outputs:?}"
        );
        assert!(
            acks(&outputs).is_empty(),
            "a layer frame takes no compositor buffer and owes no ack: {outputs:?}"
        );
        assert_eq!(
            host.frames_in_flight(),
            0,
            "a layer frame never enters the compositor frame holds"
        );
    }

    /// A resize retires the sessions of the old picture in the middle of the
    /// frame path. The retire stops the session's worker and queues the frame
    /// it still held as a release; that release must be drained before the
    /// no-subscriber return, or the old buffer is never acknowledged. Exactly
    /// one ack names the old sequence.
    #[test]
    fn a_resize_retire_drains_the_old_frames_release_exactly_once() {
        let mut fixture = async_frame_host();
        open(&mut fixture, 1, 1920, 1080);
        subscribe_as(&mut fixture, CLIENT, 1);

        let dispatched = fixture.host.handle(composer_event(1, 7, 1920, 1080));
        assert!(
            acks(&dispatched).is_empty(),
            "the worker still holds the old frame: {dispatched:?}"
        );
        assert!(
            fixture.workers().worker(0).holds(7),
            "the old-size frame is in the worker"
        );
        assert_eq!(fixture.host.frames_in_flight(), 1);

        let resized = fixture.host.handle(composer_event(1, 8, 2560, 1440));

        let old_acks: Vec<(WindowId, u32)> = acks(&resized)
            .into_iter()
            .filter(|(_, seq)| *seq == 7)
            .collect();
        assert_eq!(
            old_acks,
            vec![(1, 7)],
            "the retired session's release acks the old frame exactly once: {resized:?}"
        );
        assert_eq!(
            acks(&resized),
            vec![(1, 7), (1, 8)],
            "the old release comes out with the unclaimed resize frame: {resized:?}"
        );
        assert_eq!(
            fixture.host.session_count(),
            0,
            "the old-picture session is retired"
        );
        assert_eq!(
            fixture.host.frames_in_flight(),
            0,
            "no frame is left held after the drain"
        );
        assert!(
            acks(&fixture.host.poll_encode_results()).is_empty(),
            "the release is not acknowledged again on a later drain"
        );
    }

    /// A resize with two sessions native to the window: one negotiated the old
    /// picture and holds a frame, the other already negotiated the new one and
    /// survives the retire. The event produces a catalog change, the retired
    /// session's release and its ack, and the surviving session's dispatch —
    /// all of them must come out together. A shadowing dispatch used to drop
    /// the first two, leaving the old buffer unacknowledged and the client
    /// without the new catalog size.
    #[test]
    fn a_two_session_resize_keeps_the_catalog_change_and_the_retired_release() {
        let mut fixture = async_frame_host();
        open(&mut fixture, 1, 1920, 1080);
        subscribe_as(&mut fixture, CLIENT, 1);

        // The old-picture session takes a 1920 frame and holds it.
        let dispatched = fixture.host.handle(composer_event(1, 7, 1920, 1080));
        assert!(
            acks(&dispatched).is_empty(),
            "the encode worker still holds the old frame: {dispatched:?}"
        );
        assert!(fixture.worker(0).holds(7), "the old frame is in flight");

        // A second client subscribes at the size the resize will commit, before
        // the buffer arrives. Its session is not tied to the old picture.
        fixture.host.handle(control_as(2, &hello_at(2560, 1440)));
        let assigned = fixture.host.handle(control_as(
            2,
            &ControlMessage::Subscribe {
                window: 1,
                profile: profile_at(2560, 1440),
            },
        ));
        assert!(
            assigned.iter().any(|output| matches!(
                output,
                V4Output::Control { bytes, .. }
                    if matches!(decode(bytes), ControlMessage::StreamAssigned { window: 1, .. })
            )),
            "the new-size session is assigned: {assigned:?}"
        );
        assert_eq!(fixture.workers().len(), 2, "one worker per session");

        // The 2560 frame retires the 1920 session (releasing frame 7) while the
        // 2560 session takes frame 8. WindowChanged, the release ack and the
        // dispatch all belong to this one event.
        let resized = fixture.host.handle(composer_event(1, 8, 2560, 1440));

        assert!(
            resized.iter().any(|output| matches!(
                output,
                V4Output::Control { bytes, .. }
                    if matches!(decode(bytes), ControlMessage::WindowChanged(info)
                        if info.id == 1 && info.width == 2560 && info.height == 1440)
            )),
            "the catalog change survives the dispatch: {resized:?}"
        );
        assert_eq!(
            acks(&resized),
            vec![(1, 7)],
            "the retired session's old frame is released and acked once: {resized:?}"
        );
        assert_eq!(
            fixture.host.session_count(),
            1,
            "only the new-picture session survives the retire"
        );
        assert!(
            fixture.worker(1).holds(8),
            "the surviving session took the new frame"
        );
        assert!(
            !fixture.worker(0).holds(7),
            "the retired worker let the old frame go"
        );
        assert_eq!(
            fixture.host.window(1).map(|info| (info.width, info.height)),
            Some((2560, 1440)),
            "the catalog records the committed buffer size"
        );
    }
}
