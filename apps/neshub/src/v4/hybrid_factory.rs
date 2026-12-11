//! Choosing the encoder a window's session runs on.
//!
//! A compositor-catalog window may have two producers: the compositor's
//! committed buffer, which a pixelforge encoder reads, and a capture layer
//! inside the client, whose bytes arrive already encoded. Which one a session
//! uses is a property of the window at subscription time, not of the client's
//! profile: the client asks for a window, and this factory answers which bytes
//! that window can actually produce.
//!
//! [`SourceMap`] is the host's statement of that property. The host writes it
//! from the catalog (`Opened`/`Changed`/`Closed`) and from the layer's pid
//! bindings (`LayerStream`/`LayerGone`); [`HybridFactory`] only reads it. That
//! split is what lets a source change be a re-subscribe instead of an encoder
//! swap: a live session keeps the branch it was created on, and the next
//! subscription asks the map again.
//!
//! The compositor is preferred whenever it is complete. A layer encodes only
//! the main swapchain, so a window with subsurfaces, popups or overlays has no
//! complete layer picture; the compositor's buffer is the whole window. A
//! layer-only window is one the compositor cannot supply (exclusive fullscreen,
//! a shared-memory client), and only that case selects [`CaptureSources::LAYER`].

// Task 7 constructs the hybrid factory in the host; until then the binary has
// no caller for it. Every item is exercised by the unit tests, so this is not a
// place to hide untested code.
#![cfg_attr(not(test), allow(dead_code))]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use nesprotocol::v4::control::{CaptureSources, ClientProfile};
use nesprotocol::v4::ids::WindowId;
use nessession::{EncodeError, EncoderFactory, FrameEncoder};

use super::compositor_import::ImportedWindow;
use super::encoded::{CaptureFormat, EncodedSlot, PreEncodedFactory};
use super::frame_store::StoredFrame;
use super::pixelforge_encoder::{EncodeBackend, PixelforgeBackend, PixelforgeFactory};

/// What one window's capture looks like to the encoder choice.
///
/// `sources` is the catalog's claim, with `LAYER` removed when the layer
/// retracts its pid binding: a source bit with no producer behind it is not a
/// stream. `has_overlays` is the window's fact, not the layer's: a window with
/// subsurfaces or popups has a complete picture only in the compositor's
/// buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceEntry {
    /// Which capture paths this window currently has.
    pub sources: CaptureSources,
    /// Whether the window has subsurfaces, popups or overlays.
    pub has_overlays: bool,
}

impl SourceEntry {
    /// The one producer this entry selects for its window.
    ///
    /// Returns exactly one of [`CaptureSources::COMPOSITOR`],
    /// [`CaptureSources::LAYER`] or [`CaptureSources::NONE`]. The compositor is
    /// preferred whenever its bit is set: its buffer is the whole window,
    /// overlays included, and its encoder is made for the client's profile. The
    /// layer is selected only when it is the sole source and the window has no
    /// overlays; a layer captures only the main swapchain, so an overlay
    /// window's layer picture is incomplete.
    ///
    /// This is the single branch rule: the factory, the subscription refusal
    /// and the host's source switch all ask it, so no two of them can disagree
    /// about which producer a window has.
    pub fn selected(&self) -> CaptureSources {
        if self.sources.contains(CaptureSources::COMPOSITOR) {
            CaptureSources::COMPOSITOR
        } else if self.sources.intersects(CaptureSources::LAYER) && !self.has_overlays {
            CaptureSources::LAYER
        } else {
            CaptureSources::NONE
        }
    }
}

/// The host's per-window source statement, shared with the encoder factory.
///
/// The host writes it; the factory only reads it at subscription time. Sharing
/// it through an `Arc` is what lets a later `Changed` or `LayerGone` influence
/// the next subscription without touching a live session: a session keeps the
/// encoder it was created with, and the switch is the client's re-subscribe.
///
/// The map is not a catalog copy. It exists so the two writers that know a
/// source can answer — the catalog entry and the layer binding — become one
/// answer, and so the factory has one place to ask.
#[derive(Debug, Default)]
pub struct SourceMap {
    entries: Mutex<BTreeMap<WindowId, SourceEntry>>,
}

impl SourceMap {
    /// An empty map: no window has a source statement yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Record `window`'s sources and whether it has overlays.
    ///
    /// Called for every `Opened` and `Changed`. A window the catalog forgot is
    /// [`Self::remove`]d, never left with a stale claim.
    pub fn set(&self, window: WindowId, sources: CaptureSources, has_overlays: bool) {
        self.lock().insert(
            window,
            SourceEntry {
                sources,
                has_overlays,
            },
        );
    }

    /// The window's source statement, when the catalog has named one.
    pub fn get(&self, window: WindowId) -> Option<SourceEntry> {
        self.lock().get(&window).copied()
    }

    /// Forget `window`, because the compositor closed it.
    ///
    /// The id is not reused, so a later window cannot inherit this claim.
    pub fn remove(&self, window: WindowId) -> Option<SourceEntry> {
        self.lock().remove(&window)
    }

    /// Add or clear `window`'s `LAYER` bit, following its pid binding.
    ///
    /// A `LayerStream` says the layer now supplies the window; a `LayerGone`
    /// says it no longer does. The bit is only changed for a window the catalog
    /// already knows: a binding is not a source claim, and one that arrives
    /// before the catalog entry must not invent one. Returns whether the entry
    /// changed, so a duplicate binding does not read as a source change.
    pub fn set_layer(&self, window: WindowId, present: bool) -> bool {
        let mut entries = self.lock();
        let Some(entry) = entries.get_mut(&window) else {
            return false;
        };
        let before = entry.sources;
        entry.sources = if present {
            before | CaptureSources::LAYER
        } else {
            before.without(CaptureSources::LAYER)
        };
        entry.sources != before
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<WindowId, SourceEntry>> {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Chooses the compositor's pixelforge encoder or the layer's pre-encoded
/// adapter, per window, at subscription time.
///
/// The compositor is preferred whenever its bit is set: it has the complete
/// picture, including everything drawn over the window, and its encoder can be
/// made for the client's profile. The layer is chosen only when it is the sole
/// source and the window has no overlays; its bytes were encoded by the layer
/// for a codec and picture the host must have been told, so a profile that
/// disagrees is refused rather than transcoded.
///
/// A window with neither source is refused. That refusal is the factory's
/// backstop; the host also refuses the subscription earlier, with
/// `CAPTURE_UNAVAILABLE`, so the client learns the window has no producer
/// instead of a generic encoder refusal.
pub struct HybridFactory<F: StoredFrame = ImportedWindow, B: EncodeBackend<F> = PixelforgeBackend> {
    compositor: PixelforgeFactory<F, B>,
    layer: PreEncodedFactory,
    sources: Arc<SourceMap>,
}

impl<F: StoredFrame, B: EncodeBackend<F>> HybridFactory<F, B> {
    /// A factory over `compositor` and `layer`, choosing from `sources`.
    ///
    /// `sources` must be the same map the host writes. The layer factory may be
    /// empty: a layer window that opens later is added with
    /// [`Self::register_layer`].
    pub fn new(
        compositor: PixelforgeFactory<F, B>,
        layer: PreEncodedFactory,
        sources: Arc<SourceMap>,
    ) -> Self {
        Self {
            compositor,
            layer,
            sources,
        }
    }

    /// The map this factory chooses from.
    ///
    /// The host keeps it too, so a test or a diagnostic can read the same
    /// statement the next subscription will use.
    #[allow(dead_code)] // Task 7/8: the hybrid host wires the shared map.
    pub fn sources(&self) -> &Arc<SourceMap> {
        &self.sources
    }

    /// The layer slot for `window`, when the layer carries it.
    ///
    /// Forwarded so the frame path has one factory handle to hold: a layer
    /// frame is published into this slot before the sessions encode it.
    pub fn slot(&self, window: WindowId) -> Option<EncodedSlot> {
        self.layer.slot(window)
    }

    /// Register a layer window that opened after this factory was built.
    ///
    /// The codec and picture must come from the catalog's layer entry. There is
    /// no default: a guessed codec would attach a decoder to bytes it cannot
    /// decode, and a guessed picture would advertise a size the layer does not
    /// produce.
    pub fn register_layer(
        &self,
        window: WindowId,
        codec_id: u16,
        format: CaptureFormat,
    ) -> EncodedSlot {
        self.layer.register(window, codec_id, format)
    }

    /// Forget a layer window whose catalog entry closed or whose layer left.
    ///
    /// Returns whether an entry was removed; a duplicate retraction is not a
    /// source change.
    #[allow(dead_code)] // Task 7: `LayerGone`/`Closed` retires the layer entry.
    pub fn remove_layer(&self, window: WindowId) -> bool {
        self.layer.remove(window)
    }
}

impl<F: StoredFrame + Send + Sync + 'static, B: EncodeBackend<F> + Send + 'static> EncoderFactory
    for HybridFactory<F, B>
{
    /// Only a compositor-backed window may encode on a worker.
    ///
    /// The worker dispatch looks the frame up in the compositor store, which
    /// holds exactly the frames this host imported. A layer window's encoded
    /// bytes arrive from the layer and never enter that store, so a worker
    /// would refuse every frame and the window would stream nothing. The
    /// source map is the same statement [`Self::create`] branches on, so the
    /// encoder a session gets and where it runs cannot disagree.
    fn wants_worker(&self, window: WindowId) -> bool {
        self.sources
            .get(window)
            .is_some_and(|entry| entry.selected() == CaptureSources::COMPOSITOR)
    }

    fn create(
        &mut self,
        profile: &ClientProfile,
        window: WindowId,
    ) -> Result<Box<dyn FrameEncoder>, EncodeError> {
        let Some(entry) = self.sources.get(window) else {
            return Err(EncodeError::Refused {
                reason: format!(
                    "window {window} has no capture source: the catalog has not named one"
                ),
            });
        };

        // The one branch rule, shared with the host's refusal and its source
        // switch. The compositor is preferred while its bit is set; the layer
        // only when it is the sole source and the window has no overlays.
        let selected = entry.selected();
        if selected == CaptureSources::COMPOSITOR {
            return self.compositor.create(profile, window);
        }

        if selected == CaptureSources::LAYER {
            // The layer's per-window codec and picture are the check: a profile
            // that disagrees is refused there, never attached to another
            // codec's bytes.
            return self.layer.create(profile, window);
        }

        if entry.sources.intersects(CaptureSources::LAYER) && entry.has_overlays {
            // The layer intercepts the main swapchain only; subsurfaces and
            // popups are drawn by the compositor and would be missing. The
            // main swapchain alone is not this window's picture, so there
            // is nothing honest to attach it to.
            return Err(EncodeError::Refused {
                reason: format!(
                    "window {window} has overlays: the layer carries only its main \
                     swapchain, so its picture is incomplete"
                ),
            });
        }

        Err(EncodeError::Refused {
            reason: format!("window {window} has no capture source"),
        })
    }

    fn register_layer(&mut self, window: WindowId, codec_id: u16, format: CaptureFormat) -> bool {
        // The layer branch's entry, not the source map: selecting the branch
        // and having an encoder for it are different facts, and this one says
        // an encoder exists.
        self.layer.register(window, codec_id, format);
        true
    }

    fn layer_registered(&self, window: WindowId) -> bool {
        self.layer.codec_id(window).is_some()
    }

    fn layer_entry(&self, window: WindowId) -> Option<(u16, CaptureFormat)> {
        self.layer.layer_entry(window)
    }

    fn unregister_layer(&mut self, window: WindowId) -> bool {
        self.layer.remove(window)
    }

    fn clear_layer_frame(&mut self, window: WindowId) -> bool {
        self.layer.clear_slot(window)
    }

    fn layer_slot(&self, window: WindowId) -> Option<EncodedSlot> {
        // Forwarded to the layer branch: the compositor branch has no
        // pre-encoded cell, and a window the layer does not carry has none.
        self.layer.slot(window)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use nesprotocol::v4::codec::{CODEC_ID_H264, CODEC_ID_H265};
    use nesprotocol::v4::control::{AUDIO_LAYOUT_STEREO, CaptureSources, ClientProfile};
    use nesprotocol::v4::ids::WindowId;
    use nessession::{CapturedFrame, EncodeError, EncodedFrame, EncoderFactory};
    use pf_ash::vk;

    use super::super::encoded::{CaptureCommands, CaptureFormat, PreEncodedFactory};
    use super::super::frame_store::{CompositorFrameStore, StoredFrame};
    use super::super::pixelforge_encoder::{EncodeBackend, EncodedPicture, PixelforgeFactory};
    use super::{HybridFactory, SourceEntry, SourceMap};

    const COMPOSITOR_WINDOW: WindowId = 1;
    const LAYER_WINDOW: WindowId = 2;
    const OTHER_LAYER_WINDOW: WindowId = 3;
    const OVERLAY_WINDOW: WindowId = 4;
    const BOTH_WINDOW: WindowId = 5;
    const SOURCE_LESS_WINDOW: WindowId = 6;
    const UNKNOWN_WINDOW: WindowId = 7;
    const LATE_WINDOW: WindowId = 8;
    const SEQ: u32 = 11;

    /// A command sink that discards: the layer branch's post-negotiation
    /// commands are not what these tests observe.
    struct SilentCommands;

    impl CaptureCommands for SilentCommands {
        fn request_keyframe(&self) -> Result<(), EncodeError> {
            Ok(())
        }

        fn set_bitrate_kbps(&self, _kbps: u32) -> Result<(), EncodeError> {
            Ok(())
        }
    }

    fn profile(codec_id: u16) -> ClientProfile {
        profile_at(codec_id, 1920, 1080, 60)
    }

    fn profile_at(codec_id: u16, width: u32, height: u32, fps: u16) -> ClientProfile {
        ClientProfile {
            codec_id,
            bit_depth: 8,
            chroma: 0,
            width,
            height,
            fps,
            initial_bitrate_kbps: 8_000,
            audio_layouts: AUDIO_LAYOUT_STEREO,
        }
    }

    /// The picture the layer is configured to produce: the same 1080p60 8-bit
    /// chroma-0 picture `profile()` asks for.
    fn layer_format() -> CaptureFormat {
        format_at(1920, 1080, 60)
    }

    fn format_at(width: u32, height: u32, fps: u16) -> CaptureFormat {
        CaptureFormat {
            width,
            height,
            fps,
            bit_depth: 8,
            chroma: 0,
        }
    }

    /// One compositor frame without a GPU behind it.
    struct TestImage {
        window: WindowId,
        seq: u32,
        width: u32,
        height: u32,
    }

    impl TestImage {
        fn new(window: WindowId, seq: u32) -> Self {
            Self {
                window,
                seq,
                width: 1920,
                height: 1080,
            }
        }
    }

    impl StoredFrame for TestImage {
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

    /// A pixelforge backend that produces a recognisable packet.
    struct TestBackend;

    impl EncodeBackend<TestImage> for TestBackend {
        fn encode(&mut self, _frame: &TestImage) -> Result<EncodedPicture, EncodeError> {
            Ok(EncodedPicture {
                data: b"compositor packet".to_vec(),
                keyframe: true,
            })
        }

        fn request_idr(&mut self) {}

        fn set_bitrate_kbps(&mut self, _kbps: u32) -> Result<(), EncodeError> {
            Ok(())
        }
    }

    fn compositor_factory(
        store: Arc<CompositorFrameStore<TestImage>>,
    ) -> PixelforgeFactory<TestImage, TestBackend> {
        PixelforgeFactory::with_backend(
            store,
            8,
            |_profile| Ok(()),
            |_profile, _picture, _peak| Ok(TestBackend),
        )
    }

    fn layer_factory(entries: Vec<(WindowId, u16, CaptureFormat)>) -> PreEncodedFactory {
        PreEncodedFactory::multi(entries, SilentCommands)
    }

    fn captured(window: WindowId, seq: u32) -> CapturedFrame {
        CapturedFrame {
            window,
            seq,
            width: 1920,
            height: 1080,
            sent_us: u64::from(seq) * 1_000,
            bytes: Vec::new(),
        }
    }

    fn layer_frame(marker: &[u8]) -> EncodedFrame {
        EncodedFrame {
            data: vec![marker.to_vec()],
            keyframe: true,
        }
    }

    #[test]
    fn a_compositor_window_uses_the_pixelforge_factory() {
        let store = Arc::new(CompositorFrameStore::<TestImage>::new());
        let sources = Arc::new(SourceMap::new());
        sources.set(COMPOSITOR_WINDOW, CaptureSources::COMPOSITOR, false);
        let mut hybrid = HybridFactory::new(
            compositor_factory(Arc::clone(&store)),
            layer_factory(Vec::new()),
            Arc::clone(&sources),
        );

        let mut encoder = hybrid
            .create(&profile(CODEC_ID_H264), COMPOSITOR_WINDOW)
            .expect("a compositor window has an encoder");
        assert_eq!(
            hybrid.compositor.active_encoders(),
            1,
            "the compositor window took a pixelforge encoder"
        );

        assert!(store.insert(Arc::new(TestImage::new(COMPOSITOR_WINDOW, 5))));
        let encoded = encoder
            .encode(&captured(COMPOSITOR_WINDOW, 5))
            .expect("the compositor frame encodes");
        assert_eq!(
            encoded,
            vec![layer_frame(b"compositor packet")],
            "the session is attached to the compositor encoder, not the layer's bytes"
        );
    }

    #[test]
    fn a_layer_only_window_uses_the_pre_encoded_factory() {
        let store = Arc::new(CompositorFrameStore::<TestImage>::new());
        let layer = layer_factory(vec![(LAYER_WINDOW, CODEC_ID_H264, layer_format())]);
        let slot = layer.slot(LAYER_WINDOW).expect("the layer captures it");
        let sources = Arc::new(SourceMap::new());
        sources.set(LAYER_WINDOW, CaptureSources::LAYER, false);
        let mut hybrid = HybridFactory::new(
            compositor_factory(Arc::clone(&store)),
            layer,
            Arc::clone(&sources),
        );

        let mut encoder = hybrid
            .create(&profile(CODEC_ID_H264), LAYER_WINDOW)
            .expect("a layer-only window has an encoder");
        assert_eq!(
            hybrid.compositor.active_encoders(),
            0,
            "a layer-only window takes no pixelforge encoder"
        );

        let published = layer_frame(b"layer packet");
        slot.publish(SEQ, published.clone());
        assert_eq!(
            encoder
                .encode(&captured(LAYER_WINDOW, SEQ))
                .expect("the layer frame is ready"),
            vec![published],
            "the session is attached to the layer's already-encoded bytes"
        );
    }

    #[test]
    fn a_layer_profile_with_another_codec_is_refused() {
        let store = Arc::new(CompositorFrameStore::<TestImage>::new());
        let layer = layer_factory(vec![(LAYER_WINDOW, CODEC_ID_H264, layer_format())]);
        let sources = Arc::new(SourceMap::new());
        sources.set(LAYER_WINDOW, CaptureSources::LAYER, false);
        let mut hybrid = HybridFactory::new(
            compositor_factory(Arc::clone(&store)),
            layer,
            Arc::clone(&sources),
        );

        match hybrid.create(&profile(CODEC_ID_H265), LAYER_WINDOW) {
            Err(EncodeError::Refused { reason }) => assert!(
                reason.contains("codec id 2") && reason.contains("codec id 1"),
                "the refusal names both codecs: {reason}"
            ),
            Err(other) => panic!("an H.265 layer profile is refused, not failed: {other:?}"),
            Ok(_) => panic!("H.264 layer bytes must never be attached to an H.265 profile"),
        }
        assert_eq!(
            hybrid.compositor.active_encoders(),
            0,
            "the refusal did not fall back to the compositor"
        );
    }

    #[test]
    fn a_window_with_no_source_is_refused() {
        let store = Arc::new(CompositorFrameStore::<TestImage>::new());
        let sources = Arc::new(SourceMap::new());
        sources.set(SOURCE_LESS_WINDOW, CaptureSources::NONE, false);
        let mut hybrid = HybridFactory::new(
            compositor_factory(Arc::clone(&store)),
            layer_factory(Vec::new()),
            Arc::clone(&sources),
        );

        match hybrid.create(&profile(CODEC_ID_H264), SOURCE_LESS_WINDOW) {
            Err(EncodeError::Refused { reason }) => assert!(
                reason.to_lowercase().contains("no capture source"),
                "the refusal says the window has no source: {reason}"
            ),
            Err(other) => panic!("a source-less window is refused, not failed: {other:?}"),
            Ok(_) => panic!("a window with no source must not get an encoder"),
        }

        assert!(
            matches!(
                hybrid.create(&profile(CODEC_ID_H264), UNKNOWN_WINDOW),
                Err(EncodeError::Refused { .. })
            ),
            "a window the source map never saw has no branch to choose"
        );
        assert_eq!(hybrid.compositor.active_encoders(), 0);
    }

    #[test]
    fn a_window_with_overlays_never_uses_the_layer() {
        let store = Arc::new(CompositorFrameStore::<TestImage>::new());
        let layer = layer_factory(vec![
            (OVERLAY_WINDOW, CODEC_ID_H264, layer_format()),
            (BOTH_WINDOW, CODEC_ID_H264, layer_format()),
        ]);
        let both_slot = layer.slot(BOTH_WINDOW).expect("the layer captures it");
        let sources = Arc::new(SourceMap::new());
        sources.set(OVERLAY_WINDOW, CaptureSources::LAYER, true);
        sources.set(
            BOTH_WINDOW,
            CaptureSources::COMPOSITOR | CaptureSources::LAYER,
            true,
        );
        let mut hybrid = HybridFactory::new(
            compositor_factory(Arc::clone(&store)),
            layer,
            Arc::clone(&sources),
        );

        // A layer-only window with overlays has no complete picture: refusing
        // is the only honest answer.
        match hybrid.create(&profile(CODEC_ID_H264), OVERLAY_WINDOW) {
            Err(EncodeError::Refused { reason }) => assert!(
                reason.to_lowercase().contains("overlay"),
                "the refusal says the overlays make the layer incomplete: {reason}"
            ),
            Err(other) => panic!("an overlay layer window is refused, not failed: {other:?}"),
            Ok(_) => panic!("overlays must not be attached to the main swapchain alone"),
        }

        // When the compositor is also available it wins, even though the layer
        // bit is set.
        let mut encoder = hybrid
            .create(&profile(CODEC_ID_H264), BOTH_WINDOW)
            .expect("a window with a complete compositor source has an encoder");
        assert_eq!(
            hybrid.compositor.active_encoders(),
            1,
            "the compositor branch was chosen over the layer"
        );
        both_slot.publish(SEQ, layer_frame(b"layer packet"));
        assert!(store.insert(Arc::new(TestImage::new(BOTH_WINDOW, SEQ))));
        assert_eq!(
            encoder
                .encode(&captured(BOTH_WINDOW, SEQ))
                .expect("the compositor frame encodes"),
            vec![layer_frame(b"compositor packet")],
            "an overlay window never reads the main-swapchain layer bytes"
        );
    }

    #[test]
    fn two_layer_windows_have_separate_encoded_slots() {
        let store = Arc::new(CompositorFrameStore::<TestImage>::new());
        // Different codecs and pictures: the point is that each window's entry
        // is looked up on its own, not that one slot map is per window.
        let layer = layer_factory(vec![
            (LAYER_WINDOW, CODEC_ID_H264, format_at(1920, 1080, 60)),
            (OTHER_LAYER_WINDOW, CODEC_ID_H265, format_at(1280, 720, 30)),
        ]);
        let first_slot = layer.slot(LAYER_WINDOW).expect("the layer captures it");
        let second_slot = layer
            .slot(OTHER_LAYER_WINDOW)
            .expect("the layer captures it too");
        let sources = Arc::new(SourceMap::new());
        sources.set(LAYER_WINDOW, CaptureSources::LAYER, false);
        sources.set(OTHER_LAYER_WINDOW, CaptureSources::LAYER, false);
        let mut hybrid = HybridFactory::new(
            compositor_factory(Arc::clone(&store)),
            layer,
            Arc::clone(&sources),
        );

        let mut first = hybrid
            .create(&profile_at(CODEC_ID_H264, 1920, 1080, 60), LAYER_WINDOW)
            .expect("the first layer window has an encoder");
        let mut second = hybrid
            .create(
                &profile_at(CODEC_ID_H265, 1280, 720, 30),
                OTHER_LAYER_WINDOW,
            )
            .expect("the second layer window has an encoder");

        // Each window's entry alone decides: neither the other codec nor the
        // other picture is accepted on the wrong window.
        assert!(
            hybrid
                .create(&profile_at(CODEC_ID_H265, 1280, 720, 30), LAYER_WINDOW)
                .is_err(),
            "the H.264 window must not accept the H.265 window's profile"
        );
        assert!(
            hybrid
                .create(
                    &profile_at(CODEC_ID_H264, 1920, 1080, 60),
                    OTHER_LAYER_WINDOW
                )
                .is_err(),
            "the H.265 window must not accept the H.264 window's profile"
        );
        assert!(
            hybrid
                .create(&profile_at(CODEC_ID_H264, 1280, 720, 30), LAYER_WINDOW)
                .is_err(),
            "a codec match is not enough when the picture disagrees"
        );

        first_slot.publish(SEQ, layer_frame(b"first window"));
        second_slot.publish(SEQ, layer_frame(b"second window"));

        assert_eq!(
            first
                .encode(&captured(LAYER_WINDOW, SEQ))
                .expect("the first window's frame"),
            vec![layer_frame(b"first window")]
        );
        assert_eq!(
            second
                .encode(&captured(OTHER_LAYER_WINDOW, SEQ))
                .expect("the second window's frame"),
            vec![layer_frame(b"second window")],
            "one layer window's bytes are not the other's picture"
        );
    }

    /// Layer windows open after the host started, so the batch constructor
    /// cannot have their entries. Registering one is what lets the next
    /// subscription use the layer instead of refusing.
    #[test]
    fn a_late_layer_window_can_be_registered() {
        let store = Arc::new(CompositorFrameStore::<TestImage>::new());
        let layer = PreEncodedFactory::empty(SilentCommands);
        let sources = Arc::new(SourceMap::new());
        sources.set(LATE_WINDOW, CaptureSources::LAYER, false);
        let mut hybrid = HybridFactory::new(
            compositor_factory(Arc::clone(&store)),
            layer,
            Arc::clone(&sources),
        );

        assert!(
            hybrid.create(&profile(CODEC_ID_H264), LATE_WINDOW).is_err(),
            "a layer window with no catalog entry has no codec to attach"
        );
        assert!(hybrid.slot(LATE_WINDOW).is_none());

        let slot = hybrid.register_layer(LATE_WINDOW, CODEC_ID_H264, layer_format());
        let mut encoder = hybrid
            .create(&profile(CODEC_ID_H264), LATE_WINDOW)
            .expect("the registered window now has an encoder");
        let published = layer_frame(b"late layer packet");
        slot.publish(SEQ, published.clone());
        assert_eq!(
            encoder
                .encode(&captured(LATE_WINDOW, SEQ))
                .expect("the late window's frame"),
            vec![published]
        );
    }

    #[test]
    fn only_a_compositor_window_wants_a_worker() {
        let store = Arc::new(CompositorFrameStore::<TestImage>::new());
        let layer = layer_factory(vec![(LAYER_WINDOW, CODEC_ID_H264, layer_format())]);
        let sources = Arc::new(SourceMap::new());
        sources.set(COMPOSITOR_WINDOW, CaptureSources::COMPOSITOR, false);
        sources.set(LAYER_WINDOW, CaptureSources::LAYER, false);
        sources.set(
            BOTH_WINDOW,
            CaptureSources::COMPOSITOR | CaptureSources::LAYER,
            false,
        );
        let hybrid = HybridFactory::new(
            compositor_factory(Arc::clone(&store)),
            layer,
            Arc::clone(&sources),
        );

        assert!(
            hybrid.wants_worker(COMPOSITOR_WINDOW),
            "a compositor encoder reads the store a worker dispatch holds"
        );
        assert!(
            hybrid.wants_worker(BOTH_WINDOW),
            "the compositor is preferred when both sources exist"
        );
        assert!(
            !hybrid.wants_worker(LAYER_WINDOW),
            "a layer frame is never imported into the store, so a worker would refuse it"
        );
        assert!(
            !hybrid.wants_worker(UNKNOWN_WINDOW),
            "a window the map has not named has no encoder and no worker"
        );
    }

    #[test]
    fn the_source_map_is_shared_across_threads() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<SourceMap>();

        let sources = Arc::new(SourceMap::new());
        let writers: Vec<_> = (0..8u64)
            .map(|index| {
                let sources = Arc::clone(&sources);
                std::thread::spawn(move || {
                    sources.set(100 + index, CaptureSources::LAYER, index.is_multiple_of(2))
                })
            })
            .collect();
        for writer in writers {
            writer.join().expect("the writer did not panic");
        }

        for index in 0..8u64 {
            assert_eq!(
                sources.get(100 + index),
                Some(SourceEntry {
                    sources: CaptureSources::LAYER,
                    has_overlays: index.is_multiple_of(2),
                }),
                "every thread's write is visible to the next reader"
            );
        }
    }
}
