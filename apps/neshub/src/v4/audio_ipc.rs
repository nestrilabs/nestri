//! The hub's side of the audio IPC: one stream description, then Opus frames.
//!
//! `neswire` connects to this socket, sends one [`AudioConfig`] datagram that
//! describes the stream, and then one `STREAM_AUDIO`/`CODEC_OPUS` datagram per
//! Opus packet. The config is the only place the sample rate, layout, frame
//! duration, bitrate and loss budget are stated, so a hub never repeats the
//! encoder's command line and the two cannot disagree.
//!
//! # What this module decides, and what it does not
//!
//! Parsing and admission only. A frame is turned into an [`AudioFrame`] and
//! handed to the host loop over a bounded channel; nothing here knows about a
//! client, a stream id or a `MediaHeader`. Task 4 owns the fan-out.
//!
//! A datagram that cannot be part of this stream is counted and skipped, never
//! forwarded and never fatal: a frame before the description, another stream
//! type, another codec, an empty payload, a truncated frame, or a description
//! that names a stream v4 cannot carry (48 kHz stereo only). An old `neswire`
//! sends no description at all and would otherwise be rejected at packet rate,
//! so the rejection logs are rate-limited and the counts are what say it
//! happened.
//!
//! # Full channel
//!
//! The host loop is the only consumer and it drains promptly; the channel is
//! bounded so a stalled host costs a bounded amount of memory. Audio frames are
//! real-time data: when the channel is full the newest frame is dropped and
//! counted rather than making the reader wait, because a frame that waited for
//! the host is already too late to play and the wait would let the kernel's
//! receive buffer overflow behind it. The stream description is control, sent
//! once per encoder, so it waits for room instead of being lost.
//!
//! # When the socket closes
//!
//! A `SOCK_DGRAM` socket has no end-of-file: a peer that disconnects is not
//! observable from this end and a zero-length `recv` is an empty datagram, not
//! a close. An empty datagram is therefore counted as malformed and skipped
//! like any other datagram that cannot be part of the stream; it is never a
//! shutdown. Shutdown is the caller's stop signal, which is the only way this
//! reader ends on an idle socket. A receive error stops the reader too. Either
//! way the loop returns its counts instead of panicking.

use std::io;
use std::path::Path;

use nesprotocol::audio_ipc::{AUDIO_CONFIG_MAGIC, AudioConfig, CHANNELS, SAMPLE_RATE};
use nesprotocol::{CODEC_OPUS, STREAM_AUDIO, decode_ipc_frame};
use tokio::net::UnixDatagram;
use tokio::sync::mpsc;

/// How many events may wait for the host loop.
///
/// 10 ms frames fill this in about 2.5 seconds, which is far longer than a
/// healthy host loop takes to drain one event and short enough that a stalled
/// host cannot accumulate audio indefinitely. The bytes per event are one Opus
/// packet, so the bound is tens of kilobytes, not megabytes.
pub const AUDIO_EVENT_QUEUE: usize = 256;

/// The datagram read buffer, matching the v2 audio listener. An Opus packet is
/// a few hundred bytes; a larger datagram is refused by `decode_ipc_frame`'s
/// declared-length check rather than silently cut down.
const AUDIO_READ_BUFFER: usize = 64 * 1024;

/// How many refusals or drops of one kind are skipped between warn lines.
///
/// A peer that sends frames no stream describes rejects every packet at frame
/// rate, and a stalled host drops every frame. The first line is the one that
/// says why, and occasional repeats keep the rate visible without burying the
/// log.
const LOG_INTERVAL: u64 = 600;

/// The receive buffer, the same 4 MiB the v2 audio socket uses: a burst of
/// packets must not be dropped by the kernel while the task is scheduled out.
const AUDIO_RECV_BUFFER: libc::c_int = 4 * 1024 * 1024;

/// One Opus packet and where it belongs in the stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioFrame {
    /// The Opus packet, exactly as the encoder emitted it.
    pub data: Vec<u8>,
    /// Samples per channel from the start of the stream, from the IPC frame's
    /// millisecond timestamp.
    ///
    /// The IPC carries milliseconds, so this is exact at the stream's 48 kHz
    /// only to the millisecond; it is the encoder's own clock, which is what
    /// the v4 media header's sample position means.
    pub sample_position: u64,
    /// This reader's count of accepted frames, from zero.
    ///
    /// The IPC frame has no sequence of its own, so the sequence is assigned
    /// here, in arrival order. It restarts at every accepted stream
    /// description, because that is the encoder stating its stream anew.
    pub frame_seq: u64,
}

/// One thing the audio socket produced, in the order it arrived.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioEvent {
    /// The encoder's description of the stream. Always precedes its frames.
    Config(AudioConfig),
    /// One Opus packet, admitted against the current description.
    Frame(AudioFrame),
}

/// What the reader accepted and refused, for the log and for tests.
///
/// Every count is since the reader started. `frames` counts packets that passed
/// admission; `dropped_full` is how many of those the bounded channel could not
/// take, so `frames - dropped_full` is what the host loop received.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct AudioIpcStats {
    /// Stream descriptions accepted.
    pub configs: u64,
    /// Opus packets admitted against a description.
    pub frames: u64,
    /// Admitted packets dropped because the event channel was full.
    pub dropped_full: u64,
    /// Packets that arrived before any description.
    pub rejected_before_config: u64,
    /// Datagrams carrying another stream type.
    pub rejected_stream: u64,
    /// Packets carrying a codec other than Opus.
    pub rejected_codec: u64,
    /// Datagrams that are not a whole IPC frame, or carry no payload.
    pub rejected_malformed: u64,
    /// Descriptions this module cannot carry: wrong magic/version, or a stream
    /// that is not 48 kHz stereo.
    pub rejected_config: u64,
}

impl AudioIpcStats {
    /// Everything refused, however it was refused.
    pub fn rejected(&self) -> u64 {
        self.rejected_before_config
            + self.rejected_stream
            + self.rejected_codec
            + self.rejected_malformed
            + self.rejected_config
    }
}

/// Reads one `neswire` audio socket into [`AudioEvent`]s.
pub struct AudioIpcReader {
    socket: UnixDatagram,
    /// The description every later frame is admitted against.
    config: Option<AudioConfig>,
    /// The sequence number the next admitted frame gets.
    next_frame_seq: u64,
    stats: AudioIpcStats,
}

impl AudioIpcReader {
    /// Bind the socket `neswire` connects to, at `path`.
    ///
    /// A stale path is removed first, and the socket is left `0666` exactly as
    /// the v2 audio socket is: `neswire` may run as the session's user rather
    /// than the hub's, and the v2 path has always allowed that. A path that
    /// exists and cannot be removed is an error the caller reports, not a
    /// silently missing stream.
    ///
    /// Must be called from a tokio runtime: the socket is registered with the
    /// reactor here.
    pub fn bind(path: &Path) -> io::Result<Self> {
        if path.exists() {
            let _ = std::fs::remove_file(path);
        }
        let socket = UnixDatagram::bind(path)?;
        let _ = std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o666));
        crate::ipc_listener::set_recv_buffer(&socket, AUDIO_RECV_BUFFER);
        Ok(Self::from_socket(socket))
    }

    /// A reader over an already-connected socket, which is how the tests hand
    /// it a real socket pair.
    fn from_socket(socket: UnixDatagram) -> Self {
        Self {
            socket,
            config: None,
            next_frame_seq: 0,
            stats: AudioIpcStats::default(),
        }
    }

    /// Read until `stop` resolves, the socket fails, or the host loop goes away.
    ///
    /// A datagram socket has no peer-close notification and no end-of-file:
    /// the peer can vanish, or send a zero-length datagram, and the reader's
    /// `recv` simply returns zero bytes or waits. Shutdown is therefore the
    /// caller's decision, made through `stop`; resolving it drops the reader's
    /// socket and returns the counts. A zero-length datagram is counted as
    /// malformed and skipped, never treated as the end. A receive error ends
    /// the loop too. The host aborts the task as a backstop, but the signal is
    /// what lets it stop between two datagrams and log what it saw.
    pub async fn run_until<F>(mut self, events: mpsc::Sender<AudioEvent>, stop: F) -> AudioIpcStats
    where
        F: std::future::Future<Output = ()>,
    {
        tokio::pin!(stop);
        let mut buf = vec![0u8; AUDIO_READ_BUFFER];
        loop {
            let received = tokio::select! {
                received = self.socket.recv(&mut buf) => received,
                () = &mut stop => {
                    tracing::info!("the audio IPC reader was stopped");
                    break;
                }
            };
            match received {
                // On `AF_UNIX`/`SOCK_DGRAM` a zero-length read is an empty
                // datagram, not the peer closing; the socket keeps working
                // after it, so count it and keep reading.
                Ok(0) => {
                    self.reject_malformed(0, "an empty datagram");
                }
                Ok(n) => {
                    let Some(event) = self.admit(&buf[..n]) else {
                        continue;
                    };
                    match event {
                        // Control, sent once per encoder: lose it and the whole
                        // stream is unusable, so it waits for room.
                        AudioEvent::Config(_) => {
                            if events.send(event).await.is_err() {
                                tracing::info!(
                                    "the v4 host is gone; stopping the audio IPC reader"
                                );
                                break;
                            }
                        }
                        // Real-time data: a frame that waited for the host is
                        // stale, so a full channel costs this frame and no more.
                        AudioEvent::Frame(_) => match events.try_send(event) {
                            Ok(()) => {}
                            Err(mpsc::error::TrySendError::Full(_)) => {
                                self.stats.dropped_full += 1;
                                let dropped = self.stats.dropped_full;
                                if dropped == 1 || dropped.is_multiple_of(LOG_INTERVAL) {
                                    tracing::warn!(
                                        dropped,
                                        "dropping audio frames: the v4 host loop is not \
                                             draining its audio queue"
                                    );
                                }
                            }
                            Err(mpsc::error::TrySendError::Closed(_)) => {
                                tracing::info!(
                                    "the v4 host is gone; stopping the audio IPC reader"
                                );
                                break;
                            }
                        },
                    }
                }
                Err(error) => {
                    // A bound, unconnected socket never reports its sender's
                    // close, so an error here is a real socket failure. End the
                    // reader; the compositor path keeps serving video.
                    tracing::warn!("audio IPC receive error: {error}");
                    break;
                }
            }
        }
        self.log_totals();
        self.stats
    }

    /// Turn one datagram into an event, or count why it is not one.
    ///
    /// The description is tried first: its magic is not the IPC frame's, so the
    /// two cannot be mistaken for each other, and a description is the one
    /// datagram that is not an IPC frame at all.
    fn admit(&mut self, bytes: &[u8]) -> Option<AudioEvent> {
        if bytes.starts_with(&AUDIO_CONFIG_MAGIC) {
            return self.admit_config(bytes);
        }
        let Some(decoded) = decode_ipc_frame(bytes) else {
            self.reject_malformed(bytes.len(), "not a whole audio IPC frame");
            return None;
        };
        if decoded.stream_type != STREAM_AUDIO {
            self.stats.rejected_stream += 1;
            let rejected = self.stats.rejected_stream;
            if rejected == 1 || rejected.is_multiple_of(LOG_INTERVAL) {
                tracing::warn!(
                    stream_type = decoded.stream_type,
                    rejected,
                    "ignoring a datagram on the audio socket that is not an audio stream"
                );
            }
            return None;
        }
        if decoded.codec != CODEC_OPUS {
            self.stats.rejected_codec += 1;
            let rejected = self.stats.rejected_codec;
            if rejected == 1 || rejected.is_multiple_of(LOG_INTERVAL) {
                tracing::warn!(
                    codec = decoded.codec,
                    rejected,
                    "ignoring an audio frame whose codec is not Opus"
                );
            }
            return None;
        }
        let Some(config) = self.config else {
            // An encoder that never sent a description describes no stream;
            // admitting its packets would mean inventing the rate and layout.
            self.stats.rejected_before_config += 1;
            let rejected = self.stats.rejected_before_config;
            if rejected == 1 || rejected.is_multiple_of(LOG_INTERVAL) {
                tracing::warn!(
                    rejected,
                    "ignoring audio frames received before the encoder described its stream"
                );
            }
            return None;
        };
        // A zero-length payload is not an Opus packet; `decode_ipc_frame`
        // accepts it because the length field is internally consistent, so it
        // is refused here instead of reaching a decoder.
        if decoded.data.is_empty() {
            self.reject_malformed(decoded.data.len(), "an audio frame with no payload");
            return None;
        }

        let sample_position =
            u64::from(decoded.timestamp_ms) * u64::from(config.sample_rate) / 1_000;
        let frame_seq = self.next_frame_seq;
        self.next_frame_seq = self.next_frame_seq.wrapping_add(1);
        self.stats.frames += 1;
        if self.stats.frames == 1 {
            tracing::info!(
                sample_rate = config.sample_rate,
                channels = config.channels,
                frame_duration_us = config.frame_duration_us,
                "the encoder's audio stream is arriving"
            );
        }
        Some(AudioEvent::Frame(AudioFrame {
            data: decoded.data.to_vec(),
            sample_position,
            frame_seq,
        }))
    }

    /// Admit one stream description, or count a stream v4 cannot carry.
    ///
    /// `AudioConfig::decode` already refuses a zero rate, zero channels, a
    /// non-stereo layout, a stereo stream with a channel count that is not two,
    /// and a frame duration outside Opus's range. What it deliberately leaves
    /// open is the rate: a 24 kHz stereo stream is a valid config, but the v4
    /// wire's audio descriptor and its client are built for 48 kHz, so a hub
    /// that announced this one would describe a stream its frames cannot become.
    fn admit_config(&mut self, bytes: &[u8]) -> Option<AudioEvent> {
        let Some(config) = AudioConfig::decode(bytes) else {
            self.reject_config(
                "the datagram is not an audio stream description this version reads",
            );
            return None;
        };
        if config.sample_rate != SAMPLE_RATE || config.channels != CHANNELS {
            self.reject_config("the described stream is not 48 kHz stereo");
            return None;
        }
        // Every accepted description restarts the sequence: the encoder has
        // (re)stated its stream, so the next packet is its first. The log line
        // is for a stream that differs; a repeat is the same stream restated.
        self.next_frame_seq = 0;
        if self.config != Some(config) {
            tracing::info!(
                sample_rate = config.sample_rate,
                channels = config.channels,
                frame_duration_us = config.frame_duration_us,
                bitrate_kbps = config.bitrate_kbps,
                fec_expected_loss = config.fec_expected_loss,
                "the encoder described its audio stream"
            );
        }
        self.config = Some(config);
        self.stats.configs += 1;
        Some(AudioEvent::Config(config))
    }

    fn reject_config(&mut self, reason: &'static str) {
        self.stats.rejected_config += 1;
        let rejected = self.stats.rejected_config;
        if rejected == 1 || rejected.is_multiple_of(LOG_INTERVAL) {
            tracing::warn!(rejected, "refusing an audio stream description: {reason}");
        } else {
            tracing::debug!(rejected, "refusing an audio stream description: {reason}");
        }
    }

    fn reject_malformed(&mut self, len: usize, reason: &'static str) {
        self.stats.rejected_malformed += 1;
        let rejected = self.stats.rejected_malformed;
        if rejected == 1 || rejected.is_multiple_of(LOG_INTERVAL) {
            tracing::warn!(len, rejected, "ignoring an audio datagram: {reason}");
        } else {
            tracing::debug!(len, rejected, "ignoring an audio datagram: {reason}");
        }
    }

    /// Say what was thrown away, once, when the reader stops.
    fn log_totals(&self) {
        let stats = self.stats;
        if stats.rejected() > 0 || stats.dropped_full > 0 {
            tracing::info!(
                configs = stats.configs,
                frames = stats.frames,
                dropped_full = stats.dropped_full,
                rejected_before_config = stats.rejected_before_config,
                rejected_stream = stats.rejected_stream,
                rejected_codec = stats.rejected_codec,
                rejected_malformed = stats.rejected_malformed,
                rejected_config = stats.rejected_config,
                "audio IPC reader stopped after refusing datagrams"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nesprotocol::audio_ipc::LAYOUT_STEREO;
    use nesprotocol::{CODEC_H264, STREAM_VIDEO, encode_ipc_frame};
    use tokio::time::{Duration, timeout};

    const OPUS: &[u8] = &[0xF8, 0xFF, 0xFE, 0x01, 0x02];

    /// A connected socket pair, the way the tests give the reader a real
    /// socket.
    fn pair() -> (AudioIpcReader, UnixDatagram) {
        let (reader, sender) = UnixDatagram::pair().expect("a socket pair");
        (AudioIpcReader::from_socket(reader), sender)
    }

    fn audio_frame(codec: u8, timestamp_ms: u32, payload: &[u8]) -> Vec<u8> {
        encode_ipc_frame(STREAM_AUDIO, codec, 0, timestamp_ms, 0, 0, payload)
    }

    /// Run the reader in a task, send `datagrams`, wait for the `expected`
    /// events they produce, then end the reader through its stop signal.
    ///
    /// Datagram delivery is ordered and the reader handles each datagram
    /// without awaiting between the `recv` and the event it produces, so
    /// seeing the last expected event means every earlier datagram was handled
    /// and the counts are final. The stop signal is the only shutdown: a
    /// datagram socket never reports a closed peer, and a zero-length datagram
    /// is just another rejected datagram.
    async fn drain(
        reader: AudioIpcReader,
        sender: UnixDatagram,
        datagrams: Vec<Vec<u8>>,
        expected_events: usize,
    ) -> (Vec<AudioEvent>, AudioIpcStats) {
        let (tx, mut rx) = mpsc::channel(AUDIO_EVENT_QUEUE);
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(reader.run_until(tx, async move {
            let _ = stop_rx.await;
        }));
        for datagram in datagrams {
            sender.send(&datagram).await.expect("send");
        }
        let mut events = Vec::with_capacity(expected_events);
        for _ in 0..expected_events {
            let event = timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("the reader produces the expected events")
                .expect("the reader is still running");
            events.push(event);
        }
        stop_tx.send(()).expect("the reader is still running");
        let stats = timeout(Duration::from_secs(5), task)
            .await
            .expect("a stopped reader ends")
            .expect("the reader task does not panic");
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        (events, stats)
    }

    /// The description, then its packets, in order; the positions follow the
    /// encoder's millisecond clock and the sequence counts accepted frames.
    #[tokio::test]
    async fn a_description_then_frames_arrive_in_order() {
        let (reader, sender) = pair();
        let (events, stats) = drain(
            reader,
            sender,
            vec![
                AudioConfig::default().encode(),
                audio_frame(CODEC_OPUS, 0, OPUS),
                audio_frame(CODEC_OPUS, 10, &[0x11, 0x22]),
            ],
            3,
        )
        .await;

        assert_eq!(
            events,
            vec![
                AudioEvent::Config(AudioConfig::default()),
                AudioEvent::Frame(AudioFrame {
                    data: OPUS.to_vec(),
                    sample_position: 0,
                    frame_seq: 0,
                }),
                AudioEvent::Frame(AudioFrame {
                    data: vec![0x11, 0x22],
                    sample_position: 480,
                    frame_seq: 1,
                }),
            ]
        );
        assert_eq!(stats.configs, 1);
        assert_eq!(stats.frames, 2);
        assert_eq!(stats.rejected(), 0);
    }

    /// A frame the description has not arrived for names no rate or layout, so
    /// it is refused rather than guessed at.
    #[tokio::test]
    async fn a_frame_before_the_description_is_refused() {
        let (reader, sender) = pair();
        let (events, stats) = drain(
            reader,
            sender,
            vec![
                audio_frame(CODEC_OPUS, 0, OPUS),
                AudioConfig::default().encode(),
                audio_frame(CODEC_OPUS, 10, OPUS),
            ],
            2,
        )
        .await;

        assert_eq!(
            events,
            vec![
                AudioEvent::Config(AudioConfig::default()),
                AudioEvent::Frame(AudioFrame {
                    data: OPUS.to_vec(),
                    sample_position: 480,
                    frame_seq: 0,
                }),
            ]
        );
        assert_eq!(stats.configs, 1);
        assert_eq!(stats.frames, 1);
        assert_eq!(stats.rejected_before_config, 1);
        assert_eq!(stats.rejected(), 1);
    }

    /// Another codec on the audio socket is counted, not forwarded, and the
    /// next real packet still arrives.
    #[tokio::test]
    async fn a_frame_with_another_codec_is_refused() {
        let (reader, sender) = pair();
        let (events, stats) = drain(
            reader,
            sender,
            vec![
                AudioConfig::default().encode(),
                audio_frame(CODEC_H264, 0, OPUS),
                audio_frame(CODEC_OPUS, 10, OPUS),
            ],
            2,
        )
        .await;

        assert_eq!(stats.rejected_codec, 1);
        assert_eq!(stats.frames, 1);
        assert_eq!(events.len(), 2, "the description and the one Opus packet");
        assert!(matches!(
            &events[1],
            AudioEvent::Frame(frame) if frame.frame_seq == 0
        ));
    }

    /// The audio socket carries only `STREAM_AUDIO`; a video frame that lands
    /// here is a binding mistake worth counting.
    #[tokio::test]
    async fn a_datagram_of_another_stream_type_is_refused() {
        let (reader, sender) = pair();
        let (events, stats) = drain(
            reader,
            sender,
            vec![
                AudioConfig::default().encode(),
                encode_ipc_frame(STREAM_VIDEO, CODEC_H264, 0, 0, 64, 64, OPUS),
                audio_frame(CODEC_OPUS, 10, OPUS),
            ],
            2,
        )
        .await;

        assert_eq!(stats.rejected_stream, 1);
        assert_eq!(stats.frames, 1);
        assert_eq!(events.len(), 2);
    }

    /// v4's wire describes 48 kHz stereo. A well-formed description of another
    /// rate names a stream this host cannot carry, so it is refused and its
    /// frames stay unconfigured — the description after it is the one that
    /// takes effect, which is also the fence this test waits on.
    #[tokio::test]
    async fn a_description_of_another_rate_is_refused() {
        let (reader, sender) = pair();
        let other_rate = AudioConfig {
            sample_rate: 24_000,
            ..AudioConfig::default()
        };
        assert_eq!(
            AudioConfig::decode(&other_rate.encode()),
            Some(other_rate),
            "24 kHz is a valid description; the v4 hub refuses it, not the codec"
        );
        let (events, stats) = drain(
            reader,
            sender,
            vec![
                other_rate.encode(),
                audio_frame(CODEC_OPUS, 0, OPUS),
                AudioConfig::default().encode(),
            ],
            1,
        )
        .await;

        assert_eq!(
            events,
            vec![AudioEvent::Config(AudioConfig::default())],
            "only the 48 kHz description after the refused one was admitted"
        );
        assert_eq!(stats.configs, 1);
        assert_eq!(stats.rejected_config, 1);
        assert_eq!(stats.rejected_before_config, 1);
    }

    /// A description naming a stream `AudioConfig::decode` cannot read (here,
    /// six channels under the stereo layout) is a malformed description, not a
    /// malformed frame.
    #[tokio::test]
    async fn a_description_with_wrong_channels_is_refused() {
        let (reader, sender) = pair();
        let surround = AudioConfig {
            layout: LAYOUT_STEREO,
            channels: 6,
            ..AudioConfig::default()
        };
        assert_eq!(AudioConfig::decode(&surround.encode()), None);
        let (events, stats) = drain(
            reader,
            sender,
            vec![
                surround.encode(),
                audio_frame(CODEC_OPUS, 0, OPUS),
                AudioConfig::default().encode(),
            ],
            1,
        )
        .await;

        assert_eq!(events, vec![AudioEvent::Config(AudioConfig::default())]);
        assert_eq!(stats.configs, 1);
        assert_eq!(stats.rejected_config, 1);
        assert_eq!(stats.rejected_before_config, 1);
    }

    /// A truncated frame and an empty payload are skipped; the next whole
    /// packet still arrives with the next sequence number.
    #[tokio::test]
    async fn a_truncated_or_empty_frame_is_skipped() {
        let (reader, sender) = pair();
        let whole = audio_frame(CODEC_OPUS, 10, OPUS);
        let truncated = whole[..whole.len() - 1].to_vec();
        let (events, stats) = drain(
            reader,
            sender,
            vec![
                AudioConfig::default().encode(),
                truncated,
                audio_frame(CODEC_OPUS, 0, &[]),
                whole,
            ],
            2,
        )
        .await;

        assert_eq!(stats.rejected_malformed, 2);
        assert_eq!(stats.frames, 1);
        assert_eq!(
            events,
            vec![
                AudioEvent::Config(AudioConfig::default()),
                AudioEvent::Frame(AudioFrame {
                    data: OPUS.to_vec(),
                    sample_position: 480,
                    frame_seq: 0,
                }),
            ]
        );
    }

    /// A datagram that is not an IPC frame at all is counted as malformed and
    /// the reader keeps going.
    #[tokio::test]
    async fn a_foreign_datagram_is_counted_and_skipped() {
        let (reader, sender) = pair();
        let (events, stats) = drain(
            reader,
            sender,
            vec![
                AudioConfig::default().encode(),
                b"not an ipc frame".to_vec(),
                audio_frame(CODEC_OPUS, 0, OPUS),
            ],
            2,
        )
        .await;

        assert_eq!(stats.rejected_malformed, 1);
        assert_eq!(stats.frames, 1);
        assert_eq!(events.len(), 2);
    }

    /// A datagram socket cannot report that its peer went away, so the reader
    /// is stopped the way the host stops it: the stop signal resolves, the
    /// socket is dropped, and the task returns its counts instead of waiting
    /// forever on a socket no encoder owns.
    #[tokio::test]
    async fn a_stop_signal_ends_the_reader() {
        let (reader, sender) = pair();
        let (tx, mut rx) = mpsc::channel(AUDIO_EVENT_QUEUE);
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(reader.run_until(tx, async move {
            let _ = stop_rx.await;
        }));
        sender
            .send(&AudioConfig::default().encode())
            .await
            .expect("send");
        // Wait until the reader has consumed the description, so the stop is
        // the only thing left for it to act on.
        timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("the description arrives")
            .expect("the reader is running");
        stop_tx.send(()).expect("the reader is still running");

        let stats = timeout(Duration::from_secs(5), task)
            .await
            .expect("a stopped reader ends")
            .expect("the reader task does not panic");
        assert_eq!(stats.configs, 1);
        assert_eq!(stats.frames, 0);
    }

    /// On `AF_UNIX`/`SOCK_DGRAM` a zero-length read is an empty datagram, not
    /// the peer closing: it is counted as malformed and skipped, and the
    /// reader keeps delivering the datagrams that follow it.
    #[tokio::test]
    async fn a_zero_length_datagram_is_counted_and_skipped() {
        let (reader, sender) = pair();
        let (events, stats) = drain(
            reader,
            sender,
            vec![
                AudioConfig::default().encode(),
                Vec::new(),
                audio_frame(CODEC_OPUS, 0, OPUS),
            ],
            2,
        )
        .await;

        assert_eq!(
            events.len(),
            2,
            "the description and the packet after the empty datagram"
        );
        assert_eq!(stats.rejected_malformed, 1);
        assert_eq!(stats.frames, 1);
        assert!(
            matches!(&events[1], AudioEvent::Frame(frame) if frame.frame_seq == 0),
            "the frame after the empty datagram still arrives"
        );
    }

    /// The channel is bounded and the reader never waits on a full one for a
    /// frame: frames beyond the capacity are counted and dropped, and the
    /// delivered plus the dropped equal the packets admitted.
    ///
    /// A second description is control (see the next test), so it is used as
    /// the fence: it can only be delivered after every frame before it was
    /// handled, which makes the drop count final without a sleep.
    #[tokio::test]
    async fn a_full_event_channel_drops_frames_and_stays_bounded() {
        let (reader, sender) = pair();
        let capacity = 2;
        let (tx, mut rx) = mpsc::channel(capacity);
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(reader.run_until(tx, async move {
            let _ = stop_rx.await;
        }));

        sender
            .send(&AudioConfig::default().encode())
            .await
            .expect("send");
        let total = 20u32;
        for n in 0..total {
            sender
                .send(&audio_frame(CODEC_OPUS, n * 10, OPUS))
                .await
                .expect("send");
        }
        sender
            .send(&AudioConfig::default().encode())
            .await
            .expect("send the fence description");

        let mut delivered_frames = 0;
        let mut delivered_configs = 0;
        while delivered_configs < 2 {
            let event = timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("the fence description is delivered")
                .expect("the reader is still running");
            match event {
                AudioEvent::Config(_) => delivered_configs += 1,
                AudioEvent::Frame(_) => delivered_frames += 1,
            }
        }
        stop_tx.send(()).expect("the reader is still running");
        let stats = timeout(Duration::from_secs(5), task)
            .await
            .expect("a stopped reader ends")
            .expect("the reader task does not panic");

        assert_eq!(stats.configs, 2);
        assert_eq!(stats.frames, u64::from(total));
        assert_eq!(delivered_configs, 2, "control is never dropped");
        assert!(
            delivered_frames <= capacity,
            "the channel never held more than its capacity"
        );
        assert_eq!(
            delivered_frames as u64 + stats.dropped_full,
            u64::from(total),
            "every admitted frame was delivered or counted as dropped"
        );
        assert!(stats.dropped_full > 0, "this test needs a full channel");
    }

    /// The description is control: when the channel is full the reader waits
    /// for room with `send().await` instead of dropping it, so a full queue
    /// costs frames but never the description that makes them playable.
    #[tokio::test]
    async fn a_full_event_channel_still_delivers_a_description() {
        let (reader, sender) = pair();
        let capacity = 1;
        let (tx, mut rx) = mpsc::channel(capacity);
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(reader.run_until(tx, async move {
            let _ = stop_rx.await;
        }));

        sender
            .send(&AudioConfig::default().encode())
            .await
            .expect("send");
        // Enough frames that the reader is filling the channel and dropping
        // while the test is still reading: each read frees one slot, so at
        // most one frame can be delivered per read and the drop count cannot
        // be zero.
        let total = 1_000u32;
        for n in 0..total {
            sender
                .send(&audio_frame(CODEC_OPUS, n * 10, OPUS))
                .await
                .expect("send");
        }
        let twenty_ms = AudioConfig {
            frame_duration_us: 20_000,
            ..AudioConfig::default()
        };
        sender.send(&twenty_ms.encode()).await.expect("send");

        let mut delivered_frames = 0;
        let mut delivered_configs = 0;
        let second = loop {
            let event = timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("the description survives a full channel")
                .expect("the reader is still running");
            match event {
                AudioEvent::Config(config) => {
                    delivered_configs += 1;
                    if delivered_configs == 2 {
                        break config;
                    }
                }
                AudioEvent::Frame(_) => delivered_frames += 1,
            }
        };
        assert_eq!(
            second, twenty_ms,
            "send().await preserved the description the full channel would have dropped"
        );
        stop_tx.send(()).expect("the reader is still running");
        let stats = timeout(Duration::from_secs(5), task)
            .await
            .expect("a stopped reader ends")
            .expect("the reader task does not panic");

        assert_eq!(stats.configs, 2);
        assert_eq!(stats.frames, u64::from(total));
        assert!(stats.dropped_full > 0, "this test needs a full channel");
        assert_eq!(
            delivered_frames as u64 + stats.dropped_full,
            u64::from(total),
            "every admitted frame was delivered or counted as dropped"
        );
    }

    /// A new description on the same socket is an encoder restart: the
    /// sequence starts over and the new description is published before its
    /// frames.
    #[tokio::test]
    async fn a_new_description_restarts_the_sequence() {
        let (reader, sender) = pair();
        let twenty_ms = AudioConfig {
            frame_duration_us: 20_000,
            ..AudioConfig::default()
        };
        let (events, stats) = drain(
            reader,
            sender,
            vec![
                AudioConfig::default().encode(),
                audio_frame(CODEC_OPUS, 0, OPUS),
                twenty_ms.encode(),
                audio_frame(CODEC_OPUS, 0, OPUS),
            ],
            4,
        )
        .await;

        assert_eq!(
            events,
            vec![
                AudioEvent::Config(AudioConfig::default()),
                AudioEvent::Frame(AudioFrame {
                    data: OPUS.to_vec(),
                    sample_position: 0,
                    frame_seq: 0,
                }),
                AudioEvent::Config(twenty_ms),
                AudioEvent::Frame(AudioFrame {
                    data: OPUS.to_vec(),
                    sample_position: 0,
                    frame_seq: 0,
                }),
            ],
            "the restarted stream's first packet is sequence zero again"
        );
        assert_eq!(stats.configs, 2);
        assert_eq!(stats.frames, 2);
    }

    /// Every accepted description restarts the sequence, including a repeat of
    /// the same one: the encoder restating its stream starts the stream over.
    #[tokio::test]
    async fn a_repeated_description_also_restarts_the_sequence() {
        let (reader, sender) = pair();
        let (events, stats) = drain(
            reader,
            sender,
            vec![
                AudioConfig::default().encode(),
                audio_frame(CODEC_OPUS, 0, OPUS),
                audio_frame(CODEC_OPUS, 10, OPUS),
                AudioConfig::default().encode(),
                audio_frame(CODEC_OPUS, 0, OPUS),
            ],
            5,
        )
        .await;

        let sequences: Vec<u64> = events
            .iter()
            .filter_map(|event| match event {
                AudioEvent::Frame(frame) => Some(frame.frame_seq),
                AudioEvent::Config(_) => None,
            })
            .collect();
        assert_eq!(
            sequences,
            vec![0, 1, 0],
            "the repeated description starts the sequence over"
        );
        assert_eq!(stats.configs, 2);
        assert_eq!(stats.frames, 3);
    }
}
