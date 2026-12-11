//! One encode thread per client session.
//!
//! The compositor path encodes on the host loop today: `FrameEncoder::encode`
//! waits for the GPU inside the call, so one slow client delays capture and
//! every other client. This module moves that call to a thread the session
//! owns. The host loop only hands over a capture event and takes completions
//! back; packetisation, FEC, queues and control stay where they are.
//!
//! # One in flight, one pending
//!
//! A worker encodes exactly one frame at a time and keeps at most one newer
//! frame waiting. Capture may run ahead of the encoder (the export ring holds
//! four buffers), but a session must not build a latency queue: when a frame is
//! already waiting and a newer one arrives, the newer replaces the waiting one
//! and the replaced [`EncodeJob`] comes back as [`EncodeSubmit::Replaced`],
//! which the caller drops to release its hold on the imported image. A worker
//! that cannot take a frame at all (stopped, finished, or handed an image for
//! another frame) answers [`EncodeSubmit::Refused`] instead; the two must not
//! be confused, because only a replacement's frame was ever held by the
//! worker. No third frame is ever queued.
//!
//! Replacement never forces a keyframe. The encoder's reference chain only
//! sees frames it actually encodes, and the replaced frame was never part of
//! it, so `frame_seq` in the encoded stream stays contiguous.
//!
//! # Ordering
//!
//! Bitrate and keyframe requests go through the same queue as frames and are
//! applied in the order they were submitted. A request made while an encode is
//! running waits for that encode to finish, exactly as the host loop used to
//! apply it between encodes. A frame replaced by a newer submission moves to
//! the newer submission's position in that order.
//!
//! # Failures and shutdown
//!
//! An [`EncodeError`] is reported as [`EncodeCompletion::Failed`] for the frame
//! it was produced for; the worker keeps running, because retiring a session is
//! host policy. A panic in the encoder is caught at the thread boundary, turned
//! into one [`EncodeError::Failed`] for that frame, and ends the worker: a
//! panicking encoder has no state left to trust, but the process and every
//! other session continue.
//!
//! [`EncodeWorker::stop`] signals the worker, drains completions (so a full
//! completion channel cannot deadlock the join), releases any still-pending
//! frame as [`EncodeCompletion::Released`], and joins. The only wait it cannot
//! bound is the encode already in flight — a synchronous GPU call cannot be
//! interrupted — so callers that must shut down within a deadline use
//! [`EncodeWorker::request_stop`] plus [`EncodeWorker::is_finished`] and drop
//! the worker when the deadline passes; dropping detaches the thread and the
//! worker's own holds are released when it eventually ends.
//!
//! No network, control, queue or FEC work runs on this thread.

// The host wires the worker in Task 4; until then the binary has no caller.
// Every item is exercised by the unit tests, so this is not a place to hide
// untested code.
#![cfg_attr(not(test), allow(dead_code))]

use std::any::Any;
use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use nesprotocol::v4::ids::WindowId;
use nessession::{
    CapturedFrame, EncodeError, EncodeWorkerFactory, EncodeWorkerHandle, EncodedFrame,
    FrameEncoder, WorkerResult, WorkerSubmit,
};
use tokio::sync::Notify;

use super::compositor_import::ImportedWindow;
use super::frame_store::{CompositorFrameStore, StoredFrame};

/// How many completions may wait for the host before the worker blocks.
///
/// A session can only produce one completion per encoded frame, and the host
/// drains them on its own loop; the bound exists so a host that stops reading
/// cannot let a worker grow an unbounded result queue. It is comfortably above
/// the two completions a shutdown can produce (the in-flight frame and the
/// released pending frame).
const COMPLETION_CAPACITY: usize = 8;

/// One frame handed to a worker: the capture event and the image it reads.
///
/// The image is held for the whole encode, so the frame store can release its
/// own entry without freeing pixels an encoder is reading. Dropping an
/// [`EncodeJob`] without encoding it — because it was replaced, or because the
/// worker stopped — releases that hold, which is what lets the caller
/// acknowledge the compositor buffer.
pub struct EncodeJob<F: StoredFrame = ImportedWindow> {
    /// The frame as capture took it. Its `sent_us` is the timestamp the encode
    /// produces packets under; the worker never invents one.
    pub frame: CapturedFrame,
    /// The imported image the encode reads. It must be the image for
    /// `frame.window` and `frame.seq`; [`EncodeWorker::submit`] refuses a job
    /// where it is not.
    pub image: Arc<F>,
}

impl<F: StoredFrame> EncodeJob<F> {
    /// A job for `frame`, read from `image`.
    pub fn new(frame: CapturedFrame, image: Arc<F>) -> Self {
        Self { frame, image }
    }
}

/// What a worker reports back to the host loop.
///
/// `Encoded` and `Failed` name the frame the worker took, so the host can
/// packetise under that frame's timestamp or retire only that session.
/// `Released` names a frame the worker will never encode: the pending frame at
/// shutdown, or the one left waiting by a panicking encoder. Its image was
/// already dropped when this completion was sent, so the host only has to
/// release its own bookkeeping for the frame and acknowledge the buffer.
#[derive(Debug, PartialEq, Eq)]
pub enum EncodeCompletion {
    /// The frame was encoded.
    Encoded {
        /// The frame the encode was for.
        frame: CapturedFrame,
        /// The encoder's packets for that frame. Empty when the encoder
        /// produced none — the keyframe gate holding a delta, or a frame the
        /// store no longer has — which is still a completed frame.
        encoded: Vec<EncodedFrame>,
    },
    /// The encoder refused or failed the frame.
    Failed {
        /// The frame the encode was for.
        frame: CapturedFrame,
        /// What the encoder reported.
        error: EncodeError,
    },
    /// The frame was dropped without being encoded.
    Released {
        /// The frame that was released.
        frame: CapturedFrame,
    },
}

/// The commands a worker applies, in submission order.
enum Command<F: StoredFrame> {
    Encode(EncodeJob<F>),
    SetBitrate(u32),
    RequestKeyframe,
}

/// The work a worker has not taken yet.
struct State<F: StoredFrame> {
    /// Control commands and at most one `Encode`, in submission order.
    queue: VecDeque<Command<F>>,
    /// Set by `stop`/`request_stop`; the worker finishes what it is doing,
    /// releases anything still queued, and exits.
    stop_requested: bool,
    /// Set when the worker thread has ended. A later submission is refused
    /// rather than queued for a thread that will never read it.
    finished: bool,
    /// The first control command the encoder refused, waiting to be reported
    /// to the host on its next control call. A control failure has no frame to
    /// carry it, so it cannot ride the completion channel; without this it
    /// would be a log line only.
    control_error: Option<EncodeError>,
}

impl<F: StoredFrame> State<F> {
    fn new() -> Self {
        Self {
            queue: VecDeque::new(),
            stop_requested: false,
            finished: false,
            control_error: None,
        }
    }

    /// Take the waiting frame, if there is one, leaving control commands in
    /// place.
    ///
    /// There is at most one: every submission replaces the previous one, so a
    /// second frame can never accumulate behind the first.
    fn take_pending(&mut self) -> Option<EncodeJob<F>> {
        let index = self
            .queue
            .iter()
            .position(|command| matches!(command, Command::Encode(_)))?;
        match self.queue.remove(index) {
            Some(Command::Encode(job)) => Some(job),
            _ => None, // `index` named an `Encode`; the queue did not change.
        }
    }
}

/// The state and wakeup a worker and its handle share.
///
/// A mutex and a condvar rather than a channel: `submit` must answer with the
/// frame it replaced immediately, without waiting for the worker to come back
/// for it, and that answer is a property of the pending slot.
struct Shared<F: StoredFrame> {
    state: Mutex<State<F>>,
    wake: Condvar,
}

impl<F: StoredFrame> Shared<F> {
    fn new() -> Self {
        Self {
            state: Mutex::new(State::new()),
            wake: Condvar::new(),
        }
    }

    /// The lock, recovered from a panic in a holder.
    ///
    /// The state is a leaf: a panicking submit or worker cannot leave it in a
    /// shape this module relies on, so a poisoned lock must not wedge every
    /// later command.
    fn lock(&self) -> MutexGuard<'_, State<F>> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The next command, waiting until one arrives or the worker is stopped.
    ///
    /// `None` means stop was requested; queued commands are then left for the
    /// caller to release, never applied or encoded.
    fn next_command(&self) -> Option<Command<F>> {
        let mut state = self.lock();
        loop {
            if state.stop_requested {
                return None;
            }
            if let Some(command) = state.queue.pop_front() {
                return Some(command);
            }
            state = self
                .wake
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    fn stop_requested(&self) -> bool {
        self.lock().stop_requested
    }

    fn finished(&self) -> bool {
        self.lock().finished
    }

    fn take_pending(&self) -> Option<EncodeJob<F>> {
        self.lock().take_pending()
    }

    /// Remember a control failure for the handle's next control call. The
    /// first one wins: a later command cannot make the earlier refusal
    /// disappear.
    fn record_control_error(&self, error: EncodeError) {
        let mut state = self.lock();
        if state.control_error.is_none() {
            state.control_error = Some(error);
        }
    }

    /// Take the control failure the encoder reported, if any.
    fn take_control_error(&self) -> Option<EncodeError> {
        self.lock().control_error.take()
    }
}

/// Marks the shared state finished however the worker thread ends.
///
/// The normal paths release the pending frame explicitly; this guard is for an
/// unexpected panic outside a guarded encoder call. It still **reports** the
/// pending frame as [`EncodeCompletion::Released`] rather than only dropping
/// it: a dead worker must not leave the host's reader count waiting for a
/// release that never arrives, which would keep the compositor buffer
/// unacknowledged.
struct FinishOnDrop<'a, F: StoredFrame> {
    shared: &'a Shared<F>,
    completions: &'a SyncSender<EncodeCompletion>,
    wake: &'a Option<Arc<Notify>>,
}

impl<F: StoredFrame> Drop for FinishOnDrop<'_, F> {
    fn drop(&mut self) {
        let mut state = self.shared.lock();
        state.finished = true;
        let pending = state.take_pending();
        drop(state);
        if let Some(job) = pending {
            // The host owns the ack; it cannot invent one for a frame it was
            // never told about. A full or closed channel still releases the
            // image, because dropping the job does.
            let _ = self
                .completions
                .send(EncodeCompletion::Released { frame: job.frame });
            if let Some(wake) = self.wake {
                wake.notify_one();
            }
        }
        self.shared.wake.notify_all();
    }
}

/// What [`EncodeWorker::submit`] did with one job.
///
/// `Replaced` and `Refused` both hand a job back, but they mean different
/// things. A replaced job had been accepted by the worker and was dropped when
/// a newer frame arrived, so its hold must be acknowledged as released; a
/// refused job was never taken, so the caller only learns that this frame was
/// not encoded. An `Option` could not tell the two apart, which made a stopped
/// worker's refusal look like a replacement.
pub enum EncodeSubmit<F: StoredFrame = ImportedWindow> {
    /// The worker took the job. It will be encoded unless a newer frame
    /// replaces it first.
    Queued,
    /// The worker took the job, dropping and returning the frame that was
    /// still waiting for the encoder.
    Replaced(EncodeJob<F>),
    /// The worker did not take the job: it has stopped or is stopping, or the
    /// job's image is for another frame. The job comes back still held, so the
    /// caller's bookkeeping is unchanged.
    Refused(EncodeJob<F>),
}

/// One session's encoder, running on its own thread.
///
/// The handle is the host-loop side: submissions, control requests and
/// completions. It never blocks on an encode.
pub struct EncodeWorker<F: StoredFrame = ImportedWindow> {
    shared: Arc<Shared<F>>,
    completions: Receiver<EncodeCompletion>,
    /// Taken by `stop`; `None` once joined or detached.
    thread: Option<JoinHandle<()>>,
}

impl<F: StoredFrame + Send + Sync + 'static> EncodeWorker<F> {
    /// Start a worker that owns `encoder` on a dedicated thread.
    ///
    /// `encoder` is the value the session's factory produced — typically the
    /// `Box<dyn FrameEncoder>` from `EncoderFactory::create` — and is moved
    /// here; nothing else may touch it afterwards. [`FrameEncoder`] is `Send`,
    /// and implemented for boxed encoders, so the factory's return type fits
    /// without unwrapping it. An operating-system refusal to create the thread
    /// is returned rather than hidden, because a session without an encode
    /// thread cannot stream.
    ///
    /// # Errors
    ///
    /// [`std::io::Error`] when the thread could not be spawned.
    pub fn spawn<E>(encoder: E) -> std::io::Result<Self>
    where
        E: FrameEncoder + 'static,
    {
        Self::spawn_waking(encoder, None)
    }

    /// The same, raising `wake` for every completion the worker posts.
    ///
    /// The host loop selects on that one signal instead of polling each
    /// worker's channel: a completion that arrives after the loop drained the
    /// last result leaves a permit behind, so the next wait returns
    /// immediately and nothing is lost between two iterations.
    pub fn spawn_waking<E>(encoder: E, wake: Option<Arc<Notify>>) -> std::io::Result<Self>
    where
        E: FrameEncoder + 'static,
    {
        let shared = Arc::new(Shared::new());
        let (sender, completions) = mpsc::sync_channel(COMPLETION_CAPACITY);
        let worker_shared = Arc::clone(&shared);
        let thread = thread::Builder::new()
            .name("neshub-encode".to_owned())
            .spawn(move || run(encoder, worker_shared, sender, wake))?;
        Ok(Self {
            shared,
            completions,
            thread: Some(thread),
        })
    }
}

impl<F: StoredFrame> EncodeWorker<F> {
    /// Hand `job` to the worker.
    ///
    /// The job is encoded unless a newer submission replaces it first.
    /// [`EncodeSubmit::Queued`] means the worker took it.
    /// [`EncodeSubmit::Replaced`] returns the job that was already waiting and
    /// is now dropped; [`EncodeSubmit::Refused`] returns `job` itself because
    /// the worker never took it (it has stopped or been asked to stop). The
    /// caller must drop a returned job to release its image hold, and
    /// acknowledge the frame only in the replaced case — a refusal was never
    /// held by the worker.
    ///
    /// A job whose image is not for its frame's `(window, seq)` is refused the
    /// same way: encoding another picture under this frame's timestamp would
    /// skip a reference the client needs.
    pub fn submit(&self, job: EncodeJob<F>) -> EncodeSubmit<F> {
        if job.frame.window != job.image.window() || job.frame.seq != job.image.seq() {
            tracing::warn!(
                window = job.frame.window,
                seq = job.frame.seq,
                image_window = job.image.window(),
                image_seq = job.image.seq(),
                "refusing an encode job whose image is for another frame"
            );
            return EncodeSubmit::Refused(job);
        }
        let mut state = self.shared.lock();
        if state.stop_requested || state.finished {
            return EncodeSubmit::Refused(job);
        }
        let replaced = state.take_pending();
        state.queue.push_back(Command::Encode(job));
        drop(state);
        self.shared.wake.notify_one();
        match replaced {
            Some(replaced) => EncodeSubmit::Replaced(replaced),
            None => EncodeSubmit::Queued,
        }
    }

    /// The encoder's most recent control-command refusal, if the handle has
    /// not reported it yet.
    ///
    /// A control command is applied on the worker thread, after any encode in
    /// flight, so its failure cannot be the return value of the call that
    /// queued it. It is held here and returned by the next control call, which
    /// is the first point the host can act on it.
    pub fn take_control_error(&self) -> Option<EncodeError> {
        self.shared.take_control_error()
    }

    /// Set this session's target bitrate, in kbit/s.
    ///
    /// Applied in submission order relative to encodes. A request made after
    /// the worker stopped is ignored: there is no encoder left to change.
    pub fn set_bitrate(&self, kbps: u32) {
        self.push(Command::SetBitrate(kbps));
    }

    /// Ask for a keyframe at this encoder's next opportunity.
    ///
    /// Applied in submission order relative to encodes, like
    /// [`Self::set_bitrate`].
    pub fn request_keyframe(&self) {
        self.push(Command::RequestKeyframe);
    }

    fn push(&self, command: Command<F>) {
        let mut state = self.shared.lock();
        if state.stop_requested || state.finished {
            return;
        }
        state.queue.push_back(command);
        drop(state);
        self.shared.wake.notify_one();
    }

    /// The next completion, if one is ready.
    ///
    /// # Errors
    ///
    /// [`TryRecvError::Empty`] when the worker has not finished a frame yet,
    /// [`TryRecvError::Disconnected`] when the worker has ended.
    pub fn try_completion(&self) -> Result<EncodeCompletion, TryRecvError> {
        self.completions.try_recv()
    }

    /// Wait up to `timeout` for the next completion.
    ///
    /// # Errors
    ///
    /// [`RecvTimeoutError::Timeout`] when nothing finished in time,
    /// [`RecvTimeoutError::Disconnected`] when the worker has ended.
    pub fn recv_timeout(&self, timeout: Duration) -> Result<EncodeCompletion, RecvTimeoutError> {
        self.completions.recv_timeout(timeout)
    }

    /// Ask the worker to stop, without waiting for it.
    ///
    /// The worker finishes the encode already in flight (if any), reports it,
    /// releases the pending frame as [`EncodeCompletion::Released`], and ends.
    /// A submission or control request after this is refused.
    pub fn request_stop(&self) {
        let mut state = self.shared.lock();
        state.stop_requested = true;
        drop(state);
        self.shared.wake.notify_all();
    }

    /// Whether the worker thread has ended.
    ///
    /// True after a normal stop, after an encoder panic, or if the thread
    /// outlived a caller that dropped the handle.
    pub fn is_finished(&self) -> bool {
        if self.shared.finished() {
            return true;
        }
        self.thread.as_ref().is_some_and(JoinHandle::is_finished)
    }

    /// Stop the worker and wait for it, returning every completion the caller
    /// had not taken yet.
    ///
    /// Completions are drained while joining so that a full bounded completion
    /// channel cannot deadlock the shutdown. The returned list holds the
    /// in-flight frame's `Encoded`/`Failed` completion, if one was running, and
    /// the `Released` pending frame, if one was waiting; the caller owns the
    /// frames and their acknowledgement.
    ///
    /// The wait is bounded by the encode already in flight; queued frames are
    /// never encoded, and no other work is waited for. A caller with a hard
    /// deadline uses [`Self::request_stop`] and [`Self::is_finished`] instead
    /// and drops a worker that misses it.
    pub fn stop(&mut self) -> Vec<EncodeCompletion> {
        self.request_stop();
        let mut drained = Vec::new();
        if let Some(thread) = self.thread.take() {
            loop {
                match self.completions.recv() {
                    Ok(completion) => drained.push(completion),
                    // The worker ended and dropped its sender.
                    Err(_) => break,
                }
            }
            if thread.join().is_err() {
                tracing::error!("an encode worker's thread panicked outside the encode call");
            }
        }
        drained
    }
}

impl<F: StoredFrame> Drop for EncodeWorker<F> {
    fn drop(&mut self) {
        // Signal and detach rather than join: destroying a session must not
        // wait for a GPU encode that has not returned. The worker exits on its
        // own, and dropping the receiver makes a completion it cannot deliver
        // fail immediately instead of blocking it.
        self.request_stop();
    }
}

/// One session's worker as `nessession` sees it: a handle plus this host's
/// frame store.
///
/// [`EncodeWorker::submit`] needs a hold on the imported image of the frame it
/// is given, and the host loop already imported that image into the store. The
/// dispatch looks it up by the frame's `(window, seq)` at submission time and
/// hands the `Arc` to the worker, which keeps it across the encode. When the
/// image is already gone the frame is refused rather than encoded from the
/// wrong picture. The worker's typed [`EncodeSubmit`] maps one-to-one to
/// [`WorkerSubmit`], so a refusal is never reported as a replacement.
pub struct WorkerDispatch<F: StoredFrame = ImportedWindow> {
    worker: EncodeWorker<F>,
    store: Arc<CompositorFrameStore<F>>,
}
impl<F: StoredFrame> WorkerDispatch<F> {
    /// Wrap `worker` so it holds frames from `store`.
    pub fn new(worker: EncodeWorker<F>, store: Arc<CompositorFrameStore<F>>) -> Self {
        Self { worker, store }
    }
}

impl<F: StoredFrame + Send + Sync + 'static> EncodeWorkerHandle for WorkerDispatch<F> {
    fn submit(&self, frame: CapturedFrame) -> WorkerSubmit {
        let Some(image) = self.store.get_matching(frame.window, frame.seq) else {
            tracing::debug!(
                window = frame.window,
                seq = frame.seq,
                "refusing a frame the store no longer holds"
            );
            return WorkerSubmit::Refused(frame);
        };
        match self.worker.submit(EncodeJob::new(frame, image)) {
            EncodeSubmit::Queued => WorkerSubmit::Queued,
            EncodeSubmit::Replaced(replaced) => WorkerSubmit::Replaced(replaced.frame),
            EncodeSubmit::Refused(refused) => WorkerSubmit::Refused(refused.frame),
        }
    }

    fn try_result(&self) -> Option<WorkerResult> {
        match self.worker.try_completion() {
            Ok(completion) => Some(worker_result(completion)),
            // Empty is not ready; Disconnected is a worker that has ended.
            // Either way there is nothing to take now.
            Err(_) => None,
        }
    }

    fn set_bitrate_kbps(&self, kbps: u32) -> Result<(), EncodeError> {
        // A refusal the encoder reported on the worker thread has no frame to
        // ride; it is returned here instead of being only logged.
        if let Some(error) = self.worker.take_control_error() {
            return Err(error);
        }
        if self.worker.is_finished() {
            return Err(EncodeError::Failed {
                reason: "the encode worker has stopped".to_owned(),
            });
        }
        self.worker.set_bitrate(kbps);
        Ok(())
    }

    fn request_keyframe(&self) -> Result<(), EncodeError> {
        if let Some(error) = self.worker.take_control_error() {
            return Err(error);
        }
        if self.worker.is_finished() {
            return Err(EncodeError::Failed {
                reason: "the encode worker has stopped".to_owned(),
            });
        }
        self.worker.request_keyframe();
        Ok(())
    }

    fn shutdown(&mut self) -> Vec<WorkerResult> {
        self.worker.stop().into_iter().map(worker_result).collect()
    }

    fn request_stop(&mut self) {
        self.worker.request_stop();
    }

    fn is_finished(&self) -> bool {
        // An idle worker waiting for a command is not finished: `request_stop`
        // wakes it, and the deadline is what waits for the thread to notice.
        // A worker inside an encode stays unfinished until the GPU call
        // returns, which is exactly what a caller with a deadline must see
        // instead of joining it.
        self.worker.is_finished()
    }
}

/// The session-layer completion for one worker completion.
fn worker_result(completion: EncodeCompletion) -> WorkerResult {
    match completion {
        EncodeCompletion::Encoded { frame, encoded } => WorkerResult::Encoded { frame, encoded },
        EncodeCompletion::Failed { frame, error } => WorkerResult::Failed { frame, error },
        EncodeCompletion::Released { frame } => WorkerResult::Released { frame },
    }
}

/// Creates workers that read one compositor host's frame store.
///
/// A compositor host installs one of these with `HostSession::enable_async_encode`;
/// each session's encoder then runs on its own thread and the store's imported
/// images are held for exactly as long as an encode reads them.
///
/// Every worker also raises the host's one wake when it posts a completion, so
/// the owner loop can select on encode progress instead of polling.
pub struct WorkerDispatchFactory<F: StoredFrame = ImportedWindow> {
    store: Arc<CompositorFrameStore<F>>,
    /// The host loop's signal that a worker has a completion waiting.
    wake: Arc<Notify>,
}

impl<F: StoredFrame> WorkerDispatchFactory<F> {
    /// A factory whose workers read `store` and raise `wake` when done.
    ///
    /// `wake` is the host's own signal: the loop waits on that one `Arc` and
    /// drains every session, so one session's completion never has to be
    /// attributed to the worker that produced it.
    pub fn new(store: Arc<CompositorFrameStore<F>>, wake: Arc<Notify>) -> Self {
        Self { store, wake }
    }
}

impl<F: StoredFrame + Send + Sync + 'static> EncodeWorkerFactory for WorkerDispatchFactory<F> {
    fn create(
        &mut self,
        encoder: Box<dyn FrameEncoder>,
        window: WindowId,
    ) -> Result<Box<dyn EncodeWorkerHandle>, EncodeError> {
        let worker =
            EncodeWorker::spawn_waking(encoder, Some(Arc::clone(&self.wake))).map_err(|error| {
                // The OS refused a thread. That is a refusal to serve this
                // profile, not an encode that existed and failed.
                EncodeError::Refused {
                    reason: format!(
                        "could not start the encode worker for window {window}: {error}"
                    ),
                }
            })?;
        Ok(Box::new(WorkerDispatch::new(
            worker,
            Arc::clone(&self.store),
        )))
    }
}

/// The worker thread: apply commands until stopped or an encoder panics.
fn run<F, E>(
    mut encoder: E,
    shared: Arc<Shared<F>>,
    completions: SyncSender<EncodeCompletion>,
    wake: Option<Arc<Notify>>,
) where
    F: StoredFrame + Send + Sync + 'static,
    E: FrameEncoder,
{
    let _finish = FinishOnDrop {
        shared: &shared,
        completions: &completions,
        wake: &wake,
    };
    // One place posts a completion, so one place raises the host's wake: after
    // the completion is in its channel, never before (a wake that precedes the
    // result would make the loop drain nothing and wait again).
    let post = |completion: EncodeCompletion| {
        let sent = completions.send(completion).is_ok();
        if let Some(wake) = &wake {
            wake.notify_one();
        }
        sent
    };
    loop {
        let Some(command) = shared.next_command() else {
            break;
        };
        // Stop may have been requested after the command was taken but before
        // it ran: no frame is encoded once the flag is set, and a control
        // request has no encoder worth changing.
        if shared.stop_requested() {
            if let Command::Encode(job) = command {
                let _ = post(EncodeCompletion::Released { frame: job.frame });
            }
            break;
        }
        match command {
            Command::Encode(job) => {
                let EncodeJob { frame, image } = job;
                // The encoder looks the picture up itself, by the frame's
                // `(window, seq)`. This handle is the session's hold on it and
                // stays alive across the whole call, including the GPU wait
                // inside it, so the store can drop its own entry without
                // freeing pixels being read. Dropping it here is this
                // session's release of the frame.
                let result = catch_unwind(AssertUnwindSafe(|| encoder.encode(&frame)));
                drop(image);
                let panicked = result.is_err();
                let completion = match result {
                    Ok(Ok(encoded)) => EncodeCompletion::Encoded { frame, encoded },
                    Ok(Err(error)) => EncodeCompletion::Failed { frame, error },
                    Err(payload) => EncodeCompletion::Failed {
                        frame,
                        error: EncodeError::Failed {
                            reason: format!(
                                "encoder panicked: {}",
                                panic_message(payload.as_ref())
                            ),
                        },
                    },
                };
                if !post(completion) {
                    return;
                }
                if panicked {
                    break;
                }
            }
            Command::SetBitrate(kbps) => {
                match catch_unwind(AssertUnwindSafe(|| encoder.set_bitrate_kbps(kbps))) {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        // No frame to carry this failure. Keep it for the
                        // handle's next control call, which returns it as a
                        // typed error instead of only logging it.
                        tracing::warn!(%error, kbps, "encoder refused a bitrate change");
                        shared.record_control_error(error);
                    }
                    Err(payload) => {
                        // A panicking encoder has no state left to trust: end
                        // the worker like an encode panic. The pending frame is
                        // released below, so the host still gets its ack.
                        tracing::error!(
                            panic = %panic_message(payload.as_ref()),
                            kbps,
                            "encoder panicked applying a bitrate change"
                        );
                        break;
                    }
                }
            }
            Command::RequestKeyframe => {
                match catch_unwind(AssertUnwindSafe(|| encoder.request_keyframe())) {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        tracing::warn!(%error, "encoder refused a keyframe request");
                        shared.record_control_error(error);
                    }
                    Err(payload) => {
                        tracing::error!(
                            panic = %panic_message(payload.as_ref()),
                            "encoder panicked applying a keyframe request"
                        );
                        break;
                    }
                }
            }
        }
    }
    // A frame still waiting when the worker ends is never encoded: hand it
    // back so the host releases its reader and acknowledges the buffer.
    if let Some(job) = shared.take_pending() {
        let _ = post(EncodeCompletion::Released { frame: job.frame });
    }
}

/// The text a panic payload carries, for the one `Failed` completion.
fn panic_message(payload: &(dyn Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|text| (*text).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "no message".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Instant;

    use nesprotocol::v4::ids::WindowId;
    use pf_ash::vk;

    const WINDOW: WindowId = 7;
    /// Long enough for any scheduled thread to make progress, short enough
    /// that a broken worker fails the suite rather than hanging it.
    const WAIT: Duration = Duration::from_secs(5);

    struct TestFrame {
        window: WindowId,
        seq: u32,
        alive: Arc<AtomicBool>,
    }

    impl Drop for TestFrame {
        fn drop(&mut self) {
            self.alive.store(false, Ordering::SeqCst);
        }
    }

    impl StoredFrame for TestFrame {
        fn window(&self) -> WindowId {
            self.window
        }

        fn seq(&self) -> u32 {
            self.seq
        }

        fn width(&self) -> u32 {
            1920
        }

        fn height(&self) -> u32 {
            1080
        }

        fn format(&self) -> vk::Format {
            vk::Format::B8G8R8A8_UNORM
        }
    }

    /// What the stub encoder was asked to do, in order.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Call {
        Encode(u32),
        Bitrate(u32),
        Keyframe,
    }

    /// The stub's state, shared with the test that drives it.
    ///
    /// One mutex and condvar serve both directions: the encoder records calls
    /// and can block inside `encode` until the test releases it, while the test
    /// waits for a call to appear.
    struct StubState {
        calls: Vec<Call>,
        /// The sequence whose encode waits for its release.
        block: Option<u32>,
        /// The sequence whose blocked encode may now return.
        released: Option<u32>,
        /// The sequence whose encode returns an error.
        fail: Option<u32>,
        /// The sequence whose encode panics.
        panic: Option<u32>,
        /// A bitrate command panics instead of returning.
        panic_bitrate: bool,
        /// A keyframe command panics instead of returning.
        panic_keyframe: bool,
        /// Return this error from every control command.
        fail_control: Option<&'static str>,
    }

    struct Stub {
        state: Arc<(Mutex<StubState>, Condvar)>,
    }

    impl Stub {
        fn new() -> Self {
            Self {
                state: Arc::new((
                    Mutex::new(StubState {
                        calls: Vec::new(),
                        block: None,
                        released: None,
                        fail: None,
                        panic: None,
                        panic_bitrate: false,
                        panic_keyframe: false,
                        fail_control: None,
                    }),
                    Condvar::new(),
                )),
            }
        }

        fn blocking(seq: u32) -> Self {
            let stub = Self::new();
            stub.state.0.lock().expect("unpoisoned").block = Some(seq);
            stub
        }

        fn failing(seq: u32) -> Self {
            let stub = Self::new();
            stub.state.0.lock().expect("unpoisoned").fail = Some(seq);
            stub
        }

        fn panicking(seq: u32) -> Self {
            let stub = Self::new();
            stub.state.0.lock().expect("unpoisoned").panic = Some(seq);
            stub
        }

        /// A bitrate command panics; the worker must still release what it had.
        fn panicking_bitrate() -> Self {
            let stub = Self::new();
            stub.state.0.lock().expect("unpoisoned").panic_bitrate = true;
            stub
        }

        /// A keyframe command panics; the worker must still release what it had.
        fn panicking_keyframe() -> Self {
            let stub = Self::new();
            stub.state.0.lock().expect("unpoisoned").panic_keyframe = true;
            stub
        }

        /// Every control command fails with a typed error.
        fn failing_control(reason: &'static str) -> Self {
            let stub = Self::new();
            stub.state.0.lock().expect("unpoisoned").fail_control = Some(reason);
            stub
        }

        fn calls(&self) -> Vec<Call> {
            self.state.0.lock().expect("unpoisoned").calls.clone()
        }

        /// Wait until `call` has been made. The condvar is notified on every
        /// recorded call, so this never polls.
        fn wait_for(&self, call: Call) {
            let (lock, wake) = &*self.state;
            let mut state = lock.lock().expect("unpoisoned");
            while !state.calls.contains(&call) {
                state = wake.wait(state).expect("unpoisoned");
            }
        }

        /// Let the blocked `encode` for `seq` return.
        fn release(&self, seq: u32) {
            let (lock, wake) = &*self.state;
            lock.lock().expect("unpoisoned").released = Some(seq);
            wake.notify_all();
        }
    }

    impl Clone for Stub {
        fn clone(&self) -> Self {
            Self {
                state: Arc::clone(&self.state),
            }
        }
    }

    impl FrameEncoder for Stub {
        fn encode(&mut self, frame: &CapturedFrame) -> Result<Vec<EncodedFrame>, EncodeError> {
            let (lock, wake) = &*self.state;
            let mut state = lock.lock().expect("unpoisoned");
            state.calls.push(Call::Encode(frame.seq));
            wake.notify_all();
            while state.block == Some(frame.seq) && state.released != Some(frame.seq) {
                state = wake.wait(state).expect("unpoisoned");
            }
            if state.panic == Some(frame.seq) {
                drop(state);
                panic!("stub encoder refused frame {}", frame.seq);
            }
            if state.fail == Some(frame.seq) {
                drop(state);
                return Err(EncodeError::Failed {
                    reason: format!("stub failed frame {}", frame.seq),
                });
            }
            drop(state);
            Ok(vec![EncodedFrame {
                data: vec![vec![frame.seq as u8]],
                keyframe: true,
            }])
        }

        fn request_keyframe(&mut self) -> Result<(), EncodeError> {
            let (lock, wake) = &*self.state;
            let mut state = lock.lock().expect("unpoisoned");
            state.calls.push(Call::Keyframe);
            wake.notify_all();
            if state.panic_keyframe {
                drop(state);
                panic!("stub encoder panicked on a keyframe request");
            }
            let fail = state.fail_control;
            drop(state);
            match fail {
                Some(reason) => Err(EncodeError::Failed {
                    reason: reason.to_owned(),
                }),
                None => Ok(()),
            }
        }

        fn set_bitrate_kbps(&mut self, kbps: u32) -> Result<(), EncodeError> {
            let (lock, wake) = &*self.state;
            let mut state = lock.lock().expect("unpoisoned");
            state.calls.push(Call::Bitrate(kbps));
            wake.notify_all();
            if state.panic_bitrate {
                drop(state);
                panic!("stub encoder panicked on a bitrate change");
            }
            let fail = state.fail_control;
            drop(state);
            match fail {
                Some(reason) => Err(EncodeError::Failed {
                    reason: reason.to_owned(),
                }),
                None => Ok(()),
            }
        }
    }

    fn captured(seq: u32) -> CapturedFrame {
        CapturedFrame {
            window: WINDOW,
            seq,
            width: 1920,
            height: 1080,
            sent_us: 1_000_000 + u64::from(seq),
            bytes: Vec::new(),
        }
    }

    /// A frame and the flag that says whether its image is still alive.
    fn frame(seq: u32) -> (Arc<TestFrame>, Arc<AtomicBool>) {
        let alive = Arc::new(AtomicBool::new(true));
        (
            Arc::new(TestFrame {
                window: WINDOW,
                seq,
                alive: Arc::clone(&alive),
            }),
            alive,
        )
    }

    fn job(seq: u32) -> (EncodeJob<TestFrame>, Arc<AtomicBool>) {
        let (image, alive) = frame(seq);
        (EncodeJob::new(captured(seq), image), alive)
    }

    fn worker(stub: &Stub) -> EncodeWorker<TestFrame> {
        EncodeWorker::spawn(stub.clone()).expect("the worker thread starts")
    }

    /// Assert the worker took a job with nothing to replace.
    fn assert_queued(outcome: EncodeSubmit<TestFrame>) {
        assert!(
            matches!(outcome, EncodeSubmit::Queued),
            "the worker should have taken the job"
        );
    }

    /// The job a replacement handed back: the one that was still waiting.
    fn assert_replaced(outcome: EncodeSubmit<TestFrame>) -> EncodeJob<TestFrame> {
        match outcome {
            EncodeSubmit::Replaced(job) => job,
            _ => panic!("the newer submission should replace the pending frame"),
        }
    }

    /// The job a refusal handed back: the one that was never taken.
    fn assert_refused(outcome: EncodeSubmit<TestFrame>) -> EncodeJob<TestFrame> {
        match outcome {
            EncodeSubmit::Refused(job) => job,
            _ => panic!("the worker should have refused the job"),
        }
    }

    fn completion(worker: &EncodeWorker<TestFrame>) -> EncodeCompletion {
        worker
            .recv_timeout(WAIT)
            .expect("a completion arrives before the deadline")
    }

    /// A frame being encoded is held; the next submission waits; the one after
    /// replaces it; and the worker only ever runs one encode.
    #[test]
    fn one_encode_in_flight_and_the_newest_pending_replaces_the_older() {
        let stub = Stub::blocking(1);
        let worker = worker(&stub);

        let (first, first_alive) = job(1);
        assert_queued(worker.submit(first));
        stub.wait_for(Call::Encode(1));
        assert!(
            first_alive.load(Ordering::SeqCst),
            "the in-flight frame's image is held by the encoder"
        );

        let (second, second_alive) = job(2);
        assert_queued(worker.submit(second));
        let (third, third_alive) = job(3);
        let replaced = assert_replaced(worker.submit(third));
        assert_eq!(replaced.frame.seq, 2, "the pending frame came back");
        assert_eq!(
            stub.calls(),
            vec![Call::Encode(1)],
            "only the first frame has been encoded; a second never started"
        );

        drop(replaced);
        assert!(
            !second_alive.load(Ordering::SeqCst),
            "dropping the replaced job releases its image"
        );

        stub.release(1);
        let EncodeCompletion::Encoded { frame: encoded, .. } = completion(&worker) else {
            panic!("the first frame encodes");
        };
        assert_eq!(encoded.seq, 1);
        assert!(
            !first_alive.load(Ordering::SeqCst),
            "the encoder released the image when it finished"
        );

        let EncodeCompletion::Encoded { frame: latest, .. } = completion(&worker) else {
            panic!("the newest pending frame encodes");
        };
        assert_eq!(latest.seq, 3, "the newest submission is the one encoded");
        assert!(
            !third_alive.load(Ordering::SeqCst),
            "the encoded frame's image is released"
        );
        assert_eq!(
            stub.calls(),
            vec![Call::Encode(1), Call::Encode(3)],
            "the replaced frame was never encoded"
        );
        drop(worker);
    }

    /// Control requests and frames are applied in the order they were
    /// submitted, and a replacement takes the position of the newer
    /// submission.
    #[test]
    fn bitrate_and_keyframe_requests_run_in_order_with_encodes() {
        let stub = Stub::blocking(1);
        let worker = worker(&stub);

        let (first, _) = job(1);
        assert_queued(worker.submit(first));
        stub.wait_for(Call::Encode(1));

        // Submitted while frame 1 is in flight: frame 2 waits, the bitrate and
        // keyframe follow it, and frame 3 replaces frame 2 at the newer
        // position, so the bitrate is applied before frame 3.
        let (second, second_alive) = job(2);
        assert_queued(worker.submit(second));
        worker.set_bitrate(250);
        worker.request_keyframe();
        let (third, _) = job(3);
        let replaced = assert_replaced(worker.submit(third));
        assert_eq!(replaced.frame.seq, 2);
        drop(replaced);
        assert!(!second_alive.load(Ordering::SeqCst));

        stub.release(1);
        let EncodeCompletion::Encoded { frame: one, .. } = completion(&worker) else {
            panic!("frame 1 encodes");
        };
        assert_eq!(one.seq, 1);
        let EncodeCompletion::Encoded { frame: three, .. } = completion(&worker) else {
            panic!("frame 3 encodes");
        };
        assert_eq!(three.seq, 3);
        assert_eq!(
            stub.calls(),
            vec![
                Call::Encode(1),
                Call::Bitrate(250),
                Call::Keyframe,
                Call::Encode(3),
            ],
            "commands are applied in submission order, between encodes"
        );
        drop(worker);
    }

    /// An encoder refusal is reported for its frame and the worker keeps
    /// serving the session.
    #[test]
    fn a_failed_encode_reports_its_frame_and_the_worker_continues() {
        let stub = Stub::failing(2);
        let worker = worker(&stub);

        // Each frame finishes before the next is submitted, so the test is
        // about the failure report, not about a replacement race.
        let (first, _) = job(1);
        assert_queued(worker.submit(first));
        let first = completion(&worker);
        assert!(matches!(first, EncodeCompletion::Encoded { frame, .. } if frame.seq == 1));

        let (second, _) = job(2);
        assert_queued(worker.submit(second));
        match completion(&worker) {
            EncodeCompletion::Failed { frame, error } => {
                assert_eq!(frame.seq, 2, "the failure names the frame it was for");
                assert_eq!(
                    error,
                    EncodeError::Failed {
                        reason: "stub failed frame 2".to_owned()
                    }
                );
            }
            other => panic!("expected a failure, got {other:?}"),
        }

        let (third, _) = job(3);
        assert_queued(worker.submit(third));
        let third = completion(&worker);
        assert!(
            matches!(third, EncodeCompletion::Encoded { frame, .. } if frame.seq == 3),
            "a refusal does not retire the worker"
        );
        assert!(
            matches!(
                worker.try_completion(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ),
            "the worker has no further completion ready"
        );
        drop(worker);
    }

    /// A panic is one failure for that frame; the worker then ends, releasing
    /// the frame that was waiting behind it.
    #[test]
    fn a_panicking_encoder_reports_failure_and_stops_the_worker() {
        let stub = Stub::panicking(2);
        // Frame 1 is held so frames 2 (panics) and 3 (waits) are both handed
        // over before either is taken.
        stub.state.0.lock().expect("unpoisoned").block = Some(1);
        let mut worker = worker(&stub);

        let (first, _) = job(1);
        assert_queued(worker.submit(first));
        stub.wait_for(Call::Encode(1));
        // Frame 2 is next and is gated inside its encode, so frame 3 can be
        // submitted while frame 2 runs and is guaranteed to be pending when
        // the panic happens.
        stub.state.0.lock().expect("unpoisoned").block = Some(2);
        let (second, _) = job(2);
        assert_queued(worker.submit(second));
        stub.release(1);
        stub.wait_for(Call::Encode(2));
        let (third, third_alive) = job(3);
        assert_queued(worker.submit(third));
        stub.release(2);

        let EncodeCompletion::Encoded { frame: one, .. } = completion(&worker) else {
            panic!("frame 1 encodes");
        };
        assert_eq!(one.seq, 1);
        let failed = completion(&worker);
        match failed {
            EncodeCompletion::Failed { frame, error } => {
                assert_eq!(frame.seq, 2);
                assert!(
                    matches!(&error, EncodeError::Failed { reason } if reason.contains("panicked")),
                    "the panic is reported as an encoder failure: {error:?}"
                );
            }
            other => panic!("expected a panic report, got {other:?}"),
        }
        let released = completion(&worker);
        match released {
            EncodeCompletion::Released { frame } => assert_eq!(frame.seq, 3),
            other => panic!("expected the pending frame to be released, got {other:?}"),
        }
        assert!(
            !third_alive.load(Ordering::SeqCst),
            "the released pending frame's image is freed"
        );

        let deadline = Instant::now() + WAIT;
        while !worker.is_finished() && Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert!(worker.is_finished(), "a panicking encoder ends the worker");

        let (fourth, fourth_alive) = job(4);
        let refused = assert_refused(worker.submit(fourth));
        assert!(
            fourth_alive.load(Ordering::SeqCst),
            "the refused frame is handed back still held, for ack"
        );
        drop(refused);
        assert_eq!(
            stub.calls(),
            vec![Call::Encode(1), Call::Encode(2)],
            "no frame is encoded after the panic"
        );
        assert!(
            worker.stop().is_empty(),
            "there is nothing left to drain or join"
        );
    }

    /// Drive a control command that panics while one frame is in flight and
    /// another waits. The worker must end like an encode panic, but the
    /// waiting frame must come back as `Released` (not be silently dropped by
    /// `FinishOnDrop`), so the host can acknowledge its compositor buffer.
    fn control_panic_releases_the_pending_frame(
        stub: Stub,
        expected_control: Call,
        apply: impl Fn(&EncodeWorker<TestFrame>),
    ) {
        stub.state.0.lock().expect("unpoisoned").block = Some(1);
        let mut worker = worker(&stub);

        let (first, _) = job(1);
        assert_queued(worker.submit(first));
        stub.wait_for(Call::Encode(1));

        // The control command is queued after the frame that waits, and the
        // newer frame replaces that waiting one, so the panic happens with a
        // frame still pending behind it.
        let (second, second_alive) = job(2);
        assert_queued(worker.submit(second));
        apply(&worker);
        let (third, third_alive) = job(3);
        let replaced = assert_replaced(worker.submit(third));
        drop(replaced);
        assert!(
            !second_alive.load(Ordering::SeqCst),
            "the replaced frame's image is released"
        );

        stub.release(1);

        let EncodeCompletion::Encoded { frame: one, .. } = completion(&worker) else {
            panic!("frame 1 encodes before the control command runs");
        };
        assert_eq!(one.seq, 1);
        let released = completion(&worker);
        match released {
            EncodeCompletion::Released { frame } => {
                assert_eq!(frame.seq, 3, "the pending frame is reported, not dropped");
            }
            other => panic!("expected the pending frame to be released, got {other:?}"),
        }
        assert!(
            !third_alive.load(Ordering::SeqCst),
            "the reported pending frame's image is freed"
        );

        let deadline = Instant::now() + WAIT;
        while !worker.is_finished() && Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert!(
            worker.is_finished(),
            "a control panic ends the worker like an encode panic"
        );
        assert_eq!(
            stub.calls(),
            vec![Call::Encode(1), expected_control],
            "the waiting frame was never encoded after the control panic"
        );

        let (fourth, fourth_alive) = job(4);
        let refused = assert_refused(worker.submit(fourth));
        assert!(fourth_alive.load(Ordering::SeqCst));
        drop(refused);
        assert!(worker.stop().is_empty());
    }

    /// A bitrate panic must not strand the pending frame.
    #[test]
    fn a_bitrate_panic_releases_the_pending_frame_and_ends_the_worker() {
        control_panic_releases_the_pending_frame(
            Stub::panicking_bitrate(),
            Call::Bitrate(500),
            |worker| worker.set_bitrate(500),
        );
    }

    /// A keyframe panic must not strand the pending frame either.
    #[test]
    fn a_keyframe_panic_releases_the_pending_frame_and_ends_the_worker() {
        control_panic_releases_the_pending_frame(
            Stub::panicking_keyframe(),
            Call::Keyframe,
            |worker| worker.request_keyframe(),
        );
    }

    /// A control failure the encoder reports on the worker thread is not only
    /// a log line: the next control call returns it as a typed error, which is
    /// what the session layer's replace/retire policy acts on.
    #[test]
    fn an_encoders_control_failure_is_returned_by_the_next_control_call() {
        let stub = Stub::failing_control("the stub refused a control command");
        let store: Arc<CompositorFrameStore<TestFrame>> = Arc::new(CompositorFrameStore::new());
        store.insert(frame(1).0);
        let mut dispatch = WorkerDispatch::new(worker(&stub), Arc::clone(&store));

        dispatch
            .set_bitrate_kbps(400)
            .expect("the command is queued before the worker sees it");
        stub.wait_for(Call::Bitrate(400));

        // The failure is recorded right after the encoder call returns. A
        // completed encode is the ordered proof that the command was drained.
        assert_eq!(dispatch.submit(captured(1)), WorkerSubmit::Queued);
        assert!(matches!(
            wait_for_dispatch(&dispatch),
            WorkerResult::Encoded { frame, .. } if frame.seq == 1
        ));

        match dispatch.request_keyframe() {
            Err(EncodeError::Failed { reason }) => assert!(
                reason.contains("the stub refused a control command"),
                "the encoder's own error is propagated: {reason}"
            ),
            other => panic!("expected the recorded control failure, got {other:?}"),
        }

        let _ = store.release(WINDOW, 1);
        assert!(dispatch.shutdown().is_empty());
    }

    /// Stopping releases the waiting frame and never encodes it; a frame
    /// submitted afterwards comes straight back.
    #[test]
    fn stop_releases_pending_and_no_frame_is_encoded_afterwards() {
        let stub = Stub::blocking(1);
        let mut worker = worker(&stub);

        let (first, _) = job(1);
        assert_queued(worker.submit(first));
        stub.wait_for(Call::Encode(1));
        let (second, second_alive) = job(2);
        assert_queued(worker.submit(second));
        assert!(
            second_alive.load(Ordering::SeqCst),
            "the pending frame is held while the first encodes"
        );

        // Stop is requested while frame 1 is in flight, so the deterministic
        // question is whether frame 2 is ever encoded after the flag is set.
        worker.request_stop();
        stub.release(1);

        let drained = worker.stop();
        assert!(
            !second_alive.load(Ordering::SeqCst),
            "stop released the pending frame's image"
        );
        assert_eq!(
            drained,
            vec![
                EncodeCompletion::Encoded {
                    frame: captured(1),
                    encoded: vec![EncodedFrame {
                        data: vec![vec![1]],
                        keyframe: true,
                    }],
                },
                EncodeCompletion::Released { frame: captured(2) },
            ],
            "the in-flight frame is reported, then the pending frame is released"
        );
        assert_eq!(
            stub.calls(),
            vec![Call::Encode(1)],
            "the pending frame was never encoded"
        );

        let (third, third_alive) = job(3);
        let refused = assert_refused(worker.submit(third));
        assert!(third_alive.load(Ordering::SeqCst));
        drop(refused);
        assert!(worker.is_finished());
    }

    /// A job whose image is for another sequence is refused rather than
    /// encoded under this frame's timestamp.
    #[test]
    fn a_job_whose_image_is_for_another_frame_is_refused() {
        let stub = Stub::new();
        let mut worker = worker(&stub);

        let (image, _) = frame(2);
        let refused = assert_refused(worker.submit(EncodeJob::new(captured(1), image)));
        assert_eq!(refused.frame.seq, 1);
        assert_eq!(refused.image.seq(), 2);
        assert!(stub.calls().is_empty(), "nothing was encoded");

        let drained = worker.stop();
        assert!(drained.is_empty());
    }

    /// The boxed encoder a factory really returns is movable to the worker and
    /// runs there. This is the path Task 4 takes: `EncoderFactory::create`
    /// yields `Box<dyn FrameEncoder>`, and both the boxed forwarding impl and
    /// the trait's `Send` bound are what make it constructible.
    #[test]
    fn a_factory_produced_boxed_encoder_spawns_and_encodes() {
        use nesprotocol::v4::codec::CODEC_ID_H264;
        use nesprotocol::v4::control::{AUDIO_LAYOUT_STEREO, ClientProfile};
        use nessession::EncoderFactory;

        use super::super::encoded::{CaptureCommands, CaptureFormat, PreEncodedFactory};

        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        enum Command {
            Bitrate(u32),
            Keyframe,
        }

        struct RecordingCommands {
            seen: Arc<Mutex<Vec<Command>>>,
        }

        impl CaptureCommands for RecordingCommands {
            fn request_keyframe(&self) -> Result<(), EncodeError> {
                self.seen
                    .lock()
                    .expect("unpoisoned")
                    .push(Command::Keyframe);
                Ok(())
            }

            fn set_bitrate_kbps(&self, kbps: u32) -> Result<(), EncodeError> {
                self.seen
                    .lock()
                    .expect("unpoisoned")
                    .push(Command::Bitrate(kbps));
                Ok(())
            }
        }

        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut factory = PreEncodedFactory::new(
            WINDOW,
            CODEC_ID_H264,
            CaptureFormat {
                width: 1920,
                height: 1080,
                fps: 60,
                bit_depth: 8,
                chroma: 0,
            },
            RecordingCommands {
                seen: Arc::clone(&seen),
            },
        );
        let slot = factory.slot(WINDOW).expect("the layer carries the window");
        let profile = ClientProfile {
            codec_id: CODEC_ID_H264,
            bit_depth: 8,
            chroma: 0,
            width: 1920,
            height: 1080,
            fps: 60,
            initial_bitrate_kbps: 8_000,
            audio_layouts: AUDIO_LAYOUT_STEREO,
        };
        let encoder: Box<dyn FrameEncoder> = factory
            .create(&profile, WINDOW)
            .expect("the factory makes an encoder for the window");
        let mut worker: EncodeWorker<TestFrame> =
            EncodeWorker::spawn(encoder).expect("the factory's boxed encoder moves to the worker");

        let first = EncodedFrame {
            data: vec![b"factory packet 1".to_vec()],
            keyframe: true,
        };
        slot.publish(1, first.clone());
        let (first_job, _) = job(1);
        assert_queued(worker.submit(first_job));
        let EncodeCompletion::Encoded { frame, encoded } = completion(&worker) else {
            panic!("the factory's boxed encoder reports an encode");
        };
        assert_eq!(frame.seq, 1);
        assert_eq!(encoded, vec![first], "the worker ran the factory's encoder");

        // The box forwards the two post-negotiation calls as well; a second
        // frame proves they were applied before the worker stops.
        worker.set_bitrate(4_500);
        worker.request_keyframe();
        let second = EncodedFrame {
            data: vec![b"factory packet 2".to_vec()],
            keyframe: true,
        };
        slot.publish(2, second.clone());
        let (second_job, _) = job(2);
        assert_queued(worker.submit(second_job));
        let EncodeCompletion::Encoded { frame, encoded } = completion(&worker) else {
            panic!("the boxed encoder encodes the second frame");
        };
        assert_eq!(frame.seq, 2);
        assert_eq!(encoded, vec![second]);
        assert_eq!(
            *seen.lock().expect("unpoisoned"),
            vec![Command::Bitrate(4_500), Command::Keyframe],
            "the Box forwards set_bitrate and request_keyframe"
        );
        assert!(worker.stop().is_empty());
    }

    /// A blocked-forever worker must not make `stop` hold a lock a later
    /// submission needs.
    #[test]
    fn submitting_while_an_encode_runs_does_not_block() {
        let stub = Stub::blocking(1);
        let worker = worker(&stub);
        let (first, _) = job(1);
        assert_queued(worker.submit(first));
        stub.wait_for(Call::Encode(1));

        let started = Instant::now();
        let (second, _) = job(2);
        assert_queued(worker.submit(second));
        worker.set_bitrate(100);
        worker.request_keyframe();
        assert!(
            started.elapsed() < WAIT,
            "submit and control requests never wait for the encode"
        );

        stub.release(1);
        let _ = completion(&worker);
        let _ = completion(&worker);
        drop(worker);
    }

    fn wait_for_dispatch(dispatch: &dyn EncodeWorkerHandle) -> WorkerResult {
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(result) = dispatch.try_result() {
                return result;
            }
            assert!(
                Instant::now() < deadline,
                "a dispatch result arrives before the deadline"
            );
            std::thread::yield_now();
        }
    }

    /// The session-layer handle holds the imported image for the encode and
    /// returns the worker's packets, exactly what `HostSession` consumes.
    #[test]
    fn the_dispatch_hands_the_stored_image_to_the_worker() {
        let store: Arc<CompositorFrameStore<TestFrame>> = Arc::new(CompositorFrameStore::new());
        let (image, alive) = frame(1);
        store.insert(Arc::clone(&image));
        drop(image);
        let mut dispatch = WorkerDispatch::new(worker(&Stub::new()), Arc::clone(&store));

        assert_eq!(
            dispatch.submit(captured(1)),
            WorkerSubmit::Queued,
            "a stored frame is handed to the worker"
        );
        let result = wait_for_dispatch(&dispatch);
        match result {
            WorkerResult::Encoded { frame, encoded } => {
                assert_eq!(frame.seq, 1);
                assert_eq!(encoded[0].data, vec![vec![1u8]]);
            }
            other => panic!("expected an encode, got {other:?}"),
        }
        assert!(
            alive.load(Ordering::SeqCst),
            "the store's own handle still keeps the image"
        );
        drop(store.release(WINDOW, 1));
        assert!(
            !alive.load(Ordering::SeqCst),
            "with the worker done and the store entry gone, the image is freed"
        );
        assert!(dispatch.shutdown().is_empty());
    }

    /// A worker whose image is gone refuses the frame, so the host
    /// acknowledges it instead of encoding another picture.
    #[test]
    fn a_frame_without_a_stored_image_is_refused() {
        let store: Arc<CompositorFrameStore<TestFrame>> = Arc::new(CompositorFrameStore::new());
        let mut dispatch = WorkerDispatch::new(worker(&Stub::new()), store);

        assert_eq!(
            dispatch.submit(captured(1)),
            WorkerSubmit::Refused(captured(1)),
            "no stored image means no encode"
        );
        assert!(dispatch.try_result().is_none(), "nothing was encoded");
        assert!(dispatch.shutdown().is_empty());
    }

    /// A stopped or finished worker refuses a frame the store still holds.
    ///
    /// The dispatch must report a refusal, not a replacement: nothing was
    /// waiting behind it, and claiming a replacement would acknowledge a frame
    /// the session never took while dropping the refused one silently.
    #[test]
    fn a_stopped_or_finished_worker_refuses_a_stored_frame() {
        let store: Arc<CompositorFrameStore<TestFrame>> = Arc::new(CompositorFrameStore::new());
        let (first, _) = frame(1);
        let (second, _) = frame(2);
        store.insert(first);
        store.insert(second);

        let stopped = worker(&Stub::new());
        stopped.request_stop();
        let mut stopped = WorkerDispatch::new(stopped, Arc::clone(&store));
        assert_eq!(
            stopped.submit(captured(1)),
            WorkerSubmit::Refused(captured(1)),
            "a worker asked to stop never took the frame"
        );
        assert!(stopped.try_result().is_none(), "nothing was encoded");
        assert!(stopped.shutdown().is_empty());

        let mut finished = worker(&Stub::new());
        assert!(finished.stop().is_empty());
        let mut finished = WorkerDispatch::new(finished, Arc::clone(&store));
        assert_eq!(
            finished.submit(captured(2)),
            WorkerSubmit::Refused(captured(2)),
            "a joined worker never took the frame"
        );
        assert!(finished.shutdown().is_empty());
    }

    /// Stopping a dispatch drains the in-flight result and releases the frame
    /// that was still waiting, so a session close loses nothing.
    #[test]
    fn shutdown_returns_the_frames_the_worker_still_held() {
        let stub = Stub::blocking(1);
        let store: Arc<CompositorFrameStore<TestFrame>> = Arc::new(CompositorFrameStore::new());
        let (first, first_alive) = frame(1);
        let (second, second_alive) = frame(2);
        store.insert(Arc::clone(&first));
        store.insert(Arc::clone(&second));
        drop((first, second));
        let mut dispatch = WorkerDispatch::new(worker(&stub), Arc::clone(&store));

        assert_eq!(dispatch.submit(captured(1)), WorkerSubmit::Queued);
        stub.wait_for(Call::Encode(1));
        assert_eq!(dispatch.submit(captured(2)), WorkerSubmit::Queued);
        stub.release(1);

        let drained = dispatch.shutdown();
        assert_eq!(
            drained,
            vec![
                WorkerResult::Encoded {
                    frame: captured(1),
                    encoded: vec![EncodedFrame {
                        data: vec![vec![1]],
                        keyframe: true,
                    }],
                },
                WorkerResult::Released { frame: captured(2) },
            ],
            "the in-flight frame is reported, then the waiting frame is released"
        );

        drop(store.release(WINDOW, 1));
        drop(store.release(WINDOW, 2));
        assert!(!first_alive.load(Ordering::SeqCst));
        assert!(
            !second_alive.load(Ordering::SeqCst),
            "the replaced frame's image is freed with its release"
        );
    }

    /// A stopped dispatch reports whether its thread has really ended, so a
    /// deadline-based shutdown can tell "finished, drain it" from "still inside
    /// an encode, abandon it".
    #[test]
    fn a_stopped_dispatch_reports_finished_only_after_the_encode_returns() {
        let stub = Stub::blocking(1);
        let store: Arc<CompositorFrameStore<TestFrame>> = Arc::new(CompositorFrameStore::new());
        store.insert(frame(1).0);
        store.insert(frame(2).0);
        let mut dispatch = WorkerDispatch::new(worker(&stub), Arc::clone(&store));

        assert_eq!(dispatch.submit(captured(1)), WorkerSubmit::Queued);
        stub.wait_for(Call::Encode(1));
        assert_eq!(dispatch.submit(captured(2)), WorkerSubmit::Queued);
        assert!(
            !dispatch.is_finished(),
            "a worker encoding a frame has not finished"
        );

        dispatch.request_stop();
        // The worker is gated inside `encode`, so a stop request cannot end
        // it: give the thread a moment to notice the request and confirm it is
        // still running.
        std::thread::sleep(Duration::from_millis(20));
        assert!(
            !dispatch.is_finished(),
            "the stop request cannot interrupt the encode in flight"
        );

        stub.release(1);
        let deadline = Instant::now() + WAIT;
        while !dispatch.is_finished() && Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert!(
            dispatch.is_finished(),
            "once the encode returns, the stop takes effect and the thread ends"
        );

        // Joining now cannot wait: the thread has ended, and everything it had
        // not delivered comes back here.
        let drained = dispatch.shutdown();
        assert_eq!(
            drained,
            vec![
                WorkerResult::Encoded {
                    frame: captured(1),
                    encoded: vec![EncodedFrame {
                        data: vec![vec![1]],
                        keyframe: true,
                    }],
                },
                WorkerResult::Released { frame: captured(2) },
            ],
            "the finished worker's encode and its released pending frame"
        );
        drop(store.release(WINDOW, 1));
        drop(store.release(WINDOW, 2));
    }

    /// The factory is what a compositor host installs; the handle it returns
    /// is driven exactly like a directly built dispatch.
    #[test]
    fn the_dispatch_factory_starts_a_worker_the_host_can_drive() {
        let store: Arc<CompositorFrameStore<TestFrame>> = Arc::new(CompositorFrameStore::new());
        store.insert(frame(1).0);
        let mut factory = WorkerDispatchFactory::new(Arc::clone(&store), Arc::new(Notify::new()));
        let mut dispatch: Box<dyn EncodeWorkerHandle> = factory
            .create(Box::new(Stub::new()), WINDOW)
            .expect("the factory starts a worker");

        assert_eq!(dispatch.submit(captured(1)), WorkerSubmit::Queued);
        let result = wait_for_dispatch(dispatch.as_ref());
        assert!(matches!(result, WorkerResult::Encoded { frame, .. } if frame.seq == 1));
        assert!(dispatch.shutdown().is_empty());
    }
}
