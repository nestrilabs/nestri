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

// Task 8 wires the store into the host; until it does, a non-test build has no
// caller for it. Every item below is exercised by these tests.
#![cfg_attr(not(test), allow(dead_code))]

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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FramePicture {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// The Vulkan format the pixels are in.
    pub format: vk::Format,
}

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

/// The latest imported frame per window.
///
/// Cloning is not allowed: one store is shared by the host that imports and the
/// encoders that read, through an `Arc`.
pub struct CompositorFrameStore<F: StoredFrame = ImportedWindow> {
    latest: Mutex<BTreeMap<WindowId, (u32, Arc<F>)>>,
}

impl<F: StoredFrame> Default for CompositorFrameStore<F> {
    fn default() -> Self {
        Self {
            latest: Mutex::new(BTreeMap::new()),
        }
    }
}

impl<F: StoredFrame> CompositorFrameStore<F> {
    /// An empty store: no window has a frame yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Publish `frame` as its window's newest frame.
    ///
    /// A later insert replaces it, and the frame it replaced stays alive for as
    /// long as any encode still holds it. The compositor exports one frame per
    /// window at a time — it holds the buffer until the hub acks the frame — so
    /// a frame older than the stored one cannot arrive here through the wire;
    /// the newest publish is the newest frame.
    pub fn insert(&self, frame: Arc<F>) {
        let window = frame.window();
        let seq = frame.seq();
        self.lock().insert(window, (seq, frame));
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

    #[derive(Debug)]
    struct TestFrame {
        window: WindowId,
        seq: u32,
        width: u32,
        height: u32,
        format: vk::Format,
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
}
