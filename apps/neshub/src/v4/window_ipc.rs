//! The hub's side of the compositor window IPC.
//!
//! nescope dials the hub, exactly as it does for input: the hub binds one
//! `SOCK_SEQPACKET` Unix socket and a compositor connects to it. Every message
//! is one datagram, decoded by [`recv_window_ipc`]; descriptors travel with the
//! datagram that names them. A hub with no compositor is not broken — it serves
//! an empty catalog until one connects.
//!
//! # Identity
//!
//! A same-machine socket is not a security boundary by itself. Any process that
//! can open the path could publish a catalog, request buffers and read the
//! frames' descriptors. After `accept` this module reads `SO_PEERCRED` and
//! refuses a peer whose uid is not this process's euid, closing it before a
//! single byte is read. The socket is also created `0600`, so the filesystem
//! permission and the credential check agree instead of one silently doing the
//! other's job.
//!
//! # Lifetime
//!
//! [`WindowIpcServer::recv`] accepts a peer when none is connected. When the
//! peer goes away, the receive returns the socket error and forgets the peer,
//! so the next call accepts a fresh connection. The caller treats that error as
//! "the catalog this hub mirrored is gone" and clears it; a reconnect starts a
//! new catalog whose window ids are independent of the old one.
//!
//! # Buffers
//!
//! The hub sends [`WindowIpc::BufferRequest`], [`WindowIpc::BufferCancel`] and
//! [`WindowIpc::BufferAck`]; none of them carries a descriptor. Frames travel
//! the other way and are decoded by the same receive path, but a hub that has
//! not asked for a window must never receive one, so the caller drops a frame
//! it did not request rather than importing it.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use nesprotocol::v4::window_ipc::{
    MAX_WINDOW_IPC, WindowIpc, WindowIpcError, recv_window_ipc, send_window_ipc,
};
use nessession::CapturedFrame;
use tokio::io::unix::AsyncFd;
use tokio::sync::mpsc;

use super::host::V4Event;

/// How many compositors may sit in the listen backlog. One is served, and the
/// rest are refused by credentials or wait for their turn; the number only
/// stops a flood from making the kernel drop a legitimate dial.
const LISTEN_BACKLOG: libc::c_int = 8;

/// The hub's listening window IPC socket and at most one connected compositor.
pub struct WindowIpcServer {
    path: PathBuf,
    /// The bound, non-blocking listening socket. One listener for the process,
    /// not one per client: the catalog is global to the hub.
    listener: AsyncFd<UnixDatagram>,
    /// The accepted compositor connection, if one is connected.
    ///
    /// Shared so `recv` and `send` can hold the same descriptor without one
    /// owning it. A `std::sync::Mutex` is enough because no lock is held across
    /// an await: the guard is dropped after cloning the `Arc`.
    peer: Mutex<Option<Arc<AsyncFd<UnixDatagram>>>>,
    /// Which peer uids this server serves.
    ///
    /// Production binds `peer_is_trusted(uid, geteuid())`. The indirection is
    /// the seam a unit test uses to refuse one connection and accept the next
    /// without a second user account: the refusal-and-continue loop is the
    /// property that needs proving, and `uid == euid` alone cannot exercise it
    /// in a single-uid test process.
    trust: Box<dyn Fn(u32) -> bool + Send + Sync>,
    /// An optional copy of every message this server actually sends.
    ///
    /// The acceptance test observes the host's `BufferRequest` and
    /// `BufferCancel` through this rather than standing in for the host.
    /// Production never installs one.
    sent: Mutex<Option<mpsc::UnboundedSender<WindowIpc>>>,
}

impl WindowIpcServer {
    /// Bind the listening socket at `path`.
    ///
    /// A stale path is removed first: a socket file left by a previous hub
    /// would make `bind` fail with `EADDRINUSE` for a path nobody is listening
    /// on. Must be called from a tokio runtime, because the listener is
    /// registered with the reactor here.
    pub fn bind(path: &Path) -> io::Result<Self> {
        // SAFETY: `geteuid` has no preconditions. Read once: the uid of a
        // process does not change while it runs.
        let euid = unsafe { libc::geteuid() };
        Self::bind_with(path, Box::new(move |uid| peer_is_trusted(uid, euid)))
    }

    /// Bind with an explicit trust rule, for the refusal-and-continue test.
    fn bind_with(path: &Path, trust: Box<dyn Fn(u32) -> bool + Send + Sync>) -> io::Result<Self> {
        match std::fs::remove_file(path) {
            Ok(()) => {}
            // No stale socket is the normal case.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            // A path that exists but cannot be unlinked is a configuration
            // error, not "no compositor": `bind` would fail with EADDRINUSE
            // over somebody else's socket, and serving an empty catalog would
            // hide both facts.
            Err(error) => return Err(error),
        }
        // `SOCK_SEQPACKET` for message boundaries and `SCM_RIGHTS` delivered
        // with the message; non-blocking so the reactor owns the wait and a
        // stalled peer cannot hold the task.
        // SAFETY: a fresh AF_UNIX descriptor owned by this function.
        let fd = unsafe {
            libc::socket(
                libc::AF_UNIX,
                libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                0,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` is fresh and `UnixDatagram` closes it on drop.
        let listener = unsafe { UnixDatagram::from_raw_fd(fd) };
        let (address, length) = socket_address(path)?;
        // SAFETY: `address` is initialised for `length` bytes and `fd` is live.
        let bound = unsafe {
            libc::bind(
                listener.as_raw_fd(),
                &address as *const libc::sockaddr_un as *const libc::sockaddr,
                length,
            )
        };
        if bound != 0 {
            return Err(io::Error::last_os_error());
        }
        // Set the mode on the socket inode *before* it can accept anything.
        // `bind` creates the path with the process umask, so a chmod after
        // `listen` would leave a window in which another local user could
        // connect. (`fchmod` on the socket descriptor does not reach this
        // filesystem inode; the path is the object that gets the mode.)
        if let Err(error) = std::fs::set_permissions(path, PermissionsExt::from_mode(0o600)) {
            let _ = std::fs::remove_file(path);
            return Err(error);
        }
        // SAFETY: `fd` is a bound unix socket.
        if unsafe { libc::listen(listener.as_raw_fd(), LISTEN_BACKLOG) } != 0 {
            let error = io::Error::last_os_error();
            let _ = std::fs::remove_file(path);
            return Err(error);
        }
        let listener = AsyncFd::new(listener)?;
        tracing::debug!(socket = %path.display(), "window IPC bound");
        Ok(Self {
            path: path.to_owned(),
            listener,
            peer: Mutex::new(None),
            trust,
            sent: Mutex::new(None),
        })
    }

    /// Observe every message this server sends, for the acceptance test.
    ///
    /// Purely diagnostic: the send path and its ordering are unchanged, and a
    /// closed tap is ignored.
    #[cfg(test)]
    pub(crate) fn tap_sent(&self, tap: mpsc::UnboundedSender<WindowIpc>) {
        *self
            .sent
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(tap);
    }

    /// Copy one sent message to the tap, if one is installed.
    fn record_sent(&self, message: &WindowIpc) {
        if let Some(tap) = self
            .sent
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
        {
            let _ = tap.send(message.clone());
        }
    }

    /// Receive one message from the connected compositor.
    ///
    /// Accepts a compositor if none is connected. A datagram longer than `buf`
    /// is refused, not truncated; a descriptor count that disagrees with the
    /// message is refused and the descriptors are closed. A zero-length
    /// datagram from a live peer is refused without dropping the peer; a peer
    /// that closed or shut down its write half is reported as `UnexpectedEof`
    /// and forgotten, so the next call accepts a fresh connection.
    pub async fn recv(&self, buf: &mut [u8]) -> io::Result<(WindowIpc, Vec<OwnedFd>)> {
        loop {
            let peer = self.connected_peer().await?;
            let mut ready = peer.readable().await?;
            match recv_window_ipc(peer.get_ref(), buf) {
                Ok(message) => {
                    // Do not clear readiness: a successful read does not mean
                    // the socket is empty, and the reactor is edge-triggered.
                    // Readiness is cleared only when the kernel says there is
                    // nothing left to read.
                    return Ok(message);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    ready.clear_ready();
                }
                Err(error) => {
                    if peer_lost(&error) {
                        self.drop_peer(&peer);
                    }
                    return Err(error);
                }
            }
        }
    }

    /// Send one descriptor-free message to the connected compositor.
    ///
    /// `NotConnected` when no compositor is connected: a request nobody can
    /// answer is a dropped request, not a reason to fail the client session.
    pub async fn send(&self, message: &WindowIpc) -> io::Result<()> {
        if message.fd_count() != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                WindowIpcError::FdCountMismatch {
                    expected: 0,
                    got: message.fd_count(),
                },
            ));
        }
        let peer = self.connected().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotConnected,
                "no compositor is connected to the window IPC",
            )
        })?;
        loop {
            let mut ready = peer.writable().await?;
            match send_window_ipc(peer.get_ref(), message, &[]) {
                Ok(()) => {
                    // Readiness stays set: the socket may still accept more,
                    // and only a `WouldBlock` proves it does not.
                    self.record_sent(message);
                    return Ok(());
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    ready.clear_ready();
                }
                Err(error) => {
                    if peer_lost(&error) {
                        self.drop_peer(&peer);
                    }
                    return Err(error);
                }
            }
        }
    }

    /// Whether a compositor is currently connected.
    // Used by the reader's tests and by the capture broker's readiness checks.
    #[allow(dead_code)]
    pub fn is_connected(&self) -> bool {
        self.connected().is_some()
    }

    /// The current peer, cloned, or `None`.
    fn connected(&self) -> Option<Arc<AsyncFd<UnixDatagram>>> {
        self.peer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// The current peer, accepting one if none is connected.
    async fn connected_peer(&self) -> io::Result<Arc<AsyncFd<UnixDatagram>>> {
        if let Some(peer) = self.connected() {
            return Ok(peer);
        }
        let accepted = self.accept().await?;
        let mut slot = self
            .peer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // A second task may have accepted while this one waited; only one
        // compositor is served, so the first installed peer wins and this
        // connection is dropped (closing it).
        if let Some(existing) = slot.as_ref() {
            return Ok(Arc::clone(existing));
        }
        *slot = Some(Arc::clone(&accepted));
        Ok(accepted)
    }

    /// Forget `peer` if it is still the connected one.
    fn drop_peer(&self, peer: &Arc<AsyncFd<UnixDatagram>>) {
        let mut slot = self
            .peer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if slot
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, peer))
        {
            slot.take();
        }
    }

    /// Accept the next compositor whose credentials this server trusts.
    ///
    /// A refused peer is closed without reading a byte from it, and its
    /// connection never reaches the catalog. Loop rather than return: a refused
    /// peer must not stop the legitimate compositor behind it.
    async fn accept(&self) -> io::Result<Arc<AsyncFd<UnixDatagram>>> {
        loop {
            let mut ready = self.listener.readable().await?;
            // SAFETY: the listener is a live bound unix socket; a null address
            // asks the kernel for no peer name, which this side does not use.
            let fd = unsafe {
                libc::accept4(
                    self.listener.get_ref().as_raw_fd(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                )
            };
            if fd < 0 {
                let error = io::Error::last_os_error();
                ready.clear_ready();
                match error.kind() {
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted => continue,
                    _ => return Err(error),
                }
            }
            // A successful accept leaves readiness alone: more connections may
            // already be queued, and the reactor is edge-triggered.
            // SAFETY: `fd` was just accepted and nothing else owns it.
            let socket = unsafe { UnixDatagram::from_raw_fd(fd) };
            match peer_uid(socket.as_raw_fd()) {
                Ok(uid) if (self.trust)(uid) => {
                    tracing::info!(uid, "compositor connected to the window IPC");
                    return AsyncFd::new(socket).map(Arc::new);
                }
                Ok(uid) => {
                    tracing::warn!(uid, "refusing a window IPC peer this server does not trust");
                }
                Err(error) => {
                    tracing::warn!(
                        "refusing a window IPC peer whose credentials cannot be read: {error}"
                    );
                }
            }
            // `socket` is dropped here, which closes the refused connection
            // before this side reads anything from it.
        }
    }
}

impl Drop for WindowIpcServer {
    fn drop(&mut self) {
        // Only the process that bound this path should remove it, and this is
        // that process. A failure is not worth reporting: the next bind removes
        // a stale file anyway.
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Whether `uid` is the user this hub runs as.
///
/// Kept as a free function so the rule is testable without a second uid: the
/// socket credentials come from the kernel, but the decision must not be the
/// place a mistake hides.
fn peer_is_trusted(uid: u32, euid: u32) -> bool {
    uid == euid
}

/// The uid the kernel says owns the peer at the far end of `fd`.
fn peer_uid(fd: RawFd) -> io::Result<u32> {
    let mut credentials: libc::ucred = unsafe { std::mem::zeroed() };
    let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `credentials` is a live `ucred` and `length` names its size.
    let refused = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut credentials as *mut libc::ucred as *mut libc::c_void,
            &mut length,
        )
    };
    if refused != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(credentials.uid)
}

/// The address of a Unix socket at `path`.
///
/// The length is the family plus the path bytes and their terminator, not the
/// size of the whole `sockaddr_un`: a kernel compares the bytes the caller
/// declared, and a stale tail would make two different paths look equal.
fn socket_address(path: &Path) -> io::Result<(libc::sockaddr_un, libc::socklen_t)> {
    let bytes = path.as_os_str().as_bytes();
    // SAFETY: `sockaddr_un` is a plain C record; all-zero is a valid start.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    let path_start = std::mem::size_of::<libc::sa_family_t>();
    if bytes.len() + 1 > address.sun_path.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "unix socket path {} is {} bytes; the kernel allows at most {}",
                path.display(),
                bytes.len(),
                address.sun_path.len().saturating_sub(1)
            ),
        ));
    }
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (slot, byte) in address.sun_path.iter_mut().zip(bytes) {
        *slot = *byte as libc::c_char;
    }
    let length = (path_start + bytes.len() + 1) as libc::socklen_t;
    Ok((address, length))
}

/// Whether an error means the connected compositor left, as opposed to one
/// malformed message from a peer that is still there.
///
/// The codec reports EOF — a closed peer or one that shut down its write half —
/// as `UnexpectedEof`; a malformed message, including a live peer's zero-length
/// datagram, stays `InvalidData`. An empty datagram therefore keeps the peer
/// and its catalog in place; only a real disconnect is in this list.
pub(crate) fn peer_lost(error: &io::Error) -> bool {
    use io::ErrorKind::{
        BrokenPipe, ConnectionAborted, ConnectionReset, NotConnected, UnexpectedEof,
    };

    matches!(
        error.kind(),
        ConnectionReset | ConnectionAborted | BrokenPipe | NotConnected | UnexpectedEof
    )
}

/// Read the compositor's window IPC and hand the events to the host.
///
/// One reader for the process, independent of any client: the catalog exists
/// whether or not anyone is watching. A malformed datagram is a bug on one
/// message and is logged, not a reason to stop reading; only a lost connection
/// produces [`V4Event::CompositorGone`], after which the server accepts a fresh
/// compositor and its catalog from scratch.
///
/// A `BufferFrame` travels as [`V4Event::CompositorFrame`] with its descriptors
/// and a capture record; every other message carries no descriptors. The frame
/// is not imported here: the host owns the import, the store and the ack
/// ordering, and this task must not learn how a DMA-BUF becomes an image.
pub(crate) async fn window_ipc_loop(server: Arc<WindowIpcServer>, events: mpsc::Sender<V4Event>) {
    window_ipc_loop_tapped(server, events, None).await
}

/// [`window_ipc_loop`] with an optional copy of every received message.
///
/// The tap is how the acceptance test observes the compositor's frames without
/// replacing the production reader. Nothing in production passes one, so the
/// message path is byte-for-byte the same code.
pub(crate) async fn window_ipc_loop_tapped(
    server: Arc<WindowIpcServer>,
    events: mpsc::Sender<V4Event>,
    tap: Option<mpsc::UnboundedSender<WindowIpc>>,
) {
    let mut buf = vec![0u8; MAX_WINDOW_IPC];
    loop {
        match server.recv(&mut buf).await {
            Ok((message, fds)) => {
                if let Some(tap) = &tap {
                    // A tester that stopped reading is not a reason to stop the
                    // host; the tap is diagnostic.
                    let _ = tap.send(message.clone());
                }
                match message {
                    WindowIpc::BufferFrame(frame) => {
                        // The v4 wire has one clock: `sent_us` is when the host
                        // observed the frame, and the client compares it with the
                        // other timestamps this host sent.
                        let captured = CapturedFrame {
                            window: frame.window,
                            seq: frame.seq,
                            width: frame.width,
                            height: frame.height,
                            sent_us: now_us(),
                            // The pixels are the imported image, not a byte array.
                            bytes: Vec::new(),
                        };
                        let event = V4Event::CompositorFrame {
                            frame,
                            fds,
                            captured,
                        };
                        if events.send(event).await.is_err() {
                            return;
                        }
                    }
                    message => {
                        if !fds.is_empty() {
                            // Only a frame owns descriptors. A stale request or a
                            // compositor bug leaves them to be closed by dropping
                            // them here.
                            tracing::warn!(
                                kind = message.kind(),
                                fds = fds.len(),
                                "dropping descriptors on a window IPC message that carries none"
                            );
                        }
                        if events.send(V4Event::Window(message)).await.is_err() {
                            return;
                        }
                    }
                }
            }
            Err(error) if peer_lost(&error) => {
                tracing::warn!("compositor window IPC disconnected: {error}; clearing the catalog");
                if events.send(V4Event::CompositorGone).await.is_err() {
                    return;
                }
            }
            Err(error) => {
                // A refused datagram: the peer is still there and the next
                // message may be well formed. The catalog is unchanged.
                tracing::warn!("refusing a window IPC datagram: {error}");
            }
        }
    }
}

/// The host's clock for a compositor frame, in microseconds.
///
/// The wire's `sent_us` is only compared with other values from this host, so
/// a wall-clock epoch is enough; the client does not compare it across hosts.
fn now_us() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_micros().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::time::Duration;

    use std::os::unix::fs::PermissionsExt;

    use nesprotocol::v4::codec::CODEC_ID_H264;
    use nesprotocol::v4::control::{
        AUDIO_LAYOUT_STEREO, CaptureSources, ClientProfile, ControlMessage, DecodedControl,
        WindowInfo, WindowRole, decode_control_message, encode_control_message,
    };
    use nesprotocol::v4::errors;
    use nesprotocol::v4::ids::{ClientId, WIRE_VERSION, WindowId};
    use nesprotocol::v4::window_ipc::{MAX_WINDOW_IPC, send_window_ipc};
    use nesprotocol::v4::wire::{decode_envelope, encode_envelope};
    use nessession::{EncodeError, EncodedFrame, EncoderFactory, FrameEncoder};

    use crate::v4::encoded::{CaptureCommands, CaptureFormat, PreEncodedFactory};
    use crate::v4::host::{V4Event, V4Host, V4HostConfig, V4Output};

    const CLIENT: ClientId = 1;
    const OTHER: ClientId = 2;

    fn window(id: WindowId) -> WindowInfo {
        WindowInfo {
            id,
            title: format!("window {id}"),
            app_id: Some("dev.nestri.test".to_owned()),
            role: WindowRole::Regular,
            width: 1280,
            height: 720,
            focused: false,
            fullscreen: false,
            primary: false,
            sources: CaptureSources::COMPOSITOR,
            has_overlays: false,
        }
    }

    /// An encoder that accepts every window and produces nothing: these tests
    /// are about the catalog and the request set, not about pixels.
    struct NullEncoder;

    impl FrameEncoder for NullEncoder {
        fn encode(
            &mut self,
            _frame: &nessession::CapturedFrame,
        ) -> Result<Vec<EncodedFrame>, EncodeError> {
            Ok(Vec::new())
        }

        fn set_bitrate_kbps(&mut self, _kbps: u32) -> Result<(), EncodeError> {
            Ok(())
        }
    }

    struct AnyWindowFactory;

    impl EncoderFactory for AnyWindowFactory {
        fn create(
            &mut self,
            _profile: &ClientProfile,
            _window: WindowId,
        ) -> Result<Box<dyn FrameEncoder>, EncodeError> {
            Ok(Box::new(NullEncoder))
        }

        /// This fake serves every window from one encoder, so a layer entry is
        /// always present. The missing-entry refusal is exercised in the host
        /// tests, where the factory is the real one.
        fn register_layer(
            &mut self,
            _window: WindowId,
            _codec_id: u16,
            _format: CaptureFormat,
        ) -> bool {
            true
        }

        fn layer_registered(&self, _window: WindowId) -> bool {
            true
        }
    }

    fn config() -> V4HostConfig {
        V4HostConfig {
            // The synthetic window is not advertised by a catalog host; the
            // field exists because the 2A constructor shares this record.
            window: 1,
            width: 1280,
            height: 720,
            fps: 60,
            codec_id: CODEC_ID_H264,
        }
    }

    /// These tests exercise the catalog and the request set, never a frame; an
    /// importer that refuses everything keeps them off the GPU.
    struct NoFrames;

    impl crate::v4::host::FrameImporter<crate::v4::compositor_import::ImportedWindow> for NoFrames {
        fn import(
            &self,
            _frame: &nesprotocol::v4::window_ipc::BufferFrame,
            _fds: &[std::os::fd::OwnedFd],
        ) -> Result<
            Arc<crate::v4::compositor_import::ImportedWindow>,
            crate::v4::compositor_import::ImportError,
        > {
            Err(crate::v4::compositor_import::ImportError::NoPlanes)
        }
    }

    fn catalog_host() -> V4Host {
        let store = Arc::new(crate::v4::frame_store::CompositorFrameStore::new());
        V4Host::new_with_catalog(
            AnyWindowFactory,
            store,
            Box::new(NoFrames),
            Arc::new(crate::v4::hybrid_factory::SourceMap::new()),
            config(),
        )
    }

    /// A command sink that pretends the layer is listening.
    struct NoopCommands;

    impl CaptureCommands for NoopCommands {
        fn request_keyframe(&self) -> Result<(), EncodeError> {
            Ok(())
        }

        fn set_bitrate_kbps(&self, _kbps: u32) -> Result<(), EncodeError> {
            Ok(())
        }
    }

    /// A Plan 2A host: one synthetic layer window, no compositor catalog.
    fn layer_host() -> V4Host {
        let factory = PreEncodedFactory::new(
            1,
            CODEC_ID_H264,
            CaptureFormat {
                width: 1280,
                height: 720,
                fps: 60,
                bit_depth: 8,
                chroma: 0,
            },
            NoopCommands,
        );
        V4Host::new(factory, config())
    }

    fn profile() -> ClientProfile {
        ClientProfile {
            codec_id: CODEC_ID_H264,
            bit_depth: 8,
            chroma: 0,
            width: 1280,
            height: 720,
            fps: 60,
            initial_bitrate_kbps: 4_000,
            audio_layouts: AUDIO_LAYOUT_STEREO,
        }
    }

    fn hello() -> ControlMessage {
        ControlMessage::Hello {
            version: WIRE_VERSION,
            features: 0,
            profile: profile(),
        }
    }

    fn subscribe(window: WindowId) -> ControlMessage {
        ControlMessage::Subscribe {
            window,
            profile: profile(),
        }
    }

    fn envelope(message: &ControlMessage) -> Vec<u8> {
        let envelope = encode_control_message(message).expect("a control message encodes");
        let mut bytes = Vec::new();
        encode_envelope(&mut bytes, &envelope).expect("an envelope encodes");
        bytes
    }

    fn control(client: ClientId, message: &ControlMessage) -> V4Event {
        V4Event::Control {
            client,
            bytes: envelope(message),
        }
    }

    fn decode(bytes: &[u8]) -> ControlMessage {
        let envelope = decode_envelope(bytes).expect("a well-formed envelope");
        match decode_control_message(&envelope).expect("a known control message") {
            DecodedControl::Message(message) => message,
            DecodedControl::Unknown { kind, .. } => panic!("unknown control kind {kind:#06x}"),
        }
    }

    /// Every control message one event produced, in order.
    fn controls(outputs: &[V4Output]) -> Vec<ControlMessage> {
        outputs
            .iter()
            .filter_map(|output| match output {
                V4Output::Control { bytes, .. } => Some(decode(bytes)),
                V4Output::Video { .. }
                | V4Output::Audio { .. }
                | V4Output::Close { .. }
                | V4Output::WindowIpc(_)
                | V4Output::Input(_) => None,
            })
            .collect()
    }

    /// Every window IPC message one event produced, in order.
    fn window_messages(outputs: &[V4Output]) -> Vec<WindowIpc> {
        outputs
            .iter()
            .filter_map(|output| match output {
                V4Output::WindowIpc(message) => Some(message.clone()),
                _ => None,
            })
            .collect()
    }

    /// The stream one event assigned to `window`, if it assigned one.
    fn assigned_stream(outputs: &[V4Output], window: WindowId) -> Option<u16> {
        controls(outputs).iter().find_map(|message| match message {
            ControlMessage::StreamAssigned {
                window: assigned,
                stream,
                ..
            } if *assigned == window => Some(*stream),
            _ => None,
        })
    }

    /// Every refusal code one event produced.
    fn error_codes(outputs: &[V4Output]) -> Vec<u16> {
        controls(outputs)
            .iter()
            .filter_map(|message| match message {
                ControlMessage::Error { code, .. } => Some(*code),
                _ => None,
            })
            .collect()
    }

    fn opened(host: &mut V4Host, id: WindowId) -> Vec<V4Output> {
        host.handle(V4Event::Window(WindowIpc::Opened(window(id))))
    }

    #[test]
    fn a_window_opened_event_is_broadcast_to_clients() {
        let mut host = catalog_host();
        assert_eq!(host.window_count(), 0, "a catalog host starts empty");
        assert!(
            host.handle(control(CLIENT, &hello())).is_empty(),
            "an empty catalog replays nothing"
        );

        let outputs = opened(&mut host, 7);

        assert_eq!(
            controls(&outputs),
            vec![ControlMessage::WindowOpened(window(7))],
            "every connected client receives the new catalog record"
        );
        assert_eq!(host.window_count(), 1);
        assert_eq!(host.window(7), Some(&window(7)));
        assert!(
            window_messages(&outputs).is_empty(),
            "opening a window is not a subscription: the compositor is not asked for buffers"
        );
    }

    #[test]
    fn window_changed_and_closed_follow_the_catalog() {
        let mut host = catalog_host();
        host.handle(control(CLIENT, &hello()));
        opened(&mut host, 7);
        opened(&mut host, 8);

        let renamed = WindowInfo {
            title: "renamed".to_owned(),
            focused: true,
            ..window(7)
        };
        let outputs = host.handle(V4Event::Window(WindowIpc::Changed(renamed.clone())));
        assert_eq!(
            controls(&outputs),
            vec![ControlMessage::WindowChanged(renamed.clone())],
            "a change is forwarded as the whole record"
        );
        assert_eq!(
            host.window(7).map(|info| info.title.as_str()),
            Some("renamed"),
            "the mirror is the catalog clients are replayed from"
        );

        let outputs = host.handle(V4Event::Window(WindowIpc::Closed(7)));
        assert_eq!(
            controls(&outputs),
            vec![ControlMessage::WindowClosed(7)],
            "a close removes the entry and tells every client"
        );
        assert!(host.window(7).is_none());
        assert_eq!(host.window_count(), 1);
        assert_eq!(host.window(8), Some(&window(8)));

        // Closing something the catalog does not hold changes nothing and is
        // not re-broadcast.
        assert!(
            host.handle(V4Event::Window(WindowIpc::Closed(99)))
                .is_empty()
        );
    }

    /// Plan 2A's layer window and nescope's first window are both id 1. While
    /// a layer slot exists, no compositor message may replace, re-point or
    /// close that entry; the 2A session must survive a compositor disconnect.
    #[test]
    fn a_compositor_id_one_cannot_touch_the_2a_layer_window() {
        let mut host = layer_host();
        assert_eq!(host.window_count(), 1, "the synthetic layer window");
        host.handle(control(CLIENT, &hello()));
        let stream = assigned_stream(&host.handle(control(CLIENT, &subscribe(1))), 1)
            .expect("the 2A layer window is subscribable");
        assert_eq!(host.session_count(), 1);

        // A compositor that starts at id 1 opens and then changes "its" window.
        let opened_one = host.handle(V4Event::Window(WindowIpc::Opened(window(1))));
        assert!(
            opened_one.is_empty(),
            "no compositor record for the layer id reaches a client"
        );
        let changed_one = host.handle(V4Event::Window(WindowIpc::Changed(WindowInfo {
            sources: CaptureSources::COMPOSITOR,
            ..window(1)
        })));
        assert!(
            changed_one.is_empty(),
            "a Changed for the layer id is ignored, not broadcast"
        );

        assert_eq!(host.window_count(), 1);
        assert_eq!(
            host.window(1).map(|info| info.title.as_str()),
            Some("Layer capture"),
            "the catalog record is still the layer's"
        );
        assert_eq!(
            host.window(1).map(|info| info.sources),
            Some(CaptureSources::LAYER),
            "the compositor did not re-point the layer window at itself"
        );
        assert!(
            host.window(1).is_some_and(|info| info.primary),
            "the layer window keeps its primary flag"
        );
        assert!(
            host.requested_windows().is_empty(),
            "the layer window is never requested from the compositor"
        );

        // Closing the layer id is ignored too, as are every primary hint: a
        // hint is normalised across the whole catalog, and in a 2A host that
        // would clear the only entry's flag.
        let closed_one = host.handle(V4Event::Window(WindowIpc::Closed(1)));
        assert!(closed_one.is_empty(), "the layer window cannot be closed");
        let primary_one = host.handle(V4Event::Window(WindowIpc::Primary(Some(1))));
        assert!(
            primary_one.is_empty(),
            "a hint naming the layer id is not broadcast"
        );
        let primary_none = host.handle(V4Event::Window(WindowIpc::Primary(None)));
        assert!(
            primary_none.is_empty(),
            "clearing the hint must not clear the layer window's flag"
        );
        assert_eq!(host.window_count(), 1);
        assert!(
            host.window(1).is_some_and(|info| info.primary),
            "no compositor hint changes the layer window's primary flag"
        );
        assert!(
            !controls(&[closed_one, primary_one, primary_none].concat())
                .iter()
                .any(|message| {
                    matches!(
                        message,
                        ControlMessage::WindowClosed(_) | ControlMessage::PrimaryChanged(_)
                    )
                }),
            "no WindowClosed or PrimaryChanged reaches the client"
        );

        // A hint naming a catalogued compositor window is also ignored: the
        // layer window is the only entry a 2A client presents.
        host.handle(V4Event::Window(WindowIpc::Opened(window(7))));
        let foreign_primary = host.handle(V4Event::Window(WindowIpc::Primary(Some(7))));
        assert!(
            foreign_primary.is_empty(),
            "a 2A host does not follow a compositor primary hint"
        );
        assert!(
            host.window(1).is_some_and(|info| info.primary),
            "the layer window is still the primary"
        );
        assert_eq!(host.window_count(), 2);

        // The compositor going away must not close the layer window or retire
        // its session.
        let gone = host.handle(V4Event::CompositorGone);
        assert!(
            gone.iter().any(|output| matches!(
                output,
                V4Output::Control { bytes, .. }
                    if matches!(decode(bytes), ControlMessage::WindowClosed(7))
            )),
            "the compositor's own window closes"
        );
        assert_eq!(host.window_count(), 1);
        assert!(
            host.window(1).is_some_and(|info| info.primary),
            "the layer window survives the disconnect with its flag"
        );
        assert_eq!(host.session_count(), 1, "the 2A session is still alive");

        // And a later 2A subscription is answered by the same session.
        let again = host.handle(control(CLIENT, &subscribe(1)));
        assert_eq!(assigned_stream(&again, 1), Some(stream));
        assert!(host.requested_windows().is_empty());
    }

    #[test]
    fn only_a_subscribed_window_is_requested() {
        let mut host = catalog_host();
        host.handle(control(CLIENT, &hello()));

        let opened = {
            let mut outputs = opened(&mut host, 7);
            outputs.extend(opened(&mut host, 8));
            outputs
        };
        assert!(
            window_messages(&opened).is_empty(),
            "a catalog entry is not a subscription; nothing is requested at open"
        );

        let outputs = host.handle(control(CLIENT, &subscribe(7)));
        assert!(
            controls(&outputs)
                .iter()
                .any(|message| matches!(message, ControlMessage::StreamAssigned { window: 7, .. })),
            "the subscription is accepted"
        );
        assert_eq!(
            window_messages(&outputs),
            vec![WindowIpc::BufferRequest(7)],
            "exactly the subscribed window is requested"
        );
        assert_eq!(host.requested_windows(), vec![7]);

        // The same subscription again is the same session: no second request.
        let outputs = host.handle(control(CLIENT, &subscribe(7)));
        assert!(window_messages(&outputs).is_empty());
        assert_eq!(host.requested_windows(), vec![7]);

        // A repeated `Opened` is not a new entry: it must not duplicate the
        // request the first open's subscription produced.
        let reopened = host.handle(V4Event::Window(WindowIpc::Opened(window(7))));
        assert!(
            window_messages(&reopened).is_empty(),
            "a repeated Opened does not re-request an already-requested window"
        );
        assert_eq!(host.requested_windows(), vec![7]);

        // A second window is requested when it, and only it, is subscribed.
        let outputs = host.handle(control(CLIENT, &subscribe(8)));
        assert_eq!(window_messages(&outputs), vec![WindowIpc::BufferRequest(8)]);
        assert_eq!(host.requested_windows(), vec![7, 8]);

        // A layer-sourced catalog window is one the hub can serve: the
        // subscription is accepted, because a capture layer inside the client
        // is a source with a producer. The compositor is asked for the window
        // all the same — it exports nothing for a `LAYER`-only window, and the
        // request is what makes it re-send the `LayerStream` pid binding.
        host.handle(V4Event::Window(WindowIpc::Opened(WindowInfo {
            sources: CaptureSources::LAYER,
            ..window(9)
        })));
        let outputs = host.handle(control(CLIENT, &subscribe(9)));
        assert!(
            error_codes(&outputs).is_empty(),
            "a layer-sourced window is a source the host can serve"
        );
        assert!(
            assigned_stream(&outputs, 9).is_some(),
            "a session was created for the layer stream"
        );
        assert_eq!(
            window_messages(&outputs),
            vec![WindowIpc::BufferRequest(9)],
            "the request is the layer binding's re-subscribe, not a frame ask"
        );
        assert_eq!(host.requested_windows(), vec![7, 8, 9]);

        // A subscribed window that loses its compositor source stops being
        // requested; nescope would export nothing for it anyway. The plan
        // change is explicit: a source that disappears retires the watching
        // session rather than leaving it frameless.
        let outputs = host.handle(V4Event::Window(WindowIpc::Changed(WindowInfo {
            sources: CaptureSources::NONE,
            ..window(8)
        })));
        assert_eq!(
            host.requested_windows(),
            vec![7, 9],
            "the source-less window's request is cancelled"
        );
        assert_eq!(
            error_codes(&outputs),
            vec![errors::CAPTURE_UNAVAILABLE],
            "the watching client is told its stream has no source"
        );

        // Regaining the source does not revive the retired subscription: the
        // client subscribes again, and that request is the one nescope receives.
        let outputs = host.handle(V4Event::Window(WindowIpc::Changed(WindowInfo {
            sources: CaptureSources::COMPOSITOR,
            ..window(8)
        })));
        assert!(
            window_messages(&outputs).is_empty(),
            "no session remains, so regaining the source requests nothing yet"
        );
        let outputs = host.handle(control(CLIENT, &subscribe(8)));
        assert_eq!(window_messages(&outputs), vec![WindowIpc::BufferRequest(8)]);
        assert_eq!(host.requested_windows(), vec![7, 8, 9]);
    }

    /// A window that stays layer-sourced across a metadata change keeps its
    /// session. `LAYER` is a producer; the hub retires a session for a window
    /// that has no source, not for one that changed how it is described.
    #[test]
    fn a_layer_changed_does_not_retire_the_live_session() {
        let mut host = catalog_host();
        host.handle(control(CLIENT, &hello()));
        host.handle(V4Event::Window(WindowIpc::Opened(WindowInfo {
            sources: CaptureSources::LAYER,
            ..window(9)
        })));

        let outputs = host.handle(control(CLIENT, &subscribe(9)));
        let stream = assigned_stream(&outputs, 9).expect("a layer window is subscribable");
        assert_eq!(host.session_count(), 1);

        // The same window, still layer-sourced, with a new title.
        let outputs = host.handle(V4Event::Window(WindowIpc::Changed(WindowInfo {
            title: "window 9 — paused".to_owned(),
            sources: CaptureSources::LAYER,
            ..window(9)
        })));
        assert!(
            error_codes(&outputs).is_empty(),
            "a live layer source is not CAPTURE_UNAVAILABLE"
        );
        assert_eq!(host.session_count(), 1, "the session survives the change");
        assert!(
            window_messages(&outputs).is_empty(),
            "the request is already in place, so nothing is re-asked"
        );

        // And a re-subscribe gets the existing stream rather than a new one.
        let again = host.handle(control(CLIENT, &subscribe(9)));
        assert_eq!(assigned_stream(&again, 9), Some(stream));
    }

    #[test]
    fn a_source_less_subscribe_is_refused_with_capture_unavailable() {
        let mut host = catalog_host();
        host.handle(control(CLIENT, &hello()));
        host.handle(V4Event::Window(WindowIpc::Opened(WindowInfo {
            sources: CaptureSources::NONE,
            ..window(9)
        })));

        let outputs = host.handle(control(CLIENT, &subscribe(9)));
        assert_eq!(
            error_codes(&outputs),
            vec![errors::CAPTURE_UNAVAILABLE],
            "the client is told why nothing will be encoded"
        );
        assert_eq!(assigned_stream(&outputs, 9), None, "no stream was assigned");
        assert_eq!(
            host.session_count(),
            0,
            "the refusal happens before a session is created"
        );
        assert!(
            host.requested_windows().is_empty(),
            "a window with no source is not requested"
        );

        // The refusal is a property of the source, not of the id: once the
        // compositor can supply it, the same request is accepted.
        host.handle(V4Event::Window(WindowIpc::Changed(WindowInfo {
            sources: CaptureSources::COMPOSITOR,
            ..window(9)
        })));
        let outputs = host.handle(control(CLIENT, &subscribe(9)));
        assert!(assigned_stream(&outputs, 9).is_some());
        assert_eq!(host.session_count(), 1);
        assert_eq!(host.requested_windows(), vec![9]);
    }

    /// A nonexistent window stays `UNKNOWN_WINDOW`; only a catalogued window
    /// that no source can supply is `CAPTURE_UNAVAILABLE`. The two tell a
    /// client different things.
    #[test]
    fn an_unknown_window_stays_unknown_rather_than_capture_unavailable() {
        let mut host = catalog_host();
        host.handle(control(CLIENT, &hello()));
        let outputs = host.handle(control(CLIENT, &subscribe(99)));
        assert_eq!(
            error_codes(&outputs),
            vec![errors::UNKNOWN_WINDOW],
            "an id the catalog does not hold is not a capture refusal"
        );
        assert_eq!(host.session_count(), 0);

        host.handle(V4Event::Window(WindowIpc::Opened(WindowInfo {
            sources: CaptureSources::NONE,
            ..window(9)
        })));
        let outputs = host.handle(control(CLIENT, &subscribe(9)));
        assert_eq!(
            error_codes(&outputs),
            vec![errors::CAPTURE_UNAVAILABLE],
            "the same id, once catalogued without a source, is a capture refusal"
        );

        // The 2A host keeps the same precedence for its two kinds of id.
        let mut layer = layer_host();
        layer.handle(control(CLIENT, &hello()));
        let outputs = layer.handle(control(CLIENT, &subscribe(7)));
        assert_eq!(
            error_codes(&outputs),
            vec![errors::UNKNOWN_WINDOW],
            "a window the 2A host never heard of is unknown"
        );
        layer.handle(V4Event::Window(WindowIpc::Opened(window(7))));
        let outputs = layer.handle(control(CLIENT, &subscribe(7)));
        assert_eq!(
            error_codes(&outputs),
            vec![errors::CAPTURE_UNAVAILABLE],
            "a catalogued compositor window has no encoder in a 2A host"
        );
        assert_eq!(layer.session_count(), 0);
    }

    #[test]
    fn the_last_unsubscribe_cancels_the_window() {
        let mut host = catalog_host();
        opened(&mut host, 7);
        for client in [CLIENT, OTHER] {
            host.handle(control(client, &hello()));
        }
        let first = host.handle(control(CLIENT, &subscribe(7)));
        assert_eq!(window_messages(&first), vec![WindowIpc::BufferRequest(7)]);

        // A second client on the same window shares the existing request.
        let second = host.handle(control(OTHER, &subscribe(7)));
        assert!(
            window_messages(&second).is_empty(),
            "the window is already requested; a second subscriber asks for nothing new"
        );

        let outputs = host.handle(control(CLIENT, &ControlMessage::Unsubscribe { window: 7 }));
        assert!(
            window_messages(&outputs).is_empty(),
            "one subscriber remains, so the request stays"
        );
        assert_eq!(host.requested_windows(), vec![7]);

        let outputs = host.handle(control(OTHER, &ControlMessage::Unsubscribe { window: 7 }));
        assert_eq!(
            window_messages(&outputs),
            vec![WindowIpc::BufferCancel(7)],
            "the last subscriber leaving cancels the window"
        );
        assert!(host.requested_windows().is_empty());

        // A client that vanishes without unsubscribing ends its sessions too,
        // so its window is cancelled exactly once.
        host.handle(control(CLIENT, &subscribe(7)));
        assert_eq!(host.requested_windows(), vec![7]);
        let outputs = host.handle(V4Event::ClientGone(CLIENT));
        assert_eq!(window_messages(&outputs), vec![WindowIpc::BufferCancel(7)]);
        assert!(host.requested_windows().is_empty());
    }

    #[test]
    fn a_primary_hint_normalises_the_mirror_without_resending_records() {
        let mut host = catalog_host();
        host.handle(control(CLIENT, &hello()));
        host.handle(V4Event::Window(WindowIpc::Opened(WindowInfo {
            primary: true,
            ..window(7)
        })));
        opened(&mut host, 8);

        let outputs = host.handle(V4Event::Window(WindowIpc::Primary(Some(8))));
        assert_eq!(
            controls(&outputs),
            vec![ControlMessage::PrimaryChanged(Some(8))]
        );
        assert!(!host.window(7).expect("open").primary);
        assert!(host.window(8).expect("open").primary);
        assert_eq!(
            window_messages(&outputs),
            Vec::new(),
            "moving the hint is not a subscription"
        );

        let outputs = host.handle(V4Event::Window(WindowIpc::Primary(None)));
        assert_eq!(
            controls(&outputs),
            vec![ControlMessage::PrimaryChanged(None)]
        );
        assert!(host.window(7).is_some_and(|info| !info.primary));
        assert!(host.window(8).is_some_and(|info| !info.primary));
    }

    #[test]
    fn a_compositor_disconnect_clears_the_mirror_and_keeps_the_host() {
        let mut host = catalog_host();
        host.handle(control(CLIENT, &hello()));
        opened(&mut host, 7);
        opened(&mut host, 8);
        host.handle(control(CLIENT, &subscribe(7)));
        assert_eq!(host.requested_windows(), vec![7]);

        let outputs = host.handle(V4Event::CompositorGone);

        let closed: Vec<WindowId> = controls(&outputs)
            .into_iter()
            .filter_map(|message| match message {
                ControlMessage::WindowClosed(window) => Some(window),
                _ => None,
            })
            .collect();
        assert_eq!(closed, vec![7, 8], "every entry of the dead catalog closes");
        assert_eq!(host.window_count(), 0);
        assert!(
            host.requested_windows().is_empty(),
            "nothing can be requested of a compositor that is gone"
        );
        assert!(
            window_messages(&outputs).is_empty(),
            "cancels are not sent to the peer that went away"
        );

        // A fresh catalog is accepted on the same host.
        let outputs = opened(&mut host, 11);
        assert_eq!(
            controls(&outputs),
            vec![ControlMessage::WindowOpened(window(11))]
        );
        assert_eq!(host.window_count(), 1);
    }

    /// A connected `SOCK_SEQPACKET` socket, the way nescope dials the hub.
    fn connect(path: &Path) -> io::Result<UnixDatagram> {
        // SAFETY: a fresh AF_UNIX descriptor owned by this test.
        let fd =
            unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` is fresh and `UnixDatagram` closes it on drop.
        let socket = unsafe { UnixDatagram::from_raw_fd(fd) };
        let (address, length) = socket_address(path)?;
        // SAFETY: `address` is initialised for `length` bytes and `fd` is live.
        let connected = unsafe {
            libc::connect(
                socket.as_raw_fd(),
                &address as *const libc::sockaddr_un as *const libc::sockaddr,
                length,
            )
        };
        if connected != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(socket)
    }

    fn scratch_path() -> PathBuf {
        let unique = format!(
            "nestri-window-ipc-{}-{}.sock",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("the clock is after 1970")
                .as_nanos()
        );
        std::env::temp_dir().join(unique)
    }

    #[tokio::test]
    async fn a_catalog_loopback_socket_carries_one_message() {
        let path = scratch_path();
        let server = WindowIpcServer::bind(&path).expect("the hub binds its window IPC");
        let client = connect(&path).expect("nescope dials the hub");

        send_window_ipc(&client, &WindowIpc::Opened(window(7)), &[])
            .expect("a catalog record is one datagram");

        let mut buf = vec![0u8; MAX_WINDOW_IPC];
        let (message, fds) = tokio::time::timeout(Duration::from_secs(5), server.recv(&mut buf))
            .await
            .expect("the hub receives the message")
            .expect("a well-formed catalog record");
        assert_eq!(message, WindowIpc::Opened(window(7)));
        assert!(fds.is_empty(), "a catalog record carries no descriptors");

        // The answer travels back down the same connection.
        server
            .send(&WindowIpc::BufferRequest(7))
            .await
            .expect("the compositor is connected");
        let (reply, fds) = recv_window_ipc(&client, &mut buf).expect("the request arrives");
        assert_eq!(reply, WindowIpc::BufferRequest(7));
        assert!(fds.is_empty());

        // The socket is private to this uid.
        let mode = std::fs::metadata(&path)
            .expect("the socket file exists")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "the window IPC is not world-accessible");

        let _ = std::fs::remove_file(&path);
    }

    /// A path that exists but cannot be unlinked is a configuration error.
    ///
    /// Serving an empty catalog instead would look exactly like "the compositor
    /// has not connected yet" and hide a socket another process owns.
    #[tokio::test]
    async fn an_existing_path_that_cannot_be_unlinked_is_an_error() {
        let path = scratch_path();
        std::fs::create_dir(&path).expect("a directory at the socket path");
        let error = match WindowIpcServer::bind(&path) {
            Ok(_) => panic!("a directory cannot be unlinked, so bind must refuse"),
            Err(error) => error,
        };
        assert!(
            path.exists(),
            "the bind refused; it did not remove the obstructing path"
        );
        assert!(
            error.raw_os_error().is_some(),
            "the refusal carries the OS reason the path could not be unlinked: {error:?}"
        );
        let _ = std::fs::remove_dir(&path);
    }

    /// An empty datagram is a malformed message, not the end of the
    /// connection: the peer and the catalog it published must survive it.
    #[tokio::test]
    async fn an_empty_datagram_keeps_the_peer_and_its_catalog() {
        let path = scratch_path();
        let server = WindowIpcServer::bind(&path).expect("the hub binds its window IPC");
        let client = connect(&path).expect("the compositor dials");
        let mut buf = vec![0u8; MAX_WINDOW_IPC];

        client.send(&[]).expect("a zero-length datagram");
        let error = tokio::time::timeout(Duration::from_secs(5), server.recv(&mut buf))
            .await
            .expect("the empty datagram is read")
            .expect_err("an empty message has no header");
        assert_eq!(
            error.kind(),
            io::ErrorKind::InvalidData,
            "a live peer's empty message is malformed, not a disconnect"
        );
        assert!(
            server.is_connected(),
            "the peer that sent it is still connected"
        );

        // The connection and its catalog are still usable.
        send_window_ipc(&client, &WindowIpc::Closed(7), &[]).expect("one message");
        let (message, _) = tokio::time::timeout(Duration::from_secs(5), server.recv(&mut buf))
            .await
            .expect("the next message arrives")
            .expect("one message");
        assert_eq!(message, WindowIpc::Closed(7));

        let _ = std::fs::remove_file(&path);
    }

    /// A peer that shuts down its write half must be a disconnect. `poll` says
    /// only `POLLIN` for that state, so the earlier poll-based split would
    /// return `InvalidData` forever; the codec's sticky-zero rule must end the
    /// connection instead.
    #[tokio::test]
    async fn a_half_closed_peer_is_a_disconnect_not_a_spin() {
        use std::os::fd::AsRawFd;

        let path = scratch_path();
        let server = WindowIpcServer::bind(&path).expect("the hub binds its window IPC");
        let client = connect(&path).expect("the compositor dials");
        let mut buf = vec![0u8; MAX_WINDOW_IPC];

        send_window_ipc(&client, &WindowIpc::Closed(7), &[]).expect("one message");
        let (message, _) = tokio::time::timeout(Duration::from_secs(5), server.recv(&mut buf))
            .await
            .expect("the message arrives")
            .expect("one message");
        assert_eq!(message, WindowIpc::Closed(7));

        // SAFETY: `client` is a live connected unix socket.
        let shut = unsafe { libc::shutdown(client.as_raw_fd(), libc::SHUT_WR) };
        assert_eq!(shut, 0, "the test peer shuts down its write half");

        let error = tokio::time::timeout(Duration::from_secs(5), server.recv(&mut buf))
            .await
            .expect("the half-close is noticed instead of spinning")
            .expect_err("EOF is not a message");
        assert!(
            peer_lost(&error),
            "a half-closed peer is a disconnect: {error}"
        );
        assert!(!server.is_connected(), "the half-closed peer is forgotten");

        // And the next call waits for a new compositor instead of returning
        // the same EOF again.
        assert!(
            tokio::time::timeout(Duration::from_millis(200), server.recv(&mut buf))
                .await
                .is_err(),
            "recv waits for a reconnect rather than repeating the EOF"
        );

        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn a_disconnected_compositor_is_replaced_by_the_next_one() {
        let path = scratch_path();
        let server = WindowIpcServer::bind(&path).expect("the hub binds its window IPC");
        let mut buf = vec![0u8; MAX_WINDOW_IPC];

        {
            let first = connect(&path).expect("the first compositor dials");
            send_window_ipc(&first, &WindowIpc::Closed(7), &[]).expect("one message");
            let (message, _) = tokio::time::timeout(Duration::from_secs(5), server.recv(&mut buf))
                .await
                .expect("the message arrives")
                .expect("one message");
            assert_eq!(message, WindowIpc::Closed(7));
            assert!(server.is_connected());
        }

        // The peer is gone: the next receive reports it instead of hanging, so
        // the caller can clear the mirror for the dead catalog.
        let error = tokio::time::timeout(Duration::from_secs(5), server.recv(&mut buf))
            .await
            .expect("a dead peer is noticed")
            .expect_err("a closed connection is an error, not a message");
        assert!(
            peer_lost(&error),
            "the error is the one that means \"the compositor left\": {error}"
        );
        assert!(!server.is_connected());

        // And a fresh compositor starts a fresh catalog on the same server.
        let second = connect(&path).expect("a reconnect is accepted");
        send_window_ipc(&second, &WindowIpc::Opened(window(11)), &[]).expect("one message");
        let (message, _) = tokio::time::timeout(Duration::from_secs(5), server.recv(&mut buf))
            .await
            .expect("the reconnect's message arrives")
            .expect("one message");
        assert_eq!(message, WindowIpc::Opened(window(11)));

        let _ = std::fs::remove_file(&path);
    }

    /// A peer the server refuses is closed and never enters the catalog; the
    /// accept loop must keep going so the next peer is served. A real second
    /// uid would need an account this test cannot create portably, so the trust
    /// rule is injected: the first accept is refused, every later one is not.
    #[tokio::test]
    async fn a_refused_peer_is_closed_and_the_next_one_is_accepted() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let path = scratch_path();
        let accepts = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&accepts);
        let server = WindowIpcServer::bind_with(
            &path,
            Box::new(move |_uid| counter.fetch_add(1, Ordering::SeqCst) > 0),
        )
        .expect("the hub binds its window IPC");
        let mut buf = vec![0u8; MAX_WINDOW_IPC];

        let refused = connect(&path).expect("the refused peer dials");
        let accepted = connect(&path).expect("the accepted peer dials");
        send_window_ipc(&accepted, &WindowIpc::Closed(7), &[]).expect("one message");

        let (message, _) = tokio::time::timeout(Duration::from_secs(5), server.recv(&mut buf))
            .await
            .expect("a message arrives")
            .expect("the trusted peer is served");
        assert_eq!(
            message,
            WindowIpc::Closed(7),
            "the refused connection did not consume the next peer's turn"
        );
        assert_eq!(accepts.load(Ordering::SeqCst), 2);

        // The refused connection was closed without reading from it. Its own
        // end sees EOF, not a reply and not a timeout.
        let mut small = [0u8; 32];
        let error = recv_window_ipc(&refused, &mut small)
            .expect_err("the refused connection was closed by the server");
        assert!(
            peer_lost(&error),
            "the refused peer observes a disconnect: {error}"
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_peer_from_another_uid_is_not_trusted() {
        let euid = unsafe { libc::geteuid() };
        assert!(peer_is_trusted(euid, euid), "the owner is trusted");
        assert!(
            !peer_is_trusted(euid.wrapping_add(1), euid),
            "another uid is not"
        );
        if euid != 0 {
            assert!(
                !peer_is_trusted(0, euid),
                "root is not trusted by an unprivileged hub"
            );
        }
    }
}
