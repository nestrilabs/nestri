//! Compare two directories of frames and report the distribution, not the mean.
//!
//! Runs entirely on files: no GPU, no window, no driver. That is deliberate —
//! whoever holds the corpus can re-run this and get the same numbers, which is
//! what makes a dump evidence rather than an anecdote (0025).
//!
//! The reference does not have to come from nesvideo. For the ground truth it
//! should not: produce it straight from the lossless master, so no decoder,
//! sampler or format conversion of ours is between the reference and the truth.
//!
//!   ffmpeg -i master_1080.mkv -f image2 ref/frame_%06d.ppm
//!   nesvideo --from-file s540.h264 --file-fps 0 --output-size 1920x1080 \
//!            --passes deblock,easu,cas --dump-frames dist540
//!   nescompare --reference master_1080.mkv --distorted dist720
//!
//! Either side may be a directory of PPMs (what `--dump-frames` writes) or any
//! video file ffmpeg can open, which is decoded through a pipe and never
//! written to disk.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::Parser;
use nesvideo::metrics::{self, FrameMetrics};

#[derive(Parser, Debug)]
#[command(name = "nescompare")]
#[command(about = "Per-frame PSNR and SSIM between two directories of PPM frames")]
struct Args {
    /// Frames to measure against: the lossless master, or the arm being beaten.
    /// A directory of PPMs, or any video file ffmpeg can open.
    #[arg(long, value_name = "DIR|FILE")]
    reference: PathBuf,

    /// Frames under test: a `--dump-frames` directory, or a video file.
    #[arg(long, value_name = "DIR|FILE")]
    distorted: PathBuf,

    /// Skip this many reference frames before pairing.
    ///
    /// A last resort for a corpus whose two runs do not start on the same
    /// frame. Using it means the alignment is asserted rather than structural,
    /// so record that you did in the run's provenance notes.
    #[arg(long, default_value_t = 0)]
    offset: usize,

    /// Stop after this many frames. For a quick look at a long run.
    #[arg(long)]
    limit: Option<usize>,

    /// Write the per-frame numbers here as CSV, for plotting the tail.
    #[arg(long, value_name = "FILE")]
    csv: Option<PathBuf>,
}

/// Every `*.ppm` in `dir`, sorted by name. The dumper's zero-padded names make
/// lexical order the same as numeric order; anything else is refused so a
/// misnamed corpus cannot be silently compared out of order.
fn ppm_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
        .with_context(|| format!("read {}", dir.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "ppm"))
        .collect();
    v.sort();
    if v.is_empty() {
        bail!("{} contains no .ppm frames", dir.display());
    }
    let lengths: std::collections::HashSet<usize> = v
        .iter()
        .filter_map(|p| p.file_stem().map(|s| s.len()))
        .collect();
    if lengths.len() > 1 {
        bail!(
            "{} has frame names of differing length, so sorting them by name may not be sorting \
             them by frame number; rename them zero-padded (frame_000000.ppm)",
            dir.display()
        );
    }
    Ok(v)
}

/// Frames, from a directory of PPMs or straight out of a video file.
///
/// Reading a video through a pipe is not a convenience. The reference for one
/// arm is 600 frames of 1080p — 3.7 GB written and read back as files, for each
/// of twelve arms per title. Decoding the master as it is consumed writes
/// nothing, and removes the whole class of mistake where two directories of
/// frames are paired by filename and the filenames do not mean what they look
/// like they mean.
enum Frames {
    Dir {
        files: Vec<PathBuf>,
        next: usize,
    },
    Video {
        child: std::process::Child,
        name: String,
    },
}

impl Frames {
    fn open(path: &Path, skip: usize) -> Result<Self> {
        if path.is_dir() {
            let files = ppm_files(path)?;
            if skip >= files.len() {
                bail!(
                    "--offset {skip} but {} has {} frames",
                    path.display(),
                    files.len()
                );
            }
            return Ok(Frames::Dir { files, next: skip });
        }
        // Everything ffmpeg can open. `-f image2pipe -vcodec ppm` gives one P6
        // per frame on stdout, in presentation order, which is what a reference
        // is: what a viewer would have seen.
        let mut cmd = std::process::Command::new("ffmpeg");
        cmd.args(["-v", "error", "-i"])
            .arg(path)
            .args(["-f", "image2pipe", "-vcodec", "ppm", "-"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit());
        let child = cmd
            .spawn()
            .with_context(|| format!("running ffmpeg on {} — is it installed?", path.display()))?;
        let mut me = Frames::Video {
            child,
            name: path.display().to_string(),
        };
        for _ in 0..skip {
            if me.next()?.is_none() {
                bail!("--offset {skip} is past the end of {}", path.display());
            }
        }
        Ok(me)
    }

    fn next(&mut self) -> Result<Option<metrics::Image>> {
        match self {
            Frames::Dir { files, next } => {
                let Some(p) = files.get(*next) else {
                    return Ok(None);
                };
                *next += 1;
                metrics::read_ppm(p).map(Some)
            }
            Frames::Video { child, name } => {
                let out = child.stdout.as_mut().expect("piped");
                metrics::read_ppm_stream(out).with_context(|| format!("decoding {name}"))
            }
        }
    }

    fn label(&self) -> String {
        match self {
            Frames::Dir { files, .. } => files[0]
                .parent()
                .map_or_else(|| "<dir>".into(), |p| p.display().to_string()),
            Frames::Video { name, .. } => name.clone(),
        }
    }
}

impl Drop for Frames {
    fn drop(&mut self) {
        if let Frames::Video { child, .. } = self {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn main() -> Result<()> {
    let args = Args::parse();

    let mut refs = Frames::open(&args.reference, args.offset)?;
    let mut dist = Frames::open(&args.distorted, 0)?;
    let (ref_label, dist_label) = (refs.label(), dist.label());

    let limit = args.limit.unwrap_or(usize::MAX);
    let mut rows: Vec<FrameMetrics> = Vec::new();
    let mut dims: Option<(u32, u32)> = None;

    for i in 0.. {
        if i >= limit {
            break;
        }
        let (r, d) = (refs.next()?, dist.next()?);
        // A count mismatch is refused rather than truncated. Truncating pairs
        // frame n against frame n for a while and then stops, which looks like a
        // result; the usual cause is a benchmark that ran for a fixed *duration*
        // instead of a fixed frame count, and that is a corpus to re-cut, not to
        // trim silently.
        let (r, d) = match (r, d) {
            (Some(r), Some(d)) => (r, d),
            (None, None) => break,
            (Some(_), None) => bail!(
                "the distorted run ended after {i} frames but the reference has more.\n\
                 These runs do not describe the same frames, so no per-frame metric between \
                 them means anything."
            ),
            (None, Some(_)) => bail!(
                "the reference ended after {i} frames but the distorted run has more.\n\
                 These runs do not describe the same frames, so no per-frame metric between \
                 them means anything."
            ),
        };

        if (r.width, r.height) != (d.width, d.height) {
            bail!(
                "frame {i}: reference is {}x{} but distorted is {}x{}.\n\
                 Nothing here resamples: a comparison across resolutions would be measuring the \
                 resampler. Re-run the distorted arm with --output-size {}x{}.",
                r.width,
                r.height,
                d.width,
                d.height,
                r.width,
                r.height
            );
        }
        if let Some(prev) = dims {
            if prev != (r.width, r.height) {
                bail!(
                    "frame {i} is {}x{}, but earlier frames were {}x{}",
                    r.width,
                    r.height,
                    prev.0,
                    prev.1
                );
            }
        } else {
            dims = Some((r.width, r.height));
        }

        let (lr, ld) = (r.luma(), d.luma());
        rows.push(FrameMetrics {
            index: i as u64,
            psnr_rgb: metrics::psnr_rgb(&r, &d),
            psnr_luma: metrics::psnr_luma(&lr, &ld),
            ssim: metrics::ssim_luma(&lr, &ld, r.width as usize, r.height as usize),
        });

        if (i + 1) % 100 == 0 {
            eprintln!("  {} frames", i + 1);
        }
    }

    if rows.is_empty() {
        bail!("no frames were compared");
    }

    if let Some(path) = &args.csv {
        let mut out = String::from("index,psnr_rgb_db,psnr_luma_db,ssim\n");
        for r in &rows {
            let f = |v: Option<f64>| v.map(|x| format!("{x:.4}")).unwrap_or_else(|| "inf".into());
            out.push_str(&format!(
                "{},{},{},{:.6}\n",
                r.index,
                f(r.psnr_rgb),
                f(r.psnr_luma),
                r.ssim
            ));
        }
        std::fs::write(path, out).with_context(|| format!("write {}", path.display()))?;
    }

    // 0038 reports percentiles, not means: a gate that a mean passes and the
    // worst 5% of frames fails is a gate that ships visible artefacts. PSNR and
    // SSIM are the right way up (higher is better), so the tail to watch is the
    // *low* end — p5, not p95.
    let mut ssim: Vec<f64> = rows.iter().map(|r| r.ssim).collect();
    let mut plum: Vec<f64> = rows.iter().filter_map(|r| r.psnr_luma).collect();
    let identical = plum.len() != rows.len();
    ssim.sort_by(f64::total_cmp);
    plum.sort_by(f64::total_cmp);

    let (w, h) = dims.unwrap_or((0, 0));
    println!("{} frames at {w}x{h}", rows.len());
    println!("  reference: {ref_label}");
    println!("  distorted: {dist_label}");
    if identical {
        println!(
            "  note: {} frame(s) were byte-identical to the reference and are excluded from the \
             PSNR figures",
            rows.len() - plum.len()
        );
    }
    println!();
    println!("                    worst        p5       p50      mean");
    let mean = |v: &[f64]| v.iter().sum::<f64>() / v.len().max(1) as f64;
    if !plum.is_empty() {
        println!(
            "  PSNR luma (dB) {:9.3} {:9.3} {:9.3} {:9.3}",
            plum[0],
            metrics::percentile(&plum, 5.0),
            metrics::percentile(&plum, 50.0),
            mean(&plum)
        );
    }
    println!(
        "  SSIM luma      {:9.5} {:9.5} {:9.5} {:9.5}",
        ssim[0],
        metrics::percentile(&ssim, 5.0),
        metrics::percentile(&ssim, 50.0),
        mean(&ssim)
    );

    // The worst frame by name, because the next question is always "which one".
    if let Some(worst) = rows.iter().min_by(|a, b| a.ssim.total_cmp(&b.ssim)) {
        println!();
        println!(
            "  worst frame: index {} (ssim {:.5}{})",
            worst.index,
            worst.ssim,
            worst
                .psnr_luma
                .map(|p| format!(", psnr {p:.3} dB"))
                .unwrap_or_default()
        );
    }

    Ok(())
}
