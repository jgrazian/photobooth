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
//! Discovery: `photobooth.yaml` in the current directory, or in the directory
//! passed via `--config-dir <DIR>`. A missing file is not an error (env-only
//! launches keep working); a malformed file is, so typos surface loudly.
//!
//! Example `photobooth.yaml`:
//!
//! ```yaml
//! send_mode: sms          # or "email"
//! fullscreen: true
//! debug: false
//! outbox: /srv/photobooth/outbox
//! banner:
//!   text: "Joey's Wedding"
//!   font_size: 48
//!   font: /path/to/font.ttf
//! email:
//!   smtp_host: smtp.gmail.com
//!   smtp_user: you@gmail.com
//!   smtp_pass: app_password
//!   from_addr: "Photobooth <you@gmail.com>"
//!   smtp_port: 587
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
    /// `PHOTOBOOTH_SEND_MODE` — `sms` (default) or `email`.
    send_mode: Option<String>,
    /// `PHOTOBOOTH_FULLSCREEN` — start in fullscreen.
    fullscreen: Option<bool>,
    /// `PHOTOBOOTH_DEBUG` — dump the camera config tree at startup.
    debug: Option<bool>,
    /// `PHOTOBOOTH_OUTBOX` — outbox folder for SMS/iMessage mode.
    outbox: Option<String>,
    banner: Option<BannerConfig>,
    email: Option<EmailConfig>,
}

/// Composite caption — maps to the `PHOTOBOOTH_BANNER_*` vars.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BannerConfig {
    /// `PHOTOBOOTH_BANNER_TEXT`.
    text: Option<String>,
    /// `PHOTOBOOTH_BANNER_FONT_SIZE`.
    font_size: Option<f32>,
    /// `PHOTOBOOTH_BANNER_FONT`.
    font: Option<String>,
}

/// SMTP settings — map to the email vars (`SMTP_*` / `FROM_ADDR`).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmailConfig {
    smtp_host: Option<String>,
    smtp_user: Option<String>,
    smtp_pass: Option<String>,
    from_addr: Option<String>,
    smtp_port: Option<u16>,
}

/// Load the config file (if any) and seed the environment from it.
///
/// `config_dir` is the `--config-dir` override, if the user passed one;
/// otherwise we look in the current directory. Call this **first thing in
/// `main`**, before any threads are spawned — it mutates the process
/// environment, which is only sound while single-threaded.
///
/// Returns the path that was loaded, or `None` when no file was found.
pub fn load(config_dir: Option<&Path>) -> Option<PathBuf> {
    let path = config_dir
        .map(|d| d.join(CONFIG_FILENAME))
        .unwrap_or_else(|| PathBuf::from(CONFIG_FILENAME));

    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // If the user explicitly named a directory, a missing file there is
            // worth flagging; the default-location miss is silent (env-only).
            if config_dir.is_some() {
                eprintln!("[config] no {} in {}", CONFIG_FILENAME, path.display());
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
    set("PHOTOBOOTH_SEND_MODE", cfg.send_mode.as_deref());
    // Presence-based flags: set to "1" when true, leave unset when false/absent
    // (that's how `main.rs` / `camera.rs` interpret them).
    set("PHOTOBOOTH_FULLSCREEN", flag(cfg.fullscreen));
    set("PHOTOBOOTH_DEBUG", flag(cfg.debug));
    set("PHOTOBOOTH_OUTBOX", cfg.outbox.as_deref());

    if let Some(b) = &cfg.banner {
        set("PHOTOBOOTH_BANNER_TEXT", b.text.as_deref());
        set(
            "PHOTOBOOTH_BANNER_FONT_SIZE",
            b.font_size.map(|s| s.to_string()).as_deref(),
        );
        set("PHOTOBOOTH_BANNER_FONT", b.font.as_deref());
    }

    if let Some(m) = &cfg.email {
        set("SMTP_HOST", m.smtp_host.as_deref());
        set("SMTP_USER", m.smtp_user.as_deref());
        set("SMTP_PASS", m.smtp_pass.as_deref());
        set("FROM_ADDR", m.from_addr.as_deref());
        set(
            "SMTP_PORT",
            m.smtp_port.map(|p| p.to_string()).as_deref(),
        );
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
