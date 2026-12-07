use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

use anyhow::{Result, anyhow};
use opus_head_sys::{
    OPUS_OK, OpusMSDecoder, opus_multistream_decode_float, opus_multistream_decoder_create,
    opus_multistream_decoder_destroy, opus_strerror,
};

/// Interleaved stereo samples per millisecond at 48kHz.
/// TODO: Support surround..
const SAMPLES_PER_MS: usize = 48 * 2;

/// Samples per channel in one stream frame: 10 ms at 48 kHz.
///
/// The v4 audio descriptor and the v2 packet path both carry exactly one 10 ms
/// Opus frame per packet. Opus FEC and PLC need the *exact* duration of the
/// missing audio as `frame_size`; a wrong size leaves the decoder in a state
/// that damages the next real packet, so this is a contract, not a hint.
const FRAME_SAMPLES: usize = nesprotocol::audio_ipc::FRAME_SAMPLES;

/// Room for the longest frame Opus may carry, 120 ms at 48 kHz. Used for a
/// normal packet decode; only FEC and PLC need the exact missing duration.
const MAX_FRAME_SAMPLES: usize = 5760;

/// One event on its way to the Opus decoder.
///
/// An empty payload used to mean "one frame never arrived", which is
/// indistinguishable from a zero-byte packet the encoder would never send. The
/// typed loss is what lets the decoder look ahead: on the next packet it asks
/// Opus for the in-band FEC copy of the last missing frame, then conceals any
/// earlier missing frames with PLC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioFrame {
    /// One encoded Opus packet, exactly as it arrived.
    Packet(Vec<u8>),
    /// One frame that never arrived. One loss is one 10 ms frame.
    Loss,
}

/// Audio held in hand beyond one device period, for the network's share of
/// jitter: one of the sender's 10 ms packets.
///
/// Measured, not chosen by ear. On a direct path the gap between packets was
/// 5.3 ms at the median second and 7.0 ms at the worst, over 77 s (2026-10-07),
/// when packets were sent every 5 ms -- about 2 ms late at worst. A whole
/// 10 ms packet covers that several times over. The figure is unchanged from
/// when it was two 5 ms packets, so moving the sender to 10 ms frames changed
/// the packet length, not the playback depth.
///
/// This used to be a 200 ms cushion under a 400 ms ceiling, sized from the
/// clumps on a relayed path. That depth was there to hide a stream running
/// 3.5% short of realtime, which no depth could hide, and it put a fifth of a
/// second between the picture and its sound. The stream is at rate now (the
/// guest fills missed graph cycles, the client conceals lost packets), so the
/// cushion only has to cover jitter, and the jitter is milliseconds.
const NETWORK_ALLOWANCE_MS: usize = 10;

/// How deep the playback buffer runs, from the device's own period.
///
/// Read from the callback rather than assumed, because the sound card decides
/// it: every callback takes a whole period out of the buffer at once, so the
/// buffer has to hold one period plus the network's allowance when a callback
/// arrives. Both terms are known numbers; nothing here adjusts itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Depth {
    /// Interleaved stream samples to have in hand before playing, and the level
    /// a burst is trimmed back to.
    target: usize,
    /// The level past which the excess is dropped: a whole period and the
    /// allowance above the target, which ordinary jitter never reaches.
    ceiling: usize,
}

impl Depth {
    /// For a device asking `period_frames` frames at a time at `device_rate`.
    ///
    /// The period counted in the 48 kHz stream frames it takes out of the
    /// buffer, rounded up, in integers: through a float ratio 441 frames at
    /// 44.1 kHz came to 480.00000000000006 and rounded up to 481.
    fn for_period(period_frames: usize, device_rate: u32) -> Self {
        let period = (period_frames * 48_000).div_ceil(device_rate as usize) * 2;
        let allowance = NETWORK_ALLOWANCE_MS * SAMPLES_PER_MS;
        let target = period + allowance;
        Self {
            target,
            ceiling: target + period + allowance,
        }
    }
}

pub struct AudioDecodeHandle {
    stop_signal: Arc<AtomicBool>,
    /// Audio currently buffered for playback, in milliseconds.
    ///
    /// Published for the overlay because the trim counter alone cannot
    /// distinguish a one-off burst from a buffer that is riding permanently
    /// deep, and the two call for different fixes.
    level_ms: Arc<AtomicU64>,
    /// How many times the buffer has been trimmed back to target.
    trims: Arc<AtomicU64>,
    /// How many device callbacks found the buffer short and had to write
    /// silence. The audible half of the picture: a trim is latency being given
    /// back, an underrun is a hole in the sound.
    underruns: Arc<AtomicU64>,
    /// Frames recovered from the next packet's in-band FEC.
    ///
    /// A packet without LBRR redundancy still answers the FEC call with PLC
    /// audio; libopus does not say which happened, so such a frame is counted
    /// here as decoded through the FEC path.
    fec_recovered: Arc<AtomicU64>,
    /// Frames no FEC could recover and PLC concealed instead.
    plc_concealed: Arc<AtomicU64>,
    _join_handle: tokio::task::JoinHandle<()>,
}
impl AudioDecodeHandle {
    pub fn stop(&self) {
        self.stop_signal.store(true, Ordering::SeqCst);
    }

    /// Buffered playback audio in milliseconds, how many times it has been
    /// trimmed for exceeding its ceiling (see [`Depth`]), and how many times it
    /// ran dry.
    pub fn buffer_state(&self) -> (u32, u64, u64) {
        (
            self.level_ms.load(Ordering::Relaxed) as u32,
            self.trims.load(Ordering::Relaxed),
            self.underruns.load(Ordering::Relaxed),
        )
    }

    /// How many missing frames Opus recovered from in-band FEC, and how many
    /// had to be concealed with PLC.
    ///
    /// Reported next to [`buffer_state`](Self::buffer_state): underruns are a
    /// playback symptom, while these two say whether the network actually lost
    /// audio and how much of it the decoder could reconstruct.
    pub fn loss_state(&self) -> (u64, u64) {
        (
            self.fec_recovered.load(Ordering::Relaxed),
            self.plc_concealed.load(Ordering::Relaxed),
        )
    }
}

/// The device's own format, chosen so the stream needs no conversion where
/// one can be had.
///
/// Stereo at 48 kHz is asked for first because it is what the stream is, and
/// playing it as-is is the only conversion that cannot be done badly. Not
/// every device offers it -- phones and TVs commonly run at 44.1 kHz, or only
/// take sixteen-bit samples -- so failing that the device's own default is
/// taken and [`play_into`] converts.
fn choose_output(device: &cpal::Device) -> Result<(cpal::StreamConfig, cpal::SampleFormat)> {
    use cpal::traits::DeviceTrait;

    // Among the stereo 48 kHz configs, the best sample format rather than the
    // first listed: ALSA lists U8 before F32 on some devices, and eight-bit
    // output is audibly worse than what the stream carries.
    let exact = device.supported_output_configs().ok().and_then(|configs| {
        configs
            .filter(|c| {
                c.channels() == 2 && c.min_sample_rate() <= 48_000 && 48_000 <= c.max_sample_rate()
            })
            .min_by_key(|c| format_rank(c.sample_format()))
    });
    if let Some(c) = exact {
        let format = c.sample_format();
        return Ok((c.with_sample_rate(48_000).config(), format));
    }
    if let Ok(c) = device.default_output_config() {
        let format = c.sample_format();
        return Ok((c.config(), format));
    }
    let c = device
        .supported_output_configs()
        .map_err(|e| anyhow!("could not ask the audio device what it plays: {e}"))?
        .next()
        .ok_or_else(|| anyhow!("the audio device offers no output format"))?;
    let format = c.sample_format();
    let rate = 48_000.clamp(c.min_sample_rate(), c.max_sample_rate());
    Ok((c.with_sample_rate(rate).config(), format))
}

/// How much a sample format is preferred, lowest first: float, then the
/// widest integers, eight bits last.
fn format_rank(format: cpal::SampleFormat) -> u8 {
    use cpal::SampleFormat as F;
    match format {
        F::F32 => 0,
        F::I32 => 1,
        F::I16 => 2,
        F::F64 => 3,
        F::U32 => 4,
        F::U16 => 5,
        F::I64 => 6,
        F::U64 => 7,
        F::I8 => 8,
        F::U8 => 9,
        _ => u8::MAX,
    }
}

/// Play one device period out of `buffer`, which holds the stream as it came:
/// interleaved stereo at 48 kHz. Returns whether the buffer ran out first.
///
/// `step` is source frames per device frame, `48000 / device rate`, and
/// `phase` is how far into the next source frame the last period stopped.
/// Carried from one period to the next rather than restarted at zero, which
/// would put a step in the waveform at every callback.
///
/// Linear interpolation: the stream is band-limited speech and game audio
/// played by a device that will filter again, and anything better costs
/// latency this path exists to avoid.
fn play_into<T>(
    out: &mut [T],
    channels: usize,
    step: f64,
    buffer: &mut Vec<f32>,
    phase: &mut f64,
) -> bool
where
    T: cpal::SizedSample + cpal::FromSample<f32>,
{
    let available = buffer.len() / 2;
    let frames = out.len() / channels;
    let mut written = 0;
    for frame in 0..frames {
        let at = *phase + frame as f64 * step;
        let i = at as usize;
        let frac = (at - i as f64) as f32;
        // The next source frame is only needed when there is a fraction of it
        // to blend in; at 48 kHz there never is.
        let need = if frac > 0.0 { i + 2 } else { i + 1 };
        if need > available {
            break;
        }
        let (mut l, mut r) = (buffer[i * 2], buffer[i * 2 + 1]);
        if frac > 0.0 {
            l += frac * (buffer[i * 2 + 2] - l);
            r += frac * (buffer[i * 2 + 3] - r);
        }
        let slot = &mut out[frame * channels..(frame + 1) * channels];
        match slot {
            [mono] => *mono = T::from_sample((l + r) * 0.5),
            [left, right, rest @ ..] => {
                *left = T::from_sample(l);
                *right = T::from_sample(r);
                rest.fill(T::EQUILIBRIUM);
            }
            [] => {}
        }
        written = frame + 1;
    }
    out[written * channels..].fill(T::EQUILIBRIUM);

    let end = *phase + written as f64 * step;
    let consumed = (end as usize).min(available);
    *phase = if written == frames {
        end - consumed as f64
    } else {
        0.0
    };
    buffer.drain(..consumed * 2);
    written < frames
}

/// What the device callback saw, for the decode thread to report.
///
/// The two terms of playback latency this side owns: how much audio the sound
/// card takes per callback, which it holds before anything is heard, and how
/// deep the buffer in front of it runs. Neither was measured anywhere, so how
/// much of the delay was each could only be guessed.
struct PlaybackProbe {
    /// Device frames the sound card asked for in its last callback.
    period_frames: AtomicU64,
    /// The lowest and highest buffer level, in ms, since the last report.
    level_min_ms: AtomicU64,
    level_max_ms: AtomicU64,
    /// The depth the callback derived from its period, as interleaved stream
    /// samples, for the decode thread's trim. Zero until the first callback.
    target: AtomicU64,
    ceiling: AtomicU64,
}

impl PlaybackProbe {
    fn new() -> Self {
        Self {
            period_frames: AtomicU64::new(0),
            level_min_ms: AtomicU64::new(u64::MAX),
            level_max_ms: AtomicU64::new(0),
            target: AtomicU64::new(0),
            ceiling: AtomicU64::new(0),
        }
    }

    fn note_level(&self, ms: u64) {
        self.level_min_ms.fetch_min(ms, Ordering::Relaxed);
        self.level_max_ms.fetch_max(ms, Ordering::Relaxed);
    }

    /// The level range since the last call, and a fresh range for the next.
    fn take_levels(&self) -> Option<(u64, u64)> {
        let min = self.level_min_ms.swap(u64::MAX, Ordering::Relaxed);
        let max = self.level_max_ms.swap(0, Ordering::Relaxed);
        (min != u64::MAX).then_some((min, max))
    }
}

/// Build the output stream for one sample format.
fn build_stream<T>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    pcm_buffer: Arc<std::sync::Mutex<Vec<f32>>>,
    audio_level: Arc<AtomicU64>,
    cb_underruns: Arc<AtomicU64>,
    probe: Arc<PlaybackProbe>,
) -> Result<cpal::Stream>
where
    T: cpal::SizedSample + cpal::FromSample<f32>,
{
    use cpal::traits::DeviceTrait;

    let channels = config.channels as usize;
    let step = 48_000.0 / config.sample_rate as f64;
    let config_rate = config.sample_rate;
    // Owned by the device callback, which is `FnMut` and so may keep state.
    let mut primed = false;
    let mut phase = 0.0;

    device
        .build_output_stream(
            *config,
            move |data: &mut [T], _: &cpal::OutputCallbackInfo| {
                let period_frames = data.len() / channels;
                let depth = Depth::for_period(period_frames, config_rate);
                probe
                    .period_frames
                    .store(period_frames as u64, Ordering::Relaxed);
                probe.target.store(depth.target as u64, Ordering::Relaxed);
                probe.ceiling.store(depth.ceiling as u64, Ordering::Relaxed);
                let mut buffer = pcm_buffer.lock().unwrap();

                // Hold output silent until there is a cushion to play from.
                // Without this the device starts draining an empty buffer a
                // second before the first packet lands, and the level never
                // recovers from starting at the bottom.
                if !primed {
                    if buffer.len() < depth.target {
                        data.fill(T::EQUILIBRIUM);
                        audio_level
                            .store((buffer.len() / SAMPLES_PER_MS) as u64, Ordering::Relaxed);
                        return;
                    }
                    primed = true;
                }

                // Short of a whole period: the tail of this callback is a
                // hole in the sound. Re-prime rather than carry on, so the
                // cushion is rebuilt once instead of every callback clipping
                // its tail for as long as the buffer rides empty.
                if play_into(data, channels, step, &mut buffer, &mut phase) {
                    cb_underruns.fetch_add(1, Ordering::Relaxed);
                    primed = false;
                }

                // Sampled here rather than on the producing side: this is the
                // level as the sound card finds it, which is the one that is
                // actually latency.
                let level = (buffer.len() / SAMPLES_PER_MS) as u64;
                audio_level.store(level, Ordering::Relaxed);
                probe.note_level(level);
            },
            move |err| {
                tracing::error!("audio playback error: {}", err);
            },
            None,
        )
        .map_err(|e| anyhow!("{e}"))
}

/// Why a playback sink could not start.
///
/// Kept typed so a caller can tell "this machine has no sound card" from a
/// device that exists but refused a format, and can keep video running without
/// inspecting an error string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioStartError {
    /// No default output device exists on this machine.
    NoOutputDevice,
    /// A device exists but could not be opened or configured.
    Device(String),
}

impl fmt::Display for AudioStartError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoOutputDevice => out.write_str("no audio output device available"),
            Self::Device(error) => write!(out, "audio output device: {error}"),
        }
    }
}

impl std::error::Error for AudioStartError {}

/// The libopus side of the decoder, behind a trait so the gap logic can be
/// tested without a sound card or a real packet stream.
trait FrameDecoder {
    /// Decode `packet`, or conceal with `None`. `frame_samples` is the exact
    /// duration of the missing audio for FEC/PLC and the available room for a
    /// normal packet.
    fn decode(
        &mut self,
        packet: Option<&[u8]>,
        pcm: &mut [f32],
        frame_samples: usize,
        fec: bool,
    ) -> Result<usize, i32>;
}

/// A stereo 48 kHz Opus decoder with real in-band FEC.
///
/// The v4 and v2 hosts both encode through libopus, so the client decodes
/// through the same library. The pure-Rust decoder this replaced accepts a
/// `fec` flag but maps it to PLC, which cannot recover anything from the next
/// packet; FEC recovery is the whole point of this path.
struct OpusDecoder {
    state: *mut OpusMSDecoder,
}

// The raw decoder is moved into the decode thread before that thread uses it
// and is destroyed there. It never runs on two threads at once: `Send` is all
// the pointer needs, and `OpusMSDecoder` is not thread-safe.
unsafe impl Send for OpusDecoder {}

impl OpusDecoder {
    fn new() -> Result<Self, AudioStartError> {
        let mut error = 0;
        // The host creates a one-stream coupled (stereo) multistream encoder;
        // the identity mapping `[0, 1]` is its decoder half. This is the same
        // arrangement the previous decoder was created with.
        let mapping = [0u8, 1u8];
        let state = unsafe {
            opus_multistream_decoder_create(
                48_000,
                2,
                1,
                1,
                mapping.as_ptr(),
                &mut error as *mut i32,
            )
        };
        if error != OPUS_OK as i32 || state.is_null() {
            return Err(AudioStartError::Device(format!(
                "opus decoder: {}",
                opus_error(error)
            )));
        }
        Ok(Self { state })
    }
}

impl FrameDecoder for OpusDecoder {
    fn decode(
        &mut self,
        packet: Option<&[u8]>,
        pcm: &mut [f32],
        frame_samples: usize,
        fec: bool,
    ) -> Result<usize, i32> {
        let (data, len) = match packet {
            Some(packet) => (packet.as_ptr(), packet.len() as i32),
            None => (std::ptr::null(), 0),
        };
        let decoded = unsafe {
            opus_multistream_decode_float(
                self.state,
                data,
                len,
                pcm.as_mut_ptr(),
                frame_samples as i32,
                i32::from(fec),
            )
        };
        if decoded < 0 {
            Err(decoded)
        } else {
            Ok(decoded as usize)
        }
    }
}

impl Drop for OpusDecoder {
    fn drop(&mut self) {
        unsafe { opus_multistream_decoder_destroy(self.state) };
    }
}

/// A libopus error code as its own message.
fn opus_error(code: i32) -> String {
    unsafe {
        let ptr = opus_strerror(code);
        if ptr.is_null() {
            format!("unknown error {code}")
        } else {
            std::ffi::CStr::from_ptr(ptr).to_string_lossy().into_owned()
        }
    }
}

/// Frames decoded through Opus's FEC path and frames concealed by PLC.
///
/// libopus does not report whether a packet actually carried LBRR redundancy;
/// when it did not, the FEC call returns PLC audio for the missing frame. Such
/// a frame is counted here as FEC-path audio, because that is the decode that
/// produced it. Every other missing frame is counted as PLC.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct LossCounts {
    fec_recovered: u64,
    plc_concealed: u64,
}

/// Most losses held while waiting for the packet that can FEC the last one.
///
/// V4 caps a sequence jump at the same figure. A longer run is a stream outage,
/// not jitter: concealing a minute of lost audio would stall playback far past
/// the point where the stream is useful again.
const MAX_PENDING_LOSSES: usize = 100;

/// Turns the event stream into decoded frames, filling gaps on the way.
///
/// Losses are counted until the packet after them arrives, because that packet
/// is the only place the last missing frame's FEC copy exists. The earlier
/// missing frames are concealed first, in playback order, then the FEC copy of
/// the last missing frame, then the packet itself. That ordering matters: FEC
/// reconstructs a frame from the decoder state left by the frame before it.
struct DecoderRun<D> {
    decoder: D,
    /// Loss events seen since the last packet.
    missing: usize,
    counts: LossCounts,
}

impl<D: FrameDecoder> DecoderRun<D> {
    fn new(decoder: D) -> Self {
        Self {
            decoder,
            missing: 0,
            counts: LossCounts::default(),
        }
    }

    fn loss(&mut self) {
        self.missing = (self.missing + 1).min(MAX_PENDING_LOSSES);
    }

    /// Decode the packet after `missing` lost frames.
    fn packet<S>(&mut self, packet: &[u8], pcm: &mut [f32], sink: &mut S)
    where
        S: FnMut(&[f32]),
    {
        let missing = std::mem::take(&mut self.missing);
        if missing > 0 {
            // Every missing frame before the last one has no FEC copy: only
            // the immediately previous frame rides in the current packet.
            for _ in 1..missing {
                if self.conceal(pcm, sink) {
                    self.counts.plc_concealed += 1;
                }
            }
            // One FEC attempt for the last missing frame. If the packet has no
            // redundancy or Opus refuses it, the same frame is concealed by
            // PLC and the current packet is still decoded below.
            match self.decoder.decode(Some(packet), pcm, FRAME_SAMPLES, true) {
                Ok(samples) if samples > 0 => {
                    sink(&pcm[..samples * 2]);
                    self.counts.fec_recovered += 1;
                }
                _ => {
                    if self.conceal(pcm, sink) {
                        self.counts.plc_concealed += 1;
                    }
                }
            }
        }

        match self
            .decoder
            .decode(Some(packet), pcm, MAX_FRAME_SAMPLES, false)
        {
            Ok(samples) if samples > 0 => sink(&pcm[..samples * 2]),
            Ok(_) => {}
            Err(code) => tracing::warn!("opus decode error: {}", opus_error(code)),
        }
    }

    /// The stream ended with losses still pending: no packet will carry their
    /// FEC copy, so every one is concealed.
    fn finish<S>(&mut self, pcm: &mut [f32], sink: &mut S)
    where
        S: FnMut(&[f32]),
    {
        let missing = std::mem::take(&mut self.missing);
        for _ in 0..missing {
            if self.conceal(pcm, sink) {
                self.counts.plc_concealed += 1;
            }
        }
    }

    fn conceal<S>(&mut self, pcm: &mut [f32], sink: &mut S) -> bool
    where
        S: FnMut(&[f32]),
    {
        match self.decoder.decode(None, pcm, FRAME_SAMPLES, false) {
            Ok(samples) if samples > 0 => {
                sink(&pcm[..samples * 2]);
                true
            }
            Ok(_) => false,
            Err(code) => {
                tracing::warn!("opus PLC error: {}", opus_error(code));
                false
            }
        }
    }

    fn counts(&self) -> LossCounts {
        self.counts
    }
}

/// Append decoded PCM to the playback buffer and trim a burst back to target.
///
/// Returns the excess and the target/ceiling when a trim happened, for the
/// caller's rate-limited log. Shared by normal, FEC and PLC frames: a concealed
/// frame is just as real in the playback timeline as a decoded one.
fn queue_pcm(
    pcm_buffer: &std::sync::Mutex<Vec<f32>>,
    decoded: &[f32],
    probe: &PlaybackProbe,
    trims: &AtomicU64,
) -> Option<(usize, usize, usize)> {
    let mut buffer = pcm_buffer.lock().unwrap();
    buffer.extend_from_slice(decoded);
    let target = probe.target.load(Ordering::Relaxed) as usize;
    let ceiling = probe.ceiling.load(Ordering::Relaxed) as usize;
    if ceiling > 0 && buffer.len() > ceiling {
        let excess = buffer.len() - target;
        buffer.drain(..excess);
        trims.fetch_add(1, Ordering::Relaxed);
        Some((excess, target, ceiling))
    } else {
        None
    }
}

/// Spawn a background thread that decodes incoming audio and plays it.
///
/// The v2 wire has no typed loss: an empty payload means one packet never
/// arrived (see `iroh_recv::handle_audio_frame`). It is mapped to
/// [`AudioFrame::Loss`] here, so a v2 caller keeps working and now gets FEC for
/// the last missing frame before PLC for the rest. A caller that can say what
/// happened uses [`spawn_audio_decode_frames`] instead.
///
/// An `Err` means there is no output device this client can open. A stream
/// that the device then refuses to build is logged from the thread, which ends
/// and drops `encoded_audio_rx`; the receiver notices and stops handing audio
/// over.
pub fn spawn_audio_decode(
    encoded_audio_rx: mpsc::Receiver<Vec<u8>>,
) -> Result<AudioDecodeHandle, AudioStartError> {
    spawn_audio_decode_with(encoded_audio_rx, legacy_frame)
}

/// Map the v2 wire's empty payload onto the typed loss.
fn legacy_frame(bytes: Vec<u8>) -> AudioFrame {
    if bytes.is_empty() {
        AudioFrame::Loss
    } else {
        AudioFrame::Packet(bytes)
    }
}

/// Spawn the same decoder for a channel that already distinguishes packets
/// from losses.
///
/// The v4 session queues [`AudioFrame::Loss`] for every skipped `frame_seq`, so
/// the decoder knows a frame is missing without guessing from a zero-length
/// packet.
pub fn spawn_audio_decode_frames(
    encoded_audio_rx: mpsc::Receiver<AudioFrame>,
) -> Result<AudioDecodeHandle, AudioStartError> {
    spawn_audio_decode_with(encoded_audio_rx, |frame| frame)
}

fn spawn_audio_decode_with<T, F>(
    mut encoded_audio_rx: mpsc::Receiver<T>,
    classify: F,
) -> Result<AudioDecodeHandle, AudioStartError>
where
    T: Send + 'static,
    F: Fn(T) -> AudioFrame + Send + 'static,
{
    use cpal::traits::{HostTrait, StreamTrait};

    let stop_signal = Arc::new(AtomicBool::new(false));
    let stop = stop_signal.clone();
    let level_ms = Arc::new(AtomicU64::new(0));
    let trims = Arc::new(AtomicU64::new(0));
    let underruns = Arc::new(AtomicU64::new(0));
    let fec_recovered = Arc::new(AtomicU64::new(0));
    let plc_concealed = Arc::new(AtomicU64::new(0));
    let audio_level = level_ms.clone();
    let audio_trims = trims.clone();
    let cb_underruns = underruns.clone();
    let loop_underruns = underruns.clone();
    let cb_fec_recovered = fec_recovered.clone();
    let cb_plc_concealed = plc_concealed.clone();

    let host = cpal::default_host();
    let device = host
        .default_output_device()
        .ok_or(AudioStartError::NoOutputDevice)?;
    let (config, format) =
        choose_output(&device).map_err(|error| AudioStartError::Device(format!("{error:#}")))?;
    tracing::info!(
        "audio out: {} channel(s) at {} Hz, {format:?}",
        config.channels,
        config.sample_rate
    );

    let decoder = OpusDecoder::new()?;

    let rate = config.sample_rate;
    let join_handle = tokio::task::spawn_blocking(move || {
        let pcm_buffer = Arc::new(std::sync::Mutex::new(Vec::<f32>::new()));
        let probe = Arc::new(PlaybackProbe::new());
        let built = match format {
            cpal::SampleFormat::F32 => build_stream::<f32>,
            cpal::SampleFormat::F64 => build_stream::<f64>,
            cpal::SampleFormat::I8 => build_stream::<i8>,
            cpal::SampleFormat::I16 => build_stream::<i16>,
            cpal::SampleFormat::I32 => build_stream::<i32>,
            cpal::SampleFormat::I64 => build_stream::<i64>,
            cpal::SampleFormat::U8 => build_stream::<u8>,
            cpal::SampleFormat::U16 => build_stream::<u16>,
            cpal::SampleFormat::U32 => build_stream::<u32>,
            cpal::SampleFormat::U64 => build_stream::<u64>,
            other => {
                tracing::error!(
                    "audio device wants {other:?} samples, which this client cannot write"
                );
                return;
            }
        }(
            &device,
            &config,
            pcm_buffer.clone(),
            audio_level,
            cb_underruns,
            probe.clone(),
        );
        let stream = match built.and_then(|s| s.play().map(|()| s).map_err(|e| anyhow!("{e}"))) {
            Ok(s) => s,
            Err(e) => {
                tracing::error!("could not start audio output: {e}");
                return;
            }
        };

        // Room for the longest frame Opus has, 120 ms, so no packet the
        // encoder may send is refused for being too long. FEC and PLC calls
        // pass their own exact frame size.
        let mut pcm_f32 = vec![0f32; MAX_FRAME_SAMPLES * 2];
        let mut run = DecoderRun::new(decoder);
        let mut last_trim_log = Instant::now() - Duration::from_secs(1);
        // Underruns are counted in the device callback and reported from here:
        // the callback is a realtime context and logging from it would be its
        // own glitch.
        let mut last_underrun_log = Instant::now() - Duration::from_secs(1);
        let mut reported_underruns: u64 = 0;
        let mut reported_losses = LossCounts::default();
        // The device's period does not change while the stream runs, so it is
        // said once; the level is reported every second, at debug.
        let mut period_reported = false;
        let mut last_level_log = Instant::now();

        // Every frame the decoder produces, whether real, FEC-recovered or
        // concealed, goes through the same queue and trim. A concealed frame
        // still occupies its 10 ms of the playback timeline.
        let mut sink = |decoded: &[f32]| {
            if let Some((excess, target, ceiling)) =
                queue_pcm(&pcm_buffer, decoded, &probe, &audio_trims)
            {
                // Rate-limited: a burst trims once, but a persistent
                // producer/consumer mismatch would otherwise fill the log
                // with identical lines.
                if last_trim_log.elapsed() >= Duration::from_secs(1) {
                    tracing::debug!(
                        "audio buffer over {} ms, dropped {:.0} ms to get back to {} ms",
                        ceiling / SAMPLES_PER_MS,
                        excess as f32 / SAMPLES_PER_MS as f32,
                        target / SAMPLES_PER_MS,
                    );
                    last_trim_log = Instant::now();
                }
            }
        };

        while !stop.load(Ordering::Relaxed) {
            if !period_reported {
                let frames = probe.period_frames.load(Ordering::Relaxed);
                if frames > 0 {
                    tracing::info!(
                        "audio device takes {frames} frames per callback ({:.1} ms)",
                        frames as f64 * 1000.0 / rate as f64
                    );
                    period_reported = true;
                }
            }
            if last_level_log.elapsed() >= Duration::from_secs(1) {
                if let Some((min, max)) = probe.take_levels() {
                    tracing::debug!("audio playback buffer: {min}-{max} ms over the last second");
                }
                last_level_log = Instant::now();
            }

            let underruns_now = loop_underruns.load(Ordering::Relaxed);
            if underruns_now > reported_underruns
                && last_underrun_log.elapsed() >= Duration::from_secs(1)
            {
                tracing::warn!(
                    "audio underran {} times ({} since the last report); the device found the \
                     buffer short and played silence",
                    underruns_now,
                    underruns_now - reported_underruns,
                );
                reported_underruns = underruns_now;
                last_underrun_log = Instant::now();
            }

            let counts = run.counts();
            if counts != reported_losses {
                cb_fec_recovered.store(counts.fec_recovered, Ordering::Relaxed);
                cb_plc_concealed.store(counts.plc_concealed, Ordering::Relaxed);
                tracing::debug!(
                    "audio loss: {} frame(s) recovered by FEC, {} concealed by PLC",
                    counts.fec_recovered,
                    counts.plc_concealed,
                );
                reported_losses = counts;
            }

            match encoded_audio_rx.blocking_recv() {
                Some(item) => match classify(item) {
                    AudioFrame::Loss => run.loss(),
                    AudioFrame::Packet(data) => run.packet(&data, &mut pcm_f32, &mut sink),
                },
                None => break,
            }
        }

        // The queue closed with losses still pending: no later packet can
        // carry their FEC copy, so conceal what is left instead of cutting
        // the timeline short.
        run.finish(&mut pcm_f32, &mut sink);
        let counts = run.counts();
        cb_fec_recovered.store(counts.fec_recovered, Ordering::Relaxed);
        cb_plc_concealed.store(counts.plc_concealed, Ordering::Relaxed);

        drop(stream);
    });

    Ok(AudioDecodeHandle {
        stop_signal,
        level_ms,
        trims,
        underruns,
        fec_recovered,
        plc_concealed,
        _join_handle: join_handle,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        AudioFrame, DecoderRun, Depth, FRAME_SAMPLES, FrameDecoder, LossCounts, MAX_FRAME_SAMPLES,
        NETWORK_ALLOWANCE_MS, OpusDecoder, SAMPLES_PER_MS, format_rank, legacy_frame, play_into,
    };

    /// A 512-frame device at 48 kHz holds one period and two packets: the
    /// numbers measured on the dev box, about 21 ms where it used to be 200.
    #[test]
    fn the_depth_is_one_period_and_the_allowance() {
        let depth = Depth::for_period(512, 48_000);
        assert_eq!(
            depth.target,
            512 * 2 + NETWORK_ALLOWANCE_MS * SAMPLES_PER_MS
        );
        assert_eq!(
            depth.ceiling,
            depth.target + 512 * 2 + NETWORK_ALLOWANCE_MS * SAMPLES_PER_MS
        );
        assert!(depth.target / SAMPLES_PER_MS < 25);
    }

    /// A 44.1 kHz device takes more stream frames per device frame, and the
    /// period is counted in what it takes out of the buffer.
    #[test]
    fn a_resampling_device_counts_its_period_in_stream_frames() {
        let depth = Depth::for_period(441, 44_100);
        assert_eq!(
            depth.target,
            480 * 2 + NETWORK_ALLOWANCE_MS * SAMPLES_PER_MS
        );
    }

    /// A device listing eight-bit output first must not get it when it also
    /// offers float: that was a session with no sound at all.
    #[test]
    fn float_is_preferred_and_eight_bit_comes_last() {
        use cpal::SampleFormat as F;
        let mut formats = [F::U8, F::I16, F::F32, F::U16, F::I32];
        formats.sort_by_key(|f| format_rank(*f));
        assert_eq!(formats, [F::F32, F::I32, F::I16, F::U16, F::U8]);
    }

    /// Stereo frames `0, 1, 2, ...` on both channels, so a sample's value is
    /// the source frame it came from.
    fn ramp(frames: usize) -> Vec<f32> {
        (0..frames).flat_map(|i| [i as f32, i as f32]).collect()
    }

    #[test]
    fn at_the_stream_rate_samples_pass_through_untouched() {
        let mut buffer = ramp(10);
        let mut out = [0f32; 8];
        let mut phase = 0.0;
        assert!(!play_into(&mut out, 2, 1.0, &mut buffer, &mut phase));
        assert_eq!(out, [0.0, 0.0, 1.0, 1.0, 2.0, 2.0, 3.0, 3.0]);
        assert_eq!(buffer, ramp(10)[8..]);
        assert_eq!(phase, 0.0);
    }

    #[test]
    fn a_short_buffer_is_played_out_and_reported() {
        let mut buffer = ramp(2);
        let mut out = [9f32; 8];
        let mut phase = 0.0;
        assert!(play_into(&mut out, 2, 1.0, &mut buffer, &mut phase));
        assert_eq!(out, [0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 0.0, 0.0]);
        assert!(buffer.is_empty());
    }

    /// Resampled across several periods, the source is read at a steady rate
    /// with no restart at each period: what was played is exactly the ramp,
    /// stepped by the ratio.
    #[test]
    fn resampling_carries_its_place_across_periods() {
        let step = 48_000.0 / 44_100.0;
        let mut buffer = ramp(1000);
        let mut phase = 0.0;
        let mut played = Vec::new();
        for _ in 0..5 {
            let mut out = [0f32; 2 * 64];
            assert!(!play_into(&mut out, 2, step, &mut buffer, &mut phase));
            played.extend(out.chunks(2).map(|f| f[0]));
        }
        let consumed = 1000 - buffer.len() / 2;
        for (n, v) in played.iter().enumerate() {
            let expected = (n as f64 * step) as f32;
            assert!((v - expected).abs() < 1e-3, "frame {n}: {v} vs {expected}");
        }
        assert_eq!(consumed, (played.len() as f64 * step) as usize);
    }

    #[test]
    fn mono_and_surround_devices_get_the_stereo_they_can_play() {
        let mut buffer = vec![0.2, 0.6];
        let mut mono = [0f32; 1];
        play_into(&mut mono, 1, 1.0, &mut buffer, &mut 0.0);
        assert!((mono[0] - 0.4).abs() < 1e-6);

        let mut buffer = vec![0.2, 0.6];
        let mut surround = [9f32; 6];
        play_into(&mut surround, 6, 1.0, &mut buffer, &mut 0.0);
        assert_eq!(surround, [0.2, 0.6, 0.0, 0.0, 0.0, 0.0]);
    }

    /// The v2 wire still says "lost" with an empty payload; the typed channel
    /// is what the decoder sees, so an empty packet is not decoded as audio.
    #[test]
    fn the_v2_empty_payload_is_a_loss_not_a_packet() {
        assert_eq!(legacy_frame(Vec::new()), AudioFrame::Loss);
        assert_eq!(legacy_frame(vec![1, 2]), AudioFrame::Packet(vec![1, 2]));
    }

    /// The decoder really asks libopus for FEC recovery.
    ///
    /// This is the test the pure-Rust decoder could not have passed: its `fec`
    /// flag performed PLC and recovered nothing. Two real packets are encoded
    /// with redundancy, the first is treated as lost, and the first frame is
    /// reconstructed from the second. The recovered frame is compared with a
    /// normal decode of packet 0 rather than the raw input, so the encoder's
    /// own delay cancels out.
    #[test]
    fn libopus_recovers_the_previous_frame_from_in_band_fec() {
        use opus_head_sys::{
            OPUS_APPLICATION_AUDIO, OPUS_OK, OPUS_SET_BITRATE_REQUEST, OPUS_SET_COMPLEXITY_REQUEST,
            OPUS_SET_INBAND_FEC_REQUEST, OPUS_SET_PACKET_LOSS_PERC_REQUEST,
            OPUS_SET_SIGNAL_REQUEST, OPUS_SIGNAL_MUSIC, OpusMSEncoder,
            opus_multistream_encode_float, opus_multistream_encoder_create,
            opus_multistream_encoder_ctl, opus_multistream_encoder_destroy,
        };

        struct Encoder(*mut OpusMSEncoder);
        impl Drop for Encoder {
            fn drop(&mut self) {
                unsafe { opus_multistream_encoder_destroy(self.0) };
            }
        }

        let mut error = 0;
        let mapping = [0u8, 1u8];
        let encoder = Encoder(unsafe {
            opus_multistream_encoder_create(
                48_000,
                2,
                1,
                1,
                mapping.as_ptr(),
                OPUS_APPLICATION_AUDIO as i32,
                &mut error,
            )
        });
        assert_eq!(error, OPUS_OK as i32);
        for (ctl, value) in [
            (OPUS_SET_BITRATE_REQUEST, 128_000),
            (OPUS_SET_COMPLEXITY_REQUEST, 10),
            (OPUS_SET_INBAND_FEC_REQUEST, 1),
            (OPUS_SET_PACKET_LOSS_PERC_REQUEST, 20),
            (OPUS_SET_SIGNAL_REQUEST, OPUS_SIGNAL_MUSIC as i32),
        ] {
            let result = unsafe { opus_multistream_encoder_ctl(encoder.0, ctl as i32, value) };
            assert_eq!(result, OPUS_OK as i32, "ctl {ctl} answered {result}");
        }

        let tone = |start: usize| -> Vec<f32> {
            (start..start + FRAME_SAMPLES)
                .flat_map(|n| {
                    let sample = (0.3
                        * (2.0 * std::f32::consts::PI * 440.0 * n as f32 / 48_000.0).sin())
                        as f32;
                    [sample, sample]
                })
                .collect()
        };
        let mut packet0 = vec![0u8; 4000];
        let mut packet1 = vec![0u8; 4000];
        let len0 = unsafe {
            opus_multistream_encode_float(
                encoder.0,
                tone(0).as_ptr(),
                FRAME_SAMPLES as i32,
                packet0.as_mut_ptr(),
                packet0.len() as i32,
            )
        };
        let len1 = unsafe {
            opus_multistream_encode_float(
                encoder.0,
                tone(FRAME_SAMPLES).as_ptr(),
                FRAME_SAMPLES as i32,
                packet1.as_mut_ptr(),
                packet1.len() as i32,
            )
        };
        assert!(len0 > 0 && len1 > 0, "both frames encode");
        packet0.truncate(len0 as usize);
        packet1.truncate(len1 as usize);

        let mut reference_decoder = OpusDecoder::new().expect("decoder");
        let mut reference = vec![0f32; MAX_FRAME_SAMPLES * 2];
        let reference_samples = reference_decoder
            .decode(Some(&packet0), &mut reference, MAX_FRAME_SAMPLES, false)
            .expect("packet 0 decodes");
        assert_eq!(reference_samples, FRAME_SAMPLES);

        let mut recovery_decoder = OpusDecoder::new().expect("decoder");
        let mut recovered = vec![0f32; MAX_FRAME_SAMPLES * 2];
        let recovered_samples = recovery_decoder
            .decode(Some(&packet1), &mut recovered, FRAME_SAMPLES, true)
            .expect("packet 1 has FEC audio");
        assert_eq!(
            recovered_samples, FRAME_SAMPLES,
            "FEC returns exactly the missing frame"
        );

        let (reference, recovered) = (
            &reference[..FRAME_SAMPLES * 2],
            &recovered[..FRAME_SAMPLES * 2],
        );
        let energy: f32 = reference.iter().map(|s| s * s).sum();
        let recovered_energy: f32 = recovered.iter().map(|s| s * s).sum();
        let dot: f32 = reference.iter().zip(recovered).map(|(a, b)| a * b).sum();
        let correlation = dot / (energy * recovered_energy).sqrt();
        assert!(energy > 1.0, "the encoded tone has energy");
        assert!(
            recovered_energy > 1.0,
            "FEC produced audio, not silence (energy {recovered_energy})"
        );
        assert!(
            correlation > 0.5,
            "the recovered frame matches packet 0 (correlation {correlation})"
        );
    }

    /// A decoder that records what it was asked to do and writes a marker into
    /// every frame, so the test can see both the call order and the PCM order.
    #[derive(Debug, Default)]
    struct FakeDecoder {
        calls: Vec<Call>,
        fec_fails: bool,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Call {
        Fec(Vec<u8>),
        Plc,
        Packet(Vec<u8>),
    }

    impl FrameDecoder for FakeDecoder {
        fn decode(
            &mut self,
            packet: Option<&[u8]>,
            pcm: &mut [f32],
            _frame_samples: usize,
            fec: bool,
        ) -> Result<usize, i32> {
            match (packet, fec) {
                (Some(packet), true) => {
                    self.calls.push(Call::Fec(packet.to_vec()));
                    if self.fec_fails {
                        return Err(-1);
                    }
                    mark(pcm, FRAME_SAMPLES, 7.0);
                    Ok(FRAME_SAMPLES)
                }
                (None, _) => {
                    self.calls.push(Call::Plc);
                    mark(pcm, FRAME_SAMPLES, 1.0);
                    Ok(FRAME_SAMPLES)
                }
                (Some(packet), false) => {
                    self.calls.push(Call::Packet(packet.to_vec()));
                    mark(pcm, FRAME_SAMPLES, 9.0);
                    Ok(FRAME_SAMPLES)
                }
            }
        }
    }

    fn mark(pcm: &mut [f32], frame_samples: usize, value: f32) {
        pcm[..frame_samples * 2].fill(value);
    }

    struct Harness {
        run: DecoderRun<FakeDecoder>,
        pcm: Vec<f32>,
        frames: Vec<(usize, f32)>,
    }

    impl Harness {
        fn new(fec_fails: bool) -> Self {
            Self {
                run: DecoderRun::new(FakeDecoder {
                    fec_fails,
                    ..FakeDecoder::default()
                }),
                pcm: vec![0.0; MAX_FRAME_SAMPLES * 2],
                frames: Vec::new(),
            }
        }

        fn loss(&mut self) {
            self.run.loss();
        }

        fn packet(&mut self, packet: &[u8]) {
            let (run, pcm, frames) = (&mut self.run, &mut self.pcm, &mut self.frames);
            let mut sink = |decoded: &[f32]| frames.push((decoded.len() / 2, decoded[0]));
            run.packet(packet, pcm, &mut sink);
        }

        fn finish(&mut self) {
            let (run, pcm, frames) = (&mut self.run, &mut self.pcm, &mut self.frames);
            let mut sink = |decoded: &[f32]| frames.push((decoded.len() / 2, decoded[0]));
            run.finish(pcm, &mut sink);
        }

        fn calls(&self) -> &[Call] {
            &self.run.decoder.calls
        }
    }

    /// One lost frame is recovered from the next packet's in-band FEC; the
    /// current packet is then decoded normally.
    #[test]
    fn a_gap_of_one_is_recovered_by_fec() {
        let mut h = Harness::new(false);
        h.loss();
        h.packet(b"next");

        assert_eq!(
            h.run.counts(),
            LossCounts {
                fec_recovered: 1,
                plc_concealed: 0
            }
        );
        assert_eq!(h.frames, vec![(FRAME_SAMPLES, 7.0), (FRAME_SAMPLES, 9.0)]);
        assert_eq!(
            h.calls(),
            &[Call::Fec(b"next".to_vec()), Call::Packet(b"next".to_vec())]
        );
    }

    /// A gap of three costs two PLC frames for the older losses and one FEC
    /// frame for the frame immediately before the arriving packet.
    #[test]
    fn a_gap_of_three_recovers_one_and_conceals_two() {
        let mut h = Harness::new(false);
        for _ in 0..3 {
            h.loss();
        }
        h.packet(b"next");

        assert_eq!(
            h.run.counts(),
            LossCounts {
                fec_recovered: 1,
                plc_concealed: 2
            }
        );
        assert_eq!(
            h.frames,
            vec![
                (FRAME_SAMPLES, 1.0),
                (FRAME_SAMPLES, 1.0),
                (FRAME_SAMPLES, 7.0),
                (FRAME_SAMPLES, 9.0),
            ]
        );
        assert_eq!(
            h.calls(),
            &[
                Call::Plc,
                Call::Plc,
                Call::Fec(b"next".to_vec()),
                Call::Packet(b"next".to_vec()),
            ]
        );
    }

    /// A failed FEC decode conceals that one frame with PLC; the packet that
    /// carried the unusable redundancy is still decoded.
    #[test]
    fn a_failed_fec_decode_falls_back_to_plc_and_keeps_the_packet() {
        let mut h = Harness::new(true);
        h.loss();
        h.packet(b"next");

        assert_eq!(
            h.run.counts(),
            LossCounts {
                fec_recovered: 0,
                plc_concealed: 1
            }
        );
        assert_eq!(h.frames, vec![(FRAME_SAMPLES, 1.0), (FRAME_SAMPLES, 9.0)]);
        assert_eq!(
            h.calls(),
            &[
                Call::Fec(b"next".to_vec()),
                Call::Plc,
                Call::Packet(b"next".to_vec()),
            ]
        );
    }

    /// A packet with no gap is decoded exactly once: nothing is retransmitted
    /// and nothing is decoded twice.
    #[test]
    fn a_packet_without_a_gap_is_decoded_once() {
        let mut h = Harness::new(false);
        h.packet(b"only");

        assert_eq!(h.frames, vec![(FRAME_SAMPLES, 9.0)]);
        assert_eq!(h.calls(), &[Call::Packet(b"only".to_vec())]);
    }

    /// Losses still pending when the stream ends cannot be recovered: no later
    /// packet carries their FEC copy, so every one is concealed and the
    /// timeline is not cut short.
    #[test]
    fn losses_at_the_end_are_all_concealed() {
        let mut h = Harness::new(false);
        h.loss();
        h.loss();
        h.finish();

        assert_eq!(
            h.run.counts(),
            LossCounts {
                fec_recovered: 0,
                plc_concealed: 2
            }
        );
        assert_eq!(h.frames, vec![(FRAME_SAMPLES, 1.0), (FRAME_SAMPLES, 1.0)]);
        assert_eq!(h.calls(), &[Call::Plc, Call::Plc]);
    }
}
