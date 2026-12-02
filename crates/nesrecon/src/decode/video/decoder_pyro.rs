//! PyroWave, decoded on the renderer's device by nespyro.
//!
//! A PyroWave frame is not an access unit in the sense the other decoders
//! take: it is a set of packets that each decode on their own, some of which
//! may be missing. The host collects them and hands them over as one unit in
//! the layout `nesmedia::pyro_unit::encode` writes, so this decoder rides the same channel
//! and the same thread as the others.
//!
//! The planes never leave the GPU. Each decoded frame is three images on the
//! renderer's own device, valid once the frame's timeline point is reached,
//! which the renderer waits for in the submission that samples them.

use std::sync::{Arc, Mutex};

use anyhow::{Context as _, Result, anyhow};
use nespyro::bitstream::{Header, Push};
use tokio::sync::mpsc;

use super::{DecodedFrame, FrameSink, SharedVulkanDevice, VideoDecoderImpl};

/// A PyroWave frame as the renderer samples it: three planes on its device.
pub struct PyroPicture {
    /// Holding it keeps nespyro's output slot reserved; dropping it hands the
    /// planes back for the next decode. The renderer drops it once the GPU has
    /// finished sampling it.
    pub frame: nespyro::DecodedFrame,
    /// The decoder that owns the planes, kept alive for as long as they are.
    ///
    /// Dropping a decoder destroys its output images whoever still holds a
    /// frame of them, and both a codec switch and a resolution change drop
    /// one -- while the renderer is still showing its last picture. Declared
    /// after `frame`, so the slot is released before the decoder can go.
    _decoder: Arc<Mutex<nespyro::Decoder>>,
}

pub struct PyroDecoder {
    frame_tx: FrameSink,
    ctx: nespyro::Context,
    /// The family the renderer samples on, so the planes are shared with it.
    consumer_family: u32,
    /// Shared with every picture it decoded; see `PyroPicture::_decoder`.
    decoder: Option<Arc<Mutex<nespyro::Decoder>>>,
    /// Frames that found every output slot held, since the last report.
    busy: u64,
}

impl PyroDecoder {
    pub fn new(frame_tx: FrameSink, shared: SharedVulkanDevice) -> Result<Self> {
        let (family, index) = shared
            .pyro_queue
            .ok_or_else(|| anyhow!("the renderer's device was not created for PyroWave"))?;
        let ctx = nespyro::Context::from_existing(
            shared.instance.clone(),
            shared.physical_device,
            shared.device.clone(),
            nespyro::DeviceQueue::new(family, index),
            // Shared with the render thread when the queue is too; see
            // `VkCtx::queue_lock`.
            shared.queue_lock.clone(),
            nespyro::Roles::DECODE,
        )
        .context("nespyro context")?;
        tracing::info!("PyroWave decodes on queue family {family}, queue {index}");
        Ok(Self {
            frame_tx,
            ctx,
            consumer_family: shared.graphics_family,
            decoder: None,
            busy: 0,
        })
    }

    /// A decoder for the stream a sequence header describes.
    ///
    /// Sixteen-bit planes always: PyroWave decodes in floating point and the
    /// stream carries no depth, so the planes are the consumer's choice, and
    /// eight bits would band an HDR stream for a saving nobody would notice.
    fn build(&mut self, info: nespyro::bitstream::StreamInfo) -> Result<()> {
        tracing::info!(
            "PyroWave stream {}x{} {:?}",
            info.width,
            info.height,
            info.chroma
        );
        // The old one first: its planes may still be held by the renderer, and
        // dropping it waits for its own work, not for theirs.
        self.decoder = None;
        let config = nespyro::DecodeConfig::new(
            info.width,
            info.height,
            info.chroma,
            nespyro::Depth::Sixteen,
        )
        .with_consumer_queue_family(self.consumer_family);
        self.decoder = Some(Arc::new(Mutex::new(
            nespyro::Decoder::new(self.ctx.clone(), config).context("nespyro decoder")?,
        )));
        Ok(())
    }

    /// The stream a packet's leading header describes, if it starts with one.
    fn stream_of(packet: &[u8]) -> Option<nespyro::bitstream::StreamInfo> {
        match Header::parse(packet).ok()? {
            Header::Sequence(seq) => Some(nespyro::bitstream::StreamInfo {
                width: seq.width,
                height: seq.height,
                chroma: seq.chroma,
            }),
            Header::Block(_) => None,
        }
    }

    fn push(&mut self, packet: &[u8]) -> Result<()> {
        if self.decoder.is_none() {
            // Nothing to build against until a sequence header says what the
            // stream is; blocks before it have nowhere to go.
            let Some(info) = Self::stream_of(packet) else {
                return Ok(());
            };
            self.build(info)?;
        }
        let pushed = lock(self.decoder.as_ref().expect("built above")).push_packet(packet);
        match pushed {
            Ok(Push::Accepted | Push::Stale) => Ok(()),
            Ok(Push::Reconfigure(info)) => {
                self.build(info)?;
                lock(self.decoder.as_ref().expect("built above"))
                    .push_packet(packet)
                    .map(|_| ())
                    .map_err(|e| anyhow!("{e}"))
            }
            // A corrupt packet costs its own blocks and nothing else.
            Err(e) => {
                tracing::trace!("PyroWave packet refused: {e}");
                Ok(())
            }
        }
    }
}

impl VideoDecoderImpl for PyroDecoder {
    fn decode(&mut self, data: &[u8], _idr_tx: &mpsc::Sender<()>) -> Result<()> {
        let Some((packets, critical_complete)) = nesmedia::pyro_unit::decode(data) else {
            self.frame_tx.note_discarded();
            return Err(anyhow!("malformed PyroWave unit ({} bytes)", data.len()));
        };
        for packet in packets {
            self.push(packet)?;
        }
        let Some(shared) = self.decoder.clone() else {
            self.frame_tx.note_discarded();
            return Ok(());
        };
        let decoded = {
            let mut decoder = lock(&shared);
            // The coarse bands' completeness is the sender's word, not the
            // block count's: an empty block is never sent and looks exactly
            // like a lost one.
            if !decoder
                .readiness()
                .is_complete_enough_with(critical_complete)
            {
                self.frame_tx.note_discarded();
                return Ok(());
            }
            decoder.decode_after(&[])
        };
        match decoded {
            Ok(frame) => {
                self.frame_tx.send(DecodedFrame::PyroWave(PyroPicture {
                    frame,
                    _decoder: shared,
                }));
            }
            // Every output slot is held by the renderer, which keeps one in the
            // hand-off, one on screen and one waiting to retire. The next
            // frame finds one free; this one is let go.
            Err(nespyro::Error::Busy) => {
                self.busy += 1;
                self.frame_tx.note_discarded();
                if self.busy.is_power_of_two() {
                    tracing::debug!(
                        "{} PyroWave frame(s) found every output slot in use",
                        self.busy
                    );
                }
            }
            Err(e) => {
                self.frame_tx.note_discarded();
                return Err(anyhow!("PyroWave decode: {e}"));
            }
        }
        Ok(())
    }

    /// Nothing is held: every unit is decoded or let go as it arrives.
    fn flush(&mut self) -> Result<()> {
        Ok(())
    }

    fn drain_one(&mut self) -> Result<bool> {
        Ok(false)
    }
}

/// The decoder, whatever an earlier panic left it as: a poisoned lock says a
/// thread died holding it, not that the decoder is unusable.
fn lock(decoder: &Mutex<nespyro::Decoder>) -> std::sync::MutexGuard<'_, nespyro::Decoder> {
    decoder.lock().unwrap_or_else(|p| p.into_inner())
}
