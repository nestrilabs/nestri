use std::collections::HashMap;

use ash::vk;

use crate::vulkan::VkCtx;
use crate::vulkan::passes::{PassConfig, PassFactory, PassType, PostProcessPass};
use crate::vulkan::timestamp_pool::{Span, TimestampPool};

struct ActivePass {
    config_index: usize,
    pass: Box<dyn PostProcessPass>,
    /// The span this pass wrote last frame, waiting to be read back.
    pending_span: Option<Span>,
    /// GPU time for this pass, from the most recent span that resolved.
    gpu_ns: u64,
}

pub struct PostProcessChain {
    factories: HashMap<PassType, Box<dyn PassFactory>>,
    configs: Vec<PassConfig>,
    passes: Vec<ActivePass>,
    config_version: u64,
    built_version: u64,
    dims_key: u64,
    pub stack_enabled: bool,
    pub output_width: u32,
    pub output_height: u32,
    /// Passes from the previous config that are awaiting safe destruction.
    /// Deferred by one frame so the GPU fence from N-2 can complete.
    pending_destroy: Vec<Box<dyn PostProcessPass>>,
    /// Query pool the passes are timed with. `None` until the first `process`,
    /// which is the first time a device is in hand.
    timestamps: Option<TimestampPool>,
    /// Pass types the stream makes meaningless, skipped whatever their own
    /// switch says: deblocking a codec with no blocks. Kept apart from
    /// `enabled`, which is the person's choice and comes back untouched when
    /// the stream changes again.
    suppressed: Vec<PassType>,
}

impl PostProcessChain {
    pub fn new() -> Self {
        Self {
            factories: HashMap::new(),
            configs: Vec::new(),
            passes: Vec::new(),
            config_version: 0,
            built_version: u64::MAX,
            dims_key: 0,
            stack_enabled: false,
            output_width: 0,
            output_height: 0,
            pending_destroy: Vec::new(),
            timestamps: None,
            suppressed: Vec::new(),
        }
    }

    pub fn register(&mut self, factory: Box<dyn PassFactory>) {
        let pt = factory.pass_type();
        self.factories.insert(pt, factory);
    }

    pub fn configs(&self) -> &[PassConfig] {
        &self.configs
    }

    pub fn add_pass(&mut self, pass_type: PassType) {
        self.configs.push(PassConfig {
            pass_type,
            enabled: true,
            params: pass_type.default_params(),
        });
        self.bump();
    }

    /// Drop the whole configured chain. For a measurement run that specifies
    /// its own chain rather than inheriting the interactive default.
    pub fn clear_passes(&mut self) {
        self.configs.clear();
        self.bump();
    }

    pub fn remove_pass(&mut self, index: usize) {
        if index < self.configs.len() {
            self.configs.remove(index);
            self.bump();
        }
    }

    pub fn move_pass(&mut self, index: usize, delta: i32) {
        if delta == 0 {
            return;
        }
        let new_i = if delta < 0 {
            index.checked_sub(delta.unsigned_abs() as usize)
        } else {
            let ni = index + delta as usize;
            if ni < self.configs.len() {
                Some(ni)
            } else {
                None
            }
        };
        if let Some(ni) = new_i {
            if ni < self.configs.len() {
                self.configs.swap(index, ni);
                self.bump();
            }
        }
    }

    /// Skip every pass of `pass_type`, or stop skipping them.
    pub fn set_suppressed(&mut self, pass_type: PassType, suppressed: bool) {
        let present = self.suppressed.contains(&pass_type);
        if suppressed && !present {
            self.suppressed.push(pass_type);
            self.bump();
        } else if !suppressed && present {
            self.suppressed.retain(|t| *t != pass_type);
            self.bump();
        }
    }

    /// Whether a configured pass actually runs.
    fn runs(&self, cfg: &PassConfig) -> bool {
        cfg.enabled && !self.suppressed.contains(&cfg.pass_type)
    }

    pub fn toggle_enabled(&mut self, index: usize) {
        if let Some(cfg) = self.configs.get_mut(index) {
            cfg.enabled = !cfg.enabled;
            self.bump();
        }
    }

    pub fn set_param(&mut self, config_index: usize, key: &str, value: f64) {
        if let Some(cfg) = self.configs.get_mut(config_index) {
            cfg.params.insert(key.to_string(), value);
        }
        for active in &mut self.passes {
            if active.config_index == config_index {
                if let Some(cfg) = self.configs.get(config_index) {
                    active.pass.set_params(&cfg.params);
                }
            }
        }
    }

    /// The image the chain last wrote, with the dimensions it was written at.
    /// `None` before the first `process()` or when the chain is disabled.
    ///
    /// This is the reconstruction's own output — after every enabled pass, and
    /// before the blit to the swapchain. Anything drawn over the presented
    /// image (cursor, overlay) is not in it, which is what makes it the thing
    /// a metric may be computed on.
    pub fn output_target(&self) -> Option<(vk::Image, u32, u32, vk::Format)> {
        let last = self.passes.last()?;
        let (w, h) = last.pass.output_dims();
        Some((last.pass.output_image(), w, h, last.pass.output_format()))
    }

    /// GPU time for the pass built from `config_index`, in nanoseconds.
    ///
    /// This is what the GPU's own timestamp queries say, not how long it took
    /// to *record* the pass's commands. It used to be the latter — a
    /// `std::time::Instant` around `encode`, which never waits for the GPU —
    /// and every per-pass cost in a `run.json` written before this change is
    /// therefore CPU command-recording time wearing the name of GPU time.
    ///
    /// It lags by a frame: the queries are read back without blocking, so a
    /// span becomes readable only after the submit that wrote it has
    /// completed. `None` until the first span resolves.
    pub fn pass_latency_for_config(&self, config_index: usize) -> Option<u64> {
        self.passes
            .iter()
            .find(|a| a.config_index == config_index)
            .and_then(|a| (a.gpu_ns > 0).then_some(a.gpu_ns))
    }

    pub fn process(
        &mut self,
        ctx: &mut VkCtx,
        cmd: vk::CommandBuffer,
        frame_view: vk::ImageView,
        game_w: u32,
        game_h: u32,
        surf_w: u32,
        surf_h: u32,
        fmt: vk::Format,
    ) -> Option<vk::ImageView> {
        if !self.stack_enabled || !self.configs.iter().any(|c| self.runs(c)) {
            return None;
        }

        let dims_key = hash_4u32(game_w, game_h, surf_w, surf_h);
        if dims_key != self.dims_key || self.config_version != self.built_version {
            self.dims_key = dims_key;
            self.built_version = self.config_version;

            // Destroy passes that were deferred from the previous config change.
            // By now the GPU fence from N-2 has completed, so it's safe.
            for pass in self.pending_destroy.drain(..) {
                pass.destroy(ctx);
            }

            // Move current passes to pending — they may still be in flight.
            // They'll be destroyed on the next config change (or shutdown).
            for active in self.passes.drain(..) {
                self.pending_destroy.push(active.pass);
            }

            let mut prev_output = frame_view;
            let mut curr_w = game_w;
            let mut curr_h = game_h;
            for (ci, cfg) in self.configs.iter().enumerate() {
                if !self.runs(cfg) {
                    continue;
                }
                let factory = &self.factories[&cfg.pass_type];
                if let Ok(mut pass) = factory.create(ctx, surf_w, surf_h, fmt) {
                    pass.prepare(ctx, prev_output, curr_w, curr_h);
                    let (pw, ph) = pass.output_dims();
                    curr_w = pw;
                    curr_h = ph;
                    prev_output = pass.output_image_view();
                    self.passes.push(ActivePass {
                        config_index: ci,
                        pass,
                        pending_span: None,
                        gpu_ns: 0,
                    });
                }
            }
            self.output_width = curr_w;
            self.output_height = curr_h;
        }

        if self.passes.is_empty() {
            return None;
        }

        if self.timestamps.is_none() {
            match TimestampPool::new(&ctx.instance, &ctx.device, ctx.pdevice) {
                Ok(pool) => self.timestamps = Some(pool),
                // A chain that cannot time itself still reconstructs frames.
                Err(e) => tracing::warn!("no GPU pass timing: {e:#}"),
            }
        }

        // Read last frame's spans before resetting the pool for this one.
        if let Some(pool) = self.timestamps.as_ref() {
            let clock = ctx.device_clock.as_ref();
            for active in &mut self.passes {
                if let Some(span) = active.pending_span.take() {
                    if let Some(timing) = pool.read(&ctx.device, span, clock) {
                        active.gpu_ns = timing.duration_ns;
                    }
                }
            }
        }

        let device = &ctx.device;

        // Re-bind the first pass's input descriptor to the current frame's
        // view — DMA-BUF frames change every frame so the descriptor set up
        // during prepare() points to a stale, possibly-destroyed image.
        self.passes[0].pass.rebind_input(ctx, frame_view);

        for active in &mut self.passes {
            if let Some(cfg) = self.configs.get(active.config_index) {
                active.pass.set_params(&cfg.params);
            }
        }

        if let Some(pool) = self.timestamps.as_mut() {
            // Reset must be recorded before any write in the same buffer:
            // reading a query that was reset but never written never resolves.
            pool.begin_frame(device, cmd);
            for active in &mut self.passes {
                let begin = pool.begin_span(device, cmd);
                active.pass.encode(device, cmd);
                active.pending_span = begin.and_then(|begin| pool.end_span(device, cmd, begin));
            }
        } else {
            for active in &mut self.passes {
                active.pass.encode(device, cmd);
            }
        }

        // Each pass transitions its own output to SHADER_READ_ONLY_OPTIMAL after encoding,
        // so the final output is already in the correct layout for the blit shader.
        self.passes.last().map(|a| a.pass.output_image_view())
    }

    fn bump(&mut self) {
        self.config_version = self.config_version.wrapping_add(1);
    }
}

fn hash_4u32(a: u32, b: u32, c: u32, d: u32) -> u64 {
    let mut h: u64 = 0;
    h ^= (a as u64).wrapping_mul(0x9E3779B97F4A7C15);
    h = h.rotate_left(17);
    h ^= (b as u64).wrapping_mul(0x9E3779B97F4A7C15);
    h = h.rotate_left(17);
    h ^= (c as u64).wrapping_mul(0x9E3779B97F4A7C15);
    h = h.rotate_left(17);
    h ^= (d as u64).wrapping_mul(0x9E3779B97F4A7C15);
    h
}
