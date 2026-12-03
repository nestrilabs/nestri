//! Announcing layer-captured surfaces to nescope.
//!
//! A process that creates a native surface announces it here, once, so the
//! compositor can attribute the frames that surface's swapchain produces to a
//! window it has catalogued. The message names the surface and nothing else:
//! which process sent it is the kernel's `SCM_CREDENTIALS` on the receiving
//! side, because a pid in a payload is a value the sender chooses.
//!
//! # Never in the way
//!
//! This is an implicit layer inside someone else's process. The registry is
//! connected lazily, on the first surface that would be announced, and a
//! missing or unreachable socket disables announcing for the rest of the
//! process with one warning. Surface creation, swapchain creation and the
//! picture are untouched by a compositor that is not listening; the calls here
//! allocate nothing per frame and send one datagram per registry event — twelve
//! bytes for a surface appearing or leaving, twenty-eight for the picture its
//! encoder produces.
//!
//! The socket is non-blocking, so a registry that has stopped reading cannot
//! stall a `vkCreate*SurfaceKHR` call either: the datagram is dropped and the
//! surface is created anyway. A lost announcement costs the compositor the
//! layer source for that window, not the window.
//!
//! # One attempt
//!
//! The connection is tried once. The layer loads into a game nescope has
//! already launched — nescope binds its socket before it starts anything — so a
//! first attempt that fails means nothing is listening, and a retry per surface
//! would buy nothing but a log line per window. A nescope started after the
//! game is therefore not seen, which is the same rule the window IPC states for
//! the hub.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use nesprotocol::v4::layer_ipc::{LayerMessage, default_socket_path, encode_layer_message};

/// The capture layer's one connection to the compositor's layer registry.
#[derive(Debug)]
pub struct LayerIpcClient {
    socket: UnixDatagram,
}

impl LayerIpcClient {
    /// The registry nescope binds unless it was told otherwise.
    ///
    /// The same function nescope binds, so the two cannot disagree.
    pub fn default_path() -> PathBuf {
        default_socket_path()
    }

    /// Connect to the registry at `path`.
    ///
    /// The socket is `SOCK_SEQPACKET`, so one send is one datagram and the
    /// receiving side frames nothing, and it is non-blocking so a compositor
    /// that stops reading cannot stall the application's surface creation.
    ///
    /// # Errors
    ///
    /// [`io::ErrorKind::InvalidInput`] for a path that cannot be a unix socket
    /// path, and whatever `connect(2)` reports — [`io::ErrorKind::NotFound`]
    /// or [`io::ErrorKind::ConnectionRefused`] when no compositor is listening.
    pub fn connect(path: &Path) -> io::Result<Self> {
        let (address, length) = socket_address(path)?;
        // SAFETY: a plain socket(2) call with no arguments shared with anything.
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
        // SAFETY: `fd` is a fresh descriptor owned by this process and nothing
        // else holds it; `UnixDatagram` closes it on drop.
        let socket = unsafe { UnixDatagram::from_raw_fd(fd) };
        // SAFETY: `address` is initialised for `length` bytes and the socket is
        // a live AF_UNIX descriptor.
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
        // Who answered. `SO_PEERCRED` is the kernel's account of the process
        // that is listening, so a socket some other user bound first — the
        // `/tmp` fallback path is writable by everyone — is refused here,
        // before a single surface name is sent to it.
        let credentials = peer_credentials(&socket)?;
        if !same_user(&credentials) {
            // SAFETY: `geteuid` has no preconditions.
            let ours = unsafe { libc::geteuid() };
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "layer registry at {} belongs to uid {} (this process is uid {ours})",
                    path.display(),
                    credentials.uid
                ),
            ));
        }
        Ok(Self { socket })
    }

    /// Announce one surface event.
    ///
    /// `SOCK_SEQPACKET` sends all or nothing: a partial send is reported as an
    /// error rather than delivered as a truncated message the registry would
    /// drop.
    ///
    /// A key whose id is zero names no surface. It is refused here rather than
    /// encoded, because the other end refuses it too and a datagram both ends
    /// drop is not worth sending.
    ///
    /// # Errors
    ///
    /// [`io::ErrorKind::InvalidInput`] for a key that names no surface, and
    /// whatever the socket reports — a registry that is gone, or one whose
    /// queue is full.
    pub fn announce(&self, message: &LayerMessage) -> io::Result<()> {
        if message.key().id == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a layer surface id of 0 names no surface",
            ));
        }
        let bytes = encode_layer_message(message);
        let sent = self.socket.send(&bytes)?;
        if sent != bytes.len() {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                format!(
                    "layer announcement of {} bytes was truncated to {sent} by the socket",
                    bytes.len()
                ),
            ));
        }
        Ok(())
    }
}

// ── The process-wide connection ───────────────────────────────────────────────

/// The registry connection, connected on first use and never retried.
///
/// `None` is final: nothing was listening when the first surface was created,
/// so nothing is announced for the rest of the process.
static CLIENT: OnceLock<Option<LayerIpcClient>> = OnceLock::new();

/// Whether a failed announcement has already been logged.
///
/// A registry that goes away after the connection is established would
/// otherwise put one warning into the game's log per surface, which is how a
/// log stops being read.
static ANNOUNCE_FAILED: AtomicBool = AtomicBool::new(false);

/// Announce one surface event on the process-wide connection.
///
/// Nothing is returned and nothing is raised: this is called from Vulkan entry
/// points inside another process, where there is no error worth failing a
/// surface over. A registry that is absent or has gone away is logged once.
pub fn announce(message: &LayerMessage) {
    // A key that names no surface is the layer's own mistake, not the socket's.
    // Dropping it here — rather than through `announce`'s refusal — keeps the
    // one-warning latch for socket failures, so a registry that goes away later
    // is still reported once.
    if message.key().id == 0 {
        return;
    }
    let Some(client) = client() else {
        return;
    };
    if let Err(error) = client.announce(message)
        && !ANNOUNCE_FAILED.swap(true, Ordering::Relaxed)
    {
        log::warn!("layer ipc — announcement failed ({error}); further failures will be silent");
    }
}

/// The process-wide connection, connecting on the first call.
fn client() -> Option<&'static LayerIpcClient> {
    CLIENT
        .get_or_init(|| {
            let path = LayerIpcClient::default_path();
            match LayerIpcClient::connect(&path) {
                Ok(client) => {
                    log::info!(
                        "layer ipc — announcing layer surfaces on {}",
                        path.display()
                    );
                    Some(client)
                }
                Err(error) => {
                    log::warn!(
                        "layer ipc — {} is unavailable ({error}); layer surfaces will not be announced",
                        path.display()
                    );
                    None
                }
            }
        })
        .as_ref()
}

/// The credentials of the process on the other end of a connected socket.
///
/// `SO_PEERCRED` is answered by the kernel from the listening socket's
/// `struct file`, so it cannot be forged by the peer and does not depend on
/// anything the peer sent.
fn peer_credentials(socket: &UnixDatagram) -> io::Result<libc::ucred> {
    // SAFETY: `struct ucred` is plain integers; the kernel fills all of it.
    let mut credentials: libc::ucred = unsafe { std::mem::zeroed() };
    let mut length = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: the option is a `struct ucred` and the pointer names a live local
    // for the length given.
    let got = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut credentials as *mut libc::ucred as *mut libc::c_void,
            &mut length,
        )
    };
    if got != 0 {
        return Err(io::Error::last_os_error());
    }
    if length as usize != size_of::<libc::ucred>() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "SO_PEERCRED did not answer with one struct ucred",
        ));
    }
    Ok(credentials)
}

/// Whether a peer's credential names this process's own user.
///
/// A registry owned by another user is one that could learn every window this
/// process opens, and one this process cannot trust the answers of.
fn same_user(credentials: &libc::ucred) -> bool {
    // SAFETY: `geteuid` has no preconditions.
    credentials.uid == unsafe { libc::geteuid() }
}

/// A path as a `sockaddr_un`, or an error naming why it cannot be one.
fn socket_address(path: &Path) -> io::Result<(libc::sockaddr_un, libc::socklen_t)> {
    let bytes = path.as_os_str().as_bytes();
    // SAFETY: `sockaddr_un` is a plain C struct of integers and a byte array.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    if bytes.is_empty() || bytes.len() >= address.sun_path.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "layer registry path {path:?} is not a unix socket path (1..{} bytes)",
                address.sun_path.len() - 1
            ),
        ));
    }
    for (slot, byte) in address.sun_path.iter_mut().zip(bytes) {
        *slot = *byte as libc::c_char;
    }
    let offset = std::mem::offset_of!(libc::sockaddr_un, sun_path);
    let length = (offset + bytes.len() + 1) as libc::socklen_t;
    Ok((address, length))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nesprotocol::v4::layer_ipc::{
        LAYER_IPC_HEADER_LEN, LayerMessage, LayerSurfaceKey, LayerSurfaceKind, decode_layer_message,
    };
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::net::UnixDatagram;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // ── Fixtures ──────────────────────────────────────────────────────────

    /// A directory of this test's own under the scratch space, removed when
    /// the test drops it.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            static COUNT: AtomicUsize = AtomicUsize::new(0);
            let unique = COUNT.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "nestri-layer-client-{}-{name}-{unique}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).expect("a private socket directory");
            Self(dir)
        }

        fn socket(&self) -> PathBuf {
            self.0.join("registry.sock")
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A non-blocking `SOCK_SEQPACKET` listener, which is what nescope binds.
    /// Written here rather than imported from nescope so the client is tested
    /// against the socket type, not against the other crate's code.
    fn bind(path: &Path) -> UnixDatagram {
        let fd = unsafe {
            libc::socket(
                libc::AF_UNIX,
                libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                0,
            )
        };
        assert!(
            fd >= 0,
            "a seqpacket socket: {}",
            std::io::Error::last_os_error()
        );
        // SAFETY: `fd` is a fresh descriptor owned by this test.
        let socket = unsafe { UnixDatagram::from_raw_fd(fd) };
        let (address, length) = socket_address(path).expect("a unix socket path");
        // SAFETY: the address is initialised for `length` bytes and the socket
        // is a live AF_UNIX descriptor.
        let bound = unsafe {
            libc::bind(
                socket.as_raw_fd(),
                &address as *const libc::sockaddr_un as *const libc::sockaddr,
                length,
            )
        };
        assert_eq!(
            bound,
            0,
            "bind {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        );
        // `SOCK_SEQPACKET` refuses a connect until the socket is listening.
        // SAFETY: the socket is bound and live.
        assert_eq!(
            unsafe { libc::listen(socket.as_raw_fd(), 8) },
            0,
            "listen: {}",
            std::io::Error::last_os_error()
        );
        socket
    }

    /// The server side of the client's connection, which is where a
    /// `SOCK_SEQPACKET` listener's datagrams are read from — the listening
    /// socket itself cannot receive.
    fn accept(listener: &UnixDatagram) -> UnixDatagram {
        // SAFETY: the listener is live; a null address asks for no peer name.
        let fd = unsafe {
            libc::accept4(
                listener.as_raw_fd(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            )
        };
        assert!(fd >= 0, "accept: {}", std::io::Error::last_os_error());
        // SAFETY: `fd` is a fresh descriptor owned by this test.
        unsafe { UnixDatagram::from_raw_fd(fd) }
    }

    /// The next datagram, or `None` when the queue is empty.
    fn next_datagram(socket: &UnixDatagram) -> Option<Vec<u8>> {
        let mut buf = [0u8; 64];
        match socket.recv(&mut buf) {
            Ok(got) => Some(buf[..got].to_vec()),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => None,
            Err(error) => panic!("recv failed: {error}"),
        }
    }

    fn wayland(id: u32) -> LayerSurfaceKey {
        LayerSurfaceKey {
            kind: LayerSurfaceKind::Wayland,
            id,
        }
    }

    // ── Announcements ─────────────────────────────────────────────────────

    /// A client's announcement arrives as exactly one decodable datagram.
    #[test]
    fn an_announcement_reaches_the_registry() {
        let dir = TempDir::new("arrives");
        let path = dir.socket();
        let registry = bind(&path);
        let client = LayerIpcClient::connect(&path).expect("connects to the registry");
        let server = accept(&registry);

        let key = wayland(42);
        client
            .announce(&LayerMessage::Added(key))
            .expect("announces the surface");
        let bytes = next_datagram(&server).expect("one datagram arrived");
        assert_eq!(bytes.len(), LAYER_IPC_HEADER_LEN);
        assert_eq!(decode_layer_message(&bytes), Some(LayerMessage::Added(key)));

        // A removal is its own datagram, not an edit of the first.
        let x11 = LayerSurfaceKey {
            kind: LayerSurfaceKind::X11,
            id: 7,
        };
        client
            .announce(&LayerMessage::Removed(x11))
            .expect("announces the removal");
        let bytes = next_datagram(&server).expect("a second datagram arrived");
        assert_eq!(
            decode_layer_message(&bytes),
            Some(LayerMessage::Removed(x11))
        );

        assert_eq!(next_datagram(&server), None, "exactly two datagrams");
    }

    /// The encoder's picture is announced on the same connection as the
    /// surface, as its own datagram: a format message is 28 bytes, and the
    /// compositor can decode it from the bytes alone.
    #[test]
    fn a_format_announcement_reaches_the_registry() {
        let dir = TempDir::new("format");
        let path = dir.socket();
        let registry = bind(&path);
        let client = LayerIpcClient::connect(&path).expect("connects to the registry");
        let server = accept(&registry);

        let key = wayland(42);
        let format = nesprotocol::v4::layer_ipc::LayerFormat {
            codec_id: nesprotocol::v4::codec::CODEC_ID_H265,
            width: 1280,
            height: 720,
            fps: 30,
            bit_depth: 10,
            chroma: 1,
        };
        client
            .announce(&LayerMessage::Format(key, format))
            .expect("announces the encoder's picture");

        let bytes = next_datagram(&server).expect("one datagram arrived");
        assert_eq!(bytes.len(), 28, "header plus the format body");
        assert_eq!(
            decode_layer_message(&bytes),
            Some(LayerMessage::Format(key, format))
        );
        assert_eq!(next_datagram(&server), None, "exactly one datagram");
    }

    /// Nothing listening is an error the caller can log, not a panic and not a
    /// failed surface.
    #[test]
    fn a_missing_registry_is_an_error_not_a_panic() {
        let dir = TempDir::new("missing");
        let error = LayerIpcClient::connect(&dir.socket())
            .expect_err("a socket that does not exist cannot be connected");
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    }

    /// A key whose id names no surface is never put on the wire: the decoder
    /// refuses it, so sending it would only be a datagram both ends drop.
    #[test]
    fn a_key_naming_no_surface_is_not_announced() {
        let dir = TempDir::new("zero-id");
        let path = dir.socket();
        let registry = bind(&path);
        let client = LayerIpcClient::connect(&path).expect("connects");
        let server = accept(&registry);

        let error = client
            .announce(&LayerMessage::Added(wayland(0)))
            .expect_err("id 0 names no surface");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(
            next_datagram(&server),
            None,
            "nothing was sent for a key the wire refuses"
        );
    }

    /// The uid gate: a surface name is only sent to a registry this process's
    /// own user owns. `/tmp` is the fallback path, and without this another
    /// user could bind it first and be told about every window that opens.
    #[test]
    fn a_registry_of_another_user_is_refused() {
        // SAFETY: `geteuid` has no preconditions.
        let ours = libc::ucred {
            pid: 1,
            uid: unsafe { libc::geteuid() },
            gid: 0,
        };
        let foreign = libc::ucred {
            uid: ours.uid.wrapping_add(1),
            ..ours
        };
        assert!(same_user(&ours), "this process's own user is trusted");
        assert!(!same_user(&foreign), "another user's socket is refused");
    }

    /// The gate is checked on the socket that was actually connected, and the
    /// same-uid registry the loopback uses passes it.
    #[test]
    fn a_connected_registry_reports_this_user() {
        let dir = TempDir::new("peer-cred");
        let path = dir.socket();
        let _registry = bind(&path);
        let client = LayerIpcClient::connect(&path).expect("connects");
        let credentials =
            peer_credentials(&client.socket).expect("SO_PEERCRED on a connected socket");
        assert_eq!(credentials.uid, unsafe { libc::geteuid() });
        assert_eq!(
            u32::try_from(credentials.pid).expect("a pid fits u32"),
            std::process::id()
        );
    }
}
