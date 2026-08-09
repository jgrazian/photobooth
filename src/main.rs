//! Photobooth: live DSLR preview, a countdown, a guest-chosen number of shots
//! (1, 2, or 4), and a composite — driven by gphoto2 + egui.

mod animation;
mod app;
mod camera;
mod composite;
mod config;
mod qr;
mod server;

use std::path::PathBuf;

use clap::Parser;

use app::PhotoboothApp;
use camera::CameraSettings;

/// Command-line interface. Everything else is configured via the YAML config
/// file (see `config.rs`).
#[derive(Parser)]
#[command(name = "photobooth", about = "Touchscreen photobooth with QR-code photo distribution")]
struct Cli {
    /// Path to the YAML config file. Defaults to `./photobooth.yaml` if present;
    /// a missing default file is fine (built-in defaults are used), but a file
    /// named here that doesn't exist is reported.
    #[arg(short, long, value_name = "FILE")]
    config: Option<PathBuf>,

    /// Render just the composite layout (black boxes for photos, plus the
    /// banner/caption) for COUNT shots to ./composite-template.jpg and exit — a
    /// quick way to iterate on the layout without a camera. COUNT defaults to 4.
    #[arg(long, value_name = "COUNT", num_args = 0..=1, default_missing_value = "4")]
    template: Option<usize>,
}

fn main() -> eframe::Result {
    let cli = Cli::parse();

    // Load the typed config first, before any thread is spawned.
    let cfg = match config::load(cli.config.as_deref()) {
        Ok(cfg) => cfg,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };
    if let Some(path) = &cfg.source {
        eprintln!("[config] loaded {}", path.display());
    }

    if let Some(count) = cli.template {
        match composite::render_template(count, &cfg.composite, &cfg.banner) {
            Ok(path) => println!("wrote composite template to {}", path.display()),
            Err(e) => eprintln!("template error: {e}"),
        }
        return Ok(());
    }

    // The URL the QR codes point at. Warn loudly when it's the localhost
    // fallback: the booth still runs, but guests' phones can't reach localhost,
    // so every QR would be a dead end at the one moment it matters.
    let (base_url, is_fallback) = cfg.qr_base_url();
    if is_fallback {
        eprintln!(
            "[config] WARNING: public_url is not set — QR codes will point at {base_url}, \
             which guests' phones cannot reach. Set public_url to your Cloudflare tunnel hostname."
        );
    }

    // Start the embedded gallery web server. It serves the QR-code download
    // pages off the captures directory on background threads; expose it to
    // guests with a Cloudflare tunnel pointed at this port (see README).
    server::spawn(cfg.http_port, cfg.captures_dir.clone());

    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1280.0, 820.0])
            .with_min_inner_size([800.0, 600.0])
            .with_fullscreen(cfg.fullscreen)
            .with_title("Photobooth"),
        ..Default::default()
    };

    // Settings the camera worker needs (it runs on its own thread, so it owns a
    // clone rather than borrowing the config).
    let cam = CameraSettings {
        captures_dir: cfg.captures_dir.clone(),
        composite: cfg.composite.clone(),
        boomerang: cfg.boomerang.clone(),
        focus: cfg.focus.clone(),
        banner: cfg.banner.clone(),
        webcam: cfg.webcam,
        debug: cfg.debug,
    };

    eframe::run_native(
        "Photobooth",
        native_options,
        Box::new(move |cc| Ok(Box::new(PhotoboothApp::new(cc, base_url, cam)))),
    )
}
