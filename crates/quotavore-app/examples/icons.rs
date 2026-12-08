//! Regenerates every brand image from quotavore_core::brand, so the menu bar, the app
//! icon and the vector files can't drift apart:
//!
//!   cargo run -p quotavore-app --example icons [preview.png]
//!
//! writes icons/*.png (app icon), ui/icon.png (the popover's header mark) and
//! ../../brand/*.svg; with an argument, also a sheet of the menu-bar states at 1x and 2x.

use std::path::Path;
use quotavore_core::brand;

/// Teal on light grounds (the mark, the website), and lit teal on dark (the app icon).
const TEAL: [u8; 3] = [0x0E, 0x8F, 0x87];
const TEAL_LIT: [u8; 3] = [0x3C, 0xCF, 0xC3];
/// The app icon's dark tile, top to bottom.
const TILE_TOP: [u8; 3] = [0x2B, 0x33, 0x3A];
const TILE_BOTTOM: [u8; 3] = [0x15, 0x1A, 0x1F];
const INK: [u8; 3] = [0x17, 0x18, 0x1A];

/// The tile's light edge: the inner 98.6% of the squircle is the ground, the rest the edge.
const EDGE: f64 = 0.986;

/// The bite on the app icon: a fixed, recognisable state, not a reading.
const ICON_BITE: f64 = 0.7;

fn save(path: &Path, n: u32, rgba: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let w = std::io::BufWriter::new(std::fs::File::create(path).unwrap());
    let mut enc = png::Encoder::new(w, n, n);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.write_header().unwrap().write_image_data(rgba).unwrap();
    println!("wrote {}", path.display());
}

fn mix(a: [u8; 3], b: [u8; 3], t: f64) -> [u8; 3] {
    [0, 1, 2].map(|i| (a[i] as f64 + (b[i] as f64 - a[i] as f64) * t).round() as u8)
}

/// macOS app icon: a dark squircle (Apple's grid: 824 of 1024, centred) with the token in lit teal.
fn app_icon(n: u32) -> Vec<u8> {
    let half = n as f64 * 0.4023;
    let c = n as f64 / 2.0;
    let ss = 4;
    // the token's 100-unit box spans 70% of the tile (the token itself, 82 of 100, is 57%)
    let margin = n as f64 * 0.218;
    let mut px = vec![0u8; (n * n * 4) as usize];
    for y in 0..n {
        for x in 0..n {
            let (mut tile, mut inner) = (0.0, 0.0);
            for sy in 0..ss {
                for sx in 0..ss {
                    let u = ((x as f64 + (sx as f64 + 0.5) / ss as f64) - c) / half;
                    let v = ((y as f64 + (sy as f64 + 0.5) / ss as f64) - c) / half;
                    tile += (u.abs().powi(5) + v.abs().powi(5) <= 1.0) as u32 as f64;
                    let (u, v) = (u / EDGE, v / EDGE);
                    inner += (u.abs().powi(5) + v.abs().powi(5) <= 1.0) as u32 as f64;
                }
            }
            tile /= (ss * ss) as f64;
            inner /= (ss * ss) as f64;
            let token = brand::coverage(x, y, n, margin, ICON_BITE, ss);
            let ground = mix(TILE_TOP, TILE_BOTTOM, y as f64 / n as f64);
            // a faint light edge, so the dark tile still has an outline on a dark Dock
            let ground = mix(ground, [0xFF, 0xFF, 0xFF], (tile - inner).max(0.0) * 0.16);
            let rgb = mix(ground, TEAL_LIT, token);
            let i = ((y * n + x) * 4) as usize;
            px[i..i + 3].copy_from_slice(&rgb);
            px[i + 3] = (tile * 255.0).round() as u8;
        }
    }
    px
}

/// The bare mark in one colour on transparent.
fn mark(n: u32, used: f64, rgb: [u8; 3]) -> Vec<u8> {
    let mut px = vec![0u8; (n * n * 4) as usize];
    for y in 0..n {
        for x in 0..n {
            let a = brand::coverage(x, y, n, 0.0, used, 4);
            let i = ((y * n + x) * 4) as usize;
            px[i..i + 3].copy_from_slice(&rgb);
            px[i + 3] = (a * 255.0).round() as u8;
        }
    }
    px
}

/// A sheet of the menu-bar states (0..100%) on light and dark bars, 1x and 2x.
fn preview(path: &Path) {
    let states = [0.0, 0.2, 0.4, 0.6, 0.8, 1.0];
    let (cell, rows) = (56u32, 4u32);
    let w = cell * states.len() as u32;
    let h = cell * rows;
    let mut px = vec![0u8; (w * h * 4) as usize];
    for row in 0..rows {
        let dark = row % 2 == 1;
        let (bg, fg) = if dark { ([0x2A, 0x26, 0x2E], [0xF4, 0xF1, 0xF6]) } else { ([0xEC, 0xEA, 0xEE], INK) };
        let n = if row < 2 { 16 } else { 32 };
        for (k, &p) in states.iter().enumerate() {
            let m = mark(n, p, fg);
            for y in 0..cell {
                for x in 0..cell {
                    let (gx, gy) = (k as u32 * cell + x, row * cell + y);
                    let (ox, oy) = ((cell - n) / 2, (cell - n) / 2);
                    let mut rgb = bg;
                    if x >= ox && x < ox + n && y >= oy && y < oy + n {
                        let j = (((y - oy) * n + (x - ox)) * 4) as usize;
                        rgb = mix(bg, fg, m[j + 3] as f64 / 255.0);
                    }
                    let i = ((gy * w + gx) * 4) as usize;
                    px[i..i + 3].copy_from_slice(&rgb);
                    px[i + 3] = 255;
                }
            }
        }
    }
    let wtr = std::io::BufWriter::new(std::fs::File::create(path).unwrap());
    let mut enc = png::Encoder::new(wtr, w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.write_header().unwrap().write_image_data(&px).unwrap();
    println!("wrote {}", path.display());
}

fn main() {
    let app = Path::new(env!("CARGO_MANIFEST_DIR"));
    for (n, name) in [(32, "32x32.png"), (128, "128x128.png"), (512, "icon.png")] {
        save(&app.join("icons").join(name), n, &app_icon(n));
    }
    // the popover header shows it at 20 px: the bare mark reads better there than a tile
    save(&app.join("ui/icon.png"), 128, &mark(128, ICON_BITE, TEAL));

    let out = app.join("../../brand");
    std::fs::create_dir_all(&out).unwrap();
    let write = |name: &str, s: String| {
        std::fs::write(out.join(name), s).unwrap();
        println!("wrote {}", out.join(name).display());
    };
    write("mark.svg", brand::svg(ICON_BITE, "#0E8F87"));
    write("mark-ink.svg", brand::svg(ICON_BITE, "#17181A"));
    for p in [0, 20, 40, 60, 80, 100] {
        write(&format!("meter-{p:03}.svg"), brand::svg(p as f64 / 100.0, "#17181A"));
    }
    if let Some(p) = std::env::args().nth(1) {
        preview(Path::new(&p));
    }
}
