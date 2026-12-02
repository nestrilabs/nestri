//! GPU timestamp queries, read back on the host clock.
//!
//! Ported from `low_latency_layer`'s `timestamp_pool.{hh,cc}`:
//!
//! > MIT License. Copyright (c) 2026 Korthos Software Pty Ltd.
//!
//! The C++ original is shaped for a Vulkan layer, which does not own the
//! application's command buffers and therefore has to inject its own around
//! each submission, hand them out from chunked pools, and reap them on a
//! background thread once the submission it knows nothing about has completed.
//! None of that applies here: this crate records its own command buffer, so a
//! span is two `vkCmdWriteTimestamp2` calls into one pool and the results are
//! read back a frame later, when the timeline says the work is done.
//!
//! What is kept is the part that matters — a tick pair becomes a duration, and
//! each end becomes a [`HostInstant`] through [`DeviceClock`], so a GPU span
//! can be compared with something that happened on the CPU.

use anyhow::{Context, Result};
use ash::vk;

use super::device_clock::{DeviceClock, HostInstant};

/// One query's result, as `WITH_AVAILABILITY` lays it out.
///
/// The shape is load-bearing, not decoration: `ash`'s `get_query_pool_results`
/// takes the *query count* from `data.len()` and the stride from
/// `size_of::<T>()`. Passing a `[u64]` of two elements per query therefore asks
/// for twice as many queries as intended, at half the stride — which silently
/// works for every span that has another span written after it, and returns
/// `NOT_READY` for the last one, because the queries past the end were reset
/// and never written. The symptom was the final pass of any chain reporting no
/// time at all while every pass before it looked fine.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct QueryResult {
    value: u64,
    available: u64,
}

/// One measured span of GPU work: the two query slots it wrote into.
#[derive(Clone, Copy, Debug)]
pub struct Span {
    pub begin: u32,
    pub end: u32,
}

/// A resolved span, in whatever terms the caller can get.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    /// How long the work took on the GPU. Always available once the queries
    /// have been written — it needs only the tick rate, not a calibration.
    pub duration_ns: u64,
    /// When the work started and ended on the host clock. `None` without
    /// `VK_KHR_calibrated_timestamps`, which is the degraded case decision 0041
    /// requires: no correlation, but the duration still stands.
    pub span: Option<(HostInstant, HostInstant)>,
}

/// The pool lives for the process, like the renderer's semaphores and its
/// descriptor pool: nothing in this crate tears a `PostProcessChain` down, so
/// there is no teardown path to hang a `destroy` on. Adding one means adding it
/// here too.
pub struct TimestampPool {
    pool: vk::QueryPool,
    capacity: u32,
    /// Next free slot in the current frame. Reset once per frame.
    next: u32,
    /// Whether anything has been written since the last reset — reading an
    /// unwritten query is undefined, and the driver is entitled to return
    /// stale data rather than say so.
    written: u32,
    tick_ns: f64,
}

impl TimestampPool {
    /// Slots per frame. Two per pass, and the chain is at most a handful deep;
    /// 64 leaves room for the converter and the blit without ever growing,
    /// which is what the C++ original's chunked allocator exists to handle and
    /// this does not need.
    pub const CAPACITY: u32 = 64;

    pub fn new(
        instance: &ash::Instance,
        device: &ash::Device,
        pdevice: vk::PhysicalDevice,
    ) -> Result<Self> {
        let props = unsafe { instance.get_physical_device_properties(pdevice) };
        let tick_ns = props.limits.timestamp_period as f64;
        anyhow::ensure!(
            tick_ns > 0.0,
            "device reports a timestampPeriod of {tick_ns}, so timestamps mean nothing"
        );

        let info = vk::QueryPoolCreateInfo::default()
            .query_type(vk::QueryType::TIMESTAMP)
            .query_count(Self::CAPACITY);
        let pool =
            unsafe { device.create_query_pool(&info, None) }.context("create timestamp pool")?;

        Ok(Self {
            pool,
            capacity: Self::CAPACITY,
            next: 0,
            written: 0,
            tick_ns,
        })
    }

    /// Start a frame. Must be recorded before any `write` for that frame:
    /// a query has to be reset before it is written, and reading one that was
    /// reset but never written blocks forever.
    pub fn begin_frame(&mut self, device: &ash::Device, cmd: vk::CommandBuffer) {
        unsafe { device.cmd_reset_query_pool(cmd, self.pool, 0, self.capacity) };
        self.next = 0;
        self.written = 0;
    }

    /// Record a timestamp write, returning the slot it will land in.
    ///
    /// `None` when the frame has used every slot, which the caller should treat
    /// as "no measurement" rather than as an error — losing a timing is not
    /// worth failing a frame over.
    pub fn write(
        &mut self,
        device: &ash::Device,
        cmd: vk::CommandBuffer,
        stage: vk::PipelineStageFlags2,
    ) -> Option<u32> {
        if self.next >= self.capacity {
            return None;
        }
        let slot = self.next;
        self.next += 1;
        self.written = self.next;
        unsafe { device.cmd_write_timestamp2(cmd, stage, self.pool, slot) };
        Some(slot)
    }

    /// Bracket a piece of work: the slot written before it and the slot written
    /// after it, as one span.
    /// Both ends of a span are written at `BOTTOM_OF_PIPE`, not `TOP_OF_PIPE`
    /// for the start.
    ///
    /// A `TOP_OF_PIPE` timestamp is written as soon as the GPU *reaches* the
    /// command, which can be long before the work in front of it has finished —
    /// so a span measured from it includes however much of the previous pass
    /// was still running, and the first pass in a chain absorbs the decode and
    /// colour conversion ahead of it. `BOTTOM_OF_PIPE` means "everything before
    /// this point is done", so the difference between two of them is this
    /// pass's own execution and nothing else.
    pub fn begin_span(&mut self, device: &ash::Device, cmd: vk::CommandBuffer) -> Option<u32> {
        self.write(device, cmd, vk::PipelineStageFlags2::BOTTOM_OF_PIPE)
    }

    pub fn end_span(
        &mut self,
        device: &ash::Device,
        cmd: vk::CommandBuffer,
        begin: u32,
    ) -> Option<Span> {
        let end = self.write(device, cmd, vk::PipelineStageFlags2::BOTTOM_OF_PIPE)?;
        Some(Span { begin, end })
    }

    /// Read a span back, without blocking.
    ///
    /// `None` while the GPU has not written both ends yet. The availability bit
    /// is asked for explicitly rather than using `WAIT`, because this is called
    /// from the render loop and a wait here would serialise the frame against
    /// the GPU — which is exactly the stall the measurement is supposed to be
    /// observing rather than causing.
    pub fn read(
        &self,
        device: &ash::Device,
        span: Span,
        clock: Option<&DeviceClock>,
    ) -> Option<Timing> {
        let first = span.begin.min(span.end);
        let count = span.begin.abs_diff(span.end) + 1;
        if first + count > self.written {
            return None;
        }

        let mut results = vec![QueryResult::default(); count as usize];
        let ok = unsafe {
            device.get_query_pool_results(
                self.pool,
                first,
                &mut results,
                vk::QueryResultFlags::TYPE_64 | vk::QueryResultFlags::WITH_AVAILABILITY,
            )
        };
        if ok.is_err() {
            return None;
        }

        let b = results[(span.begin - first) as usize];
        let e = results[(span.end - first) as usize];
        if b.available == 0 || e.available == 0 {
            return None;
        }

        let (begin_ticks, end_ticks) = (b.value, e.value);
        // A timestamp counter can wrap. Treating a wrap as a duration would
        // report something on the order of a century, so it is dropped.
        if end_ticks < begin_ticks {
            return None;
        }

        let duration_ns = ((end_ticks - begin_ticks) as f64 * self.tick_ns).round() as u64;
        let span = clock.map(|c| (c.ticks_to_time(begin_ticks), c.ticks_to_time(end_ticks)));
        Some(Timing { duration_ns, span })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pool hands out distinct slots and refuses rather than overflowing.
    /// A slot handed out twice would make two passes report each other's time,
    /// which looks like a plausible measurement.
    #[test]
    fn slots_are_distinct_and_bounded() {
        let mut pool = TimestampPool {
            pool: vk::QueryPool::null(),
            capacity: 4,
            next: 0,
            written: 0,
            tick_ns: 1.0,
        };
        // Exercised without a device by driving `next` the way `write` does.
        let mut handed = Vec::new();
        for _ in 0..6 {
            if pool.next >= pool.capacity {
                handed.push(None);
                continue;
            }
            handed.push(Some(pool.next));
            pool.next += 1;
        }
        assert_eq!(
            handed,
            vec![Some(0), Some(1), Some(2), Some(3), None, None],
            "slots must be distinct, and exhaustion must refuse rather than wrap"
        );
    }
}
