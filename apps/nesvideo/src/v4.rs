//! `nesvideo --v4`: one selected window, presented from the v4 client
//! transport.
//!
//! The v2 path in [`crate`] receives reassembled access units from
//! `nesclient::spawn_receiver`; the v4 path owns its own transport. This module
//! is the seam between them: it keeps the window, surface and decoder the app
//! already owns, and adds a v4 session driver beside the v2 receiver rather
//! than a second decoder stack.
//!
//! Plan 2B is one client and a real multi-window catalog, but still one
//! presented window. The catalog is discovered before the streaming connection
//! is opened, because a v4 profile is fixed at the handshake and must match the
//! chosen window's committed buffer size. `--list-windows` prints that catalog
//! and exits without subscribing; an explicit `--window` wins over the host's
//! primary hint, and an explicit id the host does not catalogue is an error
//! rather than a silent fallback.
//!
//! No audio, overlay or lobby here: those are the v2 slice's, and 2B's host
//! sends video only. The decoder is the same [`nesrecon::spawn_video_decode`]
//! the v2 path uses, so the picture pipeline and its counters are not forked.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, bail};
use nesclient::NestriTicket;
use nesclient::v4::{ClientInput, ClientOutput, ClientSession, HostRefusal, V4Client, V4Event};
use nesprotocol::v4::codec::{CODEC_ID_AV1, CODEC_ID_H264, CODEC_ID_H265, CODEC_ID_PYROWAVE};
use nesprotocol::v4::control::{AUDIO_LAYOUT_STEREO, ClientProfile, ControlMessage, WindowInfo};
use nesprotocol::v4::errors::CAPTURE_UNAVAILABLE;
use nesprotocol::v4::ids::{StreamId, WindowId};
use nesprotocol::v4::media::{FEC_EXT_TAG, MediaHeader, StreamDescriptor};
use nesprotocol::v4::wire::{encode_envelope, find_tlv, read_tlvs};
use nesrecon::VideoCodec;
use tokio::sync::mpsc;
use winit::window::Window;

use crate::NestriApp;

/// Plan 2A's synthetic window id. 2B selects from the real catalog; this stays
/// for the layer host's one-window tests and as the fallback when a caller has
/// no catalog entry.
pub const V4_WINDOW: WindowId = 1;

/// The profile's default decode geometry when no catalog window is selected.
///
/// A profile with a zero width, height or frame rate is refused by the host as
/// invalid, so these are named here rather than defaulted to zero. A selected
/// window's committed buffer size replaces them.
const V4_WIDTH: u32 = 1920;
const V4_HEIGHT: u32 = 1080;
const V4_FPS: u16 = 60;

/// How long the catalog may stay quiet before it is treated as complete.
///
/// The host writes every catalog entry in one burst after the hello, so the
/// first gap after a catalog message is the end of the snapshot. A quiet gap is
/// what makes an empty catalog distinguishable from one that has not started.
const CATALOG_QUIET: Duration = Duration::from_millis(250);

/// How long to wait for the first catalog message at all.
///
/// A host with no windows sends nothing after the hello; without this bound
/// `--list-windows` would wait forever for an entry that does not exist.
const CATALOG_WAIT: Duration = Duration::from_secs(3);

/// The encoder default the v2 client offers when no bitrate is named.
pub const V4_DEFAULT_BITRATE_KBPS: u32 = 10_000;

/// A frame larger than this is refused rather than buffered without bound.
///
/// A `packet_count` is a `u16` and every packet may carry up to the media MTU,
/// so a hostile or broken peer can otherwise make one frame reserve tens of
/// megabytes. A 4K keyframe is well under this.
const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// What the v4 path needs from the command line and the ticket.
#[derive(Debug, Clone)]
pub struct V4SessionConfig {
    /// Where the host is and which stream to ask for.
    pub ticket: NestriTicket,
    /// The codec to request. 2A only negotiates H.264; H.265 and AV1 are
    /// mapped and refused by the host when its layer does not produce them.
    pub codec: VideoCodec,
    /// The initial bitrate target, in kbit/s.
    pub bitrate_kbps: u32,
    /// The catalog window this run presents, or `None` when the host has no
    /// primary hint and the user did not name one.
    pub window: Option<WindowId>,
    /// Whether `window` came from `--window` rather than the host's primary
    /// hint. It decides what a close does: an explicit window ends the run,
    /// while a followed primary may move.
    pub window_explicit: bool,
    /// The chosen window's committed buffer size, used for the negotiated
    /// profile. `None` keeps the default geometry.
    pub window_size: Option<(u32, u32)>,
}

/// The running v4 session, kept so shutdown can stop it.
///
/// `next` is cancellation-safe (Task 5), so aborting the task cannot tear a
/// control frame; it drops the client, which closes the connection.
pub struct V4SessionHandle {
    task: tokio::task::JoinHandle<()>,
}

impl V4SessionHandle {
    /// Stop the session and close its connection.
    pub fn stop(&self) {
        self.task.abort();
    }
}

/// The decoder for a codec id, or `None` when this build does not know it.
///
/// The v4 ids are not the v2 IPC bytes: H.264 is 1, H.265 is 2, AV1 is 3, and
/// PyroWave is 4. PyroWave maps for registry completeness even though 2A never
/// selects it: the host refuses that profile until v4 PyroWave framing exists.
pub fn codec_from_v4_id(codec_id: u16) -> Option<VideoCodec> {
    match codec_id {
        CODEC_ID_H264 => Some(VideoCodec::H264),
        CODEC_ID_H265 => Some(VideoCodec::H265),
        CODEC_ID_AV1 => Some(VideoCodec::AV1),
        CODEC_ID_PYROWAVE => Some(VideoCodec::PyroWave),
        _ => None,
    }
}

/// The v4 codec id for a decoder this client can run.
///
/// The 2A host pins its layer to one codec (H.264 in the reference
/// configuration) and refuses a profile that names another, so a mismatch here
/// is answered by the host rather than silently downgraded.
fn v4_id_from_codec(codec: VideoCodec) -> u16 {
    match codec {
        VideoCodec::H264 => CODEC_ID_H264,
        VideoCodec::H265 => CODEC_ID_H265,
        VideoCodec::AV1 => CODEC_ID_AV1,
        VideoCodec::PyroWave => CODEC_ID_PYROWAVE,
    }
}

fn codec_name(codec: VideoCodec) -> &'static str {
    match codec {
        VideoCodec::H264 => "h264",
        VideoCodec::H265 => "h265",
        VideoCodec::AV1 => "av1",
        VideoCodec::PyroWave => "pyrowave",
    }
}

/// The codec a stream descriptor names, if it is a video stream this build
/// decodes.
fn codec_of_descriptor(descriptor: &StreamDescriptor) -> Option<VideoCodec> {
    match descriptor {
        StreamDescriptor::Video(video) => codec_from_v4_id(video.codec_id),
        StreamDescriptor::Audio(_) => None,
    }
}

/// The message that answers a decoder's keyframe request.
///
/// A request names the stream the host assigned. Before assignment there is no
/// stream to name, so nothing is sent rather than a request the host cannot
/// route.
fn keyframe_request(window: WindowId, stream: Option<StreamId>) -> Option<ClientOutput> {
    stream.map(|stream| ClientOutput::RequestKeyframe { window, stream })
}

/// The profile a v4 session negotiates, once, for the whole session.
///
/// 2B is 8-bit 4:2:0 at the selected window's committed buffer size. PyroWave
/// is refused here as well as on the host: the v4 host rejects that profile
/// until v4 PyroWave framing and a v4 PyroWave decoder exist, and a client that
/// selected it would only get a typed refusal and a black window.
fn profile_for(config: &V4SessionConfig) -> anyhow::Result<ClientProfile> {
    let (width, height) = config.window_size.unwrap_or((V4_WIDTH, V4_HEIGHT));
    profile_at(config, width, height)
}

/// [`profile_for`] at an explicit picture size.
///
/// A selected window's `WindowChanged` carries its new committed buffer size;
/// the host retires the old session and expects a subscribe at that size, so
/// the profile is rebuilt rather than carried across the change.
fn profile_at(config: &V4SessionConfig, width: u32, height: u32) -> anyhow::Result<ClientProfile> {
    if config.codec == VideoCodec::PyroWave {
        bail!(
            "--v4 cannot select PyroWave: the v4 host refuses that profile until \
             v4 PyroWave framing exists"
        );
    }
    if config.bitrate_kbps == 0 {
        bail!("a v4 bitrate target of zero names no budget");
    }
    if width == 0 || height == 0 {
        bail!(
            "the selected v4 window has no picture size ({width}x{height}); \
             the host catalog has not committed a buffer for it"
        );
    }
    Ok(ClientProfile {
        codec_id: v4_id_from_codec(config.codec),
        bit_depth: 8,
        chroma: 0,
        width,
        height,
        fps: V4_FPS,
        initial_bitrate_kbps: config.bitrate_kbps,
        // One mix per session; a stereo device is the smallest honest answer.
        audio_layouts: AUDIO_LAYOUT_STEREO,
    })
}

/// Choose the window this run presents.
///
/// An explicit id is the caller's choice and is returned only when the catalog
/// actually contains it: a missing explicit window is an error for the caller,
/// never an invitation to fall back to the primary hint. Without one, the
/// host's primary entry is the default; a catalog with no primary selects
/// nothing rather than guessing.
pub fn choose_window(catalog: &[WindowInfo], requested: Option<WindowId>) -> Option<WindowId> {
    match requested {
        Some(window) => catalog
            .iter()
            .any(|info| info.id == window)
            .then_some(window),
        None => catalog.iter().find(|info| info.primary).map(|info| info.id),
    }
}

/// Select a catalog window and write its subscribe.
///
/// Selection is intent, not a round trip: the core emits the subscribe now if
/// the window is already in its catalog, and otherwise when its `WindowOpened`
/// arrives. Either way the transport writes the same control frame.
pub async fn select_window(client: &mut V4Client, window: WindowId) -> anyhow::Result<()> {
    let outputs = client.session.select(window);
    if outputs.is_empty() {
        return Ok(());
    }
    client.send(outputs).await
}

/// Read the host's catalog and leave the connection.
///
/// This is the discovery half of a selection, and the whole of
/// `--list-windows`: the client says hello, reads the catalog burst the host
/// replays, and closes without subscribing and without starting a decoder. A
/// separate connection is deliberate — a v4 profile is fixed at the handshake,
/// and the streaming connection must greet the host with the chosen window's
/// committed buffer size.
pub async fn fetch_catalog(
    ticket: &NestriTicket,
    codec: VideoCodec,
    bitrate_kbps: u32,
) -> anyhow::Result<Vec<WindowInfo>> {
    let config = V4SessionConfig {
        ticket: ticket.clone(),
        codec,
        bitrate_kbps,
        window: None,
        window_explicit: false,
        window_size: None,
    };
    let profile = profile_for(&config)?;
    let mut client = V4Client::connect(ticket, profile)
        .await
        .context("could not read the v4 host's window catalog")?;
    let settled = settle_catalog(&mut client).await;
    let entries = client.session.catalog().iter().cloned();
    let mut entries: Vec<WindowInfo> = entries.collect();
    entries.sort_by_key(|info| info.id);
    client.close().await;
    settled?;
    Ok(entries)
}

/// Wait for the host's catalog snapshot to finish arriving.
///
/// The host replays every open window immediately after the accepted hello and
/// sends nothing to mark the end, so the end is a quiet gap after the first
/// catalog message. A host with no windows never starts a burst; [`CATALOG_WAIT`]
/// bounds that case so listing an empty catalog still exits.
async fn settle_catalog(client: &mut V4Client) -> anyhow::Result<()> {
    let deadline = tokio::time::Instant::now() + CATALOG_WAIT;
    let mut saw_catalog = false;
    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Ok(());
        }
        let wait = if saw_catalog {
            CATALOG_QUIET.min(deadline - now)
        } else {
            deadline - now
        };
        match tokio::time::timeout(wait, client.next()).await {
            Ok(Ok(V4Event::Catalog(_))) => saw_catalog = true,
            // The host closed while the catalog was being read. What arrived is
            // the catalog; the caller can report an empty one honestly.
            Ok(Ok(V4Event::Closed)) => return Ok(()),
            Ok(Ok(_)) => {}
            Ok(Err(error)) => return Err(error),
            // Quiet after a catalog message, or no catalog at all by the
            // deadline: either way the snapshot this connection will give us is
            // what the session already holds.
            Err(_) => return Ok(()),
        }
    }
}

/// One line per catalog entry, for `--list-windows`.
///
/// Control characters are flattened so a title can never break the one-line
/// contract; tabs and quotes are not interpreted by a terminal that reads this
/// output.
pub fn window_line(info: &WindowInfo) -> String {
    let title = flatten(&info.title);
    let app = info
        .app_id
        .as_deref()
        .map(flatten)
        .unwrap_or_else(|| "-".to_owned());
    format!(
        "id={id} title=\"{title}\" app={app} role={role:?} size={width}x{height} \
         primary={primary} focused={focused} fullscreen={fullscreen} \
         sources=0x{sources:02x} overlays={overlays}",
        id = info.id,
        role = info.role,
        width = info.width,
        height = info.height,
        primary = info.primary,
        focused = info.focused,
        fullscreen = info.fullscreen,
        sources = info.sources.bits(),
        overlays = info.has_overlays,
    )
}

/// Replace control characters with spaces, keeping the line one line.
fn flatten(text: &str) -> String {
    text.chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect()
}

/// Rebuild the session's catalog and selection at a new profile.
///
/// A `ClientSession`'s profile is fixed for its lifetime, and the host ties the
/// negotiated profile to the handshake. A window that commits a new buffer size
/// retires the host's session and expects a subscribe at the new size, so this
/// copies the catalog into a fresh session (the same metadata the host already
/// sent), selects the window again and replaces the old view. The wire hello is
/// untouched; this never greets the host twice.
fn reselect_at(
    session: &mut ClientSession,
    catalog: &[WindowInfo],
    profile: ClientProfile,
    window: WindowId,
) -> anyhow::Result<Vec<ClientOutput>> {
    let mut fresh = ClientSession::new(profile);
    for info in catalog {
        let envelope = ControlMessage::WindowOpened(info.clone()).encode()?;
        let mut bytes = Vec::new();
        encode_envelope(&mut bytes, &envelope)?;
        fresh
            .handle(ClientInput::ControlBytes(bytes))
            .context("replaying the catalog into a resized session")?;
    }
    let outputs = fresh.select(window);
    *session = fresh;
    Ok(outputs)
}

/// Whether `a` is newer than `b` in wrapping `frame_seq` space.
///
/// Sequence numbers are 32-bit and wrap. Comparing as signed differences puts
/// `0` after `u32::MAX` and treats a late packet from the previous frame as
/// old instead of "4 billion frames away". Half the space is the horizon, as
/// usual: the client never has that many frames in flight.
fn is_newer(a: u32, b: u32) -> bool {
    a.wrapping_sub(b) as i32 > 0
}

/// Whether a host refusal means this presented window can never show a picture.
///
/// A refusal tied to the selected window ends it: the host will send no frames
/// for a subscription it just retired, so waiting is a black window forever.
/// A handshake refusal names no window (there was none to name) but retires the
/// session just the same. A refusal of something else — an impossible bitrate,
/// say — leaves the route alone and is only logged.
fn refusal_closes_window(status: Option<&HostRefusal>, selected: Option<WindowId>) -> bool {
    let Some(status) = status else {
        return false;
    };
    // A catalogued window the compositor has no complete buffer for is a
    // retryable state, not the end of the presentation: the window stays open
    // and can be subscribed again when a buffer appears. Closing here would
    // turn an unmap or an import failure into a dead client.
    if status.refusal.code() == CAPTURE_UNAVAILABLE {
        return false;
    }
    match status.window {
        Some(window) => selected == Some(window),
        None => status.refusal.retires_subscription(),
    }
}

/// The message a refusal closes the window with, if it closes it.
///
/// Kept separate from the logging in [`notice_refusal`] so the decision and the
/// text handed to the caller are the same function the test exercises.
fn refusal_close_message(
    status: Option<&HostRefusal>,
    selected: Option<WindowId>,
) -> Option<String> {
    let status = status?;
    refusal_closes_window(Some(status), selected).then(|| status.message.clone())
}

/// Notice a refusal the session has not reported before.
///
/// Returns the message when the refusal ends the window, so the caller can log
/// it as the reason; a refusal that leaves the route alone is logged here and
/// `None` is returned. `seen` is the previous value, so an unchanged status is
/// not reported again on every poll.
fn notice_refusal(
    session: &ClientSession,
    seen: &mut Option<HostRefusal>,
    selected: Option<WindowId>,
) -> Option<String> {
    let status = session.last_status()?;
    if seen.as_ref().is_some_and(|previous| previous == status) {
        return None;
    }
    *seen = Some(status.clone());
    let message = refusal_close_message(Some(status), selected);
    if message.is_none() {
        tracing::warn!(
            code = status.refusal.code(),
            message = %status.message,
            "the v4 host refused a request; the stream is unaffected"
        );
    }
    message
}

/// Whether a frame carries a FEC shape this 2A assembler cannot place.
///
/// Without a FEC extension, `packet_count` is `K`: every packet is a data
/// packet. With one, `packet_count` is `K + R` and indices `>= K` are repair
/// packets, which this slot-by-index assembler cannot tell apart from data.
/// 2A sends neither, so a frame shaped that way is dropped instead of being
/// filled forever or concatenated with parity bytes. Plan 3's FEC reassembly
/// replaces this.
fn frame_is_fec_shaped(header: &MediaHeader, extensions: &[u8]) -> bool {
    if header.is_repair() {
        return true;
    }
    if extensions.is_empty() {
        return false;
    }
    read_tlvs(extensions)
        .ok()
        .is_some_and(|tlvs| find_tlv(&tlvs, FEC_EXT_TAG).is_some())
}

/// Puts one frame's datagrams back together.
///
/// The host cuts each encoded frame to the media MTU, so a keyframe is many
/// datagrams and the decoder needs the access unit whole. One frame is in
/// flight per stream; a newer `frame_seq` retires the older one, because a
/// client that fell behind wants the freshest picture rather than a complete
/// stale one.
///
/// Out-of-order delivery means a datagram from an older frame can arrive after
/// a newer one has started. That late datagram is ignored: it must not reset
/// the newer frame's slots or deliver a picture the client has moved past. The
/// newest accepted sequence and the last delivered unit are tracked per stream
/// with a wrapping comparison, so duplicates of a delivered frame are dropped
/// rather than sent to the decoder twice.
///
/// Public because it is the client half of the split/reassembly seam: the
/// host's end-to-end test feeds the datagrams a real host sent through this
/// exact code, so a packetisation change and a reassembly change cannot drift
/// apart while both unit tests stay green.
#[derive(Default)]
pub struct FrameAssembler {
    streams: HashMap<StreamId, StreamAssembly>,
}

#[derive(Default)]
struct StreamAssembly {
    /// The frame currently collecting packets, if any.
    in_flight: Option<PartialFrame>,
    /// The newest `frame_seq` accepted for this stream.
    newest_seq: Option<u32>,
    /// The last `frame_seq` handed to the decoder. Anything at or behind this
    /// is a duplicate and is dropped.
    last_delivered: Option<u32>,
}

struct PartialFrame {
    seq: u32,
    packets: Vec<Option<Vec<u8>>>,
    received: usize,
    bytes: usize,
}

impl FrameAssembler {
    /// Abandon whatever frame is being assembled for `stream`.
    ///
    /// Used when 2A cannot place a frame (a repair packet or an FEC-shaped
    /// header): the slots would otherwise wait for packets that will never
    /// arrive, and a later packet of the same frame would look like progress.
    fn discard(&mut self, stream: StreamId) {
        if let Some(state) = self.streams.get_mut(&stream) {
            state.in_flight = None;
        }
    }

    /// Add one datagram, returning the whole frame when it is complete.
    pub fn push(&mut self, header: &MediaHeader, data: &[u8]) -> Option<Vec<u8>> {
        let seq = header.frame_seq;
        let index = usize::from(header.packet_index);
        let count = usize::from(header.packet_count);
        let state = self.streams.entry(header.stream_id).or_default();

        // 2A guard. The host sends no FEC: every packet is a data packet and
        // `packet_count` is K, not K+R. A repair packet is therefore not a
        // piece of an access unit — concatenating it would corrupt the picture
        // — and a FEC-shaped frame is dropped rather than filling K slots
        // forever. Plan 3's FEC reassembly replaces this guard.
        if header.is_repair() {
            tracing::warn!(
                stream = header.stream_id,
                seq,
                "v4: repair packet in a 2A stream; dropping the frame"
            );
            state.in_flight = None;
            return None;
        }

        // A duplicate of a unit already shown, or a datagram from an older
        // frame, is not progress. `<= last_delivered` in wrapping order.
        if let Some(delivered) = state.last_delivered
            && !is_newer(seq, delivered)
        {
            return None;
        }
        // An older frame's late datagram must not touch the newer frame that
        // owns the slots.
        if let Some(newest) = state.newest_seq
            && is_newer(newest, seq)
        {
            return None;
        }

        let starts_new = state
            .in_flight
            .as_ref()
            .is_none_or(|frame| is_newer(seq, frame.seq));
        if starts_new {
            state.newest_seq = Some(seq);
            state.in_flight = Some(PartialFrame {
                seq,
                packets: vec![None; count],
                received: 0,
                bytes: 0,
            });
        }

        let frame = state.in_flight.as_mut()?;
        // A repeat of the current sequence that disagrees about the frame's
        // shape is malformed; it cannot share slots with what is in flight.
        if frame.seq != seq || frame.packets.len() != count {
            return None;
        }
        if index >= frame.packets.len() || frame.packets[index].is_some() {
            return None;
        }
        if frame.bytes + data.len() > MAX_FRAME_BYTES {
            tracing::warn!(
                stream = header.stream_id,
                seq,
                "v4: frame exceeds the reassembly cap; dropping it"
            );
            state.in_flight = None;
            return None;
        }
        frame.packets[index] = Some(data.to_vec());
        frame.received += 1;
        frame.bytes += data.len();
        if frame.received != frame.packets.len() {
            return None;
        }

        let frame = state.in_flight.take()?;
        state.last_delivered = Some(seq);
        let mut unit = Vec::with_capacity(frame.bytes);
        for packet in frame.packets {
            unit.extend_from_slice(&packet?);
        }
        Some(unit)
    }
}

/// Start a v4 session in the app's open window.
///
/// The decoder is the same one the v2 path builds, fed from this module's
/// reassembler. There is no second decode stack, no second surface and no
/// second window: only the transport differs.
pub fn spawn_v4_session(config: V4SessionConfig, app: &mut NestriApp) -> anyhow::Result<()> {
    let Some(window) = app.window.clone() else {
        bail!("--v4 needs an open window");
    };
    let Some(renderer) = app.renderer.as_mut() else {
        bail!("--v4 needs the renderer to have been created");
    };
    let profile = profile_for(&config)?;
    let selected = config.window;
    let ticket = config.ticket.clone();

    // The decoder's input is whole access units, exactly as the v2 receiver's
    // reassembler produces them. Depth 64 is the v2 path's depth against a
    // burst, not against a frame.
    let (encoded_video_tx, encoded_video_rx) = mpsc::channel::<(Vec<u8>, VideoCodec)>(64);
    let (idr_tx, idr_rx) = mpsc::channel::<()>(1);

    let video_decode_handle = nesrecon::spawn_video_decode(
        encoded_video_rx,
        idr_tx,
        renderer.shared_decode_device(),
        // A live session keeps newest-wins: a dropped frame is the right answer
        // under load, and this is not a measurement run.
        nesrecon::Delivery::Newest,
    )?;

    // A decoded frame landing is what asks for a redraw, as in the v2 path.
    {
        let window = window.clone();
        let _ = video_decode_handle
            .frame_rx
            .waker()
            .set(Box::new(move || window.request_redraw()));
    }

    let stop = app.stop_signal.clone();
    // The decoder's own counters, so the session loop can report decoded frames
    // per second rather than inferring them from what it submitted.
    let decode_counts = video_decode_handle.frame_counts.clone();
    let task = app._runtime.spawn(run_session(
        ticket,
        profile,
        config.clone(),
        encoded_video_tx,
        idr_rx,
        stop,
        window,
        decode_counts,
    ));

    *app.stream_codec.blocking_lock() = Some(match selected {
        Some(window) => format!("{} (v4 window {window})", codec_name(config.codec)),
        None => format!("{} (v4, no window)", codec_name(config.codec)),
    });
    if let Some(previous) = app.video_decode_handle.take() {
        previous.stop();
    }
    app.video_decode_handle = Some(video_decode_handle);
    app.v4_handle = Some(V4SessionHandle { task });
    tracing::info!(
        codec = codec_name(config.codec),
        kbps = config.bitrate_kbps,
        window = selected,
        "v4 session starting"
    );
    Ok(())
}

/// What this client has received, what it decoded and what it dropped.
///
/// Sampled once a second and logged at info. A run needs numbers — frames per
/// second, datagrams, bytes, decoded frames — rather than a picture on screen,
/// and nothing else in the slice prints them: the v4 core and the decoder
/// publish the counts and the presentation used to leave them unread.
#[derive(Default)]
struct Counters {
    /// Totals read from the session at the last sample, so a line can report a
    /// rate rather than a running total.
    datagrams: u64,
    bytes: u64,
    frames: u64,
    ignored: u64,
    /// The decoder's own counts, read from the handle the decode thread owns.
    decoded: u64,
    overwritten: u64,
    discarded: u64,
    /// Totals this loop owns: units handed to the decoder, and the ones it lost.
    submitted: u64,
    refused: u64,
    fec_shaped: u64,
    /// The values already reported, for the deltas of the loop-owned totals.
    reported_submitted: u64,
    reported_refused: u64,
    reported_fec: u64,
}

impl Counters {
    /// One line a second: what arrived, what was decoded, what was dropped.
    ///
    /// `received_fps` is the session's count of distinct `frame_seq` values on
    /// the assigned stream, which is what the wire delivered. `decoded_fps` is
    /// frames the decoder published, from the decoder's own counter. The two
    /// differ by frames still being reassembled, frames refused by the decoder
    /// channel when it is behind, and units the decoder discarded.
    fn log(
        &mut self,
        session: &ClientSession,
        decode: &nesrecon::FrameCounts,
        selected: Option<WindowId>,
    ) {
        let stream = selected
            .and_then(|window| session.subscription(window))
            .and_then(|subscription| subscription.stream);
        let (datagrams, bytes, frames) = stream
            .and_then(|stream| session.stream(stream))
            .map(|state| (state.datagrams, state.bytes, state.frames))
            .unwrap_or_default();
        let ignored = session.ignored_media_datagrams();

        let (decoded, overwritten, discarded) =
            (decode.decoded(), decode.dropped(), decode.discarded());

        tracing::info!(
            received_fps = frames.saturating_sub(self.frames),
            datagrams_per_s = datagrams.saturating_sub(self.datagrams),
            bytes_per_s = bytes.saturating_sub(self.bytes),
            decoded_fps = decoded.saturating_sub(self.decoded),
            submitted_fps = self.submitted.saturating_sub(self.reported_submitted),
            decoder_overwritten = overwritten.saturating_sub(self.overwritten),
            decoder_discarded = discarded.saturating_sub(self.discarded),
            decoder_channel_full = self.refused.saturating_sub(self.reported_refused),
            fec_shaped_dropped = self.fec_shaped.saturating_sub(self.reported_fec),
            ignored_datagrams = ignored.saturating_sub(self.ignored),
            frames_total = frames,
            datagrams_total = datagrams,
            bytes_total = bytes,
            decoded_total = decoded,
            "v4 counters"
        );

        self.datagrams = datagrams;
        self.bytes = bytes;
        self.frames = frames;
        self.ignored = ignored;
        self.decoded = decoded;
        self.overwritten = overwritten;
        self.discarded = discarded;
        self.reported_submitted = self.submitted;
        self.reported_refused = self.refused;
        self.reported_fec = self.fec_shaped;
    }
}

/// Drive one v4 connection until it closes or the app stops.
///
/// Control flows one way and media the other: the transport owns the wire, the
/// session owns selection and assignment, and this loop is the only place they
/// meet. Selection, a re-selection after a resize or close, and a decoder
/// keyframe request are the control this slice originates.
async fn run_session(
    ticket: NestriTicket,
    profile: ClientProfile,
    config: V4SessionConfig,
    encoded_tx: mpsc::Sender<(Vec<u8>, VideoCodec)>,
    mut idr_rx: mpsc::Receiver<()>,
    app_stop: Arc<AtomicBool>,
    window: Arc<Window>,
    decode_counts: Arc<nesrecon::FrameCounts>,
) {
    let mut client = match V4Client::connect(&ticket, profile).await {
        Ok(client) => client,
        Err(error) => {
            tracing::error!("v4 session could not connect: {error:#}");
            app_stop.store(true, Ordering::SeqCst);
            window.request_redraw();
            return;
        }
    };

    let explicit = config.window_explicit;
    let mut selected = config.window;
    let mut last_status: Option<HostRefusal> = None;

    // Selection is intent, not a round trip: if the catalog has not arrived yet
    // the core emits the subscribe when the window opens, and the transport
    // writes it. The hello went out inside `connect`, at the size the discovery
    // connection found for this window.
    match selected {
        Some(selected_window) => {
            if let Err(error) = select_window(&mut client, selected_window).await {
                tracing::error!("v4 subscribe: {error:#}");
                app_stop.store(true, Ordering::SeqCst);
                window.request_redraw();
                return;
            }
            tracing::info!(window = selected_window, "v4 window selected");
        }
        // The brief's no-primary case: the window stays open, and nothing is
        // subscribed. A later catalog change is reported but cannot invent a
        // selection the user did not make.
        None => tracing::warn!(
            "the host's catalog has no primary window; leaving the window open without a subscription"
        ),
    }
    if let Some(message) = notice_refusal(&client.session, &mut last_status, selected) {
        tracing::error!(
            message = %message,
            "the v4 host refused the subscription; closing the window"
        );
        app_stop.store(true, Ordering::SeqCst);
        window.request_redraw();
        return;
    }

    // A refusal is a status, not an event: the transport applies it while
    // `next` is waiting for media, and the host keeps the connection open. A
    // poll is the only way to notice it without waiting for frames that will
    // never come. This tick changes no rate, FEC or profile decision; it only
    // observes the session's own last status.
    let mut status_tick = tokio::time::interval(Duration::from_millis(100));
    status_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // The first tick completes immediately; consume it before waiting.
    status_tick.tick().await;

    // One line a second of what the client actually received. The interval and
    // the status poll are independent: this one changes no decision, it only
    // reports the counters the session already keeps.
    let mut counters = Counters::default();
    let mut counters_tick = tokio::time::interval(Duration::from_secs(1));
    counters_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // The first tick completes immediately; consume it before waiting.
    counters_tick.tick().await;

    let mut assembler = FrameAssembler::default();
    let mut announced_stream: Option<StreamId> = None;
    // Warn once per stream, not once per datagram.
    let mut fec_shaped_streams: HashSet<StreamId> = HashSet::new();
    let mut skipped_streams: HashSet<StreamId> = HashSet::new();

    'session: loop {
        if app_stop.load(Ordering::Relaxed) {
            return;
        }
        tokio::select! {
            _ = status_tick.tick() => {
                if let Some(message) = notice_refusal(&client.session, &mut last_status, selected) {
                    tracing::error!(
                        message = %message,
                        "the v4 host refused the window; closing"
                    );
                    break 'session;
                }
            }
            _ = counters_tick.tick() => {
                counters.log(&client.session, &decode_counts, selected);
            }
            idr = idr_rx.recv() => {
                if idr.is_none() {
                    tracing::info!("the v4 decoder is gone; ending the session");
                    break 'session;
                }
                let stream = selected
                    .and_then(|window| client.session.subscription(window))
                    .and_then(|subscription| subscription.stream);
                if let Some(selected_window) = selected
                    && let Some(output) = keyframe_request(selected_window, stream)
                    && let Err(error) = client.send(vec![output]).await
                {
                    tracing::warn!("v4 keyframe request: {error:#}");
                    break 'session;
                }
                if let Some(message) = notice_refusal(&client.session, &mut last_status, selected) {
                    tracing::error!(
                        message = %message,
                        "the v4 host refused the window; closing"
                    );
                    break 'session;
                }
            }
            event = client.next() => {
                if let Some(message) = notice_refusal(&client.session, &mut last_status, selected) {
                    tracing::error!(
                        message = %message,
                        "the v4 host refused the window; closing"
                    );
                    break 'session;
                }
                match event {
                    Ok(V4Event::Frame { stream, header, data, extensions, .. }) => {
                        // 2A has no repair packets and no FEC extension. A
                        // frame shaped that way cannot be slotted by index
                        // alone; drop it rather than fill slots that will
                        // never arrive or concatenate parity into the unit.
                        if frame_is_fec_shaped(&header, &extensions) {
                            if fec_shaped_streams.insert(stream) {
                                tracing::warn!(
                                    stream,
                                    seq = header.frame_seq,
                                    "v4: frame carries repair/FEC metadata; 2A cannot \
                                     place it, dropping the frame"
                                );
                            }
                            counters.fec_shaped += 1;
                            assembler.discard(stream);
                            continue 'session;
                        }
                        let descriptor = client
                            .session
                            .stream(stream)
                            .map(|state| &state.descriptor);
                        // The descriptor's codec is the only honest decoder
                        // choice. An id this build does not know is skipped:
                        // decoding the bytes under the CLI codec would show
                        // noise rather than a picture.
                        let Some(codec) = descriptor.and_then(codec_of_descriptor) else {
                            let codec_id = descriptor.and_then(|descriptor| match descriptor {
                                StreamDescriptor::Video(video) => Some(video.codec_id),
                                StreamDescriptor::Audio(_) => None,
                            });
                            if skipped_streams.insert(stream) {
                                tracing::error!(
                                    stream,
                                    ?codec_id,
                                    "v4: stream codec is unknown to this build; \
                                     skipping its frames"
                                );
                            }
                            continue 'session;
                        };
                        if announced_stream != Some(stream) {
                            announced_stream = Some(stream);
                            tracing::info!(
                                stream,
                                codec = codec_name(codec),
                                "v4 stream assigned"
                            );
                        }
                        if let Some(unit) = assembler.push(&header, &data) {
                            match encoded_tx.try_send((unit, codec)) {
                                Ok(()) => counters.submitted += 1,
                                // Newest-wins: a full channel means the decoder
                                // is behind, and the next frame is fresher.
                                Err(mpsc::error::TrySendError::Full(_)) => counters.refused += 1,
                                Err(mpsc::error::TrySendError::Closed(_)) => {
                                    tracing::info!("the v4 decoder is gone; ending the session");
                                    break 'session;
                                }
                            }
                        }
                    }
                    Ok(V4Event::Catalog(message)) => match message {
                        // A resize is a new picture size for the window this
                        // client is presenting. The host has already retired the
                        // old session; re-subscribe at the new size so the next
                        // assignment matches the buffer that produced the change.
                        ControlMessage::WindowChanged(info) if selected == Some(info.id) => {
                            let current = client.session.profile().clone();
                            if current.width != info.width || current.height != info.height {
                                let resized = match profile_at(&config, info.width, info.height) {
                                    Ok(profile) => profile,
                                    Err(error) => {
                                        tracing::error!(window = info.id, "v4 resize: {error:#}");
                                        break 'session;
                                    }
                                };
                                let catalog: Vec<WindowInfo> =
                                    client.session.catalog().iter().cloned().collect();
                                match reselect_at(&mut client.session, &catalog, resized, info.id) {
                                    Ok(outputs) => {
                                        if let Err(error) = client.send(outputs).await {
                                            tracing::error!("v4 resize subscribe: {error:#}");
                                            break 'session;
                                        }
                                        tracing::info!(
                                            window = info.id,
                                            width = info.width,
                                            height = info.height,
                                            "the selected window resized; re-subscribed at the new buffer size"
                                        );
                                        assembler = FrameAssembler::default();
                                        announced_stream = None;
                                        fec_shaped_streams.clear();
                                        skipped_streams.clear();
                                        last_status = None;
                                    }
                                    Err(error) => {
                                        tracing::error!("v4 resize: {error:#}");
                                        break 'session;
                                    }
                                }
                            } else {
                                tracing::debug!(
                                    window = info.id,
                                    "the selected window's metadata changed; its picture size did not"
                                );
                            }
                        }
                        // A closed selected window ends this stream. With an
                        // explicit `--window`, the user asked for that window
                        // and only that window, so the run exits. Without one,
                        // follow the host's new primary hint if it has one.
                        ControlMessage::WindowClosed(id) if selected == Some(id) => {
                            tracing::warn!(window = id, "the selected window closed");
                            if explicit {
                                break 'session;
                            }
                            let catalog: Vec<WindowInfo> =
                                client.session.catalog().iter().cloned().collect();
                            match choose_window(&catalog, None) {
                                Some(next) => {
                                    let Some(next_info) =
                                        catalog.iter().find(|info| info.id == next)
                                    else {
                                        tracing::error!(
                                            window = next,
                                            "the new primary window is not in the catalog"
                                        );
                                        break 'session;
                                    };
                                    let resized =
                                        match profile_at(&config, next_info.width, next_info.height) {
                                            Ok(profile) => profile,
                                            Err(error) => {
                                                tracing::error!("v4 re-select: {error:#}");
                                                break 'session;
                                            }
                                        };
                                    match reselect_at(&mut client.session, &catalog, resized, next) {
                                        Ok(outputs) => {
                                            if let Err(error) = client.send(outputs).await {
                                                tracing::error!(
                                                    "v4 re-select subscribe: {error:#}"
                                                );
                                                break 'session;
                                            }
                                            selected = Some(next);
                                            tracing::info!(
                                                window = next,
                                                "re-selected the host's primary window"
                                            );
                                            assembler = FrameAssembler::default();
                                            announced_stream = None;
                                            fec_shaped_streams.clear();
                                            skipped_streams.clear();
                                            last_status = None;
                                        }
                                        Err(error) => {
                                            tracing::error!("v4 re-select: {error:#}");
                                            break 'session;
                                        }
                                    }
                                }
                                None => {
                                    tracing::warn!("no primary window remains; closing");
                                    break 'session;
                                }
                            }
                        }
                        other => tracing::debug!(?other, "v4 catalog event"),
                    },
                    // 2B has no audio; a datagram for it is not this slice's.
                    Ok(V4Event::Audio { .. }) => {}
                    Ok(V4Event::Closed) => {
                        tracing::info!("the v4 session closed by the host");
                        break 'session;
                    }
                    Err(error) => {
                        tracing::error!("v4 session: {error:#}");
                        break 'session;
                    }
                }
            }
        }
    }

    // A clean end (host closed, or the decoder went away) closes the window the
    // same way the stop signal does; the idle redraw notices within a frame
    // floor.
    app_stop.store(true, Ordering::SeqCst);
    window.request_redraw();
}

#[cfg(test)]
mod tests {
    use super::*;
    use nesprotocol::v4::codec::{CODEC_ID_AV1, CODEC_ID_H264, CODEC_ID_H265, CODEC_ID_PYROWAVE};
    use nesprotocol::v4::fec::{FEC_SCHEME_RS, FecParams};
    use nesprotocol::v4::media::{StreamDescriptor, VideoStreamDescriptor, encode_fec_extension};

    fn video(codec_id: u16) -> StreamDescriptor {
        StreamDescriptor::Video(VideoStreamDescriptor {
            stream_id: 7,
            window: V4_WINDOW,
            session_id: 1,
            codec_id,
            bit_depth: 8,
            chroma: 0,
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_kbps: 10_000,
            fec: FecParams {
                scheme_id: FEC_SCHEME_RS,
                data_packets: 1,
                repair_packets: 0,
                group: 0,
            },
        })
    }

    fn header(seq: u32, index: u16, count: u16) -> MediaHeader {
        MediaHeader {
            version: nesprotocol::v4::media::MEDIA_VERSION,
            kind: nesprotocol::v4::media::MediaKind::Video,
            flags: 0,
            reserved: 0,
            stream_id: 7,
            frame_seq: seq,
            packet_index: index,
            packet_count: count,
            sent_us: 0,
            ext_len: 0,
        }
    }

    fn no_frame_in_flight(assembler: &FrameAssembler) -> bool {
        assembler
            .streams
            .values()
            .all(|state| state.in_flight.is_none())
    }

    fn catalog_window(id: WindowId, primary: bool) -> WindowInfo {
        WindowInfo {
            id,
            title: format!("window {id}"),
            app_id: None,
            role: nesprotocol::v4::control::WindowRole::Regular,
            width: 1280,
            height: 720,
            focused: false,
            fullscreen: false,
            primary,
            sources: nesprotocol::v4::control::CaptureSources::COMPOSITOR,
            has_overlays: false,
        }
    }

    /// An explicit choice is the caller's, even when another window carries the
    /// host's primary hint.
    #[test]
    fn an_explicit_window_wins_over_the_primary_hint() {
        let catalog = vec![catalog_window(10, true), catalog_window(7, false)];
        assert_eq!(choose_window(&catalog, Some(7)), Some(7));
    }

    /// An explicit id the host did not catalogue is never replaced by the
    /// primary: the caller must be told its window is not there.
    #[test]
    fn an_explicit_window_missing_from_the_catalog_selects_nothing() {
        let catalog = vec![catalog_window(10, true)];
        assert_eq!(choose_window(&catalog, Some(9)), None);
    }

    /// With no explicit id, only the primary hint can choose a window. An empty
    /// catalog or a catalog with no primary selects nothing.
    #[test]
    fn no_primary_and_no_explicit_window_selects_nothing() {
        assert_eq!(choose_window(&[], None), None);
        assert_eq!(choose_window(&[catalog_window(10, false)], None), None);
        assert_eq!(
            choose_window(&[catalog_window(10, false), catalog_window(11, true)], None),
            Some(11),
            "the primary entry is selected when there is one"
        );
    }

    #[test]
    fn v4_codec_ids_map_to_nesrecon_codecs_including_pyrowave() {
        assert_eq!(codec_from_v4_id(CODEC_ID_H264), Some(VideoCodec::H264));
        assert_eq!(codec_from_v4_id(CODEC_ID_H265), Some(VideoCodec::H265));
        assert_eq!(codec_from_v4_id(CODEC_ID_AV1), Some(VideoCodec::AV1));
        assert_eq!(
            codec_from_v4_id(CODEC_ID_PYROWAVE),
            Some(VideoCodec::PyroWave),
            "the id is registered even though 2A never selects it"
        );
        assert_eq!(codec_from_v4_id(0), None, "zero names no codec");
        assert_eq!(codec_from_v4_id(5), None);
    }

    /// The codec the decoder is fed must come from the stream descriptor the
    /// host assigned, not from the command line default.
    #[test]
    fn a_frame_output_carries_the_expected_codec() {
        assert_eq!(
            codec_of_descriptor(&video(CODEC_ID_H265)),
            Some(VideoCodec::H265)
        );
        assert_eq!(
            codec_of_descriptor(&video(CODEC_ID_AV1)),
            Some(VideoCodec::AV1)
        );
        assert_eq!(
            codec_of_descriptor(&video(CODEC_ID_PYROWAVE)),
            Some(VideoCodec::PyroWave)
        );
        assert_eq!(
            codec_of_descriptor(&video(9)),
            None,
            "an unknown descriptor codec is skipped, never guessed"
        );
    }

    /// A decoder that has no keyframe asks for one; the request travels on the
    /// control stream and names the assigned stream.
    #[test]
    fn a_keyframe_request_is_emitted_when_the_decoder_has_no_keyframe() {
        assert_eq!(
            keyframe_request(V4_WINDOW, Some(9)),
            Some(ClientOutput::RequestKeyframe {
                window: V4_WINDOW,
                stream: 9
            })
        );
        assert_eq!(
            keyframe_request(V4_WINDOW, None),
            None,
            "nothing can be asked for before the host assigns a stream"
        );
    }

    /// A frame split across datagrams reaches the decoder as one access unit,
    /// in packet order, even when the pieces arrive out of order.
    #[test]
    fn split_datagrams_reassemble_into_one_access_unit() {
        let mut assembler = FrameAssembler::default();
        assert_eq!(assembler.push(&header(1, 0, 3), b"abc"), None);
        assert_eq!(assembler.push(&header(1, 2, 3), b"ghi"), None);
        assert_eq!(
            assembler.push(&header(1, 1, 3), b"def"),
            Some(b"abcdefghi".to_vec()),
            "the pieces are joined by packet index, not arrival order"
        );
        assert!(no_frame_in_flight(&assembler));
    }

    /// A newer frame retires an incomplete older one: a client that fell behind
    /// wants the freshest picture, not a stale one it can no longer complete.
    #[test]
    fn a_newer_frame_retires_an_incomplete_one() {
        let mut assembler = FrameAssembler::default();
        assert_eq!(assembler.push(&header(1, 0, 3), b"abc"), None);
        assert_eq!(
            assembler.push(&header(2, 0, 1), b"new"),
            Some(b"new".to_vec())
        );
        assert!(no_frame_in_flight(&assembler));
    }

    /// The regression: packet 0 of sequence 1 arrives after sequence 2 has
    /// begun. It must not reset the newer frame's slots; sequence 2 still
    /// completes, and is delivered exactly once.
    #[test]
    fn a_late_packet_from_an_older_frame_does_not_disturb_the_newer_one() {
        let mut assembler = FrameAssembler::default();
        // Sequence 1 starts, but only in the wrong order: packet 1 first.
        assert_eq!(assembler.push(&header(1, 1, 2), b"b"), None);
        // Sequence 2 begins while sequence 1 is incomplete.
        assert_eq!(assembler.push(&header(2, 0, 2), b"c"), None);
        // Packet 0 of the older sequence arrives late.
        assert_eq!(
            assembler.push(&header(1, 0, 2), b"a"),
            None,
            "an older sequence must not restart the in-flight frame"
        );
        // Sequence 2 completes with its own packets, in index order.
        assert_eq!(assembler.push(&header(2, 1, 2), b"d"), Some(b"cd".to_vec()));
        // And a repeat of it is not shown twice.
        assert_eq!(assembler.push(&header(2, 1, 2), b"d"), None);
        assert_eq!(assembler.push(&header(2, 0, 2), b"c"), None);
        assert!(no_frame_in_flight(&assembler));
    }

    /// 2A has no repair packets. A repair packet is not a piece of an access
    /// unit, so it abandons the frame rather than being concatenated into it.
    #[test]
    fn a_repair_packet_is_refused_rather_than_assembled() {
        let mut assembler = FrameAssembler::default();
        assert_eq!(assembler.push(&header(1, 0, 2), b"a"), None);
        let mut repair = header(1, 1, 2);
        repair.flags = nesprotocol::v4::media::FLAG_FEC_REPAIR;
        assert_eq!(assembler.push(&repair, b"parity"), None);
        assert!(
            no_frame_in_flight(&assembler),
            "the frame is abandoned, not completed with parity in it"
        );
    }

    /// A FEC extension makes `packet_count` K+R, which the 2A slot-by-index
    /// assembler cannot place. Such a frame is recognised and dropped.
    #[test]
    fn a_frame_with_a_fec_extension_is_not_treated_as_all_data() {
        let mut extension = Vec::new();
        encode_fec_extension(
            &mut extension,
            &FecParams {
                scheme_id: FEC_SCHEME_RS,
                data_packets: 2,
                repair_packets: 1,
                group: 1,
            },
        );
        assert!(
            frame_is_fec_shaped(&header(1, 0, 3), &extension),
            "the count includes a repair packet the assembler cannot identify"
        );
        assert!(!frame_is_fec_shaped(&header(1, 0, 2), &[]));
    }

    /// A refusal tied to the selected window ends it; one about something else
    /// leaves the route alone.
    #[test]
    fn a_refusal_for_the_selected_window_closes_it() {
        let refused = HostRefusal {
            refusal: nesclient::v4::Refusal::EncoderRefused,
            message: "the layer encodes H.264; the profile asked for H.265".to_owned(),
            window: Some(V4_WINDOW),
        };
        assert!(refusal_closes_window(Some(&refused), Some(V4_WINDOW)));
        assert_eq!(
            refusal_close_message(Some(&refused), Some(V4_WINDOW)),
            Some(refused.message.clone()),
            "the message is what the window is closed with"
        );

        let other_window = HostRefusal {
            refusal: nesclient::v4::Refusal::UnknownWindow,
            message: "no such window".to_owned(),
            window: Some(2),
        };
        assert!(!refusal_closes_window(Some(&other_window), Some(V4_WINDOW)));

        // A handshake refusal names no window because there was none, but the
        // session is over all the same.
        let handshake = HostRefusal {
            refusal: nesclient::v4::Refusal::UnsupportedWireVersion,
            message: "wire version 9 is not this host's".to_owned(),
            window: None,
        };
        assert!(refusal_closes_window(Some(&handshake), Some(V4_WINDOW)));

        // A refusal that leaves the route working does not close anything.
        let retarget = HostRefusal {
            refusal: nesclient::v4::Refusal::InvalidBitrate,
            message: "zero is not a bitrate".to_owned(),
            window: None,
        };
        assert!(!refusal_closes_window(Some(&retarget), Some(V4_WINDOW)));
        assert!(!refusal_closes_window(None, Some(V4_WINDOW)));
        assert!(
            !refusal_closes_window(Some(&refused), None),
            "nothing selected means no window refusal can close it"
        );

        // A window with no complete compositor buffer is not a dead session:
        // the catalog entry stays and a later buffer can be subscribed again.
        let no_source = HostRefusal {
            refusal: nesclient::v4::Refusal::Other(CAPTURE_UNAVAILABLE),
            message: "the window has no committed buffer".to_owned(),
            window: Some(V4_WINDOW),
        };
        assert!(
            !refusal_closes_window(Some(&no_source), Some(V4_WINDOW)),
            "CAPTURE_UNAVAILABLE leaves the presentation open for a retry"
        );
    }
}
