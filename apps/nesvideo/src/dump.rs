//! Writing a run to disk: the reconstructed frames, and what produced them.
//!
//! A dump is only useful if a stranger can line it up against another dump
//! frame-for-frame, so two rules are enforced rather than documented:
//!
//!   1. **One file per decoded frame, named by its ordinal in the stream.**
//!      Never per redraw — the render loop redraws far more often than frames
//!      arrive, and a dump with duplicates has no alignment at all.
//!   2. **A gap is a failure, not a smaller dump.** If the ordinals are not
//!      contiguous the run is reported as bad, because 0038's `FLIP(Rn, Dn)`
//!      needs `Rn` and `Dn` to be the same frame and a hole silently shifts
//!      every frame after it.
//!
//! The sidecar records what the numbers are of: the parameter vector, the input,
//! the GPU, and per-frame pass timings. Per 0025, a benchmark without its
//! provenance is not evidence.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Serialize;

#[derive(Serialize)]
struct PassRecord {
    label: String,
    /// Parameters as configured for this run, e.g. `sharpness`.
    params: std::collections::BTreeMap<String, f64>,
    enabled: bool,
}

#[derive(Serialize)]
struct FrameRecord {
    /// Ordinal in the input stream, 0-based. The file is `frame_{index:06}.ppm`.
    index: u64,
    /// Per-pass GPU time for this frame, nanoseconds, in chain order.
    pass_ns: Vec<(String, u64)>,
}

#[derive(Serialize)]
struct Run {
    nesvideo_version: &'static str,
    /// Absolute path of the elementary stream that was replayed.
    input: String,
    input_sha256: Option<String>,
    codec: String,
    /// Dimensions of the decoder output — the internal resolution under test.
    decoded: Option<(u32, u32)>,
    /// Dimensions of the reconstruction output — what the frames on disk are.
    output: Option<(u32, u32)>,
    gpu: Option<String>,
    driver: Option<String>,
    /// How the YUV samples were read. Recorded because it is asserted by the
    /// caller rather than detected, and a wrong value costs more dB than
    /// reconstruction is being measured for.
    color_range: &'static str,
    color_matrix: &'static str,
    passes: Vec<PassRecord>,
    frames: Vec<FrameRecord>,
    /// Set when the ordinals were not contiguous. A run with this set must not
    /// be compared against anything.
    gaps: Vec<u64>,
}

pub struct FrameDumper {
    dir: PathBuf,
    run: Run,
    /// Ordinal the next dumped frame must have, for the contiguity check.
    expect: u64,
    written: u64,
}

impl FrameDumper {
    pub fn new(dir: &Path, input: &Path, codec: &str) -> Result<Self> {
        fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        // An old run's frames left in the directory would be silently paired
        // against this run's reference by a later metric pass.
        let stale: Vec<PathBuf> = fs::read_dir(dir)?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x == "ppm"))
            .collect();
        for p in &stale {
            fs::remove_file(p).ok();
        }
        if !stale.is_empty() {
            tracing::warn!(
                "removed {} stale .ppm files from {}",
                stale.len(),
                dir.display()
            );
        }

        Ok(Self {
            dir: dir.to_path_buf(),
            run: Run {
                nesvideo_version: env!("CARGO_PKG_VERSION"),
                input: input
                    .canonicalize()
                    .unwrap_or_else(|_| input.to_path_buf())
                    .display()
                    .to_string(),
                input_sha256: None,
                codec: codec.to_string(),
                decoded: None,
                output: None,
                gpu: None,
                driver: None,
                color_range: "tv",
                color_matrix: "bt709",
                passes: Vec::new(),
                frames: Vec::new(),
                gaps: Vec::new(),
            },
            expect: 0,
            written: 0,
        })
    }

    pub fn set_provenance(&mut self, gpu: Option<String>, driver: Option<String>) {
        self.run.gpu = gpu;
        self.run.driver = driver;
    }

    pub fn set_input_hash(&mut self, hex: String) {
        self.run.input_sha256 = Some(hex);
    }

    pub fn set_dims(&mut self, decoded: (u32, u32), output: (u32, u32)) {
        self.run.decoded = Some(decoded);
        self.run.output = Some(output);
    }

    pub fn set_passes(&mut self, configs: &[nesrecon::PassConfig]) {
        self.run.passes = configs
            .iter()
            .map(|c| PassRecord {
                label: c.pass_type.label().to_string(),
                params: c.params.iter().map(|(k, v)| (k.clone(), *v)).collect(),
                enabled: c.enabled,
            })
            .collect();
    }

    /// Write one frame. `index` is its ordinal in the input stream.
    pub fn write(
        &mut self,
        index: u64,
        dump: &nesrecon::FrameDump,
        pass_ns: Vec<(&'static str, u64)>,
    ) -> Result<()> {
        if index != self.expect {
            for missing in self.expect..index {
                self.run.gaps.push(missing);
            }
            tracing::error!(
                expected = self.expect,
                got = index,
                "frame dump is not contiguous — this run cannot be compared"
            );
        }
        self.expect = index + 1;

        let path = self.dir.join(format!("frame_{index:06}.ppm"));
        fs::write(&path, dump.to_ppm()).with_context(|| format!("write {}", path.display()))?;
        self.written += 1;

        self.run.frames.push(FrameRecord {
            index,
            pass_ns: pass_ns
                .into_iter()
                .map(|(l, n)| (l.to_string(), n))
                .collect(),
        });
        Ok(())
    }

    pub fn written(&self) -> u64 {
        self.written
    }

    /// Write the sidecar. Called on shutdown; a run without it is unusable, so
    /// failures here are loud.
    pub fn finish(&self) -> Result<()> {
        let path = self.dir.join("run.json");
        let json = serde_json::to_vec_pretty(&self.run).context("serialise run.json")?;
        fs::write(&path, json).with_context(|| format!("write {}", path.display()))?;
        if self.run.gaps.is_empty() {
            tracing::info!("dumped {} frames to {}", self.written, self.dir.display());
        } else {
            tracing::error!(
                "dumped {} frames to {} with {} gaps — DO NOT COMPARE THIS RUN",
                self.written,
                self.dir.display(),
                self.run.gaps.len()
            );
        }
        Ok(())
    }
}
