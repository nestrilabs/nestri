//! Reading back what the decode chain actually produced.
//!
//! A diagnostic, off unless `NESTRI_SIGNAL_PROBE=1` asks for it. The host has
//! the same thing the other way round: `NESCAPTURE_FP16_PROBE` answers what
//! went into the encoder, this answers what came out of the decoder, and
//! between them a colour complaint lands on one side or the other instead of
//! being argued about.
//!
//! It stalls the device to read a frame, so it samples rarely and stops.

use nesrecon::{SignalStats, pq_to_nits};

/// How many frames apart the samples are.
///
/// Spread out for the same reason the host's probe is: the first frames of a
/// session are a loading screen, and a picture with nothing in it says nothing
/// about where the black level sits.
///
/// It does not stop. The question this answers is usually asked about a
/// particular thing on screen -- this menu, in that mode -- and a probe that
/// had given up by the time the screen was reached would answer about
/// something else. The flag has to be asked for, and every sample says what it
/// is, so a session left running with it on is noisy rather than surprising.
const EVERY: u64 = 180;

pub struct SignalProbe {
    wanted: bool,
    frames: u64,
    taken: u64,
}

impl SignalProbe {
    pub fn from_env() -> Self {
        let wanted = std::env::var("NESTRI_SIGNAL_PROBE").as_deref() == Ok("1");
        if wanted {
            tracing::info!(
                "signal probe on: reading a frame back every {EVERY} frames, which stalls the device each time"
            );
        }
        Self {
            wanted,
            frames: 0,
            taken: 0,
        }
    }

    /// Whether this frame is one to sample.
    ///
    /// Split from the sampling so the schedule is testable without a device.
    fn due(&self) -> bool {
        self.wanted && self.frames.is_multiple_of(EVERY)
    }

    pub fn maybe_sample(&mut self, renderer: &nesrecon::Reconstructor) {
        if !self.wanted {
            return;
        }
        let due = self.due();
        self.frames += 1;
        if !due {
            return;
        }
        let Some(stats) = renderer.probe_signal() else {
            return;
        };
        self.taken += 1;
        let (space, range, from_stream, layout) = renderer.colour_applied();
        report(self.taken, space, range, from_stream, layout, stats);
    }
}

/// Say what the sample found, in the units the question was asked in.
///
/// PQ code values mean nothing to read; the nits they decode to are the whole
/// point, because a black level is a brightness and either the stream carries
/// one or it does not.
fn report(
    sample: u64,
    space: nesrecon::ColourSpace,
    range: nesrecon::ColourRange,
    from_stream: bool,
    layout: nesrecon::SampleLayout,
    stats: SignalStats,
) {
    let read_as = if from_stream {
        "from stream"
    } else {
        "assumed"
    };
    if space == nesrecon::ColourSpace::Hdr2100Pq {
        tracing::info!(
            "signal probe {sample}: PQ min {:.4} ({:.3} nits), p1 {:.4} ({:.3} nits), median {:.4} ({:.1} nits), p99 {:.4} ({:.0} nits), max {:.4} ({:.0} nits); {:?} {range:?} ({read_as}), {}-bit",
            stats.min,
            pq_to_nits(stats.min),
            stats.p1,
            pq_to_nits(stats.p1),
            stats.median,
            pq_to_nits(stats.median),
            stats.p99,
            pq_to_nits(stats.p99),
            stats.max,
            pq_to_nits(stats.max),
            space,
            layout.bit_depth,
        );
    } else {
        tracing::info!(
            "signal probe {sample}: min {:.4}, p1 {:.4}, median {:.4}, p99 {:.4}, max {:.4}; {space:?} {range:?} ({read_as}), {}-bit",
            stats.min,
            stats.p1,
            stats.median,
            stats.p99,
            stats.max,
            layout.bit_depth,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{EVERY, SignalProbe};

    fn probe() -> SignalProbe {
        SignalProbe {
            wanted: true,
            frames: 0,
            taken: 0,
        }
    }

    /// Off unless asked for. It stalls the device, so a session that did not
    /// ask must never pay for it.
    #[test]
    fn nothing_happens_unless_it_was_asked_for() {
        let mut p = probe();
        p.wanted = false;
        assert!(!p.due());
    }

    /// Samples are spread out, because the first frames of a session are a
    /// loading screen and say nothing about the black level.
    #[test]
    fn samples_are_spread_across_the_session() {
        let mut p = probe();
        assert!(p.due());
        p.frames = 1;
        assert!(!p.due());
        p.frames = EVERY;
        assert!(p.due());
    }

    /// Sampling does not stop while the flag is on. The question is usually
    /// asked about a particular thing on screen, and a probe that had given up
    /// before that screen was reached would answer about something else.
    #[test]
    fn sampling_continues_for_as_long_as_it_was_asked_for() {
        let mut p = probe();
        p.taken = 10_000;
        p.frames = EVERY * 10_000;
        assert!(p.due());
    }
}
