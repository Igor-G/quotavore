//! The tray icon, drawn at runtime: the Quotavore coin, with a bite that grows as the
//! 5-hour window is used (quotavore_core::brand). On macOS it's a template image (alpha
//! only), so the system tints it for light and dark menu bars.

use tauri::image::Image;
use quotavore_core::brand::{self, Size};

const S: u32 = 36; // 18 pt at 2x

pub fn icon(pct: f64) -> Image<'static> {
    let used = (pct / 100.0).clamp(0.0, 1.0);
    let rgb: [u8; 3] = if cfg!(target_os = "macos") { [0, 0, 0] } else { [255, 92, 138] };
    let mut px = vec![0u8; (S * S * 4) as usize];
    for y in 0..S {
        for x in 0..S {
            // the coin (r = 41 of 100) fills 30 of the 36 pixels
            let a = brand::coverage(x, y, S, 0.0, used, Size::Small, 4);
            let i = ((y * S + x) * 4) as usize;
            px[i..i + 3].copy_from_slice(&rgb);
            px[i + 3] = (a * 255.0).round() as u8;
        }
    }
    Image::new_owned(px, S, S)
}
