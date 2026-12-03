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
//! command datagrams the v2 stack sends, so the encoder understands both.

use std::path::{Path, PathBuf};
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

/// How many times one keyframe request is tried before it is reported.
///
/// A subscribe makes its session ask for a keyframe immediately, and a failure
/// there refuses the subscription outright (`ENCODER_REFUSED`). The layer binds
/// its command socket when it starts, which can be a moment after the hub
/// accepts a client that was already waiting, so the first attempt of a session
/// can race that bind. Three tries over ~250 ms covers the race.
const COMMAND_ATTEMPTS: u32 = 3;

/// The wait between keyframe-request attempts.
///
/// Bounded on purpose: the trait is called from the host loop, so the whole
/// retry costs 250 ms at worst and only when the layer is not answering at all.
const COMMAND_RETRY_DELAY: Duration = Duration::from_millis(125);

/// The layer's command socket: the host's one way to ask the encoder anything.
///
/// Sends the same datagrams the v2 stack sends, because the far end is the same
/// `nescapture` command listener and it matches on the byte layout.
pub struct DatagramCommands {
    socket: std::os::unix::net::UnixDatagram,
    path: PathBuf,
}

impl DatagramCommands {
    /// The socket `nescapture` binds for commands.
    pub const DEFAULT_PATH: &'static str = "/tmp/nescapture-cmd.sock";

    /// A command sink for the layer socket at `path`.
    ///
    /// The socket is unbound and non-blocking: the layer binds the path, and a
    /// command is sent from the host loop, which must not wait for a peer that
    /// stopped reading. A full queue is a reported failure, not a stall.
    pub fn new(path: impl Into<PathBuf>) -> std::io::Result<Self> {
        let socket = std::os::unix::net::UnixDatagram::unbound()?;
        socket.set_nonblocking(true)?;
        Ok(Self {
            socket,
            path: path.into(),
        })
    }

    /// Send `bytes`, up to `attempts` times, sleeping between attempts.
    ///
    /// The sleep is the only blocking part and it is bounded by
    /// `attempts * COMMAND_RETRY_DELAY`; there is no wait on the peer itself,
    /// because the socket is non-blocking. A final failure names the path, so a
    /// layer that never bound its socket is one log line away from being
    /// obvious.
    fn send(&self, bytes: &[u8], attempts: u32) -> Result<(), EncodeError> {
        let mut error = None;
        for attempt in 1..=attempts {
            match self.socket.send_to(bytes, &self.path) {
                Ok(_) => return Ok(()),
                Err(failed) => {
                    error = Some(failed);
                    if attempt < attempts {
                        std::thread::sleep(COMMAND_RETRY_DELAY);
                    }
                }
            }
        }
        let error = error.expect("at least one attempt runs");
        tracing::warn!(
            path = %self.path.display(),
            attempts,
            %error,
            "the layer did not take a command; the encoder cannot be told about it"
        );
        Err(EncodeError::Failed {
            reason: format!(
                "could not send a layer command to {} after {attempts} attempt(s): {error}",
                self.path.display()
            ),
        })
    }
}

impl CaptureCommands for DatagramCommands {
    /// Ask for a keyframe, retrying briefly.
    ///
    /// A subscribe refuses the subscription when this fails, so a layer whose
    /// command socket appears a moment late would cost the client its stream
    /// for no reason. Retried, not queued: the request is a datagram the layer
    /// either got or did not.
    fn request_keyframe(&self) -> Result<(), EncodeError> {
        // Exactly one byte: `nescapture` matches `Ok(1) if buf[0] ==
        // MSG_IDR_REQUEST` and ignores anything longer.
        self.send(&[MSG_IDR_REQUEST], COMMAND_ATTEMPTS)
    }

    /// Set the encoder's bitrate target, once.
    ///
    /// Not retried: the rate controller asks again on its next sample, so a
    /// retry here would only stall a media loop that has work to do.
    fn set_bitrate_kbps(&self, kbps: u32) -> Result<(), EncodeError> {
        // The v2 six-byte payload, not a seven-byte one: the absent depth byte
        // is what tells the layer this is a bitrate change and not a possible
        // depth change, and a depth change costs a keyframe.
        let mut command = Vec::with_capacity(1 + 6);
        command.push(MSG_ENCODE_SETTINGS);
        encode_bitrate_only(&mut command, kbps);
        self.send(&command, 1)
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
    use super::super::encoded::PreEncodedFactory;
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
        let mut factory = PreEncodedFactory::new(SYNTHETIC_WINDOW, CODEC_ID_H264, NoCommands);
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
    /// its command socket when it starts. So a request that arrives a moment
    /// early is retried, not turned into a lost subscription.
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
                buf[..n].to_vec()
            })
        };

        let commands = DatagramCommands::new(&path).expect("an unbound command socket");
        commands
            .request_keyframe()
            .expect("the later attempt lands once the layer is up");

        assert_eq!(
            layer.join().expect("the layer thread finishes"),
            vec![MSG_IDR_REQUEST],
            "the retry delivers the same one-byte request, once"
        );
        let _ = std::fs::remove_file(&path);
    }

    /// When the layer never appears, the failure is reported and it names the
    /// socket, so "connected but stuck" has a cause in the log. It is bounded:
    /// the retry is a handful of milliseconds, not a wait on the peer.
    #[test]
    fn a_keyframe_request_with_no_layer_socket_is_reported_with_the_path() {
        let path =
            std::env::temp_dir().join(format!("neshub-v4-nocmd-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let commands = DatagramCommands::new(&path).expect("an unbound command socket");

        let started = std::time::Instant::now();
        let error = commands
            .request_keyframe()
            .expect_err("no layer socket, no delivery");
        let elapsed = started.elapsed();

        let EncodeError::Failed { reason } = error else {
            panic!("a missing layer socket is a failed command, not a refusal");
        };
        assert!(
            reason.contains(&path.display().to_string()),
            "the failure names the socket it could not reach: {reason}"
        );
        assert!(
            elapsed >= Duration::from_millis(200),
            "the request was retried before giving up: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "the retry is bounded, not a wait on the peer: {elapsed:?}"
        );

        // A bitrate command is not retried: the controller asks again on its
        // next sample, and stalling the media loop would buy nothing.
        let started = std::time::Instant::now();
        assert!(commands.set_bitrate_kbps(4_500).is_err());
        assert!(
            started.elapsed() < Duration::from_millis(100),
            "a bitrate command is one attempt: {:?}",
            started.elapsed()
        );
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
