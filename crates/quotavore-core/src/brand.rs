//! The Quotavore mark: a token (a superellipse of power 4) with a bite out of its top-left
//! corner. The bite is the meter: it grows with how much of the plan window is used, from
//! a nibble on the corner to the whole corner. It is never on the right (that is where
//! Apple's bite is) and it always shows three teeth, so it reads as a bite and not as a
//! clipped corner.
//!
//! One geometry, in a 100 × 100 box, drawn two ways: `inside` for raster images (the
//! menu-bar template image, the app icons), `svg` for vector files. One flat shape, the
//! same at every size: no rim and no inner detail.

/// Token centre and half-width: it spans 9..91 of the box.
pub const C: f64 = 50.0;
pub const S: f64 = 41.0;

/// One bite: a main circle on the top-left diagonal and a tooth on each side of it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bite {
    pub main: (f64, f64, f64),
    pub teeth: [(f64, f64); 2],
    pub tooth_r: f64,
}

/// The bite at `used` (0..=1 of the window): the main circle's centre is 55 from the
/// middle with radius 14 when fresh, 37 with radius 27 when full. Each tooth sits where
/// the main circle crosses the token's edge, pulled a little inward, so both teeth cut
/// the edge at every fill.
pub fn bite(used: f64) -> Bite {
    let p = used.clamp(0.0, 1.0);
    let phi = -3.0 * std::f64::consts::FRAC_PI_4; // up and to the left
    let d = 55.0 - 18.0 * p;
    let mr = 14.0 + 13.0 * p;
    let (mx, my) = (C + d * phi.cos(), C + d * phi.sin());
    let inward = phi + std::f64::consts::PI;
    let on_main = |t: f64| (mx + mr * t.cos(), my + mr * t.sin());
    let tooth = |side: f64| {
        // walk round the main circle from the point facing the centre to where it leaves the token
        let (mut a, mut b) = (0.0, std::f64::consts::PI);
        for _ in 0..40 {
            let m = (a + b) / 2.0;
            let (x, y) = on_main(inward + side * m);
            if in_token(x, y) { a = m } else { b = m }
        }
        let (x, y) = on_main(inward + side * (a + b) / 2.0);
        let l = ((C - x).powi(2) + (C - y).powi(2)).sqrt();
        (x + (C - x) / l * mr * 0.35, y + (C - y) / l * mr * 0.35)
    };
    Bite { main: (mx, my, mr), teeth: [tooth(1.0), tooth(-1.0)], tooth_r: mr * 0.55 }
}

/// Is (x, y) inside the whole, unbitten token?
pub fn in_token(x: f64, y: f64) -> bool {
    ((x - C) / S).abs().powi(4) + ((y - C) / S).abs().powi(4) <= 1.0
}

fn bitten(b: &Bite, x: f64, y: f64) -> bool {
    let hit = |cx: f64, cy: f64, cr: f64| (x - cx).powi(2) + (y - cy).powi(2) <= cr * cr;
    hit(b.main.0, b.main.1, b.main.2) || b.teeth.iter().any(|t| hit(t.0, t.1, b.tooth_r))
}

/// Is (x, y), in the 100-unit box, on the mark's ink?
pub fn inside(x: f64, y: f64, used: f64) -> bool {
    in_token(x, y) && !bitten(&bite(used), x, y)
}

/// Coverage (0..=1) of a pixel `(px, py)` in an `n`-pixel square that the mark fills
/// with `margin` pixels on each side, supersampled `ss`×`ss`.
pub fn coverage(px: u32, py: u32, n: u32, margin: f64, used: f64, ss: u32) -> f64 {
    let scale = 100.0 / (n as f64 - 2.0 * margin);
    let b = bite(used);
    let mut hits = 0;
    for sy in 0..ss {
        for sx in 0..ss {
            let x = (px as f64 + (sx as f64 + 0.5) / ss as f64 - margin) * scale;
            let y = (py as f64 + (sy as f64 + 0.5) / ss as f64 - margin) * scale;
            hits += (in_token(x, y) && !bitten(&b, x, y)) as u32;
        }
    }
    hits as f64 / (ss * ss) as f64
}

/// The token's outline as SVG path data.
pub fn outline() -> String {
    let n = 96;
    let pts: Vec<String> = (0..n)
        .map(|i| {
            let t = i as f64 / n as f64 * std::f64::consts::TAU;
            let (c, s) = (t.cos(), t.sin());
            let x = C + S * c.signum() * c.abs().sqrt();
            let y = C + S * s.signum() * s.abs().sqrt();
            format!("{x:.2} {y:.2}")
        })
        .collect();
    format!("M{}Z", pts.join("L"))
}

/// The mark as an SVG file: one `fill` colour, the bite transparent.
pub fn svg(used: f64, fill: &str) -> String {
    let b = bite(used);
    let f = |v: f64| format!("{:.2}", v);
    let mut cuts = format!(r#"<circle cx="{}" cy="{}" r="{}"/>"#, f(b.main.0), f(b.main.1), f(b.main.2));
    for t in b.teeth {
        cuts += &format!(r#"<circle cx="{}" cy="{}" r="{}"/>"#, f(t.0), f(t.1), f(b.tooth_r));
    }
    format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100"><mask id="bite" maskUnits="userSpaceOnUse" x="0" y="0" width="100" height="100"><rect width="100" height="100" fill="#fff"/><g fill="#000">{cuts}</g></mask><path d="{}" fill="{fill}" mask="url(#bite)"/></svg>"##,
        outline()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grid() -> impl Iterator<Item = (f64, f64)> {
        (0..200).flat_map(|y| (0..200).map(move |x| (x as f64 / 2.0 + 0.25, y as f64 / 2.0 + 0.25)))
    }

    #[test]
    fn the_bite_grows_with_use_and_stays_in_the_top_left() {
        let ink = |p: f64| grid().filter(|&(x, y)| inside(x, y, p)).count();
        let whole = grid().filter(|&(x, y)| in_token(x, y)).count();
        let (fresh, half, full) = (ink(0.0), ink(0.5), ink(1.0));
        assert!(whole > fresh && fresh > half && half > full, "{whole} {fresh} {half} {full}");
        // even full, most of the token is left: it is a bitten token, not a crumb
        assert!(full * 10 > whole * 6, "{full} of {whole}");
        // the corner is bitten even when fresh; the bottom-right half never is
        assert!(!inside(14.0, 14.0, 0.0));
        for p in [0.0, 0.25, 0.5, 0.75, 1.0] {
            for (x, y) in grid().filter(|&(x, y)| x + y >= 95.0) {
                assert_eq!(inside(x, y, p), in_token(x, y), "bitten at {p}: {x},{y}");
            }
        }
    }

    #[test]
    fn every_tooth_shows_at_every_fill() {
        // a tooth that only cuts where the main circle already did, or outside the token,
        // would smooth the bite into one scoop
        for k in 0..=20 {
            let p = k as f64 / 20.0;
            let b = bite(p);
            for t in b.teeth {
                let own = grid().any(|(x, y)| {
                    in_token(x, y)
                        && (x - t.0).powi(2) + (y - t.1).powi(2) <= b.tooth_r.powi(2)
                        && (x - b.main.0).powi(2) + (y - b.main.1).powi(2) > b.main.2.powi(2)
                });
                assert!(own, "a tooth is hidden at {p}");
            }
        }
    }

    #[test]
    fn the_svg_is_one_masked_shape() {
        let s = svg(0.4, "#0E8F87");
        assert!(s.contains("mask=\"url(#bite)\"") && s.contains("fill=\"#0E8F87\""));
        assert_eq!(s.matches("<path").count(), 1);
    }
}
