//! Typed configuration, loaded once from a YAML file and passed explicitly to
//! the modules that need it. There are **no environment variables** — every knob
//! lives in `photobooth.yaml` (or a file named with `--config <FILE>`), parsed
//! into the [`Config`] struct below.
//!
//! Discovery: the file passed via `--config <FILE>`, or `photobooth.yaml` in the
//! current directory. A missing *default* file is fine (built-in defaults are
//! used); a file named explicitly that doesn't exist, or any malformed file, is
//! a hard error so mistakes surface loudly. Unknown keys are rejected to catch
//! typos.
//!
//! Example `photobooth.yaml`:
//!
//! ```yaml
//! public_url: https://booth.example.com   # your Cloudflare tunnel hostname
//! http_port: 8080
//! captures_dir: ./captures                # where sessions are saved + served
//! fullscreen: true
//! debug: false
//! webcam: false
//! composite:
//!   panel_width: 1000
//!   inner_border: 24
//!   outer_border: 100
//!   banner_box: 400
//!   background: [250, 250, 250]           # RGB "paper" colour
//! boomerang:
//!   frames: 16
//!   interval_ms: 0                        # spacing between grabs (0 = fastest)
//!   frame_delay_ms: 60                    # playback speed (~16 fps)
//!   resolution: 480                       # GIF longest side, in pixels
//! focus:
//!   settle_ms: 2000                       # preview-only pause before the 1st AF
//! banner:
//!   image: /path/to/banner.png            # graphic overlaid on the collage
//!   text: "Joey's Wedding"                # caption across the top border
//!   font_size: 80
//!   font: /path/to/font.ttf
//!   bottom_text: "August 5, 2026"         # caption across the bottom border
//!   bottom_font_size: 60                  # defaults to font_size
//!   bottom_font: /path/to/other.ttf       # defaults to font
//! ```

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;

/// The config file we look for when `--config` isn't given.
const CONFIG_FILENAME: &str = "photobooth.yaml";

/// Every setting the booth understands. Missing keys fall back to the field's
/// default (see the [`Default`] impl), so a partial file only overrides what it
/// names. Unknown keys are rejected.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    /// Base URL the QR codes point at — your Cloudflare tunnel hostname (e.g.
    /// `https://booth.example.com`). Unset ⇒ the QR falls back to
    /// `http://localhost:<http_port>` (only useful for local testing).
    pub public_url: Option<String>,
    /// Port the gallery web server listens on (aim the tunnel here).
    pub http_port: u16,
    /// Directory sessions are saved to and served from.
    pub captures_dir: PathBuf,
    /// Start the window in fullscreen (kiosk/event use).
    pub fullscreen: bool,
    /// Dump the camera's full gPhoto2 config tree at startup.
    pub debug: bool,
    /// Skip the DSLR probe and use the Mac webcam directly (macOS dev/testing).
    pub webcam: bool,
    /// Collage layout geometry (panel size, borders, background).
    pub composite: Composite,
    /// Boomerang-GIF capture and playback tuning.
    pub boomerang: BoomerangConfig,
    /// Autofocus timing.
    pub focus: Focus,
    /// Optional banner overlays on the composite.
    pub banner: Banner,
    /// Path this config was loaded from, if any. Not a YAML key — filled in by
    /// [`load`] for the startup log.
    #[serde(skip)]
    pub source: Option<PathBuf>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            public_url: None,
            http_port: 8080,
            captures_dir: PathBuf::from("captures"),
            fullscreen: false,
            debug: false,
            webcam: false,
            composite: Composite::default(),
            boomerang: BoomerangConfig::default(),
            focus: Focus::default(),
            banner: Banner::default(),
            source: None,
        }
    }
}

/// Boomerang-GIF tuning. Capture rate and playback rate are independent: spacing
/// captures out (`interval_ms`) records over a longer real-world window (more
/// motion per frame), while `frame_delay_ms` sets how fast the loop plays back.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct BoomerangConfig {
    /// Number of frames recorded before ping-ponging them.
    pub frames: usize,
    /// Delay between frame grabs, in ms (on top of the camera's own grab time).
    /// `0` records as fast as the preview streams.
    pub interval_ms: u64,
    /// How long each frame is shown, in ms — the GIF's and on-screen loop's
    /// playback speed (60 ≈ 16 fps).
    pub frame_delay_ms: u32,
    /// Longest side of the GIF, in pixels. Capped by the camera's liveview
    /// resolution (frames are only ever downscaled, never enlarged).
    pub resolution: u32,
}

impl Default for BoomerangConfig {
    fn default() -> Self {
        Self {
            frames: 16,
            interval_ms: 100,
            frame_delay_ms: 120,
            resolution: 720,
        }
    }
}

/// Autofocus timing.
///
/// Guests lean in to tap the button and then step *back* to pose, so focusing
/// the instant a session starts locks the lens onto the wrong distance — and
/// because the drive is blocking, the preview also freezes on a close-up face
/// just as people are trying to frame themselves. A short preview-only pause
/// first lets them get into position before AF fires.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Focus {
    /// How long the session waits, streaming live preview and drawing nothing
    /// over it, before the first autofocus run. `0` focuses immediately.
    pub settle_ms: u64,
}

impl Default for Focus {
    fn default() -> Self {
        Self { settle_ms: 2000 }
    }
}

impl Focus {
    /// [`Focus::settle_ms`] as a [`Duration`].
    pub fn settle(&self) -> Duration {
        Duration::from_millis(self.settle_ms)
    }
}

/// Collage layout geometry. All lengths are in pixels of the final image.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Composite {
    /// Width each captured shot is scaled to inside the grid.
    pub panel_width: u32,
    /// White border between adjacent panels (the interior gap).
    pub inner_border: u32,
    /// White border around the edge of the canvas. The caption sits in the top
    /// band, so a larger value gives the caption more room.
    pub outer_border: u32,
    /// Bounding box the banner graphic is scaled to fit (preserving aspect).
    pub banner_box: u32,
    /// Canvas background colour (the "paper" behind the photos), as `[r, g, b]`.
    pub background: [u8; 3],
}

impl Default for Composite {
    fn default() -> Self {
        Self {
            panel_width: 1000,
            inner_border: 24,
            outer_border: 100,
            banner_box: 400,
            background: [250, 250, 250],
        }
    }
}

/// Optional composite embellishments. Every part is off by default.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Banner {
    /// Path to a graphic overlaid on the bottom-left of the collage. `None` ⇒ no
    /// banner graphic.
    pub image: Option<PathBuf>,
    /// Caption rendered across the top border. `None`/blank ⇒ no caption.
    pub text: Option<String>,
    /// Top caption pixel size.
    pub font_size: f32,
    /// Override top caption font (`.ttf`/`.otf`). `None` uses the bundled font.
    pub font: Option<PathBuf>,
    /// Caption rendered across the bottom border. `None`/blank ⇒ no bottom
    /// caption. Independent of the top caption — either, both, or neither.
    pub bottom_text: Option<String>,
    /// Bottom caption pixel size. `None` reuses [`Banner::font_size`].
    pub bottom_font_size: Option<f32>,
    /// Override bottom caption font. `None` reuses [`Banner::font`] (which
    /// itself falls back to the bundled font).
    pub bottom_font: Option<PathBuf>,
}

impl Default for Banner {
    fn default() -> Self {
        Self {
            image: None,
            text: None,
            font_size: 80.0,
            font: None,
            bottom_text: None,
            bottom_font_size: None,
            bottom_font: None,
        }
    }
}

impl Banner {
    /// Pixel size for the bottom caption: its own override, else the top
    /// caption's size.
    pub fn bottom_font_size(&self) -> f32 {
        self.bottom_font_size.unwrap_or(self.font_size)
    }

    /// Font path for the bottom caption: its own override, else the top
    /// caption's font (`None` ⇒ the bundled font).
    pub fn bottom_font(&self) -> Option<&Path> {
        self.bottom_font.as_deref().or(self.font.as_deref())
    }
}

impl Config {
    /// The base URL the QR codes are built from: `public_url` (trailing slash
    /// trimmed), or `http://localhost:<http_port>` when unset. The boolean is
    /// `true` when the fallback was used, so the caller can warn.
    pub fn qr_base_url(&self) -> (String, bool) {
        match &self.public_url {
            Some(u) if !u.trim().is_empty() => (u.trim().trim_end_matches('/').to_string(), false),
            _ => (format!("http://localhost:{}", self.http_port), true),
        }
    }
}

/// Load the config file, or return built-in defaults when no default file
/// exists. `config_path` is the `--config <FILE>` override, if any; otherwise we
/// look for `photobooth.yaml` in the current directory.
///
/// Errors (an explicitly-named file that's missing/unreadable, or an invalid
/// file) are returned as a message for `main` to print before exiting.
pub fn load(config_path: Option<&Path>) -> Result<Config, String> {
    let (path, explicit) = match config_path {
        Some(p) => (p.to_path_buf(), true),
        None => (PathBuf::from(CONFIG_FILENAME), false),
    };

    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // A file the user named explicitly should exist; a default-location
            // miss just means "use defaults" (there's nothing else to read).
            if explicit {
                return Err(format!("[config] no config file at {}", path.display()));
            }
            return Ok(Config::default());
        }
        Err(e) => return Err(format!("[config] could not read {}: {e}", path.display())),
    };

    let mut cfg: Config = yaml_serde::from_str(&text)
        .map_err(|e| format!("[config] {} is not valid: {e}", path.display()))?;
    cfg.source = Some(path);
    Ok(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_yaml_yields_defaults() {
        let cfg: Config = yaml_serde::from_str("{}").unwrap();
        assert_eq!(cfg.http_port, 8080);
        assert_eq!(cfg.captures_dir, PathBuf::from("captures"));
        assert!(!cfg.fullscreen);
        assert!(cfg.public_url.is_none());
        assert_eq!(cfg.banner.font_size, 80.0);
        assert_eq!(cfg.focus.settle(), Duration::from_millis(2000));
    }

    #[test]
    fn partial_yaml_overrides_only_named_keys() {
        let cfg: Config = yaml_serde::from_str("http_port: 9000\nbanner:\n  text: Hi\n").unwrap();
        assert_eq!(cfg.http_port, 9000);
        assert_eq!(cfg.banner.text.as_deref(), Some("Hi"));
        // Untouched keys keep their defaults.
        assert_eq!(cfg.captures_dir, PathBuf::from("captures"));
        assert_eq!(cfg.banner.font_size, 80.0);
    }

    #[test]
    fn bottom_caption_falls_back_to_top_caption_style() {
        let cfg: Config = yaml_serde::from_str(
            "banner:\n  font_size: 50\n  font: /tmp/top.ttf\n  bottom_text: Hello\n",
        )
        .unwrap();
        assert_eq!(cfg.banner.bottom_font_size(), 50.0);
        assert_eq!(cfg.banner.bottom_font(), Some(Path::new("/tmp/top.ttf")));
    }

    #[test]
    fn bottom_caption_overrides_win() {
        let cfg: Config = yaml_serde::from_str(
            "banner:\n  font_size: 50\n  font: /tmp/top.ttf\n  bottom_font_size: 30\n  bottom_font: /tmp/bottom.ttf\n",
        )
        .unwrap();
        assert_eq!(cfg.banner.bottom_font_size(), 30.0);
        assert_eq!(cfg.banner.bottom_font(), Some(Path::new("/tmp/bottom.ttf")));
    }

    #[test]
    fn qr_base_url_trims_and_falls_back() {
        let mut cfg = Config::default();
        cfg.public_url = Some("https://booth.example.com/".into());
        assert_eq!(
            cfg.qr_base_url(),
            ("https://booth.example.com".to_string(), false)
        );

        cfg.public_url = None;
        cfg.http_port = 8080;
        assert_eq!(
            cfg.qr_base_url(),
            ("http://localhost:8080".to_string(), true)
        );
    }
}
