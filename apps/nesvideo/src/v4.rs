//! `nesvideo --v4`: one selected window, presented from the v4 client
//! transport.
//!
//! The v2 path in [`crate`] receives reassembled access units from
//! `nesclient::spawn_receiver`; the v4 path owns its own transport. This module
//! is the seam between them: it keeps the window, surface and decoder the app
//! already owns, and adds a v4 session driver beside the v2 receiver rather
//! than a second decoder stack.
//!
//! Plan 3C adds the session audio mix: the driver adopts the descriptor from a
//! windowless assignment and routes Opus packets to one playback task. The
//! decoder, device depth rules and resampling are the v2 client's
//! (`nesclient::spawn_audio_decode_frames`); there is no volume, mute, audio UI
//! or A/V synchronization here.
//!
//! The mix is one stream for the whole host, not one per window: a
//! multi-window run opens one connection per window, and the host would fan
//! the same mix out to every connection that advertised stereo. Exactly one
//! presenter is therefore the audio owner (`V4SessionConfig::audio_owner`);
//! its profile advertises stereo and it opens the one sink, while every other
//! presenter and the catalog connection advertise `0` and are assigned no
//! audio at all. Ownership does not move if that window closes: the run has no
//! audio until relaunch, rather than a second sink starting behind the first.
//!
//! Plan 2B is one client and a real multi-window catalog, but still one
//! presented window. The catalog is discovered before the streaming connection
//! is opened, because a v4 profile is fixed at the handshake and must match the
//! chosen window's committed buffer size. `--list-windows` prints that catalog
//! and exits without subscribing; an explicit `--window` wins over the host's
//! primary hint, and an explicit id the host does not catalogue is an error
//! rather than a silent fallback.
//!
//! No overlay or lobby here: those are the v2 slice's. The video decoder is the
//! same [`nesrecon::spawn_video_decode`] the v2 path uses, so the picture
//! pipeline and its counters are not forked.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Context, bail};
use nesclient::NestriTicket;
use nesclient::v4::{
    ClientInput, ClientOutput, ClientSession, HostRefusal, InputMessage, V4Client, V4Event,
};
use nesprotocol::v4::codec::{CODEC_ID_AV1, CODEC_ID_H264, CODEC_ID_H265, CODEC_ID_PYROWAVE};
use nesprotocol::v4::control::{AUDIO_LAYOUT_STEREO, ClientProfile, ControlMessage, WindowInfo};
use nesprotocol::v4::errors::{CAPTURE_UNAVAILABLE, PROFILE_LOCKED};
use nesprotocol::v4::ids::{StreamId, WindowId};
use nesprotocol::v4::input::{CONTROL_RELEASE_RELEASED, KeyAction, PointerKind};
use nesprotocol::v4::media::{FEC_EXT_TAG, MediaHeader, StreamDescriptor};
use nesprotocol::v4::wire::{encode_envelope, find_tlv, read_tlvs};
use nesrecon::VideoCodec;
use tokio::sync::mpsc;
use winit::window::Window;

use crate::NestriApp;
use crate::audio::V4Audio;
use crate::multi::input::ControlUi;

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
/// first gap after a catalog message is the end of the snapshot. A host with no
/// windows sends nothing at all; a quiet gap after the hello is the only
/// observable signal that its catalog is empty, so an open, quiet connection is
/// `Complete(empty)` while a link that is still producing entries is not.
const CATALOG_QUIET: Duration = Duration::from_secs(1);

/// How long a catalog that keeps producing entries may take before it is
/// considered truncated.
///
/// This is the total budget, not the gap: a catalog still arriving at this
/// point is `Deadline`, never a silently short list.
const CATALOG_WAIT: Duration = Duration::from_secs(3);

/// How long a close waits for the driver to finish before detaching it.
///
/// A driver in a stalled dial checks stop only between attempts, so joining it
/// unbounded would hold the winit thread for the dial's own timeouts. Two
/// seconds is longer than a drained queue needs and short enough that a close
/// still feels immediate; the queued `Finish` survives the detach.
pub(crate) const FINISH_WAIT: Duration = Duration::from_secs(2);

/// How many times a discovery or streaming dial is retried.
const DIAL_ATTEMPTS: usize = 3;

/// The backoff before the next dial. It grows by one step per attempt.
const DIAL_BACKOFF: Duration = Duration::from_millis(200);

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
    /// Whether this connection is the run's one audio owner.
    ///
    /// Only an owner advertises stereo, so only an owner is assigned the
    /// session mix and opens a playback sink. A multi-window run has exactly
    /// one owner: with more than one, the host fans the same mix out to every
    /// owner and they all play it at once. Single-window is always the owner.
    pub audio_owner: bool,
}

impl V4SessionConfig {
    /// The audio layouts this connection advertises at the handshake.
    ///
    /// Zero for a non-owner: the host assigns audio only to a profile whose
    /// mask includes stereo, so a non-owner is never sent the mix. It still
    /// receives its video, which does not depend on the audio mask.
    pub(crate) fn audio_layouts(&self) -> u16 {
        if self.audio_owner {
            AUDIO_LAYOUT_STEREO
        } else {
            0
        }
    }
}

/// The running v4 session, kept so shutdown can stop it.
///
/// `next` is cancellation-safe (Task 5), so ending the driver cannot tear a
/// control frame; `finish` asks it to drain its queue and close the connection.
/// It never aborts the task, because aborting would discard queued key-ups and
/// a `ControlReleased`.
///
/// The command sender is the app's only way into the driver: input events and
/// lease messages are queued in order here and written by the one task that
/// owns the transport. The queue is unbounded so a burst can never drop a
/// release; the event loop only queues a bounded amount of real input.
pub struct V4SessionHandle {
    /// Kept to own the driver's lifetime; dropping it detaches and never
    /// aborts, so a queued `Finish` still drains. `None` once a close has
    /// waited for the driver, so a second shutdown cannot join it twice.
    task: Option<tokio::task::JoinHandle<()>>,
    commands: mpsc::UnboundedSender<SessionCommand>,
    /// Commands sent but not yet taken by the driver, for [`command_fits`].
    /// The queue itself is unbounded so releases cannot fail to enqueue.
    queued: Arc<AtomicUsize>,
    /// The picture size this session is committed to, packed by
    /// [`pack_picture_size`]. `0` is unknown. The driver publishes it on the
    /// selected `WindowChanged` and on every reprofile, so the shell maps
    /// pointer input into the picture the renderer actually letterboxes.
    picture_size: Arc<AtomicU64>,
    /// The window the driver currently presents, or `0` for none. It starts at
    /// the launch-time selection and follows a later primary, so the app's
    /// `ControlUi` addresses the live window rather than the one on the
    /// command line.
    selected_window: Arc<AtomicU64>,
}

/// Pack a committed picture size into one atomic word. Zero dimensions are
/// unknown, never a real picture.
pub(crate) fn pack_picture_size(width: u32, height: u32) -> u64 {
    if width == 0 || height == 0 {
        return 0;
    }
    (u64::from(width) << 32) | u64::from(height)
}

/// Unpack what [`pack_picture_size`] wrote. `None` means the picture is not
/// known yet, and pointer input must not assume the surface is the picture.
pub(crate) fn unpack_picture_size(packed: u64) -> Option<(u32, u32)> {
    if packed == 0 {
        return None;
    }
    Some(((packed >> 32) as u32, packed as u32))
}

/// One command for a session driver, in arrival order.
///
/// A single ordered queue is deliberate: key-ups, button-ups and
/// `ControlReleased` must reach the host even when a frame or a full bounded
/// channel would otherwise delay them. `Finish` is always last and makes the
/// driver drain everything before it and close the connection.
///
/// The queue is unbounded so a release is never dropped, but ordinary input is
/// capped by [`command_fits`]: motion is the first to go (a stale position),
/// then non-release keys/buttons behind a hard limit. Releases, lease messages
/// and `Finish` always pass, so a close can never lose its ups.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionCommand {
    /// One keyboard or pointer event for this presenter's remote window.
    Input(InputMessage),
    /// One lease message. `ControlGranted` is local bookkeeping only (the host
    /// already sent it); the others are written on the control stream.
    Control(ControlMessage),
    /// Stop after every earlier command has been applied, then close.
    Finish,
}

/// How many ordinary input events may wait before new motion is dropped.
const MAX_QUEUED_MOTION: usize = 64;

/// The hard cap for non-release input. Releases and lease messages ignore it.
const MAX_QUEUED_INPUT: usize = 512;

/// Whether one more command fits at `queued` entries.
///
/// Releases (a key-up or button-up), lease messages and `Finish` always fit:
/// they are the state the host must not miss. Ordinary input fits below its
/// cap, and motion — a position that the next motion replaces — below a much
/// smaller one.
fn command_fits(queued: usize, command: &SessionCommand) -> bool {
    let SessionCommand::Input(input) = command else {
        return true;
    };
    match input {
        InputMessage::Key(key) if key.action == KeyAction::Up => true,
        InputMessage::Pointer(pointer) if pointer.kind == PointerKind::ButtonUp => true,
        InputMessage::Pointer(pointer) if pointer.kind == PointerKind::Motion => {
            queued < MAX_QUEUED_MOTION
        }
        InputMessage::Key(_) | InputMessage::Pointer(_) => queued < MAX_QUEUED_INPUT,
    }
}

impl V4SessionHandle {
    /// Ask the driver to drain its queue, close the connection and exit.
    ///
    /// Deliberately not an abort: a close that aborts loses the releases and
    /// the `ControlReleased` queued just before it, leaving the host's lease
    /// held until its idle timeout.
    pub fn finish(&self) {
        let _ = self.send_command(SessionCommand::Finish);
    }

    /// Wait for a queued `Finish` to drain and the driver to close.
    ///
    /// The app owns the process: once the event loop exits the runtime is
    /// dropped, which would abort the driver with the releases and `Finish`
    /// still queued. A close that is about to exit the loop must wait here so
    /// the host actually receives them.
    ///
    /// The wait is bounded. The driver can still be inside a dial (several QUIC
    /// connects with their own timeouts) and only checks stop between
    /// attempts, so an unbounded join would freeze the winit thread for much
    /// longer than a close should take. After [`FINISH_WAIT`] the task is
    /// detached so the close continues; a driver that has already spent the
    /// close budget in a dial does not get to hold the UI hostage. Its queue
    /// stays valid for as long as the runtime does.
    pub fn wait_finished(&mut self) {
        let Some(task) = self.task.take() else {
            return;
        };
        // `block_in_place` needs a multi-thread runtime; the app has one. If it
        // is called from a test's current-thread runtime there is no worker to
        // hand off, so the task is detached rather than panicking.
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        if handle.runtime_flavor() != tokio::runtime::RuntimeFlavor::MultiThread {
            return;
        }
        let finished = tokio::task::block_in_place(|| {
            handle.block_on(async { tokio::time::timeout(FINISH_WAIT, task).await.is_ok() })
        });
        if !finished {
            tracing::warn!(
                timeout = ?FINISH_WAIT,
                "the session driver was still dialing at close; detaching it instead of blocking the event loop"
            );
        }
    }

    /// Send `Finish` and wait for the driver to drain it.
    pub fn finish_and_wait(mut self) {
        self.finish();
        self.wait_finished();
    }

    /// The window the driver currently presents, if any.
    ///
    /// `None` means the catalog was empty or the followed window closed and no
    /// primary has replaced it. A zero id is never a real window.
    pub fn selected_window(&self) -> Option<WindowId> {
        let selected = self.selected_window.load(Ordering::Relaxed);
        (selected != 0).then_some(selected)
    }

    /// End the session gracefully.
    ///
    /// Kept for the single-window path, whose shutdown used to abort. It now
    /// has the same ordered-drain meaning as [`Self::finish`].
    pub fn stop(&self) {
        self.finish();
    }

    /// Queue one command for the driver. `false` only when the driver is gone
    /// or [`command_fits`] sheds an ordinary input event under pressure; a
    /// release, lease message or `Finish` is always accepted.
    pub fn send_command(&self, command: SessionCommand) -> bool {
        let queued = self.queued.load(Ordering::Relaxed);
        if !command_fits(queued, &command) {
            return false;
        }
        // Count before enqueueing, so the driver can never take the command
        // and decrement before the send is counted.
        self.queued.fetch_add(1, Ordering::Relaxed);
        if self.commands.send(command).is_err() {
            note_taken(&self.queued);
            return false;
        }
        true
    }

    /// The picture this session is committed to, read at event time.
    ///
    /// `None` means the committed size is not known yet: a pointer event must
    /// not be mapped against the surface instead, because the renderer
    /// letterboxes and the two rectangles differ.
    pub fn picture_size(&self) -> Option<(u32, u32)> {
        unpack_picture_size(self.picture_size.load(Ordering::Relaxed))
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
/// is answered by the host rather than silently downgraded. Crate-visible so a
/// multi-window presenter can name its `presenter_profile` codec id.
pub(crate) fn v4_id_from_codec(codec: VideoCodec) -> u16 {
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
/// the profile is rebuilt rather than carried across the change. The audio
/// mask follows `config.audio_owner`, so a re-subscribe never starts or stops
/// advertising the mix.
fn profile_at(config: &V4SessionConfig, width: u32, height: u32) -> anyhow::Result<ClientProfile> {
    checked_profile(
        v4_id_from_codec(config.codec),
        width,
        height,
        config.bitrate_kbps,
        config.audio_layouts(),
    )
}

/// The profile for a codec id at a picture size, after the v4 policy checks.
///
/// [`profile_at`] and the multi-window presenter's `presenter_profile` both
/// come through here, so the single-window and per-window paths refuse the same
/// profiles: PyroWave (the host cannot produce it yet), a zero bitrate target,
/// and a window with no committed picture size. The last is an error rather
/// than a default, because a negotiated size that disagrees with the window it
/// presents would show the wrong picture. `profile_parts` then builds the
/// fields, so neither path can drift into a different profile shape.
pub(crate) fn checked_profile(
    codec_id: u16,
    width: u32,
    height: u32,
    bitrate_kbps: u32,
    audio_layouts: u16,
) -> anyhow::Result<ClientProfile> {
    let Some(codec) = codec_from_v4_id(codec_id) else {
        bail!("v4 codec id {codec_id} is not one this build knows");
    };
    if codec == VideoCodec::PyroWave {
        bail!(
            "--v4 cannot select PyroWave: the v4 host refuses that profile until \
             v4 PyroWave framing exists"
        );
    }
    if bitrate_kbps == 0 {
        bail!("a v4 bitrate target of zero names no budget");
    }
    if width == 0 || height == 0 {
        bail!(
            "the selected v4 window has no picture size ({width}x{height}); \
             the host catalog has not committed a buffer for it"
        );
    }
    Ok(profile_parts(
        codec_id,
        width,
        height,
        bitrate_kbps,
        audio_layouts,
    ))
}

/// The profile fields at a validated picture size, with no policy.
///
/// [`profile_at`] applies the v4 rules here (no PyroWave, no zero bitrate or
/// picture) and the multi-window presenter's `presenter_profile` supplies a
/// planned window's size; both build their profile from this one function, so
/// the single-window and per-window paths cannot drift into different fields.
///
/// `audio_layouts` is the caller's capability mask, not this function's
/// choice: a non-owner connection passes `0` and is therefore never assigned
/// the session mix. The catalog connection passes `0` for the same reason.
pub(crate) fn profile_parts(
    codec_id: u16,
    width: u32,
    height: u32,
    bitrate_kbps: u32,
    audio_layouts: u16,
) -> ClientProfile {
    ClientProfile {
        codec_id,
        bit_depth: 8,
        chroma: 0,
        width,
        height,
        fps: V4_FPS,
        initial_bitrate_kbps: bitrate_kbps,
        audio_layouts,
    }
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

/// How a catalog read ended.
///
/// The wire has no "catalog complete" marker, so the end is observed: a quiet
/// gap after the replay, a close, a refusal, or the total deadline. Keeping the
/// outcome distinct is what stops an early close or a typed `Error` being
/// mistaken for a valid empty catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogSettle {
    /// A quiet gap ended the snapshot. `entries` may be empty.
    Complete,
    /// The connection closed before the snapshot had a quiet gap.
    ClosedEarly,
    /// Entries were still arriving when the total budget expired.
    Deadline,
    /// The control stream failed or the host sent a typed `Error`.
    Error,
}

/// The catalog one connection produced and how it ended.
#[derive(Debug, Clone)]
pub struct CatalogSnapshot {
    /// How the read ended.
    pub settle: CatalogSettle,
    /// The catalog entries the client accepted, in id order.
    pub entries: Vec<WindowInfo>,
    /// The last typed refusal the host sent, if any.
    pub last_status: Option<HostRefusal>,
}

/// The entries of a catalog that actually settled.
///
/// Only `Complete` with no typed refusal is a valid snapshot; an early close, a
/// deadline, a stream failure or a host `Error` is returned with the reason so
/// `--list-windows` cannot exit 0 on an empty list that was never observed.
pub fn catalog_entries(snapshot: &CatalogSnapshot) -> anyhow::Result<&[WindowInfo]> {
    match (snapshot.settle, snapshot.last_status.as_ref()) {
        (CatalogSettle::Complete, None) => Ok(&snapshot.entries),
        (_, Some(status)) => bail!(
            "the v4 host refused the catalog request ({}): {}",
            status.refusal.code(),
            status.message
        ),
        (CatalogSettle::ClosedEarly, None) => {
            bail!("the v4 host closed the catalog connection before its catalog settled")
        }
        (CatalogSettle::Deadline, None) => bail!(
            "the v4 host's catalog did not settle within {} seconds; the list would be truncated",
            CATALOG_WAIT.as_secs()
        ),
        (CatalogSettle::Error, None) => {
            bail!("the v4 catalog control stream failed before the catalog settled")
        }
    }
}

/// Whether a dial should be retried instead of treated as a real refusal.
///
/// A connection that closes before any catalog event and with no typed status
/// reaches this client as an early close: the host may still be starting, or it
/// may have dropped this connection. Both are transient; a typed Error or a
/// settled catalog is not.
fn should_retry_dial(snapshot: &CatalogSnapshot, attempt: usize) -> bool {
    attempt < DIAL_ATTEMPTS
        && snapshot.settle == CatalogSettle::ClosedEarly
        && snapshot.entries.is_empty()
        && snapshot.last_status.is_none()
}

/// Choose the window the streaming connection should present.
///
/// The returned [`WindowInfo`] is the connection's own replay, not the earlier
/// discovery entry: its committed picture is what a Subscribe has to name. The
/// caller compares that picture with the profile it planned before subscribing.
fn chosen_from_streaming_catalog(
    snapshot: &CatalogSnapshot,
    requested: Option<WindowId>,
) -> anyhow::Result<Option<WindowInfo>> {
    let entries = catalog_entries(snapshot)?;
    let chosen = choose_window(entries, requested);
    if let Some(window) = requested
        && chosen.is_none()
    {
        bail!(
            "window {window} is not in the streaming connection's catalog; \
             {} window(s) are present",
            entries.len()
        );
    }
    Ok(chosen.and_then(|window| entries.iter().find(|info| info.id == window).cloned()))
}

/// The replayed picture a presenter must re-dial at, if it differs from the
/// profile's planned size.
///
/// The plan snapshot is only a statement of intent; the streaming connection's
/// catalog replay is the authority. Returning the replayed size lets the
/// supervisor rebuild the session config and profile before any Subscribe is
/// sent at a stale size. `None` for an unplanned size or a matching replay.
pub(crate) fn replay_picture_mismatch(
    window_size: Option<(u32, u32)>,
    info: &WindowInfo,
) -> Option<(u32, u32)> {
    let (width, height) = window_size?;
    ((width, height) != (info.width, info.height)).then_some((info.width, info.height))
}

/// Report a fatal selection failure and exit the process.
///
/// This runs after the window is open, so the app loop cannot return a non-zero
/// status itself. An explicit window that vanished, or a streaming catalog that
/// never settled, is a startup error: exit with the reason instead of leaving a
/// black window waiting for a subscribe that cannot come.
fn exit_selection_error(error: anyhow::Error) -> ! {
    tracing::error!("v4 window selection: {error:#}");
    std::process::exit(1);
}

/// The primary this client would follow, or nothing when the choice is explicit.
fn followed_selection(catalog: &[WindowInfo], explicit: bool) -> Option<WindowId> {
    if explicit {
        None
    } else {
        choose_window(catalog, None)
    }
}

/// Read the host's catalog and leave the connection.
///
/// This is the discovery half of a selection, and the whole of
/// `--list-windows`: the client says hello, reads the catalog burst the host
/// replays, and closes without subscribing and without starting a decoder. A
/// separate connection is deliberate — a v4 profile is fixed at the handshake,
/// and the streaming connection must greet the host with the chosen window's
/// committed buffer size.
///
/// A connection that closes before any catalog event is retried with a short
/// backoff; the returned snapshot still says how the final attempt ended, so the
/// caller never mistakes it for an empty catalog.
pub async fn fetch_catalog(
    ticket: &NestriTicket,
    codec: VideoCodec,
    bitrate_kbps: u32,
) -> anyhow::Result<CatalogSnapshot> {
    let mut last_snapshot = None;
    let mut last_error = None;
    for attempt in 1..=DIAL_ATTEMPTS {
        match fetch_catalog_once(ticket, codec, bitrate_kbps).await {
            Ok(snapshot) => {
                if should_retry_dial(&snapshot, attempt) {
                    tracing::warn!(
                        attempt,
                        "the v4 catalog connection closed before any catalog event; retrying"
                    );
                    last_snapshot = Some(snapshot);
                    tokio::time::sleep(DIAL_BACKOFF * attempt as u32).await;
                    continue;
                }
                return Ok(snapshot);
            }
            Err(error) => {
                if attempt == DIAL_ATTEMPTS {
                    return Err(error);
                }
                tracing::warn!(attempt, "the v4 catalog dial failed; retrying: {error:#}");
                last_error = Some(error);
                tokio::time::sleep(DIAL_BACKOFF * attempt as u32).await;
            }
        }
    }
    if let Some(snapshot) = last_snapshot {
        return Ok(snapshot);
    }
    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("the v4 catalog dial never ran")))
}

/// One discovery dial and its settle outcome.
async fn fetch_catalog_once(
    ticket: &NestriTicket,
    codec: VideoCodec,
    bitrate_kbps: u32,
) -> anyhow::Result<CatalogSnapshot> {
    let config = V4SessionConfig {
        ticket: ticket.clone(),
        codec,
        bitrate_kbps,
        window: None,
        window_explicit: false,
        window_size: None,
        // A discovery connection subscribes to nothing and must never be
        // offered the mix: it is a read-only dial, not the run's audio owner.
        audio_owner: false,
    };
    let profile = profile_for(&config)?;
    let mut client = V4Client::connect(ticket, profile)
        .await
        .context("could not read the v4 host's window catalog")?;
    let snapshot = settle_catalog(&mut client).await;
    client.close().await;
    Ok(snapshot)
}

/// Dial the streaming connection and read its catalog replay.
///
/// A connection that closes before replaying anything is retried the same way
/// discovery is. The returned snapshot is the streaming catalog, which is the
/// authority for whether an explicit window still exists.
async fn dial_streaming(
    ticket: &NestriTicket,
    profile: ClientProfile,
) -> anyhow::Result<(V4Client, CatalogSnapshot)> {
    let mut last_error = None;
    for attempt in 1..=DIAL_ATTEMPTS {
        let mut client = match V4Client::connect(ticket, profile.clone()).await {
            Ok(client) => client,
            Err(error) => {
                if attempt == DIAL_ATTEMPTS {
                    return Err(error);
                }
                tracing::warn!(attempt, "the v4 streaming dial failed; retrying: {error:#}");
                last_error = Some(error);
                tokio::time::sleep(DIAL_BACKOFF * attempt as u32).await;
                continue;
            }
        };
        let snapshot = settle_catalog(&mut client).await;
        if should_retry_dial(&snapshot, attempt) {
            tracing::warn!(
                attempt,
                "the v4 host closed the streaming connection before its catalog; retrying"
            );
            client.close().await;
            tokio::time::sleep(DIAL_BACKOFF * attempt as u32).await;
            continue;
        }
        return Ok((client, snapshot));
    }
    Err(last_error.unwrap_or_else(|| {
        anyhow::anyhow!(
            "the v4 host closed the streaming connection before its catalog \
             after {DIAL_ATTEMPTS} attempts"
        )
    }))
}

/// Wait for the host's catalog snapshot to finish arriving.
///
/// The host replays every open window immediately after the accepted hello and
/// sends nothing to mark the end, so the end is a quiet gap. A connection that
/// is open and quiet with no catalog is `Complete(empty)`; a connection that
/// closes is `ClosedEarly`; a typed `Error` is `Error`; a catalog still arriving
/// at [`CATALOG_WAIT`] is `Deadline`, never a short `Complete`.
async fn settle_catalog(client: &mut V4Client) -> CatalogSnapshot {
    let deadline = tokio::time::Instant::now() + CATALOG_WAIT;
    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return catalog_snapshot(client, CatalogSettle::Deadline, None);
        }
        let wait = CATALOG_QUIET.min(deadline - now);
        match tokio::time::timeout(wait, client.next()).await {
            Ok(Ok(V4Event::Catalog(_))) => {}
            // The transport takes a host refusal from the session and delivers
            // it as its own event. It is a typed error, not a catalog entry;
            // carry its status into the snapshot so `catalog_entries` reports
            // the host's own code and message.
            Ok(Ok(V4Event::Refused(status))) => {
                return catalog_snapshot(client, CatalogSettle::Error, Some(status));
            }
            Ok(Ok(V4Event::Closed)) => {
                return catalog_snapshot(client, CatalogSettle::ClosedEarly, None);
            }
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                tracing::warn!(%error, "the v4 catalog control stream failed");
                return catalog_snapshot(client, CatalogSettle::Error, None);
            }
            // A quiet connection is a settled one. With no catalog event that is
            // a genuinely empty catalog; after events it is the end of the
            // burst. Total `Deadline` covers the case where events keep arriving.
            Err(_) => return catalog_snapshot(client, CatalogSettle::Complete, None),
        }
    }
}

/// The catalog currently held by the session, and how the read ended.
///
/// `last_status` is passed explicitly because the transport takes a refusal
/// from the session when it delivers it; the status is no longer readable from
/// `client.session` by the time the snapshot is built.
fn catalog_snapshot(
    client: &V4Client,
    settle: CatalogSettle,
    last_status: Option<HostRefusal>,
) -> CatalogSnapshot {
    let mut entries: Vec<WindowInfo> = client.session.catalog().iter().cloned().collect();
    entries.sort_by_key(|info| info.id);
    CatalogSnapshot {
        settle,
        entries,
        last_status,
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
pub(crate) fn is_newer(a: u32, b: u32) -> bool {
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
    // A re-subscribe refused with `PROFILE_LOCKED` means the host still holds
    // the profile of the session it was supposed to retire. Waiting cannot fix
    // that: no later frame can be negotiated on this connection.
    if status.refusal.code() == PROFILE_LOCKED {
        return true;
    }
    // A catalogued window the compositor has no complete buffer for is a
    // retryable state, not the end of the presentation: the subscription is
    // dropped by [`notice_refusal`], and a later catalog change re-subscribes.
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

/// Apply a refusal the session or transport has already taken.
///
/// This is the one place the client decides what a refusal does: a
/// `CAPTURE_UNAVAILABLE` suspends the subscription and keeps the window, a
/// fatal refusal returns its message for the caller to close with, and any
/// other refusal is logged and leaves the route alone. `notice_refusal` and
/// the `V4Event::Refused` arm both call it, so the transport's one-shot event
/// and any status still read from the session follow the same rules.
fn apply_refusal(
    session: &mut ClientSession,
    status: HostRefusal,
    selected: Option<WindowId>,
) -> Option<String> {
    if status.refusal.code() == CAPTURE_UNAVAILABLE {
        if let Some(window) = selected
            && session.suspend_subscription(window)
        {
            tracing::warn!(
                window,
                message = %status.message,
                "the host has no source for the selected window; subscription dropped \
                 until the next catalog change"
            );
        }
        return None;
    }
    let message = refusal_close_message(Some(&status), selected);
    if message.is_none() {
        tracing::warn!(
            code = status.refusal.code(),
            message = %status.message,
            "the v4 host refused a request; the stream is unaffected"
        );
    }
    message
}

/// Notice the next refusal the session has not yet consumed.
///
/// Returns the message when the refusal ends the window, so the caller can log
/// it as the reason; a refusal that leaves the route alone is logged here and
/// `None` is returned. The status is taken, not read: a poll with no new
/// refusal does nothing, so a sticky `CAPTURE_UNAVAILABLE` cannot suspend the
/// subscription again after the source has returned.
///
/// With the transport delivering refusals as [`V4Event::Refused`], this is the
/// fallback poll for a status not delivered as an event (and for the status
/// tick). It never double-applies an event refusal: the transport has already
/// taken that status, so this sees nothing.
fn notice_refusal(session: &mut ClientSession, selected: Option<WindowId>) -> Option<String> {
    let status = session.take_status()?;
    apply_refusal(session, status, selected)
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

/// Refuse a presenter whose session config names a different picture size than
/// the profile it dials.
///
/// [`start_presenter_session`] dials the passed `profile`; it never rebuilds
/// one from `config.window_size`. A config that disagreed would still govern a
/// later `WindowChanged` re-subscribe, silently moving the session to a size
/// the presenter did not choose, so the mismatch is refused up front. `None` is
/// the single-window default and is allowed: its profile was derived from that
/// same default.
pub(crate) fn check_presenter_picture(
    window_size: Option<(u32, u32)>,
    profile: &ClientProfile,
) -> anyhow::Result<()> {
    if let Some((width, height)) = window_size
        && (width != profile.width || height != profile.height)
    {
        bail!(
            "the presenter profile is {}x{} but its session config names {width}x{height}",
            profile.width,
            profile.height
        );
    }
    Ok(())
}

/// Refuse a presenter whose profile and session config disagree about audio.
///
/// [`start_presenter_session`] dials the passed `profile`; the driver then
/// decides whether to open a sink from `config.audio_owner`. A config that
/// said owner while the profile advertised no stereo would be assigned no mix
/// and play silence, and the reverse would let a second connection accept the
/// fan-out mix. Both are wiring bugs, so the mismatch is refused rather than
/// played out as silence or a duplicate sink.
pub(crate) fn check_presenter_audio(
    audio_owner: bool,
    profile: &ClientProfile,
) -> anyhow::Result<()> {
    let advertises_stereo = profile.audio_layouts & AUDIO_LAYOUT_STEREO != 0;
    if advertises_stereo != audio_owner {
        bail!(
            "the presenter profile {} stereo but its session config {} the audio owner",
            if advertises_stereo {
                "advertises"
            } else {
                "does not advertise"
            },
            if audio_owner {
                "names"
            } else {
                "does not name"
            }
        );
    }
    Ok(())
}

/// The live audio sink for this connection, if it is the audio owner.
///
/// A non-owner advertises no stereo, so the host assigns it no mix and a sink
/// here would be a second device playing nothing. Keeping the sink behind this
/// one decision is what bounds the process to one `V4Audio` at a time.
pub(crate) fn audio_sink(config: &V4SessionConfig) -> Option<V4Audio> {
    config.audio_owner.then(V4Audio::new)
}

/// The decoder and session one presented window owns.
///
/// The window and its renderer stay with the caller -- `NestriApp`, or a
/// multi-window presenter. A decoded frame wakes that window through the
/// decoder's waker, and the caller keeps the renderer for overlay and resize;
/// only the decode/session pair lives here, so there is no second decode stack.
///
/// Drop order is the owner's job. The decode thread and the session task share
/// the renderer's Vulkan device, so the owner must release every decoded
/// picture it still holds, then drop this pair before dropping the renderer
/// that owns the device. `V4SessionHandle` has no `Drop`: dropping it detaches
/// the task, and `session.finish()` is the explicit ordered drain that closes
/// the connection.
pub struct PresenterSession {
    /// The decode thread fed by this session.
    ///
    /// Declared before `session` so dropping the pair joins the decoder before
    /// the driver that feeds it goes away.
    pub decode: nesrecon::VideoDecodeHandle,
    /// The v4 transport task.
    pub session: V4SessionHandle,
    /// The one ordered queue into this presenter's driver. Input, lease
    /// messages and `Finish` share it, so a key-up or `ControlReleased` is
    /// never dropped by a full bounded channel.
    pub commands: mpsc::UnboundedSender<SessionCommand>,
    /// Host control frames (`ControlRequested`, `ControlGranted`,
    /// `ControlReleased`, `ControlRejected`, `InputRejected`) in arrival order.
    ///
    /// The driver forwards these without applying a grant: only the app knows
    /// whether the grant answers this presenter's request.
    pub control_events: mpsc::Receiver<ControlMessage>,
}

/// How many host control frames the app may have unread.
pub(crate) const CONTROL_EVENT_QUEUE: usize = 64;

impl V4SessionHandle {
    /// Wrap an already-spawned driver task and the command queue into it.
    ///
    /// A multi-window presenter runs its own supervisor around [`run_session`];
    /// this lets it return the same handle type the single-window path uses so
    /// shutdown is one `finish()` call either way.
    pub(crate) fn from_task(
        task: tokio::task::JoinHandle<()>,
        commands: mpsc::UnboundedSender<SessionCommand>,
        queued: Arc<AtomicUsize>,
        picture_size: Arc<AtomicU64>,
        selected_window: Arc<AtomicU64>,
    ) -> Self {
        Self {
            task: Some(task),
            commands,
            queued,
            picture_size,
            selected_window,
        }
    }
}

/// The decoder and channels one presenter owns.
///
/// Split from the session driver so a supervisor can re-dial: the decoder (and
/// its encoded-unit channel) survives a failed connection, while each attempt
/// borrows the keyframe receiver. Explicit fields rather than a tuple so a
/// caller cannot confuse the two channels.
pub(crate) struct PresenterDecoder {
    /// The decode thread fed by every session attempt.
    pub decode: nesrecon::VideoDecodeHandle,
    /// The decoder's own counters, read by each session attempt.
    pub decode_counts: Arc<nesrecon::FrameCounts>,
    /// Encoded access units. One clone per attempt; the original stays alive so
    /// an attempt ending does not close the decoder's input.
    pub encoded: mpsc::Sender<(Vec<u8>, VideoCodec)>,
    /// Keyframe requests from the decoder. One attempt owns it at a time.
    pub idr: mpsc::Receiver<()>,
}

/// Build the decoder a presented window owns, with its channels.
///
/// Shared by the single-window path and the multi-window supervisor so both
/// feed the same decode stack. A decoded frame asks the caller's window for a
/// redraw through the decoder's waker; the caller keeps the window.
pub(crate) fn spawn_presenter_decoder(
    window: Arc<Window>,
    decode_device: Option<nesrecon::SharedVulkanDevice>,
) -> anyhow::Result<PresenterDecoder> {
    // The decoder's input is whole access units, exactly as the v2 receiver's
    // reassembler produces them. Depth 64 is the v2 path's depth against a
    // burst, not against a frame.
    let (encoded, encoded_rx) = mpsc::channel::<(Vec<u8>, VideoCodec)>(64);
    let (idr_tx, idr) = mpsc::channel::<()>(1);

    let decode = nesrecon::spawn_video_decode(
        encoded_rx,
        idr_tx,
        decode_device,
        // A live session keeps newest-wins: a dropped frame is the right answer
        // under load, and this is not a measurement run.
        nesrecon::Delivery::Newest,
    )?;

    // A decoded frame landing is what asks for a redraw, as in the v2 path.
    {
        let window = window.clone();
        let _ = decode
            .frame_rx
            .waker()
            .set(Box::new(move || window.request_redraw()));
    }

    let decode_counts = decode.frame_counts.clone();
    Ok(PresenterDecoder {
        decode,
        decode_counts,
        encoded,
        idr,
    })
}

/// Build the decoder and v4 session for one window.
///
/// `profile` is the exact profile this presenter dials. The helper never
/// derives a fallback size: a caller that planned a window must pass that
/// window's `presenter_profile`, and a `config.window_size` that disagrees with
/// it is refused rather than silently preferred. The caller keeps the window
/// and renderer; this returns only the pair that drives them. A decoded frame
/// only ever asks the caller's window for a redraw.
///
/// `fatal_on_selection_error` decides what a window that vanished between the
/// discovery and streaming catalogs does. The single-window app owns the whole
/// process, so it exits with the reason. A caller with siblings passes `false`
/// and gets a `SessionEnd::Terminal`; the multi-window supervisor
/// (`multi::presenter`) owns that policy and never exits the process.
pub fn start_presenter_session(
    config: V4SessionConfig,
    profile: ClientProfile,
    window: Arc<Window>,
    decode_device: Option<nesrecon::SharedVulkanDevice>,
    runtime: &tokio::runtime::Handle,
    stop: Arc<AtomicBool>,
    fatal_on_selection_error: bool,
) -> anyhow::Result<PresenterSession> {
    check_presenter_picture(config.window_size, &profile)?;
    check_presenter_audio(config.audio_owner, &profile)?;

    let PresenterDecoder {
        decode,
        decode_counts,
        encoded,
        idr,
    } = spawn_presenter_decoder(window.clone(), decode_device)?;

    let (commands_tx, commands_rx) = mpsc::unbounded_channel();
    let queued = Arc::new(AtomicUsize::new(0));
    let (control_event_tx, control_events) = mpsc::channel(CONTROL_EVENT_QUEUE);
    let picture_size = Arc::new(AtomicU64::new(
        config
            .window_size
            .map(|(width, height)| pack_picture_size(width, height))
            .unwrap_or(0),
    ));
    // The launch-time selection is the first value; the driver publishes every
    // later selection and a followed primary over it.
    let selected_window = Arc::new(AtomicU64::new(config.window.unwrap_or(0)));

    let task = runtime.spawn(drive_session(
        config,
        profile,
        encoded,
        idr,
        Some(commands_rx),
        queued.clone(),
        control_event_tx,
        picture_size.clone(),
        selected_window.clone(),
        stop,
        window,
        decode_counts,
        fatal_on_selection_error,
    ));

    Ok(PresenterSession {
        decode,
        session: V4SessionHandle::from_task(
            task,
            commands_tx.clone(),
            queued,
            picture_size,
            selected_window,
        ),
        commands: commands_tx,
        control_events,
    })
}

/// The control state for the single-window path's selected window.
///
/// A single-window client is one presenter, so it uses the same [`ControlUi`]
/// as a multi-window presenter: viewer by default, the local menu, the chord
/// and every held key. A session with no selected window has no remote id to
/// address input to, so it has no input state either.
pub(crate) fn single_window_control(config: &V4SessionConfig) -> Option<ControlUi> {
    config.window.map(ControlUi::new)
}

/// Rebuild the single-window control state when the driver's selection changes.
///
/// The launch-time `config.window` is only the first value: a followed primary
/// may select a window later, or replace one that closed. Held keys and the
/// lease belong to the old window, so the returned commands release them before
/// the new id is addressed. `None` means the driver has no window (an empty
/// initial catalog, or a followed window that closed), and clears the control
/// state. The bool is whether anything changed.
pub(crate) fn sync_control_window(
    control: &mut Option<ControlUi>,
    selected: Option<WindowId>,
    mode: crate::input::KeyMode,
) -> (Vec<SessionCommand>, bool) {
    if control.as_ref().map(ControlUi::window) == selected {
        return (Vec::new(), false);
    }
    let commands = match control.take() {
        Some(mut old) => crate::multi::app::release_commands(&mut old),
        None => Vec::new(),
    };
    *control = selected.map(|window| {
        let mut next = ControlUi::new(window);
        next.set_mode(mode);
        next
    });
    (commands, true)
}

/// Apply one host control frame to one presenter's control state.
///
/// Shared by a multi-window presenter and the single-window app, so a release,
/// refusal or relayed request means exactly the same thing in both. Grants are
/// deliberately absent: only the caller knows whether a grant answers a
/// request this control state made (see `multi::app::grant_intent`), and a
/// broadcast grant must not make a viewer a controller.
///
/// Returns every held input release and lease message the caller must queue,
/// in order. Nothing is sent here.
pub(crate) fn apply_control_event(
    control: &mut ControlUi,
    message: ControlMessage,
) -> Vec<SessionCommand> {
    let remote = control.window();
    let mut commands = Vec::new();
    match message {
        ControlMessage::ControlReleased { window, reason } if window == remote => {
            for release in control.lose_control() {
                commands.push(SessionCommand::Input(release));
            }
            tracing::info!(
                window = remote,
                reason,
                "the lease ended; released held input and returned to viewer"
            );
        }
        ControlMessage::ControlRequested {
            window,
            request_id,
            requester_label,
        } if window == remote => {
            if control.pending_request(request_id) {
                tracing::info!(
                    window = remote,
                    request_id,
                    requester = requester_label.as_deref().unwrap_or("another client"),
                    "control requested; the menu now offers grant or decline"
                );
            }
        }
        ControlMessage::ControlRejected {
            window,
            request_id,
            reason,
        } if window == remote => {
            for release in control.lose_control() {
                commands.push(SessionCommand::Input(release));
            }
            tracing::info!(
                window = remote,
                request_id,
                reason,
                "control request refused; back to viewer"
            );
        }
        ControlMessage::InputRejected { window, reason } if window == remote => {
            // The host says this client is not the window's controller (or its
            // lease is stale). That belief was wrong: drop local control and
            // release everything held rather than keep sending events the host
            // will refuse.
            if control.is_controller() {
                for release in control.lose_control() {
                    commands.push(SessionCommand::Input(release));
                }
                commands.push(SessionCommand::Control(ControlMessage::ControlReleased {
                    window,
                    reason: CONTROL_RELEASE_RELEASED,
                }));
            }
            tracing::warn!(
                window = remote,
                reason,
                "the host refused input; released control"
            );
        }
        other => tracing::debug!(?other, "unrelated control message"),
    }
    commands
}

/// Start a v4 session in the app's open window.
///
/// The decoder is the same one the v2 path builds, fed from this module's
/// reassembler. There is no second decode stack, no second surface and no
/// second window: only the transport differs. The wiring lives in
/// [`start_presenter_session`], which a multi-window presenter calls with its
/// own window and renderer.
///
/// The returned receiver carries every host control frame (`ControlGranted`,
/// `ControlReleased`, `ControlRequested`, `ControlRejected`, `InputRejected`).
/// The app drains it and applies a grant only when it answers a request its
/// own `ControlUi` made; the driver never applies one.
pub fn spawn_v4_session(
    config: V4SessionConfig,
    app: &mut NestriApp,
) -> anyhow::Result<mpsc::Receiver<ControlMessage>> {
    let Some(window) = app.window.clone() else {
        bail!("--v4 needs an open window");
    };
    let Some(renderer) = app.renderer.as_ref() else {
        bail!("--v4 needs the renderer to have been created");
    };
    let decode_device = renderer.shared_decode_device();
    let selected = config.window;
    let profile = profile_for(&config)?;

    let PresenterSession {
        decode,
        session,
        control_events,
        ..
    } = start_presenter_session(
        config.clone(),
        profile,
        window,
        decode_device,
        &app._runtime,
        app.stop_signal.clone(),
        // The single-window app owns the whole process: a vanished window is
        // a startup error with a non-zero exit, as before.
        true,
    )?;

    *app.stream_codec.blocking_lock() = Some(match selected {
        Some(window) => format!("{} (v4 window {window})", codec_name(config.codec)),
        None => format!("{} (v4, no window)", codec_name(config.codec)),
    });
    if let Some(previous) = app.video_decode_handle.take() {
        previous.stop();
    }
    app.video_decode_handle = Some(decode);
    app.v4_handle = Some(session);
    tracing::info!(
        codec = codec_name(config.codec),
        kbps = config.bitrate_kbps,
        window = selected,
        "v4 session starting"
    );
    Ok(control_events)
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

/// Forget everything keyed by the previous stream when a new subscription
/// replaces the old one.
fn reset_stream_state(
    assembler: &mut FrameAssembler,
    announced_stream: &mut Option<StreamId>,
    fec_shaped_streams: &mut HashSet<StreamId>,
    skipped_streams: &mut HashSet<StreamId>,
) {
    *assembler = FrameAssembler::default();
    *announced_stream = None;
    fec_shaped_streams.clear();
    skipped_streams.clear();
}

/// Re-subscribe a window at the picture size its catalog entry names.
///
/// The profile is fixed per session and per handshake, so a selected window's
/// new size, or a later primary after a close, is a fresh `ClientSession` with
/// the same catalog and a different profile. The returned outputs include the
/// one `Subscribe`.
fn activate_window(
    session: &mut ClientSession,
    catalog: &[WindowInfo],
    config: &V4SessionConfig,
    window: WindowId,
) -> anyhow::Result<Vec<ClientOutput>> {
    let info = catalog
        .iter()
        .find(|info| info.id == window)
        .with_context(|| format!("window {window} is not in the catalog"))?;
    let profile = profile_at(config, info.width, info.height)?;
    reselect_at(session, catalog, profile, window)
}

/// How one [`run_session`] attempt ended.
///
/// The single-window driver and the multi-window supervisor both need to know
/// whether an end is worth another dial. A missing explicit window and a host
/// refusal are terminal; a transport/dial failure or a clean connection close
/// is retryable; a replayed picture that disagrees with the planned one asks
/// for a re-dial at the replayed size before any Subscribe is sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SessionEnd {
    /// The caller's stop flag was set: the presenter is closing, not failing.
    Stopped,
    /// The connection failed at the transport/dial layer. `assigned` records
    /// whether this attempt had already been assigned a stream, which resets a
    /// supervisor's retry budget.
    Retryable { assigned: bool, reason: String },
    /// The streaming catalog replayed a different committed picture.
    Reprofile { width: u32, height: u32 },
    /// A failure another dial cannot fix.
    Terminal { reason: String },
}

/// Whether the stop flag may end the session.
///
/// A stop on its own is not an exit: the close path sets it after queueing the
/// releases, `ControlReleased` and `Finish`. Ending on stop plus an empty queue
/// would lose them if the driver looked between the stop and the enqueue. A
/// closed command channel is the only proof that nothing else can arrive.
fn stopped_with_no_more_commands(
    stop: &AtomicBool,
    commands: &Option<mpsc::UnboundedReceiver<SessionCommand>>,
) -> bool {
    stop.load(Ordering::Relaxed) && commands.is_none()
}

/// Wait on the command queue, forever when it is gone.
///
/// A closed queue means the app has no way to send any more; the branch must
/// then never fire rather than wake on a closed channel.
async fn recv_command(
    receiver: &mut Option<mpsc::UnboundedReceiver<SessionCommand>>,
    queued: &AtomicUsize,
) -> Option<SessionCommand> {
    let command = match receiver {
        Some(receiver) => receiver.recv().await,
        None => std::future::pending().await,
    };
    if command.is_some() {
        note_taken(queued);
    }
    command
}

/// Record that the driver took one queued command. Saturating: a sender that
/// bypassed [`V4SessionHandle::send_command`] cannot underflow the count.
fn note_taken(queued: &AtomicUsize) {
    let _ = queued.try_update(Ordering::Relaxed, Ordering::Relaxed, |queued| {
        Some(queued.saturating_sub(1))
    });
}

/// Apply one app lease message through the session, returning what to write.
///
/// The app never builds wire frames: a grant is recorded locally (the host
/// already sent it), a release and a decision use the same [`ClientSession`]
/// calls the single-window path uses, and anything else is passed through as
/// one control output. Every path returns outputs for the one writer.
fn control_outputs(session: &mut ClientSession, message: ControlMessage) -> Vec<ClientOutput> {
    match message {
        ControlMessage::ControlGranted { window, lease, .. } => {
            session.apply_input_grant(window, lease);
            Vec::new()
        }
        ControlMessage::ControlRequest { window } => session.request_control(window),
        ControlMessage::ControlReleased { window, .. } => session.release_control(window),
        ControlMessage::ControlDecision { request_id, accept } => {
            session.decide_control(request_id, accept)
        }
        other => vec![ClientOutput::Control(other)],
    }
}

/// Apply every queued command, in order, before the driver exits.
///
/// The presenter drops its decoder before the driver reads `Finish`, so the
/// decoder-gone arm can win the select. This drain is what still applies the
/// key-ups, `ControlReleased` and `Finish` in that case; the returned outputs
/// must be written before the connection closes. `Finish` sets `finished` so
/// the close path runs even though the loop exited for another reason.
fn drain_pending_commands(
    session: &mut ClientSession,
    commands: &mut Option<mpsc::UnboundedReceiver<SessionCommand>>,
    queued: &AtomicUsize,
    finished: &mut bool,
) -> Vec<ClientOutput> {
    let Some(receiver) = commands.as_mut() else {
        return Vec::new();
    };
    let mut outputs = Vec::new();
    loop {
        match receiver.try_recv() {
            Ok(command) => {
                note_taken(queued);
                match command {
                    SessionCommand::Input(input) => outputs.extend(session.send_input(input)),
                    SessionCommand::Control(message) => {
                        outputs.extend(control_outputs(session, message))
                    }
                    SessionCommand::Finish => {
                        *finished = true;
                        break;
                    }
                }
            }
            Err(mpsc::error::TryRecvError::Empty | mpsc::error::TryRecvError::Disconnected) => {
                break;
            }
        }
    }
    outputs
}

/// Close the transport gracefully when a `Finish` was drained.
///
/// Every exit that may have seen `Finish` goes through this, so the writer has
/// a chance to flush the queued releases before the connection drops.
async fn close_if_finished(client: V4Client, finished: bool) {
    if finished {
        // Bounded so a silent peer cannot hold the window open.
        let _ = tokio::time::timeout(Duration::from_secs(2), client.close()).await;
    }
}

/// Record the driver's current selection for the app. Zero is "no window".
fn publish_selection(selected_window: &AtomicU64, window: Option<WindowId>) {
    selected_window.store(window.unwrap_or(0), Ordering::Relaxed);
}

/// Drive one v4 connection until it closes or the app stops.
///
/// Control flows one way and media the other: the transport owns the wire, the
/// session owns selection and assignment, and this loop is the only place they
/// meet. Selection, a re-selection after a resize or close, and a decoder
/// keyframe request are the control this slice originates.
///
/// The attempt never sets the stop flag itself: it reports why it ended so the
/// single-window driver can close its app and the multi-window supervisor can
/// decide whether to re-dial. `config` is borrowed so a supervisor can correct
/// `window_size` between attempts.
pub(crate) async fn run_session(
    config: &V4SessionConfig,
    profile: ClientProfile,
    encoded_tx: mpsc::Sender<(Vec<u8>, VideoCodec)>,
    idr_rx: &mut mpsc::Receiver<()>,
    commands: &mut Option<mpsc::UnboundedReceiver<SessionCommand>>,
    queued: &AtomicUsize,
    control_events: mpsc::Sender<ControlMessage>,
    picture_size: &Arc<AtomicU64>,
    selected_window: &Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    _window: Arc<Window>,
    decode_counts: Arc<nesrecon::FrameCounts>,
    fatal_on_selection_error: bool,
) -> SessionEnd {
    if stop.load(Ordering::Relaxed) {
        return SessionEnd::Stopped;
    }
    let (mut client, snapshot) = match dial_streaming(&config.ticket, profile).await {
        Ok(dialed) => dialed,
        Err(error) => {
            return SessionEnd::Retryable {
                assigned: false,
                reason: format!("v4 session could not connect: {error:#}"),
            };
        }
    };
    // `Finish` may be queued before this attempt exits for any reason; the
    // post-loop drain and the pre-loop terminal paths both set it.
    let mut finished = false;

    let explicit = config.window_explicit;
    // The discovery snapshot chose the window; the streaming connection's own
    // replay is the authority. An explicit id that disappeared between the two
    // connections is an error, not a silent wait for a subscribe that cannot
    // come.
    let requested = if explicit { config.window } else { None };
    let chosen = match chosen_from_streaming_catalog(&snapshot, requested) {
        Ok(selected) => selected,
        Err(error) => {
            if fatal_on_selection_error {
                exit_selection_error(error);
            }
            // One presenter among siblings: this window cannot be presented,
            // but the process and the other windows must live. The supervisor
            // turns this terminal end into this presenter's own stop. Flush a
            // close that raced the dial before leaving.
            let drained =
                drain_pending_commands(&mut client.session, commands, queued, &mut finished);
            if !drained.is_empty() {
                let _ = client.send(drained).await;
            }
            close_if_finished(client, finished).await;
            return SessionEnd::Terminal {
                reason: format!("v4 window selection failed: {error:#}"),
            };
        }
    };

    // The replay, not the plan snapshot, names the picture this connection is
    // about to subscribe at. Re-dial rather than subscribe at a stale size.
    if let Some(info) = &chosen
        && let Some((width, height)) = replay_picture_mismatch(config.window_size, info)
    {
        tracing::info!(
            window = info.id,
            width,
            height,
            planned_width = config.window_size.map(|size| size.0),
            planned_height = config.window_size.map(|size| size.1),
            "the streaming catalog replayed a different picture; re-dialing at that size"
        );
        picture_size.store(pack_picture_size(width, height), Ordering::Relaxed);
        return SessionEnd::Reprofile { width, height };
    }

    // The replayed catalog is the authority for the picture this session is
    // subscribing at. Publish it before any pointer event can be mapped.
    if let Some(info) = &chosen {
        picture_size.store(
            pack_picture_size(info.width, info.height),
            Ordering::Relaxed,
        );
    }

    let mut selected = chosen.as_ref().map(|info| info.id);
    publish_selection(selected_window, selected);

    // Selection is intent, not a round trip: the streaming catalog has already
    // been read, so the core emits the subscribe immediately. Log success only
    // once the subscription really exists.
    match selected {
        Some(selected_window) => {
            if let Err(error) = select_window(&mut client, selected_window).await {
                return SessionEnd::Retryable {
                    assigned: false,
                    reason: format!("v4 subscribe: {error:#}"),
                };
            }
            if client.session.subscription(selected_window).is_some() {
                tracing::info!(window = selected_window, "v4 window selected");
            } else {
                let drained =
                    drain_pending_commands(&mut client.session, commands, queued, &mut finished);
                if !drained.is_empty() {
                    let _ = client.send(drained).await;
                }
                close_if_finished(client, finished).await;
                return SessionEnd::Terminal {
                    reason: format!(
                        "the streaming catalog has window {selected_window} but no Subscribe was emitted"
                    ),
                };
            }
        }
        None => tracing::warn!(
            "the host's catalog has no primary window; leaving the window open without a subscription"
        ),
    }
    if let Some(message) = notice_refusal(&mut client.session, selected) {
        let drained = drain_pending_commands(&mut client.session, commands, queued, &mut finished);
        if !drained.is_empty() {
            let _ = client.send(drained).await;
        }
        close_if_finished(client, finished).await;
        return SessionEnd::Terminal {
            reason: format!("the v4 host refused the subscription: {message}"),
        };
    }

    // A refusal is consumed once by `notice_refusal`; a later poll with no new
    // refusal does nothing. The tick changes no rate, FEC or profile decision;
    // it only observes the session's own next status.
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
    // The one playback sink, present only on the audio owner. A non-owner
    // advertised no stereo, so the host assigns it no mix; without this gate
    // every window would open a device and the same mix would play N times.
    let mut audio = audio_sink(config);
    // Whether this attempt was ever assigned a stream. A supervisor resets its
    // retry budget once frames have arrived; a connection that dies before any
    // assignment is still inside the same failure episode.
    let mut assigned = false;
    // Warn once per stream, not once per datagram.
    let mut fec_shaped_streams: HashSet<StreamId> = HashSet::new();
    let mut skipped_streams: HashSet<StreamId> = HashSet::new();

    let end = 'session: loop {
        // A stop with commands still queued is a close, not an abort: drain
        // the releases and `Finish` before ending. Only a closed command
        // channel proves no release or `Finish` can still arrive; an empty
        // queue at this instant is the race a close sets stop during.
        if stopped_with_no_more_commands(&stop, commands) {
            break 'session SessionEnd::Stopped;
        }
        tokio::select! {
            // Commands first: a queued key-up, `ControlReleased` or `Finish`
            // must beat a frame that happens to be ready in the same turn.
            biased;
            _ = status_tick.tick() => {
                if let Some(message) = notice_refusal(&mut client.session, selected) {
                    tracing::error!(
                        message = %message,
                        "the v4 host refused the window; closing"
                    );
                    break 'session SessionEnd::Terminal {
                        reason: format!("the v4 host refused the window: {message}"),
                    };
                }
            }
            _ = counters_tick.tick() => {
                counters.log(&client.session, &decode_counts, selected);
            }
            idr = idr_rx.recv() => {
                if idr.is_none() {
                    break 'session SessionEnd::Terminal {
                        reason: "the v4 decoder is gone".to_owned(),
                    };
                }
                let stream = selected
                    .and_then(|window| client.session.subscription(window))
                    .and_then(|subscription| subscription.stream);
                if let Some(selected_window) = selected
                    && let Some(output) = keyframe_request(selected_window, stream)
                    && let Err(error) = client.send(vec![output]).await
                {
                    break 'session SessionEnd::Retryable {
                        assigned,
                        reason: format!("v4 keyframe request: {error:#}"),
                    };
                }
                if let Some(message) = notice_refusal(&mut client.session, selected) {
                    tracing::error!(
                        message = %message,
                        "the v4 host refused the window; closing"
                    );
                    break 'session SessionEnd::Terminal {
                        reason: format!("the v4 host refused the window: {message}"),
                    };
                }
            }
            // Commands are selected beside the transport, never behind a
            // frame: a key press waits at most one ready arm, and a key-up or
            // `ControlReleased` is never dropped by a full bounded channel.
            // The app has already made the lease decision; the session only
            // checks that the window is selected.
            command = recv_command(commands, queued) => {
                match command {
                    Some(SessionCommand::Input(input)) => {
                        let outputs = client.session.send_input(input);
                        if !outputs.is_empty()
                            && let Err(error) = client.send(outputs).await
                        {
                            break 'session SessionEnd::Retryable {
                                assigned,
                                reason: format!("v4 input: {error:#}"),
                            };
                        }
                    }
                    Some(SessionCommand::Control(message)) => {
                        let outputs = control_outputs(&mut client.session, message);
                        if !outputs.is_empty()
                            && let Err(error) = client.send(outputs).await
                        {
                            break 'session SessionEnd::Retryable {
                                assigned,
                                reason: format!("v4 control command: {error:#}"),
                            };
                        }
                    }
                    // Every earlier command has been applied: drain and close.
                    Some(SessionCommand::Finish) => {
                        finished = true;
                        break 'session SessionEnd::Stopped;
                    }
                    // The presenter dropped its sender; nothing can arrive.
                    None => *commands = None,
                }
            }
            event = client.next() => {
                // An audio assignment is not itself an event here, so adopt
                // the descriptor on every wake: the first event after it starts
                // the sink without waiting for an Opus packet, and a new
                // assignment stops the old sink before its replacement starts.
                if let Some(audio) = audio.as_mut() {
                    audio.adopt(client.session.audio());
                }
                if let Some(message) = notice_refusal(&mut client.session, selected) {
                    tracing::error!(
                        message = %message,
                        "the v4 host refused the window; closing"
                    );
                    break 'session SessionEnd::Terminal {
                        reason: format!("the v4 host refused the window: {message}"),
                    };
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
                            assigned = true;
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
                                    break 'session SessionEnd::Terminal {
                                        reason: "the v4 decoder is gone".to_owned(),
                                    };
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
                            // The committed picture moved. Publish it before
                            // the resubscribe so pointer mapping uses the new
                            // rectangle, not the launch one.
                            if info.width != 0 && info.height != 0 {
                                picture_size.store(
                                    pack_picture_size(info.width, info.height),
                                    Ordering::Relaxed,
                                );
                            }
                            let catalog: Vec<WindowInfo> =
                                client.session.catalog().iter().cloned().collect();
                            let current = client.session.profile().clone();
                            if current.width != info.width || current.height != info.height {
                                // Drop the old local subscription before the
                                // rebuild: no Subscribe may be sent at the old
                                // profile after this event.
                                client.session.suspend_subscription(info.id);
                                match activate_window(
                                    &mut client.session,
                                    &catalog,
                                    &config,
                                    info.id,
                                ) {
                                    Ok(outputs) => {
                                        if let Err(error) = client.send(outputs).await {
                                            break 'session SessionEnd::Retryable {
                                                assigned,
                                                reason: format!("v4 resize subscribe: {error:#}"),
                                            };
                                        }
                                        tracing::info!(
                                            window = info.id,
                                            width = info.width,
                                            height = info.height,
                                            "the selected window resized; re-subscribed at the new buffer size"
                                        );
                                        reset_stream_state(
                                            &mut assembler,
                                            &mut announced_stream,
                                            &mut fec_shaped_streams,
                                            &mut skipped_streams,
                                        );
                                    }
                                    Err(error) => {
                                        break 'session SessionEnd::Terminal {
                                            reason: format!("v4 resize: {error:#}"),
                                        };
                                    }
                                }
                            } else {
                                // The subscription may have been suspended by a
                                // CAPTURE_UNAVAILABLE refusal. A catalog change
                                // for the same id, even at the same size, is the
                                // source-return signal.
                                let outputs = client.session.resubscribe(info.id);
                                if outputs.is_empty() {
                                    tracing::debug!(
                                        window = info.id,
                                        "the selected window's metadata changed; nothing to re-subscribe"
                                    );
                                } else if let Err(error) = client.send(outputs).await {
                                    break 'session SessionEnd::Retryable {
                                        assigned,
                                        reason: format!("v4 re-subscribe: {error:#}"),
                                    };
                                } else {
                                    tracing::info!(
                                        window = info.id,
                                        "the selected window's source returned; re-subscribed at the same size"
                                    );
                                }
                            }
                        }
                        // A closed selected window ends this stream. With an
                        // explicit `--window`, the user asked for that window
                        // and only that window, so the run exits. Without one,
                        // clear the selection, keep the window open, and wait for
                        // a later primary.
                        ControlMessage::WindowClosed(id) if selected == Some(id) => {
                            tracing::warn!(window = id, "the selected window closed");
                            if explicit {
                                break 'session SessionEnd::Terminal {
                                    reason: format!("the explicitly selected window {id} closed"),
                                };
                            }
                            let outputs = client.session.deselect(id);
                            if !outputs.is_empty()
                                && let Err(error) = client.send(outputs).await
                            {
                                break 'session SessionEnd::Retryable {
                                    assigned,
                                    reason: format!("v4 unsubscribe: {error:#}"),
                                };
                            }
                            selected = None;
                            publish_selection(selected_window, selected);
                            tracing::warn!(
                                "no primary window remains; staying open for a later primary"
                            );
                        }
                        // A selected window reopened at a new size. Drop the
                        // old local subscription before rebuilding, so no
                        // Subscribe can be sent at the previous profile.
                        ControlMessage::WindowOpened(info) if selected == Some(info.id) => {
                            client.session.suspend_subscription(info.id);
                            let catalog: Vec<WindowInfo> =
                                client.session.catalog().iter().cloned().collect();
                            match activate_window(&mut client.session, &catalog, &config, info.id) {
                                Ok(outputs) => {
                                    if let Err(error) = client.send(outputs).await {
                                        break 'session SessionEnd::Retryable {
                                            assigned,
                                            reason: format!("v4 reopen subscribe: {error:#}"),
                                        };
                                    }
                                    tracing::info!(
                                        window = info.id,
                                        width = info.width,
                                        height = info.height,
                                        "the selected window reopened; subscribed at its new buffer size"
                                    );
                                    reset_stream_state(
                                        &mut assembler,
                                        &mut announced_stream,
                                        &mut fec_shaped_streams,
                                        &mut skipped_streams,
                                    );
                                }
                                Err(error) => {
                                    break 'session SessionEnd::Terminal {
                                        reason: format!("v4 reopen: {error:#}"),
                                    };
                                }
                            }
                        }
                        // A followed primary can move after the selected window
                        // closed. Only a client without `--window` follows it.
                        ControlMessage::PrimaryChanged(Some(primary))
                            if !explicit && selected.is_none() =>
                        {
                            let catalog: Vec<WindowInfo> =
                                client.session.catalog().iter().cloned().collect();
                            let next = followed_selection(&catalog, explicit);
                            if next != Some(primary) {
                                tracing::debug!(
                                    window = primary,
                                    "a primary hint named a window the catalog does not hold"
                                );
                                continue 'session;
                            }
                            match activate_window(&mut client.session, &catalog, &config, primary) {
                                Ok(outputs) => {
                                    if let Err(error) = client.send(outputs).await {
                                        break 'session SessionEnd::Retryable {
                                            assigned,
                                            reason: format!("v4 primary subscribe: {error:#}"),
                                        };
                                    }
                                    selected = Some(primary);
                                    publish_selection(selected_window, selected);
                                    tracing::info!(
                                        window = primary,
                                        "selected the host's later primary window"
                                    );
                                    reset_stream_state(
                                        &mut assembler,
                                        &mut announced_stream,
                                        &mut fec_shaped_streams,
                                        &mut skipped_streams,
                                    );
                                }
                                Err(error) => {
                                    break 'session SessionEnd::Terminal {
                                        reason: format!("v4 primary selection: {error:#}"),
                                    };
                                }
                            }
                        }
                        // A window that opens as the primary after the first one
                        // closed is selected the same way.
                        ControlMessage::WindowOpened(info)
                            if !explicit && selected.is_none() && info.primary =>
                        {
                            let catalog: Vec<WindowInfo> =
                                client.session.catalog().iter().cloned().collect();
                            let Some(next) = followed_selection(&catalog, false) else {
                                tracing::debug!(
                                    window = info.id,
                                    "an opened window did not become a followed primary"
                                );
                                continue 'session;
                            };
                            match activate_window(&mut client.session, &catalog, &config, next) {
                                Ok(outputs) => {
                                    if let Err(error) = client.send(outputs).await {
                                        break 'session SessionEnd::Retryable {
                                            assigned,
                                            reason: format!("v4 primary subscribe: {error:#}"),
                                        };
                                    }
                                    selected = Some(next);
                                    publish_selection(selected_window, selected);
                                    tracing::info!(
                                        window = next,
                                        "selected the host's later primary window"
                                    );
                                    reset_stream_state(
                                        &mut assembler,
                                        &mut announced_stream,
                                        &mut fec_shaped_streams,
                                        &mut skipped_streams,
                                    );
                                }
                                Err(error) => {
                                    break 'session SessionEnd::Terminal {
                                        reason: format!("v4 primary selection: {error:#}"),
                                    };
                                }
                            }
                        }
                        other => tracing::debug!(?other, "v4 catalog event"),
                    },
                    // A typed host refusal. The transport takes the session's
                    // status when it delivers this event, so the
                    // `notice_refusal` poll above sees nothing; applying it
                    // here is the one application. A capture refusal suspends
                    // the subscription and keeps the window, exactly as the
                    // old status poll did; a fatal one closes it.
                    Ok(V4Event::Refused(status)) => {
                        if let Some(message) = apply_refusal(&mut client.session, status, selected) {
                            break 'session SessionEnd::Terminal {
                                reason: format!("the v4 host refused the window: {message}"),
                            };
                        }
                    }
                    // The session mix is one stream for the whole session; its
                    // descriptor was adopted on this wake. Hand the Opus
                    // payload to the decoder. A packet for a stream the
                    // session did not assign never reaches here, and a full
                    // decoder queue drops the packet rather than add latency.
                    Ok(V4Event::Audio { stream, header, data, .. }) => {
                        if let Some(audio) = audio.as_mut() {
                            audio.push(stream, header.frame_seq, &data);
                        }
                    }
                    // Lease and input events belong to the presenter's control
                    // UI. Forward them unchanged: in particular a grant is not
                    // applied here, because only the app knows whether it
                    // answers this presenter's own request.
                    Ok(V4Event::Control(message)) => {
                        if control_events.send(message).await.is_err() {
                            tracing::debug!(
                                "the presenter stopped reading control events; continuing"
                            );
                        }
                    }
                    Ok(V4Event::Closed) => {
                        break 'session SessionEnd::Retryable {
                            assigned,
                            reason: "the v4 host closed the session".to_owned(),
                        };
                    }
                    Err(error) => {
                        break 'session SessionEnd::Retryable {
                            assigned,
                            reason: format!("v4 session: {error:#}"),
                        };
                    }
                }
            }
        }
    };

    // The video decoder may have been joined before `Finish` was read, so the
    // decoder-gone arm can win the select. Stop the audio sink first: it is a
    // separate task and must not outlive this session, but stopping it cannot
    // affect the video close below. A non-owner never had one.
    if let Some(audio) = audio.as_mut() {
        audio.stop();
    }

    // Apply whatever is queued before leaving: the releases are the point of
    // the close.
    let drained = drain_pending_commands(&mut client.session, commands, queued, &mut finished);
    if !drained.is_empty()
        && let Err(error) = client.send(drained).await
    {
        tracing::warn!(%error, "v4 close: queued releases could not be written");
    }

    close_if_finished(client, finished).await;
    end
}

/// Drive one presenter's attempts for the single-window path.
///
/// The single-window app owns the process, so a transport failure still ends
/// the run; what this loop adds is the replayed-picture correction: a session
/// that finds a different committed size re-dials once at that size instead of
/// subscribing at the planned one. Retrying a dropped transport is the
/// multi-window supervisor's job (`multi::presenter`), because only a presenter
/// with siblings has somewhere to fail to.
async fn drive_session(
    mut config: V4SessionConfig,
    mut profile: ClientProfile,
    encoded: mpsc::Sender<(Vec<u8>, VideoCodec)>,
    mut idr: mpsc::Receiver<()>,
    mut commands: Option<mpsc::UnboundedReceiver<SessionCommand>>,
    queued: Arc<AtomicUsize>,
    control_events: mpsc::Sender<ControlMessage>,
    picture_size: Arc<AtomicU64>,
    selected_window: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    window: Arc<Window>,
    decode_counts: Arc<nesrecon::FrameCounts>,
    fatal_on_selection_error: bool,
) {
    let mut reprofiles = 0usize;
    loop {
        let end = run_session(
            &config,
            profile.clone(),
            encoded.clone(),
            &mut idr,
            &mut commands,
            &queued,
            control_events.clone(),
            &picture_size,
            &selected_window,
            stop.clone(),
            window.clone(),
            decode_counts.clone(),
            fatal_on_selection_error,
        )
        .await;
        match end {
            SessionEnd::Stopped => return,
            SessionEnd::Reprofile { width, height } if reprofiles < DIAL_ATTEMPTS => {
                reprofiles += 1;
                picture_size.store(pack_picture_size(width, height), Ordering::Relaxed);
                config.window_size = Some((width, height));
                match profile_at(&config, width, height) {
                    Ok(corrected) => {
                        tracing::info!(
                            width,
                            height,
                            "re-dialing the v4 session at the replayed picture"
                        );
                        profile = corrected;
                    }
                    Err(error) => {
                        tracing::error!("v4 replay profile: {error:#}");
                        break;
                    }
                }
            }
            SessionEnd::Reprofile { width, height } => {
                tracing::error!(
                    width,
                    height,
                    "the streaming catalog kept replaying a different picture; giving up"
                );
                break;
            }
            SessionEnd::Retryable { reason, .. } => {
                tracing::error!("v4 session ended: {reason}");
                break;
            }
            SessionEnd::Terminal { reason } => {
                tracing::error!("v4 session ended: {reason}");
                break;
            }
        }
    }
    stop.store(true, Ordering::SeqCst);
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
                group_count: 1,
                group_index: 0,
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

    fn catalog_window_at(id: WindowId, primary: bool, width: u32, height: u32) -> WindowInfo {
        WindowInfo {
            id,
            title: format!("window {id}"),
            app_id: None,
            role: nesprotocol::v4::control::WindowRole::Regular,
            width,
            height,
            focused: false,
            fullscreen: false,
            primary,
            sources: nesprotocol::v4::control::CaptureSources::COMPOSITOR,
            has_overlays: false,
        }
    }

    fn catalog_window(id: WindowId, primary: bool) -> WindowInfo {
        catalog_window_at(id, primary, 1280, 720)
    }

    fn test_profile_at(width: u32, height: u32) -> ClientProfile {
        ClientProfile {
            codec_id: CODEC_ID_H264,
            bit_depth: 8,
            chroma: 0,
            width,
            height,
            fps: 60,
            initial_bitrate_kbps: 10_000,
            audio_layouts: AUDIO_LAYOUT_STEREO,
        }
    }

    fn test_profile() -> ClientProfile {
        test_profile_at(1280, 720)
    }

    /// A session config for one window, naming whether it is the run's audio
    /// owner. The ticket is never dialled; only the profile and sink decision
    /// are exercised.
    fn audio_config(audio_owner: bool) -> V4SessionConfig {
        let ticket = nesclient::NestriTicket::new(
            iroh::EndpointAddr::from(iroh::SecretKey::generate().public()),
            "audio-owner-test".to_owned(),
        );
        V4SessionConfig {
            ticket,
            codec: VideoCodec::H264,
            bitrate_kbps: 4_000,
            window: Some(7),
            window_explicit: true,
            window_size: Some((1280, 720)),
            audio_owner,
        }
    }

    /// Only the audio owner advertises stereo, so only the owner is assigned
    /// the session mix and opens a sink. Every other presenter and the
    /// discovery/catalog connections advertise `0`, which is what stops the
    /// host fanning one mix out to N windows that each play it.
    #[test]
    fn only_the_audio_owner_advertises_stereo_and_opens_a_sink() {
        let owner = audio_config(true);
        let owner_profile = profile_for(&owner).expect("the owner negotiates");
        assert_eq!(owner_profile.audio_layouts, AUDIO_LAYOUT_STEREO);
        assert!(
            audio_sink(&owner).is_some(),
            "the owner opens the one playback sink"
        );

        let sibling = audio_config(false);
        let sibling_profile = profile_for(&sibling).expect("a sibling negotiates");
        assert_eq!(sibling_profile.audio_layouts, 0);
        assert!(
            !nesprotocol::v4::control::supports_audio_layout(sibling_profile.audio_layouts, 1),
            "a non-owner must not be assigned the mix"
        );
        assert!(
            audio_sink(&sibling).is_none(),
            "a non-owner must not open a second playback device"
        );
    }

    /// The single-window config is the owner: one connection, one sink. This
    /// is the same construction `main` uses for `--v4` without a plan.
    #[test]
    fn a_single_window_session_is_the_audio_owner() {
        let profile = profile_for(&audio_config(true)).expect("the single window negotiates");
        assert_eq!(profile.audio_layouts, AUDIO_LAYOUT_STEREO);
    }

    fn session_control(session: &mut ClientSession, message: ControlMessage) -> Vec<ClientOutput> {
        let envelope = message.encode().expect("control message encodes");
        let mut bytes = Vec::new();
        encode_envelope(&mut bytes, &envelope).expect("envelope encodes");
        session
            .handle(ClientInput::ControlBytes(bytes))
            .expect("a known control message is accepted")
            .outputs
    }

    /// A source that disappears and returns at the same picture size must be
    /// subscribed again exactly once. The host retires its session on
    /// CAPTURE_UNAVAILABLE; the client keeps the selection but drops the local
    /// subscription, and a WindowChanged for the same id is the return signal.
    #[test]
    fn capture_unavailable_then_source_return_resubscribes_at_the_same_size() {
        let mut session = ClientSession::new(test_profile());
        assert!(
            session_control(
                &mut session,
                ControlMessage::WindowOpened(catalog_window(7, true))
            )
            .is_empty()
        );
        assert_eq!(
            session.select(7),
            vec![ClientOutput::Subscribe {
                window: 7,
                profile: test_profile(),
            }]
        );

        // A real Error control message, not a hand-made HostRefusal: the body
        // names no window, which is exactly what the host sends.
        let refused = session_control(
            &mut session,
            ControlMessage::Error {
                code: CAPTURE_UNAVAILABLE,
                message: "the window has no committed buffer".to_owned(),
            },
        );
        assert!(refused.is_empty());
        let status = session.last_status().expect("the refusal is recorded");
        assert_eq!(status.window, None, "an Error body names no window");
        assert_eq!(status.refusal.code(), CAPTURE_UNAVAILABLE);

        assert!(
            notice_refusal(&mut session, Some(7)).is_none(),
            "CAPTURE_UNAVAILABLE is not fatal"
        );
        assert!(
            session.subscription(7).is_none(),
            "the local subscription is dropped"
        );
        assert!(session.is_selected(7), "selection intent survives");

        // Catalog apply no longer subscribes: the run loop owns the one
        // Subscribe after applying the source-return event.
        let changed = session_control(
            &mut session,
            ControlMessage::WindowChanged(catalog_window(7, true)),
        );
        assert!(
            changed.is_empty(),
            "WindowChanged metadata must not emit a Subscribe by itself"
        );
        assert_eq!(
            session.resubscribe(7),
            vec![ClientOutput::Subscribe {
                window: 7,
                profile: test_profile(),
            }],
            "the next WindowChanged subscribes exactly once at the same size"
        );
        assert!(
            session.resubscribe(7).is_empty(),
            "a second source-return path does not duplicate the subscribe"
        );
    }

    /// A refusal is consumed once. A later status poll with no new refusal must
    /// not suspend the subscription that the source-return path just sent.
    #[tokio::test]
    async fn a_consumed_capture_status_does_not_suspend_twice() {
        let mut session = ClientSession::new(test_profile());
        session_control(
            &mut session,
            ControlMessage::WindowOpened(catalog_window(7, true)),
        );
        assert_eq!(session.select(7).len(), 1, "the initial subscribe");

        session_control(
            &mut session,
            ControlMessage::Error {
                code: CAPTURE_UNAVAILABLE,
                message: "the window has no committed buffer".to_owned(),
            },
        );
        assert!(notice_refusal(&mut session, Some(7)).is_none());
        assert!(session.subscription(7).is_none());

        // Same-size source return: the catalog event, then the loop's one
        // Subscribe.
        assert!(
            session_control(
                &mut session,
                ControlMessage::WindowChanged(catalog_window(7, true))
            )
            .is_empty(),
            "catalog apply does not subscribe"
        );
        assert_eq!(session.resubscribe(7).len(), 1);
        assert!(session.subscription(7).is_some());

        // The 100 ms status poll runs after the Subscribe. The consumed status
        // must not suspend it again.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            notice_refusal(&mut session, Some(7)).is_none(),
            "a poll with no new refusal does nothing"
        );
        assert!(
            session.subscription(7).is_some(),
            "the subscription survives the later poll"
        );

        // Media resumes on the one subscription that survived the poll.
        let descriptor = StreamDescriptor::Video(VideoStreamDescriptor {
            stream_id: 9,
            window: 7,
            session_id: 1,
            codec_id: CODEC_ID_H264,
            bit_depth: 8,
            chroma: 0,
            width: 1280,
            height: 720,
            fps: 60,
            bitrate_kbps: 10_000,
            fec: FecParams {
                scheme_id: FEC_SCHEME_RS,
                data_packets: 1,
                repair_packets: 0,
                group: 0,
                group_count: 1,
                group_index: 0,
            },
        });
        session_control(
            &mut session,
            ControlMessage::StreamAssigned {
                window: 7,
                stream: 9,
                descriptor,
            },
        );
        let header = MediaHeader {
            version: nesprotocol::v4::media::MEDIA_VERSION,
            kind: nesprotocol::v4::media::MediaKind::Video,
            flags: 0,
            reserved: 0,
            stream_id: 9,
            frame_seq: 1,
            packet_index: 0,
            packet_count: 1,
            sent_us: 0,
            ext_len: 0,
        };
        let mut datagram = Vec::new();
        nesprotocol::v4::media::encode_media_header(&mut datagram, &header);
        datagram.extend_from_slice(b"resumed frame");
        let outputs = session
            .handle(ClientInput::MediaDatagram(datagram))
            .expect("a media datagram never ends the session")
            .outputs;
        assert!(
            matches!(
                outputs.as_slice(),
                [ClientOutput::Frame {
                    window: 7,
                    stream: 9,
                    ..
                }]
            ),
            "media resumes on the surviving subscription"
        );
    }

    /// A same-size source return emits exactly one Subscribe in the run-loop
    /// order: apply the catalog event, then resubscribe.
    #[test]
    fn a_source_return_emits_exactly_one_subscribe() {
        let mut session = ClientSession::new(test_profile());
        session_control(
            &mut session,
            ControlMessage::WindowOpened(catalog_window(7, true)),
        );
        assert_eq!(session.select(7).len(), 1);

        session_control(
            &mut session,
            ControlMessage::Error {
                code: CAPTURE_UNAVAILABLE,
                message: "the window has no committed buffer".to_owned(),
            },
        );
        assert!(notice_refusal(&mut session, Some(7)).is_none());

        assert!(
            session_control(
                &mut session,
                ControlMessage::WindowChanged(catalog_window(7, true))
            )
            .is_empty(),
            "the catalog change itself emits no Subscribe"
        );
        assert_eq!(
            session.resubscribe(7).len(),
            1,
            "the run loop emits the one Subscribe"
        );
        assert!(
            session.resubscribe(7).is_empty(),
            "a second return signal emits no second Subscribe"
        );
    }

    /// A resize applies its catalog event without a Subscribe at the old
    /// profile, then the run loop rebuilds and subscribes at the new size.
    #[test]
    fn a_resize_never_subscribes_at_the_stale_profile() {
        let mut session = ClientSession::new(test_profile());
        session_control(
            &mut session,
            ControlMessage::WindowOpened(catalog_window(7, true)),
        );
        assert_eq!(
            session.select(7),
            vec![ClientOutput::Subscribe {
                window: 7,
                profile: test_profile(),
            }]
        );

        let resized = catalog_window_at(7, true, 1920, 1080);
        let applied = session_control(&mut session, ControlMessage::WindowChanged(resized.clone()));
        assert!(
            applied.is_empty(),
            "the catalog change must not emit a stale-profile Subscribe"
        );

        // The run loop drops the old subscription before rebuilding.
        assert!(session.suspend_subscription(7));
        let catalog: Vec<WindowInfo> = session.catalog().iter().cloned().collect();
        let new_profile = test_profile_at(1920, 1080);
        let outputs = reselect_at(&mut session, &catalog, new_profile.clone(), 7)
            .expect("the resized window subscribes");
        assert_eq!(
            outputs,
            vec![ClientOutput::Subscribe {
                window: 7,
                profile: new_profile,
            }],
            "one Subscribe at the new buffer size"
        );
        assert!(
            !outputs.iter().any(|output| matches!(
                output,
                ClientOutput::Subscribe { profile, .. } if profile.width == 1280 && profile.height == 720
            )),
            "nothing is sent at the old size"
        );
    }

    /// A discovery connection that closed early is not a host with no windows.
    #[test]
    fn a_closed_discovery_connection_is_not_an_empty_catalog() {
        let closed = CatalogSnapshot {
            settle: CatalogSettle::ClosedEarly,
            entries: Vec::new(),
            last_status: None,
        };
        assert!(
            catalog_entries(&closed).is_err(),
            "an early close is not a valid empty list"
        );

        let deadline = CatalogSnapshot {
            settle: CatalogSettle::Deadline,
            entries: Vec::new(),
            last_status: None,
        };
        assert!(
            catalog_entries(&deadline).is_err(),
            "a deadline is not a valid empty list"
        );

        let empty = CatalogSnapshot {
            settle: CatalogSettle::Complete,
            entries: Vec::new(),
            last_status: None,
        };
        assert!(
            catalog_entries(&empty)
                .expect("a quiet settle is complete")
                .is_empty(),
            "only Complete(empty) is a valid empty catalog"
        );
    }

    /// A connection that closes before replaying anything is retried by both
    /// discovery and streaming dials; a settled or typed outcome is not.
    #[test]
    fn an_early_close_is_retried_before_the_streaming_dial() {
        let early = CatalogSnapshot {
            settle: CatalogSettle::ClosedEarly,
            entries: Vec::new(),
            last_status: None,
        };
        assert!(should_retry_dial(&early, 1));
        assert!(should_retry_dial(&early, DIAL_ATTEMPTS - 1));
        assert!(
            !should_retry_dial(&early, DIAL_ATTEMPTS),
            "the last attempt reports rather than loops"
        );

        let settled = CatalogSnapshot {
            settle: CatalogSettle::Complete,
            entries: Vec::new(),
            last_status: None,
        };
        assert!(
            !should_retry_dial(&settled, 1),
            "a settled catalog is not retried"
        );
    }

    /// The streaming connection's catalog is the authority for an explicit id.
    #[test]
    fn an_explicit_window_missing_from_the_streaming_catalog_errors() {
        let snapshot = CatalogSnapshot {
            settle: CatalogSettle::Complete,
            entries: vec![catalog_window(10, true)],
            last_status: None,
        };
        let error = chosen_from_streaming_catalog(&snapshot, Some(9))
            .expect_err("an absent explicit window is an error");
        assert!(
            error.to_string().contains("window 9"),
            "the error names the requested id: {error}"
        );
        assert_eq!(
            chosen_from_streaming_catalog(&snapshot, Some(10)).expect("the id is present"),
            Some(catalog_window(10, true)),
            "the selection carries the streaming replay, not only an id"
        );
    }

    /// The streaming replay's committed picture is what the presenter must
    /// subscribe at. A mismatch with the planned size is a re-dial signal; a
    /// matching replay (or no planned size) is not.
    #[test]
    fn a_replayed_picture_is_the_authority_for_the_presenter_profile() {
        let replay = catalog_window(10, true);
        assert_eq!(
            replay_picture_mismatch(Some((1280, 720)), &replay),
            None,
            "a matching plan keeps the session"
        );
        assert_eq!(
            replay_picture_mismatch(Some((1920, 1080)), &replay),
            Some((replay.width, replay.height)),
            "a stale planned size asks for a re-dial at the replayed one"
        );
        assert_eq!(
            replay_picture_mismatch(None, &replay),
            None,
            "no planned size means the single-window default path"
        );
    }

    /// A followed primary that disappears does not end the app; a later primary
    /// is selected, and only an explicit `--window` would opt out of following.
    #[test]
    fn a_later_primary_can_be_selected_after_the_first_closes() {
        let mut catalog = vec![catalog_window(1, true)];
        assert_eq!(followed_selection(&catalog, false), Some(1));

        catalog.clear();
        assert_eq!(
            followed_selection(&catalog, false),
            None,
            "no primary remains"
        );

        catalog.push(catalog_window(2, true));
        let next = followed_selection(&catalog, false).expect("the later primary");
        assert_eq!(next, 2);
        assert_eq!(followed_selection(&catalog, true), None);

        let mut session = ClientSession::new(test_profile());
        let outputs = reselect_at(&mut session, &catalog, test_profile(), next)
            .expect("the later primary subscribes");
        assert_eq!(
            outputs,
            vec![ClientOutput::Subscribe {
                window: 2,
                profile: test_profile(),
            }]
        );
        assert!(session.is_selected(2));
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
                group_count: 1,
                group_index: 0,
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

        // A re-subscribe refused because the host still holds the old profile
        // cannot recover on this connection, even though the Error names no
        // window.
        let profile_locked = HostRefusal {
            refusal: nesclient::v4::Refusal::ProfileLocked,
            message: "the profile was already negotiated".to_owned(),
            window: None,
        };
        assert!(
            refusal_closes_window(Some(&profile_locked), Some(V4_WINDOW)),
            "PROFILE_LOCKED is fatal for a re-subscribe"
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

    /// The handle publishes the committed picture size; a later WindowChanged
    /// or reprofile changes what `picture_size()` reports, and unknown is
    /// `None` rather than a zero rectangle.
    #[test]
    fn a_published_picture_size_changes_at_event_time() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("a runtime for the handle task");
        let task = runtime.spawn(async {});
        let (commands, _receiver) = mpsc::unbounded_channel();
        let picture = Arc::new(AtomicU64::new(pack_picture_size(1280, 720)));
        let selected = Arc::new(AtomicU64::new(V4_WINDOW));
        let handle = V4SessionHandle::from_task(
            task,
            commands,
            Arc::new(AtomicUsize::new(0)),
            picture.clone(),
            selected.clone(),
        );

        assert_eq!(handle.picture_size(), Some((1280, 720)));
        assert_eq!(
            handle.selected_window(),
            Some(V4_WINDOW),
            "the handle publishes the driver's live selection"
        );
        // What the driver does on a followed primary change and on its close.
        selected.store(0, Ordering::Relaxed);
        assert_eq!(
            handle.selected_window(),
            None,
            "zero is no selected window, not a window named zero"
        );
        // What the driver does on a selected WindowChanged / reprofile.
        picture.store(pack_picture_size(1920, 1080), Ordering::Relaxed);
        assert_eq!(
            handle.picture_size(),
            Some((1920, 1080)),
            "the new committed picture is read at the next event"
        );
        assert_eq!(
            unpack_picture_size(pack_picture_size(0, 0)),
            None,
            "no committed picture is unknown, not a zero-sized rect"
        );
    }

    /// The single-window close uses the same ordered batch as a presenter
    /// close: held input first, then `ControlReleased`, then `Finish`.
    #[test]
    fn a_single_window_close_queues_releases_before_finish() {
        use crate::multi::input::{InputRoute, UiKeyEvent};

        let mut control = ControlUi::new(7);
        control.request_control().expect("a viewer may ask");
        control.granted(4);
        let down = UiKeyEvent {
            logical: Some(winit::keyboard::Key::Character("a".into())),
            physical: Some(winit::keyboard::PhysicalKey::Code(
                winit::keyboard::KeyCode::KeyA,
            )),
            text: Some("a".into()),
            action: KeyAction::Down,
        };
        assert!(matches!(control.key(&down), InputRoute::Send(_)));

        let commands = crate::multi::app::shutdown_commands(&mut control);
        assert!(
            matches!(
                commands.first(),
                Some(SessionCommand::Input(nesclient::v4::InputMessage::Key(key)))
                    if key.action == KeyAction::Up && key.window == 7
            ),
            "the held key is released first"
        );
        assert!(
            commands.iter().any(|command| matches!(
                command,
                SessionCommand::Control(ControlMessage::ControlReleased { window: 7, .. })
            )),
            "the lease is released in the same batch"
        );
        assert_eq!(
            commands.last(),
            Some(&SessionCommand::Finish),
            "Finish is always last, so the driver drains everything before it"
        );
    }

    /// The single-window app's input state is the same `ControlUi` a presenter
    /// uses: it starts as a viewer for the one selected window and has nothing
    /// to address when no window was selected.
    #[test]
    fn a_single_window_client_starts_as_a_viewer() {
        let ticket = nesclient::NestriTicket::new(
            iroh::EndpointAddr::from(iroh::SecretKey::generate().public()),
            "single-window-control-test".to_owned(),
        );
        let config = V4SessionConfig {
            ticket: ticket.clone(),
            codec: VideoCodec::H264,
            bitrate_kbps: 4_000,
            window: Some(7),
            window_explicit: true,
            window_size: Some((1280, 720)),
            audio_owner: true,
        };

        let control = single_window_control(&config).expect("a selected window has input state");
        assert_eq!(control.window(), 7, "the remote window, not the native one");
        assert_eq!(control.state(), crate::multi::input::ControlState::Viewer);
        assert!(!control.is_controller());
        assert_eq!(control.lease(), None);
        assert!(!control.overlay_open());

        let unselected = V4SessionConfig {
            window: None,
            window_explicit: false,
            ..config
        };
        assert!(
            single_window_control(&unselected).is_none(),
            "there is no window to address input to"
        );
    }

    /// A late or followed selection is the driver's, not the launch config's:
    /// the app's `ControlUi` is rebuilt for the window that is actually
    /// presented, and the old window's held state is released first.
    #[test]
    fn a_late_followed_selection_rebuilds_the_control_window() {
        use crate::multi::input::{ControlState, InputRoute, UiKeyEvent};

        let mut control = None;
        let (commands, changed) =
            sync_control_window(&mut control, None, crate::input::KeyMode::Logical);
        assert!(!changed, "no selection and no state is already in sync");
        assert!(commands.is_empty());
        assert!(control.is_none(), "an empty initial catalog has no target");

        // The host's later primary is selected by the driver.
        let (commands, changed) =
            sync_control_window(&mut control, Some(7), crate::input::KeyMode::Physical);
        assert!(changed, "a late selection creates the control state");
        assert!(commands.is_empty(), "a new viewer holds nothing to release");
        let current = control.as_ref().expect("a selected window");
        assert_eq!(current.window(), 7);
        assert_eq!(current.mode(), crate::input::KeyMode::Physical);

        // The same selection is not rebuilt.
        let (commands, changed) =
            sync_control_window(&mut control, Some(7), crate::input::KeyMode::Logical);
        assert!(!changed);
        assert!(commands.is_empty());
        assert_eq!(
            control.as_ref().expect("still selected").mode(),
            crate::input::KeyMode::Physical,
            "an unchanged selection keeps the presenter's live state"
        );

        // Become the controller, hold a key, then follow the selection to a
        // different window: the old key and lease are released first.
        let current = control.as_mut().expect("a selected window");
        current.request_control().expect("a viewer may ask");
        current.granted(3);
        let down = UiKeyEvent {
            logical: Some(winit::keyboard::Key::Character("a".into())),
            physical: Some(winit::keyboard::PhysicalKey::Code(
                winit::keyboard::KeyCode::KeyA,
            )),
            text: Some("a".into()),
            action: KeyAction::Down,
        };
        assert!(matches!(current.key(&down), InputRoute::Send(_)));
        assert_eq!(current.state(), ControlState::Controller { lease: 3 });

        let (commands, changed) =
            sync_control_window(&mut control, Some(9), crate::input::KeyMode::Logical);
        assert!(changed);
        assert_eq!(
            commands,
            vec![
                SessionCommand::Input(nesclient::v4::InputMessage::Key(
                    nesprotocol::v4::input::KeyInput {
                        window: 7,
                        mode: nesprotocol::v4::input::InputMode::Physical,
                        action: KeyAction::Up,
                        symbol: 0,
                        usage: 0x04,
                        modifiers: 0,
                        text: None,
                    }
                )),
                SessionCommand::Control(ControlMessage::ControlReleased {
                    window: 7,
                    reason: CONTROL_RELEASE_RELEASED,
                }),
            ],
            "the old window's key-up and lease release precede the move"
        );
        assert_eq!(control.as_ref().expect("new selection").window(), 9);
        assert_eq!(
            control.as_ref().expect("new selection").state(),
            ControlState::Viewer,
            "the new window starts as a viewer"
        );

        // The followed window closes and no primary replaces it.
        let (_, changed) = sync_control_window(&mut control, None, crate::input::KeyMode::Logical);
        assert!(changed);
        assert!(control.is_none(), "there is no window left to address");
    }

    /// A release from the host is the same in the single-window app as in a
    /// presenter: it returns to viewer and the held key is released first.
    #[test]
    fn a_single_window_release_returns_it_to_viewer_and_releases_held_input() {
        use crate::multi::input::{ControlState, InputRoute, UiKeyEvent};

        let ticket = nesclient::NestriTicket::new(
            iroh::EndpointAddr::from(iroh::SecretKey::generate().public()),
            "single-window-release-test".to_owned(),
        );
        let config = V4SessionConfig {
            ticket,
            codec: VideoCodec::H264,
            bitrate_kbps: 4_000,
            window: Some(7),
            window_explicit: true,
            window_size: Some((1280, 720)),
            audio_owner: true,
        };
        let mut control =
            single_window_control(&config).expect("a selected window has input state");
        control.request_control().expect("a viewer may ask");
        control.granted(5);
        let down = UiKeyEvent {
            logical: Some(winit::keyboard::Key::Character("a".into())),
            physical: Some(winit::keyboard::PhysicalKey::Code(
                winit::keyboard::KeyCode::KeyA,
            )),
            text: Some("a".into()),
            action: KeyAction::Down,
        };
        assert!(matches!(control.key(&down), InputRoute::Send(_)));

        let commands = apply_control_event(
            &mut control,
            ControlMessage::ControlReleased {
                window: 7,
                reason: CONTROL_RELEASE_RELEASED,
            },
        );

        assert_eq!(control.state(), ControlState::Viewer);
        assert_eq!(control.lease(), None);
        assert_eq!(commands.len(), 1, "the held key is released");
        let SessionCommand::Input(InputMessage::Key(key)) = &commands[0] else {
            panic!("the release is a key-up, got {:?}", commands[0]);
        };
        assert_eq!(key.window, 7);
        assert_eq!(key.action, KeyAction::Up);
        assert_eq!(key.symbol, 'a' as u32);
    }

    /// The driver's input and lease commands go through the one session: an
    /// input event becomes its control output only for a selected window, and
    /// a grant is recorded locally so a later release emits exactly once.
    #[test]
    fn app_input_and_lease_commands_share_one_session() {
        use nesprotocol::v4::input::{CONTROL_RELEASE_RELEASED, InputMode, KeyAction, KeyInput};

        let mut session = ClientSession::new(test_profile());
        session_control(
            &mut session,
            ControlMessage::WindowOpened(catalog_window(7, true)),
        );
        assert_eq!(session.select(7).len(), 1, "the window is selected");

        let key = KeyInput {
            window: 7,
            mode: InputMode::Logical,
            action: KeyAction::Down,
            symbol: 'a' as u32,
            usage: 0,
            modifiers: 0,
            text: None,
        };
        assert_eq!(
            session.send_input(InputMessage::Key(key.clone())),
            vec![ClientOutput::Control(ControlMessage::KeyInput(key))]
        );

        assert_eq!(
            control_outputs(
                &mut session,
                ControlMessage::ControlGranted {
                    window: 7,
                    controller_label: None,
                    lease: 4,
                }
            ),
            Vec::new(),
            "a grant is host-originated; there is nothing to write"
        );
        assert_eq!(session.input_lease(7), Some(4));
        assert_eq!(
            control_outputs(&mut session, ControlMessage::ControlRequest { window: 7 }),
            vec![ClientOutput::Control(ControlMessage::ControlRequest {
                window: 7
            })]
        );
        assert_eq!(
            control_outputs(
                &mut session,
                ControlMessage::ControlDecision {
                    request_id: 12,
                    accept: false
                }
            ),
            vec![ClientOutput::Control(ControlMessage::ControlDecision {
                request_id: 12,
                accept: false
            })]
        );
        assert_eq!(
            control_outputs(
                &mut session,
                ControlMessage::ControlReleased {
                    window: 7,
                    reason: CONTROL_RELEASE_RELEASED,
                }
            ),
            vec![ClientOutput::Control(ControlMessage::ControlReleased {
                window: 7,
                reason: CONTROL_RELEASE_RELEASED,
            })],
            "the recorded lease lets a later release name the window once"
        );
        assert_eq!(
            control_outputs(
                &mut session,
                ControlMessage::ControlReleased {
                    window: 7,
                    reason: CONTROL_RELEASE_RELEASED,
                }
            ),
            Vec::new(),
            "a second release has no local lease to end"
        );
    }

    /// A close must not join a driver that is stuck in a dial. The wait is
    /// bounded, and the queued `Finish` keeps the task useful after detach.
    #[test]
    fn a_close_during_a_stalled_dial_returns_promptly() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("a multi-thread runtime for the close wait");
        let _guard = runtime.enter();
        // What a dial looks like to the handle: a task that will not observe
        // `Finish` for far longer than a close can wait.
        let task = runtime.spawn(async {
            tokio::time::sleep(Duration::from_secs(30)).await;
        });
        let (commands, _receiver) = mpsc::unbounded_channel();
        let mut handle = V4SessionHandle::from_task(
            task,
            commands,
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
        );

        let started = std::time::Instant::now();
        handle.wait_finished();
        let elapsed = started.elapsed();

        assert!(
            elapsed < FINISH_WAIT + Duration::from_secs(1),
            "a stalled dial is detached after the bound, not joined for its full timeout: {elapsed:?}"
        );
    }

    /// A stop is queued after the close's releases and `Finish`; an empty queue
    /// at that instant must not end the session before they are read.
    #[test]
    fn a_stop_with_an_open_command_queue_does_not_end_the_session() {
        let stop = AtomicBool::new(true);
        let (tx, rx) = mpsc::unbounded_channel();
        let commands = Some(rx);
        assert!(
            !stopped_with_no_more_commands(&stop, &commands),
            "stop alone does not win over a command channel that can still carry Finish"
        );

        // The driver only learns the channel is gone by observing the close.
        drop(tx);
        let commands: Option<mpsc::UnboundedReceiver<SessionCommand>> = None;
        assert!(
            stopped_with_no_more_commands(&stop, &commands),
            "a closed queue is the point at which stop can end the session"
        );
        assert!(
            !stopped_with_no_more_commands(&AtomicBool::new(false), &commands),
            "no stop still means keep serving"
        );
    }

    /// A dropped command queue must not make the select wake on a closed
    /// channel; the driver keeps serving media.
    #[tokio::test]
    async fn a_closed_command_queue_never_wakes_the_driver() {
        let mut commands: Option<mpsc::UnboundedReceiver<SessionCommand>> = None;
        let queued = AtomicUsize::new(0);
        assert!(
            tokio::time::timeout(
                Duration::from_millis(20),
                recv_command(&mut commands, &queued)
            )
            .await
            .is_err(),
            "a closed queue waits forever instead of spinning"
        );
    }

    /// This is the driver's actual exit drain, not just the queue contents:
    /// when the decoder has already been joined, the queued key-up and
    /// `ControlReleased` are still applied and turned into control outputs
    /// before `Finish` ends the driver.
    #[test]
    fn a_close_delivers_releases_before_the_driver_ends() {
        use nesprotocol::v4::input::{
            CONTROL_RELEASE_RELEASED, InputMode, KeyInput as ProtocolKey, PointerInput, PointerKind,
        };

        let mut session = ClientSession::new(test_profile());
        session_control(
            &mut session,
            ControlMessage::WindowOpened(catalog_window(7, true)),
        );
        assert_eq!(session.select(7).len(), 1, "the window is selected");
        let _ = control_outputs(
            &mut session,
            ControlMessage::ControlGranted {
                window: 7,
                controller_label: None,
                lease: 3,
            },
        );

        let up = ProtocolKey {
            window: 7,
            mode: InputMode::Logical,
            action: KeyAction::Up,
            symbol: 'a' as u32,
            usage: 0,
            modifiers: 0,
            text: None,
        };
        let (tx, rx) = mpsc::unbounded_channel();
        tx.send(SessionCommand::Input(InputMessage::Key(up.clone())))
            .expect("the close queue is open");
        tx.send(SessionCommand::Control(ControlMessage::ControlReleased {
            window: 7,
            reason: CONTROL_RELEASE_RELEASED,
        }))
        .expect("the close queue is open");
        tx.send(SessionCommand::Finish)
            .expect("the close queue is open");
        let mut commands = Some(rx);
        let mut finished = false;
        let queued = AtomicUsize::new(0);

        let outputs = drain_pending_commands(&mut session, &mut commands, &queued, &mut finished);

        assert!(finished, "drain sees Finish even after a decoder-gone exit");
        assert_eq!(
            outputs,
            vec![
                ClientOutput::Control(ControlMessage::KeyInput(up.clone())),
                ClientOutput::Control(ControlMessage::ControlReleased {
                    window: 7,
                    reason: CONTROL_RELEASE_RELEASED,
                }),
            ],
            "the key-up is written before the lease release"
        );
        assert_eq!(
            session.input_lease(7),
            None,
            "the release clears the session's lease"
        );
        assert!(
            commands
                .as_mut()
                .expect("the queue is still present")
                .try_recv()
                .is_err(),
            "the drain leaves nothing queued"
        );

        // The cap never sheds a release; it sheds motion first.
        let motion = SessionCommand::Input(InputMessage::Pointer(PointerInput {
            window: 7,
            x: 1,
            y: 2,
            kind: PointerKind::Motion,
            button: 0,
            amount: 0,
        }));
        let key_down = SessionCommand::Input(InputMessage::Key(ProtocolKey {
            action: KeyAction::Down,
            ..up.clone()
        }));
        assert!(!command_fits(MAX_QUEUED_MOTION, &motion));
        assert!(command_fits(MAX_QUEUED_MOTION - 1, &motion));
        assert!(!command_fits(MAX_QUEUED_INPUT, &key_down));
        assert!(
            command_fits(
                usize::MAX / 2,
                &SessionCommand::Input(InputMessage::Key(up))
            ),
            "a key-up is never dropped"
        );
        assert!(
            command_fits(
                usize::MAX / 2,
                &SessionCommand::Control(ControlMessage::ControlRequest { window: 7 })
            ),
            "a lease message is never dropped"
        );
        assert!(
            command_fits(usize::MAX / 2, &SessionCommand::Finish),
            "Finish is never dropped"
        );
    }
}
