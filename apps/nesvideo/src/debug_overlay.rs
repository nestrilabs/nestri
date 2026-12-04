use nespaint::Rgba;

use crate::ui::{Ctx, RichText};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

use nesprotocol::pyrowave::{CHROMA_420, CHROMA_444};
use nesprotocol::{
    CODEC_AV1, CODEC_H264, CODEC_H265, CODEC_PYROWAVE, ControlMode, DEPTH_8, DEPTH_10, RC_CBR,
    RC_CQP, encode_control_mode, encode_encode_settings,
};
use nesrecon::PassType;

enum PassAction {
    Add(PassType),
    Remove(usize),
    Move(usize, i32),
    Toggle(usize),
    SetParam(usize, String, f64),
}

/// What the convert pass is applying to the pictures on screen.
///
/// Worth showing next to the codec because every one of these is negotiated or
/// inferred rather than fixed, and when a picture looks wrong the answer is
/// usually one of them rather than the codec.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamColour {
    pub bit_depth: u8,
    /// True for full range, false for limited.
    pub full_range: bool,
    /// Whether the range above was read from the bitstream or assumed.
    pub range_known: bool,
    /// True for BT.2100 PQ, false for BT.709.
    pub hdr: bool,
}

impl StreamColour {
    fn range_label(self) -> String {
        let name = if self.full_range { "full" } else { "limited" };
        if self.range_known {
            name.to_string()
        } else {
            // Said rather than hidden: nothing reads `video_full_range_flag`
            // yet, and a limited-range stream shown as full looks washed out
            // with no other clue as to why.
            std::format!("{name} (assumed)")
        }
    }
}

/// How much of the overlay is on screen, and who the input belongs to.
///
/// Two separate questions, which is why this is not a bool. Something being
/// drawn does not mean it wants the keyboard: the stats bar is a read-only
/// strip and the session carries on being played underneath it. Collapsing
/// the two is how a panel ends up drawn over a game that still has the pointer
/// grabbed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OverlayMode {
    #[default]
    Off,
    /// One fixed strip along the top. Nothing to click, so the game keeps the
    /// keyboard and the pointer.
    Stats,
    /// Every panel, movable and interactive. Takes the keyboard and releases
    /// the pointer, because both belong to whoever is reading it.
    Full,
}

impl OverlayMode {
    /// Whether anything is drawn, and so whether the overlay runs at all.
    pub fn draws(self) -> bool {
        self != OverlayMode::Off
    }

    /// Whether the overlay owns the keyboard and the pointer.
    pub fn takes_input(self) -> bool {
        self == OverlayMode::Full
    }

    /// The next mode in the cycle: off, a glance, everything, off.
    pub fn next(self) -> Self {
        match self {
            OverlayMode::Off => OverlayMode::Stats,
            OverlayMode::Stats => OverlayMode::Full,
            OverlayMode::Full => OverlayMode::Off,
        }
    }
}

pub struct DebugOverlay {
    pub mode: OverlayMode,
    /// The control menu's lines, when a presenter has the local menu open.
    ///
    /// The presenter owns the state machine; this overlay only draws the text
    /// it builds. It is always local UI -- showing or hiding it sends nothing
    /// to the host.
    pub control: Option<String>,
    /// Whether this session was started from the host list and can be left
    /// back to it, which puts a button for that at the top of the panel.
    pub can_leave: bool,
    /// Set by that button; the app takes it and leaves.
    pub leave_requested: bool,
    pub decode_fps: f64,
    /// Access units the decoder has taken but not yet produced a frame from.
    ///
    /// Pure decoder latency, in frames: how far behind its input the decoder's
    /// output runs. Everything else on this panel is throughput; this is the
    /// one number that is latency, and at 60 fps each frame here is ~16.7 ms
    /// the stream can never get back.
    pub decoder_held: u64,
    /// Frames published to the renderer and never shown, because a newer one
    /// replaced them. Expected under load on a live session; zero is not a
    /// goal, but a rising count is where latency and smoothness go.
    pub frames_dropped: u64,
    /// The display's refresh period as the driver reports it, in milliseconds.
    /// `None` without `VK_EXT_present_timing`, or before it has answered.
    pub refresh_ms: Option<f64>,
    /// Milliseconds from the last frame's scanout to now — a real photon time,
    /// not a poll time. `None` until the model has a phase.
    pub since_scanout_ms: Option<f64>,
    pub render_fps: f64,
    pub stream_codec: Option<String>,
    /// How the pictures being shown are actually being read: bit depth,
    /// matrix, range, and whether the range was read from the stream or
    /// assumed. `None` before anything has been decoded.
    pub stream_colour: Option<StreamColour>,
    /// What this client probed itself as able to decode, per codec.
    pub decode_support: Option<String>,
    /// The last second of the path as this end measured it.
    pub link: nesclient::LinkSecond,
    /// PyroWave frames arriving, per second.
    pub pyrowave: nesclient::PyroRx,
    /// Where the last frame's time went, split into waiting and working.
    pub phases: nesrecon::RenderPhases,
    /// How long the last frame was held to land it on a refresh, and what the
    /// pacer reserved for the work. Zero when not pacing.
    pub pacing_hold_ms: f64,
    pub pacing_budget_ms: f64,
    /// Whether frames are paced, and the present mode that decided it.
    pub pacing_on: bool,
    pub present_mode: &'static str,
    pub stream_width: u32,
    pub stream_height: u32,
    pub last_render_ms: f64,
    pub cursor_x: f32,
    pub cursor_y: f32,
    pub cursor_visible: bool,
    pub nescope_fps: u8,
    pub nescope_frames: u32,
    pub nescapture_fps: u8,
    pub nescapture_encode_ms: f32,
    pub nescapture_dropped: u32,
    pub hub_clients: u8,
    pub hub_bitrate_bps: u32,
    pub hub_relay_ms: f32,
    pub capture_ms: f32,
    pub present_attempts: u32,
    pub capture_attempts: u32,
    pub audio_bitrate_kbps: u32,
    pub audio_channels: u8,
    /// What the hub's video bitrate is made of, when it is new enough to say.
    ///
    /// The split is the point. One total cannot tell an encoder ignoring its
    /// bitrate target from a stream that is nearly all keyframes, and those have
    /// opposite fixes -- which is why a session overshooting tenfold stayed
    /// ambiguous for weeks.
    pub video: Option<nesprotocol::stats::VideoBreakdown>,
    /// The ceiling this client is asking the controller to work within.
    pub ceiling_kbps: u32,
    /// Whether this client has taken the bitrate off the controller.
    pub manual_control: bool,
    /// Set while the selector shows something the hub has not been told yet.
    ///
    /// The hub is the authority on which mode is in force, and the panel
    /// follows it -- but it is told only when Apply is pressed, and it reports
    /// once a second. Following it unconditionally meant a mode chosen by hand
    /// was overwritten within the second, before it could be applied, so the
    /// control could not be used at all: it moved and then moved back on its
    /// own.
    mode_unapplied: bool,
    /// How late video frames arrived against the best this path has managed.
    pub arrival_p50_ms: u16,
    pub arrival_p95_ms: u16,
    pub arrival_max_ms: u16,
    pub deblock_on: bool,
    pub deband_on: bool,
    pub cas_on: bool,
    pub easu_on: bool,
    pub deblock_ms: f64,
    pub deband_ms: f64,
    pub easu_ms: f64,
    pub cas_ms: f64,
    pub decode_ms: f64,
    // Datagram reassembly (video)
    pub frames_skipped: u64,
    pub frames_incomplete: u64,
    pub stale_fragments: u64,
    decode_frame_count: u64,
    render_frame_count: u64,
    last_decode_fps_update: Instant,
    last_render_fps_update: Instant,
    last_frame_time: Instant,
    frame_times: Vec<f64>,
    // Encoder panel UI state
    encoder_codec: u8,
    encoder_rc_mode: u8,
    encoder_value: u32,
    encoder_depth: u8,
    /// PyroWave's chroma format, one of `CHROMA_*`.
    encoder_chroma: u8,
}

/// Why the hub's controller chose the target it did.
///
/// Mirrors the discriminants of `neshub`'s `control::Reason`. A number rather
/// than a string on the wire because this is sent every second; an unknown one
/// is shown as itself rather than guessed at, so a newer hub talking to an older
/// client degrades to a number instead of a wrong word.
/// Decide what the mode selector should show, given what the hub reports.
///
/// Returns the mode to display and whether a choice is still waiting to be
/// applied. Three rules, and the middle one is the fix:
///
///  - Nothing waiting: follow the hub, which is the authority.
///  - Something waiting: keep showing it, because the hub has not been asked
///    yet and so cannot be disagreeing -- it is answering an older question.
///  - Something waiting that the hub now agrees with: stop waiting, and follow
///    it again. Without this the panel would stop following the hub for the
///    rest of the session after any unapplied click.
fn reconcile_mode(local: bool, hub: bool, unapplied: bool) -> (bool, bool) {
    if !unapplied {
        return (hub, false);
    }
    if hub == local {
        return (hub, false);
    }
    (local, true)
}

fn reason_name(reason: u8) -> String {
    match reason {
        0 => "congested".into(),
        1 => "holding".into(),
        2 => "climbing".into(),
        3 => "no reports, using path".into(),
        4 => "no reports, no path".into(),
        5 => "manual".into(),
        6 => "constant quality".into(),
        7 => "no clients".into(),
        8 => "hub withheld frames".into(),
        9 => "send queue backed up".into(),
        other => format!("reason {other}"),
    }
}

impl DebugOverlay {
    pub fn new() -> Self {
        Self {
            mode: OverlayMode::default(),
            control: None,
            can_leave: false,
            leave_requested: false,
            decode_fps: 0.0,
            decoder_held: 0,
            frames_dropped: 0,
            refresh_ms: None,
            since_scanout_ms: None,
            render_fps: 0.0,
            stream_codec: None,
            stream_colour: None,
            decode_support: None,
            link: nesclient::LinkSecond::default(),
            pyrowave: nesclient::PyroRx::default(),
            phases: nesrecon::RenderPhases::default(),
            pacing_hold_ms: 0.0,
            pacing_budget_ms: 0.0,
            pacing_on: false,
            present_mode: "?",
            frames_skipped: 0,
            frames_incomplete: 0,
            stale_fragments: 0,
            stream_width: 0,
            stream_height: 0,
            last_render_ms: 0.0,
            cursor_x: 0.0,
            cursor_y: 0.0,
            cursor_visible: false,
            nescope_fps: 0,
            nescope_frames: 0,
            nescapture_fps: 0,
            nescapture_encode_ms: 0.0,
            nescapture_dropped: 0,
            hub_clients: 0,
            hub_bitrate_bps: 0,
            hub_relay_ms: 0.0,
            capture_ms: 0.0,
            present_attempts: 0,
            capture_attempts: 0,
            audio_bitrate_kbps: 0,
            video: None,
            // Zero means "no opinion, keep whatever the box was given" on the
            // wire, and here it also means the slider has not been touched yet,
            // so the first stats packet adopts the hub's ceiling rather than
            // overriding it with a default this client invented.
            ceiling_kbps: 0,
            manual_control: false,
            mode_unapplied: false,
            arrival_p50_ms: 0,
            arrival_p95_ms: 0,
            arrival_max_ms: 0,
            audio_channels: 0,
            deblock_on: false,
            deband_on: false,
            cas_on: false,
            easu_on: false,
            deblock_ms: 0.0,
            deband_ms: 0.0,
            easu_ms: 0.0,
            cas_ms: 0.0,
            decode_ms: 0.0,
            decode_frame_count: 0,
            render_frame_count: 0,
            last_decode_fps_update: Instant::now(),
            last_render_fps_update: Instant::now(),
            last_frame_time: Instant::now(),
            frame_times: Vec::with_capacity(300),
            encoder_codec: CODEC_H264,
            encoder_rc_mode: RC_CBR,
            encoder_value: 50000,
            encoder_depth: DEPTH_8,
            encoder_chroma: CHROMA_420,
        }
    }

    pub fn on_decode_frame(&mut self) {
        self.decode_frame_count += 1;
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_decode_fps_update);
        if elapsed >= Duration::from_secs(1) {
            self.decode_fps = self.decode_frame_count as f64 / elapsed.as_secs_f64();
            self.decode_frame_count = 0;
            self.last_decode_fps_update = now;
        }
    }

    pub fn on_render_frame(&mut self) {
        self.render_frame_count += 1;
        let now = Instant::now();
        let frame_dur = now.duration_since(self.last_frame_time);
        self.last_render_ms = frame_dur.as_secs_f64() * 1000.0;
        self.frame_times.push(frame_dur.as_secs_f64() * 1000.0);
        if self.frame_times.len() > 300 {
            self.frame_times.remove(0);
        }
        self.last_frame_time = now;
        let elapsed = now.duration_since(self.last_render_fps_update);
        if elapsed >= Duration::from_secs(1) {
            self.render_fps = self.render_frame_count as f64 / elapsed.as_secs_f64();
            self.render_frame_count = 0;
            self.last_render_fps_update = now;
        }
    }

    /// Datagram reassembly counters, as of the last receiver tick.
    ///
    /// Skipped and incomplete are the two worth watching: both mean frames the
    /// decoder never saw. If they climb, the reorder window is too short for the
    /// path, or the path is simply losing packets.
    /// Video arrival lateness, as of the last receiver tick.
    pub fn set_arrival_jitter(&mut self, summary: &nesprotocol::delay::DelaySummary) {
        self.arrival_p50_ms = summary.p50_ms;
        self.arrival_p95_ms = summary.p95_ms;
        self.arrival_max_ms = summary.max_ms;
    }

    pub fn set_reassembly_stats(&mut self, stats: &nesclient::ReassemblyStats) {
        self.frames_skipped = stats.skipped;
        self.frames_incomplete = stats.incomplete;
        self.stale_fragments = stats.stale_fragments;
    }

    pub fn set_pipeline_stats(&mut self, stats: &nesprotocol::stats::PipelineStats) {
        self.nescope_fps = stats.nescope_fps;
        self.nescope_frames = stats.nescope_frames;
        self.nescapture_fps = stats.nescapture_fps;
        self.nescapture_encode_ms = stats.nescapture_encode_ms;
        self.capture_ms = stats.nescapture_capture_ms;
        self.nescapture_dropped = stats.nescapture_dropped;
        self.hub_clients = stats.hub_clients;
        self.hub_bitrate_bps = stats.hub_video_mb;
        self.hub_relay_ms = stats.hub_relay_ms;
        self.present_attempts = stats.present_attempts;
        self.capture_attempts = stats.capture_attempts;
        self.audio_bitrate_kbps = stats.audio_bitrate_kbps;
        self.audio_channels = stats.audio_channels;
        self.video = stats.video;
        if let Some(v) = stats.video {
            // The hub is the authority on both. Following it here means the
            // panel shows what is actually in force rather than what this
            // client last asked for, which are not the same thing after a
            // reconnection or a second client -- except while a choice is
            // waiting to be applied, which has not been asked for yet and so
            // is not something the hub can be wrong about.
            let (manual, unapplied) =
                reconcile_mode(self.manual_control, v.manual != 0, self.mode_unapplied);
            self.manual_control = manual;
            self.mode_unapplied = unapplied;
            if self.ceiling_kbps == 0 {
                self.ceiling_kbps = v.ceiling_kbps;
            }
        }
    }

    /// One strip along the top, and nothing else.
    ///
    /// A panel rather than a window: fixed to the edge, full width, no title
    /// bar, nothing to drag and nothing to click. That is what lets the game
    /// keep the keyboard and the pointer while it is up -- a person glancing
    /// at a number should not have to take their hands off the game to do it.
    fn run_stats_bar(&self, ctx: &mut Ctx) {
        // Click-through: every pointer event belongs to the game underneath.
        ctx.top_strip(|ui| {
            ui.label(RichText::new(self.stats_line()).color(Rgba::rgb8(220, 230, 245)));
        });
    }

    /// The one line the stats bar shows.
    ///
    /// Built as a string rather than laid out directly so that what it says
    /// can be tested without a GPU, a UI context or a session.
    ///
    /// Everything here answers "is this session healthy, and if not, where is
    /// it going wrong" in one glance. Anything that only answers "why" belongs
    /// in the full overlay: this is the line someone reads mid-game.
    fn stats_line(&self) -> String {
        let mut parts: Vec<String> = Vec::new();

        // What is being sent. The matrix rather than the bit depth, because a
        // person can see the resolution and cannot see whether they are
        // getting HDR. Range appears only when it is not the usual one, so its
        // absence is the good news.
        let stream = match (&self.stream_codec, self.stream_colour) {
            (Some(codec), Some(colour)) => {
                let matrix = if colour.hdr { "BT.2020" } else { "BT.709" };
                let range = if colour.full_range { "" } else { " limited" };
                std::format!(
                    "{codec} {matrix}{range} {}x{}",
                    self.stream_width,
                    self.stream_height
                )
            }
            (Some(codec), None) => {
                std::format!("{codec} {}x{}", self.stream_width, self.stream_height)
            }
            _ => "waiting".to_string(),
        };
        parts.push(stream);

        // Mbps rather than kbps: two fewer digits each, and nobody reads the
        // last three of a bitrate at a glance.
        let target_mbps = self
            .video
            .map(|v| v.target_kbps as f64 / 1000.0)
            .unwrap_or(0.0);
        parts.push(std::format!(
            "{:.1}/{:.1} Mbps",
            self.hub_bitrate_bps as f64 / 1_000_000.0,
            target_mbps
        ));

        // All three rates, because which one is short is the whole diagnosis:
        // the game, the decoder, or the display.
        parts.push(std::format!(
            "Render {:.0}  Dec {:.0}  Game {}",
            self.render_fps,
            self.decode_fps,
            self.nescapture_fps
        ));

        parts.push(std::format!("RTT {} ms", self.link.rtt_ms));

        // Said only while it is arriving: whole and partial frames, how many of
        // the partial ones lost a critical datagram and so cannot be shown, and
        // the rate.
        let p = self.pyrowave;
        if p.whole_per_s + p.partial_per_s > 0.0 {
            parts.push(std::format!(
                "PyroWave {:.0}+{:.0} partial ({:.0} broken) fps, {:.0} Mbps",
                p.whole_per_s,
                p.partial_per_s,
                p.broken_per_s,
                p.kbps as f64 / 1000.0
            ));
        }

        match self.link.lost_percent() {
            Some(lost) => parts.push(std::format!("Lost {lost:.1}%")),
            None => parts.push("Lost -".to_string()),
        }

        // The leading indicator, and the reason this is on the bar at all: a
        // hub overrunning the path shows a flat round trip and no loss while
        // the queue in front of the client grows, because the sender's own
        // buffer absorbs the overshoot and reports success either way.
        if let Some(v) = self.video {
            parts.push(std::format!("Queue {} ms", v.backlog_ms));
            parts.push(reason_name(v.reason));
        }

        parts.join("  |  ")
    }

    pub fn run(
        &mut self,
        ctx: &mut Ctx,
        chain: Option<&mut nesrecon::PostProcessChain>,
        encode_settings_tx: Option<&mpsc::Sender<(u8, Vec<u8>)>>,
        control_mode_tx: Option<&mpsc::Sender<Vec<u8>>>,
    ) {
        match self.mode {
            OverlayMode::Off => return,
            OverlayMode::Stats => {
                self.run_stats_bar(ctx);
                return;
            }
            OverlayMode::Full => {}
        }

        let mut frame_times = self.frame_times.clone();
        let avg_frame = if frame_times.is_empty() {
            0.0
        } else {
            frame_times.iter().sum::<f64>() / frame_times.len() as f64
        };
        frame_times.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let p99 = if frame_times.is_empty() {
            0.0
        } else {
            frame_times[((frame_times.len() - 1) as f64 * 0.99) as usize]
        };
        let ch_name = |ch: u8| match ch {
            2 => "Stereo",
            6 => "5.1",
            8 => "7.1",
            _ => "?",
        };

        // Stats window
        ctx.window("Nestri Stream Stats")
            .default_pos([16.0, 16.0])
            .resizable(false)
            .show(ctx, |ui| {
                if self.can_leave {
                    if ui.button("Leave session (Ctrl+Shift+L)").clicked() {
                        self.leave_requested = true;
                    }
                    ui.separator();
                }
                if let Some(control) = &self.control {
                    ui.label(RichText::new("[Control]").color(Rgba::rgb8(255, 220, 140)));
                    for line in control.lines() {
                        ui.label(line);
                    }
                    ui.separator();
                }
                ui.label(RichText::new("[Stream]").color(Rgba::rgb8(160, 200, 255)));
                if let Some(ref codec) = self.stream_codec {
                    ui.label(format!("Codec: {codec}"));
                    ui.label(format!(
                        "Resolution: {}x{}",
                        self.stream_width, self.stream_height
                    ));
                } else {
                    ui.label("Codec: WAITING");
                }
                match self.stream_colour {
                    Some(colour) => {
                        ui.label(format!(
                            "Format: {}-bit {}",
                            colour.bit_depth,
                            if colour.hdr { "BT.2100 PQ" } else { "BT.709" }
                        ));
                        ui.label(format!("Range: {}", colour.range_label()));
                    }
                    None => {
                        ui.label("Format: WAITING");
                    }
                }
                if let Some(ref support) = self.decode_support {
                    ui.label(RichText::new(format!("Decodes: {support}")).weak())
                        .on_hover_text(
                            ui,
                            "What this machine was probed as able to decode, which is what \
                             the host negotiates against. A codec missing here is one the \
                             host will not send.",
                        );
                }
                ui.separator();
                ui.label(RichText::new("[Transport]").color(Rgba::rgb8(200, 200, 255)));
                ui.label(format!("Frames skipped: {}", self.frames_skipped));
                ui.label(format!("Incomplete: {}", self.frames_incomplete));
                ui.label(format!("Stale frags: {}", self.stale_fragments));
                ui.separator();
                ui.label(RichText::new("[Decode]").color(Rgba::rgb8(160, 255, 160)));
                ui.label(format!("FPS: {:.1}", self.decode_fps));
                // Frames, and what they cost at the rate we are actually
                // running — a hold depth means nothing without the frame time.
                let held_ms = if self.decode_fps > 0.0 {
                    self.decoder_held as f64 * 1000.0 / self.decode_fps
                } else {
                    0.0
                };
                ui.label(format!(
                    "Held: {} frames ({:.0} ms)",
                    self.decoder_held, held_ms
                ));
                ui.label(format!("Dropped: {}", self.frames_dropped));
                ui.separator();
                ui.label(RichText::new("[ Render ]").color(Rgba::rgb8(255, 200, 160)));
                ui.label(format!("FPS: {:.1}", self.render_fps));
                ui.label(format!("Last: {:.1} ms", self.last_render_ms));
                match self.refresh_ms {
                    Some(ms) => ui.label(format!("Refresh: {ms:.2} ms ({:.1} Hz)", 1000.0 / ms)),
                    None => ui.label("Refresh: n/a"),
                };
                match self.since_scanout_ms {
                    Some(ms) => ui.label(format!("Since scanout: {ms:.1} ms")),
                    None => ui.label("Since scanout: n/a"),
                };
                ui.label(format!("Avg (300): {:.1} ms", avg_frame));
                ui.label(format!("P99: {:.1} ms", p99));
                // Split, because the total is dominated by waiting and the
                // waiting is not a cost: at sixty frames a second the handler
                // takes a frame interval whatever the GPU did, and reading
                // that as the price of a frame is what made the pacer reserve
                // eight times what it needed.
                ui.label(
                    RichText::new(format!(
                        "  wait {:.1} | acquire {:.1} | record {:.1} | present {:.1}",
                        self.phases.wait_ms,
                        self.phases.acquire_ms,
                        self.phases.record_ms,
                        self.phases.present_ms
                    ))
                    .weak(),
                )
                .on_hover_text(
                    ui,
                    "Waiting for a frame slot, waiting for a swapchain image, recording and \
                     submitting, and the present call. Only the last two are work.",
                );
                ui.label(
                    RichText::new(format!(
                        "  work {:.2} ms (gpu {:.2})",
                        self.phases.work_ms(),
                        self.phases.gpu_ms
                    ))
                    .weak(),
                );
                if self.pacing_on {
                    ui.label(format!(
                        "Paced ({}): held {:.2} ms, reserved {:.2} ms",
                        self.present_mode, self.pacing_hold_ms, self.pacing_budget_ms
                    ))
                    .on_hover_text(
                        ui,
                        "How long the frame waited so that it would finish on a refresh \
                         boundary rather than just after one, and how much was reserved for \
                         drawing it. A hold near the refresh interval means the reservation \
                         is too big.",
                    );
                } else {
                    ui.label(format!("Paced: no ({})", self.present_mode))
                        .on_hover_text(
                            ui,
                            "Pacing only helps under FIFO, where missing a refresh costs the \
                             whole of the next one. This mode already takes the newest image \
                             at each refresh, and holding frames in front of that measurably \
                             made the cadence worse. NESTRI_PRESENT_MODE=fifo to compare.",
                        );
                }
                ui.separator();
                ui.label(RichText::new("[Cursor]").color(Rgba::rgb8(255, 255, 160)));
                if self.cursor_visible {
                    ui.label(format!("Pos: ({:.0}, {:.0})", self.cursor_x, self.cursor_y));
                } else {
                    ui.label("Pos: HIDDEN");
                }
                ui.separator();
                ui.label(RichText::new("[Nescope]").color(Rgba::rgb8(200, 160, 255)));
                ui.label(format!("Game FPS: {}", self.nescope_fps));
                ui.label(format!("Frames: {}", self.nescope_frames));
                ui.separator();
                ui.label(RichText::new("[Capture]").color(Rgba::rgb8(255, 160, 200)));
                ui.label(format!("Capt FPS: {}", self.nescapture_fps));
                ui.label(format!("Dropped: {}", self.nescapture_dropped));
                ui.label(format!("Presents: {}", self.present_attempts));
                ui.label(format!("Captures: {}", self.capture_attempts));
                ui.separator();
                ui.label(RichText::new("[Hub]").color(Rgba::rgb8(160, 255, 200)));
                ui.label(format!("Clients: {}", self.hub_clients));
                ui.label(format!(
                    "Bitrate: {:.1} Mbps",
                    self.hub_bitrate_bps as f64 / 1_000_000.0
                ));
                match self.video {
                    Some(v) => {
                        // Split, because the total cannot answer the question
                        // anyone actually has when a stream overshoots: is the
                        // encoder ignoring its target, or is the stream mostly
                        // keyframes?
                        let share = if v.key_bps + v.delta_bps > 0 {
                            v.key_bps as f64 * 100.0 / (v.key_bps + v.delta_bps) as f64
                        } else {
                            0.0
                        };
                        ui.label(format!("Delta: {:.2} Mbps", v.delta_bps as f64 / 1e6));
                        ui.label(format!(
                            "Keyframes: {:.2} Mbps, {}/s, {share:.0}% of stream",
                            v.key_bps as f64 / 1e6,
                            v.keyframes,
                        ));
                        ui.label(format!(
                            "Target: {} / {} kbps",
                            v.target_kbps, v.ceiling_kbps
                        ));
                        ui.label(format!(
                            "Control: {} ({})",
                            if v.manual != 0 { "manual" } else { "auto" },
                            reason_name(v.reason),
                        ));
                        // The queue, next to the rate that fills it. A path
                        // that drops tells you it is overrun; one that queues
                        // does not, and this is the only place that shows it.
                        ui.label(format!("Send queue: {} ms", v.backlog_ms));
                        // Side by side because they are the same question asked
                        // of two places: how late is a frame, and whose fault is
                        // it. Only one of the two is worth buying latency to
                        // hide.
                        ui.label(format!(
                            "Sender delay: {} ms p50, {} ms p95, {} ms worst",
                            v.pipeline_p50_ms, v.pipeline_p95_ms, v.pipeline_max_ms,
                        ));
                        ui.label(format!(
                            "Arrival jitter: {} ms p50, {} ms p95, {} ms worst",
                            self.arrival_p50_ms, self.arrival_p95_ms, self.arrival_max_ms,
                        ));
                    }
                    None => {
                        ui.label(RichText::new("Breakdown unavailable (older hub)").weak());
                    }
                }
                ui.separator();
                ui.label(RichText::new("[Audio]").color(Rgba::rgb8(255, 255, 160)));
                if self.audio_channels > 0 {
                    ui.label("Codec: opus".to_string());
                    ui.label(format!("Channels: {}", ch_name(self.audio_channels)));
                    ui.label(format!("Bitrate: {:.0}", self.audio_bitrate_kbps as f64));
                } else {
                    ui.label("Audio: WAITING");
                }
                ui.separator();
                ui.label(RichText::new("[Post-Process]").color(Rgba::rgb8(255, 180, 100)));
                let pp_active = self.deblock_on || self.deband_on || self.cas_on || self.easu_on;
                if pp_active {
                    let mut parts = Vec::new();
                    if self.deblock_on {
                        parts.push("Deblock".to_string());
                    }
                    if self.deband_on {
                        parts.push("Deband".to_string());
                    }
                    if self.easu_on {
                        parts.push("EASU".to_string());
                    }
                    if self.cas_on {
                        parts.push("CAS".to_string());
                    }
                    ui.label(format!("Active: {}", parts.join("+")));
                } else {
                    ui.label("Active: NONE");
                }
            });

        // Latency window
        ctx.window("Pipeline Latency")
            .default_pos([16.0, 400.0])
            .resizable(false)
            .show(ctx, |ui| {
                let total_e2e = self.capture_ms as f64
                    + self.nescapture_encode_ms as f64
                    + self.hub_relay_ms as f64
                    + self.decode_ms
                    + self.last_render_ms;
                ui.label(RichText::new("[Capture]").color(Rgba::rgb8(255, 160, 200)));
                ui.label(format!("Capture: {:.1} ms", self.capture_ms));
                ui.label(format!("Encode: {:.1} ms", self.nescapture_encode_ms));
                ui.add_space(2.0);
                ui.label(RichText::new("[Hub]").color(Rgba::rgb8(160, 255, 200)));
                ui.label(format!("Relay: {:.1} ms", self.hub_relay_ms));
                ui.add_space(2.0);
                ui.label(RichText::new("[Desktop]").color(Rgba::rgb8(255, 200, 160)));
                ui.label(format!("Frame: {:.1} ms", self.last_render_ms));
                ui.add_space(2.0);
                ui.label(RichText::new("[Decode]").color(Rgba::rgb8(160, 255, 160)));
                ui.label(format!("Latency: {:.1} ms", self.decode_ms));
                if self.deblock_on || self.deband_on || self.cas_on || self.easu_on {
                    ui.add_space(2.0);
                    ui.label(RichText::new("[Post-Process]").color(Rgba::rgb8(255, 180, 100)));
                    if self.deblock_on {
                        ui.label(format!("Deblock: {:.2} ms", self.deblock_ms));
                    }
                    if self.deband_on {
                        ui.label(format!("Deband: {:.2} ms", self.deband_ms));
                    }
                    if self.easu_on {
                        ui.label(format!("EASU: {:.2} ms", self.easu_ms));
                    }
                    if self.cas_on {
                        ui.label(format!("CAS: {:.2} ms", self.cas_ms));
                    }
                }
                ui.add_space(4.0);
                ui.label(
                    RichText::new(format!("Total: {:.1} ms", total_e2e))
                        .color(Rgba::rgb8(255, 255, 255)),
                );
            });

        // Pass Manager window
        if let Some(chain) = chain {
            let screen = ctx.screen();
            let pm_x = (screen[0] - 380.0).max(16.0);
            let pm_y = 330.0_f32.min(screen[1] - 100.0);
            let mut actions: Vec<PassAction> = Vec::new();
            let mut sel_type = PassType::Deblock;

            ctx.window("Pass Manager")
                .default_pos([pm_x, pm_y])
                .resizable(true)
                .default_size([360.0, 280.0])
                .show(ctx, |ui| {
                    ui.scroll_area(|ui| {
                        for (i, cfg) in chain.configs().iter().enumerate() {
                            let mut enabled = cfg.enabled;
                            ui.horizontal(|ui| {
                                if ui.checkbox(&mut enabled, cfg.pass_type.label()).changed() {
                                    actions.push(PassAction::Toggle(i));
                                }
                                ui.right_to_left(|ui| {
                                    if ui.button("x").clicked() {
                                        actions.push(PassAction::Remove(i));
                                    }
                                    if ui.add_enabled_button(i > 0, "^").clicked() {
                                        actions.push(PassAction::Move(i, -1));
                                    }
                                    if ui
                                        .add_enabled_button(i + 1 < chain.configs().len(), "v")
                                        .clicked()
                                    {
                                        actions.push(PassAction::Move(i, 1));
                                    }
                                });
                            });
                            match cfg.pass_type {
                                PassType::Deband => {
                                    let cur_t =
                                        *cfg.params.get("threshold").unwrap_or(&(4.0 / 255.0));
                                    let cur_r = *cfg.params.get("radius").unwrap_or(&16.0);
                                    let mut t = cur_t;
                                    let mut r = cur_r;
                                    // Threshold in 8-bit steps: the unit the
                                    // artefact is actually measured in.
                                    let mut t_lsb = t * 255.0;
                                    ui.slider(&mut t_lsb, 0.0..=12.0, "Threshold (LSB)");
                                    t = t_lsb / 255.0;
                                    ui.slider(&mut r, 1.0..=48.0, "Radius (px)");
                                    if t != cur_t {
                                        actions.push(PassAction::SetParam(
                                            i,
                                            "threshold".into(),
                                            t,
                                        ));
                                    }
                                    if r != cur_r {
                                        actions.push(PassAction::SetParam(i, "radius".into(), r));
                                    }
                                }
                                PassType::Deblock => {
                                    let mut strength = *cfg.params.get("strength").unwrap_or(&1.0);
                                    let mut thresh =
                                        *cfg.params.get("edgeThreshold").unwrap_or(&0.025);
                                    ui.slider(&mut strength, 0.0..=2.0, "Strength");
                                    // In 8-bit levels, matching H.264's own
                                    // alpha tables — the unit the threshold is
                                    // actually reasoned about in.
                                    let mut thresh_lsb = thresh * 255.0;
                                    ui.slider(&mut thresh_lsb, 1.0..=48.0, "Edge Thresh (LSB)");
                                    thresh = thresh_lsb / 255.0;
                                    if strength != *cfg.params.get("strength").unwrap_or(&1.0) {
                                        actions.push(PassAction::SetParam(
                                            i,
                                            "strength".into(),
                                            strength,
                                        ));
                                    }
                                    if thresh != *cfg.params.get("edgeThreshold").unwrap_or(&0.025)
                                    {
                                        actions.push(PassAction::SetParam(
                                            i,
                                            "edgeThreshold".into(),
                                            thresh,
                                        ));
                                    }
                                }
                                PassType::CAS => {
                                    let mut sharpness =
                                        *cfg.params.get("sharpness").unwrap_or(&0.6);
                                    ui.slider(&mut sharpness, 0.0..=2.0, "Sharpness");
                                    if sharpness != *cfg.params.get("sharpness").unwrap_or(&0.6) {
                                        actions.push(PassAction::SetParam(
                                            i,
                                            "sharpness".into(),
                                            sharpness,
                                        ));
                                    }
                                }
                                PassType::EASU => {
                                    ui.label("(no parameters)");
                                }
                            }
                            ui.separator();
                        }
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            ui.combo("Add Pass", sel_type.label(), |ui| {
                                for pt in PassType::ALL {
                                    ui.selectable_value(&mut sel_type, *pt, pt.label());
                                }
                            });
                            if ui.button("+").clicked() {
                                actions.push(PassAction::Add(sel_type));
                            }
                        });
                    });
                });

            for action in actions {
                match action {
                    PassAction::Add(pt) => chain.add_pass(pt),
                    PassAction::Remove(idx) => chain.remove_pass(idx),
                    PassAction::Move(idx, delta) => chain.move_pass(idx, delta),
                    PassAction::Toggle(idx) => chain.toggle_enabled(idx),
                    PassAction::SetParam(idx, key, val) => chain.set_param(idx, &key, val),
                }
            }
        }

        // Encoder panel
        if let Some(tx) = encode_settings_tx {
            let screen = ctx.screen();
            let hm_y = 600.0_f32.min(screen[1] - 200.0);
            let mut apply_payload: Option<Vec<u8>> = None;
            // Mode and ceiling travel on their own message: they say who
            // decides, not what to encode, and folding them into an encode
            // settings frame would make every mode change a reconfiguration.
            let mut control_payload: Option<Vec<u8>> = None;

            ctx.window("Encoder")
                .default_pos([16.0, hm_y])
                .resizable(true)
                .default_size([320.0, 200.0])
                .show(ctx, |ui| {
                    ui.label(RichText::new("[Encoder Settings]").color(Rgba::rgb8(255, 180, 100)));
                    ui.add_space(4.0);

                    let codec_name = |c: u8| -> &str {
                        match c {
                            CODEC_H264 => "H.264",
                            CODEC_H265 => "H.265",
                            CODEC_AV1 => "AV1",
                            CODEC_PYROWAVE => "PyroWave (LAN)",
                            _ => "???",
                        }
                    };
                    let rc_name = |r: u8| -> &str {
                        match r {
                            RC_CBR => "CBR",
                            RC_CQP => "CQP",
                            _ => "???",
                        }
                    };

                    // Who is deciding the bitrate, always on screen.
                    //
                    // The controller and this panel drive the same encoder, and
                    // "which one is in charge" must never be something you infer
                    // from whether the number moved.
                    ui.horizontal(|ui| {
                        ui.label("Bitrate control:");
                        let before = self.manual_control;
                        ui.selectable_value(&mut self.manual_control, false, "Auto");
                        ui.selectable_value(&mut self.manual_control, true, "Manual");
                        if self.manual_control != before {
                            self.mode_unapplied = true;
                        }
                        if self.mode_unapplied {
                            // Said, because the panel otherwise looks like it
                            // has already taken effect and the encoder is the
                            // only place that would show otherwise.
                            ui.label(RichText::new("not applied yet").weak());
                        }
                    });

                    // Nothing here sends. Every control edits state and Apply
                    // commits it. A slider that committed on release and a field
                    // that committed on Return are two rules for one panel, and
                    // the second fires while somebody is still typing.
                    let box_ceiling = self
                        .video
                        .map(|v| v.box_ceiling_kbps)
                        .filter(|k| *k > 0)
                        .unwrap_or(20_000);
                    let mut ceiling = self.ceiling_kbps.clamp(500, box_ceiling);
                    ui.add_enabled_ui(!self.manual_control, |ui| {
                        // Bounded by what the box was given, not by what is in
                        // force: a ceiling that can be lowered and never raised
                        // again is worse than no control at all.
                        ui.slider(&mut ceiling, 500u32..=box_ceiling, "Ceiling (kbps)");
                        ui.label(
                            RichText::new(format!(
                                "The hub decides within this. The box allows up to {box_ceiling} \
                                 kbps; a client can lower that, never raise it."
                            ))
                            .weak(),
                        );
                    });
                    self.ceiling_kbps = ceiling;
                    ui.add_space(8.0);
                    ui.separator();
                    ui.add_space(4.0);

                    ui.add_enabled_ui(self.manual_control, |ui| {
                        ui.combo("Codec", codec_name(self.encoder_codec), |ui| {
                            for &c in &[CODEC_H264, CODEC_H265, CODEC_AV1, CODEC_PYROWAVE] {
                                ui.selectable_value(&mut self.encoder_codec, c, codec_name(c));
                            }
                        });
                        ui.add_space(4.0);

                        // PyroWave runs at a set rate and nothing else; it
                        // has no constant-quality mode to offer.
                        let pyrowave = self.encoder_codec == CODEC_PYROWAVE;
                        if pyrowave && self.encoder_rc_mode != RC_CBR {
                            self.encoder_rc_mode = RC_CBR;
                        }
                        ui.add_enabled_ui(!pyrowave, |ui| {
                            ui.combo("Rate Control", rc_name(self.encoder_rc_mode), |ui| {
                                ui.selectable_value(
                                    &mut self.encoder_rc_mode,
                                    RC_CBR,
                                    rc_name(RC_CBR),
                                );
                                ui.selectable_value(
                                    &mut self.encoder_rc_mode,
                                    RC_CQP,
                                    rc_name(RC_CQP),
                                );
                            });
                        });
                        ui.add_space(4.0);
                        if pyrowave {
                            let chroma_name =
                                |c: u8| -> &str { if c == CHROMA_444 { "4:4:4" } else { "4:2:0" } };
                            ui.combo("Chroma", chroma_name(self.encoder_chroma), |ui| {
                                for c in [CHROMA_420, CHROMA_444] {
                                    ui.selectable_value(
                                        &mut self.encoder_chroma,
                                        c,
                                        chroma_name(c),
                                    );
                                }
                            });
                            ui.add_space(4.0);
                        }

                        let depth_name = |d: u8| -> &str {
                            match d {
                                DEPTH_8 => "8-bit",
                                DEPTH_10 => "10-bit",
                                _ => "???",
                            }
                        };
                        let ten_ok = self.encoder_codec != CODEC_H264; // 10-bit only for H.265/AV1
                        if !ten_ok && self.encoder_depth == DEPTH_10 {
                            // If user was on 10-bit and switches to H.264, force back to 8-bit
                            self.encoder_depth = DEPTH_8;
                        }
                        ui.combo("Bit Depth", depth_name(self.encoder_depth), |ui| {
                            ui.selectable_value(
                                &mut self.encoder_depth,
                                DEPTH_8,
                                depth_name(DEPTH_8),
                            );
                            ui.add_enabled_ui(ten_ok, |ui| {
                                ui.selectable_value(
                                    &mut self.encoder_depth,
                                    DEPTH_10,
                                    depth_name(DEPTH_10),
                                );
                            });
                        });
                        ui.add_space(4.0);

                        // PyroWave's rates are a LAN's: tens of megabits at
                        // the least, up to a gigabit.
                        let (label, min, max) = match (pyrowave, self.encoder_rc_mode) {
                            (true, _) => ("Bitrate (kbps)", 20_000u32, 1_000_000u32),
                            (false, RC_CBR) => ("Bitrate (kbps)", 1000u32, 200_000u32),
                            _ => ("QP (0-51)", 1u32, 51u32),
                        };
                        self.encoder_value = self.encoder_value.clamp(min, max);
                        ui.slider(&mut self.encoder_value, min..=max, label);
                        ui.add_space(8.0);

                        ui.label("Changes are applied on the next keyframe.");
                    });

                    ui.add_space(8.0);
                    // One button, both modes. A slider that committed on release
                    // and a text field that committed on Return are two rules for
                    // one panel, and the second fires while somebody is still
                    // typing.
                    if ui.button("Apply").clicked() {
                        // Asked for now, so the hub's answer is worth
                        // following again the moment it agrees.
                        self.mode_unapplied = false;
                        // The mode goes every time. Switching to Manual without
                        // saying so would leave the controller deciding
                        // underneath a panel claiming to be in charge.
                        let mut payload = Vec::new();
                        encode_control_mode(
                            &mut payload,
                            if self.manual_control {
                                ControlMode::Manual
                            } else {
                                ControlMode::Auto
                            },
                            self.ceiling_kbps,
                        );
                        control_payload = Some(payload);

                        // The encoder settings only mean anything in manual.
                        if self.manual_control {
                            let mut settings = Vec::with_capacity(10);
                            if self.encoder_codec == CODEC_PYROWAVE {
                                // The packet size is the hub's to fill in:
                                // only it can see the path.
                                nesprotocol::encode_settings(
                                    &mut settings,
                                    &nesprotocol::EncodeSettings {
                                        codec: CODEC_PYROWAVE,
                                        rate_control: RC_CBR,
                                        value: self.encoder_value,
                                        bit_depth: Some(self.encoder_depth),
                                        chroma: Some(self.encoder_chroma),
                                        packet_size: None,
                                    },
                                );
                            } else {
                                encode_encode_settings(
                                    &mut settings,
                                    self.encoder_codec,
                                    self.encoder_rc_mode,
                                    self.encoder_value,
                                    self.encoder_depth,
                                );
                            }
                            apply_payload = Some(settings);
                        }
                    }
                });

            if let Some(payload) = control_payload
                && let Some(tx) = control_mode_tx
            {
                let _ = tx.try_send(payload);
            }

            if let Some(payload) = apply_payload {
                // Same reasoning as input events: this channel is only drained
                // once connected, so blocking here would freeze the UI after a
                // handful of clicks with no session.
                let _ = tx.try_send((nesprotocol::MSG_ENCODE_SETTINGS, payload));
            }
        }
    }
}

#[cfg(test)]
mod overlay_mode_tests {
    use super::OverlayMode;

    #[test]
    fn the_cycle_is_off_glance_everything() {
        let mut mode = OverlayMode::Off;
        mode = mode.next();
        assert_eq!(mode, OverlayMode::Stats);
        mode = mode.next();
        assert_eq!(mode, OverlayMode::Full);
        mode = mode.next();
        assert_eq!(mode, OverlayMode::Off);
    }

    /// Drawn and owning the input are different questions, which is the whole
    /// reason this is not a bool: the stats bar is on screen while the game is
    /// still being played through it.
    #[test]
    fn the_stats_bar_is_drawn_without_taking_the_input() {
        assert!(OverlayMode::Stats.draws());
        assert!(!OverlayMode::Stats.takes_input());
    }

    #[test]
    fn the_full_overlay_takes_the_input() {
        assert!(OverlayMode::Full.draws());
        assert!(OverlayMode::Full.takes_input());
    }

    #[test]
    fn off_is_the_default_and_draws_nothing() {
        assert_eq!(OverlayMode::default(), OverlayMode::Off);
        assert!(!OverlayMode::Off.draws());
        assert!(!OverlayMode::Off.takes_input());
    }
}

#[cfg(test)]
mod stats_line_tests {
    use super::{DebugOverlay, StreamColour};

    fn overlay() -> DebugOverlay {
        let mut o = DebugOverlay::new();
        o.stream_codec = Some("av1".to_string());
        o.stream_width = 1920;
        o.stream_height = 1080;
        o.stream_colour = Some(StreamColour {
            bit_depth: 10,
            full_range: true,
            range_known: false,
            hdr: false,
        });
        o.hub_bitrate_bps = 5_400_000;
        o.render_fps = 60.0;
        o.decode_fps = 60.0;
        o.nescapture_fps = 59;
        o.link = nesclient::LinkSecond {
            rtt_ms: 182,
            released: 60,
            incomplete: 0,
            never_arrived: 0,
        };
        o
    }

    #[test]
    fn the_matrix_is_shown_rather_than_the_bit_depth() {
        // A person can see the resolution and cannot see whether they are
        // getting HDR, so the line spends its width on the one they cannot.
        let line = overlay().stats_line();
        assert!(line.contains("BT.709"), "{line}");
        assert!(!line.contains("10-bit"), "{line}");
    }

    #[test]
    fn hdr_says_so() {
        let mut o = overlay();
        o.stream_colour = Some(StreamColour {
            hdr: true,
            ..o.stream_colour.unwrap()
        });
        assert!(o.stats_line().contains("BT.2020"));
    }

    /// Range appears only when it is not the usual one, so the absence of a
    /// word is the good news and the line stays short.
    #[test]
    fn limited_range_is_called_out_and_full_range_is_not() {
        let o = overlay();
        assert!(!o.stats_line().contains("limited"));

        let mut limited = overlay();
        limited.stream_colour = Some(StreamColour {
            full_range: false,
            ..limited.stream_colour.unwrap()
        });
        assert!(limited.stats_line().contains("limited"));
    }

    #[test]
    fn all_three_frame_rates_are_there() {
        let line = overlay().stats_line();
        assert!(line.contains("Render 60"), "{line}");
        assert!(line.contains("Dec 60"), "{line}");
        assert!(line.contains("Game 59"), "{line}");
    }

    #[test]
    fn loss_is_a_rate_and_not_a_running_total() {
        let mut o = overlay();
        o.link.released = 50;
        o.link.incomplete = 5;
        o.link.never_arrived = 5;
        assert!(o.stats_line().contains("Lost 16.7%"), "{}", o.stats_line());
    }

    /// A stream that has not started has lost nothing, and saying it lost
    /// everything would be the opposite of the truth.
    #[test]
    fn nothing_expected_is_not_total_loss() {
        let mut o = overlay();
        o.link = nesclient::LinkSecond::default();
        let line = o.stats_line();
        assert!(line.contains("Lost -"), "{line}");
        assert!(!line.contains("100"), "{line}");
    }

    #[test]
    fn a_stream_that_has_not_arrived_says_so_rather_than_lying() {
        let mut o = overlay();
        o.stream_codec = None;
        assert!(o.stats_line().contains("waiting"));
    }
}

#[cfg(test)]
mod colour_tests {
    use super::StreamColour;

    fn colour(full_range: bool, range_known: bool) -> StreamColour {
        StreamColour {
            bit_depth: 8,
            full_range,
            range_known,
            hdr: false,
        }
    }

    /// A range nothing read from the stream must not be shown as though it
    /// had been. Limited samples shown as full look washed out and the picture
    /// gives no other clue, so the one place that could say where the number
    /// came from has to say it.
    #[test]
    fn an_assumed_range_says_so() {
        assert_eq!(colour(true, false).range_label(), "full (assumed)");
        assert_eq!(colour(false, false).range_label(), "limited (assumed)");
    }

    #[test]
    fn a_range_read_from_the_stream_is_stated_plainly() {
        assert_eq!(colour(true, true).range_label(), "full");
        assert_eq!(colour(false, true).range_label(), "limited");
    }
}

#[cfg(test)]
mod mode_tests {
    use super::reconcile_mode;

    /// The bug: the hub reports once a second and the mode is only sent on
    /// Apply, so following the hub unconditionally overwrote the choice before
    /// it could be applied. The control moved and then moved back by itself.
    #[test]
    fn a_choice_waiting_to_be_applied_is_not_overwritten() {
        // Chose Manual, hub still says Auto, Apply not pressed yet.
        assert_eq!(reconcile_mode(true, false, true), (true, true));
    }

    #[test]
    fn with_nothing_waiting_the_hub_is_followed() {
        assert_eq!(reconcile_mode(false, true, false), (true, false));
        assert_eq!(reconcile_mode(true, false, false), (false, false));
    }

    /// Once the hub agrees, following resumes -- otherwise one unapplied click
    /// would detach the panel from reality for the rest of the session.
    #[test]
    fn agreement_ends_the_wait() {
        assert_eq!(reconcile_mode(true, true, true), (true, false));
    }

    /// A second client, or a reconnection, changing the mode must still show
    /// through once nothing local is pending.
    #[test]
    fn a_change_from_elsewhere_shows_through() {
        let (mode, unapplied) = reconcile_mode(true, true, true);
        assert!(!unapplied);
        let (mode, _) = reconcile_mode(mode, false, unapplied);
        assert!(!mode, "the panel ignored a mode change made elsewhere");
    }
}
