//! Exporting a committed window buffer as a DMA-BUF plus a read fence.
//!
//! nescope does not render. It keeps a `Space<Window>` and presents frame
//! callbacks, and the buffer a client commits is already a DMA-BUF. That buffer
//! can be handed to the hub without the compositor ever touching a pixel: the
//! planes are duplicated as descriptors and one read fence is exported from the
//! kernel, and both travel in the [`BufferFrame`]'s ancillary data.
//!
//! # Only a requested window is exported
//!
//! [`WindowExportState`] holds the hub's requests. A commit is exported only
//! when the hub asked for that window (`BufferRequest`) and the window's hold
//! ring is not full. A window nobody asked for costs a catalog record and
//! nothing else.
//!
//! # Backpressure is the ack, not a timer
//!
//! The `wl_buffer` that produced a frame is held until the hub's `BufferAck`
//! arrives. Each window may have [`MAX_HELD_FRAMES`] exported frames
//! unacknowledged at once; once the ring is full, no newer frame is exported
//! until an ack frees a slot. That lets capture run a few frames ahead of the
//! encoder without ever releasing a buffer an importer may still read.
//! `BufferCancel` and window close drop every hold with the request; a refusal
//! that only withdraws the request (an export error, sequence exhaustion) keeps
//! frames already sent, because the hub may still be reading them.
//!
//! # The fence is mandatory
//!
//! A commit is not a completed GPU render. Every frame carries the fd from
//! `DMA_BUF_IOCTL_EXPORT_SYNC_FILE` with `DMA_BUF_SYNC_READ`, and the hub waits
//! on it before importing. A buffer the kernel cannot produce a fence for is
//! not a compositor source: [`WindowExportState::sources_for`] reports why, and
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

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

use nesprotocol::v4::control::CaptureSources;
use nesprotocol::v4::ids::WindowId;
use nesprotocol::v4::window_ipc::{
    BufferFrame, BufferPlane, MAX_WINDOW_IPC_DIMENSION, MAX_WINDOW_IPC_PLANES,
};
use smithay::backend::allocator::Modifier;
use smithay::backend::allocator::dmabuf::Dmabuf;
use smithay::backend::renderer::utils::Buffer;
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
    /// The last source decision per window, and the buffer it was made for.
    ///
    /// Answering "can this window be a compositor source" costs one ioctl, and
    /// most commits cannot change the answer: a damage-only commit keeps the
    /// same buffer, and so does a client that re-attaches the one it is already
    /// showing. One entry per window — a new committed buffer replaces it.
    ///
    /// It lives here rather than beside the catalog because it is per-window
    /// export state: it must be dropped when the window hides or closes, and
    /// when the hub goes away, exactly like a request or a hold.
    probed: HashMap<WindowId, (WlBuffer, CaptureSources)>,
    /// A probe failure the next [`WindowExportState::sources_for`] reports.
    ///
    /// A real `EIO`/`ENOMEM` out of the fence ioctl cannot be produced on
    /// demand, and the policy that depends on it — keep the source, keep the
    /// request, export nothing — is worth a test of its own. One shot: the
    /// answer after the injected failure is the real one.
    #[cfg(test)]
    probe_failure: Option<io::ErrorKind>,
}

/// One window's export bookkeeping.
#[derive(Debug, Default)]
struct WindowExport {
    /// Whether the hub currently wants this window's buffers.
    requested: bool,
    /// The last sequence handed out for this window; 0 before the first.
    next_seq: u32,
    /// Frames the hub has not acknowledged yet, oldest first.
    held: VecDeque<HeldFrame>,
}

/// The most frames one window may have exported and unacknowledged at once.
///
/// Four matches `nescapture`'s capture ring and bounds how far the compositor
/// can run ahead of the hub's encoders. It is a constant, not a knob: a fifth
/// commit waits for an ack rather than growing the ring.
pub const MAX_HELD_FRAMES: usize = 4;

/// One exported frame that is still in the hub's hands.
#[derive(Debug)]
struct HeldFrame {
    /// The sequence the hub must name in its ack.
    seq: u32,
    /// The renderer buffer the frame was exported from.
    ///
    /// This is the hold. A [`Buffer`] is a clone of the renderer's
    /// `Arc<InnerBuffer>`, and `InnerBuffer::drop` is what sends
    /// `wl_buffer.release`; keeping this clone alive is therefore what keeps
    /// the client from being told it may reuse the buffer. A bare `WlBuffer`
    /// clone keeps the protocol object alive but releases nothing on drop,
    /// which is exactly why the raw resource is not enough to hold a frame.
    ///
    /// Deliberately never read: the hold *is* the lifetime anchor, and dropping
    /// it is the release.
    #[allow(dead_code)]
    buffer: Buffer,
}

impl WindowExportState {
    /// No requests, no holds.
    pub fn new() -> Self {
        Self::default()
    }

    /// Make the next [`Self::sources_for`] report a transient probe failure.
    ///
    /// Test-only: a real `EIO`/`ENOMEM` from the fence ioctl is not something a
    /// test can arrange, and the commit path's behaviour under one — keep the
    /// source, keep the request, export nothing — is exactly what must not
    /// regress.
    #[cfg(test)]
    pub fn fail_probe_once(&mut self, kind: io::ErrorKind) {
        self.probe_failure = Some(kind);
    }

    /// Start exporting `window`'s committed buffers.
    ///
    /// Idempotent: a request for a window that is already requested is not a
    /// second request, and does not disturb a hold.
    pub fn request(&mut self, window: WindowId) {
        self.entry(window).requested = true;
    }

    /// Stop exporting `window` and drop every hold for it.
    ///
    /// The sequence counter is kept, so a later request continues from where
    /// this one stopped rather than replaying sequences the hub has seen.
    pub fn cancel(&mut self, window: WindowId) {
        if let Some(export) = self.windows.get_mut(&window) {
            export.requested = false;
            export.held.clear();
        }
    }

    /// Stop exporting `window` but keep every frame the hub may still be reading.
    ///
    /// Only the request is withdrawn: all held buffers stay alive, so a frame
    /// the hub has not acknowledged cannot be released under an importer. This
    /// is the right end for an export the compositor itself refuses (a fence
    /// that went away, an exhausted sequence, a plane that would not duplicate):
    /// the frames already sent are unaffected by the refusal, and the hub may
    /// ack them normally. A real cancellation — `BufferCancel`, window close or
    /// hub death — uses [`cancel`](Self::cancel).
    ///
    /// The sequence counter is kept, exactly as [`cancel`](Self::cancel) keeps
    /// it.
    pub fn cancel_request(&mut self, window: WindowId) {
        if let Some(export) = self.windows.get_mut(&window) {
            export.requested = false;
        }
    }

    /// Release the buffer held for `seq`, if one is.
    ///
    /// Returns whether a hold was released. An ack that names a sequence this
    /// window is not holding — older, newer, already released, or never sent —
    /// is ignored: acting on it would release the wrong buffer. The remaining
    /// holds keep their order.
    pub fn ack(&mut self, window: WindowId, seq: u32) -> bool {
        let Some(export) = self.windows.get_mut(&window) else {
            return false;
        };
        let Some(index) = export.held.iter().position(|held| held.seq == seq) else {
            return false;
        };
        export.held.remove(index);
        true
    }

    /// Whether the hub wants this window's buffers.
    pub fn is_requested(&self, window: WindowId) -> bool {
        self.windows
            .get(&window)
            .is_some_and(|export| export.requested)
    }

    /// Stop exporting every window and drop every hold.
    ///
    /// This is what a hub that goes away must cause: requests would otherwise
    /// keep the export path running against a dead socket, and — worse — a held
    /// [`Buffer`] would never be dropped, so an acked-never frame would pin a
    /// client's buffer and the client could block forever waiting for
    /// `wl_buffer.release`. Sequences are kept, like a per-window cancel: a
    /// window requested again must not replay numbers.
    pub fn cancel_all(&mut self) {
        for export in self.windows.values_mut() {
            export.requested = false;
            export.held.clear();
        }
        // What was learned about a buffer is worthless once nobody is watching
        // it, and the cache holds a `WlBuffer` per window.
        self.probed.clear();
    }

    /// The sequence this window's next frame would carry, if one is available.
    ///
    /// Peek, not reserve: the counter only moves when a frame reaches
    /// [`hold`](Self::hold), so an export the kernel refuses does not burn a
    /// sequence — while a frame that was sent but found the ring full still
    /// consumes its number.
    ///
    /// `None` means this window has used every sequence. Wrapping would name two
    /// frames the same, so the caller stops exporting it rather than reusing
    /// one; that is the one place a hard stop is right.
    pub fn next_seq(&self, window: WindowId) -> Option<u32> {
        self.windows
            .get(&window)
            .map_or(0, |export| export.next_seq)
            .checked_add(1)
    }

    /// Hold `buffer` as the buffer behind the frame numbered `seq`.
    ///
    /// This is also where the sequence is consumed: the counter moves to `seq`,
    /// so nothing at or below it is handed out again — even when the ring is
    /// full and the frame cannot be held, because the caller has already sent
    /// it. Returns whether the frame was held: a full ring refuses the hold
    /// rather than evicting a frame an importer may still read. The commit path
    /// checks [`has_capacity`](Self::has_capacity) first, so a refusal here is a
    /// safety net, not the normal backpressure.
    #[must_use = "a refused hold releases the frame's buffer while the hub may still read it"]
    pub fn hold(&mut self, window: WindowId, seq: u32, buffer: Buffer) -> bool {
        let export = self.entry(window);
        export.next_seq = export.next_seq.max(seq);
        if export.held.len() >= MAX_HELD_FRAMES {
            return false;
        }
        export.held.push_back(HeldFrame { seq, buffer });
        true
    }

    /// The newest sequence this window holds, if any.
    ///
    /// Not read by the commit path; kept beside [`held_seqs`](Self::held_seqs)
    /// as the state's query surface.
    #[allow(dead_code)]
    pub fn held_seq(&self, window: WindowId) -> Option<u32> {
        self.windows
            .get(&window)
            .and_then(|export| export.held.back().map(|held| held.seq))
    }

    /// How many frames this window holds unacknowledged.
    pub fn held_count(&self, window: WindowId) -> usize {
        self.windows
            .get(&window)
            .map_or(0, |export| export.held.len())
    }

    /// Every sequence this window holds unacknowledged, oldest first.
    pub fn held_seqs(&self, window: WindowId) -> Vec<u32> {
        self.windows
            .get(&window)
            .map(|export| export.held.iter().map(|held| held.seq).collect())
            .unwrap_or_default()
    }

    /// Whether this window can export another frame now.
    pub fn has_capacity(&self, window: WindowId) -> bool {
        self.held_count(window) < MAX_HELD_FRAMES
    }

    /// Whether this window's hold ring is full.
    pub fn is_full(&self, window: WindowId) -> bool {
        !self.has_capacity(window)
    }

    /// Whether a frame of this window is waiting for an ack.
    ///
    /// The commit path asks [`has_capacity`](Self::has_capacity) instead; this
    /// stays as the state's query surface and the tests' readable form.
    #[allow(dead_code)]
    pub fn has_hold(&self, window: WindowId) -> bool {
        self.held_count(window) > 0
    }

    /// A window that stopped being presented.
    ///
    /// Deliberately does **not** end any hold. A frame the hub has not
    /// acknowledged is still the hub's to read, and dropping the renderer
    /// `Buffer` here would send `wl_buffer.release` — telling the client it may
    /// draw over a frame somebody is still importing. Holds end on `ack`,
    /// `cancel`, `close` and `cancel_all`, and nowhere else.
    ///
    /// What a hide *does* end is the cached source decision: it describes a
    /// buffer nobody can see any more, and it holds a `WlBuffer` alive.
    ///
    /// The request stays: an X11 client unmaps and remaps on fullscreen and
    /// minimise, and a remap should not need a new request. Returns every
    /// sequence still held, so the caller can say what it is keeping alive.
    pub fn hide(&mut self, window: WindowId) -> Vec<u32> {
        self.probed.remove(&window);
        self.held_seqs(window)
    }

    /// Forget a window entirely: its request, its holds, its sequence and what
    /// was learned about its buffer.
    ///
    /// Called when the window leaves the catalog. A retired id is never handed
    /// out again, so nothing that was counting against it can come back.
    pub fn close(&mut self, window: WindowId) {
        self.windows.remove(&window);
        self.probed.remove(&window);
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
    /// The buffer names no format modifier (`DRM_FORMAT_MOD_INVALID`).
    ///
    /// An implicit modifier is a promise that the buffer's layout is whatever
    /// the kernel picks; an importer cannot map it without a linear layout. It
    /// is refused here, at the same place the export validates everything
    /// else, so a window is never advertised as a source for a buffer the hub
    /// will reject.
    UnknownModifier {
        /// The modifier the buffer reported, as the wire carries it.
        modifier: u64,
    },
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
    /// The planes a buffer describes and the descriptors recovered from it
    /// disagree.
    ///
    /// The wire requires exactly one descriptor per plane plus the fence, so a
    /// frame built from mismatched accessors would be refused by its own codec
    /// at send time — which would drop the hub connection instead of failing
    /// this one frame.
    PlaneCountMismatch {
        /// How many planes the buffer's geometry describes.
        planes: usize,
        /// How many plane descriptors were recovered.
        descriptors: usize,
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
            Self::UnknownModifier { modifier } => write!(
                f,
                "the committed DMA-BUF names no format modifier ({modifier:#018x}); an implicit layout cannot be imported"
            ),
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
            Self::PlaneCountMismatch {
                planes,
                descriptors,
            } => write!(
                f,
                "the committed DMA-BUF describes {planes} planes but {descriptors} plane descriptors were recovered"
            ),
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
    buffer: &Buffer,
) -> Result<(BufferFrame, Vec<OwnedFd>), ExportError> {
    // `Buffer` derefs to the `wl_buffer` the client attached, which is where
    // the dmabuf handler stored the imported `Dmabuf`.
    let dmabuf = get_dmabuf(buffer).map_err(|_| ExportError::NotDmabuf)?;
    export_dmabuf(window, seq, dmabuf, export_sync_file)
}

/// Everything a frame needs from a DMA-BUF's geometry, validated once.
///
/// Both the export and the source decision ask these questions, and they must
/// ask them identically: a window that is `COMPOSITOR` is a window whose export
/// could succeed. Keeping the checks here means neither caller can drift, and
/// there is exactly one place to add the next one.
struct BufferGeometry {
    width: u32,
    height: u32,
    fourcc: u32,
    modifier: u64,
    planes: Vec<BufferPlane>,
}

/// Validate a DMA-BUF's geometry and describe it as the wire wants it.
///
/// No descriptor is duplicated and nothing is sent: this is the shape of a
/// frame, not a frame.
fn buffer_geometry(dmabuf: &Dmabuf) -> Result<BufferGeometry, ExportError> {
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
    // `DRM_FORMAT_MOD_INVALID` is not a layout, and the hub refuses it. The
    // feedback no longer offers it either, so a client that uses one ignored
    // what it was told; refusing here keeps the catalog from promising a
    // source that can never import.
    if format.modifier == Modifier::Invalid {
        return Err(ExportError::UnknownModifier {
            modifier: format.modifier.into(),
        });
    }
    let mut planes = Vec::with_capacity(plane_count);
    for (index, (offset, stride)) in dmabuf.offsets().zip(dmabuf.strides()).enumerate() {
        if stride == 0 {
            return Err(ExportError::ZeroStride { plane: index });
        }
        planes.push(BufferPlane { offset, stride });
    }
    // A dmabuf whose accessors disagreed would describe a frame the wire cannot
    // carry, and the descriptor check below would catch it only at send time.
    if planes.len() != plane_count {
        return Err(ExportError::PlaneCountMismatch {
            planes: plane_count,
            descriptors: planes.len(),
        });
    }

    Ok(BufferGeometry {
        width,
        height,
        // `DrmFourcc` is a `repr(u32)` enum and `DrmModifier` converts to the
        // u64 the wire carries.
        fourcc: format.code as u32,
        modifier: format.modifier.into(),
        planes,
    })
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
    let geometry = buffer_geometry(dmabuf)?;

    // Duplicated, not moved: the client still owns its own descriptors and the
    // kernel gives this process a new number onto the same memory.
    let mut fds = Vec::with_capacity(geometry.planes.len() + 1);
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
    // accessors disagreed would build a frame its own codec refuses at send
    // time — which drops the hub connection instead of failing one frame.
    // Checked, not asserted: a release build must refuse, not abort.
    if fds.len() != geometry.planes.len() {
        return Err(ExportError::PlaneCountMismatch {
            planes: geometry.planes.len(),
            descriptors: fds.len(),
        });
    }
    let Some(sync_source) = fds.first() else {
        return Err(ExportError::NoPlanes);
    };

    // Every plane of one buffer shares a reservation object, so any plane's fd
    // answers the same question. The first is the one the wire's descriptor
    // order already names.
    let sync = fence(sync_source.as_raw_fd()).map_err(fence_error)?;
    fds.push(sync);

    let frame = BufferFrame {
        window,
        seq,
        width: geometry.width,
        height: geometry.height,
        fourcc: geometry.fourcc,
        modifier: geometry.modifier,
        planes: geometry.planes,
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

impl WindowExportState {
    /// The capture sources a window offers after a commit, for the buffer it
    /// just committed.
    ///
    /// 2B1 has one source, and it survives only if the window committed a
    /// DMA-BUF, nothing overlays it, the buffer describes a frame the wire and
    /// an importer can carry, and the kernel can produce a read fence for it.
    /// The fence is exported only to answer that question: the descriptor is
    /// closed immediately and no plane is duplicated, so this is an
    /// availability check, not an export to the hub.
    ///
    /// The refusal is returned rather than folded into an empty source set,
    /// because the reason is what makes a window's absence from a stream
    /// diagnosable: "no source" alone cannot distinguish a client drawing
    /// through SHM from a buffer the kernel will not fence.
    ///
    /// The answer is cached against the buffer, so a commit that does not
    /// change the buffer costs no ioctl; see [`sources_for`](Self::sources_for).
    pub fn sources_for(
        &mut self,
        window: WindowId,
        buffer: Option<&Buffer>,
        has_overlays: bool,
    ) -> Result<CaptureSources, SourceRefusal> {
        // The next question answers `ProbeFailed`, as a transient kernel error
        // would. A test-only seam: see the field's comment.
        #[cfg(test)]
        if let Some(kind) = self.probe_failure.take() {
            return Err(SourceRefusal::ProbeFailed(io::Error::new(
                kind,
                "injected probe failure",
            )));
        }
        // Overlays are not part of the buffer, so they bypass the cache: a
        // subsurface can map or unmap while the same buffer stays attached, and
        // that changes the answer. Checking them costs no ioctl.
        if !has_overlays
            && let Some(buffer) = buffer
            && let Some((probed, sources)) = self.probed.get(&window)
            && *probed == **buffer
        {
            return Ok(*sources);
        }

        let decision = decide(buffer, has_overlays, export_sync_file);
        // Only a positive answer is cached. "Can this buffer be fenced" is a
        // property of the buffer, so `COMPOSITOR` stays true for it — but a
        // refusal can be momentary (`ENOENT` means no fence is reserved *yet*),
        // and remembering one would mark a window sourceless for the life of a
        // buffer the client is still drawing into. Structural refusals (not a
        // DMA-BUF, overlays) cost no ioctl to re-derive, so they lose nothing.
        if let (Ok(sources), Some(buffer)) = (&decision, buffer)
            && !sources.is_empty()
        {
            self.probed.insert(window, ((**buffer).clone(), *sources));
        }
        decision
    }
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
    /// The committed DMA-BUF cannot become a frame: no planes, too many planes,
    /// a zero or oversized size, a zero stride, or a plane/descriptor
    /// disagreement.
    ///
    /// This is [`buffer_geometry`]'s refusal, carried through unchanged so the
    /// source decision and the export refuse for the same reason — a window is
    /// only `COMPOSITOR` when an export could actually succeed.
    Unusable(ExportError),
    /// A second surface tree the window's buffer cannot contain is mapped.
    Overlays,
    /// The kernel says this buffer has no read fence to export (`ENOTTY`,
    /// `EINVAL`, `ENOENT`). The buffer cannot be a source.
    NoFence(io::Error),
    /// The readiness check itself failed (`EIO`, `ENOMEM`, a dead context).
    ///
    /// This says nothing about the buffer, so it is not a source loss: the
    /// caller keeps whatever it last knew and asks again on the next commit.
    /// Treating it as "no fence" would drop a window out of the catalog because
    /// one ioctl hit a transient kernel error.
    ProbeFailed(io::Error),
}

impl fmt::Display for SourceRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoBuffer => write!(f, "it has committed no buffer"),
            Self::NotDmabuf => write!(f, "its committed buffer is not a DMA-BUF"),
            Self::Unusable(error) => write!(f, "it cannot be exported: {error}"),
            Self::Overlays => write!(f, "it has mapped overlays its buffer cannot contain"),
            Self::NoFence(error) => write!(f, "no read fence can be exported for it ({error})"),
            Self::ProbeFailed(error) => {
                write!(f, "its readiness could not be checked ({error})")
            }
        }
    }
}

/// [`decide`] with the fence call injected, for the decision
/// table's tests.
#[cfg(test)]
fn sources_with<F>(buffer: Option<&Buffer>, has_overlays: bool, fence: F) -> CaptureSources
where
    F: FnOnce(RawFd) -> io::Result<OwnedFd>,
{
    decide(buffer, has_overlays, fence).unwrap_or(CaptureSources::NONE)
}

fn decide<F>(
    buffer: Option<&Buffer>,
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
    // Exactly the checks the export makes. A buffer the wire or an importer
    // would refuse is not a source: subscribing to it would mean a stream that
    // never starts, not a delayed one.
    buffer_geometry(dmabuf).map_err(SourceRefusal::Unusable)?;
    let Some(plane) = dmabuf.handles().next() else {
        // `buffer_geometry` already refused a buffer with no planes; keeping
        // this total costs one branch and cannot be reached.
        return Err(SourceRefusal::Unusable(ExportError::NoPlanes));
    };
    // Asking is the only way to know. The descriptor is closed immediately: it
    // exists to answer "can this buffer be fenced?", not to be sent anywhere.
    let fence = fence(plane.as_raw_fd()).map_err(|error| match error.raw_os_error() {
        // Answered, and the answer is "no fence for this buffer".
        Some(libc::ENOTTY) | Some(libc::EINVAL) | Some(libc::ENOENT) => {
            SourceRefusal::NoFence(error)
        }
        // The question could not be asked. Not an answer about the buffer.
        _ => SourceRefusal::ProbeFailed(error),
    })?;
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
/// The renderer [`Buffer`], not a raw `WlBuffer`: the renderer's clone is an
/// `Arc` whose last drop sends `wl_buffer.release`, so holding it is what defers
/// the client's reuse of the buffer. The raw resource survives a release and
/// would not hold anything.
///
/// An X11 window's committed buffer lives on the wl_surface XWayland gave it,
/// so both surface kinds are read the same way.
pub fn committed_buffer(window: &Window) -> Option<Buffer> {
    use smithay::backend::renderer::utils::RendererSurfaceStateUserData;

    let surface = root_surface(window)?;
    with_states(&surface, |states| {
        let state = states.data_map.get::<RendererSurfaceStateUserData>()?;
        let state = state.lock().ok()?;
        state.buffer().cloned()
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
    use std::io::Read;
    use std::os::fd::AsFd;
    use std::os::unix::net::UnixStream;
    use std::sync::Arc;
    use std::time::Duration;

    use nesprotocol::v4::control::WindowRole;
    use smithay::backend::allocator::dmabuf::{Dmabuf, DmabufFlags};
    use smithay::backend::allocator::{Fourcc, Modifier};
    use smithay::reexports::wayland_server::backend::ClientData;
    use smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer;
    use smithay::reexports::wayland_server::{Client, DataInit, Dispatch, Display, Resource};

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

    /// A display, one server-side client, and the client's end of the socket.
    ///
    /// The peer is kept so a test can see the events the compositor sends: a
    /// `wl_buffer.release` is only observable from the client's side.
    fn test_display() -> (Display<BufferDispatch>, Client, UnixStream) {
        let display = Display::<BufferDispatch>::new().expect("a display");
        let (client_socket, peer) = UnixStream::pair().expect("a socketpair");
        let client = display
            .handle()
            .insert_client(client_socket, Arc::new(TestClient))
            .expect("a client");
        (display, client, peer)
    }

    /// One event from the client's end of the socket, if one is waiting.
    ///
    /// The display writes events into the client's socket on `flush_clients`; a
    /// header is enough to name the object and the opcode (`wl_buffer` has one
    /// event, `release`, opcode 0), so any payload is drained and discarded.
    fn next_event(peer: &mut UnixStream) -> Option<(u32, u16)> {
        peer.set_read_timeout(Some(Duration::from_millis(200)))
            .expect("a read timeout");
        let mut header = [0u8; 8];
        match peer.read_exact(&mut header) {
            Ok(()) => {}
            // Nothing was written: either no event at all, or the socket is not
            // readable within the timeout.
            Err(_) => return None,
        }
        let object = u32::from_le_bytes(header[0..4].try_into().expect("four bytes"));
        let word = u32::from_le_bytes(header[4..8].try_into().expect("four bytes"));
        let size = (word >> 16) as usize;
        let opcode = (word & 0xffff) as u16;
        if size > 8 {
            let mut payload = vec![0u8; size - 8];
            peer.read_exact(&mut payload).expect("the event body");
        }
        Some((object, opcode))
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

    /// The renderer's view of a fresh server-side `wl_buffer`.
    ///
    /// This is what the export path holds: the renderer's `Arc<InnerBuffer>`
    /// clone, whose last drop is what sends `wl_buffer.release`.
    fn renderer_buffer<U, D>(display: &Display<BufferDispatch>, client: &Client, data: U) -> Buffer
    where
        U: Send + Sync + 'static,
        D: Dispatch<WlBuffer, U> + 'static,
    {
        Buffer::with_implicit(wl_buffer::<U, D>(display, client, data))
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
        memfd_dmabuf_with(width, height, planes, Modifier::Linear)
    }

    fn memfd_dmabuf_with(
        width: i32,
        height: i32,
        planes: &[(u32, u32)],
        modifier: Modifier,
    ) -> Dmabuf {
        let mut builder = Dmabuf::builder(
            (width, height),
            Fourcc::Argb8888,
            modifier,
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
        let (display, client, _peer) = test_display();
        let mut state = WindowExportState::new();

        state.request(7);
        assert!(state.hold(
            7,
            1,
            renderer_buffer::<(), BufferDispatch>(&display, &client, ()),
        ));
        assert!(state.has_hold(7));
        assert_eq!(state.held_seq(7), Some(1));

        // A late ack for a newer, unknown frame must not release the current
        // one.
        assert!(!state.ack(7, 2));
        assert_eq!(state.held_seq(7), Some(1));

        assert!(state.ack(7, 1), "the ack names the held frame");
        assert!(!state.has_hold(7), "an ack releases the buffer");
        assert!(
            state.is_requested(7),
            "an ack is not a cancel: the window keeps being exported"
        );

        assert!(state.hold(
            7,
            2,
            renderer_buffer::<(), BufferDispatch>(&display, &client, ()),
        ));
        state.cancel(7);
        assert!(!state.has_hold(7), "a cancel drops the hold");
        assert!(!state.is_requested(7));

        // A close forgets the window entirely, holds included.
        state.request(8);
        assert!(state.hold(
            8,
            1,
            renderer_buffer::<(), BufferDispatch>(&display, &client, ()),
        ));
        state.close(8);
        assert!(!state.has_hold(8));
        assert!(!state.is_requested(8));
        assert_eq!(state.held_seq(8), None);

        // A hub that goes away clears every request and hold — a held buffer
        // nobody can ack must not pin a client forever — but keeps sequences.
        state.request(9);
        assert!(state.hold(
            9,
            3,
            renderer_buffer::<(), BufferDispatch>(&display, &client, ()),
        ));
        state.request(10);
        state.cancel_all();
        assert!(!state.is_requested(9) && !state.is_requested(10));
        assert!(!state.has_hold(9), "cancel_all drops held buffers");
        assert_eq!(
            state.next_seq(9),
            Some(4),
            "cancel_all does not rewind a sequence"
        );
        assert_eq!(
            state.next_seq(10),
            Some(1),
            "a window that never sent a frame still starts at 1"
        );
    }

    /// Four frames fit; a fifth is refused, and a refused frame still consumes
    /// its sequence so it can never be handed out again.
    #[test]
    fn the_hold_ring_takes_four_frames_and_refuses_a_fifth() {
        let (display, client, _peer) = test_display();
        let mut state = WindowExportState::new();
        state.request(7);

        for seq in 1..=MAX_HELD_FRAMES as u32 {
            assert_eq!(state.next_seq(7), Some(seq));
            assert!(
                state.hold(
                    7,
                    seq,
                    renderer_buffer::<(), BufferDispatch>(&display, &client, ())
                ),
                "frame {seq} fits in the ring"
            );
        }
        assert_eq!(state.held_count(7), MAX_HELD_FRAMES);
        assert_eq!(state.held_seqs(7), vec![1, 2, 3, 4]);
        assert!(state.is_full(7));
        assert!(!state.has_capacity(7));
        assert_eq!(state.held_seq(7), Some(4), "the newest hold is last");

        let fifth = state.next_seq(7).expect("a fifth sequence is available");
        assert_eq!(fifth, MAX_HELD_FRAMES as u32 + 1);
        assert!(
            !state.hold(
                7,
                fifth,
                renderer_buffer::<(), BufferDispatch>(&display, &client, ())
            ),
            "a fifth unacknowledged frame is refused"
        );
        assert_eq!(state.held_count(7), MAX_HELD_FRAMES);
        assert_eq!(
            state.next_seq(7),
            Some(fifth + 1),
            "a refused frame still consumes its sequence"
        );

        // One ack frees exactly one slot.
        assert!(state.ack(7, 2));
        assert!(state.has_capacity(7));
        assert_eq!(state.held_seqs(7), vec![1, 3, 4]);
    }

    /// An ack names one frame, and only that frame leaves the ring.
    #[test]
    fn an_ack_releases_only_its_own_sequence_in_any_order() {
        let (display, client, _peer) = test_display();
        let mut state = WindowExportState::new();
        state.request(7);
        for seq in 1..=4 {
            assert!(state.hold(
                7,
                seq,
                renderer_buffer::<(), BufferDispatch>(&display, &client, ())
            ));
        }

        assert!(state.ack(7, 3), "the middle frame can be acknowledged");
        assert_eq!(state.held_seqs(7), vec![1, 2, 4]);
        assert!(!state.ack(7, 3), "a duplicate ack is ignored");
        assert!(!state.ack(7, 99), "an unknown ack is ignored");
        assert_eq!(
            state.held_seqs(7),
            vec![1, 2, 4],
            "an ignored ack releases nothing"
        );

        assert!(state.ack(7, 1));
        assert_eq!(state.held_seqs(7), vec![2, 4], "the ring keeps its order");
        assert!(state.ack(7, 4));
        assert!(state.ack(7, 2));
        assert!(state.held_seqs(7).is_empty());
        assert!(
            !state.ack(7, 2),
            "a late ack for a released frame is ignored"
        );
    }

    /// Every way a window can stop exporting drops all of its holds.
    #[test]
    fn cancel_close_and_cancel_all_drop_every_hold() {
        let (display, client, _peer) = test_display();
        let mut state = WindowExportState::new();

        state.request(7);
        for seq in 1..=3 {
            assert!(state.hold(
                7,
                seq,
                renderer_buffer::<(), BufferDispatch>(&display, &client, ())
            ));
        }
        state.cancel(7);
        assert_eq!(state.held_count(7), 0, "a cancel drops every hold");
        assert!(!state.has_hold(7));

        // Sequences continue where the cancel left them, and a close is equally
        // total.
        state.request(7);
        assert_eq!(state.next_seq(7), Some(4));
        for seq in 4..=6 {
            assert!(state.hold(
                7,
                seq,
                renderer_buffer::<(), BufferDispatch>(&display, &client, ())
            ));
        }
        state.close(7);
        assert_eq!(state.held_count(7), 0, "a close drops every hold");

        state.request(8);
        state.request(9);
        for seq in 1..=2 {
            assert!(state.hold(
                8,
                seq,
                renderer_buffer::<(), BufferDispatch>(&display, &client, ())
            ));
            assert!(state.hold(
                9,
                seq,
                renderer_buffer::<(), BufferDispatch>(&display, &client, ())
            ));
        }
        state.cancel_all();
        for window in [8, 9] {
            assert_eq!(
                state.held_count(window),
                0,
                "cancel_all clears window {window}"
            );
        }
    }

    /// A hide ends the source, not the frames the hub may still be reading.
    #[test]
    fn a_hide_keeps_every_held_frame() {
        let (display, client, _peer) = test_display();
        let mut state = WindowExportState::new();
        state.request(7);
        for seq in 1..=4 {
            assert!(state.hold(
                7,
                seq,
                renderer_buffer::<(), BufferDispatch>(&display, &client, ())
            ));
        }

        assert_eq!(state.hide(7), vec![1, 2, 3, 4]);
        assert_eq!(state.held_count(7), 4);
        assert_eq!(state.held_seqs(7), vec![1, 2, 3, 4]);
        assert!(
            state.is_requested(7),
            "hiding is not a cancel: a remap resumes the request"
        );
    }

    /// A cancel must drop the renderer `Buffer`s themselves, not just forget
    /// their sequences: the last drop is what sends `wl_buffer.release`.
    #[test]
    fn a_cancel_drops_every_held_renderer_buffer() {
        let (mut display, client, mut peer) = test_display();
        let mut state = WindowExportState::new();
        state.request(7);

        let mut ids = Vec::new();
        let mut buffers = Vec::new();
        for _ in 0..MAX_HELD_FRAMES {
            let buffer = renderer_buffer::<(), BufferDispatch>(&display, &client, ());
            ids.push(buffer.id().protocol_id());
            buffers.push(buffer);
        }
        for (index, buffer) in buffers.iter().enumerate() {
            assert!(state.hold(7, index as u32 + 1, buffer.clone()));
        }
        // What the renderer surface state does when the client attaches a new
        // buffer: only the holds keep these alive now.
        drop(buffers);
        display.flush_clients().expect("flushes client events");
        for _ in 0..MAX_HELD_FRAMES {
            assert_eq!(
                next_event(&mut peer),
                None,
                "a held renderer buffer defers wl_buffer.release"
            );
        }

        state.cancel(7);
        display.flush_clients().expect("flushes client events");
        let mut released = Vec::new();
        for _ in 0..MAX_HELD_FRAMES {
            released.push(next_event(&mut peer).expect("every held buffer is released"));
        }
        assert_eq!(released.len(), MAX_HELD_FRAMES);
        for id in ids {
            assert!(
                released.contains(&(id, 0)),
                "cancelling must release buffer {id}"
            );
        }
    }

    /// A request-only cancel ends the export but keeps every frame alive; only
    /// an explicit cancel drops the buffers.
    ///
    /// An export refusal is the compositor's own decision, not the hub's
    /// cancellation: the frames already sent are still the hub's to read, so
    /// releasing them here would send `wl_buffer.release` under an importer.
    #[test]
    fn a_request_only_cancel_keeps_holds_and_cancel_still_drops_them() {
        let (mut display, client, mut peer) = test_display();
        let mut state = WindowExportState::new();
        state.request(7);

        let mut ids = Vec::new();
        let mut buffers = Vec::new();
        for _ in 0..MAX_HELD_FRAMES {
            let buffer = renderer_buffer::<(), BufferDispatch>(&display, &client, ());
            ids.push(buffer.id().protocol_id());
            buffers.push(buffer);
        }
        for (index, buffer) in buffers.iter().enumerate() {
            assert!(state.hold(7, index as u32 + 1, buffer.clone()));
        }
        drop(buffers);
        display.flush_clients().expect("flushes client events");
        for _ in 0..MAX_HELD_FRAMES {
            assert_eq!(
                next_event(&mut peer),
                None,
                "a held renderer buffer defers wl_buffer.release"
            );
        }

        state.cancel_request(7);
        assert!(!state.is_requested(7), "the request is withdrawn");
        assert_eq!(
            state.held_count(7),
            MAX_HELD_FRAMES,
            "a request-only cancel keeps every held frame"
        );
        assert_eq!(state.held_seqs(7), vec![1, 2, 3, 4]);
        display.flush_clients().expect("flushes client events");
        for _ in 0..MAX_HELD_FRAMES {
            assert_eq!(
                next_event(&mut peer),
                None,
                "a request-only cancel releases no buffer"
            );
        }

        // The sequences are kept too, so a later request cannot replay one.
        state.request(7);
        assert_eq!(state.next_seq(7), Some(5));

        // A real cancellation is still total.
        state.cancel(7);
        display.flush_clients().expect("flushes client events");
        let mut released = Vec::new();
        for _ in 0..MAX_HELD_FRAMES {
            released.push(next_event(&mut peer).expect("every held buffer is released"));
        }
        for id in ids {
            assert!(
                released.contains(&(id, 0)),
                "an explicit cancel must release buffer {id}"
            );
        }
        assert!(!state.has_hold(7), "an explicit cancel drops every hold");
    }

    /// The hold is the renderer's `Arc`, not the raw resource.
    ///
    /// `wl_buffer.release` is sent from `InnerBuffer::drop`, so the only way to
    /// prove the hold defers it is to drop the renderer's own reference and
    /// watch the client's end of the socket: nothing until the ack, one
    /// `release` after it.
    #[test]
    fn a_held_renderer_buffer_defers_wl_buffer_release() {
        let (mut display, client, mut peer) = test_display();
        let buffer = renderer_buffer::<(), BufferDispatch>(&display, &client, ());
        let id = buffer.id().protocol_id();
        let mut state = WindowExportState::new();

        state.request(7);
        assert!(state.hold(7, 1, buffer.clone()));
        // What Smithay's renderer surface state does when a new buffer is
        // attached: it drops its own reference to the previous one.
        drop(buffer);
        display.flush_clients().expect("flushes client events");
        assert_eq!(
            next_event(&mut peer),
            None,
            "the held renderer buffer defers wl_buffer.release"
        );

        // The ack drops the last reference, which is the release.
        assert!(state.ack(7, 1));
        display.flush_clients().expect("flushes client events");
        assert_eq!(
            next_event(&mut peer),
            Some((id, 0)),
            "dropping the hold releases the client's buffer"
        );
    }

    #[test]
    fn a_hidden_window_loses_its_compositor_source() {
        let (display, client, _peer) = test_display();
        let dmabuf = memfd_dmabuf(1280, 720, &[(0, 5_120)]);
        let buffer = renderer_buffer::<Dmabuf, BufferDispatch>(&display, &client, dmabuf);
        let plain = renderer_buffer::<(), BufferDispatch>(&display, &client, ());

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
        match decide(Some(&buffer), false, export_sync_file) {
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
        // A probe that could not be asked at all is not an answer about the
        // buffer: it must not take the source away.
        assert!(
            matches!(
                decide(Some(&buffer), false, |_| Err(io::Error::from_raw_os_error(
                    libc::EIO
                ))),
                Err(SourceRefusal::ProbeFailed(error)) if error.raw_os_error() == Some(libc::EIO)
            ),
            "a transient probe failure is not source loss"
        );
        // A buffer that is not a DMA-BUF is not a compositor buffer at all.
        assert!(
            matches!(
                decide(Some(&plain), false, export_sync_file),
                Err(SourceRefusal::NotDmabuf)
            ),
            "an SHM buffer is not a compositor source"
        );
        // A window with no committed buffer has nothing to show.
        assert!(
            matches!(
                decide(None, false, export_sync_file),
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

        let hidden_sources = decide(None, false, export_sync_file).unwrap_or(CaptureSources::NONE);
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

    /// A hidden window ends its source, and nothing else.
    ///
    /// The hold is now a real renderer `Buffer`, so dropping it on a hide would
    /// send `wl_buffer.release` for a frame the hub may still be importing.
    #[test]
    fn a_held_frame_survives_a_hidden_window() {
        let (display, client, _peer) = test_display();
        let mut state = WindowExportState::new();

        state.request(7);
        assert!(state.hold(
            7,
            1,
            renderer_buffer::<(), BufferDispatch>(&display, &client, ()),
        ));

        assert_eq!(
            state.hide(7),
            vec![1],
            "a hidden window keeps an unacknowledged frame"
        );
        assert!(state.has_hold(7), "hiding must not release the buffer");
        assert_eq!(state.held_seq(7), Some(1));
        assert!(
            state.is_requested(7),
            "hiding is not a cancel: a remap resumes the request"
        );

        // The ack is what ends it.
        assert!(
            state.ack(7, 1),
            "the ack releases the frame the hub finished with"
        );
        assert!(!state.has_hold(7));
        assert_eq!(
            state.hide(7),
            Vec::<u32>::new(),
            "nothing is left to keep alive"
        );

        // And the other ends a hold may have: a cancel, and a close.
        assert!(state.hold(
            7,
            2,
            renderer_buffer::<(), BufferDispatch>(&display, &client, ()),
        ));
        state.cancel(7);
        assert!(!state.has_hold(7), "a cancel ends the hold");

        state.request(8);
        assert!(state.hold(
            8,
            1,
            renderer_buffer::<(), BufferDispatch>(&display, &client, ()),
        ));
        state.hide(8);
        assert!(state.has_hold(8), "hiding does not end a hold");
        state.close(8);
        assert!(!state.has_hold(8), "a close ends the hold");
        assert_eq!(state.held_seq(8), None);
    }

    /// `sources` claims `COMPOSITOR` only when an export could actually succeed.
    ///
    /// The source decision runs the same geometry check the export does, so a
    /// hub cannot subscribe to a window that would never stream.
    #[test]
    fn a_buffer_that_cannot_be_a_frame_is_not_a_source() {
        let (display, client, _peer) = test_display();

        // Wider than the window IPC can describe.
        let too_wide = renderer_buffer::<Dmabuf, BufferDispatch>(
            &display,
            &client,
            memfd_dmabuf(MAX_WINDOW_IPC_DIMENSION as i32 + 1, 720, &[(0, 4)]),
        );
        assert_eq!(
            sources_with(Some(&too_wide), false, |_| Ok(pipe_read())),
            CaptureSources::NONE,
            "a buffer too large for the wire is not a compositor source"
        );
        assert!(
            matches!(
                decide(Some(&too_wide), false, export_sync_file),
                Err(SourceRefusal::Unusable(ExportError::TooLarge { .. }))
            ),
            "the refusal names the size"
        );
        assert!(
            matches!(
                export_buffer(1, 1, &too_wide),
                Err(ExportError::TooLarge { .. })
            ),
            "and the export refuses it for the same reason"
        );

        // A plane with no rows to read.
        let zero_stride = renderer_buffer::<Dmabuf, BufferDispatch>(
            &display,
            &client,
            memfd_dmabuf(1280, 720, &[(0, 0)]),
        );
        assert_eq!(
            sources_with(Some(&zero_stride), false, |_| Ok(pipe_read())),
            CaptureSources::NONE,
            "a zero-stride plane is not a compositor source"
        );
        assert!(
            matches!(
                decide(Some(&zero_stride), false, export_sync_file),
                Err(SourceRefusal::Unusable(ExportError::ZeroStride { .. }))
            ),
            "the refusal names the stride"
        );
        assert!(
            matches!(
                export_buffer(1, 1, &zero_stride),
                Err(ExportError::ZeroStride { .. })
            ),
            "and the export refuses it for the same reason"
        );

        // A zero-sized buffer describes no picture.
        let empty = renderer_buffer::<Dmabuf, BufferDispatch>(
            &display,
            &client,
            memfd_dmabuf(0, 0, &[(0, 4)]),
        );
        assert!(
            matches!(
                decide(Some(&empty), false, export_sync_file),
                Err(SourceRefusal::Unusable(ExportError::BadSize { .. }))
            ),
            "an empty buffer is not a compositor source"
        );
        assert!(
            matches!(
                export_buffer(1, 1, &empty),
                Err(ExportError::BadSize { .. })
            ),
            "and the export refuses it for the same reason"
        );

        // A buffer that names no modifier is not importable: the feedback
        // offers only LINEAR, and the hub refuses DRM_FORMAT_MOD_INVALID.
        let implicit = renderer_buffer::<Dmabuf, BufferDispatch>(
            &display,
            &client,
            memfd_dmabuf_with(1280, 720, &[(0, 5_120)], Modifier::Invalid),
        );
        assert_eq!(
            sources_with(Some(&implicit), false, |_| Ok(pipe_read())),
            CaptureSources::NONE,
            "an invalid modifier is not a compositor source"
        );
        match decide(Some(&implicit), false, export_sync_file) {
            Err(SourceRefusal::Unusable(ExportError::UnknownModifier { modifier })) => {
                assert_eq!(modifier, u64::from(Modifier::Invalid));
            }
            other => panic!("expected UnknownModifier, got {other:?}"),
        }
        assert!(
            matches!(
                export_buffer(1, 1, &implicit),
                Err(ExportError::UnknownModifier { .. })
            ),
            "the source decision and the export refuse the same buffer for the same reason"
        );
    }

    #[test]
    fn a_non_dmabuf_or_fenceless_buffer_is_refused() {
        let (display, client, _peer) = test_display();
        let plain = renderer_buffer::<(), BufferDispatch>(&display, &client, ());
        match export_buffer(1, 1, &plain) {
            Err(ExportError::NotDmabuf) => {}
            other => panic!("a non-dmabuf must be refused, got {other:?}"),
        }

        let dmabuf = memfd_dmabuf(64, 64, &[(0, 256)]);
        let fenceless = renderer_buffer::<Dmabuf, BufferDispatch>(&display, &client, dmabuf);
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
        let (display, client, _peer) = test_display();
        let mut state = WindowExportState::new();
        state.request(1);
        state.request(2);

        assert_eq!(state.next_seq(1), Some(1), "a window's first frame is 1");
        assert_eq!(
            state.next_seq(1),
            Some(1),
            "peeking does not consume a sequence"
        );

        assert!(state.hold(
            1,
            1,
            renderer_buffer::<(), BufferDispatch>(&display, &client, ()),
        ));
        assert_eq!(
            state.next_seq(1),
            Some(2),
            "a sent frame consumes its sequence"
        );
        assert_eq!(
            state.next_seq(2),
            Some(1),
            "each window has its own sequence"
        );

        assert!(state.hold(
            2,
            1,
            renderer_buffer::<(), BufferDispatch>(&display, &client, ()),
        ));
        assert_eq!(state.next_seq(2), Some(2));

        // Only a frame that was actually sent consumes a sequence: frame 2 of
        // window 1 is the next one either way.
        assert_eq!(state.next_seq(1), Some(2));
        assert!(state.hold(
            1,
            2,
            renderer_buffer::<(), BufferDispatch>(&display, &client, ()),
        ));
        assert!(state.ack(1, 2));

        state.cancel(1);
        state.request(1);
        assert_eq!(
            state.next_seq(1),
            Some(3),
            "cancelling and requesting again must not replay a sent sequence"
        );
        assert_eq!(
            state.next_seq(2),
            Some(2),
            "one window's frames do not move another's"
        );

        // Exhaustion is a stop, not a panic and not a wrap.
        assert!(state.hold(
            1,
            u32::MAX,
            renderer_buffer::<(), BufferDispatch>(&display, &client, ()),
        ));
        assert_eq!(state.next_seq(1), None, "a window cannot reuse a sequence");
    }
}
