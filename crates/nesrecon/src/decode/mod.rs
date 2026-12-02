use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::time::Instant;
use tokio::sync::mpsc;

use anyhow::Result;

pub mod video;
use video::{Delivery, FrameCounts, FrameSource, SharedVulkanDevice, VideoCodec, VideoDecoder};

pub struct VideoDecodeHandle {
    stop_signal: Arc<AtomicBool>,
    join_handle: Option<std::thread::JoinHandle<()>>,
    pub frame_rx: FrameSource,
    pub decode_ns: Arc<AtomicU64>,
    /// The codec the decode thread last built a decoder for, or `u8::MAX` when
    /// it has not built one yet.
    ///
    /// Shared as an atomic rather than returned once, because the remote side
    /// can switch codec mid-stream and the deblock grid has to follow it.
    pub active_codec: Arc<AtomicU8>,
    /// Access units the decode thread has finished decoding.
    ///
    /// With [`FrameCounts`], this is what makes the decode pipeline's state
    /// observable from outside it. A caller feeding units one at a time cannot
    /// otherwise tell the difference between "the decoder is still holding
    /// this one" and "it produced a frame and something dropped it", and the
    /// two need opposite responses.
    pub units_consumed: Arc<AtomicU64>,
    /// Frames published to, and dropped by, the newest-wins hand-off.
    pub frame_counts: Arc<FrameCounts>,
    /// Set once the decoder has released the pictures it was holding.
    ///
    /// False until the input channel closes and the tail has been let out one
    /// picture at a time. A caller that stops the thread before this is set
    /// gets the `flush` at the bottom of the loop instead, which publishes
    /// every held picture at once into a hand-off that holds one — so all but
    /// the last are overwritten and the run is short by however deep the
    /// decoder's reordering ran. Nothing else observable distinguishes "the
    /// last unit is decoded" from "the decoder has given back everything it
    /// had", and the two are separated by exactly the frames that go missing.
    pub drain_complete: Arc<AtomicBool>,
    /// Set when a decoder could not be built, so [`crate::decodes`] now says
    /// less than it did. The caller tells the host again and clears this.
    ///
    /// Without that, the host keeps sending a codec this client has just
    /// failed to build a decoder for, and every unit of it fails the same
    /// way.
    pub capabilities_changed: Arc<AtomicBool>,
}

/// `active_codec` encoding. `u8::MAX` means "nothing decoded yet".
pub fn codec_from_u8(v: u8) -> Option<VideoCodec> {
    match v {
        0 => Some(VideoCodec::H264),
        1 => Some(VideoCodec::H265),
        2 => Some(VideoCodec::AV1),
        3 => Some(VideoCodec::PyroWave),
        _ => None,
    }
}

fn codec_to_u8(c: VideoCodec) -> u8 {
    match c {
        VideoCodec::H264 => 0,
        VideoCodec::H265 => 1,
        VideoCodec::AV1 => 2,
        VideoCodec::PyroWave => 3,
    }
}
impl VideoDecodeHandle {
    pub fn stop(&self) {
        self.stop_signal.store(true, Ordering::SeqCst);
    }
}
impl Drop for VideoDecodeHandle {
    fn drop(&mut self) {
        // Stop and *wait* for the decode thread to finish before returning. The
        // Vulkan decoder shares the renderer's device and frees GPU resources on
        // exit; that must complete before the renderer destroys the device.
        self.stop_signal.store(true, Ordering::SeqCst);
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

/// Spawn a background thread that decodes incoming video.
/// Supports dynamic codec switching when the remote side changes codec.
pub fn spawn_video_decode(
    mut encoded_video_rx: mpsc::Receiver<(Vec<u8>, VideoCodec)>,
    idr_tx: mpsc::Sender<()>,
    shared_device: Option<SharedVulkanDevice>,
    delivery: Delivery,
) -> Result<VideoDecodeHandle> {
    let stop_signal = Arc::new(AtomicBool::new(false));
    let stop = stop_signal.clone();
    let (frame_tx, frame_rx) = video::frame_channel(delivery);
    let decode_ns = Arc::new(AtomicU64::new(0));
    let decode_ns_clone = decode_ns.clone();
    let active_codec = Arc::new(AtomicU8::new(u8::MAX));
    let active_codec_slot = active_codec.clone();
    let frame_counts = frame_rx.counts();
    let frame_counts_slot = frame_counts.clone();
    let units_consumed = Arc::new(AtomicU64::new(0));
    let units_consumed_slot = units_consumed.clone();
    let drain_complete = Arc::new(AtomicBool::new(false));
    let drain_complete_slot = drain_complete.clone();
    let capabilities_changed = Arc::new(AtomicBool::new(false));
    let capabilities_changed_slot = capabilities_changed.clone();

    // A plain OS thread (not a detached tokio task) so shutdown can join it and
    // guarantee GPU resources are freed before the shared device is destroyed.
    // It polls with a short idle sleep so it stays responsive to `stop`.
    let join_handle = std::thread::Builder::new()
        .name("video-decode".into())
        .spawn(move || {
            let mut current_codec: Option<VideoCodec> = None;
            let mut decoder: Option<VideoDecoder> = None;
            let mut input_ended = false;
            let mut draining_done = false;
            // Reported periodically rather than per unit: the interesting thing
            // is the steady state, and a per-unit line would bury it.
            let mut last_report = Instant::now();
            const REPORT_PERIOD: std::time::Duration = std::time::Duration::from_secs(5);

            // The decoder's own contribution to the frame supply, at the
            // granularity the fault has.
            //
            // The five-second line below reports totals, and totals said this
            // decoder was healthy — units in, frames out and a hold of zero,
            // all steady — while the client showed a 40 ms hole in the supply
            // once a second. A rate cannot see a stall shorter than its own
            // window. These three can: how long the thread waited for work,
            // the worst single `decode` call, and the worst gap between frames
            // reaching the hand-off. Between them they say whether a hole is
            // the decoder's doing or arrived already made.
            const PACE_PERIOD: std::time::Duration = std::time::Duration::from_secs(1);
            let mut last_pace = Instant::now();
            let mut worst_decode = std::time::Duration::ZERO;
            let mut worst_publish_gap = std::time::Duration::ZERO;
            let mut worst_input_wait = std::time::Duration::ZERO;
            let mut last_publish = Instant::now();
            let mut last_published_count = 0u64;
            let mut idle_since: Option<Instant> = None;

            while !stop.load(Ordering::Relaxed) {
                let (data, codec) = match encoded_video_rx.try_recv() {
                    Ok(msg) => msg,
                    Err(mpsc::error::TryRecvError::Empty) => {
                        idle_since.get_or_insert_with(Instant::now);
                        std::thread::sleep(std::time::Duration::from_millis(1));
                        continue;
                    }
                    // A disconnected input is NOT a reason to tear the decoder
                    // down, and treating it as one was a GPU fault.
                    //
                    // `drop(decoder)` frees the frame ring's Vulkan images, but
                    // `RenderState` still holds the last `DecodedFrame` and keeps
                    // sampling those images on every redraw — so the renderer
                    // reads freed memory and the context is lost ("this context
                    // is guilty of a hard recovery"). Reproduced on 2026-08-28
                    // the first time a file source ran to completion; the live
                    // path reaches the same state whenever a session's sender
                    // goes away.
                    //
                    // So: go idle instead, keep the decoder and its last frame
                    // alive, and exit only when `stop` is set — which `Drop`
                    // does, after the renderer is finished with the frame.
                    Err(mpsc::error::TryRecvError::Disconnected) => {
                        if !input_ended {
                            tracing::info!(
                                "encoded video input ended; draining the pictures the \
                                 decoder is still holding, then holding the last frame \
                                 and its resources until shutdown"
                            );
                            input_ended = true;
                        }

                        // Let the tail out one picture at a time, and only into
                        // an empty hand-off. A decoder holds pictures that
                        // reordering and its DPB have not released — this one
                        // held 31 at the end of a 600-frame corpus — and they
                        // are only reachable once the stream is ended. Handing
                        // them over with `flush` publishes them all at once
                        // into a slot that holds one, so all but the last are
                        // overwritten: the dump came out 31 frames short and
                        // `nescompare` refused it, correctly.
                        if !draining_done && !frame_tx.is_pending() {
                            match decoder {
                                Some(ref mut d) => {
                                    match d.drain_one() {
                                        // Not counted as a consumed unit: this
                                        // publishes a frame, and no access unit
                                        // was fed to produce it. `frame_counts`
                                        // is what moves, which is what the
                                        // drain test at the far end is
                                        // watching.
                                        Ok(true) => {}
                                        Ok(false) => {
                                            tracing::debug!("decoder drained");
                                            draining_done = true;
                                        }
                                        Err(e) => {
                                            tracing::warn!("drain: {e:?}");
                                            draining_done = true;
                                        }
                                    }
                                    if draining_done {
                                        drain_complete_slot.store(true, Ordering::SeqCst);
                                    }
                                    continue;
                                }
                                // No decoder was ever built, so there is no
                                // tail. Say so rather than leaving a caller
                                // waiting for a drain that will never run.
                                None => {
                                    draining_done = true;
                                    drain_complete_slot.store(true, Ordering::SeqCst);
                                }
                            }
                        }

                        std::thread::sleep(std::time::Duration::from_millis(5));
                        continue;
                    }
                };

                // Refused once, refused for good: the host has been told and
                // is on its way to another codec. What arrives until then
                // has nothing to decode it.
                if current_codec != Some(codec) && video::refused(codec) {
                    tracing::trace!("dropping a {codec:?} unit; no decoder can be built for it");
                    continue;
                }

                // Recreate decoder on codec change.
                if current_codec != Some(codec) {
                    tracing::info!("codec switching from {current_codec:?} to {codec:?}");
                    if let Some(ref mut d) = decoder {
                        let _ = d.flush();
                        // Whatever it still owes after the flush leaves with it.
                        // Recorded rather than left in the arithmetic: the
                        // counters below are per session and the decoder is
                        // not, so an undrained picture here would read as a
                        // frame the *next* decoder is holding, for the rest of
                        // the session. It read a constant 28 after one
                        // AV1-to-H.264 switch while the new decoder held none.
                        let consumed = units_consumed_slot.load(Ordering::Relaxed);
                        let accounted = frame_counts_slot.decoded()
                            + frame_counts_slot.discarded()
                            + frame_counts_slot.stranded();
                        let stranded = consumed.saturating_sub(accounted);
                        if stranded > 0 {
                            tracing::debug!(
                                "decoder torn down still holding {stranded} unit(s);                                  they will never become frames"
                            );
                            frame_tx.note_stranded(stranded);
                        }
                    }
                    match VideoDecoder::new(frame_tx.clone(), codec, shared_device.clone()) {
                        Ok(d) => {
                            decoder = Some(d);
                            current_codec = Some(codec);
                            active_codec_slot.store(codec_to_u8(codec), Ordering::Relaxed);
                        }
                        Err(e) => {
                            tracing::error!(
                                "failed to create decoder for {codec:?}: {e}; \
                                 no longer claiming it, so the host can pick another"
                            );
                            video::refuse(codec);
                            capabilities_changed_slot.store(true, Ordering::Relaxed);
                            current_codec = None;
                            decoder = None;
                            continue;
                        }
                    }
                }

                if let Some(ref mut d) = decoder {
                    if let Some(idle) = idle_since.take() {
                        worst_input_wait = worst_input_wait.max(idle.elapsed());
                    }
                    let t0 = Instant::now();
                    if let Err(e) = d.decode(&data, &idr_tx) {
                        tracing::warn!("Decode error: {:?}", e);
                    }
                    let spent = t0.elapsed();
                    worst_decode = worst_decode.max(spent);
                    decode_ns_clone.store(spent.as_nanos() as u64, Ordering::Relaxed);

                    let published_now = frame_counts_slot.decoded();
                    if published_now > last_published_count {
                        let now = Instant::now();
                        worst_publish_gap =
                            worst_publish_gap.max(now.duration_since(last_publish));
                        last_publish = now;
                        last_published_count = published_now;
                    }
                    if last_pace.elapsed() >= PACE_PERIOD {
                        last_pace = Instant::now();
                        tracing::trace!(
                            "decode pace: worst wait for input {:.1} ms, worst decode \
                             {:.1} ms, worst gap between published frames {:.1} ms",
                            worst_input_wait.as_secs_f64() * 1000.0,
                            worst_decode.as_secs_f64() * 1000.0,
                            worst_publish_gap.as_secs_f64() * 1000.0,
                        );
                        worst_input_wait = std::time::Duration::ZERO;
                        worst_decode = std::time::Duration::ZERO;
                        worst_publish_gap = std::time::Duration::ZERO;
                    }
                    // After `decode` returns the unit is spent: whatever frames
                    // it was going to produce have been published. Counted here
                    // and not at receive, so the count means "decoded", not
                    // "picked up".
                    units_consumed_slot.fetch_add(1, Ordering::SeqCst);

                    // How far the decoder's output runs behind its input, in
                    // frames. This is latency, not throughput: every frame held
                    // here is one frame-time the stream cannot get back, and
                    // before these counters existed nothing in the client could
                    // see it.
                    if last_report.elapsed() >= REPORT_PERIOD {
                        last_report = Instant::now();
                        let consumed = units_consumed_slot.load(Ordering::Relaxed);
                        let published = frame_counts_slot.decoded();
                        let discarded = frame_counts_slot.discarded();
                        let stranded = frame_counts_slot.stranded();
                        tracing::debug!(
                            "decoder holds {} frame(s) ({} units in, {} frames out, \
                             {} discarded, {} stranded by a torn-down decoder, \
                             {} dropped at the hand-off)",
                            consumed
                                .saturating_sub(published)
                                .saturating_sub(discarded)
                                .saturating_sub(stranded),
                            consumed,
                            published,
                            discarded,
                            stranded,
                            frame_counts_slot.dropped(),
                        );
                    }
                }
            }

            if let Some(ref mut d) = decoder {
                let _ = d.flush();
            }
            // Drop the decoder here (freeing GPU resources) while the shared
            // device is still alive — the join in Drop waits for this.
            drop(decoder);
        })
        .expect("spawn video-decode thread");

    Ok(VideoDecodeHandle {
        stop_signal,
        join_handle: Some(join_handle),
        frame_rx,
        decode_ns,
        active_codec,
        units_consumed,
        frame_counts,
        drain_complete,
        capabilities_changed,
    })
}
