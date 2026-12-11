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
//! # Bitrate
//!
//! A pixelforge stream is made for a peak and its rate control can only be
//! lowered from there, so the pool makes each stream for the host's ceiling
//! (`with_bitrate_ceiling_kbps`) and starts it at the negotiated rate. A
//! profile that negotiated above the ceiling is refused at create; a later
//! request above the peak is clamped to it, because the session layer treats a
//! bitrate error as a dead session.
//!
//! # Threads
//!
//! `FrameEncoder::encode` is synchronous, so the encode waits for the GPU
//! inside the call rather than deferring it. The host loop is therefore blocked
//! for one encode's duration per frame; that is the trait's shape, and the
//! alternative — holding a future across host events — would keep the imported
//! image and its pipeline slot alive on behalf of a session that may be gone.
//! The cost is measured: an encode that outlasts one frame at the profile's
//! rate is counted and logged (see `PixelforgeFactory::slow_encodes`).

// Nothing in the binary constructs this pool yet: Task 8 wires the host's frame
// path and creates the factory. Each item with no caller until then is marked
// where it is defined, so an item that becomes dead for another reason is still
// reported.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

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
#[allow(dead_code)] // Task 8: produced by the pool the host constructs.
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
#[allow(dead_code)] // Task 8: the GPU boundary of the pool it constructs.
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
#[allow(dead_code)] // Task 8: made by `PixelforgeFactory::new`.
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
#[allow(dead_code)] // Task 8: reached from the pool it constructs.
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
#[allow(dead_code)] // Task 8: reached from the pool it constructs.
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
#[allow(dead_code)] // Task 8: reached from the pool it constructs.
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
#[allow(dead_code)] // Task 8: the pool's budget is taken when it creates encoders.
struct BudgetSlot {
    active: Arc<AtomicUsize>,
}

#[allow(dead_code)] // Task 8: the pool's budget is taken when it creates encoders.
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
#[allow(dead_code)] // Task 8: `new` is its call site.
pub struct PixelforgeFactory<
    F: StoredFrame = ImportedWindow,
    B: EncodeBackend<F> = PixelforgeBackend,
> {
    store: Arc<CompositorFrameStore<F>>,
    max_encoders: usize,
    active: Arc<AtomicUsize>,
    /// The highest bitrate any encoder of this factory may be told to use.
    bitrate_ceiling_kbps: Option<u32>,
    /// Encodes that outlasted one frame, shared by every encoder this factory
    /// made. The host loop is blocked for each of them, so the count is the
    /// one number that says whether the synchronous encode is costing frames.
    slow_encodes: Arc<AtomicU64>,
    /// Whether the device can encode the profile at all.
    support: Box<dyn Fn(&ClientProfile) -> Result<(), EncodeError>>,
    /// Makes one backend for a profile, a picture and the stream's peak.
    make: Box<dyn Fn(&ClientProfile, &FramePicture, u32) -> Result<B, EncodeError>>,
}

#[allow(dead_code)] // Task 8: constructs the pool and sets its ceiling.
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
            slow_encodes: Arc::new(AtomicU64::new(0)),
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

    /// How many encodes outlasted one frame's budget, across every encoder
    /// this factory made.
    ///
    /// One is a slow frame, and a rate of them is a host that cannot keep up:
    /// each one blocked the host loop, so the media behind it waited too.
    pub fn slow_encodes(&self) -> u64 {
        self.slow_encodes.load(Ordering::Acquire)
    }

    /// The picture this window's encoder will be made for.
    ///
    /// Once the window has a frame, the profile must name that picture: a
    /// profile of another size would be encoded at a size its client did not
    /// negotiate, and a profile of another format would read the pixels wrong.
    /// Before the first frame arrives the negotiated picture stands in, which
    /// is a guess about the compositor's buffer — it is logged, and the first
    /// frame is checked against it.
    fn picture_for(
        &self,
        window: WindowId,
        profile: &ClientProfile,
    ) -> Result<FramePicture, EncodeError> {
        let Some(picture) = self.store.picture(window) else {
            // No frame has been imported yet, so the compositor's buffer size
            // is unknown: the encoder is made for the negotiated picture and the
            // first frame is checked against it. A buffer of another size (a
            // HiDPI window whose catalog entry carries the logical size) fails
            // that check once, and the remade encoder is refused; Task 8
            // publishes catalog geometry from the imported buffer and retires
            // the session for a re-subscribe on a size change.
            let guessed = FramePicture {
                width: profile.width,
                height: profile.height,
                format: vk::Format::B8G8R8A8_UNORM,
            };
            tracing::info!(
                window,
                picture = %guessed,
                "no imported frame for this window yet; making the encoder for the negotiated picture"
            );
            return Ok(guessed);
        };
        if picture.width != profile.width || picture.height != profile.height {
            return Err(EncodeError::Refused {
                reason: format!(
                    "profile asks for {}x{} but the imported picture is {picture}",
                    profile.width, profile.height
                ),
            });
        }
        rgb_format(picture.format)?;
        Ok(picture)
    }

    /// The peak bitrate an encoder for `profile` is made with, in kbit/s.
    ///
    /// Exactly the configured ceiling when one is set: a stream is never made
    /// larger than the box it runs on was sized for. `create` refuses a profile
    /// whose negotiated rate is above the ceiling, so the peak is never below
    /// the rate the stream starts at, and the pool never silently gives the
    /// client more than the host's ceiling.
    fn peak_kbps(&self, profile: &ClientProfile) -> u32 {
        self.bitrate_ceiling_kbps
            .unwrap_or(profile.initial_bitrate_kbps)
    }
}

#[allow(dead_code)] // Task 8: constructs the process's one pool.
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

impl<F: StoredFrame + Send + Sync + 'static, B: EncodeBackend<F> + Send + 'static> EncoderFactory
    for PixelforgeFactory<F, B>
{
    /// A pixelforge encoder reads the frame store by `(window, seq)`, which is
    /// exactly what the worker dispatch holds for it, so it can run on a
    /// worker.
    fn wants_worker(&self, _window: WindowId) -> bool {
        true
    }

    fn create(
        &mut self,
        profile: &ClientProfile,
        window: WindowId,
    ) -> Result<Box<dyn FrameEncoder>, EncodeError> {
        profile_refusal(profile)?;
        // The ceiling is the stream's peak, so a profile that starts above it
        // cannot be given the rate it negotiated. Refused before a budget slot
        // is taken and before any GPU session exists.
        if let Some(ceiling_kbps) = self.bitrate_ceiling_kbps
            && profile.initial_bitrate_kbps > ceiling_kbps
        {
            return Err(EncodeError::Refused {
                reason: format!(
                    "profile asks for {} kbit/s but this host's ceiling is {ceiling_kbps} kbit/s",
                    profile.initial_bitrate_kbps
                ),
            });
        }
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
            clamped: false,
            slow_encodes: Arc::clone(&self.slow_encodes),
            encode_budget: frame_budget(profile.fps),
            _budget: budget,
        }))
    }
}

/// One session's pixelforge encoder.
#[allow(dead_code)] // Task 8: made by the pool it constructs.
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
    /// Whether a bitrate request above the peak has already been reported.
    ///
    /// One warning per encoder: a controller that keeps asking for more would
    /// otherwise fill the log at the rate it samples.
    clamped: bool,
    /// Encodes that outlasted one frame, shared with the factory.
    slow_encodes: Arc<AtomicU64>,
    /// How long one encode may take before it is reported and counted.
    encode_budget: std::time::Duration,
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

impl<F: StoredFrame + Send + Sync, B: EncodeBackend<F> + Send> FrameEncoder
    for PixelforgeEncoder<F, B>
{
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
        // The window's picture is not the one this session negotiated: it was
        // resized, or the compositor committed the other RGB layout. Encoding
        // it would make the client scale or crop a picture it was told was
        // another size, or read the bytes as the wrong colours. 2B1 has no
        // renegotiation — the session layer remakes a failed encoder once, and
        // the remake refuses a profile that no longer matches the picture the
        // store holds.
        let buffer = FramePicture {
            width: image.width(),
            height: image.height(),
            format: image.format(),
        };
        if buffer != self.picture {
            return Err(EncodeError::Failed {
                reason: format!(
                    "the window's buffer is {buffer} but this encoder was made for {}",
                    self.picture
                ),
            });
        }
        let started = std::time::Instant::now();
        let encoded = self.backend.encode(image.as_ref())?;
        self.report_if_slow(started.elapsed(), frame.seq);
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
        // The stream header states a level for its peak, and pixelforge can only
        // lower the rate from there. A request above it is clamped rather than
        // refused: `HostSession::on_bitrate` turns any error into a session
        // death, and a controller asking for a little more must not cost the
        // client its picture.
        let kbps = if kbps > self.peak_kbps {
            if !self.clamped {
                self.clamped = true;
                tracing::warn!(
                    window = self.window,
                    requested_kbps = kbps,
                    peak_kbps = self.peak_kbps,
                    "a bitrate request above this stream's peak is clamped to it"
                );
            }
            self.peak_kbps
        } else {
            kbps
        };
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

/// How long one encode may take before it is reported, from the profile's rate.
///
/// One frame at `fps`, and never under a millisecond: an encode that takes
/// longer than a frame has already delayed the next one, and a floor keeps a
/// very high frame rate from turning ordinary jitter into a warning.
#[allow(dead_code)] // Task 8: reached from the pool it constructs.
fn frame_budget(fps: u16) -> std::time::Duration {
    let frame_nanos = 1_000_000_000 / u64::from(fps.max(1));
    std::time::Duration::from_nanos(frame_nanos).max(std::time::Duration::from_millis(1))
}

#[allow(dead_code)] // Task 8: reached from the pool it constructs.
impl<F: StoredFrame, B: EncodeBackend<F>> PixelforgeEncoder<F, B> {
    /// Count and report one encode that outlasted a frame.
    ///
    /// 2B1 keeps the synchronous encode — the alternative is holding a future,
    /// and the imported image, across host events — so the cost is measured
    /// instead of hidden: every over-budget encode increments the factory's
    /// counter and says so, because each one held the host loop and every media
    /// datagram behind it.
    fn report_if_slow(&self, elapsed: std::time::Duration, seq: u32) {
        if elapsed <= self.encode_budget {
            return;
        }
        self.slow_encodes.fetch_add(1, Ordering::AcqRel);
        tracing::warn!(
            window = self.window,
            seq,
            elapsed_us = elapsed.as_micros().min(u128::from(u64::MAX)) as u64,
            budget_us = self.encode_budget.as_micros() as u64,
            "one compositor encode outlasted a frame and held the host loop"
        );
    }
}

/// Cut one packet into payloads that fit one media datagram.
///
/// Exactly as Plan 2A's capture loop does: `packetise` sends one datagram per
/// element and never fragments, so the only place a frame is cut is here.
#[allow(dead_code)] // Task 8: reached from the pool it constructs.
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
        during_encode: Mutex<Option<Box<dyn Fn() + Send>>>,
        /// Whether the frame was alive when the encode read it.
        tag_read: Mutex<Option<u8>>,
        next_id: AtomicUsize,
        /// Makes the next encoder construction fail, for the budget test.
        factory_fails: AtomicBool,
        /// How long one encode takes, in milliseconds.
        encode_delay_ms: AtomicUsize,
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

        fn factory_fails(&self, fails: bool) {
            self.factory_fails.store(fails, Ordering::SeqCst);
        }

        fn encode_delay_ms(&self, millis: usize) {
            self.encode_delay_ms.store(millis, Ordering::SeqCst);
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
            let delay = self.script.encode_delay_ms.load(Ordering::SeqCst);
            if delay > 0 {
                std::thread::sleep(std::time::Duration::from_millis(delay as u64));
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
        pool_with_ceiling(max_encoders, None)
    }

    /// A pool, optionally with the host's bitrate ceiling.
    fn pool_with_ceiling(max_encoders: usize, ceiling_kbps: Option<u32>) -> Pool {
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
                if maker.factory_fails.load(Ordering::SeqCst) {
                    return Err(EncodeError::Failed {
                        reason: "the test's encoder construction fails".to_owned(),
                    });
                }
                let id = maker.next_id.fetch_add(1, Ordering::SeqCst);
                Ok(FakeBackend {
                    id,
                    script: Arc::clone(&maker),
                })
            },
        );
        let factory = match ceiling_kbps {
            Some(kbps) => factory.with_bitrate_ceiling_kbps(kbps),
            None => factory,
        };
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

    /// Releasing the store entry during an encode does not free the image that
    /// encode is reading, and the encode read the frame the event named.
    #[test]
    fn a_released_frame_cannot_free_the_held_image() {
        let mut pool = pool(4);
        let alive = insert(&pool, TestImage::new(WINDOW, 1, 7));
        let mut encoder = pool
            .factory
            .create(&profile(), WINDOW)
            .expect("one encoder");

        // While the encode runs, the host releases the store's entry for the
        // frame being encoded.
        let observed = Arc::new(AtomicBool::new(false));
        let observed_in_hook = Arc::clone(&observed);
        let image_alive = Arc::clone(&alive);
        let store = Arc::clone(&pool.store);
        *pool.script.during_encode.lock().expect("unpoisoned") = Some(Box::new(move || {
            let released = store.release(WINDOW, 1).expect("the store holds the frame");
            // The store's handle is gone once this is dropped; if the encode
            // did not hold its own, the release would have destroyed the image.
            drop(released);
            observed_in_hook.store(image_alive.load(Ordering::SeqCst), Ordering::SeqCst);
        }));

        let encoded = encoder
            .encode(&captured(WINDOW, 1))
            .expect("the held frame");

        assert_eq!(encoded.len(), 1, "the encode produced its packet");
        assert_eq!(
            *pool.script.tag_read.lock().expect("unpoisoned"),
            Some(7),
            "the encode read the frame the event named"
        );
        assert!(
            observed.load(Ordering::SeqCst),
            "the image is alive after the store released it, while the encode reads it"
        );
        assert!(
            pool.store.get_matching(WINDOW, 1).is_none(),
            "the frame's entry was released"
        );
        assert!(
            !alive.load(Ordering::SeqCst),
            "with the encode done, the released frame's last handle is gone"
        );
        assert_eq!(
            encoder
                .encode(&captured(WINDOW, 1))
                .expect("a released frame is not an error"),
            Vec::<EncodedFrame>::new(),
            "an event whose frame was released produces no packets"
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

    /// A rate above this stream's peak is clamped to the peak, not refused:
    /// `HostSession::on_bitrate` turns any error into a session death, and a
    /// controller asking for a little more than the stream can carry must not
    /// cost the client its picture. Zero still names no rate.
    #[test]
    fn a_bitrate_above_the_peak_is_clamped_to_it() {
        // No configured ceiling: the peak is the negotiated rate.
        let mut pool = pool(4);
        let mut encoder = pool
            .factory
            .create(&profile(), WINDOW)
            .expect("one encoder");
        encoder
            .set_bitrate_kbps(20_000)
            .expect("an over-peak rate is clamped, not an error");
        assert_eq!(
            pool.script.bitrates(),
            vec![(0, 8_000)],
            "the backend was told the stream's 8000 kbit/s peak, not the 20000 asked for"
        );
        encoder
            .set_bitrate_kbps(4_500)
            .expect("a lower rate passes");
        assert_eq!(
            pool.script.bitrates(),
            vec![(0, 8_000), (0, 4_500)],
            "a rate below the peak reaches the backend unchanged"
        );
        // A second clamp is still a success, and still the peak.
        encoder
            .set_bitrate_kbps(9_000)
            .expect("still clamped, still not an error");
        assert_eq!(
            pool.script.bitrates().last().copied(),
            Some((0, 8_000)),
            "later clamps also ask for the peak"
        );
        assert!(
            matches!(
                encoder.set_bitrate_kbps(0),
                Err(EncodeError::Refused { .. })
            ),
            "0 kbit/s names no rate"
        );

        // With a configured ceiling, the clamp is the ceiling even when the
        // negotiated rate is far below it.
        let mut bounded = pool_with_ceiling(4, Some(4_000));
        let mut small = profile();
        small.initial_bitrate_kbps = 800;
        let mut encoder = bounded
            .factory
            .create(&small, WINDOW)
            .expect("800 is under the 4000 ceiling");
        encoder
            .set_bitrate_kbps(5_000)
            .expect("clamped to the host's ceiling");
        assert_eq!(
            bounded.script.bitrates(),
            vec![(0, 4_000)],
            "a 4000 kbit/s ceiling clamps 5000 to 4000, not to the request"
        );
    }

    /// The configured ceiling is the stream peak, and a profile that asks for
    /// more than the box was sized for is refused at create — before it takes a
    /// budget slot.
    #[test]
    fn a_profile_above_the_ceiling_is_refused() {
        let mut pool = pool_with_ceiling(4, Some(4_000));
        assert_eq!(
            profile().initial_bitrate_kbps,
            8_000,
            "the profile asks for 8000"
        );

        match pool.factory.create(&profile(), WINDOW) {
            Err(EncodeError::Refused { reason }) => assert!(
                reason.contains("8000") && reason.contains("4000"),
                "the refusal names the request and the ceiling: {reason}"
            ),
            Err(other) => panic!("an over-ceiling profile is refused, not failed: {other:?}"),
            Ok(_) => panic!(
                "an 8000 kbit/s profile must not build an 8000 kbit/s stream on a 4000 ceiling"
            ),
        }
        assert_eq!(
            pool.factory.active_encoders(),
            0,
            "a refused profile takes no budget slot"
        );

        // At the ceiling is fine: the stream is made for exactly the ceiling.
        let mut at_ceiling = profile();
        at_ceiling.initial_bitrate_kbps = 4_000;
        let _encoder = pool
            .factory
            .create(&at_ceiling, WINDOW)
            .expect("a profile at the ceiling is encodable");
        assert_eq!(pool.factory.active_encoders(), 1);
    }

    /// An encoder that could not be constructed gives its slot back: the
    /// factory takes the slot before the GPU session exists, and a failed
    /// session must not leak it.
    #[test]
    fn a_failed_encoder_construction_frees_its_budget_slot() {
        let mut pool = pool(1);
        pool.script.factory_fails(true);

        assert!(
            pool.factory.create(&profile(), WINDOW).is_err(),
            "the test's construction fails"
        );
        assert_eq!(
            pool.factory.active_encoders(),
            0,
            "a failed construction leaves no slot taken"
        );

        pool.script.factory_fails(false);
        let _encoder = pool
            .factory
            .create(&profile(), WINDOW)
            .expect("the same budget still has its one slot");
        assert_eq!(pool.factory.active_encoders(), 1);
    }

    /// One encode that outlasts a frame is counted and reported: the host loop
    /// blocks for it in 2B1, so the cost has to be visible.
    #[test]
    fn a_slow_encode_is_counted() {
        let mut pool = pool(4);
        insert(&pool, TestImage::new(WINDOW, 1, 1));
        // 240 fps leaves a 4.1 ms frame budget; the fake encode takes 12 ms.
        let mut fast_profile = profile();
        fast_profile.fps = 240;
        let mut encoder = pool
            .factory
            .create(&fast_profile, WINDOW)
            .expect("one encoder");

        assert_eq!(pool.factory.slow_encodes(), 0);
        encoder
            .encode(&captured(WINDOW, 1))
            .expect("a quick encode");
        assert_eq!(
            pool.factory.slow_encodes(),
            0,
            "an encode inside a frame is not counted"
        );

        pool.script.encode_delay_ms(12);
        encoder.encode(&captured(WINDOW, 1)).expect("a slow encode");
        assert_eq!(
            pool.factory.slow_encodes(),
            1,
            "the over-budget encode was counted"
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

        // The rate change reaches this encoder, and the stream continues at the
        // new rate: lowered to 400, then raised back to 2000, under the 4000
        // peak the stream was made for.
        encoder.set_bitrate_kbps(400).expect("lower than the peak");
        encoder
            .set_bitrate_kbps(2_000)
            .expect("raising to 2000, under the 4000 peak");
        let raised = encoder
            .encode(&event)
            .expect("encode after the rate change");
        assert_eq!(raised.len(), 1, "the stream continues after a rate change");
        println!(
            "one packet after 400 -> 2000 kbit/s: {} bytes",
            raised[0].data.iter().map(Vec::len).sum::<usize>()
        );

        // Above the stream's peak is clamped, not an error: the session layer
        // would turn an error into a session death.
        encoder
            .set_bitrate_kbps(5_000)
            .expect("an over-peak rate is clamped to the 4000 peak");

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
