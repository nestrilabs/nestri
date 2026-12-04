//! Plan 2B1 acceptance: two compositor windows, one catalog, one subscription.
//!
//! These tests do not fabricate a catalog. The live test runs the real
//! `nescope` binary as a compositor, lets it start real Wayland clients
//! (`vkcube` twice), and reads the catalog over the production
//! `SOCK_SEQPACKET` window IPC. The host end is the production
//! [`WindowIpcServer`] and [`window_ipc_loop`], served by the production
//! [`V4Server`] on a real iroh endpoint, and the client is the real
//! [`V4Client`] transport.
//!
//! Two seams are replaced, and only because they need hardware or a display
//! this test must not depend on:
//!
//! * [`FencedImporter`] waits on the frame's real sync fd with the production
//!   [`wait_for_fence`] and then records the frame instead of importing a
//!   Vulkan image;
//! * [`TestFactory`] encodes the frame's identity into a tiny payload instead
//!   of H.264, so the test can prove which window's buffer reached the client.
//!
//! Everything between those seams is production code: the compositor's socket,
//! the catalog mirror, the request set, the frame path, the acknowledgements,
//! the control stream and the media datagrams.
//!
//! The live test is ignored by default because it spawns a compositor and GPU
//! clients; run it with `-- --ignored`. Once selected it does not skip: a
//! missing `nescope`, `vkcube` or render node is a failure.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixDatagram;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use iroh::endpoint::{RelayMode, presets};
use nesclient::NestriTicket;
use nesclient::v4::{V4Client, V4Event as ClientEvent};
use nesprotocol::v4::codec::CODEC_ID_H264;
use nesprotocol::v4::control::{
    AUDIO_LAYOUT_STEREO, CaptureSources, ClientProfile, WindowInfo, WindowRole,
};
use nesprotocol::v4::ids::WindowId;
use nesprotocol::v4::window_ipc::{
    BufferFrame, BufferPlane, MAX_WINDOW_IPC, WindowIpc, recv_window_ipc, send_window_ipc,
};
use nessession::{CapturedFrame, EncodeError, EncodedFrame, EncoderFactory, FrameEncoder};
use pf_ash::vk;
use tokio::sync::mpsc;

use super::compositor_import::{DRM_FORMAT_MOD_LINEAR, ImportError, wait_for_fence};
use super::frame_store::{CompositorFrameStore, StoredFrame};
use super::host::{FrameImporter, V4Host, V4HostConfig, V4Server};
use super::hybrid_factory::SourceMap;
use super::window_ipc::{WindowIpcServer, window_ipc_loop_tapped};

/// How long a catalog burst may take to finish arriving.
const CATALOG_QUIET: Duration = Duration::from_millis(500);

/// The longest a catalog connection may stay open while it keeps talking.
const CATALOG_WAIT: Duration = Duration::from_secs(6);

/// One poll of the client transport.
const TICK: Duration = Duration::from_millis(20);

/// How long the selected window may take to deliver its frames.
const FRAME_WAIT: Duration = Duration::from_secs(10);

/// How many frames each window must deliver before the test believes it.
const FRAMES_PER_WINDOW: usize = 6;

/// The largest a compositor may take to create its Wayland socket.
const COMPOSITOR_START: Duration = Duration::from_secs(20);

/// How long the catalog may take to show two capturable windows.
const CATALOG_SETTLE: Duration = Duration::from_secs(30);

// ---------------------------------------------------------------------------
// The seams
// ---------------------------------------------------------------------------

/// One frame the test importer produced. The pixels are not needed: the only
/// question is whether the frame passed its fence and reached the store.
struct TestFrame {
    window: WindowId,
    seq: u32,
    width: u32,
    height: u32,
}

impl StoredFrame for TestFrame {
    fn window(&self) -> WindowId {
        self.window
    }

    fn seq(&self) -> u32 {
        self.seq
    }

    fn width(&self) -> u32 {
        self.width
    }

    fn height(&self) -> u32 {
        self.height
    }

    fn format(&self) -> vk::Format {
        vk::Format::B8G8R8A8_UNORM
    }
}

/// An importer that waits the frame's real sync fd and counts the frames that
/// got past it, instead of creating a Vulkan image.
struct FencedImporter {
    /// How long a fence may stay unsignalled before the frame is refused. The
    /// production importer uses [`FENCE_TIMEOUT`](super::compositor_import::FENCE_TIMEOUT);
    /// the fence test uses a longer bound so it can hold the pipe open and
    /// observe the wait, and the live test uses the production bound.
    timeout: Duration,
    /// Frames that reached the fence wait.
    waiting: Arc<AtomicU32>,
    /// Frames whose fence signalled and passed the test importer.
    fence_passed: Arc<AtomicU32>,
}

impl FencedImporter {
    fn new(timeout: Duration, waiting: Arc<AtomicU32>, fence_passed: Arc<AtomicU32>) -> Self {
        Self {
            timeout,
            waiting,
            fence_passed,
        }
    }
}

impl FrameImporter<TestFrame> for FencedImporter {
    fn import(&self, frame: &BufferFrame, fds: &[OwnedFd]) -> Result<Arc<TestFrame>, ImportError> {
        let planes = frame.planes.len();
        if planes == 0 {
            return Err(ImportError::NoPlanes);
        }
        let expected = planes + 1;
        if fds.len() < expected {
            return Err(ImportError::MissingSyncFd {
                planes,
                fds: fds.len(),
            });
        }
        if fds.len() > expected {
            return Err(ImportError::ExtraDescriptors {
                planes,
                fds: fds.len(),
            });
        }
        // The fence is the last descriptor; nothing is read from the planes
        // before it signals. This is the production ordering, not a test-only
        // one: `import_window_frame` calls the same function first.
        self.waiting.fetch_add(1, Ordering::SeqCst);
        wait_for_fence(&fds[planes], self.timeout)?;
        self.fence_passed.fetch_add(1, Ordering::SeqCst);
        Ok(Arc::new(TestFrame {
            window: frame.window,
            seq: frame.seq,
            width: frame.width,
            height: frame.height,
        }))
    }
}

/// A factory whose encoder writes the frame's identity instead of pixels.
///
/// The session still negotiates, assigns a stream, packetises and asks for a
/// keyframe exactly as it would for a real encoder. Only the bytes differ, and
/// they are what lets the client assert that the media it received belongs to
/// the window it subscribed to.
struct TestFactory;

struct TestEncoder {
    window: WindowId,
}

impl EncoderFactory for TestFactory {
    fn create(
        &mut self,
        _profile: &ClientProfile,
        window: WindowId,
    ) -> Result<Box<dyn FrameEncoder>, EncodeError> {
        Ok(Box::new(TestEncoder { window }))
    }
}

impl FrameEncoder for TestEncoder {
    fn encode(&mut self, frame: &CapturedFrame) -> Result<Vec<EncodedFrame>, EncodeError> {
        if frame.window != self.window {
            return Err(EncodeError::Refused {
                reason: format!(
                    "frame for window {} reached the encoder for window {}",
                    frame.window, self.window
                ),
            });
        }
        Ok(vec![EncodedFrame {
            data: vec![format!("window={} seq={}", frame.window, frame.seq).into_bytes()],
            keyframe: true,
        }])
    }

    fn set_bitrate_kbps(&mut self, _kbps: u32) -> Result<(), EncodeError> {
        Ok(())
    }
}

fn host_config() -> V4HostConfig {
    V4HostConfig {
        // Not used by a catalog host; the compositor's records are the
        // authority for every field. The codec is pinned.
        window: 1,
        width: 1280,
        height: 720,
        fps: 60,
        codec_id: CODEC_ID_H264,
    }
}

// ---------------------------------------------------------------------------
// A host on its own thread
// ---------------------------------------------------------------------------

/// The production host served on a dedicated thread and runtime.
///
/// [`V4Server`] holds a [`HostSession`](nessession::HostSession), whose encoder
/// factory is deliberately not `Send` because encoders may borrow thread-local
/// GPU state. The server therefore cannot be spawned on a multi-threaded test
/// runtime; it gets one thread with a current-thread runtime, built around a
/// closure that constructs the host where it will live.
struct HostThread {
    closer: iroh::Endpoint,
    join: std::thread::JoinHandle<()>,
}

impl HostThread {
    /// Close the endpoint and wait for the server loop to return.
    async fn shutdown(self) {
        self.closer.close().await;
        let join = self.join;
        let _ = tokio::time::timeout(
            Duration::from_secs(5),
            tokio::task::spawn_blocking(move || {
                let _ = join.join();
            }),
        )
        .await;
    }
}

fn spawn_host<B>(
    endpoint: iroh::Endpoint,
    window: Arc<WindowIpcServer>,
    tap: Option<mpsc::UnboundedSender<WindowIpc>>,
    build: B,
) -> HostThread
where
    B: FnOnce() -> V4Host<TestFrame> + Send + 'static,
{
    let closer = endpoint.clone();
    let join = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a current-thread runtime for the test host");
        runtime.block_on(async move {
            let host = build();
            let (events, events_rx) = mpsc::channel(64);
            let reader = Arc::clone(&window);
            tokio::spawn(window_ipc_loop_tapped(reader, events, tap));
            let server = V4Server::new(endpoint, host, events_rx).with_window_ipc(window);
            let _ = server.run().await;
        });
    });
    HostThread { closer, join }
}

// ---------------------------------------------------------------------------
// The client
// ---------------------------------------------------------------------------

/// A profile for a window's committed picture.
fn profile(width: u32, height: u32) -> ClientProfile {
    ClientProfile {
        codec_id: CODEC_ID_H264,
        bit_depth: 8,
        chroma: 0,
        width,
        height,
        fps: 60,
        initial_bitrate_kbps: 4_000,
        audio_layouts: AUDIO_LAYOUT_STEREO,
    }
}

/// A client endpoint that does not use a relay or discovery: both ends are in
/// this process and the ticket carries a direct address.
async fn client_endpoint() -> iroh::Endpoint {
    iroh::Endpoint::builder(presets::Minimal)
        .alpns(vec![nesprotocol::v4::ALPN_V4.to_vec()])
        .relay_mode(RelayMode::Disabled)
        .bind()
        .await
        .expect("a local client endpoint")
}

/// Dial and read the catalog replay until it goes quiet.
///
/// The host replays every open window after the accepted hello and sends
/// nothing to mark the end, so the end is a quiet gap — the same rule the real
/// client applies.
async fn connect_and_settle(
    ticket: &NestriTicket,
    profile: ClientProfile,
) -> anyhow::Result<(V4Client, Vec<WindowInfo>)> {
    let mut client = V4Client::connect_with(client_endpoint().await, ticket, profile).await?;
    let deadline = Instant::now() + CATALOG_WAIT;
    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let wait = CATALOG_QUIET.min(deadline - now);
        match tokio::time::timeout(wait, client.next()).await {
            Ok(Ok(ClientEvent::Catalog(_))) => {}
            Ok(Ok(ClientEvent::Closed)) => break,
            Ok(Ok(_)) => {}
            Ok(Err(error)) => return Err(error),
            Err(_) => break,
        }
    }
    let mut windows: Vec<WindowInfo> = client.session.catalog().iter().cloned().collect();
    windows.sort_by_key(|info| info.id);
    Ok((client, windows))
}

/// Wait until the host catalogues two windows the compositor can supply.
async fn two_capturable_windows(ticket: &NestriTicket) -> Vec<WindowInfo> {
    let deadline = Instant::now() + CATALOG_SETTLE;
    let mut last = Vec::new();
    loop {
        match connect_and_settle(ticket, profile(1280, 720)).await {
            Ok((client, windows)) => {
                client.close().await;
                last = windows;
                let capturable = last
                    .iter()
                    .filter(|info| info.sources.contains(CaptureSources::COMPOSITOR))
                    .count();
                if last.len() >= 2 && capturable >= 2 {
                    return last;
                }
            }
            // A host that closes the dial before its catalog is retried, as the
            // real client does.
            Err(_) => {}
        }
        if Instant::now() >= deadline {
            panic!(
                "the catalog never held two capturable windows; last snapshot: {last:?} \
                 (does the compositor have a render node?)"
            );
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// What one window's subscription delivered.
#[derive(Debug)]
struct Measured {
    id: WindowId,
    width: u32,
    height: u32,
    sequences: Vec<u32>,
}

impl Measured {
    fn first_seq(&self) -> u32 {
        *self.sequences.first().expect("at least one frame")
    }

    fn last_seq(&self) -> u32 {
        *self.sequences.last().expect("at least one frame")
    }
}

/// Subscribe to one window and collect its frames.
///
/// The payload is the test encoder's `window=<id> seq=<n>`, so a frame routed
/// from another window, or an encoder asked to encode another window's buffer,
/// fails here rather than passing silently.
async fn measure_window(ticket: &NestriTicket, info: &WindowInfo) -> Measured {
    let (mut client, catalog) = connect_and_settle(ticket, profile(info.width, info.height))
        .await
        .unwrap_or_else(|error| {
            panic!(
                "could not dial the streaming connection for window {}: {error:#}",
                info.id
            )
        });
    assert!(
        catalog.iter().any(|entry| entry.id == info.id),
        "the streaming catalog lost window {}: {catalog:?}",
        info.id
    );

    let outputs = client.session.select(info.id);
    assert!(
        !outputs.is_empty(),
        "selecting an open, catalogued window must emit one subscribe"
    );
    client
        .send(outputs)
        .await
        .expect("the subscribe is written");

    let deadline = Instant::now() + FRAME_WAIT;
    let mut sequences = Vec::new();
    while sequences.len() < FRAMES_PER_WINDOW && Instant::now() < deadline {
        match tokio::time::timeout(TICK, client.next()).await {
            Ok(Ok(ClientEvent::Frame { window, data, .. })) => {
                assert_eq!(
                    window, info.id,
                    "a frame from another window reached this subscription"
                );
                let text = String::from_utf8(data).expect("the test encoder emits ASCII");
                let named = text
                    .split_whitespace()
                    .find_map(|field| field.strip_prefix("window="))
                    .and_then(|value| value.parse::<u64>().ok())
                    .unwrap_or_else(|| panic!("unexpected test payload {text:?}"));
                assert_eq!(
                    named, info.id,
                    "the encoded payload names another window: {text:?}"
                );
                let seq = text
                    .split_whitespace()
                    .find_map(|field| field.strip_prefix("seq="))
                    .and_then(|value| value.parse::<u32>().ok())
                    .unwrap_or_else(|| panic!("unexpected test payload {text:?}"));
                sequences.push(seq);
            }
            Ok(Ok(ClientEvent::Catalog(_))) => {}
            // Plan 2B1 has no lease or input conversation.
            Ok(Ok(ClientEvent::Control(_))) => {}
            Ok(Ok(ClientEvent::Refused(status))) => panic!(
                "the v4 host refused the stream for window {}: {} {}",
                info.id,
                status.refusal.code(),
                status.message
            ),
            Ok(Ok(ClientEvent::Closed)) => panic!(
                "the session closed after {} frames for window {}",
                sequences.len(),
                info.id
            ),
            Ok(Ok(ClientEvent::Audio { .. })) => panic!("Plan 2B1 carries no audio"),
            Ok(Err(error)) => panic!("the client transport failed: {error:#}"),
            Err(_) => {}
        }
    }

    client.close().await;
    assert!(
        sequences.len() >= FRAMES_PER_WINDOW,
        "window {} delivered {} of {FRAMES_PER_WINDOW} frames in {FRAME_WAIT:?}",
        info.id,
        sequences.len()
    );
    assert!(
        sequences.windows(2).all(|pair| pair[1] > pair[0]),
        "window {} delivered frames out of order: {sequences:?}",
        info.id
    );
    Measured {
        id: info.id,
        width: info.width,
        height: info.height,
        sequences,
    }
}

// ---------------------------------------------------------------------------
// The live compositor
// ---------------------------------------------------------------------------

/// The two GPU clients, so both windows commit DMA-BUFs.
///
/// `vkcube` twice rather than `foot`: foot presents through `wl_shm`, and 2B1
/// exports compositor DMA-BUFs only, so a foot window is catalogued but has no
/// `COMPOSITOR` source. The acceptance doc records that finding; the streaming
/// proof needs two real buffers.
///
/// The test launches them itself, after nescope's socket exists, rather than as
/// nescope's `-- command`: nescope puts its command in a *new* process group of
/// its own (`game_pgid = child pid`), so a group signal aimed at nescope does
/// not reach the clients. Each client gets its own group here and is signalled
/// and reaped by pid.
const CLIENTS: [(&str, [&str; 6]); 2] = [
    (
        "vkcube-a",
        ["--wsi", "wayland", "--width", "800", "--height", "600"],
    ),
    (
        "vkcube-b",
        ["--wsi", "wayland", "--width", "640", "--height", "480"],
    ),
];

/// A real `nescope` compositor and the two real Wayland clients on its socket.
struct LiveCompositor {
    compositor: Child,
    /// One `(name, child)` per client, each started in its own process group.
    clients: Vec<(&'static str, Child)>,
    runtime_dir: PathBuf,
    socket_name: String,
    log: PathBuf,
}

impl LiveCompositor {
    fn start(scratch: &Path) -> io::Result<Self> {
        let nescope = nescope_binary().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "no nescope binary: build it with `cargo build -p nescope`",
            )
        })?;
        // Say which binary this run is actually testing; a `PATH` hit is a
        // different build from the one beside the test.
        eprintln!(
            "two-window acceptance: nescope binary {}",
            nescope.display()
        );
        if let Some(reason) = nescope_is_stale(&nescope) {
            return Err(io::Error::other(reason));
        }
        let runtime_dir = scratch.join("run");
        std::fs::create_dir_all(&runtime_dir)?;
        std::fs::set_permissions(&runtime_dir, PermissionsExt::from_mode(0o700))?;
        let socket_name = format!("nesflow-t10-{}", std::process::id());
        let log_path = scratch.join("nescope.log");
        let log = std::fs::File::create(&log_path)?;

        // A plain compositor: no `-- command`. The test starts the clients
        // itself once the Wayland socket exists, so cleanup owns them.
        let mut command = Command::new(nescope);
        command
            .arg("--socket")
            .arg(&socket_name)
            .args(["--width", "1280", "--height", "720", "--fps", "60"])
            .arg("--window-ipc")
            .arg(scratch.join("window.sock"))
            .env("XDG_RUNTIME_DIR", &runtime_dir)
            .env("RUST_LOG", "nescope=info")
            .stdin(Stdio::null())
            .stdout(Stdio::from(log.try_clone()?))
            .stderr(Stdio::from(log));
        if Path::new("/dev/dri/renderD128").exists() {
            command.args(["--render-device", "/dev/dri/renderD128"]);
        }
        // Its own group, so Drop can signal the compositor even if the direct
        // child has already been reaped.
        command.process_group(0);

        let compositor = command.spawn()?;
        Ok(Self {
            compositor,
            clients: Vec::new(),
            runtime_dir,
            socket_name,
            log: log_path,
        })
    }

    /// Start the two clients against the compositor's Wayland socket.
    ///
    /// Must run after [`Self::wait_ready`]: a client that beats the socket
    /// would fail its own connect and exit before the catalog sees it.
    fn start_clients(&mut self) -> io::Result<()> {
        for (name, args) in CLIENTS {
            let client_log = self.log.with_file_name(format!("{name}.log"));
            let log = std::fs::File::create(&client_log)?;
            let mut command = Command::new("vkcube");
            command
                .args(args)
                .env("XDG_RUNTIME_DIR", &self.runtime_dir)
                .env("WAYLAND_DISPLAY", &self.socket_name)
                .stdin(Stdio::null())
                .stdout(Stdio::from(log.try_clone()?))
                .stderr(Stdio::from(log));
            // Each client in its own group: nescope's group is not the
            // clients' group, so this is the only signal that reaches them.
            command.process_group(0);
            let child = command.spawn()?;
            self.clients.push((name, child));
        }
        Ok(())
    }

    fn socket_path(&self) -> PathBuf {
        self.runtime_dir.join(&self.socket_name)
    }

    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    async fn wait_ready(&mut self) -> io::Result<()> {
        let deadline = Instant::now() + COMPOSITOR_START;
        while Instant::now() < deadline {
            if self.socket_path().exists() {
                return Ok(());
            }
            if let Some(status) = self.compositor.try_wait()? {
                return Err(io::Error::other(format!(
                    "nescope exited before creating its socket ({status}); log:\n{}",
                    self.log()
                )));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Err(io::Error::other(format!(
            "nescope did not create {} in {COMPOSITOR_START:?}; log:\n{}",
            self.socket_path().display(),
            self.log()
        )))
    }
}

impl LiveCompositor {
    /// Signal every process group, reap every child, then SIGKILL what is left.
    ///
    /// Idempotent: `Drop` calls it after `shutdown` already did, and the
    /// children have been reaped by then.
    fn terminate(&mut self) {
        let mut groups: Vec<libc::pid_t> = self
            .clients
            .iter()
            .map(|(_, client)| -(client.id() as libc::pid_t))
            .collect();
        groups.push(-(self.compositor.id() as libc::pid_t));

        for group in &groups {
            // SAFETY: each `group` is a process group this test created with
            // `process_group(0)`.
            unsafe {
                libc::kill(*group, libc::SIGTERM);
            }
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let clients_done = self
                .clients
                .iter_mut()
                .all(|(_, client)| matches!(client.try_wait(), Ok(Some(_))));
            let compositor_done = matches!(self.compositor.try_wait(), Ok(Some(_)));
            if (clients_done && compositor_done) || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        for group in &groups {
            // SAFETY: same groups; SIGKILL is the fallback for a stuck process.
            unsafe {
                libc::kill(*group, libc::SIGKILL);
            }
        }
        for (_, client) in &mut self.clients {
            let _ = client.kill();
            let _ = client.wait();
        }
        let _ = self.compositor.kill();
        let _ = self.compositor.wait();
    }

    /// Process groups that still exist after [`Self::terminate`].
    ///
    /// `kill(-pid, 0)` tests the group, not just the reaped leader, so a
    /// grandchild left behind is reported too.
    fn survivors(&self) -> Vec<String> {
        let mut alive = Vec::new();
        for (name, client) in &self.clients {
            if group_alive(client.id() as libc::pid_t) {
                alive.push(format!("{name} ({})", client.id()));
            }
        }
        if group_alive(self.compositor.id() as libc::pid_t) {
            alive.push(format!("nescope ({})", self.compositor.id()));
        }
        alive
    }

    /// Terminate and consume, returning anything that survived `Drop`.
    fn shutdown(mut self) -> Vec<String> {
        self.terminate();
        let survivors = self.survivors();
        drop(self);
        survivors
    }
}

/// Whether the process group led by `pid` still has a member.
fn group_alive(pid: libc::pid_t) -> bool {
    // SAFETY: signal 0 only checks existence and permission; it sends nothing.
    let result = unsafe { libc::kill(-pid, 0) };
    if result == 0 {
        return true;
    }
    // EPERM means the group exists but is not ours to signal.
    std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

impl Drop for LiveCompositor {
    fn drop(&mut self) {
        self.terminate();
        let _ = std::fs::remove_dir_all(&self.runtime_dir);
    }
}

/// The nescope binary this test binary was built beside, or one on `PATH`.
fn nescope_binary() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("NESFLOW_NESCOPE_BIN") {
        return Some(PathBuf::from(path));
    }
    // Cargo may run this test binary from an `out/` directory under the
    // profile, so look up every ancestor before falling back to the manifest.
    if let Ok(exe) = std::env::current_exe() {
        for ancestor in exe.ancestors().skip(1).take(8) {
            let beside = ancestor.join("nescope");
            if beside.is_file() {
                return Some(beside);
            }
        }
    }
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    for profile in ["debug", "release"] {
        let candidate = manifest.join("../../target").join(profile).join("nescope");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    which("nescope")
}

fn which(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(program))
        .find(|candidate| candidate.is_file())
}

/// Refuse a nescope binary older than the sources it is supposed to test.
///
/// A stale binary is how an acceptance run reports green for code that was
/// never compiled. Only a confidently older binary is refused: an unknown
/// source tree, or an unreadable timestamp, is not evidence and stays allowed.
fn nescope_is_stale(binary: &Path) -> Option<String> {
    let built = std::fs::metadata(binary).ok()?.modified().ok()?;
    let sources = Path::new(env!("CARGO_MANIFEST_DIR")).join("../nescope/src");
    let (newest, newest_path) = newest_source(&sources)?;
    (newest > built).then(|| {
        format!(
            "nescope binary {} is older than {}; rebuild it with `cargo build -p nescope`",
            binary.display(),
            newest_path.display()
        )
    })
}

/// The newest `.rs` file under `root`, if the tree is readable.
fn newest_source(root: &Path) -> Option<(std::time::SystemTime, PathBuf)> {
    let mut newest: Option<(std::time::SystemTime, PathBuf)> = None;
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let entries = std::fs::read_dir(&directory).ok()?;
        for entry in entries.flatten() {
            let path = entry.path();
            let metadata = entry.metadata().ok()?;
            if metadata.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|extension| extension == "rs")
                && let Ok(modified) = metadata.modified()
                && newest
                    .as_ref()
                    .map_or(true, |(newest, _)| modified > *newest)
            {
                newest = Some((modified, path));
            }
        }
    }
    newest
}

/// What is missing for a live run, if anything.
fn live_prerequisite() -> Result<(), String> {
    if nescope_binary().is_none() {
        return Err("no nescope binary: build it with `cargo build -p nescope`".to_owned());
    }
    if which("vkcube").is_none() {
        return Err("no vkcube on PATH (vulkan-tools)".to_owned());
    }
    if !Path::new("/dev/dri/renderD128").exists() {
        return Err("no /dev/dri/renderD128 render node".to_owned());
    }
    Ok(())
}

/// A scratch directory removed when the test ends.
struct Scratch {
    path: PathBuf,
}

impl Scratch {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!("nesflow-t10-{}-{label}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("a scratch directory");
        Self { path }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

// ---------------------------------------------------------------------------
// The compositor's side of the window socket
// ---------------------------------------------------------------------------

/// A connected `SOCK_SEQPACKET` socket, the way nescope dials the hub.
fn connect_seqpacket(path: &Path) -> io::Result<UnixDatagram> {
    // SAFETY: a fresh AF_UNIX descriptor owned by this function.
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is fresh and `UnixDatagram` closes it on drop.
    let socket = unsafe { UnixDatagram::from_raw_fd(fd) };
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let bytes = path.as_os_str().as_bytes();
    if bytes.len() >= address.sun_path.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "window socket path is too long for sockaddr_un",
        ));
    }
    for (index, byte) in bytes.iter().enumerate() {
        address.sun_path[index] = *byte as libc::c_char;
    }
    let length = (std::mem::size_of::<libc::sa_family_t>() + bytes.len() + 1) as libc::socklen_t;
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

/// Read messages from the compositor's socket until `wanted` matches.
async fn recv_until(
    socket: &UnixDatagram,
    limit: Duration,
    what: &str,
    wanted: impl Fn(&WindowIpc) -> bool,
) -> WindowIpc {
    let mut buf = vec![0u8; MAX_WINDOW_IPC];
    let deadline = Instant::now() + limit;
    loop {
        match recv_window_ipc(socket, &mut buf) {
            Ok((message, fds)) => {
                drop(fds);
                if wanted(&message) {
                    return message;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => panic!("reading {what} from the compositor socket failed: {error}"),
        }
        if Instant::now() >= deadline {
            panic!("timed out waiting for {what}");
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Two real windows are catalogued and each is subscribed by id.
///
/// This is the acceptance test the plan asks for. Both windows are `vkcube`:
/// `foot` presents through `wl_shm`, and 2B1 exports committed DMA-BUFs only,
/// so a foot window is catalogued with no source and refused. The finding is
/// recorded in `docs/v4-plan2b1-acceptance.md`.
///
/// Ignored by default because it spawns a compositor and GPU clients; run it
/// with `-- --ignored`. Once selected it does not skip: a missing prerequisite
/// is a failure, because an ignored-then-skipped acceptance run is a green that
/// proves nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "spawns a real nescope compositor with two vkcube clients; run with --ignored"]
async fn two_windows_are_catalogued_and_one_is_subscribed() {
    if let Err(reason) = live_prerequisite() {
        panic!("two_windows_are_catalogued_and_one_is_subscribed: {reason}");
    }

    let scratch = Scratch::new("two-window");
    let window_socket = scratch.path.join("window.sock");
    let server = Arc::new(
        WindowIpcServer::bind(&window_socket).expect("the host's window IPC socket binds"),
    );

    let endpoint = iroh::Endpoint::builder(presets::Minimal)
        .alpns(vec![nesprotocol::v4::ALPN_V4.to_vec()])
        .relay_mode(RelayMode::Disabled)
        .bind()
        .await
        .expect("the host endpoint binds");
    let ticket = NestriTicket::new(endpoint.addr(), "two-window-test".to_owned());

    // Every message the compositor publishes, in arrival order. The tap is the
    // host's own reader; the assertion is about what the compositor sent, not
    // about a catalog the test wrote.
    let seen: Arc<Mutex<Vec<WindowIpc>>> = Arc::new(Mutex::new(Vec::new()));
    let (tap_tx, mut tap_rx) = mpsc::unbounded_channel();
    {
        let seen = Arc::clone(&seen);
        tokio::spawn(async move {
            while let Some(message) = tap_rx.recv().await {
                seen.lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(message);
            }
        });
    }

    // Every message the host actually sent the compositor, in order. The
    // phase switch waits for the observable `BufferCancel`, not a sleep.
    let sent: Arc<Mutex<Vec<WindowIpc>>> = Arc::new(Mutex::new(Vec::new()));
    let (sent_tx, mut sent_rx) = mpsc::unbounded_channel();
    server.tap_sent(sent_tx);
    {
        let sent = Arc::clone(&sent);
        tokio::spawn(async move {
            while let Some(message) = sent_rx.recv().await {
                sent.lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(message);
            }
        });
    }

    let frames_for = |window: WindowId, seen: &Arc<Mutex<Vec<WindowIpc>>>| {
        seen.lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .filter_map(|message| match message {
                WindowIpc::BufferFrame(frame) if frame.window == window => Some(frame.seq),
                _ => None,
            })
            .collect::<Vec<_>>()
    };

    let waiting = Arc::new(AtomicU32::new(0));
    let fence_passed = Arc::new(AtomicU32::new(0));
    let importer = {
        let waiting = Arc::clone(&waiting);
        let fence_passed = Arc::clone(&fence_passed);
        move || {
            let store = Arc::new(CompositorFrameStore::new());
            V4Host::new_with_catalog(
                TestFactory,
                store,
                Box::new(FencedImporter::new(
                    super::compositor_import::FENCE_TIMEOUT,
                    waiting,
                    fence_passed,
                )),
                Arc::new(SourceMap::new()),
                host_config(),
            )
        }
    };
    let host = spawn_host(endpoint, Arc::clone(&server), Some(tap_tx), importer);

    let mut live = LiveCompositor::start(&scratch.path).expect("nescope starts");
    live.wait_ready()
        .await
        .expect("nescope creates its Wayland socket");
    // The clients start only against a live socket, in their own process
    // groups, so this test - not nescope's `-- command` - owns their cleanup.
    live.start_clients().expect("the vkcube clients start");

    let catalog = two_capturable_windows(&ticket).await;
    assert!(
        catalog.len() >= 2,
        "expected at least two catalogued windows, got {catalog:?}"
    );
    assert_ne!(
        catalog[0].id, catalog[1].id,
        "two catalog entries must have two ids"
    );
    assert!(
        catalog.iter().all(|info| info.id != 0),
        "a catalogued window has a nonzero id"
    );
    assert!(
        catalog
            .iter()
            .all(|info| matches!(info.role, WindowRole::Regular)),
        "both test clients are regular toplevels: {catalog:?}"
    );

    let first = measure_window(&ticket, &catalog[0]).await;

    // The host must cancel the request when the last subscriber leaves. This
    // is an observable message, not a sleep: the second phase does not start
    // until `BufferCancel(first)` has actually been sent to the compositor.
    let cancel = {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let seen_cancel = sent
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .iter()
                .any(|message| {
                    matches!(message, WindowIpc::BufferCancel(window) if *window == first.id)
                });
            if seen_cancel {
                break true;
            }
            if Instant::now() >= deadline {
                break false;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    assert!(
        cancel,
        "the host never cancelled window {} after its last subscriber left",
        first.id
    );

    // A frame already in flight may still land after the cancel. Wait for the
    // first window to go quiet rather than guessing a fixed delay.
    let quiet_deadline = Instant::now() + Duration::from_secs(2);
    let mut quiet_frames = frames_for(first.id, &seen).len();
    let mut quiet_since = Instant::now();
    loop {
        tokio::time::sleep(Duration::from_millis(20)).await;
        let now_frames = frames_for(first.id, &seen).len();
        if now_frames != quiet_frames {
            quiet_frames = now_frames;
            quiet_since = Instant::now();
        } else if quiet_since.elapsed() >= Duration::from_millis(150) {
            break;
        }
        if Instant::now() >= quiet_deadline {
            break;
        }
    }

    let second_phase_start = seen
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .len();
    let second = measure_window(&ticket, &catalog[1]).await;

    assert_ne!(
        first.id, second.id,
        "the two subscriptions must name different windows"
    );
    assert!(first.width > 0 && first.height > 0 && second.width > 0 && second.height > 0);
    assert!(
        first.last_seq() > first.first_seq(),
        "window {} exported one frame and stopped; the ack did not release the buffer: {:?}",
        first.id,
        first.sequences
    );
    assert!(
        second.last_seq() > second.first_seq(),
        "window {} exported one frame and stopped; the ack did not release the buffer: {:?}",
        second.id,
        second.sequences
    );
    assert!(
        fence_passed.load(Ordering::SeqCst) as usize
            >= first.sequences.len() + second.sequences.len(),
        "every frame the client received passed its fence; fence_passed {}, \
         received {} (a frame may pass its fence after the client stops reading)",
        fence_passed.load(Ordering::SeqCst),
        first.sequences.len() + second.sequences.len()
    );

    // The compositor only exports a window the host requested, so frames for
    // the *other* window are the proof that the request set followed the
    // subscription rather than the catalog.
    let first_frames = frames_for(first.id, &seen);
    let second_frames = frames_for(second.id, &seen);
    assert!(
        first_frames.len() >= FRAMES_PER_WINDOW && second_frames.len() >= FRAMES_PER_WINDOW,
        "the compositor exported {} frames for window {} and {} for window {}",
        first_frames.len(),
        first.id,
        second_frames.len(),
        second.id
    );

    // Before window B was subscribed, the compositor must not have exported a
    // single buffer for it, and after A's subscription ended it must be quiet
    // for A. That is the request set following the subscription, not the
    // catalog.
    let (before, after) = {
        let seen = seen.lock();
        let seen = seen.unwrap_or_else(|poisoned| poisoned.into_inner());
        let frames = |slice: &[WindowIpc], window: WindowId| {
            slice
                .iter()
                .filter(|message| {
                    matches!(
                        message,
                        WindowIpc::BufferFrame(frame) if frame.window == window
                    )
                })
                .count()
        };
        (
            frames(&seen[..second_phase_start], second.id),
            frames(&seen[second_phase_start..], first.id),
        )
    };
    assert_eq!(
        before, 0,
        "the compositor exported window {} before it was subscribed",
        second.id
    );
    assert_eq!(
        after, 0,
        "the compositor kept exporting window {} after its subscription ended",
        first.id
    );

    eprintln!(
        "two-window acceptance: ids {} ({}x{}), {} ({}x{}); frames {:?} / {:?}; fence_passed {}",
        first.id,
        first.width,
        first.height,
        second.id,
        second.width,
        second.height,
        first.sequences,
        second.sequences,
        fence_passed.load(Ordering::SeqCst)
    );

    host.shutdown().await;
    let survivors = live.shutdown();
    assert!(
        survivors.is_empty(),
        "process group(s) survived Drop: {survivors:?}"
    );
}

/// An unsignalled fence holds the frame out of the encoder until it signals.
///
/// The frame travels over the real `SOCK_SEQPACKET` socket with a real pipe as
/// its sync fd. The importer waits with the production [`wait_for_fence`]; the
/// test observes that the wait began, that nothing passed its fence or was encoded
/// while the pipe was empty, and that the same frame proceeds once a byte is
/// written.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unsignalled_fence_delays_the_frame_until_it_signals() {
    const WINDOW: WindowId = 7;
    let scratch = Scratch::new("fence");
    let window_socket = scratch.path.join("window.sock");
    let server = Arc::new(
        WindowIpcServer::bind(&window_socket).expect("the host's window IPC socket binds"),
    );

    let endpoint = iroh::Endpoint::builder(presets::Minimal)
        .alpns(vec![nesprotocol::v4::ALPN_V4.to_vec()])
        .relay_mode(RelayMode::Disabled)
        .bind()
        .await
        .expect("the host endpoint binds");
    let ticket = NestriTicket::new(endpoint.addr(), "fence-test".to_owned());

    let waiting = Arc::new(AtomicU32::new(0));
    let fence_passed = Arc::new(AtomicU32::new(0));
    let importer = {
        let waiting = Arc::clone(&waiting);
        let fence_passed = Arc::clone(&fence_passed);
        move || {
            let store = Arc::new(CompositorFrameStore::new());
            V4Host::new_with_catalog(
                TestFactory,
                store,
                Box::new(FencedImporter::new(
                    // Longer than the production 100 ms bound: the point is to
                    // hold the fence unsignalled long enough to observe the
                    // wait, not to race it.
                    Duration::from_secs(5),
                    waiting,
                    fence_passed,
                )),
                Arc::new(SourceMap::new()),
                host_config(),
            )
        }
    };
    let host = spawn_host(endpoint, Arc::clone(&server), None, importer);

    // The compositor side of the socket, dialled the way nescope does.
    let peer = connect_seqpacket(&window_socket).expect("the compositor socket connects");
    peer.set_nonblocking(true).expect("nonblocking");

    let info = WindowInfo {
        id: WINDOW,
        title: "fence test".to_owned(),
        app_id: Some("fence-test".to_owned()),
        role: WindowRole::Regular,
        width: 640,
        height: 480,
        focused: true,
        fullscreen: false,
        primary: true,
        sources: CaptureSources::COMPOSITOR,
        has_overlays: false,
    };
    send_window_ipc(&peer, &WindowIpc::Opened(info), &[]).expect("the catalog entry is sent");
    tokio::time::sleep(Duration::from_millis(200)).await;

    let (mut client, catalog) = connect_and_settle(&ticket, profile(640, 480))
        .await
        .expect("the client dials the host");
    assert!(
        catalog.iter().any(|entry| entry.id == WINDOW),
        "the catalog entry the compositor sent is not in the host's catalog: {catalog:?}"
    );
    let outputs = client.session.select(WINDOW);
    client
        .send(outputs)
        .await
        .expect("the subscribe is written");
    let request = recv_until(
        &peer,
        Duration::from_secs(3),
        "the buffer request",
        |message| matches!(message, WindowIpc::BufferRequest(window) if *window == WINDOW),
    )
    .await;
    assert_eq!(request, WindowIpc::BufferRequest(WINDOW));

    let (sync_read, sync_write) = pipe().expect("a pipe for the fence");
    let plane = std::fs::File::open("/dev/null").expect("a placeholder plane descriptor");
    let frame = BufferFrame {
        window: WINDOW,
        seq: 1,
        width: 640,
        height: 480,
        fourcc: 0x3432_5258, // 'XR24', the compositor's usual XRGB8888
        modifier: DRM_FORMAT_MOD_LINEAR,
        planes: vec![BufferPlane {
            offset: 0,
            stride: 640 * 4,
        }],
    };
    send_window_ipc(
        &peer,
        &WindowIpc::BufferFrame(frame),
        &[plane.as_raw_fd(), sync_read.as_raw_fd()],
    )
    .expect("the frame is sent with its fence");

    // The host has to enter the fence wait before "nothing happened yet" means
    // anything.
    let deadline = Instant::now() + Duration::from_secs(3);
    while waiting.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        waiting.load(Ordering::SeqCst) > 0,
        "the importer never reached the frame's fence"
    );

    // Unsignalled: no import, and no media on the wire.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        fence_passed.load(Ordering::SeqCst),
        0,
        "an unsignalled fence must not pass the frame"
    );
    match tokio::time::timeout(Duration::from_millis(300), client.next()).await {
        Err(_) => {}
        Ok(Ok(ClientEvent::Frame { .. })) => {
            panic!("the host encoded a frame whose fence had not signalled")
        }
        Ok(Ok(ClientEvent::Closed)) => panic!("the session closed during the fence wait"),
        Ok(Ok(_)) => {}
        Ok(Err(error)) => panic!("the client transport failed: {error:#}"),
    }
    assert_eq!(
        fence_passed.load(Ordering::SeqCst),
        0,
        "a catalog event is not a fence-passed frame"
    );

    // Signal the fence. The importer's poll returns and the frame proceeds.
    nix_write(&sync_write, &[1]).expect("the fence is signalled");
    let frame = match tokio::time::timeout(Duration::from_secs(2), client.next()).await {
        Ok(Ok(ClientEvent::Frame { window, data, .. })) => {
            assert_eq!(window, WINDOW);
            data
        }
        other => panic!("the frame did not proceed after its fence signalled: {other:?}"),
    };
    assert_eq!(
        String::from_utf8(frame).expect("ASCII"),
        "window=7 seq=1",
        "the frame that proceeded is not the one the fence belonged to"
    );
    assert_eq!(
        fence_passed.load(Ordering::SeqCst),
        1,
        "exactly the signalled frame passed its fence"
    );

    // The ack is what releases nescope's held buffer, and it names the frame.
    let ack = recv_until(&peer, Duration::from_secs(2), "the buffer ack", |message| {
        matches!(
            message,
            WindowIpc::BufferAck { window, seq } if *window == WINDOW && *seq == 1
        )
    })
    .await;
    assert_eq!(
        ack,
        WindowIpc::BufferAck {
            window: WINDOW,
            seq: 1
        }
    );

    client.close().await;
    host.shutdown().await;
}

/// A pipe with close-on-exec, for a fence the test controls.
fn pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as RawFd; 2];
    // SAFETY: `fds` is a two-element array, as `pipe2` requires.
    let created = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) };
    if created != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: both descriptors are fresh and are closed by `OwnedFd`.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

/// Write to a pipe without pulling in a dependency for one call.
fn nix_write(fd: &OwnedFd, bytes: &[u8]) -> io::Result<()> {
    // SAFETY: `bytes` is valid for its length and `fd` is a live descriptor.
    let written = unsafe { libc::write(fd.as_raw_fd(), bytes.as_ptr().cast(), bytes.len()) };
    if written < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
