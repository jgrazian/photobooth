//! egui front-end: renders the photobooth UI and translates camera-thread
//! events into on-screen state. All blocking camera work lives in `camera.rs`.

use std::path::Path;
use std::sync::mpsc::{Receiver, Sender};
use std::thread::JoinHandle;
use std::time::Duration;

use eframe::CreationContext;
use egui::{
    Align2, Color32, Context as EguiContext, FontId, Pos2, Rect, Stroke, TextureHandle,
    TextureOptions, Vec2,
};

use crate::camera::{self, Cmd, Event, SessionConfig, Status};
use crate::qr;
use crate::server;

/// What the UI is currently showing. Mirrors [`camera::Status`] but adds the
/// connection lifecycle states the UI owns.
enum Phase {
    Connecting,
    Ready,
    Countdown { shot: usize, remaining: u32 },
    Capturing { shot: usize },
    Review { shot: usize },
    Compositing,
    Finished,
    Error,
}

pub struct PhotoboothApp {
    egui_ctx: EguiContext,
    cmd_tx: Sender<Cmd>,
    evt_rx: Receiver<Event>,
    worker: Option<JoinHandle<()>>,

    phase: Phase,
    model: Option<String>,
    error: Option<String>,
    saved_path: Option<String>,
    /// Transient caption shown in the control bar (e.g. after a successful send).
    toast: Option<String>,

    /// Guest-chosen capture settings (shot count + countdown), edited via the
    /// round config button and applied at the next [`Self::begin_session`].
    config: SessionConfig,
    /// `true` while the full-screen settings picker is up.
    show_config: bool,

    /// URL guests scan to download the finished set (`<public_url>/s/<id>`).
    /// `Some` once a composite is saved.
    download_url: Option<String>,
    /// QR-code texture encoding [`Self::download_url`], shown on the finished
    /// screen.
    qr: Option<TextureHandle>,

    live: Option<TextureHandle>,
    last_captured: Option<TextureHandle>,
    composite: Option<TextureHandle>,
    thumbs: Vec<Option<TextureHandle>>,
}

impl PhotoboothApp {
    pub fn new(cc: &CreationContext<'_>) -> Self {
        let egui_ctx = cc.egui_ctx.clone();
        egui_ctx.set_visuals(egui::Visuals::dark());
        let worker = camera::spawn(egui_ctx.clone());
        let config = SessionConfig::default();
        Self {
            egui_ctx,
            cmd_tx: worker.cmd_tx,
            evt_rx: worker.evt_rx,
            worker: Some(worker.join),
            phase: Phase::Connecting,
            model: None,
            error: None,
            saved_path: None,
            toast: None,
            config,
            show_config: false,
            download_url: None,
            qr: None,
            live: None,
            last_captured: None,
            composite: None,
            thumbs: vec![None; config.shots],
        }
    }

    /// Tear down the current worker and start a fresh one (used by "Retry").
    /// Joining the old worker first guarantees its camera is released before we
    /// try to claim the device again.
    fn reconnect(&mut self) {
        self.shutdown_worker();
        let worker = camera::spawn(self.egui_ctx.clone());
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

    /// Kick off a new session, clearing any previous results.
    fn begin_session(&mut self) {
        self.composite = None;
        self.last_captured = None;
        self.saved_path = None;
        self.download_url = None;
        self.qr = None;
        self.toast = None;
        self.thumbs = vec![None; self.config.shots];
        self.phase = Phase::Countdown { shot: 0, remaining: self.config.countdown_secs as u32 };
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
        let url = format!("{}/s/{id}", base_url());
        match qr::image(&url) {
            Ok(image) => {
                self.qr = Some(self.egui_ctx.load_texture("qr", image, TextureOptions::NEAREST));
                self.download_url = Some(url);
            }
            Err(e) => eprintln!("[qr] {e}"),
        }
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
                    self.saved_path = saved;
                }
                Event::Status(status) => self.phase = phase_from(status),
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

        // Keep spinners/animations alive while we're waiting on the camera.
        if matches!(self.phase, Phase::Connecting | Phase::Compositing | Phase::Capturing { .. }) {
            ui.ctx().request_repaint_after(Duration::from_millis(100));
        }

        let full = ui.max_rect();

        // The settings picker takes over the whole window.
        if self.show_config {
            ui.painter().rect_filled(full, 0.0, Color32::from_rgb(16, 16, 20));
            self.draw_config_screen(ui, full);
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
            Phase::Ready | Phase::Countdown { .. } | Phase::Capturing { .. } => {
                paint_fit(ui, rect, self.live.as_ref());
            }
            Phase::Review { .. } => paint_fit(ui, rect, self.last_captured.as_ref()),
            Phase::Finished => paint_fit(ui, rect, self.composite.as_ref()),
            _ => {}
        }

        // Overlays.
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
            Phase::Countdown { shot, remaining } => {
                draw_countdown(ui, rect, shot, remaining, self.config.shots)
            }
            Phase::Capturing { shot } => {
                progress_badge(ui, rect, shot, self.config.shots);
                center_message(ui, rect, "Smile!", Color32::WHITE);
            }
            Phase::Review { shot } => {
                progress_badge(ui, rect, shot, self.config.shots);
                corner_check(ui, rect);
            }
            Phase::Compositing => center_message(ui, rect, "Creating your photo…", Color32::WHITE),
            Phase::Finished => self.draw_qr_panel(ui, rect),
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

        // "Take Photo" is only actionable once the camera is idle and ready
        // (or after a finished set); it's greyed out while connecting or mid-run.
        let finished = matches!(self.phase, Phase::Finished);
        let can_take = matches!(self.phase, Phase::Ready) || finished;

        let take_w = 300.0;
        let take_label = if finished { "Take New Photo" } else { "Take Photo" };
        let take_rect = Rect::from_min_size(
            Pos2::new(bar.center().x - take_w / 2.0, y),
            Vec2::new(take_w, btn_h),
        );
        if place_button(ui, take_rect, take_label, GREEN, can_take) {
            self.begin_session();
        }

        // Caption above the buttons: a transient toast, else the saved path.
        let caption = self.toast.clone().or_else(|| {
            finished
                .then(|| self.saved_path.clone())
                .flatten()
                .map(|p| format!("Saved to {p}"))
        });
        if let Some(text) = caption {
            ui.painter().text(
                Pos2::new(bar.center().x, bar.min.y + 12.0),
                Align2::CENTER_TOP,
                text,
                FontId::proportional(15.0),
                Color32::from_gray(190),
            );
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

    /// QR-code card overlaid on the finished composite (bottom-right corner):
    /// a "scan me" prompt, the QR image, and the URL as a fallback. Guests scan
    /// it to reach their download page served by `server.rs`.
    fn draw_qr_panel(&self, ui: &mut egui::Ui, image_rect: Rect) {
        let Some(qr) = &self.qr else { return };

        let pad = 18.0;
        let title_h = 24.0;
        let url_h = 18.0;
        let card_w = (image_rect.width() * 0.34).clamp(220.0, 360.0);
        let qr_side = card_w - pad * 2.0;
        let card_h = pad + title_h + 10.0 + qr_side + 8.0 + url_h + pad;
        let margin = 24.0;
        let card = Rect::from_min_size(
            Pos2::new(
                image_rect.max.x - margin - card_w,
                image_rect.max.y - margin - card_h,
            ),
            Vec2::new(card_w, card_h),
        );

        ui.painter()
            .rect_filled(card, 16.0, Color32::from_rgba_unmultiplied(20, 20, 26, 235));
        ui.painter().rect_stroke(
            card,
            16.0,
            Stroke::new(1.0, Color32::from_white_alpha(30)),
            egui::StrokeKind::Inside,
        );

        ui.painter().text(
            Pos2::new(card.center().x, card.min.y + pad),
            Align2::CENTER_TOP,
            "Scan to get your photos",
            FontId::proportional(18.0),
            Color32::WHITE,
        );

        let qr_rect = Rect::from_min_size(
            Pos2::new(card.center().x - qr_side / 2.0, card.min.y + pad + title_h + 10.0),
            Vec2::splat(qr_side),
        );
        // Small white margin behind the code so the quiet zone reads on the dark card.
        ui.painter().rect_filled(qr_rect.expand(6.0), 6.0, Color32::WHITE);
        let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
        ui.painter().image(qr.id(), qr_rect, uv, Color32::WHITE);

        if let Some(url) = &self.download_url {
            ui.painter().text(
                Pos2::new(card.center().x, card.max.y - pad),
                Align2::CENTER_BOTTOM,
                url,
                FontId::proportional(12.0),
                Color32::from_gray(160),
            );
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
        count_icon(ui.painter(), center, r, self.config.shots, Color32::BLACK, bg);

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

        // Title.
        let title_size = (h * 0.05).clamp(22.0, 40.0);
        ui.painter().text(
            Pos2::new(cx, full.min.y + h * 0.06),
            Align2::CENTER_TOP,
            "Photo Booth Settings",
            FontId::proportional(title_size),
            Color32::WHITE,
        );

        let label_size = (h * 0.035).clamp(16.0, 28.0);
        let card = (w * 0.15).clamp(110.0, 200.0);
        let gap = (w * 0.045).clamp(20.0, 56.0);

        // --- Photos ---
        let photos_label_y = full.min.y + h * 0.22;
        ui.painter().text(
            Pos2::new(cx, photos_label_y),
            Align2::CENTER_CENTER,
            "Photos",
            FontId::proportional(label_size),
            Color32::from_gray(190),
        );
        let photos_y = photos_label_y + h * 0.045;
        let counts = [1usize, 2, 4];
        let total = counts.len() as f32 * card + (counts.len() as f32 - 1.0) * gap;
        let mut x = cx - total / 2.0;
        for &n in &counts {
            let rect = Rect::from_min_size(Pos2::new(x, photos_y), Vec2::splat(card));
            if photo_card(ui, rect, n, self.config.shots == n) {
                self.config.shots = n;
            }
            x += card + gap;
        }

        // --- Timer ---
        let timer_label_y = photos_y + card + h * 0.06;
        ui.painter().text(
            Pos2::new(cx, timer_label_y),
            Align2::CENTER_CENTER,
            "Timer",
            FontId::proportional(label_size),
            Color32::from_gray(190),
        );
        let timer_y = timer_label_y + h * 0.045;
        let secs = [3u64, 5, 7];
        let tcard_h = (card * 0.62).clamp(64.0, 130.0);
        let ttotal = secs.len() as f32 * card + (secs.len() as f32 - 1.0) * gap;
        let mut tx = cx - ttotal / 2.0;
        for &s in &secs {
            let rect = Rect::from_min_size(Pos2::new(tx, timer_y), Vec2::new(card, tcard_h));
            if timer_card(ui, rect, s, self.config.countdown_secs == s) {
                self.config.countdown_secs = s;
            }
            tx += card + gap;
        }

        // Done.
        let btn_w = (w * 0.3).clamp(180.0, 300.0);
        let btn_h = (h * 0.1).clamp(48.0, 76.0);
        let btn_rect = Rect::from_center_size(
            Pos2::new(cx, full.max.y - h * 0.05 - btn_h / 2.0),
            Vec2::new(btn_w, btn_h),
        );
        if place_button(ui, btn_rect, "Done", GREEN, true) {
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

/// Base URL the QR codes are built from: `PHOTOBOOTH_PUBLIC_URL` (your
/// Cloudflare tunnel hostname), with any trailing slash trimmed. Falls back to
/// `http://localhost:<port>` when unset — handy for local testing, but guests'
/// phones need the real tunnel URL set in config.
fn base_url() -> String {
    match std::env::var("PHOTOBOOTH_PUBLIC_URL") {
        Ok(url) if !url.trim().is_empty() => url.trim().trim_end_matches('/').to_string(),
        _ => format!("http://localhost:{}", server::http_port()),
    }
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
    progress_badge(ui, rect, shot, total);
}

/// "Photo N of M" badge at the top of the screen.
fn progress_badge(ui: &egui::Ui, rect: Rect, shot: usize, total: usize) {
    let painter = ui.painter();
    let pos = rect.center_top() + Vec2::new(0.0, 30.0);
    let text = format!("Photo {} of {}", shot + 1, total);
    let galley = painter.layout_no_wrap(text, FontId::proportional(26.0), Color32::WHITE);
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
        Status::Countdown { shot, remaining } => Phase::Countdown { shot, remaining },
        Status::Capturing { shot } => Phase::Capturing { shot },
        Status::Review { shot } => Phase::Review { shot },
        Status::Compositing => Phase::Compositing,
        Status::Done => Phase::Finished,
    }
}
