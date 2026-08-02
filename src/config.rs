//! Optional YAML config file as an alternative to the launch-time environment
//! variables.
//!
//! Every knob the app understands is an environment variable (see the module
//! docs in `email.rs`, `composite.rs`, `outbox.rs`, and `main.rs`). Rather than
//! duplicate all of those read sites, this module loads a YAML file once at
//! startup and, for each value present, **seeds the matching env var — but only
//! if it isn't already set**. The rest of the app then reads the environment as
//! before, and precedence falls out naturally:
//!
//!   real environment variable  >  config file value  >  built-in default
//!
//! Discovery: the file passed via `--config <FILE>`, or `photobooth.yaml` in the
//! current directory. A missing default file is not an error (env-only launches
//! keep working); a file named explicitly that doesn't exist is flagged, and a
//! malformed file is always reported so typos surface loudly.
//!
//! Example `photobooth.yaml`:
//!
//! ```yaml
//! public_url: https://booth.example.com   # your Cloudflare tunnel hostname
//! http_port: 8080
//! captures_dir: /srv/photobooth/captures  # where sessions are saved + served
//! fullscreen: true
//! debug: false
//! banner:
//!   image: /path/to/banner.png            # graphic overlaid on the collage
//!   text: "Joey's Wedding"
//!   font_size: 48
//!   font: /path/to/font.ttf
//! ```

use std::path::{Path, PathBuf};

use serde::Deserialize;

/// The config file we look for inside the discovery directory.
const CONFIG_FILENAME: &str = "photobooth.yaml";

/// Top-level YAML shape. Every field is optional so a partial file only
/// overrides the keys it names. Unknown keys are rejected to catch typos.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    /// `PHOTOBOOTH_PUBLIC_URL` — base URL the QR codes point at (your Cloudflare
    /// tunnel hostname, e.g. `https://booth.example.com`).
    public_url: Option<String>,
    /// `PHOTOBOOTH_HTTP_PORT` — port the gallery web server listens on.
    http_port: Option<u16>,
    /// `PHOTOBOOTH_CAPTURES_DIR` — directory sessions are saved to and served
    /// from (defaults to `./captures`).
    captures_dir: Option<String>,
    /// `PHOTOBOOTH_FULLSCREEN` — start in fullscreen.
    fullscreen: Option<bool>,
    /// `PHOTOBOOTH_DEBUG` — dump the camera config tree at startup.
    debug: Option<bool>,
    banner: Option<BannerConfig>,
}

/// Composite caption — maps to the `PHOTOBOOTH_BANNER_*` vars.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BannerConfig {
    /// `PHOTOBOOTH_BANNER_IMAGE` — path to a graphic overlaid on the bottom-left
    /// of the collage. Omitted ⇒ no banner graphic.
    image: Option<String>,
    /// `PHOTOBOOTH_BANNER_TEXT`.
    text: Option<String>,
    /// `PHOTOBOOTH_BANNER_FONT_SIZE`.
    font_size: Option<f32>,
    /// `PHOTOBOOTH_BANNER_FONT`.
    font: Option<String>,
}

/// Load the config file (if any) and seed the environment from it.
///
/// `config_path` is the `--config <FILE>` override, if the user passed one;
/// otherwise we look for `photobooth.yaml` in the current directory. Call this
/// **first thing in `main`**, before any threads are spawned — it mutates the
/// process environment, which is only sound while single-threaded.
///
/// Returns the path that was loaded, or `None` when no file was found.
pub fn load(config_path: Option<&Path>) -> Option<PathBuf> {
    let (path, explicit) = match config_path {
        Some(p) => (p.to_path_buf(), true),
        None => (PathBuf::from(CONFIG_FILENAME), false),
    };

    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // A file the user named explicitly should exist, so flag the miss;
            // the default-location miss is silent (env-only launches are fine).
            if explicit {
                eprintln!("[config] no config file at {}", path.display());
            }
            return None;
        }
        Err(e) => {
            eprintln!("[config] could not read {}: {e}", path.display());
            return None;
        }
    };

    let cfg: FileConfig = match yaml_serde::from_str(&text) {
        Ok(cfg) => cfg,
        Err(e) => {
            eprintln!("[config] {} is not valid: {e}", path.display());
            return None;
        }
    };

    apply(&cfg);
    Some(path)
}

/// Seed each present config value into its env var, without clobbering vars the
/// user already set on the command line.
fn apply(cfg: &FileConfig) {
    set("PHOTOBOOTH_PUBLIC_URL", cfg.public_url.as_deref());
    set(
        "PHOTOBOOTH_HTTP_PORT",
        cfg.http_port.map(|p| p.to_string()).as_deref(),
    );
    set("PHOTOBOOTH_CAPTURES_DIR", cfg.captures_dir.as_deref());
    // Presence-based flags: set to "1" when true, leave unset when false/absent
    // (that's how `main.rs` / `camera.rs` interpret them).
    set("PHOTOBOOTH_FULLSCREEN", flag(cfg.fullscreen));
    set("PHOTOBOOTH_DEBUG", flag(cfg.debug));

    if let Some(b) = &cfg.banner {
        set("PHOTOBOOTH_BANNER_IMAGE", b.image.as_deref());
        set("PHOTOBOOTH_BANNER_TEXT", b.text.as_deref());
        set(
            "PHOTOBOOTH_BANNER_FONT_SIZE",
            b.font_size.map(|s| s.to_string()).as_deref(),
        );
        set("PHOTOBOOTH_BANNER_FONT", b.font.as_deref());
    }
}

/// `Some("1")` when the flag is `true`, else `None` (so a `false`/absent flag
/// never sets the presence-based env var).
fn flag(value: Option<bool>) -> Option<&'static str> {
    value.filter(|&v| v).map(|_| "1")
}

/// Set `key` to `value` unless it's already present in the environment or the
/// value is `None`. Env vars set on the launch command always win.
fn set(key: &str, value: Option<&str>) {
    let Some(value) = value else { return };
    if std::env::var_os(key).is_some() {
        return;
    }
    // Safe: called from `main` before any threads are spawned.
    unsafe { std::env::set_var(key, value) };
}
