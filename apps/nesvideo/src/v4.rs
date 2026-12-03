//! `nesvideo --v4`: one window, presented from the v4 client transport.
//!
//! The v2 path in [`crate`] receives reassembled access units from
//! `nesclient::spawn_receiver`; the v4 path owns its own transport. This module
//! is the seam between them: it keeps the window, surface and decoder the app
//! already owns, and adds a v4 session driver beside the v2 receiver rather
//! than a second decoder stack.
//!
//! Plan 2A is one client, one window. The window id is a constant because the
//! host's catalog has one synthetic window; selection, the profile and the
//! stream assignment still go through the v4 session state machine.
//!
//! No audio, overlay or lobby here: those are the v2 slice's, and 2A's host
//! sends video only. The decoder is the same [`nesrecon::spawn_video_decode`]
//! the v2 path uses, so the picture pipeline and its counters are not forked.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::bail;
use nesclient::NestriTicket;
use nesclient::v4::{ClientOutput, ClientSession, HostRefusal, V4Client, V4Event};
use nesprotocol::v4::codec::{CODEC_ID_AV1, CODEC_ID_H264, CODEC_ID_H265, CODEC_ID_PYROWAVE};
use nesprotocol::v4::control::{AUDIO_LAYOUT_STEREO, ClientProfile};
use nesprotocol::v4::ids::{StreamId, WindowId};
use nesprotocol::v4::media::{FEC_EXT_TAG, MediaHeader, StreamDescriptor};
use nesprotocol::v4::wire::{find_tlv, read_tlvs};
use nesrecon::VideoCodec;
use tokio::sync::mpsc;
use winit::window::Window;

use crate::NestriApp;

/// The one window this slice presents. The 2A host publishes a synthetic
/// catalog with exactly this id.
pub const V4_WINDOW: WindowId = 1;

/// The profile's decode geometry, fixed for 2A.
///
/// The client decodes at the host's capture size; negotiation is one shot and
/// stays for the session. A profile with a zero width, height or frame rate is
/// refused by the host as invalid, so these are named here rather than defaulted
/// to zero.
const V4_WIDTH: u32 = 1920;
const V4_HEIGHT: u32 = 1080;
const V4_FPS: u16 = 60;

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
/// 2A is 8-bit 4:2:0 at the host's capture size. PyroWave is refused here as
/// well as on the host: the v4 host rejects that profile until v4 PyroWave
/// framing and a v4 PyroWave decoder exist, and a client that selected it would
/// only get a typed refusal and a black window.
fn profile_for(config: &V4SessionConfig) -> anyhow::Result<ClientProfile> {
    if config.codec == VideoCodec::PyroWave {
        bail!(
            "--v4 cannot select PyroWave: the v4 host refuses that profile until \
             v4 PyroWave framing exists"
        );
    }
    if config.bitrate_kbps == 0 {
        bail!("a v4 bitrate target of zero names no budget");
    }
    Ok(ClientProfile {
        codec_id: v4_id_from_codec(config.codec),
        bit_depth: 8,
        chroma: 0,
        width: V4_WIDTH,
        height: V4_HEIGHT,
        fps: V4_FPS,
        initial_bitrate_kbps: config.bitrate_kbps,
        // One mix per session; a stereo device is the smallest honest answer.
        audio_layouts: AUDIO_LAYOUT_STEREO,
    })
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

/// Whether a host refusal means this one-window slice can never show a picture.
///
/// A refusal tied to the selected window ends it: the host will send no frames
/// for a subscription it just retired, so waiting is a black window forever.
/// A handshake refusal names no window (there was none to name) but retires the
/// session just the same. A refusal of something else — an impossible bitrate,
/// say — leaves the route alone and is only logged.
fn refusal_closes_window(status: Option<&HostRefusal>) -> bool {
    let Some(status) = status else {
        return false;
    };
    match status.window {
        Some(window) => window == V4_WINDOW,
        None => status.refusal.retires_subscription(),
    }
}

/// The message a refusal closes the window with, if it closes it.
///
/// Kept separate from the logging in [`notice_refusal`] so the decision and the
/// text handed to the caller are the same function the test exercises.
fn refusal_close_message(status: Option<&HostRefusal>) -> Option<String> {
    let status = status?;
    refusal_closes_window(Some(status)).then(|| status.message.clone())
}

/// Notice a refusal the session has not reported before.
///
/// Returns the message when the refusal ends the window, so the caller can log
/// it as the reason; a refusal that leaves the route alone is logged here and
/// `None` is returned. `seen` is the previous value, so an unchanged status is
/// not reported again on every poll.
fn notice_refusal(session: &ClientSession, seen: &mut Option<HostRefusal>) -> Option<String> {
    let status = session.last_status()?;
    if seen.as_ref().is_some_and(|previous| previous == status) {
        return None;
    }
    *seen = Some(status.clone());
    let message = refusal_close_message(Some(status));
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
        encoded_video_tx,
        idr_rx,
        stop,
        window,
        decode_counts,
    ));

    *app.stream_codec.blocking_lock() = Some(format!("{} (v4)", codec_name(config.codec)));
    if let Some(previous) = app.video_decode_handle.take() {
        previous.stop();
    }
    app.video_decode_handle = Some(video_decode_handle);
    app.v4_handle = Some(V4SessionHandle { task });
    tracing::info!(
        codec = codec_name(config.codec),
        kbps = config.bitrate_kbps,
        window = V4_WINDOW,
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
    fn log(&mut self, session: &ClientSession, decode: &nesrecon::FrameCounts) {
        let stream = session
            .subscription(V4_WINDOW)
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
/// meet. A decoder keyframe request is the only control this slice originates.
async fn run_session(
    ticket: NestriTicket,
    profile: ClientProfile,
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

    let mut last_status: Option<HostRefusal> = None;

    // Selection is intent, not a round trip: if the catalog has not arrived yet
    // the core emits the subscribe when the window opens, and the transport
    // writes it. The hello went out inside `connect`.
    let outputs = client.session.select(V4_WINDOW);
    if !outputs.is_empty()
        && let Err(error) = client.send(outputs).await
    {
        tracing::error!("v4 subscribe: {error:#}");
        app_stop.store(true, Ordering::SeqCst);
        window.request_redraw();
        return;
    }
    if let Some(message) = notice_refusal(&client.session, &mut last_status) {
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
                if let Some(message) = notice_refusal(&client.session, &mut last_status) {
                    tracing::error!(
                        message = %message,
                        "the v4 host refused the window; closing"
                    );
                    break 'session;
                }
            }
            _ = counters_tick.tick() => {
                counters.log(&client.session, &decode_counts);
            }
            idr = idr_rx.recv() => {
                if idr.is_none() {
                    tracing::info!("the v4 decoder is gone; ending the session");
                    break 'session;
                }
                let stream = client
                    .session
                    .subscription(V4_WINDOW)
                    .and_then(|subscription| subscription.stream);
                if let Some(output) = keyframe_request(V4_WINDOW, stream)
                    && let Err(error) = client.send(vec![output]).await
                {
                    tracing::warn!("v4 keyframe request: {error:#}");
                    break 'session;
                }
                if let Some(message) = notice_refusal(&client.session, &mut last_status) {
                    tracing::error!(
                        message = %message,
                        "the v4 host refused the window; closing"
                    );
                    break 'session;
                }
            }
            event = client.next() => {
                if let Some(message) = notice_refusal(&client.session, &mut last_status) {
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
                    // 2A has no audio; a datagram for it is not this slice's.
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
        assert!(refusal_closes_window(Some(&refused)));
        assert_eq!(
            refusal_close_message(Some(&refused)),
            Some(refused.message.clone()),
            "the message is what the window is closed with"
        );

        let other_window = HostRefusal {
            refusal: nesclient::v4::Refusal::UnknownWindow,
            message: "no such window".to_owned(),
            window: Some(2),
        };
        assert!(!refusal_closes_window(Some(&other_window)));

        // A handshake refusal names no window because there was none, but the
        // session is over all the same.
        let handshake = HostRefusal {
            refusal: nesclient::v4::Refusal::UnsupportedWireVersion,
            message: "wire version 9 is not this host's".to_owned(),
            window: None,
        };
        assert!(refusal_closes_window(Some(&handshake)));

        // A refusal that leaves the route working does not close anything.
        let retarget = HostRefusal {
            refusal: nesclient::v4::Refusal::InvalidBitrate,
            message: "zero is not a bitrate".to_owned(),
            window: None,
        };
        assert!(!refusal_closes_window(Some(&retarget)));
        assert!(!refusal_closes_window(None));
    }
}
