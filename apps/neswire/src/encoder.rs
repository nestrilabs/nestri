use anyhow::{Result, bail};
use crossbeam_channel::Receiver;
use opus_head_sys::*;
use std::os::unix::net::UnixDatagram;
use std::time::Instant;

use nesprotocol::audio_ipc::{
    AudioConfig, LAYOUT_STEREO, MAX_FRAME_DURATION_US, MIN_FRAME_DURATION_US, STEREO_CHANNELS,
};
use nesprotocol::{CODEC_OPUS, STREAM_AUDIO, encode_ipc_frame};

/// The in-band FEC mode written to Opus. Mode 1 is the only one that adds
/// redundancy to this stream; mode 2 reads back as enabled but is byte-for-byte
/// identical to FEC off here.
const FEC_MODE: i32 = 1;

/// Below this loss percentage libopus codes in CELT, where its FEC hook
/// (`decide_fec`) returns nothing. See `MsEncoder::create_surround`.
const SILK_FEC_MIN_LOSS: u8 = 9;

pub struct EncoderConfig {
    pub channels: u32,
    pub sample_rate: u32,
    /// Samples per channel in one packet. The only statement of the packet
    /// length: the duration the hub is told is derived from this and
    /// `sample_rate`, so the two cannot drift apart.
    pub frame_size: u32,
    pub ipc_path: String,
    pub bitrate_per_channel: u32,
    /// Packet loss to optimise for, as a percentage. Drives in-band FEC.
    pub fec_expected_loss: u8,
}

struct MsEncoder {
    ptr: *mut OpusMSEncoder,
}
impl MsEncoder {
    fn create_surround(config: &EncoderConfig) -> Result<Self> {
        let mut error: i32 = 0;
        let mut streams: i32 = 0;
        let mut coupled_streams: i32 = 0;
        let mut mapping = [0u8; 255];

        let mapping_family = if config.channels > 2 { 1 } else { 0 };

        let encoder = unsafe {
            opus_multistream_surround_encoder_create(
                config.sample_rate as i32,
                config.channels as i32,
                mapping_family,
                &mut streams,
                &mut coupled_streams,
                mapping.as_mut_ptr(),
                OPUS_APPLICATION_AUDIO as i32,
                &mut error,
            )
        };

        if error != OPUS_OK as i32 || encoder.is_null() {
            bail!(
                "opus_multistream_surround_encoder_create failed: {}",
                opus_error(error)
            );
        }

        tracing::info!(
            "opus multistream mapping: streams={}, coupled={}, mapping={:?}",
            streams,
            coupled_streams,
            &mapping[..config.channels as usize],
        );

        let bitrate = (config.bitrate_per_channel * config.channels) * 1000;

        let ret = unsafe {
            opus_multistream_encoder_ctl(encoder, OPUS_SET_BITRATE_REQUEST as i32, bitrate)
        };
        if ret != OPUS_OK as i32 {
            unsafe { opus_multistream_encoder_destroy(encoder) };
            bail!("failed to set bitrate: {}", opus_error(ret));
        }

        tracing::info!("opus bitrate: {}kbps", bitrate / 1000);

        let ret = unsafe {
            opus_multistream_encoder_ctl(encoder, OPUS_SET_COMPLEXITY_REQUEST as i32, 10 as i32)
        };
        if ret != OPUS_OK as i32 {
            unsafe { opus_multistream_encoder_destroy(encoder) };
            bail!("failed to set complexity: {}", opus_error(ret));
        }

        tracing::info!("opus complexity set to 10 (max quality)");

        let ret = unsafe {
            opus_multistream_encoder_ctl(
                encoder,
                OPUS_SET_SIGNAL_REQUEST as i32,
                OPUS_SIGNAL_MUSIC as i32,
            )
        };
        if ret != OPUS_OK as i32 {
            unsafe { opus_multistream_encoder_destroy(encoder) };
            bail!("failed to set signal type: {}", opus_error(ret));
        }

        tracing::info!("opus signal type set to MUSIC");

        // In-band FEC: the previous frame's copy rides inside this packet, so a
        // single lost packet can be reconstructed from the next one instead of
        // concealed from nothing. It costs bytes and only pays when something
        // is actually lost, so the encoder is told how much loss to expect --
        // that number is what decides how much redundancy it adds. Without it
        // Opus enables FEC but allocates nothing to it.
        //
        // Mode 1, not 2. `OPUS_SET_INBAND_FEC = 1` means "switch to SILK when
        // the loss rate makes its FEC worthwhile"; 2 means "enable the flag but
        // do not switch this music stream to SILK". Mode 2 was measured here
        // and produces packets byte-identical to leaving FEC off -- the setting
        // reads back as 2 while carrying no redundancy at all. Mode 1 is the
        // only choice that protects anything, and at the default 10% loss it
        // costs ~60 B/frame on a silent stream (~48 kbps) against ~3 kbps
        // unprotected.
        //
        // It also only protects above a threshold. libopus compares the loss
        // percentage with `(128 - voice_est) >> 4`; for music `voice_est` is 0,
        // so any loss below 9% leaves the stream in CELT, where `decide_fec`
        // returns 0. `OPUS_GET_INBAND_FEC` still reads back as 1, because that
        // is the setting and not a description of the packets. The log below
        // says which case applies.
        let ret = unsafe {
            opus_multistream_encoder_ctl(encoder, OPUS_SET_INBAND_FEC_REQUEST as i32, FEC_MODE)
        };
        if ret != OPUS_OK as i32 {
            unsafe { opus_multistream_encoder_destroy(encoder) };
            bail!("failed to enable in-band FEC: {}", opus_error(ret));
        }

        let ret = unsafe {
            opus_multistream_encoder_ctl(
                encoder,
                OPUS_SET_PACKET_LOSS_PERC_REQUEST as i32,
                config.fec_expected_loss as i32,
            )
        };
        if ret != OPUS_OK as i32 {
            unsafe { opus_multistream_encoder_destroy(encoder) };
            bail!(
                "failed to set expected packet loss to {}%: {}",
                config.fec_expected_loss,
                opus_error(ret)
            );
        }

        let redundancy = if fec_codes_redundancy(config.fec_expected_loss) {
            "SILK redundancy is coded into every frame".to_string()
        } else {
            format!(
                "below {SILK_FEC_MIN_LOSS}% libopus adds no redundancy and the stream stays in CELT"
            )
        };
        tracing::info!(
            "opus in-band FEC mode {} selected, expecting {}% packet loss: {}",
            FEC_MODE,
            config.fec_expected_loss,
            redundancy,
        );

        Ok(Self { ptr: encoder })
    }

    fn encode_float(&self, pcm: &[f32], frame_size: u32, output: &mut [u8]) -> Result<usize> {
        let ret = unsafe {
            opus_multistream_encode_float(
                self.ptr,
                pcm.as_ptr(),
                frame_size as i32,
                output.as_mut_ptr(),
                output.len() as i32,
            )
        };

        if ret < 0 {
            bail!("opus encode failed: {}", opus_error(ret));
        }

        Ok(ret as usize)
    }
}
impl Drop for MsEncoder {
    fn drop(&mut self) {
        unsafe {
            opus_multistream_encoder_destroy(self.ptr);
        }
    }
}

/// What the encoder reports about itself, read back through Opus rather than
/// from what was written to it. Test-only: nothing in the streaming path asks.
#[cfg(test)]
impl MsEncoder {
    fn ctl_get(&self, request: i32) -> Result<i32> {
        let mut value: i32 = 0;
        let ret =
            unsafe { opus_multistream_encoder_ctl(self.ptr, request, &mut value as *mut i32) };
        if ret != OPUS_OK as i32 {
            bail!("opus ctl {request} failed: {}", opus_error(ret));
        }
        Ok(value)
    }

    fn inband_fec(&self) -> Result<i32> {
        self.ctl_get(OPUS_GET_INBAND_FEC_REQUEST as i32)
    }

    fn packet_loss_perc(&self) -> Result<i32> {
        self.ctl_get(OPUS_GET_PACKET_LOSS_PERC_REQUEST as i32)
    }
}

fn opus_error(code: i32) -> String {
    unsafe {
        let ptr = opus_strerror(code);
        if ptr.is_null() {
            format!("unknown error {}", code)
        } else {
            std::ffi::CStr::from_ptr(ptr).to_string_lossy().into_owned()
        }
    }
}

/// Whether libopus will code in-band FEC redundancy at this loss budget.
///
/// The setting can be 1 and the answer still be no: for music, libopus only
/// leaves CELT (where `decide_fec` returns 0) when the loss percentage exceeds
/// `(128 - voice_est) >> 4`, which is 8 with `voice_est` at 0. Loss below 9%
/// therefore reads back as FEC enabled and costs nothing.
fn fec_codes_redundancy(expected_loss: u8) -> bool {
    expected_loss >= SILK_FEC_MIN_LOSS
}

fn send_frame(
    encoder: &MsEncoder,
    socket: &UnixDatagram,
    config: &EncoderConfig,
    frame: &[f32],
    start: &Instant,
    opus_buf: &mut Vec<u8>,
) -> Result<()> {
    let encoded_len = encoder.encode_float(frame, config.frame_size, opus_buf)?;
    let encoded_data = &opus_buf[..encoded_len];
    let timestamp_ms = start.elapsed().as_millis() as u32;
    let ipc_frame = encode_ipc_frame(
        STREAM_AUDIO,
        CODEC_OPUS,
        0,
        timestamp_ms,
        0,
        0,
        encoded_data,
    );
    socket.send(&ipc_frame)?;
    Ok(())
}

/// Microseconds one packet occupies, derived from the frames the encoder is
/// actually fed.
///
/// `None` when `frame_size` is not a whole number of microseconds that
/// reconstructs to the same frame size, or when it falls outside the range
/// Opus can code. A description that would not round-trip is worse than none:
/// the hub would size its buffer from a frame the encoder does not produce.
fn frame_duration_us(frame_size: u32, sample_rate: u32) -> Option<u32> {
    if frame_size == 0 || sample_rate == 0 {
        return None;
    }
    let duration = u64::from(frame_size) * 1_000_000 / u64::from(sample_rate);
    // The exact test, not a tolerance: `frame_size()` in the protocol crate
    // multiplies the duration back out, and a truncated duration there yields
    // a different number of samples.
    if duration * u64::from(sample_rate) / 1_000_000 != u64::from(frame_size) {
        return None;
    }
    let duration = u32::try_from(duration).ok()?;
    (MIN_FRAME_DURATION_US..=MAX_FRAME_DURATION_US)
        .contains(&duration)
        .then_some(duration)
}

/// The stream description to send on the socket, or `None` when this encoder is
/// producing something the v4 config frame cannot describe.
///
/// The frame carries one layout -- stereo -- and a channel count to match, so a
/// six- or eight-channel sink has no description it could honestly send. Saying
/// nothing is the right answer: a hub that receives no config sends no audio to
/// a v4 client, rather than announcing stereo over a surround stream.
fn stream_config(config: &EncoderConfig) -> Option<AudioConfig> {
    let channels = u8::try_from(config.channels).ok()?;
    if channels != STEREO_CHANNELS {
        return None;
    }
    Some(AudioConfig {
        sample_rate: config.sample_rate,
        channels,
        layout: LAYOUT_STEREO,
        frame_duration_us: frame_duration_us(config.frame_size, config.sample_rate)?,
        bitrate_kbps: config.bitrate_per_channel * config.channels,
        fec_expected_loss: config.fec_expected_loss,
    })
}

pub fn run(config: EncoderConfig, rx: Receiver<Vec<f32>>) -> Result<()> {
    tracing::info!(
        "encoder started — IPC {}, {}ch, {} samples/frame",
        config.ipc_path,
        config.channels,
        config.frame_size,
    );

    let socket = UnixDatagram::unbound()?;
    let encoder = MsEncoder::create_surround(&config)?;

    let mut opus_buf = vec![0u8; 4000];
    let start = Instant::now();

    // Connect to hub with retry
    loop {
        match socket.connect(&config.ipc_path) {
            Ok(()) => {
                tracing::info!("IPC connected to {}", config.ipc_path);
                break;
            }
            Err(e) => {
                tracing::warn!(
                    "IPC connect to {} failed (retrying in 2s): {e}",
                    config.ipc_path
                );
                std::thread::sleep(std::time::Duration::from_secs(2));
            }
        }
    }

    // Describe the stream once, before the first packet. The hub does not get
    // to guess the rate, the layout or the frame length from the packets, and
    // does not have to be told the same values on a command line of its own.
    match stream_config(&config) {
        Some(stream) => {
            socket.send(&stream.encode())?;
            tracing::info!(
                "audio config sent — {}Hz, {}ch, {}us frames, {}kbps, FEC at {}% loss",
                stream.sample_rate,
                stream.channels,
                stream.frame_duration_us,
                stream.bitrate_kbps,
                stream.fec_expected_loss,
            );
        }
        None => tracing::warn!(
            "{} channels is a stream the v4 audio config cannot describe; \
             v4 clients will receive no audio from this sink",
            config.channels
        ),
    }

    // Send loop
    while let Ok(frame) = rx.recv() {
        send_frame(&encoder, &socket, &config, &frame, &start, &mut opus_buf)?;
    }

    tracing::info!("encoder shut down");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nesprotocol::decode_ipc_frame;
    use std::os::unix::net::UnixDatagram;

    const SAMPLE_RATE: u32 = 48_000;
    const CHANNELS: u32 = 2;
    /// 10ms, the default. 480 samples per channel.
    const FRAME_SIZE: u32 = 480;

    fn config(ipc_path: &str) -> EncoderConfig {
        EncoderConfig {
            channels: CHANNELS,
            sample_rate: SAMPLE_RATE,
            frame_size: FRAME_SIZE,
            ipc_path: ipc_path.to_string(),
            bitrate_per_channel: 64,
            fec_expected_loss: 10,
        }
    }

    fn silence() -> Vec<f32> {
        vec![0.0; (FRAME_SIZE * CHANNELS) as usize]
    }

    /// One frame of a 440Hz tone, interleaved stereo, starting at `frame_index`
    /// so consecutive frames form a continuous wave rather than restarting.
    fn tone(frame_index: usize) -> Vec<f32> {
        let start = frame_index * FRAME_SIZE as usize;
        (0..FRAME_SIZE as usize)
            .flat_map(|i| {
                let t = (start + i) as f32 / SAMPLE_RATE as f32;
                let v = (t * 440.0 * std::f32::consts::TAU).sin() * 0.5;
                [v, v]
            })
            .collect()
    }

    /// The decoder the hub's client ends up using, in miniature: same
    /// parameters the desktop app builds for stereo.
    struct Decoder(*mut OpusMSDecoder);

    impl Decoder {
        fn new() -> Self {
            let mut error = 0i32;
            let mapping = [0u8, 1];
            let ptr = unsafe {
                opus_multistream_decoder_create(
                    SAMPLE_RATE as i32,
                    CHANNELS as i32,
                    1,
                    1,
                    mapping.as_ptr(),
                    &mut error,
                )
            };
            assert_eq!(error, OPUS_OK as i32, "decoder create failed");
            Self(ptr)
        }

        fn decode(&self, packet: &[u8]) -> Vec<f32> {
            let mut pcm = vec![0f32; (FRAME_SIZE * CHANNELS) as usize];
            let n = unsafe {
                opus_multistream_decode_float(
                    self.0,
                    packet.as_ptr(),
                    packet.len() as i32,
                    pcm.as_mut_ptr(),
                    FRAME_SIZE as i32,
                    0,
                )
            };
            assert!(n > 0, "decode failed: {n}");
            pcm.truncate(n as usize * CHANNELS as usize);
            pcm
        }
    }

    impl Drop for Decoder {
        fn drop(&mut self) {
            unsafe { opus_multistream_decoder_destroy(self.0) };
        }
    }

    fn peak(pcm: &[f32]) -> f32 {
        pcm.iter().fold(0f32, |acc, s| acc.max(s.abs()))
    }

    /// Silence used to be nearly free to encode, and that was a trap worth
    /// pinning down: at the old 5 ms cadence (200 packets a second) those
    /// two-byte packets came to roughly 3 kbps of perfectly valid, perfectly
    /// silent Opus, which looks to every byte counter downstream like a
    /// working stream.
    ///
    /// In-band FEC ends that signature, and the way it ends it is the point of
    /// this test. With FEC on and a loss budget of 10%, libopus switches this
    /// stream from CELT to SILK/hybrid -- SILK's FEC is the one that
    /// reconstructs a lost frame from the next -- and codes an LBRR copy in
    /// every frame. The same silence now costs about 60 bytes, roughly
    /// 48 kbps. A silent stream is no longer cheap, so byte counts that assume
    /// it is need revisiting; and the encoder really is doing what was asked.
    #[test]
    fn in_band_fec_is_what_a_silent_stream_costs() {
        let mut plain_config = config("/nonexistent");
        plain_config.fec_expected_loss = 0;
        let plain = MsEncoder::create_surround(&plain_config).expect("encoder");
        let protected = MsEncoder::create_surround(&config("/nonexistent")).expect("encoder");
        let mut buf = vec![0u8; 4000];

        // Past the encoder's warm-up, where the first packets are larger.
        for _ in 0..10 {
            plain
                .encode_float(&silence(), FRAME_SIZE, &mut buf)
                .expect("encode");
            protected
                .encode_float(&silence(), FRAME_SIZE, &mut buf)
                .expect("encode");
        }

        let unprotected_len = plain
            .encode_float(&silence(), FRAME_SIZE, &mut buf)
            .expect("encode");
        let fec_len = protected
            .encode_float(&silence(), FRAME_SIZE, &mut buf)
            .expect("encode");

        assert!(
            unprotected_len <= 8,
            "silence without FEC took {unprotected_len} bytes; the ~3kbps \
             silent-stream signature the diagnostics rely on no longer holds"
        );
        assert!(
            fec_len >= unprotected_len * 4,
            "silence under FEC took {fec_len} bytes against {unprotected_len} \
             without it; the loss budget is not buying any redundancy"
        );
        // And it stays inside the stream's own budget: 128 kbps at 100 packets
        // a second is 160 bytes a frame.
        assert!(
            fec_len <= 160,
            "a silent frame took {fec_len} bytes, past the whole stream's budget"
        );
    }

    /// The other half of the above: real audio must cost real bytes, or the
    /// test before this one would pass on a permanently broken encoder.
    #[test]
    fn a_tone_costs_more_than_silence() {
        let config = config("/nonexistent");
        // One encoder each. Opus codes a stream, not isolated frames, so
        // feeding both signals to one encoder makes every "silent" frame the
        // tail of a tone and costs it accordingly -- which is a measurement of
        // nothing.
        let quiet_encoder = MsEncoder::create_surround(&config).expect("encoder");
        let loud_encoder = MsEncoder::create_surround(&config).expect("encoder");
        let mut buf = vec![0u8; 4000];

        let mut quiet = 0;
        let mut loud = 0;
        for i in 0..40 {
            quiet += quiet_encoder
                .encode_float(&silence(), FRAME_SIZE, &mut buf)
                .expect("encode");
            loud += loud_encoder
                .encode_float(&tone(i), FRAME_SIZE, &mut buf)
                .expect("encode");
        }

        // Not the 4x it was without FEC: every frame already carries an LBRR
        // copy, so silence is no longer almost free. The signal being coded is
        // still visible in the bytes, which is what this has to catch.
        assert!(
            loud > quiet * 3 / 2,
            "a tone encoded to {loud} bytes against {quiet} for silence; the \
             encoder is not responding to its input"
        );
    }

    /// A tone goes in and comes back out, through the exact encoder the guest
    /// runs and the exact decoder parameters the desktop client builds.
    ///
    /// This is the one that would have caught a channel-mapping or sample-rate
    /// disagreement between the two ends, which no byte count can see.
    #[test]
    fn a_tone_survives_the_round_trip() {
        let config = config("/nonexistent");
        let encoder = MsEncoder::create_surround(&config).expect("encoder");
        let decoder = Decoder::new();
        let mut buf = vec![0u8; 4000];

        // Opus needs a few frames before its output is representative, so the
        // assertion is on the tail rather than the first packet.
        let mut last = Vec::new();
        for i in 0..40 {
            let len = encoder
                .encode_float(&tone(i), FRAME_SIZE, &mut buf)
                .expect("encode");
            last = decoder.decode(&buf[..len]);
        }

        assert_eq!(
            last.len(),
            (FRAME_SIZE * CHANNELS) as usize,
            "decoded frame is the wrong length"
        );
        assert!(
            peak(&last) > 0.1,
            "a 0.5-amplitude tone decoded to a peak of {:.4}",
            peak(&last)
        );
    }

    /// What actually crosses the socket is what the hub knows how to read.
    ///
    /// The hub rejects any frame whose stream type is not `STREAM_AUDIO` or
    /// whose codec is not `CODEC_OPUS`, and drops it with a warning nobody
    /// reads. This asserts the contract from the sending side.
    #[test]
    fn the_hub_receives_a_frame_it_can_parse() {
        let path = std::env::temp_dir().join(format!(
            "neswire-test-{}-{}.sock",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_file(&path);

        // Bound first: the hub binds and neswire connects, so a test that did
        // this the other way round would not be testing the real sequence.
        let listener = UnixDatagram::bind(&path).expect("bind");
        let sender = UnixDatagram::unbound().expect("socket");
        sender.connect(&path).expect("connect");

        let config = config(path.to_str().expect("utf-8 path"));
        let encoder = MsEncoder::create_surround(&config).expect("encoder");
        let start = Instant::now();
        let mut opus_buf = vec![0u8; 4000];

        send_frame(&encoder, &sender, &config, &tone(0), &start, &mut opus_buf).expect("send");

        let mut buf = vec![0u8; 65536];
        let n = listener.recv(&mut buf).expect("recv");
        let frame = decode_ipc_frame(&buf[..n]).expect("hub could not parse the frame");

        assert_eq!(frame.stream_type, STREAM_AUDIO);
        assert_eq!(frame.codec, CODEC_OPUS);
        assert!(!frame.data.is_empty(), "frame carried no payload");

        // And the payload is Opus the far end can actually decode.
        Decoder::new().decode(frame.data);

        let _ = std::fs::remove_file(&path);
    }

    /// The FEC setting is read back through Opus, not from what was written to
    /// it: the setter accepting a value says nothing about what the encoder
    /// kept, and FEC is invisible in the output until something is lost.
    #[test]
    fn the_encoder_reports_in_band_fec_enabled() {
        let encoder = MsEncoder::create_surround(&config("/nonexistent")).expect("encoder");
        assert_eq!(
            encoder.inband_fec().expect("read back"),
            1,
            "the encoder is not sending in-band FEC"
        );
        assert_eq!(
            encoder.packet_loss_perc().expect("read back"),
            10,
            "the encoder was not told how much loss to add redundancy for"
        );
    }

    /// The loss budget is not a constant inside the encoder: it is what the
    /// caller configured, and a budget of zero means FEC costs nothing.
    #[test]
    fn the_loss_budget_follows_the_configuration() {
        let mut quiet = config("/nonexistent");
        quiet.fec_expected_loss = 0;
        let encoder = MsEncoder::create_surround(&quiet).expect("encoder");
        assert_eq!(encoder.packet_loss_perc().expect("read back"), 0);
        assert_eq!(
            encoder.inband_fec().expect("read back"),
            1,
            "FEC stays on at zero expected loss, where it costs nothing"
        );

        let mut lossy = config("/nonexistent");
        lossy.fec_expected_loss = 25;
        let encoder = MsEncoder::create_surround(&lossy).expect("encoder");
        assert_eq!(encoder.packet_loss_perc().expect("read back"), 25);
    }

    fn socket_path(name: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "neswire-{}-{}-{}.sock",
            name,
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_file(&path);
        path
    }

    /// The hub parses every datagram on the audio socket, so the stream has to
    /// describe itself once and then never again -- and describe itself before
    /// there is anything to decode.
    ///
    /// The real `run` is used rather than `send_frame`, because the ordering is
    /// a property of the send loop and not of one packet.
    #[test]
    fn the_config_frame_is_sent_once_before_the_first_audio_frame() {
        let path = socket_path("config");
        let listener = UnixDatagram::bind(&path).expect("bind");

        let (tx, rx) = crossbeam_channel::bounded::<Vec<f32>>(4);
        let config = config(path.to_str().expect("utf-8 path"));
        let expected = AudioConfig::default();
        let handle = std::thread::spawn(move || run(config, rx));

        tx.send(tone(0)).expect("frame");
        drop(tx);
        handle
            .join()
            .expect("encoder thread")
            .expect("encoder ran to completion");

        let mut buf = vec![0u8; 65536];

        // First: the config, and it is the stream the defaults describe.
        let n = listener.recv(&mut buf).expect("config datagram");
        let sent = AudioConfig::decode(&buf[..n]).expect("first datagram was not an audio config");
        assert_eq!(
            sent, expected,
            "the hub was told a different stream than the encoder produces"
        );

        // Second: one Opus frame in the unchanged STREAM_AUDIO format.
        let n = listener.recv(&mut buf).expect("audio frame");
        let frame = decode_ipc_frame(&buf[..n]).expect("frame after the config");
        assert_eq!(frame.stream_type, STREAM_AUDIO);
        assert_eq!(frame.codec, CODEC_OPUS);
        Decoder::new().decode(frame.data);

        // Third: nothing. A config after the first packet would be a stream
        // changing under the hub, and more than one frame means the sender is
        // not the loop this test claims to cover.
        listener
            .set_nonblocking(true)
            .expect("non-blocking listener");
        assert_eq!(
            listener.recv(&mut buf).map_err(|e| e.kind()),
            Err(std::io::ErrorKind::WouldBlock),
            "a third datagram was sent"
        );

        let _ = std::fs::remove_file(&path);
    }

    /// A surround sink cannot be described by a stereo config, and a wrong
    /// description is worse than none: a hub would announce stereo over six
    /// channels.
    #[test]
    fn a_stream_the_config_cannot_describe_is_not_described() {
        assert!(stream_config(&config("/nonexistent")).is_some());

        for channels in [1u32, 6, 8] {
            let mut surround = config("/nonexistent");
            surround.channels = channels;
            assert!(
                stream_config(&surround).is_none(),
                "{channels} channels was described as stereo"
            );
        }
    }

    /// The duration on the wire is the one the frames take, not a second
    /// number that could drift from `frame_size`.
    #[test]
    fn the_described_duration_follows_the_frame_size() {
        for (frame_size, duration_us) in [
            (120, 2_500),
            (240, 5_000),
            (480, 10_000),
            (960, 20_000),
            (5_760, 120_000),
        ] {
            let mut c = config("/nonexistent");
            c.frame_size = frame_size;
            let stream = stream_config(&c).expect("describable frame");
            assert_eq!(stream.frame_duration_us, duration_us);
            // And the hub, sizing its buffer from that duration, gets back the
            // frame this encoder actually feeds.
            assert_eq!(stream.frame_size(), frame_size);
        }
    }

    /// A frame that is not a whole number of microseconds, or is outside the
    /// range Opus codes, describes nothing rather than something wrong.
    #[test]
    fn a_frame_that_cannot_be_described_exactly_is_not_described() {
        // 481 samples at 48 kHz is 10 020.8 us; rounding it would tell the hub
        // a frame the encoder does not produce.
        let mut ragged = config("/nonexistent");
        ragged.frame_size = 481;
        assert!(stream_config(&ragged).is_none());

        // 6 000 samples is 125 ms, past what Opus codes.
        let mut long = config("/nonexistent");
        long.frame_size = 6_000;
        assert!(stream_config(&long).is_none());

        let mut empty = config("/nonexistent");
        empty.frame_size = 0;
        assert!(stream_config(&empty).is_none());
    }

    /// The setting can say FEC and libopus still add nothing: for music the
    /// switch out of CELT only happens above 8% loss.
    #[test]
    fn redundancy_is_only_coded_above_the_silk_threshold() {
        for loss in 0..SILK_FEC_MIN_LOSS {
            assert!(
                !fec_codes_redundancy(loss),
                "{loss}% loss was claimed to code redundancy"
            );
        }
        for loss in [SILK_FEC_MIN_LOSS, 10, 25, 100] {
            assert!(
                fec_codes_redundancy(loss),
                "{loss}% loss was claimed to code no redundancy"
            );
        }
    }
}
