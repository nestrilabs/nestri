//! The compositor's imported frames, waiting for the client encoders.
//!
//! nescope exports one committed buffer per window at a time and holds it until
//! the hub acknowledges the frame, so for one window the frames arrive in order
//! and the newest is the only one an encoder can read. This store keeps exactly
//! that: the latest imported frame per window, with the sequence it was
//! exported as.
//!
//! # The sequence is part of the key
//!
//! A session encodes frame `N` because the host handed it capture event `N`.
//! If the store had already replaced `N` with `N+1` by then, the encoder must
//! produce nothing: packetising `N+1`'s pixels under `N`'s timestamp would skip
//! a reference frame the client needs. [`CompositorFrameStore::get_matching`]
//! therefore answers only for the exact `(window, seq)` it was asked about,
//! never "the newest one".
//!
//! # The frame is shared, not moved
//!
//! One imported image is read by every client's encoder, and an encode holds it
//! for the whole call. Replacing an entry must not destroy an image an encoder
//! is reading, so the store and each in-flight encode hold the same `Arc`; the
//! image is freed when the last of them is done with it.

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

/// The latest imported frame per window.
///
/// Cloning is not allowed: one store is shared by the host that imports and the
/// encoders that read, through an `Arc`.
pub struct CompositorFrameStore<F: StoredFrame = ImportedWindow> {
    #[allow(dead_code)] // Task 8: the frame path is the store's only producer.
    latest: Mutex<BTreeMap<WindowId, (u32, Arc<F>)>>,
}

impl<F: StoredFrame> Default for CompositorFrameStore<F> {
    fn default() -> Self {
        Self {
            latest: Mutex::new(BTreeMap::new()),
        }
    }
}

#[allow(dead_code)] // Task 8: `insert`/`remove` are its calls; the rest waits with them.
impl<F: StoredFrame> CompositorFrameStore<F> {
    /// An empty store: no window has a frame yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Publish `frame` as its window's newest frame.
    ///
    /// Returns whether it became the newest: a frame whose sequence is not
    /// newer than the stored one is **not** stored. The compositor exports one
    /// frame per window at a time and holds the buffer until the hub acks it,
    /// so a late frame for the same or an earlier sequence is a duplicate or a
    /// reordering, and letting it replace the newer picture would move the
    /// window's image backwards.
    ///
    /// A later, newer insert replaces the stored frame, and the frame it
    /// replaced stays alive for as long as any encode still holds it.
    pub fn insert(&self, frame: Arc<F>) -> bool {
        let window = frame.window();
        let seq = frame.seq();
        let mut latest = self.lock();
        match latest.get(&window) {
            Some((stored, _)) if seq <= *stored => false,
            _ => {
                latest.insert(window, (seq, frame));
                true
            }
        }
    }

    /// Forget the window's frame, handing back the store's handle.
    ///
    /// Used when the compositor closes a window: the image is released as soon
    /// as the last encode reading it is done, and a later frame for the same id
    /// starts from a clean store. Removing a window with no frame is `None`,
    /// which is not an error — a close may arrive before any buffer did.
    pub fn remove(&self, window: WindowId) -> Option<Arc<F>> {
        self.lock().remove(&window).map(|(_, frame)| frame)
    }

    /// Forget every window's frame.
    ///
    /// Used when the compositor that produced them restarts: its window ids
    /// and per-window sequences start again at 1, and a store that kept the
    /// old session's sequences would reject every frame of the new one under
    /// the `seq <=` rule. Dropping the entries frees each image as soon as the
    /// last encode reading it is done.
    pub fn clear(&self) {
        self.lock().clear();
    }

    /// The frame for exactly `(window, seq)`, or `None`.
    ///
    /// `None` means the store holds no such frame: nothing was imported for
    /// that window yet, or the entry has already moved on to another sequence.
    /// Either way an encoder must produce no packets for the event rather than
    /// encode a different picture under its timestamp.
    pub fn get_matching(&self, window: WindowId, seq: u32) -> Option<Arc<F>> {
        let stored = self.lock();
        let (stored_seq, frame) = stored.get(&window)?;
        (*stored_seq == seq).then(|| Arc::clone(frame))
    }

    /// The picture of the window's newest frame, or `None` if it has none.
    ///
    /// Used when an encoder is created, before any frame is encoded: a profile
    /// that names a different picture cannot be encoded from this window.
    pub fn picture(&self, window: WindowId) -> Option<FramePicture> {
        self.lock()
            .get(&window)
            .map(|(_, frame)| FramePicture::of(frame.as_ref()))
    }

    /// The lock, recovered from a panic in a holder.
    ///
    /// The map is a leaf: a panicking insert or lookup cannot leave it in a
    /// state this module relies on, so a poisoned lock must not wedge every
    /// later frame.
    fn lock(&self) -> MutexGuard<'_, BTreeMap<WindowId, (u32, Arc<F>)>> {
        self.latest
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

    /// Two windows, two sequences: the lookup never mixes them, and a replaced
    /// entry stops answering for the sequence it replaced.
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

        // The store keeps the newest frame only, so a replaced sequence is gone
        // rather than served late under its own timestamp.
        store.insert(frame(1, 6));
        assert!(
            store.get_matching(1, 5).is_none(),
            "sequence 5 was replaced by 6"
        );
        assert!(store.get_matching(1, 6).is_some());
    }

    #[test]
    fn a_picture_is_the_newest_frames_size_and_format() {
        let store: CompositorFrameStore<TestFrame> = CompositorFrameStore::new();
        assert_eq!(store.picture(1), None, "no frame, no picture");

        store.insert(frame(1, 1));
        assert_eq!(
            store.picture(1),
            Some(FramePicture {
                width: 1920,
                height: 1080,
                format: vk::Format::B8G8R8A8_UNORM,
            })
        );
    }

    /// A frame older than the stored one cannot become the newest: the
    /// compositor exports one frame per window at a time and holds it until the
    /// hub acks it, so a late delivery is a duplicate or a reordering, never a
    /// picture that should replace a newer one.
    #[test]
    fn an_older_sequence_cannot_replace_a_newer_one() {
        let store: CompositorFrameStore<TestFrame> = CompositorFrameStore::new();
        let newer = frame(1, 5);
        assert!(store.insert(Arc::clone(&newer)), "5 is the first frame");

        assert!(!store.insert(frame(1, 4)), "4 is older than 5");
        assert!(!store.insert(frame(1, 5)), "5 is a duplicate of 5");

        assert!(
            store.get_matching(1, 5).is_some(),
            "the newer frame is still the one the store holds"
        );
        assert!(store.get_matching(1, 4).is_none(), "4 was never stored");
        assert!(
            Arc::ptr_eq(&newer, &store.get_matching(1, 5).expect("still there")),
            "the frame that was already stored is the one that stayed"
        );

        let mut resized = frame(1, 6);
        Arc::get_mut(&mut resized).expect("one handle").width = 1280;
        assert!(store.insert(resized), "6 is newer, even at another size");
        assert_eq!(
            store.picture(1).map(|picture| picture.width),
            Some(1280),
            "the newest frame's picture is the window's picture"
        );
    }

    /// Closing a window releases its image, and a handle an encode took keeps
    /// that image alive until the encode is done with it.
    #[test]
    fn closing_a_window_releases_its_stored_frame() {
        let store: CompositorFrameStore<TestFrame> = CompositorFrameStore::new();
        let stored = frame(1, 1);
        let alive = Arc::clone(&stored.alive);
        store.insert(Arc::clone(&stored));

        // An encode that is reading the frame holds its own `Arc`.
        let in_flight = store.get_matching(1, 1).expect("the frame is stored");
        let removed = store.remove(1).expect("the window had a frame");
        assert!(
            Arc::ptr_eq(&removed, &stored),
            "remove hands back the frame it released"
        );
        drop(removed);
        assert!(
            alive.load(Ordering::SeqCst),
            "the encode's handle keeps the image alive"
        );
        assert!(
            store.get_matching(1, 1).is_none(),
            "the window has no frame"
        );
        assert_eq!(store.picture(1), None);

        drop(in_flight);
        drop(stored);
        assert!(
            !alive.load(Ordering::SeqCst),
            "the last handle frees the closed window's image"
        );
        assert!(
            store.remove(1).is_none(),
            "removing a window with no frame is not an error"
        );
    }
}
