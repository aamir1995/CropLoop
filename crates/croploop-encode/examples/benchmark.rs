//! M1 benchmark: Rust reproduction of the Spike 4 encoder/spool
//! benchmark (`spikes/spike4-encoder/benchmark.py`).
//!
//! The synthetic clips are *equivalent*, not pixel-identical, to
//! the Python/Pillow originals: same dimensions, frame counts,
//! durations, layout, colours and motion profiles, but text is
//! drawn as deterministic glyph blocks instead of DejaVu glyphs
//! (no font rasterizer in the engine crates). Sizes are therefore
//! comparable to the prototype numbers, not byte-identical.
//!
//! Run: cargo run --release -p croploop-encode --example benchmark
//!
//! Also encodes 1920x1080@20fps 8 s clips (UI scroll/text, full-frame
//! motion with grain, static UI + moving inset) at every preset and
//! reports PSNR against the source frames for full-resolution
//! presets (decoded with a small benchmark-only GIF reader).

use std::time::Instant;

use croploop_core::timing::quantize_delays;
use croploop_core::Region;
use croploop_encode::{
    DirtyRectEncoder, EncodeFrame, Encoder, EncoderSettings, MakeSmallerMode, Quality,
};
use croploop_spool::{read_spool_bytes, OverlayMetadata, SpoolWriter};

const W: u32 = 800;
const H: u32 = 450;

type Rgb = [u8; 3];

struct Canvas {
    w: u32,
    h: u32,
    bgra: Vec<u8>,
}

impl Canvas {
    fn new(w: u32, h: u32, rgb: Rgb) -> Self {
        let mut bgra = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..w * h {
            bgra.extend_from_slice(&[rgb[2], rgb[1], rgb[0], 255]);
        }
        Self { w, h, bgra }
    }

    fn set(&mut self, x: i32, y: i32, rgb: Rgb) {
        if x < 0 || y < 0 || x >= self.w as i32 || y >= self.h as i32 {
            return;
        }
        let i = ((y as u32 * self.w + x as u32) * 4) as usize;
        self.bgra[i..i + 4].copy_from_slice(&[rgb[2], rgb[1], rgb[0], 255]);
    }

    fn blend(&mut self, x: i32, y: i32, rgb: Rgb, alpha: u32) {
        if x < 0 || y < 0 || x >= self.w as i32 || y >= self.h as i32 {
            return;
        }
        let i = ((y as u32 * self.w + x as u32) * 4) as usize;
        for c in 0..3 {
            let src = u32::from(rgb[2 - c]);
            let dst = u32::from(self.bgra[i + c]);
            self.bgra[i + c] = ((src * alpha + dst * (255 - alpha)) / 255) as u8;
        }
    }

    fn rect(&mut self, x: i32, y: i32, w: i32, h: i32, rgb: Rgb) {
        for yy in y..y + h {
            for xx in x..x + w {
                self.set(xx, yy, rgb);
            }
        }
    }

    fn ellipse(&mut self, cx: f64, cy: f64, rx: f64, ry: f64, rgb: Rgb, alpha: u32) {
        let (x0, x1) = ((cx - rx) as i32, (cx + rx) as i32);
        let (y0, y1) = ((cy - ry) as i32, (cy + ry) as i32);
        for y in y0..=y1 {
            for x in x0..=x1 {
                let dx = (f64::from(x) - cx) / rx;
                let dy = (f64::from(y) - cy) / ry;
                if dx * dx + dy * dy <= 1.0 {
                    if alpha >= 255 {
                        self.set(x, y, rgb);
                    } else {
                        self.blend(x, y, rgb, alpha);
                    }
                }
            }
        }
    }

    /// Deterministic pseudo-glyph text: each character cell gets a
    /// hash-derived block pattern, like antialiased text at a
    /// distance. Cell 9x15 for 15px mono, scaled by `size/15`.
    fn text(&mut self, x: i32, y: i32, s: &str, rgb: Rgb, size: i32) {
        let cell_w = (9 * size / 15).max(4);
        let cell_h = size;
        for (ci, ch) in s.chars().enumerate() {
            if ch == ' ' {
                continue;
            }
            let mut hash = (ch as u32).wrapping_mul(2_654_435_761) ^ (ci as u32 * 97);
            let gx = x + ci as i32 * cell_w;
            // Vertical stem + hash blocks inside the cell.
            for row in 0..cell_h {
                hash = hash.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let bits = hash >> 24;
                for col in 0..cell_w {
                    let on = if col == 1 {
                        row > 1 && row < cell_h - 1
                    } else {
                        bits & (1 << (col % 8)) != 0 && row > 2 && row < cell_h - 2
                    };
                    if on {
                        // Slight per-pixel shade variation (antialiasing).
                        let shade = 200 + ((bits >> (col % 4)) & 0x1f) as i32;
                        let c = [
                            (i32::from(rgb[0]) * shade / 255) as u8,
                            (i32::from(rgb[1]) * shade / 255) as u8,
                            (i32::from(rgb[2]) * shade / 255) as u8,
                        ];
                        self.set(gx + col, y + row, c);
                    }
                }
            }
        }
    }

    fn text_width(s: &str, size: i32) -> i32 {
        s.chars().count() as i32 * (9 * size / 15).max(4)
    }
}

struct Rng(u64);
impl Rng {
    fn uniform(&mut self, lo: f64, hi: f64) -> f64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        let u = (x.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 11) as f64 / (1u64 << 53) as f64;
        lo + u * (hi - lo)
    }
}

const CODE: &[(&str, Rgb)] = &[
    ("$ cargo test --workspace", [230, 237, 243]),
    ("   Compiling croploop-core v0.1.0", [139, 148, 158]),
    ("   Compiling croploop-capture v0.1.0", [139, 148, 158]),
    ("    Finished test [unoptimized] in 4.21s", [139, 148, 158]),
    ("", [230, 237, 243]),
    ("running 14 tests", [230, 237, 243]),
    (
        "test timing::quantize_strictly_increasing ... ok",
        [63, 185, 80],
    ),
    ("test timing::min_delay_two_cs ... ok", [63, 185, 80]),
    (
        "test spool::crash_recovers_last_chunk ... ok",
        [63, 185, 80],
    ),
    (
        "test encode::coalesces_identical_frames ... ok",
        [63, 185, 80],
    ),
    ("", [230, 237, 243]),
    ("test result: ok. 14 passed; 0 failed", [63, 185, 80]),
    ("", [230, 237, 243]),
    (
        "$ git commit -m 'spike4: encoder benchmark'",
        [230, 237, 243],
    ),
    ("[main 9f31c2a] spike4: encoder benchmark", [139, 148, 158]),
    (" 6 files changed, 812 insertions(+)", [139, 148, 158]),
    ("", [230, 237, 243]),
    ("$ ./croploop --region 800x450 --fps 10", [230, 237, 243]),
    (
        "recording... press Ctrl+Alt+Shift+S to stop",
        [210, 153, 34],
    ),
];

fn terminal_clip() -> (Vec<(f64, Vec<u8>)>, f64) {
    let mut rng = Rng(42 ^ 0x9e37_79b9_7f4a_7c15);
    let fps = 10.0;
    let dur = 30.0;
    let mut events: Vec<(f64, usize, Option<f64>)> = Vec::new();
    let mut t = 0.5;
    for (i, (text, _)) in CODE.iter().enumerate() {
        if text.starts_with('$') {
            let cps = rng.uniform(14.0, 22.0);
            events.push((t, i, Some(cps)));
            t += text.len() as f64 / cps + rng.uniform(0.6, 1.4);
        } else if text.is_empty() {
            events.push((t, i, None));
            t += 0.3;
        } else {
            events.push((t, i, None));
            t += rng.uniform(0.25, 0.7);
        }
    }
    let mut frames = Vec::new();
    for k in 0..(fps * dur) as usize {
        let t = k as f64 / fps;
        let mut img = Canvas::new(W, H, [13, 17, 23]);
        img.rect(0, 0, W as i32, 34, [22, 27, 34]);
        for (i, c) in [[255, 95, 86], [255, 189, 46], [39, 201, 63]]
            .iter()
            .enumerate()
        {
            img.ellipse(20.0 + i as f64 * 22.0, 17.0, 6.0, 6.0, *c, 255);
        }
        img.text(90, 9, "aa@dev: ~/croploop", [139, 148, 158], 13);
        let mut y = 48;
        let mut cursor = None;
        for (start, idx, cps) in &events {
            if t < *start {
                break;
            }
            let (text, color) = CODE[*idx];
            let shown: &str = match cps {
                Some(cps) => {
                    let n = ((t - start) * cps).max(0.0) as usize;
                    &text[..n.min(text.len())]
                }
                None => text,
            };
            img.text(18, y, shown, color, 15);
            cursor = Some((18 + Canvas::text_width(shown, 15) + 2, y));
            y += 21;
        }
        if let Some((cx, cy)) = cursor {
            if (t / 0.53) as i64 % 2 == 0 {
                img.rect(cx, cy + 2, 9, 17, [230, 237, 243]);
            }
        }
        frames.push((t, img.bgra));
    }
    (frames, dur)
}

fn photo(canvas: &mut Canvas, x0: i32, y0: i32, w: i32, h: i32, seed: u64) {
    // Smooth gradient + soft blobs, like clips.py `_photo`.
    for y in 0..h {
        for x in 0..w {
            let r = 60 + 140 * x / w;
            let g = 90 + (90.0 * (f64::from(x) / 80.0 + seed as f64).sin()) as i32;
            let b = 160 - 100 * y / h;
            canvas.set(
                x0 + x,
                y0 + y,
                [
                    r.clamp(0, 255) as u8,
                    g.clamp(0, 255) as u8,
                    b.clamp(0, 255) as u8,
                ],
            );
        }
    }
    let mut rng = Rng(seed ^ 0x9e37_79b9_7f4a_7c15);
    for _ in 0..14 {
        let x = x0 as f64 + rng.uniform(0.0, f64::from(w));
        let y = y0 as f64 + rng.uniform(0.0, f64::from(h));
        let r = rng.uniform(20.0, 90.0);
        let c = [
            rng.uniform(0.0, 255.0) as u8,
            rng.uniform(0.0, 255.0) as u8,
            rng.uniform(0.0, 255.0) as u8,
        ];
        canvas.ellipse(x, y, r, r, c, 60);
    }
}

fn docs_clip() -> (Vec<(f64, Vec<u8>)>, f64) {
    let fps = 10.0;
    let dur = 30.0;
    let page_h = 2600i32;
    let mut page = Canvas::new(W, page_h as u32, [255, 255, 255]);
    page.rect(0, 0, 190, page_h, [246, 248, 250]);
    for (i, item) in [
        "Getting started",
        "Recording",
        "Hotkeys",
        "Quality presets",
        "Wayland notes",
        "Troubleshooting",
        "FAQ",
    ]
    .iter()
    .enumerate()
    {
        let color = if i == 1 {
            [31, 35, 40]
        } else {
            [101, 109, 118]
        };
        page.text(22, 70 + i as i32 * 34, item, color, 14);
    }
    let x = 225;
    let mut y = 40;
    page.text(x, y, "Recording a GIF", [31, 35, 40], 30);
    y += 58;
    for p in [
        "Place the frame over the region you want to capture, then press",
        "Record. CropLoop records to a local spool and encodes the GIF",
        "when you stop, so capture never competes with the encoder.",
        "",
        "The frame is click-through: you can keep using the app under it",
        "while recording, and move the frame to follow the action.",
    ] {
        page.text(x, y, p, [31, 35, 40], 15);
        y += 24;
    }
    y += 14;
    photo(&mut page, x, y, 520, 260, 7);
    page.text(
        x,
        y + 268,
        "The capture frame over a terminal window.",
        [101, 109, 118],
        12,
    );
    y += 310;
    page.text(x, y, "Hotkeys", [31, 35, 40], 22);
    y += 40;
    for p in [
        "Ctrl+Alt+Shift+P pauses or resumes; Ctrl+Alt+Shift+S stops",
        "and saves. On Wayland the desktop decides the actual keys",
        "through the GlobalShortcuts portal; CropLoop shows the",
        "bound triggers in Settings.",
    ] {
        page.text(x, y, p, [31, 35, 40], 15);
        y += 24;
    }
    y += 16;
    page.rect(x, y, 520, 150, [13, 17, 23]);
    for (i, line) in [
        "$ croploop --fps 10 --quality balanced",
        "recording 800x450 @ 10fps",
        "spool: ~/.cache/CropLoop/take-041.spool",
        "stop: Ctrl+Alt+Shift+S",
    ]
    .iter()
    .enumerate()
    {
        page.text(x + 16, y + 14 + i as i32 * 26, line, [230, 237, 243], 14);
    }
    y += 190;
    page.text(x, y, "Quality presets", [31, 35, 40], 22);
    y += 40;
    for p in [
        "Small, Balanced and Sharp trade file size against fidelity.",
        "Identical frames are coalesced, so a static screen costs",
        "almost nothing. Re-export smaller works from the spool",
        "without re-recording.",
    ] {
        page.text(x, y, p, [31, 35, 40], 15);
        y += 24;
    }
    y += 14;
    photo(&mut page, x, y, 520, 240, 19);
    y += 280;
    page.text(x, y, "Wayland notes", [31, 35, 40], 22);
    y += 40;
    for p in [
        "On Wayland, CropLoop uses the ScreenCast portal: pick a",
        "monitor or window, select the region on a still frame,",
        "then record. There is no floating frame on GNOME/KDE.",
    ] {
        page.text(x, y, p, [31, 35, 40], 15);
        y += 24;
    }

    let max_scroll = page_h - H as i32;
    let segments = [
        (0.0, 4.0, 0, 0),
        (4.0, 7.0, 0, 620),
        (7.0, 12.0, 620, 620),
        (12.0, 15.0, 620, 1250),
        (15.0, 20.0, 1250, 1250),
        (20.0, 23.0, 1250, 1900),
        (23.0, 27.0, 1900, 1900),
        (27.0, 30.0, 1900, max_scroll),
    ];
    let mut frames = Vec::new();
    for k in 0..(fps * dur) as usize {
        let t = k as f64 / fps;
        let mut off = max_scroll;
        for (t0, t1, s0, s1) in segments {
            if t >= t0 && t <= t1 {
                let u = if t1 > t0 { (t - t0) / (t1 - t0) } else { 1.0 };
                let u = u * u * (3.0 - 2.0 * u);
                off = s0 + ((s1 - s0) as f64 * u) as i32;
                break;
            }
        }
        let mut img = Canvas::new(W, H, [255, 255, 255]);
        let row = (W * 4) as usize;
        img.bgra
            .copy_from_slice(&page.bgra[off as usize * row..(off as usize + H as usize) * row]);
        img.rect(0, 0, W as i32, 40, [255, 255, 255]);
        img.rect(0, 40, W as i32, 1, [208, 215, 222]);
        img.text(22, 11, "CropLoop docs", [31, 35, 40], 15);
        let th = H as i32 * H as i32 / page_h;
        let ty = (H as i32 - th) * off / max_scroll;
        img.rect(W as i32 - 10, ty + 44, 6, th, [175, 184, 193]);
        frames.push((t, img.bgra));
    }
    (frames, dur)
}

fn smooth_clip() -> (Vec<(f64, Vec<u8>)>, f64) {
    let fps = 15.0;
    let dur = 10.0;
    let mut frames = Vec::new();
    let mut prev: Option<Vec<u8>> = None;
    for k in 0..(fps * dur) as usize {
        let t = k as f64 / fps;
        // Shifting gradient (small-source bicubic in the original;
        // analytic here, same spatial/temporal frequencies).
        let mut img = Canvas::new(W, H, [0, 0, 0]);
        for y in 0..H {
            for x in 0..W {
                let (sx, sy) = (f64::from(x) / 8.0, f64::from(y) / 8.0);
                let r = 127.0 + 110.0 * (sx / 14.0 + t * 0.9).sin();
                let g = 110.0 + 90.0 * (sy / 11.0 - t * 0.7).sin();
                let b = 150.0 + 90.0 * ((sx + sy) / 18.0 + t * 0.5).cos();
                img.set(x as i32, y as i32, [r as u8, g as u8, b as u8]);
            }
        }
        if let Some(prev_bgra) = &prev {
            // Motion trails: blend 0.72 toward the new frame.
            for (dst, src) in img.bgra.iter_mut().zip(prev_bgra.iter()) {
                *dst = ((u32::from(*dst) * 72 + u32::from(*src) * 28) / 100) as u8;
            }
        }
        for i in 0..5 {
            let fi = f64::from(i);
            let cx = 400.0 + 300.0 * (t * (0.7 + fi * 0.23) + fi * 1.7).sin();
            let cy = 225.0 + 150.0 * (t * (0.9 + fi * 0.19) + fi * 2.3).cos();
            let r = 34.0 + 16.0 * (t * 2.0 + fi).sin();
            img.ellipse(cx, cy, r, r, [255, 255, 255], 90);
            // Outline ring.
            for step in 0..360 {
                let a = f64::from(step).to_radians();
                for rr in [r - 1.0, r, r + 1.0] {
                    img.blend(
                        (cx + rr * a.cos()) as i32,
                        (cy + rr * a.sin()) as i32,
                        [255, 255, 255],
                        200,
                    );
                }
            }
        }
        // Rotating arc.
        let start = (t * 140.0) % 360.0;
        for step in 0..240 {
            let a = (start + f64::from(step)).to_radians();
            for rr in 66..=73 {
                img.set(
                    (400.0 + f64::from(rr) * a.cos()) as i32,
                    (225.0 + f64::from(rr) * a.sin()) as i32,
                    [255, 255, 255],
                );
            }
        }
        img.text(24, 20, "smooth animation", [255, 255, 255], 22);
        prev = Some(img.bgra.clone());
        frames.push((t, img.bgra));
    }
    (frames, dur)
}

// ---- 1080p realistic clips (1920x1080 @ 20 fps, 8 s = 160 frames) ----
//
// Added for the encoder optimisation pass: the 800x450 clips above
// are mostly static UI, which flatters the dirty-rect encoder. Real
// 1080p/20fps content produced ~26 MB GIFs, so these clips cover
// (a) UI scroll/text, (b) full-frame video-like motion with grain,
// (c) static UI with an embedded moving inset (palette competition
// between text colours and video colours).

const W2: u32 = 1920;
const H2: u32 = 1080;
const FPS2: f64 = 20.0;
const DUR2: f64 = 8.0;

fn grain(x: u32, y: u32, frame: u32) -> i32 {
    // Deterministic per-pixel grain in [-6, 6], like video noise.
    let mut h = x.wrapping_mul(2_654_435_761)
        ^ y.wrapping_mul(2_246_822_519)
        ^ frame.wrapping_mul(3_266_489_917);
    h ^= h >> 13;
    h = h.wrapping_mul(1_274_126_177);
    h ^= h >> 16;
    (h % 13) as i32 - 6
}

fn sin_table() -> Vec<i32> {
    (0..1024)
        .map(|i| (f64::from(i) / 1024.0 * std::f64::consts::TAU).sin() * 1000.0)
        .map(|v| v as i32)
        .collect()
}

/// Video-like motion pattern into a canvas region: shifting colour
/// waves, moving soft blobs, grain. Every pixel changes a little
/// each frame, as in real video.
fn motion_region(canvas: &mut Canvas, x0: i32, y0: i32, w: i32, h: i32, frame: u32, sin: &[i32]) {
    let t = frame as i32;
    // Moving blob centres (integer Lissajous via the sine table).
    let mut blobs = [(0i32, 0i32, 0i32, [0i32; 3]); 4];
    for (i, b) in blobs.iter_mut().enumerate() {
        let fi = i as i32;
        let cx = w / 2 + sin[((t * (3 + fi) + fi * 256) & 1023) as usize] * w / 3000;
        let cy = h / 2 + sin[((t * (4 + fi) + fi * 170 + 256) & 1023) as usize] * h / 3000;
        *b = (cx, cy, 180 + fi * 60, [70, 40, 90]);
    }
    for y in 0..h {
        for x in 0..w {
            let p1 = ((x * 2 + y + t * 14) & 1023) as usize;
            let p2 = ((y * 3 - x + t * 10) & 1023) as usize;
            let p3 = (((x + y) / 2 + t * 7) & 1023) as usize;
            let mut r = 115 + sin[p1] * 75 / 1000;
            let mut g = 105 + sin[p2] * 65 / 1000;
            let mut b = 140 + sin[p3] * 70 / 1000;
            for (cx, cy, rad, add) in &blobs {
                let dx = x - cx;
                let dy = y - cy;
                let d2 = dx * dx + dy * dy;
                if d2 < rad * rad {
                    let fall = (rad * rad - d2) * 100 / (rad * rad);
                    r += add[0] * fall / 100;
                    g += add[1] * fall / 100;
                    b += add[2] * fall / 100;
                }
            }
            let n = grain((x0 + x) as u32, (y0 + y) as u32, frame);
            canvas.set(
                x0 + x,
                y0 + y,
                [
                    (r + n).clamp(0, 255) as u8,
                    (g + n).clamp(0, 255) as u8,
                    (b + n).clamp(0, 255) as u8,
                ],
            );
        }
    }
    // A sharp moving shape + caption, so the clip is not pure blur.
    let sx = (frame as i32 * 9) % (w + 240) - 120;
    canvas.rect(x0 + sx, y0 + h - 150, 180, 90, [240, 240, 245]);
    canvas.text(x0 + sx + 14, y0 + h - 122, "LIVE 1080p", [20, 20, 30], 24);
    canvas.text(x0 + 28, y0 + 24, "motion test", [255, 255, 255], 26);
}

fn motion1080_frames() -> Box<dyn Fn(u32) -> Vec<u8>> {
    let sin = sin_table();
    Box::new(move |k| {
        let mut img = Canvas::new(W2, H2, [0, 0, 0]);
        motion_region(&mut img, 0, 0, W2 as i32, H2 as i32, k, &sin);
        img.bgra
    })
}

fn ui_page() -> Canvas {
    // Tall light-theme docs/editor page, 1920 wide.
    let page_h = 3400i32;
    let mut page = Canvas::new(W2, page_h as u32, [255, 255, 255]);
    page.rect(0, 0, 340, page_h, [246, 248, 250]);
    page.rect(340, 0, 1, page_h, [208, 215, 222]);
    for (i, item) in [
        "Getting started",
        "Recording",
        "Hotkeys",
        "Quality presets",
        "Encoder notes",
        "Wayland notes",
        "Troubleshooting",
        "FAQ",
        "Changelog",
        "Contributing",
    ]
    .iter()
    .enumerate()
    {
        let color = if i == 4 {
            [31, 35, 40]
        } else {
            [101, 109, 118]
        };
        if i == 4 {
            page.rect(12, 96 + i as i32 * 44, 316, 38, [234, 238, 242]);
        }
        page.text(36, 104 + i as i32 * 44, item, color, 17);
    }
    let x = 420;
    let mut y = 56;
    page.text(x, y, "Encoder notes", [31, 35, 40], 36);
    y += 72;
    let paras: &[&[&str]] = &[
        &[
            "CropLoop records to a local spool and encodes the GIF when",
            "you stop, so capture never competes with the encoder. The",
            "frame is click-through: keep using the app underneath while",
            "recording, and move the frame to follow the action.",
        ],
        &[
            "Small, Balanced and Sharp trade file size against fidelity.",
            "Identical frames are coalesced, so a static screen costs",
            "almost nothing. Re-export smaller works from the spool",
            "without re-recording the take.",
        ],
        &[
            "A shared palette keeps text crisp: flat UI colours are",
            "represented exactly, and unchanged pixels inside the dirty",
            "rectangle are written as transparent instead of redrawn.",
        ],
    ];
    for (pi, para) in paras.iter().enumerate() {
        for line in *para {
            page.text(x, y, line, [31, 35, 40], 18);
            y += 29;
        }
        y += 18;
        if pi == 0 {
            // Code block.
            page.rect(x, y, 1180, 196, [13, 17, 23]);
            for (i, line) in [
                "$ croploop --fps 20 --quality balanced",
                "recording 1920x1080 @ 20fps",
                "spool: ~/.cache/CropLoop/take-041.spool",
                "stop: Ctrl+Alt+Shift+S",
                "encoded take-041.gif (Balanced)",
            ]
            .iter()
            .enumerate()
            {
                page.text(x + 24, y + 22 + i as i32 * 34, line, [230, 237, 243], 17);
            }
            y += 232;
        }
        if pi == 1 {
            // Table with alternating rows and coloured badges.
            for row in 0..7 {
                if row % 2 == 0 {
                    page.rect(x, y, 1180, 42, [246, 248, 250]);
                }
                page.text(
                    x + 16,
                    y + 11,
                    &format!("preset row {row}  1920x1080 20fps"),
                    [31, 35, 40],
                    16,
                );
                let badge = [[63, 185, 80], [210, 153, 34], [31, 111, 235]][row % 3];
                page.rect(x + 980, y + 9, 120, 24, badge);
                page.text(x + 994, y + 13, "ready", [255, 255, 255], 14);
                y += 42;
            }
            y += 30;
        }
    }
    // Gradient figure.
    photo(&mut page, x, y, 1180, 420, 23);
    page.text(
        x,
        y + 434,
        "The capture frame over a terminal window.",
        [101, 109, 118],
        14,
    );
    y += 500;
    for i in 0..24 {
        page.text(
            x,
            y,
            &format!("Section {i}: scrolling keeps every glyph readable at 1080p."),
            [31, 35, 40],
            18,
        );
        y += 34;
    }
    page
}

fn ui1080_frames() -> Box<dyn Fn(u32) -> Vec<u8>> {
    let page = ui_page();
    let page_h = 3400i32;
    let max_scroll = page_h - H2 as i32;
    // hold, scroll, hold, scroll, hold
    let segments = [
        (0.0, 1.5, 0, 0),
        (1.5, 3.5, 0, 760),
        (3.5, 5.0, 760, 760),
        (5.0, 7.0, 760, 1560),
        (7.0, 8.0, 1560, 1560),
    ];
    Box::new(move |k| {
        let t = f64::from(k) / FPS2;
        let mut off = 1560;
        for (t0, t1, s0, s1) in segments {
            if t >= t0 && t <= t1 {
                let u = if t1 > t0 { (t - t0) / (t1 - t0) } else { 1.0 };
                let u = u * u * (3.0 - 2.0 * u);
                off = s0 + ((s1 - s0) as f64 * u) as i32;
                break;
            }
        }
        off = off.min(max_scroll);
        let mut img = Canvas::new(W2, H2, [255, 255, 255]);
        let row = (W2 * 4) as usize;
        img.bgra
            .copy_from_slice(&page.bgra[off as usize * row..(off as usize + H2 as usize) * row]);
        // Fixed header with search box + blinking caret.
        img.rect(0, 0, W2 as i32, 56, [255, 255, 255]);
        img.rect(0, 56, W2 as i32, 1, [208, 215, 222]);
        img.text(28, 16, "CropLoop docs", [31, 35, 40], 20);
        img.rect(420, 10, 520, 36, [246, 248, 250]);
        img.text(436, 18, "search encoder", [101, 109, 118], 16);
        if (t / 0.53) as i64 % 2 == 0 {
            img.rect(
                436 + Canvas::text_width("search encoder", 16) + 4,
                16,
                2,
                24,
                [31, 35, 40],
            );
        }
        // Scrollbar.
        let th = H2 as i32 * H2 as i32 / page_h;
        let ty = (H2 as i32 - th) * off / max_scroll;
        img.rect(W2 as i32 - 14, ty + 60, 8, th, [175, 184, 193]);
        // Mouse cursor drifting diagonally.
        let cx = 500 + (t * 90.0) as i32;
        let cy = 700 - (t * 45.0) as i32;
        for i in 0..22 {
            img.rect(cx, cy + i, (i / 2).max(1), 1, [20, 20, 20]);
        }
        img.bgra
    })
}

fn mixed1080_frames() -> Box<dyn Fn(u32) -> Vec<u8>> {
    // Static editor UI with an embedded 1024x576 moving inset.
    let sin = sin_table();
    let mut base = Canvas::new(W2, H2, [13, 17, 23]);
    base.rect(0, 0, W2 as i32, 48, [22, 27, 34]);
    for (i, c) in [[255, 95, 86], [255, 189, 46], [39, 201, 63]]
        .iter()
        .enumerate()
    {
        base.ellipse(26.0 + i as f64 * 28.0, 24.0, 8.0, 8.0, *c, 255);
    }
    base.text(130, 13, "main.rs - croploop", [139, 148, 158], 17);
    base.rect(0, 48, 300, H2 as i32 - 48, [16, 20, 27]);
    for (i, item) in [
        "src/main.rs",
        "crates/encode",
        "crates/session",
        "docs/ENCODER.md",
        "Cargo.toml",
        "README.md",
    ]
    .iter()
    .enumerate()
    {
        base.text(24, 84 + i as i32 * 36, item, [230, 237, 243], 16);
    }
    for i in 0..16 {
        base.text(
            340,
            84 + i * 30,
            &format!("let frame_{i} = capture.next(); // 1920x1080 @ 20fps"),
            [230, 237, 243],
            16,
        );
    }
    base.text(340, 600, "preview:", [139, 148, 158], 16);
    Box::new(move |k| {
        let t = f64::from(k) / FPS2;
        let mut img = Canvas {
            w: W2,
            h: H2,
            bgra: base.bgra.clone(),
        };
        motion_region(&mut img, 340, 640, 1024, 400, k, &sin);
        // Progress bar under the inset.
        img.rect(340, 1052, 1024, 8, [48, 54, 61]);
        img.rect(340, 1052, (1024.0 * t / DUR2) as i32, 8, [63, 185, 80]);
        // Clock + typing line changing over time.
        img.text(
            1700,
            13,
            &format!("00:0{}:{}", (t as u32) / 10, (t as u32) % 10),
            [230, 237, 243],
            17,
        );
        let typed = "cargo test -p croploop-encode";
        let n = ((t * 6.0) as usize).min(typed.len());
        img.rect(340, 560, 900, 30, [13, 17, 23]);
        img.text(340, 564, &typed[..n], [63, 185, 80], 17);
        // Cursor circling over the inset corner.
        let cx = 1500 + (sin[((k * 8) & 1023) as usize] * 120 / 1000);
        let cy = 300 + (sin[(((k * 8) + 256) & 1023) as usize] * 90 / 1000);
        for i in 0..22 {
            img.rect(cx, cy + i, (i / 2).max(1), 1, [255, 255, 255]);
        }
        img.bgra
    })
}

// ---- Minimal GIF decoder for PSNR (benchmark only) ----

fn lzw_decode(min_code: u8, data: &[u8], expected: usize) -> Vec<u8> {
    let clear = 1u32 << min_code;
    let eoi = clear + 1;
    let mut prefix = vec![0u32; 4096];
    let mut suffix = vec![0u8; 4096];
    let mut out = Vec::with_capacity(expected);
    let mut bitpos = 0usize;
    let read_code = |size: u32, data: &[u8], bitpos: &mut usize| -> Option<u32> {
        let byte = *bitpos / 8;
        if byte >= data.len() {
            return None;
        }
        let mut val = 0u32;
        for i in 0..size {
            let p = *bitpos + i as usize;
            if p / 8 >= data.len() {
                return None;
            }
            val |= u32::from((data[p / 8] >> (p % 8)) & 1) << i;
        }
        *bitpos += size as usize;
        Some(val)
    };
    let mut code_size = u32::from(min_code) + 1;
    let mut next = eoi + 1;
    let mut prev: Option<u32> = None;
    let mut stack: Vec<u8> = Vec::new();
    while let Some(code) = read_code(code_size, data, &mut bitpos) {
        if code == clear {
            code_size = u32::from(min_code) + 1;
            next = eoi + 1;
            prev = None;
            continue;
        }
        if code == eoi {
            break;
        }
        let first;
        if code < next {
            let mut c = code;
            while c >= clear && stack.len() <= 4096 {
                stack.push(suffix[c as usize]);
                c = prefix[c as usize];
            }
            first = c as u8;
            stack.push(first);
        } else if let Some(p) = prev {
            // KwKwK case.
            let mut c = p;
            while c >= clear && stack.len() <= 4096 {
                stack.push(suffix[c as usize]);
                c = prefix[c as usize];
            }
            first = c as u8;
            stack.push(first);
            stack.reverse();
            stack.push(first);
            out.extend_from_slice(&stack);
            stack.clear();
            if next < 4096 {
                prefix[next as usize] = p;
                suffix[next as usize] = first;
                next += 1;
                if next == (1 << code_size) && code_size < 12 {
                    code_size += 1;
                }
            }
            prev = Some(code);
            continue;
        } else {
            break;
        }
        stack.reverse();
        out.extend_from_slice(&stack);
        stack.clear();
        if let Some(p) = prev {
            if next < 4096 {
                prefix[next as usize] = p;
                suffix[next as usize] = first;
                next += 1;
                if next == (1 << code_size) && code_size < 12 {
                    code_size += 1;
                }
            }
        }
        prev = Some(code);
        if out.len() >= expected {
            break;
        }
    }
    out.truncate(expected);
    out
}

/// PSNR (dB) of the decoded GIF against source frames. Decoded
/// frames are matched to source frames by cumulative delay;
/// pixels are subsampled (every 13th) for speed. Scaled output
/// (Small) is compared against the source box-downscaled with
/// the encoder's own filter, so its PSNR measures palette /
/// threshold / temporal loss at the output size, not the
/// resolution reduction itself.
/// Box-average downscale mirroring the encoder's `scale_bgra`,
/// for scaled-preset PSNR. Identity when sizes already match.
fn downscale_bgra(bgra: &[u8], w: u32, h: u32, out_w: u32, out_h: u32) -> Vec<u8> {
    if out_w == w && out_h == h {
        return bgra.to_vec();
    }
    let mut out = vec![0u8; (out_w * out_h * 4) as usize];
    for oy in 0..out_h {
        let y0 = oy * h / out_h;
        let y1 = ((oy + 1) * h / out_h).max(y0 + 1);
        for ox in 0..out_w {
            let x0 = ox * w / out_w;
            let x1 = ((ox + 1) * w / out_w).max(x0 + 1);
            let mut sum = [0u64; 4];
            let mut n = 0u64;
            for y in y0..y1 {
                for x in x0..x1 {
                    let i = ((y * w + x) * 4) as usize;
                    for c in 0..4 {
                        sum[c] += u64::from(bgra[i + c]);
                    }
                    n += 1;
                }
            }
            let o = ((oy * out_w + ox) * 4) as usize;
            for c in 0..4 {
                out[o + c] = (sum[c] / n) as u8;
            }
        }
    }
    out
}

fn gif_psnr(
    gif: &[u8],
    n_frames: usize,
    frame_at: &dyn Fn(usize) -> Vec<u8>,
    w: u32,
    h: u32,
    fps: f64,
) -> Option<f64> {
    if gif.len() < 13 || &gif[0..6] != b"GIF89a" {
        return None;
    }
    let gw = u32::from(u16::from_le_bytes([gif[6], gif[7]]));
    let gh = u32::from(u16::from_le_bytes([gif[8], gif[9]]));
    if gw == 0 || gh == 0 || gw > w || gh > h {
        return None;
    }
    let packed = gif[10];
    let gct_size = if packed & 0x80 != 0 {
        3 * (1usize << ((packed & 0x07) + 1))
    } else {
        0
    };
    let mut palette = vec![[0u8; 3]; 256];
    for i in 0..gct_size / 3 {
        palette[i] = [gif[13 + i * 3], gif[14 + i * 3], gif[15 + i * 3]];
    }
    let mut pos = 13 + gct_size;
    let mut canvas = vec![0u8; (gw * gh * 3) as usize];
    let mut delay_cs = 0u32;
    let mut transp: Option<u8> = None;
    let mut start_cs = 0u64;
    let (mut sse, mut count) = (0f64, 0u64);
    let mut cached: (Option<usize>, Vec<u8>) = (None, Vec::new());
    while pos < gif.len() {
        match gif[pos] {
            0x3b => break,
            0x21 => {
                let label = gif[pos + 1];
                if label == 0xf9 {
                    delay_cs = u32::from(u16::from_le_bytes([gif[pos + 4], gif[pos + 5]]));
                    transp = if gif[pos + 3] & 1 != 0 {
                        Some(gif[pos + 6])
                    } else {
                        None
                    };
                    pos += 8;
                } else {
                    // Skip extension sub-blocks.
                    pos += 2;
                    while pos < gif.len() && gif[pos] != 0 {
                        pos += 1 + gif[pos] as usize;
                    }
                    pos += 1;
                }
            }
            0x2c => {
                let x = u32::from(u16::from_le_bytes([gif[pos + 1], gif[pos + 2]]));
                let y = u32::from(u16::from_le_bytes([gif[pos + 3], gif[pos + 4]]));
                let fw = u32::from(u16::from_le_bytes([gif[pos + 5], gif[pos + 6]]));
                let fh = u32::from(u16::from_le_bytes([gif[pos + 7], gif[pos + 8]]));
                let ipacked = gif[pos + 9];
                pos += 10;
                if ipacked & 0x80 != 0 {
                    pos += 3 * (1usize << ((ipacked & 0x07) + 1));
                }
                let min_code = gif[pos];
                pos += 1;
                let mut data = Vec::new();
                while pos < gif.len() && gif[pos] != 0 {
                    let n = gif[pos] as usize;
                    data.extend_from_slice(&gif[pos + 1..pos + 1 + n]);
                    pos += 1 + n;
                }
                pos += 1;
                let indices = lzw_decode(min_code, &data, (fw * fh) as usize);
                for (i, &idx) in indices.iter().enumerate() {
                    if Some(idx) == transp {
                        continue;
                    }
                    let px = x + (i as u32 % fw);
                    let py = y + (i as u32 / fw);
                    if px >= gw || py >= gh {
                        continue;
                    }
                    let o = ((py * gw + px) * 3) as usize;
                    canvas[o..o + 3].copy_from_slice(&palette[idx as usize]);
                }
                // Compare against the source frame shown at start_cs.
                let src_idx = ((start_cs as f64 / 100.0 * fps).round() as usize)
                    .min(n_frames.saturating_sub(1));
                if cached.0 != Some(src_idx) {
                    cached = (
                        Some(src_idx),
                        downscale_bgra(&frame_at(src_idx), w, h, gw, gh),
                    );
                }
                let src = &cached.1;
                let mut p = 0usize;
                while p < (gw * gh) as usize {
                    for c in 0..3 {
                        let d = f64::from(canvas[p * 3 + c]) - f64::from(src[p * 4 + (2 - c)]);
                        sse += d * d;
                        count += 1;
                    }
                    p += 13;
                }
                start_cs += u64::from(delay_cs);
                delay_cs = 0;
                transp = None;
            }
            _ => return None,
        }
    }
    if count == 0 {
        return None;
    }
    let mse = sse / count as f64;
    if mse <= 0.0 {
        return Some(f64::INFINITY);
    }
    Some(10.0 * (255.0f64 * 255.0 / mse).log10())
}

/// Threshold variant for A/B runs: `benchmark [clip] [preset]
/// [variant]` where variant is `beta3`, `beta4`, or explicit
/// `sharp,balanced,balanced-busy,small,small-busy` change
/// thresholds. Everything else stays at the shipped preset, so a
/// variant run isolates the threshold knob. Two env overrides
/// exist for preset experiments: `BENCH_SMALL_COLORS` (palette
/// cap incl. transparent, base and busy), `BENCH_SMALL_SCALE`
/// (output scale), `BENCH_SMALL_FPS` / `BENCH_SMALL_BUSY_FPS`
/// (frame-rate caps), `BENCH_BALANCED_BUSY_COLORS` and
/// `BENCH_BALANCED_BUSY_FPS`.
fn variant_settings(quality: Quality, variant: Option<&str>) -> EncoderSettings {
    let mut settings = quality.settings();
    let thresholds: Option<[u8; 5]> = match variant {
        None => None,
        Some("beta3") => Some([5, 8, 18, 16, 20]),
        Some("beta4") => Some([0, 4, 10, 8, 12]),
        Some(explicit) => {
            let parts: Vec<u8> = explicit
                .split(',')
                .map(|v| v.trim().parse().expect("threshold variant numbers"))
                .collect();
            assert_eq!(
                parts.len(),
                5,
                "variant must be beta3, beta4 or sharp,balanced,balanced-busy,small,small-busy"
            );
            Some(parts.try_into().unwrap())
        }
    };
    // Historical variants also restore the Small palette and
    // half-resolution scale of their release (64 incl.
    // transparent; beta.6 Small is full-resolution 256/128),
    // or the comparison would mix knobs.
    if matches!(variant, Some("beta3") | Some("beta4")) && quality == Quality::Small {
        settings.scale = 0.5;
        settings.max_colors = 64;
        settings.busy_max_colors = 64;
    }
    if let Some([sharp, balanced, balanced_busy, small, small_busy]) = thresholds {
        match quality {
            Quality::Sharp => {
                settings.change_threshold = sharp;
                settings.busy_change_threshold = sharp;
            }
            Quality::Balanced => {
                settings.change_threshold = balanced;
                settings.busy_change_threshold = balanced_busy;
            }
            Quality::Small => {
                settings.change_threshold = small;
                settings.busy_change_threshold = small_busy;
            }
        }
    }
    if quality == Quality::Balanced {
        if let Ok(colors) = std::env::var("BENCH_BALANCED_BUSY_COLORS") {
            settings.busy_max_colors = colors.parse().expect("BENCH_BALANCED_BUSY_COLORS");
        }
        if let Ok(fps) = std::env::var("BENCH_BALANCED_BUSY_FPS") {
            settings.busy_max_fps = fps.parse().expect("BENCH_BALANCED_BUSY_FPS");
        }
    }
    if quality == Quality::Small {
        if let Ok(colors) = std::env::var("BENCH_SMALL_COLORS") {
            let colors: u16 = colors.parse().expect("BENCH_SMALL_COLORS");
            settings.max_colors = colors;
            settings.busy_max_colors = colors;
        }
        if let Ok(colors) = std::env::var("BENCH_SMALL_BUSY_COLORS") {
            settings.busy_max_colors = colors.parse().expect("BENCH_SMALL_BUSY_COLORS");
        }
        if let Ok(scale) = std::env::var("BENCH_SMALL_SCALE") {
            settings.scale = scale.parse().expect("BENCH_SMALL_SCALE");
        }
        if let Ok(fps) = std::env::var("BENCH_SMALL_FPS") {
            settings.max_fps = fps.parse().expect("BENCH_SMALL_FPS");
        }
        if let Ok(fps) = std::env::var("BENCH_SMALL_BUSY_FPS") {
            settings.busy_max_fps = fps.parse().expect("BENCH_SMALL_BUSY_FPS");
        }
    }
    settings
}

/// Spool size for a clip, written to a sink: what the recording
/// size estimate sees while recording, for calibrating the
/// spool-bytes to predicted-GIF ratio. Opt-in via BENCH_SPOOL=1
/// because spooling 1080p motion is slow.
fn spool_bytes(w: u32, h: u32, frames: impl Iterator<Item = (u64, Vec<u8>)>, stop_cs: u64) -> u64 {
    let mut writer =
        SpoolWriter::new(std::io::sink(), Region::new(0, 0, w, h)).expect("spool writer");
    for (pts_cs, bgra) in frames {
        writer
            .write_frame(pts_cs, &bgra, OverlayMetadata::default())
            .expect("spool write");
    }
    writer.finish(stop_cs).expect("spool finish")
}

fn bench_spool() -> bool {
    std::env::var("BENCH_SPOOL").is_ok_and(|v| v == "1")
}

fn encode_clip(name: &str, frames: &[(f64, Vec<u8>)], stop: f64) -> Vec<u8> {
    encode_clip_q(
        name,
        W,
        H,
        10.0,
        frames,
        stop,
        "Balanced",
        Quality::Balanced.settings(),
        None,
    )
}

// Benchmark harness: bundling these into a struct would
// obscure the call sites for no benefit.
#[allow(clippy::too_many_arguments)]
fn encode_clip_q(
    name: &str,
    w: u32,
    h: u32,
    fps: f64,
    frames: &[(f64, Vec<u8>)],
    stop: f64,
    label: &str,
    settings: EncoderSettings,
    spool: Option<u64>,
) -> Vec<u8> {
    let pts: Vec<f64> = frames.iter().map(|(t, _)| *t).collect();
    let delays = quantize_delays(&pts, stop);
    let encode_frames: Vec<EncodeFrame> = frames
        .iter()
        .zip(delays.iter())
        .map(|((_, bgra), &delay_cs)| EncodeFrame {
            width: w,
            height: h,
            delay_cs,
            bgra: bgra.clone(),
        })
        .collect();
    let mut enc = DirtyRectEncoder::with_settings(settings);
    let mut out = Vec::new();
    let t0 = Instant::now();
    let stats = enc
        .encode(
            encode_frames.into_iter(),
            Quality::Balanced,
            &mut out,
            &mut |_| true,
        )
        .expect("encode");
    let elapsed = t0.elapsed().as_secs_f64();
    let psnr = gif_psnr(&out, frames.len(), &|i| frames[i].1.clone(), w, h, fps);
    let psnr_s = match psnr {
        Some(v) if v.is_infinite() => "inf".to_string(),
        Some(v) => format!("{v:.1}"),
        None => "n/a".to_string(),
    };
    let spool_s = match spool {
        Some(spool) => format!(
            "  spool {:.1} KiB ratio {:.3}",
            spool as f64 / 1024.0,
            stats.bytes_written as f64 / spool as f64
        ),
        None => String::new(),
    };
    println!(
        "{name:11} {label:9} {:10.1} KiB  {elapsed:6.2}s  frames {}->{} coalesced {} thinned {}  PSNR {psnr_s} dB{spool_s}",
        stats.bytes_written as f64 / 1024.0,
        stats.frames_in,
        stats.frames_written,
        enc.coalesced, enc.thinned
    );
    out
}

/// Streaming variant for 1080p clips: frames are generated on
/// demand so the benchmark never holds a whole 1080p clip
/// (160 frames x 8.3 MB) next to the encoder's own frame store.
/// Generation time is inside the measured encode time; it is the
/// same before/after optimisation, so comparisons stay fair, but
/// absolute times overstate encode-only time for motion clips.
fn encode_stream(
    name: &str,
    frame_at: &dyn Fn(u32) -> Vec<u8>,
    label: &str,
    settings: EncoderSettings,
    spool: Option<u64>,
) -> Vec<u8> {
    let n = (FPS2 * DUR2) as u32;
    let pts: Vec<f64> = (0..n).map(|k| f64::from(k) / FPS2).collect();
    let delays = quantize_delays(&pts, DUR2);
    let mut enc = DirtyRectEncoder::with_settings(settings);
    let mut out = Vec::new();
    let t0 = Instant::now();
    let stats = enc
        .encode(
            (0..n).map(|k| EncodeFrame {
                width: W2,
                height: H2,
                delay_cs: delays[k as usize],
                bgra: frame_at(k),
            }),
            Quality::Balanced,
            &mut out,
            &mut |_| true,
        )
        .expect("encode");
    let elapsed = t0.elapsed().as_secs_f64();
    let psnr = gif_psnr(&out, n as usize, &|i| frame_at(i as u32), W2, H2, FPS2);
    let psnr_s = match psnr {
        Some(v) if v.is_infinite() => "inf".to_string(),
        Some(v) => format!("{v:.1}"),
        None => "n/a".to_string(),
    };
    let spool_s = match spool {
        Some(spool) => format!(
            "  spool {:.1} KiB ratio {:.3}",
            spool as f64 / 1024.0,
            stats.bytes_written as f64 / spool as f64
        ),
        None => String::new(),
    };
    println!(
        "{name:11} {label:9} {:10.1} KiB  {elapsed:6.2}s  frames {}->{} coalesced {} thinned {}  PSNR {psnr_s} dB{spool_s}",
        stats.bytes_written as f64 / 1024.0,
        stats.frames_in,
        stats.frames_written,
        enc.coalesced, enc.thinned
    );
    out
}

fn decoder_self_test() {
    // The PSNR decoder must round-trip the encoder's LZW exactly,
    // including dictionary-full clears, or PSNR numbers are fiction.
    let mut state = 0x1234_5678u32;
    let mut next = move || {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (state >> 24) as u8
    };
    for (len, alphabet) in [(1usize, 256u16), (1_000, 4), (50_000, 16), (200_000, 256)] {
        let indices: Vec<u8> = (0..len)
            .map(|_| (u16::from(next()) % alphabet) as u8)
            .collect();
        let compressed = croploop_encode::gifwrite::lzw_compress(&indices);
        let decoded = lzw_decode(8, &compressed, len);
        assert_eq!(
            decoded, indices,
            "LZW round-trip len={len} alphabet={alphabet}"
        );
    }
}

fn main() {
    decoder_self_test();
    // Optional filters: benchmark [clip] [preset] [variant]
    // (e.g. motion1080 Balanced). The preset filter also accepts
    // the make-smaller modes Gentle and Half, which run only
    // when named explicitly so the default table stays the
    // three presets.
    let args: Vec<String> = std::env::args().skip(1).collect();
    let want_clip = args.first().cloned();
    let want_preset = args.get(1).cloned();
    let variant = args.get(2).cloned();
    let presets = [Quality::Small, Quality::Balanced, Quality::Sharp];
    let modes = [
        ("Gentle", MakeSmallerMode::Gentle),
        ("Half", MakeSmallerMode::HalfDimensions),
    ];
    let run_preset = |q: Quality| {
        want_preset
            .as_deref()
            .is_none_or(|p| p == "all" || p.eq_ignore_ascii_case(&format!("{q:?}")))
    };
    let run_mode = |label: &str| {
        want_preset
            .as_deref()
            .is_some_and(|p| p.eq_ignore_ascii_case(label))
    };
    let run_clip = |name: &str| want_clip.as_deref().is_none_or(|c| c == "all" || c == name);

    let mut terminal_gif = Vec::new();
    for (name, gen) in [
        (
            "terminal",
            terminal_clip as fn() -> (Vec<(f64, Vec<u8>)>, f64),
        ),
        ("docs", docs_clip),
        ("smooth", smooth_clip),
    ] {
        if !run_clip(name) {
            continue;
        }
        let (frames, stop) = gen();
        let fps = if name == "smooth" { 15.0 } else { 10.0 };
        let spool = bench_spool().then(|| {
            spool_bytes(
                W,
                H,
                frames
                    .iter()
                    .map(|(t, bgra)| ((t * 100.0).round() as u64, bgra.clone())),
                (stop * 100.0).round() as u64,
            )
        });
        for quality in presets {
            if !run_preset(quality) {
                continue;
            }
            let gif = encode_clip_q(
                name,
                W,
                H,
                fps,
                &frames,
                stop,
                &format!("{quality:?}"),
                variant_settings(quality, variant.as_deref()),
                spool,
            );
            if name == "terminal" && quality == Quality::Balanced {
                terminal_gif = gif;
            }
        }
        for (label, mode) in modes {
            if run_mode(label) {
                encode_clip_q(
                    name,
                    W,
                    H,
                    fps,
                    &frames,
                    stop,
                    label,
                    mode.settings(),
                    spool,
                );
            }
        }
    }

    // 1080p clips, generated frame-by-frame (see encode_stream).
    for (name, gen) in [
        (
            "ui1080",
            ui1080_frames as fn() -> Box<dyn Fn(u32) -> Vec<u8>>,
        ),
        ("motion1080", motion1080_frames),
        ("mixed1080", mixed1080_frames),
    ] {
        if !run_clip(name) {
            continue;
        }
        let frame_at = gen();
        let spool = bench_spool().then(|| {
            let n = (FPS2 * DUR2) as u32;
            spool_bytes(
                W2,
                H2,
                (0..n).map(|k| ((f64::from(k) / FPS2 * 100.0).round() as u64, frame_at(k))),
                (DUR2 * 100.0) as u64,
            )
        });
        for quality in presets {
            if run_preset(quality) {
                encode_stream(
                    name,
                    &frame_at,
                    &format!("{quality:?}"),
                    variant_settings(quality, variant.as_deref()),
                    spool,
                );
            }
        }
        for (label, mode) in modes {
            if run_mode(label) {
                encode_stream(name, &frame_at, label, mode.settings(), spool);
            }
        }
    }
    if want_clip.is_some() {
        return; // filtered run: skip spool section
    }

    // Spool on the terminal clip (budget: 800x450 UI 30s <= 50 MB),
    // then re-export and require byte-identical GIF.
    let (frames, stop) = terminal_clip();
    let (frames, stop) = (&frames, stop);
    let mut spool = Vec::new();
    let t0 = Instant::now();
    let mut writer = SpoolWriter::new(&mut spool, Region::new(0, 0, W, H)).expect("spool writer");
    for (t, bgra) in frames {
        writer
            .write_frame((t * 100.0).round() as u64, bgra, OverlayMetadata::default())
            .expect("spool write");
    }
    let spool_bytes = writer
        .finish((stop * 100.0).round() as u64)
        .expect("spool finish");
    let write_s = t0.elapsed().as_secs_f64();
    let t0 = Instant::now();
    let contents = read_spool_bytes(&spool).expect("spool read");
    let read_s = t0.elapsed().as_secs_f64();
    assert_eq!(contents.frames.len(), frames.len());
    assert!(contents.clean_end && !contents.truncated);
    let re_frames: Vec<(f64, Vec<u8>)> = contents
        .frames
        .iter()
        .map(|f| (f.pts_cs as f64 / 100.0, f.bgra.clone()))
        .collect();
    let re_gif = encode_clip("re-export", &re_frames, stop);
    println!(
        "spool terminal qoi+zlib {:.1} KiB  write {write_s:.2}s read {read_s:.2}s  re-export identical: {}",
        spool_bytes as f64 / 1024.0,
        re_gif == terminal_gif
    );
    assert_eq!(re_gif, terminal_gif, "re-export must reproduce the GIF");

    // Crash recovery at 25/50/90% truncation.
    for frac in [0.25, 0.5, 0.9] {
        let cut = &spool[..(spool.len() as f64 * frac) as usize];
        let recovered = read_spool_bytes(cut).expect("recover");
        println!(
            "crash trunc {frac}: recovered {} frames, detected={}",
            recovered.frames.len(),
            recovered.truncated
        );
        assert!(recovered.truncated && !recovered.frames.is_empty());
    }
}
