//! Where a frame actually ended up on the display.
//!
//! Ported from `low_latency_layer`'s `display_feedback.{hh,cc}` and
//! `vblank_model.{hh,cc}`:
//!
//! > MIT License. Copyright (c) 2026 Korthos Software Pty Ltd.
//!
//! `VK_EXT_present_timing` is the only implementation, and the C++ explains why
//! the obvious alternative is not one: polling `VK_KHR_present_wait` once a
//! frame records *the time of the poll*, not the moment of presentation, so it
//! reports the application's own cadence and cannot place a refresh boundary.
//!
//! Two things come out of this that nothing else in the client can produce:
//!
//! - when a frame was scanned out, on the same clock [`DeviceClock`] puts GPU
//!   work on, so end-to-end latency becomes a measurement rather than a guess;
//! - the display's refresh period and phase, which frame generation needs —
//!   decision 0042 makes generation a client-side toggle, and a generated frame
//!   placed at the wrong instant looks worse than no generated frame at all.
//!
//! Entirely optional. A surface that cannot report timings costs one log line.

use ash::vk;

use super::device_clock::{DeviceClock, HOST_TIME_DOMAIN, HostInstant};

/// What a particular *surface* will let us do.
///
/// Device support is not enough. `present_id2` and `present_timing` are both
/// specified as surface capabilities, and using them on a surface that does not
/// advertise them is invalid however capable the physical device is.
#[derive(Clone, Copy, Debug, Default)]
pub struct SurfaceFeedbackSupport {
    pub present_id2: bool,
    pub present_timing: bool,
    /// Which present stages this surface can report times for.
    pub present_stages: vk::PresentStageFlagsEXT,
}

impl SurfaceFeedbackSupport {
    pub fn query(
        entry: &ash::Entry,
        instance: &ash::Instance,
        pdevice: vk::PhysicalDevice,
        surface: vk::SurfaceKHR,
        enabled: bool,
    ) -> Self {
        if !enabled {
            return Self::default();
        }

        let surface_info = vk::PhysicalDeviceSurfaceInfo2KHR::default().surface(surface);
        let mut timing = vk::PresentTimingSurfaceCapabilitiesEXT::default();
        let mut id2 = vk::SurfaceCapabilitiesPresentId2KHR::default();
        let mut caps = vk::SurfaceCapabilities2KHR::default();
        // SAFETY: the pNext chain outlives the call.
        let caps_ptr: *mut vk::SurfaceCapabilities2KHR = &mut caps;
        unsafe {
            timing.p_next = (&mut id2 as *mut vk::SurfaceCapabilitiesPresentId2KHR).cast();
            (*caps_ptr).p_next =
                (&mut timing as *mut vk::PresentTimingSurfaceCapabilitiesEXT).cast();
        }

        let loader = ash::khr::get_surface_capabilities2::Instance::load(entry, instance);
        if unsafe {
            loader.get_physical_device_surface_capabilities2(pdevice, &surface_info, &mut caps)
        }
        .is_err()
        {
            return Self::default();
        }

        Self {
            present_id2: id2.present_id2_supported != 0,
            present_timing: timing.present_timing_supported != 0,
            present_stages: timing.present_stage_queries,
        }
    }
}

/// One frame's arrival on the display.
#[derive(Clone, Copy, Debug)]
pub struct Sample {
    pub present_id: u64,
    /// When the frame became visible, in [`HostInstant`]'s domain.
    pub displayed: HostInstant,
}

/// `VK_EXT_present_timing`: real per-present stage times in a calibrated time
/// domain, never blocking.
pub struct PresentTimingFeedback {
    loader: ash::ext::present_timing::Device,
    device: vk::Device,
    swapchain: vk::SwapchainKHR,
    stage: vk::PresentStageFlagsEXT,

    /// Consecutive read failures tolerated before giving up.
    ///
    /// Asking for timings nobody reads is actively harmful: the driver's queue
    /// fills and `vkQueuePresentKHR` starts failing, which is how a transient
    /// error becomes a permanent one.
    failures: u32,
    healthy: bool,

    next_present_id: u64,
    refresh_interval: Option<std::time::Duration>,

    /// The time domain results come back in, and the id the driver knows it by.
    ///
    /// Negotiated rather than assumed: a swapchain publishes which domains it
    /// can report in, each with an id, and a present naming an id the swapchain
    /// never offered is not a valid request.
    time_domain: vk::TimeDomainKHR,
    time_domain_id: u64,
    /// Only meaningful for the local domains: how far their epoch sits from
    /// ours. Refreshed periodically, because the two can drift.
    calibration_offset: i64,
    calibrated: bool,
    last_calibration: HostInstant,

    /// Reused so a steady-state poll allocates nothing on the present thread.
    scratch: Vec<vk::PastPresentationTimingEXT<'static>>,
    stage_scratch: Vec<vk::PresentStageTimeEXT>,
}

impl PresentTimingFeedback {
    /// How many past results the driver should keep. Only has to cover the few
    /// frames between polls.
    const QUEUE_SIZE: u32 = 8;
    const MAX_FAILURES: u32 = 4;

    /// Preference order. `FIRST_PIXEL_VISIBLE` is what latency actually cares
    /// about; the rest are progressively earlier proxies.
    const STAGE_PREFERENCE: [vk::PresentStageFlagsEXT; 4] = [
        vk::PresentStageFlagsEXT::IMAGE_FIRST_PIXEL_VISIBLE,
        vk::PresentStageFlagsEXT::IMAGE_FIRST_PIXEL_OUT,
        vk::PresentStageFlagsEXT::REQUEST_DEQUEUED,
        vk::PresentStageFlagsEXT::QUEUE_OPERATIONS_END,
    ];

    pub fn create(
        instance: &ash::Instance,
        device: &ash::Device,
        swapchain: vk::SwapchainKHR,
        support: &SurfaceFeedbackSupport,
    ) -> Option<Self> {
        if !support.present_timing {
            return None;
        }
        let stage = Self::STAGE_PREFERENCE
            .iter()
            .copied()
            .find(|s| support.present_stages.contains(*s))?;

        let loader = ash::ext::present_timing::Device::load(instance, device);

        // Ask the driver to keep results for us. Without this the queue is
        // whatever the driver defaults to, which may be zero.
        let result = unsafe {
            (loader.fp().set_swapchain_present_timing_queue_size_ext)(
                device.handle(),
                swapchain,
                Self::QUEUE_SIZE,
            )
        };
        if result != vk::Result::SUCCESS {
            tracing::debug!("present timing queue size refused ({result:?})");
            return None;
        }

        // Which clock the times come back on. Only the two calibrated domains
        // are usable here: the swapchain- and stage-local ones carry no epoch of
        // their own and would have to be calibrated against ours first.
        let mut domains = [vk::TimeDomainKHR::default(); 8];
        let mut domain_ids = [0u64; 8];
        let mut domain_props = vk::SwapchainTimeDomainPropertiesEXT::default();
        domain_props.time_domain_count = domains.len() as u32;
        domain_props.p_time_domains = domains.as_mut_ptr();
        domain_props.p_time_domain_ids = domain_ids.as_mut_ptr();
        let mut domains_counter = 0u64;
        let result = unsafe {
            (loader.fp().get_swapchain_time_domain_properties_ext)(
                device.handle(),
                swapchain,
                &mut domain_props,
                &mut domains_counter,
            )
        };
        if result != vk::Result::SUCCESS && result != vk::Result::INCOMPLETE {
            tracing::debug!("swapchain time domains unavailable ({result:?})");
            return None;
        }
        let count = (domain_props.time_domain_count as usize).min(domains.len());
        // Preference order. The first two are directly usable; the local ones
        // carry no epoch of their own and have to be calibrated against our
        // clock before they mean anything — which is what `calibrate` does, and
        // what makes them usable rather than merely present. Mesa offers only
        // `PRESENT_STAGE_LOCAL` here, so dropping them would mean dropping
        // present timing entirely on this driver.
        let time_domain = [
            HOST_TIME_DOMAIN,
            vk::TimeDomainKHR::DEVICE,
            vk::TimeDomainKHR::PRESENT_STAGE_LOCAL_EXT,
            vk::TimeDomainKHR::SWAPCHAIN_LOCAL_EXT,
        ]
        .into_iter()
        .find_map(|wanted| {
            (0..count)
                .find(|&i| domains[i] == wanted)
                .map(|i| (wanted, domain_ids[i]))
        });
        let Some((time_domain, time_domain_id)) = time_domain else {
            // Say which domains were on offer. The swapchain-local ones are
            // legal and common; they simply carry no epoch we can compare
            // against a GPU timestamp without calibrating them first.
            tracing::info!(
                "present timing: swapchain offers no time domain we can use \
                 (has {:?}), so scanout times cannot be placed on our clock",
                &domains[..count]
            );
            return None;
        };

        tracing::info!("present timing: reporting {stage:?} in {time_domain:?}");
        Some(Self {
            loader,
            device: device.handle(),
            swapchain,
            stage,
            failures: 0,
            healthy: true,
            next_present_id: 1,
            refresh_interval: None,
            time_domain,
            time_domain_id,
            calibration_offset: 0,
            calibrated: false,
            last_calibration: HostInstant::now(),
            scratch: Vec::new(),
            stage_scratch: Vec::new(),
        })
    }

    pub fn healthy(&self) -> bool {
        self.healthy
    }

    pub fn stage(&self) -> vk::PresentStageFlagsEXT {
        self.stage
    }

    /// Reserve the id this present will be labelled with.
    pub fn reserve_present_id(&mut self) -> u64 {
        let id = self.next_present_id;
        self.next_present_id += 1;
        id
    }

    /// Present ids increase strictly, so never hand out one already used.
    pub fn adopt_present_id(&mut self, id: u64) {
        self.next_present_id = self.next_present_id.max(id + 1);
    }

    /// What to chain into `VkPresentInfoKHR` for this swapchain.
    pub fn timing_info(&self) -> vk::PresentTimingInfoEXT<'static> {
        vk::PresentTimingInfoEXT::default()
            .present_stage_queries(self.stage)
            .time_domain_id(self.time_domain_id)
    }

    /// The driver's refresh interval, if it will say. Re-queried until it does.
    pub fn refresh_interval(&mut self) -> Option<std::time::Duration> {
        if self.refresh_interval.is_some() {
            return self.refresh_interval;
        }
        let mut props = vk::SwapchainTimingPropertiesEXT::default();
        let mut counter = 0u64;
        let result = unsafe {
            (self.loader.fp().get_swapchain_timing_properties_ext)(
                self.device,
                self.swapchain,
                &mut props,
                &mut counter,
            )
        };
        if result != vk::Result::SUCCESS || props.refresh_duration == 0 {
            return None;
        }
        self.refresh_interval = Some(std::time::Duration::from_nanos(props.refresh_duration));
        self.refresh_interval
    }

    /// Append newly available samples. Never blocks.
    /// How often a local domain is re-placed against ours.
    const CALIBRATION_PERIOD_NS: i64 = 1_000_000_000;

    pub fn poll(
        &mut self,
        instance: &ash::Instance,
        device: &ash::Device,
        clock: Option<&DeviceClock>,
        out: &mut Vec<Sample>,
    ) {
        if !self.healthy {
            return;
        }

        if self.needs_calibration()
            && (!self.calibrated
                || HostInstant::now().duration_since(self.last_calibration)
                    >= Self::CALIBRATION_PERIOD_NS)
        {
            self.calibrate(instance, device);
        }

        let info = vk::PastPresentationTimingInfoEXT::default().swapchain(self.swapchain);

        // One call with the arrays already allocated rather than a count query
        // followed by a fetch. Each timing also has to carry somewhere to put
        // its stage times, so the two levels are set up together.
        let capacity = Self::QUEUE_SIZE as usize;
        self.stage_scratch.clear();
        self.stage_scratch
            .resize(capacity, vk::PresentStageTimeEXT::default());
        self.scratch.clear();
        self.scratch
            .resize(capacity, vk::PastPresentationTimingEXT::default());
        for (i, timing) in self.scratch.iter_mut().enumerate() {
            timing.present_stage_count = 1;
            timing.p_present_stages = &mut self.stage_scratch[i];
        }

        let mut props = vk::PastPresentationTimingPropertiesEXT::default();
        props.presentation_timing_count = capacity as u32;
        props.p_presentation_timings = self.scratch.as_mut_ptr();

        let result = unsafe {
            (self.loader.fp().get_past_presentation_timing_ext)(self.device, &info, &mut props)
        };
        if result != vk::Result::SUCCESS && result != vk::Result::INCOMPLETE {
            self.note_failure(result);
            return;
        }
        self.failures = 0;

        for i in 0..(props.presentation_timing_count as usize).min(capacity) {
            let timing = self.scratch[i];
            let stage = self.stage_scratch[i];
            if stage.time == 0 || !stage.stage.contains(self.stage) {
                continue;
            }
            let displayed = match timing.time_domain {
                d if d == HOST_TIME_DOMAIN => HostInstant::from_host_domain(stage.time),
                vk::TimeDomainKHR::DEVICE => match clock {
                    Some(c) => c.ticks_to_time(stage.time),
                    None => continue,
                },
                vk::TimeDomainKHR::PRESENT_STAGE_LOCAL_EXT
                | vk::TimeDomainKHR::SWAPCHAIN_LOCAL_EXT => {
                    if !self.calibrated {
                        continue;
                    }
                    HostInstant::from_nanos(stage.time as i64 + self.calibration_offset)
                }
                // A domain we did not ask for and cannot place on our axis.
                _ => continue,
            };
            out.push(Sample {
                present_id: timing.present_id,
                displayed,
            });
        }
    }

    /// Whether this domain carries an epoch of its own.
    fn needs_calibration(&self) -> bool {
        matches!(
            self.time_domain,
            vk::TimeDomainKHR::PRESENT_STAGE_LOCAL_EXT | vk::TimeDomainKHR::SWAPCHAIN_LOCAL_EXT
        )
    }

    /// Place the local domain's epoch against ours.
    ///
    /// `VK_KHR_calibrated_timestamps` will read a swapchain's present-stage
    /// clock and the host clock in the same call when the stage is named
    /// through `VkSwapchainCalibratedTimestampInfoEXT`, so the offset between
    /// them is measured rather than inferred from when we happened to poll.
    fn calibrate(&mut self, instance: &ash::Instance, device: &ash::Device) {
        let swapchain_info = vk::SwapchainCalibratedTimestampInfoEXT::default()
            .swapchain(self.swapchain)
            .present_stage(self.stage)
            .time_domain_id(self.time_domain_id);

        let mut local = vk::CalibratedTimestampInfoKHR::default().time_domain(self.time_domain);
        local.p_next = (&swapchain_info as *const vk::SwapchainCalibratedTimestampInfoEXT).cast();
        let host = vk::CalibratedTimestampInfoKHR::default().time_domain(HOST_TIME_DOMAIN);

        let loader = ash::khr::calibrated_timestamps::Device::load(instance, device);
        let Ok((timestamps, _deviation)) =
            (unsafe { loader.get_calibrated_timestamps(&[local, host]) })
        else {
            return;
        };

        self.calibration_offset =
            HostInstant::from_host_domain(timestamps[1]).as_nanos() - timestamps[0] as i64;
        self.last_calibration = HostInstant::now();
        self.calibrated = true;
    }

    fn note_failure(&mut self, result: vk::Result) {
        self.failures += 1;
        if self.failures >= Self::MAX_FAILURES {
            tracing::warn!("present timing gave up after {result:?}; dropping it");
            self.healthy = false;
        }
    }
}

/// Where the display's refresh boundaries are.
///
/// Both halves come from the driver: the period from
/// `vkGetSwapchainTimingPropertiesEXT`, the phase from real per-present times.
///
/// Nothing here is estimated from the spacing of presents, and that is
/// deliberate. The C++ used to fall back to measuring how far apart presents
/// landed and calling that the refresh period. It is not: an application running
/// at 20fps on a 120Hz panel produced a 50ms "refresh period", and pacing
/// against a grid six times too coarse moved the release by a whole coarse step
/// whenever GPU time wandered. The information needed to tell 50ms-with-misses
/// from a 50Hz panel is simply not in those samples.
#[derive(Default)]
pub struct VblankModel {
    nominal_interval: Option<std::time::Duration>,
    last_displayed: Option<HostInstant>,
    sample_count: u32,
    rejected: u32,
}

impl VblankModel {
    /// Outside this is a dropped frame, a mode change or a stall — not a
    /// refresh interval.
    const MIN_INTERVAL_NS: i64 = 1_000_000;
    const MAX_INTERVAL_NS: i64 = 100_000_000;
    /// Presents to have seen before the phase is worth trusting.
    const MIN_SAMPLES: u32 = 8;

    pub fn set_nominal_interval(&mut self, interval: Option<std::time::Duration>) {
        if interval.is_some() {
            self.nominal_interval = interval;
        }
    }

    pub fn add_sample(&mut self, sample: Sample) {
        if let Some(previous) = self.last_displayed {
            let delta = sample.displayed.duration_since(previous);
            if !(Self::MIN_INTERVAL_NS..=Self::MAX_INTERVAL_NS).contains(&delta) {
                self.rejected += 1;
                self.last_displayed = Some(sample.displayed);
                return;
            }
            self.sample_count = self.sample_count.saturating_add(1);
        }
        self.last_displayed = Some(sample.displayed);
    }

    /// Discards phase, keeps the interval. Used when the present stream is
    /// interrupted and the phase says nothing any more.
    pub fn reset_phase(&mut self) {
        self.last_displayed = None;
        self.sample_count = 0;
    }

    pub fn interval(&self) -> Option<std::time::Duration> {
        self.nominal_interval
    }

    pub fn is_usable(&self) -> bool {
        self.nominal_interval.is_some() && self.sample_count >= Self::MIN_SAMPLES
    }

    /// The most recent scanout we know about.
    pub fn last_displayed(&self) -> Option<HostInstant> {
        self.last_displayed
    }

    /// The first refresh boundary at or after `point`.
    pub fn boundary_at_or_after(&self, point: HostInstant) -> Option<HostInstant> {
        let interval = self.interval()?.as_nanos() as i64;
        let phase = self.last_displayed?;
        if !self.is_usable() || interval <= 0 {
            return None;
        }
        let delta = point.duration_since(phase);
        // Ceiling division, correct on both sides of the phase point.
        let steps = delta.div_euclid(interval) + i64::from(delta.rem_euclid(interval) != 0);
        Some(HostInstant::from_nanos(phase.as_nanos() + steps * interval))
    }

    /// When to start work taking `need`, so that it finishes just before a
    /// refresh rather than just after one.
    ///
    /// This is the whole of the pacing. Work released the moment a frame
    /// arrives finishes at an arbitrary point in the refresh cycle and then
    /// waits for the next boundary anyway -- the wait is not avoidable, only
    /// movable. Moving it in front of the work means a frame arriving during
    /// the wait replaces the one about to be drawn, so what reaches the screen
    /// is newer even though the drawing started later.
    ///
    /// `None` when there is nothing to pace against, and the caller should
    /// draw immediately: no measured interval, too few samples to trust the
    /// phase, or a phase that has gone stale.
    pub fn release_for(&self, now: HostInstant, need: std::time::Duration) -> Option<HostInstant> {
        let interval = self.interval()?.as_nanos() as i64;
        if interval <= 0 {
            return None;
        }
        let need_ns = need.as_nanos() as i64;

        // The first refresh still reachable if the work started right now.
        let boundary = self.boundary_at_or_after(HostInstant::from_nanos(
            now.as_nanos().saturating_add(need_ns),
        ))?;
        let release = boundary.as_nanos() - need_ns;

        // Exact, not a heuristic: aligning to a grid of period P can never
        // require waiting as long as P. Being asked to wait longer means the
        // phase this was computed from is stale, and stalling on a stale phase
        // is worse than not pacing at all.
        if release > now.as_nanos().saturating_add(interval) {
            return None;
        }
        Some(HostInstant::from_nanos(release.max(now.as_nanos())))
    }

    pub fn debug_rejected(&self) -> u32 {
        self.rejected
    }
}

#[cfg(test)]
mod pacing_tests {
    use super::*;
    use std::time::Duration;

    /// A model with a known 60 Hz grid, phase at t=0, enough samples to trust.
    fn model() -> VblankModel {
        let mut m = VblankModel::default();
        m.set_nominal_interval(Some(Duration::from_nanos(16_666_667)));
        for i in 0..=VblankModel::MIN_SAMPLES {
            m.add_sample(Sample {
                present_id: i as u64,
                displayed: HostInstant::from_nanos(i as i64 * 16_666_667),
            });
        }
        m
    }

    fn at(ns: i64) -> HostInstant {
        HostInstant::from_nanos(ns)
    }

    /// The point of the whole thing: work that takes 4 ms is released 4 ms
    /// before a boundary, so it lands on it rather than just after it.
    #[test]
    fn work_is_released_so_it_finishes_on_a_boundary() {
        let m = model();
        let phase = m.last_displayed().expect("phase");
        // Just after a refresh, which is the worst moment to start drawing.
        let now = at(phase.as_nanos() + 1_000_000);
        let release = m
            .release_for(now, Duration::from_millis(4))
            .expect("a grid to pace against");
        let finishes = release.as_nanos() + 4_000_000;
        let next = phase.as_nanos() + 16_666_667;
        assert_eq!(finishes, next, "work should finish exactly on the boundary");
        assert!(
            release.as_nanos() > now.as_nanos(),
            "and be held until then"
        );
    }

    /// Work that cannot make the coming boundary aims at the one after, rather
    /// than at a deadline already in the past.
    #[test]
    fn work_too_slow_for_the_next_refresh_aims_at_the_one_after() {
        let m = model();
        let phase = m.last_displayed().expect("phase");
        let now = at(phase.as_nanos() + 14_000_000);
        let release = m
            .release_for(now, Duration::from_millis(4))
            .expect("a grid to pace against");
        assert!(
            release.as_nanos() >= now.as_nanos(),
            "a release in the past would mean drawing late and calling it paced"
        );
        let finishes = release.as_nanos() + 4_000_000;
        assert_eq!(finishes, phase.as_nanos() + 2 * 16_666_667);
    }

    /// Aligning to a grid of period P never requires waiting P, so a wait that
    /// long means the phase is stale. Better to draw unpaced than to stall.
    #[test]
    fn the_hold_never_exceeds_one_interval() {
        let m = model();
        let phase = m.last_displayed().expect("phase");
        for offset in 0..40 {
            let now = at(phase.as_nanos() + offset * 500_000);
            if let Some(release) = m.release_for(now, Duration::from_millis(4)) {
                let held = release.as_nanos() - now.as_nanos();
                assert!(held >= 0, "a release before now is not a release");
                assert!(
                    held < 16_666_667,
                    "held {held} ns, which is longer than a refresh"
                );
            }
        }
    }

    /// Nothing to pace against is an answer, not a reason to guess: a model
    /// with no interval or too few samples must say so and let the caller draw.
    #[test]
    fn an_unusable_model_does_not_pace() {
        let empty = VblankModel::default();
        assert_eq!(empty.release_for(at(0), Duration::from_millis(4)), None);

        let mut no_samples = VblankModel::default();
        no_samples.set_nominal_interval(Some(Duration::from_nanos(16_666_667)));
        assert_eq!(
            no_samples.release_for(at(0), Duration::from_millis(4)),
            None
        );
    }

    /// Work longer than a refresh still gets a release rather than nothing:
    /// it simply aims further ahead.
    #[test]
    fn work_longer_than_a_refresh_still_paces() {
        let m = model();
        let phase = m.last_displayed().expect("phase");
        let now = at(phase.as_nanos() + 1_000_000);
        let release = m.release_for(now, Duration::from_millis(20));
        assert!(release.is_some());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(ns: i64) -> Sample {
        Sample {
            present_id: 0,
            displayed: HostInstant::from_nanos(ns),
        }
    }

    /// A model with no measured period cannot place a boundary, and must say so
    /// rather than inventing one — pacing against a guessed grid is what the
    /// C++ removed.
    #[test]
    fn without_an_interval_there_is_no_boundary() {
        let mut m = VblankModel::default();
        for i in 0..20 {
            m.add_sample(at(i * 16_666_667));
        }
        assert!(!m.is_usable());
        assert_eq!(m.boundary_at_or_after(HostInstant::from_nanos(0)), None);
    }

    /// Period and phase together place the next refresh.
    #[test]
    fn boundaries_land_on_the_measured_grid() {
        let mut m = VblankModel::default();
        m.set_nominal_interval(Some(std::time::Duration::from_nanos(16_666_667)));
        for i in 0..12 {
            m.add_sample(at(i * 16_666_667));
        }
        assert!(m.is_usable(), "twelve samples should be enough");

        let last = 11 * 16_666_667;
        // Exactly on a boundary stays there.
        assert_eq!(
            m.boundary_at_or_after(HostInstant::from_nanos(last)),
            Some(HostInstant::from_nanos(last))
        );
        // A nanosecond past one goes to the next.
        assert_eq!(
            m.boundary_at_or_after(HostInstant::from_nanos(last + 1)),
            Some(HostInstant::from_nanos(last + 16_666_667))
        );
        // Several periods ahead lands on the right one.
        assert_eq!(
            m.boundary_at_or_after(HostInstant::from_nanos(last + 16_666_667 * 3 - 5)),
            Some(HostInstant::from_nanos(last + 16_666_667 * 3))
        );
    }

    /// A gap that is not a refresh interval — a dropped frame, a mode change —
    /// must not be counted as phase evidence.
    #[test]
    fn implausible_gaps_are_rejected_not_averaged() {
        let mut m = VblankModel::default();
        m.set_nominal_interval(Some(std::time::Duration::from_nanos(16_666_667)));
        m.add_sample(at(0));
        m.add_sample(at(500_000_000)); // half a second: a stall
        assert_eq!(m.debug_rejected(), 1);
        assert!(!m.is_usable());
    }

    /// An interrupted present stream says nothing about where the display is,
    /// so the phase goes and has to be re-earned.
    #[test]
    fn reset_phase_keeps_the_interval_and_drops_the_phase() {
        let mut m = VblankModel::default();
        m.set_nominal_interval(Some(std::time::Duration::from_nanos(16_666_667)));
        for i in 0..12 {
            m.add_sample(at(i * 16_666_667));
        }
        assert!(m.is_usable());
        m.reset_phase();
        assert!(!m.is_usable());
        assert!(
            m.interval().is_some(),
            "the period was measured, not guessed"
        );
    }
}
