//! egui front-end: renders the photobooth UI and translates camera-thread
//! events into on-screen state. All blocking camera work lives in `camera.rs`.

use std::path::Path;
use std::sync::mpsc::{Receiver, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use eframe::CreationContext;
use egui::{
    Align2, Color32, Context as EguiContext, FontId, Pos2, Rect, Stroke, TextureHandle,
    TextureOptions, Vec2,
};

use crate::animation;
use crate::camera::{self, CameraSettings, CaptureMode, Cmd, Event, SessionConfig, Status};
use crate::qr;

/// What the UI is currently showing. Mirrors [`camera::Status`] but adds the
/// connection lifecycle states the UI owns.
enum Phase {
    Connecting,
    Ready,
    /// Settling before a take: bare live preview, so guests can step back and
    /// frame up before autofocus fires. See [`crate::config::Focus`].
    Preparing,
    Countdown { shot: usize, remaining: u32 },
    Capturing { shot: usize },
    Review { shot: usize },
    Recording,
    Compositing,
    Finished,
    Error,
}

pub struct PhotoboothApp {
    egui_ctx: EguiContext,
    cmd_tx: Sender<Cmd>,
    evt_rx: Receiver<Event>,
    worker: Option<JoinHandle<()>>,
    /// Settings handed to each camera worker (kept so "Retry" can respawn one).
    cam: CameraSettings,
    /// Base URL the QR codes are built from (`<base>/s/<id>`).
    base_url: String,

    phase: Phase,
    model: Option<String>,
    error: Option<String>,

    /// Guest-chosen capture settings (shot count + countdown), edited via the
    /// round config button and applied at the next [`Self::begin_session`].
    config: SessionConfig,
    /// `true` while the full-screen settings picker is up.
    show_config: bool,
    /// `true` while the full-screen QR page is up (opened from the finished
    /// screen's "Download your photo!" button).
    show_qr: bool,
    /// Which take of a repeat run is in flight, as `(index, total)`. `(0, 1)`
    /// for an ordinary single-take session, where no "Take N of M" badge shows.
    run: (usize, usize),

    /// URL guests scan to download the finished set (`<public_url>/s/<id>`).
    /// `Some` once a composite is saved.
    download_url: Option<String>,
    /// QR-code texture encoding [`Self::download_url`], shown full-screen when
    /// [`Self::show_qr`] is set.
    qr: Option<TextureHandle>,

    live: Option<TextureHandle>,
    last_captured: Option<TextureHandle>,
    composite: Option<TextureHandle>,
    thumbs: Vec<Option<TextureHandle>>,

    /// Boomerang frames (unique, in capture order) shown looping on the finished
    /// screen; empty for a photo session. Cycled via [`animation::boomerang_order`].
    boomerang: Vec<TextureHandle>,
    /// When the boomerang loop started, for picking the current frame by elapsed
    /// time.
    boomerang_start: Option<Instant>,
}

impl PhotoboothApp {
    pub fn new(cc: &CreationContext<'_>, base_url: String, cam: CameraSettings) -> Self {
        let egui_ctx = cc.egui_ctx.clone();
        egui_ctx.set_visuals(egui::Visuals::dark());
        let worker = camera::spawn(egui_ctx.clone(), cam.clone());
        let config = SessionConfig::default();
        Self {
            egui_ctx,
            cmd_tx: worker.cmd_tx,
            evt_rx: worker.evt_rx,
            worker: Some(worker.join),
            cam,
            base_url,
            phase: Phase::Connecting,
            model: None,
            error: None,
            config,
            show_config: false,
            show_qr: false,
            run: (0, 1),
            download_url: None,
            qr: None,
            live: None,
            last_captured: None,
            composite: None,
            thumbs: vec![None; config.shots],
            boomerang: Vec::new(),
            boomerang_start: None,
        }
    }

    /// Tear down the current worker and start a fresh one (used by "Retry").
    /// Joining the old worker first guarantees its camera is released before we
    /// try to claim the device again.
    fn reconnect(&mut self) {
        self.shutdown_worker();
        let worker = camera::spawn(self.egui_ctx.clone(), self.cam.clone());
        self.cmd_tx = worker.cmd_tx;
        self.evt_rx = worker.evt_rx;
        self.worker = Some(worker.join);
        self.phase = Phase::Connecting;
        self.error = None;
        self.live = None;
    }

    /// Ask the worker to quit and wait for it, so the camera (released when the
    /// worker's `Camera` drops) is actually freed before we move on.
    fn shutdown_worker(&mut self) {
        let _ = self.cmd_tx.send(Cmd::Quit);
        if let Some(join) = self.worker.take() {
            let _ = join.join();
        }
    }

    /// Kick off a new session, clearing any previous results. `repeat` is how
    /// many boomerangs to record back-to-back (1 for an ordinary single take);
    /// photo sessions ignore it.
    fn begin_session(&mut self, repeat: usize) {
        self.config.repeat = repeat;
        self.run = (0, repeat);
        self.composite = None;
        self.last_captured = None;
        self.download_url = None;
        self.qr = None;
        self.show_qr = false;
        self.boomerang.clear();
        self.boomerang_start = None;
        // The thumbnail strip only applies to photo sessions.
        self.thumbs = match self.config.mode {
            CaptureMode::Photos => vec![None; self.config.shots],
            CaptureMode::Boomerang => Vec::new(),
        };
        // The worker opens with a settle pause, so show that immediately rather
        // than flashing a countdown the camera hasn't started yet.
        self.phase = Phase::Preparing;
        let _ = self.cmd_tx.send(Cmd::Start(self.config));
    }

    /// Build the guest download URL and QR code for a freshly-saved composite.
    /// The session id is the composite's parent directory name
    /// (`captures/photobooth-<ts>/composite.jpg` → `photobooth-<ts>`).
    fn build_qr(&mut self, saved_path: &str) {
        let Some(id) = Path::new(saved_path)
            .parent()
            .and_then(Path::file_name)
            .and_then(|n| n.to_str())
        else {
            return;
        };
        let url = format!("{}/s/{id}", self.base_url);
        match qr::image(&url) {
            Ok(image) => {
                self.qr = Some(self.egui_ctx.load_texture("qr", image, TextureOptions::NEAREST));
                self.download_url = Some(url);
            }
            Err(e) => eprintln!("[qr] {e}"),
        }
    }

    /// The boomerang frame to show right now, picked from the ping-pong order by
    /// elapsed time. `None` for a photo session (empty frame list).
    fn current_boomerang_frame(&self) -> Option<&TextureHandle> {
        if self.boomerang.is_empty() {
            return None;
        }
        let order = animation::boomerang_order(self.boomerang.len());
        let delay = u128::from(self.cam.boomerang.frame_delay_ms.max(1));
        let elapsed = self.boomerang_start.map_or(0, |s| s.elapsed().as_millis());
        let step = (elapsed / delay) as usize;
        self.boomerang.get(order[step % order.len()])
    }

    /// Drain everything the camera thread has sent us since the last frame.
    fn pump_events(&mut self) {
        while let Ok(ev) = self.evt_rx.try_recv() {
            match ev {
                Event::Connected(model) => {
                    self.model = Some(model);
                    if matches!(self.phase, Phase::Connecting) {
                        self.phase = Phase::Ready;
                    }
                }
                Event::Preview(image) => {
                    upload(&self.egui_ctx, &mut self.live, "live", image);
                }
                Event::Captured { index, image } => {
                    upload(&self.egui_ctx, &mut self.last_captured, "captured", image.clone());
                    if let Some(slot) = self.thumbs.get_mut(index) {
                        *slot = Some(self.egui_ctx.load_texture(
                            format!("thumb-{index}"),
                            image,
                            TextureOptions::LINEAR,
                        ));
                    }
                }
                Event::Composite { image, saved } => {
                    upload(&self.egui_ctx, &mut self.composite, "composite", image);
                    if let Some(path) = &saved {
                        self.build_qr(path);
                    }
                }
                Event::Boomerang { frames, saved } => {
                    self.boomerang = frames
                        .into_iter()
                        .enumerate()
                        .map(|(i, img)| {
                            self.egui_ctx.load_texture(
                                format!("boomerang-{i}"),
                                img,
                                TextureOptions::LINEAR,
                            )
                        })
                        .collect();
                    self.boomerang_start = Some(Instant::now());
                    if let Some(path) = &saved {
                        self.build_qr(path);
                    }
                }
                Event::Status(status) => {
                    if let Status::Preparing { take, takes } = status {
                        self.run = (take, takes);
                    }
                    self.phase = phase_from(status);
                }
                Event::Error(msg) => {
                    self.error = Some(msg);
                    self.phase = Phase::Error;
                }
            }
        }
    }
}

/// Height of the bottom control bar.
const BAR_H: f32 = 132.0;
/// "Take Photo" button colour.
const GREEN: Color32 = Color32::from_rgb(0, 150, 90);

impl eframe::App for PhotoboothApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        // F11 toggles fullscreen.
        if ui.input(|i| i.key_pressed(egui::Key::F11)) {
            let fullscreen = ui.ctx().input(|i| i.viewport().fullscreen.unwrap_or(false));
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::Fullscreen(!fullscreen));
        }

        self.pump_events();

        // Keep spinners/animations alive while we're waiting on the camera, and
        // while a boomerang is looping on the finished screen.
        let animating = matches!(self.phase, Phase::Finished) && !self.boomerang.is_empty();
        if animating
            || matches!(
                self.phase,
                Phase::Connecting | Phase::Recording | Phase::Compositing | Phase::Capturing { .. }
            )
        {
            ui.ctx().request_repaint_after(Duration::from_millis(30));
        }

        let full = ui.max_rect();

        // The settings picker takes over the whole window.
        if self.show_config {
            ui.painter().rect_filled(full, 0.0, Color32::from_rgb(16, 16, 20));
            self.draw_config_screen(ui, full);
            return;
        }

        // So does the QR page — but only while a finished set is on screen, so
        // starting a new session drops straight back to the booth.
        if self.show_qr && matches!(self.phase, Phase::Finished) {
            ui.painter().rect_filled(full, 0.0, Color32::from_rgb(16, 16, 20));
            self.draw_qr_screen(ui, full);
            return;
        }

        // Otherwise: split the window into an image area (top) and control bar (bottom).
        let split_y = (full.max.y - BAR_H).max(full.min.y);
        let image_rect = Rect::from_min_max(full.min, Pos2::new(full.max.x, split_y));
        let bar_rect = Rect::from_min_max(Pos2::new(full.min.x, split_y), full.max);

        // The Ui we're handed has no background; paint our own.
        ui.painter().rect_filled(image_rect, 0.0, Color32::from_rgb(16, 16, 20));
        ui.painter().rect_filled(bar_rect, 0.0, Color32::from_rgb(26, 26, 32));
        ui.painter().hline(
            full.x_range(),
            bar_rect.min.y,
            Stroke::new(1.0, Color32::from_white_alpha(20)),
        );

        self.draw_image_area(ui, image_rect);
        self.draw_controls(ui, bar_rect);

        // Round settings button, overlaid on the top-right of the live preview /
        // finished photo. Only offered while idle, so the active shot count and
        // timer can't change mid-session.
        if matches!(self.phase, Phase::Ready | Phase::Finished) {
            self.draw_config_button(ui, image_rect);
        }
    }

    fn on_exit(&mut self) {
        self.shutdown_worker();
    }
}

impl PhotoboothApp {
    /// Render the live preview / captured photo / composite plus per-phase
    /// overlays into the image area (never the control bar).
    fn draw_image_area(&mut self, ui: &mut egui::Ui, rect: Rect) {
        // Background image for the current phase.
        match &self.phase {
            Phase::Ready
            | Phase::Preparing
            | Phase::Countdown { .. }
            | Phase::Capturing { .. }
            | Phase::Recording => {
                paint_fit(ui, rect, self.live.as_ref());
            }
            Phase::Review { .. } => paint_fit(ui, rect, self.last_captured.as_ref()),
            // A boomerang loops its captured frames; a photo shows the composite.
            Phase::Finished => {
                let frame = self.current_boomerang_frame().or(self.composite.as_ref());
                paint_fit(ui, rect, frame);
            }
            _ => {}
        }

        // Overlays.
        let mut open_qr = false;
        match self.phase {
            Phase::Connecting => center_message(ui, rect, "Connecting to camera…", Color32::WHITE),
            Phase::Error => self.draw_error_message(ui, rect),
            Phase::Ready => {
                if let Some(model) = &self.model {
                    ui.painter().text(
                        rect.center_top() + Vec2::new(0.0, 24.0),
                        Align2::CENTER_TOP,
                        model,
                        FontId::proportional(18.0),
                        Color32::from_gray(170),
                    );
                }
            }
            // Deliberately bare: the whole point of the settle pause is that
            // guests see nothing but themselves and can frame up. The only
            // exception is a repeat run, where they need to know one's coming.
            Phase::Preparing => self.draw_run_badge(ui, rect),
            Phase::Countdown { shot, remaining } => {
                // Boomerang is a single take, so it drops the "Photo N of M"
                // badge — a repeat run's "Take N of M" takes that slot instead.
                let total = match self.config.mode {
                    CaptureMode::Photos => self.config.shots,
                    CaptureMode::Boomerang => 1,
                };
                draw_countdown(ui, rect, shot, remaining, total);
                self.draw_run_badge(ui, rect);
            }
            Phase::Capturing { shot } => {
                progress_badge(ui, rect, shot, self.config.shots);
                center_message(ui, rect, "Smile!", Color32::WHITE);
            }
            Phase::Review { shot } => {
                progress_badge(ui, rect, shot, self.config.shots);
                corner_check(ui, rect);
            }
            Phase::Recording => {
                center_message(ui, rect, "Strike a pose!", Color32::WHITE);
                self.draw_run_badge(ui, rect);
            }
            Phase::Compositing => center_message(ui, rect, "Creating your photo…", Color32::WHITE),
            Phase::Finished => open_qr = self.draw_download_button(ui, rect),
        }
        if open_qr {
            self.show_qr = true;
        }

        // Thumbnail strip of shots taken so far (during an active session).
        if matches!(
            self.phase,
            Phase::Countdown { .. } | Phase::Capturing { .. } | Phase::Review { .. }
        ) {
            self.draw_thumb_strip(ui, rect);
        }
    }

    /// Render the bottom control bar: the green "Take Photo" button (plus the
    /// blue "Send Photo" button once a composite exists), or a Retry button
    /// while in the error state.
    fn draw_controls(&mut self, ui: &mut egui::Ui, bar: Rect) {
        let btn_h = 76.0;
        let y = bar.center().y - btn_h / 2.0;

        // Error state: a single Retry button.
        if matches!(self.phase, Phase::Error) {
            let rect = Rect::from_center_size(
                Pos2::new(bar.center().x, bar.center().y),
                Vec2::new(240.0, btn_h),
            );
            if place_button(ui, rect, "Retry", Color32::from_rgb(120, 120, 130), true) {
                self.reconnect();
            }
            return;
        }

        // The take buttons are only actionable once the camera is idle and ready
        // (or after a finished set); they're greyed out while connecting or
        // mid-run.
        let finished = matches!(self.phase, Phase::Finished);
        let can_take = matches!(self.phase, Phase::Ready) || finished;
        let boomerang = self.config.mode == CaptureMode::Boomerang;

        // Repeat buttons record several boomerangs back-to-back into one session
        // (one QR for the lot), so a group doesn't have to re-tap between takes.
        // Photo mode already has its own multi-shot count, so it doesn't get them.
        let repeats: &[usize] = if boomerang { &[3, 5] } else { &[] };

        let take_w = 300.0;
        let repeat_w = 100.0;
        let gap = 14.0;
        let total_w = take_w + repeats.len() as f32 * (gap + repeat_w);
        let mut x = bar.center().x - total_w / 2.0;

        let take_label = match (boomerang, finished) {
            (true, true) => "New Boomerang",
            (true, false) => "Take Boomerang",
            (false, true) => "Take New Photo",
            (false, false) => "Take Photo",
        };
        let take_rect = Rect::from_min_size(Pos2::new(x, y), Vec2::new(take_w, btn_h));
        if place_button(ui, take_rect, take_label, GREEN, can_take) {
            self.begin_session(1);
        }
        x += take_w;

        if !repeats.is_empty() {
            // Label the pair, so "3×" / "5×" aren't bare numbers next to a verb.
            let first_x = x + gap;
            let span = repeats.len() as f32 * (gap + repeat_w) - gap;
            ui.painter().text(
                Pos2::new(first_x + span / 2.0, bar.min.y + 8.0),
                Align2::CENTER_TOP,
                "Repeat",
                FontId::proportional(15.0),
                Color32::from_gray(150),
            );
        }
        for &n in repeats {
            x += gap;
            let rect = Rect::from_min_size(Pos2::new(x, y), Vec2::new(repeat_w, btn_h));
            if place_button(ui, rect, &format!("{n}×"), SELECT, can_take) {
                self.begin_session(n);
            }
            x += repeat_w;
        }
    }

    /// "Take N of M" badge, drawn only while a multi-take repeat run is going.
    fn draw_run_badge(&self, ui: &egui::Ui, rect: Rect) {
        let (take, takes) = self.run;
        if takes > 1 {
            top_badge(ui, rect, &format!("Take {} of {}", take + 1, takes));
        }
    }

    /// Centred error text drawn in the image area; the Retry button lives in the
    /// control bar.
    fn draw_error_message(&self, ui: &egui::Ui, rect: Rect) {
        let painter = ui.painter();
        painter.text(
            rect.center() - Vec2::new(0.0, 26.0),
            Align2::CENTER_CENTER,
            "⚠ Camera problem",
            FontId::proportional(30.0),
            Color32::from_rgb(240, 120, 120),
        );
        let msg = self.error.as_deref().unwrap_or("Unknown error");
        painter.text(
            rect.center() + Vec2::new(0.0, 18.0),
            Align2::CENTER_CENTER,
            msg,
            FontId::proportional(18.0),
            Color32::from_gray(210),
        );
    }

    /// "Download your photo!" button overlaid near the bottom of the finished
    /// photo. It keeps the QR code off the photo itself — tapping opens the
    /// full-screen QR page ([`Self::draw_qr_screen`]). Returns whether it was
    /// tapped this frame. Nothing is drawn until the QR exists (the composite
    /// may still be saving), so guests can't tap through to a blank page.
    fn draw_download_button(&self, ui: &mut egui::Ui, image_rect: Rect) -> bool {
        if self.qr.is_none() {
            return false;
        }
        let w = (image_rect.width() * 0.5).clamp(320.0, 460.0);
        let h = 76.0;
        let rect = Rect::from_center_size(
            Pos2::new(image_rect.center().x, image_rect.max.y - 26.0 - h / 2.0),
            Vec2::new(w, h),
        );
        // Drop shadow plate so the button reads over a bright photo.
        ui.painter()
            .rect_filled(rect.expand(6.0), 20.0, Color32::from_black_alpha(110));
        place_button(ui, rect, "Download your photo!", SELECT, true)
    }

    /// Full-screen QR page, reached from the "Download your photo!" button: the
    /// code as large as the window allows, the full URL underneath for anyone
    /// who'd rather type it, and a Back button to the finished photo. Guests
    /// scan it to reach their download page served by `server.rs`.
    fn draw_qr_screen(&mut self, ui: &mut egui::Ui, full: Rect) {
        let cx = full.center().x;
        let (w, h) = (full.width(), full.height());

        let title_size = (h * 0.055).clamp(18.0, 40.0);
        let title_y = full.min.y + (h * 0.035).max(8.0);
        ui.painter().text(
            Pos2::new(cx, title_y),
            Align2::CENTER_TOP,
            "Scan to get your photos",
            FontId::proportional(title_size),
            Color32::WHITE,
        );

        // Back button reserved at the bottom, laid out first (like the settings
        // picker) so the code sizes itself to whatever space is left.
        let btn_w = (w * 0.4).clamp(240.0, 360.0);
        let btn_h = (h * 0.12).clamp(40.0, 72.0);
        let back_rect = Rect::from_center_size(
            Pos2::new(cx, full.max.y - (h * 0.04).max(8.0) - btn_h / 2.0),
            Vec2::new(btn_w, btn_h),
        );

        // The full URL, wrapped to the window so a long host/id folds onto
        // several lines instead of overflowing.
        let url_galley = self.download_url.as_ref().map(|url| {
            ui.painter().layout(
                url.clone(),
                FontId::proportional((h * 0.032).clamp(13.0, 26.0)),
                Color32::from_gray(190),
                w * 0.9,
            )
        });
        let url_h = url_galley.as_ref().map_or(0.0, |g| g.size().y);

        let content_top = title_y + title_size + (h * 0.025).max(6.0);
        let content_bottom = back_rect.top() - (h * 0.025).max(8.0);
        let content_h = (content_bottom - content_top).max(1.0);
        let gap = (h * 0.03).clamp(8.0, 28.0);
        // Square code: as big as the leftover height allows, capped by the width.
        let side = (content_h - url_h - gap).min(w * 0.9).max(1.0);
        let qr_top = content_top + (content_h - side - gap - url_h).max(0.0) * 0.5;
        let qr_rect = Rect::from_min_size(Pos2::new(cx - side / 2.0, qr_top), Vec2::splat(side));

        if let Some(qr) = &self.qr {
            // White quiet zone so the code scans against the dark page.
            ui.painter()
                .rect_filled(qr_rect.expand(side * 0.035), 10.0, Color32::WHITE);
            let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
            ui.painter().image(qr.id(), qr_rect, uv, Color32::WHITE);
        }

        if let Some(galley) = url_galley {
            let size = galley.size();
            ui.painter().galley(
                Pos2::new(cx - size.x / 2.0, qr_rect.max.y + gap),
                galley,
                Color32::from_gray(190),
            );
        }

        if place_button(ui, back_rect, "Back to photobooth", GREEN, true) {
            self.show_qr = false;
        }
    }

    fn draw_thumb_strip(&self, ui: &mut egui::Ui, rect: Rect) {
        let size = 90.0;
        let gap = 12.0;
        let n = self.thumbs.len().max(1) as f32;
        let total = n * size + (n - 1.0) * gap;
        let mut x = rect.center().x - total / 2.0;
        let y = rect.bottom() - size - 20.0;
        for slot in &self.thumbs {
            let cell = Rect::from_min_size(Pos2::new(x, y), Vec2::splat(size));
            ui.painter().rect_filled(cell, 8.0, Color32::from_black_alpha(120));
            if let Some(tex) = slot {
                paint_fit(ui, cell.shrink(3.0), Some(tex));
            }
            ui.painter().rect_stroke(
                cell,
                8.0,
                Stroke::new(2.0, Color32::from_white_alpha(60)),
                egui::StrokeKind::Inside,
            );
            x += size + gap;
        }
    }

    /// Round settings button in the top-right of the image area. Its face is a
    /// black-on-white icon of the currently chosen shot layout; tapping it opens
    /// the settings picker.
    fn draw_config_button(&mut self, ui: &mut egui::Ui, image_rect: Rect) {
        let r = 34.0;
        let margin = 24.0;
        let center = Pos2::new(
            image_rect.max.x - margin - r,
            image_rect.min.y + margin + r,
        );
        let hit = Rect::from_center_size(center, Vec2::splat(r * 2.0));
        let resp = ui.interact(hit, ui.id().with("config-btn"), egui::Sense::click());

        // Darken behind the icon so it reads over a bright preview, and lift it
        // slightly on hover.
        ui.painter()
            .circle_filled(center, r + 5.0, Color32::from_black_alpha(120));
        let bg = if resp.hovered() {
            Color32::WHITE
        } else {
            Color32::from_gray(235)
        };
        match self.config.mode {
            CaptureMode::Photos => {
                count_icon(ui.painter(), center, r, self.config.shots, Color32::BLACK, bg)
            }
            CaptureMode::Boomerang => boomerang_icon(ui.painter(), center, r, Color32::BLACK, bg),
        }

        if resp.clicked() {
            self.show_config = true;
        }
    }

    /// Full-screen settings picker: choose the shot count (1 / 2 / 4) and the
    /// countdown timer (3 / 5 / 7 seconds), then Done. Changes apply to the next
    /// session.
    fn draw_config_screen(&mut self, ui: &mut egui::Ui, full: Rect) {
        let cx = full.center().x;
        let (w, h) = (full.width(), full.height());

        // --- Title ---
        let title_size = (h * 0.055).clamp(18.0, 40.0);
        let title_y = full.min.y + (h * 0.035).max(8.0);
        ui.painter().text(
            Pos2::new(cx, title_y),
            Align2::CENTER_TOP,
            "Photo Booth Settings",
            FontId::proportional(title_size),
            Color32::WHITE,
        );

        // Done button reserved at the bottom; laid out first so the rows size
        // themselves to whatever space is left.
        let btn_w = (w * 0.4).clamp(160.0, 300.0);
        let btn_h = (h * 0.12).clamp(40.0, 72.0);
        let done_rect = Rect::from_center_size(
            Pos2::new(cx, full.max.y - (h * 0.04).max(8.0) - btn_h / 2.0),
            Vec2::new(btn_w, btn_h),
        );

        // Content region between the title and the Done button.
        let content_top = title_y + title_size + (h * 0.02).max(6.0);
        let content_bottom = done_rect.top() - (h * 0.02).max(8.0);
        let content_h = (content_bottom - content_top).max(1.0);

        let label_size = (h * 0.03).clamp(12.0, 24.0);
        let label_gap = label_size * 1.4;
        let row_gap = (content_h * 0.05).clamp(8.0, 28.0);
        let card_gap = (w * 0.025).clamp(10.0, 40.0);

        // The layout row is four square cards (1 / 2 / 4 / GIF); the timer row is
        // three shorter cards below it. Size the layout card to fit both the
        // width (4 across) and the height budget, so the whole picker fits small
        // (~600px) screens without overlapping.
        let card_by_width = (w * 0.94 - 3.0 * card_gap) / 4.0;
        let card_by_height = ((content_h - 2.0 * label_gap - row_gap) / 1.55).max(1.0);
        let card = card_by_width.min(card_by_height).clamp(48.0, 190.0);
        let timer_h = card * 0.55; // timers are used less, so they're smaller

        // Vertically centre the two-row block in the content region.
        let block_h = label_gap + card + row_gap + label_gap + timer_h;
        let mut y = content_top + (content_h - block_h).max(0.0) * 0.5;

        let section = |ui: &mut egui::Ui, y: &mut f32, label: &str| {
            ui.painter().text(
                Pos2::new(cx, *y),
                Align2::CENTER_TOP,
                label,
                FontId::proportional(label_size),
                Color32::from_gray(190),
            );
            *y += label_gap;
        };

        // --- Layout: photo counts, plus boomerang as a 4th option ---
        section(ui, &mut y, "Layout");
        let total = 4.0 * card + 3.0 * card_gap;
        let mut x = cx - total / 2.0;
        for &n in &[1usize, 2, 4] {
            let rect = Rect::from_min_size(Pos2::new(x, y), Vec2::splat(card));
            let selected = self.config.mode == CaptureMode::Photos && self.config.shots == n;
            if photo_card(ui, rect, n, selected) {
                self.config.mode = CaptureMode::Photos;
                self.config.shots = n;
            }
            x += card + card_gap;
        }
        let boom_rect = Rect::from_min_size(Pos2::new(x, y), Vec2::splat(card));
        if boomerang_card(ui, boom_rect, self.config.mode == CaptureMode::Boomerang) {
            self.config.mode = CaptureMode::Boomerang;
        }
        y += card + row_gap;

        // --- Timer ---
        section(ui, &mut y, "Timer");
        let secs = [3u64, 5, 7];
        let ttotal = secs.len() as f32 * card + (secs.len() as f32 - 1.0) * card_gap;
        let mut tx = cx - ttotal / 2.0;
        for &s in &secs {
            let rect = Rect::from_min_size(Pos2::new(tx, y), Vec2::new(card, timer_h));
            if timer_card(ui, rect, s, self.config.countdown_secs == s) {
                self.config.countdown_secs = s;
            }
            tx += card + card_gap;
        }

        // --- Done ---
        if place_button(ui, done_rect, "Done", GREEN, true) {
            self.show_config = false;
        }
    }
}

/// Colour used to highlight the selected settings card.
const SELECT: Color32 = Color32::from_rgb(0, 120, 210);

/// A selectable card showing the photo-layout icon plus the shot count. Returns
/// whether it was tapped this frame.
fn photo_card(ui: &mut egui::Ui, rect: Rect, count: usize, selected: bool) -> bool {
    let resp = card_frame(ui, rect, ("photo-card", count), selected);
    let icon_r = rect.height() * 0.26;
    let icon_c = Pos2::new(rect.center().x, rect.top() + rect.height() * 0.40);
    count_icon(ui.painter(), icon_c, icon_r, count, Color32::BLACK, Color32::WHITE);
    ui.painter().text(
        Pos2::new(rect.center().x, rect.bottom() - rect.height() * 0.16),
        Align2::CENTER_CENTER,
        count.to_string(),
        FontId::proportional((rect.height() * 0.18).clamp(16.0, 30.0)),
        Color32::WHITE,
    );
    resp.clicked()
}

/// A selectable card showing a countdown duration (e.g. "5s").
fn timer_card(ui: &mut egui::Ui, rect: Rect, secs: u64, selected: bool) -> bool {
    let resp = card_frame(ui, rect, ("timer-card", secs), selected);
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        format!("{secs}s"),
        FontId::proportional((rect.height() * 0.42).clamp(20.0, 44.0)),
        Color32::WHITE,
    );
    resp.clicked()
}

/// A selectable card for boomerang mode: the boomerang glyph plus a "Boomerang"
/// label, matching the photo-count cards' layout.
fn boomerang_card(ui: &mut egui::Ui, rect: Rect, selected: bool) -> bool {
    let resp = card_frame(ui, rect, "boomerang-card", selected);
    let icon_r = rect.height() * 0.26;
    let icon_c = Pos2::new(rect.center().x, rect.top() + rect.height() * 0.40);
    boomerang_icon(ui.painter(), icon_c, icon_r, Color32::BLACK, Color32::WHITE);
    // "Boomerang" is long, so shrink the font to fit the card width when needed.
    let label = "Boomerang";
    let base = (rect.height() * 0.16).clamp(12.0, 24.0);
    let galley =
        ui.painter()
            .layout_no_wrap(label.to_owned(), FontId::proportional(base), Color32::WHITE);
    let avail = rect.width() * 0.88;
    let size = if galley.size().x > avail {
        base * avail / galley.size().x
    } else {
        base
    };
    ui.painter().text(
        Pos2::new(rect.center().x, rect.bottom() - rect.height() * 0.16),
        Align2::CENTER_CENTER,
        label,
        FontId::proportional(size),
        Color32::WHITE,
    );
    resp.clicked()
}

/// Paint the shared rounded background/selection frame for a settings card and
/// return its click response.
fn card_frame(ui: &mut egui::Ui, rect: Rect, id: impl std::hash::Hash, selected: bool) -> egui::Response {
    let resp = ui.interact(rect, ui.id().with(id), egui::Sense::click());
    let fill = if selected {
        SELECT
    } else if resp.hovered() {
        Color32::from_rgb(52, 52, 64)
    } else {
        Color32::from_rgb(40, 40, 50)
    };
    ui.painter().rect_filled(rect, 14.0, fill);
    if selected {
        ui.painter().rect_stroke(
            rect,
            14.0,
            Stroke::new(3.0, Color32::WHITE),
            egui::StrokeKind::Inside,
        );
    }
    resp
}

/// Draw a black-on-white "photo count" glyph centred on `center`: a filled
/// circle of `bg`, with `count` rounded `fg` squares laid out the same way the
/// finished grid is (1 single, 2 vertically stacked, 4 in a 2x2).
fn count_icon(
    painter: &egui::Painter,
    center: Pos2,
    radius: f32,
    count: usize,
    fg: Color32,
    bg: Color32,
) {
    painter.circle_filled(center, radius, bg);
    let (cols, rows) = match count {
        0 | 1 => (1u32, 1u32),
        2 => (1, 2),
        _ => (2, 2),
    };
    // Square region the dots live in, comfortably inside the circle.
    let area = radius * 1.1;
    let gap = area * 0.14;
    let cell_w = (area - gap * (cols as f32 - 1.0)) / cols as f32;
    let cell_h = (area - gap * (rows as f32 - 1.0)) / rows as f32;
    let origin = center - Vec2::new(area, area) / 2.0;
    for i in 0..count.max(1) {
        let col = (i as u32 % cols) as f32;
        let row = (i as u32 / cols) as f32;
        let min = origin + Vec2::new(col * (cell_w + gap), row * (cell_h + gap));
        let cell = Rect::from_min_size(min, Vec2::new(cell_w, cell_h));
        painter.rect_filled(cell, cell_w.min(cell_h) * 0.18, fg);
    }
}

/// Draw a black-on-white "boomerang" glyph: a filled `bg` circle with a bent
/// `fg` bar (rounded caps/joint) inside it — the counterpart to [`count_icon`]
/// for GIF mode.
fn boomerang_icon(painter: &egui::Painter, center: Pos2, radius: f32, fg: Color32, bg: Color32) {
    painter.circle_filled(center, radius, bg);
    // Three points forming a bent bar: a corner with two arms (an "L"/chevron).
    let corner = center + Vec2::new(radius * 0.28, radius * 0.34);
    let arm_up = center + Vec2::new(radius * 0.30, -radius * 0.48);
    let arm_left = center + Vec2::new(-radius * 0.50, -radius * 0.06);
    let width = radius * 0.30;
    let stroke = Stroke::new(width, fg);
    painter.line_segment([corner, arm_up], stroke);
    painter.line_segment([corner, arm_left], stroke);
    // Round the caps and the joint with filled dots.
    for p in [corner, arm_up, arm_left] {
        painter.circle_filled(p, width * 0.5, fg);
    }
}

/// Place a filled, rounded button filling `rect`. When `enabled` is false it is
/// greyed out and unclickable. Returns whether it was clicked this frame.
fn place_button(ui: &mut egui::Ui, rect: Rect, label: &str, fill: Color32, enabled: bool) -> bool {
    let button = egui::Button::new(egui::RichText::new(label).size(28.0).color(Color32::WHITE))
        .fill(fill)
        .corner_radius(14.0)
        .min_size(rect.size());
    ui.add_enabled_ui(enabled, |ui| ui.put(rect, button).clicked())
        .inner
}

/// Upload (or refresh) a texture in `slot`.
fn upload(ctx: &EguiContext, slot: &mut Option<TextureHandle>, name: &str, image: egui::ColorImage) {
    match slot {
        Some(handle) => handle.set(image, TextureOptions::LINEAR),
        None => *slot = Some(ctx.load_texture(name, image, TextureOptions::LINEAR)),
    }
}

/// Draw a texture centred inside `rect`, preserving aspect ratio (letterboxed).
fn paint_fit(ui: &egui::Ui, rect: Rect, tex: Option<&TextureHandle>) {
    let Some(tex) = tex else { return };
    let size = tex.size_vec2();
    if size.x <= 0.0 || size.y <= 0.0 {
        return;
    }
    let scale = (rect.width() / size.x).min(rect.height() / size.y);
    let draw = size * scale;
    let draw_rect = Rect::from_center_size(rect.center(), draw);
    let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
    ui.painter().image(tex.id(), draw_rect, uv, Color32::WHITE);
}

/// Big translucent countdown number over the live preview.
fn draw_countdown(ui: &egui::Ui, rect: Rect, shot: usize, remaining: u32, total: usize) {
    let painter = ui.painter();
    let center = rect.center();
    painter.circle_filled(center, 130.0, Color32::from_black_alpha(140));
    painter.text(
        center,
        Align2::CENTER_CENTER,
        remaining.to_string(),
        FontId::proportional(190.0),
        Color32::WHITE,
    );
    // Single-take sessions (boomerang) drop the "Photo N of M" badge.
    if total > 1 {
        progress_badge(ui, rect, shot, total);
    }
}

/// "Photo N of M" badge at the top of the screen.
fn progress_badge(ui: &egui::Ui, rect: Rect, shot: usize, total: usize) {
    top_badge(ui, rect, &format!("Photo {} of {}", shot + 1, total));
}

/// A line of text on a translucent plate, centred near the top of `rect`. Only
/// one badge is ever drawn at a time — they'd overlap.
fn top_badge(ui: &egui::Ui, rect: Rect, text: &str) {
    let painter = ui.painter();
    let pos = rect.center_top() + Vec2::new(0.0, 30.0);
    let galley = painter.layout_no_wrap(text.to_owned(), FontId::proportional(26.0), Color32::WHITE);
    let pad = Vec2::new(18.0, 8.0);
    let bg = Rect::from_center_size(pos, galley.size() + pad * 2.0);
    painter.rect_filled(bg, 10.0, Color32::from_black_alpha(140));
    painter.galley(bg.center() - galley.size() / 2.0, galley, Color32::WHITE);
}

/// A green check badge shown briefly after each shot.
fn corner_check(ui: &egui::Ui, rect: Rect) {
    let painter = ui.painter();
    let center = rect.center();
    painter.circle_filled(center, 80.0, Color32::from_rgba_unmultiplied(0, 150, 90, 200));
    painter.text(
        center,
        Align2::CENTER_CENTER,
        "✔",
        FontId::proportional(96.0),
        Color32::WHITE,
    );
}

/// Centre a single line of large text.
fn center_message(ui: &egui::Ui, rect: Rect, text: &str, color: Color32) {
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        text,
        FontId::proportional(54.0),
        color,
    );
}

/// Map a camera-thread [`Status`] onto a UI [`Phase`].
fn phase_from(status: Status) -> Phase {
    match status {
        Status::Idle => Phase::Ready,
        Status::Preparing { .. } => Phase::Preparing,
        Status::Countdown { shot, remaining } => Phase::Countdown { shot, remaining },
        Status::Capturing { shot } => Phase::Capturing { shot },
        Status::Review { shot } => Phase::Review { shot },
        Status::Recording => Phase::Recording,
        Status::Compositing => Phase::Compositing,
        Status::Done => Phase::Finished,
    }
}
