//! Camera worker: owns the gphoto2 context/camera on its own thread and drives
//! the live preview + capture sequence, reporting back to the UI by channel.
//!
//! gphoto2 calls are blocking, so they must never run on the egui thread. The
//! `gphoto2::Task` returned by each call has a blocking [`Task::wait`], which is
//! all we need here — no async runtime required.

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use egui::{ColorImage, Context as EguiContext};
use gphoto2::widget::{RadioWidget, ToggleWidget, Widget};
use gphoto2::{Camera, Context};
use image::RgbaImage;

use crate::animation::{self, downscale};
use crate::composite;
use crate::config::{Banner, BoomerangConfig, Composite, Focus};

/// Settings the camera worker owns for the life of the process (it runs on its
/// own thread, so it holds an owned copy rather than borrowing the config).
#[derive(Clone)]
pub struct CameraSettings {
    /// Where finished sessions are saved.
    pub captures_dir: PathBuf,
    /// Collage layout geometry.
    pub composite: Composite,
    /// Boomerang capture/playback tuning.
    pub boomerang: BoomerangConfig,
    /// Autofocus timing.
    pub focus: Focus,
    /// Banner overlays applied to the composite.
    pub banner: Banner,
    /// Force the Mac webcam instead of probing for a DSLR (dev/testing).
    pub webcam: bool,
    /// Dump the gPhoto2 config tree when a DSLR opens.
    pub debug: bool,
}

/// What a session produces: a photo grid, or an animated boomerang GIF.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CaptureMode {
    /// Take `shots` full-resolution photos and composite them into a grid.
    Photos,
    /// Record a short burst of preview frames and loop them as a boomerang GIF.
    Boomerang,
}

/// Per-session capture settings chosen by the guest via the on-screen config
/// button: the mode, how many shots to take, and how long the countdown runs.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct SessionConfig {
    /// Photos grid vs. boomerang GIF.
    pub mode: CaptureMode,
    /// Number of shots taken per session in [`CaptureMode::Photos`] (1, 2, or 4).
    pub shots: usize,
    /// Seconds the on-screen countdown runs before capture (3, 5, or 7).
    pub countdown_secs: u64,
    /// How many boomerangs to record back-to-back, chosen per-tap via the bar's
    /// repeat buttons (1 = the ordinary single take). Every take lands in the
    /// same session directory, so the whole run is behind one QR code. Ignored
    /// in [`CaptureMode::Photos`], where the shot count already plays this role.
    pub repeat: usize,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            mode: CaptureMode::Photos,
            shots: 4,
            countdown_secs: 5,
            repeat: 1,
        }
    }
}

/// How long the just-captured photo is shown before the next countdown.
const REVIEW: Duration = Duration::from_millis(2000);
/// Max texture side for review/composite display images (keeps GPU happy).
const MAX_DISPLAY_SIDE: u32 = 1600;

/// Commands sent from the UI to the camera thread.
pub enum Cmd {
    /// Begin a photobooth session with the given shot count and timer.
    Start(SessionConfig),
    /// Shut the worker down (sent on app exit).
    Quit,
}

/// Events sent from the camera thread back to the UI.
pub enum Event {
    /// Camera connected; carries the model name.
    Connected(String),
    /// A fresh live-view frame.
    Preview(ColorImage),
    /// A full-resolution shot was captured (downscaled for display).
    Captured { index: usize, image: ColorImage },
    /// The finished grid, plus where it was saved.
    Composite {
        image: ColorImage,
        saved: Option<String>,
    },
    /// The finished boomerang: the unique captured frames (the UI loops them in
    /// [`animation::boomerang_order`]), plus where the GIF was saved.
    Boomerang {
        frames: Vec<ColorImage>,
        saved: Option<String>,
    },
    /// A change in the session state machine.
    Status(Status),
    /// Something went wrong; carries a human-readable message.
    Error(String),
}

/// Where we are in the session state machine.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// No session running; live preview is showing.
    Idle,
    /// Settling before take `take` of `takes` (both 0-based/total): live preview
    /// only, deliberately un-decorated, while guests step back and frame up (see
    /// [`crate::config::Focus`]).
    Preparing { take: usize, takes: usize },
    /// Counting down to shot `shot` (0-based); `remaining` runs countdown_secs..=1.
    Countdown { shot: usize, remaining: u32 },
    /// Triggering the shutter for `shot`.
    Capturing { shot: usize },
    /// Showing the photo we just took.
    Review { shot: usize },
    /// Recording the boomerang burst.
    Recording,
    /// Assembling the grid (or encoding the boomerang).
    Compositing,
    /// Session finished; the composite is on screen.
    Done,
}

/// Handle to the running camera worker.
pub struct Worker {
    /// Commands to the worker.
    pub cmd_tx: Sender<Cmd>,
    /// Events from the worker.
    pub evt_rx: Receiver<Event>,
    /// Join handle, used on shutdown to ensure the camera is released.
    pub join: thread::JoinHandle<()>,
}

/// Spawn the camera worker thread and return a handle to talk to it.
pub fn spawn(egui_ctx: EguiContext, settings: CameraSettings) -> Worker {
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let (evt_tx, evt_rx) = mpsc::channel();
    let join = thread::spawn(move || run(egui_ctx, settings, cmd_rx, evt_tx));
    Worker {
        cmd_tx,
        evt_rx,
        join,
    }
}

fn run(ctx: EguiContext, settings: CameraSettings, cmd_rx: Receiver<Cmd>, tx: Sender<Event>) {
    let mut source = match open_source(settings.webcam, settings.debug) {
        Ok(s) => s,
        Err(e) => return fail(&ctx, &tx, e),
    };

    let model = source.model();
    eprintln!("[camera] connected: {model}");
    let _ = tx.send(Event::Connected(model));
    let _ = tx.send(Event::Status(Status::Idle));
    ctx.request_repaint();

    // While `streaming`, we continuously push live-view frames so the user can
    // frame themselves. It's switched off once a session completes, leaving the
    // finished composite on screen (and the camera's mirror down) until "Begin".
    let mut streaming = true;

    loop {
        match cmd_rx.try_recv() {
            Ok(Cmd::Start(cfg)) => {
                run_session(&ctx, source.as_mut(), &tx, cfg, &settings);
                streaming = false;
            }
            Ok(Cmd::Quit) | Err(TryRecvError::Disconnected) => return,
            Err(TryRecvError::Empty) => {}
        }

        if streaming {
            match source.preview() {
                Ok(img) => {
                    let _ = tx.send(Event::Preview(img));
                    ctx.request_repaint();
                }
                Err(e) => {
                    let _ = tx.send(Event::Error(e));
                    ctx.request_repaint();
                    thread::sleep(Duration::from_millis(500));
                }
            }
        } else {
            thread::sleep(Duration::from_millis(40));
        }
    }
}

/// A source of live-preview frames and full-resolution captures. Implemented by
/// the real DSLR (gphoto2) and by the webcam fallback, so the session state
/// machine in [`run_session`] doesn't care which one it's driving.
trait CameraSource {
    /// Human-readable model name, for the `Connected` event / logs.
    fn model(&self) -> String;
    /// Grab one live-view frame as a raw RGBA buffer (used for the boomerang
    /// burst; the display path wraps this in a `ColorImage`).
    fn preview_raw(&mut self) -> Result<RgbaImage, String>;
    /// Grab one live-view frame, decoded for display.
    fn preview(&mut self) -> Result<ColorImage, String> {
        self.preview_raw().map(|img| to_color_image(&img))
    }
    /// Take a full-resolution shot (decoded image + original file bytes).
    fn capture(&mut self) -> Result<Capture, String>;
    /// Best-effort autofocus before a shot. No-op for sources without AF.
    fn autofocus(&mut self) {}
}

/// Open a capture source. Prefers the real DSLR via gphoto2; if none is present
/// (or `force_webcam` is set) it falls back to the Mac webcam so the booth can
/// be exercised for testing without a camera attached.
fn open_source(force_webcam: bool, debug: bool) -> Result<Box<dyn CameraSource>, String> {
    if !force_webcam {
        match GphotoSource::open(debug) {
            Ok(s) => return Ok(Box::new(s)),
            Err(e) => eprintln!("[camera] {e}; falling back to webcam"),
        }
    }

    #[cfg(target_os = "macos")]
    {
        webcam::WebcamSource::open().map(|s| Box::new(s) as Box<dyn CameraSource>)
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err("No DSLR detected and the webcam fallback is only built on macOS".to_string())
    }
}

/// The real camera: a gphoto2 context + autodetected body.
struct GphotoSource {
    context: Context,
    camera: Camera,
}

impl GphotoSource {
    fn open(debug: bool) -> Result<Self, String> {
        let context =
            Context::new().map_err(|e| format!("Failed to initialise gphoto2: {e}"))?;
        let camera = context
            .autodetect_camera()
            .wait()
            .map_err(|e| format!("No DSLR detected ({e})"))?;

        // Trade resolution for speed: a photobooth grid only needs ~1000px
        // panels, so a small Basic JPEG transfers far faster than a full-res
        // frame. Capturing to internal RAM also skips the (slow) SD-card write.
        // All best-effort — unsupported keys are simply ignored.
        configure_for_speed(&camera);
        log_config_tree(&camera, debug);

        Ok(Self { context, camera })
    }
}

impl CameraSource for GphotoSource {
    fn model(&self) -> String {
        self.camera.abilities().model().to_string()
    }
    fn preview_raw(&mut self) -> Result<RgbaImage, String> {
        grab_preview(&self.camera, &self.context)
    }
    fn capture(&mut self) -> Result<Capture, String> {
        capture_full(&self.camera, &self.context)
    }
    fn autofocus(&mut self) {
        autofocus(&self.camera);
    }
}

/// macOS webcam fallback via AVFoundation (nokhwa). Testing only: no autofocus
/// tuning, no speed config — it just streams frames and grabs one on capture.
#[cfg(target_os = "macos")]
mod webcam {
    use std::io::Cursor;
    use std::thread;
    use std::time::{Duration, Instant};

    use image::{DynamicImage, ImageFormat};
    use nokhwa::pixel_format::RgbFormat;
    use nokhwa::utils::{CameraIndex, RequestedFormat, RequestedFormatType};
    use nokhwa::Camera;

    use super::{Capture, CameraSource};

    pub(super) struct WebcamSource {
        camera: Camera,
        name: String,
    }

    impl WebcamSource {
        pub(super) fn open() -> Result<Self, String> {
            request_permission();

            let index = CameraIndex::Index(0);
            let format =
                RequestedFormat::new::<RgbFormat>(RequestedFormatType::AbsoluteHighestFrameRate);
            let mut camera =
                Camera::new(index, format).map_err(|e| format!("Opening webcam failed: {e}"))?;
            camera
                .open_stream()
                .map_err(|e| format!("Starting webcam stream failed: {e}"))?;

            let name = camera.info().human_name();
            eprintln!("[webcam] streaming from {name}");
            Ok(Self { camera, name })
        }

        /// Grab and decode one frame to RGBA.
        fn grab(&mut self) -> Result<image::RgbaImage, String> {
            let frame = self
                .camera
                .frame()
                .map_err(|e| format!("Webcam frame failed: {e}"))?;
            let rgb = frame
                .decode_image::<RgbFormat>()
                .map_err(|e| format!("Decoding webcam frame failed: {e}"))?;
            Ok(DynamicImage::ImageRgb8(rgb).to_rgba8())
        }
    }

    impl CameraSource for WebcamSource {
        fn model(&self) -> String {
            format!("Webcam — {}", self.name)
        }

        fn preview_raw(&mut self) -> Result<image::RgbaImage, String> {
            self.grab()
        }

        fn capture(&mut self) -> Result<Capture, String> {
            let image = self.grab()?;
            // Encode to JPEG so the shot saves like a real camera file (JPEG has
            // no alpha, so drop it first).
            let mut bytes = Vec::new();
            DynamicImage::ImageRgb8(DynamicImage::ImageRgba8(image.clone()).to_rgb8())
                .write_to(&mut Cursor::new(&mut bytes), ImageFormat::Jpeg)
                .map_err(|e| format!("Encoding webcam JPEG failed: {e}"))?;
            Ok(Capture {
                image,
                bytes: bytes.into_boxed_slice(),
                ext: "jpg".to_string(),
            })
        }
    }

    /// On macOS the first camera access must clear the AVFoundation privacy
    /// prompt. `nokhwa_initialize` kicks it off; we then wait (bounded) for the
    /// user to accept before opening the device. Elsewhere it's a no-op.
    fn request_permission() {
        nokhwa::nokhwa_initialize(|granted| {
            eprintln!("[webcam] camera permission granted: {granted}");
        });
        let start = Instant::now();
        while !nokhwa::nokhwa_check() && start.elapsed() < Duration::from_secs(30) {
            thread::sleep(Duration::from_millis(200));
        }
    }
}

/// Run one session, dispatching on the chosen capture mode.
fn run_session(
    ctx: &EguiContext,
    source: &mut dyn CameraSource,
    tx: &Sender<Event>,
    cfg: SessionConfig,
    settings: &CameraSettings,
) {
    match cfg.mode {
        CaptureMode::Photos => run_photos(ctx, source, tx, cfg, settings),
        CaptureMode::Boomerang => run_boomerang(ctx, source, tx, cfg, settings),
    }
}

/// Run a photo session (`cfg.shots` shots): countdown, capture, review, then
/// composite.
fn run_photos(
    ctx: &EguiContext,
    source: &mut dyn CameraSource,
    tx: &Sender<Event>,
    cfg: SessionConfig,
    settings: &CameraSettings,
) {
    let mut shots: Vec<RgbaImage> = Vec::with_capacity(cfg.shots);

    // Per-session folder for the individual shots and the composite. Best-effort:
    // if it can't be created we still run the booth, just without saving.
    let session_dir = match composite::new_session_dir(&settings.captures_dir) {
        Ok(dir) => Some(dir),
        Err(e) => {
            eprintln!("[save] {e}");
            None
        }
    };

    // Wake live view and let the guests settle into frame, then prime autofocus
    // once for the shoot (live view must be active before AF will drive).
    let _ = tx.send(Event::Status(Status::Preparing { take: 0, takes: 1 }));
    ctx.request_repaint();
    settle(ctx, source, tx, settings.focus.settle());
    source.autofocus();

    for shot in 0..cfg.shots {
        // Wake live view (it stops after each capture) so the countdown shows a
        // live feed and autofocus has an image to work with at capture time.
        if let Ok(img) = source.preview() {
            let _ = tx.send(Event::Preview(img));
            ctx.request_repaint();
        }

        // --- Countdown, with live preview running underneath ---
        run_countdown(ctx, source, tx, shot, cfg.countdown_secs);

        // --- Capture: refocus right before the shutter for a sharp frame ---
        let _ = tx.send(Event::Status(Status::Capturing { shot }));
        ctx.request_repaint();
        source.autofocus();
        match source.capture() {
            Ok(capture) => {
                let _ = tx.send(Event::Captured {
                    index: shot,
                    image: to_color_image(&downscale(&capture.image, MAX_DISPLAY_SIDE)),
                });
                // Save the original camera file (shot-1.jpg, shot-2.jpg, …).
                if let Some(dir) = &session_dir
                    && let Err(e) = composite::save_shot(dir, shot + 1, &capture.bytes, &capture.ext)
                {
                    eprintln!("[save] shot {}: {e}", shot + 1);
                }
                shots.push(capture.image);
                let _ = tx.send(Event::Status(Status::Review { shot }));
                ctx.request_repaint();
                thread::sleep(REVIEW);
            }
            Err(e) => {
                let _ = tx.send(Event::Error(e));
                ctx.request_repaint();
                return; // abort the session
            }
        }
    }

    // --- Composite ---
    let _ = tx.send(Event::Status(Status::Compositing));
    ctx.request_repaint();

    let grid = composite::build(&shots, &settings.composite, &settings.banner);
    let saved = session_dir.as_ref().and_then(|dir| {
        match composite::save_composite(dir, &grid) {
            Ok(path) => Some(path.display().to_string()),
            Err(e) => {
                let _ = tx.send(Event::Error(format!("Couldn't save photo: {e}")));
                None
            }
        }
    });
    let _ = tx.send(Event::Composite {
        image: to_color_image(&downscale(&grid, MAX_DISPLAY_SIDE)),
        saved,
    });
    let _ = tx.send(Event::Status(Status::Done));
    ctx.request_repaint();
}

/// Stream live preview for `dur` and do nothing else, then return.
///
/// This wakes live view (it stops after each capture, and autofocus won't drive
/// without it) and buys guests a moment to step back from the button and frame
/// themselves *before* AF locks on. Always grabs at least one frame, so a
/// `settle_ms` of 0 still wakes the stream.
fn settle(ctx: &EguiContext, source: &mut dyn CameraSource, tx: &Sender<Event>, dur: Duration) {
    let start = Instant::now();
    loop {
        match source.preview() {
            Ok(img) => {
                let _ = tx.send(Event::Preview(img));
                ctx.request_repaint();
            }
            // Don't spin on a camera that's refusing frames; the session's own
            // capture step will surface the real error.
            Err(_) => thread::sleep(Duration::from_millis(50)),
        }
        if start.elapsed() >= dur {
            return;
        }
    }
}

/// Run the on-screen countdown for `countdown_secs`, streaming live preview
/// underneath and emitting a `Countdown` status each second. Shared by both
/// capture modes; `shot` labels which shot the badge shows (0 for boomerang).
fn run_countdown(
    ctx: &EguiContext,
    source: &mut dyn CameraSource,
    tx: &Sender<Event>,
    shot: usize,
    countdown_secs: u64,
) {
    let start = Instant::now();
    let total = Duration::from_secs(countdown_secs);
    let mut last_remaining = u32::MAX;
    loop {
        let elapsed = start.elapsed();
        if elapsed >= total {
            break;
        }
        let remaining = countdown_secs as u32 - elapsed.as_secs() as u32; // e.g. 5, 4, 3, 2, 1
        if remaining != last_remaining {
            last_remaining = remaining;
            let _ = tx.send(Event::Status(Status::Countdown { shot, remaining }));
        }
        if let Ok(img) = source.preview() {
            let _ = tx.send(Event::Preview(img));
        }
        ctx.request_repaint();
    }
}

/// Run a boomerang session: `cfg.repeat` takes back-to-back, each a settle, a
/// countdown and a burst of preview frames encoded into a looping GIF.
///
/// Every take saves into the *same* session directory (`boomerang.gif`,
/// `boomerang-2.gif`, …) so one QR code at the end hands guests the whole run.
/// The finished screen loops the last take.
fn run_boomerang(
    ctx: &EguiContext,
    source: &mut dyn CameraSource,
    tx: &Sender<Event>,
    cfg: SessionConfig,
    settings: &CameraSettings,
) {
    let session_dir = match composite::new_session_dir(&settings.captures_dir) {
        Ok(dir) => Some(dir),
        Err(e) => {
            eprintln!("[save] {e}");
            None
        }
    };

    let takes = cfg.repeat.max(1);
    let mut last: Option<(Vec<RgbaImage>, Option<String>)> = None;

    for take in 0..takes {
        // Live preview only, so guests can back away from the button and frame
        // up (with a "Take N of M" badge once a repeat run is under way), then
        // focus on where they actually ended up.
        let _ = tx.send(Event::Status(Status::Preparing { take, takes }));
        ctx.request_repaint();
        settle(ctx, source, tx, settings.focus.settle());
        source.autofocus();

        run_countdown(ctx, source, tx, 0, cfg.countdown_secs);

        // Refocus at the last moment: the countdown is exactly when people move
        // into their final pose, so the pre-countdown lock is usually stale by
        // the time recording starts. (Photo mode does the same before each
        // shutter release.)
        source.autofocus();

        // --- Record: grab frames (optionally spaced by `interval_ms`),
        //     downscaled once to GIF size so the same buffers drive both the
        //     on-screen loop and the encoder. ---
        let boom = &settings.boomerang;
        let count = boom.frames.max(2); // need ≥2 frames for a loop
        let _ = tx.send(Event::Status(Status::Recording));
        ctx.request_repaint();
        let mut frames: Vec<RgbaImage> = Vec::with_capacity(count);
        while frames.len() < count {
            if boom.interval_ms > 0 && !frames.is_empty() {
                thread::sleep(Duration::from_millis(boom.interval_ms));
            }
            match source.preview_raw() {
                Ok(img) => {
                    let frame = downscale(&img, boom.resolution);
                    let _ = tx.send(Event::Preview(to_color_image(&frame)));
                    ctx.request_repaint();
                    frames.push(frame);
                }
                Err(e) => {
                    let _ = tx.send(Event::Error(e));
                    ctx.request_repaint();
                    return; // abort the run; earlier takes stay saved
                }
            }
        }

        // --- Encode + save the looping GIF. ---
        let _ = tx.send(Event::Status(Status::Compositing));
        ctx.request_repaint();
        let bytes = match animation::encode_boomerang(&frames, boom.frame_delay_ms, boom.resolution)
        {
            Ok(bytes) => bytes,
            Err(e) => {
                let _ = tx.send(Event::Error(format!("Couldn't make boomerang: {e}")));
                ctx.request_repaint();
                return; // abort — nothing to show or download
            }
        };
        let saved = session_dir.as_ref().and_then(|dir| {
            match composite::save_boomerang(dir, take + 1, &bytes) {
                Ok(path) => Some(path.display().to_string()),
                Err(e) => {
                    let _ = tx.send(Event::Error(format!("Couldn't save boomerang: {e}")));
                    None
                }
            }
        });
        last = Some((frames, saved));
    }

    if let Some((frames, saved)) = last {
        let _ = tx.send(Event::Boomerang {
            frames: frames.iter().map(to_color_image).collect(),
            saved,
        });
    }
    let _ = tx.send(Event::Status(Status::Done));
    ctx.request_repaint();
}

/// Best-effort tweaks that make each shot transfer faster. Every step is
/// optional: cameras name these configs differently (or not at all), so a
/// missing key or rejected value is silently skipped.
fn configure_for_speed(camera: &Camera) {
    // Skip the SD-card write by capturing into the camera's memory.
    set_choice_matching(camera, "capturetarget", &["internal ram", "sdram", "ram"]);
    // Smallest JPEG the body offers — plenty for the composite.
    set_smallest_size(camera, "imagesize");
    // Lowest-quality JPEG (smallest file). Avoid RAW, which is huge.
    set_choice_matching(
        camera,
        "imagequality",
        &[
            "jpeg normal",
            "normal",
            "jpeg fine",
            "fine",
            "jpeg basic",
            "basic",
        ],
    );
}

/// Drive one autofocus cycle. On Nikon/PTP bodies the `autofocusdrive` toggle
/// runs contrast-detect AF while live view is active, so the subject is sharp
/// by the time the shutter fires. Best-effort and blocking: while the lens hunts
/// (a few hundred ms) the preview pauses on its last frame. It's fired once to
/// prime AF when the shoot begins, then again right before each shutter release.
fn autofocus(camera: &Camera) -> bool {
    // Diagnostics: if the body/lens is in manual focus, the drive is a no-op.
    log_radio_value(camera, "focusmode");
    log_radio_value(camera, "liveviewaffocus");

    let widget = match camera.config_key::<ToggleWidget>("autofocusdrive").wait() {
        Ok(w) => w,
        Err(e) => {
            eprintln!(
                "[af] no 'autofocusdrive' config on this camera ({e}). \
                 Set `debug: true` in the config to list the real key names."
            );
            return false;
        }
    };
    eprintln!("[af] driving autofocus…");
    let start = Instant::now();
    widget.set_toggled(true);
    match camera.set_config(&widget).wait() {
        Ok(()) => {
            eprintln!(
                "[af] autofocus drive accepted ({} ms)",
                start.elapsed().as_millis()
            );
            true
        }
        Err(e) => {
            eprintln!("[af] autofocus drive rejected by camera: {e}");
            false
        }
    }
}

/// Log the current value of a radio/menu config, if present. Quietly skips keys
/// the camera doesn't expose.
fn log_radio_value(camera: &Camera, key: &str) {
    if let Ok(widget) = camera.config_key::<RadioWidget>(key).wait() {
        eprintln!("[af] {key} = {}", widget.choice());
    }
}

/// Dump every config key the camera exposes, when `debug` (config `debug`) is
/// set. Use it to find the exact key names (autofocus, quality, …) for a body.
fn log_config_tree(camera: &Camera, debug: bool) {
    if !debug {
        return;
    }
    match camera.config().wait() {
        Ok(root) => {
            eprintln!("[config] --- available settings ---");
            log_widget(&Widget::Group(root), 0);
        }
        Err(e) => eprintln!("[config] could not read config: {e}"),
    }
}

/// Recursively print one widget (and its children) with indentation.
fn log_widget(widget: &Widget, depth: usize) {
    let indent = "  ".repeat(depth);
    let name = widget.name();
    let ro = if widget.readonly() {
        " [read-only]"
    } else {
        ""
    };
    match widget {
        Widget::Group(group) => {
            eprintln!("[config] {indent}{name}/");
            for child in group.children_iter() {
                log_widget(&child, depth + 1);
            }
        }
        Widget::Toggle(_) => eprintln!("[config] {indent}{name} (toggle){ro}"),
        Widget::Radio(_) => eprintln!("[config] {indent}{name} (radio){ro}"),
        Widget::Text(_) => eprintln!("[config] {indent}{name} (text){ro}"),
        Widget::Range(_) => eprintln!("[config] {indent}{name} (range){ro}"),
        Widget::Button(_) => eprintln!("[config] {indent}{name} (button){ro}"),
        Widget::Date(_) => eprintln!("[config] {indent}{name} (date){ro}"),
    }
}

/// Set a radio/menu config to the first choice whose (lowercased) label
/// contains one of `wanted`, in priority order. Returns whether it stuck.
fn set_choice_matching(camera: &Camera, key: &str, wanted: &[&str]) -> bool {
    let Ok(widget) = camera.config_key::<RadioWidget>(key).wait() else {
        return false;
    };
    let choices: Vec<String> = widget.choices_iter().collect();
    let pick = wanted.iter().find_map(|w| {
        choices
            .iter()
            .find(|c| c.to_lowercase().contains(w))
            .cloned()
    });
    apply_choice(camera, &widget, key, pick)
}

/// Set an image-size config to the smallest resolution available, parsing
/// `WxH` labels where possible and otherwise falling back to a "small" label.
fn set_smallest_size(camera: &Camera, key: &str) -> bool {
    let Ok(widget) = camera.config_key::<RadioWidget>(key).wait() else {
        return false;
    };
    let choices: Vec<String> = widget.choices_iter().collect();
    let by_area = choices
        .iter()
        .filter(|c| parse_area(c).is_some())
        .min_by_key(|c| parse_area(c).unwrap())
        .cloned();
    let pick = by_area.or_else(|| {
        choices
            .iter()
            .find(|c| c.to_lowercase().contains("small"))
            .cloned()
    });
    apply_choice(camera, &widget, key, pick)
}

/// Push a chosen value to the camera and log the outcome.
fn apply_choice(camera: &Camera, widget: &RadioWidget, key: &str, pick: Option<String>) -> bool {
    let Some(choice) = pick else { return false };
    if widget.set_choice(&choice).is_ok() && camera.set_config(widget).wait().is_ok() {
        eprintln!("[camera] {key} = {choice}");
        true
    } else {
        false
    }
}

/// Parse a `"6000x4000"`-style label into a pixel area.
fn parse_area(label: &str) -> Option<u64> {
    let (w, h) = label.split_once(['x', 'X'])?;
    let w: u64 = w.trim().parse().ok()?;
    let h: u64 = h.trim().parse().ok()?;
    Some(w * h)
}

/// Grab a single live-view frame and decode it to an RGBA buffer.
fn grab_preview(camera: &Camera, context: &Context) -> Result<RgbaImage, String> {
    let file = camera
        .capture_preview()
        .wait()
        .map_err(|e| format!("Live preview failed: {e}"))?;
    let data = file
        .get_data(context)
        .wait()
        .map_err(|e| format!("Reading preview failed: {e}"))?;
    let img = image::load_from_memory(&data)
        .map_err(|e| format!("Decoding preview failed: {e}"))?
        .to_rgba8();
    Ok(img)
}

/// Trigger the shutter, download the resulting file, and decode it.
/// A single full capture: decoded for display/compositing, plus the original
/// camera file bytes (and extension) so the raw shot can be saved verbatim.
struct Capture {
    image: RgbaImage,
    bytes: Box<[u8]>,
    ext: String,
}

fn capture_full(camera: &Camera, context: &Context) -> Result<Capture, String> {
    let path = camera
        .capture_image()
        .wait()
        .map_err(|e| format!("Capture failed: {e}"))?;
    let folder = path.folder().to_string();
    let name = path.name().to_string();
    let file = camera
        .fs()
        .download(&folder, &name)
        .wait()
        .map_err(|e| format!("Downloading photo failed: {e}"))?;
    let data = file
        .get_data(context)
        .wait()
        .map_err(|e| format!("Reading photo failed: {e}"))?;
    let image = image::load_from_memory(&data)
        .map_err(|e| format!("Decoding photo failed: {e}"))?
        .to_rgba8();
    let ext = std::path::Path::new(&name)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_else(|| "jpg".to_string());
    Ok(Capture {
        image,
        bytes: data,
        ext,
    })
}

/// Convert an `image` RGBA buffer into an egui `ColorImage`.
fn to_color_image(img: &RgbaImage) -> ColorImage {
    ColorImage::from_rgba_unmultiplied([img.width() as usize, img.height() as usize], img.as_raw())
}

/// Report a fatal startup error and ask the UI to repaint.
fn fail(ctx: &EguiContext, tx: &Sender<Event>, msg: String) {
    let _ = tx.send(Event::Error(msg));
    ctx.request_repaint();
}
