//! A machine-readable record of what one session's path actually did.
//!
//! The human log is where a bug is noticed; this is where a path is
//! characterised. The difference matters because the two testers who can reach
//! this client are not comparable: one sits across the room from the host on a
//! LAN, the other is a continent away behind an ISP that blocks direct IPs and
//! forces every packet through a relay. Reading two `logs.txt` side by side
//! cannot tell you whether a regression is in the code or in the weather, and
//! grepping stops scaling somewhere around the first hour of a soak.
//!
//! So each sample below is one second of wall clock written as one JSON object
//! on one line: appendable, tail-able while the session runs, and loadable by
//! anything that can read a line. Nothing is aggregated here on purpose — a
//! mean is the thing that hid the audio problem for a week, where the deficit
//! was 5 ms at p50 and 750 ms at p99 and only the tail was audible.
//!
//! The reason to carry the transport columns next to the media columns is that
//! they are the ones that make a run reproducible elsewhere. `rtt_ms`,
//! `lost_packets` and the relay/direct flag are exactly the parameters
//! `tc netem` takes, so a distribution measured here can be replayed on a LAN
//! and the replay checked against this record for agreement. A profile that
//! reproduces the p99 path on someone else's desk is worth more than any single
//! bug this session finds, because it outlives the session.
//!
//! Off unless `NESVIDEO_SESSION_RECORD` names a file, so a shipped build pays
//! for nothing.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::time::Instant;

use serde::Serialize;

/// The environment variable naming the file to append to.
pub const ENV_VAR: &str = "NESVIDEO_SESSION_RECORD";

/// One second of a session.
///
/// Every media field is a *rate* over the sample, and every transport field is
/// a level or a delta over the same window — never a since-startup total. A
/// total has to be differenced before it can be read, and differencing is
/// exactly where the audio trim counter got misread as 20-per-30-seconds when
/// it was 24 per second.
/// Per-frame render timing, collected over a sample and reported as a shape.
///
/// A mean is useless here. The complaint that started this was frames landing
/// 17 ms apart and then 22, which averages to something unremarkable; what
/// says whether pacing is working is the spread, and in particular the worst
/// case, because that is the one a person sees as a stutter.
#[derive(Debug, Default)]
pub struct RenderTiming {
    holds_ms: Vec<f64>,
    works_ms: Vec<f64>,
    intervals_ms: Vec<f64>,
    /// The refresh interval being paced against, as the render loop last saw
    /// it. Zero when the model has none, which is itself why pacing did
    /// nothing.
    refresh_ms: f64,
}

impl RenderTiming {
    /// Note one frame: how long it was held for pacing, what the work cost,
    /// and how long since the frame before it.
    /// Say what grid the pacer is aiming at, if any.
    pub fn set_refresh(&mut self, refresh_ms: f64) {
        self.refresh_ms = refresh_ms;
    }

    pub fn push(&mut self, hold_ms: f64, work_ms: f64, interval_ms: Option<f64>) {
        self.holds_ms.push(hold_ms);
        self.works_ms.push(work_ms);
        if let Some(interval) = interval_ms {
            self.intervals_ms.push(interval);
        }
        // A sample is a second; a stalled recorder must not grow without
        // bound behind it.
        const CAP: usize = 4096;
        for series in [
            &mut self.holds_ms,
            &mut self.works_ms,
            &mut self.intervals_ms,
        ] {
            if series.len() > CAP {
                series.drain(..series.len() - CAP);
            }
        }
    }

    /// The shape of what has accumulated, emptying it for the next sample.
    pub fn take(&mut self) -> RenderTimingSummary {
        let summary = RenderTimingSummary {
            hold_p50_ms: percentile(&self.holds_ms, 0.50),
            hold_p95_ms: percentile(&self.holds_ms, 0.95),
            hold_max_ms: percentile(&self.holds_ms, 1.0),
            work_p50_ms: percentile(&self.works_ms, 0.50),
            work_p95_ms: percentile(&self.works_ms, 0.95),
            interval_p50_ms: percentile(&self.intervals_ms, 0.50),
            interval_p95_ms: percentile(&self.intervals_ms, 0.95),
            interval_max_ms: percentile(&self.intervals_ms, 1.0),
            frames: self.holds_ms.len() as u32,
            refresh_ms: self.refresh_ms,
        };
        self.holds_ms.clear();
        self.works_ms.clear();
        self.intervals_ms.clear();
        summary
    }
}

/// `values` at `q`, where `q` is 0.0 to 1.0. Zero for an empty series, which
/// reads correctly as "nothing happened" in a record.
fn percentile(values: &[f64], q: f64) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let last = sorted.len() - 1;
    let index = (q.clamp(0.0, 1.0) * last as f64).round() as usize;
    sorted[index.min(last)]
}

#[derive(Debug, Default, Clone, Copy)]
pub struct RenderTimingSummary {
    pub hold_p50_ms: f64,
    pub hold_p95_ms: f64,
    pub hold_max_ms: f64,
    pub work_p50_ms: f64,
    pub work_p95_ms: f64,
    pub interval_p50_ms: f64,
    pub interval_p95_ms: f64,
    pub interval_max_ms: f64,
    pub frames: u32,
    pub refresh_ms: f64,
}

#[derive(Debug, Default, Serialize)]
pub struct Sample {
    /// Seconds since the record was opened. Relative, so two machines' records
    /// can be lined up on an event rather than on clocks nobody synchronised.
    pub t: f64,
    /// Length of this sample in seconds. Nominally 1.0; worth recording because
    /// a receive loop that stalled produces a long sample, and a rate computed
    /// over an unknown window is a rate you cannot trust.
    pub dt: f64,

    // ---- transport: what the path did ----
    /// Which paths are open: `"direct"`, `"relay"`, `"both"`, `"none"`.
    pub path: &'static str,
    /// Which path the media is actually going over right now — the one the
    /// numbers below describe. Holepunching can leave a direct path open
    /// beside the relay long before anything is sent on it, so `path` saying
    /// "both" says nothing about which one is carrying the stream, and a
    /// switch between them mid-session is invisible in that column. This is
    /// the one to read.
    pub selected: &'static str,
    /// How many paths are open, so a switch shows up as a change in the set
    /// rather than only in `selected`.
    pub open_paths: usize,
    /// Round-trip time on the selected path, milliseconds.
    pub rtt_ms: f64,
    /// Packets QUIC considered lost on the selected path during this sample.
    pub lost_packets: u64,
    /// Congestion window on the selected path, bytes. A window that collapses
    /// and stays collapsed is a different fault from one that saws.
    pub cwnd: u64,
    /// Congestion events on the selected path during this sample.
    pub congestion_events: u64,
    /// Largest UDP payload the path currently supports. A relay hop can lower
    /// it, which changes how many fragments every frame becomes.
    pub mtu: u16,
    /// UDP datagrams received on the selected path during this sample.
    pub udp_rx: u64,

    // ---- video: what survived to the decoder ----
    pub video_frames: f64,
    pub video_released: f64,
    /// A fragment never came — loss on the wire.
    pub video_incomplete: f64,
    /// A gap this side gave up waiting on — our patience, not the wire.
    /// Separated from `video_incomplete` because only one of them is ours to
    /// fix, and `reorder_tolerance` is the knob that moves it.
    pub video_skipped: f64,
    pub video_stale: f64,
    pub video_duplicate: f64,
    /// Frames that arrived whole on a reliable stream. Keyframes take that
    /// path, so under a steady stream this tracks the keyframe interval — and
    /// a spike in it means something upstream is being asked to start over.
    pub video_reliable: f64,
    pub video_late_keyframes: f64,
    /// Separate skip events per second, and the average and largest jump each
    /// one took. `video_skipped / video_skip_events` is the number that says
    /// whether the sequence pointer is running away from the stream.
    pub video_skip_events: f64,
    pub video_skip_by_keyframe: f64,
    pub video_skip_max_jump: u64,
    /// Frames the path never delivered a single fragment of. The real loss
    /// figure for video: neither `video_incomplete` nor `lost_packets` can see
    /// these, the first because a frame that never starts never becomes a
    /// partial, the second because media rides on datagrams QUIC does not
    /// track.
    pub video_never_arrived: f64,
    /// Frames we were holding and dropped anyway, because the gap in front of
    /// them ran out of patience. Ours, not the path's — and the number
    /// `reorder_tolerance` actually moves.
    pub video_discarded_held: f64,
    /// Coded frames dropped because the decode channel was full. The expensive
    /// kind: nothing on the wire went missing, so no transport counter shows
    /// it, and the picture stays broken until the next keyframe.
    pub video_dropped: f64,

    // ---- audio: the half that must not break ----
    pub audio_packets: f64,
    /// Milliseconds of audio that arrived per second of wall clock. The test
    /// for jitter against rate mismatch: a buffer absorbs the first and can
    /// never absorb the second, so this deciding which we have decides whether
    /// any amount of buffering is worth adding.
    pub audio_ms_per_s: f64,
    pub audio_released: f64,
    pub audio_incomplete: f64,
    pub audio_skipped: f64,
    pub audio_stale: f64,
    pub audio_duplicate: f64,
    pub audio_dropped: f64,
    /// Lost audio packets concealed by the decoder, from sequence gaps.
    pub audio_concealed: f64,
    /// The longest the receiver went without an audio datagram this second.
    ///
    /// What the playback cushion has to cover, and so what decides how deep
    /// it must be: a packet is due every 10 ms, and any gap past that is time
    /// the sound card plays out of the buffer with nothing coming in.
    pub audio_gap_max_ms: f64,

    // ---- the sender's own view, as it reports it ----
    /// These arrive on the hub's stats stream every second and were being
    /// decoded and thrown away. Recording them next to what actually arrived
    /// closes the loop without touching the host: the encoder says what it
    /// produced, the hub says what it handed to QUIC, and the columns above say
    /// what came out the other end. Two of those three disagreeing localises
    /// the fault to one hop.
    ///
    /// Frames per second the encoder produced.
    pub hub_encode_fps: u32,
    /// Frames the encoder dropped before they ever reached the wire. Loss that
    /// no transport counter at either end can see.
    pub hub_encode_dropped: u32,
    /// Milliseconds the encoder spent on a frame.
    pub hub_encode_ms: f32,
    /// Video bitrate the hub measured itself handing to QUIC, in *bits* per
    /// second. Named for what it carries: it was called `kbps` while holding
    /// bits, which reads correct and is wrong by a thousand.
    pub hub_video_bps: u32,
    /// What the hub's controller is asking the encoder for, in kbps, and why.
    ///
    /// Without these a record shows the rate that came out and not the
    /// decision behind it, so a controller climbing into a path it is already
    /// overrunning is indistinguishable from an encoder ignoring its target.
    pub hub_target_kbps: u32,
    pub hub_reason: u8,
    /// Milliseconds of video sitting in the hub's send queue.
    ///
    /// The number whose absence made the first bad session unreadable: every
    /// frame arrived, nothing was lost, and the picture was still seconds old,
    /// because the excess was queued rather than dropped. Near zero is the
    /// only good value.
    pub hub_backlog_ms: u16,
    /// Milliseconds the hub's writer loop spent inside `send_frame`.
    ///
    /// The discriminator for the 4 MiB buffer. `send_datagram` queues rather
    /// than blocks, so if this stays near zero while frames arrive seconds
    /// late, the frames are sitting in that buffer and nothing is being
    /// dropped. If it climbs, the send itself is the bottleneck. One number,
    /// two very different faults.
    pub hub_relay_ms: f32,

    /// How late video frames arrived, against the best this path has managed,
    /// in milliseconds. The variation a playout buffer would have to absorb --
    /// a constant delay, however large, needs no buffer at all.
    pub arrival_p50_ms: u16,
    pub arrival_p95_ms: u16,
    pub arrival_max_ms: u16,
    /// What the *sender* spent on those frames before the network saw them,
    /// reported by the hub over the same second.
    ///
    /// Beside the three above on purpose. Lateness caused by a stalled encoder
    /// and lateness caused by a jittery path look identical from the receiving
    /// end, and only one of them is worth buying latency to hide.
    pub pipeline_p50_ms: u16,
    pub pipeline_p95_ms: u16,
    pub pipeline_max_ms: u16,
    /// Clients the hub thinks it is serving. A second viewer doubles the
    /// egress and is worth ruling out.
    pub hub_clients: u8,

    // ---- what this end did with the frames, per frame ----
    /// Frames drawn during this sample.
    pub render_frames: u32,
    /// How long frames were held to land them on a refresh. Zero when not
    /// pacing. A hold approaching the refresh interval means the reservation
    /// is too big, since aligning to a grid can never need a whole period.
    pub render_hold_p50_ms: f64,
    pub render_hold_p95_ms: f64,
    pub render_hold_max_ms: f64,
    /// What drawing actually cost, waiting excluded.
    pub render_work_p50_ms: f64,
    pub render_work_p95_ms: f64,
    /// Time between consecutive frames reaching the screen. The question the
    /// whole pacing argument turns on: a mean near the stream period says
    /// nothing, and a p95 well above it is the stutter.
    pub render_interval_p50_ms: f64,
    pub render_interval_p95_ms: f64,
    pub render_interval_max_ms: f64,
    /// Whether pacing was on, so the three cases can be told apart without
    /// remembering which file was which.
    pub render_paced: bool,
    /// The refresh interval being paced against, milliseconds. Zero when the
    /// model has none, which is itself the reason pacing did nothing.
    pub render_refresh_ms: f64,
}

/// An open record, or nothing at all when the environment variable is unset.
pub struct SessionRecord {
    writer: BufWriter<File>,
    started: Instant,
}

impl SessionRecord {
    /// Open the file named by `NESVIDEO_SESSION_RECORD`, appending if it
    /// exists so a crash-and-restart does not silently discard the run before
    /// it. A path that cannot be opened is reported and then ignored: a
    /// diagnostic that refuses to start the session it was meant to diagnose
    /// would be worse than no diagnostic.
    pub fn open() -> Option<Self> {
        let path = std::env::var(ENV_VAR).ok()?;
        match File::options().create(true).append(true).open(&path) {
            Ok(file) => {
                tracing::info!("session record: appending to {path}");
                Some(Self {
                    writer: BufWriter::new(file),
                    started: Instant::now(),
                })
            }
            Err(e) => {
                tracing::error!("session record: cannot open {path}: {e}");
                None
            }
        }
    }

    /// Seconds since this record was opened, for stamping a sample.
    pub fn elapsed(&self) -> f64 {
        self.started.elapsed().as_secs_f64()
    }

    /// Append one sample and flush it.
    ///
    /// Flushed every time on purpose. These records are read while the session
    /// is still running — and the sessions worth reading are the ones that end
    /// by being force-quit, which is precisely when a buffer's last few seconds
    /// would be lost. One line a second is not a write rate worth optimising.
    pub fn write(&mut self, sample: &Sample) {
        match serde_json::to_string(sample) {
            Ok(line) => {
                if let Err(e) = writeln!(self.writer, "{line}") {
                    tracing::warn!("session record: write failed: {e}");
                    return;
                }
                if let Err(e) = self.writer.flush() {
                    tracing::warn!("session record: flush failed: {e}");
                }
            }
            Err(e) => tracing::warn!("session record: serialise failed: {e}"),
        }
    }
}

/// What the connection's open paths look like right now.
///
/// Reported as a snapshot rather than watched for events because the record is
/// sampled on a fixed cadence anyway, and a path that flaps faster than the
/// sample is visible as a `path` column that changes between lines — which is
/// the observation worth having.
#[derive(Debug, Default, Clone, Copy)]
pub struct PathSnapshot {
    pub kind: &'static str,
    pub selected: &'static str,
    pub open_paths: usize,
    pub rtt_ms: f64,
    pub lost_packets: u64,
    pub cwnd: u64,
    pub congestion_events: u64,
    pub mtu: u16,
    pub udp_rx: u64,
}

impl PathSnapshot {
    /// Read the selected path's statistics off a live connection.
    ///
    /// `kind` describes every open path, while the numbers come from the
    /// selected one: holepunching can leave a direct path open beside the relay
    /// long before anything is sent over it, so "a direct path exists" and
    /// "media is going direct" are different claims and the record should not
    /// conflate them.
    pub fn sample(conn: &iroh::endpoint::Connection) -> Self {
        let paths = conn.paths();

        let mut any_relay = false;
        let mut any_direct = false;
        let mut selected = None;
        for path in paths.iter() {
            if path.is_relay() {
                any_relay = true;
            }
            if path.is_ip() {
                any_direct = true;
            }
            if path.is_selected() {
                selected = Some((
                    path.stats(),
                    if path.is_relay() { "relay" } else { "direct" },
                ));
            }
        }

        let kind = match (any_direct, any_relay) {
            (true, true) => "both",
            (true, false) => "direct",
            (false, true) => "relay",
            (false, false) => "none",
        };

        let open_paths = paths.len();

        let Some((stats, selected_kind)) = selected else {
            return Self {
                kind,
                selected: "none",
                open_paths,
                ..Default::default()
            };
        };

        Self {
            kind,
            selected: selected_kind,
            open_paths,
            rtt_ms: stats.rtt.as_secs_f64() * 1000.0,
            lost_packets: stats.lost_packets,
            cwnd: stats.cwnd,
            congestion_events: stats.congestion_events,
            mtu: stats.current_mtu,
            udp_rx: stats.udp_rx.datagrams,
        }
    }
}

#[cfg(test)]
mod render_timing_tests {
    use super::{RenderTiming, percentile};

    #[test]
    fn an_empty_series_is_zero_rather_than_a_panic() {
        assert_eq!(percentile(&[], 0.5), 0.0);
        assert_eq!(percentile(&[], 1.0), 0.0);
    }

    #[test]
    fn percentiles_are_taken_from_the_sorted_series() {
        let values = [5.0, 1.0, 4.0, 2.0, 3.0];
        assert_eq!(percentile(&values, 0.0), 1.0);
        assert_eq!(percentile(&values, 0.5), 3.0);
        assert_eq!(percentile(&values, 1.0), 5.0);
    }

    /// The reason this records a spread rather than a mean: frames landing
    /// 17 ms apart and then 25 average to something unremarkable, and the 25
    /// is the one a person sees.
    #[test]
    fn the_spread_survives_where_a_mean_would_not() {
        let mut t = RenderTiming::default();
        for interval in [16.7, 16.7, 16.7, 16.7, 16.7, 16.7, 16.7, 25.0] {
            t.push(0.0, 0.5, Some(interval));
        }
        let summary = t.take();
        assert_eq!(summary.interval_p50_ms, 16.7);
        assert_eq!(summary.interval_max_ms, 25.0);
        assert_eq!(summary.frames, 8);
    }

    /// A sample is a second and the next one starts empty, or every line
    /// would describe the whole session up to that point.
    #[test]
    fn taking_a_summary_clears_it_for_the_next_second() {
        let mut t = RenderTiming::default();
        t.push(1.0, 2.0, Some(16.0));
        assert_eq!(t.take().frames, 1);
        let empty = t.take();
        assert_eq!(empty.frames, 0);
        assert_eq!(empty.hold_max_ms, 0.0);
    }

    /// The grid is a property of the display, not of the frames, so it
    /// survives a drain: a record whose refresh column emptied every second
    /// would read as the model losing the display.
    #[test]
    fn the_refresh_interval_is_not_cleared_with_the_frames() {
        let mut t = RenderTiming::default();
        t.set_refresh(8.33);
        t.push(0.0, 0.5, Some(16.7));
        assert_eq!(t.take().refresh_ms, 8.33);
        assert_eq!(t.take().refresh_ms, 8.33);
    }

    /// A frame with no predecessor has no interval, and inventing one would
    /// put a zero in the series that reads as a frame arriving instantly.
    #[test]
    fn a_first_frame_contributes_no_interval() {
        let mut t = RenderTiming::default();
        t.push(0.0, 0.5, None);
        t.push(0.0, 0.5, Some(16.7));
        let summary = t.take();
        assert_eq!(summary.frames, 2, "both frames counted");
        assert_eq!(summary.interval_p50_ms, 16.7, "one interval, not two");
    }
}
