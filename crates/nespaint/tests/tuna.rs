//! The Tuna fixture: draw the reference layout and compare it with the
//! screenshot, pixel by pixel.
//!
//! `fixtures/tuna/Tuna.png` is a 2× capture of the launcher nesktop's pane is
//! modelled on. Every number in [`scene`] is measured from it by
//! `fixtures/tuna/measure.py`, and `fixtures/tuna/README.md` is the table.
//!
//! What this holds: geometry, colour, corners, borders and shadows pixel by
//! pixel; text by where its ink lands, because the reference is set in SF Pro
//! and we set Geist. Every region not compared pixel by pixel — text, glyphs,
//! the play triangle, the thumbnail's contents — is masked and **counted**, so
//! the mask cannot grow quietly.
//!
//! The render and a diff are written to `target/nespaint/` on every run,
//! passing or not, because a number says *that* a render drifted and only a
//! picture says where.

use std::path::PathBuf;

use nespaint::{
    Bounds, Corners, Fill, Headless, Painter, Quad, Rgba, Scene, Shadow, Text, TextStyle,
};

/// The reference is 1584×1652 px at 144 dpi: 792×826 points at 2×.
const SCALE: f32 = 2.0;
const WIDTH: u32 = 1584;
const HEIGHT: u32 = 1652;

fn grey(v: u8) -> Fill {
    Fill::solid(Rgba::grey8(v))
}

/// The reference layout, in points. Pixel positions in the comments are the
/// reference's, which is where each number came from.
/// A line of text in the reference: what it says, how it is set, and where
/// its ink sits in reference pixels `(x0, y0, x1, y1)`.
struct Line {
    text: &'static str,
    weight: u16,
    size: f32,
    color: Rgba,
    /// Where it is anchored, in points: `Centre(x)` of the ink box, or `Left(x)`.
    anchor: Anchor,
    /// Baseline, points.
    baseline: f32,
    ink: [u32; 4],
}

enum Anchor {
    Centre(f32),
    Left(f32),
}

/// Sizes fitted to the reference's cap heights with Geist's cap of 0.71 em;
/// SF Pro is not ours to ship, so widths will differ by a few percent and the
/// check below allows for it.
const LINES: &[Line] = &[
    Line {
        text: "Amazon BR",
        weight: 600,
        size: 13.5,
        color: Rgba::grey8(255),
        anchor: Anchor::Centre(180.0),
        baseline: 237.0,
        ink: [289, 453, 430, 472],
    },
    Line {
        text: "Run with Input...",
        weight: 600,
        size: 13.5,
        color: Rgba::grey8(255),
        anchor: Anchor::Centre(396.0),
        baseline: 237.0,
        ink: [691, 452, 892, 476],
    },
    Line {
        text: "0 results",
        weight: 600,
        size: 10.5,
        color: Rgba::grey8(255),
        anchor: Anchor::Left(203.5),
        baseline: 332.5,
        ink: [407, 650, 493, 665],
    },
    Line {
        text: "Type text ...",
        weight: 600,
        size: 17.5,
        color: Rgba::grey8(78),
        anchor: Anchor::Left(366.5),
        baseline: 544.5,
        ink: [733, 1064, 922, 1095],
    },
];

fn scene(text: &mut Text) -> Scene {
    let mut s = Scene::new();

    // --- the three-pane row ------------------------------------------------
    // px 127..1457 × 127..593. A continuous corner: superellipse r=133 px,
    // n=3.6, fits to 0.67 px RMS where a circle misses by 2.43.
    let panel = Bounds::new(63.5, 63.5, 665.0, 233.0);
    let panel_corners = Corners::continuous(66.5, 3.6);
    // Fitted as a blurred box: σ 32 px, 9 pt down, 1 pt inset at the sides,
    // peak α 62/255. The shadow takes the circle that fits the corner best
    // (84 px); under a 32 px blur the two are not distinguishable.
    s.shadow(Shadow::new(
        Bounds::new(
            panel.origin[0] + 1.0,
            panel.origin[1] + 9.0,
            panel.size[0] - 2.0,
            panel.size[1],
        ),
        Corners::circular(42.0),
        16.0,
        Rgba::rgb8(0, 0, 0).with_alpha(62.0 / 255.0),
    ));

    // --- the result list ---------------------------------------------------
    // px 381..1203 × 624..1524, circular r=23 px. Drawn before the row's own
    // quads so the row's shadow falls on it, as it does in the reference.
    let list = Bounds::new(190.5, 312.0, 411.0, 450.0);
    let list_corners = Corners::circular(11.5);
    s.shadow(Shadow::new(
        Bounds::new(
            list.origin[0] + 1.0,
            list.origin[1] + 9.0,
            list.size[0] - 2.0,
            list.size[1],
        ),
        list_corners,
        17.0,
        Rgba::rgb8(0, 0, 0).with_alpha(48.0 / 255.0),
    ));
    // The fill is not one gradient: 32 at the top-left easing to ~27 by the
    // right, then a soft step to 22 across px 1240..1300. Two quads meeting
    // at pt 625, inside the rim.
    let inner = list.inset(1.5);
    let split = 625.0;
    let r = list_corners.inset(1.5).radii[0];
    s.quad(Quad::new(
        Bounds::new(
            inner.origin[0],
            inner.origin[1],
            inner.size[0],
            split - inner.origin[1],
        ),
        Corners::each([r, r, 0.0, 0.0], 2.0),
        Fill::between(Rgba::grey8(33), Rgba::grey8(26), [0.0, 0.0], [0.6, 1.0]),
    ));
    s.quad(Quad::new(
        Bounds::new(
            inner.origin[0],
            split,
            inner.size[0],
            inner.origin[1] + inner.size[1] - split,
        ),
        Corners::each([0.0, 0.0, r, r], 2.0),
        Fill::between(Rgba::grey8(28), Rgba::grey8(22), [0.0, 0.0], [0.0, 0.25]),
    ));
    // Rim, from the averaged edge profiles: black on the sides, lit on top.
    rim(
        &mut s,
        list,
        list_corners,
        &[
            (
                Fill::vertical(Rgba::grey8(85), Rgba::grey8(72).with_alpha(0.93)),
                Rgba::grey8(0).with_alpha(0.97),
            ),
            (
                Fill::vertical(Rgba::grey8(64), Rgba::grey8(52).with_alpha(0.96)),
                Rgba::grey8(58).with_alpha(0.66),
            ),
            (
                Fill::vertical(Rgba::grey8(43), Rgba::grey8(31)),
                Rgba::grey8(37).with_alpha(0.9),
            ),
        ],
    );
    // The header's rule: px 692..694, grey 51.
    s.quad(Quad::new(
        Bounds::new(191.0, 346.0, 410.0, 1.0),
        Corners::SQUARE,
        grey(51),
    ));
    // Sort / shortcut pill: px 1053..1179 × 637..679, outline only.
    s.quad(
        Quad::new(
            Bounds::new(526.5, 318.5, 63.0, 21.0),
            Corners::circular(10.5),
            Fill::solid(Rgba::TRANSPARENT),
        )
        .bordered(0.5, grey(52)),
    );

    // Now the row itself, over the list's shadow. Three one-pixel rings,
    // translucent — the material is not opaque at its edge — then the fill.
    s.quad(Quad::new(
        panel.inset(1.5),
        panel_corners.inset(1.5),
        grey(28),
    ));
    rim(
        &mut s,
        panel,
        panel_corners,
        &[
            (
                Fill::solid(Rgba::grey8(150).with_alpha(0.25)),
                Rgba::grey8(38).with_alpha(0.98),
            ),
            (
                Fill::solid(Rgba::grey8(112).with_alpha(0.91)),
                Rgba::grey8(101).with_alpha(0.655),
            ),
            (
                Fill::solid(Rgba::grey8(60).with_alpha(0.95)),
                Rgba::grey8(37).with_alpha(0.865),
            ),
        ],
    );

    // Tiles: px 159..561 and 591..993, both × 159..561. Continuous corner,
    // r=70.5 px n=3.0 on the stroke. The stroke peaks one pixel in, so the
    // tile sits 0.75 px inside those numbers with a one-pixel stroke that is
    // brighter on top and bottom (149) than on the sides (104).
    let tile_corners = Corners::continuous(35.25, 3.0);
    for (x, fill) in [(79.5, 56), (295.5, 58)] {
        s.quad(
            Quad::new(
                Bounds::new(x, 79.5, 201.0, 201.0).inset(0.375),
                tile_corners.inset(0.375),
                grey(fill),
            )
            .bordered(0.5, grey(149))
            .with_side_border(Rgba::grey8(104)),
        );
    }

    // The focused, empty third pane: a 4 px ring, px 1022..1426 × 158..562,
    // circular r=48.5 px, rgb(123, 71, 130), over grey 30.
    s.quad(
        Quad::new(
            Bounds::new(511.0, 79.0, 202.0, 202.0),
            Corners::circular(24.25),
            grey(30),
        )
        .bordered(2.0, Fill::solid(Rgba::rgb8(123, 71, 130))),
    );
    // Its caret: px 1070..1074 × 212..248.
    s.quad(Quad::new(
        Bounds::new(535.0, 106.0, 2.0, 18.0),
        Corners::circular(1.0),
        Fill::solid(Rgba::rgb8(154, 85, 163)),
    ));

    // Tile one's thumbnail: px 264..456 × 234..426, white.
    s.quad(Quad::new(
        Bounds::new(132.0, 117.0, 96.0, 96.0),
        Corners::circular(3.0),
        grey(255),
    ));
    // Tile two's play button: px 723..860 × 261..398, grey 101.
    s.quad(Quad::new(
        Bounds::new(361.5, 130.5, 68.5, 68.5),
        Corners::circular(34.25),
        grey(101),
    ));
    // Its `⌘↩` keycap: px 902..972 × 504..545, outline only.
    s.quad(
        Quad::new(
            Bounds::new(451.0, 252.0, 35.0, 20.5),
            Corners::circular(10.25),
            Fill::solid(Rgba::TRANSPARENT),
        )
        .bordered(0.5, grey(72)),
    );

    for line in LINES {
        let layout = text.layout(
            line.text,
            &TextStyle::new("Geist", line.weight, line.size),
            None,
            SCALE,
        );
        let x = match line.anchor {
            Anchor::Centre(cx) => cx - layout.width / 2.0,
            Anchor::Left(x) => x,
        };
        text.paint(
            &mut s,
            &layout,
            [x, line.baseline - layout.baseline],
            line.color,
        );
    }

    s
}

/// The ink box of whatever differs from `background` inside `region`, in
/// pixels. Text is held to where its ink is, not to its pixels.
fn ink(
    rgba: &[u8],
    region: [u32; 4],
    background: impl Fn(u32, u32) -> [u8; 4],
) -> Option<[u32; 4]> {
    let [x0, y0, x1, y1] = region;
    let mut b: Option<[u32; 4]> = None;
    for y in y0..y1 {
        for x in x0..x1 {
            let i = ((y * WIDTH + x) * 4) as usize;
            let bg = background(x, y);
            let d = (0..3).map(|c| rgba[i + c].abs_diff(bg[c])).max().unwrap();
            if d > 24 {
                let e = b.get_or_insert([x, y, x + 1, y + 1]);
                *e = [e[0].min(x), e[1].min(y), e[2].max(x + 1), e[3].max(y + 1)];
            }
        }
    }
    b
}

/// Concentric half-point rings from the outside in: `(top and bottom, sides)`.
fn rim(s: &mut Scene, b: Bounds, c: Corners, rings: &[(Fill, Rgba)]) {
    for (i, (tb, sides)) in rings.iter().enumerate() {
        let k = i as f32 * 0.5;
        s.quad(
            Quad::new(b.inset(k), c.inset(k), Fill::solid(Rgba::TRANSPARENT))
                .bordered(0.5, *tb)
                .with_side_border(*sides),
        );
    }
}

/// What is not drawn yet, in reference pixels `(x0, y0, x1, y1)`, each padded
/// by [`MASK_PAD`]. Every entry is a thing a later piece of work removes.
const MASKS: &[(&str, [u32; 4])] = &[
    ("text: 'Amazon BR'", [289, 453, 430, 472]),
    ("text: 'Run with Input...'", [691, 452, 892, 476]),
    ("text: '0 results'", [407, 650, 493, 665]),
    ("text: 'Type text ...'", [733, 1065, 922, 1095]),
    ("glyph: text-cursor icon", [666, 1054, 710, 1100]),
    ("glyph: trophy + arrow", [1072, 650, 1108, 667]),
    ("glyph: '^O'", [1129, 650, 1161, 665]),
    ("glyph: '⌘↩'", [915, 512, 960, 536]),
    ("path: play triangle", [773, 302, 820, 358]),
    ("image: thumbnail contents", [264, 234, 456, 426]),
];
const MASK_PAD: u32 = 3;

fn masked(x: u32, y: u32) -> Option<usize> {
    MASKS.iter().position(|(_, [x0, y0, x1, y1])| {
        x + MASK_PAD >= *x0 && x < x1 + MASK_PAD && y + MASK_PAD >= *y0 && y < y1 + MASK_PAD
    })
}

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/tuna")
}

fn out_dir() -> PathBuf {
    // `CARGO_TARGET_DIR` when set, else the workspace's `target/`.
    let target = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target"));
    let dir = target.join("nespaint");
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// The reference, premultiplied so it compares with what the blend writes.
fn reference() -> Vec<u8> {
    let file = std::fs::File::open(fixture_dir().join("Tuna.png")).unwrap();
    let mut decoder = png::Decoder::new(std::io::BufReader::new(file));
    decoder.set_transformations(png::Transformations::EXPAND);
    let mut reader = decoder.read_info().unwrap();
    let mut buf = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut buf).unwrap();
    assert_eq!((info.width, info.height), (WIDTH, HEIGHT));
    assert_eq!(info.color_type, png::ColorType::Rgba);
    buf.truncate(info.buffer_size());
    for px in buf.chunks_exact_mut(4) {
        let a = px[3] as u32;
        for c in &mut px[..3] {
            *c = ((*c as u32 * a + 127) / 255) as u8;
        }
    }
    buf
}

fn write_png(path: PathBuf, width: u32, height: u32, rgba: &[u8]) {
    let file = std::fs::File::create(&path).unwrap();
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), width, height);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.write_header().unwrap().write_image_data(rgba).unwrap();
}

fn unpremultiply(rgba: &[u8]) -> Vec<u8> {
    let mut out = rgba.to_vec();
    for px in out.chunks_exact_mut(4) {
        let a = px[3] as u32;
        for c in &mut px[..3] {
            *c = (*c as u32 * 255 + a / 2)
                .checked_div(a)
                .unwrap_or(0)
                .min(255) as u8;
        }
    }
    out
}

#[test]
fn tuna() {
    let gpu = Headless::new().expect(
        "the Tuna fixture renders on a real Vulkan device and there is none here. \
         It is not skipped: a fixture that passes by not running is worse than none.",
    );
    let mut painter = Painter::new(gpu.gpu(), nespaint::headless::FORMAT).unwrap();
    let mut text = Text::geist();
    let scene = scene(&mut text);
    let frame = gpu
        .render(
            &mut painter,
            &scene,
            (Some(&text.atlas), None),
            WIDTH,
            HEIGHT,
            SCALE,
        )
        .unwrap();
    // Done with the device: leave nothing behind for its teardown to find.
    unsafe { painter.destroy(gpu.gpu().device) };
    let reference = reference();

    // Text: where the ink is. The search region is the reference's ink box
    // grown by 12 px; the background is sampled just outside it.
    let mut text_ok = true;
    for line in LINES {
        let [x0, y0, x1, y1] = line.ink;
        let region = [x0 - 12, y0 - 12, x1 + 12, y1 + 12];
        let bg_at = |img: &[u8]| {
            let i = (((y0 - 10) * WIDTH + x0 - 10) * 4) as usize;
            [img[i], img[i + 1], img[i + 2], img[i + 3]]
        };
        let (bo, br) = (bg_at(&frame.rgba), bg_at(&reference));
        let ours = ink(&frame.rgba, region, |_, _| bo);
        let theirs = ink(&reference, region, |_, _| br).unwrap();
        let Some(ours) = ours else {
            println!("text {:?}: no ink drawn", line.text);
            text_ok = false;
            continue;
        };
        let dy = [
            ours[1] as i32 - theirs[1] as i32,
            ours[3] as i32 - theirs[3] as i32,
        ];
        let w = |b: [u32; 4]| (b[2] - b[0]) as f32;
        let cx = |b: [u32; 4]| (b[0] + b[2]) as f32 / 2.0;
        let width_ratio = w(ours) / w(theirs);
        let dx = match line.anchor {
            Anchor::Centre(_) => cx(ours) - cx(theirs),
            Anchor::Left(_) => ours[0] as f32 - theirs[0] as f32,
        };
        println!(
            "text {:<20} ink ours {:?} ref {:?}  top/bottom {:+}/{:+} px  anchor {:+.1} px  width x{:.3}",
            format!("{:?}", line.text),
            ours,
            theirs,
            dy[0],
            dy[1],
            dx,
            width_ratio
        );
        // Vertical metrics are the font's and ours to match; widths are SF
        // Pro's against Geist's and are held loosely.
        text_ok &= dy[0].abs() <= 2
            && dy[1].abs() <= 2
            && dx.abs() <= 3.0
            && (0.92..=1.08).contains(&width_ratio);
    }

    // Per-pixel error: the largest channel difference, premultiplied.
    let mut errors = Vec::with_capacity((WIDTH * HEIGHT) as usize);
    let mut masked_count = vec![0u32; MASKS.len()];
    let mut diff = vec![0u8; frame.rgba.len()];
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let i = ((y * WIDTH + x) * 4) as usize;
            if let Some(m) = masked(x, y) {
                masked_count[m] += 1;
                diff[i..i + 4].copy_from_slice(&[0, 0, 96, 255]);
                continue;
            }
            let e = (0..4)
                .map(|c| frame.rgba[i + c].abs_diff(reference[i + c]))
                .max()
                .unwrap();
            errors.push(e);
            // Amplified ×8 so a 2-step error is visible; red is ours too
            // bright, green is ours too dark, by luminance.
            let ours: i32 = (0..3).map(|c| frame.rgba[i + c] as i32).sum();
            let theirs: i32 = (0..3).map(|c| reference[i + c] as i32).sum();
            let v = (e as u32 * 8).min(255) as u8;
            diff[i..i + 4].copy_from_slice(&if ours >= theirs {
                [v, 0, 0, 255]
            } else {
                [0, v, 0, 255]
            });
        }
    }

    let out = out_dir();
    write_png(
        out.join("tuna.actual.png"),
        WIDTH,
        HEIGHT,
        &unpremultiply(&frame.rgba),
    );
    write_png(out.join("tuna.diff.png"), WIDTH, HEIGHT, &diff);

    let n = errors.len() as f64;
    let mean = errors.iter().map(|&e| e as f64).sum::<f64>() / n;
    let mut sorted = errors.clone();
    sorted.sort_unstable();
    let pct = |p: f64| sorted[((n - 1.0) * p) as usize];
    let over = |t: u8| errors.iter().filter(|&&e| e > t).count() as f64 / n * 100.0;

    println!("device: {}", gpu.device_name);
    println!(
        "compared {} px, masked {} px:",
        errors.len(),
        masked_count.iter().sum::<u32>()
    );
    for ((name, _), c) in MASKS.iter().zip(&masked_count) {
        println!("  {c:>6}  {name}");
    }
    println!(
        "error (8-bit steps): mean {mean:.3}  p50 {}  p99 {}  p99.9 {}  max {}",
        pct(0.5),
        pct(0.99),
        pct(0.999),
        sorted.last().unwrap()
    );
    println!(
        "  > 2: {:.3}%   > 4: {:.3}%   > 8: {:.3}%   > 16: {:.3}%",
        over(2),
        over(4),
        over(8),
        over(16)
    );
    println!("render: {}", out.join("tuna.actual.png").display());
    println!("diff:   {}", out.join("tuna.diff.png").display());

    // A ratchet, not a target: each bound is the level measured when it was
    // set, plus the smallest margin that absorbs driver-to-driver float
    // differences. Tighten it when the fixture improves; never loosen it to
    // make a render pass. On RADV RENOIR: set 2026-09-25 at mean 1.567 and
    // > 16 at 1.035%; tightened the same day, with the measured rims and the
    // two-part list fill, to mean 0.870 and 0.375%.
    assert!(mean <= 0.90, "mean error {mean:.3} is above the ratchet");
    assert!(
        over(16) <= 0.40,
        "{:.3}% of pixels are off by > 16, above the ratchet",
        over(16)
    );
    assert!(text_ok, "a line of text is not where the reference has it");
    // The mask is part of the ratchet: it only shrinks.
    assert!(masked_count.iter().sum::<u32>() <= 67_221, "the mask grew");
}
