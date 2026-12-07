use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tokio::sync::{Mutex, mpsc};

use anyhow::Result;
use iroh::endpoint::{QuicTransportConfig, presets};
use tokio::time::{Duration, Instant};

use crate::reassembly::{Reassembler, ReassemblyStats};
use crate::session_record::{PathSnapshot, RenderTiming, Sample, SessionRecord};
use crate::ticket::NestriTicket;
use nesmedia::{CursorImage, CursorState, StreamColour, VideoCodec};
use nesprotocol::datagram::{DGRAM_AUDIO, DGRAM_BUFFER_BYTES, DGRAM_VIDEO, decode_datagram};
use nesprotocol::input::{CURSOR_HIDDEN, CURSOR_IMAGE, CURSOR_UPDATE};
use nesprotocol::pyrowave::{CollectedFrame, DGRAM_PYROWAVE, PyroCollector, decode_pyro_datagram};
use nesprotocol::reliable::{MAX_KEYFRAME_BODY, video_is_keyframe};
use nesprotocol::stats::PipelineStats;
use nesprotocol::{
    ALPN_AUDIO, ALPN_CONTROL, ALPN_INPUT, ALPN_VIDEO, BIDI_CONTROL, MSG_DATA, STREAM_KEYFRAME,
    STREAM_VERSION, codec_name, decode_frame,
};
use nesprotocol::{
    BIDI_INPUT, FRAME_HDR_LEN, MSG_CONTROL_MODE, MSG_GAMEPAD, MSG_GAMEPAD_FEEDBACK,
    MSG_IDR_REQUEST, MSG_INPUT_BATCH, MSG_RECEIVER_REPORT, ReceiverReport, encode_frame,
    encode_receiver_report,
};

/// One audio packet is 10 ms of playback: `neswire`'s default frame duration,
/// stated once in the protocol crate. A v2 client is not told the duration, so
/// diagnostics that count packets have to assume one; this is that assumption.
const AUDIO_PACKET_MS: f64 = nesprotocol::audio_ipc::FRAME_DURATION_US as f64 / 1000.0;

/// Audio milliseconds represented by arriving packets over a sample window.
///
/// The sender’s packet cadence is the protocol frame duration, not a literal:
/// a 10 ms stream that arrives at rate must read about 1000 ms/s.
fn audio_ms_per_s(audio_arrived: u64, secs: f64) -> f64 {
    audio_arrived as f64 * AUDIO_PACKET_MS / secs
}

/// A frame that arrived whole on its own reliable stream.
struct ReliableFrame {
    seq: u16,
    /// The frame body, byte-for-byte what reassembled fragments would produce.
    body: Vec<u8>,
    /// Whether the decoder can start from this frame.
    keyframe: bool,
}

/// What a keyframe stream reports to the task that owns the reassembler.
///
/// Keyframes arrive on streams of their own (see `nesprotocol::reliable`),
/// accepted and read concurrently — a later keyframe must not wait behind an
/// earlier one still being retransmitted — so they are funnelled through one
/// channel to where ordering can actually happen.
///
/// [`Opened`] is sent before the body is read, and is the load-bearing part: a
/// keyframe delayed by a retransmission arrives after the gap it belongs in
/// would ordinarily have been written off, so the reassembler has to learn one
/// is coming while it can still hold that gap. It carries the sequence number,
/// read off the front of the stream ahead of the frame itself, so the wait can
/// be confined to a gap this keyframe would actually close.
///
/// [`Frame`] and [`Failed`] are the two ways it ends, and exactly one of them
/// follows every [`Opened`] — otherwise a gap would keep waiting on a keyframe
/// that is not coming.
///
/// [`Opened`]: Self::Opened
/// [`Frame`]: Self::Frame
/// [`Failed`]: Self::Failed
enum Inbound {
    /// A keyframe stream was accepted and will deliver this frame.
    Opened { seq: u16 },
    /// It delivered the frame.
    Frame(ReliableFrame),
    /// It will not: the stream failed, or carried something unparseable.
    Failed { seq: u16 },
}

/// PyroWave as it arrives, per second, for the overlay.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PyroRx {
    /// Frames let go with every datagram.
    pub whole_per_s: f32,
    /// Frames let go with some missing: the decoder may still show them.
    pub partial_per_s: f32,
    /// Of the partial ones, those missing a critical datagram, which no
    /// decoder can show.
    pub broken_per_s: f32,
    pub lost_per_s: f32,
    pub kbps: u32,
}

/// Record which codec the stream is in, and say so when that changes.
///
/// Every kind of video frame comes through here, so a switch either way is
/// noticed: the hardware codecs name theirs in each frame, and PyroWave frames
/// are PyroWave by the datagram kind they arrived as.
async fn note_codec(
    codec: &Mutex<Option<u8>>,
    stream_codec: &Mutex<Option<String>>,
    frame_codec: u8,
) {
    let mut c = codec.lock().await;
    let said = match *c {
        None => "detected codec",
        Some(prev) if prev != frame_codec => "codec changed to",
        _ => return,
    };
    *c = Some(frame_codec);
    *stream_codec.lock().await = Some(codec_name(frame_codec).to_string());
    tracing::info!("{said} {}", codec_name(frame_codec));
}

/// What the video path actually delivered, measured on this side.
///
/// Counted from bytes that arrived at the decoder, so it can be compared
/// against what the hub says it sent: a disagreement localises the fault to the
/// link between them, and `dropped` separates "the network lost it" from "we
/// could not keep up with it".
#[derive(Debug, Default, Clone, Copy)]
pub struct VideoRxStats {
    /// Coded video arriving at the decoder over the last publish interval, in
    /// kbps.
    pub kbps: u32,
    /// Frames dropped because the decode channel was full — the decoder is not
    /// keeping up with the stream.
    ///
    /// Worth watching closely, because this is the expensive kind of drop. A
    /// coded frame thrown away here breaks the reference chain exactly like one
    /// lost on the network, but nothing on the wire went missing, so none of the
    /// transport counters show it. Every frame after it decodes against
    /// references that were never decoded, and the picture stays broken until a
    /// keyframe — which is why one is requested when this happens.
    pub dropped: u64,
    /// The video reassembler's own figures.
    pub reassembly: ReassemblyStats,
    /// How late frames arrived, against the best this path has managed.
    ///
    /// Shown beside the sender's own reported delay rather than instead of it:
    /// a stalled encoder and a jittery path produce identical lateness here,
    /// and only one of them is worth buying latency to hide.
    pub arrival: nesprotocol::delay::DelaySummary,
    /// PyroWave frames as they arrive. See [`PyroRx`].
    pub pyrowave: PyroRx,
    /// The last second as this end reported it to the hub.
    ///
    /// The same numbers the controller decides on, kept so a person can see
    /// what it saw. Per-second rather than cumulative, which is what makes a
    /// loss percentage mean anything: a running total only ever grows, so it
    /// says a session had trouble once, not that it is having trouble now.
    pub link: LinkSecond,
}

/// One second of the path, from the receiving end.
#[derive(Debug, Clone, Copy, Default)]
pub struct LinkSecond {
    pub rtt_ms: u32,
    /// Frames completed, and the two ways one can fail to.
    pub released: u32,
    pub incomplete: u32,
    pub never_arrived: u32,
}

impl LinkSecond {
    /// The share of frames that did not arrive whole, as a percentage.
    ///
    /// `None` when nothing was expected at all, which is a stream that has not
    /// started rather than a path losing everything -- and showing 100% for it
    /// would say the opposite of the truth.
    pub fn lost_percent(&self) -> Option<f32> {
        let expected = self.released + self.incomplete + self.never_arrived;
        if expected == 0 {
            return None;
        }
        Some((self.incomplete + self.never_arrived) as f32 * 100.0 / expected as f32)
    }
}

/// What the audio path actually delivered, measured on this side.
///
/// The overlay's existing audio figures come from the hub, and until recently
/// its "bitrate" was the hub restating its own command line -- a constant that
/// read 128 kbps whether or not a single packet had ever been sent. These are
/// counted here, from bytes that arrived, so the two can be compared: hub
/// reports what neswire produced, this reports what reached the decoder, and a
/// disagreement localises the fault to the link between them.
#[derive(Debug, Default, Clone, Copy)]
pub struct AudioRxStats {
    /// Opus arriving at the decoder over the last publish interval, in kbps.
    pub kbps: u32,
    /// Packets dropped because the decode channel was full. Each one is 10 ms
    /// the decoder never saw, and so 10 ms out of the playback buffer.
    pub dropped: u64,
    /// Packets that never arrived and were concealed by the decoder instead,
    /// counted from gaps in the sequence numbers.
    pub concealed: u64,
    /// The audio reassembler's own figures. Video's have always been published;
    /// audio's were computed every frame and thrown away.
    pub reassembly: ReassemblyStats,
}

pub struct ReceiveHandle {
    pub input_sender: Option<mpsc::Sender<Vec<u8>>>,
    /// One encoded gamepad message per item, for the input stream.
    pub gamepad_sender: mpsc::Sender<Vec<u8>>,
    /// What the host says back about controllers: rumble, and requests to
    /// describe one again. Taken by whoever owns the controllers.
    pub gamepad_feedback: Option<std::sync::mpsc::Receiver<Vec<u8>>>,
    pub idr_sender: mpsc::Sender<()>,
    /// Requests this client makes of the host, each carrying its own message
    /// type.
    ///
    /// The type travels with the payload rather than being assumed at the far
    /// end. It used to be assumed - everything on this channel was framed as
    /// `MSG_ENCODE_SETTINGS` - which meant the first message that was not
    /// encode settings would have been read as some, and the hub treats any
    /// encode settings from a client as a person taking manual control.
    pub hub_msg_sender: mpsc::Sender<(u8, Vec<u8>)>,
    pub control_mode_sender: mpsc::Sender<Vec<u8>>,
    pub cursor_state: Arc<Mutex<CursorState>>,
    pub pipeline_stats: Arc<Mutex<PipelineStats>>,
    /// What the host says the stream's colour is: which space, and how bright
    /// it was mastered for.
    ///
    /// Read by the render loop rather than acted on here, because both things
    /// it decides -- the swapchain's colour space and the metadata handed to
    /// the compositor -- belong to the thread that owns the renderer.
    pub stream_colour: Arc<Mutex<Option<nesprotocol::SurfaceColor>>>,
    /// What the bitstream says its own colour is, where the codec is one this
    /// client reads. Authoritative over `stream_colour` for the space and the
    /// range, because it arrives as the frames rather than beside them.
    pub bitstream_colour: Arc<Mutex<Option<StreamColour>>>,
    pub video_rx_stats: Arc<Mutex<VideoRxStats>>,
    /// Per-frame render timing, filled by the render loop and drained into the
    /// session record once a second.
    ///
    /// Shared the way the receive statistics are, in the other direction: the
    /// numbers are produced where frames are drawn and consumed where the
    /// record is written, and those are different threads.
    pub render_timing: Arc<Mutex<RenderTiming>>,
    pub audio_rx_stats: Arc<Mutex<AudioRxStats>>,
    /// Set once the decoder has produced a picture.
    ///
    /// Intra refresh keeps a *running* decoder correct; it cannot start one.
    /// A decoder joining a stream still needs one real IDR before it can
    /// output anything at all, so keyframe requests have to be allowed until
    /// that has happened -- suppressing them from the first frame leaves a
    /// client that never decodes, waiting for a recovery it is not equipped to
    /// use. The renderer sets this when it first drains a decoded frame.
    pub decoding_started: Arc<AtomicBool>,
    pub join_handle: tokio::task::JoinHandle<()>,
    /// Set by [`ReceiveHandle::stop`]; every task of the session watches it.
    pub stop_signal: Arc<AtomicBool>,
}
impl ReceiveHandle {
    pub fn stop(&self) {
        self.stop_signal.store(true, Ordering::SeqCst);
    }

    /// Whether the session ended on the host's side: every connection to it
    /// is gone, without this end having asked to stop.
    ///
    /// A host that shuts down cleanly closes its connections and this turns
    /// true at once. One that just vanishes -- a box powered off under its
    /// game -- is only noticed once QUIC gives up on it, after its idle
    /// timeout. An app that knows a faster way (the LAN agent's session list)
    /// can use that as well.
    pub fn ended(&self) -> bool {
        self.join_handle.is_finished() && !self.stop_signal.load(Ordering::Relaxed)
    }

    /// Tell the host what this client can decode.
    ///
    /// Say it before the first picture is wanted: a host that picks a codec
    /// this client cannot decode produces a black screen and no error, and
    /// noticing at the first frame is already too late. Saying it again later
    /// is fine -- the host only renegotiates when the set changes.
    ///
    /// `false` when the request could not be queued, which only happens once
    /// the session is gone or its queue is full of earlier requests.
    pub fn announce_caps(&self, caps: nesprotocol::ClientCaps) -> bool {
        let mut payload = Vec::with_capacity(2);
        nesprotocol::encode_client_caps(&mut payload, caps);
        self.hub_msg_sender
            .try_send((nesprotocol::MSG_CLIENT_CAPS, payload))
            .is_ok()
    }
}

/// Connect to the host a ticket names and start receiving its stream.
///
/// Coded video goes out on `encoded_video_tx` and Opus packets on
/// `encoded_audio_tx`, both dropped rather than queued when the receiver is
/// behind. Everything else -- input, controllers, requests of the host, the
/// figures this end measures -- is on the returned handle.
///
/// Nothing is said about what this client decodes. That is the app's to say,
/// on [`ReceiveHandle::hub_msg_sender`] with `MSG_CLIENT_CAPS`, as soon as it
/// knows: only it can ask its decoder.
pub fn spawn_receiver(
    ticket: NestriTicket,
    encoded_video_tx: mpsc::Sender<(Vec<u8>, VideoCodec)>,
    encoded_audio_tx: mpsc::Sender<Vec<u8>>,
    stream_codec: Arc<Mutex<Option<String>>>,
    stream_dims: Arc<Mutex<(u32, u32)>>,
    push_ts_ns: Arc<AtomicU64>,
    reorder_tolerance: usize,
) -> Result<ReceiveHandle> {
    // One deep: a request already waiting says everything a second would.
    let (idr_tx, idr_rx) = mpsc::channel::<()>(1);
    let pipeline_stats = Arc::new(Mutex::new(PipelineStats::default()));
    let stop_signal = Arc::new(AtomicBool::new(false));
    let (input_tx, input_rx) = mpsc::channel::<Vec<u8>>(64);
    // Its own channel rather than the input one: input events are batched into
    // one frame of fixed-width events, and a gamepad message is a frame of its
    // own.
    let (gamepad_tx, gamepad_rx) = mpsc::channel::<Vec<u8>>(64);
    // A std channel, because the other end is a thread of its own rather than
    // a task.
    let (feedback_tx, feedback_rx) = std::sync::mpsc::channel::<Vec<u8>>();
    let input = InputChannels {
        events: input_rx,
        gamepad: gamepad_rx,
        feedback: feedback_tx,
    };
    let (hub_msg_tx, hub_msg_rx) = mpsc::channel::<(u8, Vec<u8>)>(16);
    // Receiver reports. Small and dropped rather than queued when full: a
    // report describes one second, so a backlog of them is a backlog of stale
    // opinions and the newest is the only one worth sending.
    let (report_tx, report_rx) = mpsc::channel::<Vec<u8>>(2);
    // Who decides the bitrate. Its own channel rather than sharing the settings
    // one, because that channel's payloads are framed as encode settings and a
    // mode change is not one -- it says who chooses, not what to encode.
    let (control_mode_tx, control_mode_rx) = mpsc::channel::<Vec<u8>>(4);
    let cursor_state = Arc::new(Mutex::new(CursorState::default()));
    let video_rx_stats = Arc::new(Mutex::new(VideoRxStats::default()));
    let render_timing = Arc::new(Mutex::new(RenderTiming::default()));
    let audio_rx_stats = Arc::new(Mutex::new(AudioRxStats::default()));
    let stream_colour = Arc::new(Mutex::new(None));
    let bitstream_colour = Arc::new(Mutex::new(None));

    let stop = stop_signal.clone();
    let cs = cursor_state.clone();
    let ps = pipeline_stats.clone();
    let sc_colour = stream_colour.clone();
    let sc_bits = bitstream_colour.clone();
    let push_ns = push_ts_ns.clone();
    let ev_tx = encoded_video_tx.clone();
    let ea_tx = encoded_audio_tx.clone();
    let rs = video_rx_stats.clone();
    let rt = render_timing.clone();
    let ars = audio_rx_stats.clone();
    let idr = idr_tx.clone();
    let decoding_started = Arc::new(AtomicBool::new(false));
    let decoding = decoding_started.clone();
    let join_handle = tokio::task::spawn(async move {
        let push_a = push_ns.clone();
        let ev_a = ev_tx.clone();
        let ea_a = ea_tx.clone();

        if let Err(e) = run_connect_mode(
            ticket,
            ev_a,
            ea_a,
            input,
            idr_rx,
            hub_msg_rx,
            report_rx,
            control_mode_rx,
            report_tx.clone(),
            stop,
            cs,
            stream_codec,
            stream_dims,
            ps,
            sc_colour,
            push_a,
            sc_bits,
            rs,
            rt,
            ars,
            idr,
            reorder_tolerance,
            decoding,
        )
        .await
        {
            tracing::error!("iroh receive failed: {e:#}");
        }
    });

    Ok(ReceiveHandle {
        decoding_started,
        input_sender: Some(input_tx),
        gamepad_sender: gamepad_tx,
        gamepad_feedback: Some(feedback_rx),
        idr_sender: idr_tx,
        hub_msg_sender: hub_msg_tx,
        control_mode_sender: control_mode_tx,
        cursor_state,
        pipeline_stats,
        stream_colour,
        bitstream_colour,
        video_rx_stats,
        render_timing,
        audio_rx_stats,
        join_handle,
        stop_signal,
    })
}

/// Transport settings for an endpoint carrying media datagrams.
///
/// See `nesprotocol::datagram::DGRAM_BUFFER_BYTES` for why the defaults are
/// not enough.
fn media_transport_config() -> QuicTransportConfig {
    QuicTransportConfig::builder()
        .datagram_send_buffer_size(DGRAM_BUFFER_BYTES)
        .datagram_receive_buffer_size(Some(DGRAM_BUFFER_BYTES))
        .build()
}

#[allow(clippy::too_many_arguments)]
async fn run_connect_mode(
    ticket: NestriTicket,
    encoded_video_tx: mpsc::Sender<(Vec<u8>, VideoCodec)>,
    encoded_audio_tx: mpsc::Sender<Vec<u8>>,
    input: InputChannels,
    idr_rx: mpsc::Receiver<()>,
    hub_msg_rx: mpsc::Receiver<(u8, Vec<u8>)>,
    report_rx: mpsc::Receiver<Vec<u8>>,
    control_mode_rx: mpsc::Receiver<Vec<u8>>,
    report_tx: mpsc::Sender<Vec<u8>>,
    stop_signal: Arc<AtomicBool>,
    cursor_state: Arc<Mutex<CursorState>>,
    stream_codec: Arc<Mutex<Option<String>>>,
    stream_dims: Arc<Mutex<(u32, u32)>>,
    pipeline_stats: Arc<Mutex<PipelineStats>>,
    stream_colour: Arc<Mutex<Option<nesprotocol::SurfaceColor>>>,
    push_ts_ns: Arc<AtomicU64>,
    bitstream_colour: Arc<Mutex<Option<StreamColour>>>,
    video_rx_stats: Arc<Mutex<VideoRxStats>>,
    render_timing: Arc<Mutex<RenderTiming>>,
    audio_rx_stats: Arc<Mutex<AudioRxStats>>,
    idr_tx: mpsc::Sender<()>,
    reorder_tolerance: usize,
    decoding_started: Arc<AtomicBool>,
) -> Result<()> {
    let endpoint = iroh::Endpoint::builder(presets::N0)
        .transport_config(media_transport_config())
        .bind()
        .await?;

    // One connection per kind of traffic. A connection is what carries a
    // congestion window, a pacer and a datagram send buffer, so anything
    // sharing one shares a queue -- and video is the only flow large enough to
    // build a queue worth worrying about. Apart, it can only ever delay itself.
    tracing::info!("dialing {}..", ticket.stream_name);
    // Dialled together, not one after another. The hub starts sending on each
    // carrier as it is accepted, so every connection still being dialled is a
    // stretch of media arriving with nothing yet reading it.
    let dial = |alpn: &'static [u8], label: &'static str| {
        let endpoint = endpoint.clone();
        let addr = ticket.endpoint_addr.clone();
        let stop = stop_signal.clone();
        async move {
            loop {
                if stop.load(Ordering::Relaxed) {
                    return None;
                }
                match endpoint.connect(addr.clone(), alpn).await {
                    Ok(c) => {
                        tracing::info!(remote = %c.remote_id().fmt_short(), "{label} connected");
                        return Some(c);
                    }
                    Err(e) => {
                        tracing::warn!("{label} connect failed (retrying in 2s): {e}");
                        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    }
                }
            }
        }
    };
    let (video_conn, audio_conn, input_conn, control_conn) = tokio::join!(
        dial(ALPN_VIDEO, "video"),
        dial(ALPN_AUDIO, "audio"),
        dial(ALPN_INPUT, "input"),
        dial(ALPN_CONTROL, "control"),
    );
    let (Some(video_conn), Some(audio_conn), Some(input_conn), Some(control_conn)) =
        (video_conn, audio_conn, input_conn, control_conn)
    else {
        endpoint.close().await;
        return Ok(());
    };

    dispatch_streams(
        video_conn,
        audio_conn,
        input_conn,
        control_conn,
        encoded_video_tx,
        encoded_audio_tx,
        input,
        hub_msg_rx,
        report_rx,
        control_mode_rx,
        report_tx,
        idr_rx,
        &stop_signal,
        cursor_state,
        stream_codec,
        stream_dims,
        pipeline_stats,
        stream_colour,
        push_ts_ns,
        bitstream_colour.clone(),
        video_rx_stats,
        render_timing,
        audio_rx_stats,
        idr_tx,
        reorder_tolerance,
        decoding_started,
    )
    .await;

    endpoint.close().await;
    tracing::info!("exiting..");

    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_streams(
    video_conn: iroh::endpoint::Connection,
    audio_conn: iroh::endpoint::Connection,
    input_conn: iroh::endpoint::Connection,
    control_conn: iroh::endpoint::Connection,
    encoded_video_tx: mpsc::Sender<(Vec<u8>, VideoCodec)>,
    encoded_audio_tx: mpsc::Sender<Vec<u8>>,
    input: InputChannels,
    hub_msg_rx: mpsc::Receiver<(u8, Vec<u8>)>,
    report_rx: mpsc::Receiver<Vec<u8>>,
    control_mode_rx: mpsc::Receiver<Vec<u8>>,
    report_tx: mpsc::Sender<Vec<u8>>,
    idr_rx: mpsc::Receiver<()>,
    stop_signal: &Arc<AtomicBool>,
    cursor_state: Arc<Mutex<CursorState>>,
    stream_codec: Arc<Mutex<Option<String>>>,
    stream_dims: Arc<Mutex<(u32, u32)>>,
    pipeline_stats: Arc<Mutex<PipelineStats>>,
    stream_colour: Arc<Mutex<Option<nesprotocol::SurfaceColor>>>,
    push_ts_ns: Arc<AtomicU64>,
    bitstream_colour: Arc<Mutex<Option<StreamColour>>>,
    video_rx_stats: Arc<Mutex<VideoRxStats>>,
    render_timing: Arc<Mutex<RenderTiming>>,
    audio_rx_stats: Arc<Mutex<AudioRxStats>>,
    idr_tx: mpsc::Sender<()>,
    reorder_tolerance: usize,
    decoding_started: Arc<AtomicBool>,
) {
    let codec: Arc<Mutex<Option<u8>>> = Arc::new(Mutex::new(None));

    // Keyframes arrive on streams of their own, which are accepted here and read
    // on tasks of their own; they meet the datagrams again in the reassembler.
    // Depth is small on purpose: more than a couple of keyframes queued for
    // ordering means the reassembler task has stalled, and buffering further
    // would only add latency to a stream already in trouble.
    let (keyframe_tx, keyframe_rx) = mpsc::channel::<Inbound>(16);

    tokio::spawn(run_input_bidi(input_conn, input, stop_signal.clone()));
    tokio::spawn(run_control_bidi(
        control_conn.clone(),
        idr_rx,
        hub_msg_rx,
        report_rx,
        control_mode_rx,
        stop_signal.clone(),
        decoding_started,
    ));

    tracing::info!("spawning media datagram receive task");
    tokio::spawn(run_datagram_receiver(
        video_conn.clone(),
        audio_conn,
        encoded_video_tx,
        encoded_audio_tx,
        codec,
        stream_codec,
        stream_dims,
        push_ts_ns,
        bitstream_colour.clone(),
        video_rx_stats,
        render_timing,
        audio_rx_stats,
        idr_tx,
        reorder_tolerance,
        pipeline_stats.clone(),
        stop_signal.clone(),
        report_tx,
        keyframe_rx,
        keyframe_tx.clone(),
    ));

    // Unidirectional streams carry cursor, stats, and one keyframe each. The
    // first two are small, infrequent and want delivery guaranteed; the keyframe
    // wants it for a different reason (see `nesprotocol::reliable`). Delta
    // frames and audio stay on datagrams.
    //
    // Each stream is read on its own task, which for keyframes is load-bearing:
    // a keyframe waiting on a retransmission must not hold up the next one.
    // Keyframes arrive on the video connection, cursor and stats on the control
    // one. Both are accepted the same way and told apart by their type byte, so
    // the two loops differ only in which connection they watch.
    let uni_stop = stop_signal.clone();
    let uni_cursor = cursor_state.clone();
    let uni_stats = pipeline_stats.clone();
    let uni_colour = stream_colour.clone();
    let uni_kf = keyframe_tx.clone();
    tokio::spawn(async move {
        accept_uni_streams(
            control_conn,
            uni_cursor,
            uni_stats,
            uni_colour,
            uni_kf,
            uni_stop,
        )
        .await;
    });
    accept_uni_streams(
        video_conn,
        cursor_state,
        pipeline_stats,
        stream_colour,
        keyframe_tx,
        stop_signal.clone(),
    )
    .await;
}

/// Accept unidirectional streams on one connection until it ends.
///
/// Each is read on its own task, which for keyframes is load-bearing: a
/// keyframe waiting on a retransmission must not hold up the next one.
async fn accept_uni_streams(
    conn: iroh::endpoint::Connection,
    cursor_state: Arc<Mutex<CursorState>>,
    pipeline_stats: Arc<Mutex<PipelineStats>>,
    stream_colour: Arc<Mutex<Option<nesprotocol::SurfaceColor>>>,
    keyframe_tx: mpsc::Sender<Inbound>,
    stop_signal: Arc<AtomicBool>,
) {
    loop {
        if stop_signal.load(Ordering::Relaxed) {
            break;
        }
        match conn.accept_uni().await {
            Ok(recv) => {
                let cs = cursor_state.clone();
                let ps = pipeline_stats.clone();
                let sc = stream_colour.clone();
                let kf = keyframe_tx.clone();
                tokio::spawn(async move {
                    handle_control_stream(recv, cs, ps, sc, kf).await;
                });
            }
            Err(e) => {
                tracing::debug!("stream accept: {e}");
                break;
            }
        }
    }
}

/// Receive media, reassemble it into frames, and feed the decoders.
///
/// Both media kinds share the connection's one datagram flow and are told apart
/// by the kind byte, but they number their frames independently, so each gets
/// its own reassembler.
///
/// Keyframes do not arrive as datagrams at all — they come off their own streams
/// and in through `keyframe_rx`. This task owns the video reassembler, so both
/// paths must converge here for ordering to mean anything.
#[allow(clippy::too_many_arguments)]
async fn run_datagram_receiver(
    video_conn: iroh::endpoint::Connection,
    // Audio arrives on a connection of its own, so a video backlog cannot
    // delay it. Both are read here because the stats and the once-a-second
    // report describe the session rather than either carrier, and splitting
    // them would mean two reports the controller has to reconcile.
    audio_conn: iroh::endpoint::Connection,
    encoded_video_tx: mpsc::Sender<(Vec<u8>, VideoCodec)>,
    encoded_audio_tx: mpsc::Sender<Vec<u8>>,
    codec: Arc<Mutex<Option<u8>>>,
    stream_codec: Arc<Mutex<Option<String>>>,
    stream_dims: Arc<Mutex<(u32, u32)>>,
    push_ts_ns: Arc<AtomicU64>,
    bitstream_colour: Arc<Mutex<Option<StreamColour>>>,
    video_rx_stats: Arc<Mutex<VideoRxStats>>,
    render_timing: Arc<Mutex<RenderTiming>>,
    audio_rx_stats: Arc<Mutex<AudioRxStats>>,
    idr_tx: mpsc::Sender<()>,
    reorder_tolerance: usize,
    pipeline_stats: Arc<Mutex<PipelineStats>>,
    stop_signal: Arc<AtomicBool>,
    // Where the once-a-second report of what arrived is sent.
    report_tx: mpsc::Sender<Vec<u8>>,
    mut keyframe_rx: mpsc::Receiver<Inbound>,
    // Held only to keep `keyframe_rx` open. Without a sender that outlives the
    // accept loop, `recv()` would resolve to `None` forever the moment the last
    // stream handler finished, and the select below would spin on it.
    _keyframe_tx: mpsc::Sender<Inbound>,
) {
    if video_conn.max_datagram_size().is_none() {
        tracing::error!("peer does not support QUIC datagrams, no media can arrive");
        return;
    }

    let mut video = Reassembler::new("video", reorder_tolerance);
    let mut audio = Reassembler::new("audio", reorder_tolerance);
    // PyroWave frames do not go through the reassembler: each is a set of
    // packets that decode on their own, and the collector lets a frame go
    // partial rather than waiting on it. See `nesprotocol::pyrowave`.
    let mut pyro = PyroCollector::<bytes::Bytes>::new();
    let pyro_epoch = std::time::Instant::now();
    let pyro_now = || pyro_epoch.elapsed().as_micros() as u64;
    let mut pyro_bytes: u64 = 0;
    let mut pyro_broken: u64 = 0;

    // How long to wait before looking at the clock when no datagram arrives. A
    // pending gap sets its own deadline; this is only the idle floor, so it can
    // be long — with nothing buffered there is nothing for a tick to release.
    const IDLE_POLL: Duration = Duration::from_millis(50);

    // The overlay only needs these occasionally, and under a steady stream the
    // idle timer below essentially never fires — datagrams keep arriving before
    // it can. So publish on its own cadence rather than hanging it off a branch
    // that only runs when the stream has already stalled.
    const STATS_INTERVAL: Duration = Duration::from_millis(250);
    let mut last_published = std::time::Instant::now();

    // Reset every publish, so the figure is a rate over the interval rather
    // than a total that only ever climbs.
    let mut video_bytes: u64 = 0;
    let mut video_dropped: u64 = 0;
    let mut audio_bytes: u64 = 0;
    let mut audio_dropped: u64 = 0;
    let mut audio_concealed: u64 = 0;
    // The last audio sequence number handed to the decoder. See
    // `handle_audio_frame` for why a gap after it matters.
    let mut last_audio_seq: Option<u16> = None;
    // Whether the audio decoder is still taking packets; see where they are
    // handed over.
    let mut audio_open = true;

    // Rate-limit clocks for the two "decode channel full" warnings. Started in
    // the past so the first drop of a run is reported immediately.
    let mut last_video_drop_log = std::time::Instant::now() - std::time::Duration::from_secs(1);
    let mut last_audio_drop_log = last_video_drop_log;

    // What the sender actually delivers, per second, counted where it arrives.
    //
    // A buffer absorbs jitter and cannot absorb a rate mismatch, so which of the
    // two we have decides whether any amount of buffering is worth adding. The
    // drop counters cannot tell them apart: a producer running fast and a
    // consumer running slow empty into the same counter.
    let mut arrivals_since = std::time::Instant::now();
    let mut audio_arrived: u64 = 0;
    let mut video_arrived: u64 = 0;
    // Reassembly is where frames are lost before they are ever counted as
    // arriving, and it already distinguishes the two reasons: a fragment that
    // never came (the wire) from a gap given up on (this side's patience). The
    // figures were computed every frame and never shown.
    let mut prev_video_stats = ReassemblyStats::default();
    // Audio's were computed every frame and thrown away, which is how a
    // reassembler that had been abandoning audio gaps for months stayed
    // invisible while the choppiness it caused was blamed on the decoder.
    let mut prev_audio_stats = ReassemblyStats::default();
    // The per-second log is for a person reading along; this is for a machine
    // reading afterwards, and for the colleague trying to reproduce this path
    // without this connection. Off unless asked for.
    let mut record = SessionRecord::open();
    // How late frames arrive against the best this path has managed. Measured
    // and reported; nothing adapts to it yet. The decision about what to adapt
    // is worth making against a distribution rather than an intuition, and the
    // sender reports its own contribution separately so the two can be compared
    // instead of one being mistaken for the other.
    let mut video_jitter = nesprotocol::delay::DelayTracker::new();
    // The per-second record block and the overlay publish on different
    // cadences, so the most recent summary is held for whichever asks next
    // rather than measured twice.
    let mut last_arrival = nesprotocol::delay::DelaySummary::default();
    let mut prev_video_dropped: u64 = 0;
    let mut prev_audio_dropped: u64 = 0;
    let mut prev_audio_concealed: u64 = 0;
    let mut prev_path = PathSnapshot::default();
    // The longest this loop has gone round in the current interval, and how
    // long the per-second block below took last time.
    //
    // This loop is the only thing reading datagrams, so any time it spends not
    // waiting in `select!` is time video is not arriving. The client showed a
    // 42 ms hole in the frame supply once a second, every second, while every
    // per-second *rate* stayed flat at 60 — an average cannot see a stall
    // shorter than its own window, so the stall has to be timed where it
    // happens.
    let mut worst_iteration = Duration::ZERO;
    let mut stats_block = Duration::ZERO;
    // The longest the reassembler has gone without handing over a video frame.
    //
    // This is the first half of the supply chain the renderer sees. Frames
    // leave here at 60 a second on average while the client shows a 40 ms hole
    // once a second, and an average cannot tell a steady 60 from a stall
    // followed by a burst. Measured where they are handed over, so the answer
    // is either "the hole is already here" or "the hole is downstream".
    let mut last_video_out = std::time::Instant::now();
    let mut worst_video_out_gap = Duration::ZERO;
    // The same question one hop earlier: are the datagrams still coming while
    // the frames are not?
    //
    // A reassembler holding a frame and a sender not sending one look identical
    // from the release point, and its counters cannot tell them apart either —
    // a frame held and then released in order increments `released` and nothing
    // else. Audio is the control: it shares the connection and arrives every
    // 10 ms, so if video datagrams stop while audio keeps coming, the hole was
    // made before the wire, not on it.
    let mut last_video_dgram = std::time::Instant::now();
    let mut last_audio_dgram = std::time::Instant::now();
    let mut worst_video_dgram_gap = Duration::ZERO;
    let mut worst_audio_dgram_gap = Duration::ZERO;
    // Where each connection drains into. A burst -- a frame's fragments, most
    // of all a PyroWave frame's -- comes out in one lock hold and goes round
    // this loop once, rather than once per datagram with the deadlines and the
    // select rebuilt every time. One buffer each, since both reads are pending
    // at once.
    let mut video_batch = vec![bytes::Bytes::new(); RECV_BATCH];
    let mut audio_batch = vec![bytes::Bytes::new(); RECV_BATCH];

    loop {
        if stop_signal.load(Ordering::Relaxed) {
            break;
        }

        // Sleep exactly until the open gap runs out of patience, so a held frame
        // is released on time without polling for it.
        let pyro_deadline = pyro
            .next_deadline()
            .map(|us| pyro_epoch + Duration::from_micros(us));
        let deadline = [video.next_deadline(), audio.next_deadline(), pyro_deadline]
            .into_iter()
            .flatten()
            .min();
        let wake = match deadline {
            Some(d) => Instant::from_std(d),
            None => Instant::now() + IDLE_POLL,
        };

        let mut video_frames: Vec<Vec<u8>> = Vec::new();
        let mut audio_frames: Vec<Vec<u8>> = Vec::new();
        let mut pyro_frames: Vec<CollectedFrame<bytes::Bytes>> = Vec::new();

        tokio::select! {
            received = async {
                tokio::select! {
                    r = video_conn.read_many_datagrams(&mut video_batch) => r.map(|n| &mut video_batch[..n]),
                    r = audio_conn.read_many_datagrams(&mut audio_batch) => r.map(|n| &mut audio_batch[..n]),
                }
            } => {
                let batch = match received {
                    Ok(b) => b,
                    Err(e) => {
                        tracing::debug!("datagram receive ended: {e}");
                        break;
                    }
                };
                // One clock reading for the batch: it all came out of the
                // connection at once, so the gaps below are measured between
                // batches, which is when this loop actually saw them.
                let now = std::time::Instant::now();
                for slot in batch {
                    // Taken rather than borrowed, so the slot holds no
                    // reference into the connection's buffers until the next
                    // read overwrites it.
                    let datagram = std::mem::take(slot);
                    // Told apart by the kind byte before anything else:
                    // PyroWave's header is its own, and its frames run past
                    // the fragment limit the other kinds' parser enforces.
                    if datagram.first() == Some(&DGRAM_PYROWAVE) {
                        match decode_pyro_datagram(&datagram) {
                            Some((header, payload)) => {
                                pyro_bytes += payload.len() as u64;
                                let at = datagram.len() - payload.len();
                                pyro_frames.extend(pyro.push(
                                    header,
                                    datagram.slice(at..),
                                    pyro_now(),
                                ));
                            }
                            None => tracing::trace!(
                                "malformed PyroWave datagram ({} bytes)",
                                datagram.len()
                            ),
                        }
                        continue;
                    }
                    match decode_datagram(&datagram) {
                        Some((header, payload)) => match header.kind {
                            DGRAM_VIDEO => {
                                worst_video_dgram_gap = worst_video_dgram_gap
                                    .max(now.duration_since(last_video_dgram));
                                last_video_dgram = now;
                                video_frames.extend(video.push(header, payload, now));
                            }
                            DGRAM_AUDIO => {
                                worst_audio_dgram_gap = worst_audio_dgram_gap
                                    .max(now.duration_since(last_audio_dgram));
                                last_audio_dgram = now;
                                audio_frames.extend(audio.push(header, payload, now));
                            }
                            other => tracing::debug!("unknown datagram kind: {other}"),
                        },
                        None => tracing::debug!("malformed datagram ({} bytes)", datagram.len()),
                    }
                }
            }
            inbound = keyframe_rx.recv() => {
                // The sender clone held above means this cannot be `None`.
                if let Some(inbound) = inbound {
                    let now = std::time::Instant::now();
                    match inbound {
                        // Nothing has become releasable — the opposite, if
                        // anything: a gap this keyframe would close now holds
                        // until the stream resolves.
                        Inbound::Opened { seq } => video.note_keyframe_inbound(seq),
                        Inbound::Frame(frame) => {
                            video.note_keyframe_settled(frame.seq);
                            video_frames =
                                video.push_whole(frame.seq, frame.body, frame.keyframe, now);
                        }
                        // Nothing is coming, so a gap held for this keyframe has
                        // no reason left to wait and is settled on the evidence
                        // already in hand.
                        Inbound::Failed { seq } => {
                            video.note_keyframe_settled(seq);
                            video_frames = video.tick(now);
                        }
                    }
                }
            }
            _ = tokio::time::sleep_until(wake) => {
                let now = std::time::Instant::now();
                video_frames = video.tick(now);
                audio_frames = audio.tick(now);
                pyro_frames = pyro.poll(pyro_now());
            }
        }

        // After the `select!`, deliberately: timed from the top of the loop
        // this would include the wait for the next datagram, which is not work
        // and which made the first version of this measurement meaningless —
        // it reported the quiet between arrivals as though it were a stall.
        let work_start = std::time::Instant::now();

        video_arrived += video_frames.len() as u64;
        audio_arrived += audio_frames.len() as u64;

        if !pyro_frames.is_empty() {
            note_codec(&codec, &stream_codec, nesprotocol::CODEC_PYROWAVE).await;
        }
        for frame in pyro_frames {
            if !frame.critical_complete {
                pyro_broken += 1;
            }
            // The sequence header leads the frame when it arrived, and says
            // what the stream is: its size for the overlay, and its colour for
            // the swapchain and the matrix, through the same path the other
            // codecs' descriptions take.
            if let Some(first) = frame.packets.first()
                && let Some((w, h, colour)) = nesmedia::pyrowave_stream(first.as_ref())
            {
                *stream_dims.lock().await = (w, h);
                *bitstream_colour.lock().await = Some(colour);
            }
            let unit = nesmedia::pyro_unit::encode(&frame.packets, frame.critical_complete);
            video_bytes += unit.len() as u64;
            // A frame the decoder had no room for costs that frame: PyroWave
            // has no reference chain to break and nothing to resynchronise.
            if let Err(mpsc::error::TrySendError::Full(_)) =
                encoded_video_tx.try_send((unit, VideoCodec::PyroWave))
            {
                video_dropped += 1;
            }
        }

        for body in video_frames {
            let handed_over = std::time::Instant::now();
            worst_video_out_gap =
                worst_video_out_gap.max(handed_over.duration_since(last_video_out));
            last_video_out = handed_over;
            if !handle_video_frame(
                &body,
                &encoded_video_tx,
                &idr_tx,
                &mut video_bytes,
                &mut video_dropped,
                &mut last_video_drop_log,
                &codec,
                &stream_codec,
                &stream_dims,
                &push_ts_ns,
                &bitstream_colour,
                &mut video_jitter,
            )
            .await
            {
                tracing::debug!("video decode channel closed");
                return;
            }
        }

        // Audio failing is not a reason to stop the picture: a client whose
        // sound device would not open goes on without sound. Its packets are
        // dropped here from then on, said once rather than once a packet.
        for body in audio_frames {
            if audio_open
                && !handle_audio_frame(
                    &body,
                    &encoded_audio_tx,
                    &mut last_audio_seq,
                    &mut audio_bytes,
                    &mut audio_dropped,
                    &mut audio_concealed,
                    &mut last_audio_drop_log,
                )
                .await
            {
                tracing::warn!("audio decode has stopped; carrying on without sound");
                audio_open = false;
            }
        }

        // Frames were dropped, so everything after them is predicting against
        // references that never arrived. Ask the encoder to start over.
        if video.take_idr_request() {
            let _ = idr_tx.try_send(());
        }

        if arrivals_since.elapsed() >= std::time::Duration::from_secs(1) {
            let block_start = std::time::Instant::now();
            let secs = arrivals_since.elapsed().as_secs_f64();
            // Taken before the trace below resets it for the next second.
            let audio_gap_max_ms = worst_audio_dgram_gap.as_secs_f64() * 1000.0;
            tracing::trace!(
                "receive loop: worst work {:.1} ms, last stats block {:.1} ms, \
                 longest wait for a video frame {:.1} ms, longest gap between video \
                 datagrams {:.1} ms, between audio datagrams {:.1} ms",
                worst_iteration.as_secs_f64() * 1000.0,
                stats_block.as_secs_f64() * 1000.0,
                worst_video_out_gap.as_secs_f64() * 1000.0,
                worst_video_dgram_gap.as_secs_f64() * 1000.0,
                worst_audio_dgram_gap.as_secs_f64() * 1000.0,
            );
            worst_iteration = Duration::ZERO;
            worst_video_out_gap = Duration::ZERO;
            worst_video_dgram_gap = Duration::ZERO;
            worst_audio_dgram_gap = Duration::ZERO;
            tracing::trace!(
                "arrivals: {:.0} video frames/s, {:.0} audio packets/s ({:.0} ms of audio per \
                 second of wall clock at {:.0} ms a packet)",
                video_arrived as f64 / secs,
                audio_arrived as f64 / secs,
                (audio_arrived as f64 * AUDIO_PACKET_MS) / secs,
                AUDIO_PACKET_MS,
            );
            let v = video.stats;
            let p = prev_video_stats;
            tracing::trace!(
                "video reassembly/s: {:.0} released, {:.0} incomplete (a fragment never came), \
                 {:.0} skipped (gap given up on), {:.0} stale, {:.0} duplicate, {:.0} whole on a \
                 stream, {:.0} late keyframes, {:.0} skips (avg jump {:.0}, worst ever {}), {:.0} never arrived, {:.0} held and dropped",
                (v.released - p.released) as f64 / secs,
                (v.incomplete - p.incomplete) as f64 / secs,
                (v.skipped - p.skipped) as f64 / secs,
                (v.stale_fragments - p.stale_fragments) as f64 / secs,
                (v.duplicate_fragments - p.duplicate_fragments) as f64 / secs,
                (v.reliable - p.reliable) as f64 / secs,
                (v.late_keyframes - p.late_keyframes) as f64 / secs,
                (v.skip_events - p.skip_events) as f64 / secs,
                if v.skip_events > p.skip_events {
                    (v.skipped - p.skipped) as f64 / (v.skip_events - p.skip_events) as f64
                } else {
                    0.0
                },
                v.skip_max_jump,
                (v.never_arrived - p.never_arrived) as f64 / secs,
                (v.discarded_held - p.discarded_held) as f64 / secs,
            );
            let a = audio.stats;
            let pa = prev_audio_stats;

            // Which path the media is actually taking, in the human log too.
            // Every number above means something different over a relay than
            // over a LAN, and until now nothing in the log said which one this
            // was — so two testers' logs could not be compared at all.
            let path = PathSnapshot::sample(&video_conn);
            tracing::trace!(
                "path: {} open ({}), media on {}, rtt {:.0} ms, cwnd {} B, mtu {}, {} packets \
                 lost this second",
                path.open_paths,
                path.kind,
                path.selected,
                path.rtt_ms,
                path.cwnd,
                path.mtu,
                path.lost_packets.saturating_sub(prev_path.lost_packets),
            );

            // What this second looked like from here, for the hub's controller.
            //
            // The hub cannot work any of this out for itself: its send path
            // evicts queued datagrams and reports success, so a sender
            // overrunning a link is told nothing. Sent as a rate for the second
            // just finished rather than as totals, because a controller wants
            // to know what is happening now and a total's meaning depends on
            // how long the session has been running.
            {
                let report = ReceiverReport {
                    goodput_bps: (((v.released_bytes - p.released_bytes) as f64 * 8.0) / secs)
                        as u64,
                    released: (v.released - p.released) as u32,
                    incomplete: (v.incomplete - p.incomplete) as u32,
                    never_arrived: (v.never_arrived - p.never_arrived) as u32,
                    rtt_ms: path.rtt_ms as u32,
                };
                if let Ok(mut slot) = video_rx_stats.try_lock() {
                    slot.link = LinkSecond {
                        rtt_ms: report.rtt_ms,
                        released: report.released,
                        incomplete: report.incomplete,
                        never_arrived: report.never_arrived,
                    };
                }
                let mut payload = Vec::new();
                encode_receiver_report(&mut payload, &report);
                // Dropped rather than awaited. This loop is the only thing
                // reading datagrams, so blocking it to report on the last
                // second would cost frames in this one -- and the next report
                // is a second away.
                if report_tx.try_send(payload).is_err() {
                    tracing::debug!("receiver report dropped; the hub is not keeping up");
                }
            }

            // A migration between a relay and a direct route is a different
            // network, not a change in this one. The best case measured on the
            // old path says nothing about the new one, and keeping it would make
            // every frame look late until it expired -- which would pin a buffer
            // at a size nothing needs, on the evidence of a path that is gone.
            if path.selected != prev_path.selected && !prev_path.selected.is_empty() {
                tracing::debug!(
                    "media moved from {} to {}; forgetting the old path's timing",
                    prev_path.selected,
                    path.selected,
                );
                video_jitter.reset_baseline();
            }

            let hub = pipeline_stats.lock().await.clone();
            // Drained here rather than where it is produced: a second is the
            // record's unit, and the render loop has no idea where one ends.
            let render = render_timing.lock().await.take();
            let arrival = video_jitter.take().unwrap_or_default();
            last_arrival = arrival;
            let pipeline = hub.video.unwrap_or_default();
            if let Some(rec) = record.as_mut() {
                // Transport counters are cumulative and the media ones are
                // rates, so the two are differenced here rather than at read
                // time — a record whose columns need different treatment is a
                // record that will be misread.
                let sample = Sample {
                    t: rec.elapsed(),
                    dt: secs,

                    path: path.kind,
                    selected: path.selected,
                    open_paths: path.open_paths,
                    rtt_ms: path.rtt_ms,
                    lost_packets: path.lost_packets.saturating_sub(prev_path.lost_packets),
                    cwnd: path.cwnd,
                    congestion_events: path
                        .congestion_events
                        .saturating_sub(prev_path.congestion_events),
                    mtu: path.mtu,
                    udp_rx: path.udp_rx.saturating_sub(prev_path.udp_rx),

                    video_frames: video_arrived as f64 / secs,
                    video_released: (v.released - p.released) as f64 / secs,
                    video_incomplete: (v.incomplete - p.incomplete) as f64 / secs,
                    video_skipped: (v.skipped - p.skipped) as f64 / secs,
                    video_stale: (v.stale_fragments - p.stale_fragments) as f64 / secs,
                    video_duplicate: (v.duplicate_fragments - p.duplicate_fragments) as f64 / secs,
                    video_reliable: (v.reliable - p.reliable) as f64 / secs,
                    video_late_keyframes: (v.late_keyframes - p.late_keyframes) as f64 / secs,
                    video_skip_events: (v.skip_events - p.skip_events) as f64 / secs,
                    video_skip_by_keyframe: (v.skip_by_keyframe - p.skip_by_keyframe) as f64 / secs,
                    video_skip_max_jump: v.skip_max_jump,
                    video_never_arrived: (v.never_arrived - p.never_arrived) as f64 / secs,
                    video_discarded_held: (v.discarded_held - p.discarded_held) as f64 / secs,
                    video_dropped: video_dropped.saturating_sub(prev_video_dropped) as f64 / secs,

                    audio_packets: audio_arrived as f64 / secs,
                    audio_ms_per_s: audio_ms_per_s(audio_arrived, secs),
                    audio_released: (a.released - pa.released) as f64 / secs,
                    audio_incomplete: (a.incomplete - pa.incomplete) as f64 / secs,
                    audio_skipped: (a.skipped - pa.skipped) as f64 / secs,
                    audio_stale: (a.stale_fragments - pa.stale_fragments) as f64 / secs,
                    audio_duplicate: (a.duplicate_fragments - pa.duplicate_fragments) as f64 / secs,
                    audio_dropped: audio_dropped.saturating_sub(prev_audio_dropped) as f64 / secs,
                    audio_concealed: audio_concealed.saturating_sub(prev_audio_concealed) as f64
                        / secs,
                    audio_gap_max_ms,

                    hub_encode_fps: hub.nescapture_fps as u32,
                    hub_encode_dropped: hub.nescapture_dropped,
                    hub_encode_ms: hub.nescapture_encode_ms,
                    hub_video_bps: hub.hub_video_mb,
                    hub_relay_ms: hub.hub_relay_ms,
                    hub_target_kbps: hub.video.map_or(0, |v| v.target_kbps),
                    hub_reason: hub.video.map_or(0, |v| v.reason),
                    hub_backlog_ms: hub.video.map_or(0, |v| v.backlog_ms),

                    arrival_p50_ms: arrival.p50_ms,
                    arrival_p95_ms: arrival.p95_ms,
                    arrival_max_ms: arrival.max_ms,
                    pipeline_p50_ms: pipeline.pipeline_p50_ms,
                    pipeline_p95_ms: pipeline.pipeline_p95_ms,
                    pipeline_max_ms: pipeline.pipeline_max_ms,
                    hub_clients: hub.hub_clients,

                    render_frames: render.frames,
                    render_hold_p50_ms: render.hold_p50_ms,
                    render_hold_p95_ms: render.hold_p95_ms,
                    render_hold_max_ms: render.hold_max_ms,
                    render_work_p50_ms: render.work_p50_ms,
                    render_work_p95_ms: render.work_p95_ms,
                    render_interval_p50_ms: render.interval_p50_ms,
                    render_interval_p95_ms: render.interval_p95_ms,
                    render_interval_max_ms: render.interval_max_ms,
                    render_paced: render.hold_max_ms > 0.0,
                    render_refresh_ms: render.refresh_ms,
                };
                rec.write(&sample);
            }
            prev_path = path;

            prev_video_stats = v;
            prev_audio_stats = a;
            prev_video_dropped = video_dropped;
            prev_audio_dropped = audio_dropped;
            prev_audio_concealed = audio_concealed;
            audio_arrived = 0;
            video_arrived = 0;
            stats_block = block_start.elapsed();
            arrivals_since = std::time::Instant::now();
        }

        if last_published.elapsed() >= STATS_INTERVAL {
            let elapsed = last_published.elapsed().as_secs_f64();
            {
                // Updated field by field rather than replaced:  is
                // written by the report loop on its own schedule, and
                // rebuilding the struct here would throw away whichever of the
                // two wrote last.
                let mut slot = video_rx_stats.lock().await;
                slot.kbps = if elapsed > 0.0 {
                    (video_bytes as f64 * 8.0 / 1000.0 / elapsed) as u32
                } else {
                    0
                };
                slot.dropped = video_dropped;
                slot.arrival = last_arrival;
                slot.reassembly = video.stats;
                let p = pyro.take_stats();
                let rate = |n: u64| {
                    if elapsed > 0.0 {
                        (n as f64 / elapsed) as f32
                    } else {
                        0.0
                    }
                };
                slot.pyrowave = PyroRx {
                    whole_per_s: rate(p.whole),
                    partial_per_s: rate(p.partial),
                    broken_per_s: rate(pyro_broken),
                    lost_per_s: rate(p.lost),
                    kbps: (rate(pyro_bytes) * 8.0 / 1000.0) as u32,
                };
                pyro_bytes = 0;
                pyro_broken = 0;
            }
            *audio_rx_stats.lock().await = AudioRxStats {
                kbps: if elapsed > 0.0 {
                    (audio_bytes as f64 * 8.0 / 1000.0 / elapsed) as u32
                } else {
                    0
                },
                dropped: audio_dropped,
                concealed: audio_concealed,
                reassembly: audio.stats,
            };
            video_bytes = 0;
            audio_bytes = 0;
            last_published = std::time::Instant::now();
        }

        worst_iteration = worst_iteration.max(work_start.elapsed());
    }

    video_rx_stats.lock().await.reassembly = video.stats;
    tracing::info!("media datagram receiver exiting");
}

/// The codec a video frame's own codec byte names.
///
/// Only the codecs that travel as framed access units: PyroWave never comes
/// through here, and is PyroWave by the datagram kind it arrived as.
fn codec_from_protocol(b: u8) -> Option<VideoCodec> {
    match b {
        nesprotocol::CODEC_H264 => Some(VideoCodec::H264),
        nesprotocol::CODEC_H265 => Some(VideoCodec::H265),
        nesprotocol::CODEC_AV1 => Some(VideoCodec::AV1),
        _ => None,
    }
}

/// Write coded frames out, when `NESTRI_BITSTREAM_CAPTURE` names a directory.
///
/// For getting real parameter sets in front of a parser. A codec's colour
/// description lives in its sequence header, and the right way to test code
/// that reads one is against a header an encoder actually wrote -- not against
/// a hand-assembled one that agrees with whatever the parser happens to do.
///
/// One file per codec, appended to, and capped: a session left running should
/// not fill a disk, and everything of interest is in the first keyframe.
fn capture_bitstream(coded: &[u8], codec: &str) {
    use std::io::Write;
    use std::sync::Mutex;

    /// Enough for several keyframes at any sane bitrate.
    const CAP: u64 = 4 * 1024 * 1024;

    static DIR: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    static WRITTEN: Mutex<Option<std::collections::HashMap<String, u64>>> = Mutex::new(None);

    let Some(dir) = DIR
        .get_or_init(|| {
            std::env::var("NESTRI_BITSTREAM_CAPTURE")
                .ok()
                .map(Into::into)
        })
        .as_ref()
    else {
        return;
    };
    let Ok(mut guard) = WRITTEN.lock() else {
        return;
    };
    let written = guard.get_or_insert_with(Default::default);
    let so_far = written.entry(codec.to_string()).or_insert(0);
    if *so_far >= CAP {
        return;
    }
    let path = dir.join(format!("{codec}.bin"));
    let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    else {
        return;
    };
    if file.write_all(coded).is_ok() {
        if *so_far == 0 {
            tracing::info!("capturing {codec} bitstream to {}", path.display());
        }
        *so_far += coded.len() as u64;
        if *so_far >= CAP {
            tracing::info!("{codec} bitstream capture full at {so_far} bytes");
        }
    }
}

/// Feed one reassembled video frame to the decoder. Returns false once the
/// decode side has gone away.
#[allow(clippy::too_many_arguments)]
async fn handle_video_frame(
    body: &[u8],
    encoded_video_tx: &mpsc::Sender<(Vec<u8>, VideoCodec)>,
    idr_tx: &mpsc::Sender<()>,
    bytes: &mut u64,
    dropped: &mut u64,
    last_drop_log: &mut std::time::Instant,
    codec: &Mutex<Option<u8>>,
    stream_codec: &Mutex<Option<String>>,
    stream_dims: &Mutex<(u32, u32)>,
    push_ts_ns: &AtomicU64,
    bitstream_colour: &Mutex<Option<StreamColour>>,
    jitter: &mut nesprotocol::delay::DelayTracker,
) -> bool {
    let Some((msg_type, _seq, payload)) = decode_frame(body) else {
        return true;
    };
    if msg_type != 0 || payload.len() < 10 {
        return true;
    }

    let frame_codec = payload[0];
    let video_codec = match codec_from_protocol(frame_codec) {
        Some(vc) => vc,
        None => {
            tracing::info!("unsupported video codec byte: {frame_codec}");
            return true;
        }
    };

    note_codec(codec, stream_codec, frame_codec).await;

    let w = u16::from_le_bytes([payload[6], payload[7]]) as u32;
    let h = u16::from_le_bytes([payload[8], payload[9]]) as u32;
    if w > 0 && h > 0 {
        *stream_dims.lock().await = (w, h);
    }

    let arrived = std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    push_ts_ns.store(arrived.as_nanos() as u64, Ordering::Relaxed);

    // How late this frame is against the best this path has managed. Measured
    // here, where the frame is whole and about to be used, because that is the
    // lateness a playout buffer would have to cover for.
    let sender_ts_ms = u32::from_le_bytes([payload[2], payload[3], payload[4], payload[5]]);
    jitter.observe(
        sender_ts_ms,
        arrived.as_millis() as u64,
        std::time::Instant::now(),
    );

    // Counted on arrival rather than on acceptance, so the rate reflects what
    // the network delivered and `dropped` accounts for what we then could not
    // take. Conflating them would read as a delivery problem.
    let coded = &payload[10..];
    *bytes += coded.len() as u64;
    capture_bitstream(coded, nesprotocol::codec_name(frame_codec));

    // Only a keyframe carries a sequence header, so only a keyframe can say
    // this -- and every one of them does, because a decoder joining the stream
    // needs it too.
    if let Some(colour) = nesmedia::colour_of(video_codec, coded)
        && colour.is_described()
    {
        *bitstream_colour.lock().await = Some(colour);
    }

    match encoded_video_tx.try_send((coded.to_vec(), video_codec)) {
        Ok(()) => true,
        Err(mpsc::error::TrySendError::Full(_)) => {
            // The decoder is behind. Dropping a coded frame breaks the reference
            // chain just as thoroughly as losing one on the wire, and unlike a
            // network loss nothing else will notice: every later frame decodes
            // against a picture that was never decoded, and the artefacts persist
            // until the encoder's next keyframe, which may be seconds away. So
            // ask for one now. The channel is depth 1, so requests coalesce.
            *dropped += 1;
            // Rate-limited: at 60fps a persistent backlog would put a line on
            // every frame. The count is what matters, not each occurrence.
            if last_drop_log.elapsed() >= std::time::Duration::from_secs(1) {
                tracing::warn!("video frame dropped: decode channel full ({dropped} so far)");
                *last_drop_log = std::time::Instant::now();
            }
            let _ = idr_tx.try_send(());
            true
        }
        Err(mpsc::error::TrySendError::Closed(_)) => false,
    }
}

/// Feed one reassembled audio packet to the decoder. Returns false once the
/// decode side has gone away.
///
/// **A packet that never arrived is still 10 ms of time.** The sound card plays
/// at its own 48 kHz whatever arrives, so a lost packet that is simply skipped
/// takes its 10 ms out of the playback buffer for good, and enough of them
/// drain it to an underrun. The hub numbers audio packets one by one, and the
/// reassembler releases them in order, so a gap in the sequence is exactly the
/// packets lost. Each is handed to the decoder as an empty packet, which is how
/// Opus is told one went missing: it conceals it with audio of the last
/// packet's duration, and the timeline stays whole.
async fn handle_audio_frame(
    body: &[u8],
    encoded_audio_tx: &mpsc::Sender<Vec<u8>>,
    last_seq: &mut Option<u16>,
    bytes: &mut u64,
    dropped: &mut u64,
    concealed: &mut u64,
    last_drop_log: &mut std::time::Instant,
) -> bool {
    let Some((msg_type, seq, payload)) = decode_frame(body) else {
        return true;
    };
    let lost = lost_before(*last_seq, seq);
    *last_seq = Some(seq);
    if msg_type != 0 {
        return true;
    }
    for _ in 0..lost {
        match encoded_audio_tx.try_send(Vec::new()) {
            Ok(()) => *concealed += 1,
            Err(mpsc::error::TrySendError::Full(_)) => *dropped += 1,
            Err(mpsc::error::TrySendError::Closed(_)) => return false,
        }
    }
    // Counted on arrival, not on acceptance: a packet the decode channel had no
    // room for still crossed the network, and conflating the two would hide a
    // local backlog behind what looks like a delivery problem. `dropped` is the
    // other half of that distinction.
    *bytes += payload.len() as u64;
    match encoded_audio_tx.try_send(payload.to_vec()) {
        Ok(()) => true,
        Err(mpsc::error::TrySendError::Full(_)) => {
            *dropped += 1;
            // Left at its original depth this round, on purpose: with video's
            // channel deepened and audio's untouched, audio is the control. If
            // this count keeps climbing while video's goes to zero, the batch
            // release is the mechanism and not something else that moved.
            if last_drop_log.elapsed() >= std::time::Duration::from_secs(1) {
                tracing::warn!("audio packet dropped: decode channel full ({dropped} so far)");
                *last_drop_log = std::time::Instant::now();
            }
            true
        }
        Err(mpsc::error::TrySendError::Closed(_)) => false,
    }
}

/// How many audio packets went missing between `last` and `seq`.
///
/// Sequence numbers are 16 bits and wrap, so the distance is taken modulo 2^16
/// and read as a serial number (RFC 1982): less than half the space is forward,
/// and anything else is behind, which conceals nothing. The numbering only
/// starts over with a new connection, and a new connection is a new receiver
/// with no `last` at all.
fn lost_before(last: Option<u16>, seq: u16) -> u16 {
    let Some(last) = last else {
        return 0;
    };
    let gap = seq.wrapping_sub(last).wrapping_sub(1);
    if gap < 0x8000 { gap } else { 0 }
}

/// Accept the input bidi stream from the hub, then send batched input events
/// and IDR requests using the uniform frame format.
/// Wait for the hub's bidi stream on this connection and check what it is.
///
/// The hub opens it, not the client, so this is an accept rather than a dial.
async fn accept_bidi(
    conn: &iroh::endpoint::Connection,
    expect: u8,
    label: &str,
) -> Option<(iroh::endpoint::SendStream, iroh::endpoint::RecvStream)> {
    let (send, mut recv) = match conn.accept_bi().await {
        Ok(pair) => pair,
        Err(e) => {
            tracing::debug!("{label} bidi accept error: {e}");
            return None;
        }
    };
    let mut hdr = [0u8; 2];
    if recv.read_exact(&mut hdr).await.is_err() {
        tracing::debug!("{label} bidi header read failed");
        return None;
    }
    if hdr[0] != expect {
        tracing::debug!("unexpected {label} bidi type: {}", hdr[0]);
        return None;
    }
    tracing::info!("{label} bidi stream opened (v{})", hdr[1]);
    Some((send, recv))
}

/// Everything the input connection carries.
pub struct InputChannels {
    /// Encoded input events, batched into one frame on the way out.
    events: mpsc::Receiver<Vec<u8>>,
    /// Encoded gamepad messages, one frame each.
    gamepad: mpsc::Receiver<Vec<u8>>,
    /// Gamepad feedback from the host, off the stream's return half.
    feedback: std::sync::mpsc::Sender<Vec<u8>>,
}

/// Input events and gamepad messages, on the input connection.
///
/// Apart from everything else so a keypress is never queued behind a video
/// keyframe or a receiver report. The hub keeps the stream's return half open
/// to send gamepad feedback back on, so that is read here too.
async fn run_input_bidi(
    conn: iroh::endpoint::Connection,
    mut input: InputChannels,
    stop_signal: Arc<AtomicBool>,
) {
    // A client that never started a gamepad thread closes this, and a closed
    // channel is ready forever; without the flag the loop below would spin on it.
    let mut gamepad_open = true;
    while !stop_signal.load(Ordering::Relaxed) {
        let Some((mut send, mut recv)) = accept_bidi(&conn, BIDI_INPUT, "input").await else {
            break;
        };
        // On a task of its own: a read of a frame is several awaits, and one
        // cancelled halfway by something to send would lose the framing.
        let feedback = input.feedback.clone();
        let reader = tokio::spawn(async move {
            while let Ok((msg_type, _, payload)) = read_framed_message(&mut recv).await {
                if msg_type == MSG_GAMEPAD_FEEDBACK {
                    if feedback.send(payload).is_err() {
                        break;
                    }
                } else {
                    tracing::debug!("unexpected message on the input stream: {msg_type:#x}");
                }
            }
        });
        let mut batch_seq: u16 = 0;
        let mut gamepad_seq: u16 = 0;
        loop {
            let mut buf;
            tokio::select! {
                first = input.events.recv() => {
                    let Some(first) = first else { break };
                    // Drain whatever else is waiting into the same frame:
                    // input arrives faster than it is worth sending, and one
                    // frame of several events costs one packet instead of
                    // several.
                    let mut batch = first;
                    while let Ok(more) = input.events.try_recv() {
                        batch.extend_from_slice(&more);
                    }
                    buf = Vec::with_capacity(FRAME_HDR_LEN + batch.len());
                    encode_frame(&mut buf, MSG_INPUT_BATCH, batch_seq, &batch);
                    batch_seq = batch_seq.wrapping_add(1);
                }
                message = input.gamepad.recv(), if gamepad_open => {
                    let Some(message) = message else {
                        gamepad_open = false;
                        continue;
                    };
                    buf = Vec::with_capacity(FRAME_HDR_LEN + message.len());
                    encode_frame(&mut buf, MSG_GAMEPAD, gamepad_seq, &message);
                    gamepad_seq = gamepad_seq.wrapping_add(1);
                }
            }
            if send.write_all(&buf).await.is_err() {
                break;
            }
        }
        reader.abort();
        tracing::info!("input bidi stream closed");
    }
}

/// Whether to stop asking for keyframes once the decoder is running.
///
/// For intra refresh. A stream encoded that way refreshes continuously --
/// every picture carries part of one -- so a request buys a recovery that is
/// arriving anyway and pays for it with the one thing intra refresh was turned
/// on to remove: a key frame, the largest picture there is, sent to a receiver
/// that has just demonstrated it is struggling.
///
/// **Only once the decoder is running.** Intra refresh keeps a running decoder
/// correct; it cannot start one. A decoder joining a stream needs a real IDR
/// before it can output anything, so suppressing from the first frame leaves a
/// client that never decodes at all, waiting for a recovery it is not equipped
/// to use. Nothing else would report that: the stream arrives, the frames
/// reassemble, and the picture stays black.
///
/// Suppression is applied where both sources of a request converge -- the
/// reassembler asks after a gap, the decoder asks after a decode error --
/// because gating either alone would leave the other still asking.
///
/// A switch rather than a decision, because the client cannot see how the far
/// end is encoding. Making it able to is protocol work, and this is here to
/// let the measurement happen first.
fn suppress_idr_once_decoding() -> bool {
    std::env::var("NESVIDEO_NO_IDR_REQUESTS").is_ok_and(|v| v != "0" && !v.is_empty())
}

/// Keyframe requests, receiver reports, encode settings and control mode.
async fn run_control_bidi(
    conn: iroh::endpoint::Connection,
    mut idr_rx: mpsc::Receiver<()>,
    mut hub_msg_rx: mpsc::Receiver<(u8, Vec<u8>)>,
    mut report_rx: mpsc::Receiver<Vec<u8>>,
    mut control_mode_rx: mpsc::Receiver<Vec<u8>>,
    stop_signal: Arc<AtomicBool>,
    decoding_started: Arc<AtomicBool>,
) {
    while !stop_signal.load(Ordering::Relaxed) {
        let Some((mut send, _recv)) = accept_bidi(&conn, BIDI_CONTROL, "control").await else {
            break;
        };
        let mut seq: u16 = 0;
        let suppress_once_decoding = suppress_idr_once_decoding();
        if suppress_once_decoding {
            tracing::info!(
                "keyframe requests will stop once the decoder is running \
                 (NESVIDEO_NO_IDR_REQUESTS)"
            );
        }
        // Asked for up front rather than waiting to be told. Nothing decodes
        // before a key frame, and a decoder joining mid-stream does not always
        // say so: VA-API skips everything before the first sequence header
        // without an error, and under intra refresh the encoder sends no key
        // frame of its own accord, so the picture stayed black until a settings
        // change rebuilt the encoder.
        let mut buf = Vec::with_capacity(FRAME_HDR_LEN);
        encode_frame(&mut buf, MSG_IDR_REQUEST, seq, &[]);
        seq = seq.wrapping_add(1);
        let mut last_idr_req = Instant::now();
        if send.write_all(&buf).await.is_err() {
            tracing::info!("control bidi stream closed");
            continue;
        }
        tracing::info!("asked for a key frame to start decoding");
        loop {
            let (msg_type, payload) = tokio::select! {
                _ = idr_rx.recv() => {
                    if suppress_once_decoding && decoding_started.load(Ordering::Relaxed) {
                        // Drained rather than left queued: the channel is
                        // bounded, and a full one would block whichever task
                        // noticed the breakage rather than merely ignoring it.
                        continue;
                    }
                    let now = Instant::now();
                    // At most one every two seconds. A receiver in trouble asks
                    // continuously, and each request costs a keyframe on a link
                    // that has just demonstrated it is struggling.
                    if now.duration_since(last_idr_req) < Duration::from_secs(2) {
                        continue;
                    }
                    last_idr_req = now;
                    (MSG_IDR_REQUEST, Vec::new())
                }
                mode = control_mode_rx.recv() => match mode {
                    Some(payload) => (MSG_CONTROL_MODE, payload),
                    None => break,
                },
                report = report_rx.recv() => match report {
                    Some(payload) => (MSG_RECEIVER_REPORT, payload),
                    None => break,
                },
                request = hub_msg_rx.recv() => match request {
                    Some((msg_type, payload)) => (msg_type, payload),
                    None => break,
                },
            };
            let mut buf = Vec::with_capacity(FRAME_HDR_LEN + payload.len());
            encode_frame(&mut buf, msg_type, seq, &payload);
            seq = seq.wrapping_add(1);
            if send.write_all(&buf).await.is_err() {
                break;
            }
        }
        tracing::info!("control bidi stream closed");
    }
}

/// Handle one unidirectional stream: cursor, stats, or a single keyframe.
async fn handle_control_stream(
    mut recv: iroh::endpoint::RecvStream,
    cursor_state: Arc<Mutex<CursorState>>,
    pipeline_stats: Arc<Mutex<PipelineStats>>,
    stream_colour: Arc<Mutex<Option<nesprotocol::SurfaceColor>>>,
    keyframe_tx: mpsc::Sender<Inbound>,
) {
    let mut type_buf = [0u8; 1];
    if recv.read_exact(&mut type_buf).await.is_err() {
        tracing::info!("control stream: type read failed, closing");
        return;
    }

    let stream_type = type_buf[0];
    let mut ver_buf = [0u8; 1];
    if recv.read_exact(&mut ver_buf).await.is_err() {
        tracing::info!("control stream: version read failed, closing");
        return;
    }
    let stream_version = ver_buf[0];

    // A peer one version behind sends no keyframe streams at all, so the picture
    // freezes on the first lost fragment and never recovers — a failure that
    // looks like a network problem and is not one. Say so plainly, once.
    if stream_version != STREAM_VERSION {
        static WARNED: AtomicBool = AtomicBool::new(false);
        if !WARNED.swap(true, Ordering::Relaxed) {
            tracing::error!(
                "protocol version mismatch: peer speaks v{stream_version}, this build speaks \
                 v{STREAM_VERSION}. Expect a frozen or broken picture — update both ends."
            );
        }
    }

    match stream_type {
        STREAM_KEYFRAME => {
            // The frame header comes first, on its own, so the sequence number
            // can be announced before the body — very likely still being
            // retransmitted — has arrived. The reassembler needs to know which
            // gap to hold while it is still holdable, and knowing *which* is
            // what keeps the wait off gaps this keyframe cannot repair.
            let mut head = [0u8; FRAME_BODY_HDR_LEN];
            if let Err(e) = recv.read_exact(&mut head).await {
                tracing::debug!("keyframe stream header read failed: {e}");
                return;
            }
            let msg_type = head[0];
            let seq = u16::from_le_bytes([head[1], head[2]]);
            if msg_type != MSG_DATA {
                tracing::debug!("unexpected msg type {msg_type} on a keyframe stream");
                return;
            }
            if keyframe_tx.send(Inbound::Opened { seq }).await.is_err() {
                return;
            }

            // The rest is the frame's payload: one frame, then end of stream, so
            // closing it is what marks the end and there is no length to read.
            let outcome = match recv.read_to_end(MAX_KEYFRAME_BODY).await {
                Ok(payload) => Some(assemble_keyframe(head, payload)),
                Err(e) => {
                    // A keyframe that never finished arriving. The gap it was
                    // being held for is settled on the evidence already in hand.
                    tracing::debug!("keyframe {seq} stream read failed: {e}");
                    None
                }
            };

            // Exactly one of these follows every `Opened`, whatever happened —
            // otherwise the gap keeps waiting on a keyframe that is not coming.
            let _ = keyframe_tx
                .send(outcome.map_or(Inbound::Failed { seq }, Inbound::Frame))
                .await;
        }
        3 => {
            // cursor
            tracing::info!("cursor stream opened (v{stream_version})");
            loop {
                let (msg_type, _seq, payload) = match read_framed_message(&mut recv).await {
                    Ok(f) => f,
                    Err(_) => break,
                };
                match msg_type {
                    CURSOR_UPDATE => {
                        if payload.len() < 9 {
                            continue;
                        }
                        let mut cs = cursor_state.lock().await;
                        cs.x = f32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
                        cs.y = f32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]);
                        let status = payload[8];
                        cs.visible = status != CURSOR_HIDDEN;
                        if status == CURSOR_HIDDEN || status == nesprotocol::input::CURSOR_NAMED {
                            cs.image = None;
                        }
                    }
                    CURSOR_IMAGE => {
                        if payload.len() < 20 {
                            continue;
                        }
                        let x =
                            f32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
                        let y =
                            f32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]);
                        let w = u16::from_le_bytes([payload[8], payload[9]]);
                        let h = u16::from_le_bytes([payload[10], payload[11]]);
                        let hx = u16::from_le_bytes([payload[12], payload[13]]);
                        let hy = u16::from_le_bytes([payload[14], payload[15]]);
                        let rgba_len = u32::from_le_bytes([
                            payload[16],
                            payload[17],
                            payload[18],
                            payload[19],
                        ]) as usize;
                        if rgba_len > payload.len() - 20 || rgba_len > 1024 * 1024 {
                            continue;
                        }
                        let mut cs = cursor_state.lock().await;
                        cs.x = x;
                        cs.y = y;
                        cs.visible = true;
                        let bytes = &payload[20..20 + rgba_len];
                        // A host that resends the image it already sent keeps
                        // the same allocation, which is what tells the
                        // renderer it has nothing new to upload.
                        let rgba = match &cs.image {
                            Some(old)
                                if (old.width, old.height) == (w, h) && *old.rgba == *bytes =>
                            {
                                old.rgba.clone()
                            }
                            _ => std::sync::Arc::from(bytes),
                        };
                        cs.image = Some(CursorImage {
                            width: w,
                            height: h,
                            hotspot_x: hx,
                            hotspot_y: hy,
                            rgba,
                        });
                    }
                    _ => {}
                }
            }
        }
        4 => {
            // stats
            tracing::info!("stats stream opened (v{stream_version})");
            loop {
                let (msg_type, _seq, payload) = match read_framed_message(&mut recv).await {
                    Ok(f) => f,
                    Err(_) => break,
                };
                if msg_type == nesprotocol::MSG_SURFACE_COLOR {
                    match nesprotocol::decode_surface_color(&payload) {
                        Some(colour) => *stream_colour.lock().await = Some(colour),
                        None => tracing::warn!(
                            "unreadable stream colour from the host ({} bytes)",
                            payload.len()
                        ),
                    }
                    continue;
                }
                let mut stats = pipeline_stats.lock().await;
                nesprotocol::stats::decode_stats(msg_type, &payload, &mut stats);
            }
        }
        other => tracing::debug!("unknown stream type: {other}"),
    }
}

/// Length of a frame body's own header: `[1B type][2B seq]`.
///
/// Read off a keyframe stream ahead of the payload, so the frame can be
/// announced before it has fully arrived.
/// Datagrams taken from a connection per read.
///
/// Enough to take a typical frame's fragments in one go; a longer burst simply
/// takes another read, which returns at once with the rest.
const RECV_BATCH: usize = 64;

const FRAME_BODY_HDR_LEN: usize = 3;

/// Rejoin a keyframe's header and payload into the body the reassembler orders.
///
/// The result is byte-for-byte what the datagram path would have reassembled,
/// which is the point: one frame layout regardless of how it arrived.
fn assemble_keyframe(head: [u8; FRAME_BODY_HDR_LEN], payload: Vec<u8>) -> ReliableFrame {
    let seq = u16::from_le_bytes([head[1], head[2]]);
    let keyframe = video_is_keyframe(&payload);

    let mut body = Vec::with_capacity(head.len() + payload.len());
    body.extend_from_slice(&head);
    body.extend_from_slice(&payload);

    ReliableFrame {
        seq,
        body,
        keyframe,
    }
}

/// Read one framed message from a QUIC stream.
/// Frame format: [4B: frame_len u32 LE] [1B: msg_type] [2B: seq u16 LE] [payload: frame_len-3]
async fn read_framed_message(
    recv: &mut iroh::endpoint::RecvStream,
) -> Result<(u8, u16, Vec<u8>), ()> {
    let mut len_buf = [0u8; 4];
    if recv.read_exact(&mut len_buf).await.is_err() {
        return Err(());
    }
    let frame_len = u32::from_le_bytes(len_buf) as usize;
    if !(3..=16 * 1024 * 1024).contains(&frame_len) {
        return Err(());
    }
    let mut frame = vec![0u8; frame_len];
    if recv.read_exact(&mut frame).await.is_err() {
        return Err(());
    }
    let msg_type = frame[0];
    let seq = u16::from_le_bytes([frame[1], frame[2]]);
    Ok((msg_type, seq, frame[3..].to_vec()))
}

#[cfg(test)]
mod audio_seq_tests {
    use super::{audio_ms_per_s, lost_before};

    #[test]
    fn a_gap_in_the_sequence_is_exactly_the_packets_lost() {
        assert_eq!(lost_before(None, 7), 0, "the first packet follows nothing");
        assert_eq!(lost_before(Some(7), 8), 0);
        assert_eq!(lost_before(Some(7), 11), 3);
        assert_eq!(lost_before(Some(u16::MAX), 1), 1, "across the wrap");
    }

    #[test]
    fn a_packet_behind_the_last_conceals_nothing() {
        assert_eq!(lost_before(Some(10), 5), 0);
        assert_eq!(lost_before(Some(9), 9), 0, "a repeat is not a loss");
        assert_eq!(lost_before(Some(3), u16::MAX), 0, "behind, across the wrap");
    }

    #[test]
    fn audio_ms_per_second_uses_the_sender_frame_duration() {
        assert!((audio_ms_per_s(100, 1.0) - 1000.0).abs() < 1e-9);
    }
}
