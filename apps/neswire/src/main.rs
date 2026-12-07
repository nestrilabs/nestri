mod encoder;
mod sink;

use clap::Parser;

use nesprotocol::audio_ipc::SAMPLE_RATE;

/// Opus codes whole frames of 2.5, 5, 10, 20, 40, 60, 80, 100 or 120 ms.
///
/// The flag counts whole milliseconds, so 2.5 ms is not expressible and 5 ms
/// is the shortest accepted value. Anything else is refused here rather than
/// handed to an encoder that would reject the frame with `OPUS_BAD_ARG`.
fn opus_frame_duration_ms(text: &str) -> Result<u32, String> {
    let ms: u32 = text
        .parse()
        .map_err(|_| format!("{text:?} is not a whole number of milliseconds"))?;
    if matches!(ms, 5 | 10 | 20 | 40 | 60 | 80 | 100 | 120) {
        Ok(ms)
    } else {
        Err(format!(
            "{ms} ms is not an Opus frame duration (5, 10, 20, 40, 60, 80, 100 or 120)"
        ))
    }
}

#[derive(Parser, Debug)]
struct Args {
    /// Path for the audio IPC socket (neswire → neshub)
    #[arg(
        long,
        env = "NESWIRE_IPC_PATH",
        default_value = "/tmp/nestri-audio.sock"
    )]
    ipc_path: String,

    /// Output channels: 2, 6, or 8
    #[arg(long, env = "NESWIRE_CHANNELS", default_value_t = 2)]
    channels: u32,

    /// Packet duration in ms: 10 ms is Opus's sweet spot for latency, and the
    /// duration every v4 client is told to expect.
    #[arg(
        long,
        env = "NESWIRE_PACKET_DURATION_MS",
        default_value_t = 10,
        value_parser = opus_frame_duration_ms
    )]
    packet_duration_ms: u32,

    /// Bitrate per channel in kbps. 64 per channel is 128 kbps in total for
    /// stereo, which is what a v4 client is told.
    #[arg(long, env = "NESWIRE_BITRATE_PER_CHANNEL", default_value_t = 64)]
    bitrate_per_channel: u32,

    /// Packet loss to optimise in-band FEC for, in percent
    #[arg(
        long,
        env = "NESWIRE_FEC_EXPECTED_LOSS",
        default_value_t = 10,
        value_parser = clap::value_parser!(u8).range(0..=100)
    )]
    fec_expected_loss: u8,
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let args = Args::parse();

    let frame_size = (SAMPLE_RATE * args.packet_duration_ms) / 1000;

    let (tx, rx) = crossbeam_channel::bounded::<Vec<f32>>(256);

    let encoder_config = encoder::EncoderConfig {
        channels: args.channels,
        sample_rate: SAMPLE_RATE,
        frame_size,
        ipc_path: args.ipc_path,
        bitrate_per_channel: args.bitrate_per_channel,
        fec_expected_loss: args.fec_expected_loss,
    };

    std::thread::spawn(move || {
        if let Err(e) = encoder::run(encoder_config, rx) {
            tracing::error!("encoder thread died: {e:#}");
        }
    });

    sink::run(SAMPLE_RATE, args.channels, frame_size, tx)?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Args, opus_frame_duration_ms};
    use clap::Parser;

    /// Every duration Opus codes is accepted, 2.5 ms cannot be expressed in
    /// whole milliseconds, and nothing outside 5-120 ms survives.
    #[test]
    fn only_opus_frame_durations_are_accepted() {
        for ms in [5, 10, 20, 40, 60, 80, 100, 120] {
            assert_eq!(opus_frame_duration_ms(&ms.to_string()), Ok(ms));
        }
        for text in ["0", "1", "2", "3", "4", "7", "9", "121", "240"] {
            assert!(
                opus_frame_duration_ms(text).is_err(),
                "{text} ms was accepted as an Opus frame duration"
            );
        }
        assert!(opus_frame_duration_ms("ten").is_err());
    }

    /// The loss budget is a percentage, and Opus refuses anything outside
    /// 0-100: the CLI has to refuse it before the encoder is built.
    #[test]
    fn the_loss_budget_is_a_percentage_the_cli_enforces() {
        for loss in ["0", "10", "100"] {
            assert!(
                Args::try_parse_from(["neswire", "--fec-expected-loss", loss]).is_ok(),
                "{loss} was refused"
            );
        }
        for loss in ["101", "255", "-1"] {
            assert!(
                Args::try_parse_from(["neswire", "--fec-expected-loss", loss]).is_err(),
                "{loss} was accepted as a loss percentage"
            );
        }
    }

    /// And a frame duration that Opus cannot code never reaches the encoder
    /// through the CLI either.
    #[test]
    fn the_cli_refuses_a_frame_duration_opus_cannot_code() {
        assert!(Args::try_parse_from(["neswire", "--packet-duration-ms", "10"]).is_ok());
        for ms in ["4", "7", "121"] {
            assert!(
                Args::try_parse_from(["neswire", "--packet-duration-ms", ms]).is_err(),
                "{ms} ms was accepted"
            );
        }
    }
}
