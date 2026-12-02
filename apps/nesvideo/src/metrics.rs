//! Comparing two directories of frames, frame by frame.
//!
//! Decision 0038 makes perceptual quality a gate rather than a score, and its
//! terms are percentiles over a corpus — `F = p95ₙ FLIP(Rₙ, Dₙ)` — not means.
//! That shape is what is implemented here; the metric inside it is not FLIP yet.
//!
//! **Why PSNR and SSIM first.** 0038's thresholds are not calibrated, so no
//! metric here can gate anything today. What the corpus has to answer first is
//! coarser: does 540p reconstructed to 1080p beat 1080p direct at equal
//! bitrate? A metric only has to *order* those two runs to answer it, and PSNR
//! and SSIM order them with no third-party code and nothing to calibrate. When
//! a threshold is calibrated, the percentile machinery below is what FLIP drops
//! into; the reporting shape does not change.
//!
//! Everything here works on files. It needs no GPU, no window and no driver, so
//! anyone holding the corpus can re-run it — which is the whole point of
//! writing the frames to disk in the first place.

use std::path::Path;

use anyhow::{Context, Result, bail};

/// A decoded PPM. Reference frames come from `ffmpeg -i master.mkv -f image2`,
/// distorted frames from `nesvideo --dump-frames`; both are P6.
pub struct Image {
    pub width: u32,
    pub height: u32,
    /// `width * height * 3`, R,G,B per pixel.
    pub rgb: Vec<u8>,
}

impl Image {
    /// Rec.709 luma, the plane both metrics are computed on. Coefficients match
    /// the ones the YUV conversion uses, so a luma comparison here is measuring
    /// the same quantity the encoder spent its bits on.
    pub fn luma(&self) -> Vec<f32> {
        self.rgb
            .chunks_exact(3)
            .map(|p| 0.2126 * p[0] as f32 + 0.7152 * p[1] as f32 + 0.0722 * p[2] as f32)
            .collect()
    }
}

/// Parse a binary PPM (P6). Deliberately strict: a header this does not
/// understand is a corpus problem, not something to guess at.
/// `(width, height)` from a P6 header, and the offset where pixels begin.
fn parse_ppm_header(data: &[u8]) -> Result<(u32, u32, usize)> {
    let mut pos = 0usize;
    let mut fields: Vec<u64> = Vec::new();

    if data.len() < 2 || &data[0..2] != b"P6" {
        bail!("not a binary PPM (expected magic P6)");
    }
    pos += 2;

    // Three whitespace-separated integers, with `#` comments allowed anywhere.
    while fields.len() < 3 {
        if pos >= data.len() {
            bail!("truncated PPM header");
        }
        let b = data[pos];
        if b == b'#' {
            while pos < data.len() && data[pos] != b'\n' {
                pos += 1;
            }
        } else if b.is_ascii_whitespace() {
            pos += 1;
        } else if b.is_ascii_digit() {
            let start = pos;
            while pos < data.len() && data[pos].is_ascii_digit() {
                pos += 1;
            }
            fields.push(std::str::from_utf8(&data[start..pos])?.parse()?);
        } else {
            bail!("unexpected byte {b:#x} in PPM header");
        }
    }
    // Exactly one whitespace byte separates the header from the pixels.
    if pos >= data.len() || !data[pos].is_ascii_whitespace() {
        bail!("PPM header is not terminated by whitespace");
    }
    pos += 1;

    let (width, height, maxval) = (fields[0], fields[1], fields[2]);
    if maxval != 255 {
        bail!("PPM maxval is {maxval}; only 8-bit (255) is supported");
    }
    Ok((width as u32, height as u32, pos))
}

pub fn parse_ppm(data: &[u8]) -> Result<Image> {
    let (width, height, pos) = parse_ppm_header(data)?;
    let want = (width as usize) * (height as usize) * 3;
    let body = &data[pos..];
    if body.len() < want {
        bail!(
            "PPM is truncated: {} bytes of pixels, expected {want}",
            body.len()
        );
    }
    Ok(Image {
        width,
        height,
        rgb: body[..want].to_vec(),
    })
}

/// Read one PPM from a stream, leaving the reader positioned at the next.
///
/// The point of this is the reference: 600 frames of 1080p is 3.7 GB as files
/// on disk, per arm, and there are twelve arms per title. Decoding the master
/// through a pipe costs nothing and never writes anything.
pub fn read_ppm_stream<R: std::io::Read>(r: &mut R) -> Result<Option<Image>> {
    // The header is short and self-delimiting: read it a byte at a time so the
    // reader stops exactly where the pixels begin.
    let mut header = Vec::with_capacity(32);
    let mut fields = 0;
    let mut in_number = false;
    loop {
        let mut b = [0u8; 1];
        match r.read(&mut b) {
            Ok(0) if header.is_empty() => return Ok(None), // clean end of stream
            Ok(0) => bail!("stream ended inside a PPM header"),
            Ok(_) => {}
            Err(e) => return Err(e).context("reading PPM header"),
        }
        header.push(b[0]);
        if header.len() > 2 {
            if b[0].is_ascii_digit() {
                in_number = true;
            } else if in_number {
                in_number = false;
                fields += 1;
                // width, height, maxval, then one whitespace byte: pixels next.
                if fields == 3 {
                    break;
                }
            }
        }
        if header.len() > 128 {
            bail!("not a PPM: no valid header in the first 128 bytes");
        }
    }

    let head = parse_ppm_header(&header)?;
    let mut rgb = vec![0u8; (head.0 * head.1 * 3) as usize];
    r.read_exact(&mut rgb)
        .context("stream ended inside PPM pixel data")?;
    Ok(Some(Image {
        width: head.0,
        height: head.1,
        rgb,
    }))
}

pub fn read_ppm(path: &Path) -> Result<Image> {
    let data = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
    parse_ppm(&data).with_context(|| format!("parse {}", path.display()))
}

/// Peak signal-to-noise ratio in dB over the RGB samples. `None` when the
/// images are identical — the ratio is infinite and saying so is more honest
/// than returning a large number.
pub fn psnr_rgb(a: &Image, b: &Image) -> Option<f64> {
    let mut sum = 0f64;
    for (x, y) in a.rgb.iter().zip(b.rgb.iter()) {
        let d = *x as f64 - *y as f64;
        sum += d * d;
    }
    let mse = sum / a.rgb.len() as f64;
    if mse == 0.0 {
        return None;
    }
    Some(10.0 * (255.0f64 * 255.0 / mse).log10())
}

/// Same, on the luma plane. The number to quote when comparing against an
/// encoder's own figures, which are almost always luma-only.
pub fn psnr_luma(a: &[f32], b: &[f32]) -> Option<f64> {
    let mut sum = 0f64;
    for (x, y) in a.iter().zip(b.iter()) {
        let d = *x as f64 - *y as f64;
        sum += d * d;
    }
    let mse = sum / a.len() as f64;
    if mse == 0.0 {
        return None;
    }
    Some(10.0 * (255.0f64 * 255.0 / mse).log10())
}

/// 11-tap Gaussian, σ = 1.5 — the window from Wang et al. 2004, so the numbers
/// are comparable with everyone else's SSIM rather than merely self-consistent.
fn gaussian_11() -> [f32; 11] {
    let sigma = 1.5f32;
    let mut k = [0f32; 11];
    let mut sum = 0f32;
    for (i, v) in k.iter_mut().enumerate() {
        let x = i as f32 - 5.0;
        *v = (-(x * x) / (2.0 * sigma * sigma)).exp();
        sum += *v;
    }
    for v in k.iter_mut() {
        *v /= sum;
    }
    k
}

/// Separable convolution with symmetric edge extension.
fn blur(src: &[f32], w: usize, h: usize, k: &[f32; 11]) -> Vec<f32> {
    let mut tmp = vec![0f32; src.len()];
    let clamp = |v: isize, hi: usize| -> usize { v.clamp(0, hi as isize - 1) as usize };
    for y in 0..h {
        for x in 0..w {
            let mut acc = 0f32;
            for (i, kv) in k.iter().enumerate() {
                let sx = clamp(x as isize + i as isize - 5, w);
                acc += kv * src[y * w + sx];
            }
            tmp[y * w + x] = acc;
        }
    }
    let mut out = vec![0f32; src.len()];
    for y in 0..h {
        for x in 0..w {
            let mut acc = 0f32;
            for (i, kv) in k.iter().enumerate() {
                let sy = clamp(y as isize + i as isize - 5, h);
                acc += kv * tmp[sy * w + x];
            }
            out[y * w + x] = acc;
        }
    }
    out
}

/// Mean SSIM over the luma plane, Gaussian-weighted, as in Wang et al. 2004.
pub fn ssim_luma(a: &[f32], b: &[f32], w: usize, h: usize) -> f64 {
    const C1: f32 = (0.01 * 255.0) * (0.01 * 255.0);
    const C2: f32 = (0.03 * 255.0) * (0.03 * 255.0);
    let k = gaussian_11();

    let mu_a = blur(a, w, h, &k);
    let mu_b = blur(b, w, h, &k);
    let aa: Vec<f32> = a.iter().map(|v| v * v).collect();
    let bb: Vec<f32> = b.iter().map(|v| v * v).collect();
    let ab: Vec<f32> = a.iter().zip(b).map(|(x, y)| x * y).collect();
    let saa = blur(&aa, w, h, &k);
    let sbb = blur(&bb, w, h, &k);
    let sab = blur(&ab, w, h, &k);

    let mut total = 0f64;
    for i in 0..a.len() {
        let (ma, mb) = (mu_a[i], mu_b[i]);
        let va = saa[i] - ma * ma;
        let vb = sbb[i] - mb * mb;
        let cov = sab[i] - ma * mb;
        let num = (2.0 * ma * mb + C1) * (2.0 * cov + C2);
        let den = (ma * ma + mb * mb + C1) * (va + vb + C2);
        total += (num / den) as f64;
    }
    total / a.len() as f64
}

/// One frame's numbers. `psnr_*` is `None` for an identical pair.
pub struct FrameMetrics {
    pub index: u64,
    pub psnr_rgb: Option<f64>,
    pub psnr_luma: Option<f64>,
    pub ssim: f64,
}

/// Percentile of a sorted-ascending slice, by nearest rank. `p` in `[0, 100]`.
pub fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    let rank = (p / 100.0 * (sorted.len() - 1) as f64).round() as usize;
    sorted[rank.min(sorted.len() - 1)]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn img(w: u32, h: u32, fill: u8) -> Image {
        Image {
            width: w,
            height: h,
            rgb: vec![fill; (w * h * 3) as usize],
        }
    }

    fn ppm(w: u32, h: u32, fill: u8) -> Vec<u8> {
        let mut v = format!("P6\n{w} {h}\n255\n").into_bytes();
        v.extend(std::iter::repeat_n(fill, (w * h * 3) as usize));
        v
    }

    #[test]
    fn round_trips_a_ppm() {
        let img = parse_ppm(&ppm(4, 3, 7)).unwrap();
        assert_eq!((img.width, img.height), (4, 3));
        assert_eq!(img.rgb.len(), 36);
        assert!(img.rgb.iter().all(|&b| b == 7));
    }

    #[test]
    fn accepts_comments_and_odd_whitespace() {
        let mut v = b"P6\n# written by something\n 4  3 \n255 ".to_vec();
        v.extend(std::iter::repeat_n(9u8, 36));
        let img = parse_ppm(&v).unwrap();
        assert_eq!((img.width, img.height), (4, 3));
        assert_eq!(img.rgb[0], 9);
    }

    #[test]
    fn rejects_what_it_cannot_read_rather_than_guessing() {
        assert!(parse_ppm(b"P3\n4 3\n255\n").is_err(), "ASCII PPM");
        assert!(parse_ppm(&ppm(4, 3, 0)[..20]).is_err(), "truncated body");
        let mut sixteen_bit = b"P6\n2 2\n65535\n".to_vec();
        sixteen_bit.extend(std::iter::repeat_n(0u8, 24));
        assert!(parse_ppm(&sixteen_bit).is_err(), "16-bit");
    }

    #[test]
    fn an_identical_pair_has_no_error_at_all() {
        let a = img(16, 16, 128);
        let b = img(16, 16, 128);
        assert!(psnr_rgb(&a, &b).is_none());
        let (la, lb) = (a.luma(), b.luma());
        assert!(psnr_luma(&la, &lb).is_none());
        assert!((ssim_luma(&la, &lb, 16, 16) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn psnr_matches_the_closed_form() {
        // Every sample differs by exactly 1, so MSE = 1 and
        // PSNR = 10 log10(255^2) = 48.1308 dB.
        let a = img(8, 8, 100);
        let b = img(8, 8, 101);
        let p = psnr_rgb(&a, &b).unwrap();
        assert!((p - 48.1308).abs() < 1e-3, "got {p}");

        // A difference of 16 is 24.0484 dB: 10 log10(255^2 / 256).
        let c = img(8, 8, 116);
        let p = psnr_rgb(&a, &c).unwrap();
        assert!((p - 24.0484).abs() < 1e-3, "got {p}");
    }

    #[test]
    fn more_error_is_always_worse_on_both_metrics() {
        // A structured image, so SSIM has variance to work with — on a flat
        // field its structure term is degenerate and the test proves nothing.
        let (w, h) = (64usize, 64usize);
        let base: Vec<f32> = (0..w * h)
            .map(|i| {
                let (x, y) = (i % w, i / w);
                (((x * 7 + y * 13) % 251) as f32).min(255.0)
            })
            .collect();

        let mut last_psnr = f64::INFINITY;
        let mut last_ssim = 1.0f64;
        for amp in [2.0f32, 8.0, 32.0] {
            let noisy: Vec<f32> = base
                .iter()
                .enumerate()
                .map(|(i, v)| (v + if i % 2 == 0 { amp } else { -amp }).clamp(0.0, 255.0))
                .collect();
            let p = psnr_luma(&base, &noisy).unwrap();
            let s = ssim_luma(&base, &noisy, w, h);
            assert!(
                p < last_psnr,
                "psnr rose with more noise: {p} >= {last_psnr}"
            );
            assert!(
                s < last_ssim,
                "ssim rose with more noise: {s} >= {last_ssim}"
            );
            assert!((0.0..=1.0).contains(&s), "ssim out of range: {s}");
            last_psnr = p;
            last_ssim = s;
        }
    }

    #[test]
    fn ssim_is_symmetric() {
        let (w, h) = (32usize, 32usize);
        let a: Vec<f32> = (0..w * h).map(|i| (i % 200) as f32).collect();
        let b: Vec<f32> = (0..w * h).map(|i| ((i * 3) % 200) as f32).collect();
        let ab = ssim_luma(&a, &b, w, h);
        let ba = ssim_luma(&b, &a, w, h);
        assert!((ab - ba).abs() < 1e-9, "{ab} vs {ba}");
    }

    #[test]
    fn streams_back_to_back_frames_and_stops_cleanly() {
        let mut stream = ppm(4, 3, 1);
        stream.extend(ppm(4, 3, 2));
        stream.extend(ppm(4, 3, 3));
        let mut r = std::io::Cursor::new(stream);

        for expect in [1u8, 2, 3] {
            let img = read_ppm_stream(&mut r).unwrap().expect("a frame");
            assert_eq!((img.width, img.height), (4, 3));
            assert!(img.rgb.iter().all(|&b| b == expect), "frame {expect}");
        }
        // End of stream is `None`, not an error: that is how the caller knows
        // one side ran out, which is the check that a truncated corpus fails.
        assert!(read_ppm_stream(&mut r).unwrap().is_none());
    }

    #[test]
    fn a_truncated_stream_is_an_error_not_a_short_frame() {
        let full = ppm(8, 8, 4);
        let mut r = std::io::Cursor::new(full[..full.len() - 10].to_vec());
        assert!(read_ppm_stream(&mut r).is_err());

        // Cut inside the header instead.
        let mut r = std::io::Cursor::new(b"P6\n8 ".to_vec());
        assert!(read_ppm_stream(&mut r).is_err());
    }

    #[test]
    fn streaming_and_whole_file_parsing_agree() {
        let bytes = ppm(5, 7, 200);
        let whole = parse_ppm(&bytes).unwrap();
        let streamed = read_ppm_stream(&mut std::io::Cursor::new(bytes))
            .unwrap()
            .unwrap();
        assert_eq!(
            (whole.width, whole.height),
            (streamed.width, streamed.height)
        );
        assert_eq!(whole.rgb, streamed.rgb);
    }

    #[test]
    fn percentiles_pick_ranks_not_averages() {
        let v: Vec<f64> = (0..=100).map(|i| i as f64).collect();
        assert_eq!(percentile(&v, 0.0), 0.0);
        assert_eq!(percentile(&v, 50.0), 50.0);
        assert_eq!(percentile(&v, 95.0), 95.0);
        assert_eq!(percentile(&v, 100.0), 100.0);
        assert!(percentile(&[], 50.0).is_nan());
    }
}
