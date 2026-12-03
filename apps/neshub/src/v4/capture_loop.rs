//! Ingesting the layer's IPC into v4 host events, and commanding the layer.
//!
//! Plan 2A has one producer: `nescapture` writes encoded frames onto its Unix
//! datagram socket. [`CaptureLoop`] owns that socket, turns each well-formed
//! frame into a [`V4Event::Frame`], and hands it to the host task, which owns
//! the [`super::encoded::EncodedSlot`]. The capture side never touches the slot:
//! publishing and packetising happen in one call in the host, so a newer frame
//! can never be packetised under an older capture event's timestamp.
//!
//! Plan 2B2's catalog host has the same producer but several surfaces: each
//! window's layer runs in its own process, and the compositor names the pid in
//! `WindowIpc::LayerStream`. A catalog host therefore builds the loop with
//! [`CaptureAttribution::SenderPid`]: the socket carries `SO_PASSCRED` and is
//! `0600`, every datagram's sender pid comes from the kernel's
//! `SCM_CREDENTIALS`, and the frame travels as [`V4Event::LayerFrame`] for the
//! host to attribute. The pid is never read from the payload — a capture that
//! could name its own process could claim another window's — and a sender from
//! another uid is dropped and counted, because a layer in another user's
//! process is not this hub's to encode.
//!
//! That path has no codec pin. A window's codec is announced per window by the
//! compositor's `LayerStream` and held by the hybrid factory, so the host's
//! per-window entry is what decides whether a frame is that window's picture.
//! The 2A synthetic path keeps its pin: it advertises one window at one codec.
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

use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use nesprotocol::v4::WindowId;
use nesprotocol::v4::codec::{CODEC_ID_AV1, CODEC_ID_H264, CODEC_ID_H265};
use nesprotocol::v4::media::MAX_MEDIA_PAYLOAD;
use nesprotocol::{MSG_ENCODE_SETTINGS, MSG_IDR_REQUEST, encode_bitrate_only};
use nessession::{CapturedFrame, EncodeError, EncodedFrame};
use tokio::io::unix::AsyncFd;
use tokio::net::UnixDatagram;
use tokio::sync::mpsc;

use super::capture::{SYNTHETIC_WINDOW, UNMAPPED_WINDOW, parse_capture, parse_capture_for};
use super::encoded::CaptureCommands;
use super::host::V4Event;

/// The largest layer datagram read from the video socket.
///
/// Sized for the largest keyframe the v2 IPC carries, not for a window IPC
/// message: the layer's video datagrams are encoded pictures, and a keyframe is
/// hundreds of kilobytes. A datagram longer than this is refused whole — the
/// kernel reports `MSG_TRUNC`, and a cut frame is never parsed or attributed.
const MAX_LAYER_FRAME_BYTES: usize = 2 * 1024 * 1024;

/// The control-data room one credential read reserves.
///
/// `SCM_CREDENTIALS` is one `cmsghdr` and one `struct ucred`. Four 64-bit words
/// round up past that with alignment to spare; a message whose control data did
/// not fit is refused rather than read without its sender.
const CREDENTIAL_CONTROL_WORDS: usize = 4;

/// How a captured frame is attributed to a window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureAttribution {
    /// Plan 2A: the layer captures one surface, which the host advertises as
    /// this synthetic window. A plain `recv`: no credentials are read, because
    /// there is nothing to distinguish.
    ///
    /// The codec is pinned here because the 2A catalog advertises exactly one
    /// window at exactly one codec, and a client negotiated its decoder for it.
    /// A frame of another codec is dropped before it reaches the host.
    Synthetic {
        /// The window every frame is published as.
        window: WindowId,
        /// The codec the host pinned for that window.
        codec_id: u16,
    },
    /// Plan 2B2: the frame belongs to whichever window the compositor's
    /// `LayerStream` binds the sending pid to. Requires `SO_PASSCRED` and
    /// `recvmsg`; the pid comes only from `SCM_CREDENTIALS`.
    ///
    /// Nothing is pinned here. The hybrid factory accepts a per-window codec
    /// from `LayerStream`, so a process-wide pin would drop a layer this host
    /// has an entry for — and, worse, make it look like the layer never spoke.
    /// The host's per-window codec and picture entry is the gate.
    SenderPid,
}

/// One layer frame and the process it came from.
///
/// The pid selects the window: the host turns it into a `WindowId` with the
/// map the compositor's `LayerStream` messages build. `captured.window` is
/// [`UNMAPPED_WINDOW`] here on purpose — this side has no idea which catalog
/// window a pid supplies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayerCapture {
    /// The sending process, from the socket's `SCM_CREDENTIALS`.
    pub pid: u32,
    /// What capture produced.
    pub captured: CapturedFrame,
    /// What the layer encoded for it.
    pub encoded: EncodedFrame,
    /// The v4 codec id the IPC frame named.
    pub codec_id: u16,
}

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
    /// The codec every accepted frame must name, when this path has a pin.
    ///
    /// `Some` for the 2A synthetic window, whose catalog entry promises one
    /// codec. `None` on the pid-attributed path: each window's layer entry is
    /// the gate there, and it lives in the host, not here.
    expected_codec: Option<u16>,
    /// The window every capture names before the host sees it.
    ///
    /// [`SYNTHETIC_WINDOW`] in 2A; [`UNMAPPED_WINDOW`] on the pid-attributed
    /// path, where the host replaces it with the mapped window.
    window: WindowId,
    next_seq: u32,
    dropped_malformed: u64,
    dropped_wrong_codec: u64,
}

impl CaptureIngest {
    /// Ingest frames the layer encoded with `expected_codec`, as the 2A
    /// synthetic window.
    ///
    /// The codec is pinned rather than learned: a host that advertised H.264
    /// must not publish the AV1 bytes `nescapture` produces when nobody pinned
    /// its codec, because the client negotiated a decoder for the former.
    pub fn new(expected_codec: u16) -> Self {
        Self::naming(Some(expected_codec), SYNTHETIC_WINDOW)
    }

    /// Ingest frames, naming `window` on every capture.
    ///
    /// [`SYNTHETIC_WINDOW`] is 2A's one advertised window; [`UNMAPPED_WINDOW`]
    /// says the host's pid-to-window map decides, because this side knows the
    /// sender's pid and not the window. `expected_codec` is the 2A pin; the
    /// pid-attributed path passes `None` and lets the host's per-window entry
    /// decide.
    fn naming(expected_codec: Option<u16>, window: WindowId) -> Self {
        Self {
            expected_codec,
            window,
            next_seq: 0,
            dropped_malformed: 0,
            dropped_wrong_codec: 0,
        }
    }

    /// The codec every accepted frame must name, when this ingest has a pin.
    pub fn expected_codec(&self) -> Option<u16> {
        self.expected_codec
    }

    /// One datagram in, one synthetic frame event or nothing out.
    ///
    /// Only the 2A path produces [`V4Event::Frame`]: a frame that is attributed
    /// by pid must travel as [`V4Event::LayerFrame`], which needs the pid this
    /// function does not have. Use [`Self::ingest_pid`] for that path.
    pub fn ingest(&mut self, datagram: &[u8]) -> Option<V4Event> {
        let (captured, encoded, codec_id) = self.capture(datagram)?;
        Some(V4Event::Frame {
            captured,
            encoded,
            codec_id,
        })
    }

    /// One datagram in, one pid-attributed layer frame or nothing out.
    ///
    /// `pid` is the sender the socket's `SCM_CREDENTIALS` named. It is passed in
    /// rather than read from the datagram: the wire has no field for it and a
    /// payload that named its own process could claim another window's frames.
    pub fn ingest_pid(&mut self, datagram: &[u8], pid: u32) -> Option<LayerCapture> {
        let (captured, encoded, codec_id) = self.capture(datagram)?;
        Some(LayerCapture {
            pid,
            captured,
            encoded,
            codec_id,
        })
    }

    /// One datagram in, one capture and its payload, or nothing.
    ///
    /// A datagram that is not a well-formed video frame is counted as malformed
    /// and produces nothing. A well-formed frame of another codec is counted
    /// separately: it is not corruption, it is a capture configured against the
    /// host, and telling the two apart is what makes the log actionable.
    fn capture(&mut self, datagram: &[u8]) -> Option<(CapturedFrame, EncodedFrame, u16)> {
        let capture = if self.window == SYNTHETIC_WINDOW {
            parse_capture(datagram)
        } else {
            parse_capture_for(datagram, self.window)
        };
        let Some(capture) = capture else {
            self.dropped_malformed += 1;
            tracing::debug!(
                bytes = datagram.len(),
                dropped = self.dropped_malformed,
                "dropping a malformed layer capture datagram"
            );
            return None;
        };

        if let Some(expected) = self.expected_codec
            && capture.codec_id != expected
        {
            self.dropped_wrong_codec += 1;
            // Once, and then occasionally: a mispinned codec drops every frame,
            // so saying so sixty times a second would bury the reason.
            if self.dropped_wrong_codec == 1 || self.dropped_wrong_codec.is_multiple_of(600) {
                tracing::warn!(
                    codec_id = capture.codec_id,
                    expected,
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

        Some((
            CapturedFrame {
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
            EncodedFrame {
                data: split_payload(&capture.data),
                keyframe: capture.keyframe,
            },
            capture.codec_id,
        ))
    }

    /// Frames refused because they were not well-formed IPC video.
    pub fn dropped_malformed(&self) -> u64 {
        self.dropped_malformed
    }

    /// Frames refused because their codec was not the one this path pinned.
    ///
    /// Only the 2A synthetic path has a pin; the pid-attributed path counts
    /// zero here and leaves the codec gate to each window's host entry.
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
    attribution: CaptureAttribution,
}

impl CaptureLoop {
    /// A loop that will read `video_ipc` and send frames for `codec_id` as the
    /// 2A synthetic window.
    ///
    /// Binding happens in [`CaptureLoop::run`], so construction has no side
    /// effects; [`CaptureLoop::startup_check`] is what refuses a configuration
    /// that cannot work before the endpoint starts serving.
    pub fn new(video_ipc: PathBuf, codec_id: u16, events: mpsc::Sender<V4Event>) -> Self {
        Self {
            video_ipc,
            ingest: CaptureIngest::new(codec_id),
            events,
            attribution: CaptureAttribution::Synthetic {
                window: SYNTHETIC_WINDOW,
                codec_id,
            },
        }
    }

    /// A loop that attributes each frame the way `attribution` says.
    ///
    /// [`CaptureAttribution::SenderPid`] is the catalog host's: the socket is
    /// bound with `SO_PASSCRED` and `0600`, every datagram's sender comes from
    /// `SCM_CREDENTIALS`, only this process's uid is accepted, and the frame is
    /// a [`V4Event::LayerFrame`]. The synthetic mode is Plan 2A's
    /// `--layer-capture` host and reads with a plain `recv`, because one surface
    /// needs no attribution.
    ///
    /// The codec pin is a property of the attribution, not an argument: the 2A
    /// synthetic window carries one codec, and the pid-attributed path carries
    /// whatever each window's `LayerStream` announced. Passing a process-wide
    /// codec to the pid path would drop a layer the hybrid factory has an entry
    /// for.
    pub fn with_attribution(
        video_ipc: PathBuf,
        events: mpsc::Sender<V4Event>,
        attribution: CaptureAttribution,
    ) -> Self {
        // The window the attribution names is the window every frame carries.
        // `Synthetic` is 2A's one advertised window; `SenderPid` has none until
        // the host maps the sender, and no pin at all.
        let ingest = match attribution {
            CaptureAttribution::Synthetic { window, codec_id } => {
                CaptureIngest::naming(Some(codec_id), window)
            }
            CaptureAttribution::SenderPid => CaptureIngest::naming(None, UNMAPPED_WINDOW),
        };
        Self {
            video_ipc,
            ingest,
            events,
            attribution,
        }
    }

    /// Why this capture cannot produce frames the host pinned, if that is known.
    ///
    /// The layer may start after the hub, so an absent socket file is not an
    /// error here. A codec that is pinned in the environment and cannot be the
    /// one this host expects is different — every frame would be dropped, and
    /// that should fail startup, not the stream. The pid-attributed path has no
    /// process-wide pin, so there is nothing here to conflict with: each
    /// window's layer entry gates its codec in the host.
    pub fn startup_check(&self) -> anyhow::Result<()> {
        let configured = std::env::var("NESCAPTURE_CODEC").ok();
        self.check_configured(configured.as_deref())
    }

    /// [`CaptureLoop::startup_check`] against an explicit setting.
    ///
    /// Split out so the refusal can be tested without writing a process-wide
    /// environment variable from a parallel test.
    fn check_configured(&self, configured: Option<&str>) -> anyhow::Result<()> {
        let Some(expected) = self.ingest.expected_codec() else {
            // No pin on this path: an environment codec is not a conflict,
            // because the host's per-window entry decides what each window may
            // carry.
            return Ok(());
        };
        match codec_conflict(configured, expected) {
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
    pub async fn run(self) -> anyhow::Result<()> {
        match self.attribution {
            CaptureAttribution::Synthetic { .. } => self.run_synthetic().await,
            CaptureAttribution::SenderPid => self.run_by_pid().await,
        }
    }

    /// Plan 2A's read: one `recv`, every frame the synthetic window's.
    async fn run_synthetic(mut self) -> anyhow::Result<()> {
        let socket = bind_video_socket(&self.video_ipc).map_err(|error| {
            anyhow::anyhow!(
                "bind the layer video socket {}: {error}",
                self.video_ipc.display()
            )
        })?;
        tracing::info!(
            socket = %self.video_ipc.display(),
            codec_id = ?self.ingest.expected_codec(),
            "reading the layer's video IPC"
        );

        // Sized for the largest keyframe the v2 IPC carries. A datagram longer
        // than this is refused by `parse_capture` (its declared payload length
        // would exceed the datagram we read), not silently cut down.
        let mut buf = vec![0u8; MAX_LAYER_FRAME_BYTES];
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

    /// Plan 2B2's read: `recvmsg` with `SO_PASSCRED`, one sender per datagram.
    ///
    /// A datagram the kernel did not attribute has no sender this loop may
    /// name, so it is dropped and counted; there is no fallback to a pid in the
    /// payload, because a capture that could name itself could claim another
    /// window's frames.
    async fn run_by_pid(mut self) -> anyhow::Result<()> {
        let mut reader = LayerReader::bind(&self.video_ipc).map_err(|error| {
            anyhow::anyhow!(
                "bind the layer video socket {} with credentials: {error}",
                self.video_ipc.display()
            )
        })?;
        tracing::info!(
            socket = %self.video_ipc.display(),
            "reading the layer's video IPC, attributing frames by sender pid"
        );

        let mut buf = vec![0u8; MAX_LAYER_FRAME_BYTES];
        loop {
            let received = match reader.next(&mut buf).await {
                Ok(Some(received)) => received,
                // Already counted and logged by the reader.
                Ok(None) => continue,
                Err(error) => {
                    self.log_drops();
                    self.log_reader_drops(reader.drops());
                    return Err(error.into());
                }
            };
            let (n, pid) = received;
            // A datagram the kernel says is ours but no process sent is not a
            // frame; parsing decides the rest here. The codec is not checked:
            // the host holds one entry per window and drops what its entry does
            // not promise.
            let Some(layer) = self.ingest.ingest_pid(&buf[..n], pid) else {
                continue;
            };
            if self.events.send(V4Event::LayerFrame(layer)).await.is_err() {
                self.log_drops();
                self.log_reader_drops(reader.drops());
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

    /// Say how many datagrams were refused for who sent them, if any were.
    fn log_reader_drops(&self, drops: (u64, u64, u64)) {
        let (unattributed, foreign_uid, oversize) = drops;
        if unattributed > 0 || foreign_uid > 0 || oversize > 0 {
            tracing::info!(
                unattributed,
                foreign_uid,
                oversize,
                "layer capture stopped after dropping datagrams it could not attribute"
            );
        }
    }
}

/// What the kernel said about one layer datagram's sender.
///
/// `SCM_CREDENTIALS` carries a `ucred` the sender cannot forge; only this
/// user's processes are this hub's to attribute, because a layer in another
/// user's process is not that user's first claim on the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sender {
    /// Our own effective uid, and the pid the kernel named.
    SameUid(u32),
    /// The kernel delivered no credentials, or named no process (pid 0).
    Unnamed,
    /// A process owned by another user: dropped, never attributed.
    ForeignUid(libc::uid_t),
}

/// What one credential read produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LayerDatagram {
    /// A datagram this user sent, with its length and pid.
    Frame {
        /// Bytes copied into the read buffer.
        len: usize,
        /// The sending process, from `SCM_CREDENTIALS`.
        pid: u32,
    },
    /// No usable sender: the datagram is dropped.
    Unattributed,
    /// Another user's process sent it: dropped, never attributed.
    ForeignUid(libc::uid_t),
    /// Longer than the read buffer. Refused whole, before any parse: a cut
    /// frame is not a frame.
    Oversize,
}

/// The layer's video socket, read with `SO_PASSCRED` and `recvmsg`.
///
/// The option must be set before the socket receives anything: the kernel
/// decides per send whether to attach `SCM_CREDENTIALS`, so a receiver that
/// enables it late has already lost the attribution for what is queued. Binding
/// here sets it before the path exists for any sender to dial.
struct LayerReader {
    socket: AsyncFd<std::os::unix::net::UnixDatagram>,
    /// Datagrams the kernel delivered without `SCM_CREDENTIALS`.
    ///
    /// A counter rather than a silent skip: a sender that cannot be attributed
    /// is a configuration the operator needs to see, and the number is the only
    /// evidence the frames existed.
    dropped_uncredentialed: u64,
    /// Datagrams another local user's process sent.
    ///
    /// Separate from the unattributed count because the causes differ: one is a
    /// malformed or credential-less sender, the other is a process this hub must
    /// not encode.
    dropped_foreign_uid: u64,
    /// Datagrams larger than [`MAX_LAYER_FRAME_BYTES`].
    ///
    /// Refused whole: the kernel says `MSG_TRUNC`, so this is not guessed from
    /// the payload's declared length.
    dropped_oversize: u64,
}

impl LayerReader {
    /// A reader on `path` that asks the kernel for every sender's credentials.
    fn bind(path: &Path) -> io::Result<Self> {
        Self::bind_with(path, true)
    }

    /// The same reader with `SO_PASSCRED` left unset.
    ///
    /// Only a socket like this can produce a real datagram with no
    /// `SCM_CREDENTIALS`: with the option set the kernel always attaches them,
    /// so this is the one honest way to test the drop.
    #[cfg(test)]
    fn bind_without_credentials(path: &Path) -> io::Result<Self> {
        Self::bind_with(path, false)
    }

    fn bind_with(path: &Path, passcred: bool) -> io::Result<Self> {
        let socket = bind_layer_socket(path, passcred)?;
        Ok(Self {
            socket: AsyncFd::new(socket)?,
            dropped_uncredentialed: 0,
            dropped_foreign_uid: 0,
            dropped_oversize: 0,
        })
    }

    /// One datagram and its sender's pid, or `None` when the read produced no
    /// frame this hub may attribute.
    ///
    /// Every refused datagram is counted here, once, with the count that names
    /// why: no sender, another user, or larger than the buffer.
    async fn next(&mut self, buf: &mut [u8]) -> io::Result<Option<(usize, u32)>> {
        loop {
            let mut ready = self.socket.readable().await?;
            match recv_with_credentials(self.socket.get_ref(), buf) {
                Ok(LayerDatagram::Frame { len, pid }) => {
                    // Readiness stays set: a successful read does not mean the
                    // queue is empty, and only `WouldBlock` proves it is.
                    return Ok(Some((len, pid)));
                }
                Ok(LayerDatagram::Unattributed) => {
                    self.dropped_uncredentialed += 1;
                    tracing::debug!(
                        dropped = self.dropped_uncredentialed,
                        "dropping a layer capture datagram with no credentials"
                    );
                    return Ok(None);
                }
                Ok(LayerDatagram::ForeignUid(uid)) => {
                    self.dropped_foreign_uid += 1;
                    // First, then occasionally: a layer in another user's
                    // process drops every frame, and one line names the reason
                    // while the count keeps the rate visible.
                    if self.dropped_foreign_uid == 1 || self.dropped_foreign_uid.is_multiple_of(600)
                    {
                        tracing::warn!(
                            uid,
                            expected_uid = effective_uid(),
                            dropped = self.dropped_foreign_uid,
                            "dropping layer capture datagrams from another user"
                        );
                    }
                    return Ok(None);
                }
                Ok(LayerDatagram::Oversize) => {
                    self.dropped_oversize += 1;
                    if self.dropped_oversize == 1 || self.dropped_oversize.is_multiple_of(600) {
                        tracing::warn!(
                            budget = MAX_LAYER_FRAME_BYTES,
                            dropped = self.dropped_oversize,
                            "dropping layer capture datagrams larger than the read buffer"
                        );
                    }
                    return Ok(None);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    ready.clear_ready();
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Every count this reader keeps, for the loop's shutdown log.
    fn drops(&self) -> (u64, u64, u64) {
        (
            self.dropped_uncredentialed,
            self.dropped_foreign_uid,
            self.dropped_oversize,
        )
    }

    /// Datagrams refused because the kernel named no sender.
    #[cfg(test)]
    fn dropped_uncredentialed(&self) -> u64 {
        self.dropped_uncredentialed
    }
}

/// Read one datagram and classify what the kernel said about its sender.
///
/// The pid is never taken from the datagram's own bytes: a payload the sender
/// wrote can claim anything, and only `SCM_CREDENTIALS` is the kernel's word.
fn recv_with_credentials(
    socket: &std::os::unix::net::UnixDatagram,
    buf: &mut [u8],
) -> io::Result<LayerDatagram> {
    // `u64` words, so the kernel writes `cmsghdr`s into an aligned buffer.
    let mut control = [0u64; CREDENTIAL_CONTROL_WORDS];
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr().cast(),
        iov_len: buf.len(),
    };
    let mut mhdr = libc::msghdr {
        msg_name: std::ptr::null_mut(),
        msg_namelen: 0,
        msg_iov: &mut iov,
        msg_iovlen: 1,
        msg_control: control.as_mut_ptr().cast(),
        msg_controllen: CREDENTIAL_CONTROL_WORDS * std::mem::size_of::<u64>(),
        msg_flags: 0,
    };
    // SAFETY: `mhdr` names `buf` and `control`, both live across the call, and
    // every length is exactly its buffer's length.
    let received = unsafe {
        libc::recvmsg(
            socket.as_raw_fd(),
            &mut mhdr,
            libc::MSG_CMSG_CLOEXEC | libc::MSG_DONTWAIT,
        )
    };
    if received < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(classify(&mhdr, received as usize))
}

/// Turn what `recvmsg` reported into a frame or a refusal.
///
/// The kernel's own flags are the authority on both cuts: `MSG_TRUNC` says the
/// datagram did not fit the read buffer, and `MSG_CTRUNC` says the control data
/// did not fit the control buffer, so the credentials may be the part that was
/// lost. Neither is inferred from the payload.
fn classify(mhdr: &libc::msghdr, received: usize) -> LayerDatagram {
    if mhdr.msg_flags & libc::MSG_TRUNC != 0 {
        return LayerDatagram::Oversize;
    }
    if mhdr.msg_flags & libc::MSG_CTRUNC != 0 {
        return LayerDatagram::Unattributed;
    }
    match sender_of(mhdr) {
        Sender::SameUid(pid) => LayerDatagram::Frame { len: received, pid },
        Sender::Unnamed => LayerDatagram::Unattributed,
        Sender::ForeignUid(uid) => LayerDatagram::ForeignUid(uid),
    }
}

/// This process's effective uid: the only uid whose layers the hub attributes.
///
/// The kernel fills `SCM_CREDENTIALS.uid` with the sender's effective uid, so
/// this is the comparison that makes the rule observable in one place.
fn effective_uid() -> libc::uid_t {
    // SAFETY: `geteuid` reads this process's credential and cannot fail.
    unsafe { libc::geteuid() }
}

/// What a datagram's `SCM_CREDENTIALS` says about its sender.
///
/// A sender from another uid is named as foreign rather than trusted: a pid is
/// only meaningful together with the user that owns it. A pid of 0 names no
/// process, so it is no sender either.
fn sender_of(mhdr: &libc::msghdr) -> Sender {
    // SAFETY: `mhdr.msg_control` is the aligned buffer `recvmsg` just wrote and
    // `msg_controllen` is what it wrote there; `CMSG_FIRSTHDR`/`CMSG_NXTHDR`
    // walk only within those bounds.
    let mut cmsg = unsafe { libc::CMSG_FIRSTHDR(mhdr) };
    while !cmsg.is_null() {
        // SAFETY: `cmsg` is one header inside the control buffer.
        let header = unsafe { &*cmsg };
        if header.cmsg_level == libc::SOL_SOCKET
            && header.cmsg_type == libc::SCM_CREDENTIALS
            && (header.cmsg_len as usize)
                >= unsafe { libc::CMSG_LEN(std::mem::size_of::<libc::ucred>() as u32) as usize }
        {
            // SAFETY: a kernel-written `SCM_CREDENTIALS` holds one `struct
            // ucred` at `CMSG_DATA`; the length was checked above. The read is
            // unaligned because the payload's alignment is the header's, not
            // `ucred`'s.
            let credentials =
                unsafe { std::ptr::read_unaligned(libc::CMSG_DATA(cmsg).cast::<libc::ucred>()) };
            if credentials.uid != effective_uid() {
                return Sender::ForeignUid(credentials.uid);
            }
            return match u32::try_from(credentials.pid).ok().filter(|pid| *pid != 0) {
                Some(pid) => Sender::SameUid(pid),
                None => Sender::Unnamed,
            };
        }
        // SAFETY: `mhdr` and `cmsg` are the same pair the walk started from.
        cmsg = unsafe { libc::CMSG_NXTHDR(mhdr, cmsg) };
    }
    Sender::Unnamed
}

/// Bind the socket `nescapture` sends encoded frames to.
///
/// A stale socket file from an earlier run is removed first: the layer dials
/// this path, so leaving a dead one behind means frames go to a socket nobody
/// reads.
fn bind_video_socket(path: &Path) -> std::io::Result<UnixDatagram> {
    // The synthetic 2A path has no credentials and no other user to exclude;
    // its historical `0666` is preserved. Only the pid-attributed path narrows
    // to `0600`, where the mode is part of the same-uid gate.
    UnixDatagram::from_std(bind_layer_socket(path, false)?)
}

/// Bind the layer's video socket, non-blocking and ready for either reader.
///
/// With `passcred` the socket is `0600`: only this user's processes may send a
/// layer frame. The credential check inside the reader is the gate that decides
/// attribution, and the mode is the gate that keeps other users from reaching
/// the socket at all — a layer in someone else's process is not this hub's to
/// encode. The synthetic 2A path (`passcred == false`) keeps its `0666`: it has
/// no credential gate and no cross-user claim to protect.
///
/// The receive buffer is sized for a burst of keyframes: a full socket drops
/// datagrams, and a dropped keyframe is a client that waits for the next one.
///
/// With `passcred`, `SO_PASSCRED` is set on the unbound socket, before the path
/// exists for any layer to dial: the kernel decides per send whether to attach
/// `SCM_CREDENTIALS`, so enabling the option after a binding could already have
/// queued a datagram the hub can never attribute.
fn bind_layer_socket(path: &Path, passcred: bool) -> io::Result<std::os::unix::net::UnixDatagram> {
    if path.exists() {
        let _ = std::fs::remove_file(path);
    }
    let socket = std::os::unix::net::UnixDatagram::unbound()?;
    if passcred {
        // SAFETY: `socket` is a live unix datagram socket and the value is a
        // `c_int` of the size `setsockopt` expects for `SO_PASSCRED`.
        let enabled: libc::c_int = 1;
        let set = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PASSCRED,
                &enabled as *const libc::c_int as *const libc::c_void,
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if set != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    bind_unix(&socket, path)?;
    // `0600` only where the credential gate exists; the synthetic 2A socket
    // keeps the `0666` it has always had.
    let mode = if passcred { 0o600 } else { 0o666 };
    let _ = std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(mode));
    // SAFETY: `socket` is a live unix datagram socket and the value is a
    // `c_int` of the size `setsockopt` expects for `SO_RCVBUF`.
    let receive_buffer: libc::c_int = 4 * 1024 * 1024;
    unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVBUF,
            &receive_buffer as *const libc::c_int as *const libc::c_void,
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
    // Both readers drive the socket through a reactor that requires it, and
    // both want a read that cannot block the task it runs on.
    socket.set_nonblocking(true)?;
    Ok(socket)
}

/// Bind `socket` at `path`, the way `UnixDatagram::bind` would but on a socket
/// this side chose: it has already been given `SO_PASSCRED`, which is what the
/// bind must not postpone.
fn bind_unix(socket: &std::os::unix::net::UnixDatagram, path: &Path) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;

    let bytes = path.as_os_str().as_bytes();
    // SAFETY: `sockaddr_un` is a plain C struct of integers and a byte array.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    if bytes.is_empty() || bytes.len() >= address.sun_path.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "layer video socket path {path:?} is not a unix socket path (1..{} bytes)",
                address.sun_path.len() - 1
            ),
        ));
    }
    for (slot, byte) in address.sun_path.iter_mut().zip(bytes) {
        *slot = *byte as libc::c_char;
    }
    let offset = std::mem::offset_of!(libc::sockaddr_un, sun_path);
    let length = (offset + bytes.len() + 1) as libc::socklen_t;
    // SAFETY: `socket` is a live unix datagram socket and `address` is a
    // well-formed path of `length` bytes that lives across the call.
    let bound = unsafe {
        libc::bind(
            socket.as_raw_fd(),
            &address as *const libc::sockaddr_un as *const libc::sockaddr,
            length,
        )
    };
    if bound != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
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
    use nesprotocol::v4::control::{CaptureSources, WindowInfo, WindowRole};
    use nesprotocol::v4::layer_ipc::LayerFormat;
    use nesprotocol::v4::window_ipc::WindowIpc;

    /// The picture a layer binding carries in these tests.
    fn layer_format() -> LayerFormat {
        LayerFormat {
            codec_id: CODEC_ID_H264,
            width: 1920,
            height: 1080,
            fps: 60,
            bit_depth: 8,
            chroma: 0,
        }
    }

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

    /// The pid-attributed path has no process-wide codec. The hybrid factory
    /// accepts whatever codec the compositor's `LayerStream` announced for a
    /// window, so ingestion must carry the datagram's own codec through and
    /// leave the gate to the host's per-window entry. Pinning H.264 here would
    /// accept a non-H.264 layer at subscription and then starve it silently.
    #[test]
    fn a_pid_attributed_frame_keeps_the_codec_its_layer_named() {
        let mut ingest = CaptureIngest::naming(None, UNMAPPED_WINDOW);

        let av1 = ipc_frame(CODEC_AV1, FLAG_KEYFRAME, 5, b"av1 bytes");
        let layer = ingest
            .ingest_pid(&av1, 4_242)
            .expect("a well-formed frame of any codec is carried");

        assert_eq!(layer.pid, 4_242);
        assert_eq!(layer.codec_id, CODEC_ID_AV1, "the datagram's codec is kept");
        assert_eq!(layer.captured.window, UNMAPPED_WINDOW);
        assert_eq!(
            ingest.dropped_wrong_codec(),
            0,
            "nothing is pinned on this path, so nothing is a wrong codec here"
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

    /// The pid-attributed path pins no codec, so an environment pin is not a
    /// conflict it can prove: each window's layer entry decides in the host.
    #[test]
    fn a_pid_attributed_loop_has_no_codec_to_conflict_with() {
        let (events, _events_rx) = mpsc::channel(1);
        let capture = CaptureLoop::with_attribution(
            PathBuf::from("/nonexistent"),
            events,
            CaptureAttribution::SenderPid,
        );

        for configured in [None, Some("h264"), Some("av1"), Some("h265")] {
            assert!(
                capture.check_configured(configured).is_ok(),
                "NESCAPTURE_CODEC={configured:?} cannot conflict with a per-window codec"
            );
        }
    }

    // ── Attribution by sender pid ────────────────────────────────────────────

    /// A catalog host, which is the only host that attributes by pid: its
    /// catalog comes from the compositor, so no id is a synthetic layer window.
    fn catalog_host() -> V4Host {
        struct NoImport;

        impl super::super::host::FrameImporter<super::super::compositor_import::ImportedWindow>
            for NoImport
        {
            fn import(
                &self,
                _frame: &nesprotocol::v4::window_ipc::BufferFrame,
                _fds: &[std::os::fd::OwnedFd],
            ) -> Result<
                Arc<super::super::compositor_import::ImportedWindow>,
                super::super::compositor_import::ImportError,
            > {
                // These tests never import: they check pid attribution, not
                // the buffer path.
                Err(super::super::compositor_import::ImportError::NoPlanes)
            }
        }

        let store = Arc::new(super::super::frame_store::CompositorFrameStore::new());
        let factory = PreEncodedFactory::new(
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
        V4Host::new_with_catalog(
            factory,
            store,
            Box::new(NoImport),
            Arc::new(crate::v4::hybrid_factory::SourceMap::new()),
            V4HostConfig {
                window: 0,
                width: 0,
                height: 0,
                fps: 0,
                codec_id: CODEC_ID_H264,
            },
        )
    }

    /// A 2A host: one synthetic window, no compositor catalog.
    fn layer_host() -> V4Host {
        let factory = PreEncodedFactory::new(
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
        V4Host::new(factory, host_config())
    }

    fn layer_capture(pid: u32, seq: u32) -> LayerCapture {
        LayerCapture {
            pid,
            captured: CapturedFrame {
                // The pid path names no window: the host's map is the authority.
                window: 0,
                seq,
                width: 1920,
                height: 1080,
                sent_us: 0,
                bytes: Vec::new(),
            },
            encoded: EncodedFrame {
                data: vec![vec![0xA5; 4]],
                keyframe: true,
            },
            codec_id: CODEC_ID_H264,
        }
    }

    /// The layer's socket reports who sent a datagram, from the kernel. A
    /// payload cannot name a process, so a frame with no credentials has no
    /// sender and is dropped rather than guessed at.
    #[tokio::test]
    async fn a_datagram_is_attributed_to_its_sender_pid() {
        let path =
            std::env::temp_dir().join(format!("neshub-v4-layer-pid-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);

        let (events, mut events_rx) = mpsc::channel(8);
        let capture =
            CaptureLoop::with_attribution(path.clone(), events, CaptureAttribution::SenderPid);
        let task = tokio::spawn(capture.run());

        // The layer, as the kernel sees it: this process, which is the pid the
        // credentials must carry.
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
        let V4Event::LayerFrame(layer) = event else {
            panic!("a sender-attributed frame is a layer frame, not a synthetic one");
        };
        assert_eq!(
            layer.pid,
            std::process::id(),
            "the pid is the kernel's credentials pid, not anything the payload said"
        );
        assert_eq!(
            layer.captured.window, 0,
            "the capture names no window until the host maps the pid"
        );
        assert_eq!(layer.captured.seq, 0, "the 2A sequence is unchanged");
        assert!(layer.encoded.keyframe);
        assert_eq!(layer.codec_id, CODEC_ID_H264);

        drop(events_rx);
        let _ = sender.send_to(&datagram, &path);
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("the loop ends when its host channel does")
            .expect("the loop task ends cleanly")
            .expect("a closed host channel is a normal shutdown");
        let _ = std::fs::remove_file(&path);
    }

    /// No `SCM_CREDENTIALS` is not a frame from pid 0 or from a made-up pid: it
    /// is a datagram with no sender, and it is dropped and counted.
    ///
    /// The receiver here is the loop's own `recvmsg` path bound without
    /// `SO_PASSCRED`, which is the only way a real datagram can arrive without
    /// credentials: with the option set the kernel always stamps them.
    #[tokio::test]
    async fn a_datagram_without_credentials_is_dropped() {
        let path = std::env::temp_dir().join(format!(
            "neshub-v4-layer-nocred-{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let mut reader = LayerReader::bind_without_credentials(&path).expect("bind the reader");

        let sender = std::os::unix::net::UnixDatagram::unbound().expect("a sending socket");
        sender
            .send_to(
                &ipc_frame(CODEC_H264, FLAG_KEYFRAME, 3, b"unattributed"),
                &path,
            )
            .expect("the reader's socket takes the datagram");

        let mut buf = vec![0u8; MAX_LAYER_FRAME_BYTES];
        let received = tokio::time::timeout(Duration::from_secs(5), reader.next(&mut buf))
            .await
            .expect("the reader answers")
            .expect("a readable socket does not fail");
        assert!(
            received.is_none(),
            "a datagram the kernel did not attribute names no sender"
        );
        assert_eq!(
            reader.dropped_uncredentialed(),
            1,
            "the drop is counted, not silently forgotten"
        );
        let _ = std::fs::remove_file(&path);
    }

    /// A pid the compositor has not bound to a window names no window, so the
    /// frame has nowhere to go. It is dropped and counted; a pid the compositor
    /// later binds stops being a drop.
    #[test]
    fn a_layer_frame_for_an_unknown_pid_is_dropped() {
        let mut host = catalog_host();
        host.handle(V4Event::Window(WindowIpc::Opened(window_info(7))));

        assert_eq!(host.layer_window(4242), None, "nothing is bound yet");
        let outputs = host.handle(V4Event::LayerFrame(layer_capture(4242, 0)));
        assert!(
            outputs.is_empty(),
            "an unattributable frame produces no media"
        );
        assert_eq!(
            host.dropped_unknown_layer_pid(),
            1,
            "the unknown pid is counted"
        );

        host.handle(V4Event::Window(WindowIpc::LayerStream {
            window: 7,
            pid: 4242,
            format: layer_format(),
        }));
        let outputs = host.handle(V4Event::LayerFrame(layer_capture(4242, 1)));
        assert!(
            outputs.is_empty(),
            "no session is watching, so there is no media to send"
        );
        assert_eq!(
            host.dropped_unknown_layer_pid(),
            1,
            "a mapped pid is not a drop"
        );
    }

    /// `LayerStream` is the pid binding: one pid names one window, a repeat is
    /// the same binding, and every way the compositor can retire the window
    /// removes it. A `LayerGone` for a window that was never mapped names
    /// nothing and is ignored.
    #[test]
    fn a_layer_stream_maps_pid_to_window() {
        let mut host = catalog_host();
        for id in [7, 8, 9] {
            host.handle(V4Event::Window(WindowIpc::Opened(window_info(id))));
        }

        host.handle(V4Event::Window(WindowIpc::LayerStream {
            window: 7,
            pid: 4242,
            format: layer_format(),
        }));
        assert_eq!(host.layer_window(4242), Some(7));

        // A re-sent binding is the same binding: `LayerStream` is re-sent on
        // every buffer request, so a repeat is expected, not a change.
        host.handle(V4Event::Window(WindowIpc::LayerStream {
            window: 7,
            pid: 4242,
            format: layer_format(),
        }));
        assert_eq!(host.layer_window(4242), Some(7));

        // A retraction of some other window's binding is not this one.
        host.handle(V4Event::Window(WindowIpc::LayerGone { window: 99 }));
        assert_eq!(host.layer_window(4242), Some(7));

        host.handle(V4Event::Window(WindowIpc::LayerGone { window: 7 }));
        assert_eq!(
            host.layer_window(4242),
            None,
            "LayerGone retires the window's pid binding"
        );

        // A closed window takes its binding with it.
        host.handle(V4Event::Window(WindowIpc::LayerStream {
            window: 8,
            pid: 500,
            format: layer_format(),
        }));
        host.handle(V4Event::Window(WindowIpc::Closed(8)));
        assert_eq!(host.layer_window(500), None);

        // A compositor restart is a new id space: no binding survives it.
        host.handle(V4Event::Window(WindowIpc::LayerStream {
            window: 9,
            pid: 600,
            format: layer_format(),
        }));
        host.handle(V4Event::CompositorGone);
        assert_eq!(host.layer_window(600), None);
    }

    /// A `SCM_CREDENTIALS` message with `uid`/`pid`, shaped exactly as the
    /// kernel writes it, inside a caller-owned control buffer.
    ///
    /// The kernel fills these from the sending process, so a real cross-uid
    /// datagram needs a second user to send it; this is the same structure
    /// `recvmsg` hands over, built by hand. The buffer is the caller's because
    /// the returned header points into it.
    fn credentials_message(
        control: &mut [u64; 8],
        uid: libc::uid_t,
        pid: libc::pid_t,
    ) -> libc::msghdr {
        let length =
            unsafe { libc::CMSG_SPACE(std::mem::size_of::<libc::ucred>() as u32) } as usize;
        assert!(
            length <= std::mem::size_of_val(control),
            "the control buffer holds one credential record"
        );
        let mhdr = libc::msghdr {
            msg_name: std::ptr::null_mut(),
            msg_namelen: 0,
            msg_iov: std::ptr::null_mut(),
            msg_iovlen: 0,
            msg_control: control.as_mut_ptr().cast(),
            msg_controllen: length,
            msg_flags: 0,
        };
        // SAFETY: `mhdr` names `control`, which is live and big enough for one
        // `cmsghdr` plus one `ucred` (checked above).
        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&mhdr);
            assert!(!cmsg.is_null(), "one header fits the control buffer");
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_CREDENTIALS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<libc::ucred>() as u32) as usize;
            std::ptr::write_unaligned(
                libc::CMSG_DATA(cmsg).cast::<libc::ucred>(),
                libc::ucred { pid, uid, gid: uid },
            );
        }
        mhdr
    }

    /// The kernel's credentials are the only authority on who sent a layer
    /// datagram, and only this user's layers are this hub's to encode.
    ///
    /// A datagram from another uid is dropped and counted, never attributed: the
    /// socket is `0600` as well, so a foreign process cannot even reach the
    /// reader in a normal setup.
    #[test]
    fn a_datagram_from_another_uid_is_dropped() {
        let ours = unsafe { libc::geteuid() };

        let mut control = [0u64; 8];
        let message = credentials_message(&mut control, ours, 4242);
        assert_eq!(
            sender_of(&message),
            Sender::SameUid(4242),
            "our own uid, and the pid the kernel named"
        );

        // pid 0 names no process, even from our own uid.
        let mut control = [0u64; 8];
        let zero = credentials_message(&mut control, ours, 0);
        assert_eq!(sender_of(&zero), Sender::Unnamed);

        // Another user's process is not this hub's to attribute.
        let foreign_uid = ours.wrapping_add(1);
        let mut control = [0u64; 8];
        let foreign = credentials_message(&mut control, foreign_uid, 4242);
        assert_eq!(
            sender_of(&foreign),
            Sender::ForeignUid(foreign_uid),
            "a foreign uid is named as foreign, not as a pid to trust"
        );
        assert_eq!(
            classify(&foreign, 64),
            LayerDatagram::ForeignUid(foreign_uid),
            "a foreign sender never becomes a frame"
        );
    }

    /// The layer's socket is private to this user, and a datagram larger than
    /// the read buffer is refused whole rather than parsed as a cut frame.
    #[tokio::test]
    async fn the_layer_socket_is_private_and_refuses_oversize_datagrams() {
        use std::os::unix::fs::PermissionsExt;

        let path =
            std::env::temp_dir().join(format!("neshub-v4-layer-mode-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let reader = LayerReader::bind(&path).expect("bind the reader");

        let mode = std::fs::metadata(&path)
            .expect("the bound socket")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            mode, 0o600,
            "only this user may send a layer frame; the credential check is not the only gate"
        );

        let mut control = [0u64; 8];
        let mut message = credentials_message(&mut control, unsafe { libc::geteuid() }, 4242);
        message.msg_flags |= libc::MSG_TRUNC;
        assert_eq!(
            classify(&message, MAX_LAYER_FRAME_BYTES),
            LayerDatagram::Oversize,
            "MSG_TRUNC is the kernel saying the datagram did not fit, and it is counted before any parse"
        );

        drop(reader);
        let _ = std::fs::remove_file(&path);
    }

    /// The synthetic 2A socket has no credential gate and must keep the
    /// `0666` it has always had; only the pid-attributed socket narrows.
    #[tokio::test]
    async fn the_synthetic_layer_socket_stays_world_writable() {
        use std::os::unix::fs::PermissionsExt;

        let path = std::env::temp_dir().join(format!(
            "neshub-v4-layer-synthetic-mode-{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let socket = bind_video_socket(&path).expect("bind the synthetic socket");

        let mode = std::fs::metadata(&path)
            .expect("the bound socket")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            mode, 0o666,
            "2A's synthetic socket is not a credential-gated path"
        );

        drop(socket);
        let _ = std::fs::remove_file(&path);
    }

    /// `Synthetic(window)` is the window the 2A host advertises, and the value
    /// it names is what every frame is labelled with.
    #[tokio::test]
    async fn a_synthetic_attribution_uses_the_window_it_names() {
        let path =
            std::env::temp_dir().join(format!("neshub-v4-layer-synth-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);

        let (events, mut events_rx) = mpsc::channel(8);
        let capture = CaptureLoop::with_attribution(
            path.clone(),
            events,
            CaptureAttribution::Synthetic {
                window: 42,
                codec_id: CODEC_ID_H264,
            },
        );
        let task = tokio::spawn(capture.run());

        let sender = std::os::unix::net::UnixDatagram::unbound().expect("a sending socket");
        let datagram = ipc_frame(CODEC_H264, FLAG_KEYFRAME, 4, b"nine bytes");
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
            panic!("a synthetic attribution produces frame events");
        };
        assert_eq!(
            captured.window, 42,
            "the window the attribution names is the window the frame carries"
        );

        drop(events_rx);
        let _ = sender.send_to(&datagram, &path);
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("the loop ends when its host channel does")
            .expect("the loop task ends cleanly")
            .expect("a closed host channel is a normal shutdown");
        let _ = std::fs::remove_file(&path);
    }

    fn window_info(id: WindowId) -> WindowInfo {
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

    /// `LayerGone` is the retraction, and it takes the window's pid with it.
    #[test]
    fn a_layer_gone_unbinds_the_pid() {
        let mut host = catalog_host();
        host.handle(V4Event::Window(WindowIpc::Opened(window_info(7))));
        host.handle(V4Event::Window(WindowIpc::LayerStream {
            window: 7,
            pid: 4242,
            format: layer_format(),
        }));
        assert_eq!(host.layer_window(4242), Some(7));

        host.handle(V4Event::Window(WindowIpc::LayerGone { window: 7 }));
        assert_eq!(
            host.layer_window(4242),
            None,
            "a retracted layer names no window any more"
        );
    }

    /// A `Changed` that no longer advertises `LAYER` is the backstop for a lost
    /// `LayerGone`: the binding goes with the layer bit, and the re-sent
    /// `LayerStream` restores it when the layer comes back.
    #[test]
    fn a_changed_without_layer_unbinds_the_pid() {
        let mut host = catalog_host();
        host.handle(V4Event::Window(WindowIpc::Opened(window_info(7))));
        host.handle(V4Event::Window(WindowIpc::LayerStream {
            window: 7,
            pid: 4242,
            format: layer_format(),
        }));
        assert_eq!(host.layer_window(4242), Some(7));

        // A `Changed` that still has the layer keeps the binding.
        host.handle(V4Event::Window(WindowIpc::Changed(WindowInfo {
            sources: CaptureSources::COMPOSITOR | CaptureSources::LAYER,
            ..window_info(7)
        })));
        assert_eq!(
            host.layer_window(4242),
            Some(7),
            "a window that still advertises LAYER keeps its stream"
        );
        assert_eq!(host.healed_layer_bindings(), 0);

        host.handle(V4Event::Window(WindowIpc::Changed(WindowInfo {
            sources: CaptureSources::COMPOSITOR,
            ..window_info(7)
        })));
        assert_eq!(
            host.layer_window(4242),
            None,
            "a window that lost LAYER cannot leave a pid bound to it"
        );
        assert_eq!(
            host.healed_layer_bindings(),
            1,
            "a binding removed by a catalog change is counted"
        );

        // The compositor re-sends the binding when the layer returns.
        host.handle(V4Event::Window(WindowIpc::LayerStream {
            window: 7,
            pid: 4242,
            format: layer_format(),
        }));
        assert_eq!(host.layer_window(4242), Some(7), "the layer is back");
    }

    /// One window has one layer stream: a new pid for the same window replaces
    /// the old binding, so the previous process's frames stop naming it.
    #[test]
    fn a_layer_binding_replaces_the_previous_pid_for_the_window() {
        let mut host = catalog_host();
        host.handle(V4Event::Window(WindowIpc::Opened(window_info(7))));

        host.handle(V4Event::Window(WindowIpc::LayerStream {
            window: 7,
            pid: 4242,
            format: layer_format(),
        }));
        host.handle(V4Event::Window(WindowIpc::LayerStream {
            window: 7,
            pid: 5000,
            format: layer_format(),
        }));
        assert_eq!(host.layer_window(5000), Some(7), "the new pid is bound");
        assert_eq!(
            host.layer_window(4242),
            None,
            "the old pid must not keep naming a window it no longer supplies"
        );
    }

    /// A pid that moves to another window is rebound, not left in two places.
    #[test]
    fn a_layer_pid_that_moves_to_another_window_is_rebound() {
        let mut host = catalog_host();
        for id in [7, 8] {
            host.handle(V4Event::Window(WindowIpc::Opened(window_info(id))));
        }

        host.handle(V4Event::Window(WindowIpc::LayerStream {
            window: 7,
            pid: 4242,
            format: layer_format(),
        }));
        host.handle(V4Event::Window(WindowIpc::LayerStream {
            window: 8,
            pid: 4242,
            format: layer_format(),
        }));
        assert_eq!(host.layer_window(4242), Some(8));
        assert_eq!(
            host.dropped_unknown_layer_pid(),
            0,
            "a rebound pid is still a known pid"
        );
    }

    /// The 2A host has one synthetic window and no pid attribution, so a
    /// compositor binding cannot re-point it.
    #[test]
    fn a_2a_host_ignores_a_layer_binding() {
        let mut host = layer_host();

        host.handle(V4Event::Window(WindowIpc::LayerStream {
            window: SYNTHETIC_WINDOW,
            pid: 4242,
            format: layer_format(),
        }));
        assert_eq!(
            host.layer_window(4242),
            None,
            "a 2A host attributes nothing by pid"
        );
    }

    /// A binding that names no window or no process is refused, because neither
    /// can ever match a frame.
    #[test]
    fn a_binding_naming_no_window_or_no_process_is_refused() {
        let mut host = catalog_host();

        host.handle(V4Event::Window(WindowIpc::LayerStream {
            window: UNMAPPED_WINDOW,
            pid: 4242,
            format: layer_format(),
        }));
        assert_eq!(host.layer_window(4242), None, "window 0 names no window");

        host.handle(V4Event::Window(WindowIpc::LayerStream {
            window: 7,
            pid: 0,
            format: layer_format(),
        }));
        assert_eq!(host.layer_window(0), None, "pid 0 names no process");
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
