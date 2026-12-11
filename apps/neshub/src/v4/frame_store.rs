//! The compositor's imported frames, waiting for the client encoders.
//!
//! nescope exports a committed buffer per window and holds it until the hub
//! acknowledges the frame. With the export ring it may have up to four frames
//! in flight for one window at once, so the hub keeps every imported frame by
//! `(window, seq)` until its readers are done with it. Several sequences of one
//! window therefore coexist: releasing one neither substitutes nor frees the
//! other.
//!
//! # The sequence is part of the key
//!
//! A session encodes frame `N` because the host handed it capture event `N`.
//! If the store had already released `N`, the encoder must produce nothing:
//! packetising another picture under `N`'s timestamp would skip a reference
//! frame the client needs. [`CompositorFrameStore::get_matching`] therefore
//! answers only for the exact `(window, seq)` it was asked about, never "the
//! newest one".
//!
//! # The frame is shared, not moved
//!
//! One imported image is read by every client's encoder, and an encode holds it
//! for the whole call. [`CompositorFrameStore::release`] drops the store's entry
//! but must not destroy an image an encoder is reading, so the store and each
//! in-flight encode hold the same `Arc`; the image is freed when the last of
//! them is done with it.

// The store is what the host imports into and the encoders read; Task 8 wires
// both sides, so these items have callers in the binary.
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use nesprotocol::v4::ids::WindowId;
use pf_ash::vk;

use super::compositor_import::ImportedWindow;

/// A frame the store can hold: an image, and the window and sequence it is.
///
/// The store does not care what the pixels are — only which window and frame
/// they belong to, and what picture they are, so a profile can be checked
/// against them. `ImportedWindow` is the production implementation; the unit
/// tests use a stand-in so the store and the encoder pool can be exercised
/// without a GPU.
#[allow(dead_code)] // Task 8: the frame path is the store's only producer.
pub trait StoredFrame {
    /// The window the frame shows.
    fn window(&self) -> WindowId;
    /// The per-window sequence the compositor exported it with.
    fn seq(&self) -> u32;
    /// Buffer width in pixels.
    fn width(&self) -> u32;
    /// Buffer height in pixels.
    fn height(&self) -> u32;
    /// The Vulkan format the pixels are in.
    fn format(&self) -> vk::Format;
}

#[allow(dead_code)] // Task 8: the frame path is the store's only producer.
impl StoredFrame for ImportedWindow {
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
        self.format
    }
}

/// The picture one stored frame holds: size and pixel format.
///
/// A negotiated profile promises a picture, and the encoder is made for the
/// picture the compositor actually committed. Both are compared as this value,
/// so a refusal can name what differed.
#[allow(dead_code)] // Task 8: read by the pool that the host constructs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FramePicture {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// The Vulkan format the pixels are in.
    pub format: vk::Format,
}

#[allow(dead_code)] // Task 8: read by the pool that the host constructs.
impl FramePicture {
    /// The picture `frame` holds.
    pub fn of<F: StoredFrame + ?Sized>(frame: &F) -> Self {
        Self {
            width: frame.width(),
            height: frame.height(),
            format: frame.format(),
        }
    }
}

impl std::fmt::Display for FramePicture {
    /// `1920x1080 B8G8R8A8_UNORM`: size and layout together, for a refusal
    /// that has to name the picture a client asked for and the one the
    /// compositor actually committed.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}x{} {:?}", self.width, self.height, self.format)
    }
}

/// The imported frames, keyed by window and the sequence they were exported as.
///
/// Cloning is not allowed: one store is shared by the host that imports and the
/// encoders that read, through an `Arc`.
pub struct CompositorFrameStore<F: StoredFrame = ImportedWindow> {
    #[allow(dead_code)] // Task 8: the frame path is the store's only producer.
    frames: Mutex<BTreeMap<(WindowId, u32), Arc<F>>>,
}

impl<F: StoredFrame> Default for CompositorFrameStore<F> {
    fn default() -> Self {
        Self {
            frames: Mutex::new(BTreeMap::new()),
        }
    }
}

#[allow(dead_code)] // Task 8: `insert`/`release` are its calls; the rest waits with them.
impl<F: StoredFrame> CompositorFrameStore<F> {
    /// An empty store: no window has a frame yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Publish `frame` for exactly its `(window, seq)`.
    ///
    /// Returns whether it was stored. A duplicate sequence for the same window
    /// is refused and the frame already stored stays: the compositor never
    /// reuses a sequence, so a second frame with the same number is a repeat of
    /// a frame the store already has, not a replacement. A different sequence,
    /// older or newer, is kept alongside the others.
    pub fn insert(&self, frame: Arc<F>) -> bool {
        let key = (frame.window(), frame.seq());
        let mut frames = self.lock();
        if frames.contains_key(&key) {
            false
        } else {
            frames.insert(key, frame);
            true
        }
    }

    /// Forget exactly `(window, seq)`, handing back the store's handle.
    ///
    /// The image itself lives on while any encoder still holds an `Arc` to it.
    /// A sequence that was already released, or never stored, is `None`, which
    /// is not an error: a frame may be released twice by callers racing to
    /// finish with it, and the second release is harmless.
    pub fn release(&self, window: WindowId, seq: u32) -> Option<Arc<F>> {
        self.lock().remove(&(window, seq))
    }

    /// Forget every frame for `window`, handing back the store's handles.
    ///
    /// Used when the compositor closes a window or the window loses its
    /// producer: every sequence the store still holds is released, and a later
    /// frame for the same id starts from a clean store. The frames are returned
    /// in sequence order; their images are freed as soon as the last encode
    /// reading each one is done. A window with no frame returns an empty list,
    /// which is not an error — a close may arrive before any buffer did.
    pub fn remove(&self, window: WindowId) -> Vec<Arc<F>> {
        let mut frames = self.lock();
        let keys: Vec<(WindowId, u32)> = frames
            .range((window, 0)..=(window, u32::MAX))
            .map(|(key, _)| *key)
            .collect();
        keys.into_iter()
            .filter_map(|key| frames.remove(&key))
            .collect()
    }

    /// Forget every window's frame.
    ///
    /// Used when the compositor that produced them restarts: its window ids
    /// and per-window sequences start again at 1, and the store must not carry
    /// the old session's images into the new one. Dropping the entries frees
    /// each image as soon as the last encode reading it is done.
    pub fn clear(&self) {
        self.lock().clear();
    }

    /// The frame for exactly `(window, seq)`, or `None`.
    ///
    /// `None` means the store holds no such frame: nothing was imported for
    /// that window yet, or the entry has already been released. Either way an
    /// encoder must produce no packets for the event rather than encode a
    /// different picture under its timestamp.
    pub fn get_matching(&self, window: WindowId, seq: u32) -> Option<Arc<F>> {
        self.lock().get(&(window, seq)).map(Arc::clone)
    }

    /// The picture of the window's newest stored frame, or `None` if it has
    /// none.
    ///
    /// Used when an encoder is created, before any frame is encoded: a profile
    /// that names a different picture cannot be encoded from this window. The
    /// newest sequence is the window's current picture even when older
    /// sequences are still held for in-flight encodes.
    pub fn picture(&self, window: WindowId) -> Option<FramePicture> {
        self.lock()
            .range((window, 0)..=(window, u32::MAX))
            .next_back()
            .map(|(_, frame)| FramePicture::of(frame.as_ref()))
    }

    /// The lock, recovered from a panic in a holder.
    ///
    /// The map is a leaf: a panicking insert or lookup cannot leave it in a
    /// state this module relies on, so a poisoned lock must not wedge every
    /// later frame.
    fn lock(&self) -> MutexGuard<'_, BTreeMap<(WindowId, u32), Arc<F>>> {
        self.frames
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct TestFrame {
        window: WindowId,
        seq: u32,
        width: u32,
        height: u32,
        format: vk::Format,
        /// Set when this frame is dropped, so a test can see when its image is
        /// freed.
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
            self.width
        }

        fn height(&self) -> u32 {
            self.height
        }

        fn format(&self) -> vk::Format {
            self.format
        }
    }

    fn frame(window: WindowId, seq: u32) -> Arc<TestFrame> {
        Arc::new(TestFrame {
            window,
            seq,
            width: 1920,
            height: 1080,
            format: vk::Format::B8G8R8A8_UNORM,
            alive: Arc::new(AtomicBool::new(true)),
        })
    }

    /// The export ring can have several frames of one window in flight, so the
    /// store holds every sequence at once rather than one latest cell.
    #[test]
    fn sequences_of_one_window_coexist() {
        let store: CompositorFrameStore<TestFrame> = CompositorFrameStore::new();
        let first = frame(1, 5);
        let second = frame(1, 6);
        assert!(store.insert(Arc::clone(&first)));
        assert!(store.insert(Arc::clone(&second)));

        let stored_first = store.get_matching(1, 5).expect("sequence 5 is stored");
        let stored_second = store.get_matching(1, 6).expect("sequence 6 is stored");
        assert!(Arc::ptr_eq(&first, &stored_first));
        assert!(Arc::ptr_eq(&second, &stored_second));
    }

    /// The lookup uses the whole key: a sequence stored for one window is never
    /// served for another, and an unexported sequence answers nothing.
    #[test]
    fn a_frame_lookup_uses_window_and_sequence() {
        let store: CompositorFrameStore<TestFrame> = CompositorFrameStore::new();
        store.insert(frame(1, 5));
        store.insert(frame(2, 7));

        assert!(store.get_matching(1, 5).is_some(), "window 1, seq 5");
        assert!(store.get_matching(2, 7).is_some(), "window 2, seq 7");
        assert!(
            store.get_matching(1, 7).is_none(),
            "window 1 never exported sequence 7"
        );
        assert!(
            store.get_matching(2, 5).is_none(),
            "window 2 never exported sequence 5"
        );
        assert!(
            store.get_matching(3, 5).is_none(),
            "a window with no frame answers nothing"
        );
    }

    /// Releasing one sequence removes exactly that entry; the other sequence
    /// stays readable, and the released image lives while the caller holds the
    /// handle it got back.
    #[test]
    fn releasing_one_sequence_keeps_the_other_and_its_image() {
        let store: CompositorFrameStore<TestFrame> = CompositorFrameStore::new();
        let first = frame(1, 5);
        let second = frame(1, 6);
        let first_alive = Arc::clone(&first.alive);
        let second_alive = Arc::clone(&second.alive);
        store.insert(Arc::clone(&first));
        store.insert(Arc::clone(&second));
        drop(first);
        drop(second);

        let released = store.release(1, 5).expect("sequence 5 was stored");
        assert!(
            store.get_matching(1, 5).is_none(),
            "the released sequence is gone"
        );
        assert!(
            store.get_matching(1, 6).is_some(),
            "the other sequence is untouched"
        );
        assert!(
            first_alive.load(Ordering::SeqCst),
            "the released frame's handle keeps its image alive"
        );
        assert!(
            second_alive.load(Ordering::SeqCst),
            "releasing one sequence does not free the other"
        );

        drop(released);
        assert!(
            !first_alive.load(Ordering::SeqCst),
            "the last handle frees the released image"
        );
        assert!(
            second_alive.load(Ordering::SeqCst),
            "the other sequence is still stored and alive"
        );
    }

    /// Every encoder reading one frame holds its own `Arc`; the store releasing
    /// its entry does not free the image under them.
    #[test]
    fn many_readers_hold_one_image_until_the_last_handle() {
        let store: CompositorFrameStore<TestFrame> = CompositorFrameStore::new();
        let stored = frame(1, 5);
        let alive = Arc::clone(&stored.alive);
        store.insert(Arc::clone(&stored));
        drop(stored);

        let first = store.get_matching(1, 5).expect("the frame is stored");
        let second = store.get_matching(1, 5).expect("the frame is shared");
        let released = store.release(1, 5).expect("the entry was stored");
        drop(released);
        assert!(
            alive.load(Ordering::SeqCst),
            "two readers keep the image alive after the store lets go"
        );

        drop(first);
        assert!(
            alive.load(Ordering::SeqCst),
            "the last reader has not finished yet"
        );
        drop(second);
        assert!(
            !alive.load(Ordering::SeqCst),
            "the last reader frees the image"
        );
    }

    /// The compositor never reuses a sequence, so a duplicate insert cannot
    /// replace the frame already stored under that key.
    #[test]
    fn a_duplicate_sequence_is_refused() {
        let store: CompositorFrameStore<TestFrame> = CompositorFrameStore::new();
        let first = frame(1, 5);
        assert!(
            store.insert(Arc::clone(&first)),
            "the first frame is stored"
        );
        assert!(
            !store.insert(frame(1, 5)),
            "a duplicate sequence is refused"
        );
        assert!(
            Arc::ptr_eq(
                &first,
                &store.get_matching(1, 5).expect("the first frame stayed")
            ),
            "the refused duplicate did not replace the stored frame"
        );
        assert!(
            store.insert(frame(1, 6)),
            "another sequence of the same window is accepted"
        );
    }

    /// A release that finds nothing is harmless: a second release, an old
    /// sequence and a window with no frame all change nothing else.
    #[test]
    fn a_late_release_is_harmless() {
        let store: CompositorFrameStore<TestFrame> = CompositorFrameStore::new();
        store.insert(frame(1, 5));
        store.insert(frame(1, 6));

        drop(store.release(1, 5).expect("the first release finds it"));
        assert!(
            store.release(1, 5).is_none(),
            "releasing the same sequence twice is harmless"
        );
        assert!(
            store.release(1, 4).is_none(),
            "releasing a sequence that was never stored is harmless"
        );
        assert!(
            store.release(9, 5).is_none(),
            "releasing a window with no frame is harmless"
        );
        assert!(
            store.get_matching(1, 6).is_some(),
            "a late release left the other sequence in place"
        );
    }

    /// `remove` releases every sequence of one window, `clear` releases every
    /// window, and each image is freed once the returned handles are dropped.
    #[test]
    fn remove_and_clear_free_every_frame() {
        let store: CompositorFrameStore<TestFrame> = CompositorFrameStore::new();
        let one = frame(1, 1);
        let two = frame(1, 2);
        let three = frame(1, 3);
        let other = frame(2, 1);
        let one_alive = Arc::clone(&one.alive);
        let two_alive = Arc::clone(&two.alive);
        let three_alive = Arc::clone(&three.alive);
        let other_alive = Arc::clone(&other.alive);
        for stored in [&one, &two, &three, &other] {
            assert!(store.insert(Arc::clone(stored)));
        }
        drop((one, two, three, other));

        let removed = store.remove(1);
        assert_eq!(removed.len(), 3, "every sequence of the window is released");
        assert!(
            store.get_matching(1, 1).is_none()
                && store.get_matching(1, 2).is_none()
                && store.get_matching(1, 3).is_none(),
            "the removed window answers nothing"
        );
        assert!(
            store.get_matching(2, 1).is_some(),
            "another window's frame is untouched"
        );
        assert!(
            one_alive.load(Ordering::SeqCst)
                && two_alive.load(Ordering::SeqCst)
                && three_alive.load(Ordering::SeqCst),
            "the returned handles keep the removed images alive"
        );
        drop(removed);
        assert!(
            !one_alive.load(Ordering::SeqCst)
                && !two_alive.load(Ordering::SeqCst)
                && !three_alive.load(Ordering::SeqCst),
            "dropping the returned handles frees the removed images"
        );
        assert!(
            other_alive.load(Ordering::SeqCst),
            "the other window survives the removal"
        );

        store.clear();
        assert!(
            store.get_matching(2, 1).is_none(),
            "clear releases every window"
        );
        assert!(
            !other_alive.load(Ordering::SeqCst),
            "clear drops the last handle to the last window's frame"
        );
    }

    /// The picture is the highest stored sequence, not the last insert: an
    /// older frame arriving late must not move the window's picture backwards,
    /// and releasing the newest falls back to the next one.
    #[test]
    fn a_picture_follows_the_newest_sequence() {
        let store: CompositorFrameStore<TestFrame> = CompositorFrameStore::new();
        assert_eq!(store.picture(1), None, "no frame, no picture");

        let mut older = frame(1, 5);
        Arc::get_mut(&mut older).expect("one handle").width = 1920;
        assert!(store.insert(older));

        let mut newer = frame(1, 6);
        Arc::get_mut(&mut newer).expect("one handle").width = 1280;
        assert!(store.insert(newer));
        assert_eq!(
            store.picture(1).map(|picture| picture.width),
            Some(1280),
            "the newest sequence is the window's picture"
        );

        let mut late_older = frame(1, 4);
        Arc::get_mut(&mut late_older).expect("one handle").width = 640;
        assert!(store.insert(late_older));
        assert_eq!(
            store.picture(1).map(|picture| picture.width),
            Some(1280),
            "an older sequence inserted late does not become the picture"
        );

        drop(store.release(1, 6).expect("the newest was stored"));
        assert_eq!(
            store.picture(1).map(|picture| picture.width),
            Some(1920),
            "releasing the newest falls back to the next sequence"
        );
    }
}
