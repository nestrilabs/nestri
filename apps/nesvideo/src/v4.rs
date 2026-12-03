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

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::bail;
use nesclient::NestriTicket;
use nesclient::v4::{ClientOutput, V4Client, V4Event};
use nesprotocol::v4::codec::{CODEC_ID_AV1, CODEC_ID_H264, CODEC_ID_H265, CODEC_ID_PYROWAVE};
use nesprotocol::v4::control::{AUDIO_LAYOUT_STEREO, ClientProfile};
use nesprotocol::v4::ids::{StreamId, WindowId};
use nesprotocol::v4::media::{MediaHeader, StreamDescriptor};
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

/// Puts one frame's datagrams back together.
///
/// 2A sends no FEC: every packet of a frame is a data packet and `packet_count`
/// is the number of pieces. The host cuts each encoded frame to the media MTU,
/// so a keyframe is many datagrams and the decoder needs the access unit whole.
/// One frame is in flight per stream; a newer `frame_seq` retires the older
/// one, because a client that fell behind wants the freshest picture rather
/// than a complete stale one.
#[derive(Default)]
struct FrameAssembler {
    in_flight: HashMap<StreamId, PartialFrame>,
}

struct PartialFrame {
    seq: u32,
    packets: Vec<Option<Vec<u8>>>,
    received: usize,
    bytes: usize,
}

impl FrameAssembler {
    /// Add one datagram, returning the whole frame when it is complete.
    fn push(&mut self, header: &MediaHeader, data: &[u8]) -> Option<Vec<u8>> {
        // Advisory bit, but a repair packet is not a piece of the access unit.
        // 2A sends none; a later FEC layer reassembles before this point.
        if header.is_repair() {
            return None;
        }
        let index = usize::from(header.packet_index);
        let count = usize::from(header.packet_count);

        let restart = self
            .in_flight
            .get(&header.stream_id)
            .is_none_or(|frame| frame.seq != header.frame_seq || frame.packets.len() != count);
        if restart {
            self.in_flight.insert(
                header.stream_id,
                PartialFrame {
                    seq: header.frame_seq,
                    packets: vec![None; count],
                    received: 0,
                    bytes: 0,
                },
            );
        }

        let complete = {
            let frame = self.in_flight.get_mut(&header.stream_id)?;
            if index >= frame.packets.len() || frame.packets[index].is_some() {
                return None;
            }
            if frame.bytes + data.len() > MAX_FRAME_BYTES {
                self.in_flight.remove(&header.stream_id);
                return None;
            }
            frame.packets[index] = Some(data.to_vec());
            frame.received += 1;
            frame.bytes += data.len();
            frame.received == frame.packets.len()
        };

        if !complete {
            return None;
        }
        let frame = self.in_flight.remove(&header.stream_id)?;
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
    let fallback_codec = config.codec;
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
    let task = app._runtime.spawn(run_session(
        ticket,
        profile,
        encoded_video_tx,
        idr_rx,
        fallback_codec,
        stop,
        window,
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
    fallback_codec: VideoCodec,
    app_stop: Arc<AtomicBool>,
    window: Arc<Window>,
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

    let mut assembler = FrameAssembler::default();
    let mut announced_stream: Option<StreamId> = None;

    'session: loop {
        if app_stop.load(Ordering::Relaxed) {
            return;
        }
        tokio::select! {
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
            }
            event = client.next() => {
                match event {
                    Ok(V4Event::Frame { stream, header, data, .. }) => {
                        let codec = client
                            .session
                            .stream(stream)
                            .and_then(|state| codec_of_descriptor(&state.descriptor));
                        if announced_stream != Some(stream) {
                            announced_stream = Some(stream);
                            tracing::info!(stream, ?codec, "v4 stream assigned");
                        }
                        let codec = codec.unwrap_or(fallback_codec);
                        if let Some(unit) = assembler.push(&header, &data) {
                            match encoded_tx.try_send((unit, codec)) {
                                Ok(()) => {}
                                // Newest-wins: a full channel means the decoder
                                // is behind, and the next frame is fresher.
                                Err(mpsc::error::TrySendError::Full(_)) => {}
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
    use nesprotocol::v4::media::{StreamDescriptor, VideoStreamDescriptor};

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
        let mut header = MediaHeader {
            version: nesprotocol::v4::media::MEDIA_VERSION,
            kind: nesprotocol::v4::media::MediaKind::Video,
            flags: 0,
            reserved: 0,
            stream_id: 7,
            frame_seq: 1,
            packet_index: 0,
            packet_count: 3,
            sent_us: 0,
            ext_len: 0,
        };
        assert_eq!(assembler.push(&header, b"abc"), None);
        header.packet_index = 2;
        assert_eq!(assembler.push(&header, b"ghi"), None);
        header.packet_index = 1;
        assert_eq!(
            assembler.push(&header, b"def"),
            Some(b"abcdefghi".to_vec()),
            "the pieces are joined by packet index, not arrival order"
        );
        assert!(assembler.in_flight.is_empty());
    }

    /// A newer frame retires an incomplete older one: a client that fell behind
    /// wants the freshest picture, not a stale one it can no longer complete.
    #[test]
    fn a_newer_frame_retires_an_incomplete_one() {
        let mut assembler = FrameAssembler::default();
        let mut header = MediaHeader {
            version: nesprotocol::v4::media::MEDIA_VERSION,
            kind: nesprotocol::v4::media::MediaKind::Video,
            flags: 0,
            reserved: 0,
            stream_id: 7,
            frame_seq: 1,
            packet_index: 0,
            packet_count: 3,
            sent_us: 0,
            ext_len: 0,
        };
        assert_eq!(assembler.push(&header, b"abc"), None);
        header.frame_seq = 2;
        header.packet_count = 1;
        assert_eq!(assembler.push(&header, b"new"), Some(b"new".to_vec()));
        assert!(assembler.in_flight.is_empty());
    }
}
