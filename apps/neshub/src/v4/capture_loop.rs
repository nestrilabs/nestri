//! Ingesting the layer's IPC into v4 host events, and commanding the layer.
//!
//! Plan 2A has one producer: `nescapture` writes encoded frames onto its Unix
//! datagram socket. [`CaptureLoop`] owns that socket, turns each well-formed
//! frame into a [`V4Event::Frame`], and hands it to the host task, which owns
//! the [`super::encoded::EncodedSlot`]. The capture side never touches the slot:
//! publishing and packetising happen in one call in the host, so a newer frame
//! can never be packetised under an older capture event's timestamp.
//!
//! Two things are deliberately done here rather than in the host:
//!
//! * The frame sequence. The layer's IPC carries a millisecond timestamp, and
//!   two frames in one millisecond would collide in the slot. Every ingested
//!   frame gets the next value of a `u32` counter instead; the timestamp still
//!   travels as `sent_us`, which is what the client measures with.
//! * The MTU split. `packetise` sends one datagram per payload and never
//!   fragments, so the encoded frame is cut into payloads that fit one datagram
//!   here, once, before the host sees it.
//!
//! Commands travel the other way. [`DatagramCommands`] is the host's
//! [`CaptureCommands`] implementation: it sends the layer the same `nescapture`
//! command datagrams the v2 stack sends, so the encoder understands both. It
//! does not touch the socket from the caller's thread — a worker thread owns
//! the socket, the bounded queue and the keyframe retry — because the caller is
//! the host loop, and the loop must never wait for a peer.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use nesprotocol::v4::codec::{CODEC_ID_AV1, CODEC_ID_H264, CODEC_ID_H265};
use nesprotocol::v4::media::MAX_MEDIA_PAYLOAD;
use nesprotocol::{MSG_ENCODE_SETTINGS, MSG_IDR_REQUEST, encode_bitrate_only};
use nessession::{CapturedFrame, EncodeError, EncodedFrame};
use tokio::net::UnixDatagram;
use tokio::sync::mpsc;

use super::capture::parse_capture;
use super::encoded::CaptureCommands;
use super::host::V4Event;

/// The IPC's encoded frame, cut into one payload per media datagram.
///
/// `packetise` sends one datagram per element and never fragments, so this is
/// the only place a frame is cut. The size is the wire's
/// [`MAX_MEDIA_PAYLOAD`] — [`nesprotocol::v4::media::MAX_MEDIA_DATAGRAM_BYTES`]
/// less the media header — and not `MTU - header`: QUIC's initial 1200-byte
/// path MTU carries only about 1162 bytes of datagram payload, so a 1200-byte
/// datagram is refused with `TooLarge` until path MTU discovery finds more
/// room.
fn split_payload(data: &[u8]) -> Vec<Vec<u8>> {
    data.chunks(MAX_MEDIA_PAYLOAD).map(<[u8]>::to_vec).collect()
}

/// Turns layer IPC datagrams into the events the host consumes.
///
/// Holds the frame counter and the drop counters, so the loop and the tests
/// agree on what a dropped frame is. It publishes nothing: the event it returns
/// is the whole of its output.
pub struct CaptureIngest {
    expected_codec: u16,
    next_seq: u32,
    dropped_malformed: u64,
    dropped_wrong_codec: u64,
}

impl CaptureIngest {
    /// Ingest frames the layer encoded with `expected_codec`.
    ///
    /// The codec is pinned rather than learned: a host that advertised H.264
    /// must not publish the AV1 bytes `nescapture` produces when nobody pinned
    /// its codec, because the client negotiated a decoder for the former.
    pub fn new(expected_codec: u16) -> Self {
        Self {
            expected_codec,
            next_seq: 0,
            dropped_malformed: 0,
            dropped_wrong_codec: 0,
        }
    }

    /// The codec every accepted frame must name.
    pub fn expected_codec(&self) -> u16 {
        self.expected_codec
    }

    /// One datagram in, one host event or nothing out.
    ///
    /// A datagram that is not a well-formed video frame is counted as malformed
    /// and produces nothing. A well-formed frame of another codec is counted
    /// separately: it is not corruption, it is a capture configured against the
    /// host, and telling the two apart is what makes the log actionable.
    pub fn ingest(&mut self, datagram: &[u8]) -> Option<V4Event> {
        let Some(capture) = parse_capture(datagram) else {
            self.dropped_malformed += 1;
            tracing::debug!(
                bytes = datagram.len(),
                dropped = self.dropped_malformed,
                "dropping a malformed layer capture datagram"
            );
            return None;
        };

        if capture.codec_id != self.expected_codec {
            self.dropped_wrong_codec += 1;
            // Once, and then occasionally: a mispinned codec drops every frame,
            // so saying so sixty times a second would bury the reason.
            if self.dropped_wrong_codec == 1 || self.dropped_wrong_codec.is_multiple_of(600) {
                tracing::warn!(
                    codec_id = capture.codec_id,
                    expected = self.expected_codec,
                    dropped = self.dropped_wrong_codec,
                    "dropping layer frames encoded with a codec this host did not pin; \
                     check NESCAPTURE_CODEC"
                );
            }
            return None;
        }

        // Not the IPC's millisecond timestamp: two frames in one millisecond
        // would collide in the slot, and the slot is keyed on this sequence.
        // The timestamp is still what the client measures against, as
        // `sent_us`.
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);

        Some(V4Event::Frame {
            captured: CapturedFrame {
                window: capture.window,
                seq,
                width: capture.width,
                height: capture.height,
                sent_us: capture.sent_us,
                // Capture already encoded the picture; the payload belongs to
                // the EncodedFrame below, and repeating it here would only
                // duplicate a multi-hundred-kilobyte buffer per frame.
                bytes: Vec::new(),
            },
            encoded: EncodedFrame {
                data: split_payload(&capture.data),
                keyframe: capture.keyframe,
            },
            codec_id: capture.codec_id,
        })
    }

    /// Frames refused because they were not well-formed IPC video.
    pub fn dropped_malformed(&self) -> u64 {
        self.dropped_malformed
    }

    /// Frames refused because their codec was not the one this host pinned.
    pub fn dropped_wrong_codec(&self) -> u64 {
        self.dropped_wrong_codec
    }
}

/// The layer capture socket, read into host events until it fails.
///
/// Owns the Unix video socket `nescapture` sends to. Dropping the loop drops
/// the socket, which is how the host learns no more media will arrive.
pub struct CaptureLoop {
    video_ipc: PathBuf,
    ingest: CaptureIngest,
    events: mpsc::Sender<V4Event>,
}

impl CaptureLoop {
    /// A loop that will read `video_ipc` and send frames for `codec_id`.
    ///
    /// Binding happens in [`CaptureLoop::run`], so construction has no side
    /// effects; [`CaptureLoop::startup_check`] is what refuses a configuration
    /// that cannot work before the endpoint starts serving.
    pub fn new(video_ipc: PathBuf, codec_id: u16, events: mpsc::Sender<V4Event>) -> Self {
        Self {
            video_ipc,
            ingest: CaptureIngest::new(codec_id),
            events,
        }
    }

    /// Why this capture cannot produce frames the host pinned, if that is known.
    ///
    /// The layer may start after the hub, so an absent socket file is not an
    /// error here. A codec that is pinned in the environment and cannot be the
    /// one this host expects is different — every frame would be dropped, and
    /// that should fail startup, not the stream.
    pub fn startup_check(&self) -> anyhow::Result<()> {
        let configured = std::env::var("NESCAPTURE_CODEC").ok();
        self.check_configured(configured.as_deref())
    }

    /// [`CaptureLoop::startup_check`] against an explicit setting.
    ///
    /// Split out so the refusal can be tested without writing a process-wide
    /// environment variable from a parallel test.
    fn check_configured(&self, configured: Option<&str>) -> anyhow::Result<()> {
        match codec_conflict(configured, self.ingest.expected_codec()) {
            Some(reason) => Err(anyhow::anyhow!(reason)),
            None => Ok(()),
        }
    }

    /// Read the layer's socket until it is gone.
    ///
    /// Binding and reading only: the codec pin is the caller's check
    /// ([`CaptureLoop::startup_check`]), so the loop itself never reads the
    /// environment and a test can run it without one.
    ///
    /// Ends `Ok` when the host stops receiving: there is no one left to send
    /// to, which is a normal shutdown, not a failure.
    pub async fn run(mut self) -> anyhow::Result<()> {
        let socket = bind_video_socket(&self.video_ipc).map_err(|error| {
            anyhow::anyhow!(
                "bind the layer video socket {}: {error}",
                self.video_ipc.display()
            )
        })?;
        tracing::info!(
            socket = %self.video_ipc.display(),
            codec_id = self.ingest.expected_codec(),
            "reading the layer's video IPC"
        );

        // Sized for the largest keyframe the v2 IPC carries. A datagram longer
        // than this is refused by `parse_capture` (its declared payload length
        // would exceed the datagram we read), not silently cut down.
        let mut buf = vec![0u8; 2 * 1024 * 1024];
        loop {
            let n = match socket.recv(&mut buf).await {
                Ok(n) => n,
                Err(error) => {
                    self.log_drops();
                    return Err(error.into());
                }
            };
            let Some(event) = self.ingest.ingest(&buf[..n]) else {
                continue;
            };
            if self.events.send(event).await.is_err() {
                self.log_drops();
                tracing::info!("v4 host is gone; stopping the layer capture loop");
                return Ok(());
            }
        }
    }

    /// Say what was thrown away, once, when the loop stops.
    ///
    /// A stream that ended without a picture is much easier to explain with the
    /// drop counts in the log than with the absence of one.
    fn log_drops(&self) {
        let malformed = self.ingest.dropped_malformed();
        let wrong_codec = self.ingest.dropped_wrong_codec();
        if malformed > 0 || wrong_codec > 0 {
            tracing::info!(
                malformed,
                wrong_codec,
                "layer capture stopped after dropping datagrams"
            );
        }
    }
}

/// Bind the socket `nescapture` sends encoded frames to.
///
/// A stale socket file from an earlier run is removed first: the layer dials
/// this path, so leaving a dead one behind means frames go to a socket nobody
/// reads. Permissions match the v2 listener (`0o666`), because the layer runs in
/// the game's process, not the hub's user.
fn bind_video_socket(path: &Path) -> std::io::Result<UnixDatagram> {
    if path.exists() {
        let _ = std::fs::remove_file(path);
    }
    let socket = UnixDatagram::bind(path)?;
    let _ = std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o666));
    crate::ipc_listener::set_recv_buffer(&socket, 4 * 1024 * 1024);
    Ok(socket)
}

/// How many times the worker tries one keyframe request.
///
/// A subscribe makes its session ask for a keyframe immediately, and a failure
/// there refuses the subscription outright (`ENCODER_REFUSED`). The layer binds
/// its command socket when it starts, which can be a moment after the hub
/// accepts a client that was already waiting, so the request can race that bind.
/// Three tries over ~250 ms covers the race.
const COMMAND_ATTEMPTS: u32 = 3;

/// The wait between the worker's keyframe attempts.
///
/// On the worker thread, never on the host loop: the loop must not wait for a
/// peer, and this is exactly the kind of wait that would otherwise land there.
const COMMAND_RETRY_DELAY: Duration = Duration::from_millis(125);

/// How many commands may wait for the worker before the queue is full.
///
/// Bounded rather than unbounded: the host loop never waits for the layer, so
/// a dead layer must cost a reported refusal, not a queue that grows with every
/// frame a client asks about.
const COMMAND_QUEUE_CAPACITY: usize = 8;

/// One thing the host wants the layer's encoder to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LayerCommand {
    /// Ask for a keyframe at the layer's next opportunity.
    Keyframe,
    /// Set the encoder's target bitrate, in kbit/s.
    Bitrate(u32),
}

/// The layer's command socket: the host's one way to ask the encoder anything.
///
/// Sends the same datagrams the v2 stack sends, because the far end is the same
/// `nescapture` command listener and it matches on the byte layout.
///
/// Nothing here talks to the socket from the caller's thread. The host loop
/// reaches this from `HostSession` → `EncodedSlotEncoder` → the sink's mutex, so
/// a send that waits — even for the 250 ms a startup retry takes — would hold
/// media and control behind it while a client can ask again. Both calls only
/// enqueue; a worker thread owns the socket, the retry and the logging.
pub struct DatagramCommands {
    /// `None` only while [`Drop`] is closing the queue, before the join.
    commands: Option<std::sync::mpsc::SyncSender<LayerCommand>>,
    worker: Option<std::thread::JoinHandle<()>>,
    /// Set by [`Drop`] so the worker does not drain a backlog on shutdown.
    stopping: Arc<AtomicBool>,
}

impl DatagramCommands {
    /// The socket `nescapture` binds for commands.
    pub const DEFAULT_PATH: &'static str = "/tmp/nescapture-cmd.sock";

    /// A command sink for the layer socket at `path`, with its worker running.
    ///
    /// The socket is unbound and non-blocking: the layer binds the path. The
    /// worker starts here so the first command already has somewhere to go.
    pub fn new(path: impl Into<PathBuf>) -> std::io::Result<Self> {
        let socket = std::os::unix::net::UnixDatagram::unbound()?;
        socket.set_nonblocking(true)?;
        let path = path.into();
        let (commands, incoming) = std::sync::mpsc::sync_channel(COMMAND_QUEUE_CAPACITY);
        let stopping = Arc::new(AtomicBool::new(false));
        let worker_stopping = Arc::clone(&stopping);
        let worker = std::thread::Builder::new()
            .name("neshub-v4-layer-cmd".to_owned())
            .spawn(move || command_worker(socket, path, incoming, worker_stopping))?;
        Ok(Self {
            commands: Some(commands),
            worker: Some(worker),
            stopping,
        })
    }

    /// Hand `command` to the worker without waiting.
    ///
    /// `Err` means the command will never be sent: the queue is full (the layer
    /// is not taking commands) or the worker is gone. Both are reported rather
    /// than swallowed, because a subscription that believes it asked for a
    /// keyframe and did not will wait for one that is never coming.
    fn enqueue(&self, command: LayerCommand) -> Result<(), EncodeError> {
        let Some(commands) = &self.commands else {
            return Err(EncodeError::Failed {
                reason: "the layer command worker is shutting down".to_owned(),
            });
        };
        commands.try_send(command).map_err(|error| {
            let reason = match error {
                std::sync::mpsc::TrySendError::Full(_) => format!(
                    "the layer command queue is full ({COMMAND_QUEUE_CAPACITY} waiting); \
                     the layer is not taking commands"
                ),
                std::sync::mpsc::TrySendError::Disconnected(_) => {
                    "the layer command worker has stopped".to_owned()
                }
            };
            tracing::warn!(%reason, "could not queue a layer command");
            EncodeError::Failed { reason }
        })
    }
}

impl Drop for DatagramCommands {
    /// Stop the worker and wait for it, so no thread outlives the sink.
    ///
    /// The flag is what bounds the join: without it the worker would drain
    /// every queued command first, and each of those may cost a full retry.
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Relaxed);
        // Closing the queue ends `recv` even with commands still waiting.
        drop(self.commands.take());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl CaptureCommands for DatagramCommands {
    /// Queue a keyframe request. Never waits for the layer.
    ///
    /// The worker retries a request the layer's socket was not yet bound for;
    /// the caller only learns whether the request was accepted for delivery.
    fn request_keyframe(&self) -> Result<(), EncodeError> {
        self.enqueue(LayerCommand::Keyframe)
    }

    /// Queue the encoder's bitrate target. Never waits for the layer.
    ///
    /// The worker sends it once: the rate controller asks again on its next
    /// sample, so a retry would only delay the next command behind it.
    fn set_bitrate_kbps(&self, kbps: u32) -> Result<(), EncodeError> {
        self.enqueue(LayerCommand::Bitrate(kbps))
    }
}

/// Deliver queued commands to the layer, off the host loop.
///
/// One keyframe request is retried [`COMMAND_ATTEMPTS`] times; a bitrate change
/// is one attempt. A failure is logged with the socket path, which is the only
/// way a layer that never bound its socket becomes visible: the host loop was
/// told long ago that the request was accepted.
fn command_worker(
    socket: std::os::unix::net::UnixDatagram,
    path: PathBuf,
    incoming: std::sync::mpsc::Receiver<LayerCommand>,
    stopping: Arc<AtomicBool>,
) {
    while let Ok(command) = incoming.recv() {
        if stopping.load(Ordering::Relaxed) {
            break;
        }
        match command {
            LayerCommand::Keyframe => {
                // Exactly one byte: `nescapture` matches `Ok(1) if buf[0] ==
                // MSG_IDR_REQUEST` and ignores anything longer.
                let mut failure = None;
                for attempt in 1..=COMMAND_ATTEMPTS {
                    match socket.send_to(&[MSG_IDR_REQUEST], &path) {
                        Ok(_) => {
                            failure = None;
                            break;
                        }
                        Err(error) => {
                            failure = Some(error);
                            if attempt < COMMAND_ATTEMPTS && !stopping.load(Ordering::Relaxed) {
                                std::thread::sleep(COMMAND_RETRY_DELAY);
                            }
                        }
                    }
                }
                if let Some(error) = failure {
                    tracing::warn!(
                        path = %path.display(),
                        attempts = COMMAND_ATTEMPTS,
                        %error,
                        "the layer never took a keyframe request; the subscription that \
                         asked for one cannot start"
                    );
                }
            }
            LayerCommand::Bitrate(kbps) => {
                // The v2 six-byte payload, not a seven-byte one: the absent
                // depth byte is what tells the layer this is a bitrate change
                // and not a possible depth change, and a depth change costs a
                // keyframe.
                let mut command = Vec::with_capacity(1 + 6);
                command.push(MSG_ENCODE_SETTINGS);
                encode_bitrate_only(&mut command, kbps);
                if let Err(error) = socket.send_to(&command, &path) {
                    tracing::warn!(
                        path = %path.display(),
                        kbps,
                        %error,
                        "the layer did not take a bitrate command; the controller will ask again"
                    );
                }
            }
        }
    }
}

/// Why `NESCAPTURE_CODEC` cannot have produced what this host expects, if it
/// cannot.
///
/// A name this build knows is an instruction, not a hint: `nescapture` names
/// its codec by the same words, so a pin that is not the pinned host codec
/// means every frame this host receives would be dropped. An unset or unknown
/// name leaves the layer probing, which is not something this side can call a
/// conflict.
///
/// `nescapture` does fall back — an AV1 or H.265 request becomes H.264 when the
/// hardware lacks it — so an AV1 pin on a box without AV1 would in fact work.
/// Refusing it anyway is deliberate: the hub cannot see the GPU, and a startup
/// error that names the setting is a much better outcome than a session that
/// silently shows nothing because the box *did* have the encoder the pin asked
/// for.
fn codec_conflict(configured: Option<&str>, expected: u16) -> Option<String> {
    let name = configured?;
    let configured_id = match name.trim().to_ascii_lowercase().as_str() {
        "h264" | "avc" => CODEC_ID_H264,
        "h265" | "hevc" => CODEC_ID_H265,
        "av1" => CODEC_ID_AV1,
        _ => return None,
    };
    if configured_id == expected {
        return None;
    }
    Some(format!(
        "NESCAPTURE_CODEC={name} names codec id {configured_id}, which cannot produce the codec \
         id {expected} this host pinned; pin NESCAPTURE_CODEC to the codec the host advertises"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use nesprotocol::v4::codec::CODEC_ID_H264;
    use nesprotocol::v4::control::{AUDIO_LAYOUT_STEREO, ClientProfile};
    use nesprotocol::v4::media::{MAX_MEDIA_DATAGRAM_BYTES, MEDIA_HEADER_LEN};
    use nesprotocol::{CODEC_AV1, CODEC_H264, FLAG_KEYFRAME};
    use nessession::EncoderFactory;

    use super::super::capture::SYNTHETIC_WINDOW;
    use super::super::encoded::{CaptureFormat, PreEncodedFactory};
    use super::super::host::{V4Host, V4HostConfig};

    fn ipc_frame(codec: u8, flags: u8, timestamp_ms: u32, data: &[u8]) -> Vec<u8> {
        nesprotocol::encode_ipc_frame(
            nesprotocol::STREAM_VIDEO,
            codec,
            flags,
            timestamp_ms,
            1920,
            1080,
            data,
        )
    }

    /// A sink the factory needs and nothing reads: these tests never subscribe
    /// a session, so no command is ever sent.
    struct NoCommands;

    impl CaptureCommands for NoCommands {
        fn request_keyframe(&self) -> Result<(), EncodeError> {
            Ok(())
        }

        fn set_bitrate_kbps(&self, _kbps: u32) -> Result<(), EncodeError> {
            Ok(())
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

    fn host_config() -> V4HostConfig {
        V4HostConfig {
            window: SYNTHETIC_WINDOW,
            width: 1920,
            height: 1080,
            fps: 60,
            codec_id: CODEC_ID_H264,
        }
    }

    /// A bound Unix datagram socket removed when the test ends.
    struct CommandSocket {
        path: PathBuf,
        socket: std::os::unix::net::UnixDatagram,
    }

    impl CommandSocket {
        fn bind(tag: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("neshub-v4-cmd-{}-{tag}.sock", std::process::id()));
            let _ = std::fs::remove_file(&path);
            let socket =
                std::os::unix::net::UnixDatagram::bind(&path).expect("bind command socket");
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("a read timeout");
            Self { path, socket }
        }

        fn recv(&self) -> Vec<u8> {
            let mut buf = [0u8; 256];
            let n = self.socket.recv(&mut buf).expect("one command datagram");
            buf[..n].to_vec()
        }
    }

    impl Drop for CommandSocket {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    #[test]
    fn a_capture_datagram_publishes_a_keyframe_to_the_slot() {
        let mut ingest = CaptureIngest::new(CODEC_ID_H264);
        let payload = vec![0xA5u8; MAX_MEDIA_PAYLOAD + 10];
        let datagram = ipc_frame(CODEC_H264, FLAG_KEYFRAME, 40, &payload);

        let event = ingest
            .ingest(&datagram)
            .expect("a well-formed H.264 keyframe is ingested");
        let V4Event::Frame {
            captured,
            encoded,
            codec_id,
        } = event
        else {
            panic!("a capture becomes a frame event");
        };

        assert_eq!(captured.window, SYNTHETIC_WINDOW);
        assert_eq!(captured.seq, 0, "the first ingested frame is sequence zero");
        assert_eq!(captured.width, 1920);
        assert_eq!(captured.height, 1080);
        assert_eq!(captured.sent_us, 40_000, "the IPC clock is kept as sent_us");
        assert!(
            captured.bytes.is_empty(),
            "the pixels are already encoded; the payload is the EncodedFrame's"
        );
        assert_eq!(codec_id, CODEC_ID_H264);
        assert!(encoded.keyframe, "the IPC keyframe flag is preserved");

        // The host publishes into the window's slot, where a session reads it.
        let mut factory = PreEncodedFactory::new(
            SYNTHETIC_WINDOW,
            CODEC_ID_H264,
            CaptureFormat {
                width: 1920,
                height: 1080,
                fps: 60,
                bit_depth: 8,
                chroma: 0,
            },
            NoCommands,
        );
        let mut encoder = factory
            .create(&profile(), SYNTHETIC_WINDOW)
            .expect("an H.264 profile matches the capture codec");
        let mut host = V4Host::new(factory, host_config());

        let sent = host.handle(V4Event::Frame {
            captured: captured.clone(),
            encoded: encoded.clone(),
            codec_id,
        });
        assert!(
            sent.is_empty(),
            "no client subscribed, so publishing sends nothing"
        );

        assert_eq!(
            encoder
                .encode(&captured)
                .expect("the published frame is ready"),
            vec![encoded],
            "the keyframe the capture loop sent is what the session reads back"
        );
    }

    #[test]
    fn a_multi_mtu_capture_is_split_into_bounded_payloads() {
        assert_eq!(
            MAX_MEDIA_DATAGRAM_BYTES, 1150,
            "the budget is below QUIC's initial 1200-byte path MTU"
        );
        assert_eq!(
            MAX_MEDIA_PAYLOAD, 1126,
            "1150 less the 24-byte media header"
        );
        assert_eq!(
            MAX_MEDIA_PAYLOAD + MEDIA_HEADER_LEN,
            MAX_MEDIA_DATAGRAM_BYTES,
            "a full payload plus the header is exactly one budget"
        );

        let mut ingest = CaptureIngest::new(CODEC_ID_H264);
        let payload: Vec<u8> = (0..2500).map(|i| (i % 251) as u8).collect();
        let datagram = ipc_frame(CODEC_H264, 0, 1, &payload);

        let Some(V4Event::Frame { encoded, .. }) = ingest.ingest(&datagram) else {
            panic!("a delta of three payloads is ingested");
        };

        assert_eq!(encoded.data.len(), 3, "1126 + 1126 + 248");
        assert_eq!(encoded.data[0].len(), MAX_MEDIA_PAYLOAD);
        assert_eq!(encoded.data[1].len(), MAX_MEDIA_PAYLOAD);
        assert_eq!(encoded.data[2].len(), 248);
        for chunk in &encoded.data {
            assert!(!chunk.is_empty(), "no empty payload is ever sent");
            assert!(
                chunk.len() + MEDIA_HEADER_LEN <= MAX_MEDIA_DATAGRAM_BYTES,
                "a {} byte payload makes a {} byte datagram, over the {MAX_MEDIA_DATAGRAM_BYTES} budget",
                chunk.len(),
                chunk.len() + MEDIA_HEADER_LEN
            );
        }
        assert_eq!(
            encoded.data.concat(),
            payload,
            "splitting preserves every byte, in order"
        );
        assert!(!encoded.keyframe);
    }

    #[test]
    fn a_bitrate_command_encodes_the_v2_settings_datagram() {
        let sink = CommandSocket::bind("bitrate");
        let commands = DatagramCommands::new(&sink.path).expect("an unbound command socket");

        commands
            .set_bitrate_kbps(4_500)
            .expect("the layer's socket takes the datagram");

        let mut expected = vec![MSG_ENCODE_SETTINGS];
        encode_bitrate_only(&mut expected, 4_500);
        assert_eq!(
            sink.recv(),
            expected,
            "the layer's own bitrate datagram, byte for byte"
        );
    }

    #[test]
    fn a_keyframe_command_encodes_the_idr_request() {
        let sink = CommandSocket::bind("keyframe");
        let commands = DatagramCommands::new(&sink.path).expect("an unbound command socket");

        commands
            .request_keyframe()
            .expect("the layer's socket takes the datagram");

        assert_eq!(
            sink.recv(),
            vec![MSG_IDR_REQUEST],
            "one byte: the only shape the layer's listener matches"
        );
    }

    /// A subscribe that cannot be told to key is refused, and the layer binds
    /// its command socket when it starts. So the worker retries a request that
    /// arrives a moment early — and the host loop is not the one waiting.
    #[test]
    fn a_keyframe_request_retries_until_the_layer_binds_its_socket() {
        let path =
            std::env::temp_dir().join(format!("neshub-v4-late-cmd-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);

        let layer = {
            let path = path.clone();
            std::thread::spawn(move || {
                // The layer is still starting when the client subscribes.
                std::thread::sleep(Duration::from_millis(60));
                let socket = std::os::unix::net::UnixDatagram::bind(&path).expect("bind late");
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .expect("a read timeout");
                let mut buf = [0u8; 256];
                let n = socket.recv(&mut buf).expect("the retried request arrives");
                let first = buf[..n].to_vec();
                // Exactly once: a retry that also re-sent after success would
                // make the layer key a second time for one request.
                socket
                    .set_read_timeout(Some(Duration::from_millis(200)))
                    .expect("a shorter read timeout");
                let second = socket.recv(&mut buf).is_ok();
                (first, second)
            })
        };

        let commands = DatagramCommands::new(&path).expect("an unbound command socket");
        let started = std::time::Instant::now();
        commands
            .request_keyframe()
            .expect("the request is queued for the worker");
        assert!(
            started.elapsed() < Duration::from_millis(50),
            "the host loop does not wait for the layer: {:?}",
            started.elapsed()
        );

        let (first, second) = layer.join().expect("the layer thread finishes");
        assert_eq!(
            first,
            vec![MSG_IDR_REQUEST],
            "the worker's retry delivers the one-byte request"
        );
        assert!(!second, "and delivers it exactly once");
        let _ = std::fs::remove_file(&path);
    }

    /// The contract the trait states: a call from the host loop never waits for
    /// the peer. With no layer at all, the request is accepted and the worker
    /// takes the 250 ms of retrying off the caller's thread.
    #[test]
    fn a_keyframe_request_returns_immediately_with_no_layer_socket() {
        let path =
            std::env::temp_dir().join(format!("neshub-v4-nocmd-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let commands = DatagramCommands::new(&path).expect("an unbound command socket");

        let started = std::time::Instant::now();
        commands
            .request_keyframe()
            .expect("the request is queued even though nobody is listening");
        assert!(
            started.elapsed() < Duration::from_millis(50),
            "a missing layer socket must not block the host loop: {:?}",
            started.elapsed()
        );
    }

    /// The queue is bounded, and a full one is a reported failure: a session
    /// that believes it asked for a keyframe and did not would wait forever.
    #[test]
    fn a_full_command_queue_is_reported() {
        let path =
            std::env::temp_dir().join(format!("neshub-v4-fullcmd-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        // No layer: the worker spends 250 ms per keyframe, so the queue fills.
        let commands = DatagramCommands::new(&path).expect("an unbound command socket");

        let mut refusal = None;
        for _ in 0..(COMMAND_QUEUE_CAPACITY + 4) {
            if let Err(error) = commands.request_keyframe() {
                refusal = Some(error);
                break;
            }
        }

        let Some(error) = refusal else {
            panic!("a queue of {COMMAND_QUEUE_CAPACITY} must fill when nothing drains it");
        };
        let EncodeError::Failed { reason } = error else {
            panic!("a full queue is a failed command, not a refusal");
        };
        assert!(
            reason.contains("full"),
            "the failure says the queue is full, not something generic: {reason}"
        );
    }

    /// Bitrate is one attempt. The layer binding its socket afterwards does not
    /// rescue the command, and nothing is retried behind the controller's back.
    #[test]
    fn a_bitrate_command_is_a_single_attempt() {
        let path = std::env::temp_dir().join(format!(
            "neshub-v4-late-bitrate-{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let commands = DatagramCommands::new(&path).expect("an unbound command socket");

        let started = std::time::Instant::now();
        commands
            .set_bitrate_kbps(4_500)
            .expect("the change is queued for the worker");
        assert!(
            started.elapsed() < Duration::from_millis(50),
            "a bitrate change does not wait for the layer: {:?}",
            started.elapsed()
        );

        // The worker's single attempt has failed by now; a socket that appears
        // after it must not receive anything, because there is no retry.
        std::thread::sleep(Duration::from_millis(100));
        let socket = std::os::unix::net::UnixDatagram::bind(&path).expect("bind late");
        socket
            .set_read_timeout(Some(Duration::from_millis(250)))
            .expect("a read timeout");
        let mut buf = [0u8; 256];
        assert!(
            socket.recv(&mut buf).is_err(),
            "a bitrate command is one attempt; nothing arrives later"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_malformed_capture_datagram_is_dropped_not_sent() {
        let mut ingest = CaptureIngest::new(CODEC_ID_H264);
        let truncated = {
            let mut datagram = ipc_frame(CODEC_H264, FLAG_KEYFRAME, 1, b"one frame");
            datagram.pop();
            datagram
        };

        for (what, datagram) in [
            ("an empty datagram", Vec::new()),
            ("three bytes", vec![0u8; 3]),
            ("no IPC magic", vec![0xABu8; 64]),
            ("a truncated payload", truncated),
        ] {
            assert!(
                ingest.ingest(&datagram).is_none(),
                "{what} produces no event"
            );
        }

        assert_eq!(
            ingest.dropped_malformed(),
            4,
            "every malformed datagram is counted"
        );
        assert_eq!(ingest.dropped_wrong_codec(), 0);

        let event = ingest
            .ingest(&ipc_frame(CODEC_H264, 0, 2, b"a real frame"))
            .expect("a valid frame after the junk still flows");
        let V4Event::Frame { captured, .. } = event else {
            panic!("a valid frame becomes a frame event");
        };
        assert_eq!(
            captured.seq, 0,
            "dropped datagrams must not consume a sequence number"
        );
        assert_eq!(
            ingest.dropped_malformed(),
            4,
            "the valid frame counts nothing"
        );
    }

    #[test]
    fn a_wrong_codec_capture_is_dropped_and_counted_separately() {
        let mut ingest = CaptureIngest::new(CODEC_ID_H264);

        // `nescapture` defaults to AV1 when nobody pins it. Its bytes parse
        // perfectly well and are still not the H.264 this host advertised.
        let av1 = ipc_frame(CODEC_AV1, FLAG_KEYFRAME, 5, b"av1 bytes");
        assert!(ingest.ingest(&av1).is_none(), "AV1 is not H.264");
        assert_eq!(ingest.dropped_wrong_codec(), 1);
        assert_eq!(
            ingest.dropped_malformed(),
            0,
            "a well-formed frame of another codec is a configuration problem, not corruption"
        );

        let Some(V4Event::Frame { captured, .. }) =
            ingest.ingest(&ipc_frame(CODEC_H264, 0, 6, b"h264 bytes"))
        else {
            panic!("the pinned codec still flows");
        };
        assert_eq!(
            captured.seq, 0,
            "a dropped frame does not advance the sequence the slot is keyed on"
        );
    }

    #[test]
    fn a_configured_capture_codec_that_cannot_match_is_refused_at_startup() {
        for (configured, expected) in [
            (Some("h264"), CODEC_ID_AV1),
            (Some("avc"), CODEC_ID_H265),
            (Some("av1"), CODEC_ID_H265),
            (Some("av1"), CODEC_ID_H264),
            (Some("h265"), CODEC_ID_H264),
            (Some("hevc"), CODEC_ID_H264),
        ] {
            assert!(
                codec_conflict(configured, expected).is_some(),
                "NESCAPTURE_CODEC={configured:?} can never produce codec {expected}"
            );
        }

        // A matching pin is fine, and so is a layer nobody pinned: it may still
        // probe and choose the codec the host advertises. An unknown name is
        // the layer's own problem, not a mismatch this side can assert.
        for (configured, expected) in [
            (Some("h264"), CODEC_ID_H264),
            (Some("avc"), CODEC_ID_H264),
            (Some("h265"), CODEC_ID_H265),
            (Some("hevc"), CODEC_ID_H265),
            (Some("av1"), CODEC_ID_AV1),
            (Some(" H264 "), CODEC_ID_H264),
            (None, CODEC_ID_H264),
            (Some("something-new"), CODEC_ID_H264),
        ] {
            assert!(
                codec_conflict(configured, expected).is_none(),
                "NESCAPTURE_CODEC={configured:?} is not a proven conflict with {expected}"
            );
        }
    }

    /// The refusal is the loop's, not just the helper's: a loop advertising
    /// H.264 refuses to start when the layer is pinned to a codec that cannot
    /// fall back to it.
    #[test]
    fn a_startup_check_refuses_a_capture_codec_that_cannot_match() {
        let (events, _events_rx) = mpsc::channel(1);
        let capture = CaptureLoop::new(PathBuf::from("/nonexistent"), CODEC_ID_H264, events);

        assert!(
            capture.check_configured(Some("h264")).is_ok(),
            "the reference configuration is accepted"
        );
        assert!(
            capture.check_configured(None).is_ok(),
            "an unpinned layer may still pick H.264"
        );

        let err = match capture.check_configured(Some("av1")) {
            Err(error) => error.to_string(),
            Ok(()) => panic!("an AV1 pin cannot produce the H.264 this host advertises"),
        };
        assert!(
            err.contains("av1") && err.contains("NESCAPTURE_CODEC"),
            "the failure names the setting that is wrong: {err}"
        );
    }

    /// The loop's socket is real, so the test drives one datagram through the
    /// socket and out the event channel — the whole seam, not just the parser.
    ///
    /// No `startup_check` here: the codec pin is `main`'s job precisely so this
    /// test does not depend on whatever `NESCAPTURE_CODEC` the environment has.
    #[tokio::test]
    async fn a_capture_loop_reads_the_socket_and_forwards_a_frame_event() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("neshub-v4-video-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);

        let (events, mut events_rx) = mpsc::channel(8);
        let capture = CaptureLoop::new(path.clone(), CODEC_ID_H264, events);
        let task = tokio::spawn(capture.run());

        // The loop binds as it starts; the sender is what the layer is.
        let sender = std::os::unix::net::UnixDatagram::unbound().expect("a sending socket");
        let datagram = ipc_frame(CODEC_H264, FLAG_KEYFRAME, 9, b"fourteen bytes");
        let mut sent = false;
        for _ in 0..100 {
            if sender.send_to(&datagram, &path).is_ok() {
                sent = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(sent, "the loop bound its socket at {}", path.display());

        let event = tokio::time::timeout(Duration::from_secs(5), events_rx.recv())
            .await
            .expect("a frame arrives")
            .expect("the loop is still running");
        let V4Event::Frame { captured, .. } = event else {
            panic!("the socket carries frames");
        };
        assert_eq!(captured.seq, 0);

        drop(events_rx);
        // The loop only learns the host is gone when it next sends, so give it
        // one more frame to refuse.
        let _ = sender.send_to(&datagram, &path);
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("the loop ends when its host channel does")
            .expect("the loop task ends cleanly")
            .expect("a closed host channel is a normal shutdown");
        let _ = std::fs::remove_file(&path);
    }
}
