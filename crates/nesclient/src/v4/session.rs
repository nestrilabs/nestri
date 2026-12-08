//! The v4 client session: catalog, subscriptions, streams and feedback.
//!
//! See the [module docs](super) for the shape. This file is the state machine:
//! [`ClientSession::handle`] takes one control message or one media datagram
//! and returns the messages the transport should send and the media the
//! presentation should receive.

use std::collections::{HashMap, HashSet};
use std::fmt;

use nesprotocol::v4::WireError;
use nesprotocol::v4::audio::AudioStreamDescriptor;
use nesprotocol::v4::clock::ClockProbe;
use nesprotocol::v4::control::{AUDIO_WINDOW, ClientProfile, ControlMessage, DecodedControl};
use nesprotocol::v4::errors::{
    ENCODE_FAILED, ENCODER_BUDGET_EXHAUSTED, ENCODER_REFUSED, HANDSHAKE_REQUIRED, INVALID_BITRATE,
    INVALID_PROFILE, PROFILE_LOCKED, UNKNOWN_WINDOW, UNSUPPORTED_WIRE_VERSION,
};
use nesprotocol::v4::fec::FecParams;
use nesprotocol::v4::ids::{StreamId, WIRE_VERSION, WindowId};
use nesprotocol::v4::input::{CONTROL_RELEASE_RELEASED, InputMode, KeyInput, PointerInput};
use nesprotocol::v4::media::{
    FEC_EXT_TAG, MediaHeader, MediaKind, StreamDescriptor, decode_fec_extension,
    decode_media_datagram,
};
use nesprotocol::v4::report::{PathKind, ReceiverReport, StreamSample};
use nesprotocol::v4::wire::decode_envelope;

use super::catalog::WindowCatalog;

/// Something the client could not accept.
///
/// The only refusal this layer owns is a wire refusal in a *control* message.
/// A control kind this build does not know is not an error (it is ignored), a
/// datagram for an unassigned stream is not an error (it is counted), and a
/// malformed media datagram is dropped and counted rather than ending the
/// session. What is left is a known control message whose bytes do not decode.
#[derive(Debug, PartialEq, Eq)]
pub enum ClientError {
    /// A known control message did not decode.
    Wire(WireError),
}

impl fmt::Display for ClientError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Wire(error) => write!(out, "v4 wire: {error}"),
        }
    }
}

impl std::error::Error for ClientError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Wire(error) => Some(error),
        }
    }
}

impl From<WireError> for ClientError {
    fn from(error: WireError) -> Self {
        Self::Wire(error)
    }
}

/// One thing the transport handed to the session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientInput {
    /// One complete control envelope, exactly as it arrived on the reliable
    /// stream.
    ControlBytes(Vec<u8>),
    /// One complete media datagram, header included.
    MediaDatagram(Vec<u8>),
}

/// One input event for a selected window.
///
/// The variant carries the window, so the session can refuse input for a
/// window this client never selected before it becomes a control message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputMessage {
    /// One keyboard event.
    Key(KeyInput),
    /// One pointer event.
    Pointer(PointerInput),
}

impl InputMessage {
    /// The window this event targets.
    pub const fn window(&self) -> WindowId {
        match self {
            Self::Key(key) => key.window,
            Self::Pointer(pointer) => pointer.window,
        }
    }
}

/// One thing the session wants sent or shown.
///
/// The control variants are messages for the host; `Frame` and `Audio` are for
/// the local decoder. No media bytes are ever wrapped in a control message:
/// media leaves here as payload, and control leaves as its own variants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientOutput {
    /// The handshake, emitted once before any subscription.
    ///
    /// The client core owns the handshake: [`ClientSession::hello`] returns
    /// this the first time and nothing after, so the transport never has to
    /// remember whether the host was greeted.
    Hello {
        /// The wire version this client speaks.
        version: u16,
        /// The feature mask this client implements.
        features: u64,
        /// The profile this session negotiated.
        profile: ClientProfile,
    },
    /// Ask the host for a window at this profile.
    Subscribe {
        /// The selected window.
        window: WindowId,
        /// The negotiated profile. Never changes for the session.
        profile: ClientProfile,
    },
    /// Stop asking for a window.
    Unsubscribe {
        /// The window being dropped.
        window: WindowId,
    },
    /// Ask for a new bitrate target on a window's stream.
    ///
    /// Only the target moves; the profile does not.
    BitrateUpdate {
        /// The window whose stream changes.
        window: WindowId,
        /// The requested target in kbit/s.
        kbps: u32,
    },
    /// Ask the host for a keyframe on one assigned stream.
    ///
    /// Emitted only when the subscription already holds a stream id: a request
    /// for an assignment that has not arrived would name nothing the host can
    /// route. It changes no profile and no target.
    RequestKeyframe {
        /// The window whose stream should start with a keyframe.
        window: WindowId,
        /// The stream the host assigned to that window.
        stream: StreamId,
    },
    /// One video datagram, routed to its window.
    ///
    /// The header and extension area travel with the payload so a later
    /// reassembly or FEC layer sees `frame_seq`, the packet index/count, the
    /// keyframe/repair flags and the per-frame [`FEC_EXT_TAG`] bytes exactly as
    /// they arrived. `data` is only the payload after those bytes.
    ///
    /// [`FEC_EXT_TAG`]: nesprotocol::v4::media::FEC_EXT_TAG
    Frame {
        /// The window the stream belongs to.
        window: WindowId,
        /// The stream the datagram named.
        stream: StreamId,
        /// The validated fixed header.
        header: MediaHeader,
        /// The extension area, `header.ext_len` bytes. Not parsed here.
        extensions: Vec<u8>,
        /// The datagram payload.
        data: Vec<u8>,
    },
    /// One audio datagram. Audio is one mix for the session and has no window.
    Audio {
        /// The audio stream the datagram named.
        stream: StreamId,
        /// The validated fixed header.
        header: MediaHeader,
        /// The extension area, `header.ext_len` bytes. Not parsed here.
        extensions: Vec<u8>,
        /// The datagram payload.
        data: Vec<u8>,
    },
    /// A receiver report built by [`ClientSession::report`].
    ///
    /// The core makes no decision from it and schedules nothing; a caller asks
    /// for a report when it has evidence to send.
    Feedback(ReceiverReport),
    /// A clock probe built by [`ClientSession::clock_probe`] or completed by
    /// [`ClientSession::complete_clock_probe`].
    ///
    /// The core has no clock: the caller supplies the timestamp.
    ClockProbe(ClockProbe),
    /// A caller-owned control message passed through unchanged.
    ///
    /// The intended constructors are [`ClientSession::send_input`],
    /// [`ClientSession::request_control`], [`ClientSession::decide_control`],
    /// [`ClientSession::release_control`] and [`ClientSession::input_hello`];
    /// a caller that already holds a `ControlMessage` may also build the
    /// variant directly. The transport writes it as one control envelope on the
    /// same reliable control stream as every other control variant. It is never
    /// a media carrier.
    Control(ControlMessage),
}

/// A window this client has selected.
///
/// The subscription is created when a selected window is open; the stream stays
/// `None` until the host assigns one. That is what makes "wait for
/// `StreamAssigned`" explicit rather than inferred from a stream map entry.
/// Selection itself is caller intent and survives the window closing, so a
/// selected window that opens again is subscribed again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subscription {
    /// The selected window.
    pub window: WindowId,
    /// The profile sent with the subscribe and held for the session.
    pub profile: ClientProfile,
    /// The stream the host assigned, if it has.
    pub stream: Option<StreamId>,
    /// The last bitrate target this client asked for.
    pub requested_kbps: u32,
}

/// One FEC interval: the data packets of one frame in one FEC group.
///
/// Packet indexes restart at zero for every FEC group, and a frame's groups are
/// numbered, so the missing-run tracker walks one interval at a time and only
/// compares indexes that belong together. A packet with no FEC extension is an
/// unprotected interval of its own: its group is `None`, which no wire group
/// value can equal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BurstInterval {
    /// The frame these packet indexes belong to.
    frame_seq: u32,
    /// The FEC group they belong to; `None` for a packet with no extension.
    group: Option<u32>,
    /// `K`, the data packet count the group announced. Indexes at or past it
    /// are repair packets and are not part of a missing run.
    data_packets: u16,
    /// The highest data index seen in this interval.
    last_index: u16,
}

/// Whether `a` is newer than `b` in wrapping `frame_seq`/`group` space.
///
/// Sequence numbers are 32-bit and wrap. Comparing as signed differences puts
/// `0` after `u32::MAX` and treats a late packet from the previous frame as old
/// instead of "4 billion frames away". Half the space is the horizon: the
/// client never has that many frames in flight.
fn is_newer(a: u32, b: u32) -> bool {
    a.wrapping_sub(b) as i32 > 0
}

/// Whether `next` can be a later FEC group than `current` within one frame.
///
/// Groups are serial numbers like frames, so the same half-space rule orders
/// them. An interval that switches between protected and unprotected packets
/// has no common numbering; the switch is treated as a later interval so it
/// closes the one being walked rather than silently dropping packets.
fn group_is_later(current: Option<u32>, next: Option<u32>) -> bool {
    match (current, next) {
        (Some(current), Some(next)) => is_newer(next, current),
        _ => true,
    }
}

/// One assigned stream and what it has delivered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamState {
    /// The stream id media headers carry.
    pub stream: StreamId,
    /// The window a video stream shows. `None` for the session audio mix.
    pub window: Option<WindowId>,
    /// The descriptor the host assigned.
    pub descriptor: StreamDescriptor,
    /// Datagrams routed for this stream.
    pub datagrams: u64,
    /// Data packets received on this stream.
    ///
    /// A data packet is one that carries a slice of its frame — `packet_index`
    /// below the group's `data_packets`, or any packet of an unprotected
    /// frame. Repair packets are excluded: they carry no frame payload, so
    /// counting them as received would make a lossy stream look healthy. This
    /// is the number a report sends as `received_packets`.
    pub received_data_packets: u64,
    /// Data packets known lost on this stream, cumulative.
    ///
    /// Filled by the client's FEC path through
    /// [`ClientSession::note_lost_packets`]: a data packet FEC rebuilt is lost
    /// even though its bytes were reconstructed, and an abandoned frame loses
    /// every data packet it never received. Repair packets never count.
    pub lost_packets: u64,
    /// Payload bytes routed for this stream.
    pub bytes: u64,
    /// Distinct `frame_seq` values seen on this stream.
    pub frames: u64,
    /// The last `frame_seq` counted, so a multi-packet frame counts once.
    pub last_frame_seq: Option<u32>,
    /// The longest consecutive run of missing data packet indexes since the
    /// last report, in packets.
    ///
    /// Repair packets are not counted: they carry no frame payload of their
    /// own, so losing them is not a run a decoder has to wait out. Building a
    /// report reads this and starts the next interval at zero.
    pub longest_burst: u16,
    /// Data packets rebuilt by FEC recovery.
    ///
    /// Cumulative since the stream was assigned. Client FEC recovery populates
    /// it through [`ClientSession::note_repaired_packets`]; a packet recovered
    /// more than once is counted once per successful recovery.
    pub repaired_packets: u64,
    /// Frames abandoned because a FEC group could not be completed.
    ///
    /// Cumulative since the stream was assigned. Client FEC recovery populates
    /// it through [`ClientSession::note_unrecoverable_frame`]; until then it
    /// stays zero.
    pub unrecoverable_frames: u64,
    /// The FEC interval whose data packet indexes the burst tracker is walking.
    ///
    /// `None` until a data packet has been seen, and therefore also after an
    /// interval closes: a group that only ever sent repair packets leaves no
    /// interval behind, so its loss is never reported as a run.
    burst: Option<BurstInterval>,
}

impl StreamState {
    /// Account one received data packet in the missing-run tracker.
    ///
    /// Packet indexes are scoped to a FEC interval — one frame in one FEC
    /// group, or one unprotected frame — so the tracker only opens, advances
    /// and closes whole intervals. Closing an interval counts the data packets
    /// it announced past the highest index seen as one missing tail. Within an
    /// interval, a data packet above the highest index seen leaves a run of
    /// `index - last - 1` packets behind it. Duplicates and reordered packets
    /// below that high-water mark do not grow a run, because the packets they
    /// would fill were already counted as missing.
    ///
    /// Only data packets count. `packet_index >= data_packets` is a repair
    /// packet and is ignored: a frame whose data all arrived reports no burst
    /// however many repairs were lost, and a group whose first arrival is a
    /// repair packet opens no interval at all.
    ///
    /// Frames and groups are serial numbers. A packet from an older frame is
    /// ignored, because closing the current interval on a straggler would
    /// report the newer frame as finished and fabricate its tail. Within one
    /// frame a newer group closes the interval being walked and an older group
    /// is ignored for the same reason.
    fn note_packet(&mut self, header: &MediaHeader, fec: Option<&FecParams>) {
        let data_packets = fec.map_or(header.packet_count, |fec| fec.data_packets);
        if header.packet_index >= data_packets {
            return;
        }

        let group = fec.map(|fec| fec.group);
        let Some(current) = self.burst else {
            self.open_burst(header, group, data_packets);
            return;
        };

        if current.frame_seq != header.frame_seq {
            if !is_newer(header.frame_seq, current.frame_seq) {
                return;
            }
            self.close_burst();
            self.open_burst(header, group, data_packets);
            return;
        }

        if current.group != group {
            if !group_is_later(current.group, group) {
                return;
            }
            self.close_burst();
            self.open_burst(header, group, data_packets);
            return;
        }

        if header.packet_index <= current.last_index {
            return;
        }
        let missing = header.packet_index - current.last_index - 1;
        self.longest_burst = self.longest_burst.max(missing);
        self.burst = Some(BurstInterval {
            last_index: header.packet_index,
            ..current
        });
    }

    /// Start walking a new interval at the packet that opened it.
    ///
    /// A first data packet above index zero leaves its prefix missing: the
    /// packets before it in this group were never seen.
    fn open_burst(&mut self, header: &MediaHeader, group: Option<u32>, data_packets: u16) {
        self.longest_burst = self.longest_burst.max(header.packet_index);
        self.burst = Some(BurstInterval {
            frame_seq: header.frame_seq,
            group,
            data_packets,
            last_index: header.packet_index,
        });
    }

    /// Close the tracked interval, counting its announced data packets that
    /// never arrived after its highest received index.
    fn close_burst(&mut self) {
        let Some(interval) = self.burst.take() else {
            return;
        };
        let tail = interval
            .data_packets
            .saturating_sub(interval.last_index.saturating_add(1));
        self.longest_burst = self.longest_burst.max(tail);
    }
}

/// A host refusal code, as the shared session-error block defines it.
///
/// The raw `u16` is kept for codes this build does not name, but a caller
/// matches the variants. The message is for a person; the code is the contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Refusal {
    /// [`UNKNOWN_WINDOW`]: the subscription named a window not in the catalog.
    UnknownWindow,
    /// [`PROFILE_LOCKED`]: the request would change a negotiated profile.
    ProfileLocked,
    /// [`INVALID_PROFILE`]: a profile has zero width, height or FPS.
    InvalidProfile,
    /// [`ENCODER_BUDGET_EXHAUSTED`]: no encoder slot for the subscription.
    EncoderBudgetExhausted,
    /// [`ENCODER_REFUSED`]: the factory refused the profile or window.
    EncoderRefused,
    /// [`ENCODE_FAILED`]: an encode session failed and could not be replaced.
    EncodeFailed,
    /// [`UNSUPPORTED_WIRE_VERSION`]: the handshake version is not this build's.
    UnsupportedWireVersion,
    /// [`HANDSHAKE_REQUIRED`]: a subscription arrived before an accepted hello.
    HandshakeRequired,
    /// [`INVALID_BITRATE`]: a bitrate target of zero names no budget.
    InvalidBitrate,
    /// A code this build does not name.
    Other(u16),
}

impl Refusal {
    /// Classify a wire code.
    pub const fn from_code(code: u16) -> Self {
        match code {
            UNKNOWN_WINDOW => Self::UnknownWindow,
            PROFILE_LOCKED => Self::ProfileLocked,
            INVALID_PROFILE => Self::InvalidProfile,
            ENCODER_BUDGET_EXHAUSTED => Self::EncoderBudgetExhausted,
            ENCODER_REFUSED => Self::EncoderRefused,
            ENCODE_FAILED => Self::EncodeFailed,
            UNSUPPORTED_WIRE_VERSION => Self::UnsupportedWireVersion,
            HANDSHAKE_REQUIRED => Self::HandshakeRequired,
            INVALID_BITRATE => Self::InvalidBitrate,
            other => Self::Other(other),
        }
    }

    /// The wire code for this refusal.
    pub const fn code(self) -> u16 {
        match self {
            Self::UnknownWindow => UNKNOWN_WINDOW,
            Self::ProfileLocked => PROFILE_LOCKED,
            Self::InvalidProfile => INVALID_PROFILE,
            Self::EncoderBudgetExhausted => ENCODER_BUDGET_EXHAUSTED,
            Self::EncoderRefused => ENCODER_REFUSED,
            Self::EncodeFailed => ENCODE_FAILED,
            Self::UnsupportedWireVersion => UNSUPPORTED_WIRE_VERSION,
            Self::HandshakeRequired => HANDSHAKE_REQUIRED,
            Self::InvalidBitrate => INVALID_BITRATE,
            Self::Other(code) => code,
        }
    }

    /// Whether this refusal ends the subscription it answers.
    ///
    /// These are the refusals that leave no stream to wait for: the window is
    /// gone, the profile is unacceptable, the host has no encoder slot, or the
    /// handshake itself is refused. A profile change or an encode failure is a
    /// refusal of something else and does not silently drop a working route.
    pub const fn retires_subscription(self) -> bool {
        matches!(
            self,
            Self::UnknownWindow
                | Self::EncoderBudgetExhausted
                | Self::EncoderRefused
                | Self::InvalidProfile
                | Self::UnsupportedWireVersion
                | Self::HandshakeRequired
        )
    }
}

/// A typed host refusal and the subscription it retired, when it retired one.
///
/// The `Error` message carries no window field, so the core relates it to the
/// one subscription still waiting for a `StreamAssigned`. `window` is `None`
/// when no such single subscription exists or when the refusal does not retire
/// one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostRefusal {
    /// The classified code.
    pub refusal: Refusal,
    /// The human-readable message the host sent.
    pub message: String,
    /// The subscription retired by this refusal, if exactly one was waiting.
    pub window: Option<WindowId>,
}

/// What the core has heard from the host that is not a route.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Feedback {
    last_report: Option<ReceiverReport>,
    last_probe: Option<ClockProbe>,
    last_status: Option<HostRefusal>,
}

/// One thing the session decided from one input.
///
/// `outputs` is what the transport should send or the presentation should show.
/// `catalog` is the catalog message the session actually applied, if the input
/// was one of the four catalog kinds. The transport turns that value into a
/// [`V4Event::Catalog`] without decoding the frame a second time, so the event
/// can never disagree with the state change.
///
/// `control` is a host control message the caller must act on: a relayed
/// `ControlRequested`, a `ControlGranted` that may or may not answer this
/// client's request, a `ControlReleased`, a `ControlRejected`, or an
/// `InputRejected`. The session
/// does not auto-apply a grant: only the caller knows whether the grant answers
/// its own request. The transport turns this value into
/// [`V4Event::Control`](crate::v4::V4Event::Control).
///
/// [`V4Event::Catalog`]: crate::v4::V4Event::Catalog
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionOutcome {
    /// Messages the transport should send, or media for the presentation.
    pub outputs: Vec<ClientOutput>,
    /// The catalog message this input applied, if any.
    pub catalog: Option<ControlMessage>,
    /// The host control message the caller must act on, if any.
    pub control: Option<ControlMessage>,
}

/// The v4 client state machine.
///
/// It owns the catalog, the client's subscriptions, the assigned streams and
/// the last feedback it saw. It owns no socket, no decoder, no encoder and no
/// clock.
#[derive(Debug, Clone)]
pub struct ClientSession {
    profile: ClientProfile,
    /// Whether [`Self::hello`] already handed out the handshake. The core owns
    /// the one-shot, so a retry cannot greet the host twice.
    hello_sent: bool,
    catalog: WindowCatalog,
    /// Windows the caller has selected, whether or not they are open. Intent
    /// survives a close so a reopening selected window subscribes again.
    selected: HashSet<WindowId>,
    /// Active subscriptions; an entry exists only while its window is open.
    subscriptions: HashMap<WindowId, Subscription>,
    streams: HashMap<StreamId, StreamState>,
    /// The session audio mix, once the host assigns it. One per session and
    /// independent of every window route: a new window or re-subscribe never
    /// clears it, and only a new audio assignment replaces it.
    audio: Option<AudioStreamDescriptor>,
    /// The lease number the host granted this client, per selected window.
    input_leases: HashMap<WindowId, u64>,
    feedback: Feedback,
    ignored_media_datagrams: u64,
    ignored_stream_assignments: u64,
    ignored_input_events: u64,
    retired_stream_routes: u64,
}

impl ClientSession {
    /// A session for one negotiated profile.
    ///
    /// The profile is fixed for the session: every subscribe carries this
    /// exact value, including `audio_layouts`, and no input changes it.
    pub fn new(profile: ClientProfile) -> Self {
        Self {
            profile,
            hello_sent: false,
            catalog: WindowCatalog::new(),
            selected: HashSet::new(),
            subscriptions: HashMap::new(),
            streams: HashMap::new(),
            audio: None,
            input_leases: HashMap::new(),
            feedback: Feedback::default(),
            ignored_media_datagrams: 0,
            ignored_stream_assignments: 0,
            ignored_input_events: 0,
            retired_stream_routes: 0,
        }
    }

    /// Handle one control message or one media datagram.
    ///
    /// Returns the outputs the transport should send or the presentation should
    /// show, plus the catalog message this input applied (if it was one). The
    /// transport uses the applied message directly for [`SessionOutcome`]'s
    /// caller instead of decoding the frame twice.
    ///
    /// # Errors
    ///
    /// A known control message whose bytes do not decode. An unknown control
    /// kind leaves state alone. A media datagram never errors here: one for an
    /// unassigned stream, a header kind that disagrees with the descriptor, or
    /// a datagram whose header does not decode is dropped and counted in
    /// [`Self::ignored_media_datagrams`].
    pub fn handle(&mut self, input: ClientInput) -> Result<SessionOutcome, ClientError> {
        match input {
            ClientInput::ControlBytes(bytes) => self.handle_control(&bytes),
            ClientInput::MediaDatagram(bytes) => Ok(SessionOutcome {
                outputs: self.handle_media(&bytes)?,
                catalog: None,
                control: None,
            }),
        }
    }

    /// The handshake, returned exactly once.
    ///
    /// The client core owns the greeting: the first call returns one
    /// [`ClientOutput::Hello`] carrying this session's version, feature mask
    /// (none yet) and negotiated profile; every later call returns nothing. The
    /// host gates subscriptions on having accepted it, so a transport should
    /// send this before the first `select`.
    pub fn hello(&mut self) -> Vec<ClientOutput> {
        if self.hello_sent {
            return Vec::new();
        }
        self.hello_sent = true;
        vec![ClientOutput::Hello {
            version: WIRE_VERSION,
            features: 0,
            profile: self.profile.clone(),
        }]
    }

    /// Build the connection's input hello.
    ///
    /// The host expects this once per connection before it can route input at
    /// all. This is a pure builder: the caller owns the mode and capability
    /// mask, and the layout tag is diagnostics the host never parses. It grants
    /// nothing; input still needs a lease.
    pub fn input_hello(
        &self,
        mode: InputMode,
        capabilities: u16,
        client_layout: Option<String>,
    ) -> Vec<ClientOutput> {
        vec![ClientOutput::Control(ControlMessage::InputHello {
            mode,
            capabilities,
            client_layout,
        })]
    }

    /// Select a window and ask the host for it.
    ///
    /// Catalog messages are metadata only; they never subscribe by themselves.
    /// The first `select` for a window marks the caller's intent. If the window
    /// is already open it emits exactly one [`ClientOutput::Subscribe`]; if it
    /// is not open yet, nothing is sent and the caller must [`Self::resubscribe`]
    /// after the window's `WindowOpened` (or rebuild the session) — catalog
    /// handling never emits a Subscribe on its own. A window that is already
    /// selected emits nothing, so a retry cannot subscribe twice.
    pub fn select(&mut self, window: WindowId) -> Vec<ClientOutput> {
        if !self.selected.insert(window) {
            return Vec::new();
        }
        self.subscribe_if_open(window)
    }

    /// Stop asking for a window.
    ///
    /// Remove the selection and, if the window has an active subscription,
    /// emits exactly one [`ClientOutput::Unsubscribe`] and retires its video
    /// route. A window that is not selected and has no subscription emits
    /// nothing. The session audio mix is not a window route and is untouched.
    /// Any local input lease on the window is forgotten: a resubscribed window
    /// starts as a viewer and needs a new grant.
    pub fn deselect(&mut self, window: WindowId) -> Vec<ClientOutput> {
        self.selected.remove(&window);
        self.input_leases.remove(&window);
        let was_subscribed = self.subscriptions.remove(&window).is_some();
        self.streams.retain(|_, state| state.window != Some(window));
        if was_subscribed {
            vec![ClientOutput::Unsubscribe { window }]
        } else {
            Vec::new()
        }
    }

    /// Whether the caller has selected this window.
    pub fn is_selected(&self, window: WindowId) -> bool {
        self.selected.contains(&window)
    }

    /// Take the last host refusal, if one has not been consumed yet.
    ///
    /// A refusal is an event, not a sticky mode: the run loop consumes it once
    /// and acts on that transition. Leaving `CAPTURE_UNAVAILABLE` readable made
    /// every later status poll suspend the subscription again, which raced the
    /// one Subscribe that catalog handling had just sent.
    pub fn take_status(&mut self) -> Option<HostRefusal> {
        self.feedback.last_status.take()
    }

    /// Drop a window's subscription but keep the caller's selection intent.
    ///
    /// Used when the host reports `CAPTURE_UNAVAILABLE`: its session is gone,
    /// so a local subscription would wait for frames that cannot arrive, but the
    /// caller still wants this window. The next `WindowChanged` or
    /// `WindowOpened` for the id re-subscribes because the selection survived.
    pub fn suspend_subscription(&mut self, window: WindowId) -> bool {
        let existed = self.subscriptions.remove(&window).is_some();
        self.streams.retain(|_, state| state.window != Some(window));
        existed
    }

    /// Ask for a selected window again if it is open and unsubscribed.
    ///
    /// This is the explicit form of the rule the `WindowChanged` branch applies:
    /// a catalog change for a selected window whose subscription was suspended
    /// is the signal that its source may be back. It emits nothing when the
    /// window is already subscribed, so a caller can invoke it on every catalog
    /// change without sending duplicates.
    pub fn resubscribe(&mut self, window: WindowId) -> Vec<ClientOutput> {
        if !self.selected.contains(&window) {
            return Vec::new();
        }
        self.subscribe_if_open(window)
    }

    /// Create the subscription for an open window and emit its subscribe.
    ///
    /// The caller has already established that the window is open, selected
    /// and not currently subscribed.
    fn subscribe_if_open(&mut self, window: WindowId) -> Vec<ClientOutput> {
        if !self.catalog.contains(window) || self.subscriptions.contains_key(&window) {
            return Vec::new();
        }
        let profile = self.profile.clone();
        self.subscriptions.insert(
            window,
            Subscription {
                window,
                profile: profile.clone(),
                stream: None,
                requested_kbps: profile.initial_bitrate_kbps,
            },
        );
        vec![ClientOutput::Subscribe { window, profile }]
    }

    fn handle_control(&mut self, bytes: &[u8]) -> Result<SessionOutcome, ClientError> {
        let envelope = decode_envelope(bytes)?;
        // The whole message decodes before any state changes, so a known
        // message with a malformed body leaves the session untouched.
        let message = match ControlMessage::decode(&envelope)? {
            DecodedControl::Message(message) => message,
            // The wire says an unknown message type is ignored unless it
            // answers a request this build made. This core makes no requests
            // that an unknown kind could answer, so there is nothing to fail
            // and nothing to change.
            DecodedControl::Unknown { .. } => return Ok(SessionOutcome::default()),
        };
        Ok(self.apply(message))
    }

    /// Apply one decoded control message and return what the session observed.
    ///
    /// Every branch is a state change with no failure path: the message has
    /// already decoded, and the session's invariants (a stream belongs to at
    /// most one window, an assignment only for a selected window) are enforced
    /// by ignoring the contradictory message and counting it. Catalog messages
    /// return themselves in [`SessionOutcome::catalog`] and never originate a
    /// Subscribe; only [`Self::select`] and [`Self::resubscribe`] do that.
    fn apply(&mut self, message: ControlMessage) -> SessionOutcome {
        let mut catalog = None;
        let mut control = None;

        match message {
            ControlMessage::WindowOpened(info) => {
                self.catalog.open(info.clone());
                catalog = Some(ControlMessage::WindowOpened(info));
                // Catalog metadata never subscribes. The run loop owns the one
                // Subscribe for a selected window, at the size in the event, so
                // a resize cannot emit a stale-profile Subscribe before it has
                // rebuilt the session. `select` on an already-open window still
                // emits the Subscribe for the initial connection.
            }
            ControlMessage::WindowChanged(info) => {
                self.catalog.changed(info.clone());
                catalog = Some(ControlMessage::WindowChanged(info));
                // As with WindowOpened, the run loop owns the Subscribe. It
                // calls `resubscribe` (same size) or rebuilds (new size) after
                // applying this event.
            }
            ControlMessage::WindowClosed(window) => {
                self.catalog.close(window);
                catalog = Some(ControlMessage::WindowClosed(window));
                // The host closed the window; it already knows. Retire the
                // subscription and route without inventing an Unsubscribe.
                // Selection intent remains, so a reopening window is subscribed
                // again by the `WindowOpened` branch above.
                self.subscriptions.remove(&window);
                self.streams.retain(|_, state| state.window != Some(window));
                self.input_leases.remove(&window);
            }
            ControlMessage::PrimaryChanged(primary) => {
                self.catalog.set_primary(primary);
                catalog = Some(ControlMessage::PrimaryChanged(primary));
            }
            ControlMessage::StreamAssigned {
                window,
                stream,
                descriptor,
            } => self.accept_assignment(window, stream, descriptor),
            ControlMessage::ReceiverReport(report) => {
                // A measurement, not a decision. Stored for the controller;
                // this core does not turn it into a bitrate by itself.
                self.feedback.last_report = Some(report);
            }
            ControlMessage::ClockProbe(probe) => {
                // The probe's four timestamps are observations. The transport
                // that owns the clock completes `client_recv_us`; the core
                // neither invents a timestamp nor schedules another probe.
                self.feedback.last_probe = Some(probe);
            }
            ControlMessage::Error { code, message } => {
                let refusal = Refusal::from_code(code);
                // The Error body names no window. Relate it to the one
                // subscription still waiting for an assignment; if more than
                // one is outstanding the core cannot tell which failed and
                // retires none.
                let window = if refusal.retires_subscription() {
                    self.outstanding_subscription()
                } else {
                    None
                };
                if let Some(window) = window {
                    self.subscriptions.remove(&window);
                    self.streams.retain(|_, state| state.window != Some(window));
                }
                self.feedback.last_status = Some(HostRefusal {
                    refusal,
                    message,
                    window,
                });
            }
            // These are the client's own outbound kinds, or a host
            // notification that changes no route. A host echoing a subscribe
            // back is not a subscription transition; a bitrate update is the
            // host's new target, and this core has nothing to retarget.
            ControlMessage::Hello { .. }
            | ControlMessage::Subscribe { .. }
            | ControlMessage::Unsubscribe { .. }
            | ControlMessage::BitrateUpdate { .. }
            | ControlMessage::RequestKeyframe { .. } => {}
            // Host control messages belong to the client's input layer
            // (Plan 3B Task 2). They are surfaced to the caller rather than
            // applied here: only the caller knows whether a grant answers its
            // own request, and a relayed request needs its id to be decided.
            // A release still clears the local lease because it is the host's
            // statement, on the ordered control stream, that the lease ended.
            message @ (ControlMessage::ControlRequested { .. }
            | ControlMessage::ControlGranted { .. }
            | ControlMessage::ControlRejected { .. }
            | ControlMessage::InputRejected { .. }
            | ControlMessage::CursorPresence(_)) => control = Some(message),
            message @ ControlMessage::ControlReleased { window, .. } => {
                self.input_leases.remove(&window);
                control = Some(message);
            }
            ControlMessage::InputHello { .. }
            | ControlMessage::ControlRequest { .. }
            | ControlMessage::ControlDecision { .. }
            | ControlMessage::KeyInput(_)
            | ControlMessage::PointerInput(_) => {}
        }

        SessionOutcome {
            outputs: Vec::new(),
            catalog,
            control,
        }
    }

    /// Bind a host assignment to its subscription, retiring an older route.
    ///
    /// A new assignment for the same owner — a window's video or the session
    /// audio mix — replaces the previous stream: the old id is removed and
    /// counted in [`Self::retired_stream_routes`]. Assigning the same stream id
    /// again is a descriptor refresh and keeps the route's counters.
    ///
    /// An audio descriptor assigned at [`AUDIO_WINDOW`] is the one session
    /// audio mix: it needs no window subscription. Every other assignment
    /// still needs the window it names to be subscribed.
    fn accept_assignment(
        &mut self,
        window: WindowId,
        stream: StreamId,
        descriptor: StreamDescriptor,
    ) {
        // The sentinel is not a subscription owner. Only audio may use it; a
        // video descriptor there would name a picture for no window.
        let windowless_audio =
            window == AUDIO_WINDOW && matches!(descriptor, StreamDescriptor::Audio(_));
        if window == AUDIO_WINDOW && !windowless_audio {
            self.ignored_stream_assignments += 1;
            return;
        }

        if !windowless_audio && !self.subscriptions.contains_key(&window) {
            self.ignored_stream_assignments += 1;
            return;
        }

        // A video stream belongs to a window; the session audio mix does not.
        let stream_window = match &descriptor {
            StreamDescriptor::Video(video) => Some(video.window),
            StreamDescriptor::Audio(_) => None,
        };

        // A stream id that already belongs elsewhere is contradictory. Keep
        // the existing route and count the assignment rather than silently
        // pointing the id at a second window.
        if let Some(existing) = self.streams.get(&stream)
            && existing.window != stream_window
        {
            self.ignored_stream_assignments += 1;
            return;
        }

        // One route per owner. A reassignment to a new stream id retires the
        // previous route so no datagram can keep arriving on a stream the host
        // has replaced.
        let previous: Vec<StreamId> = self
            .streams
            .iter()
            .filter(|(id, state)| state.window == stream_window && **id != stream)
            .map(|(id, _)| *id)
            .collect();
        for retired in previous {
            self.streams.remove(&retired);
            self.retired_stream_routes += 1;
        }

        let (
            datagrams,
            received_data_packets,
            lost_packets,
            bytes,
            frames,
            last_frame_seq,
            longest_burst,
            repaired_packets,
            unrecoverable_frames,
            burst,
        ) = match self.streams.get(&stream) {
            Some(existing) => (
                existing.datagrams,
                existing.received_data_packets,
                existing.lost_packets,
                existing.bytes,
                existing.frames,
                existing.last_frame_seq,
                existing.longest_burst,
                existing.repaired_packets,
                existing.unrecoverable_frames,
                existing.burst,
            ),
            None => (0, 0, 0, 0, 0, None, 0, 0, 0, None),
        };

        if let Some(window) = stream_window
            && let Some(subscription) = self.subscriptions.get_mut(&window)
        {
            subscription.stream = Some(stream);
        }

        // An accepted audio assignment is the one session mix, whichever
        // window it named. Keeping it here, rather than making a caller scan
        // the stream table, is what lets the client answer "is audio
        // available" from a descriptor the host actually sent. A new
        // assignment simply replaces the previous one.
        if let StreamDescriptor::Audio(audio) = &descriptor {
            self.audio = Some(audio.clone());
        }

        self.streams.insert(
            stream,
            StreamState {
                stream,
                window: stream_window,
                descriptor,
                datagrams,
                received_data_packets,
                lost_packets,
                bytes,
                frames,
                last_frame_seq,
                longest_burst,
                repaired_packets,
                unrecoverable_frames,
                burst,
            },
        );
    }

    /// The one subscription still waiting for a `StreamAssigned`, if exactly
    /// one exists. An `Error` names no window, so more than one candidate is
    /// ambiguous and retires nothing.
    fn outstanding_subscription(&self) -> Option<WindowId> {
        let mut waiting = self
            .subscriptions
            .values()
            .filter(|subscription| subscription.stream.is_none());
        let first = waiting.next()?;
        if waiting.next().is_some() {
            None
        } else {
            Some(first.window)
        }
    }

    fn handle_media(&mut self, bytes: &[u8]) -> Result<Vec<ClientOutput>, ClientError> {
        // A datagram has no handshake of its own. One malformed datagram is
        // dropped and counted; it must not end the session.
        let Ok(datagram) = decode_media_datagram(bytes) else {
            self.ignored_media_datagrams += 1;
            return Ok(Vec::new());
        };
        let header = datagram.header;
        let stream = header.stream_id;

        // The header's stream id is the route. A stream that was never
        // assigned — or was dropped by an unsubscribe — is counted, not an
        // error: a datagram can outlive the subscription that caused it.
        let Some(state) = self.streams.get(&stream) else {
            self.ignored_media_datagrams += 1;
            return Ok(Vec::new());
        };
        let kind_matches = matches!(
            (&state.descriptor, header.kind),
            (StreamDescriptor::Video(_), MediaKind::Video)
                | (StreamDescriptor::Audio(_), MediaKind::Audio)
        );
        let window = state.window;
        if !kind_matches {
            self.ignored_media_datagrams += 1;
            return Ok(Vec::new());
        }

        // A datagram that carries a FEC extension must describe the same group
        // its header counts. A mismatch would make a receiver build a group of
        // the wrong shape around packets that are not all there; drop it
        // instead of allocating a group buffer for it. The check is pure
        // arithmetic on the header and the extension — no group state is
        // created here. The extension area was already validated as a TLV list
        // by `decode_media_header`, so this scan only looks for the tag and
        // collects nothing. The decoded parameters are kept: the burst tracker
        // needs the group and the data-packet split, which the header alone
        // cannot give.
        let fec = match fec_extension_value(datagram.extensions) {
            Some(value) => {
                let Ok(fec) = decode_fec_extension(value) else {
                    self.ignored_media_datagrams += 1;
                    return Ok(Vec::new());
                };
                let group_packets = u32::from(fec.data_packets) + u32::from(fec.repair_packets);
                if group_packets > 256 || u32::from(header.packet_count) != group_packets {
                    self.ignored_media_datagrams += 1;
                    return Ok(Vec::new());
                }
                Some(fec)
            }
            None => None,
        };

        let extensions = datagram.extensions.to_vec();
        let data = datagram.payload.to_vec();
        let Some(state) = self.streams.get_mut(&stream) else {
            self.ignored_media_datagrams += 1;
            return Ok(Vec::new());
        };
        state.datagrams += 1;
        if fec.as_ref().map_or(!header.is_repair(), |fec| {
            header.packet_index < fec.data_packets
        }) {
            state.received_data_packets += 1;
        }
        state.bytes += data.len() as u64;
        state.note_packet(&header, fec.as_ref());
        if state.last_frame_seq != Some(header.frame_seq) {
            state.frames += 1;
            state.last_frame_seq = Some(header.frame_seq);
        }

        match header.kind {
            MediaKind::Video => match window {
                Some(window) => Ok(vec![ClientOutput::Frame {
                    window,
                    stream,
                    header,
                    extensions,
                    data,
                }]),
                // A video descriptor with no window would name no route; it
                // cannot be constructed by `accept_assignment`, and is counted
                // rather than unwrapped.
                None => {
                    self.ignored_media_datagrams += 1;
                    Ok(Vec::new())
                }
            },
            MediaKind::Audio => Ok(vec![ClientOutput::Audio {
                stream,
                header,
                extensions,
                data,
            }]),
        }
    }

    /// Ask the host to change one subscribed window's bitrate target.
    ///
    /// A window has no target until the host has assigned its stream: an
    /// unassigned subscription has nothing to retarget, so the request is
    /// dropped rather than sent against nothing. The profile is untouched.
    pub fn request_bitrate(&mut self, window: WindowId, kbps: u32) -> Vec<ClientOutput> {
        let Some(subscription) = self.subscriptions.get_mut(&window) else {
            return Vec::new();
        };
        if subscription.stream.is_none() {
            return Vec::new();
        }
        subscription.requested_kbps = kbps;
        vec![ClientOutput::BitrateUpdate { window, kbps }]
    }

    /// Ask the host for a keyframe on one subscribed window's stream.
    ///
    /// A window has no stream until the host assigns one, and a request before
    /// that would name nothing to key. The request is therefore emitted only
    /// when the subscription already holds a stream id; otherwise it is
    /// dropped, exactly like a bitrate request before assignment.
    pub fn request_keyframe(&mut self, window: WindowId) -> Vec<ClientOutput> {
        let Some(subscription) = self.subscriptions.get(&window) else {
            return Vec::new();
        };
        let Some(stream) = subscription.stream else {
            return Vec::new();
        };
        vec![ClientOutput::RequestKeyframe { window, stream }]
    }

    /// Route one input event for a selected window.
    ///
    /// Selection is the only local check: the host owns the lease and answers a
    /// refused event with `InputRejected`. An event for a window this client
    /// never selected has no route and is counted in
    /// [`Self::ignored_input_events`] instead of being sent, so a stray event
    /// cannot turn into a control message for an arbitrary window.
    pub fn send_input(&mut self, input: InputMessage) -> Vec<ClientOutput> {
        if !self.selected.contains(&input.window()) {
            self.ignored_input_events += 1;
            return Vec::new();
        }
        let message = match input {
            InputMessage::Key(key) => ControlMessage::KeyInput(key),
            InputMessage::Pointer(pointer) => ControlMessage::PointerInput(pointer),
        };
        vec![ClientOutput::Control(message)]
    }

    /// Ask the host for a selected window's input lease.
    ///
    /// The request names only the window. The host mints the `request_id` it
    /// relays in `ControlRequested`, so this API takes none and cannot invent
    /// one that disagrees with the host. A window that is not selected emits
    /// nothing.
    pub fn request_control(&mut self, window: WindowId) -> Vec<ClientOutput> {
        if !self.selected.contains(&window) {
            return Vec::new();
        }
        vec![ClientOutput::Control(ControlMessage::ControlRequest {
            window,
        })]
    }

    /// Accept or decline a relayed control request.
    ///
    /// `request_id` is the one the host assigned in `ControlRequested`; the
    /// decision echoes it unchanged. The session keeps no pending-request
    /// state, so this is a pure message builder.
    pub fn decide_control(&mut self, request_id: u64, accept: bool) -> Vec<ClientOutput> {
        vec![ClientOutput::Control(ControlMessage::ControlDecision {
            request_id,
            accept,
        })]
    }

    /// Give up a window's locally recorded lease.
    ///
    /// Emits one `ControlReleased` when this client holds a lease on the
    /// window, then forgets it. A window with no recorded lease emits nothing,
    /// so a second release cannot tell the host to release twice. Control
    /// frames are an ordered stream, so a release always follows the grant it
    /// ends; a peer cannot see the release before the grant.
    pub fn release_control(&mut self, window: WindowId) -> Vec<ClientOutput> {
        if self.input_leases.remove(&window).is_none() {
            return Vec::new();
        }
        vec![ClientOutput::Control(ControlMessage::ControlReleased {
            window,
            reason: CONTROL_RELEASE_RELEASED,
        })]
    }

    /// Record a lease the host granted for a selected window.
    ///
    /// The lease is local bookkeeping only: no subscription, stream or catalog
    /// state changes. A grant for a window this client has not selected is
    /// ignored and returns `false`, and so is a lease that is not newer than
    /// the one already recorded: control messages travel in order, so an older
    /// lease is stale and must not replace a newer grant.
    pub fn apply_input_grant(&mut self, window: WindowId, lease: u64) -> bool {
        if !self.selected.contains(&window) {
            return false;
        }
        if let Some(recorded) = self.input_leases.get(&window)
            && lease <= *recorded
        {
            return false;
        }
        self.input_leases.insert(window, lease);
        true
    }

    /// The lease this client currently holds on a window, if any.
    pub fn input_lease(&self, window: WindowId) -> Option<u64> {
        self.input_leases.get(&window).copied()
    }

    /// Build a receiver report from this session's counters.
    ///
    /// The caller chooses `sample_seq`; this core has no timer and never
    /// schedules a report. One sample is produced per assigned stream, carrying
    /// **the frames and payload bytes routed since the stream was assigned**,
    /// not since the previous report: building a report does not reset those
    /// counters, so two reports in a row describe a cumulative total and a
    /// controller that wants a per-interval rate subtracts consecutive samples.
    /// `received_packets` counts data packets only — repair packets carry no
    /// frame payload, so they are excluded. `lost_packets` is the cumulative
    /// data-packet loss the FEC path reports through
    /// [`ClientSession::note_lost_packets`]; a packet FEC rebuilt counts as
    /// lost and as repaired.
    ///
    /// `longest_burst` is the exception: it is the longest missing run measured
    /// since the last report, so building this report starts a new interval at
    /// zero. A controller that wants the worst run across reports keeps the
    /// maximum itself.
    ///
    /// Values this core does not measure — queue delay, RTT and decode rate —
    /// are zero, and the path is [`PathKind::Unknown`]: a report is evidence,
    /// and inventing numbers would be worse than saying nothing was measured.
    /// `repaired_packets` and `unrecoverable_frames` come from the FEC recovery
    /// counters the client video path fills, as does `lost_packets`; a session
    /// whose caller never reports recovery there keeps reporting zero.
    pub fn report(&mut self, sample_seq: u64) -> ClientOutput {
        let mut samples: Vec<StreamSample> = self
            .streams
            .values_mut()
            .map(|state| {
                let sample = StreamSample {
                    stream_id: state.stream,
                    frames: state.frames,
                    bytes: state.bytes,
                    lost_packets: state.lost_packets,
                    repaired_packets: state.repaired_packets,
                    received_packets: state.received_data_packets,
                    longest_burst: state.longest_burst,
                    unrecoverable_frames: state.unrecoverable_frames,
                    queue_delay_us: 0,
                    rtt_us: 0,
                    path: PathKind::Unknown,
                    decode_fps: 0,
                };
                state.longest_burst = 0;
                sample
            })
            .collect();
        samples.sort_by_key(|sample| sample.stream_id);
        ClientOutput::Feedback(ReceiverReport {
            sample_seq,
            samples,
        })
    }

    /// Record one frame abandoned because a FEC group could not be completed.
    ///
    /// A frame can only be abandoned while at least one of its data packets is
    /// missing, so this also raises the interval's missing-run floor to one
    /// packet. That makes a whole group or a whole frame visible to a
    /// controller even though neither announced a packet index the burst
    /// tracker could walk.
    ///
    /// Returns `false` when this session routes no such stream, so a caller
    /// cannot attach the count to a stream it never received. Client FEC
    /// recovery calls this when a frame's deadline passes with a group still
    /// incomplete; until that lands nothing does, and the reported count stays
    /// zero.
    pub fn note_unrecoverable_frame(&mut self, stream: StreamId) -> bool {
        let Some(state) = self.streams.get_mut(&stream) else {
            return false;
        };
        state.unrecoverable_frames += 1;
        state.longest_burst = state.longest_burst.max(1);
        true
    }

    /// Record data packets a FEC group rebuilt.
    ///
    /// Returns `false` when this session routes no such stream, so a caller
    /// cannot attach the count to a stream it never received. Client FEC
    /// recovery calls this once per successful [`nesprotocol::v4::fec::recover`]
    /// with the number of packets it rebuilt; a zero count changes nothing and
    /// still reports whether the stream is routed.
    pub fn note_repaired_packets(&mut self, stream: StreamId, packets: u64) -> bool {
        let Some(state) = self.streams.get_mut(&stream) else {
            return false;
        };
        state.repaired_packets = state.repaired_packets.saturating_add(packets);
        true
    }

    /// Record data packets known lost on a stream.
    ///
    /// Returns `false` when this session routes no such stream, so a caller
    /// cannot attach the count to a stream it never received. The client FEC
    /// path calls this for a protected frame that completed with missing data
    /// shards (the ones [`nesprotocol::v4::fec::recover`] rebuilt) and for every
    /// data packet of a frame it abandoned. Repair packets never reach here: a
    /// lost repair packet is not lost data.
    pub fn note_lost_packets(&mut self, stream: StreamId, packets: u64) -> bool {
        let Some(state) = self.streams.get_mut(&stream) else {
            return false;
        };
        state.lost_packets = state.lost_packets.saturating_add(packets);
        true
    }

    /// Build a clock probe for the caller to send.
    ///
    /// The caller owns the clock, so it supplies the nonce and the send
    /// timestamp. The host fills its two timestamps; `client_recv_us` stays
    /// zero until [`Self::complete_clock_probe`] is given the receive time.
    pub fn clock_probe(&self, nonce: u64, client_send_us: u64) -> ClientOutput {
        ClientOutput::ClockProbe(ClockProbe {
            nonce,
            client_send_us,
            host_recv_us: 0,
            host_send_us: 0,
            client_recv_us: 0,
        })
    }

    /// Complete the last host clock probe with the caller's receive timestamp.
    ///
    /// Returns one probe ready to send back when a probe is waiting for its
    /// receive stamp. A probe already completed, or no probe at all, produces
    /// nothing: the core does not invent a timestamp and does not answer twice.
    pub fn complete_clock_probe(&mut self, client_recv_us: u64) -> Vec<ClientOutput> {
        let Some(probe) = self.feedback.last_probe.as_mut() else {
            return Vec::new();
        };
        if probe.client_recv_us != 0 {
            return Vec::new();
        }
        probe.client_recv_us = client_recv_us;
        vec![ClientOutput::ClockProbe(*probe)]
    }

    /// The negotiated profile this session subscribes with.
    pub fn profile(&self) -> &ClientProfile {
        &self.profile
    }

    /// The host's window catalog as this client last saw it.
    pub fn catalog(&self) -> &WindowCatalog {
        &self.catalog
    }

    /// This client's subscription for a window, if it selected one.
    pub fn subscription(&self, window: WindowId) -> Option<&Subscription> {
        self.subscriptions.get(&window)
    }

    /// An assigned stream's state, if the host assigned it.
    pub fn stream(&self, stream: StreamId) -> Option<&StreamState> {
        self.streams.get(&stream)
    }

    /// The session audio mix the host assigned, if it assigned one.
    ///
    /// The descriptor is the authority for whether audio is available: an
    /// accepted `StreamAssigned` stores it even if this machine has no output
    /// device, and a caller can then decide whether it can play it. It is never
    /// tied to a window, so selecting or closing a window cannot withdraw it.
    pub fn audio(&self) -> Option<&AudioStreamDescriptor> {
        self.audio.as_ref()
    }

    /// Whether the host assigned the session audio mix.
    pub fn has_audio(&self) -> bool {
        self.audio.is_some()
    }

    /// How many media datagrams were dropped: unassigned stream, a header kind
    /// that disagrees with the descriptor, or bytes that do not decode.
    pub fn ignored_media_datagrams(&self) -> u64 {
        self.ignored_media_datagrams
    }

    /// How many assignments named an unselected window or a conflicting stream.
    pub fn ignored_stream_assignments(&self) -> u64 {
        self.ignored_stream_assignments
    }

    /// How many input events named a window this client has not selected.
    pub fn ignored_input_events(&self) -> u64 {
        self.ignored_input_events
    }

    /// How many old stream routes a reassignment retired.
    pub fn retired_stream_routes(&self) -> u64 {
        self.retired_stream_routes
    }

    /// The last receiver report the host sent, if any.
    pub fn last_report(&self) -> Option<&ReceiverReport> {
        self.feedback.last_report.as_ref()
    }

    /// The last clock probe the host sent, if any.
    pub fn last_probe(&self) -> Option<&ClockProbe> {
        self.feedback.last_probe.as_ref()
    }

    /// The last typed refusal the host sent, and the subscription it retired.
    pub fn last_status(&self) -> Option<&HostRefusal> {
        self.feedback.last_status.as_ref()
    }
}

/// The value of the first [`FEC_EXT_TAG`] in a validated extension area.
///
/// `decode_media_header` has already refused an area that is not a TLV list, so
/// this walks the framing without collecting entries: protected datagrams are
/// the hot path, and one tag lookup does not need a `Vec<Tlv>`. A length that
/// would run past the area cannot reach here; the guard returns `None` rather
/// than slicing out of bounds.
fn fec_extension_value(area: &[u8]) -> Option<&[u8]> {
    let mut rest = area;
    while rest.len() >= 4 {
        let tag = u16::from_le_bytes([rest[0], rest[1]]);
        let len = u16::from_le_bytes([rest[2], rest[3]]) as usize;
        let value = &rest[4..];
        if value.len() < len {
            return None;
        }
        if tag == FEC_EXT_TAG {
            return Some(&value[..len]);
        }
        rest = &value[len..];
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use nesprotocol::v4::audio::{AudioStreamDescriptor, CODEC_OPUS, ChannelLayout};
    use nesprotocol::v4::control::{
        AUDIO_LAYOUT_STEREO, AUDIO_LAYOUT_SURROUND_51, CaptureSources, KIND_WINDOW_CLOSED,
        WindowInfo, WindowRole,
    };
    use nesprotocol::v4::fec::{FEC_SCHEME_RS, FecParams};
    use nesprotocol::v4::input::{
        CONTROL_REJECT_DECLINED, CONTROL_RELEASE_RELEASED, CONTROL_RELEASE_TIMEOUT,
        INPUT_CAP_SCROLL, INPUT_CAP_TEXT, INPUT_REJECT_NOT_CONTROLLER, InputMode, KeyAction,
        KeyInput, PointerInput, PointerKind,
    };
    use nesprotocol::v4::media::{
        FEC_EXT_TAG, FLAG_FEC_REPAIR, FLAG_KEYFRAME, MEDIA_VERSION, VideoStreamDescriptor,
        decode_fec_extension, encode_fec_extension, encode_media_header,
    };
    use nesprotocol::v4::wire::{Envelope, encode_envelope, find_tlv, put_tlv, read_tlvs};

    fn profile() -> ClientProfile {
        ClientProfile {
            codec_id: 7,
            bit_depth: 10,
            chroma: 1,
            width: 1920,
            height: 1080,
            fps: 60,
            initial_bitrate_kbps: 20_000,
            audio_layouts: AUDIO_LAYOUT_STEREO | AUDIO_LAYOUT_SURROUND_51,
        }
    }

    fn window(id: WindowId) -> WindowInfo {
        WindowInfo {
            id,
            title: format!("window {id}"),
            app_id: Some("org.example.App".to_string()),
            role: WindowRole::Regular,
            width: 1920,
            height: 1080,
            focused: false,
            fullscreen: false,
            primary: false,
            sources: CaptureSources::COMPOSITOR,
            has_overlays: false,
        }
    }

    fn primary_window(id: WindowId) -> WindowInfo {
        WindowInfo {
            primary: true,
            ..window(id)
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
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_kbps: 20_000,
            fec: FecParams {
                scheme_id: FEC_SCHEME_RS,
                data_packets: 16,
                repair_packets: 0,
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

    fn video_header(stream: StreamId) -> MediaHeader {
        MediaHeader {
            version: MEDIA_VERSION,
            kind: MediaKind::Video,
            flags: FLAG_KEYFRAME,
            reserved: 0,
            stream_id: stream,
            frame_seq: 1,
            packet_index: 0,
            packet_count: 1,
            sent_us: 0,
            ext_len: 0,
        }
    }

    fn audio_header(stream: StreamId) -> MediaHeader {
        MediaHeader {
            version: MEDIA_VERSION,
            kind: MediaKind::Audio,
            flags: 0,
            reserved: 0,
            stream_id: stream,
            frame_seq: 1,
            packet_index: 0,
            packet_count: 1,
            sent_us: 0,
            ext_len: 0,
        }
    }

    fn video_frame(window: WindowId, stream: StreamId, payload: &[u8]) -> ClientOutput {
        ClientOutput::Frame {
            window,
            stream,
            header: video_header(stream),
            extensions: Vec::new(),
            data: payload.to_vec(),
        }
    }

    fn audio_output(stream: StreamId, payload: &[u8]) -> ClientOutput {
        ClientOutput::Audio {
            stream,
            header: audio_header(stream),
            extensions: Vec::new(),
            data: payload.to_vec(),
        }
    }

    fn datagram_from(mut header: MediaHeader, extensions: &[u8], payload: &[u8]) -> Vec<u8> {
        header.ext_len = extensions.len() as u16;
        let mut bytes = Vec::new();
        encode_media_header(&mut bytes, &header);
        bytes.extend_from_slice(extensions);
        bytes.extend_from_slice(payload);
        bytes
    }

    fn datagram(stream: StreamId, payload: &[u8]) -> Vec<u8> {
        datagram_from(video_header(stream), &[], payload)
    }

    fn datagram_seq(stream: StreamId, frame_seq: u32, payload: &[u8]) -> Vec<u8> {
        let mut header = video_header(stream);
        header.frame_seq = frame_seq;
        datagram_from(header, &[], payload)
    }

    fn datagram_packet(
        stream: StreamId,
        frame_seq: u32,
        packet_index: u16,
        packet_count: u16,
        payload: &[u8],
    ) -> Vec<u8> {
        let mut header = video_header(stream);
        header.frame_seq = frame_seq;
        header.packet_index = packet_index;
        header.packet_count = packet_count;
        datagram_from(header, &[], payload)
    }

    fn audio_datagram(stream: StreamId, payload: &[u8]) -> Vec<u8> {
        datagram_from(audio_header(stream), &[], payload)
    }

    /// A FEC group a datagram can announce: `K` data packets, `R` repairs.
    fn fec_group(data_packets: u16, repair_packets: u16, group: u32) -> FecParams {
        FecParams {
            scheme_id: FEC_SCHEME_RS,
            data_packets,
            repair_packets,
            group,
            // These tests send one group per frame.
            group_count: 1,
            group_index: 0,
        }
    }

    /// One group of a frame split across two: `group_index` 0 or 1 of two.
    fn fec_split_group(
        data_packets: u16,
        repair_packets: u16,
        group: u32,
        group_index: u8,
    ) -> FecParams {
        FecParams {
            scheme_id: FEC_SCHEME_RS,
            data_packets,
            repair_packets,
            group,
            group_count: 2,
            group_index,
        }
    }

    /// One packet of one FEC group: the header counts `K + R`, the extension
    /// names the split and the group.
    fn datagram_fec_packet(
        stream: StreamId,
        frame_seq: u32,
        fec: FecParams,
        packet_index: u16,
        payload: &[u8],
    ) -> Vec<u8> {
        let mut header = video_header(stream);
        header.frame_seq = frame_seq;
        header.packet_index = packet_index;
        header.packet_count = fec.data_packets + fec.repair_packets;
        let mut extensions = Vec::new();
        encode_fec_extension(&mut extensions, &fec);
        datagram_from(header, &extensions, payload)
    }

    fn control_bytes(message: &ControlMessage) -> Vec<u8> {
        let envelope = message.encode().expect("message encodes");
        let mut bytes = Vec::new();
        encode_envelope(&mut bytes, &envelope).expect("envelope encodes");
        bytes
    }

    fn control(session: &mut ClientSession, message: ControlMessage) -> Vec<ClientOutput> {
        control_outcome(session, message).outputs
    }

    fn control_outcome(session: &mut ClientSession, message: ControlMessage) -> SessionOutcome {
        session
            .handle(ClientInput::ControlBytes(control_bytes(&message)))
            .expect("control message is accepted")
    }

    fn media(session: &mut ClientSession, bytes: Vec<u8>) -> Vec<ClientOutput> {
        session
            .handle(ClientInput::MediaDatagram(bytes))
            .expect("a media datagram never ends the session")
            .outputs
    }

    /// The burst one stream reports, and the interval restart that a report
    /// performs.
    fn reported_burst(session: &mut ClientSession) -> u16 {
        match session.report(0) {
            ClientOutput::Feedback(report) => report.samples[0].longest_burst,
            other => panic!("expected a report, got {other:?}"),
        }
    }

    fn key(window: WindowId) -> KeyInput {
        KeyInput {
            window,
            mode: InputMode::Logical,
            action: KeyAction::Down,
            symbol: 0x61,
            usage: 0,
            modifiers: 0,
            text: Some("a".to_string()),
        }
    }

    fn pointer(window: WindowId) -> PointerInput {
        PointerInput {
            window,
            x: 500_000,
            y: 500_000,
            kind: PointerKind::Motion,
            button: 0,
            amount: 0,
        }
    }

    fn open(session: &mut ClientSession, window_id: WindowId) {
        let outputs = control(session, ControlMessage::WindowOpened(window(window_id)));
        assert!(
            outputs.is_empty(),
            "an open for an unselected window subscribes nobody"
        );
        assert!(session.catalog().contains(window_id));
    }

    fn select(session: &mut ClientSession, window_id: WindowId) -> ClientOutput {
        open(session, window_id);
        let outputs = session.select(window_id);
        assert_eq!(outputs.len(), 1, "one subscribe per selected window");
        outputs.into_iter().next().expect("one output")
    }

    fn assign(session: &mut ClientSession, window: WindowId, stream: StreamId) {
        let outputs = control(
            session,
            ControlMessage::StreamAssigned {
                window,
                stream,
                descriptor: video_descriptor(window, stream),
            },
        );
        assert!(outputs.is_empty(), "an assignment alone emits nothing");
    }

    fn assign_audio(session: &mut ClientSession, window: WindowId, stream: StreamId) {
        let outputs = control(
            session,
            ControlMessage::StreamAssigned {
                window,
                stream,
                descriptor: audio_descriptor(stream),
            },
        );
        assert!(outputs.is_empty(), "an assignment alone emits nothing");
    }

    #[test]
    fn a_window_catalog_opens_and_closes_without_dropping_other_subscriptions() {
        let mut session = ClientSession::new(profile());

        assert_eq!(
            select(&mut session, 1),
            ClientOutput::Subscribe {
                window: 1,
                profile: profile(),
            }
        );
        assert_eq!(
            select(&mut session, 2),
            ClientOutput::Subscribe {
                window: 2,
                profile: profile(),
            }
        );

        assign(&mut session, 1, 9);
        assign(&mut session, 2, 10);

        assert!(
            control(&mut session, ControlMessage::WindowClosed(1)).is_empty(),
            "closing a window retires its subscription without inventing an unsubscribe"
        );

        assert!(!session.catalog().contains(1), "the closed window is gone");
        assert!(
            session.catalog().contains(2),
            "the other window is still open"
        );
        assert!(
            session.subscription(1).is_none(),
            "the closed window's subscription is gone"
        );
        assert!(
            session.subscription(2).is_some(),
            "the other subscription survived"
        );

        assert_eq!(
            media(&mut session, datagram(10, b"still streaming")),
            vec![video_frame(2, 10, b"still streaming")],
            "the surviving subscription still routes its stream"
        );
        assert!(
            media(&mut session, datagram(9, b"closed")).is_empty(),
            "the closed window's stream is no longer routable"
        );
        assert!(
            control(&mut session, ControlMessage::WindowClosed(1)).is_empty(),
            "closing an already-closed window emits nothing"
        );
    }

    #[test]
    fn an_opened_window_is_not_subscribed_until_selected() {
        let mut session = ClientSession::new(profile());

        assert!(
            control(&mut session, ControlMessage::WindowOpened(window(7))).is_empty(),
            "catalog metadata never subscribes by itself"
        );
        assert!(session.catalog().contains(7));
        assert!(session.subscription(7).is_none());
        assert!(!session.is_selected(7));

        assert_eq!(
            session.select(7),
            vec![ClientOutput::Subscribe {
                window: 7,
                profile: profile(),
            }]
        );
        assert!(session.is_selected(7));
        assert!(session.subscription(7).is_some());

        assert!(
            session.select(7).is_empty(),
            "selecting an already selected window does not subscribe twice"
        );
    }

    #[test]
    fn a_selected_window_that_opens_is_subscribed_then() {
        let mut session = ClientSession::new(profile());

        assert!(
            session.select(7).is_empty(),
            "a selected window that is not open has nothing to subscribe to yet"
        );
        assert!(session.is_selected(7));
        assert!(session.subscription(7).is_none());

        assert!(
            control(&mut session, ControlMessage::WindowOpened(window(7))).is_empty(),
            "catalog metadata never subscribes by itself"
        );
        assert_eq!(
            session.resubscribe(7),
            vec![ClientOutput::Subscribe {
                window: 7,
                profile: profile(),
            }],
            "the run loop subscribes after the open"
        );
    }

    #[test]
    fn a_deselect_emits_one_unsubscribe_and_drops_its_route() {
        let mut session = ClientSession::new(profile());
        select(&mut session, 1);
        select(&mut session, 2);
        assign(&mut session, 1, 9);
        assign(&mut session, 2, 10);

        assert_eq!(
            session.deselect(1),
            vec![ClientOutput::Unsubscribe { window: 1 }]
        );
        assert!(
            session.catalog().contains(1),
            "deselecting does not close the catalog entry"
        );
        assert!(session.subscription(1).is_none());
        assert!(session.stream(9).is_none(), "the video route is retired");
        assert!(
            media(&mut session, datagram(9, b"gone")).is_empty(),
            "the deselected stream is no longer routable"
        );
        assert_eq!(
            media(&mut session, datagram(10, b"other")),
            vec![video_frame(2, 10, b"other")]
        );

        assert!(
            session.deselect(1).is_empty(),
            "a second deselect is silent"
        );
        assert!(session.deselect(99).is_empty());
    }

    #[test]
    fn a_subscribe_emits_the_negotiated_profile_and_waits_for_stream_assigned() {
        let mut session = ClientSession::new(profile());

        assert_eq!(
            select(&mut session, 7),
            ClientOutput::Subscribe {
                window: 7,
                profile: profile(),
            },
            "the subscribe carries the negotiated profile, audio layouts included"
        );
        assert_eq!(
            session.subscription(7).map(|sub| sub.stream),
            Some(None),
            "the subscription waits for an assignment"
        );

        assert!(
            media(&mut session, datagram(9, b"too early")).is_empty(),
            "a datagram before the assignment is not routed"
        );
        assert_eq!(session.ignored_media_datagrams(), 1);

        assign(&mut session, 7, 9);
        assert_eq!(
            session.subscription(7).and_then(|sub| sub.stream),
            Some(9),
            "the assignment binds the stream to the subscription"
        );

        assert_eq!(
            media(&mut session, datagram(9, b"now")),
            vec![video_frame(7, 9, b"now")]
        );

        assert!(
            control(&mut session, ControlMessage::WindowOpened(window(7))).is_empty(),
            "a repeated open does not subscribe twice"
        );
    }

    #[test]
    fn an_unknown_control_message_does_not_change_state() {
        let mut session = ClientSession::new(profile());
        select(&mut session, 7);
        assign(&mut session, 7, 9);

        // A kind this build does not define, with a body whose tags it also
        // does not know. It must decode as unknown and change nothing.
        let mut body = Vec::new();
        put_tlv(&mut body, 0x0300, &[0xAA, 0xBB]);
        let envelope = Envelope {
            kind: 0x7E01,
            flags: 0,
            body,
        };
        let mut bytes = Vec::new();
        encode_envelope(&mut bytes, &envelope).expect("unknown envelope encodes");

        assert_eq!(
            session
                .handle(ClientInput::ControlBytes(bytes))
                .expect("an unknown kind is ignored, not refused")
                .outputs,
            Vec::<ClientOutput>::new()
        );
        assert!(session.catalog().contains(7), "the catalog is unchanged");
        assert_eq!(
            session.subscription(7).and_then(|sub| sub.stream),
            Some(9),
            "the subscription is unchanged"
        );

        assert_eq!(
            media(&mut session, datagram(9, b"after")),
            vec![video_frame(7, 9, b"after")],
            "routing still works after an unknown message"
        );

        // A known kind with a malformed body is a different case: it is an
        // error, and the failed message must not have changed state either.
        let malformed = Envelope {
            kind: KIND_WINDOW_CLOSED,
            flags: 0,
            body: Vec::new(),
        };
        let mut bytes = Vec::new();
        encode_envelope(&mut bytes, &malformed).expect("empty body is a TLV list");
        assert_eq!(
            session.handle(ClientInput::ControlBytes(bytes)),
            Err(ClientError::Wire(WireError::MissingControlField {
                field: "window"
            }))
        );
        assert!(session.catalog().contains(7));
        assert!(session.subscription(7).is_some());
        assert_eq!(
            media(&mut session, datagram(9, b"still")),
            vec![video_frame(7, 9, b"still")]
        );
    }

    #[test]
    fn a_media_datagram_is_routed_to_its_window_stream() {
        let mut session = ClientSession::new(profile());
        select(&mut session, 1);
        select(&mut session, 2);
        assign(&mut session, 1, 9);
        assign(&mut session, 2, 10);

        assert_eq!(
            media(&mut session, datagram(10, b"window two")),
            vec![video_frame(2, 10, b"window two")],
            "the header's stream id selects the window"
        );

        assert!(
            media(&mut session, datagram(42, b"nobody's stream")).is_empty(),
            "an unassigned stream is ignored"
        );
        assert_eq!(
            session.ignored_media_datagrams(),
            1,
            "the ignored datagram is counted"
        );

        assert_eq!(
            session.stream(10).map(|state| state.datagrams),
            Some(1),
            "the routed stream counts what it delivered"
        );
    }

    #[test]
    fn a_malformed_media_datagram_is_dropped_and_counted() {
        let mut session = ClientSession::new(profile());
        select(&mut session, 7);
        assign(&mut session, 7, 9);

        assert!(
            media(&mut session, vec![0; 4]).is_empty(),
            "a malformed datagram is dropped, not returned as an error"
        );
        assert_eq!(session.ignored_media_datagrams(), 1);
        assert_eq!(
            media(&mut session, datagram(9, b"still alive")),
            vec![video_frame(7, 9, b"still alive")],
            "the session survives a malformed media datagram"
        );
    }

    #[test]
    fn a_frame_carries_its_media_header_and_extensions() {
        let mut session = ClientSession::new(profile());
        select(&mut session, 7);
        assign(&mut session, 7, 9);

        let fec = FecParams {
            scheme_id: FEC_SCHEME_RS,
            data_packets: 4,
            repair_packets: 1,
            group: 7,
            group_count: 2,
            group_index: 1,
        };
        let mut extensions = Vec::new();
        encode_fec_extension(&mut extensions, &fec);
        let header = MediaHeader {
            flags: FLAG_FEC_REPAIR,
            frame_seq: 42,
            packet_index: 3,
            packet_count: 5,
            ..video_header(9)
        };
        let datagram = datagram_from(header, &extensions, b"repair payload");

        let outputs = media(&mut session, datagram);
        assert_eq!(outputs.len(), 1);
        match &outputs[0] {
            ClientOutput::Frame {
                window,
                stream,
                header,
                extensions: got_extensions,
                data,
            } => {
                assert_eq!(*window, 7);
                assert_eq!(*stream, 9);
                assert_eq!(header.flags & FLAG_FEC_REPAIR, FLAG_FEC_REPAIR);
                assert_eq!(header.flags & FLAG_KEYFRAME, 0);
                assert_eq!(header.frame_seq, 42);
                assert_eq!(header.packet_index, 3);
                assert_eq!(header.packet_count, 5);
                assert_eq!(header.ext_len as usize, extensions.len());
                assert_eq!(got_extensions, &extensions);
                assert_eq!(data, b"repair payload");

                let tlvs = read_tlvs(got_extensions).expect("the area is a TLV list");
                let value = find_tlv(&tlvs, FEC_EXT_TAG).expect("the FEC tag survives");
                assert_eq!(
                    decode_fec_extension(value).expect("the FEC value survives"),
                    fec
                );
            }
            other => panic!("expected a frame, got {other:?}"),
        }
    }

    #[test]
    fn a_fec_extension_must_match_the_headers_packet_count() {
        let mut session = ClientSession::new(profile());
        select(&mut session, 7);
        assign(&mut session, 7, 9);

        let fec = FecParams {
            scheme_id: FEC_SCHEME_RS,
            data_packets: 2,
            repair_packets: 1,
            group: 3,
            group_count: 1,
            group_index: 0,
        };
        let mut extensions = Vec::new();
        encode_fec_extension(&mut extensions, &fec);

        // K + R = 3, but the header counts 2: the group is not the frame.
        let mut mismatched = video_header(9);
        mismatched.packet_count = 2;
        assert!(
            media(
                &mut session,
                datagram_from(mismatched, &extensions, b"short group")
            )
            .is_empty(),
            "a header that disagrees with its FEC extension is dropped"
        );
        assert_eq!(session.ignored_media_datagrams(), 1);
        assert_eq!(session.stream(9).map(|state| state.datagrams), Some(0));

        // A group over the 256-shard field is refused even if the header agrees.
        let oversized = FecParams {
            data_packets: 200,
            repair_packets: 100,
            ..fec
        };
        let mut oversized_extensions = Vec::new();
        encode_fec_extension(&mut oversized_extensions, &oversized);
        let mut header = video_header(9);
        header.packet_count = 300;
        assert!(
            media(
                &mut session,
                datagram_from(header, &oversized_extensions, b"too wide")
            )
            .is_empty(),
            "a group over the FEC field's order is dropped"
        );
        assert_eq!(session.ignored_media_datagrams(), 2);

        // The matching datagram is routed normally.
        let mut matched = video_header(9);
        matched.packet_count = 3;
        let outputs = media(
            &mut session,
            datagram_from(matched, &extensions, b"the group"),
        );
        assert_eq!(outputs.len(), 1);
        match &outputs[0] {
            ClientOutput::Frame {
                window,
                stream,
                header,
                extensions: got_extensions,
                data,
            } => {
                assert_eq!(*window, 7);
                assert_eq!(*stream, 9);
                assert_eq!(header.packet_count, 3);
                assert_eq!(got_extensions, &extensions);
                assert_eq!(data, b"the group");
            }
            other => panic!("expected a frame, got {other:?}"),
        }
        assert_eq!(session.ignored_media_datagrams(), 2);
        assert_eq!(session.stream(9).map(|state| state.datagrams), Some(1));
    }

    #[test]
    fn an_assignment_for_an_unselected_window_is_ignored() {
        let mut session = ClientSession::new(profile());

        let outputs = control(
            &mut session,
            ControlMessage::StreamAssigned {
                window: 7,
                stream: 9,
                descriptor: video_descriptor(7, 9),
            },
        );
        assert!(outputs.is_empty());
        assert_eq!(
            session.ignored_stream_assignments(),
            1,
            "only a subscribed window can be assigned a stream"
        );
        assert!(session.stream(9).is_none());
        assert!(media(&mut session, datagram(9, b"unroutable")).is_empty());
    }

    #[test]
    fn the_client_emits_its_hello_exactly_once() {
        let mut session = ClientSession::new(profile());

        assert_eq!(
            session.hello(),
            vec![ClientOutput::Hello {
                version: WIRE_VERSION,
                features: 0,
                profile: profile(),
            }],
            "the first call is the handshake, carrying the session profile"
        );
        assert!(
            session.hello().is_empty(),
            "a second call does not greet the host twice"
        );
    }

    #[test]
    fn a_bitrate_request_names_only_a_subscribed_window() {
        let mut session = ClientSession::new(profile());
        select(&mut session, 7);
        assign(&mut session, 7, 9);

        assert_eq!(
            session.request_bitrate(7, 8_000),
            vec![ClientOutput::BitrateUpdate {
                window: 7,
                kbps: 8_000
            }]
        );
        assert_eq!(
            session.subscription(7).map(|sub| sub.requested_kbps),
            Some(8_000),
            "the request is remembered on that subscription"
        );
        assert!(
            session.request_bitrate(8, 4_000).is_empty(),
            "an unsubscribed window has no target to change"
        );
        assert!(
            session.subscription(7).is_some(),
            "another window's request changes nothing"
        );
    }

    #[test]
    fn a_bitrate_request_before_assignment_emits_nothing() {
        let mut session = ClientSession::new(profile());
        select(&mut session, 7);

        assert!(
            session
                .subscription(7)
                .is_some_and(|sub| sub.stream.is_none())
        );
        assert!(
            session.request_bitrate(7, 8_000).is_empty(),
            "a subscription with no stream has no target to change"
        );
        assert_eq!(
            session.subscription(7).map(|sub| sub.requested_kbps),
            Some(profile().initial_bitrate_kbps),
            "the request is not recorded before an assignment"
        );
    }

    #[test]
    fn a_keyframe_request_is_emitted_only_after_assignment() {
        let mut session = ClientSession::new(profile());
        select(&mut session, 7);

        assert!(
            session.request_keyframe(7).is_empty(),
            "a subscription with no stream names nothing to key"
        );
        assert!(
            session.request_keyframe(8).is_empty(),
            "an unsubscribed window has no stream to key"
        );

        assign(&mut session, 7, 9);
        assert_eq!(
            session.request_keyframe(7),
            vec![ClientOutput::RequestKeyframe {
                window: 7,
                stream: 9,
            }],
            "the request names the stream the host assigned"
        );
    }

    #[test]
    fn a_host_error_retires_the_outstanding_subscribe() {
        let mut session = ClientSession::new(profile());
        select(&mut session, 7);

        assert!(
            control(
                &mut session,
                ControlMessage::Error {
                    code: UNKNOWN_WINDOW,
                    message: "no such window".to_string(),
                }
            )
            .is_empty(),
            "an error is a status, not an output message"
        );

        assert!(
            session.subscription(7).is_none(),
            "the refused subscription is retired"
        );
        let status = session.last_status().expect("the refusal is recorded");
        assert_eq!(status.refusal, Refusal::UnknownWindow);
        assert_eq!(status.refusal.code(), UNKNOWN_WINDOW);
        assert_eq!(status.window, Some(7));
        assert_eq!(status.message, "no such window");

        // A code that does not retire a subscription leaves a working route
        // alone. Reselect after the retirement above.
        session.deselect(7);
        assert_eq!(session.select(7).len(), 1);
        assign(&mut session, 7, 9);
        control(
            &mut session,
            ControlMessage::Error {
                code: PROFILE_LOCKED,
                message: "profile locked".to_string(),
            },
        );
        assert!(
            session.subscription(7).is_some(),
            "profile-locked does not drop a working route"
        );
        assert_eq!(
            session.last_status().and_then(|status| status.window),
            None,
            "a non-retiring refusal names no retired subscription"
        );
    }

    #[test]
    fn a_reassignment_retires_the_previous_stream_route() {
        let mut session = ClientSession::new(profile());
        select(&mut session, 7);
        assign(&mut session, 7, 9);
        assert_eq!(
            media(&mut session, datagram(9, b"old")),
            vec![video_frame(7, 9, b"old")]
        );

        assign(&mut session, 7, 12);
        assert!(
            session.stream(9).is_none(),
            "the replaced stream id is retired"
        );
        assert_eq!(session.stream(12).and_then(|state| state.window), Some(7));
        assert_eq!(
            session.subscription(7).and_then(|sub| sub.stream),
            Some(12),
            "the subscription points at the new stream"
        );
        assert_eq!(session.retired_stream_routes(), 1);
        assert!(
            media(&mut session, datagram(9, b"stale")).is_empty(),
            "the old stream no longer routes"
        );
        assert_eq!(
            media(&mut session, datagram(12, b"new")),
            vec![video_frame(7, 12, b"new")]
        );
    }

    #[test]
    fn an_audio_stream_is_routed_to_audio_not_to_a_window() {
        let mut session = ClientSession::new(profile());
        select(&mut session, 7);
        assign_audio(&mut session, 7, 11);

        assert_eq!(
            media(&mut session, audio_datagram(11, b"opus")),
            vec![audio_output(11, b"opus")],
            "audio has no window and is never routed as video"
        );
    }

    #[test]
    fn a_windowless_audio_assignment_needs_no_subscription() {
        let mut session = ClientSession::new(profile());

        let outputs = control(
            &mut session,
            ControlMessage::StreamAssigned {
                window: AUDIO_WINDOW,
                stream: 11,
                descriptor: audio_descriptor(11),
            },
        );

        assert!(outputs.is_empty(), "an assignment alone emits nothing");
        assert_eq!(
            session.ignored_stream_assignments(),
            0,
            "the session audio mix is assigned without a window subscription"
        );
        assert!(
            session.subscription(AUDIO_WINDOW).is_none(),
            "the sentinel is not a subscription owner"
        );
        assert_eq!(
            session.stream(11).map(|state| state.window),
            Some(None),
            "the route is stored with no window"
        );
        assert_eq!(
            session.stream(11).map(|state| state.descriptor.clone()),
            Some(audio_descriptor(11))
        );
    }

    #[test]
    fn a_windowless_audio_assignment_is_stored_as_the_session_mix() {
        let mut session = ClientSession::new(profile());
        assert!(!session.has_audio(), "no audio before an assignment");
        assert!(session.audio().is_none());

        control(
            &mut session,
            ControlMessage::StreamAssigned {
                window: AUDIO_WINDOW,
                stream: 11,
                descriptor: audio_descriptor(11),
            },
        );

        assert!(session.has_audio(), "the assigned mix is available");
        let audio = session.audio().expect("stored descriptor");
        assert_eq!(audio.stream_id, 11);
        assert_eq!(audio.codec_id, CODEC_OPUS);
        assert_eq!(audio.sample_rate, 48_000);
        assert_eq!(audio.channels, 2);
        assert_eq!(audio.layout, ChannelLayout::Stereo);
    }

    #[test]
    fn a_new_audio_assignment_replaces_the_stored_mix() {
        let mut session = ClientSession::new(profile());
        control(
            &mut session,
            ControlMessage::StreamAssigned {
                window: AUDIO_WINDOW,
                stream: 11,
                descriptor: audio_descriptor(11),
            },
        );
        control(
            &mut session,
            ControlMessage::StreamAssigned {
                window: AUDIO_WINDOW,
                stream: 12,
                descriptor: audio_descriptor(12),
            },
        );

        assert_eq!(session.audio().map(|audio| audio.stream_id), Some(12));
        assert!(
            session.stream(11).is_none(),
            "the replaced audio route is retired"
        );
        assert_eq!(session.retired_stream_routes(), 1);
    }

    #[test]
    fn a_video_assignment_leaves_audio_unassigned() {
        let mut session = ClientSession::new(profile());
        select(&mut session, 7);
        assign(&mut session, 7, 9);

        assert!(!session.has_audio());
        assert!(session.audio().is_none());
    }

    #[test]
    fn a_rejection_on_the_audio_window_assigns_no_audio() {
        let mut session = ClientSession::new(profile());
        control(
            &mut session,
            ControlMessage::StreamAssigned {
                window: AUDIO_WINDOW,
                stream: 9,
                descriptor: video_descriptor(AUDIO_WINDOW, 9),
            },
        );

        assert!(!session.has_audio());
        assert!(session.audio().is_none());
    }

    #[test]
    fn a_video_assignment_on_the_audio_window_is_rejected_and_counted() {
        let mut session = ClientSession::new(profile());

        let outputs = control(
            &mut session,
            ControlMessage::StreamAssigned {
                window: AUDIO_WINDOW,
                stream: 9,
                descriptor: video_descriptor(AUDIO_WINDOW, 9),
            },
        );

        assert!(outputs.is_empty());
        assert_eq!(
            session.ignored_stream_assignments(),
            1,
            "a video descriptor may not use the audio sentinel"
        );
        assert!(session.stream(9).is_none());
    }

    #[test]
    fn an_audio_assignment_at_an_unsubscribed_window_is_ignored() {
        let mut session = ClientSession::new(profile());

        control(
            &mut session,
            ControlMessage::StreamAssigned {
                window: 7,
                stream: 11,
                descriptor: audio_descriptor(11),
            },
        );

        assert_eq!(
            session.ignored_stream_assignments(),
            1,
            "only the sentinel is windowless; a non-zero window still subscribes"
        );
        assert!(session.stream(11).is_none());
    }

    #[test]
    fn an_audio_datagram_is_delivered_after_a_windowless_assignment() {
        let mut session = ClientSession::new(profile());
        control(
            &mut session,
            ControlMessage::StreamAssigned {
                window: AUDIO_WINDOW,
                stream: 11,
                descriptor: audio_descriptor(11),
            },
        );

        assert_eq!(
            media(&mut session, audio_datagram(11, b"opus")),
            vec![audio_output(11, b"opus")],
            "the assigned stream routes by its media header kind"
        );
        assert_eq!(session.stream(11).map(|state| state.datagrams), Some(1));
    }

    #[test]
    fn a_windowless_audio_assignment_does_not_retire_a_video_route() {
        let mut session = ClientSession::new(profile());
        select(&mut session, 7);
        assign(&mut session, 7, 9);

        control(
            &mut session,
            ControlMessage::StreamAssigned {
                window: AUDIO_WINDOW,
                stream: 11,
                descriptor: audio_descriptor(11),
            },
        );

        assert_eq!(
            session.retired_stream_routes(),
            0,
            "audio belongs to no window and replaces no video route"
        );
        assert_eq!(
            session.stream(9).and_then(|state| state.window),
            Some(7),
            "the video route is untouched"
        );
        assert_eq!(
            media(&mut session, datagram(9, b"video")),
            vec![video_frame(7, 9, b"video")]
        );
        assert_eq!(
            media(&mut session, audio_datagram(11, b"opus")),
            vec![audio_output(11, b"opus")]
        );
    }

    #[test]
    fn an_audio_stream_survives_its_assigning_window_closing() {
        let mut session = ClientSession::new(profile());
        select(&mut session, 7);
        assign_audio(&mut session, 7, 11);

        assert!(control(&mut session, ControlMessage::WindowClosed(7)).is_empty());
        assert!(!session.catalog().contains(7));
        assert!(session.subscription(7).is_none());
        assert!(
            session.stream(11).is_some(),
            "the session audio mix is not a window route"
        );
        assert_eq!(
            session.audio().map(|audio| audio.stream_id),
            Some(11),
            "closing a window cannot withdraw the session mix"
        );
        assert_eq!(
            media(&mut session, audio_datagram(11, b"still here")),
            vec![audio_output(11, b"still here")]
        );
    }

    #[test]
    fn an_audio_header_on_a_video_stream_is_counted_as_ignored() {
        let mut session = ClientSession::new(profile());
        select(&mut session, 7);
        assign(&mut session, 7, 9);

        let wrong_kind = datagram_from(audio_header(9), &[], b"not video");
        assert!(media(&mut session, wrong_kind).is_empty());
        assert_eq!(
            session.ignored_media_datagrams(),
            1,
            "a header kind that disagrees with the descriptor is ignored"
        );
        assert_eq!(session.stream(9).map(|state| state.datagrams), Some(0));
    }

    #[test]
    fn a_catalog_change_updates_metadata_without_resubscribing() {
        let mut session = ClientSession::new(profile());
        select(&mut session, 7);

        let mut renamed = window(7);
        renamed.title = "renamed".to_string();
        renamed.width = 1280;
        assert!(
            control(&mut session, ControlMessage::WindowChanged(renamed)).is_empty(),
            "a metadata change is not a new subscription"
        );

        let info = session.catalog().get(7).expect("the window is still open");
        assert_eq!(info.title, "renamed");
        assert_eq!(info.width, 1280);
        assert_eq!(session.catalog().len(), 1);
        assert_eq!(
            session.subscription(7).map(|sub| sub.stream),
            Some(None),
            "the subscription is unchanged"
        );

        assert!(
            control(&mut session, ControlMessage::PrimaryChanged(Some(7))).is_empty(),
            "a primary hint is not a subscription transition"
        );
        assert_eq!(session.catalog().primary(), Some(7));
        assert!(
            session
                .catalog()
                .get(7)
                .expect("the window is still open")
                .primary
        );

        assert!(
            control(&mut session, ControlMessage::WindowChanged(window(99))).is_empty(),
            "a change for a window that never opened is ignored"
        );
        assert!(!session.catalog().contains(99));
    }

    #[test]
    fn a_window_changed_to_not_primary_clears_the_primary_hint() {
        let mut session = ClientSession::new(profile());

        assert!(
            control(
                &mut session,
                ControlMessage::WindowOpened(primary_window(7))
            )
            .is_empty(),
            "the primary flag is catalog metadata, not a subscribe"
        );
        assert_eq!(session.catalog().primary(), Some(7));

        assert!(
            control(&mut session, ControlMessage::WindowChanged(window(7))).is_empty(),
            "the record now says this window is not primary"
        );
        assert_eq!(session.catalog().primary(), None);
        assert!(
            !session
                .catalog()
                .get(7)
                .expect("the window is still open")
                .primary
        );
    }

    #[test]
    fn a_stream_cannot_be_assigned_to_a_second_window() {
        let mut session = ClientSession::new(profile());
        select(&mut session, 1);
        select(&mut session, 2);
        assign(&mut session, 1, 9);

        assert!(
            control(
                &mut session,
                ControlMessage::StreamAssigned {
                    window: 2,
                    stream: 9,
                    descriptor: video_descriptor(2, 9),
                }
            )
            .is_empty()
        );
        assert_eq!(
            session.ignored_stream_assignments(),
            1,
            "a stream id keeps its first route"
        );
        assert_eq!(
            session.stream(9).and_then(|state| state.window),
            Some(1),
            "the first window still owns the stream"
        );
        assert_eq!(
            media(&mut session, datagram(9, b"first route")),
            vec![video_frame(1, 9, b"first route")]
        );
    }

    #[test]
    fn frames_and_bytes_are_cumulative_and_not_reset_by_building_a_report() {
        let mut session = ClientSession::new(profile());
        select(&mut session, 7);
        assign(&mut session, 7, 9);
        media(&mut session, datagram_seq(9, 1, b"aa"));

        let first = match session.report(0) {
            ClientOutput::Feedback(report) => report,
            other => panic!("expected a report, got {other:?}"),
        };
        assert_eq!(first.samples[0].frames, 1);
        assert_eq!(first.samples[0].bytes, 2);
        assert_eq!(first.samples[0].received_packets, 1);

        media(&mut session, datagram_seq(9, 2, b"bbb"));
        let second = match session.report(1) {
            ClientOutput::Feedback(report) => report,
            other => panic!("expected a report, got {other:?}"),
        };
        assert_eq!(
            second.samples[0].frames, 2,
            "the second report counts both frames, not just the newest"
        );
        assert_eq!(
            second.samples[0].bytes, 5,
            "bytes are cumulative since assignment"
        );
        assert_eq!(
            second.samples[0].received_packets, 2,
            "received packets are cumulative since assignment"
        );
    }

    #[test]
    fn a_report_counts_received_packets_and_the_longest_missing_run() {
        let mut session = ClientSession::new(profile());
        select(&mut session, 7);
        assign(&mut session, 7, 9);

        // Frame 1, six packets announced. Indexes 0 and 1 arrive, then 4:
        // packets 2 and 3 form one missing run of two.
        media(&mut session, datagram_packet(9, 1, 0, 6, b"p0"));
        media(&mut session, datagram_packet(9, 1, 1, 6, b"p1"));
        media(&mut session, datagram_packet(9, 1, 4, 6, b"p4"));

        let first = match session.report(0) {
            ClientOutput::Feedback(report) => report,
            other => panic!("expected a report, got {other:?}"),
        };
        assert_eq!(first.samples[0].received_packets, 3);
        assert_eq!(
            first.samples[0].longest_burst, 2,
            "packets 2 and 3 are the longest run"
        );
        assert_eq!(
            first.samples[0].unrecoverable_frames, 0,
            "nothing abandons a frame until FEC recovery lands"
        );

        // A second report with no traffic measures a clean interval: the run
        // was reported once and the next interval starts at zero.
        let second = match session.report(1) {
            ClientOutput::Feedback(report) => report,
            other => panic!("expected a report, got {other:?}"),
        };
        assert_eq!(second.samples[0].longest_burst, 0);
        assert_eq!(
            second.samples[0].received_packets, 3,
            "received packets stay cumulative"
        );
    }

    #[test]
    fn a_fec_group_that_lost_packets_reports_its_run_and_its_neighbours_do_not() {
        let mut session = ClientSession::new(profile());
        select(&mut session, 7);
        assign(&mut session, 7, 9);

        // Frame 1 is two groups of four data packets with one repair each.
        // Group 0 arrives whole; group 1 loses data indexes 1 and 2 and keeps
        // its repair. The repair is not data, so group 1's tail is not a run.
        for index in 0..4 {
            media(
                &mut session,
                datagram_fec_packet(9, 1, fec_split_group(4, 1, 0, 0), index, b"g0"),
            );
        }
        media(
            &mut session,
            datagram_fec_packet(9, 1, fec_split_group(4, 1, 0, 0), 4, b"r0"),
        );
        media(
            &mut session,
            datagram_fec_packet(9, 1, fec_split_group(4, 1, 1, 1), 0, b"g1"),
        );
        media(
            &mut session,
            datagram_fec_packet(9, 1, fec_split_group(4, 1, 1, 1), 3, b"g1"),
        );
        media(
            &mut session,
            datagram_fec_packet(9, 1, fec_split_group(4, 1, 1, 1), 4, b"r1"),
        );

        assert_eq!(
            reported_burst(&mut session),
            2,
            "group 1 lost exactly data indexes 1 and 2, and no group counts the other's packets"
        );
    }

    #[test]
    fn losing_every_repair_packet_is_not_a_missing_run() {
        let mut session = ClientSession::new(profile());
        select(&mut session, 7);
        assign(&mut session, 7, 9);

        // Frame 1 announces four data packets and two repairs; every data
        // packet arrives and both repairs are lost. The decoder has the whole
        // frame, so the loss is not a burst.
        for index in 0..4 {
            media(
                &mut session,
                datagram_fec_packet(9, 1, fec_group(4, 2, 0), index, b"d"),
            );
        }
        // Frame 2's first packet closes frame 1.
        media(
            &mut session,
            datagram_fec_packet(9, 2, fec_group(4, 1, 0), 0, b"next"),
        );

        assert_eq!(
            reported_burst(&mut session),
            0,
            "missing repair packets are not missing data packets"
        );
    }

    #[test]
    fn a_group_whose_data_all_arrived_reports_no_burst() {
        let mut session = ClientSession::new(profile());
        select(&mut session, 7);
        assign(&mut session, 7, 9);

        for index in 0..5 {
            media(&mut session, datagram_packet(9, 1, index, 5, b"p"));
        }
        // The next frame closes frame 1's interval at its last data index.
        media(&mut session, datagram_packet(9, 2, 0, 1, b"next"));

        assert_eq!(
            reported_burst(&mut session),
            0,
            "a whole frame leaves nothing missing"
        );
    }

    #[test]
    fn a_group_that_lost_its_tail_counts_the_tail() {
        let mut session = ClientSession::new(profile());
        select(&mut session, 7);
        assign(&mut session, 7, 9);

        // Group 0 of frame 1 announced four data packets and one repair;
        // indexes 0 and 1 arrived. Frame 2 proves the group is over, so 2 and
        // 3 are one run of two.
        media(
            &mut session,
            datagram_fec_packet(9, 1, fec_group(4, 1, 0), 0, b"d0"),
        );
        media(
            &mut session,
            datagram_fec_packet(9, 1, fec_group(4, 1, 0), 1, b"d1"),
        );
        media(
            &mut session,
            datagram_fec_packet(9, 2, fec_group(4, 1, 0), 0, b"next"),
        );

        assert_eq!(
            reported_burst(&mut session),
            2,
            "the group's missing data tail is a run"
        );
    }

    #[test]
    fn a_group_that_only_sent_repairs_is_not_a_run() {
        let mut session = ClientSession::new(profile());
        select(&mut session, 7);
        assign(&mut session, 7, 9);

        // Frame 1's group 0 arrives whole. Group 1 loses every data packet and
        // keeps only its repair: no data packet was seen, so the group has no
        // interval and contributes no run. Its loss belongs to `lost_packets`.
        for index in 0..4 {
            media(
                &mut session,
                datagram_fec_packet(9, 1, fec_split_group(4, 1, 0, 0), index, b"g0"),
            );
        }
        media(
            &mut session,
            datagram_fec_packet(9, 1, fec_split_group(4, 1, 1, 1), 4, b"r1"),
        );
        media(
            &mut session,
            datagram_fec_packet(9, 2, fec_group(4, 1, 0), 0, b"next"),
        );

        assert_eq!(
            reported_burst(&mut session),
            0,
            "repair-only loss is not a run of missing data"
        );
    }

    #[test]
    fn a_late_packet_from_the_previous_frame_does_not_move_the_current_burst() {
        let mut session = ClientSession::new(profile());
        select(&mut session, 7);
        assign(&mut session, 7, 9);

        // Frame 1 completes, frame 2 completes, and only then does frame 1's
        // last packet turn up. Measuring it would close frame 2 early and
        // report its (already present) tail as missing.
        for index in 0..4 {
            media(
                &mut session,
                datagram_fec_packet(9, 1, fec_group(4, 1, 0), index, b"f1"),
            );
        }
        for index in 0..4 {
            media(
                &mut session,
                datagram_fec_packet(9, 2, fec_group(4, 1, 0), index, b"f2"),
            );
        }
        media(
            &mut session,
            datagram_fec_packet(9, 1, fec_group(4, 1, 0), 3, b"late"),
        );

        assert_eq!(
            reported_burst(&mut session),
            0,
            "a straggler from an older frame is not part of the current interval"
        );
    }

    #[test]
    fn a_late_packet_from_an_earlier_group_does_not_close_the_current_one() {
        let mut session = ClientSession::new(profile());
        select(&mut session, 7);
        assign(&mut session, 7, 9);

        // Frame 1's group 0 completes, then group 1 shows indexes 0 and 1 of
        // four. Group 0's last packet arrives late: it must not close group 1,
        // which still has two data packets outstanding.
        for index in 0..4 {
            media(
                &mut session,
                datagram_fec_packet(9, 1, fec_split_group(4, 1, 0, 0), index, b"g0"),
            );
        }
        media(
            &mut session,
            datagram_fec_packet(9, 1, fec_split_group(4, 1, 1, 1), 0, b"g1"),
        );
        media(
            &mut session,
            datagram_fec_packet(9, 1, fec_split_group(4, 1, 1, 1), 1, b"g1"),
        );
        media(
            &mut session,
            datagram_fec_packet(9, 1, fec_split_group(4, 1, 0, 0), 3, b"late"),
        );

        assert_eq!(
            reported_burst(&mut session),
            0,
            "the earlier group's straggler must not fabricate a tail in group 1"
        );

        // Group 1 is still being walked, so frame 2 closes it and its tail of
        // two is measured exactly once.
        media(
            &mut session,
            datagram_fec_packet(9, 2, fec_group(4, 1, 0), 0, b"next"),
        );
        assert_eq!(
            reported_burst(&mut session),
            2,
            "the current interval survived the straggler and closes with its own tail"
        );
    }

    #[test]
    fn a_frame_without_a_fec_extension_still_tracks_its_data_indexes() {
        let mut session = ClientSession::new(profile());
        select(&mut session, 7);
        assign(&mut session, 7, 9);

        // No extension: the header's packet count is the data count, so index 4
        // of five announces indexes 2 and 3 missing.
        media(&mut session, datagram_packet(9, 1, 0, 5, b"p0"));
        media(&mut session, datagram_packet(9, 1, 1, 5, b"p1"));
        media(&mut session, datagram_packet(9, 1, 4, 5, b"p4"));

        assert_eq!(
            reported_burst(&mut session),
            2,
            "an unprotected frame has no repair packets and one interval"
        );
    }

    #[test]
    fn the_tail_of_a_frame_is_a_missing_run_when_the_next_frame_starts() {
        let mut session = ClientSession::new(profile());
        select(&mut session, 7);
        assign(&mut session, 7, 9);

        // Frame 1 announced five packets; only 0 and 1 arrived. Frame 2's
        // first packet proves frame 1 is over, so 2, 3 and 4 are a run of
        // three.
        media(&mut session, datagram_packet(9, 1, 0, 5, b"a"));
        media(&mut session, datagram_packet(9, 1, 1, 5, b"b"));
        media(&mut session, datagram_packet(9, 2, 0, 1, b"c"));

        let report = match session.report(0) {
            ClientOutput::Feedback(report) => report,
            other => panic!("expected a report, got {other:?}"),
        };
        assert_eq!(report.samples[0].longest_burst, 3);
    }

    #[test]
    fn an_unrecoverable_frame_is_reported_against_its_stream() {
        let mut session = ClientSession::new(profile());
        select(&mut session, 7);
        assign(&mut session, 7, 9);

        assert!(session.note_unrecoverable_frame(9));
        assert!(
            !session.note_unrecoverable_frame(99),
            "a stream this session never routed has no counter to bump"
        );

        let report = match session.report(0) {
            ClientOutput::Feedback(report) => report,
            other => panic!("expected a report, got {other:?}"),
        };
        assert_eq!(report.samples[0].unrecoverable_frames, 1);
        assert_eq!(
            report.samples[0].longest_burst, 1,
            "an abandoned frame implies a missing run of at least one packet"
        );
        assert_eq!(
            report.samples[0].received_packets, 0,
            "counting an abandoned frame does not invent received packets"
        );
    }

    #[test]
    fn repaired_packets_are_reported_against_their_stream() {
        let mut session = ClientSession::new(profile());
        select(&mut session, 7);
        assign(&mut session, 7, 9);

        assert!(session.note_repaired_packets(9, 3));
        assert!(session.note_repaired_packets(9, 2));
        assert!(
            !session.note_repaired_packets(99, 1),
            "a stream this session never routed has no counter to bump"
        );

        let report = match session.report(0) {
            ClientOutput::Feedback(report) => report,
            other => panic!("expected a report, got {other:?}"),
        };
        assert_eq!(report.samples[0].repaired_packets, 5);
    }

    #[test]
    fn lost_packets_are_reported_against_their_stream() {
        let mut session = ClientSession::new(profile());
        select(&mut session, 7);
        assign(&mut session, 7, 9);

        assert!(session.note_lost_packets(9, 3));
        assert!(session.note_lost_packets(9, 2));
        assert!(
            !session.note_lost_packets(99, 1),
            "a stream this session never routed has no counter to bump"
        );

        let report = match session.report(0) {
            ClientOutput::Feedback(report) => report,
            other => panic!("expected a report, got {other:?}"),
        };
        assert_eq!(report.samples[0].lost_packets, 5);
        assert_eq!(
            report.samples[0].received_packets, 0,
            "counting loss does not invent received packets"
        );
    }

    #[test]
    fn repair_packets_are_not_counted_as_received_data() {
        let mut session = ClientSession::new(profile());
        select(&mut session, 7);
        assign(&mut session, 7, 9);

        // Four data packets and two repairs all arrive.
        for index in 0..4 {
            media(
                &mut session,
                datagram_fec_packet(9, 1, fec_group(4, 2, 0), index, b"d"),
            );
        }
        for index in 4..6 {
            media(
                &mut session,
                datagram_fec_packet(9, 1, fec_group(4, 2, 0), index, b"r"),
            );
        }

        let report = match session.report(0) {
            ClientOutput::Feedback(report) => report,
            other => panic!("expected a report, got {other:?}"),
        };
        assert_eq!(
            report.samples[0].received_packets, 4,
            "the two repair packets carry no frame data"
        );
        assert_eq!(
            report.samples[0].lost_packets, 0,
            "losing nothing means nothing was lost"
        );
    }

    #[test]
    fn a_report_and_a_probe_are_built_from_session_state() {
        let mut session = ClientSession::new(profile());
        select(&mut session, 7);
        assign(&mut session, 7, 9);
        media(&mut session, datagram_seq(9, 1, b"aa"));
        media(&mut session, datagram_seq(9, 2, b"bbb"));

        match session.report(42) {
            ClientOutput::Feedback(report) => {
                assert_eq!(report.sample_seq, 42);
                assert_eq!(report.samples.len(), 1);
                let sample = &report.samples[0];
                assert_eq!(sample.stream_id, 9);
                assert_eq!(sample.frames, 2, "two frame sequences were seen");
                assert_eq!(sample.bytes, 5, "payload bytes only");
                assert_eq!(sample.path, PathKind::Unknown);
            }
            other => panic!("expected a report, got {other:?}"),
        }

        match session.clock_probe(77, 1_000) {
            ClientOutput::ClockProbe(probe) => {
                assert_eq!(probe.nonce, 77);
                assert_eq!(probe.client_send_us, 1_000);
                assert_eq!(probe.client_recv_us, 0);
            }
            other => panic!("expected a probe, got {other:?}"),
        }

        let from_host = ClockProbe {
            nonce: 88,
            client_send_us: 100,
            host_recv_us: 200,
            host_send_us: 300,
            client_recv_us: 0,
        };
        assert!(control(&mut session, ControlMessage::ClockProbe(from_host)).is_empty());
        assert_eq!(session.last_probe(), Some(&from_host));

        let completed = session.complete_clock_probe(400);
        assert_eq!(
            completed,
            vec![ClientOutput::ClockProbe(ClockProbe {
                client_recv_us: 400,
                ..from_host
            })]
        );
        assert!(
            session.complete_clock_probe(500).is_empty(),
            "a probe is answered once"
        );
    }

    #[test]
    fn a_client_can_only_send_input_for_a_window_it_selected() {
        let mut session = ClientSession::new(profile());

        assert!(
            session.send_input(InputMessage::Key(key(7))).is_empty(),
            "an unselected window has no input route"
        );
        assert!(
            session
                .send_input(InputMessage::Pointer(pointer(7)))
                .is_empty(),
            "an unselected window has no pointer route"
        );
        assert_eq!(
            session.ignored_input_events(),
            2,
            "refused input is counted instead of sent"
        );

        select(&mut session, 7);
        assert_eq!(
            session.send_input(InputMessage::Key(key(7))),
            vec![ClientOutput::Control(ControlMessage::KeyInput(key(7)))]
        );
        assert_eq!(
            session.send_input(InputMessage::Pointer(pointer(7))),
            vec![ClientOutput::Control(ControlMessage::PointerInput(
                pointer(7)
            ))]
        );
        assert_eq!(
            session.ignored_input_events(),
            2,
            "input for a selected window is not counted as refused"
        );

        select(&mut session, 8);
        assert!(
            session.send_input(InputMessage::Key(key(8))).len() == 1,
            "each selected window has its own input route"
        );
        assert!(
            session
                .send_input(InputMessage::Pointer(pointer(9)))
                .is_empty(),
            "a window that was never selected stays unroutable"
        );
        assert_eq!(session.ignored_input_events(), 3);
    }

    #[test]
    fn a_control_request_is_emitted_for_a_selected_window() {
        let mut session = ClientSession::new(profile());

        assert!(
            session.request_control(7).is_empty(),
            "a viewer cannot request a window it did not select"
        );
        assert!(
            !session.request_control(7).iter().any(|output| matches!(
                output,
                ClientOutput::Control(ControlMessage::ControlRequest { .. })
            )),
            "the refusal is silence, not a request"
        );

        select(&mut session, 7);
        assert_eq!(
            session.request_control(7),
            vec![ClientOutput::Control(ControlMessage::ControlRequest {
                window: 7,
            })],
            "requesting control names the selected window and no request id"
        );
    }

    #[test]
    fn a_grant_records_the_lease_and_a_release_clears_it() {
        let mut session = ClientSession::new(profile());

        assert!(
            !session.apply_input_grant(7, 11),
            "a grant for an unselected window is ignored"
        );
        assert_eq!(session.input_lease(7), None);

        select(&mut session, 7);
        assert!(
            session.apply_input_grant(7, 11),
            "a selected window records its lease"
        );
        assert_eq!(session.input_lease(7), Some(11));
        assert!(
            !session.apply_input_grant(7, 11),
            "the same lease is not newer than the recorded one"
        );
        assert!(
            !session.apply_input_grant(7, 10),
            "an older lease is ignored"
        );
        assert_eq!(
            session.input_lease(7),
            Some(11),
            "a stale grant leaves the recorded lease alone"
        );
        assert!(
            session.apply_input_grant(7, 12),
            "a newer lease replaces the recorded one"
        );
        assert_eq!(session.input_lease(7), Some(12));

        assert!(
            !session.apply_input_grant(8, 12),
            "a grant for another, unselected window is ignored"
        );
        assert_eq!(session.input_lease(8), None);
        assert_eq!(
            session.input_lease(7),
            Some(12),
            "the other window's grant did not move this lease"
        );

        assert_eq!(
            session.release_control(7),
            vec![ClientOutput::Control(ControlMessage::ControlReleased {
                window: 7,
                reason: CONTROL_RELEASE_RELEASED,
            })],
            "releasing control sends the release reason"
        );
        assert_eq!(
            session.input_lease(7),
            None,
            "a release clears the local lease"
        );
        assert!(
            session.release_control(7).is_empty(),
            "a second release has no lease to give up"
        );

        assert!(session.apply_input_grant(7, 13));
        let granted = ControlMessage::ControlGranted {
            window: 7,
            controller_label: None,
            lease: 21,
        };
        let outcome = control_outcome(&mut session, granted.clone());
        assert_eq!(
            outcome.control,
            Some(granted),
            "a host grant is surfaced to the caller"
        );
        assert_eq!(outcome.catalog, None);
        assert!(
            outcome.outputs.is_empty(),
            "a grant is not echoed to the host"
        );
        assert_eq!(
            session.input_lease(7),
            Some(13),
            "a grant is not auto-applied; the caller decides whether it is its own"
        );
        assert!(
            session.apply_input_grant(7, 21),
            "the caller records the grant it owns"
        );
        assert_eq!(session.input_lease(7), Some(21));

        let released = ControlMessage::ControlReleased {
            window: 7,
            reason: CONTROL_RELEASE_TIMEOUT,
        };
        let outcome = control_outcome(&mut session, released.clone());
        assert_eq!(
            outcome.control,
            Some(released),
            "a host release is surfaced too"
        );
        assert_eq!(
            session.input_lease(7),
            None,
            "a host release clears the recorded lease"
        );
    }

    #[test]
    fn a_control_decision_names_the_request_and_accepts_or_declines() {
        let mut session = ClientSession::new(profile());

        assert_eq!(
            session.decide_control(42, true),
            vec![ClientOutput::Control(ControlMessage::ControlDecision {
                request_id: 42,
                accept: true,
            })],
            "the decision echoes the host's request id and accepts"
        );
        assert_eq!(
            session.decide_control(42, false),
            vec![ClientOutput::Control(ControlMessage::ControlDecision {
                request_id: 42,
                accept: false,
            })],
            "the same request can be declined without inventing an id"
        );
    }

    #[test]
    fn a_grant_is_surfaced_and_not_auto_applied_to_every_viewer() {
        let granted = ControlMessage::ControlGranted {
            window: 7,
            controller_label: Some("someone else".to_string()),
            lease: 21,
        };
        let mut first = ClientSession::new(profile());
        let mut second = ClientSession::new(profile());
        select(&mut first, 7);
        select(&mut second, 7);

        for viewer in [&mut first, &mut second] {
            let outcome = control_outcome(viewer, granted.clone());
            assert_eq!(
                outcome.control,
                Some(granted.clone()),
                "every viewer is told about the grant"
            );
            assert_eq!(outcome.catalog, None);
            assert!(
                outcome.outputs.is_empty(),
                "a viewer answers nothing to a grant it did not request"
            );
            assert_eq!(
                viewer.input_lease(7),
                None,
                "a grant is never auto-applied: the caller decides whether it answers its own request"
            );
        }

        assert!(
            first.apply_input_grant(7, 21),
            "the caller that owns the grant records it explicitly"
        );
        assert_eq!(first.input_lease(7), Some(21));
        assert_eq!(second.input_lease(7), None, "another viewer stays a viewer");
    }

    #[test]
    fn a_requested_and_rejected_input_reach_the_caller() {
        let mut session = ClientSession::new(profile());
        select(&mut session, 7);

        let requested = ControlMessage::ControlRequested {
            window: 7,
            request_id: 42,
            requester_label: Some("guest".to_string()),
        };
        let outcome = control_outcome(&mut session, requested.clone());
        assert_eq!(
            outcome.control,
            Some(requested),
            "the relayed request and its host-assigned id reach the caller"
        );
        assert_eq!(outcome.catalog, None);
        assert!(outcome.outputs.is_empty());
        assert_eq!(
            session.decide_control(42, false),
            vec![ClientOutput::Control(ControlMessage::ControlDecision {
                request_id: 42,
                accept: false,
            })],
            "the caller can decline the request it was shown"
        );

        let rejected = ControlMessage::InputRejected {
            window: 7,
            reason: INPUT_REJECT_NOT_CONTROLLER,
        };
        let outcome = control_outcome(&mut session, rejected.clone());
        assert_eq!(
            outcome.control,
            Some(rejected),
            "a rejected key reaches the caller with its reason"
        );
        assert_eq!(outcome.catalog, None);
        assert!(outcome.outputs.is_empty());
    }

    #[test]
    fn a_control_rejection_reaches_the_caller() {
        let mut session = ClientSession::new(profile());
        select(&mut session, 7);

        let refused = ControlMessage::ControlRejected {
            window: 7,
            request_id: 42,
            reason: CONTROL_REJECT_DECLINED,
        };
        let outcome = control_outcome(&mut session, refused.clone());
        assert_eq!(
            outcome.control,
            Some(refused),
            "a refused lease request reaches the caller with its id and reason"
        );
        assert_eq!(outcome.catalog, None);
        assert!(outcome.outputs.is_empty());
        assert_eq!(session.input_lease(7), None, "a rejection grants nothing");
    }

    #[test]
    fn deselecting_or_closing_a_window_clears_its_lease() {
        let mut session = ClientSession::new(profile());
        select(&mut session, 7);
        assert!(session.apply_input_grant(7, 11));

        assert_eq!(
            session.deselect(7),
            vec![ClientOutput::Unsubscribe { window: 7 }],
            "deselect still emits exactly the unsubscribe"
        );
        assert_eq!(
            session.input_lease(7),
            None,
            "a deselected window has no lease"
        );

        assert_eq!(session.select(7).len(), 1, "the window can be reselected");
        assert!(
            session.apply_input_grant(7, 12),
            "a reselected window starts as a viewer and takes a new grant"
        );
        assert_eq!(session.input_lease(7), Some(12));

        select(&mut session, 8);
        assert!(session.apply_input_grant(8, 13));
        control(&mut session, ControlMessage::WindowClosed(8));
        assert_eq!(
            session.input_lease(8),
            None,
            "a host-closed window has no lease"
        );
    }

    #[test]
    fn an_input_hello_is_built_as_a_control_message() {
        let session = ClientSession::new(profile());
        let capabilities = INPUT_CAP_TEXT | INPUT_CAP_SCROLL;

        assert_eq!(
            session.input_hello(InputMode::Physical, capabilities, Some("us".to_string())),
            vec![ClientOutput::Control(ControlMessage::InputHello {
                mode: InputMode::Physical,
                capabilities,
                client_layout: Some("us".to_string()),
            })]
        );
    }
}
