//! The host's side of an encode worker.
//!
//! A compositor host can run each session's encoder on its own thread, so one
//! client's GPU wait no longer delays capture or another client. The host loop
//! still owns everything the wire needs — packetisation, FEC, queues and
//! control ordering — and only hands frames over and takes results back.
//!
//! # Why a trait instead of the worker itself
//!
//! The worker owns an image the host imported (`neshub`'s `EncodeWorker` holds
//! an `Arc` of the compositor's stored frame), so it lives beside that store,
//! not in this transport-free crate. `nessession` only needs to know that a
//! session's encoder can accept a capture event without waiting and later
//! answer with one result per event. [`EncodeWorkerHandle`] is that contract;
//! `neshub` implements it over its worker, and the unit tests here implement it
//! with a stub whose completions the test controls.
//!
//! # What the host promises
//!
//! - [`EncodeWorkerHandle::submit`] never waits for an encode. It either takes
//!   the frame, replaces a frame that was still waiting, or refuses the frame
//!   because the worker is gone.
//! - Each submitted frame produces exactly one [`WorkerResult`]: `Encoded`,
//!   `Failed`, or `Released`. A frame that is replaced or still waiting when
//!   the worker stops is `Released`, so the host can drop its hold.
//! - [`EncodeWorkerHandle::shutdown`] stops and joins the worker and returns
//!   every completion that was not taken yet, so destroying a session loses no
//!   frame and leaks no hold. It waits for the encode in flight, which cannot
//!   be interrupted.
//! - [`EncodeWorkerHandle::request_stop`] plus
//!   [`EncodeWorkerHandle::is_finished`] are the same stop with a deadline the
//!   caller chooses: a shutdown that cannot wait for a stuck encode detaches
//!   the worker instead of joining it.
//! - No packetisation, FEC, queue or control-message work happens behind this
//!   trait.

use nesprotocol::v4::ids::WindowId;

use crate::encoder::{CapturedFrame, EncodeError, EncodedFrame, FrameEncoder};

/// What a worker did with one submitted frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerSubmit {
    /// The worker took the frame. It will be encoded unless a newer frame
    /// replaces it first.
    Queued,
    /// The worker took the frame, but a frame that was still waiting for the
    /// encoder was dropped. The dropped frame is returned so the host can
    /// release its hold and acknowledge the compositor buffer.
    Replaced(CapturedFrame),
    /// The worker did not take the frame: it has stopped or is stopping, or
    /// the frame's imported image is no longer available. The frame is
    /// returned still held, so the host's bookkeeping is unchanged.
    Refused(CapturedFrame),
}

/// One frame a worker is done with.
///
/// Every completion ends that session's hold on the frame, including
/// `Encoded` and `Failed`. The host turns each one into an
/// `EncodeReleased` output for its acknowledgement accounting.
#[derive(Debug, PartialEq, Eq)]
pub enum WorkerResult {
    /// The frame was encoded.
    Encoded {
        /// The frame the encode was for.
        frame: CapturedFrame,
        /// The encoder's packets for that frame. Empty when the encoder
        /// produced none — a held keyframe gate, or a frame the store no
        /// longer has — which is still a completed frame.
        encoded: Vec<EncodedFrame>,
    },
    /// The encoder refused or failed the frame.
    Failed {
        /// The frame the encode was for.
        frame: CapturedFrame,
        /// What the encoder reported.
        error: EncodeError,
    },
    /// The frame was dropped without being encoded: a replacement, a stop, or
    /// a panicking encoder's waiting frame.
    Released {
        /// The frame that was released.
        frame: CapturedFrame,
    },
}

impl WorkerResult {
    /// The frame this result is for.
    ///
    /// Every completion ends a session's hold on exactly one frame; the host
    /// uses this to release it without unpacking the payload.
    pub fn frame(&self) -> &CapturedFrame {
        match self {
            Self::Encoded { frame, .. } | Self::Failed { frame, .. } | Self::Released { frame } => {
                frame
            }
        }
    }
}

/// One session's worker, as the host loop sees it.
///
/// Implemented by `neshub`'s encode worker adapter. The host calls these
/// methods only on its own loop; a worker never calls back into the host.
pub trait EncodeWorkerHandle: Send {
    /// Hand one frame to the worker without waiting for an encode.
    ///
    /// Returns [`WorkerSubmit::Replaced`] when a newer frame displaced one
    /// that was waiting, and [`WorkerSubmit::Refused`] when the worker cannot
    /// take this frame at all. In both cases the returned frame is the one the
    /// caller must account for. A refusal is not a queue: the worker never
    /// held the frame, so a host must not report `EncodeQueued` for it.
    fn submit(&self, frame: CapturedFrame) -> WorkerSubmit;

    /// The next finished result, if one is ready.
    ///
    /// Never blocks. `None` means nothing has completed yet (or the worker has
    /// ended and its last result was already taken).
    fn try_result(&self) -> Option<WorkerResult>;

    /// Change the worker's target bitrate.
    ///
    /// The request is applied in submission order with the frames already
    /// queued. An error means the worker is gone; the host then uses its
    /// existing encoder-replacement policy.
    fn set_bitrate_kbps(&self, kbps: u32) -> Result<(), EncodeError>;

    /// Ask the worker for a keyframe at its next opportunity.
    ///
    /// Ordered with queued frames like [`Self::set_bitrate_kbps`].
    fn request_keyframe(&self) -> Result<(), EncodeError>;

    /// Ask the worker to stop, without waiting for it.
    ///
    /// The worker finishes the encode already in flight (if any), releases
    /// the frame that was still waiting, and ends. A submission or control
    /// request after this is refused. What it still held comes back from
    /// [`Self::shutdown`], which is how a caller that can wait collects the
    /// frames; [`Self::is_finished`] is how a caller with a deadline decides
    /// whether it may wait at all.
    fn request_stop(&mut self);

    /// Whether the worker has ended.
    ///
    /// True after a stop, after an encoder panic, or when the thread outlived
    /// a caller that dropped its handle. A caller that sees this may call
    /// [`Self::shutdown`], which then joins immediately and returns every
    /// completion the worker had not delivered.
    ///
    /// False means the worker is still running: it may be inside an encode
    /// that cannot be interrupted, so joining it could take arbitrarily long.
    fn is_finished(&self) -> bool;

    /// Stop the worker and return every result it had not delivered.
    ///
    /// The caller owns those frames and their acknowledgement. The wait is
    /// bounded only by the encode already in flight; a caller with a hard
    /// deadline waits on [`Self::is_finished`] instead and drops a worker that
    /// misses it.
    fn shutdown(&mut self) -> Vec<WorkerResult>;
}

/// Creates one worker per session that the host will run asynchronously.
///
/// The factory receives the encoder the session's [`crate::EncoderFactory`]
/// produced and takes ownership of it. A compositor host installs one with
/// [`crate::HostSession::enable_async_encode`]; a layer host never does, and
/// keeps encoding inside [`crate::HostSession::handle`].
pub trait EncodeWorkerFactory: Send {
    /// Move `encoder` to a new worker for `window`.
    ///
    /// # Errors
    ///
    /// Any refusal from the implementation, for example an operating-system
    /// failure to start the worker thread. The session is then refused and the
    /// encoder is dropped, returning its slot to the factory.
    fn create(
        &mut self,
        encoder: Box<dyn FrameEncoder>,
        window: WindowId,
    ) -> Result<Box<dyn EncodeWorkerHandle>, EncodeError>;
}
