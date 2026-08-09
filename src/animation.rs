//! Animated-GIF "boomerang" encoding for GIF mode.
//!
//! GIF mode captures a short run of live-preview frames (fast, low-res — the
//! preview stream already runs at ~15-25 fps, whereas a full tethered capture
//! takes ~1 s) and loops them as a **boomerang**: the frames are played forward
//! and then back, so the clip loops seamlessly without the last frame needing
//! to match the first. This module owns just the encoding — buffering the
//! frames lives on the camera thread (see `run_boomerang`), and the finished
//! screen replays the same order on-screen using [`FRAME_DELAY_MS`].

use image::codecs::gif::{GifEncoder, Repeat};
use image::{Delay, Frame, RgbaImage, imageops};

/// GIF encoder speed (1 = best quality/slowest, 30 = fastest/worst). A booth
/// wants the loop ready quickly, so trade a little quality for latency.
const ENCODER_SPEED: i32 = 10;

/// Build a seamless boomerang GIF from `frames` and return the encoded bytes.
///
/// Each frame is shown for `frame_delay_ms`, and frames are downscaled so the
/// longest side is at most `max_side` (frames already smaller are left as-is —
/// the effective ceiling is the camera's liveview resolution). The loop is
/// forward then reversed (excluding the two endpoints, which would otherwise
/// pause on a doubled frame at each turnaround) and repeats forever.
///
/// Blocking (encodes every frame) — run it off the egui thread.
pub fn encode_boomerang(
    frames: &[RgbaImage],
    frame_delay_ms: u32,
    max_side: u32,
) -> Result<Vec<u8>, String> {
    if frames.is_empty() {
        return Err("no frames to encode".into());
    }

    // Downscale each source frame once; the boomerang reuses these by index.
    let scaled: Vec<RgbaImage> = frames.iter().map(|f| downscale(f, max_side)).collect();

    let mut out = Vec::new();
    {
        let mut encoder = GifEncoder::new_with_speed(&mut out, ENCODER_SPEED);
        encoder
            .set_repeat(Repeat::Infinite)
            .map_err(|e| format!("gif repeat: {e}"))?;

        let delay = Delay::from_numer_denom_ms(frame_delay_ms, 1);
        for &i in &boomerang_order(scaled.len()) {
            // `encode_frame` consumes the buffer, so hand it a clone.
            let frame = Frame::from_parts(scaled[i].clone(), 0, 0, delay);
            encoder
                .encode_frame(frame)
                .map_err(|e| format!("gif frame {i}: {e}"))?;
        }
    }
    Ok(out)
}

/// Index order for a boomerang of `n` frames: `0,1,…,n-1,n-2,…,1`. The reverse
/// leg skips both endpoints so neither the first nor last frame is shown twice
/// in a row at the turnaround. Degenerate lengths (0/1/2) just play forward.
/// Shared with the UI so the on-screen replay matches the encoded GIF.
pub fn boomerang_order(n: usize) -> Vec<usize> {
    let mut order: Vec<usize> = (0..n).collect();
    if n > 2 {
        order.extend((1..n - 1).rev());
    }
    order
}

/// Resize so the longest side is `max_side`, preserving aspect ratio. Images
/// already within bounds are returned as-is.
///
/// Shared with the camera worker (display/GIF frames) and the web server
/// (gallery thumbnails) — every image the booth shrinks wants these semantics.
pub fn downscale(img: &RgbaImage, max_side: u32) -> RgbaImage {
    let (w, h) = (img.width(), img.height());
    if w.max(h) <= max_side {
        return img.clone();
    }
    let scale = f64::from(max_side) / f64::from(w.max(h));
    let nw = ((f64::from(w) * scale).round() as u32).max(1);
    let nh = ((f64::from(h) * scale).round() as u32).max(1);
    imageops::resize(img, nw, nh, imageops::FilterType::Triangle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    fn solid(w: u32, h: u32, color: [u8; 4]) -> RgbaImage {
        RgbaImage::from_pixel(w, h, Rgba(color))
    }

    #[test]
    fn boomerang_order_pingpongs_and_skips_endpoints() {
        assert_eq!(boomerang_order(4), vec![0, 1, 2, 3, 2, 1]);
        assert_eq!(boomerang_order(3), vec![0, 1, 2, 1]);
        // Too short to ping-pong: play straight through.
        assert_eq!(boomerang_order(2), vec![0, 1]);
        assert_eq!(boomerang_order(1), vec![0]);
        assert_eq!(boomerang_order(0), Vec::<usize>::new());
    }

    #[test]
    fn encodes_a_valid_animated_gif() {
        let frames = vec![
            solid(64, 48, [200, 30, 30, 255]),
            solid(64, 48, [30, 200, 30, 255]),
            solid(64, 48, [30, 30, 200, 255]),
        ];
        let bytes = encode_boomerang(&frames, 60, 480).unwrap();
        // GIF89a magic header, and non-trivial output.
        assert_eq!(&bytes[..6], b"GIF89a");
        assert!(bytes.len() > 100, "gif looks empty: {} bytes", bytes.len());
    }

    #[test]
    fn downscales_large_frames_but_keeps_small_ones() {
        assert_eq!(downscale(&solid(1600, 900, [0; 4]), 480).dimensions(), (480, 270));
        assert_eq!(downscale(&solid(320, 240, [0; 4]), 480).dimensions(), (320, 240));
    }

    #[test]
    fn empty_input_errors() {
        assert!(encode_boomerang(&[], 60, 480).is_err());
    }
}
