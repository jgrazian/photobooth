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

/// Command-line interface. Everything else is configured via the YAML config
/// file or environment variables (see `config.rs`).
#[derive(Parser)]
#[command(name = "photobooth", about = "Touchscreen photobooth with QR-code photo distribution")]
struct Cli {
    /// Path to the YAML config file. Defaults to `./photobooth.yaml` if present;
    /// a missing default file is fine (env-only launches keep working), but a
    /// file named here that doesn't exist is reported.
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

    // Load the optional YAML config file first, before anything reads the
    // environment or spawns a thread. It seeds env vars for keys it names
    // without overriding vars already set on the command line.
    if let Some(path) = config::load(cli.config.as_deref()) {
        eprintln!("[config] loaded {}", path.display());
    }

    if let Some(count) = cli.template {
        match composite::render_template(count) {
            Ok(path) => println!("wrote composite template to {}", path.display()),
            Err(e) => eprintln!("template error: {e}"),
        }
        return Ok(());
    }

    // Start the embedded gallery web server. It serves the QR-code download
    // pages off the `captures/` directory on a background thread; expose it to
    // guests with a Cloudflare tunnel pointed at this port (see README).
    server::spawn(server::http_port());

    // PHOTOBOOTH_FULLSCREEN (any non-empty value) launches straight into
    // fullscreen — handy for kiosk/event use. F11 still toggles it at runtime.
    let start_fullscreen = std::env::var_os("PHOTOBOOTH_FULLSCREEN")
        .is_some_and(|v| !v.is_empty());

    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1280.0, 820.0])
            .with_min_inner_size([800.0, 600.0])
            .with_fullscreen(start_fullscreen)
            .with_title("Photobooth"),
        ..Default::default()
    };

    eframe::run_native(
        "Photobooth",
        native_options,
        Box::new(|cc| Ok(Box::new(PhotoboothApp::new(cc)))),
    )
}
