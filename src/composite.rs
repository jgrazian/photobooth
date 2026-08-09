//! Builds the final photo grid from the captured shots (1, 2, or 4 panels).
//!
//! Layout geometry (panel size, borders, background) comes from the
//! [`Composite`] config. Three optional, independent embellishments come from
//! the [`Banner`] config:
//!
//! - `banner.image` — a graphic overlaid on the bottom-left of the collage
//!   (`None` ⇒ no banner graphic — the default).
//! - A caption printed across the top border (`banner.text`, `banner.font_size`,
//!   `banner.font`); `None`/blank text ⇒ no caption.
//! - A caption printed across the bottom border (`banner.bottom_text`,
//!   `banner.bottom_font_size`, `banner.bottom_font`), whose size and font fall
//!   back to the top caption's when unset.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use ab_glyph::{Font, FontVec, PxScale, ScaleFont, point};
use image::{Rgba, RgbaImage, imageops};

use crate::config::{Banner, Composite};

/// Default caption font, embedded at build time so it always ships with the
/// binary. Overridden by a `.ttf`/`.otf` path in `banner.font`.
const DEFAULT_FONT_TTF: &[u8] = include_bytes!("../assets/Tangerine-Regular.ttf");

/// Arrange the shots onto a solid background, laid out by [`grid_dims`] for the
/// shot count (1 single panel, 2 vertically stacked, 4 in a 2x2 grid).
///
/// The panel height is derived from the first shot's aspect ratio; every DSLR
/// frame in a session shares the same ratio, so the grid stays uniform.
pub fn build(shots: &[RgbaImage], comp: &Composite, banner: &Banner) -> RgbaImage {
    let (cols, rows) = grid_dims(shots.len());
    // Guard against a zero panel width in config (would make a 0-sized image).
    let panel_w = comp.panel_width.max(1);
    let outer = comp.outer_border;
    let inner = comp.inner_border;
    let (sw, sh) = shots
        .first()
        .map(|s| (s.width().max(1), s.height().max(1)))
        .unwrap_or((3, 2));
    let panel_h = (((u64::from(panel_w) * u64::from(sh)) / u64::from(sw)) as u32).max(1);

    // Two outer borders plus one interior border between each row/column.
    let canvas_w = outer * 2 + panel_w * cols + inner * (cols - 1);
    let canvas_h = outer * 2 + panel_h * rows + inner * (rows - 1);
    let bg = Rgba([comp.background[0], comp.background[1], comp.background[2], 255]);
    let mut canvas = RgbaImage::from_pixel(canvas_w, canvas_h, bg);

    for (i, shot) in shots.iter().take((cols * rows) as usize).enumerate() {
        let resized = imageops::resize(shot, panel_w, panel_h, imageops::FilterType::Triangle);
        let col = i as u32 % cols;
        let row = i as u32 / cols;
        let x = outer + col * (panel_w + inner);
        let y = outer + row * (panel_h + inner);
        imageops::overlay(&mut canvas, &resized, i64::from(x), i64::from(y));
    }

    overlay_banner(&mut canvas, banner, comp.banner_box);
    overlay_banner_text(&mut canvas, banner, comp.outer_border);
    overlay_bottom_text(&mut canvas, banner, comp.outer_border);

    canvas
}

/// Grid layout (columns, rows) for a given shot count: 1 ⇒ 1x1, 2 ⇒ 1x2
/// (vertically stacked), 4 ⇒ 2x2. Any other count falls back to a near-square
/// grid.
fn grid_dims(count: usize) -> (u32, u32) {
    match count {
        0 | 1 => (1, 1),
        2 => (1, 2),
        4 => (2, 2),
        n => {
            let cols = (n as f64).sqrt().ceil() as u32;
            let rows = (n as u32).div_ceil(cols);
            (cols, rows)
        }
    }
}

/// Render the composite *template* — solid black boxes in place of the photos —
/// for the given shot `count` (1, 2, or 4) and save it to
/// `./composite-template.jpg`. Lets you iterate on the layout (borders, banner,
/// caption) without a camera. Returns the saved path.
pub fn render_template(count: usize, comp: &Composite, banner: &Banner) -> Result<PathBuf, String> {
    // A 3:2 black box stands in for each DSLR frame.
    let black = RgbaImage::from_pixel(1500, 1000, Rgba([0, 0, 0, 255]));
    let shots: Vec<RgbaImage> = vec![black; count.max(1)];
    let grid = build(&shots, comp, banner);
    let path = PathBuf::from("composite-template.jpg");
    encode_jpg(&path, &grid)?;
    Ok(path)
}

/// Composite the configured banner graphic onto the bottom-left corner of the
/// canvas, flush to the edge so it sits over the outer white border, scaled to
/// fit `banner_box`. No-op when `banner.image` is unset (the default — no
/// banner); on a load failure it logs and leaves the image untouched.
fn overlay_banner(canvas: &mut RgbaImage, banner: &Banner, banner_box: u32) {
    let Some(path) = &banner.image else {
        return;
    };
    let box_side = banner_box.max(1);
    let img = match image::open(path) {
        Ok(img) => img
            .resize(box_side, box_side, imageops::FilterType::Triangle)
            .into_rgba8(),
        Err(e) => {
            eprintln!("skip banner overlay: read {}: {e}", path.display());
            return;
        }
    };
    let y = canvas.height().saturating_sub(img.height());
    imageops::overlay(canvas, &img, 0, i64::from(y));
}

/// Load the caption font: the override path, or the embedded default.
fn load_banner_font(path: Option<&Path>) -> Result<FontVec, String> {
    match path {
        Some(p) => {
            let bytes = std::fs::read(p).map_err(|e| format!("read {}: {e}", p.display()))?;
            FontVec::try_from_vec(bytes).map_err(|e| format!("parse {}: {e}", p.display()))
        }
        None => FontVec::try_from_vec(DEFAULT_FONT_TTF.to_vec())
            .map_err(|e| format!("parse bundled font: {e}")),
    }
}

/// Draw the top caption, centred in the top outer-border band. No-op when
/// `banner.text` is unset/blank.
fn overlay_banner_text(canvas: &mut RgbaImage, banner: &Banner, outer_border: u32) {
    let Some(text) = banner.text.as_deref().filter(|t| !t.trim().is_empty()) else {
        return;
    };
    let band_center_y = outer_border as f32 / 2.0;
    draw_caption(
        canvas,
        text,
        banner.font_size,
        banner.font.as_deref(),
        band_center_y,
        "banner text",
    );
}

/// Draw the bottom caption, centred in the bottom outer-border band. Size and
/// font fall back to the top caption's when their `bottom_*` overrides are
/// unset. No-op when `banner.bottom_text` is unset/blank.
fn overlay_bottom_text(canvas: &mut RgbaImage, banner: &Banner, outer_border: u32) {
    let Some(text) = banner.bottom_text.as_deref().filter(|t| !t.trim().is_empty()) else {
        return;
    };
    let band_center_y = canvas.height() as f32 - outer_border as f32 / 2.0;
    draw_caption(
        canvas,
        text,
        banner.bottom_font_size(),
        banner.bottom_font(),
        band_center_y,
        "bottom banner text",
    );
}

/// Draw `text` in black, horizontally centred on the canvas and vertically
/// centred on `band_center_y`. On any failure (missing/invalid font) it logs
/// under `what` and leaves the image untouched.
fn draw_caption(
    canvas: &mut RgbaImage,
    text: &str,
    font_size: f32,
    font_path: Option<&Path>,
    band_center_y: f32,
    what: &str,
) {
    let font_size = if font_size > 0.0 { font_size } else { 80.0 };
    let font = match load_banner_font(font_path) {
        Ok(font) => font,
        Err(e) => {
            eprintln!("skip {what}: {e}");
            return;
        }
    };

    let scale = PxScale::from(font_size);
    let scaled = font.as_scaled(scale);

    // Lay the glyphs out along a provisional baseline (caret advances with
    // kerning), keeping the rasterisable ones to position in a second pass.
    let mut outlines = Vec::new();
    let mut caret = 0.0f32;
    let mut prev = None;
    for c in text.chars() {
        let id = font.glyph_id(c);
        if let Some(p) = prev {
            caret += scaled.kern(p, id);
        }
        let glyph = id.with_scale_and_position(scale, point(caret, 0.0));
        caret += scaled.h_advance(id);
        prev = Some(id);
        if let Some(outline) = font.outline_glyph(glyph) {
            outlines.push(outline);
        }
    }

    // Centre on the actual ink bounds rather than font metrics — decorative
    // faces (e.g. Tangerine) carry huge ascent/descent that would otherwise
    // throw the text off the canvas.
    let Some(ink) = ink_bounds(&outlines) else {
        return; // nothing visible (e.g. all whitespace)
    };
    let canvas_w = canvas.width() as f32;
    let offset_x = (canvas_w - (ink.max.x - ink.min.x)) / 2.0 - ink.min.x;
    let offset_y = band_center_y - (ink.max.y - ink.min.y) / 2.0 - ink.min.y;

    let (cw, ch) = (canvas.width(), canvas.height());
    for outline in &outlines {
        let bounds = outline.px_bounds();
        outline.draw(|gx, gy, coverage| {
            let px = bounds.min.x + offset_x + gx as f32;
            let py = bounds.min.y + offset_y + gy as f32;
            if px < 0.0 || py < 0.0 {
                return;
            }
            let (px, py) = (px as u32, py as u32);
            if px < cw && py < ch {
                blend_black(canvas.get_pixel_mut(px, py), coverage);
            }
        });
    }
}

/// Union of the pixel bounding boxes of every glyph, i.e. the text's ink
/// extent. `None` when there are no drawable glyphs.
fn ink_bounds(outlines: &[ab_glyph::OutlinedGlyph]) -> Option<ab_glyph::Rect> {
    outlines
        .iter()
        .map(ab_glyph::OutlinedGlyph::px_bounds)
        .reduce(|a, b| ab_glyph::Rect {
            min: point(a.min.x.min(b.min.x), a.min.y.min(b.min.y)),
            max: point(a.max.x.max(b.max.x), a.max.y.max(b.max.y)),
        })
}

/// Alpha-blend a black pixel over `px` at the given glyph coverage (0..=1).
fn blend_black(px: &mut Rgba<u8>, coverage: f32) {
    let inv = 1.0 - coverage.clamp(0.0, 1.0);
    px[0] = (px[0] as f32 * inv) as u8;
    px[1] = (px[1] as f32 * inv) as u8;
    px[2] = (px[2] as f32 * inv) as u8;
}

/// Create a fresh timestamped session directory,
/// `<captures_dir>/photobooth-<ts>/`, where this session's individual shots and
/// composite are saved.
pub fn new_session_dir(captures_dir: &Path) -> Result<PathBuf, String> {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let dir = captures_dir.join(format!("photobooth-{ts}"));
    std::fs::create_dir_all(&dir).map_err(|e| format!("create session dir: {e}"))?;
    Ok(dir)
}

/// Save an original camera capture (raw file bytes) as `shot-<n>.<ext>` in `dir`.
pub fn save_shot(dir: &Path, index: usize, bytes: &[u8], ext: &str) -> Result<PathBuf, String> {
    let path = dir.join(format!("shot-{index}.{ext}"));
    std::fs::write(&path, bytes).map_err(|e| format!("write {}: {e}", path.display()))?;
    Ok(path)
}

/// Save the finished grid as `composite.jpg` in `dir`.
///
/// JPEG (not PNG) so the macOS iMessage sender can attach it directly with no
/// conversion step. JPEG has no alpha channel, so it's dropped before encoding.
pub fn save_composite(dir: &Path, image: &RgbaImage) -> Result<PathBuf, String> {
    let path = dir.join("composite.jpg");
    encode_jpg(&path, image)?;
    Ok(path)
}

/// Save the encoded boomerang GIF for take `index` (1-based) in `dir`.
///
/// The first take is plain `boomerang.gif`; a repeat run's later takes are
/// `boomerang-2.gif`, `boomerang-3.gif`, … in the *same* session directory, so
/// the whole run is behind one QR code (see `boomerang_index` in `server.rs`).
pub fn save_boomerang(dir: &Path, index: usize, bytes: &[u8]) -> Result<PathBuf, String> {
    let name = if index <= 1 {
        "boomerang.gif".to_string()
    } else {
        format!("boomerang-{index}.gif")
    };
    let path = dir.join(name);
    std::fs::write(&path, bytes).map_err(|e| format!("write {}: {e}", path.display()))?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::{build, grid_dims};
    use crate::config::{Banner, Composite};
    use image::{Rgba, RgbaImage};

    #[test]
    fn grid_dims_for_supported_counts() {
        assert_eq!(grid_dims(1), (1, 1));
        assert_eq!(grid_dims(2), (1, 2));
        assert_eq!(grid_dims(4), (2, 2));
    }

    #[test]
    fn build_lays_out_each_count() {
        // Canvas dimensions should grow with the column/row count for each
        // supported layout, and building must never panic.
        let panel = RgbaImage::from_pixel(1500, 1000, Rgba([0, 0, 0, 255]));
        let comp = Composite::default();
        let banner = Banner::default();
        let make = |n: usize| build(&vec![panel.clone(); n], &comp, &banner);

        let one = make(1);
        let two = make(2);
        let four = make(4);

        // 2 photos are vertically stacked: same width as 1, taller.
        assert_eq!(two.width(), one.width());
        assert!(two.height() > one.height());
        // 4 photos add a second column: wider than 2, same height.
        assert!(four.width() > two.width());
        assert_eq!(four.height(), two.height());
    }

    #[test]
    fn captions_ink_their_own_border_bands() {
        let panel = RgbaImage::from_pixel(1500, 1000, Rgba([0, 0, 0, 255]));
        let comp = Composite::default();
        // Ink in a band means "some pixel is darker than the background".
        let inked = |img: &RgbaImage, band: std::ops::Range<u32>| {
            band.flat_map(|y| (0..img.width()).map(move |x| (x, y)))
                .any(|(x, y)| img.get_pixel(x, y)[0] < comp.background[0])
        };
        let top_band = 0..comp.outer_border;
        let render = |banner: &Banner| build(std::slice::from_ref(&panel), &comp, banner);

        let plain = render(&Banner::default());
        let bottom_band = plain.height() - comp.outer_border..plain.height();
        assert!(!inked(&plain, top_band.clone()));
        assert!(!inked(&plain, bottom_band.clone()));

        let bottom_only = render(&Banner {
            bottom_text: Some("August 5, 2026".into()),
            ..Banner::default()
        });
        assert!(inked(&bottom_only, bottom_band.clone()));
        assert!(!inked(&bottom_only, top_band.clone()));

        let both = render(&Banner {
            text: Some("Joey's Wedding".into()),
            bottom_text: Some("August 5, 2026".into()),
            ..Banner::default()
        });
        assert!(inked(&both, top_band));
        assert!(inked(&both, bottom_band));
    }
}

/// Encode `image` to `path` as JPEG (alpha dropped, quality 88).
fn encode_jpg(path: &Path, image: &RgbaImage) -> Result<(), String> {
    let rgb = image::DynamicImage::ImageRgba8(image.clone()).into_rgb8();
    let mut file =
        std::fs::File::create(path).map_err(|e| format!("create {}: {e}", path.display()))?;
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut file, 88)
        .encode_image(&rgb)
        .map_err(|e| format!("encode jpg: {e}"))
}
