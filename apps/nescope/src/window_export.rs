//! Exporting a committed window buffer as a DMA-BUF plus a read fence.
//!
//! nescope does not render. It keeps a [`Space<Window>`] and presents frame
//! callbacks, and the buffer a client commits is already a DMA-BUF. That buffer
//! can be handed to the hub without the compositor ever touching a pixel: the
//! planes are duplicated as descriptors and one read fence is exported from the
//! kernel, and both travel in the [`BufferFrame`]'s ancillary data.
//!
//! # Only a requested window is exported
//!
//! [`WindowExportState`] holds the hub's requests. A commit is exported only
//! when the hub asked for that window (`BufferRequest`) and no earlier frame is
//! still unacknowledged. A window nobody asked for costs a catalog record and
//! nothing else.
//!
//! # Backpressure is the ack, not a timer
//!
//! The `wl_buffer` that produced a frame is held until the hub's `BufferAck`
//! arrives. While a hold is outstanding, no newer frame is exported for that
//! window: exporting a second buffer would mean either two live holds or
//! releasing the first early, and the hub has no use for frames it cannot
//! import yet. `BufferCancel` and window close drop the holds with the request.
//!
//! # The fence is mandatory
//!
//! A commit is not a completed GPU render. Every frame carries the fd from
//! `DMA_BUF_IOCTL_EXPORT_SYNC_FILE` with `DMA_BUF_SYNC_READ`, and the hub waits
//! on it before importing. A buffer the kernel cannot produce a fence for is
//! not a compositor source: [`committed_sources_checked`] reports why, and
//! [`export_buffer`] refuses rather than sending an unfenced frame. That
//! refusal is the design's rule, not a fallback — an unfenced buffer would tear.
//!
//! The availability check is a fence export too, but a transient one: it asks
//! the kernel whether a fence exists for the committed buffer and closes the
//! descriptor immediately. It never duplicates a plane and never sends
//! anything, so it is not an export of the window to anybody.
//!
//! No plane is ever mapped, read or copied here. A plane's bytes move only
//! between the client's GPU work and the encoder's import.

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

use nesprotocol::v4::control::CaptureSources;
use nesprotocol::v4::ids::WindowId;
use nesprotocol::v4::window_ipc::{
    BufferFrame, BufferPlane, MAX_WINDOW_IPC_DIMENSION, MAX_WINDOW_IPC_PLANES,
};
use smithay::backend::allocator::dmabuf::Dmabuf;
use smithay::desktop::Window;
use smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::wayland::compositor::with_states;
use smithay::wayland::dmabuf::get_dmabuf;

// ── Requests, holds and sequences ──────────────────────────────

/// The hub's buffer requests and the buffers they hold.
///
/// One entry per window the hub has ever requested. The sequence counter
/// outlives a cancel: a cancelled window that is requested again continues
/// counting where it stopped, so no sequence number a client has already seen
/// is ever reused. A closed window's entry is dropped entirely — window ids are
/// never reused, so neither is its sequence.
#[derive(Debug, Default)]
pub struct WindowExportState {
    windows: HashMap<WindowId, WindowExport>,
}

/// One window's export bookkeeping.
#[derive(Debug, Default)]
struct WindowExport {
    /// Whether the hub currently wants this window's buffers.
    requested: bool,
    /// The last sequence handed out for this window; 0 before the first.
    next_seq: u32,
    /// The frame the hub has not acknowledged yet, if any.
    held: Option<HeldFrame>,
}

/// One exported frame that is still in the hub's hands.
#[derive(Debug)]
struct HeldFrame {
    /// The sequence the hub must name in its ack.
    seq: u32,
    /// The buffer the frame was exported from. Holding it keeps the buffer
    /// (and its planes) alive until the hub is done reading it.
    ///
    /// Deliberately never read: the hold *is* the lifetime anchor, and dropping
    /// it is the release. No fallible unwrap-and-ignore that would silently
    /// release a buffer the hub is still reading.
    #[allow(dead_code)]
    buffer: WlBuffer,
}

impl WindowExportState {
    /// No requests, no holds.
    pub fn new() -> Self {
        Self::default()
    }

    /// Start exporting `window`'s committed buffers.
    ///
    /// Idempotent: a request for a window that is already requested is not a
    /// second request, and does not disturb a hold.
    pub fn request(&mut self, window: WindowId) {
        self.entry(window).requested = true;
    }

    /// Stop exporting `window` and drop anything held for it.
    ///
    /// The sequence counter is kept, so a later request continues from where
    /// this one stopped rather than replaying sequences the hub has seen.
    pub fn cancel(&mut self, window: WindowId) {
        if let Some(export) = self.windows.get_mut(&window) {
            export.requested = false;
            export.held = None;
        }
    }

    /// Release the buffer held for `seq`, if that is the outstanding frame.
    ///
    /// Returns whether a hold was released. An ack that names an older sequence
    /// is ignored: it is a late reply to a frame this window has moved past,
    /// and acting on it would release the wrong buffer.
    pub fn ack(&mut self, window: WindowId, seq: u32) -> bool {
        let Some(export) = self.windows.get_mut(&window) else {
            return false;
        };
        let releases = export.held.as_ref().is_some_and(|held| held.seq == seq);
        if releases {
            export.held = None;
        }
        releases
    }

    /// Whether the hub wants this window's buffers.
    pub fn is_requested(&self, window: WindowId) -> bool {
        self.windows
            .get(&window)
            .is_some_and(|export| export.requested)
    }

    /// The sequence to put on this window's next frame, and advance by one.
    ///
    /// Per window, starting at 1 and never going backwards. A window that
    /// exhausts `u32` stops here: wrapping would name two frames the same.
    pub fn next_seq(&mut self, window: WindowId) -> u32 {
        let export = self.entry(window);
        export.next_seq = export
            .next_seq
            .checked_add(1)
            .expect("frame sequence exhausted: a sequence must not be reused");
        export.next_seq
    }

    /// Hold `buffer` as the buffer behind the frame numbered `seq`.
    ///
    /// The caller exports at most one frame per ack, so this replaces nothing:
    /// [`has_hold`](Self::has_hold) is checked before a frame is exported.
    pub fn hold(&mut self, window: WindowId, seq: u32, buffer: WlBuffer) {
        self.entry(window).held = Some(HeldFrame { seq, buffer });
    }

    /// The sequence of the frame the hub has not acknowledged, if any.
    pub fn held_seq(&self, window: WindowId) -> Option<u32> {
        self.windows
            .get(&window)
            .and_then(|export| export.held.as_ref().map(|held| held.seq))
    }

    /// Whether a frame of this window is waiting for an ack.
    pub fn has_hold(&self, window: WindowId) -> bool {
        self.held_seq(window).is_some()
    }

    /// Drop the hold without an ack: the window has no buffer to show.
    pub fn drop_hold(&mut self, window: WindowId) {
        if let Some(export) = self.windows.get_mut(&window) {
            export.held = None;
        }
    }

    /// Forget a window entirely: its request, its hold and its sequence.
    ///
    /// Called when the window leaves the catalog. A retired id is never handed
    /// out again, so nothing that was counting against it can come back.
    pub fn close(&mut self, window: WindowId) {
        self.windows.remove(&window);
    }

    /// The entry for `window`, created on first use.
    fn entry(&mut self, window: WindowId) -> &mut WindowExport {
        self.windows.entry(window).or_default()
    }
}

// ── Export ─────────────────────────────────────────────────────

/// Why a committed buffer cannot be exported.
///
/// Every variant is a refusal to send something: there is no "exported with a
/// warning" frame on this wire, because a frame that is missing a plane or a
/// fence cannot be imported correctly.
#[derive(Debug)]
#[non_exhaustive]
pub enum ExportError {
    /// The buffer is not a DMA-BUF (an SHM buffer, or one this build's dmabuf
    /// handler did not create).
    NotDmabuf,
    /// The buffer describes no plane, so it shows nothing.
    NoPlanes,
    /// More planes than the window IPC can carry descriptors for.
    TooManyPlanes {
        /// How many planes the buffer reported.
        planes: usize,
    },
    /// A buffer with a zero or negative dimension.
    BadSize {
        /// Reported width, as the dmabuf recorded it.
        width: i32,
        /// Reported height, as the dmabuf recorded it.
        height: i32,
    },
    /// A dimension past what any framebuffer can be, and past what the window
    /// IPC can describe.
    TooLarge {
        /// Reported width.
        width: u32,
        /// Reported height.
        height: u32,
        /// The window IPC's largest dimension.
        max: u32,
    },
    /// A plane with no rows to read.
    ZeroStride {
        /// Which plane, in plane order.
        plane: usize,
    },
    /// A plane's descriptor could not be duplicated.
    DuplicatePlane {
        /// Which plane, in plane order.
        plane: usize,
        /// The kernel's refusal.
        error: io::Error,
    },
    /// The kernel cannot export a read fence for this buffer.
    ///
    /// `ENOTTY` and `EINVAL` are a kernel (or a buffer) that does not implement
    /// `DMA_BUF_IOCTL_EXPORT_SYNC_FILE`; `ENOENT` is a buffer with no fence
    /// reserved at all. None of them can be worked around without an unfenced
    /// frame, so the window is not a compositor source.
    NoFence {
        /// The kernel's refusal, which names the errno.
        error: io::Error,
    },
    /// The fence export failed for a reason that is not "this buffer has no
    /// fence" — a closed descriptor, a dead context, `ENOMEM`.
    FenceFailed {
        /// The kernel's refusal.
        error: io::Error,
    },
}

impl fmt::Display for ExportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotDmabuf => write!(f, "the committed buffer is not a DMA-BUF"),
            Self::NoPlanes => write!(f, "the committed DMA-BUF has no planes"),
            Self::TooManyPlanes { planes } => write!(
                f,
                "the committed DMA-BUF has {planes} planes; the window IPC carries at most {MAX_WINDOW_IPC_PLANES}"
            ),
            Self::BadSize { width, height } => write!(
                f,
                "the committed DMA-BUF is {width}x{height}; a frame needs a positive size"
            ),
            Self::TooLarge { width, height, max } => write!(
                f,
                "the committed DMA-BUF is {width}x{height}; the window IPC carries at most {max} in either direction"
            ),
            Self::ZeroStride { plane } => {
                write!(
                    f,
                    "plane {plane} of the committed DMA-BUF has a zero stride"
                )
            }
            Self::DuplicatePlane { plane, error } => {
                write!(
                    f,
                    "plane {plane}'s descriptor could not be duplicated: {error}"
                )
            }
            Self::NoFence { error } => write!(
                f,
                "no read fence can be exported for the committed DMA-BUF ({error}); \
                 an unfenced buffer is not a compositor source"
            ),
            Self::FenceFailed { error } => {
                write!(
                    f,
                    "exporting a read fence for the committed DMA-BUF failed: {error}"
                )
            }
        }
    }
}

impl std::error::Error for ExportError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::DuplicatePlane { error, .. }
            | Self::NoFence { error }
            | Self::FenceFailed { error } => Some(error),
            _ => None,
        }
    }
}

/// The errno a refusal carries, when it came from the kernel.
///
/// Read by the tests and by any caller that has to report *why* a source was
/// refused; the log already prints the `io::Error` that names it.
#[allow(dead_code)]
pub fn errno(error: &ExportError) -> Option<i32> {
    match error {
        ExportError::DuplicatePlane { error, .. }
        | ExportError::NoFence { error }
        | ExportError::FenceFailed { error } => error.raw_os_error(),
        _ => None,
    }
}

/// Export one committed buffer as a frame and its descriptors.
///
/// The descriptors are the buffer's planes in plane order, then exactly one
/// sync-file fd. Nothing is copied: the planes are duplicated descriptors onto
/// the same memory the client rendered into, and the fence is the kernel's own
/// readiness object for that memory.
///
/// # Errors
///
/// Every [`ExportError`]: a non-DMA-BUF, no planes, too many planes, an
/// unusable size or stride, a plane descriptor that cannot be duplicated, and —
/// the one that decides a window's source — a buffer with no exportable read
/// fence.
pub fn export_buffer(
    window: WindowId,
    seq: u32,
    buffer: &WlBuffer,
) -> Result<(BufferFrame, Vec<OwnedFd>), ExportError> {
    let dmabuf = get_dmabuf(buffer).map_err(|_| ExportError::NotDmabuf)?;
    export_dmabuf(window, seq, dmabuf, export_sync_file)
}

/// [`export_buffer`] with the fence call injected.
///
/// Split out so the assembly — plane geometry, plane descriptors, fence last —
/// is testable without a GPU, and so the kernel call stays in one place.
fn export_dmabuf<F>(
    window: WindowId,
    seq: u32,
    dmabuf: &Dmabuf,
    fence: F,
) -> Result<(BufferFrame, Vec<OwnedFd>), ExportError>
where
    F: FnOnce(RawFd) -> io::Result<OwnedFd>,
{
    use smithay::backend::allocator::Buffer as _;

    let plane_count = dmabuf.num_planes();
    if plane_count == 0 {
        return Err(ExportError::NoPlanes);
    }
    if plane_count > MAX_WINDOW_IPC_PLANES {
        return Err(ExportError::TooManyPlanes {
            planes: plane_count,
        });
    }

    // The wire refuses a zero or oversized picture, and a frame it would refuse
    // must not reach it: a send that fails is a dropped hub connection, not a
    // single bad frame.
    let size = dmabuf.size();
    if size.w <= 0 || size.h <= 0 {
        return Err(ExportError::BadSize {
            width: size.w,
            height: size.h,
        });
    }
    let (width, height) = (size.w as u32, size.h as u32);
    if width > MAX_WINDOW_IPC_DIMENSION || height > MAX_WINDOW_IPC_DIMENSION {
        return Err(ExportError::TooLarge {
            width,
            height,
            max: MAX_WINDOW_IPC_DIMENSION,
        });
    }

    let format = dmabuf.format();
    let mut planes = Vec::with_capacity(plane_count);
    for (index, (offset, stride)) in dmabuf.offsets().zip(dmabuf.strides()).enumerate() {
        if stride == 0 {
            return Err(ExportError::ZeroStride { plane: index });
        }
        planes.push(BufferPlane { offset, stride });
    }

    // Duplicated, not moved: the client still owns its own descriptors and the
    // kernel gives this process a new number onto the same memory.
    let mut fds = Vec::with_capacity(plane_count + 1);
    for (index, handle) in dmabuf.handles().enumerate() {
        let fd = handle
            .try_clone_to_owned()
            .map_err(|error| ExportError::DuplicatePlane {
                plane: index,
                error,
            })?;
        fds.push(fd);
    }
    // The wire's descriptor count is `planes.len() + 1`, so a dmabuf whose
    // accessors disagreed would build a frame its own codec refuses. Smithay
    // iterates one plane list for all of them; the assertion keeps that fact
    // from silently becoming a dropped hub connection if it ever changes.
    debug_assert_eq!(
        planes.len(),
        fds.len(),
        "a Dmabuf describes exactly the planes handles() yields"
    );

    // Every plane of one buffer shares a reservation object, so any plane's fd
    // answers the same question. The first is the one the wire's descriptor
    // order already names.
    let sync = fence(fds[0].as_raw_fd()).map_err(fence_error)?;
    fds.push(sync);

    let frame = BufferFrame {
        window,
        seq,
        width,
        height,
        // `DrmFourcc` is a `repr(u32)` enum and `DrmModifier` converts to the
        // u64 the wire carries.
        fourcc: format.code as u32,
        modifier: format.modifier.into(),
        planes,
    };
    Ok((frame, fds))
}

/// `struct dma_buf_export_sync_file` from `linux/dma-buf.h`.
///
/// `flags` is the direction being waited for; `fd` is an out-parameter the
/// kernel fills with the installed descriptor's number.
#[repr(C)]
#[derive(Debug)]
struct DmaBufExportSyncFile {
    flags: u32,
    fd: i32,
}

/// `DMA_BUF_SYNC_READ`: wait for writes to finish, which is what a reader
/// needs. The kernel accepts only the read/write mask here, not the
/// start/end flags `DMA_BUF_IOCTL_SYNC` takes.
const DMA_BUF_SYNC_READ: u32 = 1 << 0;

/// `_IOC_WRITE | _IOC_READ`: the ioctl both reads and writes its argument.
/// The direction matters: `linux/dma-buf.h` defines the export as `_IOWR`, and
/// a `_IOW` request number is a different number that the kernel answers with
/// `ENOTTY`.
const IOC_WRITE: u32 = 1;
const IOC_READ: u32 = 2;

/// `DMA_BUF_IOCTL_EXPORT_SYNC_FILE`, as
/// `_IOWR('b', 2, struct dma_buf_export_sync_file)`.
const DMA_BUF_IOCTL_EXPORT_SYNC_FILE: libc::c_ulong =
    ioctl_read_write(b'b', 2, std::mem::size_of::<DmaBufExportSyncFile>());

/// `_IOWR(type, nr, size)` in the layout `linux/ioctl.h` defines for every
/// Linux target this build runs on: direction and size in the top bits, then
/// type and number.
const fn ioctl_read_write(kind: u8, number: u8, size: usize) -> libc::c_ulong {
    (((IOC_WRITE | IOC_READ) << 30) | ((size as u32) << 16) | ((kind as u32) << 8) | number as u32)
        as libc::c_ulong
}

/// Export one read fence for the DMA-BUF behind `fd`.
///
/// This is `DMA_BUF_IOCTL_EXPORT_SYNC_FILE` with `DMA_BUF_SYNC_READ`: the
/// returned descriptor becomes readable once every write the device queued
/// before this moment has finished, which is exactly what the hub must wait for
/// before importing the buffer. The fd is created `O_CLOEXEC` by the kernel.
///
/// The ioctl number is built here rather than taken from a crate:
/// `linux/dma-buf.h` defines it as
/// `_IOWR('b', 2, struct dma_buf_export_sync_file)` and no dependency in this
/// tree exposes it.
///
/// # Errors
///
/// Whatever the kernel reports. `ENOTTY`/`EINVAL` mean the buffer does not
/// implement the ioctl; `ENOENT` means the buffer has no fence reserved.
pub fn export_sync_file(fd: RawFd) -> io::Result<OwnedFd> {
    let mut request = DmaBufExportSyncFile {
        flags: DMA_BUF_SYNC_READ,
        fd: -1,
    };
    // SAFETY: `request` is a live `struct dma_buf_export_sync_file` and `fd` is
    // the caller's open descriptor. On success the kernel has installed a new
    // descriptor in this process and written its number into `request.fd`.
    let result = unsafe { libc::ioctl(fd, DMA_BUF_IOCTL_EXPORT_SYNC_FILE as _, &mut request) };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    if request.fd < 0 {
        // A kernel that reports success without installing a descriptor would
        // otherwise hand the caller a fabricated fence, which is worse than no
        // fence at all.
        return Err(io::Error::other(
            "dma-buf sync export reported success but installed no descriptor",
        ));
    }
    // SAFETY: the kernel installed this descriptor for this call and nothing
    // else in this process owns it yet.
    Ok(unsafe { OwnedFd::from_raw_fd(request.fd) })
}

/// Map a fence-export failure to the refusal the caller acts on.
fn fence_error(error: io::Error) -> ExportError {
    match error.raw_os_error() {
        // Not implemented for this buffer (`ENOTTY`, `EINVAL`), or no fence was
        // ever reserved for it (`ENOENT`). None of them can be answered with a
        // frame that lacks a fence.
        Some(libc::ENOTTY) | Some(libc::EINVAL) | Some(libc::ENOENT) => {
            ExportError::NoFence { error }
        }
        _ => ExportError::FenceFailed { error },
    }
}

// ── Source decision ────────────────────────────────────────────

/// The capture sources a window offers after a commit.
///
/// 2B1 has one source, and it survives only if the window committed a DMA-BUF,
/// nothing overlays it, and the kernel can produce a read fence for it. The
/// fence is exported only to answer that question: the descriptor is closed
/// immediately and no plane is duplicated, so this is an availability check,
/// not an export to the hub.
///
/// The refusal is returned rather than folded into an empty source set, because
/// the reason is what makes a window's absence from a stream diagnosable: "no
/// source" alone cannot distinguish a client drawing through SHM from a buffer
/// the kernel will not fence. A caller that only needs the sources maps `Err`
/// to [`CaptureSources::NONE`].
pub fn committed_sources_checked(
    buffer: Option<&WlBuffer>,
    has_overlays: bool,
) -> Result<CaptureSources, SourceRefusal> {
    decide(buffer, has_overlays, export_sync_file)
}

/// Why a window is not a compositor source.
#[derive(Debug)]
#[non_exhaustive]
pub enum SourceRefusal {
    /// The window has committed no buffer.
    NoBuffer,
    /// The committed buffer is not a DMA-BUF (SHM, or one this build's dmabuf
    /// handler did not create).
    NotDmabuf,
    /// The buffer has no planes.
    NoPlanes,
    /// A second surface tree the window's buffer cannot contain is mapped.
    Overlays,
    /// The kernel cannot export a read fence for the buffer.
    NoFence(io::Error),
}

impl fmt::Display for SourceRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoBuffer => write!(f, "it has committed no buffer"),
            Self::NotDmabuf => write!(f, "its committed buffer is not a DMA-BUF"),
            Self::NoPlanes => write!(f, "its committed DMA-BUF has no planes"),
            Self::Overlays => write!(f, "it has mapped overlays its buffer cannot contain"),
            Self::NoFence(error) => write!(f, "no read fence can be exported for it ({error})"),
        }
    }
}

/// [`committed_sources_checked`] with the fence call injected, for the decision
/// table's tests.
#[cfg(test)]
fn sources_with<F>(buffer: Option<&WlBuffer>, has_overlays: bool, fence: F) -> CaptureSources
where
    F: FnOnce(RawFd) -> io::Result<OwnedFd>,
{
    decide(buffer, has_overlays, fence).unwrap_or(CaptureSources::NONE)
}

fn decide<F>(
    buffer: Option<&WlBuffer>,
    has_overlays: bool,
    fence: F,
) -> Result<CaptureSources, SourceRefusal>
where
    F: FnOnce(RawFd) -> io::Result<OwnedFd>,
{
    // An overlay is a second surface tree. The window's own buffer cannot
    // contain it, so presenting that buffer would show a window with holes.
    if has_overlays {
        return Err(SourceRefusal::Overlays);
    }
    let Some(buffer) = buffer else {
        return Err(SourceRefusal::NoBuffer);
    };
    let Ok(dmabuf) = get_dmabuf(buffer) else {
        return Err(SourceRefusal::NotDmabuf);
    };
    let Some(plane) = dmabuf.handles().next() else {
        return Err(SourceRefusal::NoPlanes);
    };
    // Asking is the only way to know. The descriptor is closed immediately: it
    // exists to answer "can this buffer be fenced?", not to be sent anywhere.
    let fence = fence(plane.as_raw_fd()).map_err(SourceRefusal::NoFence)?;
    drop(fence);
    Ok(CaptureSources::COMPOSITOR)
}

/// The buffer a window currently has committed, if any.
///
/// This is the buffer the surface's last commit presented, as the compositor's
/// own state tracks it. It is deliberately read from the renderer surface state
/// rather than from `SurfaceAttributes`: the commit handler
/// (`on_commit_buffer_handler`) *moves* the committed buffer out of the surface
/// attributes and into this state, exactly once per attach, and a commit that
/// only carries damage or a frame callback attaches nothing — the window keeps
/// showing the buffer it already had. Reading the attributes would therefore
/// see `None` on every commit after the first.
///
/// An X11 window's committed buffer lives on the wl_surface XWayland gave it,
/// so both surface kinds are read the same way.
pub fn committed_buffer(window: &Window) -> Option<WlBuffer> {
    use smithay::backend::renderer::utils::RendererSurfaceStateUserData;

    let surface = root_surface(window)?;
    with_states(&surface, |states| {
        let state = states.data_map.get::<RendererSurfaceStateUserData>()?;
        let state = state.lock().ok()?;
        // `Buffer` derefs to the `wl_buffer` the client attached.
        state.buffer().map(|buffer| (**buffer).clone())
    })
}

/// The root wl_surface of a window, whichever shell it came from.
fn root_surface(window: &Window) -> Option<WlSurface> {
    if let Some(toplevel) = window.toplevel() {
        return Some(toplevel.wl_surface().clone());
    }
    window.x11_surface().and_then(|x11| x11.wl_surface())
}

#[cfg(test)]
mod tests {
    use std::os::fd::AsFd;
    use std::os::unix::net::UnixStream;
    use std::sync::Arc;

    use nesprotocol::v4::control::WindowRole;
    use smithay::backend::allocator::dmabuf::{Dmabuf, DmabufFlags};
    use smithay::backend::allocator::{Fourcc, Modifier};
    use smithay::reexports::wayland_server::backend::ClientData;
    use smithay::reexports::wayland_server::{Client, DataInit, Dispatch, Display};

    use crate::catalog::{CatalogChange, WindowCatalogState, WindowMeta};

    use super::*;

    /// The object data a test client's `wl_buffer`s are created with.
    ///
    /// A real `WlBuffer` needs a real Wayland client to own it; a dispatch with
    /// no requests of its own is enough for the object to exist.
    struct BufferDispatch;

    impl Dispatch<WlBuffer, ()> for BufferDispatch {
        fn request(
            _: &mut Self,
            _: &Client,
            _: &WlBuffer,
            _: <WlBuffer as smithay::reexports::wayland_server::Resource>::Request,
            _: &(),
            _: &smithay::reexports::wayland_server::DisplayHandle,
            _: &mut DataInit<'_, Self>,
        ) {
        }
    }

    impl Dispatch<WlBuffer, Dmabuf> for BufferDispatch {
        fn request(
            _: &mut Self,
            _: &Client,
            _: &WlBuffer,
            _: <WlBuffer as smithay::reexports::wayland_server::Resource>::Request,
            _: &Dmabuf,
            _: &smithay::reexports::wayland_server::DisplayHandle,
            _: &mut DataInit<'_, Self>,
        ) {
        }
    }

    #[derive(Debug)]
    struct TestClient;

    impl ClientData for TestClient {}

    /// A display and one server-side client, so a `WlBuffer` can be created.
    fn test_display() -> (Display<BufferDispatch>, Client) {
        let display = Display::<BufferDispatch>::new().expect("a display");
        let (client_socket, _peer) = UnixStream::pair().expect("a socketpair");
        let client = display
            .handle()
            .insert_client(client_socket, Arc::new(TestClient))
            .expect("a client");
        (display, client)
    }

    /// A server-side `wl_buffer` owned by `client`, with `data` as its object
    /// data (`()` for a buffer that is not a DMA-BUF, the `Dmabuf` otherwise).
    fn wl_buffer<U, D>(display: &Display<BufferDispatch>, client: &Client, data: U) -> WlBuffer
    where
        U: Send + Sync + 'static,
        D: Dispatch<WlBuffer, U> + 'static,
    {
        client
            .create_resource::<WlBuffer, U, D>(&display.handle(), 1, data)
            .expect("a server-side wl_buffer")
    }

    /// A `memfd` as an owned descriptor.
    ///
    /// Not a DMA-BUF: the kernel has no `dma_buf` operations for it, which is
    /// what makes it the honest "cannot export a fence" case.
    fn memfd(name: &str) -> OwnedFd {
        let name = std::ffi::CString::new(name).expect("a name without NUL");
        // SAFETY: `name` is a valid C string and the flags are the documented
        // `memfd_create` ones.
        let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
        assert!(fd >= 0, "memfd_create: {}", io::Error::last_os_error());
        // SAFETY: `fd` is a fresh descriptor owned by this process.
        unsafe { OwnedFd::from_raw_fd(fd) }
    }

    /// A handed-out dmabuf built from `memfd`s, with one plane per entry.
    ///
    /// The descriptors are real; only their kernel object is not a DMA-BUF.
    /// Everything the export reads — size, format, offsets, strides — is what
    /// the builder was given, so geometry is exercised for real.
    fn memfd_dmabuf(width: i32, height: i32, planes: &[(u32, u32)]) -> Dmabuf {
        let mut builder = Dmabuf::builder(
            (width, height),
            Fourcc::Argb8888,
            Modifier::Linear,
            DmabufFlags::empty(),
        );
        for (index, &(offset, stride)) in planes.iter().enumerate() {
            assert!(
                builder.add_plane(memfd("nescope-plane"), index as u32, offset, stride),
                "the builder takes at most {} planes",
                MAX_WINDOW_IPC_PLANES
            );
        }
        builder.build().expect("at least one plane")
    }

    /// The read end of a fresh pipe, as the "sync fd" a test hands back.
    fn pipe_read() -> OwnedFd {
        let mut fds = [0i32; 2];
        // SAFETY: `fds` holds two integers for `pipe2` to fill.
        assert_eq!(
            unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) },
            0,
            "pipe2: {}",
            io::Error::last_os_error()
        );
        // SAFETY: both descriptors were just created for this test.
        let _write = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        unsafe { OwnedFd::from_raw_fd(fds[0]) }
    }

    /// The inode behind a descriptor, so a received descriptor can be matched
    /// to the one that was sent by identity rather than by number.
    fn inode(fd: impl AsFd) -> u64 {
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `stat` is a zeroed `struct stat` for `fstat` to fill, and the
        // descriptor is open for the duration of the call.
        let result = unsafe { libc::fstat(fd.as_fd().as_raw_fd(), &mut stat) };
        assert_eq!(result, 0, "fstat: {}", io::Error::last_os_error());
        stat.st_ino
    }

    fn meta(title: &str) -> WindowMeta {
        WindowMeta {
            title: title.to_owned(),
            role: WindowRole::Regular,
            width: 1280,
            height: 720,
            ..WindowMeta::default()
        }
    }

    fn opened_id(changes: &[CatalogChange]) -> WindowId {
        changes
            .iter()
            .find_map(|change| match change {
                CatalogChange::Opened(info) => Some(info.id),
                _ => None,
            })
            .expect("an Opened")
    }

    #[test]
    fn the_fence_ioctl_number_is_the_one_linux_defines() {
        // `_IOWR('b', 2, struct dma_buf_export_sync_file)`: direction write|read
        // (0b11) in bits 30-31, size 8 in bits 16-29, type 0x62 ('b') in bits
        // 8-15, number 2 in bits 0-7. Verified against `linux/dma-buf.h` with
        // the C preprocessor: 0xc0086202.
        assert_eq!(
            std::mem::size_of::<DmaBufExportSyncFile>(),
            8,
            "the uapi struct is two 32-bit fields"
        );
        assert_eq!(DMA_BUF_IOCTL_EXPORT_SYNC_FILE, 0xC008_6202);
        assert_ne!(
            DMA_BUF_IOCTL_EXPORT_SYNC_FILE, 0x4008_6202,
            "a `_IOW` request is a different ioctl, and the kernel answers it with ENOTTY"
        );
    }

    #[test]
    fn a_buffer_request_starts_export_and_a_cancel_stops_it() {
        let mut state = WindowExportState::new();
        assert!(
            !state.is_requested(1),
            "nothing is exported before a request"
        );

        state.request(1);
        assert!(state.is_requested(1));
        assert!(
            !state.is_requested(2),
            "a request names one window, not every window"
        );
        assert_eq!(
            state.held_seq(1),
            None,
            "a request exports nothing by itself"
        );

        state.cancel(1);
        assert!(!state.is_requested(1), "a cancel stops the export");

        // A window that is requested again is exported again.
        state.request(1);
        assert!(state.is_requested(1));
    }

    #[test]
    fn a_buffer_frame_carries_plane_geometry_and_one_sync_fd() {
        let dmabuf = memfd_dmabuf(1920, 1080, &[(0, 7_680), (8_294_400, 3_840)]);
        let sync = pipe_read();
        let sync_inode = inode(&sync);

        let (frame, fds) = export_dmabuf(3, 9, &dmabuf, |fd| {
            assert!(
                fd >= 0,
                "the fence is exported from a real plane descriptor"
            );
            Ok(sync)
        })
        .expect("a dmabuf with geometry exports");

        assert_eq!(frame.window, 3, "the frame names the window it shows");
        assert_eq!(
            frame.seq, 9,
            "the frame carries the sequence the ack will name"
        );
        assert_eq!((frame.width, frame.height), (1920, 1080));
        assert_eq!(frame.fourcc, Fourcc::Argb8888 as u32);
        assert_eq!(frame.modifier, u64::from(Modifier::Linear));
        assert_eq!(
            frame.planes,
            vec![
                BufferPlane {
                    offset: 0,
                    stride: 7_680
                },
                BufferPlane {
                    offset: 8_294_400,
                    stride: 3_840
                },
            ],
            "each plane's offset and stride reach the wire in plane order"
        );

        assert_eq!(fds.len(), 3, "one descriptor per plane, then the sync fd");
        let plane_inodes: Vec<u64> = dmabuf.handles().map(inode).collect();
        assert_eq!(
            fds[..2].iter().map(inode).collect::<Vec<_>>(),
            plane_inodes,
            "the plane descriptors are duplicates of the buffer's own planes"
        );
        assert_ne!(
            fds[0].as_raw_fd(),
            dmabuf.handles().next().unwrap().as_raw_fd(),
            "a duplicate is a new descriptor onto the same memory"
        );
        assert_eq!(inode(&fds[2]), sync_inode, "the sync fd travels last");
    }

    #[test]
    fn an_ack_releases_the_held_buffer_and_a_cancel_drops_it() {
        let (display, client) = test_display();
        let first = wl_buffer::<(), BufferDispatch>(&display, &client, ());
        let second = wl_buffer::<(), BufferDispatch>(&display, &client, ());
        let mut state = WindowExportState::new();

        state.request(7);
        state.hold(7, 1, first);
        assert!(state.has_hold(7));
        assert_eq!(state.held_seq(7), Some(1));

        // A late ack for an older frame must not release the current one.
        assert!(!state.ack(7, 2));
        assert_eq!(state.held_seq(7), Some(1));

        assert!(state.ack(7, 1), "the ack names the held frame");
        assert!(!state.has_hold(7), "an ack releases the buffer");
        assert!(
            state.is_requested(7),
            "an ack is not a cancel: the window keeps being exported"
        );

        state.hold(7, 2, second);
        state.cancel(7);
        assert!(!state.has_hold(7), "a cancel drops the hold");
        assert!(!state.is_requested(7));

        // A close forgets the window entirely, hold included.
        state.request(8);
        let third = wl_buffer::<(), BufferDispatch>(&display, &client, ());
        state.hold(8, 1, third);
        state.close(8);
        assert!(!state.has_hold(8));
        assert!(!state.is_requested(8));
        assert_eq!(state.held_seq(8), None);
    }

    #[test]
    fn a_hidden_window_loses_its_compositor_source() {
        let (display, client) = test_display();
        let dmabuf = memfd_dmabuf(1280, 720, &[(0, 5_120)]);
        let buffer = wl_buffer::<Dmabuf, BufferDispatch>(&display, &client, dmabuf);
        let plain = wl_buffer::<(), BufferDispatch>(&display, &client, ());

        // A dmabuf with no overlays and a readable fence is a compositor source.
        assert_eq!(
            sources_with(Some(&buffer), false, |_| Ok(pipe_read())),
            CaptureSources::COMPOSITOR
        );
        // Overlays are a second surface tree the window's buffer cannot contain.
        assert_eq!(
            sources_with(Some(&buffer), true, |_| Ok(pipe_read())),
            CaptureSources::NONE
        );
        // A buffer with no exportable fence is not a source, and the refusal
        // carries the kernel's own reason.
        match committed_sources_checked(Some(&buffer), false) {
            Err(SourceRefusal::NoFence(error)) => assert_eq!(
                error.raw_os_error(),
                Some(libc::ENOTTY),
                "a memfd-shaped dmabuf has no fence to export"
            ),
            other => panic!("expected NoFence, got {other:?}"),
        }
        assert_eq!(
            sources_with(Some(&buffer), false, |_| Err(io::Error::from_raw_os_error(
                libc::ENOTTY
            ))),
            CaptureSources::NONE
        );
        // A buffer that is not a DMA-BUF is not a compositor buffer at all.
        assert!(
            matches!(
                committed_sources_checked(Some(&plain), false),
                Err(SourceRefusal::NotDmabuf)
            ),
            "an SHM buffer is not a compositor source"
        );
        // A window with no committed buffer has nothing to show.
        assert!(
            matches!(
                committed_sources_checked(None, false),
                Err(SourceRefusal::NoBuffer)
            ),
            "a window with no buffer is not a compositor source"
        );

        // The catalog keeps the entry and reports the loss exactly once.
        let mut catalog = WindowCatalogState::new();
        let id = opened_id(&catalog.opened(4, meta("Game"), false));
        assert_eq!(
            catalog.set_sources(id, CaptureSources::COMPOSITOR).len(),
            1,
            "promoting a window to a compositor source is one Changed"
        );
        assert_eq!(
            catalog.entries().next().expect("the entry").sources,
            CaptureSources::COMPOSITOR
        );

        let hidden_sources = committed_sources_checked(None, false).unwrap_or(CaptureSources::NONE);
        let hidden = catalog.set_sources(id, hidden_sources);
        match hidden.as_slice() {
            [CatalogChange::Changed(info)] => {
                assert_eq!(info.id, id, "a source change must not mint an id");
                assert!(
                    info.sources.is_empty(),
                    "a hidden window is not a compositor source"
                );
            }
            other => panic!("expected exactly one Changed, got {other:?}"),
        }
        assert!(
            catalog.set_sources(id, hidden_sources).is_empty(),
            "reporting the same sources twice is not a second Changed"
        );
        assert_eq!(
            catalog.entries().count(),
            1,
            "a window with no source keeps its catalog entry"
        );
    }

    #[test]
    fn a_non_dmabuf_or_fenceless_buffer_is_refused() {
        let (display, client) = test_display();
        let plain = wl_buffer::<(), BufferDispatch>(&display, &client, ());
        match export_buffer(1, 1, &plain) {
            Err(ExportError::NotDmabuf) => {}
            other => panic!("a non-dmabuf must be refused, got {other:?}"),
        }

        let dmabuf = memfd_dmabuf(64, 64, &[(0, 256)]);
        let fenceless = wl_buffer::<Dmabuf, BufferDispatch>(&display, &client, dmabuf);
        let error = export_buffer(1, 1, &fenceless)
            .expect_err("a buffer with no exportable fence cannot become a frame");
        assert!(matches!(error, ExportError::NoFence { .. }), "{error:?}");
        assert_eq!(
            errno(&error),
            Some(libc::ENOTTY),
            "a memfd has no dma-buf operations, so the kernel says ENOTTY: {error}"
        );
        assert!(
            error.to_string().contains("no read fence"),
            "the refusal says what is missing: {error}"
        );

        // The ioctl helper is the one place the kernel is asked.
        let raw = memfd("nescope-raw");
        let error = export_sync_file(raw.as_raw_fd()).expect_err("a memfd has no fence");
        assert_eq!(error.raw_os_error(), Some(libc::ENOTTY));
    }

    #[test]
    fn sequence_numbers_are_per_window_and_do_not_go_backwards() {
        let mut state = WindowExportState::new();
        state.request(1);
        state.request(2);

        assert_eq!(state.next_seq(1), 1, "a window's first frame is 1");
        assert_eq!(state.next_seq(1), 2);
        assert_eq!(state.next_seq(2), 1, "each window has its own sequence");
        assert_eq!(state.next_seq(1), 3);

        state.cancel(1);
        state.request(1);
        assert_eq!(
            state.next_seq(1),
            4,
            "cancelling and requesting again must not replay a sequence"
        );
        assert_eq!(
            state.next_seq(2),
            2,
            "one window's frames do not move another's"
        );
    }
}
