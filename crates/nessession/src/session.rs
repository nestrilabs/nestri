//! Host session state: the window catalog, client subscriptions and one
//! encoder per `(client, window, codec, profile)`.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use nesprotocol::v4::control::{AUDIO_LAYOUT_RESERVED, ClientProfile, ControlMessage, WindowInfo};
use nesprotocol::v4::fec::{FEC_SCHEME_RS, FecParams};
use nesprotocol::v4::ids::{ClientId, SessionId, StreamId, WindowId};
use nesprotocol::v4::media::{
    FLAG_KEYFRAME, MEDIA_HEADER_LEN, MEDIA_VERSION, MediaHeader, MediaKind, StreamDescriptor,
    VideoStreamDescriptor, encode_media_header,
};
use nesprotocol::v4::report::{ReceiverReport, StreamSample};

use crate::encoder::{CapturedFrame, EncodeError, EncodedFrame, EncoderFactory, FrameEncoder};

/// Why the host refused one client's request.
///
/// The codes are the session layer's own block (`0x0300..=0x03FF`). They travel
/// in [`ControlMessage::Error`], so the client can tell a budget refusal from a
/// bad subscription without reading the message text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, thiserror::Error)]
#[non_exhaustive]
pub enum HostError {
    /// A subscription named a window the catalog does not hold.
    #[error("subscription names a window that is not open")]
    UnknownWindow,
    /// The request would change a profile that was already negotiated.
    #[error("the encode profile was already negotiated and cannot change")]
    ProfileLocked,
    /// The profile describes no picture.
    #[error("the encode profile has no width, height or frame rate")]
    InvalidProfile,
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
    /// A session's encoder failed while encoding or changing its bitrate.
    #[error("the encode session failed")]
    EncodeFailed,
}

impl HostError {
    /// The stable code carried in [`ControlMessage::Error`].
    pub const fn code(self) -> u16 {
        match self {
            Self::UnknownWindow => 0x0301,
            Self::ProfileLocked => 0x0302,
            Self::InvalidProfile => 0x0303,
            Self::EncoderBudgetExhausted { .. } => 0x0304,
            Self::EncoderRefused => 0x0305,
            Self::EncodeFailed => 0x0306,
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
}

/// What the host remembers about one connected client.
#[derive(Debug, Clone, Default)]
struct ClientState {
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
    encoder: Box<dyn FrameEncoder>,
    last_sample: Option<StreamSample>,
}

impl ClientSession {
    fn key(&self) -> SessionKey {
        SessionKey::new(self.client, self.window, &self.profile)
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
    /// The audio mix is not part of this state machine; the variant exists so
    /// the output shape does not need a second registry when it is.
    Audio {
        /// Who should receive it.
        client: ClientId,
        /// The complete media datagram, header included.
        datagram: Vec<u8>,
    },
}

/// The FEC a stream descriptor announces before per-frame control exists.
///
/// No repair packets are emitted by this layer. `data_packets` is the RS
/// field's own ceiling, and the per-frame K/R travels in each datagram's FEC
/// extension, so any frame this layer packetises is described honestly.
const DESCRIPTOR_FEC: FecParams = FecParams {
    scheme_id: FEC_SCHEME_RS,
    data_packets: 256,
    repair_packets: 0,
    group: 0,
};

/// The host's window catalog, clients and encode sessions.
///
/// Every session is keyed by `(client, window, codec, profile)`. A lookup for a
/// frame is by window only because it must fan out to every client watching
/// that window; a lookup for a control message is always by client and window.
pub struct HostSession {
    factory: Box<dyn EncoderFactory>,
    catalog: WindowCatalog,
    clients: BTreeMap<ClientId, ClientState>,
    sessions: HashMap<SessionId, ClientSession>,
    keyed: HashMap<SessionKey, SessionId>,
    next_session: SessionId,
    next_stream: u16,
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
            catalog: WindowCatalog::new(),
            clients: BTreeMap::new(),
            sessions: HashMap::new(),
            keyed: HashMap::new(),
            next_session: 1,
            next_stream: 1,
        }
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
        self.broadcast(ControlMessage::WindowClosed(window))
    }

    /// Apply one input record.
    pub fn handle(&mut self, input: HostInput) -> Vec<HostOutput> {
        match input {
            HostInput::Control { client, message } => self.on_control(client, message),
            HostInput::Frame(frame) => self.on_frame(frame),
            HostInput::ClientGone(client) => {
                self.drop_client(client);
                Vec::new()
            }
            HostInput::Report { client, report } => {
                self.on_report(client, &report);
                Vec::new()
            }
        }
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

    fn on_control(&mut self, client: ClientId, message: ControlMessage) -> Vec<HostOutput> {
        self.clients.entry(client).or_default();
        match message {
            ControlMessage::Hello { profile, .. } => self.on_hello(client, profile),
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
            // A client sending a host-originated catalog message, a clock
            // probe or an error is not a host decision. Ignore it rather than
            // changing state on a message this side never asked for.
            _ => Vec::new(),
        }
    }

    fn on_hello(&mut self, client: ClientId, mut profile: ClientProfile) -> Vec<HostOutput> {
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
        self.clients
            .get_mut(&client)
            .expect("inserted before dispatch")
            .profile = Some(profile);

        // The handshake is the client's first chance to learn what exists.
        self.catalog
            .iter()
            .map(|window| HostOutput::Control {
                client,
                message: ControlMessage::WindowOpened(window.clone()),
            })
            .collect()
    }

    fn on_subscribe(
        &mut self,
        client: ClientId,
        window: WindowId,
        mut profile: ClientProfile,
    ) -> Vec<HostOutput> {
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
        if self.session_id_for(client, window).is_some() {
            return vec![Self::error_output(client, HostError::ProfileLocked)];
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
            last_sample: None,
        };
        let message = session.assigned_message(DESCRIPTOR_FEC);
        let key = session.key();
        self.keyed.insert(key, id);
        self.sessions.insert(id, session);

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
        let Some(id) = self.session_id_for(client, window) else {
            // A stale update for a window this client no longer holds is not
            // an error: the subscription it referred to is already gone.
            return Vec::new();
        };
        let session = self.sessions.get_mut(&id).expect("indexed session exists");
        match session.encoder.set_bitrate_kbps(bitrate_kbps) {
            Ok(()) => {
                session.bitrate_kbps = bitrate_kbps;
                Vec::new()
            }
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
                session.last_sample = Some(*sample);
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
            let session = self
                .sessions
                .get_mut(&id)
                .expect("target came from the map");
            match session.encoder.encode(&frame) {
                Ok(encoded) => {
                    for (offset, encoded_frame) in encoded.iter().enumerate() {
                        let frame_seq = frame.seq.wrapping_add(offset as u32);
                        match packetise(stream_id, frame_seq, encoded_frame) {
                            Some(datagrams) => outputs.extend(
                                datagrams
                                    .into_iter()
                                    .map(|datagram| HostOutput::Video { client, datagram }),
                            ),
                            None => {
                                outputs.push(Self::error_output(client, HostError::EncodeFailed));
                            }
                        }
                    }
                }
                Err(_) => outputs.push(Self::error_output(client, HostError::EncodeFailed)),
            }
        }
        outputs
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
        let session = self.sessions.remove(&id)?;
        self.keyed.remove(&session.key());
        if let Some(state) = self.clients.get_mut(&session.client) {
            state.windows.remove(&session.window);
        }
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

/// A profile with no dimensions or frame rate describes no picture.
fn validate_profile(profile: &ClientProfile) -> Result<(), HostError> {
    if profile.width == 0 || profile.height == 0 || profile.fps == 0 {
        return Err(HostError::InvalidProfile);
    }
    Ok(())
}

/// Cut one encoded frame into the datagrams a client receives.
///
/// `None` when the encoder produced no packets or more packets than one media
/// header can count. Both are encoder bugs, not frames to send.
///
/// `sent_us` is zero: this state machine has no clock, and a timestamp it
/// invented would be worse than one the transport fills in when it sends.
fn packetise(stream_id: StreamId, frame_seq: u32, frame: &EncodedFrame) -> Option<Vec<Vec<u8>>> {
    let packet_count = u16::try_from(frame.data.len()).ok()?;
    if packet_count == 0 {
        return None;
    }
    let flags = if frame.keyframe { FLAG_KEYFRAME } else { 0 };

    Some(
        frame
            .data
            .iter()
            .enumerate()
            .map(|(index, payload)| {
                let header = MediaHeader {
                    version: MEDIA_VERSION,
                    kind: MediaKind::Video,
                    flags,
                    reserved: 0,
                    stream_id,
                    frame_seq,
                    packet_index: index as u16,
                    packet_count,
                    sent_us: 0,
                    ext_len: 0,
                };
                let mut datagram = Vec::with_capacity(MEDIA_HEADER_LEN + payload.len());
                encode_media_header(&mut datagram, &header);
                datagram.extend_from_slice(payload);
                datagram
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoder::{EncodeError, EncodedFrame, EncoderFactory, FrameEncoder};
    use nesprotocol::v4::control::{
        AUDIO_LAYOUT_STEREO, AUDIO_LAYOUT_SURROUND_51, CaptureSources, ClientProfile,
        ControlMessage, WindowInfo, WindowRole,
    };
    use nesprotocol::v4::ids::{ClientId, SessionId, StreamId, WIRE_VERSION, WindowId};
    use nesprotocol::v4::media::{MediaKind, decode_media_header};
    use nesprotocol::v4::report::{PathKind, ReceiverReport, StreamSample};
    use std::cell::{Cell, RefCell};
    use std::collections::HashSet;
    use std::rc::Rc;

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
        create_codecs: Vec<u16>,
        created_windows: Vec<WindowId>,
        bitrates: Vec<u32>,
        encoded_frames: usize,
    }

    struct MockFactory {
        budget: usize,
        active: Rc<Cell<usize>>,
        log: Rc<RefCell<FactoryLog>>,
    }

    struct MockEncoder {
        active: Rc<Cell<usize>>,
        log: Rc<RefCell<FactoryLog>>,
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
            }))
        }
    }

    impl FrameEncoder for MockEncoder {
        fn encode(&mut self, frame: &CapturedFrame) -> Result<Vec<EncodedFrame>, EncodeError> {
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
    }

    fn mock(budget: usize) -> (MockFactory, Rc<RefCell<FactoryLog>>, Rc<Cell<usize>>) {
        let log = Rc::new(RefCell::new(FactoryLog::default()));
        let active = Rc::new(Cell::new(0));
        (
            MockFactory {
                budget,
                active: active.clone(),
                log: log.clone(),
            },
            log,
            active,
        )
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
        host.handle(control(1, subscribe(7, &shared)));
        let stream = host.session(1, 7).expect("a session").stream_id;

        let sample = StreamSample {
            stream_id: stream,
            frames: 60,
            bytes: 1_000_000,
            lost_packets: 2,
            repaired_packets: 1,
            queue_delay_us: 4_000,
            rtt_us: 18_000,
            path: PathKind::Direct,
            decode_fps: 60,
        };
        let outputs = host.handle(HostInput::Report {
            client: 1,
            report: ReceiverReport {
                sample_seq: 1,
                samples: vec![sample],
            },
        });
        assert!(outputs.is_empty());
        assert_eq!(host.latest_sample(1, 7), Some(sample));

        let mut unknown = sample;
        unknown.stream_id = stream.wrapping_add(100);
        host.handle(HostInput::Report {
            client: 2,
            report: ReceiverReport {
                sample_seq: 2,
                samples: vec![unknown],
            },
        });
        assert_eq!(host.latest_sample(2, 7), None);
        assert_eq!(host.latest_sample(1, 7), Some(sample));
    }

    #[test]
    fn a_client_leaving_drops_only_its_own_sessions() {
        let (factory, _log, active) = mock(4);
        let mut host = HostSession::new(factory);
        host.window_opened(window(7));
        let shared = profile(1, 4_000);
        host.handle(control(1, subscribe(7, &shared)));
        host.handle(control(2, subscribe(7, &shared)));
        assert_eq!(host.session_count(), 2);

        assert!(host.handle(HostInput::ClientGone(1)).is_empty());
        assert_eq!(host.session_count(), 1);
        assert!(host.session(1, 7).is_none());
        assert!(host.session(2, 7).is_some());
        assert_eq!(active.get(), 1);
    }
}
