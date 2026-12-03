//! The compositor's end of the layer registry socket.
//!
//! nescapture announces every native surface it can name — a `wl_surface` by
//! its protocol id, an X11 window by its xid — over a `SOCK_SEQPACKET` socket
//! nescope binds. Which process announced it is not in the message: it is the
//! peer's pid, which the kernel attaches to every datagram on a socket with
//! `SO_PASSCRED` set. A message that arrives without credentials is dropped
//! rather than trusted, because a pid in a payload is a value the sender
//! chooses.
//!
//! # Why a socket of its own
//!
//! The window IPC runs the other way: nescope dials the hub because the hub is
//! the listener. Here the compositor is the listener and every capture layer in
//! every game process dials in, so the direction is reversed and the two wires
//! stay separate. A layer also has no session or catalog identity to put in a
//! message: its only name for a surface is the native id, and the only
//! attribution the compositor can trust is the credential the kernel stamped on
//! the datagram that carried it.
//!
//! # Connections
//!
//! `SOCK_SEQPACKET` is connection-oriented: a bound socket hears nothing until
//! it has been listened on, and its datagrams arrive on the connections it
//! accepts. So this server listens, accepts every pending connection and keeps
//! it — a client announces a surface, and the removal of that surface minutes
//! later, on the one connection. Each accepted connection has `SO_PASSCRED`
//! set (inherited from the listener and set again, so the guarantee does not
//! depend on inheritance), and every datagram on it arrives with its sender's
//! credentials.
//!
//! The listener and every connection are registered with one `epoll` set, and
//! [`LayerIpcServer`] *is* that set as a file descriptor. An event loop can
//! therefore watch one fd — [`AsFd`] — and be woken for a new client and for a
//! new message on any existing one alike. A level-triggered set nobody waits on
//! reports readable forever, so [`LayerIpcServer::recv`] drains it on every
//! call.
//!
//! # Lifetime
//!
//! A registry that cannot be bound is not fatal. nescope logs one warning and
//! runs without layer attribution, exactly as it runs without a hub. The
//! socket is removed when the server is dropped, and a socket file left by a
//! crash is replaced on the next bind — but only if nothing is listening on it,
//! so a second nescope cannot steal the first one's registry.
//!
//! One datagram is at most one message. A datagram that does not decode, a
//! datagram that outgrows the buffer, and a datagram with no credentials are
//! all dropped: the sender is another process's capture layer, and one bad
//! message must not cost the compositor every surface announced after it.
//!
//! # Connection lifetime
//!
//! [`LayerIpcServer::recv`] yields [`LayerIpcEvent::Message`] for a datagram and
//! [`LayerIpcEvent::PeerGone`] once for every accepted connection that closes —
//! including one that never sent anything. The pid is captured at accept time
//! from `SO_PEERCRED`, so a client that exits before its window opens is still
//! named, and the keys it will never retract can be dropped. Without that a
//! crashed capture layer would leave its pending announcements waiting for a
//! window that is never going to open.

use std::cell::{Cell, RefCell};
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};

use nesprotocol::v4::layer_ipc::{
    LAYER_FORMAT_LEN, LayerMessage, decode_layer_message, default_socket_path,
};

/// The most client connections this registry keeps at once.
///
/// A connection is one announcing process and it is dropped as soon as its peer
/// hangs up, so sixty-four is far past the number of capture layers a session
/// runs. The bound exists because accepting is unbounded work a local process
/// could demand; past it, further clients wait in the listen backlog rather
/// than being accepted and leaked.
const MAX_CONNECTIONS: usize = 64;

/// How many connections may wait to be accepted before the kernel refuses new
/// ones. The same bound as [`MAX_CONNECTIONS`]: past it a capture layer's
/// connect fails, it logs once, and the compositor runs without that window's
/// layer source.
const BACKLOG: libc::c_int = MAX_CONNECTIONS as libc::c_int;

/// Space for the control data one datagram carries, in `u64` words.
///
/// `SO_PASSCRED` attaches one `struct ucred` to every datagram: a twelve-byte
/// payload whose `cmsghdr` and padding take 28 bytes. Eight words is 64 bytes —
/// room to spare, aligned for the kernel, and on the stack so a received
/// message allocates nothing. A datagram whose control data did not fit is
/// caught by `MSG_CTRUNC` and dropped, never trusted with half a credential.
const CONTROL_WORDS: usize = 8;

/// The most messages one wake of an event loop drains before returning.
///
/// [`LayerIpcServer::recv`] returns one message per call, so a draining loop
/// needs a bound: a client that floods the registry must not hold the
/// compositor inside one callback. What is left stays level-triggered and wakes
/// the loop again straight away.
pub const MESSAGES_PER_WAKE: usize = 64;

/// One thing the registry produced.
///
/// A reader that attributes keys needs both events: a message names a surface,
/// and a peer going away names every surface it will never retract. The second
/// is what keeps a process that exits before its window opens from leaving
/// pending keys behind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayerIpcEvent {
    /// A datagram and the pid of the process that sent it, from
    /// `SCM_CREDENTIALS` — never from the payload.
    Message {
        /// The announcing process.
        pid: u32,
        /// What it announced.
        message: LayerMessage,
    },
    /// A client's connection ended, including one that never sent a datagram.
    ///
    /// Exactly one per accepted connection that closes, so a reader can drop
    /// every key attributed to that pid.
    PeerGone {
        /// The process that was on the other end, from `SO_PEERCRED` at accept
        /// time (or the credential of its last datagram, if the kernel would
        /// not say then).
        pid: u32,
    },
}

/// One accepted client: its socket, and the pid on the other end.
///
/// The pid is captured at accept time with `SO_PEERCRED` so a client that
/// connects and closes without ever announcing still produces an attributable
/// [`LayerIpcEvent::PeerGone`].
#[derive(Debug)]
struct Connection {
    socket: UnixDatagram,
    /// The peer's pid. `None` only when the kernel refuses to name one, which
    /// is also a connection whose datagrams would carry no usable credential.
    pid: Option<u32>,
}

/// The registry, as one listening socket and the connections it accepted.
///
/// One socket for every client: the pid of a message's sender is its
/// credential, so there is nothing to track per connection beyond the socket
/// itself and the peer it names.
#[derive(Debug)]
pub struct LayerIpcServer {
    listener: UnixDatagram,
    /// One level-triggered `epoll` set over the listener and every connection,
    /// exposed as the fd an event loop watches.
    poller: OwnedFd,
    /// The accepted connections, in the order they arrived.
    ///
    /// Interior mutability so [`LayerIpcServer::recv`] is a `&self` call: an
    /// event loop hands its source out as a shared reference, and accepting a
    /// connection is bookkeeping the reader owns. There is one reader — the
    /// event loop — so the borrow is never contended.
    connections: RefCell<Vec<Connection>>,
    /// Where the next [`LayerIpcServer::recv`] starts, so one chatty client
    /// cannot starve the others.
    next: Cell<usize>,
    /// How many datagrams arrived from another user and were refused. Counted
    /// because the socket is `0600`: any non-zero value means the path was
    /// replaced or the mode was loosened, which is worth seeing in a log.
    foreign: Cell<u64>,
    path: PathBuf,
    /// The `(device, inode)` pair of the socket file this server created, so
    /// `Drop` removes that file and not whatever a later nescope bound.
    identity: (u64, u64),
}

impl LayerIpcServer {
    /// The registry path nescope binds unless it was told otherwise.
    ///
    /// The same function the capture layer dials, so the two cannot disagree.
    pub fn default_path() -> PathBuf {
        default_socket_path()
    }

    /// Bind and listen on the registry at `path`, with mode `0600` and
    /// `SO_PASSCRED`.
    ///
    /// A socket file at `path` that nothing is listening on is removed and
    /// replaced; a socket someone is listening on is reported as
    /// [`io::ErrorKind::AddrInUse`] rather than unlinked.
    ///
    /// # Errors
    ///
    /// [`io::ErrorKind::InvalidInput`] for a path that cannot be a unix socket
    /// path, and whatever the socket calls report — including
    /// [`io::ErrorKind::AddrInUse`] for a live registry at this path.
    pub fn bind(path: &Path) -> io::Result<Self> {
        // The temporary name is longer than `path`, so a path that fits the
        // socket address is a path whose temporary name might not; validating
        // the longer one also validates the shorter.
        let temporary = temporary_path(path)?;
        let (temporary_address, temporary_length) = socket_address(&temporary)?;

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
        let listener = unsafe { UnixDatagram::from_raw_fd(fd) };

        let identity = match bind_private(
            &listener,
            &temporary_address,
            temporary_length,
            &temporary,
            path,
        ) {
            Ok(identity) => identity,
            Err(error) => {
                let _ = std::fs::remove_file(&temporary);
                return Err(error);
            }
        };

        // No datagram arrives on a `SOCK_SEQPACKET` socket that has not been
        // listened on: a client's connect is refused outright. This is the one
        // `listen` call; every later connection is accepted from the queue.
        // SAFETY: the listener is bound and live.
        if unsafe { libc::listen(listener.as_raw_fd(), BACKLOG) } != 0 {
            let error = io::Error::last_os_error();
            let _ = std::fs::remove_file(path);
            return Err(error);
        }

        let poller = match new_poller(&listener) {
            Ok(poller) => poller,
            Err(error) => {
                // The path is ours at this point, so leaving a socket file
                // behind that nothing will ever accept on would only defeat
                // the next bind.
                let _ = std::fs::remove_file(path);
                return Err(error);
            }
        };

        if let Err(error) = set_passcred(&listener) {
            let _ = std::fs::remove_file(path);
            return Err(error);
        }
        Ok(Self {
            listener,
            poller,
            connections: RefCell::new(Vec::new()),
            next: Cell::new(0),
            foreign: Cell::new(0),
            path: path.to_path_buf(),
            identity,
        })
    }

    /// How many client connections are open. For diagnostics and the test.
    #[cfg(test)]
    pub fn connection_count(&self) -> usize {
        self.connections.borrow().len()
    }

    /// Read one event: a message with its sender's pid, or a peer that left.
    ///
    /// `None` means nothing was read: no connection had a message, or a
    /// datagram was dropped as untrustworthy (no credentials, truncated, or not
    /// a message). None of those is an error, so none of them stops the
    /// caller's loop; a `Some` always names a pid the kernel provided.
    ///
    /// A connection that closes produces exactly one
    /// [`LayerIpcEvent::PeerGone`], and so does a connection that fails: a
    /// reader that keys state by pid needs to hear both. A connection whose
    /// peer pid was never available produces none, because there is nothing to
    /// attribute it to.
    ///
    /// `buf` must hold at least [`LAYER_FORMAT_LEN`] bytes: the widest message
    /// is a `Format`, and a buffer that fits only the header would drop it. The
    /// socket is
    /// non-blocking, so a caller polls [`AsFd`] and drains until this returns
    /// `None`.
    ///
    /// # Errors
    ///
    /// [`io::ErrorKind::InvalidInput`] for a buffer shorter than one message,
    /// and whatever the socket reports for a failure that is not an empty
    /// queue. A failed connection is dropped and logged, not returned: one
    /// client's socket must not stop the registry — but it does produce a
    /// `PeerGone` if the peer is known.
    pub fn recv(&self, buf: &mut [u8]) -> io::Result<Option<LayerIpcEvent>> {
        if buf.len() < LAYER_FORMAT_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "layer registry receive buffer is {} bytes; a message is at most {LAYER_FORMAT_LEN}",
                    buf.len()
                ),
            ));
        }
        // Drain the readiness list before reading. A level-triggered `epoll` set
        // that is only ever polled and never waited on keeps its reported fds
        // queued, so the fd handed to the event loop would stay readable
        // forever and the loop would spin.
        drain_readiness(&self.poller);
        self.accept_pending();

        // One datagram from every connection at most, so a client that floods
        // the socket cannot hold the loop here.
        let mut connections = self.connections.borrow_mut();
        let mut to_examine = connections.len();
        while to_examine > 0 && !connections.is_empty() {
            let index = self.next.get() % connections.len();
            to_examine -= 1;
            match read_connection(&connections[index].socket, buf) {
                Ok(Read::Message(pid, message)) => {
                    // The datagram's credential and the accept-time peer
                    // credential name the same process; keeping the one the
                    // message proved means a `PeerGone` is still attributable
                    // if `SO_PEERCRED` refused at accept.
                    connections[index].pid = Some(pid);
                    self.next.set(index);
                    return Ok(Some(LayerIpcEvent::Message { pid, message }));
                }
                Ok(Read::Nothing) => self.next.set(index + 1),
                Ok(Read::Foreign(credentials)) => {
                    let refused = self.foreign.get() + 1;
                    self.foreign.set(refused);
                    tracing::debug!(
                        "layer registry — refused a datagram from uid {} (pid {}); {refused} refused so far",
                        credentials.uid,
                        credentials.pid
                    );
                    self.next.set(index + 1);
                }
                Ok(Read::Closed) => {
                    let connection = connections.swap_remove(index);
                    self.next.set(index);
                    if let Some(pid) = connection.pid {
                        tracing::debug!(pid, "layer registry — a client disconnected");
                        return Ok(Some(LayerIpcEvent::PeerGone { pid }));
                    }
                }
                Err(error) => {
                    let connection = connections.swap_remove(index);
                    self.next.set(index);
                    tracing::debug!(
                        "layer registry — a connection failed and was dropped: {error}"
                    );
                    if let Some(pid) = connection.pid {
                        return Ok(Some(LayerIpcEvent::PeerGone { pid }));
                    }
                }
            }
        }
        Ok(None)
    }

    /// Accept every client waiting to connect, refusing any past
    /// [`MAX_CONNECTIONS`].
    ///
    /// Refusing means accepting and closing at once, not leaving the client
    /// queued. The listener is watched level-triggered: a client left waiting
    /// in the backlog keeps the watched fd readable with nothing to read, which
    /// is a compositor spinning at 100% CPU for as long as that client waits.
    /// Closing the connection also tells the client, whose capture layer logs
    /// once and stops.
    ///
    /// A failure here is logged and the queue left alone: the client's connect
    /// failed, its capture layer logs once, and the compositor keeps running.
    fn accept_pending(&self) {
        let mut connections = self.connections.borrow_mut();
        // One listen backlog's worth of connections can be waiting, so this
        // terminates even if every one of them is refused.
        for _ in 0..=BACKLOG as usize {
            match accept(&self.listener) {
                Ok(connection) if connections.len() >= MAX_CONNECTIONS => {
                    tracing::debug!(
                        "layer registry — {MAX_CONNECTIONS} clients are connected; refusing another"
                    );
                    drop(connection);
                }
                Ok(connection) => {
                    // `O_NONBLOCK` is not inherited by an accepted socket, so
                    // `accept4` sets it; `SO_PASSCRED` is inherited, but asking
                    // for it here keeps the guarantee on the connection it
                    // applies to. A connection whose credentials cannot be
                    // enabled would deliver datagrams this reader has to drop,
                    // so it is closed and its slot kept free rather than
                    // half-working.
                    if let Err(error) = set_passcred(&connection) {
                        tracing::debug!(
                            "layer registry — a connection without credentials was dropped: {error}"
                        );
                        continue;
                    }
                    if let Err(error) = poll_readable(&self.poller, &connection) {
                        tracing::debug!("layer registry — a connection is not watched: {error}");
                        continue;
                    }
                    let pid = peer_pid(&connection);
                    tracing::debug!(?pid, "layer registry — a client connected");
                    connections.push(Connection {
                        socket: connection,
                        pid,
                    });
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    tracing::debug!("layer registry — accept failed: {error}");
                    break;
                }
            }
        }
    }
}

impl AsFd for LayerIpcServer {
    /// The `epoll` set, which is readable when a client is waiting to connect
    /// or has a datagram queued.
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.poller.as_fd()
    }
}

impl Drop for LayerIpcServer {
    /// Remove the socket file, so the next nescope starts from a clean path.
    ///
    /// Only the file this server created: a crash of this one followed by a new
    /// nescope can leave the path naming a socket that is not ours, and
    /// unlinking that would cut off its clients.
    ///
    /// A crash skips this, which is why [`LayerIpcServer::bind`] knows how to
    /// tell a stale file from a live one.
    fn drop(&mut self) {
        if file_identity(&self.path).is_ok_and(|identity| identity == self.identity) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// The pid of the process on the other end of an accepted connection.
///
/// `SO_PEERCRED` is the kernel's answer at accept time, so it names a client
/// that has not sent anything yet — which is what makes a [`LayerIpcEvent::PeerGone`]
/// for a silent client attributable. A peer whose uid is not ours is not named:
/// it could never have announced a surface this compositor trusts, so there is
/// nothing of its to forget.
fn peer_pid(socket: &UnixDatagram) -> Option<u32> {
    let mut credentials: libc::ucred = unsafe { std::mem::zeroed() };
    let mut length = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `credentials` is a live `ucred` and `length` its exact size;
    // `getsockopt` writes at most that many bytes into it.
    let asked = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut credentials as *mut libc::ucred).cast(),
            &mut length,
        )
    };
    if asked != 0 || length as usize != size_of::<libc::ucred>() || !same_user(&credentials) {
        return None;
    }
    u32::try_from(credentials.pid).ok().filter(|pid| *pid != 0)
}

/// What one read from one connection produced.
enum Read {
    /// A message and the pid of the process that sent it.
    Message(u32, LayerMessage),
    /// A well-formed datagram from another user: not trusted, connection kept.
    Foreign(libc::ucred),
    /// Nothing to read now: an empty queue, or a datagram that was dropped.
    Nothing,
    /// The peer hung up; the connection is finished.
    Closed,
}

/// Read one datagram from one connection.
fn read_connection(socket: &UnixDatagram, buf: &mut [u8]) -> io::Result<Read> {
    // `u64` words, so the kernel writes `cmsghdr`s into an aligned buffer.
    let mut control = [0u64; CONTROL_WORDS];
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
        msg_controllen: CONTROL_WORDS * size_of::<u64>(),
        msg_flags: 0,
    };
    // SAFETY: `mhdr` names `buf` and `control`, both live across the call, and
    // every length is exactly its buffer's length.
    let received = unsafe { libc::recvmsg(socket.as_raw_fd(), &mut mhdr, libc::MSG_CMSG_CLOEXEC) };
    if received < 0 {
        let error = io::Error::last_os_error();
        return match error.kind() {
            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted => Ok(Read::Nothing),
            _ => Err(error),
        };
    }
    if received == 0 {
        // A connected peer's zero-byte read is its end of file.
        return Ok(Read::Closed);
    }

    // Credentials first: without them the datagram names no sender, and a
    // reader that took the id anyway would attribute the surface to whoever
    // the payload claimed to be.
    let Some(credentials) = credentials(&mhdr) else {
        tracing::debug!("layer registry — a message with no credentials was dropped");
        return Ok(Read::Nothing);
    };
    if !same_user(&credentials) {
        // The kernel names the sending user and cannot be lied to about it. A
        // surface name from another user is not this compositor's to act on.
        return Ok(Read::Foreign(credentials));
    }
    // pid 0 names no process; a datagram claiming it is dropped.
    let Some(pid) = u32::try_from(credentials.pid).ok().filter(|pid| *pid != 0) else {
        tracing::debug!("layer registry — a message from pid 0 was dropped");
        return Ok(Read::Nothing);
    };
    if mhdr.msg_flags & libc::MSG_CTRUNC != 0 {
        // The credentials did not fit, so what arrived is not a message this
        // server can attribute.
        tracing::debug!("layer registry — a message with truncated control data was dropped");
        return Ok(Read::Nothing);
    }
    if mhdr.msg_flags & libc::MSG_TRUNC != 0 || received as usize > buf.len() {
        tracing::debug!(
            "layer registry — a message longer than {LAYER_FORMAT_LEN} bytes was dropped"
        );
        return Ok(Read::Nothing);
    }
    match decode_layer_message(&buf[..received as usize]) {
        Some(message) => Ok(Read::Message(pid, message)),
        None => {
            tracing::debug!(
                "layer registry — an unrecognized {received}-byte datagram was dropped"
            );
            Ok(Read::Nothing)
        }
    }
}

// ── Socket setup ──────────────────────────────────────────────────────────────

/// Bind `socket` at a private temporary name, tighten it to `0600`, and rename
/// it to `path` — replacing a stale socket file but never a live one.
///
/// The kernel takes a socket file's mode from the process umask and there is no
/// descriptor to `chmod(2)` before the file exists. Lowering the umask around
/// the bind would be process-global: nescope's other threads create files too,
/// and a test harness creates them in parallel, so that window would make *their*
/// files private as well. Binding at a name only this process will use,
/// tightening that file, and renaming the socket into place leaves no moment at
/// which another user can reach the registry and touches no global state.
fn bind_private(
    socket: &UnixDatagram,
    address: &libc::sockaddr_un,
    length: libc::socklen_t,
    temporary: &Path,
    path: &Path,
) -> io::Result<(u64, u64)> {
    match raw_bind(socket, address, length) {
        Ok(()) => {}
        // A temporary file left by a dead process with this pid is ours to
        // replace; the name carries the pid, so nothing else can be using it.
        Err(error) if error.kind() == io::ErrorKind::AddrInUse => {
            std::fs::remove_file(temporary)?;
            raw_bind(socket, address, length)?;
        }
        Err(error) => return Err(error),
    }

    std::fs::set_permissions(temporary, std::fs::Permissions::from_mode(0o600))?;
    let identity = file_identity(temporary)?;

    // A live registry at this path is not ours to replace: unlinking it would
    // silently cut off every capture layer in the session. Probed again here,
    // after the bind, so the gap between the check and the rename is as small
    // as this end can make it.
    if path.exists() && listening(path) {
        return Err(io::Error::from_raw_os_error(libc::EADDRINUSE));
    }
    // `rename` is atomic and replaces a stale socket file, so the path is never
    // absent between the two.
    std::fs::rename(temporary, path)?;

    // The rename is atomic, but the path can still have been replaced by
    // something else between the check and now. Only a path that still names
    // the socket this process bound is ours to keep and later to remove.
    if file_identity(path)? != identity {
        return Err(io::Error::other(format!(
            "layer registry path {} was replaced while it was being bound",
            path.display()
        )));
    }
    Ok(identity)
}

/// The `(device, inode)` pair a path names, which is what makes two paths the
/// same file.
fn file_identity(path: &Path) -> io::Result<(u64, u64)> {
    let metadata = std::fs::metadata(path)?;
    Ok((metadata.dev(), metadata.ino()))
}

/// The private name a socket is bound at before it is renamed into place.
fn temporary_path(path: &Path) -> io::Result<PathBuf> {
    let Some(name) = path.file_name() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("layer registry path {path:?} names no file"),
        ));
    };
    let mut temporary = std::ffi::OsString::from(".");
    temporary.push(name);
    temporary.push(format!(".{}.tmp", std::process::id()));
    Ok(path.with_file_name(temporary))
}

/// `bind(2)` of `socket` at the address in `address`.
fn raw_bind(
    socket: &UnixDatagram,
    address: &libc::sockaddr_un,
    length: libc::socklen_t,
) -> io::Result<()> {
    // SAFETY: `address` is initialised for `length` bytes and the socket is a
    // live AF_UNIX descriptor.
    let bound = unsafe {
        libc::bind(
            socket.as_raw_fd(),
            address as *const libc::sockaddr_un as *const libc::sockaddr,
            length,
        )
    };
    if bound != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Whether something is accepting connections at `path`.
///
/// A refused connection is the only answer that says "stale". Every other
/// answer — a successful connect, or an error this cannot interpret — leaves
/// the file alone, because unlinking a live registry would silently cut off
/// every capture layer in the session.
fn listening(path: &Path) -> bool {
    let Ok((address, length)) = socket_address(path) else {
        return true;
    };
    // SAFETY: a plain socket(2) call. Non-blocking so a probe against a live
    // registry whose backlog is full answers `EAGAIN` — "in use", the safe
    // reading — instead of waiting there.
    let fd = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            0,
        )
    };
    if fd < 0 {
        return true;
    }
    // SAFETY: `fd` is a fresh descriptor owned by this function.
    let probe = unsafe { UnixDatagram::from_raw_fd(fd) };
    // SAFETY: the address is initialised for `length` bytes and `fd` is a live
    // AF_UNIX descriptor. The probe sends nothing and closes with `probe`.
    let connected = unsafe {
        libc::connect(
            probe.as_raw_fd(),
            &address as *const libc::sockaddr_un as *const libc::sockaddr,
            length,
        )
    };
    match connected {
        0 => true,
        _ => io::Error::last_os_error().kind() != io::ErrorKind::ConnectionRefused,
    }
}

/// Accept one waiting connection, non-blocking and close-on-exec.
///
/// `accept4` rather than `accept`: the accepted descriptor must not leak into a
/// child the compositor spawns, and it must not block the event loop it is read
/// from. Neither is inherited from the listener.
fn accept(listener: &UnixDatagram) -> io::Result<UnixDatagram> {
    // SAFETY: the listener is live; a null address asks for no peer name, and
    // `accept4` returns a fresh descriptor this function owns.
    let fd = unsafe {
        libc::accept4(
            listener.as_raw_fd(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a fresh descriptor owned by this function.
    Ok(unsafe { UnixDatagram::from_raw_fd(fd) })
}

/// An `epoll` set watching `listener` for incoming connections.
fn new_poller(listener: &UnixDatagram) -> io::Result<OwnedFd> {
    // SAFETY: a plain epoll_create1(2) call.
    let fd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a fresh descriptor owned by this function.
    let poller = unsafe { OwnedFd::from_raw_fd(fd) };
    poll_readable(&poller, listener)?;
    Ok(poller)
}

/// Ask the set to report `socket` readable. Level-triggered: the fd is reported
/// for as long as it has something to read, which is what an event loop wants.
fn poll_readable(poller: &OwnedFd, socket: &UnixDatagram) -> io::Result<()> {
    let mut event = libc::epoll_event {
        events: libc::EPOLLIN as u32,
        u64: 0,
    };
    // SAFETY: `poller` is an epoll fd, `socket` a live unix socket, and `event`
    // is a live local for the call.
    let added = unsafe {
        libc::epoll_ctl(
            poller.as_raw_fd(),
            libc::EPOLL_CTL_ADD,
            socket.as_raw_fd(),
            &mut event,
        )
    };
    if added != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Empty the set's readiness list.
///
/// Nothing here needs the events: [`LayerIpcServer::recv`] reads every
/// connection. Waiting with a zero timeout is what makes the set's own fd drop
/// back to not-readable once the fds behind it are drained, so the event loop
/// that watches it is woken again only by something new.
fn drain_readiness(poller: &OwnedFd) {
    let mut events = [libc::epoll_event { events: 0, u64: 0 }; MAX_CONNECTIONS + 1];
    // SAFETY: `events` is a live array and its length is passed as the maximum.
    unsafe {
        libc::epoll_wait(
            poller.as_raw_fd(),
            events.as_mut_ptr(),
            events.len() as libc::c_int,
            0,
        );
    }
}

/// Ask the kernel to stamp every received datagram with its sender's
/// credentials.
///
/// Without this the server has no pid it can trust, and a registry that
/// attributed surfaces by a pid in the payload would be one forged datagram
/// away from misattributing a window.
fn set_passcred(socket: &UnixDatagram) -> io::Result<()> {
    let enable: libc::c_int = 1;
    // SAFETY: the option is an `int` and the pointer names a live local for the
    // length given.
    let set = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PASSCRED,
            &enable as *const libc::c_int as *const libc::c_void,
            size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if set != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

// ── Ancillary data ───────────────────────────────────────────────────────────

/// The pid from the datagram's `SCM_CREDENTIALS`, if the kernel delivered one.
///
/// The walk reads the control buffer the kernel filled with
/// `CMSG_FIRSTHDR`/`CMSG_NXTHDR` and stops at its bound. A record shorter than
/// a `struct ucred` is not read: a short credential is not a credential, and
/// the pid in a truncated one is not the sender's.
fn credentials(mhdr: &libc::msghdr) -> Option<libc::ucred> {
    let needed = unsafe { libc::CMSG_LEN(size_of::<libc::ucred>() as libc::c_uint) } as usize;
    // SAFETY: the walk reads only headers the kernel wrote inside
    // `msg_control`/`msg_controllen`; `CMSG_NXTHDR` stops at that bound.
    let mut header = unsafe { libc::CMSG_FIRSTHDR(mhdr) };
    while !header.is_null() {
        // SAFETY: `header` points inside the kernel-filled control buffer.
        let cmsg = unsafe { &*header };
        if cmsg.cmsg_level == libc::SOL_SOCKET
            && cmsg.cmsg_type == libc::SCM_CREDENTIALS
            && cmsg.cmsg_len >= needed
        {
            // SAFETY: a kernel-written `SCM_CREDENTIALS` holds one `struct
            // ucred` at `CMSG_DATA`, inside the same control buffer. It is read
            // unaligned because the control buffer is `u64`-aligned and the
            // kernel does not promise more than that for the record.
            return Some(unsafe {
                std::ptr::read_unaligned(libc::CMSG_DATA(header).cast::<libc::ucred>())
            });
        }
        // SAFETY: the same walk; null once the next header would not fit.
        header = unsafe { libc::CMSG_NXTHDR(mhdr, header) };
    }
    None
}

/// Whether a datagram's credential names this process's own user.
///
/// The credential is the kernel's, so it cannot be forged by the sender; the
/// only question left is whether the sender is another user, whose surface
/// names this compositor must not act on. The socket is `0600`, so a foreign
/// uid should never reach here — this is the check that makes that a fact the
/// code relies on rather than a property of the filesystem it hopes for.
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
        LayerFormat, LayerMessage, LayerSurfaceKey, LayerSurfaceKind, encode_layer_message,
    };
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixDatagram;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // ── Fixtures ──────────────────────────────────────────────────────────

    /// A directory of this test's own, under the scratch space, removed when
    /// the test drops it. Sockets are created in it so no test can see
    /// another's, and cargo's parallel threads cannot race on one path.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            static COUNT: AtomicUsize = AtomicUsize::new(0);
            let unique = COUNT.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "nestri-layer-{}-{name}-{unique}",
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

    /// A `SOCK_SEQPACKET` client, as nescapture's own client makes one. The
    /// test dials the server with the socket type the wire names rather than
    /// importing the client, so the two ends are tested independently.
    fn connect(path: &Path) -> UnixDatagram {
        let fd =
            unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0) };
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
        let connected = unsafe {
            libc::connect(
                socket.as_raw_fd(),
                &address as *const libc::sockaddr_un as *const libc::sockaddr,
                length,
            )
        };
        assert_eq!(
            connected,
            0,
            "connect to {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        );
        socket
    }

    fn wayland(id: u32) -> LayerSurfaceKey {
        LayerSurfaceKey {
            kind: LayerSurfaceKind::Wayland,
            id,
        }
    }

    /// Read one message, failing the test if the next event is not one.
    fn next_message(server: &LayerIpcServer, buf: &mut [u8]) -> (u32, LayerMessage) {
        match server
            .recv(buf)
            .expect("receives")
            .expect("an event is queued")
        {
            LayerIpcEvent::Message { pid, message } => (pid, message),
            other @ LayerIpcEvent::PeerGone { .. } => {
                panic!("expected a message, got {other:?}")
            }
        }
    }

    // ── The loopback ──────────────────────────────────────────────────────

    /// The named test: a real `SOCK_SEQPACKET` bind, a real connect, and the
    /// pid the kernel reports for the sender — never one the payload named.
    #[test]
    fn a_layer_socket_reports_the_sender_pid() {
        let dir = TempDir::new("sender-pid");
        let path = dir.socket();
        let server = LayerIpcServer::bind(&path).expect("binds a private registry");
        let client = connect(&path);

        let key = wayland(42);
        client
            .send(&encode_layer_message(&LayerMessage::Added(key)))
            .expect("announces the surface");

        let mut buf = [0u8; LAYER_FORMAT_LEN];
        let (pid, message) = next_message(&server, &mut buf);
        assert_eq!(
            pid,
            std::process::id(),
            "the pid is the peer's, from SCM_CREDENTIALS"
        );
        assert_eq!(message, LayerMessage::Added(key));

        // A removal on the same connection is its own datagram, and it carries
        // credentials of its own rather than inheriting the first one's.
        let x11 = LayerSurfaceKey {
            kind: LayerSurfaceKind::X11,
            id: 7,
        };
        client
            .send(&encode_layer_message(&LayerMessage::Removed(x11)))
            .expect("announces the removal");
        let (pid, message) = next_message(&server, &mut buf);
        assert_eq!(pid, std::process::id());
        assert_eq!(message, LayerMessage::Removed(x11));
    }

    /// The picture announcement is a registry event like any other: it arrives
    /// whole, with the sender's credentials, and decodes to the encoder's own
    /// format. A receive buffer that held only the header would silently drop
    /// it, so the registry's buffer is sized for this message.
    #[test]
    fn a_format_message_reaches_the_registry_whole() {
        let dir = TempDir::new("format");
        let path = dir.socket();
        let server = LayerIpcServer::bind(&path).expect("binds");
        let client = connect(&path);

        let key = wayland(42);
        let format = LayerFormat {
            codec_id: nesprotocol::v4::codec::CODEC_ID_H265,
            width: 1280,
            height: 720,
            fps: 30,
            bit_depth: 10,
            chroma: 1,
        };
        client
            .send(&encode_layer_message(&LayerMessage::Format(key, format)))
            .expect("announces the picture");

        let mut buf = [0u8; LAYER_FORMAT_LEN];
        let (pid, message) = next_message(&server, &mut buf);
        assert_eq!(pid, std::process::id());
        assert_eq!(message, LayerMessage::Format(key, format));
    }

    /// Two clients on one registry are told apart by their pids, not by order
    /// of arrival or by anything in the message.
    #[test]
    fn two_clients_are_told_apart_by_their_credentials() {
        let dir = TempDir::new("two-clients");
        let path = dir.socket();
        let server = LayerIpcServer::bind(&path).expect("binds");
        let first = connect(&path);
        let second = connect(&path);

        first
            .send(&encode_layer_message(&LayerMessage::Added(wayland(1))))
            .expect("announces");
        second
            .send(&encode_layer_message(&LayerMessage::Added(wayland(2))))
            .expect("announces");

        let mut buf = [0u8; LAYER_FORMAT_LEN];
        let mut seen = Vec::new();
        while let Some(event) = server.recv(&mut buf).expect("receives") {
            match event {
                LayerIpcEvent::Message { pid, message } => {
                    assert_eq!(pid, std::process::id());
                    seen.push(message);
                }
                LayerIpcEvent::PeerGone { .. } => panic!("neither client has closed"),
            }
        }
        seen.sort_by_key(|message| message.key().id);
        assert_eq!(
            seen,
            vec![
                LayerMessage::Added(wayland(1)),
                LayerMessage::Added(wayland(2))
            ],
            "both clients were heard"
        );
    }

    /// A client that hangs up is forgotten, and the next client still works:
    /// the registry keeps no slot for a process that is gone, and says which
    /// pid left so its pending keys can be reclaimed.
    #[test]
    fn a_client_that_hangs_up_is_forgotten() {
        let dir = TempDir::new("hangup");
        let path = dir.socket();
        let server = LayerIpcServer::bind(&path).expect("binds");
        let mut buf = [0u8; LAYER_FORMAT_LEN];

        {
            let client = connect(&path);
            client
                .send(&encode_layer_message(&LayerMessage::Added(wayland(1))))
                .expect("announces");
            next_message(&server, &mut buf);
            // `client` closes here, which gives the server a zero-byte read.
        }
        assert_eq!(
            server.recv(&mut buf).expect("reads the close"),
            Some(LayerIpcEvent::PeerGone {
                pid: std::process::id()
            }),
            "the connection's end names the process whose keys are now dead"
        );

        let second = connect(&path);
        second
            .send(&encode_layer_message(&LayerMessage::Added(wayland(2))))
            .expect("announces");
        assert_eq!(
            next_message(&server, &mut buf).1,
            LayerMessage::Added(wayland(2))
        );
        assert_eq!(
            server.connection_count(),
            1,
            "the hung-up connection was dropped, not kept"
        );
    }

    /// A client that connects and closes without announcing is still named, so
    /// the compositor can reclaim anything a previous connection from the same
    /// pid left pending.
    #[test]
    fn a_connection_that_never_sent_reports_its_pid() {
        let dir = TempDir::new("silent");
        let path = dir.socket();
        let server = LayerIpcServer::bind(&path).expect("binds");
        let mut buf = [0u8; LAYER_FORMAT_LEN];

        drop(connect(&path));
        assert_eq!(
            server.recv(&mut buf).expect("reads"),
            Some(LayerIpcEvent::PeerGone {
                pid: std::process::id()
            }),
            "SO_PEERCRED names a peer that never sent a datagram"
        );
        assert_eq!(server.connection_count(), 0);
        assert_eq!(server.recv(&mut buf).expect("reads"), None);
    }

    /// A message is followed by exactly one `PeerGone`, so a reader can consume
    /// the announcement and then drop the keys it created.
    #[test]
    fn a_peer_gone_follows_its_last_message() {
        let dir = TempDir::new("last-message");
        let path = dir.socket();
        let server = LayerIpcServer::bind(&path).expect("binds");
        let mut buf = [0u8; LAYER_FORMAT_LEN];

        {
            let client = connect(&path);
            client
                .send(&encode_layer_message(&LayerMessage::Added(wayland(3))))
                .expect("announces");
        }
        assert_eq!(
            next_message(&server, &mut buf).1,
            LayerMessage::Added(wayland(3))
        );
        assert_eq!(
            server.recv(&mut buf).expect("reads"),
            Some(LayerIpcEvent::PeerGone {
                pid: std::process::id()
            })
        );
        assert_eq!(
            server.recv(&mut buf).expect("reads"),
            None,
            "one PeerGone per connection, not one per read"
        );
    }

    /// The socket is the user's alone: nothing but this user may announce a
    /// surface, and the pid in the credential is only meaningful if the peer
    /// is one of the user's processes.
    #[test]
    fn the_registry_socket_is_private_to_the_user() {
        let dir = TempDir::new("mode");
        let path = dir.socket();
        let _server = LayerIpcServer::bind(&path).expect("binds");
        let mode = std::fs::metadata(&path)
            .expect("the socket exists")
            .permissions()
            .mode();
        assert_eq!(
            mode & 0o777,
            0o600,
            "mode {:o} is readable and writable by its owner only",
            mode & 0o777
        );
    }

    /// Nothing queued is not an error: the event loop polls, and a read that
    /// finds an empty queue returns to it.
    #[test]
    fn a_layer_socket_with_nothing_queued_reports_nothing() {
        let dir = TempDir::new("empty");
        let path = dir.socket();
        let server = LayerIpcServer::bind(&path).expect("binds");
        let mut buf = [0u8; LAYER_FORMAT_LEN];
        assert_eq!(
            server
                .recv(&mut buf)
                .expect("an empty queue is not an error"),
            None
        );
    }

    /// A datagram that is not exactly one message is dropped, and the client
    /// that sent it can still announce the next surface.
    #[test]
    fn a_malformed_datagram_is_dropped_not_an_error() {
        let dir = TempDir::new("malformed");
        let path = dir.socket();
        let server = LayerIpcServer::bind(&path).expect("binds");
        let client = connect(&path);
        let mut buf = [0u8; LAYER_FORMAT_LEN];

        client.send(&[1, 2, 3]).expect("a short datagram");
        assert_eq!(
            server.recv(&mut buf).expect("a bad datagram is dropped"),
            None
        );

        client
            .send(&encode_layer_message(&LayerMessage::Added(wayland(9))))
            .expect("announces");
        assert_eq!(
            next_message(&server, &mut buf).1,
            LayerMessage::Added(wayland(9))
        );
    }

    /// A socket file left behind by a crash is replaced; a socket someone is
    /// still listening on is not.
    #[test]
    fn a_stale_socket_file_is_replaced_but_a_live_one_is_not() {
        let dir = TempDir::new("stale");
        let path = dir.socket();

        let live = LayerIpcServer::bind(&path).expect("binds");
        let refused = LayerIpcServer::bind(&path).expect_err("a live socket is not stolen");
        assert_eq!(refused.kind(), std::io::ErrorKind::AddrInUse, "{refused}");
        drop(live);
        assert!(!path.exists(), "a clean shutdown removes its socket");

        // A crash leaves the socket file behind and nothing listening on it.
        drop(bind_without_listening(&path));
        assert!(path.exists(), "the file a crash leaves behind");
        let _replacement = LayerIpcServer::bind(&path).expect("replaces the stale file");
        assert!(path.exists(), "the replacement is bound at the same path");
    }

    /// A socket bound at `path` that is never listened on and then closed: the
    /// file a crashed compositor leaves behind, with nothing behind it.
    fn bind_without_listening(path: &Path) -> UnixDatagram {
        let fd =
            unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0) };
        assert!(
            fd >= 0,
            "a seqpacket socket: {}",
            std::io::Error::last_os_error()
        );
        // SAFETY: `fd` is a fresh descriptor owned by this test, and closing it
        // never unlinks the file the bind created.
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
        socket
    }

    /// A server removes the socket file it created and nothing else: after a
    /// crash, a new nescope may own the path, and unlinking that would cut off
    /// its clients.
    #[test]
    fn a_server_does_not_unlink_a_socket_it_did_not_create() {
        let dir = TempDir::new("identity");
        let path = dir.socket();
        let first = LayerIpcServer::bind(&path).expect("binds");
        // The path is taken over, as it would be after this server's crash.
        std::fs::remove_file(&path).expect("the path can be replaced");
        let second = LayerIpcServer::bind(&path).expect("the second registry binds");

        drop(first);
        assert!(
            path.exists(),
            "the first server removed a socket file it did not create"
        );
        drop(second);
        assert!(!path.exists(), "the owner removed its own socket");
    }

    /// The fd an event loop watches is readable once a client connects or a
    /// datagram is queued, and stops being readable once the server has dealt
    /// with it — a level-triggered source that stayed readable would spin the
    /// loop.
    #[test]
    fn the_watched_fd_reports_queued_messages() {
        let dir = TempDir::new("pollable");
        let path = dir.socket();
        let server = LayerIpcServer::bind(&path).expect("binds");
        let mut buf = [0u8; LAYER_FORMAT_LEN];

        assert!(
            !readable(&server),
            "nothing has connected and nothing has been sent"
        );

        let client = connect(&path);
        assert!(readable(&server), "a client waiting to connect is readable");
        // The first read accepts it; there is no message yet.
        assert_eq!(server.recv(&mut buf).expect("accepts"), None);
        assert!(
            !readable(&server),
            "the connection was accepted and no message was sent"
        );

        client
            .send(&encode_layer_message(&LayerMessage::Added(wayland(5))))
            .expect("announces");
        assert!(
            readable(&server),
            "a datagram on an accepted connection is readable"
        );

        next_message(&server, &mut buf);
        assert!(
            !readable(&server),
            "the message was read, so the fd is quiet again"
        );
    }

    /// Whether the server's own fd reports readable, as an event loop would
    /// ask it. One millisecond is enough: the answer is a state, not a wait.
    fn readable(server: &LayerIpcServer) -> bool {
        let mut pollfd = libc::pollfd {
            fd: server.as_fd().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one live `pollfd` with its own length.
        let ready = unsafe { libc::poll(&mut pollfd, 1, 1) };
        assert!(ready >= 0, "poll: {}", std::io::Error::last_os_error());
        pollfd.revents & libc::POLLIN != 0
    }

    /// A datagram with no `SCM_CREDENTIALS` record has no sender this server
    /// can name, so it is dropped rather than accepted with a guessed pid.
    #[test]
    fn a_message_without_credentials_is_not_trusted() {
        // SAFETY: a zeroed `msghdr` names no buffer at all; nothing reads
        // through it.
        let empty: libc::msghdr = unsafe { std::mem::zeroed() };
        assert_eq!(credentials(&empty), None);
    }

    /// The same refusal over a real socket: a receiver that never asked for
    /// credentials gets none, and a well-formed message on it is dropped.
    #[test]
    fn a_datagram_without_credentials_is_dropped() {
        let (sender, receiver) = seqpacket_pair();
        sender
            .send(&encode_layer_message(&LayerMessage::Added(wayland(1))))
            .expect("a well-formed message is sent");
        let mut buf = [0u8; LAYER_FORMAT_LEN];
        // `read_connection` is the real `recvmsg` path; the receiver never set
        // `SO_PASSCRED`, so the kernel stamped no `SCM_CREDENTIALS` on it.
        match read_connection(&receiver, &mut buf).expect("reads") {
            Read::Nothing => {}
            _ => panic!("a datagram with no credentials was accepted"),
        }
    }

    /// The uid gate: only this process's own user is trusted, whatever pid the
    /// datagram's credential names.
    #[test]
    fn a_datagram_from_another_user_is_refused() {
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
        assert!(same_user(&ours), "the compositor's own user is trusted");
        assert!(!same_user(&foreign), "another user is never trusted");
    }

    /// A full registry must not leave the listener readable. The event loop
    /// watches it level-triggered, so a waiting client that nobody deals with
    /// would spin the compositor at 100% CPU for as long as it waits.
    #[test]
    fn a_full_registry_does_not_spin_the_watched_fd() {
        let dir = TempDir::new("full");
        let path = dir.socket();
        let server = LayerIpcServer::bind(&path).expect("binds");
        let mut buf = [0u8; LAYER_FORMAT_LEN];

        // Fill the cap in batches: each `recv` accepts what is waiting, so the
        // listen backlog never has to hold the whole set at once.
        let mut clients = Vec::new();
        while clients.len() < MAX_CONNECTIONS {
            let batch = (MAX_CONNECTIONS - clients.len()).min(16);
            clients.extend((0..batch).map(|_| connect(&path)));
            assert_eq!(server.recv(&mut buf).expect("accepts"), None);
        }
        assert_eq!(
            server.connection_count(),
            MAX_CONNECTIONS,
            "the cap is full"
        );

        // One more client than the registry keeps, waiting in the backlog.
        clients.push(connect(&path));
        assert!(readable(&server), "a waiting client makes the fd readable");

        // Dealing with the queue refuses it and leaves the fd quiet: a refusal
        // that left the listener readable would be the spin.
        assert_eq!(server.recv(&mut buf).expect("refuses"), None);
        assert!(
            !readable(&server),
            "the refused client left the fd quiet, so the loop cannot spin"
        );
        assert_eq!(
            server.connection_count(),
            MAX_CONNECTIONS,
            "the refused client took no slot"
        );
    }

    /// A connected `SOCK_SEQPACKET` pair with no socket options set, so a
    /// receiver that has not asked for credentials receives none.
    fn seqpacket_pair() -> (UnixDatagram, UnixDatagram) {
        let mut fds = [-1 as libc::c_int; 2];
        // SAFETY: `fds` is a live two-element array for `socketpair(2)` to fill.
        let paired = unsafe {
            libc::socketpair(
                libc::AF_UNIX,
                libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
                0,
                fds.as_mut_ptr(),
            )
        };
        assert_eq!(
            paired,
            0,
            "a seqpacket pair: {}",
            std::io::Error::last_os_error()
        );
        // SAFETY: both descriptors are fresh and owned by this test.
        unsafe {
            (
                UnixDatagram::from_raw_fd(fds[0]),
                UnixDatagram::from_raw_fd(fds[1]),
            )
        }
    }
}
