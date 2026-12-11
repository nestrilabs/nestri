//! Host session state: the window catalog, client subscriptions and one
//! encoder per `(client, window, codec, profile)`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::{Duration, Instant};

use nesprotocol::v4::audio::{AudioStreamDescriptor, LAYOUT_ID_STEREO};
use nesprotocol::v4::control::{
    AUDIO_LAYOUT_RESERVED, AUDIO_WINDOW, ClientProfile, ControlMessage, WindowInfo,
    supports_audio_layout,
};
use nesprotocol::v4::errors;
use nesprotocol::v4::fec::{
    FEC_PREFIX_LEN, FEC_SCHEME_RS, FecInput, FecParams, MAX_REPAIR_PACKETS, MAX_SHARDS,
    encode_repair, repair_packets,
};
use nesprotocol::v4::ids::{ClientId, SessionId, StreamId, WIRE_VERSION, WindowId};
use nesprotocol::v4::media::{
    FEC_EXT_LEN, FLAG_FEC_DATA, FLAG_FEC_REPAIR, FLAG_KEYFRAME, MAX_MEDIA_PAYLOAD,
    MAX_MEDIA_PAYLOAD_PROTECTED, MEDIA_HEADER_LEN, MEDIA_VERSION, MediaHeader, MediaKind,
    StreamDescriptor, VideoStreamDescriptor, encode_fec_extension, encode_media_header,
};
use nesprotocol::v4::report::{ReceiverReport, StreamSample};

use crate::encoder::{
    CaptureFormat, CapturedFrame, EncodeError, EncodedFrame, EncodedSlot, EncoderFactory,
    FrameEncoder,
};
use crate::worker::{EncodeWorkerFactory, EncodeWorkerHandle, WorkerResult, WorkerSubmit};

/// Why the host refused one client's request.
///
/// The codes are [`nesprotocol::v4::errors`] in the session block
/// (`0x0300..=0x03FF`). They travel in [`ControlMessage::Error`], so the client
/// can tell a budget refusal from a bad subscription without reading the
/// message text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, thiserror::Error)]
#[non_exhaustive]
pub enum HostError {
    /// A subscription named a window the catalog does not hold.
    #[error("subscription names a window that is not open")]
    UnknownWindow,
    /// The request would change a profile that was already negotiated.
    #[error("the encode profile was already negotiated and cannot change")]
    ProfileLocked,
    /// The profile describes no picture or no picture budget.
    #[error("the encode profile has no codec, bit depth, picture size, frame rate or bitrate")]
    InvalidProfile,
    /// The client speaks a wire version this host does not.
    #[error("the client speaks wire version {version}, this host speaks {expected}")]
    UnsupportedWireVersion {
        /// The version the client announced.
        version: u16,
        /// The version this host speaks.
        expected: u16,
    },
    /// A subscription arrived before the client's `Hello` was accepted.
    #[error("no handshake has been accepted from this client")]
    HandshakeRequired,
    /// A bitrate target of zero names no picture budget.
    #[error("a bitrate target of zero says nothing about the picture")]
    InvalidBitrate,
    /// The encoder factory has no room for another session.
    #[error(
        "no encoder is available for this subscription: {active} of {limit} encoder slots are in use"
    )]
    EncoderBudgetExhausted {
        /// Sessions already holding an encoder.
        active: usize,
        /// The host's cap.
        limit: usize,
    },
    /// The encoder factory refused the profile or window.
    #[error("the encoder refused this profile or window")]
    EncoderRefused,
    /// A session's encoder failed and no replacement could be made.
    #[error("the encode session failed")]
    EncodeFailed,
    /// The window is catalogued, but no capture source can supply its pixels.
    ///
    /// A compositor-only window without a complete, fenced buffer and a 2A
    /// layer host asked for a window that is not its layer surface share this
    /// refusal, because the client's remedy is the same: nothing will ever be
    /// encoded for this window as it stands.
    #[error("the window has no capture source available")]
    CaptureUnavailable,
}

impl HostError {
    /// The stable code carried in [`ControlMessage::Error`].
    pub const fn code(self) -> u16 {
        match self {
            Self::UnknownWindow => errors::UNKNOWN_WINDOW,
            Self::ProfileLocked => errors::PROFILE_LOCKED,
            Self::InvalidProfile => errors::INVALID_PROFILE,
            Self::UnsupportedWireVersion { .. } => errors::UNSUPPORTED_WIRE_VERSION,
            Self::HandshakeRequired => errors::HANDSHAKE_REQUIRED,
            Self::InvalidBitrate => errors::INVALID_BITRATE,
            Self::EncoderBudgetExhausted { .. } => errors::ENCODER_BUDGET_EXHAUSTED,
            Self::EncoderRefused => errors::ENCODER_REFUSED,
            Self::EncodeFailed => errors::ENCODE_FAILED,
            Self::CaptureUnavailable => errors::CAPTURE_UNAVAILABLE,
        }
    }

    /// A human-readable message. The code is the stable part.
    ///
    /// The budget refusal names the cap and how much of it is in use, so the
    /// client is not left guessing whether waiting will help.
    pub fn message(self) -> String {
        self.to_string()
    }

    /// This refusal as the control message a client receives.
    pub fn into_message(self) -> ControlMessage {
        ControlMessage::Error {
            code: self.code(),
            message: self.message(),
        }
    }
}

/// The fields of a profile that identify an encode session.
///
/// `initial_bitrate_kbps` is deliberately absent: it is the starting target,
/// not the profile. The bitrate is the one thing that may move after
/// negotiation, and a target change must not create a second session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ProfileKey {
    codec_id: u16,
    bit_depth: u8,
    chroma: u8,
    width: u32,
    height: u32,
    fps: u16,
    audio_layouts: u16,
}

impl ProfileKey {
    fn of(profile: &ClientProfile) -> Self {
        Self {
            codec_id: profile.codec_id,
            bit_depth: profile.bit_depth,
            chroma: profile.chroma,
            width: profile.width,
            height: profile.height,
            fps: profile.fps,
            // Bit 0 is reserved on the wire and is masked off when a profile is
            // encoded. Normalising it here keeps two spellings of the same
            // profile from keying two sessions.
            audio_layouts: profile.audio_layouts & !AUDIO_LAYOUT_RESERVED,
        }
    }
}

/// The identity of one encode session.
///
/// The client is part of the key, so two clients that negotiated the same
/// profile never meet in the same map entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct SessionKey {
    client: ClientId,
    window: WindowId,
    codec_id: u16,
    profile: ProfileKey,
}

impl SessionKey {
    fn new(client: ClientId, window: WindowId, profile: &ClientProfile) -> Self {
        Self {
            client,
            window,
            codec_id: profile.codec_id,
            profile: ProfileKey::of(profile),
        }
    }
}

/// The windows the host can offer a client.
///
/// A catalog entry is metadata and capture availability, never pixels. Closing
/// a window removes the entry and every session that was encoding it.
#[derive(Debug, Clone, Default)]
pub struct WindowCatalog {
    windows: BTreeMap<WindowId, WindowInfo>,
}

impl WindowCatalog {
    /// An empty catalog.
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert or replace a window. Returns whether an entry was replaced.
    pub fn insert(&mut self, window: WindowInfo) -> bool {
        self.windows.insert(window.id, window).is_some()
    }

    /// Remove a window, returning the entry that was there.
    pub fn remove(&mut self, window: WindowId) -> Option<WindowInfo> {
        self.windows.remove(&window)
    }

    /// One window's current metadata.
    pub fn get(&self, window: WindowId) -> Option<&WindowInfo> {
        self.windows.get(&window)
    }

    /// Whether the catalog holds this window.
    pub fn contains(&self, window: WindowId) -> bool {
        self.windows.contains_key(&window)
    }

    /// How many windows the catalog holds.
    pub fn len(&self) -> usize {
        self.windows.len()
    }

    /// Whether the catalog is empty.
    pub fn is_empty(&self) -> bool {
        self.windows.is_empty()
    }

    /// Every entry, in window-id order.
    pub fn iter(&self) -> impl Iterator<Item = &WindowInfo> {
        self.windows.values()
    }

    /// Every entry, mutably, in window-id order.
    ///
    /// Only the primary-hint normalisation needs this: it moves one flag across
    /// every entry without replacing any entry, so it must not look like a
    /// catalog update to a client.
    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut WindowInfo> {
        self.windows.values_mut()
    }
}

/// What the host remembers about one connected client.
#[derive(Debug, Clone, Default)]
struct ClientState {
    /// Whether a `Hello` was accepted for this client. A subscription is
    /// refused until it is.
    hello: bool,
    /// The profile negotiated at the handshake or at the first subscription.
    profile: Option<ClientProfile>,
    /// The windows this client currently holds a session for.
    windows: BTreeSet<WindowId>,
}

/// One encode session: one concrete encoder owned by one client.
struct ClientSession {
    id: SessionId,
    client: ClientId,
    window: WindowId,
    stream_id: StreamId,
    profile: ClientProfile,
    bitrate_kbps: u32,
    encoder: SessionEncoder,
    /// The next `frame_seq` this session puts on the wire.
    ///
    /// Per session, not per capture: one capture may yield several encoded
    /// frames, and the next capture must not reuse their sequence numbers.
    next_frame_seq: u32,
    last_sample: Option<StreamSample>,
    /// The report counter of `last_sample`, so an older report arriving after a
    /// newer one does not overwrite it.
    last_sample_seq: Option<u64>,
    /// The cumulative loss counters of the previously accepted report.
    ///
    /// The repair policy measures loss over the interval between consecutive
    /// accepted reports, so the first report only establishes this baseline.
    /// A report whose counters regress rebaselines here instead of underflowing.
    previous_loss: Option<(u64, u64)>,
    /// Lost and received packets measured between the previous accepted report
    /// and the latest one. `(0, 0)` for a first report or a regressed counter.
    loss_delta: (u64, u64),
    /// The cumulative `unrecoverable_frames` of the previous accepted report.
    ///
    /// Like loss, the policy acts on the interval delta, so the first report
    /// only establishes this baseline. A regressed counter rebaselines.
    previous_unrecoverable: Option<u64>,
    /// Frames abandoned between the previous accepted report and the latest
    /// one. `0` for a first report or a regressed counter.
    unrecoverable_delta: u64,
    /// Datagrams this session has put on the wire since it was created.
    ///
    /// The repair policy does not read it: it derives loss from the deltas of
    /// the report's cumulative `lost_packets` and `received_packets`. It is
    /// kept as the sender's half of that accounting, so a report claiming more
    /// packets than were sent is visible rather than silently believed.
    sent_packets: u64,
    /// Video payload bytes encoded since the last accepted report.
    ///
    /// The repair byte budget is 25% of this, so the window is the interval
    /// between reports — a report starts a new one. No clock is involved.
    window_payload_bytes: u64,
    /// Repair packet bytes emitted since the last accepted report, charged
    /// against the same window's 25% allowance.
    window_repair_bytes: u64,
    /// The frame this session is re-encoding after an encoder replacement.
    ///
    /// The direct path replaces a failed encoder and retries the same frame
    /// once; a second failure retires the session. An async session cannot
    /// re-run the encode on the host loop, so it resubmits the frame to the
    /// replacement worker and remembers the sequence. The next failure of that
    /// same frame is the retry failing and retires the session instead of
    /// replacing the encoder again. The marker is cleared when the frame's
    /// result comes back, and when a newer capture replaces the retry while it
    /// is still waiting: that frame is then released, not retried.
    retrying: Option<u32>,
}

/// What runs a session's encoder.
///
/// A layer session owns its encoder directly, exactly as before: the host
/// loop calls it and packetises what it returns. A compositor session can
/// instead hand frames to a worker and collect results later; packetisation
/// and FEC stay here in either case.
enum SessionEncoder {
    /// The concrete encoder, called on the host loop.
    Direct(Box<dyn FrameEncoder>),
    /// The session's encode worker, submitted to and drained from the host
    /// loop. The worker owns the encoder.
    Worker(Box<dyn EncodeWorkerHandle>),
}

impl SessionEncoder {
    /// Whether this session's encodes run on a worker.
    fn is_worker(&self) -> bool {
        matches!(self, Self::Worker(_))
    }

    /// Encode on the host loop. Only a direct session may be encoded this way;
    /// a worker session's frame must go through [`Self::submit`].
    fn encode(&mut self, frame: &CapturedFrame) -> Result<Vec<EncodedFrame>, EncodeError> {
        match self {
            Self::Direct(encoder) => encoder.encode(frame),
            Self::Worker(_) => Err(EncodeError::Failed {
                reason: "an encode-worker session was encoded on the host loop".to_owned(),
            }),
        }
    }

    /// Hand one frame to a worker. A direct session has no worker to take it.
    fn submit(&self, frame: CapturedFrame) -> WorkerSubmit {
        match self {
            Self::Worker(worker) => worker.submit(frame),
            Self::Direct(_) => WorkerSubmit::Refused(frame),
        }
    }

    /// The next worker completion, if the session runs asynchronously.
    fn try_result(&self) -> Option<WorkerResult> {
        match self {
            Self::Worker(worker) => worker.try_result(),
            Self::Direct(_) => None,
        }
    }

    fn set_bitrate_kbps(&mut self, kbps: u32) -> Result<(), EncodeError> {
        match self {
            Self::Direct(encoder) => encoder.set_bitrate_kbps(kbps),
            Self::Worker(worker) => worker.set_bitrate_kbps(kbps),
        }
    }

    fn request_keyframe(&mut self) -> Result<(), EncodeError> {
        match self {
            Self::Direct(encoder) => encoder.request_keyframe(),
            Self::Worker(worker) => worker.request_keyframe(),
        }
    }

    /// Stop and drop the encoder, returning every frame it still held.
    ///
    /// A direct encoder holds no frame, so it yields nothing. A worker is
    /// stopped and joined here: every completion it had not delivered names a
    /// frame the session no longer reads, which the caller must release and
    /// acknowledge.
    fn take_releases(&mut self) -> Vec<WorkerResult> {
        match self {
            Self::Direct(_) => Vec::new(),
            Self::Worker(worker) => worker.shutdown(),
        }
    }

    /// Ask the worker to stop, without waiting for it.
    ///
    /// A direct encoder has no worker and nothing to ask.
    fn request_stop(&mut self) {
        if let Self::Worker(worker) = self {
            worker.request_stop();
        }
    }

    /// Whether this session's encoder has nothing left running.
    ///
    /// A direct encoder is always finished: it ran on the loop, so there is no
    /// thread to wait for.
    fn is_finished(&self) -> bool {
        match self {
            Self::Direct(_) => true,
            Self::Worker(worker) => worker.is_finished(),
        }
    }

    /// The frames a stopped worker still held, or `None` when it is running.
    ///
    /// `Some` means the worker may be joined without waiting: it has ended, so
    /// [`Self::shutdown`](EncodeWorkerHandle::shutdown) returns at once with
    /// every completion it had not delivered. `None` is the abandonment
    /// decision — the worker is still inside an encode, and neither its frames
    /// nor its encoder may be touched from this loop.
    fn take_finished_releases(&mut self) -> Option<Vec<WorkerResult>> {
        match self {
            Self::Direct(_) => Some(Vec::new()),
            Self::Worker(worker) => {
                if worker.is_finished() {
                    Some(worker.shutdown())
                } else {
                    None
                }
            }
        }
    }
}

impl ClientSession {
    fn key(&self) -> SessionKey {
        SessionKey::new(self.client, self.window, &self.profile)
    }

    /// The repair plan for one encoded frame, measured from the latest report
    /// interval.
    ///
    /// The frame's payload joins the report window before the allowance is
    /// read, so the cap is always 25% of the payload the window has carried,
    /// including this frame. A session with no report, or an interval of zero
    /// loss and zero burst and no new unrecoverable frames, plans no
    /// protection at all: `R = 0` and the frame leaves in the Plan 2A shape.
    ///
    /// A whole group or frame can vanish without announcing a single data
    /// packet, so its loss ratio and burst stay zero. A positive
    /// `unrecoverable_delta` is the measured evidence of that event: the plan
    /// then assumes at least the 25% fractional cap and a one-packet burst,
    /// which is enough to produce repairs without inventing a frame size.
    fn repair_plan(&mut self, frame: &EncodedFrame) -> RepairPlan {
        let frame_bytes: u64 = frame.data.iter().map(|payload| payload.len() as u64).sum();
        self.window_payload_bytes = self.window_payload_bytes.saturating_add(frame_bytes);
        let allowance = self.window_payload_bytes / 4;
        let byte_budget = allowance.saturating_sub(self.window_repair_bytes);

        let Some(sample) = self.last_sample else {
            return RepairPlan::Fixed(0);
        };
        let (mut loss_ppm, mut burst) =
            measured_loss(self.loss_delta.0, self.loss_delta.1, sample.longest_burst);
        if self.unrecoverable_delta > 0 {
            loss_ppm = loss_ppm.max(FRACTIONAL_CAP_PPM);
            burst = burst.max(1);
        }
        if loss_ppm == 0 && burst == 0 {
            return RepairPlan::Fixed(0);
        }
        RepairPlan::Measured {
            loss_ppm,
            burst,
            byte_budget,
        }
    }

    fn info(&self) -> SessionInfo {
        SessionInfo {
            session_id: self.id,
            client: self.client,
            window: self.window,
            stream_id: self.stream_id,
            profile: self.profile.clone(),
            bitrate_kbps: self.bitrate_kbps,
        }
    }

    fn assigned_message(&self, descriptor_fec: FecParams) -> ControlMessage {
        let descriptor = VideoStreamDescriptor {
            stream_id: self.stream_id,
            window: self.window,
            session_id: self.id,
            codec_id: self.profile.codec_id,
            bit_depth: self.profile.bit_depth,
            chroma: self.profile.chroma,
            width: self.profile.width,
            height: self.profile.height,
            fps: self.profile.fps,
            bitrate_kbps: self.bitrate_kbps,
            fec: descriptor_fec,
        };
        ControlMessage::StreamAssigned {
            window: self.window,
            stream: self.stream_id,
            descriptor: StreamDescriptor::Video(descriptor),
        }
    }
}

/// The one audio mix this session offers every client that can decode it.
///
/// Audio is not a window: the route has no session id and no window, so it
/// never creates an encode session, a subscription or a lease. The assignment
/// names [`AUDIO_WINDOW`], the sentinel the wire reserves for exactly this.
struct AudioRoute {
    stream_id: StreamId,
    descriptor: AudioStreamDescriptor,
}

impl AudioRoute {
    /// The assignment every audio-capable client receives.
    fn assigned_message(&self) -> ControlMessage {
        ControlMessage::StreamAssigned {
            window: AUDIO_WINDOW,
            stream: self.stream_id,
            descriptor: StreamDescriptor::Audio(self.descriptor.clone()),
        }
    }
}

/// What ending every session at shutdown did.
#[derive(Debug, Default)]
pub struct WorkerShutdown {
    /// The frames a finished worker still held, as `EncodeReleased` outputs.
    ///
    /// Each one names a frame whose session is gone and which the caller must
    /// release and acknowledge, exactly as a close reports its worker's frames.
    pub releases: Vec<HostOutput>,
    /// Workers detached instead of joined.
    ///
    /// Each of them may still be reading a frame it was encoding. Nothing was
    /// reported for it, so the caller must **not** acknowledge that frame:
    /// acknowledging it would let the producer reuse a buffer the encoder is
    /// still reading. Closing the producer's connection is what releases those
    /// holds.
    pub abandoned: usize,
}

/// A read-only view of a session, for callers that do not own its encoder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInfo {
    /// The session's id, as the stream descriptor names it.
    pub session_id: SessionId,
    /// The client that owns the session.
    pub client: ClientId,
    /// The window the session encodes.
    pub window: WindowId,
    /// The media stream id the session's packets carry.
    pub stream_id: StreamId,
    /// The profile negotiated for this session.
    pub profile: ClientProfile,
    /// The current bitrate target, the only field that moves.
    pub bitrate_kbps: u32,
}

/// What the host consumes to make a decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostInput {
    /// A control message from one client.
    Control {
        /// Who sent it.
        client: ClientId,
        /// The message.
        message: ControlMessage,
    },
    /// One captured frame from one window.
    Frame(CapturedFrame),
    /// The encoder's description of the session audio mix.
    ///
    /// The stream id in the descriptor is ignored: this state machine owns the
    /// id namespace and allocates one that no video session and no earlier
    /// audio route holds. Audio creates no session and no window subscription;
    /// it is one mix for every client that advertised stereo.
    SetAudio(AudioStreamDescriptor),
    /// One client's connections are gone.
    ClientGone(ClientId),
    /// Measured levels from one client. Evidence, never a decision.
    Report {
        /// Who measured them.
        client: ClientId,
        /// The report.
        report: ReceiverReport,
    },
}

/// What the host produces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostOutput {
    /// A control message for one client.
    Control {
        /// Who should receive it.
        client: ClientId,
        /// The message.
        message: ControlMessage,
    },
    /// One media datagram for one client.
    Video {
        /// Who should receive it.
        client: ClientId,
        /// The complete media datagram, header included.
        datagram: Vec<u8>,
    },
    /// One audio datagram for one client.
    ///
    /// The audio mix has no encode session: [`HostSession`] owns one route and
    /// emits one of these per client that advertised stereo, sharing the
    /// caller's already-built datagram bytes.
    Audio {
        /// Who should receive it.
        client: ClientId,
        /// The complete media datagram, header included.
        datagram: Vec<u8>,
    },
    /// One session handed a frame to its encode worker.
    ///
    /// Not a wire message. A compositor host consumes this for its buffer
    /// acknowledgement accounting: the session now holds the frame and its
    /// `EncodeReleased` will come later. Only a submission the worker actually
    /// took is reported, so a refused frame never produces this and produces
    /// `EncodeReleased` alone. The layer path never emits it.
    EncodeQueued {
        /// The session's client.
        client: ClientId,
        /// The window the frame shows.
        window: WindowId,
        /// The frame's capture sequence.
        seq: u32,
    },
    /// One session no longer reads a frame.
    ///
    /// Not a wire message. Emitted when a worker replaces a still-waiting
    /// frame, refuses a frame it never took, when a frame was never encoded,
    /// and when an encoded or failed frame's result comes back: in every case
    /// the session's hold is gone and the compositor buffer can be
    /// acknowledged once every target session has released it.
    EncodeReleased {
        /// The session's client.
        client: ClientId,
        /// The window the frame shows.
        window: WindowId,
        /// The frame's capture sequence.
        seq: u32,
    },
}

/// The FEC a stream descriptor announces before any frame is sent.
///
/// The descriptor announces Reed-Solomon so a client knows what the sender
/// will speak; each session's measured policy supplies `R` per frame from
/// there. The announcement is the field's real ceiling: 224 data plus 32
/// repair packets is the 256-shard maximum, so the packetiser can fill it
/// without renegotiating.
const DESCRIPTOR_FEC: FecParams = FecParams {
    scheme_id: FEC_SCHEME_RS,
    data_packets: 224,
    repair_packets: 32,
    group: 0,
    group_count: 1,
    group_index: 0,
};

/// How often a deadline-bounded shutdown re-checks its encode workers.
///
/// A worker that ends signals nothing to the session layer — its completion
/// channel is a `std::sync::mpsc` the host drains on its own loop — so the one
/// place a shutdown can wait is this poll. It is short enough to notice a stop
/// promptly and long enough not to spin a core for the whole deadline.
const WORKER_STOP_POLL: Duration = Duration::from_millis(2);

/// The host's window catalog, clients and encode sessions.
///
/// Every session is keyed by `(client, window, codec, profile)`. A lookup for a
/// frame is by window only because it must fan out to every client watching
/// that window; a lookup for a control message is always by client and window.
pub struct HostSession {
    factory: Box<dyn EncoderFactory>,
    /// How a new session's encoder becomes a worker, when this host runs
    /// compositor encodes off its own loop.
    ///
    /// `None` is the layer path and the default: `handle` encodes inline and
    /// returns the media datagrams. A compositor host installs one with
    /// [`HostSession::enable_async_encode`]; a session created afterwards runs
    /// on a worker only when its factory says this window's encoder may leave
    /// the loop, and results are taken from
    /// [`HostSession::drain_encode_results`]. Sessions that already exist keep
    /// the encoder they were born with.
    worker_factory: Option<Box<dyn EncodeWorkerFactory>>,
    catalog: WindowCatalog,
    clients: BTreeMap<ClientId, ClientState>,
    sessions: HashMap<SessionId, ClientSession>,
    keyed: HashMap<SessionKey, SessionId>,
    next_session: SessionId,
    next_stream: u16,
    /// Frames released by a session that ended outside a call that returns
    /// outputs — a client leaving, a window retiring, a replacement shutting
    /// its worker down. [`HostSession::drain_encode_results`] returns them with
    /// the next batch of results; a caller that never drains still loses no
    /// frame, because the worker's own hold was dropped when it was shut down.
    pending_releases: Vec<HostOutput>,
    /// The session audio mix, once the encoder has described one.
    ///
    /// Separate from `sessions` on purpose: audio is one route for the whole
    /// session, not a window session, and never takes an encoder slot.
    audio: Option<AudioRoute>,
}

impl HostSession {
    /// A host with no windows, no clients and no sessions.
    pub fn new(factory: impl EncoderFactory + 'static) -> Self {
        Self::with_factory(Box::new(factory))
    }

    /// The same, for a caller that already holds a boxed factory.
    pub fn with_factory(factory: Box<dyn EncoderFactory>) -> Self {
        Self {
            factory,
            worker_factory: None,
            catalog: WindowCatalog::new(),
            clients: BTreeMap::new(),
            sessions: HashMap::new(),
            keyed: HashMap::new(),
            next_session: 1,
            next_stream: 1,
            pending_releases: Vec::new(),
            audio: None,
        }
    }

    /// Make compositor encodes run on per-session workers.
    ///
    /// A compositor host calls this once, before clients subscribe. A session
    /// created afterwards asks its factory whether the window's encoder may
    /// leave the loop ([`crate::EncoderFactory::wants_worker`]); a compositor
    /// window does, a layer window does not, and the latter keeps encoding
    /// inline. The direct path is then byte for byte what it was before. A
    /// session that already exists keeps the encoder it was created with.
    pub fn enable_async_encode(&mut self, factory: impl EncodeWorkerFactory + 'static) {
        self.worker_factory = Some(Box::new(factory));
    }

    /// Whether a worker factory is installed.
    ///
    /// This is the host's statement that it can move encodes off its loop, not
    /// that every session does: [`crate::EncoderFactory::wants_worker`] still
    /// decides per window, so a layer window stays inline on a host that has
    /// workers installed.
    pub fn async_encode(&self) -> bool {
        self.worker_factory.is_some()
    }

    /// Register the picture the layer in `window`'s process produces.
    ///
    /// Forwarded to the factory, which is the only thing that can choose the
    /// layer branch: the host knows a binding when it sees one, but the encoder
    /// belongs to the factory. Returns whether an entry is now held.
    pub fn register_layer(
        &mut self,
        window: WindowId,
        codec_id: u16,
        format: CaptureFormat,
    ) -> bool {
        self.factory.register_layer(window, codec_id, format)
    }

    /// Whether the factory holds a layer entry for `window`.
    pub fn layer_registered(&self, window: WindowId) -> bool {
        self.factory.layer_registered(window)
    }

    /// The codec and picture the factory holds for `window`, when it has one.
    pub fn layer_entry(&self, window: WindowId) -> Option<(u16, CaptureFormat)> {
        self.factory.layer_entry(window)
    }

    /// Drop the factory's layer entry for `window`.
    ///
    /// Called when the catalog closes the window, the layer binding goes away
    /// or the compositor session ends, so `layer_registered` answers for a
    /// window that can still produce rather than one that once did.
    pub fn unregister_layer(&mut self, window: WindowId) -> bool {
        self.factory.unregister_layer(window)
    }

    /// Forget the layer's last encoded frame for `window`, keeping the entry.
    ///
    /// Called when the window's selected source changes: the retired session's
    /// stream is over, and the session the client creates next must start from
    /// the new producer's own keyframe, never from bytes the old one left.
    pub fn clear_layer_frame(&mut self, window: WindowId) -> bool {
        self.factory.clear_layer_frame(window)
    }

    /// The cell the layer publishes `window`'s encoded frames into, when the
    /// factory has a layer branch for it.
    ///
    /// The host publishes a layer frame into this cell and then hands the
    /// same capture event to [`HostSession::handle`], so the session's
    /// encoder reads exactly the bytes that were published under that
    /// sequence.
    pub fn layer_slot(&self, window: WindowId) -> Option<EncodedSlot> {
        self.factory.layer_slot(window)
    }

    /// Add a window, or replace one with the same id.
    ///
    /// Returns the catalog update for every connected client: `WindowOpened`
    /// for a new entry, `WindowChanged` for a replacement.
    pub fn window_opened(&mut self, window: WindowInfo) -> Vec<HostOutput> {
        // Window id 0 names nothing on the wire, so it never enters a catalog.
        if window.id == 0 {
            return Vec::new();
        }
        let replaced = self.catalog.insert(window.clone());
        let message = if replaced {
            ControlMessage::WindowChanged(window)
        } else {
            ControlMessage::WindowOpened(window)
        };
        self.broadcast(message)
    }

    /// Update a catalogued window. Unknown ids are ignored.
    pub fn window_changed(&mut self, window: WindowInfo) -> Vec<HostOutput> {
        if window.id == 0 || !self.catalog.contains(window.id) {
            return Vec::new();
        }
        self.catalog.insert(window.clone());
        self.broadcast(ControlMessage::WindowChanged(window))
    }

    /// Remove a window and every session encoding it.
    ///
    /// Every client is told the window closed, subscribed or not: the catalog
    /// is published to all of them. Closing an unknown id changes nothing.
    pub fn window_closed(&mut self, window: WindowId) -> Vec<HostOutput> {
        if self.catalog.remove(window).is_none() {
            return Vec::new();
        }
        let dropped: Vec<SessionId> = self
            .sessions
            .values()
            .filter(|session| session.window == window)
            .map(|session| session.id)
            .collect();
        for id in dropped {
            self.remove_session(id);
        }
        let mut outputs = self.broadcast(ControlMessage::WindowClosed(window));
        outputs.extend(self.take_pending_releases());
        outputs
    }

    /// Remove every session encoding `window`, without closing the window.
    ///
    /// Used when a window's source disappears: the catalog entry stays (with
    /// `sources = NONE`), the clients that were watching are told
    /// `CAPTURE_UNAVAILABLE` by the caller, and the next subscription is
    /// refused by the source check until a compositor buffer returns.
    ///
    /// Returns how many sessions were retired.
    pub fn retire_window(&mut self, window: WindowId) -> usize {
        let dropped: Vec<SessionId> = self
            .sessions
            .values()
            .filter(|session| session.window == window)
            .map(|session| session.id)
            .collect();
        let count = dropped.len();
        for id in dropped {
            self.remove_session(id);
        }
        count
    }

    /// Retire the sessions on `window` that were negotiated for another picture.
    ///
    /// The decision is each session's own profile against the buffer, not a
    /// catalog or store value: a session that already re-subscribed at the new
    /// size must keep receiving frames when the first buffer of that size
    /// arrives, even if a previous retire left the store empty.
    ///
    /// Returns how many sessions were retired.
    pub fn retire_window_for_picture(
        &mut self,
        window: WindowId,
        width: u32,
        height: u32,
    ) -> usize {
        let dropped: Vec<SessionId> = self
            .sessions
            .values()
            .filter(|session| {
                session.window == window
                    && (session.profile.width != width || session.profile.height != height)
            })
            .map(|session| session.id)
            .collect();
        let count = dropped.len();
        for id in dropped {
            self.remove_session(id);
        }
        count
    }

    /// End every session, waiting at most `timeout` for its encode worker.
    ///
    /// This is the host's shutdown, not a close: nothing is left to serve, so
    /// no session survives it. Every worker is asked to stop **first**, and
    /// they are then waited for together, so the deadline is one bound for all
    /// of them rather than one per session.
    ///
    /// A worker that finished reports every frame it still held, exactly as a
    /// close would, and the caller releases and acknowledges each one. A worker
    /// that misses the deadline is **abandoned**: it is detached, not joined,
    /// because the encode it is inside cannot be interrupted. Nothing is
    /// reported for the encode it was in, so the frame it may still be reading
    /// stays unreleased and the caller must not acknowledge it — the producer's
    /// connection being closed is what releases that buffer.
    ///
    /// A direct (layer) session has no worker to wait for and is simply
    /// removed, so the layer path is unchanged.
    pub fn shutdown_workers(&mut self, timeout: Duration) -> WorkerShutdown {
        for session in self.sessions.values_mut() {
            session.encoder.request_stop();
        }

        // Take completed work while waiting. A worker blocked on a full
        // completion channel cannot reach the stop it was sent, and every
        // completion it posted names a frame this shutdown releases anyway.
        let mut releases = Vec::new();
        let started = Instant::now();
        loop {
            self.take_completions(&mut releases);
            if self
                .sessions
                .values()
                .all(|session| session.encoder.is_finished())
            {
                break;
            }
            let Some(remaining) = timeout.checked_sub(started.elapsed()) else {
                break;
            };
            if remaining.is_zero() {
                break;
            }
            std::thread::sleep(remaining.min(WORKER_STOP_POLL));
        }

        let ids: Vec<SessionId> = self.sessions.keys().copied().collect();
        let mut abandoned = 0;
        for id in ids {
            let Some(mut session) = self.sessions.remove(&id) else {
                continue;
            };
            // A worker that is still running may already have finished an
            // earlier frame: those releases are known done and are taken here.
            Self::drain_completions(
                session.client,
                session.window,
                &session.encoder,
                &mut releases,
            );
            match session.encoder.take_finished_releases() {
                Some(results) => releases.extend(results.into_iter().map(|result| {
                    Self::encode_released(session.client, session.window, result.frame().seq)
                })),
                // Dropping the session drops the handle without joining it: the
                // concrete worker detaches its thread, and the frame it is
                // still encoding keeps the image alive through its own `Arc`
                // until that encode returns.
                None => abandoned += 1,
            }
            self.forget_session(session.client, session.window, &session.profile);
        }
        releases.extend(self.take_pending_releases());
        WorkerShutdown {
            releases,
            abandoned,
        }
    }

    /// Turn every completion the workers have posted into a release.
    ///
    /// Used while a shutdown waits: the payload is dropped (the session is
    /// ending), but each frame's hold is reported so the caller can acknowledge
    /// it once its last reader is gone.
    fn take_completions(&mut self, releases: &mut Vec<HostOutput>) {
        for session in self.sessions.values() {
            Self::drain_completions(session.client, session.window, &session.encoder, releases);
        }
    }

    /// Append one session's finished results to `releases`.
    fn drain_completions(
        client: ClientId,
        window: WindowId,
        encoder: &SessionEncoder,
        releases: &mut Vec<HostOutput>,
    ) {
        while let Some(result) = encoder.try_result() {
            releases.push(Self::encode_released(client, window, result.frame().seq));
        }
    }

    /// Move the primary-window hint and normalise the catalog to it.
    ///
    /// The hint is single-valued. `Some(window)` clears `primary` on every
    /// other entry and sets it on `window`; `None`, or an id the catalog does
    /// not hold, clears every entry. The catalog's flags stay consistent with
    /// the hint, but no `WindowChanged` is emitted: records already sent to a
    /// client are not re-sent, and the client normalises its own copy when it
    /// receives `PrimaryChanged`. A client that ignored the flag on the records
    /// would otherwise believe two windows are primary.
    ///
    /// The hint always emits exactly one `PrimaryChanged` for every connected
    /// client, including when it names the window that was already primary: a
    /// producer only signals a move, and the host does not keep a second source
    /// of truth to suppress it with.
    pub fn set_primary(&mut self, window: Option<WindowId>) -> Vec<HostOutput> {
        let target = window.filter(|id| self.catalog.contains(*id));
        for entry in self.catalog.iter_mut() {
            entry.primary = Some(entry.id) == target;
        }
        self.broadcast(ControlMessage::PrimaryChanged(target))
    }

    /// Apply one input record.
    pub fn handle(&mut self, input: HostInput) -> Vec<HostOutput> {
        let mut outputs = match input {
            HostInput::Control { client, message } => self.on_control(client, message),
            HostInput::Frame(frame) => self.on_frame(frame),
            HostInput::SetAudio(descriptor) => self.set_audio(descriptor),
            HostInput::ClientGone(client) => {
                self.drop_client(client);
                Vec::new()
            }
            HostInput::Report { client, report } => {
                self.on_report(client, &report);
                Vec::new()
            }
        };
        // A control message or a frame can end a session — a refusal after a
        // worker failed, an unsubscribe, a source switch — and its worker's
        // last frames belong in this same batch, not in a later one.
        outputs.extend(self.take_pending_releases());
        outputs
    }

    /// Take everything the encode workers have finished, without waiting.
    ///
    /// The host calls this on its own loop, after handling inputs and before
    /// waiting for the next event. Every ready completion is turned into the
    /// same output the direct path would have produced:
    ///
    /// - `Encoded` is packetised and FEC-protected exactly as
    ///   [`Self::emit_encoded`] does for an inline encode, then the session's
    ///   release of the frame is reported;
    /// - `Failed` replaces that session's encoder once and retries the frame,
    ///   or retires only that session if the retry fails — never another
    ///   session;
    /// - `Released` (a replaced or stopped frame) reports the session's
    ///   release.
    ///
    /// Frames released while a session was being removed are included too.
    /// The method never blocks and returns every completion that is ready, not
    /// just one per session, so a busy host cannot lose a result behind a
    /// later one.
    pub fn drain_encode_results(&mut self) -> Vec<HostOutput> {
        let mut outputs = Vec::new();
        let workers: Vec<SessionId> = self
            .sessions
            .values()
            .filter(|session| session.encoder.is_worker())
            .map(|session| session.id)
            .collect();
        for id in workers {
            loop {
                let Some((result, client, window)) = self.sessions.get(&id).and_then(|session| {
                    session
                        .encoder
                        .try_result()
                        .map(|result| (result, session.client, session.window))
                }) else {
                    break;
                };
                match result {
                    WorkerResult::Encoded { frame, encoded } => {
                        let stream_id = self
                            .sessions
                            .get(&id)
                            .expect("the session that reported a result")
                            .stream_id;
                        outputs.extend(self.emit_encoded(
                            id,
                            client,
                            stream_id,
                            encoded,
                            frame.sent_us,
                        ));
                        outputs.push(Self::encode_released(client, window, frame.seq));
                        self.clear_retry(id, frame.seq);
                    }
                    WorkerResult::Failed { frame, .. } => {
                        outputs.extend(self.recover_failed_encode(id, client, window, &frame));
                    }
                    WorkerResult::Released { frame } => {
                        outputs.push(Self::encode_released(client, window, frame.seq));
                        self.clear_retry(id, frame.seq);
                    }
                }
            }
        }
        outputs.extend(self.take_pending_releases());
        outputs
    }

    /// One `EncodeReleased` output: this session no longer reads the frame.
    fn encode_released(client: ClientId, window: WindowId, seq: u32) -> HostOutput {
        HostOutput::EncodeReleased {
            client,
            window,
            seq,
        }
    }

    /// Forget the retry marker once its frame has a result.
    fn clear_retry(&mut self, id: SessionId, seq: u32) {
        if let Some(session) = self.sessions.get_mut(&id)
            && session.retrying == Some(seq)
        {
            session.retrying = None;
        }
    }

    fn take_pending_releases(&mut self) -> Vec<HostOutput> {
        std::mem::take(&mut self.pending_releases)
    }

    /// Take the releases a session queued when it ended outside a call that
    /// returns outputs.
    ///
    /// [`Self::retire_window_for_picture`] stops the retired sessions' workers
    /// and queues every frame they still held; it returns only a count, so its
    /// caller has no other batch to return them in. A caller whose next step is
    /// an early return — the compositor frame path does that when a resize
    /// retires the last subscriber — must drain them here, or the old frame's
    /// buffer stays held until some later event calls [`Self::handle`].
    pub fn drain_pending_releases(&mut self) -> Vec<HostOutput> {
        self.take_pending_releases()
    }

    /// One client's session for one window, if it has one.
    pub fn session(&self, client: ClientId, window: WindowId) -> Option<SessionInfo> {
        self.session_id_for(client, window)
            .and_then(|id| self.sessions.get(&id))
            .map(ClientSession::info)
    }

    /// One session by id.
    pub fn session_by_id(&self, session_id: SessionId) -> Option<SessionInfo> {
        self.sessions.get(&session_id).map(ClientSession::info)
    }

    /// Every session, in session-id order.
    pub fn sessions(&self) -> Vec<SessionInfo> {
        let mut sessions: Vec<SessionInfo> =
            self.sessions.values().map(ClientSession::info).collect();
        sessions.sort_by_key(|session| session.session_id);
        sessions
    }

    /// How many encode sessions exist.
    pub fn session_count(&self) -> usize {
        self.sessions.len()
    }

    /// The window catalog.
    pub fn catalog(&self) -> &WindowCatalog {
        &self.catalog
    }

    /// One window's metadata.
    pub fn window(&self, window: WindowId) -> Option<&WindowInfo> {
        self.catalog.get(window)
    }

    /// How many windows are catalogued.
    pub fn window_count(&self) -> usize {
        self.catalog.len()
    }

    /// How many clients the host has seen.
    pub fn client_count(&self) -> usize {
        self.clients.len()
    }

    /// The audio stream the session mix is assigned on, once one is described.
    ///
    /// `None` until `neshub` forwards the encoder's stream description. The id
    /// is the host's, not the descriptor's: it is allocated alongside video ids
    /// so no two streams on one connection can collide.
    pub fn audio_stream(&self) -> Option<StreamId> {
        self.audio.as_ref().map(|route| route.stream_id)
    }

    /// The descriptor of the session audio mix, once one is described.
    pub fn audio_descriptor(&self) -> Option<&AudioStreamDescriptor> {
        self.audio.as_ref().map(|route| &route.descriptor)
    }

    /// The connected clients that can decode the session audio mix.
    ///
    /// A client counts only after a handshake (or subscription) negotiated a
    /// profile whose `audio_layouts` includes stereo. A client without it gets
    /// no audio assignment and no audio datagram; its video is unaffected.
    pub fn audio_clients(&self) -> Vec<ClientId> {
        self.clients
            .iter()
            .filter(|(_, state)| Self::wants_audio(state))
            .map(|(client, _)| *client)
            .collect()
    }

    /// Whether one client's negotiated profile can decode the audio mix.
    fn wants_audio(state: &ClientState) -> bool {
        state
            .profile
            .as_ref()
            .is_some_and(|profile| supports_audio_layout(profile.audio_layouts, LAYOUT_ID_STEREO))
    }

    /// Whether a `Hello` has been accepted for this client.
    ///
    /// A caller that refuses a request itself, before handing it to
    /// [`Self::handle`], uses this to keep the handshake's precedence: an
    /// unhandshaken client must be told `HANDSHAKE_REQUIRED`, not whatever the
    /// caller's own check would say about the request's target.
    pub fn handshake_accepted(&self, client: ClientId) -> bool {
        self.clients.get(&client).is_some_and(|state| state.hello)
    }

    /// The windows one client currently holds a session for.
    pub fn subscribed_windows(&self, client: ClientId) -> Vec<WindowId> {
        self.clients
            .get(&client)
            .map(|state| state.windows.iter().copied().collect())
            .unwrap_or_default()
    }

    /// The latest sample recorded against one client's window session.
    ///
    /// Samples are stored per session, so one client's measurements can never
    /// be read as another's.
    pub fn latest_sample(&self, client: ClientId, window: WindowId) -> Option<StreamSample> {
        self.session_id_for(client, window)
            .and_then(|id| self.sessions.get(&id))
            .and_then(|session| session.last_sample)
    }

    /// The report counter behind [`Self::latest_sample`].
    ///
    /// `None` until a report has been accepted, and only ever increases.
    pub fn latest_sample_seq(&self, client: ClientId, window: WindowId) -> Option<u64> {
        self.session_id_for(client, window)
            .and_then(|id| self.sessions.get(&id))
            .and_then(|session| session.last_sample_seq)
    }

    /// Datagrams one client's window stream has sent, since its session began.
    ///
    /// The sender's half of the report accounting. It is evidence, not an
    /// input to the repair policy: the policy reads the report's cumulative
    /// `lost_packets` and `received_packets`, which already describe what
    /// arrived.
    pub fn sent_packets(&self, client: ClientId, window: WindowId) -> Option<u64> {
        self.session_id_for(client, window)
            .and_then(|id| self.sessions.get(&id))
            .map(|session| session.sent_packets)
    }

    fn on_control(&mut self, client: ClientId, message: ControlMessage) -> Vec<HostOutput> {
        self.clients.entry(client).or_default();
        match message {
            ControlMessage::Hello {
                version, profile, ..
            } => self.on_hello(client, version, profile),
            ControlMessage::Subscribe { window, profile } => {
                self.on_subscribe(client, window, profile)
            }
            ControlMessage::Unsubscribe { window } => {
                self.on_unsubscribe(client, window);
                Vec::new()
            }
            ControlMessage::BitrateUpdate {
                window,
                bitrate_kbps,
            } => self.on_bitrate(client, window, bitrate_kbps),
            ControlMessage::ReceiverReport(report) => {
                self.on_report(client, &report);
                Vec::new()
            }
            ControlMessage::RequestKeyframe { window, stream } => {
                self.on_request_keyframe(client, window, stream)
            }
            // A client sending a host-originated catalog message, a clock
            // probe or an error is not a host decision. Ignore it rather than
            // changing state on a message this side never asked for.
            _ => Vec::new(),
        }
    }

    fn on_hello(
        &mut self,
        client: ClientId,
        version: u16,
        mut profile: ClientProfile,
    ) -> Vec<HostOutput> {
        if version != WIRE_VERSION {
            return vec![Self::error_output(
                client,
                HostError::UnsupportedWireVersion {
                    version,
                    expected: WIRE_VERSION,
                },
            )];
        }
        profile.audio_layouts &= !AUDIO_LAYOUT_RESERVED;
        if validate_profile(&profile).is_err() {
            return vec![Self::error_output(client, HostError::InvalidProfile)];
        }
        let key = ProfileKey::of(&profile);
        if let Some(existing) = self.negotiated_key(client)
            && existing != key
        {
            return vec![Self::error_output(client, HostError::ProfileLocked)];
        }
        // The audio mix is replayed once per handshake, after the catalog's
        // window records — the video side of the handshake. It is not repeated
        // on any later control message, and a client without stereo never
        // receives it.
        let audio = self.audio_assignment_for(&profile);
        let state = self
            .clients
            .get_mut(&client)
            .expect("inserted before dispatch");
        state.profile = Some(profile);
        state.hello = true;

        // The handshake is the client's first chance to learn what exists.
        let mut outputs: Vec<HostOutput> = self
            .catalog
            .iter()
            .map(|window| HostOutput::Control {
                client,
                message: ControlMessage::WindowOpened(window.clone()),
            })
            .collect();
        outputs.extend(audio.map(|message| HostOutput::Control { client, message }));
        outputs
    }

    /// The audio assignment for a profile that can decode the mix, if one
    /// exists.
    fn audio_assignment_for(&self, profile: &ClientProfile) -> Option<ControlMessage> {
        if !supports_audio_layout(profile.audio_layouts, LAYOUT_ID_STEREO) {
            return None;
        }
        self.audio.as_ref().map(AudioRoute::assigned_message)
    }

    /// Install the session audio mix and assign it to every client that can
    /// decode it.
    ///
    /// The stream id comes from this host's allocator, never from the incoming
    /// descriptor: video sessions and the audio route share one id namespace.
    /// No session, window subscription or lease is created — audio is one mix
    /// addressed to the clients, not a window.
    fn set_audio(&mut self, mut descriptor: AudioStreamDescriptor) -> Vec<HostOutput> {
        descriptor.stream_id = self.allocate_stream_id();
        let stream_id = descriptor.stream_id;
        self.audio = Some(AudioRoute {
            stream_id,
            descriptor,
        });
        let message = self
            .audio
            .as_ref()
            .map(AudioRoute::assigned_message)
            .expect("the route was just installed");
        self.audio_clients()
            .into_iter()
            .map(|client| HostOutput::Control {
                client,
                message: message.clone(),
            })
            .collect()
    }

    /// One audio datagram per connected client that can decode the mix.
    ///
    /// The caller builds the datagram once; this addresses the same bytes to
    /// every audio-capable client. A client without stereo is neither addressed
    /// nor refused — it simply never sees audio, and its video continues.
    pub fn audio_outputs(&self, datagram: &[u8]) -> Vec<HostOutput> {
        if self.audio.is_none() {
            return Vec::new();
        }
        self.audio_clients()
            .into_iter()
            .map(|client| HostOutput::Audio {
                client,
                datagram: datagram.to_vec(),
            })
            .collect()
    }

    fn on_subscribe(
        &mut self,
        client: ClientId,
        window: WindowId,
        mut profile: ClientProfile,
    ) -> Vec<HostOutput> {
        // The handshake is the gate: a subscription before an accepted Hello
        // has no negotiated version or profile to check against.
        if !self.clients.get(&client).is_some_and(|state| state.hello) {
            return vec![Self::error_output(client, HostError::HandshakeRequired)];
        }
        profile.audio_layouts &= !AUDIO_LAYOUT_RESERVED;
        if !self.catalog.contains(window) {
            return vec![Self::error_output(client, HostError::UnknownWindow)];
        }
        if validate_profile(&profile).is_err() {
            return vec![Self::error_output(client, HostError::InvalidProfile)];
        }

        let key = ProfileKey::of(&profile);
        if let Some(existing) = self.negotiated_key(client)
            && existing != key
        {
            return vec![Self::error_output(client, HostError::ProfileLocked)];
        }

        // One session per client per window. The exact key is checked first, so
        // a repeated subscription is the same session; a different profile for
        // the same window is a profile change and is refused, never applied to
        // the running encoder.
        let session_key = SessionKey::new(client, window, &profile);
        if let Some(&id) = self.keyed.get(&session_key) {
            let session = self.sessions.get(&id).expect("indexed session exists");
            return vec![HostOutput::Control {
                client,
                message: session.assigned_message(DESCRIPTOR_FEC),
            }];
        }

        // The factory is asked only after every check that can refuse without
        // creating anything. A budget refusal therefore leaves the registry
        // exactly as it was.
        let encoder = match self.factory.create(&profile, window) {
            Ok(encoder) => encoder,
            Err(error) => {
                return vec![Self::error_output(client, Self::host_error(&error))];
            }
        };
        // The session factory decides whether this window's encoder may leave
        // the loop. A compositor host has a worker factory and a compositor
        // window says yes; a layer window says no and keeps the direct path.
        // A worker that cannot start is the same refusal as a factory that
        // cannot make an encoder: the session never exists, and the encoder is
        // already dropped.
        let encoder = match self.session_encoder(encoder, window) {
            Ok(encoder) => encoder,
            Err(error) => {
                return vec![Self::error_output(client, Self::host_error(&error))];
            }
        };

        let id = self.allocate_session_id();
        let stream_id = self.allocate_stream_id();
        let session = ClientSession {
            id,
            client,
            window,
            stream_id,
            bitrate_kbps: profile.initial_bitrate_kbps,
            profile: profile.clone(),
            encoder,
            next_frame_seq: 0,
            last_sample: None,
            last_sample_seq: None,
            previous_loss: None,
            loss_delta: (0, 0),
            previous_unrecoverable: None,
            unrecoverable_delta: 0,
            sent_packets: 0,
            window_payload_bytes: 0,
            window_repair_bytes: 0,
            retrying: None,
        };
        let message = session.assigned_message(DESCRIPTOR_FEC);
        let key = session.key();
        self.keyed.insert(key, id);
        self.sessions.insert(id, session);

        // The first frame a client receives must be independently decodable,
        // so the session is born asking its encoder for a keyframe.
        let requested = self
            .sessions
            .get_mut(&id)
            .expect("indexed session exists")
            .encoder
            .request_keyframe();
        if requested.is_err() {
            // A session that could not be told to key is a refused encoder, not
            // a failed one: the client retires a subscription on ENCODER_REFUSED
            // but deliberately keeps it on ENCODE_FAILED (which means a live
            // session failed). Retiring here and answering ENCODE_FAILED would
            // leave the subscription waiting for an assignment forever.
            self.remove_session(id);
            return vec![Self::error_output(client, HostError::EncoderRefused)];
        }

        let state = self
            .clients
            .get_mut(&client)
            .expect("inserted before dispatch");
        state.profile = Some(profile);
        state.windows.insert(window);

        vec![HostOutput::Control { client, message }]
    }

    fn on_unsubscribe(&mut self, client: ClientId, window: WindowId) {
        if let Some(id) = self.session_id_for(client, window) {
            self.remove_session(id);
        }
    }

    fn on_bitrate(
        &mut self,
        client: ClientId,
        window: WindowId,
        bitrate_kbps: u32,
    ) -> Vec<HostOutput> {
        if bitrate_kbps == 0 {
            return vec![Self::error_output(client, HostError::InvalidBitrate)];
        }
        let Some(id) = self.session_id_for(client, window) else {
            // A stale update for a window this client no longer holds is not
            // an error: the subscription it referred to is already gone.
            return Vec::new();
        };
        let first = {
            let session = self.sessions.get_mut(&id).expect("indexed session exists");
            session.encoder.set_bitrate_kbps(bitrate_kbps)
        };
        if first.is_ok() {
            self.sessions
                .get_mut(&id)
                .expect("indexed session exists")
                .bitrate_kbps = bitrate_kbps;
            return Vec::new();
        }

        // One replacement attempt, with the old encoder already released.
        if !self.replace_encoder(id) {
            return vec![Self::error_output(client, HostError::EncodeFailed)];
        }
        let retry = {
            let session = self.sessions.get_mut(&id).expect("replacement session");
            session.encoder.set_bitrate_kbps(bitrate_kbps)
        };
        match retry {
            Ok(()) => {
                self.sessions
                    .get_mut(&id)
                    .expect("replacement session")
                    .bitrate_kbps = bitrate_kbps;
                Vec::new()
            }
            Err(_) => {
                self.remove_session(id);
                vec![Self::error_output(client, HostError::EncodeFailed)]
            }
        }
    }

    /// Route one keyframe request to exactly the session it names.
    ///
    /// A request carries `(client, window, stream)`, so a client with two
    /// sessions on one window can ask one of them to key without touching the
    /// other. A request for a session this client does not hold is ignored: a
    /// stale request is not an error and changes nothing. A failure from the
    /// encoder is one typed error for the requester only.
    fn on_request_keyframe(
        &mut self,
        client: ClientId,
        window: WindowId,
        stream: StreamId,
    ) -> Vec<HostOutput> {
        let Some(session) = self.sessions.values_mut().find(|session| {
            session.client == client && session.window == window && session.stream_id == stream
        }) else {
            return Vec::new();
        };
        match session.encoder.request_keyframe() {
            Ok(()) => Vec::new(),
            Err(_) => vec![Self::error_output(client, HostError::EncodeFailed)],
        }
    }

    fn on_report(&mut self, client: ClientId, report: &ReceiverReport) {
        for sample in &report.samples {
            if let Some(session) = self
                .sessions
                .values_mut()
                .find(|session| session.client == client && session.stream_id == sample.stream_id)
            {
                if session
                    .last_sample_seq
                    .is_some_and(|seq| report.sample_seq <= seq)
                {
                    continue;
                }
                session.last_sample = Some(*sample);
                session.last_sample_seq = Some(report.sample_seq);
                // Loss is measured over the interval between consecutive
                // accepted reports. The first report only sets the baseline;
                // a cumulative counter the receiver restarted regresses, so
                // rebaseline and call this interval lossless rather than
                // underflowing into a huge delta.
                let counters = (sample.lost_packets, sample.received_packets);
                session.loss_delta = match session.previous_loss {
                    None => (0, 0),
                    Some((lost, received)) if counters.0 >= lost && counters.1 >= received => {
                        (counters.0 - lost, counters.1 - received)
                    }
                    Some(_) => (0, 0),
                };
                session.previous_loss = Some(counters);
                // An unrecoverable frame is the only evidence of a group or
                // frame that vanished before announcing a single packet, so it
                // is measured over the same interval and with the same
                // baseline/regression rule as loss.
                let unrecoverable = sample.unrecoverable_frames;
                session.unrecoverable_delta = match session.previous_unrecoverable {
                    None => 0,
                    Some(previous) if unrecoverable >= previous => unrecoverable - previous,
                    Some(_) => 0,
                };
                session.previous_unrecoverable = Some(unrecoverable);
                // A new sample opens a new report window. The byte budget is
                // measured against the payload encoded from here on, never
                // against a window whose report has already been replaced;
                // replaying an old report changes nothing, so it cannot reset
                // the window and hand the session repair bytes twice.
                session.window_payload_bytes = 0;
                session.window_repair_bytes = 0;
            }
        }
    }

    fn on_frame(&mut self, frame: CapturedFrame) -> Vec<HostOutput> {
        let targets: Vec<(SessionId, ClientId, StreamId)> = self
            .sessions
            .values()
            .filter(|session| session.window == frame.window)
            .map(|session| (session.id, session.client, session.stream_id))
            .collect();

        let mut outputs = Vec::new();
        for (id, client, stream_id) in targets {
            // A worker session is handed the frame and returns at once; its
            // packets come later, from `drain_encode_results`. The direct path
            // keeps encoding inline, so a layer session is unchanged.
            let submitted = {
                let session = self.sessions.get(&id).expect("target came from the map");
                session
                    .encoder
                    .is_worker()
                    .then(|| session.encoder.submit(frame.clone()))
            };
            match submitted {
                Some(WorkerSubmit::Queued) => {
                    outputs.push(HostOutput::EncodeQueued {
                        client,
                        window: frame.window,
                        seq: frame.seq,
                    });
                }
                Some(WorkerSubmit::Replaced(replaced)) => {
                    // The newer frame replaces the one that was still
                    // waiting: that frame is now free, and the new one was
                    // taken. If the dropped frame was a replacement worker's
                    // retry, it is no longer being retried.
                    outputs.push(Self::encode_released(client, replaced.window, replaced.seq));
                    self.clear_retry(id, replaced.seq);
                    outputs.push(HostOutput::EncodeQueued {
                        client,
                        window: frame.window,
                        seq: frame.seq,
                    });
                }
                Some(WorkerSubmit::Refused(refused)) => {
                    // The worker is gone (stopped or finished) or its image
                    // was already released, so this session never took the
                    // frame. Report the hold as released; a worker that died
                    // leaves its `Failed` completion to retire the session.
                    outputs.push(Self::encode_released(client, refused.window, refused.seq));
                }
                None => {
                    outputs.extend(self.encode_with_recovery(id, client, stream_id, &frame));
                }
            }
        }
        outputs
    }

    /// Encode one frame for one session, replacing a failed encoder once.
    ///
    /// A replacement is created only when the first encode fails, and the old
    /// encoder is dropped before the factory is asked so it cannot hold a slot
    /// against its own replacement. If the factory refuses or the replacement
    /// also fails, the session is retired and exactly one error is emitted.
    fn encode_with_recovery(
        &mut self,
        id: SessionId,
        client: ClientId,
        stream_id: StreamId,
        frame: &CapturedFrame,
    ) -> Vec<HostOutput> {
        let first = {
            let session = self
                .sessions
                .get_mut(&id)
                .expect("target came from the map");
            session.encoder.encode(frame)
        };
        match first {
            Ok(encoded) => self.emit_encoded(id, client, stream_id, encoded, frame.sent_us),
            Err(_) => {
                if !self.replace_encoder(id) {
                    return vec![Self::error_output(client, HostError::EncodeFailed)];
                }
                let retry = {
                    let session = self.sessions.get_mut(&id).expect("replacement session");
                    session.encoder.encode(frame)
                };
                match retry {
                    Ok(encoded) => self.emit_encoded(id, client, stream_id, encoded, frame.sent_us),
                    Err(_) => {
                        self.remove_session(id);
                        vec![Self::error_output(client, HostError::EncodeFailed)]
                    }
                }
            }
        }
    }

    /// Apply the direct path's replace/retire policy to one worker failure.
    ///
    /// The failing frame's hold carries over: the session still owns that
    /// frame while the replacement worker retries it, so no `EncodeReleased`
    /// is reported for the first failure. The release is reported when the
    /// retry finishes or when the session is retired — exactly once, whichever
    /// path it takes. Only this session is ever touched.
    fn recover_failed_encode(
        &mut self,
        id: SessionId,
        client: ClientId,
        window: WindowId,
        frame: &CapturedFrame,
    ) -> Vec<HostOutput> {
        let mut outputs = Vec::new();
        let retrying = self
            .sessions
            .get(&id)
            .is_some_and(|session| session.retrying == Some(frame.seq));
        if retrying {
            // The replacement encoder failed the same frame the first one
            // failed: this is the retry failing, not a new failure.
            self.remove_session(id);
            outputs.push(Self::encode_released(client, window, frame.seq));
            outputs.push(Self::error_output(client, HostError::EncodeFailed));
            return outputs;
        }
        if !self.replace_encoder(id) {
            outputs.push(Self::encode_released(client, window, frame.seq));
            outputs.push(Self::error_output(client, HostError::EncodeFailed));
            return outputs;
        }
        // The replacement is a worker too, so the frame is handed back to it
        // rather than encoded here. It is submitted under its original capture
        // sequence and timestamp, so the encoder's reference chain and the
        // stream's timestamps stay contiguous. The session already holds the
        // frame; the retry does not queue it again.
        let submitted = self
            .sessions
            .get(&id)
            .expect("a successful replacement reinserts the session")
            .encoder
            .submit(frame.clone());
        match submitted {
            WorkerSubmit::Queued => {
                if let Some(session) = self.sessions.get_mut(&id) {
                    session.retrying = Some(frame.seq);
                }
            }
            WorkerSubmit::Replaced(replaced) => {
                // A different frame was waiting in the replacement worker
                // (it should not be, but a replacement must never strand
                // one). It is not the retried frame's hold; if it was itself
                // a retry that is now released, forget that marker too.
                outputs.push(Self::encode_released(client, replaced.window, replaced.seq));
                self.clear_retry(id, replaced.seq);
                if let Some(session) = self.sessions.get_mut(&id) {
                    session.retrying = Some(frame.seq);
                }
            }
            WorkerSubmit::Refused(refused) => {
                // The replacement worker would not take the frame — most
                // likely the imported image has since been released. The
                // session keeps running for later frames; this one is gone.
                outputs.push(Self::encode_released(client, refused.window, refused.seq));
            }
        }
        outputs
    }

    /// Packetise one encode result, taking the next sequence number per frame.
    ///
    /// The counter belongs to the session, not to the capture: one capture may
    /// yield several encoded frames, and the next capture must continue after
    /// them rather than overwrite their sequence numbers.
    ///
    /// Each frame's repair count comes from that session's own latest report,
    /// so two clients watching one window can carry different `R` while the
    /// encoder's payload stays shared. A session with no report, or a clean
    /// one, is packetised exactly as Plan 2A did.
    fn emit_encoded(
        &mut self,
        id: SessionId,
        client: ClientId,
        stream_id: StreamId,
        encoded: Vec<EncodedFrame>,
        sent_us: u64,
    ) -> Vec<HostOutput> {
        let mut outputs = Vec::new();
        let session = self
            .sessions
            .get_mut(&id)
            .expect("encoded session is still present");
        for encoded_frame in encoded {
            let frame_seq = session.next_frame_seq;
            session.next_frame_seq = session.next_frame_seq.wrapping_add(1);
            let plan = session.repair_plan(&encoded_frame);
            match packetise(stream_id, frame_seq, sent_us, &encoded_frame, plan) {
                Some(packetised) => {
                    session.sent_packets = session
                        .sent_packets
                        .saturating_add(packetised.datagrams.len() as u64);
                    session.window_repair_bytes = session
                        .window_repair_bytes
                        .saturating_add(packetised.repair_bytes);
                    outputs.extend(
                        packetised
                            .datagrams
                            .into_iter()
                            .map(|datagram| HostOutput::Video { client, datagram }),
                    );
                }
                None => outputs.push(Self::error_output(client, HostError::EncodeFailed)),
            }
        }
        outputs
    }

    /// Turn a factory's encoder into what this session will run it on.
    ///
    /// A host with a worker factory asks the session factory whether this
    /// window's encoder may leave the loop. A compositor window says yes and
    /// runs on its own worker; a layer window says no and keeps the direct
    /// path, byte for byte as before. The factory is the only thing that knows
    /// what the encoder reads — the worker dispatch holds a compositor frame,
    /// never a layer slot — so the decision cannot be the host's alone.
    fn session_encoder(
        &mut self,
        encoder: Box<dyn FrameEncoder>,
        window: WindowId,
    ) -> Result<SessionEncoder, EncodeError> {
        let wants_worker = self.factory.wants_worker(window);
        match &mut self.worker_factory {
            Some(factory) if wants_worker => {
                factory.create(encoder, window).map(SessionEncoder::Worker)
            }
            _ => Ok(SessionEncoder::Direct(encoder)),
        }
    }

    /// Replace one session's encoder with a fresh one at the same profile and
    /// window.
    ///
    /// The old encoder is removed and dropped before the factory is asked, so
    /// the replacement does not need a second slot. On refusal the session is
    /// retired: its key and the client's window entry are cleared here. Returns
    /// whether a replacement was installed.
    ///
    /// A worker-backed session is stopped and joined first; every frame it
    /// still held is reported as released, so replacing an encoder cannot
    /// strand a compositor buffer.
    fn replace_encoder(&mut self, id: SessionId) -> bool {
        let Some(old) = self.sessions.remove(&id) else {
            return false;
        };
        let ClientSession {
            id,
            client,
            window,
            stream_id,
            profile,
            bitrate_kbps,
            mut encoder,
            next_frame_seq,
            last_sample,
            last_sample_seq,
            previous_loss,
            loss_delta,
            previous_unrecoverable,
            unrecoverable_delta,
            sent_packets,
            window_payload_bytes,
            window_repair_bytes,
            retrying,
        } = old;
        for result in encoder.take_releases() {
            self.pending_releases
                .push(Self::encode_released(client, window, result.frame().seq));
        }
        drop(encoder);
        match self.factory.create(&profile, window) {
            Ok(encoder) => {
                // The replacement resumes a live session, so its first frame
                // must be independently decodable too. A keyframe refusal makes
                // it as unusable as a factory refusal.
                let mut encoder = match self.session_encoder(encoder, window) {
                    Ok(encoder) => encoder,
                    Err(_) => {
                        self.forget_session(client, window, &profile);
                        return false;
                    }
                };
                if encoder.request_keyframe().is_err() {
                    drop(encoder);
                    self.forget_session(client, window, &profile);
                    return false;
                }
                self.sessions.insert(
                    id,
                    ClientSession {
                        id,
                        client,
                        window,
                        stream_id,
                        profile,
                        bitrate_kbps,
                        encoder,
                        next_frame_seq,
                        last_sample,
                        last_sample_seq,
                        previous_loss,
                        loss_delta,
                        previous_unrecoverable,
                        unrecoverable_delta,
                        sent_packets,
                        window_payload_bytes,
                        window_repair_bytes,
                        retrying,
                    },
                );
                true
            }
            Err(_) => {
                self.forget_session(client, window, &profile);
                false
            }
        }
    }

    fn forget_session(&mut self, client: ClientId, window: WindowId, profile: &ClientProfile) {
        self.keyed.remove(&SessionKey::new(client, window, profile));
        let Some(state) = self.clients.get_mut(&client) else {
            return;
        };
        state.windows.remove(&window);
        // A client with no session left has no picture to be locked to. The
        // profile it negotiated may name a window that has since resized, or an
        // encode that has since failed; refusing the next subscription with
        // `PROFILE_LOCKED` would leave the connection permanently unusable.
        if !self
            .sessions
            .values()
            .any(|session| session.client == client)
        {
            state.profile = None;
        }
    }

    fn drop_client(&mut self, client: ClientId) {
        let dropped: Vec<SessionId> = self
            .sessions
            .values()
            .filter(|session| session.client == client)
            .map(|session| session.id)
            .collect();
        for id in dropped {
            self.remove_session(id);
        }
        self.clients.remove(&client);
    }

    fn remove_session(&mut self, id: SessionId) -> Option<ClientSession> {
        let mut session = self.sessions.remove(&id)?;
        // A worker-backed session stops and joins its worker here, so every
        // frame it still held is released before the session disappears.
        for result in session.encoder.take_releases() {
            self.pending_releases.push(Self::encode_released(
                session.client,
                session.window,
                result.frame().seq,
            ));
        }
        self.forget_session(session.client, session.window, &session.profile);
        Some(session)
    }

    fn session_id_for(&self, client: ClientId, window: WindowId) -> Option<SessionId> {
        self.sessions
            .values()
            .find(|session| session.client == client && session.window == window)
            .map(|session| session.id)
    }

    fn negotiated_key(&self, client: ClientId) -> Option<ProfileKey> {
        self.clients
            .get(&client)
            .and_then(|state| state.profile.as_ref())
            .map(ProfileKey::of)
    }

    fn allocate_session_id(&mut self) -> SessionId {
        loop {
            let id = self.next_session;
            self.next_session = self.next_session.wrapping_add(1).max(1);
            if id != 0 && !self.sessions.contains_key(&id) {
                return id;
            }
        }
    }

    fn allocate_stream_id(&mut self) -> StreamId {
        loop {
            let id = self.next_stream;
            self.next_stream = self.next_stream.wrapping_add(1);
            if self.next_stream == 0 {
                self.next_stream = 1;
            }
            if id != 0
                && !self
                    .sessions
                    .values()
                    .any(|session| session.stream_id == id)
                && self
                    .audio
                    .as_ref()
                    .is_none_or(|route| route.stream_id != id)
            {
                return id;
            }
        }
    }

    fn broadcast(&self, message: ControlMessage) -> Vec<HostOutput> {
        self.clients
            .keys()
            .map(|client| HostOutput::Control {
                client: *client,
                message: message.clone(),
            })
            .collect()
    }

    fn error_output(client: ClientId, error: HostError) -> HostOutput {
        HostOutput::Control {
            client,
            message: error.into_message(),
        }
    }

    fn host_error(error: &EncodeError) -> HostError {
        match error {
            EncodeError::BudgetExhausted { active, limit } => HostError::EncoderBudgetExhausted {
                active: *active,
                limit: *limit,
            },
            EncodeError::Refused { .. } => HostError::EncoderRefused,
            EncodeError::Failed { .. } => HostError::EncodeFailed,
        }
    }
}

/// A profile must name a codec, a bit depth and a picture budget.
///
/// This mirrors the wire's `check_profile`: the host must refuse on its own
/// even when the same struct arrives from an in-process caller rather than
/// through the control encoder.
fn validate_profile(profile: &ClientProfile) -> Result<(), HostError> {
    if profile.codec_id == 0
        || profile.bit_depth == 0
        || profile.width == 0
        || profile.height == 0
        || profile.fps == 0
        || profile.initial_bitrate_kbps == 0
    {
        return Err(HostError::InvalidProfile);
    }
    Ok(())
}

/// The loss one report interval measured, in the form the policy consumes.
///
/// `loss_ppm` is `lost / (lost + received)` over the delta between the
/// previous and latest accepted report, in parts per million and rounded up so
/// any measured loss is visible; both deltas zero measured nothing, which is
/// zero loss. `burst` is the latest report's longest consecutive missing run.
/// Pure: the same inputs always yield the same pair.
fn measured_loss(lost_packets: u64, received_packets: u64, burst: u16) -> (u32, u16) {
    let total = lost_packets.saturating_add(received_packets);
    let loss_ppm = if total == 0 {
        0
    } else {
        ((u128::from(lost_packets) * 1_000_000).div_ceil(u128::from(total))).min(1_000_000) as u32
    };
    (loss_ppm, burst)
}

/// The loss fraction assumed when a whole group or frame disappeared.
///
/// It is the same 25% ceiling the repair byte budget uses, not a new policy
/// knob: an event that announced no packet shape still has to ask for parity,
/// and the plan keeps its 32-packet and byte-budget ceilings above this floor.
const FRACTIONAL_CAP_PPM: u32 = 250_000;

/// How one encoded frame's groups are protected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RepairPlan {
    /// Every group carries exactly this many repair packets.
    ///
    /// `0` is the unprotected shape: no extension, no FEC flags, and the
    /// Plan 2A frame-global packet count.
    Fixed(u16),
    /// Each group computes its own `R` from measured loss.
    Measured {
        /// Measured loss in parts per million.
        loss_ppm: u32,
        /// Longest consecutive missing run, in packets.
        burst: u16,
        /// Repair bytes this frame may spend from the report window's 25%
        /// allowance.
        byte_budget: u64,
    },
}

impl RepairPlan {
    /// Whether this plan asks for parity at all.
    fn protects(self) -> bool {
        match self {
            Self::Fixed(repair) => repair > 0,
            Self::Measured {
                loss_ppm, burst, ..
            } => loss_ppm > 0 || burst > 0,
        }
    }
}

/// One frame's datagrams and the repair bytes they spent.
struct Packetised {
    datagrams: Vec<Vec<u8>>,
    /// Bytes of repair packets, charged to the session's report-window budget.
    repair_bytes: u64,
}

/// The most data packets one FEC group carries.
///
/// The negotiated descriptor ceiling: 224 data plus up to 32 repair packets is
/// the 256-shard field Reed-Solomon can address. A frame with more payloads is
/// cut into independent groups, each with its own `K`/`R` and `group_index`.
const MAX_GROUP_DATA_PACKETS: usize = 224;

/// Cut one encoded frame into the datagrams a client receives.
///
/// `plan` is that client session's repair decision for this frame. A plan
/// that protects nothing — [`RepairPlan::Fixed(0)`], no measurement, zero
/// loss and zero burst — leaves the frame in the Plan 2A shape, byte for
/// byte: no FEC extension, no `FLAG_FEC_*` bits and a frame-global packet
/// count.
///
/// A protecting plan cuts data payloads to [`MAX_MEDIA_PAYLOAD_PROTECTED`] so
/// the largest repair datagram still fits [`MAX_MEDIA_DATAGRAM_BYTES`], splits
/// a frame with more than [`MAX_GROUP_DATA_PACKETS`] packets into independent
/// groups that share `frame_seq` and `group_count`, and computes each group's
/// `R` separately. [`RepairPlan::Fixed`] uses its count for every group;
/// [`RepairPlan::Measured`] runs [`repair_packets`] with the descriptor's
/// ceiling and the group's share of the frame's remaining repair bytes, so a
/// group's `K` and the window budget both bind per group. A measured plan
/// that cannot afford one repair packet for every group falls back to the
/// unprotected shape: one frame cannot mix protected and unprotected groups
/// under one `group_count`.
///
/// `None` when the encoder produced no packets, a payload cannot be counted by
/// one media header, the caller asks for more than [`MAX_REPAIR_PACKETS`], a
/// group would exceed the field's [`MAX_SHARDS`] shards, the frame would need
/// more than 255 groups, or the repair codec refuses a group. Every one is a
/// refusal, never a truncated frame.
///
/// `sent_us` is the caller's timestamp from [`CapturedFrame`]. This state
/// machine has no clock: it copies the value into every header and never
/// invents one. The transport that sends the datagram may restamp it at the
/// socket; the session's job is to carry what capture supplied.
///
/// The group id is derived from `frame_seq` and the group's index, so it is
/// unique across a stream as well as within one frame: every group of one
/// frame names a distinct group, and no later frame reuses an earlier id.
/// Every packet in a group repeats the same id. The receiver keys its buffers
/// by `frame_seq` and `group_index`, so the id only has to be an equality
/// token.
fn packetise(
    stream_id: StreamId,
    frame_seq: u32,
    sent_us: u64,
    frame: &EncodedFrame,
    plan: RepairPlan,
) -> Option<Packetised> {
    if !plan.protects() {
        return packetise_unprotected(stream_id, frame_seq, sent_us, frame);
    }
    // A group may carry at most 32 repair packets by design, and 224 + 32 is
    // the 256-shard field limit. Both are structural: a larger request has no
    // group shape the receiver could rebuild.
    if let RepairPlan::Fixed(repair) = plan
        && repair > MAX_REPAIR_PACKETS
    {
        return None;
    }

    // A protected packet spends the FEC extension and the repair packet's
    // shard prefix from the datagram budget; an unprotected one spends only
    // the fixed header. Cutting every path to the unprotected maximum would
    // make each repair datagram larger than the path budget.
    let data = split_payloads(&frame.data, MAX_MEDIA_PAYLOAD_PROTECTED);
    if data.is_empty() {
        return None;
    }
    let frame_flags = if frame.keyframe { FLAG_KEYFRAME } else { 0 };
    let group_count = u8::try_from(data.len().div_ceil(MAX_GROUP_DATA_PACKETS)).ok()?;

    // Every group is planned before any datagram is written: the budget is
    // spent in group order and a group that cannot afford parity changes the
    // whole frame's shape.
    let mut remaining = match plan {
        RepairPlan::Measured { byte_budget, .. } => byte_budget,
        RepairPlan::Fixed(_) => 0,
    };
    let mut groups = Vec::with_capacity(group_count as usize);
    for (group_index, group) in data.chunks(MAX_GROUP_DATA_PACKETS).enumerate() {
        let data_packets = u16::try_from(group.len()).ok()?;
        let shard_len = group.iter().map(Vec::len).max().unwrap_or(0) + FEC_PREFIX_LEN;
        let repair = match plan {
            RepairPlan::Fixed(repair) => repair,
            RepairPlan::Measured {
                loss_ppm, burst, ..
            } => {
                // The budget buys whole shards; a partial shard buys nothing.
                let budget_cap = u16::try_from(remaining / shard_len as u64).unwrap_or(u16::MAX);
                let repair = repair_packets(
                    FecInput {
                        data_packets,
                        loss_ppm,
                        burst,
                    },
                    DESCRIPTOR_FEC.repair_packets,
                    budget_cap,
                );
                if repair == 0 {
                    return packetise_unprotected(stream_id, frame_seq, sent_us, frame);
                }
                remaining = remaining.saturating_sub(u64::from(repair) * shard_len as u64);
                repair
            }
        };
        if u32::from(data_packets) + u32::from(repair) > MAX_SHARDS as u32 {
            return None;
        }
        groups.push((group_index as u8, data_packets, repair));
    }

    let mut datagrams = Vec::new();
    let mut repair_bytes = 0u64;
    for (group_index, data_packets, repair) in groups {
        let start = usize::from(group_index) * MAX_GROUP_DATA_PACKETS;
        let group = &data[start..start + usize::from(data_packets)];

        let params = FecParams {
            scheme_id: FEC_SCHEME_RS,
            data_packets,
            repair_packets: repair,
            group: frame_seq
                .wrapping_mul(256)
                .wrapping_add(u32::from(group_index)),
            group_count,
            group_index,
        };
        let mut extensions = Vec::with_capacity(FEC_EXT_LEN);
        encode_fec_extension(&mut extensions, &params);
        let packet_count = data_packets + repair;

        for (index, payload) in group.iter().enumerate() {
            let header = MediaHeader {
                version: MEDIA_VERSION,
                kind: MediaKind::Video,
                flags: frame_flags | FLAG_FEC_DATA,
                reserved: 0,
                stream_id,
                frame_seq,
                packet_index: index as u16,
                packet_count,
                sent_us,
                ext_len: extensions.len() as u16,
            };
            let mut datagram =
                Vec::with_capacity(MEDIA_HEADER_LEN + extensions.len() + payload.len());
            encode_media_header(&mut datagram, &header);
            datagram.extend_from_slice(&extensions);
            datagram.extend_from_slice(payload);
            datagrams.push(datagram);
        }

        // A repair packet is `max(data payload) + FEC_PREFIX_LEN`. The data
        // cut above leaves room for exactly that under the datagram budget.
        let repairs = encode_repair(group, repair).ok()?;
        debug_assert_eq!(repairs.len(), usize::from(repair));
        for (index, payload) in repairs.iter().enumerate() {
            repair_bytes = repair_bytes.saturating_add(payload.len() as u64);
            let header = MediaHeader {
                version: MEDIA_VERSION,
                kind: MediaKind::Video,
                flags: frame_flags | FLAG_FEC_REPAIR,
                reserved: 0,
                stream_id,
                frame_seq,
                packet_index: data_packets + index as u16,
                packet_count,
                sent_us,
                ext_len: extensions.len() as u16,
            };
            let mut datagram =
                Vec::with_capacity(MEDIA_HEADER_LEN + extensions.len() + payload.len());
            encode_media_header(&mut datagram, &header);
            datagram.extend_from_slice(&extensions);
            datagram.extend_from_slice(payload);
            datagrams.push(datagram);
        }
    }
    Some(Packetised {
        datagrams,
        repair_bytes,
    })
}

/// Packetise one frame with no FEC at all: the Plan 2A shape.
///
/// Zero parity is unprotected: no FEC extension, no FEC flags, and the frame
/// global packet count. A frame that fits one group is byte-for-byte the Plan
/// 2A packet shape; a larger one stays one header-counted frame because
/// without an extension a receiver has no group split to key on.
fn packetise_unprotected(
    stream_id: StreamId,
    frame_seq: u32,
    sent_us: u64,
    frame: &EncodedFrame,
) -> Option<Packetised> {
    let data = split_payloads(&frame.data, MAX_MEDIA_PAYLOAD);
    if data.is_empty() {
        return None;
    }
    let frame_flags = if frame.keyframe { FLAG_KEYFRAME } else { 0 };
    let packet_count = u16::try_from(data.len()).ok()?;
    let datagrams = data
        .iter()
        .enumerate()
        .map(|(index, payload)| {
            let header = MediaHeader {
                version: MEDIA_VERSION,
                kind: MediaKind::Video,
                flags: frame_flags,
                reserved: 0,
                stream_id,
                frame_seq,
                packet_index: index as u16,
                packet_count,
                sent_us,
                ext_len: 0,
            };
            let mut datagram = Vec::with_capacity(MEDIA_HEADER_LEN + payload.len());
            encode_media_header(&mut datagram, &header);
            datagram.extend_from_slice(payload);
            datagram
        })
        .collect();
    Some(Packetised {
        datagrams,
        repair_bytes: 0,
    })
}

/// Cut each encoded payload into chunks no larger than `max`.
///
/// An empty payload stays one empty packet rather than disappearing, so a
/// frame the encoder deliberately split into zero-length payloads keeps the
/// same packet count. Payload boundaries are otherwise arbitrary to the codec:
/// the sender is the only place a frame is fragmented, and the receiver
/// concatenates the data packets back in order.
fn split_payloads(payloads: &[Vec<u8>], max: usize) -> Vec<Vec<u8>> {
    let mut split = Vec::new();
    for payload in payloads {
        if payload.is_empty() {
            split.push(Vec::new());
        } else {
            split.extend(payload.chunks(max).map(<[u8]>::to_vec));
        }
    }
    split
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoder::{EncodeError, EncodedFrame, EncoderFactory, FrameEncoder};
    use nesprotocol::v4::audio::{AudioStreamDescriptor, CODEC_OPUS, ChannelLayout};
    use nesprotocol::v4::control::{
        AUDIO_LAYOUT_STEREO, AUDIO_LAYOUT_SURROUND_51, AUDIO_WINDOW, CaptureSources, ClientProfile,
        ControlMessage, WindowInfo, WindowRole,
    };
    use nesprotocol::v4::fec::FEC_PREFIX_LEN;
    use nesprotocol::v4::ids::{ClientId, SessionId, StreamId, WIRE_VERSION, WindowId};
    use nesprotocol::v4::media::{
        FEC_EXT_TAG, FLAG_EXTENSION_PRESENT, MAX_MEDIA_DATAGRAM_BYTES, MediaKind,
        decode_fec_extension, decode_media_datagram, decode_media_header,
    };
    use nesprotocol::v4::report::{PathKind, ReceiverReport, StreamSample};
    use nesprotocol::v4::wire::{find_tlv, read_tlvs};
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};

    fn profile(codec_id: u16, bitrate_kbps: u32) -> ClientProfile {
        ClientProfile {
            codec_id,
            bit_depth: 8,
            chroma: 0,
            width: 1920,
            height: 1080,
            fps: 60,
            initial_bitrate_kbps: bitrate_kbps,
            audio_layouts: AUDIO_LAYOUT_STEREO,
        }
    }

    fn window(id: WindowId) -> WindowInfo {
        WindowInfo {
            id,
            title: format!("window {id}"),
            app_id: None,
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

    fn hello(profile: &ClientProfile) -> ControlMessage {
        ControlMessage::Hello {
            version: WIRE_VERSION,
            features: 0,
            profile: profile.clone(),
        }
    }

    fn subscribe(window: WindowId, profile: &ClientProfile) -> ControlMessage {
        ControlMessage::Subscribe {
            window,
            profile: profile.clone(),
        }
    }

    fn bitrate(window: WindowId, bitrate_kbps: u32) -> ControlMessage {
        ControlMessage::BitrateUpdate {
            window,
            bitrate_kbps,
        }
    }

    fn control(client: ClientId, message: ControlMessage) -> HostInput {
        HostInput::Control { client, message }
    }

    fn frame(window: WindowId, seq: u32) -> CapturedFrame {
        CapturedFrame {
            window,
            seq,
            width: 1920,
            height: 1080,
            sent_us: 1_000_000 + u64::from(seq),
            bytes: vec![0x5A; 16],
        }
    }

    fn assigned_stream(outputs: &[HostOutput], client: ClientId) -> Option<StreamId> {
        outputs.iter().find_map(|output| match output {
            HostOutput::Control {
                client: output_client,
                message: ControlMessage::StreamAssigned { stream, .. },
            } if *output_client == client => Some(*stream),
            _ => None,
        })
    }

    #[derive(Debug, Default)]
    struct FactoryLog {
        create_attempts: usize,
        create_codecs: Vec<u16>,
        created_windows: Vec<WindowId>,
        bitrates: Vec<u32>,
        encoded_frames: usize,
        keyframe_requests: Vec<u16>,
    }

    /// The shared mock log, behind a read-write lock so a mock encoder is
    /// `Send` like every real `FrameEncoder`, while several assertions may
    /// still read it at once. `borrow`/`borrow_mut` keep the tests' existing
    /// spelling.
    #[derive(Default)]
    struct Log(RwLock<FactoryLog>);

    impl Log {
        fn new() -> Self {
            Self::default()
        }

        fn borrow(&self) -> RwLockReadGuard<'_, FactoryLog> {
            self.0
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        }

        fn borrow_mut(&self) -> RwLockWriteGuard<'_, FactoryLog> {
            self.0
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        }
    }

    /// A shared counter a `Send` mock can use where the tests previously used a
    /// single-threaded `Cell`.
    #[derive(Default)]
    struct Counter(AtomicUsize);

    impl Counter {
        fn new(value: usize) -> Self {
            Self(AtomicUsize::new(value))
        }

        fn get(&self) -> usize {
            self.0.load(AtomicOrdering::SeqCst)
        }

        fn set(&self, value: usize) {
            self.0.store(value, AtomicOrdering::SeqCst);
        }
    }

    struct MockFactory {
        budget: usize,
        active: Arc<Counter>,
        log: Arc<Log>,
        frames_per_encode: usize,
        encode_failures: Arc<Counter>,
        bitrate_failures: Arc<Counter>,
        keyframe_failures: Arc<Counter>,
        create_failures: Arc<Counter>,
    }

    struct MockEncoder {
        active: Arc<Counter>,
        log: Arc<Log>,
        codec_id: u16,
        frames_per_encode: usize,
        encode_failures: Arc<Counter>,
        bitrate_failures: Arc<Counter>,
        keyframe_failures: Arc<Counter>,
    }

    impl Drop for MockEncoder {
        fn drop(&mut self) {
            self.active.set(self.active.get().saturating_sub(1));
        }
    }

    impl EncoderFactory for MockFactory {
        fn create(
            &mut self,
            profile: &ClientProfile,
            window: WindowId,
        ) -> Result<Box<dyn FrameEncoder>, EncodeError> {
            self.log.borrow_mut().create_attempts += 1;
            if self.create_failures.get() > 0 {
                self.create_failures.set(self.create_failures.get() - 1);
                return Err(EncodeError::Refused {
                    reason: "mock create refusal".to_owned(),
                });
            }
            if self.active.get() >= self.budget {
                return Err(EncodeError::BudgetExhausted {
                    active: self.active.get(),
                    limit: self.budget,
                });
            }
            self.active.set(self.active.get() + 1);
            {
                let mut log = self.log.borrow_mut();
                log.create_codecs.push(profile.codec_id);
                log.created_windows.push(window);
            }
            Ok(Box::new(MockEncoder {
                active: self.active.clone(),
                log: self.log.clone(),
                codec_id: profile.codec_id,
                frames_per_encode: self.frames_per_encode,
                encode_failures: self.encode_failures.clone(),
                bitrate_failures: self.bitrate_failures.clone(),
                keyframe_failures: self.keyframe_failures.clone(),
            }))
        }
    }

    impl FrameEncoder for MockEncoder {
        fn encode(&mut self, frame: &CapturedFrame) -> Result<Vec<EncodedFrame>, EncodeError> {
            if self.encode_failures.get() > 0 {
                self.encode_failures.set(self.encode_failures.get() - 1);
                return Err(EncodeError::Failed {
                    reason: "mock encode failure".to_owned(),
                });
            }
            self.log.borrow_mut().encoded_frames += 1;
            let keyframe = frame.seq == 1;
            Ok((0..self.frames_per_encode)
                .map(|_| EncodedFrame {
                    data: vec![vec![0xA1, 0xA2]],
                    keyframe,
                })
                .collect())
        }

        fn set_bitrate_kbps(&mut self, kbps: u32) -> Result<(), EncodeError> {
            if self.bitrate_failures.get() > 0 {
                self.bitrate_failures.set(self.bitrate_failures.get() - 1);
                return Err(EncodeError::Failed {
                    reason: "mock bitrate failure".to_owned(),
                });
            }
            self.log.borrow_mut().bitrates.push(kbps);
            Ok(())
        }

        fn request_keyframe(&mut self) -> Result<(), EncodeError> {
            if self.keyframe_failures.get() > 0 {
                self.keyframe_failures.set(self.keyframe_failures.get() - 1);
                return Err(EncodeError::Failed {
                    reason: "mock keyframe failure".to_owned(),
                });
            }
            self.log.borrow_mut().keyframe_requests.push(self.codec_id);
            Ok(())
        }
    }

    fn mock(budget: usize) -> (MockFactory, Arc<Log>, Arc<Counter>) {
        let log = Arc::new(Log::new());
        let active = Arc::new(Counter::new(0));
        (
            MockFactory {
                budget,
                active: active.clone(),
                log: log.clone(),
                frames_per_encode: 1,
                encode_failures: Arc::new(Counter::new(0)),
                bitrate_failures: Arc::new(Counter::new(0)),
                keyframe_failures: Arc::new(Counter::new(0)),
                create_failures: Arc::new(Counter::new(0)),
            },
            log,
            active,
        )
    }

    fn error_codes(outputs: &[HostOutput], client: ClientId) -> Vec<u16> {
        outputs
            .iter()
            .filter_map(|output| match output {
                HostOutput::Control {
                    client: output_client,
                    message: ControlMessage::Error { code, .. },
                } if *output_client == client => Some(*code),
                _ => None,
            })
            .collect()
    }

    fn sample(stream_id: StreamId, frames: u64) -> StreamSample {
        StreamSample {
            stream_id,
            frames,
            bytes: frames * 16_000,
            lost_packets: 0,
            repaired_packets: 0,
            received_packets: 0,
            longest_burst: 0,
            unrecoverable_frames: 0,
            queue_delay_us: 4_000,
            rtt_us: 18_000,
            path: PathKind::Direct,
            decode_fps: 60,
        }
    }

    /// A sample carrying cumulative loss counters and an interval burst.
    fn measured(
        stream_id: StreamId,
        lost_packets: u64,
        received_packets: u64,
        longest_burst: u16,
    ) -> StreamSample {
        StreamSample {
            lost_packets,
            received_packets,
            longest_burst,
            ..sample(stream_id, 60)
        }
    }

    /// The video datagrams addressed to one client, in emission order.
    fn video_datagrams(outputs: &[HostOutput], client: ClientId) -> Vec<Vec<u8>> {
        outputs
            .iter()
            .filter_map(|output| match output {
                HostOutput::Video {
                    client: addressed,
                    datagram,
                } if *addressed == client => Some(datagram.clone()),
                _ => None,
            })
            .collect()
    }

    /// How many of these datagrams are FEC repair packets.
    fn repair_count(datagrams: &[Vec<u8>]) -> usize {
        datagrams
            .iter()
            .filter(|datagram| {
                decode_media_datagram(datagram)
                    .expect("a media datagram")
                    .header
                    .is_repair()
            })
            .count()
    }

    #[test]
    fn two_clients_with_different_codecs_get_different_sessions() {
        let (factory, log, _active) = mock(4);
        let mut host = HostSession::new(factory);
        host.window_opened(window(7));

        for (client, codec) in [(1u64, 1u16), (2, 2)] {
            let profile = profile(codec, 4_000);
            host.handle(control(client, hello(&profile)));
            let outputs = host.handle(control(client, subscribe(7, &profile)));
            assert!(
                assigned_stream(&outputs, client).is_some(),
                "client {client} was not assigned a stream"
            );
        }

        let sessions = host.sessions();
        assert_eq!(sessions.len(), 2);
        assert_ne!(sessions[0].session_id, sessions[1].session_id);
        assert_ne!(sessions[0].stream_id, sessions[1].stream_id);
        assert_eq!(
            sessions
                .iter()
                .filter(|session| session.profile.codec_id == 1)
                .count(),
            1
        );
        assert_eq!(
            sessions
                .iter()
                .filter(|session| session.profile.codec_id == 2)
                .count(),
            1
        );
        assert_eq!(log.borrow().create_codecs.len(), 2);
    }

    #[test]
    fn a_second_client_with_the_same_profile_still_gets_its_own_session() {
        let (factory, log, _active) = mock(4);
        let mut host = HostSession::new(factory);
        host.window_opened(window(7));
        let shared = profile(1, 4_000);

        for client in [1u64, 2] {
            host.handle(control(client, hello(&shared)));
            host.handle(control(client, subscribe(7, &shared)));
        }

        let sessions = host.sessions();
        assert_eq!(
            sessions.len(),
            2,
            "a shared profile is not a shared session"
        );
        let session_ids: HashSet<SessionId> =
            sessions.iter().map(|session| session.session_id).collect();
        let stream_ids: HashSet<StreamId> =
            sessions.iter().map(|session| session.stream_id).collect();
        assert_eq!(session_ids.len(), 2);
        assert_eq!(stream_ids.len(), 2);
        assert_eq!(sessions[0].profile, sessions[1].profile);
        assert_eq!(log.borrow().create_codecs.len(), 2);

        // One captured frame reaches both sessions, each under its own stream.
        let outputs = host.handle(HostInput::Frame(frame(7, 1)));
        let videos: Vec<_> = outputs
            .iter()
            .filter_map(|output| match output {
                HostOutput::Video { client, datagram } => Some((*client, datagram)),
                _ => None,
            })
            .collect();
        assert_eq!(videos.len(), 2);
        for (client, datagram) in videos {
            let (header, payload) = decode_media_header(datagram).expect("a media datagram");
            assert_eq!(header.kind, MediaKind::Video);
            assert_eq!(
                header.stream_id,
                host.session(client, 7).expect("a session").stream_id
            );
            assert_eq!(payload, &[0xA1u8, 0xA2u8][..]);
        }
        assert_eq!(log.borrow().encoded_frames, 2);
    }

    #[test]
    fn a_bitrate_update_reaches_only_that_clients_session() {
        let (factory, log, _active) = mock(4);
        let mut host = HostSession::new(factory);
        host.window_opened(window(7));

        let a_profile = profile(1, 4_000);
        let b_profile = profile(2, 5_000);
        host.handle(control(1, hello(&a_profile)));
        host.handle(control(1, subscribe(7, &a_profile)));
        host.handle(control(2, hello(&b_profile)));
        host.handle(control(2, subscribe(7, &b_profile)));

        let a_before = host.session(1, 7).expect("client A's session");
        let b_before = host.session(2, 7).expect("client B's session");
        assert_eq!(a_before.bitrate_kbps, 4_000);
        assert_eq!(b_before.bitrate_kbps, 5_000);

        host.handle(control(1, bitrate(7, 2_500)));
        let a_after = host.session(1, 7).expect("client A's session");
        assert_eq!(a_after.bitrate_kbps, 2_500, "A's target moved");
        assert_eq!(
            host.session(2, 7).expect("client B's session").bitrate_kbps,
            5_000,
            "B's target did not move"
        );
        assert_eq!(a_after.session_id, a_before.session_id);
        assert_eq!(a_after.profile.width, a_before.profile.width);
        assert_eq!(a_after.profile.height, a_before.profile.height);
        assert_eq!(a_after.profile.fps, a_before.profile.fps);
        assert_eq!(a_after.profile.codec_id, a_before.profile.codec_id);

        host.handle(control(2, bitrate(7, 6_000)));
        assert_eq!(
            host.session(1, 7).expect("client A's session").bitrate_kbps,
            2_500,
            "A keeps the target A asked for"
        );
        assert_eq!(
            host.session(2, 7).expect("client B's session").bitrate_kbps,
            6_000
        );
        assert_eq!(log.borrow().bitrates, vec![2_500, 6_000]);
    }

    #[test]
    fn a_primary_hint_is_single_valued_and_reaches_every_client() {
        let (factory, _log, _active) = mock(4);
        let mut host = HostSession::new(factory);
        host.window_opened(WindowInfo {
            primary: true,
            ..window(7)
        });
        host.window_opened(window(8));
        let shared = profile(1, 4_000);
        for client in [1u64, 2] {
            host.handle(control(client, hello(&shared)));
        }
        assert!(host.window(7).expect("opened").primary);
        assert!(!host.window(8).expect("opened").primary);

        let outputs = host.set_primary(Some(8));
        for client in [1u64, 2] {
            assert!(
                outputs.iter().any(|output| matches!(
                    output,
                    HostOutput::Control {
                        client: output_client,
                        message: ControlMessage::PrimaryChanged(Some(8)),
                    } if *output_client == client
                )),
                "client {client} was not told the hint moved"
            );
        }
        assert!(!host.window(7).expect("still open").primary);
        assert!(host.window(8).expect("still open").primary);
        assert!(
            !outputs.iter().any(|output| matches!(
                output,
                HostOutput::Control {
                    message: ControlMessage::WindowChanged(_),
                    ..
                }
            )),
            "moving the hint does not re-send a catalog record"
        );

        // Clearing is explicit, and an unknown id cannot leave a stale flag on
        // an entry no `PrimaryChanged` would ever name.
        host.set_primary(None);
        assert!(!host.window(8).expect("still open").primary);
        host.set_primary(Some(8));
        let outputs = host.set_primary(Some(99));
        assert!(outputs.iter().all(|output| matches!(
            output,
            HostOutput::Control {
                message: ControlMessage::PrimaryChanged(None),
                ..
            }
        )));
        assert!(!host.window(8).expect("still open").primary);
    }

    #[test]
    fn a_window_close_drops_every_session_for_it() {
        let (factory, _log, active) = mock(4);
        let mut host = HostSession::new(factory);
        host.window_opened(window(7));
        host.window_opened(window(8));
        let shared = profile(1, 4_000);

        for client in [1u64, 2] {
            host.handle(control(client, hello(&shared)));
            host.handle(control(client, subscribe(7, &shared)));
        }
        host.handle(control(1, subscribe(8, &shared)));
        assert_eq!(host.session_count(), 3);

        let outputs = host.window_closed(7);
        for client in [1u64, 2] {
            assert!(
                outputs.iter().any(|output| matches!(
                    output,
                    HostOutput::Control {
                        client: output_client,
                        message: ControlMessage::WindowClosed(closed),
                    } if *output_client == client && *closed == 7
                )),
                "client {client} was not told the window closed"
            );
        }

        assert_eq!(host.session_count(), 1);
        assert!(host.session(1, 7).is_none());
        assert!(host.session(2, 7).is_none());
        assert!(host.session(1, 8).is_some(), "the other window survived");
        assert!(host.window(7).is_none());
        assert!(host.window(8).is_some());
        assert_eq!(host.subscribed_windows(1), vec![8]);
        assert!(host.subscribed_windows(2).is_empty());
        assert_eq!(active.get(), 1, "the dropped encoders were released");

        // A close is not an event to repeat: the second one changes nothing.
        assert!(host.window_closed(7).is_empty());
        assert_eq!(host.session_count(), 1);
    }

    #[test]
    fn an_encoder_budget_error_refuses_only_the_new_client() {
        let (factory, log, active) = mock(1);
        let mut host = HostSession::new(factory);
        host.window_opened(window(7));
        let shared = profile(1, 4_000);

        host.handle(control(1, hello(&shared)));
        host.handle(control(1, subscribe(7, &shared)));
        let a_before = host.session(1, 7).expect("client A's session");

        host.handle(control(2, hello(&shared)));
        let outputs = host.handle(control(2, subscribe(7, &shared)));
        let error = outputs.iter().find_map(|output| match output {
            HostOutput::Control {
                client: 2,
                message: ControlMessage::Error { code, message },
            } => Some((*code, message.clone())),
            _ => None,
        });
        let expected = HostError::EncoderBudgetExhausted {
            active: 1,
            limit: 1,
        };
        assert_eq!(
            error.as_ref().map(|(code, _)| *code),
            Some(expected.code()),
            "the refusal is typed"
        );
        assert!(
            error.expect("a refusal").1.contains("1 of 1"),
            "the refusal names the cap"
        );

        assert!(host.session(2, 7).is_none(), "B got no session");
        assert_eq!(host.session_count(), 1);
        assert_eq!(host.session(1, 7), Some(a_before));
        assert_eq!(active.get(), 1, "only A holds an encoder");
        assert_eq!(
            log.borrow().create_codecs,
            vec![1],
            "the factory was asked once, not for a second encoder"
        );
    }

    #[test]
    fn a_profile_change_is_refused_without_touching_the_session() {
        let (factory, log, _active) = mock(4);
        let mut host = HostSession::new(factory);
        host.window_opened(window(7));
        let original = profile(1, 4_000);
        host.handle(control(1, hello(&original)));
        host.handle(control(1, subscribe(7, &original)));
        let before = host.session(1, 7).expect("a session");

        let mut changed = original.clone();
        changed.width = 1_280;
        let outputs = host.handle(control(1, subscribe(7, &changed)));
        let code = outputs.iter().find_map(|output| match output {
            HostOutput::Control {
                client: 1,
                message: ControlMessage::Error { code, .. },
            } => Some(*code),
            _ => None,
        });
        assert_eq!(code, Some(HostError::ProfileLocked.code()));
        assert_eq!(host.session(1, 7), Some(before));
        assert_eq!(log.borrow().create_codecs, vec![1]);
    }

    #[test]
    fn a_frame_is_encoded_once_for_each_session_on_its_window() {
        let (factory, log, _active) = mock(4);
        let mut host = HostSession::new(factory);
        host.window_opened(window(7));
        host.window_opened(window(8));
        let shared = profile(1, 4_000);

        for client in [1u64, 2] {
            host.handle(control(client, hello(&shared)));
            host.handle(control(client, subscribe(7, &shared)));
        }
        host.handle(control(2, subscribe(8, &shared)));

        let outputs = host.handle(HostInput::Frame(frame(7, 1)));
        assert_eq!(
            outputs
                .iter()
                .filter(|output| matches!(output, HostOutput::Video { .. }))
                .count(),
            2
        );
        assert_eq!(log.borrow().encoded_frames, 2);

        let outputs = host.handle(HostInput::Frame(frame(8, 1)));
        assert_eq!(
            outputs
                .iter()
                .filter(|output| matches!(output, HostOutput::Video { .. }))
                .count(),
            1
        );
        assert_eq!(log.borrow().encoded_frames, 3);
    }

    #[test]
    fn a_subscription_to_a_missing_window_is_refused() {
        let (factory, log, _active) = mock(4);
        let mut host = HostSession::new(factory);
        let profile = profile(1, 4_000);
        host.handle(control(1, hello(&profile)));
        let outputs = host.handle(control(1, subscribe(7, &profile)));
        let code = outputs.iter().find_map(|output| match output {
            HostOutput::Control {
                client: 1,
                message: ControlMessage::Error { code, .. },
            } => Some(*code),
            _ => None,
        });
        assert_eq!(code, Some(HostError::UnknownWindow.code()));
        assert_eq!(host.session_count(), 0);
        assert!(log.borrow().create_codecs.is_empty());
    }

    #[test]
    fn a_zero_window_is_not_catalogued() {
        let (factory, _log, _active) = mock(4);
        let mut host = HostSession::new(factory);
        assert!(host.window_opened(window(0)).is_empty());
        assert_eq!(host.window_count(), 0);
    }

    #[test]
    fn an_audio_layout_is_part_of_the_profile_key() {
        let (factory, log, _active) = mock(4);
        let mut host = HostSession::new(factory);
        host.window_opened(window(7));
        host.window_opened(window(8));
        let original = profile(1, 4_000);
        host.handle(control(1, hello(&original)));
        host.handle(control(1, subscribe(7, &original)));

        let mut changed = original.clone();
        changed.audio_layouts = AUDIO_LAYOUT_SURROUND_51;
        let outputs = host.handle(control(1, subscribe(8, &changed)));
        let code = outputs.iter().find_map(|output| match output {
            HostOutput::Control {
                client: 1,
                message: ControlMessage::Error { code, .. },
            } => Some(*code),
            _ => None,
        });
        assert_eq!(code, Some(HostError::ProfileLocked.code()));
        assert_eq!(host.session_count(), 1);
        assert_eq!(log.borrow().create_codecs, vec![1]);
    }

    #[test]
    fn a_report_is_recorded_only_against_the_stream_it_names() {
        let (factory, _log, _active) = mock(4);
        let mut host = HostSession::new(factory);
        host.window_opened(window(7));
        let shared = profile(1, 4_000);
        host.handle(control(1, hello(&shared)));
        host.handle(control(1, subscribe(7, &shared)));
        let stream = host.session(1, 7).expect("a session").stream_id;

        let initial = sample(stream, 60);
        let outputs = host.handle(HostInput::Report {
            client: 1,
            report: ReceiverReport {
                sample_seq: 1,
                samples: vec![initial],
            },
        });
        assert!(outputs.is_empty());
        assert_eq!(host.latest_sample(1, 7), Some(initial));
        assert_eq!(host.latest_sample_seq(1, 7), Some(1));

        // Client 2 names client 1's real stream. The owner match is what
        // matters, so the sample must not move to client 1 and client 2 must
        // not acquire one.
        let foreign = sample(stream, 2);
        host.handle(HostInput::Report {
            client: 2,
            report: ReceiverReport {
                sample_seq: 2,
                samples: vec![foreign],
            },
        });
        assert_eq!(host.latest_sample(2, 7), None);
        assert_eq!(host.latest_sample(1, 7), Some(initial));
        assert_eq!(host.latest_sample_seq(1, 7), Some(1));
    }

    #[test]
    fn a_stale_receiver_report_is_ignored() {
        let (factory, _log, _active) = mock(4);
        let mut host = HostSession::new(factory);
        host.window_opened(window(7));
        let shared = profile(1, 4_000);
        host.handle(control(1, hello(&shared)));
        host.handle(control(1, subscribe(7, &shared)));
        let stream = host.session(1, 7).expect("a session").stream_id;

        let newer = sample(stream, 60);
        host.handle(HostInput::Report {
            client: 1,
            report: ReceiverReport {
                sample_seq: 2,
                samples: vec![newer],
            },
        });
        assert_eq!(host.latest_sample(1, 7), Some(newer));
        assert_eq!(host.latest_sample_seq(1, 7), Some(2));

        let older = sample(stream, 30);
        host.handle(HostInput::Report {
            client: 1,
            report: ReceiverReport {
                sample_seq: 1,
                samples: vec![older],
            },
        });
        assert_eq!(
            host.latest_sample(1, 7),
            Some(newer),
            "an older report must not overwrite a newer one"
        );
        assert_eq!(host.latest_sample_seq(1, 7), Some(2));
    }

    #[test]
    fn a_client_without_a_report_stays_unprotected() {
        let (factory, _log, _active) = mock(4);
        let mut host = HostSession::new(factory);
        host.window_opened(window(7));
        let shared = profile(1, 4_000);
        host.handle(control(1, hello(&shared)));
        host.handle(control(1, subscribe(7, &shared)));

        let outputs = host.handle(HostInput::Frame(frame(7, 1)));
        let datagrams = video_datagrams(&outputs, 1);
        assert!(!datagrams.is_empty(), "the session still sends its frame");
        for datagram in &datagrams {
            let decoded = decode_media_datagram(datagram).expect("a media datagram");
            assert_eq!(
                decoded.header.ext_len, 0,
                "no report means no FEC extension to describe"
            );
            assert_eq!(
                decoded.header.flags & (FLAG_FEC_DATA | FLAG_FEC_REPAIR),
                0,
                "no report means no FEC role bit"
            );
        }
        assert_eq!(repair_count(&datagrams), 0);
    }

    #[test]
    fn a_clean_report_keeps_the_plan_2a_packets_byte_for_byte() {
        let (factory, _log, _active) = mock(4);
        let mut host = HostSession::new(factory);
        host.window_opened(window(7));
        let shared = profile(1, 4_000);
        host.handle(control(1, hello(&shared)));
        host.handle(control(1, subscribe(7, &shared)));
        let stream = host.session(1, 7).expect("a session").stream_id;

        // Zero loss and zero burst: measured, and yet nothing is wrong.
        host.handle(HostInput::Report {
            client: 1,
            report: ReceiverReport {
                sample_seq: 1,
                samples: vec![measured(stream, 0, 100, 0)],
            },
        });

        let captured = frame(7, 3);
        let outputs = host.handle(HostInput::Frame(captured.clone()));
        let datagrams = video_datagrams(&outputs, 1);

        let expected = packetise_fixed(
            stream,
            0,
            captured.sent_us,
            &EncodedFrame {
                data: vec![vec![0xA1, 0xA2]],
                keyframe: false,
            },
            0,
        )
        .expect("the unprotected packetisation");
        assert_eq!(
            datagrams, expected,
            "a clean report must not change one byte of an unprotected frame"
        );
        assert_eq!(repair_count(&datagrams), 0);
    }

    #[test]
    fn two_clients_on_one_window_get_different_repair_counts() {
        let (factory, _log, _active) = mock(4);
        let mut host = HostSession::new(factory);
        host.window_opened(window(7));
        let shared = profile(1, 4_000);
        for client in [1u64, 2] {
            host.handle(control(client, hello(&shared)));
            host.handle(control(client, subscribe(7, &shared)));
        }
        let lossy_stream = host.session(1, 7).expect("client 1").stream_id;
        let clean_stream = host.session(2, 7).expect("client 2").stream_id;

        host.handle(HostInput::Report {
            client: 1,
            report: ReceiverReport {
                sample_seq: 1,
                samples: vec![measured(lossy_stream, 20, 80, 3)],
            },
        });
        host.handle(HostInput::Report {
            client: 2,
            report: ReceiverReport {
                sample_seq: 1,
                samples: vec![measured(clean_stream, 0, 100, 0)],
            },
        });

        let mut lossy_repairs = 0;
        let mut clean_repairs = 0;
        for capture_seq in 10..40 {
            let outputs = host.handle(HostInput::Frame(frame(7, capture_seq)));
            lossy_repairs += repair_count(&video_datagrams(&outputs, 1));
            clean_repairs += repair_count(&video_datagrams(&outputs, 2));
        }

        assert!(
            lossy_repairs > 0,
            "20% loss and a burst of three must produce repair packets"
        );
        assert_eq!(
            clean_repairs, 0,
            "a clean client watching the same window stays unprotected"
        );

        // The 25% window budget is a byte cap, not a packet cap.
        let lossy_id = host.session_id_for(1, 7).expect("client 1 has a session");
        let lossy = host.sessions.get(&lossy_id).expect("the session");
        assert!(lossy.window_repair_bytes > 0);
        assert!(
            lossy.window_repair_bytes <= lossy.window_payload_bytes / 4,
            "repair bytes {} exceed 25% of {} payload bytes",
            lossy.window_repair_bytes,
            lossy.window_payload_bytes
        );
        assert!(
            lossy.sent_packets > lossy.window_payload_bytes / 2,
            "the sent counter includes data and repair datagrams"
        );
    }

    #[test]
    fn replaying_a_report_does_not_reset_the_repair_window() {
        let (factory, _log, _active) = mock(4);
        let mut host = HostSession::new(factory);
        host.window_opened(window(7));
        let shared = profile(1, 4_000);
        host.handle(control(1, hello(&shared)));
        host.handle(control(1, subscribe(7, &shared)));
        let stream = host.session(1, 7).expect("a session").stream_id;

        let lossy = measured(stream, 20, 80, 3);
        let report = |sample_seq, sample| ReceiverReport {
            sample_seq,
            samples: vec![sample],
        };
        host.handle(HostInput::Report {
            client: 1,
            report: report(2, lossy),
        });
        for capture_seq in 10..22 {
            host.handle(HostInput::Frame(frame(7, capture_seq)));
        }

        let id = host.session_id_for(1, 7).expect("a session");
        let before = {
            let session = host.sessions.get(&id).expect("the session");
            (
                session.window_payload_bytes,
                session.window_repair_bytes,
                session.sent_packets,
            )
        };
        assert_eq!(host.latest_sample_seq(1, 7), Some(2));

        // A replay of the same counter and an older counter are both stale.
        host.handle(HostInput::Report {
            client: 1,
            report: report(2, lossy),
        });
        host.handle(HostInput::Report {
            client: 1,
            report: report(1, measured(stream, 50, 50, 8)),
        });
        let after = {
            let session = host.sessions.get(&id).expect("the session");
            (
                session.window_payload_bytes,
                session.window_repair_bytes,
                session.sent_packets,
            )
        };
        assert_eq!(
            before, after,
            "a replayed report must not hand the window budget out twice"
        );
        assert_eq!(host.latest_sample_seq(1, 7), Some(2));
        assert_eq!(
            host.latest_sample(1, 7),
            Some(lossy),
            "an older sample must not replace the accepted one"
        );

        // A genuinely newer report starts a new window.
        host.handle(HostInput::Report {
            client: 1,
            report: report(3, measured(stream, 0, 200, 0)),
        });
        let session = host.sessions.get(&id).expect("the session");
        assert_eq!(session.window_payload_bytes, 0);
        assert_eq!(session.window_repair_bytes, 0);
        assert_eq!(host.latest_sample_seq(1, 7), Some(3));
    }

    /// A whole group or frame can vanish without announcing a packet, so the
    /// loss ratio and burst stay zero. The unrecoverable delta is the measured
    /// evidence, and it must raise the plan with no clock involved.
    #[test]
    fn an_unrecoverable_frame_delta_raises_repairs_without_a_timer() {
        let (factory, _log, _active) = mock(4);
        let mut host = HostSession::new(factory);
        host.window_opened(window(7));
        let shared = profile(1, 4_000);
        host.handle(control(1, hello(&shared)));
        host.handle(control(1, subscribe(7, &shared)));
        let stream = host.session(1, 7).expect("a session").stream_id;
        let report = |sample_seq, sample| ReceiverReport {
            sample_seq,
            samples: vec![sample],
        };

        // The first report is only the baseline.
        host.handle(HostInput::Report {
            client: 1,
            report: report(1, measured(stream, 0, 100, 0)),
        });
        let abandoned = StreamSample {
            unrecoverable_frames: 2,
            ..measured(stream, 0, 100, 0)
        };
        host.handle(HostInput::Report {
            client: 1,
            report: report(2, abandoned),
        });

        let id = host.session_id_for(1, 7).expect("a session");
        let frame = EncodedFrame {
            data: vec![vec![0x11; 100]; 10],
            keyframe: false,
        };
        let plan = host
            .sessions
            .get_mut(&id)
            .expect("the session")
            .repair_plan(&frame);
        match plan {
            RepairPlan::Measured {
                loss_ppm,
                burst,
                byte_budget,
            } => {
                assert_eq!(
                    loss_ppm, FRACTIONAL_CAP_PPM,
                    "a wiped group must assume at least the fractional cap"
                );
                assert_eq!(burst, 1, "and at least a one-packet burst");
                assert!(byte_budget > 0, "the window still has repair bytes");
            }
            other => panic!("expected a measured plan, got {other:?}"),
        }

        // A replay of the same sample must not add the same delta again.
        host.handle(HostInput::Report {
            client: 1,
            report: report(2, abandoned),
        });
        assert_eq!(
            host.sessions
                .get(&id)
                .expect("the session")
                .unrecoverable_delta,
            2,
            "a replayed report is stale: its cumulative count is not re-deltad"
        );
    }

    /// The unrecoverable floor lasts exactly one report interval. A later
    /// sample with the same cumulative count and no new loss plans no parity.
    #[test]
    fn a_clean_unrecoverable_interval_returns_to_no_repair() {
        let (factory, _log, _active) = mock(4);
        let mut host = HostSession::new(factory);
        host.window_opened(window(7));
        let shared = profile(1, 4_000);
        host.handle(control(1, hello(&shared)));
        host.handle(control(1, subscribe(7, &shared)));
        let stream = host.session(1, 7).expect("a session").stream_id;
        let report = |sample_seq, sample| ReceiverReport {
            sample_seq,
            samples: vec![sample],
        };

        host.handle(HostInput::Report {
            client: 1,
            report: report(1, measured(stream, 0, 100, 0)),
        });
        let abandoned = StreamSample {
            unrecoverable_frames: 2,
            ..measured(stream, 0, 100, 0)
        };
        host.handle(HostInput::Report {
            client: 1,
            report: report(2, abandoned),
        });

        let id = host.session_id_for(1, 7).expect("a session");
        let frame = EncodedFrame {
            data: vec![vec![0x11; 100]; 10],
            keyframe: false,
        };
        assert!(matches!(
            host.sessions
                .get_mut(&id)
                .expect("the session")
                .repair_plan(&frame),
            RepairPlan::Measured { .. }
        ));

        // Same cumulative unrecoverable count, no new lost packets: clean.
        host.handle(HostInput::Report {
            client: 1,
            report: report(3, measured(stream, 0, 200, 0)),
        });
        {
            let session = host.sessions.get_mut(&id).expect("the session");
            assert_eq!(session.unrecoverable_delta, 0);
            assert_eq!(session.repair_plan(&frame), RepairPlan::Fixed(0));
        }

        // A stale replay after the clean interval cannot re-arm the floor.
        host.handle(HostInput::Report {
            client: 1,
            report: report(2, abandoned),
        });
        assert_eq!(
            host.sessions
                .get(&id)
                .expect("the session")
                .unrecoverable_delta,
            0
        );
    }

    #[test]
    fn measured_loss_is_the_interval_ratio_rounded_up() {
        assert_eq!(
            measured_loss(0, 0, 0),
            (0, 0),
            "nothing measured is no loss and no burst"
        );
        assert_eq!(measured_loss(0, 100, 0), (0, 0), "a clean interval");

        assert_eq!(measured_loss(1, 99, 0), (10_000, 0), "one in one hundred");

        assert_eq!(
            measured_loss(2, 0, 0),
            (1_000_000, 0),
            "lost alone is 100%, never more"
        );

        assert_eq!(
            measured_loss(1, 1_000_000, 5),
            (1, 5),
            "a tiny measured loss rounds up so it is still visible"
        );
    }

    #[test]
    fn a_report_without_new_loss_drops_back_to_no_repair() {
        let (factory, _log, _active) = mock(4);
        let mut host = HostSession::new(factory);
        host.window_opened(window(7));
        let shared = profile(1, 4_000);
        host.handle(control(1, hello(&shared)));
        host.handle(control(1, subscribe(7, &shared)));
        let stream = host.session(1, 7).expect("a session").stream_id;
        let report = |sample_seq, sample| ReceiverReport {
            sample_seq,
            samples: vec![sample],
        };

        // The first report only establishes the baseline; there is no previous
        // interval to measure.
        host.handle(HostInput::Report {
            client: 1,
            report: report(1, measured(stream, 0, 100, 0)),
        });
        // The next report measures a lossy interval: 20 lost, 160 received.
        host.handle(HostInput::Report {
            client: 1,
            report: report(2, measured(stream, 20, 260, 0)),
        });
        let id = host.session_id_for(1, 7).expect("a session");
        {
            let session = host.sessions.get(&id).expect("the session");
            assert_eq!(session.loss_delta, (20, 160), "only the interval counts");
        }

        let mut lossy_repairs = 0;
        for capture_seq in 10..50 {
            let outputs = host.handle(HostInput::Frame(frame(7, capture_seq)));
            lossy_repairs += repair_count(&video_datagrams(&outputs, 1));
        }
        assert!(lossy_repairs > 0, "interval loss must produce repairs");

        // The next report adds received packets but no lost ones. The lifetime
        // counters still show 20 lost packets; the interval delta is zero, so
        // the session drops back to unprotected frames.
        host.handle(HostInput::Report {
            client: 1,
            report: report(3, measured(stream, 20, 360, 0)),
        });
        {
            let session = host.sessions.get(&id).expect("the session");
            assert_eq!(session.loss_delta, (0, 100), "no new loss in this interval");
            assert_eq!(
                session.window_payload_bytes, 0,
                "a new report opens a new byte window"
            );
        }

        // Emit enough frames that the fresh window's 25% byte budget could
        // afford repairs: under cumulative loss this would protect them.
        let mut quiet_repairs = 0;
        for capture_seq in 50..90 {
            let outputs = host.handle(HostInput::Frame(frame(7, capture_seq)));
            let datagrams = video_datagrams(&outputs, 1);
            quiet_repairs += repair_count(&datagrams);
            for datagram in &datagrams {
                let decoded = decode_media_datagram(datagram).expect("a media datagram");
                assert_eq!(decoded.header.ext_len, 0);
                assert_eq!(decoded.header.flags & (FLAG_FEC_DATA | FLAG_FEC_REPAIR), 0);
            }
        }
        assert_eq!(
            quiet_repairs, 0,
            "zero new loss and zero burst must stop repairs even after earlier loss"
        );
    }

    #[test]
    fn a_measured_plan_spends_the_budget_and_keeps_the_cap() {
        let frame = EncodedFrame {
            data: vec![vec![0x11; 100]; 10],
            keyframe: false,
        };
        // Each shard is 100 payload + 4 prefix = 104 bytes.
        let plan = RepairPlan::Measured {
            loss_ppm: 100_000,
            burst: 0,
            byte_budget: u64::MAX,
        };
        let packetised = packetise(1, 2, 3, &frame, plan).expect("packetises");
        assert_eq!(packetised.datagrams.len(), 11, "ten data and one repair");
        assert_eq!(packetised.repair_bytes, 104);

        // 25% of ten packets asks for three repairs; two shards of budget cap it.
        let plan = RepairPlan::Measured {
            loss_ppm: 250_000,
            burst: 0,
            byte_budget: 2 * 104,
        };
        let packetised = packetise(1, 2, 3, &frame, plan).expect("packetises");
        assert_eq!(packetised.datagrams.len(), 12);
        assert_eq!(packetised.repair_bytes, 2 * 104);
        assert_eq!(fec_params_of(&packetised.datagrams[11]).repair_packets, 2);

        // A budget that cannot buy one whole shard protects nothing, and the
        // frame is byte-for-byte the unprotected shape.
        let plan = RepairPlan::Measured {
            loss_ppm: 250_000,
            burst: 0,
            byte_budget: 103,
        };
        let packetised = packetise(1, 2, 3, &frame, plan).expect("packetises");
        let unprotected = packetise_fixed(1, 2, 3, &frame, 0).expect("unprotected");
        assert_eq!(packetised.datagrams, unprotected);
        assert_eq!(packetised.repair_bytes, 0);
    }

    #[test]
    fn a_measured_plan_sizes_repair_per_group() {
        let frame = EncodedFrame {
            data: (0..225).map(|index| vec![index as u8; 3]).collect(),
            keyframe: true,
        };
        let plan = RepairPlan::Measured {
            loss_ppm: 100_000,
            burst: 0,
            byte_budget: u64::MAX,
        };
        let packetised = packetise(4, 5, 6, &frame, plan).expect("packetises");

        let mut repairs = BTreeMap::new();
        for datagram in &packetised.datagrams {
            let params = fec_params_of(datagram);
            repairs.insert(
                params.group_index,
                (params.data_packets, params.repair_packets),
            );
        }
        assert_eq!(
            repairs.get(&0),
            Some(&(224, 23)),
            "10% of 224 packets rounds up to 23 repairs"
        );
        assert_eq!(
            repairs.get(&1),
            Some(&(1, 1)),
            "the one-packet group still gets its minimum repair"
        );
        assert_eq!(packetised.datagrams.len(), 225 + 23 + 1);
    }

    #[test]
    fn the_descriptor_ceiling_bounds_a_measured_group() {
        let frame = EncodedFrame {
            data: vec![vec![0u8; 4]; 224],
            keyframe: false,
        };
        let plan = RepairPlan::Measured {
            loss_ppm: 1_000_000,
            burst: 0,
            byte_budget: u64::MAX,
        };
        let packetised = packetise(6, 9, 10, &frame, plan).expect("packetises");
        assert_eq!(
            packetised.datagrams.len(),
            224 + 32,
            "every packet lost still asks for at most the descriptor's 32 repairs"
        );
        assert_eq!(fec_params_of(&packetised.datagrams[255]).repair_packets, 32);
    }

    #[test]
    fn each_encoded_frame_gets_a_monotonic_frame_seq() {
        let (mut factory, _log, _active) = mock(4);
        factory.frames_per_encode = 2;
        let mut host = HostSession::new(factory);
        host.window_opened(window(7));
        let shared = profile(1, 4_000);
        host.handle(control(1, hello(&shared)));
        host.handle(control(1, subscribe(7, &shared)));

        let mut sequences = Vec::new();
        for capture_seq in [10, 11] {
            let outputs = host.handle(HostInput::Frame(frame(7, capture_seq)));
            sequences.extend(outputs.iter().filter_map(|output| {
                match output {
                    HostOutput::Video { datagram, .. } => Some(
                        decode_media_header(datagram)
                            .expect("a media datagram")
                            .0
                            .frame_seq,
                    ),
                    _ => None,
                }
            }));
        }
        assert_eq!(
            sequences,
            vec![0, 1, 2, 3],
            "each encoded frame takes the session's next sequence, across captures"
        );
    }

    #[test]
    fn a_failed_encode_replaces_the_encoder_and_keeps_the_session() {
        let (factory, log, active) = mock(4);
        factory.encode_failures.set(1);
        let mut host = HostSession::new(factory);
        host.window_opened(window(7));
        let shared = profile(1, 4_000);
        host.handle(control(1, hello(&shared)));
        host.handle(control(1, subscribe(7, &shared)));
        let before = host.session(1, 7).expect("a session");
        assert_eq!(
            log.borrow().keyframe_requests,
            vec![1],
            "the initial session asked for a keyframe"
        );
        log.borrow_mut().keyframe_requests.clear();

        let outputs = host.handle(HostInput::Frame(frame(7, 1)));
        assert!(
            error_codes(&outputs, 1).is_empty(),
            "the replacement recovered the frame"
        );
        assert_eq!(
            log.borrow().keyframe_requests,
            vec![1],
            "the recovered encoder was asked for a keyframe too"
        );
        assert_eq!(
            outputs
                .iter()
                .filter(|output| matches!(output, HostOutput::Video { .. }))
                .count(),
            1
        );
        assert_eq!(log.borrow().create_codecs, vec![1, 1]);
        assert_eq!(log.borrow().encoded_frames, 1);
        assert_eq!(host.session_count(), 1);
        assert_eq!(
            host.session(1, 7).expect("a session").session_id,
            before.session_id
        );
        assert_eq!(active.get(), 1);
    }

    #[test]
    fn a_failed_encode_with_no_replacement_retires_the_session() {
        let (factory, log, active) = mock(4);
        factory.encode_failures.set(1);
        let create_failures = factory.create_failures.clone();
        let mut host = HostSession::new(factory);
        host.window_opened(window(7));
        let shared = profile(1, 4_000);
        host.handle(control(1, hello(&shared)));
        host.handle(control(1, subscribe(7, &shared)));
        create_failures.set(1);

        let outputs = host.handle(HostInput::Frame(frame(7, 1)));
        assert_eq!(error_codes(&outputs, 1), vec![errors::ENCODE_FAILED]);
        assert_eq!(host.session_count(), 0);
        assert!(host.subscribed_windows(1).is_empty());
        assert_eq!(active.get(), 0);
        assert_eq!(log.borrow().create_attempts, 2);

        assert!(
            host.handle(HostInput::Frame(frame(7, 2))).is_empty(),
            "a retired session does not emit an error every frame"
        );
    }

    #[test]
    fn a_failed_encoder_is_recreated_once_then_retired() {
        let (factory, log, active) = mock(4);
        factory.encode_failures.set(2);
        let mut host = HostSession::new(factory);
        host.window_opened(window(7));
        let shared = profile(1, 4_000);
        host.handle(control(1, hello(&shared)));
        host.handle(control(1, subscribe(7, &shared)));

        let outputs = host.handle(HostInput::Frame(frame(7, 1)));
        assert_eq!(
            error_codes(&outputs, 1),
            vec![errors::ENCODE_FAILED],
            "one error, not one per frame"
        );
        assert_eq!(
            log.borrow().create_codecs,
            vec![1, 1],
            "one initial encoder and exactly one replacement"
        );
        assert_eq!(log.borrow().create_attempts, 2);
        assert_eq!(host.session_count(), 0);
        assert_eq!(active.get(), 0);
        assert!(
            host.handle(HostInput::Frame(frame(7, 2))).is_empty(),
            "a retired session emits nothing on later frames"
        );
    }

    #[test]
    fn a_failed_bitrate_change_replaces_the_encoder_and_applies_the_target() {
        let (factory, log, _active) = mock(4);
        factory.bitrate_failures.set(1);
        let mut host = HostSession::new(factory);
        host.window_opened(window(7));
        let shared = profile(1, 4_000);
        host.handle(control(1, hello(&shared)));
        host.handle(control(1, subscribe(7, &shared)));
        let before = host.session(1, 7).expect("a session");

        let outputs = host.handle(control(1, bitrate(7, 2_500)));
        assert!(outputs.is_empty());
        let after = host.session(1, 7).expect("a session");
        assert_eq!(after.session_id, before.session_id);
        assert_eq!(after.bitrate_kbps, 2_500);
        assert_eq!(log.borrow().create_codecs, vec![1, 1]);
        assert_eq!(log.borrow().bitrates, vec![2_500]);
    }

    #[test]
    fn a_hello_with_the_wrong_wire_version_is_refused() {
        let (factory, log, _active) = mock(4);
        let mut host = HostSession::new(factory);
        host.window_opened(window(7));
        let shared = profile(1, 4_000);

        let outputs = host.handle(control(
            1,
            ControlMessage::Hello {
                version: WIRE_VERSION + 1,
                features: 0,
                profile: shared.clone(),
            },
        ));
        assert_eq!(
            error_codes(&outputs, 1),
            vec![errors::UNSUPPORTED_WIRE_VERSION]
        );
        assert_eq!(host.session_count(), 0);
        assert!(log.borrow().create_codecs.is_empty());

        // The refused handshake did not accept the client, so a subscription
        // is still gated on the handshake.
        let outputs = host.handle(control(1, subscribe(7, &shared)));
        assert_eq!(error_codes(&outputs, 1), vec![errors::HANDSHAKE_REQUIRED]);
        assert_eq!(host.session_count(), 0);

        // An accepted hello unlocks the subscription and tells the client the
        // catalog, which the refused handshake did not.
        let outputs = host.handle(control(1, hello(&shared)));
        assert_eq!(host.session_count(), 0);
        assert!(
            outputs.iter().any(|output| matches!(
                output,
                HostOutput::Control {
                    client: 1,
                    message: ControlMessage::WindowOpened(info),
                } if info.id == 7
            )),
            "the accepted handshake replays the catalog"
        );
        let outputs = host.handle(control(1, subscribe(7, &shared)));
        assert!(assigned_stream(&outputs, 1).is_some());
    }

    #[test]
    fn a_subscription_before_the_handshake_is_refused() {
        let (factory, log, _active) = mock(4);
        let mut host = HostSession::new(factory);
        host.window_opened(window(7));
        let shared = profile(1, 4_000);

        let outputs = host.handle(control(1, subscribe(7, &shared)));
        assert_eq!(
            error_codes(&outputs, 1),
            vec![errors::HANDSHAKE_REQUIRED],
            "the host gates a subscription on an accepted Hello"
        );
        assert_eq!(host.session_count(), 0);
        assert!(log.borrow().create_codecs.is_empty());
        assert!(log.borrow().keyframe_requests.is_empty());

        host.handle(control(1, hello(&shared)));
        let outputs = host.handle(control(1, subscribe(7, &shared)));
        assert!(assigned_stream(&outputs, 1).is_some());
        assert_eq!(host.session_count(), 1);
        assert_eq!(
            log.borrow().keyframe_requests,
            vec![1],
            "the new session asked for a keyframe"
        );
    }

    #[test]
    fn a_keyframe_refusal_at_creation_refuses_the_subscription() {
        let log = Arc::new(Log::new());
        let active = Arc::new(Counter::new(0));
        let factory = MockFactory {
            budget: 4,
            active: active.clone(),
            log: log.clone(),
            frames_per_encode: 1,
            encode_failures: Arc::new(Counter::new(0)),
            bitrate_failures: Arc::new(Counter::new(0)),
            keyframe_failures: Arc::new(Counter::new(1)),
            create_failures: Arc::new(Counter::new(0)),
        };
        let mut host = HostSession::new(factory);
        host.window_opened(window(7));
        let shared = profile(1, 4_000);
        host.handle(control(1, hello(&shared)));

        let outputs = host.handle(control(1, subscribe(7, &shared)));
        assert_eq!(
            error_codes(&outputs, 1),
            vec![errors::ENCODER_REFUSED],
            "a creation-time keyframe refusal is a refused encoder, which the client retires on"
        );
        assert_eq!(host.session_count(), 0);
        assert!(host.session(1, 7).is_none());
        assert!(
            host.subscribed_windows(1).is_empty(),
            "the refused subscription holds no window"
        );
        assert_eq!(active.get(), 0, "the refused encoder was released");
        assert!(log.borrow().keyframe_requests.is_empty());
    }

    #[test]
    fn a_zero_bitrate_target_is_refused_and_leaves_the_target() {
        let (factory, log, _active) = mock(4);
        let mut host = HostSession::new(factory);
        host.window_opened(window(7));
        let shared = profile(1, 4_000);
        host.handle(control(1, hello(&shared)));
        host.handle(control(1, subscribe(7, &shared)));

        let outputs = host.handle(control(1, bitrate(7, 0)));
        assert_eq!(error_codes(&outputs, 1), vec![errors::INVALID_BITRATE]);
        assert_eq!(
            host.session(1, 7).expect("a session").bitrate_kbps,
            4_000,
            "a refused target does not move the session's target"
        );
        assert!(log.borrow().bitrates.is_empty());
        assert_eq!(log.borrow().create_codecs, vec![1]);
    }

    #[test]
    fn a_profile_with_no_codec_depth_size_fps_or_bitrate_is_refused_by_the_host() {
        let cases: [fn(&mut ClientProfile); 6] = [
            |profile| profile.codec_id = 0,
            |profile| profile.bit_depth = 0,
            |profile| profile.width = 0,
            |profile| profile.height = 0,
            |profile| profile.fps = 0,
            |profile| profile.initial_bitrate_kbps = 0,
        ];

        for change in cases {
            let (factory, log, _active) = mock(4);
            let mut host = HostSession::new(factory);
            host.window_opened(window(7));
            let valid = profile(1, 4_000);
            host.handle(control(1, hello(&valid)));

            let mut broken = valid;
            change(&mut broken);
            let outputs = host.handle(control(1, subscribe(7, &broken)));
            assert_eq!(
                error_codes(&outputs, 1),
                vec![errors::INVALID_PROFILE],
                "the host mirrors every wire profile check"
            );
            assert_eq!(host.session_count(), 0);
            assert!(log.borrow().create_codecs.is_empty());
        }
    }

    #[test]
    fn a_keyframe_request_routes_only_to_the_session_it_names() {
        let (factory, log, _active) = mock(4);
        let mut host = HostSession::new(factory);
        host.window_opened(window(7));
        let a_profile = profile(1, 4_000);
        let b_profile = profile(2, 5_000);
        host.handle(control(1, hello(&a_profile)));
        host.handle(control(1, subscribe(7, &a_profile)));
        host.handle(control(2, hello(&b_profile)));
        host.handle(control(2, subscribe(7, &b_profile)));

        let a = host.session(1, 7).expect("A's session");
        let b = host.session(2, 7).expect("B's session");
        assert_eq!(
            log.borrow().keyframe_requests,
            vec![1, 2],
            "both new sessions asked for a keyframe once"
        );
        log.borrow_mut().keyframe_requests.clear();

        let outputs = host.handle(control(
            1,
            ControlMessage::RequestKeyframe {
                window: 7,
                stream: a.stream_id,
            },
        ));
        assert!(outputs.is_empty(), "a successful request needs no reply");
        assert_eq!(
            log.borrow().keyframe_requests,
            vec![1],
            "only A's encoder was asked"
        );
        assert_eq!(host.session(1, 7), Some(a.clone()));
        assert_eq!(host.session(2, 7), Some(b.clone()));

        log.borrow_mut().keyframe_requests.clear();
        host.handle(control(
            2,
            ControlMessage::RequestKeyframe {
                window: 7,
                stream: b.stream_id,
            },
        ));
        assert_eq!(
            log.borrow().keyframe_requests,
            vec![2],
            "B's request reached B's encoder, not A's"
        );

        // A request naming a stream this client does not hold is stale, not an
        // error, and must not touch either session.
        log.borrow_mut().keyframe_requests.clear();
        let outputs = host.handle(control(
            1,
            ControlMessage::RequestKeyframe {
                window: 7,
                stream: b.stream_id,
            },
        ));
        assert!(outputs.is_empty());
        assert!(log.borrow().keyframe_requests.is_empty());
        assert_eq!(host.session_count(), 2);
    }

    #[test]
    fn a_keyframe_request_failure_is_one_typed_error_for_the_requester() {
        let log = Arc::new(Log::new());
        let active = Arc::new(Counter::new(0));
        let keyframe_failures = Arc::new(Counter::new(0));
        let factory = MockFactory {
            budget: 4,
            active: active.clone(),
            log: log.clone(),
            frames_per_encode: 1,
            encode_failures: Arc::new(Counter::new(0)),
            bitrate_failures: Arc::new(Counter::new(0)),
            keyframe_failures: keyframe_failures.clone(),
            create_failures: Arc::new(Counter::new(0)),
        };
        let mut host = HostSession::new(factory);
        host.window_opened(window(7));
        let a_profile = profile(1, 4_000);
        let b_profile = profile(2, 5_000);
        host.handle(control(1, hello(&a_profile)));
        host.handle(control(1, subscribe(7, &a_profile)));
        host.handle(control(2, hello(&b_profile)));
        host.handle(control(2, subscribe(7, &b_profile)));

        let a = host.session(1, 7).expect("A's session");
        let b = host.session(2, 7).expect("B's session");
        assert_eq!(log.borrow().keyframe_requests, vec![1, 2]);
        keyframe_failures.set(1);

        let outputs = host.handle(control(
            1,
            ControlMessage::RequestKeyframe {
                window: 7,
                stream: a.stream_id,
            },
        ));
        assert_eq!(
            error_codes(&outputs, 1),
            vec![errors::ENCODE_FAILED],
            "one typed error for the requester"
        );
        assert_eq!(
            host.session(1, 7),
            Some(a),
            "a failed keyframe request does not retire the session"
        );
        assert_eq!(
            host.session(2, 7),
            Some(b),
            "the other client's session is untouched"
        );
        assert_eq!(
            log.borrow().keyframe_requests,
            vec![1, 2],
            "no encoder was asked a second time after the failure"
        );

        // The next request to the healthy encoder succeeds again.
        let b_stream = host.session(2, 7).expect("B's session").stream_id;
        let outputs = host.handle(control(
            2,
            ControlMessage::RequestKeyframe {
                window: 7,
                stream: b_stream,
            },
        ));
        assert!(outputs.is_empty());
        assert_eq!(log.borrow().keyframe_requests, vec![1, 2, 2]);
    }

    #[test]
    fn a_media_header_carries_the_frames_sent_us() {
        let (factory, _log, _active) = mock(4);
        let mut host = HostSession::new(factory);
        host.window_opened(window(7));
        let shared = profile(1, 4_000);
        host.handle(control(1, hello(&shared)));
        host.handle(control(1, subscribe(7, &shared)));

        let mut captured = frame(7, 1);
        captured.sent_us = 1_700_000_123_456;
        let outputs = host.handle(HostInput::Frame(captured));
        let mut headers = 0;
        for output in outputs {
            if let HostOutput::Video { datagram, .. } = output {
                let (header, _) = decode_media_header(&datagram).expect("a media datagram");
                assert_eq!(
                    header.sent_us, 1_700_000_123_456,
                    "the session copied the caller's timestamp into the header"
                );
                headers += 1;
            }
        }
        assert_eq!(headers, 1);
    }

    #[test]
    fn a_client_leaving_drops_only_its_own_sessions() {
        let (factory, _log, active) = mock(4);
        let mut host = HostSession::new(factory);
        host.window_opened(window(7));
        let shared = profile(1, 4_000);
        host.handle(control(1, hello(&shared)));
        host.handle(control(1, subscribe(7, &shared)));
        host.handle(control(2, hello(&shared)));
        host.handle(control(2, subscribe(7, &shared)));
        assert_eq!(host.session_count(), 2);

        assert!(host.handle(HostInput::ClientGone(1)).is_empty());
        assert_eq!(host.session_count(), 1);
        assert!(host.session(1, 7).is_none());
        assert!(host.session(2, 7).is_some());
        assert_eq!(active.get(), 1);
    }

    /// A descriptor shaped like the one `neshub` builds from `AudioConfig`;
    /// its stream id is a placeholder the session must replace.
    fn audio_descriptor() -> AudioStreamDescriptor {
        AudioStreamDescriptor {
            stream_id: 0,
            codec_id: CODEC_OPUS,
            sample_rate: 48_000,
            channels: 2,
            layout: ChannelLayout::Stereo,
            frame_duration_us: 10_000,
            config: vec![0x01, 0x00, 0x02],
            fec: vec![0x01, 0x0A],
        }
    }

    /// The audio assignment one client received, if any.
    fn audio_assignment(
        outputs: &[HostOutput],
        client: ClientId,
    ) -> Option<(StreamId, AudioStreamDescriptor)> {
        outputs.iter().find_map(|output| match output {
            HostOutput::Control {
                client: addressed,
                message:
                    ControlMessage::StreamAssigned {
                        window,
                        stream,
                        descriptor: StreamDescriptor::Audio(audio),
                    },
            } if *addressed == client && *window == AUDIO_WINDOW => Some((*stream, audio.clone())),
            _ => None,
        })
    }

    #[test]
    fn setting_audio_assigns_the_mix_to_every_stereo_client() {
        let (factory, _log, _active) = mock(4);
        let mut host = HostSession::new(factory);
        host.window_opened(window(7));
        let shared = profile(1, 4_000);
        for client in [1, 2] {
            host.handle(control(client, hello(&shared)));
        }

        let outputs = host.handle(HostInput::SetAudio(audio_descriptor()));

        let stream = host.audio_stream().expect("the mix has a stream");
        assert_ne!(stream, 0);
        for client in [1, 2] {
            let (assigned, descriptor) =
                audio_assignment(&outputs, client).expect("a stereo client is assigned audio");
            assert_eq!(assigned, stream);
            assert_eq!(descriptor.stream_id, stream, "the host owns the stream id");
            assert_eq!(descriptor.codec_id, CODEC_OPUS);
            assert_eq!(descriptor.sample_rate, 48_000);
            assert_eq!(descriptor.channels, 2);
            assert_eq!(descriptor.layout, ChannelLayout::Stereo);
            assert_eq!(descriptor.frame_duration_us, 10_000);
            assert_eq!(descriptor.config, vec![0x01, 0x00, 0x02]);
            assert_eq!(descriptor.fec, vec![0x01, 0x0A]);
        }
        assert_eq!(outputs.len(), 2, "exactly the two stereo clients");
        assert_eq!(
            host.audio_descriptor().map(|audio| audio.stream_id),
            Some(stream)
        );
    }

    #[test]
    fn a_late_handshake_replays_the_audio_assignment_after_the_catalog() {
        let (factory, _log, _active) = mock(4);
        let mut host = HostSession::new(factory);
        host.window_opened(window(7));
        let shared = profile(1, 4_000);
        // The encoder described its mix before any client connected.
        assert!(
            host.handle(HostInput::SetAudio(audio_descriptor()))
                .is_empty(),
            "no client is connected to receive the assignment"
        );

        let outputs = host.handle(control(1, hello(&shared)));
        assert!(
            matches!(
                outputs.first(),
                Some(HostOutput::Control {
                    message: ControlMessage::WindowOpened(_),
                    ..
                })
            ),
            "the handshake still leads with the catalog"
        );
        let (assigned, _) =
            audio_assignment(&outputs, 1).expect("the handshake replays the audio assignment");
        assert_eq!(Some(assigned), host.audio_stream());
        assert_eq!(
            outputs
                .iter()
                .filter(|output| audio_assignment(std::slice::from_ref(output), 1).is_some())
                .count(),
            1,
            "the assignment is replayed once, not per catalog record"
        );

        // Nothing re-sends it: evidence arriving later addresses nobody, and a
        // video subscription answers with exactly its own assignment.
        assert!(
            host.handle(HostInput::Report {
                client: 1,
                report: ReceiverReport {
                    sample_seq: 1,
                    samples: Vec::new(),
                },
            })
            .is_empty()
        );
        let outputs = host.handle(control(1, subscribe(7, &shared)));
        assert_eq!(outputs.len(), 1);
        assert!(
            matches!(
                outputs[0],
                HostOutput::Control {
                    message: ControlMessage::StreamAssigned { window: 7, .. },
                    ..
                }
            ),
            "a subscribe assigns its video stream only"
        );
    }

    #[test]
    fn a_client_without_stereo_gets_no_audio_assignment() {
        let (factory, _log, _active) = mock(4);
        let mut host = HostSession::new(factory);
        host.window_opened(window(7));
        let mut surround = profile(1, 4_000);
        surround.audio_layouts = AUDIO_LAYOUT_SURROUND_51;

        assert!(
            host.handle(HostInput::SetAudio(audio_descriptor()))
                .is_empty(),
            "no client is connected yet"
        );
        let outputs = host.handle(control(1, hello(&surround)));
        assert!(audio_assignment(&outputs, 1).is_none());
        assert_eq!(host.audio_clients(), Vec::<ClientId>::new());

        // A stereo client connected to the same host is assigned it.
        let stereo = profile(1, 4_000);
        host.handle(control(2, hello(&stereo)));
        assert_eq!(host.audio_clients(), vec![2]);
        let outputs = host.handle(HostInput::SetAudio(audio_descriptor()));
        assert!(audio_assignment(&outputs, 1).is_none());
        assert!(audio_assignment(&outputs, 2).is_some());
    }

    #[test]
    fn the_audio_stream_is_nonzero_and_distinct_from_every_video_stream() {
        let (factory, _log, _active) = mock(4);
        let mut host = HostSession::new(factory);
        host.window_opened(window(7));
        let shared = profile(1, 4_000);
        host.handle(control(1, hello(&shared)));
        let video = assigned_stream(&host.handle(control(1, subscribe(7, &shared))), 1)
            .expect("the video subscription is assigned a stream");

        let outputs = host.handle(HostInput::SetAudio(audio_descriptor()));
        let (audio, _) = audio_assignment(&outputs, 1).expect("audio is assigned");
        assert_ne!(audio, 0);
        assert_ne!(video, 0);
        assert_ne!(audio, video, "audio never reuses a video stream id");
        assert_eq!(host.audio_stream(), Some(audio));
    }

    #[test]
    fn audio_creates_no_session_subscription_or_window() {
        let (factory, log, _active) = mock(4);
        let mut host = HostSession::new(factory);
        host.window_opened(window(7));
        let shared = profile(1, 4_000);
        host.handle(control(1, hello(&shared)));
        let windows = host.window_count();
        let created = log.borrow().create_attempts;

        assert!(
            audio_assignment(&host.handle(HostInput::SetAudio(audio_descriptor())), 1).is_some()
        );

        assert_eq!(host.session_count(), 0);
        assert!(host.sessions().is_empty());
        assert!(host.subscribed_windows(1).is_empty());
        assert_eq!(host.window_count(), windows, "the catalog is untouched");
        assert_eq!(log.borrow().create_attempts, created, "no encoder was made");
        assert!(
            host.handle(HostInput::Frame(frame(7, 1))).is_empty(),
            "no session reads a window's frame into audio"
        );
    }

    #[test]
    fn one_datagram_is_addressed_to_every_audio_client_and_no_other() {
        let (factory, _log, _active) = mock(4);
        let mut host = HostSession::new(factory);
        let stereo = profile(1, 4_000);
        let mut surround = profile(1, 4_000);
        surround.audio_layouts = AUDIO_LAYOUT_SURROUND_51;
        host.handle(control(1, hello(&stereo)));
        host.handle(control(2, hello(&stereo)));
        host.handle(control(3, hello(&surround)));

        assert!(
            host.audio_outputs(b"opus").is_empty(),
            "a datagram before the description names no audio route"
        );
        host.handle(HostInput::SetAudio(audio_descriptor()));

        let outputs = host.audio_outputs(b"opus");
        assert_eq!(outputs.len(), 2);
        for (client, output) in [1, 2].into_iter().zip(&outputs) {
            match output {
                HostOutput::Audio {
                    client: addressed,
                    datagram,
                } => {
                    assert_eq!(*addressed, client);
                    assert_eq!(datagram, b"opus", "the datagram bytes are shared");
                }
                other => panic!("expected an audio datagram, got {other:?}"),
            }
        }
    }

    /// Packetise with one fixed repair count for every group.
    ///
    /// The structural packetiser tests decide `R` themselves; the policy is
    /// tested separately through [`RepairPlan::Measured`].
    fn packetise_fixed(
        stream_id: StreamId,
        frame_seq: u32,
        sent_us: u64,
        frame: &EncodedFrame,
        repair: u16,
    ) -> Option<Vec<Vec<u8>>> {
        packetise(
            stream_id,
            frame_seq,
            sent_us,
            frame,
            RepairPlan::Fixed(repair),
        )
        .map(|packetised| packetised.datagrams)
    }

    fn fec_params_of(datagram: &[u8]) -> FecParams {
        let decoded = decode_media_datagram(datagram).expect("a media datagram");
        let tlvs = read_tlvs(decoded.extensions).expect("a TLV list");
        decode_fec_extension(find_tlv(&tlvs, FEC_EXT_TAG).expect("a FEC extension"))
            .expect("a FEC value")
    }

    #[test]
    fn a_zero_repair_frame_keeps_the_plan_2a_packet_shape() {
        let frame = EncodedFrame {
            data: vec![vec![0xA1; 5], vec![0xB2; 7]],
            keyframe: false,
        };
        let datagrams = packetise_fixed(3, 0x0102_0304, 42, &frame, 0).expect("a frame packetises");
        assert_eq!(datagrams.len(), 2);
        for (index, datagram) in datagrams.iter().enumerate() {
            let decoded = decode_media_datagram(datagram).expect("a media datagram");
            assert_eq!(decoded.header.frame_seq, 0x0102_0304);
            assert_eq!(decoded.header.packet_index, index as u16);
            assert_eq!(decoded.header.packet_count, 2);
            assert_eq!(decoded.header.flags, 0, "no keyframe and no FEC flags");
            assert_eq!(decoded.header.ext_len, 0);
            assert!(decoded.extensions.is_empty());
            assert_eq!(decoded.payload, frame.data[index]);
            assert_eq!(datagram.len(), MEDIA_HEADER_LEN + frame.data[index].len());
        }

        // A payload at the unprotected maximum still fills the budget exactly.
        let full = EncodedFrame {
            data: vec![vec![0x5A; MAX_MEDIA_PAYLOAD]],
            keyframe: true,
        };
        let datagrams = packetise_fixed(3, 1, 0, &full, 0).expect("a maximum payload fits");
        assert_eq!(datagrams.len(), 1);
        assert_eq!(datagrams[0].len(), MAX_MEDIA_DATAGRAM_BYTES);
        assert_eq!(
            decode_media_datagram(&datagrams[0])
                .expect("decodes")
                .header
                .flags,
            FLAG_KEYFRAME
        );
    }

    #[test]
    fn a_protected_group_writes_the_extension_and_parity() {
        let data = vec![vec![0x11; 300], vec![0x22; 40], Vec::new()];
        let repairs = encode_repair(&data, 2).expect("parity");
        let frame = EncodedFrame {
            data: data.clone(),
            keyframe: true,
        };
        let datagrams =
            packetise_fixed(9, 77, 99, &frame, 2).expect("a protected frame packetises");
        assert_eq!(datagrams.len(), 5, "three data and two repair packets");

        let mut group_ids = HashSet::new();
        for (index, datagram) in datagrams.iter().enumerate() {
            let decoded = decode_media_datagram(datagram).expect("a media datagram");
            let header = decoded.header;
            assert!(
                header.is_keyframe(),
                "every packet carries the keyframe flag"
            );
            assert_eq!(header.frame_seq, 77);
            assert_eq!(header.packet_index, index as u16, "indexes are group-local");
            assert_eq!(header.packet_count, 5, "K + R");
            assert_eq!(decoded.extensions.len(), FEC_EXT_LEN);

            let params = fec_params_of(datagram);
            assert_eq!(params.scheme_id, FEC_SCHEME_RS);
            assert_eq!(params.data_packets, 3);
            assert_eq!(params.repair_packets, 2);
            assert_eq!(params.group_count, 1);
            assert_eq!(params.group_index, 0);
            group_ids.insert(params.group);

            if index < data.len() {
                assert_eq!(
                    header.flags,
                    FLAG_KEYFRAME | FLAG_FEC_DATA | FLAG_EXTENSION_PRESENT
                );
                assert_eq!(decoded.payload, data[index]);
            } else {
                assert_eq!(
                    header.flags,
                    FLAG_KEYFRAME | FLAG_FEC_REPAIR | FLAG_EXTENSION_PRESENT
                );
                assert_eq!(decoded.payload, repairs[index - data.len()]);
            }
            assert!(datagram.len() <= MAX_MEDIA_DATAGRAM_BYTES);
        }
        assert_eq!(group_ids.len(), 1, "one frame group has one id");
    }

    #[test]
    fn a_frame_over_one_group_is_split_with_group_local_indexes() {
        let data: Vec<Vec<u8>> = (0..225).map(|index| vec![index as u8; 3]).collect();
        let frame = EncodedFrame {
            data: data.clone(),
            keyframe: true,
        };
        let datagrams = packetise_fixed(4, 1234, 56, &frame, 1).expect("a split frame packetises");
        assert_eq!(datagrams.len(), 227, "225 data and one repair per group");

        let mut groups: BTreeMap<u8, Vec<(u16, Vec<u8>)>> = BTreeMap::new();
        let mut group_ids = HashSet::new();
        for datagram in &datagrams {
            let decoded = decode_media_datagram(datagram).expect("a media datagram");
            let params = fec_params_of(datagram);
            assert_eq!(params.group_count, 2, "all groups share the frame's count");
            assert!(decoded.header.is_keyframe());
            assert_eq!(decoded.header.frame_seq, 1234);
            assert_eq!(
                decoded.header.packet_count,
                params.data_packets + params.repair_packets
            );
            group_ids.insert(params.group);
            groups
                .entry(params.group_index)
                .or_default()
                .push((decoded.header.packet_index, decoded.payload.to_vec()));
            match params.group_index {
                0 => assert_eq!(params.data_packets, 224),
                1 => assert_eq!(params.data_packets, 1),
                other => panic!("unexpected group {other}"),
            }
        }
        assert_eq!(groups.keys().copied().collect::<Vec<_>>(), vec![0, 1]);
        assert_eq!(
            group_ids.len(),
            2,
            "each group of the frame has a distinct id"
        );

        // Group-local indexes place every data packet back in frame order.
        for (group_index, packets) in &groups {
            let data_packets = if *group_index == 0 { 224 } else { 1 };
            let mut ordered: Vec<Option<Vec<u8>>> = vec![None; data_packets];
            for (packet_index, payload) in packets {
                if (*packet_index as usize) < data_packets {
                    ordered[*packet_index as usize] = Some(payload.clone());
                } else {
                    assert_eq!(*packet_index as usize, data_packets, "one repair");
                }
            }
            let received: Vec<Vec<u8>> = ordered
                .into_iter()
                .map(|payload| payload.expect("every data packet is present"))
                .collect();
            let start = if *group_index == 0 { 0 } else { 224 };
            assert_eq!(received, data[start..][..data_packets].to_vec());
        }
    }

    #[test]
    fn a_delta_frame_takes_the_same_group_path_without_the_keyframe_bit() {
        let data = vec![vec![0x33; 8], vec![0x44; 9]];
        let repairs = encode_repair(&data, 1).expect("parity");
        for keyframe in [false, true] {
            let frame = EncodedFrame {
                data: data.clone(),
                keyframe,
            };
            let datagrams = packetise_fixed(8, 5, 6, &frame, 1).expect("packetises");
            let base = if keyframe { FLAG_KEYFRAME } else { 0 };
            assert_eq!(datagrams.len(), 3);
            for (index, datagram) in datagrams.iter().enumerate() {
                let decoded = decode_media_datagram(datagram).expect("decodes");
                let role = if index < data.len() {
                    FLAG_FEC_DATA
                } else {
                    FLAG_FEC_REPAIR
                };
                assert_eq!(decoded.header.flags, base | role | FLAG_EXTENSION_PRESENT);
                assert_eq!(decoded.header.packet_count, 3);
                let expected = if index < data.len() {
                    data[index].as_slice()
                } else {
                    repairs[index - data.len()].as_slice()
                };
                assert_eq!(decoded.payload, expected);
            }
        }
    }

    #[test]
    fn protected_packets_respect_the_1106_byte_payload_budget() {
        let frame = EncodedFrame {
            data: vec![vec![0x5A; MAX_MEDIA_PAYLOAD_PROTECTED * 2 + 13]],
            keyframe: true,
        };
        let datagrams = packetise_fixed(5, 1, 1, &frame, 2).expect("packetises");
        let mut data_max = 0;
        let mut repair_max = 0;
        for datagram in &datagrams {
            assert!(
                datagram.len() <= MAX_MEDIA_DATAGRAM_BYTES,
                "{} bytes is over the {MAX_MEDIA_DATAGRAM_BYTES} budget",
                datagram.len()
            );
            let decoded = decode_media_datagram(datagram).expect("decodes");
            if decoded.header.is_repair() {
                repair_max = repair_max.max(decoded.payload.len());
            } else {
                data_max = data_max.max(decoded.payload.len());
                assert!(decoded.payload.len() <= MAX_MEDIA_PAYLOAD_PROTECTED);
            }
        }
        assert_eq!(
            data_max, MAX_MEDIA_PAYLOAD_PROTECTED,
            "a large payload is cut to the protected budget"
        );
        assert_eq!(repair_max, MAX_MEDIA_PAYLOAD_PROTECTED + FEC_PREFIX_LEN);
        assert_eq!(
            MEDIA_HEADER_LEN + FEC_EXT_LEN + repair_max,
            MAX_MEDIA_DATAGRAM_BYTES,
            "the largest repair datagram spends the budget exactly"
        );
    }

    #[test]
    fn a_group_may_fill_the_256_shard_field_but_not_exceed_it() {
        let frame = EncodedFrame {
            data: vec![vec![0x7; 4]; 224],
            keyframe: false,
        };
        let datagrams =
            packetise_fixed(6, 9, 10, &frame, 32).expect("224 + 32 is the field maximum");
        assert_eq!(datagrams.len(), 256);
        assert_eq!(
            decode_media_datagram(&datagrams[255])
                .expect("decodes")
                .header
                .packet_index,
            255
        );
        assert!(
            packetise_fixed(6, 9, 10, &frame, 33).is_none(),
            "224 + 33 shards is not addressable"
        );
        assert!(packetise_fixed(6, 9, 10, &frame, u16::MAX).is_none());
    }

    #[test]
    fn a_frame_that_needs_more_than_255_groups_is_refused() {
        let frame = EncodedFrame {
            data: vec![vec![0u8]; 224 * 255 + 1],
            keyframe: true,
        };
        assert!(
            packetise_fixed(7, 1, 2, &frame, 1).is_none(),
            "256 groups do not fit the group-count byte"
        );
    }

    #[test]
    fn an_empty_frame_is_refused() {
        let frame = EncodedFrame {
            data: Vec::new(),
            keyframe: false,
        };
        assert!(packetise_fixed(1, 1, 1, &frame, 0).is_none());
        assert!(packetise_fixed(1, 1, 1, &frame, 1).is_none());
    }

    /// Worker-backed dispatch and results.
    ///
    /// These use a stub worker whose completions the test decides when to
    /// produce, so "queued", "replaced" and "released" are observed
    /// deterministically instead of raced against a thread.
    mod async_encode {
        use super::*;
        use crate::worker::{EncodeWorkerFactory, EncodeWorkerHandle, WorkerResult, WorkerSubmit};
        use std::collections::VecDeque;
        use std::sync::Mutex;

        const CLIENT: ClientId = 1;

        /// An encoder that fails on the windows the test names.
        struct WindowFactory {
            log: Arc<Log>,
            fail_windows: Vec<WindowId>,
        }

        impl WindowFactory {
            fn new(fail_windows: Vec<WindowId>) -> (Self, Arc<Log>) {
                let log = Arc::new(Log::new());
                (
                    Self {
                        log: Arc::clone(&log),
                        fail_windows,
                    },
                    log,
                )
            }
        }

        struct WindowEncoder {
            log: Arc<Log>,
            fail: bool,
            codec_id: u16,
        }

        impl FrameEncoder for WindowEncoder {
            fn encode(&mut self, frame: &CapturedFrame) -> Result<Vec<EncodedFrame>, EncodeError> {
                if self.fail {
                    return Err(EncodeError::Failed {
                        reason: format!("window {} cannot encode", frame.window),
                    });
                }
                self.log.borrow_mut().encoded_frames += 1;
                Ok(vec![EncodedFrame {
                    data: vec![vec![0xA1, 0xA2]],
                    keyframe: frame.seq == 1,
                }])
            }

            fn set_bitrate_kbps(&mut self, kbps: u32) -> Result<(), EncodeError> {
                self.log.borrow_mut().bitrates.push(kbps);
                Ok(())
            }

            fn request_keyframe(&mut self) -> Result<(), EncodeError> {
                self.log.borrow_mut().keyframe_requests.push(self.codec_id);
                Ok(())
            }
        }

        impl EncoderFactory for WindowFactory {
            /// These tests exercise the worker path; the stub dispatch keeps
            /// its own frames, so every window may run on a worker.
            fn wants_worker(&self, _window: WindowId) -> bool {
                true
            }

            fn create(
                &mut self,
                profile: &ClientProfile,
                window: WindowId,
            ) -> Result<Box<dyn FrameEncoder>, EncodeError> {
                Ok(Box::new(WindowEncoder {
                    log: Arc::clone(&self.log),
                    fail: self.fail_windows.contains(&window),
                    codec_id: profile.codec_id,
                }))
            }
        }

        /// An encoder that fails its first `failures` encodes, then works.
        struct FlakyFactory {
            log: Arc<Log>,
            failures: Arc<Counter>,
        }

        struct FlakyEncoder {
            log: Arc<Log>,
            failures: Arc<Counter>,
        }

        impl FrameEncoder for FlakyEncoder {
            fn encode(&mut self, frame: &CapturedFrame) -> Result<Vec<EncodedFrame>, EncodeError> {
                if self.failures.get() > 0 {
                    self.failures.set(self.failures.get() - 1);
                    return Err(EncodeError::Failed {
                        reason: "the first encode failed".to_owned(),
                    });
                }
                self.log.borrow_mut().encoded_frames += 1;
                Ok(vec![EncodedFrame {
                    data: vec![vec![0xA1, 0xA2]],
                    keyframe: frame.seq == 1,
                }])
            }

            fn request_keyframe(&mut self) -> Result<(), EncodeError> {
                self.log.borrow_mut().keyframe_requests.push(1);
                Ok(())
            }

            fn set_bitrate_kbps(&mut self, _kbps: u32) -> Result<(), EncodeError> {
                Ok(())
            }
        }

        impl EncoderFactory for FlakyFactory {
            /// The retry tests install a worker factory and expect the worker
            /// to run the encoder.
            fn wants_worker(&self, _window: WindowId) -> bool {
                true
            }

            fn create(
                &mut self,
                _profile: &ClientProfile,
                _window: WindowId,
            ) -> Result<Box<dyn FrameEncoder>, EncodeError> {
                Ok(Box::new(FlakyEncoder {
                    log: Arc::clone(&self.log),
                    failures: Arc::clone(&self.failures),
                }))
            }
        }

        /// One stub worker's state: the encoder, the waiting frame and the
        /// completions the host has not taken.
        struct StubWorkerState {
            encoder: Box<dyn FrameEncoder>,
            pending: Option<CapturedFrame>,
            results: VecDeque<WorkerResult>,
            hold: bool,
            stopped: bool,
            /// A worker that never ends, so a shutdown has to abandon it.
            stuck: bool,
        }

        impl StubWorkerState {
            fn run_pending(&mut self) {
                if let Some(frame) = self.pending.take() {
                    self.encode(frame);
                }
            }

            fn encode(&mut self, frame: CapturedFrame) {
                let result = self.encoder.encode(&frame);
                self.results.push_back(match result {
                    Ok(encoded) => WorkerResult::Encoded { frame, encoded },
                    Err(error) => WorkerResult::Failed { frame, error },
                });
            }
        }

        struct StubHandle {
            state: Arc<Mutex<StubWorkerState>>,
        }

        impl EncodeWorkerHandle for StubHandle {
            fn submit(&self, frame: CapturedFrame) -> WorkerSubmit {
                let mut state = self.state.lock().expect("unpoisoned");
                if state.stopped {
                    return WorkerSubmit::Refused(frame);
                }
                if state.hold {
                    return match state.pending.replace(frame) {
                        Some(replaced) => WorkerSubmit::Replaced(replaced),
                        None => WorkerSubmit::Queued,
                    };
                }
                state.encode(frame);
                WorkerSubmit::Queued
            }

            fn try_result(&self) -> Option<WorkerResult> {
                self.state.lock().expect("unpoisoned").results.pop_front()
            }

            fn set_bitrate_kbps(&self, kbps: u32) -> Result<(), EncodeError> {
                let mut state = self.state.lock().expect("unpoisoned");
                if state.stopped {
                    return Err(EncodeError::Failed {
                        reason: "stub worker stopped".to_owned(),
                    });
                }
                state.encoder.set_bitrate_kbps(kbps)
            }

            fn request_keyframe(&self) -> Result<(), EncodeError> {
                let mut state = self.state.lock().expect("unpoisoned");
                if state.stopped {
                    return Err(EncodeError::Failed {
                        reason: "stub worker stopped".to_owned(),
                    });
                }
                state.encoder.request_keyframe()
            }

            fn shutdown(&mut self) -> Vec<WorkerResult> {
                let mut state = self.state.lock().expect("unpoisoned");
                state.stopped = true;
                let mut drained: Vec<WorkerResult> = state.results.drain(..).collect();
                if let Some(frame) = state.pending.take() {
                    drained.push(WorkerResult::Released { frame });
                }
                drained
            }

            fn request_stop(&mut self) {
                let mut state = self.state.lock().expect("unpoisoned");
                // A stuck worker is the case the deadline exists for: it was
                // asked to stop and did not.
                if !state.stuck {
                    state.stopped = true;
                }
            }

            fn is_finished(&self) -> bool {
                self.state.lock().expect("unpoisoned").stopped
            }
        }

        /// Creates stub workers and keeps their state, so a test can run the
        /// waiting frame or inspect what was stopped.
        struct StubFactory {
            hold: bool,
            /// Workers that never end, for the abandonment path.
            stuck: bool,
            workers: Arc<Mutex<Vec<Arc<Mutex<StubWorkerState>>>>>,
        }

        impl StubFactory {
            fn new(hold: bool) -> Self {
                Self {
                    hold,
                    stuck: false,
                    workers: Arc::new(Mutex::new(Vec::new())),
                }
            }

            /// Every worker this factory makes ignores its stop request.
            fn stuck(mut self) -> Self {
                self.stuck = true;
                self
            }

            fn workers(&self) -> Arc<Mutex<Vec<Arc<Mutex<StubWorkerState>>>>> {
                Arc::clone(&self.workers)
            }
        }

        impl EncodeWorkerFactory for StubFactory {
            fn create(
                &mut self,
                encoder: Box<dyn FrameEncoder>,
                _window: WindowId,
            ) -> Result<Box<dyn EncodeWorkerHandle>, EncodeError> {
                let state = Arc::new(Mutex::new(StubWorkerState {
                    encoder,
                    pending: None,
                    results: VecDeque::new(),
                    hold: self.hold,
                    stopped: false,
                    stuck: self.stuck,
                }));
                self.workers
                    .lock()
                    .expect("unpoisoned")
                    .push(Arc::clone(&state));
                Ok(Box::new(StubHandle { state }))
            }
        }

        fn worker_state(
            workers: &Arc<Mutex<Vec<Arc<Mutex<StubWorkerState>>>>>,
            index: usize,
        ) -> Arc<Mutex<StubWorkerState>> {
            Arc::clone(&workers.lock().expect("unpoisoned")[index])
        }

        fn run_worker(workers: &Arc<Mutex<Vec<Arc<Mutex<StubWorkerState>>>>>, index: usize) {
            worker_state(workers, index)
                .lock()
                .expect("unpoisoned")
                .run_pending();
        }

        fn releases(outputs: &[HostOutput]) -> Vec<(WindowId, u32)> {
            outputs
                .iter()
                .filter_map(|output| match output {
                    HostOutput::EncodeReleased { window, seq, .. } => Some((*window, *seq)),
                    _ => None,
                })
                .collect()
        }

        fn queued(outputs: &[HostOutput]) -> Vec<(WindowId, u32)> {
            outputs
                .iter()
                .filter_map(|output| match output {
                    HostOutput::EncodeQueued { window, seq, .. } => Some((*window, *seq)),
                    _ => None,
                })
                .collect()
        }

        fn open(host: &mut HostSession, windows: &[WindowId]) {
            for id in windows {
                host.window_opened(window(*id));
            }
        }

        fn subscribe_client(host: &mut HostSession, client: ClientId, id: WindowId) {
            let profile = profile(1, 4_000);
            host.handle(control(client, hello(&profile)));
            host.handle(control(client, subscribe(id, &profile)));
        }

        /// Async handle returns without packets; a second frame replaces the
        /// waiting one and both the release and the queue are reported.
        #[test]
        fn a_queued_frame_reports_and_a_replacement_releases_the_older_one() {
            let (factory, log) = WindowFactory::new(Vec::new());
            let workers = StubFactory::new(true);
            let states = workers.workers();
            let mut host = HostSession::new(factory);
            host.enable_async_encode(workers);
            assert!(host.async_encode());
            open(&mut host, &[7]);
            subscribe_client(&mut host, CLIENT, 7);

            let outputs = host.handle(HostInput::Frame(frame(7, 1)));
            assert_eq!(queued(&outputs), vec![(7, 1)], "the worker took frame 1");
            assert!(releases(&outputs).is_empty());
            assert!(
                video_datagrams(&outputs, CLIENT).is_empty(),
                "an async dispatch returns no media"
            );

            let outputs = host.handle(HostInput::Frame(frame(7, 2)));
            assert_eq!(
                releases(&outputs),
                vec![(7, 1)],
                "the waiting frame is released when it is replaced"
            );
            assert_eq!(queued(&outputs), vec![(7, 2)]);
            assert!(host.drain_encode_results().is_empty(), "nothing ran yet");
            assert_eq!(
                log.borrow().encoded_frames,
                0,
                "a held frame was never encoded"
            );

            run_worker(&states, 0);
            let outputs = host.drain_encode_results();
            assert_eq!(
                video_datagrams(&outputs, CLIENT).len(),
                1,
                "the encoded result produced a video datagram"
            );
            assert_eq!(
                releases(&outputs),
                vec![(7, 2)],
                "the completed frame's hold is released"
            );
            assert_eq!(log.borrow().encoded_frames, 1);
        }

        /// A worker that refuses a frame never took it: the host reports only
        /// its release and never claims it was queued.
        #[test]
        fn a_refused_submission_releases_the_frame_and_reports_no_queue() {
            let (factory, _) = WindowFactory::new(Vec::new());
            let workers = StubFactory::new(false);
            let states = workers.workers();
            let mut host = HostSession::new(factory);
            host.enable_async_encode(workers);
            open(&mut host, &[7]);
            subscribe_client(&mut host, CLIENT, 7);

            worker_state(&states, 0).lock().expect("unpoisoned").stopped = true;

            let outputs = host.handle(HostInput::Frame(frame(7, 1)));
            assert_eq!(
                releases(&outputs),
                vec![(7, 1)],
                "the refused frame's hold is released"
            );
            assert!(
                queued(&outputs).is_empty(),
                "a refused frame is not a queued frame"
            );
        }

        /// A retried frame that is still waiting in the replacement worker is
        /// released when a newer capture replaces it, and the retry marker
        /// goes with it.
        #[test]
        fn replacing_a_pending_retry_frame_clears_the_retry_marker() {
            let log = Arc::new(Log::new());
            let mut host = HostSession::new(FlakyFactory {
                log: Arc::clone(&log),
                failures: Arc::new(Counter::new(1)),
            });
            let workers = StubFactory::new(true);
            let states = workers.workers();
            host.enable_async_encode(workers);
            open(&mut host, &[7]);
            subscribe_client(&mut host, CLIENT, 7);

            assert_eq!(
                queued(&host.handle(HostInput::Frame(frame(7, 1)))),
                vec![(7, 1)]
            );
            run_worker(&states, 0);
            let outputs = host.drain_encode_results();
            assert!(
                releases(&outputs).is_empty(),
                "the failed first attempt's hold carries over to the retry"
            );
            let id = host.session_id_for(CLIENT, 7).expect("the session is live");
            assert_eq!(
                host.sessions[&id].retrying,
                Some(1),
                "the retry is being tracked"
            );

            let outputs = host.handle(HostInput::Frame(frame(7, 2)));
            assert_eq!(
                releases(&outputs),
                vec![(7, 1)],
                "the waiting retry frame is released"
            );
            assert_eq!(queued(&outputs), vec![(7, 2)]);
            assert_eq!(
                host.sessions[&id].retrying, None,
                "a released retry frame is no longer tracked"
            );
        }

        /// Packetisation and FEC do not depend on where the encode ran: the
        /// same encoder result yields the same bytes as the direct path.
        #[test]
        fn an_encoded_result_produces_the_same_datagrams_as_the_direct_path() {
            let (direct_factory, _) = WindowFactory::new(Vec::new());
            let mut direct = HostSession::new(direct_factory);
            open(&mut direct, &[7]);
            subscribe_client(&mut direct, CLIENT, 7);
            let direct_outputs = direct.handle(HostInput::Frame(frame(7, 1)));
            let direct_datagrams = video_datagrams(&direct_outputs, CLIENT);
            assert_eq!(direct_datagrams.len(), 1);

            let (async_factory, _) = WindowFactory::new(Vec::new());
            let workers = StubFactory::new(false);
            let mut asynchronous = HostSession::new(async_factory);
            asynchronous.enable_async_encode(workers);
            open(&mut asynchronous, &[7]);
            subscribe_client(&mut asynchronous, CLIENT, 7);
            let queued_outputs = asynchronous.handle(HostInput::Frame(frame(7, 1)));
            assert!(video_datagrams(&queued_outputs, CLIENT).is_empty());
            let outputs = asynchronous.drain_encode_results();
            assert_eq!(
                video_datagrams(&outputs, CLIENT),
                direct_datagrams,
                "the worker path packetises exactly like the inline path"
            );
        }

        /// A failure replaces that session's encoder; when the retry fails,
        /// only that session retires and the other client keeps streaming.
        #[test]
        fn a_failed_encode_retires_only_its_own_session() {
            let (factory, _) = WindowFactory::new(vec![8]);
            let workers = StubFactory::new(false);
            let mut host = HostSession::new(factory);
            host.enable_async_encode(workers);
            open(&mut host, &[7, 8]);
            subscribe_client(&mut host, 1, 7);
            subscribe_client(&mut host, 2, 8);
            assert_eq!(host.session_count(), 2);

            let queued_outputs = host.handle(HostInput::Frame(frame(7, 1)));
            let failed_outputs = host.handle(HostInput::Frame(frame(8, 1)));
            assert_eq!(queued(&queued_outputs), vec![(7, 1)]);
            assert_eq!(queued(&failed_outputs), vec![(8, 1)]);

            let outputs = host.drain_encode_results();
            assert_eq!(
                video_datagrams(&outputs, 1).len(),
                1,
                "the healthy client still receives its frame"
            );
            assert!(
                video_datagrams(&outputs, 2).is_empty(),
                "the failing client gets no media"
            );
            assert_eq!(
                error_codes(&outputs, 2),
                vec![errors::ENCODE_FAILED],
                "the failing client is told its session failed"
            );
            assert!(
                error_codes(&outputs, 1).is_empty(),
                "the other client is untouched"
            );
            let mut released = releases(&outputs);
            released.sort();
            assert_eq!(
                released,
                vec![(7, 1), (8, 1)],
                "a failed frame is released once, when its retry gives up"
            );
            assert_eq!(host.session_count(), 1, "only the failing session retired");
            assert!(host.session(1, 7).is_some());
            assert!(host.session(2, 8).is_none());

            // The retired client can subscribe again; the healthy one still
            // encodes on its own worker.
            subscribe_client(&mut host, 2, 7);
            let outputs = host.handle(HostInput::Frame(frame(7, 2)));
            assert_eq!(
                queued(&outputs),
                vec![(7, 2), (7, 2)],
                "both clients take the next frame"
            );
        }

        /// A first failure is retried on the replacement worker; the frame is
        /// released exactly once, when the retry encodes it.
        #[test]
        fn a_failed_frame_is_retried_on_the_replacement_worker() {
            let log = Arc::new(Log::new());
            let mut host = HostSession::new(FlakyFactory {
                log: Arc::clone(&log),
                failures: Arc::new(Counter::new(1)),
            });
            let workers = StubFactory::new(false);
            host.enable_async_encode(workers);
            open(&mut host, &[7]);
            subscribe_client(&mut host, CLIENT, 7);

            assert_eq!(
                queued(&host.handle(HostInput::Frame(frame(7, 1)))),
                vec![(7, 1)]
            );
            let outputs = host.drain_encode_results();
            assert_eq!(
                video_datagrams(&outputs, CLIENT).len(),
                1,
                "the retry encodes the frame"
            );
            assert_eq!(
                releases(&outputs),
                vec![(7, 1)],
                "the frame is released once, by the successful retry"
            );
            assert!(
                error_codes(&outputs, CLIENT).is_empty(),
                "a successful retry is not a session failure"
            );
            assert_eq!(host.session_count(), 1);
            assert_eq!(
                log.borrow().keyframe_requests.len(),
                2,
                "the replacement asked for a keyframe before the retry"
            );
        }

        /// Every ready completion is returned by one drain, in order, and none
        /// is lost behind a later one.
        #[test]
        fn one_drain_returns_every_ready_result() {
            let (factory, _) = WindowFactory::new(Vec::new());
            let workers = StubFactory::new(false);
            let mut host = HostSession::new(factory);
            host.enable_async_encode(workers);
            open(&mut host, &[7]);
            subscribe_client(&mut host, CLIENT, 7);

            for seq in 1..=3 {
                let outputs = host.handle(HostInput::Frame(frame(7, seq)));
                assert_eq!(queued(&outputs), vec![(7, seq)]);
            }
            let outputs = host.drain_encode_results();
            let datagrams = video_datagrams(&outputs, CLIENT);
            assert_eq!(datagrams.len(), 3, "every completed frame is emitted");
            let sequences: Vec<u32> = datagrams
                .iter()
                .map(|datagram| {
                    decode_media_header(datagram)
                        .expect("a media datagram")
                        .0
                        .frame_seq
                })
                .collect();
            assert_eq!(
                sequences,
                vec![0, 1, 2],
                "results keep their session sequence order"
            );
            assert_eq!(releases(&outputs), vec![(7, 1), (7, 2), (7, 3)]);
            assert!(
                host.drain_encode_results().is_empty(),
                "a drained worker has nothing left"
            );
        }

        /// Ending a session stops its worker and reports the frames it still
        /// held, so no compositor buffer is stranded.
        #[test]
        fn closing_a_session_stops_its_worker_and_releases_its_frame() {
            let (factory, log) = WindowFactory::new(Vec::new());
            let workers = StubFactory::new(true);
            let states = workers.workers();
            let mut host = HostSession::new(factory);
            host.enable_async_encode(workers);
            open(&mut host, &[7]);
            subscribe_client(&mut host, CLIENT, 7);

            host.handle(HostInput::Frame(frame(7, 1)));
            let outputs = host.handle(control(CLIENT, ControlMessage::Unsubscribe { window: 7 }));
            assert_eq!(
                releases(&outputs),
                vec![(7, 1)],
                "the waiting frame is released as the session goes"
            );
            assert_eq!(host.session_count(), 0);
            assert!(
                worker_state(&states, 0).lock().expect("unpoisoned").stopped,
                "the worker was stopped"
            );
            assert_eq!(
                log.borrow().encoded_frames,
                0,
                "a frame released at close is never encoded"
            );
            assert!(host.drain_encode_results().is_empty());
        }

        /// Shutdown asks every worker to stop and waits for them together, so
        /// each finished worker's frame is reported once, before the sessions
        /// are gone.
        #[test]
        fn shutdown_workers_asks_every_worker_and_reports_what_they_held() {
            let (factory, log) = WindowFactory::new(Vec::new());
            let workers = StubFactory::new(true);
            let states = workers.workers();
            let mut host = HostSession::new(factory);
            host.enable_async_encode(workers);
            open(&mut host, &[7, 8]);
            subscribe_client(&mut host, 1, 7);
            subscribe_client(&mut host, 2, 8);
            host.handle(HostInput::Frame(frame(7, 1)));
            host.handle(HostInput::Frame(frame(8, 1)));
            assert_eq!(host.session_count(), 2);

            let ended = host.shutdown_workers(Duration::from_millis(250));

            let mut released = releases(&ended.releases);
            released.sort_unstable();
            assert_eq!(
                released,
                vec![(7, 1), (8, 1)],
                "both workers released their waiting frame"
            );
            assert_eq!(ended.abandoned, 0, "both workers ended inside the bound");
            assert_eq!(host.session_count(), 0, "shutdown ends every session");
            for index in 0..2 {
                assert!(
                    worker_state(&states, index)
                        .lock()
                        .expect("unpoisoned")
                        .stopped,
                    "worker {index} was asked to stop"
                );
            }
            assert_eq!(
                log.borrow().encoded_frames,
                0,
                "a frame still waiting at shutdown is released, never encoded"
            );
        }

        /// A worker that is still inside its encode when the deadline passes is
        /// abandoned: its frame is not reported, so the caller cannot ack a
        /// buffer the encoder may still be reading.
        #[test]
        fn shutdown_workers_abandons_a_worker_that_misses_the_deadline() {
            let (factory, _) = WindowFactory::new(Vec::new());
            let workers = StubFactory::new(true).stuck();
            let states = workers.workers();
            let mut host = HostSession::new(factory);
            host.enable_async_encode(workers);
            open(&mut host, &[7]);
            subscribe_client(&mut host, CLIENT, 7);
            host.handle(HostInput::Frame(frame(7, 1)));
            assert_eq!(host.session_count(), 1);

            let timeout = Duration::from_millis(30);
            let started = Instant::now();
            let ended = host.shutdown_workers(timeout);
            let elapsed = started.elapsed();

            assert!(
                ended.releases.is_empty(),
                "an abandoned worker reports nothing: {ended:?}"
            );
            assert_eq!(ended.abandoned, 1, "the worker was detached, not joined");
            assert!(
                elapsed >= timeout,
                "the whole deadline was waited before abandoning: {elapsed:?}"
            );
            assert_eq!(
                host.session_count(),
                0,
                "the abandoned session is gone even though its worker is not"
            );
            assert!(
                !worker_state(&states, 0).lock().expect("unpoisoned").stopped,
                "the stub never ended; nothing joined it"
            );
        }

        /// A direct (layer) session has no worker: shutdown removes it without
        /// waiting and without reporting a release it never held.
        #[test]
        fn shutdown_workers_ends_a_direct_session_without_a_worker() {
            let (factory, log) = WindowFactory::new(Vec::new());
            let mut host = HostSession::new(factory);
            assert!(!host.async_encode());
            open(&mut host, &[7]);
            subscribe_client(&mut host, CLIENT, 7);

            let ended = host.shutdown_workers(Duration::from_millis(250));

            assert!(
                ended.releases.is_empty(),
                "an inline encoder holds no frame"
            );
            assert_eq!(ended.abandoned, 0);
            assert_eq!(host.session_count(), 0);
            assert_eq!(
                log.borrow().keyframe_requests.len(),
                1,
                "the layer path is unchanged: only the creation keyframe was asked for"
            );
        }

        /// A worker stuck in one encode still reports the frame it finished
        /// before it: only the encode in flight is unknown, so only that frame
        /// is left for the producer to release.
        #[test]
        fn shutdown_reports_a_stuck_workers_finished_frame() {
            let (factory, _) = WindowFactory::new(Vec::new());
            let workers = StubFactory::new(true);
            let states = workers.workers();
            let mut host = HostSession::new(factory);
            host.enable_async_encode(workers);
            open(&mut host, &[7]);
            subscribe_client(&mut host, CLIENT, 7);

            host.handle(HostInput::Frame(frame(7, 1)));
            run_worker(&states, 0);
            host.handle(HostInput::Frame(frame(7, 2)));
            // Frame 2 is now the encode in flight, and the stub will never
            // leave it: the stop request is ignored.
            worker_state(&states, 0).lock().expect("unpoisoned").stuck = true;

            let ended = host.shutdown_workers(Duration::from_millis(20));

            assert_eq!(
                releases(&ended.releases),
                vec![(7, 1)],
                "the frame that finished before the stuck encode is released"
            );
            assert_eq!(
                ended.abandoned, 1,
                "the worker is abandoned with only its in-flight frame unreleased"
            );
        }

        /// Without async encode the session encodes inline, exactly as the
        /// layer path does: one handle call in, datagrams out, no bookkeeping.
        #[test]
        fn the_direct_path_is_unchanged_without_async_encode() {
            let (factory, _) = WindowFactory::new(Vec::new());
            let mut host = HostSession::new(factory);
            assert!(!host.async_encode());
            open(&mut host, &[7]);
            subscribe_client(&mut host, CLIENT, 7);

            let outputs = host.handle(HostInput::Frame(frame(7, 1)));
            assert_eq!(video_datagrams(&outputs, CLIENT).len(), 1);
            assert!(queued(&outputs).is_empty());
            assert!(releases(&outputs).is_empty());
            assert!(host.drain_encode_results().is_empty());
        }

        /// Bitrate and keyframe control reaches the worker's encoder, ordered
        /// through the same handle as the frames.
        #[test]
        fn control_requests_reach_the_worker_encoder() {
            let (factory, log) = WindowFactory::new(Vec::new());
            let workers = StubFactory::new(true);
            let mut host = HostSession::new(factory);
            host.enable_async_encode(workers);
            open(&mut host, &[7]);
            subscribe_client(&mut host, CLIENT, 7);

            host.handle(control(CLIENT, bitrate(7, 5_000)));
            let outputs = host.handle(control(
                CLIENT,
                ControlMessage::RequestKeyframe {
                    window: 7,
                    stream: host.session(CLIENT, 7).expect("a session exists").stream_id,
                },
            ));
            assert_eq!(
                log.borrow().bitrates,
                vec![5_000],
                "the bitrate reached the encoder"
            );
            assert_eq!(
                log.borrow().keyframe_requests,
                vec![1, 1],
                "the new session asked for a key, and so did the client"
            );
            assert!(
                error_codes(&outputs, CLIENT).is_empty(),
                "a worker command that is applied is not an error"
            );
        }
    }
}
