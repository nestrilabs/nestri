//! Correlating the GPU's clock with the host's.
//!
//! Ported from `low_latency_layer`'s `device_clock.{hh,cc}`:
//!
//! > MIT License. Copyright (c) 2026 Korthos Software Pty Ltd.
//!
//! A GPU timestamp is a tick count on a clock with its own epoch and its own
//! rate. To say when a frame's work actually happened you need both the rate
//! (`timestampPeriod`) and a point where the two clocks were read together,
//! which is what `VK_KHR_calibrated_timestamps` provides: one call returns a
//! device tick count and a host clock reading sampled as close together as the
//! driver can manage, plus the error bound on "as close together as".
//!
//! The host clock is whichever one Vulkan can calibrate against on this
//! platform: `CLOCK_MONOTONIC` on Unix, the performance counter on Windows.
//! [`HOST_TIME_DOMAIN`] names it and [`HostInstant::from_host_domain`] turns
//! its raw values into nanoseconds.
//!
//! The two clocks drift, so the pair is refreshed on a background thread once a
//! second.

use std::sync::{Arc, Condvar, Mutex, RwLock};

use anyhow::{Context, Result};
use ash::vk;

/// The Vulkan time domain [`HostInstant`] is measured in.
#[cfg(unix)]
pub const HOST_TIME_DOMAIN: vk::TimeDomainKHR = vk::TimeDomainKHR::CLOCK_MONOTONIC;
#[cfg(windows)]
pub const HOST_TIME_DOMAIN: vk::TimeDomainKHR = vk::TimeDomainKHR::QUERY_PERFORMANCE_COUNTER;

/// An instant on the host clock named by [`HOST_TIME_DOMAIN`], in nanoseconds.
///
/// Deliberately not `std::time::Instant` and deliberately not a bare `u64`.
/// The entire class of bug this module exists to prevent is comparing a GPU
/// number with a CPU one, and a distinct type is what makes that a compile
/// error rather than a plausible-looking measurement. The C++ this is ported
/// from makes the same choice for the same reason.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct HostInstant(i64);

impl HostInstant {
    /// Read the host clock. Same domain as `ticks_to_time`'s output, and the
    /// same one the driver is asked to calibrate against.
    #[cfg(unix)]
    pub fn now() -> Self {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // CLOCK_MONOTONIC cannot fail for a valid timespec.
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
        Self(ts.tv_sec as i64 * 1_000_000_000 + ts.tv_nsec as i64)
    }

    /// Read the host clock. Same domain as `ticks_to_time`'s output, and the
    /// same one the driver is asked to calibrate against.
    #[cfg(windows)]
    pub fn now() -> Self {
        let mut ticks = 0i64;
        // Cannot fail on anything since Windows XP.
        unsafe { windows_sys::Win32::System::Performance::QueryPerformanceCounter(&mut ticks) };
        Self::from_host_domain(ticks as u64)
    }

    /// Build an instant from a raw value the driver reported in
    /// [`HOST_TIME_DOMAIN`].
    ///
    /// `CLOCK_MONOTONIC` values are already nanoseconds. Performance counter
    /// values are counter ticks, and taking them for nanoseconds would put every
    /// driver-reported time on the wrong axis by the counter's rate.
    #[cfg(unix)]
    pub fn from_host_domain(raw: u64) -> Self {
        Self(raw as i64)
    }

    /// Build an instant from a raw value the driver reported in
    /// [`HOST_TIME_DOMAIN`].
    ///
    /// `CLOCK_MONOTONIC` values are already nanoseconds. Performance counter
    /// values are counter ticks, and taking them for nanoseconds would put every
    /// driver-reported time on the wrong axis by the counter's rate.
    #[cfg(windows)]
    pub fn from_host_domain(raw: u64) -> Self {
        // The counter's rate is fixed at boot, so one read serves the process.
        static FREQUENCY: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
        let frequency = *FREQUENCY.get_or_init(|| {
            let mut f = 0i64;
            unsafe { windows_sys::Win32::System::Performance::QueryPerformanceFrequency(&mut f) };
            f
        });
        // Widened so a counter that has run for days cannot overflow the
        // multiply.
        Self((raw as i128 * 1_000_000_000 / frequency as i128) as i64)
    }

    /// Build an instant from a nanosecond count already on this clock.
    pub fn from_nanos(nanos: i64) -> Self {
        Self(nanos)
    }

    pub fn as_nanos(self) -> i64 {
        self.0
    }

    /// Nanoseconds from `earlier` to `self`. Negative if `self` is earlier,
    /// which is a real possibility when one end came from the GPU.
    pub fn duration_since(self, earlier: Self) -> i64 {
        self.0 - earlier.0
    }
}

/// One reading of both clocks, and how far apart the two reads might have been.
#[derive(Clone, Copy, Debug)]
struct Calibration {
    device_ticks: u64,
    host_ns: i64,
    error_bound_ns: u64,
}

/// The recalibration thread's sleep, and the way to cut it short.
///
/// A plain `thread::sleep` between samples would make shutdown wait out the
/// remainder of a one-second nap, and shutdown here is not free to wait: the
/// device is destroyed the moment the join returns. A condvar lets `Drop` wake
/// the thread immediately.
#[derive(Default)]
struct Stop {
    flag: Mutex<bool>,
    wake: Condvar,
}

impl Stop {
    fn stop(&self) {
        *self.flag.lock().expect("stop poisoned") = true;
        self.wake.notify_all();
    }

    /// Sleep for `period`, or until stopped. Returns true if it should stop.
    fn sleep_or_stop(&self, period: std::time::Duration) -> bool {
        let guard = self.flag.lock().expect("stop poisoned");
        let (guard, _) = self
            .wake
            .wait_timeout_while(guard, period, |stopped| !*stopped)
            .expect("stop poisoned");
        *guard
    }
}

pub struct DeviceClock {
    /// Nanoseconds per device tick, from `VkPhysicalDeviceLimits`.
    tick_ns: f64,
    calibration: Arc<RwLock<Calibration>>,
    stop: Arc<Stop>,
    /// The recalibration thread, kept so `Drop` can join it.
    ///
    /// It calls `vkGetCalibratedTimestampsKHR` on the device this clock was
    /// built from. Signalling it to stop and returning is not enough — the
    /// caller destroys that device immediately afterwards, and a thread still
    /// inside the call is then making driver calls through destroyed handles.
    /// Joining is what makes "the clock is dropped" mean "nothing is using the
    /// device any more".
    worker: Option<std::thread::JoinHandle<()>>,
}

impl DeviceClock {
    /// How often the background thread re-reads both clocks.
    const CALIBRATION_PERIOD: std::time::Duration = std::time::Duration::from_secs(1);

    /// Build a clock, or `None` if the device cannot calibrate.
    ///
    /// `VK_KHR_calibrated_timestamps` is not universally present, and per
    /// decision 0041 hosts are customer-supplied and heterogeneous, so its
    /// absence has to degrade rather than fail: the caller loses GPU-to-host
    /// correlation and keeps everything else.
    pub fn new(
        instance: &ash::Instance,
        device: &ash::Device,
        pdevice: vk::PhysicalDevice,
        supported: bool,
    ) -> Option<Self> {
        if !supported {
            tracing::warn!(
                "VK_KHR_calibrated_timestamps not available: GPU timestamps cannot be \
                 placed on the host clock, so anything pacing against them falls back \
                 to host-side timing"
            );
            return None;
        }

        let tick_ns = unsafe { instance.get_physical_device_properties(pdevice) }
            .limits
            .timestamp_period as f64;
        if tick_ns <= 0.0 {
            tracing::warn!("device reports a timestampPeriod of {tick_ns}; no GPU clock");
            return None;
        }

        let loader = ash::khr::calibrated_timestamps::Device::load(instance, device);
        let first = match Self::sample(&loader) {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("calibrated timestamps unusable ({e:#}); no GPU clock");
                return None;
            }
        };

        let calibration = Arc::new(RwLock::new(first));
        let stop = Arc::new(Stop::default());

        let worker = {
            let calibration = calibration.clone();
            let stop = stop.clone();
            std::thread::Builder::new()
                .name("nesrecon-device-clock".into())
                .spawn(move || {
                    while !stop.sleep_or_stop(Self::CALIBRATION_PERIOD) {
                        match Self::sample(&loader) {
                            Ok(c) => *calibration.write().expect("calibration poisoned") = c,
                            // A driver that starts refusing is not worth
                            // shouting about every second; the last good pair
                            // keeps being used and drifts slowly.
                            Err(e) => tracing::debug!("recalibration failed: {e:#}"),
                        }
                    }
                })
                .ok()?
        };

        Some(Self {
            tick_ns,
            calibration,
            stop,
            worker: Some(worker),
        })
    }

    fn sample(loader: &ash::khr::calibrated_timestamps::Device) -> Result<Calibration> {
        let infos = [
            vk::CalibratedTimestampInfoKHR::default().time_domain(vk::TimeDomainKHR::DEVICE),
            vk::CalibratedTimestampInfoKHR::default().time_domain(HOST_TIME_DOMAIN),
        ];
        let (timestamps, deviation) = unsafe { loader.get_calibrated_timestamps(&infos) }
            .context("get_calibrated_timestamps")?;

        Ok(Calibration {
            device_ticks: timestamps[0],
            host_ns: HostInstant::from_host_domain(timestamps[1]).as_nanos(),
            error_bound_ns: deviation,
        })
    }

    /// Place a GPU tick count on the host clock.
    ///
    /// The subtraction is done in signed arithmetic on purpose: `ticks` is
    /// routinely *older* than the calibration point, because a query is read
    /// back after the fact.
    pub fn ticks_to_time(&self, ticks: u64) -> HostInstant {
        let c = *self.calibration.read().expect("calibration poisoned");
        let diff = if c.device_ticks > ticks {
            -((c.device_ticks - ticks) as i64)
        } else {
            (ticks - c.device_ticks) as i64
        };
        // `round`, not the `+ 0.5` the C++ uses. Adding a half and truncating
        // rounds toward zero on the negative side, and negative is the common
        // case here: a query is read back after the calibration point it is
        // being placed against, so `ticks` is almost always the older number.
        let diff_ns = (diff as f64 * self.tick_ns).round() as i64;
        HostInstant(c.host_ns + diff_ns)
    }

    /// The driver's own bound on how far apart the two clock reads were, in
    /// nanoseconds. Any correlation this clock produces is good to within it
    /// and no better.
    pub fn error_bound_ns(&self) -> u64 {
        self.calibration
            .read()
            .expect("calibration poisoned")
            .error_bound_ns
    }

    /// Nanoseconds per device tick.
    pub fn tick_ns(&self) -> f64 {
        self.tick_ns
    }
}

impl Drop for DeviceClock {
    fn drop(&mut self) {
        self.stop.stop();
        if let Some(worker) = self.worker.take() {
            // Blocking, and deliberately so. The one thing the caller must be
            // able to rely on is that no calibration call is in flight once the
            // clock is gone, because the next thing it does is destroy the
            // device.
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The arithmetic, without a device: a calibration pair and a tick rate are
    /// all `ticks_to_time` uses.
    fn fixture(tick_ns: f64, device_ticks: u64, host_ns: i64) -> DeviceClock {
        DeviceClock {
            tick_ns,
            calibration: Arc::new(RwLock::new(Calibration {
                device_ticks,
                host_ns,
                error_bound_ns: 0,
            })),
            stop: Arc::new(Stop::default()),
            worker: None,
        }
    }

    /// TODO.md item 1's first test: monotonic ticks must map to monotonic
    /// times. A mapping that folds or reverses would place a frame's end before
    /// its start, which reads as a negative frame time rather than as an error.
    #[test]
    fn monotonic_ticks_give_monotonic_times() {
        let clock = fixture(1.0, 1_000_000, 5_000_000_000);
        let mut previous = clock.ticks_to_time(0);
        for ticks in (0..4_000_000u64).step_by(9_973) {
            let now = clock.ticks_to_time(ticks);
            assert!(
                now >= previous,
                "ticks {ticks} went backwards: {now:?} < {previous:?}"
            );
            previous = now;
        }
    }

    /// Ticks on either side of the calibration point both have to work. The
    /// common case is *older*, because a query is read back after the fact, and
    /// an unsigned subtraction there wraps to something enormous rather than
    /// going negative.
    #[test]
    fn ticks_before_the_calibration_point_go_backwards_not_around() {
        let clock = fixture(1.0, 1_000_000, 5_000_000_000);
        let at = clock.ticks_to_time(1_000_000);
        let before = clock.ticks_to_time(999_000);
        let after = clock.ticks_to_time(1_001_000);
        assert_eq!(at.as_nanos(), 5_000_000_000);
        assert_eq!(before.as_nanos(), 5_000_000_000 - 1_000);
        assert_eq!(after.as_nanos(), 5_000_000_000 + 1_000);
        // Symmetric about the calibration point: a tick the same distance
        // either side must land the same distance either side in nanoseconds.
        assert_eq!(
            at.duration_since(before),
            after.duration_since(at),
            "rounding is biased on one side"
        );
    }

    /// `timestampPeriod` is not 1 on most hardware — RADV reports 1.0 but many
    /// devices report 38.4 or similar — so the rate has to be applied, not
    /// assumed.
    #[test]
    fn the_tick_rate_is_applied() {
        let clock = fixture(38.4615, 0, 0);
        // 1000 ticks at 38.4615 ns each is 38461.5 ns, rounded to nearest.
        assert_eq!(clock.ticks_to_time(1_000).as_nanos(), 38_462);
    }

    /// A host instant is not an `Instant` and the two cannot be mixed, but the
    /// clock it reads must still move forwards.
    #[test]
    fn host_instants_advance() {
        let a = HostInstant::now();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let b = HostInstant::now();
        assert!(b > a, "{b:?} !> {a:?}");
        assert!(b.duration_since(a) >= 1_000_000, "less than a millisecond");
    }
}
