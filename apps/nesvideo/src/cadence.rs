//! How long each decoded frame actually stayed on screen, in refreshes.
//!
//! Every counter the client had before this one is a rate, and a rate averaged
//! over a second cannot see a hitch that lasts a fiftieth of one. Arrivals,
//! reassembly, units decoded and frames published were all steady at 60 a
//! second through a session that visibly stuttered, because a frame shown twice
//! as long as its neighbour and a frame shown for the right time are the same
//! frame to all of them.
//!
//! What separates the two is the gap between takes, measured in redraws. The
//! renderer samples a hand-off that holds one frame, once per redraw, and at
//! 60 frames a second on a 120 Hz display every gap should be exactly 2. A gap
//! of 1 and a gap of 3 next to each other is judder with nothing lost; a gap of
//! 4 is a frame destroyed at the hand-off before anything sampled it. Both are
//! invisible in a per-second average and both are what a viewer calls a hitch.
//!
//! Costs an integer per redraw and a log line a second, so it can stay on.

use std::time::{Duration, Instant};

/// Gaps at or above this are counted together. Four redraws at 120 Hz is 33 ms,
/// already a doubled frame time; beyond that the exact number says little that
/// the count does not.
const LONG_GAP: usize = 8;

pub struct Cadence {
    /// Redraws since the last one that took a new frame.
    since_frame: usize,
    /// Gap histogram, indexed by redraws; the last bucket is `LONG_GAP` or more.
    gaps: [u64; LONG_GAP + 1],
    redraws: u64,
    frames: u64,
    /// Redraws that took more than one frame, which means a present failed and
    /// the takes piled up rather than that two frames arrived at once.
    multi_takes: u64,
    /// The worst gap this interval, kept whole because the histogram's top
    /// bucket loses it.
    worst: usize,
    /// Wall-clock length of the worst gap, and when the current gap started.
    ///
    /// The redraw count alone cannot tell the two explanations apart. A supply
    /// stall — nothing decoded for 40 ms — gives a long gap whose redraws are
    /// spread across the whole 40 ms. A *render* stall gives one too, but
    /// backwards: the thread blocks, the swapchain images all come free, and
    /// when it resumes it fires several redraws back to back in under a
    /// millisecond, none of which has a new frame to take. Same count, and the
    /// fix is in a different thread. The duration separates them.
    worst_ns: u128,
    gap_started: Instant,
    since: Instant,
    /// Hand-off drops at the last report, so the line carries a rate.
    prev_dropped: u64,
}

impl Default for Cadence {
    fn default() -> Self {
        Self {
            since_frame: 0,
            gaps: [0; LONG_GAP + 1],
            redraws: 0,
            frames: 0,
            multi_takes: 0,
            worst: 0,
            worst_ns: 0,
            gap_started: Instant::now(),
            since: Instant::now(),
            prev_dropped: 0,
        }
    }
}

impl Cadence {
    const REPORT_PERIOD: Duration = Duration::from_secs(1);

    /// One redraw happened, and it took `drained` new frames.
    pub fn redraw(&mut self, drained: usize) {
        self.redraws += 1;
        self.since_frame += 1;
        if drained == 0 {
            return;
        }
        self.frames += drained as u64;
        if drained > 1 {
            self.multi_takes += 1;
        }
        let gap = self.since_frame.min(LONG_GAP);
        self.gaps[gap] += 1;
        let elapsed = self.gap_started.elapsed().as_nanos();
        if self.since_frame > self.worst
            || (self.since_frame == self.worst && elapsed > self.worst_ns)
        {
            self.worst = self.since_frame;
            self.worst_ns = elapsed;
        }
        self.gap_started = Instant::now();
        self.since_frame = 0;
    }

    /// Report if the interval is up. `dropped` is the hand-off's running total,
    /// which belongs on the same line: a frame destroyed there is exactly the
    /// frame that makes the next gap long.
    pub fn maybe_report(&mut self, dropped: u64) {
        let elapsed = self.since.elapsed();
        if elapsed < Self::REPORT_PERIOD {
            return;
        }
        let secs = elapsed.as_secs_f64();
        let mut buckets = String::new();
        for (gap, count) in self.gaps.iter().enumerate() {
            if *count == 0 {
                continue;
            }
            if !buckets.is_empty() {
                buckets.push_str(", ");
            }
            if gap == LONG_GAP {
                buckets.push_str(&format!("{LONG_GAP}+:{count}"));
            } else {
                buckets.push_str(&format!("{gap}:{count}"));
            }
        }
        if buckets.is_empty() {
            buckets.push_str("none");
        }
        tracing::trace!(
            "cadence: {:.0} redraws/s, {:.0} frames/s, gaps in redraws [{}], worst {} \
             over {:.1} ms, {} redraw(s) took more than one frame, \
             {:.0} dropped at the hand-off/s",
            self.redraws as f64 / secs,
            self.frames as f64 / secs,
            buckets,
            self.worst,
            self.worst_ns as f64 / 1_000_000.0,
            self.multi_takes,
            dropped.saturating_sub(self.prev_dropped) as f64 / secs,
        );
        self.gaps = [0; LONG_GAP + 1];
        self.redraws = 0;
        self.frames = 0;
        self.multi_takes = 0;
        self.worst = 0;
        self.worst_ns = 0;
        self.prev_dropped = dropped;
        self.since = Instant::now();
    }
}
