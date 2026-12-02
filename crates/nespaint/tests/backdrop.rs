//! A backdrop blurs what is under it, and only that.

use nespaint::{Backdrop, Bounds, Corners, Fill, Headless, Painter, Quad, Rgba, Scene};

const W: u32 = 200;
const H: u32 = 100;

fn px(f: &nespaint::Frame, x: u32, y: u32) -> [u8; 4] {
    let i = ((y * f.width + x) * 4) as usize;
    [f.rgba[i], f.rgba[i + 1], f.rgba[i + 2], f.rgba[i + 3]]
}

#[test]
fn backdrop_blurs_under_its_shape_only() {
    let h = Headless::new().expect("a Vulkan device");
    let mut painter = Painter::new(h.gpu(), nespaint::headless::FORMAT).unwrap();
    let mut s = Scene::new();
    // Opaque black and white stripes, four pixels wide.
    for i in 0..W / 4 {
        let c = if i % 2 == 0 { 0.0 } else { 1.0 };
        s.quad(Quad::new(
            Bounds::new(i as f32 * 4.0, 0.0, 4.0, H as f32),
            Corners::SQUARE,
            Fill::solid(Rgba([c, c, c, 1.0])),
        ));
    }
    s.backdrop(Backdrop {
        bounds: Bounds::new(50.0, 25.0, 100.0, 50.0),
        corners: Corners::circular(12.0),
        sigma: 6.0,
    });
    let f = h.render(&mut painter, &s, (None, None), W, H, 1.0).unwrap();
    // `NESPAINT_DUMP=dir` to look at it.
    if let Some(dir) = std::env::var_os("NESPAINT_DUMP") {
        let file = std::fs::File::create(std::path::Path::new(&dir).join("backdrop.png")).unwrap();
        let mut enc = png::Encoder::new(file, W, H);
        enc.set_color(png::ColorType::Rgba);
        enc.write_header()
            .unwrap()
            .write_image_data(&f.rgba)
            .unwrap();
    }

    // Inside: the stripes average out to mid grey, and stay opaque.
    for x in 70..130 {
        let [r, g, b, a] = px(&f, x, 50);
        assert!((100..=156).contains(&r), "({x}, 50) = {r}: not blurred");
        assert_eq!((r, g, b), (r, r, r));
        assert!(a >= 250, "({x}, 50) alpha {a}");
    }
    // Outside: untouched.
    for x in [10, 14, 190] {
        let [r, ..] = px(&f, x, 10);
        assert!(r == 0 || r == 255, "({x}, 10) = {r}: the blur leaked");
    }
    // A rounded corner is a corner: just outside the arc, still a stripe.
    let [r, ..] = px(&f, 51, 26);
    assert!(
        r == 0 || r == 255,
        "(51, 26) = {r}: the corner is not rounded"
    );

    unsafe { painter.destroy(h.gpu().device) };
}
