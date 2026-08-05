//! QR-code rendering for the finished screen.
//!
//! Turns the guest's download URL (`<public_url>/s/<session-id>`) into an
//! `egui::ColorImage` that the UI uploads as a texture. We render the raw module
//! matrix ourselves — black modules on a white background with a quiet-zone
//! border — rather than pulling in `qrcode`'s image/svg backends.

use egui::{Color32, ColorImage};
use qrcode::{Color, QrCode};

/// Blank modules to leave around the code so scanners lock on. Four is the
/// standard minimum quiet zone.
const QUIET: usize = 2;
/// Pixels per QR module. Big enough that the on-screen code scans from a phone
/// held at arm's length; the UI scales the texture to fit its panel anyway.
const SCALE: usize = 8;

/// Render `data` as a black-on-white QR `ColorImage`, or return an error string
/// if the data can't be encoded (e.g. too long for any version).
pub fn image(data: &str) -> Result<ColorImage, String> {
    let code = QrCode::new(data.as_bytes()).map_err(|e| format!("encode QR: {e}"))?;
    let modules = code.width(); // modules per side (the code is square)
    let colors = code.to_colors(); // row-major; `Color::Dark` == dark module

    // Total side length in pixels, including the quiet zone on both sides.
    let side_modules = modules + QUIET * 2;
    let side_px = side_modules * SCALE;

    let mut pixels = vec![Color32::WHITE; side_px * side_px];
    for my in 0..modules {
        for mx in 0..modules {
            if colors[my * modules + mx] != Color::Dark {
                continue;
            }
            // Top-left pixel of this module, offset by the quiet zone.
            let px0 = (mx + QUIET) * SCALE;
            let py0 = (my + QUIET) * SCALE;
            for dy in 0..SCALE {
                let row = (py0 + dy) * side_px;
                for dx in 0..SCALE {
                    pixels[row + px0 + dx] = Color32::BLACK;
                }
            }
        }
    }

    Ok(ColorImage::new([side_px, side_px], pixels))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_square_image_with_quiet_zone() {
        let img = image("https://example.com/s/photobooth-1").unwrap();
        assert_eq!(img.size[0], img.size[1], "QR image is square");
        // Must be at least the quiet zone on both sides, scaled up.
        assert!(img.size[0] >= (QUIET * 2 + 21) * SCALE);
        // The very first pixel is in the quiet zone, so it's white.
        assert_eq!(img.pixels[0], Color32::WHITE);
        // At least some modules encoded to black.
        assert!(img.pixels.iter().any(|&p| p == Color32::BLACK));
    }

    #[test]
    fn errors_on_unencodable_data() {
        // Far beyond the capacity of any QR version.
        let huge = "x".repeat(10_000);
        assert!(image(&huge).is_err());
    }
}
