//! One pixelforge encoder per client session, fed from the compositor store.
//!
//! Plan 2A carried bytes the layer had already encoded; a compositor window has
//! no such bytes. Its pixels are the DMA-BUF nescope exported, imported once
//! into a Vulkan image ([`super::compositor_import`]) and encoded by pixelforge
//! for each client that subscribes to it. This module is that encoder pool:
//! one [`pixelforge::Encoder`] per `(client, window, codec, profile)`, created
//! from the negotiated profile and never shared between clients.
//!
//! # The three rules this module keeps
//!
//! 1. **The frame is the one the event names.** An encoder reads the store by
//!    `(window, seq)` and produces nothing when the store no longer holds that
//!    sequence. Encoding the newest frame instead would packetise a picture
//!    under another frame's timestamp and skip a reference the client needs.
//! 2. **The image outlives the encode.** The `Arc<ImportedWindow>` is held for
//!    the whole call, including the poll of pixelforge's encode future. A
//!    store replacement made meanwhile drops its own handle, not the encode's.
//! 3. **The budget is the encoder's.** A slot is taken when an encoder is
//!    created and given back when it is dropped — including the drop the
//!    session layer performs before it asks for a replacement.
//!
//! # What this path does not do
//!
//! `CapturedFrame::bytes` is never read: the pixels are the imported DMA-BUF,
//! and only `window`, `seq` and `sent_us` mean anything here. The frame's read
//! fence is not this module's either: the importer waits on it before the frame
//! enters the store, which is the path Task 6 proved — pixelforge's `submit`
//! takes a `vk::Image` and, at most, a sync_file, not a fence for an image that
//! is already imported.
//!
//! # The budget is a cap, not a queue
//!
//! A session that cannot get a slot is refused with
//! [`EncodeError::BudgetExhausted`]; it is never attached to another client's
//! encoder. The refusal is the one refusal a client can resolve by waiting.
//!
//! # Threads
//!
//! `FrameEncoder::encode` is synchronous, so the encode waits for the GPU
//! inside the call rather than deferring it. The host loop is therefore blocked
//! for one encode's duration per frame; that is the trait's shape, and the
//! alternative — holding a future across host events — would keep the imported
//! image and its pipeline slot alive on behalf of a session that may be gone.

// Task 8 wires the pool into the host; until it does, a non-test build has no
// caller for it. Every item below is exercised by this module's tests.
#![cfg_attr(not(test), allow(dead_code))]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use nesprotocol::v4::codec::{CODEC_ID_AV1, CODEC_ID_H264, CODEC_ID_H265, CODEC_ID_PYROWAVE};
use nesprotocol::v4::control::ClientProfile;
use nesprotocol::v4::ids::WindowId;
use nesprotocol::v4::media::MAX_MEDIA_PAYLOAD;
use nessession::{CapturedFrame, EncodeError, EncodedFrame, EncoderFactory, FrameEncoder};
use pf_ash::vk;
use pixelforge::vulkan::VideoContext;

use super::compositor_import::ImportedWindow;
use super::frame_store::{CompositorFrameStore, FramePicture, StoredFrame};

/// One encoded picture, before it is cut into media payloads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedPicture {
    /// The codec's bitstream for the picture.
    pub data: Vec<u8>,
    /// Whether a decoder can start here.
    pub keyframe: bool,
}

/// What one session's encoder does with an imported frame.
///
/// This is the GPU boundary, narrowed to the three calls a session can make so
/// the pool, the keyframe gate and the budget can be tested without a device.
/// The production implementation is [`PixelforgeBackend`].
pub trait EncodeBackend<F: StoredFrame> {
    /// Encode one imported frame and wait for its packet.
    ///
    /// The caller holds `frame` for the whole call, including any wait for the
    /// GPU inside it, so the image cannot be freed while it is read.
    fn encode(&mut self, frame: &F) -> Result<EncodedPicture, EncodeError>;

    /// Ask for an IDR on the next frame encoded.
    fn request_idr(&mut self);

    /// Set the target bitrate, in kbit/s, for this encoder only.
    fn set_bitrate_kbps(&mut self, kbps: u32) -> Result<(), EncodeError>;
}

/// The pixelforge encoder behind one session.
pub struct PixelforgeBackend {
    encoder: pixelforge::Encoder,
    context: VideoContext,
    /// The highest bitrate, in kbit/s, the stream header was made for.
    ceiling_kbps: u32,
}

/// What a stored frame's format means to pixelforge's RGB source.
///
/// The two formats the compositor importer accepts are the same two layouts
/// pixelforge's colour converter takes, in the order the bytes are in memory.
fn rgb_format(format: vk::Format) -> Result<pixelforge::RgbFormat, EncodeError> {
    match format {
        vk::Format::B8G8R8A8_UNORM => Ok(pixelforge::RgbFormat::BGRA),
        vk::Format::R8G8B8A8_UNORM => Ok(pixelforge::RgbFormat::RGBA),
        other => Err(EncodeError::Refused {
            reason: format!(
                "the compositor buffer is {other:?}, not an RGB layout pixelforge converts"
            ),
        }),
    }
}

/// The pixelforge codec a v4 codec id names.
fn codec_for(codec_id: u16) -> Result<pixelforge::Codec, EncodeError> {
    match codec_id {
        CODEC_ID_H264 => Ok(pixelforge::Codec::H264),
        CODEC_ID_H265 => Ok(pixelforge::Codec::H265),
        CODEC_ID_AV1 => Ok(pixelforge::Codec::AV1),
        CODEC_ID_PYROWAVE => Err(EncodeError::Refused {
            reason: "PyroWave is not a pixelforge codec; a compositor window is encoded as H.264, \
                     H.265 or AV1"
                .to_owned(),
        }),
        other => Err(EncodeError::Refused {
            reason: format!("codec id {other} is not one pixelforge encodes"),
        }),
    }
}

/// The first promise of `profile` this pool cannot keep, if any.
///
/// Checked before anything is created, so a refusal costs no GPU session. The
/// compositor's buffers are 8-bit 4:2:0 BGRA/RGBA — the two layouts the
/// importer accepts — and a profile that asks for another depth or chroma
/// describes a picture this path cannot make.
fn profile_refusal(profile: &ClientProfile) -> Result<pixelforge::Codec, EncodeError> {
    let codec = codec_for(profile.codec_id)?;
    if profile.width == 0 || profile.height == 0 {
        return Err(EncodeError::Refused {
            reason: format!(
                "profile names no picture: {}x{}",
                profile.width, profile.height
            ),
        });
    }
    if profile.fps == 0 {
        return Err(EncodeError::Refused {
            reason: "profile names no frame rate".to_owned(),
        });
    }
    if profile.initial_bitrate_kbps == 0 {
        return Err(EncodeError::Refused {
            reason: "profile names a bitrate of 0 kbit/s".to_owned(),
        });
    }
    if profile.bit_depth != 8 {
        return Err(EncodeError::Refused {
            reason: format!(
                "profile asks for {}-bit components but a compositor buffer is 8-bit",
                profile.bit_depth
            ),
        });
    }
    if profile.chroma != 0 {
        return Err(EncodeError::Refused {
            reason: format!(
                "profile asks for chroma {} but a compositor buffer is 4:2:0 (chroma 0)",
                profile.chroma
            ),
        });
    }
    Ok(codec)
}

/// One slot of the factory's encoder budget, released when it is dropped.
///
/// The slot is owned by the encoder, not by the session: a session that is
/// being replaced drops its encoder before it asks the factory for another, and
/// the dropped slot is what lets the replacement fit under the same cap.
struct BudgetSlot {
    active: Arc<AtomicUsize>,
}

impl BudgetSlot {
    /// Take a slot, or report the budget as exhausted.
    fn reserve(active: &Arc<AtomicUsize>, limit: usize) -> Result<Self, EncodeError> {
        let mut current = active.load(Ordering::Acquire);
        loop {
            if current >= limit {
                return Err(EncodeError::BudgetExhausted {
                    active: current,
                    limit,
                });
            }
            match active.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    return Ok(Self {
                        active: Arc::clone(active),
                    });
                }
                Err(observed) => current = observed,
            }
        }
    }
}

impl Drop for BudgetSlot {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Creates one pixelforge encoder per session.
pub struct PixelforgeFactory<
    F: StoredFrame = ImportedWindow,
    B: EncodeBackend<F> = PixelforgeBackend,
> {
    store: Arc<CompositorFrameStore<F>>,
    max_encoders: usize,
    active: Arc<AtomicUsize>,
    /// The highest bitrate any encoder of this factory may be told to use.
    bitrate_ceiling_kbps: Option<u32>,
    /// Whether the device can encode the profile at all.
    support: Box<dyn Fn(&ClientProfile) -> Result<(), EncodeError>>,
    /// Makes one backend for a profile, a picture and the stream's peak.
    make: Box<dyn Fn(&ClientProfile, &FramePicture, u32) -> Result<B, EncodeError>>,
}

impl<F: StoredFrame, B: EncodeBackend<F>> PixelforgeFactory<F, B> {
    /// A pool over `store`, at most `max_encoders` at a time.
    ///
    /// `support` answers whether the device can encode a profile; `make` builds
    /// one backend for a profile, the picture it will encode and the peak
    /// bitrate its stream header must be made for. The two are separate so the
    /// tests can run the pool without a GPU while the production constructor
    /// ([`PixelforgeFactory::new`]) asks the device both questions.
    pub fn with_backend(
        store: Arc<CompositorFrameStore<F>>,
        max_encoders: usize,
        support: impl Fn(&ClientProfile) -> Result<(), EncodeError> + 'static,
        make: impl Fn(&ClientProfile, &FramePicture, u32) -> Result<B, EncodeError> + 'static,
    ) -> Self {
        Self {
            store,
            max_encoders,
            active: Arc::new(AtomicUsize::new(0)),
            bitrate_ceiling_kbps: None,
            support: Box::new(support),
            make: Box::new(make),
        }
    }

    /// The most this factory's encoders may be told to use, in kbit/s.
    ///
    /// A pixelforge stream's header states a level for the bitrate it was made
    /// with, and the rate control can be lowered from there but not raised
    /// above it. The pool therefore makes each stream for this ceiling and
    /// starts it at the negotiated rate, so a controller can move within it.
    pub fn with_bitrate_ceiling_kbps(mut self, kbps: u32) -> Self {
        self.bitrate_ceiling_kbps = Some(kbps);
        self
    }

    /// How many encoders this factory currently holds.
    pub fn active_encoders(&self) -> usize {
        self.active.load(Ordering::Acquire)
    }

    /// The picture this window's encoder will be made for.
    ///
    /// Once the window has a frame, the profile must name that picture: a
    /// profile of another size would be encoded at a size its client did not
    /// negotiate, and a profile of another format would read the pixels wrong.
    /// Before the first frame arrives the negotiated picture stands in; if the
    /// window's buffer turns out to be the other RGB layout, the first encode
    /// refuses once and the session layer's one replacement remakes the encoder
    /// for the format the store now holds.
    fn picture_for(
        &self,
        window: WindowId,
        profile: &ClientProfile,
    ) -> Result<FramePicture, EncodeError> {
        let Some(picture) = self.store.picture(window) else {
            return Ok(FramePicture {
                width: profile.width,
                height: profile.height,
                format: vk::Format::B8G8R8A8_UNORM,
            });
        };
        if picture.width != profile.width || picture.height != profile.height {
            return Err(EncodeError::Refused {
                reason: format!(
                    "profile asks for {}x{} but the imported picture is {}x{}",
                    profile.width, profile.height, picture.width, picture.height
                ),
            });
        }
        rgb_format(picture.format)?;
        Ok(picture)
    }

    /// The peak bitrate an encoder for `profile` is made with, in kbit/s.
    ///
    /// The ceiling when one was set, and never below the negotiated rate: a
    /// client that negotiated above the ceiling gets its own rate as the peak,
    /// because the stream cannot be made for less than it starts at.
    fn peak_kbps(&self, profile: &ClientProfile) -> u32 {
        self.bitrate_ceiling_kbps
            .unwrap_or(profile.initial_bitrate_kbps)
            .max(profile.initial_bitrate_kbps)
    }
}

impl PixelforgeFactory<ImportedWindow, PixelforgeBackend> {
    /// The process's encoder pool: one `VideoContext`, one store, one encoder
    /// per session.
    ///
    /// The context is the process's only one — creating each encoder from it is
    /// what keeps the device, its queues and its descriptor pools shared. The
    /// profile check asks this device whether it encodes the codec at all; a
    /// device that does not is a refusal, never a fallback codec.
    pub fn new(
        context: VideoContext,
        store: Arc<CompositorFrameStore>,
        max_encoders: usize,
    ) -> Self {
        let support_context = context.clone();
        let support = move |profile: &ClientProfile| {
            let codec = profile_refusal(profile)?;
            if !support_context.supports_encode(codec) {
                return Err(EncodeError::Refused {
                    reason: format!("this device has no {codec:?} encoder"),
                });
            }
            Ok(())
        };
        let maker = context.clone();
        let make = move |profile: &ClientProfile,
                         picture: &FramePicture,
                         peak_kbps: u32|
              -> Result<PixelforgeBackend, EncodeError> {
            PixelforgeBackend::new(maker.clone(), profile, picture, peak_kbps)
        };
        Self::with_backend(store, max_encoders, support, make)
    }
}

impl<F: StoredFrame + 'static, B: EncodeBackend<F> + 'static> EncoderFactory
    for PixelforgeFactory<F, B>
{
    fn create(
        &mut self,
        profile: &ClientProfile,
        window: WindowId,
    ) -> Result<Box<dyn FrameEncoder>, EncodeError> {
        profile_refusal(profile)?;
        let picture = self.picture_for(window, profile)?;
        (self.support)(profile)?;
        let peak_kbps = self.peak_kbps(profile);
        // The slot is taken before the GPU session is made: a full budget must
        // refuse without creating one, and a `make` that fails gives the slot
        // back through its drop.
        let budget = BudgetSlot::reserve(&self.active, self.max_encoders)?;
        let backend = (self.make)(profile, &picture, peak_kbps)?;
        tracing::info!(
            window,
            codec_id = profile.codec_id,
            width = picture.width,
            height = picture.height,
            peak_kbps,
            active = self.active.load(Ordering::Acquire),
            limit = self.max_encoders,
            "created one pixelforge encoder for a session"
        );
        Ok(Box::new(PixelforgeEncoder {
            backend,
            store: Arc::clone(&self.store),
            window,
            picture,
            peak_kbps,
            awaiting_keyframe: true,
            _budget: budget,
        }))
    }
}

/// One session's pixelforge encoder.
pub struct PixelforgeEncoder<
    F: StoredFrame = ImportedWindow,
    B: EncodeBackend<F> = PixelforgeBackend,
> {
    backend: B,
    store: Arc<CompositorFrameStore<F>>,
    window: WindowId,
    /// The picture this encoder was made for.
    picture: FramePicture,
    /// The highest bitrate, in kbit/s, this encoder's stream was made for.
    peak_kbps: u32,
    /// No packets leave until an independently decodable frame arrives.
    ///
    /// A session created mid-stream would otherwise start a client on a delta
    /// whose references it never received. Set again by
    /// [`FrameEncoder::request_keyframe`], so a client that asked for a keyframe
    /// is not sent deltas against a picture it says it cannot use.
    awaiting_keyframe: bool,
    /// The factory slot, given back when this encoder is dropped. The field is
    /// never read: holding it is what keeps the slot reserved for this
    /// encoder's lifetime.
    _budget: BudgetSlot,
}

impl<F: StoredFrame, B: EncodeBackend<F>> FrameEncoder for PixelforgeEncoder<F, B> {
    fn encode(&mut self, frame: &CapturedFrame) -> Result<Vec<EncodedFrame>, EncodeError> {
        // `frame.bytes` is not read: the pixels are the store's imported image,
        // and a layer-style payload here would mean nothing.
        if frame.window != self.window {
            return Ok(Vec::new());
        }
        // The frame this event names, or nothing. The `Arc` is held for the
        // whole call, including the wait for the GPU inside `encode`, so a
        // store replacement cannot free an image being read.
        let Some(image) = self.store.get_matching(frame.window, frame.seq) else {
            return Ok(Vec::new());
        };
        if image.width() != self.picture.width || image.height() != self.picture.height {
            // The window was resized since this session negotiated its picture.
            // Encoding the new size under the old promise would make the client
            // scale or crop a picture it was told was another size, and 2B1 has
            // no renegotiation: the session layer remakes a failed encoder
            // once, and the remake refuses a profile that no longer matches the
            // picture the store holds.
            return Err(EncodeError::Failed {
                reason: format!(
                    "the window's buffer is {}x{} but this encoder was made for {}x{}",
                    image.width(),
                    image.height(),
                    self.picture.width,
                    self.picture.height
                ),
            });
        }
        if image.format() != self.picture.format {
            // The other RGB layout reads as the wrong colours, not as a worse
            // picture. The session layer remakes a failed encoder once, and the
            // replacement is made for the format the store now holds.
            return Err(EncodeError::Failed {
                reason: format!(
                    "the window's buffer is {:?} but this encoder was made for {:?}",
                    image.format(),
                    self.picture.format
                ),
            });
        }
        let encoded = self.backend.encode(image.as_ref())?;
        // A packet with no bitstream is not a frame, and it must not open the
        // keyframe gate: the client would be told a keyframe is on its way and
        // then be sent deltas against a picture it never received.
        if encoded.data.is_empty() {
            return Ok(Vec::new());
        }
        if self.awaiting_keyframe {
            if !encoded.keyframe {
                return Ok(Vec::new());
            }
            self.awaiting_keyframe = false;
        }
        Ok(vec![EncodedFrame {
            data: split_payload(&encoded.data),
            keyframe: encoded.keyframe,
        }])
    }

    fn set_bitrate_kbps(&mut self, kbps: u32) -> Result<(), EncodeError> {
        if kbps == 0 {
            return Err(EncodeError::Refused {
                reason: "a bitrate of 0 kbit/s".to_owned(),
            });
        }
        if kbps > self.peak_kbps {
            // The stream header states a level for its peak; a rate above it is
            // outside what this stream was made for, and pixelforge refuses it.
            return Err(EncodeError::Refused {
                reason: format!(
                    "{kbps} kbit/s is above the {} kbit/s this stream was made for",
                    self.peak_kbps
                ),
            });
        }
        self.backend.set_bitrate_kbps(kbps)
    }

    fn request_keyframe(&mut self) -> Result<(), EncodeError> {
        self.backend.request_idr();
        // Only after the encoder has the request: a failed request produces no
        // keyframe, and waiting for one that was never asked for would starve
        // the stream.
        self.awaiting_keyframe = true;
        Ok(())
    }
}

/// Cut one packet into payloads that fit one media datagram.
///
/// Exactly as Plan 2A's capture loop does: `packetise` sends one datagram per
/// element and never fragments, so the only place a frame is cut is here.
fn split_payload(data: &[u8]) -> Vec<Vec<u8>> {
    data.chunks(MAX_MEDIA_PAYLOAD).map(<[u8]>::to_vec).collect()
}

impl PixelforgeBackend {
    /// An encoder for `profile` that reads `picture`'s pixels on the GPU.
    ///
    /// The stream is made for `peak_kbps` and then immediately lowered to the
    /// negotiated rate, so the client starts at the rate it asked for and the
    /// controller can still raise it up to the peak later.
    pub fn new(
        context: VideoContext,
        profile: &ClientProfile,
        picture: &FramePicture,
        peak_kbps: u32,
    ) -> Result<Self, EncodeError> {
        let codec = profile_refusal(profile)?;
        let rgb = rgb_format(picture.format)?;
        let config = pixelforge::EncodeConfig::new(codec, picture.width, picture.height)
            .with_source(pixelforge::Source::Rgb(pixelforge::RgbSource::new(
                rgb,
                pixelforge::ColorSpec::Srgb,
            )))
            // The GPU colour converter is the path a foreign image was proved
            // to encode through; a device that cannot run it is refused rather
            // than silently switched to the encoder's own RGB input path.
            .with_conversion(pixelforge::ConversionPreference::Shader)
            .with_frame_rate(u32::from(profile.fps), 1)
            .with_rate_control(pixelforge::RateControl::Cbr {
                bitrate: peak_kbps.saturating_mul(1_000),
            })
            .with_encode_usage_hint(pixelforge::EncodeUsageHint::Streaming)
            .with_encode_content_hint(pixelforge::EncodeContentHint::Rendered)
            .with_encoder_tuning_mode(pixelforge::EncoderTuningMode::LowLatency);
        let mut encoder = pixelforge::Encoder::new(context.clone(), config).map_err(|error| {
            EncodeError::Refused {
                reason: format!("pixelforge cannot encode this profile: {error}"),
            }
        })?;
        if peak_kbps > profile.initial_bitrate_kbps {
            encoder
                .set_rate_control(pixelforge::RateControl::Cbr {
                    bitrate: profile.initial_bitrate_kbps.saturating_mul(1_000),
                })
                .map_err(|error| EncodeError::Failed {
                    reason: format!("lower the encoder to the negotiated bitrate: {error}"),
                })?;
        }
        tracing::info!(
            codec = ?codec,
            width = picture.width,
            height = picture.height,
            format = ?picture.format,
            conversion = ?encoder.conversion(),
            initial_kbps = profile.initial_bitrate_kbps,
            peak_kbps,
            "made a pixelforge encoder for a compositor window"
        );
        Ok(Self {
            encoder,
            context,
            ceiling_kbps: peak_kbps,
        })
    }
}

impl EncodeBackend<ImportedWindow> for PixelforgeBackend {
    fn encode(&mut self, frame: &ImportedWindow) -> Result<EncodedPicture, EncodeError> {
        // The importer waited on the frame's read fence before the frame was
        // stored, so the image is ready to read here. `SourceImage` must be
        // dropped before the `ImportedWindow` that owns the image; it is local
        // to this call, and the caller holds the `Arc` past its return.
        let source =
            pixelforge::SourceImage::new(&self.context, frame.image, pixelforge::Handoff::External)
                .map_err(|error| EncodeError::Failed {
                    reason: format!("wrap the imported image as an encoder source: {error}"),
                })?;
        let future = self
            .encoder
            .submit(pixelforge::Frame::image(&source))
            .map_err(|error| EncodeError::Failed {
                reason: format!("submit the imported frame: {error}"),
            })?;
        let packet = pollster::block_on(future).map_err(|error| EncodeError::Failed {
            reason: format!("encode the imported frame: {error}"),
        })?;
        let keyframe = packet.is_key_frame();
        Ok(EncodedPicture {
            data: packet.data,
            keyframe,
        })
    }

    fn request_idr(&mut self) {
        self.encoder.request_idr();
    }

    fn set_bitrate_kbps(&mut self, kbps: u32) -> Result<(), EncodeError> {
        if kbps > self.ceiling_kbps {
            return Err(EncodeError::Refused {
                reason: format!(
                    "{kbps} kbit/s is above the {} kbit/s peak this stream was made for",
                    self.ceiling_kbps
                ),
            });
        }
        self.encoder
            .set_rate_control(pixelforge::RateControl::Cbr {
                bitrate: kbps.saturating_mul(1_000),
            })
            .map_err(|error| EncodeError::Failed {
                reason: format!("set {kbps} kbit/s: {error}"),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nesprotocol::v4::control::AUDIO_LAYOUT_STEREO;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::sync::atomic::AtomicBool;
    use std::sync::{Mutex, MutexGuard};

    const WINDOW: WindowId = 1;

    /// One frame the store can hold, with a drop flag so a test can see when
    /// the image is freed.
    struct TestImage {
        window: WindowId,
        seq: u32,
        width: u32,
        height: u32,
        format: vk::Format,
        /// Bumped into the fake backend so a test can tell which frame it read.
        tag: u8,
        alive: Arc<AtomicBool>,
    }

    impl TestImage {
        fn new(window: WindowId, seq: u32, tag: u8) -> Self {
            Self {
                window,
                seq,
                width: 1920,
                height: 1080,
                format: vk::Format::B8G8R8A8_UNORM,
                tag,
                alive: Arc::new(AtomicBool::new(true)),
            }
        }

        fn sized(mut self, width: u32, height: u32) -> Self {
            self.width = width;
            self.height = height;
            self
        }

        fn with_format(mut self, format: vk::Format) -> Self {
            self.format = format;
            self
        }
    }

    impl Drop for TestImage {
        fn drop(&mut self) {
            self.alive.store(false, Ordering::SeqCst);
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
            self.format
        }
    }

    /// One call a backend made, in order.
    #[derive(Debug, PartialEq, Eq)]
    enum Call {
        Encoded { window: WindowId, seq: u32, tag: u8 },
        Keyframe,
        Bitrate { encoder: usize, kbps: u32 },
    }

    /// Everything the fake backends and the test share.
    #[derive(Default)]
    struct Script {
        calls: Mutex<Vec<Call>>,
        /// What the next encode returns as its frame type.
        next_keyframe: AtomicBool,
        /// How many bytes the next packet holds.
        payload: AtomicUsize,
        /// Run inside an encode, before it returns, once.
        during_encode: Mutex<Option<Box<dyn Fn()>>>,
        /// Whether the frame was alive when the encode read it.
        tag_read: Mutex<Option<u8>>,
        next_id: AtomicUsize,
    }

    impl Script {
        fn calls(&self) -> MutexGuard<'_, Vec<Call>> {
            self.calls
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        }

        fn keyframe(&self, keyframe: bool) {
            self.next_keyframe.store(keyframe, Ordering::SeqCst);
        }

        fn payload(&self, bytes: usize) {
            self.payload.store(bytes, Ordering::SeqCst);
        }

        fn bitrates(&self) -> Vec<(usize, u32)> {
            self.calls()
                .iter()
                .filter_map(|call| match call {
                    Call::Bitrate { encoder, kbps } => Some((*encoder, *kbps)),
                    _ => None,
                })
                .collect()
        }
    }

    struct FakeBackend {
        id: usize,
        script: Arc<Script>,
    }

    impl EncodeBackend<TestImage> for FakeBackend {
        fn encode(&mut self, frame: &TestImage) -> Result<EncodedPicture, EncodeError> {
            self.script.calls().push(Call::Encoded {
                window: frame.window,
                seq: frame.seq,
                tag: frame.tag,
            });
            *self
                .script
                .tag_read
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(frame.tag);
            // A store replacement, if the test asked for one, happens while the
            // encode is holding the frame it was given.
            let hook = self
                .script
                .during_encode
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
            if let Some(hook) = hook {
                hook();
            }
            Ok(EncodedPicture {
                data: vec![0xA5; self.script.payload.load(Ordering::SeqCst)],
                keyframe: self.script.next_keyframe.load(Ordering::SeqCst),
            })
        }

        fn request_idr(&mut self) {
            self.script.calls().push(Call::Keyframe);
        }

        fn set_bitrate_kbps(&mut self, kbps: u32) -> Result<(), EncodeError> {
            self.script.calls().push(Call::Bitrate {
                encoder: self.id,
                kbps,
            });
            Ok(())
        }
    }

    struct Pool {
        factory: PixelforgeFactory<TestImage, FakeBackend>,
        store: Arc<CompositorFrameStore<TestImage>>,
        script: Arc<Script>,
    }

    fn profile() -> ClientProfile {
        ClientProfile {
            codec_id: CODEC_ID_H264,
            bit_depth: 8,
            chroma: 0,
            width: 1920,
            height: 1080,
            fps: 60,
            initial_bitrate_kbps: 8_000,
            audio_layouts: AUDIO_LAYOUT_STEREO,
        }
    }

    fn captured(window: WindowId, seq: u32) -> CapturedFrame {
        CapturedFrame {
            window,
            seq,
            width: 1920,
            height: 1080,
            sent_us: u64::from(seq) * 1_000,
            // Deliberately present and deliberately ignored: the pixels are the
            // imported image, not this buffer.
            bytes: vec![0xFF; 64],
        }
    }

    fn pool(max_encoders: usize) -> Pool {
        let store: Arc<CompositorFrameStore<TestImage>> = Arc::new(CompositorFrameStore::new());
        let script = Arc::new(Script::default());
        script.payload(1_000);
        script.keyframe(true);
        let maker = Arc::clone(&script);
        let factory = PixelforgeFactory::with_backend(
            Arc::clone(&store),
            max_encoders,
            |_profile: &ClientProfile| Ok(()),
            move |_profile: &ClientProfile, _picture: &FramePicture, _peak: u32| {
                let id = maker.next_id.fetch_add(1, Ordering::SeqCst);
                Ok(FakeBackend {
                    id,
                    script: Arc::clone(&maker),
                })
            },
        );
        Pool {
            factory,
            store,
            script,
        }
    }

    fn insert(pool: &Pool, image: TestImage) -> Arc<AtomicBool> {
        let alive = Arc::clone(&image.alive);
        pool.store.insert(Arc::new(image));
        alive
    }

    /// A profile that names another picture than the one the compositor
    /// committed is refused, with both pictures in the reason. A codec or pixel
    /// layout this path cannot encode is refused the same way.
    #[test]
    fn a_profile_that_does_not_match_the_imported_picture_is_refused() {
        let mut pool = pool(4);
        insert(&pool, TestImage::new(WINDOW, 1, 1));

        let mut smaller = profile();
        smaller.width = 1280;
        smaller.height = 720;
        match pool.factory.create(&smaller, WINDOW) {
            Err(EncodeError::Refused { reason }) => assert!(
                reason.contains("1280x720") && reason.contains("1920x1080"),
                "the refusal names both pictures: {reason}"
            ),
            Err(other) => panic!("a 1280x720 profile is refused, but not as a refusal: {other:?}"),
            Ok(_) => panic!("a 1280x720 profile must not be encoded from a 1080p picture"),
        }

        // The matching profile is accepted, and takes a slot.
        let _encoder = pool
            .factory
            .create(&profile(), WINDOW)
            .expect("the negotiated picture is encodable");
        assert_eq!(pool.factory.active_encoders(), 1);

        // Codec and layout promises, each refused before anything is created.
        let mut pyrowave = profile();
        pyrowave.codec_id = CODEC_ID_PYROWAVE;
        match pool.factory.create(&pyrowave, WINDOW) {
            Err(EncodeError::Refused { reason }) => assert!(
                reason.to_lowercase().contains("pyrowave"),
                "the refusal names PyroWave, not a generic codec mismatch: {reason}"
            ),
            Err(other) => panic!("a PyroWave profile is refused, but not as a refusal: {other:?}"),
            Ok(_) => panic!("a PyroWave profile must not be encoded by pixelforge"),
        }
        for (what, ask) in [
            ("an unknown codec", {
                let mut p = profile();
                p.codec_id = 0x00FF;
                p
            }),
            ("10-bit", {
                let mut p = profile();
                p.bit_depth = 10;
                p
            }),
            ("another chroma", {
                let mut p = profile();
                p.chroma = 1;
                p
            }),
            ("no frame rate", {
                let mut p = profile();
                p.fps = 0;
                p
            }),
            ("no picture", {
                let mut p = profile();
                p.width = 0;
                p
            }),
            ("no bitrate", {
                let mut p = profile();
                p.initial_bitrate_kbps = 0;
                p
            }),
        ] {
            assert!(
                matches!(
                    pool.factory.create(&ask, WINDOW),
                    Err(EncodeError::Refused { .. })
                ),
                "{what} must be refused, not encoded"
            );
        }
        assert_eq!(
            pool.factory.active_encoders(),
            1,
            "a refusal creates nothing and takes no slot"
        );
    }

    /// Past the cap the factory refuses with the typed budget error, and leaves
    /// the encoders it already made alone.
    #[test]
    fn the_factory_refuses_past_its_budget() {
        let mut pool = pool(2);
        let first = pool.factory.create(&profile(), WINDOW).expect("slot 1");
        let second = pool.factory.create(&profile(), WINDOW).expect("slot 2");
        assert_eq!(pool.factory.active_encoders(), 2);

        match pool.factory.create(&profile(), WINDOW) {
            Err(EncodeError::BudgetExhausted { active, limit }) => {
                assert_eq!((active, limit), (2, 2));
            }
            Err(other) => panic!("the third encoder is refused, but not by the budget: {other:?}"),
            Ok(_) => panic!("a third encoder must not fit a budget of two"),
        }

        // The refusal did not disturb the sessions that hold the slots.
        drop((first, second));
        assert_eq!(pool.factory.active_encoders(), 0);
    }

    /// A slot is the encoder's, not the session's: dropping the encoder gives it
    /// back, which is what lets the session layer replace a failed encoder
    /// without a second slot.
    #[test]
    fn dropping_an_encoder_frees_its_budget_slot() {
        let mut pool = pool(1);
        let encoder = pool
            .factory
            .create(&profile(), WINDOW)
            .expect("the one slot");
        assert!(
            pool.factory.create(&profile(), WINDOW).is_err(),
            "one encoder fills a budget of one"
        );

        drop(encoder);

        assert_eq!(pool.factory.active_encoders(), 0);
        assert!(
            pool.factory.create(&profile(), WINDOW).is_ok(),
            "a dropped encoder's slot is available again"
        );
    }

    /// An event for a sequence the store no longer holds produces nothing: the
    /// encoder never encodes a newer frame under an older event's timestamp.
    #[test]
    fn a_frame_from_another_window_or_sequence_is_not_encoded() {
        let mut pool = pool(4);
        insert(&pool, TestImage::new(WINDOW, 2, 2));
        let mut encoder = pool
            .factory
            .create(&profile(), WINDOW)
            .expect("one encoder");

        assert_eq!(
            encoder
                .encode(&captured(WINDOW, 1))
                .expect("a gap is not an error"),
            Vec::<EncodedFrame>::new(),
            "sequence 1 was replaced by 2; its pixels are gone"
        );
        assert_eq!(
            encoder.encode(&captured(WINDOW + 1, 2)).expect("a gap"),
            Vec::<EncodedFrame>::new(),
            "another window's frame is not this session's picture"
        );
        assert!(
            pool.script.calls().is_empty(),
            "no encode reached the backend"
        );

        assert_eq!(
            encoder
                .encode(&captured(WINDOW, 2))
                .expect("the stored frame"),
            vec![EncodedFrame {
                data: vec![vec![0xA5; 1_000]],
                keyframe: true,
            }]
        );
    }

    /// Replacing the store entry during an encode does not free the image that
    /// encode is reading, and the encode read the frame the store held when it
    /// started.
    #[test]
    fn a_replaced_frame_cannot_free_the_held_image() {
        let mut pool = pool(4);
        let alive = insert(&pool, TestImage::new(WINDOW, 1, 7));
        let mut encoder = pool
            .factory
            .create(&profile(), WINDOW)
            .expect("one encoder");

        // While the encode runs, the compositor's next frame replaces the entry
        // and the store drops its only handle to the frame being encoded.
        let observed = Arc::new(AtomicBool::new(false));
        let observed_in_hook = Arc::clone(&observed);
        let image_alive = Arc::clone(&alive);
        let store = Arc::clone(&pool.store);
        *pool.script.during_encode.lock().expect("unpoisoned") = Some(Box::new(move || {
            store.insert(Arc::new(TestImage::new(WINDOW, 2, 8)));
            // The store's handle is gone; if the encode did not hold its own,
            // the insert above would have destroyed the image.
            observed_in_hook.store(image_alive.load(Ordering::SeqCst), Ordering::SeqCst);
        }));

        let encoded = encoder
            .encode(&captured(WINDOW, 1))
            .expect("the held frame");

        assert_eq!(encoded.len(), 1, "the encode produced its packet");
        assert_eq!(
            *pool.script.tag_read.lock().expect("unpoisoned"),
            Some(7),
            "the encode read the frame the event named, not the replacement"
        );
        assert!(
            observed.load(Ordering::SeqCst),
            "the image is alive after the store replaced it, while the encode reads it"
        );
        assert!(
            pool.store.get_matching(WINDOW, 1).is_none(),
            "the store has moved on to sequence 2"
        );
        assert!(
            !alive.load(Ordering::SeqCst),
            "with the encode done, the replaced frame's last handle is gone"
        );
    }

    /// The first packet a client receives is independently decodable, and a
    /// keyframe request closes the gate again.
    #[test]
    fn a_delta_is_withheld_until_a_keyframe() {
        let mut pool = pool(4);
        insert(&pool, TestImage::new(WINDOW, 1, 1));
        let mut encoder = pool
            .factory
            .create(&profile(), WINDOW)
            .expect("one encoder");

        pool.script.keyframe(false);
        assert_eq!(
            encoder.encode(&captured(WINDOW, 1)).expect("event 1"),
            Vec::<EncodedFrame>::new(),
            "a session that starts mid-stream must not send a delta first"
        );

        pool.script.keyframe(true);
        let first = encoder.encode(&captured(WINDOW, 1)).expect("event 1 again");
        assert_eq!(first.len(), 1, "the keyframe opens the gate");
        assert!(first[0].keyframe);

        pool.script.keyframe(false);
        assert_eq!(
            encoder.encode(&captured(WINDOW, 1)).expect("a delta"),
            vec![EncodedFrame {
                data: vec![vec![0xA5; 1_000]],
                keyframe: false,
            }],
            "deltas follow once a keyframe has been sent"
        );

        // A client that asks for a keyframe is not sent deltas against a
        // picture it says it cannot use.
        encoder.request_keyframe().expect("the request is taken");
        assert_eq!(
            encoder.encode(&captured(WINDOW, 1)).expect("a delta"),
            Vec::<EncodedFrame>::new(),
            "the gate is closed again by the request"
        );
        pool.script.keyframe(true);
        let asked = encoder
            .encode(&captured(WINDOW, 1))
            .expect("the asked keyframe");
        assert_eq!(asked.len(), 1, "the asked keyframe reopens the gate");
        assert!(asked[0].keyframe);
        assert_eq!(
            pool.script
                .calls()
                .iter()
                .filter(|call| matches!(call, Call::Keyframe))
                .count(),
            1,
            "one IDR request reached the encoder"
        );
    }

    /// A bitrate change reaches this session's encoder and no other; the other
    /// session's stream is unchanged.
    #[test]
    fn a_bitrate_change_only_touches_this_encoder() {
        let mut pool = pool(4);
        let alive = insert(&pool, TestImage::new(WINDOW, 1, 1));
        assert!(alive.load(Ordering::SeqCst));
        let mut first = pool.factory.create(&profile(), WINDOW).expect("client one");
        let mut second = pool.factory.create(&profile(), WINDOW).expect("client two");

        first.set_bitrate_kbps(4_500).expect("below the peak");

        assert_eq!(
            pool.script.bitrates(),
            vec![(0, 4_500)],
            "one command, to the encoder that asked for it"
        );

        // Both streams still encode the same frame; the change did not mutate
        // the other client's output.
        let one = first.encode(&captured(WINDOW, 1)).expect("client one");
        let two = second.encode(&captured(WINDOW, 1)).expect("client two");
        assert_eq!(one, two, "the bitrate change left the stream untouched");
        assert_eq!(one.len(), 1);
        assert_eq!(
            pool.script.bitrates(),
            vec![(0, 4_500)],
            "no other encoder was told anything"
        );
    }

    /// A rate above the peak the stream header was made for is refused before
    /// the encoder sees it.
    #[test]
    fn a_bitrate_above_the_stream_header_is_refused() {
        let mut pool = pool(4);
        let mut encoder = pool
            .factory
            .create(&profile(), WINDOW)
            .expect("one encoder");

        match encoder.set_bitrate_kbps(20_000) {
            Err(EncodeError::Refused { reason }) => assert!(
                reason.contains("20_000") || reason.contains("20000"),
                "the refusal names the rate: {reason}"
            ),
            Ok(()) => panic!("a rate above the peak must be refused"),
            Err(other) => panic!("the rate is refused, but not as a refusal: {other:?}"),
        }
        assert!(
            pool.script.bitrates().is_empty(),
            "a refused rate never reaches the encoder"
        );
        assert!(
            matches!(
                encoder.set_bitrate_kbps(0),
                Err(EncodeError::Refused { .. })
            ),
            "0 kbit/s names no rate"
        );
    }

    /// A packet bigger than one datagram is cut exactly as Plan 2A's capture
    /// loop cuts one.
    #[test]
    fn an_encoded_packet_is_split_at_the_media_payload_budget() {
        let mut pool = pool(4);
        insert(&pool, TestImage::new(WINDOW, 1, 1));
        let mut encoder = pool
            .factory
            .create(&profile(), WINDOW)
            .expect("one encoder");
        pool.script.payload(MAX_MEDIA_PAYLOAD * 2 + 7);

        let encoded = encoder.encode(&captured(WINDOW, 1)).expect("one packet");
        assert_eq!(encoded.len(), 1);
        assert_eq!(
            encoded[0].data.len(),
            3,
            "two full payloads and a remainder"
        );
        assert_eq!(encoded[0].data[0].len(), MAX_MEDIA_PAYLOAD);
        assert_eq!(encoded[0].data[1].len(), MAX_MEDIA_PAYLOAD);
        assert_eq!(encoded[0].data[2].len(), 7);
        assert_eq!(
            encoded[0].data.concat().len(),
            MAX_MEDIA_PAYLOAD * 2 + 7,
            "splitting preserves every byte"
        );
    }

    /// The two RGB layouts the importer accepts are the two pixelforge encodes
    /// from; anything else is refused rather than read as the wrong colours.
    #[test]
    fn only_the_importers_two_rgb_layouts_are_encodable() {
        assert_eq!(
            rgb_format(vk::Format::B8G8R8A8_UNORM).ok(),
            Some(pixelforge::RgbFormat::BGRA)
        );
        assert_eq!(
            rgb_format(vk::Format::R8G8B8A8_UNORM).ok(),
            Some(pixelforge::RgbFormat::RGBA)
        );
        assert!(rgb_format(vk::Format::R16G16B16A16_UNORM).is_err());
    }

    /// A frame whose buffer is the other RGB layout fails once, so the session
    /// layer remakes the encoder for the format the window actually commits.
    #[test]
    fn a_frame_in_another_layout_fails_once_for_the_session_to_remake() {
        let mut pool = pool(4);
        insert(&pool, TestImage::new(WINDOW, 1, 1));
        let mut encoder = pool
            .factory
            .create(&profile(), WINDOW)
            .expect("one encoder");

        pool.store.insert(Arc::new(
            TestImage::new(WINDOW, 2, 2).with_format(vk::Format::R8G8B8A8_UNORM),
        ));
        assert!(
            matches!(
                encoder.encode(&captured(WINDOW, 2)),
                Err(EncodeError::Failed { .. })
            ),
            "the wrong layout is a failed encode, not a wrong-coloured picture"
        );

        // The replacement is made from the picture the store now holds.
        let mut remade = pool.factory.create(&profile(), WINDOW).expect("remade");
        assert_eq!(
            remade.encode(&captured(WINDOW, 2)).expect("the new layout"),
            vec![EncodedFrame {
                data: vec![vec![0xA5; 1_000]],
                keyframe: true,
            }]
        );
    }

    /// A resized window is a picture the session did not negotiate: the encode
    /// fails once, and the remake is refused because the profile no longer
    /// matches what the compositor commits.
    #[test]
    fn a_resized_window_fails_and_the_remake_is_refused() {
        let mut pool = pool(4);
        insert(&pool, TestImage::new(WINDOW, 1, 1));
        let mut encoder = pool
            .factory
            .create(&profile(), WINDOW)
            .expect("one encoder");
        pool.store
            .insert(Arc::new(TestImage::new(WINDOW, 2, 2).sized(1280, 720)));

        assert!(
            matches!(
                encoder.encode(&captured(WINDOW, 2)),
                Err(EncodeError::Failed { .. })
            ),
            "a 720p buffer is not the 1080p picture the session negotiated"
        );
        assert!(
            pool.script.calls().is_empty(),
            "nothing was encoded at the wrong size"
        );

        // The session layer's one replacement asks for the same profile, and
        // the store now holds a picture it does not name.
        assert!(
            matches!(
                pool.factory.create(&profile(), WINDOW),
                Err(EncodeError::Refused { .. })
            ),
            "the profile cannot be remade against a different picture"
        );
    }

    /// A packet with no bitstream must not open the keyframe gate: a client
    /// told a keyframe is coming would then be sent deltas against a picture it
    /// never received.
    #[test]
    fn an_empty_packet_does_not_open_the_keyframe_gate() {
        let mut pool = pool(4);
        insert(&pool, TestImage::new(WINDOW, 1, 1));
        let mut encoder = pool
            .factory
            .create(&profile(), WINDOW)
            .expect("one encoder");

        pool.script.keyframe(true);
        pool.script.payload(0);
        assert_eq!(
            encoder
                .encode(&captured(WINDOW, 1))
                .expect("a blank packet"),
            Vec::<EncodedFrame>::new(),
            "a zero-length packet is not a frame"
        );

        pool.script.payload(100);
        pool.script.keyframe(false);
        assert_eq!(
            encoder.encode(&captured(WINDOW, 1)).expect("a delta"),
            Vec::<EncodedFrame>::new(),
            "the gate is still waiting for a real keyframe"
        );

        pool.script.keyframe(true);
        assert_eq!(
            encoder
                .encode(&captured(WINDOW, 1))
                .expect("a keyframe")
                .len(),
            1,
            "the first real keyframe opens the gate"
        );
    }

    /// The whole pool on real hardware: a real DMA-BUF imported as a compositor
    /// frame, a real pixelforge encoder made by the factory from the negotiated
    /// profile, one synchronously encoded packet, and a bitrate change that
    /// reaches this encoder and is capped at the stream's own peak.
    ///
    /// The DMA-BUF is allocated by pixelforge because no nescope runs in a unit
    /// test; it has the same device-local, modifier-tiled layout nescope exports
    /// from a `wl_buffer`, and the import is a second, independent image over
    /// it. The nescope→neshub frame is Task 8's integration test.
    #[test]
    #[ignore = "needs the host GPU"]
    fn a_real_pixelforge_encoder_encodes_an_imported_frame() {
        use nesprotocol::v4::window_ipc::{BufferFrame, BufferPlane};
        use pixelforge::{
            Codec, ColorSpec, ConversionPreference, EncodeConfig, Encoder, RgbFormat, RgbSource,
            Source,
        };

        use super::super::compositor_import::import_window_frame;

        let context = pixelforge::VideoContextBuilder::new()
            .app_name("neshub-pixelforge-encoder-test")
            .require_encode(Codec::H264)
            .build()
            .expect("an H.264 encoder on this host");

        // A real exportable DMA-BUF, as Task 6's hardware test builds one.
        let allocator = Encoder::new(
            context.clone(),
            EncodeConfig::h264(320, 256)
                .with_source(Source::Rgb(RgbSource::new(
                    RgbFormat::BGRA,
                    ColorSpec::Srgb,
                )))
                .with_conversion(ConversionPreference::Shader),
        )
        .expect("an allocator encoder");
        let formats = allocator.dmabuf_format().expect("DMA-BUF input");
        let modifiers: Vec<u64> = formats
            .modifiers
            .iter()
            .filter(|modifier| modifier.exportable && modifier.zero_copy)
            .map(|modifier| modifier.modifier)
            .collect();
        assert!(!modifiers.is_empty(), "no exportable modifier: {formats:?}");
        let allocated = allocator
            .allocate_input(&modifiers)
            .expect("a DMA-BUF input");
        let exported = allocated.export().expect("the DMA-BUF");

        let sync = export_read_fence(exported.fd.as_raw_fd()).expect("a read fence");
        let frame = BufferFrame {
            window: WINDOW,
            seq: 3,
            width: exported.width,
            height: exported.height,
            fourcc: exported.format,
            modifier: exported.modifier,
            planes: exported
                .planes
                .iter()
                .map(|plane| BufferPlane {
                    offset: plane.offset as u32,
                    stride: plane.stride as u32,
                })
                .collect(),
        };
        let mut fds: Vec<OwnedFd> = exported
            .planes
            .iter()
            .map(|_| exported.fd.try_clone().expect("a plane descriptor"))
            .collect();
        fds.push(sync);
        // The hub waits on the fence before importing; a fence that never
        // signals is what the wire's mandatory sync fd exists to expose.
        wait_readable(
            fds.last().expect("the sync fd").as_raw_fd(),
            std::time::Duration::from_secs(5),
        )
        .expect("the frame's read fence signals");

        let imported = import_window_frame(&context, &frame, &fds).expect("import the frame");
        let store: Arc<CompositorFrameStore> = Arc::new(CompositorFrameStore::new());
        store.insert(Arc::new(imported));

        let mut factory = PixelforgeFactory::new(context.clone(), Arc::clone(&store), 1)
            .with_bitrate_ceiling_kbps(4_000);
        let profile = ClientProfile {
            width: frame.width,
            height: frame.height,
            initial_bitrate_kbps: 800,
            ..profile()
        };
        let mut encoder = factory.create(&profile, WINDOW).expect("one encoder");
        encoder.request_keyframe().expect("the encoder takes it");

        let event = CapturedFrame {
            window: WINDOW,
            seq: frame.seq,
            width: frame.width,
            height: frame.height,
            sent_us: 1_000,
            bytes: Vec::new(),
        };
        let encoded = encoder.encode(&event).expect("encode the imported frame");
        assert_eq!(encoded.len(), 1, "one packet per frame");
        assert!(encoded[0].keyframe, "the requested keyframe came back");
        let bytes: usize = encoded[0].data.iter().map(Vec::len).sum();
        println!(
            "encoded one imported {}x{} frame: {bytes} bytes in {} payload(s)",
            frame.width,
            frame.height,
            encoded[0].data.len()
        );

        // The rate change reaches this encoder, and the stream's own peak is
        // the cap: a rate above it never reaches the codec.
        encoder.set_bitrate_kbps(400).expect("lower than the peak");
        assert!(
            matches!(
                encoder.set_bitrate_kbps(5_000),
                Err(EncodeError::Refused { .. })
            ),
            "the stream was made for 800 kbit/s of headroom; 5 Mbit/s is outside it"
        );

        drop(encoder);
        assert_eq!(
            factory.active_encoders(),
            0,
            "dropping the encoder gives its slot back"
        );
    }

    /// `struct dma_buf_export_sync_file` from `linux/dma-buf.h`, as Task 6's
    /// hardware test declares it.
    #[repr(C)]
    struct DmaBufExportSyncFile {
        flags: u32,
        fd: i32,
    }

    const DMA_BUF_SYNC_READ: u32 = 1 << 0;
    /// `_IOWR('b', 2, struct dma_buf_export_sync_file)`, 8 bytes.
    const DMA_BUF_IOCTL_EXPORT_SYNC_FILE: libc::c_ulong = 0xC008_6202;

    /// Export one read fence from a DMA-BUF, as nescope does before sending a
    /// frame.
    fn export_read_fence(fd: std::os::fd::RawFd) -> std::io::Result<OwnedFd> {
        let mut request = DmaBufExportSyncFile {
            flags: DMA_BUF_SYNC_READ,
            fd: -1,
        };
        // SAFETY: `request` is a live struct of the kernel's layout and `fd` is
        // an open DMA-BUF descriptor; on success the kernel installed a new
        // descriptor and wrote its number into `request.fd`.
        let result = unsafe { libc::ioctl(fd, DMA_BUF_IOCTL_EXPORT_SYNC_FILE as _, &mut request) };
        if result < 0 {
            return Err(std::io::Error::last_os_error());
        }
        if request.fd < 0 {
            return Err(std::io::Error::other(
                "export reported success without a fd",
            ));
        }
        // SAFETY: the kernel created this descriptor for this call and nothing
        // else in the process owns it yet.
        Ok(unsafe { OwnedFd::from_raw_fd(request.fd) })
    }

    /// Poll `fd` until it is readable, or the timeout expires.
    fn wait_readable(fd: std::os::fd::RawFd, timeout: std::time::Duration) -> std::io::Result<()> {
        let mut poll = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid `pollfd` for the duration of the call.
        let result = unsafe { libc::poll(&mut poll, 1, timeout.as_millis() as libc::c_int) };
        match result {
            0 => Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "the sync fd did not signal",
            )),
            n if n > 0 => Ok(()),
            _ => Err(std::io::Error::last_os_error()),
        }
    }
}
