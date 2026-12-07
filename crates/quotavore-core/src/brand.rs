//! The Quotavore mark: a coin stamped with a snout, with a bite out of its top-left
//! edge (never the right: that's where Apple's bite is, and it opposes look-alikes). The bite is the meter: it grows with how much of the plan window is used.
//!
//! One geometry, in a 100 × 100 box, drawn three ways: `inside` for raster icons (the
//! menu-bar template image, the app icons), `svg` for vector files. Small sizes (≤ 32 px)
//! get bigger nostrils and no ridged edge, so the snout survives at 16 px.

/// Coin centre and radius.
pub const C: f64 = 50.0;
pub const R: f64 = 41.0;

/// One bite: a main circle on the top-left rim and a tooth on each side of it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bite {
    pub main: (f64, f64, f64),
    pub teeth: [(f64, f64); 2],
    pub tooth_r: f64,
}

/// The bite at `used` (0..=1 of the window): a nibble when fresh, the whole top-left
/// quarter at 100%. It stops short of the snout: a coin eaten past it is a crescent moon
/// (macOS's dark-mode icon) and no longer a hog.
pub fn bite(used: f64) -> Bite {
    let p = used.clamp(0.0, 1.0);
    let phi = -3.0 * std::f64::consts::FRAC_PI_4; // up and to the left
    let d = 47.0 - 13.0 * p;
    let mr = 9.0 + 13.0 * p;
    let off = mr / R * 0.95;
    let td = d + 3.0;
    let at = |dist: f64, a: f64| (C + dist * a.cos(), C + dist * a.sin());
    let m = at(d, phi);
    Bite { main: (m.0, m.1, mr), teeth: [at(td, phi - off), at(td, phi + off)], tooth_r: mr * 0.55 }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Size {
    /// 32 px and below: heavier snout, no rim
    Small,
    /// 64 px and up: a thin raised rim, as on a coin's face
    Large,
}

fn nostrils(size: Size) -> [(f64, f64, f64, f64); 2] {
    let (rx, ry) = if size == Size::Small { (7.0, 10.5) } else { (6.0, 9.5) };
    // a little low and right of centre, leaving the top-left to the bite
    [(44.0, 56.0, rx, ry), (60.0, 56.0, rx, ry)]
}

/// The rim line on large sizes: a cut ring just inside the edge.
const RIM: (f64, f64) = (35.2, 36.8);

/// Is (x, y), in the 100-unit box, on the coin's ink?
pub fn inside(x: f64, y: f64, used: f64, size: Size) -> bool {
    let (dx, dy) = (x - C, y - C);
    let r = (dx * dx + dy * dy).sqrt();
    if r > R {
        return false;
    }
    for (cx, cy, rx, ry) in nostrils(size) {
        if ((x - cx) / rx).powi(2) + ((y - cy) / ry).powi(2) <= 1.0 {
            return false;
        }
    }
    let b = bite(used);
    let hit = |cx: f64, cy: f64, cr: f64| (x - cx).powi(2) + (y - cy).powi(2) <= cr * cr;
    if hit(b.main.0, b.main.1, b.main.2) || b.teeth.iter().any(|t| hit(t.0, t.1, b.tooth_r)) {
        return false;
    }
    !(size == Size::Large && r >= RIM.0 && r <= RIM.1)
}

/// Coverage (0..=1) of a pixel `(px, py)` in an `n`-pixel square that the mark fills
/// with `margin` pixels on each side, supersampled `ss`×`ss`.
pub fn coverage(px: u32, py: u32, n: u32, margin: f64, used: f64, size: Size, ss: u32) -> f64 {
    let scale = 100.0 / (n as f64 - 2.0 * margin);
    let mut hits = 0;
    for sy in 0..ss {
        for sx in 0..ss {
            let x = (px as f64 + (sx as f64 + 0.5) / ss as f64 - margin) * scale;
            let y = (py as f64 + (sy as f64 + 0.5) / ss as f64 - margin) * scale;
            hits += inside(x, y, used, size) as u32;
        }
    }
    hits as f64 / (ss * ss) as f64
}

/// The mark as an SVG file: one `fill` colour, everything cut out is transparent.
pub fn svg(used: f64, size: Size, fill: &str) -> String {
    let b = bite(used);
    let f = |v: f64| format!("{:.2}", v);
    let mut cuts = String::new();
    for (cx, cy, rx, ry) in nostrils(size) {
        cuts += &format!(r#"<ellipse cx="{}" cy="{}" rx="{}" ry="{}"/>"#, f(cx), f(cy), f(rx), f(ry));
    }
    cuts += &format!(r#"<circle cx="{}" cy="{}" r="{}"/>"#, f(b.main.0), f(b.main.1), f(b.main.2));
    for t in b.teeth {
        cuts += &format!(r#"<circle cx="{}" cy="{}" r="{}"/>"#, f(t.0), f(t.1), f(b.tooth_r));
    }
    if size == Size::Large {
        cuts += &format!(r##"<circle cx="50" cy="50" r="{}" fill="none" stroke="#000" stroke-width="{}"/>"##,
                         f((RIM.0 + RIM.1) / 2.0), f(RIM.1 - RIM.0));
    }
    format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100"><mask id="bite" maskUnits="userSpaceOnUse" x="0" y="0" width="100" height="100"><rect width="100" height="100" fill="#fff"/><g fill="#000">{cuts}</g></mask><circle cx="50" cy="50" r="41" fill="{fill}" mask="url(#bite)"/></svg>"##
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bite_grows_with_use_and_the_snout_stays_until_late() {
        let ink = |p: f64| (0..100).flat_map(|y| (0..100).map(move |x| (x, y)))
            .filter(|&(x, y)| inside(x as f64 + 0.5, y as f64 + 0.5, p, Size::Small)).count();
        let (fresh, half, full) = (ink(0.0), ink(0.5), ink(1.0));
        assert!(fresh > half && half > full, "{fresh} {half} {full}");
        assert!(full > 0, "something of the coin is left at 100%");
        // the snout is cut out and the coin right around it stays, even at 100%
        for p in [0.0, 0.5, 1.0] {
            for size in [Size::Small, Size::Large] {
                for (cx, cy, rx, ry) in nostrils(size) {
                    assert!(!inside(cx, cy, p, size));
                    for k in 0..24 {
                        let a = k as f64 / 24.0 * std::f64::consts::TAU;
                        let (x, y) = (cx + (rx + 2.0) * a.cos(), cy + (ry + 2.0) * a.sin());
                        let in_nostril = nostrils(size).iter().any(|n| ((x - n.0) / n.2).powi(2) + ((y - n.1) / n.3).powi(2) <= 1.0);
                        assert!(inside(x, y, p, size) || in_nostril, "snout edge eaten at {p}: {x:.1},{y:.1}");
                    }
                }
            }
        }
        // the top-left rim is bitten even when fresh; the right side never is
        assert!(!inside(50.0 - 40.0 * 0.7071, 50.0 - 40.0 * 0.7071, 0.0, Size::Small));
        assert!(inside(70.0, 72.0, 1.0, Size::Small) && inside(88.0, 50.0, 0.4, Size::Small));
        assert!(svg(0.4, Size::Large, "#FF5C8A").contains("mask=\"url(#bite)\""));
    }
}
