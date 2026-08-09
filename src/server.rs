//! Embedded HTTP server for **QR-code photo distribution**.
//!
//! When a session finishes, the booth shows a QR code (see `qr.rs`) that points
//! at `<public_url>/s/<session-id>`. Guests scan it to reach a mobile web page
//! where they can download their collage and individual shots, and browse every
//! collage made at the party.
//!
//! The booth *is* the web server: this module runs a blocking [`tiny_http`]
//! server and serves straight off the captures directory that `composite.rs`
//! writes into — no shared state with the UI thread. A small pool of worker
//! threads all `recv()` on the shared server so a crowd scanning at once doesn't
//! serialise behind one connection. Expose it to the internet with a Cloudflare
//! tunnel pointed at the local port (see the README).
//!
//! Three things keep a party-sized gallery (200+ sessions) usable over venue
//! wi-fi, because the raw media is far too heavy to put on one page:
//!
//!   * **Thumbnails for the grid.** Stills are re-encoded small, and boomerangs
//!     are re-encoded as *smaller animated GIFs* — a 720p boomerang is 2-4 MB,
//!     which is both slow to fetch and too big for a phone to keep cached.
//!     Thumbnails are cached on disk (`<captures>/.thumbs/`) so they survive a
//!     restart, and a background thread pre-generates them.
//!   * **Deferred loading.** Grid cards reserve their space up front and only
//!     fetch their image once scrolled near (see `LAZY_JS`).
//!   * **Conditional requests.** Every image carries an `ETag`, so a reload
//!     answers `304 Not Modified` with no body instead of re-sending megabytes.
//!
//! Routes:
//!   * `GET /`               — gallery index (every session, newest first)
//!   * `GET /s/<id>`         — one session: collage + individual shots
//!   * `GET /img/<id>/<f>`   — full-resolution image bytes, shown inline
//!   * `GET /thumb/<id>/<f>` — a small cached thumbnail, for the grids
//!   * `GET /dl/<id>/<f>`    — image bytes as a download (attachment)
//!
//! `<id>` and `<f>` are whitelisted (`photobooth-<digits>` and
//! `composite.jpg` / `boomerang[-<n>].gif` / `shot-<n>.jpg`), so no request can
//! escape the captures dir.

use std::fs;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, UNIX_EPOCH};

use image::codecs::gif::{GifDecoder, GifEncoder, Repeat};
use image::imageops::FilterType;
use image::{AnimationDecoder, Delay, Frame};
use tiny_http::{Header, Method, Request, Response, Server};

use crate::animation::downscale;

/// The response type every handler returns (both HTML and image bodies fit).
type Resp = Response<Cursor<Vec<u8>>>;

/// Longest side of a generated still (JPEG) gallery thumbnail, in pixels.
const THUMB_MAX: u32 = 480;
/// Longest side of a generated animated (GIF) gallery thumbnail, in pixels.
/// Well under the 720p capture size: at ~150px per grid cell this is still
/// retina-sharp, and it cuts a 2-4 MB boomerang to a few hundred KB.
const GIF_THUMB_MAX: u32 = 360;
/// GIF re-encoder speed (1 = best quality/slowest, 30 = fastest/worst). These
/// are throwaway grid previews and there can be hundreds of them, so favour
/// getting through the backlog.
const GIF_THUMB_SPEED: i32 = 20;
/// Slowest a thumbnail is allowed to play, in ms per frame. Frame *count* is
/// what really makes a boomerang heavy — the ping-pong turns a 16-frame capture
/// into ~30 — so thumbnails drop every other frame, but only while the result
/// still reads as motion rather than a slideshow.
const GIF_THUMB_MAX_DELAY_MS: u32 = 150;
/// Subdirectory of the captures dir holding generated thumbnails. Dot-prefixed,
/// and not a valid session id either way, so the gallery scan ignores it.
const THUMB_DIR: &str = ".thumbs";
/// Bumped whenever thumbnail geometry or encoding changes here, so files cached
/// on disk by an older build are regenerated instead of served stale.
const THUMB_VERSION: u32 = 2;
/// How often the background pre-warmer rescans for sessions whose card
/// thumbnail hasn't been generated yet.
const PREWARM_INTERVAL: Duration = Duration::from_secs(30);
/// Upper bound on the request-serving thread pool.
const MAX_WORKERS: usize = 8;

/// Start the gallery web server on `port`, serving from `captures_dir`, on
/// background threads. Binding failures are logged (they don't take the booth
/// down — the app still captures photos, they just aren't web-served).
pub fn spawn(port: u16, captures_dir: PathBuf) {
    thread::spawn(move || {
        let addr = format!("0.0.0.0:{port}");
        let server = match Server::http(&addr) {
            Ok(s) => Arc::new(s),
            Err(e) => {
                eprintln!("[server] could not bind {addr}: {e}");
                return;
            }
        };
        let gallery = Arc::new(Gallery::new(captures_dir));
        let workers = worker_count();
        eprintln!("[server] gallery listening on http://{addr} ({workers} workers)");

        // Re-encoding a boomerang is expensive, so grind through the backlog in
        // the background rather than making the first guest to scan wait for it.
        {
            let gallery = Arc::clone(&gallery);
            thread::spawn(move || prewarm(&gallery));
        }

        let mut handles = Vec::new();
        for _ in 0..workers {
            let server = Arc::clone(&server);
            let gallery = Arc::clone(&gallery);
            handles.push(thread::spawn(move || {
                // tiny_http's Server is Sync, so every worker can block in recv()
                // on the shared listener; the OS hands each connection to one.
                loop {
                    match server.recv() {
                        Ok(request) => gallery.handle(request),
                        Err(e) => {
                            eprintln!("[server] recv error: {e}");
                            break;
                        }
                    }
                }
            }));
        }
        for h in handles {
            let _ = h.join();
        }
    });
}

/// Size the pool to the machine, within [2, MAX_WORKERS].
fn worker_count() -> usize {
    thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2)
        .clamp(2, MAX_WORKERS)
}

/// Generate any missing gallery-card thumbnails, then keep sweeping for
/// sessions shot while the booth is running. Only the index page's cards are
/// pre-warmed — per-session shot thumbnails are cheap and rarely all viewed, so
/// those are left to generate on demand.
fn prewarm(gallery: &Gallery) {
    loop {
        let mut made = 0usize;
        for id in gallery.session_ids() {
            let Some(media) = gallery.session_media(&id) else {
                continue;
            };
            if gallery.thumb_path(&id, media).is_file() {
                continue;
            }
            if gallery.thumbnail(&id, media).is_some() {
                made += 1;
            }
        }
        if made > 0 {
            eprintln!("[server] pre-generated {made} gallery thumbnail(s)");
        }
        thread::sleep(PREWARM_INTERVAL);
    }
}

/// Serves the gallery off `dir`. Shared across all worker threads behind an
/// `Arc`; all its caching lives on disk, so there's no shared mutable state.
struct Gallery {
    dir: PathBuf,
    /// Where generated thumbnails are cached, inside `dir`.
    thumbs: PathBuf,
}

impl Gallery {
    fn new(dir: PathBuf) -> Self {
        let thumbs = dir.join(THUMB_DIR);
        if let Err(e) = fs::create_dir_all(&thumbs) {
            // Not fatal: thumbnails just get regenerated per request.
            eprintln!("[server] could not create {}: {e}", thumbs.display());
        }
        Self { dir, thumbs }
    }

    /// Route one request and send the response.
    fn handle(&self, request: Request) {
        let resp = self.route(&request);
        let _ = request.respond(resp);
    }

    /// Map a request to a response.
    fn route(&self, req: &Request) -> Resp {
        if *req.method() != Method::Get {
            return text(405, "Method not allowed");
        }
        // Drop any query string, then split into non-empty path segments.
        let path = req.url().split('?').next().unwrap_or("");
        let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        let inm = header_value(req, "If-None-Match");
        match segs.as_slice() {
            [] => self.gallery_page(),
            ["s", id] => self.session_page(id),
            ["img", id, file] => self.serve_image(id, file, false, inm),
            ["dl", id, file] => self.serve_image(id, file, true, inm),
            ["thumb", id, file] => self.serve_thumb(id, file, inm),
            _ => text(404, "Not found"),
        }
    }

    // --- Pages -------------------------------------------------------------

    /// The gallery index: a grid of every session's primary media, newest first.
    /// Boomerangs show a downscaled animated GIF; photos show a still thumbnail.
    fn gallery_page(&self) -> Resp {
        let ids = self.session_ids();
        let content = if ids.is_empty() {
            "<p class=\"empty\">No photos yet — strike a pose at the booth!</p>".to_string()
        } else {
            let cards: String = ids
                .iter()
                .map(|id| {
                    let media = self.session_media(id).unwrap_or("composite.jpg");
                    // `data-src`, not `src`: LAZY_JS fills it in on approach.
                    // The card reserves its own square, so the page has a real
                    // scroll height and only on-screen cards ever get fetched.
                    format!(
                        "<a class=\"card\" href=\"/s/{id}\">\
                           <img decoding=\"async\" data-src=\"/thumb/{id}/{media}\" alt=\"\">\
                         </a>"
                    )
                })
                .collect();
            let n = ids.len();
            format!(
                "<p class=\"sub\">{n} {} from the party</p><div class=\"grid\">{cards}</div>",
                if n == 1 { "memory" } else { "memories" }
            )
        };
        html(&page("Photo Booth Gallery", "Photo Booth", &content))
    }

    /// One session: its media large with a download button, then (for photo
    /// sessions) the individual shots, each a download link.
    fn session_page(&self, id: &str) -> Resp {
        let Some(media) = self.session_media(id) else {
            return text(404, "Not found");
        };
        let body = if media.ends_with(".gif") {
            self.boomerang_takes(id)
        } else {
            self.collage_and_shots(id, media)
        };
        let content = format!(
            "<p><a class=\"back\" href=\"/\">← All photos</a></p>{body}<script>{SHARE_JS}</script>"
        );
        html(&page("Your Photos", "Your Photos", &content))
    }

    /// Every boomerang in the session, largest-first-take order. A repeat run
    /// records several into one session so a single QR code covers the lot, so
    /// this is a list, not a single hero.
    fn boomerang_takes(&self, id: &str) -> String {
        let takes = self.session_boomerangs(id);
        let n = takes.len();
        takes
            .iter()
            .enumerate()
            .map(|(i, file)| {
                let name = download_name(id, file);
                let heading = if n > 1 {
                    format!("<h2>Boomerang {} of {n}</h2>", i + 1)
                } else {
                    String::new()
                };
                // The first take is what the guest came for, so fetch it
                // immediately; later takes wait until they're scrolled to.
                let src = if i == 0 { "src" } else { "data-src" };
                // Real pixel dimensions let the browser reserve the right space
                // before the (multi-MB) GIF arrives — without them a deferred
                // image sits in a zero-height box, which defeats the deferral.
                let dims = self
                    .gif_dimensions(id, file)
                    .map(|(w, h)| format!(" width=\"{w}\" height=\"{h}\""))
                    .unwrap_or_default();
                format!(
                    "{heading}\
                     <div class=\"hero\"><img {src}=\"/img/{id}/{file}\"{dims} alt=\"your boomerang\"></div>\
                     <div class=\"actions\">\
                       <a class=\"btn\" data-share data-img=\"/img/{id}/{file}\" \
                          data-name=\"{name}\" href=\"/dl/{id}/{file}\">⬇ Download boomerang</a>\
                     </div>"
                )
            })
            .collect()
    }

    /// A photo session: the collage, then its individual shots.
    fn collage_and_shots(&self, id: &str, media: &str) -> String {
        let shots = self.session_shots(id);
        let shots_section = if shots.is_empty() {
            String::new()
        } else {
            let items: String = shots
                .iter()
                .map(|f| {
                    let name = download_name(id, f);
                    format!(
                        "<a class=\"shot\" data-share data-img=\"/img/{id}/{f}\" \
                            data-name=\"{name}\" href=\"/dl/{id}/{f}\">\
                           <img decoding=\"async\" data-src=\"/thumb/{id}/{f}\" alt=\"photo\">\
                         </a>"
                    )
                })
                .collect();
            format!(
                "<h2>Individual photos</h2>\
                 <p class=\"sub\">Tap any photo to download it.</p>\
                 <div class=\"grid shots\">{items}</div>"
            )
        };

        let dl_name = download_name(id, media);
        format!(
            "<div class=\"hero\"><img src=\"/img/{id}/{media}\" alt=\"your collage\"></div>\
             <div class=\"actions\">\
               <a class=\"btn\" data-share data-img=\"/img/{id}/{media}\" \
                  data-name=\"{dl_name}\" href=\"/dl/{id}/{media}\">⬇ Download collage</a>\
             </div>\
             {shots_section}"
        )
    }

    // --- Image serving -----------------------------------------------------

    /// Serve `<dir>/<id>/<file>` verbatim. When `download` is set, mark it as an
    /// attachment with a friendly filename so phones save rather than preview it.
    fn serve_image(&self, id: &str, file: &str, download: bool, inm: Option<&str>) -> Resp {
        if !valid_id(id) || !valid_file(file) {
            return text(404, "Not found");
        }
        let path = self.dir.join(id).join(file);
        let etag = etag_for(&path, "");
        if let Some(tag) = &etag
            && matches_etag(inm, tag)
        {
            return not_modified(tag);
        }
        let Ok(bytes) = fs::read(&path) else {
            return text(404, "Not found");
        };
        let mut resp = image_response(bytes, content_type(file), etag.as_deref());
        if download {
            let name = download_name(id, file);
            resp = resp.with_header(header(
                "Content-Disposition",
                &format!("attachment; filename=\"{name}\""),
            ));
        }
        resp
    }

    /// Serve a small cached thumbnail of `<id>/<file>` for the grids.
    fn serve_thumb(&self, id: &str, file: &str, inm: Option<&str>) -> Resp {
        if !valid_id(id) || !valid_file(file) {
            return text(404, "Not found");
        }
        // Validate against the *source*, so the tag is stable no matter when the
        // thumbnail itself happened to be generated.
        let etag = etag_for(&self.dir.join(id).join(file), &format!("t{THUMB_VERSION}-"));
        if let Some(tag) = &etag
            && matches_etag(inm, tag)
        {
            return not_modified(tag);
        }
        match self.thumbnail(id, file) {
            Some(bytes) => image_response(bytes, content_type(file), etag.as_deref()),
            None => text(404, "Not found"),
        }
    }

    /// Where the cached thumbnail of `<id>/<file>` lives. `id` and `file` are
    /// already whitelisted by the time this is called, so the name is safe.
    fn thumb_path(&self, id: &str, file: &str) -> PathBuf {
        self.thumbs.join(format!("v{THUMB_VERSION}-{id}-{file}"))
    }

    /// The thumbnail bytes for `<id>/<file>`, generating and caching them on
    /// disk on first use. `None` if the source can't be read or decoded.
    fn thumbnail(&self, id: &str, file: &str) -> Option<Vec<u8>> {
        let cached = self.thumb_path(id, file);
        if let Ok(bytes) = fs::read(&cached) {
            return Some(bytes);
        }
        let src = self.dir.join(id).join(file);
        let made = if file.ends_with(".gif") {
            fs::read(&src)
                .map_err(|e| format!("read: {e}"))
                .and_then(|bytes| shrink_gif(&bytes, GIF_THUMB_MAX))
        } else {
            shrink_still(&src, THUMB_MAX)
        };
        match made {
            Ok(bytes) => {
                // Cache best-effort: a failed write just means we redo the work.
                write_cached(&cached, &bytes);
                Some(bytes)
            }
            Err(e) => {
                eprintln!("[thumb] {id}/{file}: {e}");
                None
            }
        }
    }

    // --- captures/ scanning ------------------------------------------------

    /// The primary display/download file for a session: the collage, else the
    /// first boomerang, else `None` (the session isn't finished / has neither).
    fn session_media(&self, id: &str) -> Option<&'static str> {
        if !valid_id(id) {
            return None;
        }
        for media in ["composite.jpg", "boomerang.gif"] {
            if self.dir.join(id).join(media).is_file() {
                return Some(media);
            }
        }
        None
    }

    /// All finished session ids (photo or boomerang), newest first.
    fn session_ids(&self) -> Vec<String> {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let names = entries
            .flatten()
            .filter(|e| e.path().is_dir())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| self.session_media(name).is_some())
            .collect();
        order_newest_first(names)
    }

    /// The `shot-<n>.jpg` files for a session, in shot order.
    fn session_shots(&self, id: &str) -> Vec<String> {
        self.session_files(id, shot_index)
    }

    /// The boomerang GIFs for a session, in take order (a repeat run writes
    /// several into one session directory).
    fn session_boomerangs(&self, id: &str) -> Vec<String> {
        self.session_files(id, boomerang_index)
    }

    /// Files in a session directory that `index_of` recognises, sorted by the
    /// index it returns.
    fn session_files(&self, id: &str, index_of: fn(&str) -> Option<u32>) -> Vec<String> {
        if !valid_id(id) {
            return Vec::new();
        }
        let Ok(entries) = fs::read_dir(self.dir.join(id)) else {
            return Vec::new();
        };
        let mut found: Vec<(u32, String)> = entries
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter_map(|name| index_of(&name).map(|i| (i, name)))
            .collect();
        found.sort_by_key(|(i, _)| *i);
        found.into_iter().map(|(_, n)| n).collect()
    }

    /// Pixel dimensions of a session's GIF, read straight from its header.
    fn gif_dimensions(&self, id: &str, file: &str) -> Option<(u32, u32)> {
        let mut head = [0u8; 10];
        fs::File::open(self.dir.join(id).join(file))
            .and_then(|mut f| f.read_exact(&mut head))
            .ok()?;
        gif_size(&head)
    }
}

/// Keep only valid session names and sort them by timestamp, newest first.
fn order_newest_first(names: Vec<String>) -> Vec<String> {
    let mut valid: Vec<(u64, String)> = names
        .into_iter()
        .filter_map(|n| parse_id(&n).map(|ts| (ts, n)))
        .collect();
    valid.sort_by(|a, b| b.0.cmp(&a.0));
    valid.into_iter().map(|(_, n)| n).collect()
}

// --- Thumbnail generation ---------------------------------------------------

/// Re-encode an animated GIF as a light grid preview: every frame scaled so its
/// longest side is at most `max_side`, and — when the source plays fast enough
/// to spare them — only every other frame, with delays stretched to match so
/// playback speed is unchanged. Loops forever, like the original.
fn shrink_gif(bytes: &[u8], max_side: u32) -> Result<Vec<u8>, String> {
    let decoder = GifDecoder::new(Cursor::new(bytes)).map_err(|e| format!("decoding gif: {e}"))?;
    let frames = decoder
        .into_frames()
        .collect_frames()
        .map_err(|e| format!("reading gif frames: {e}"))?;
    if frames.is_empty() {
        return Err("gif has no frames".into());
    }
    let stride = thumb_stride(&frames);

    let mut out = Vec::new();
    {
        let mut encoder = GifEncoder::new_with_speed(&mut out, GIF_THUMB_SPEED);
        encoder
            .set_repeat(Repeat::Infinite)
            .map_err(|e| format!("gif repeat: {e}"))?;
        for (i, frame) in frames.into_iter().enumerate() {
            if !(i as u32).is_multiple_of(stride) {
                continue;
            }
            let (numer, denom) = frame.delay().numer_denom_ms();
            let delay = Delay::from_numer_denom_ms(numer * stride, denom.max(1));
            let small = downscale(&frame.into_buffer(), max_side);
            encoder
                .encode_frame(Frame::from_parts(small, 0, 0, delay))
                .map_err(|e| format!("gif frame: {e}"))?;
        }
    }
    Ok(out)
}

/// How many source frames a thumbnail advances per encoded frame: 2 when
/// dropping every other one still leaves it under [`GIF_THUMB_MAX_DELAY_MS`],
/// otherwise 1 (the source is already slow enough that halving would stutter).
fn thumb_stride(frames: &[Frame]) -> u32 {
    let Some(first) = frames.first() else {
        return 1;
    };
    let (numer, denom) = first.delay().numer_denom_ms();
    if denom == 0 {
        return 1;
    }
    let ms = numer / denom;
    if ms > 0 && ms * 2 <= GIF_THUMB_MAX_DELAY_MS { 2 } else { 1 }
}

/// Decode a still image and re-encode it as a small JPEG.
fn shrink_still(path: &Path, max_side: u32) -> Result<Vec<u8>, String> {
    let img = image::open(path).map_err(|e| format!("decoding image: {e}"))?;
    let thumb = img.resize(max_side, max_side, FilterType::Triangle).to_rgb8();
    let mut buf = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 80)
        .encode_image(&thumb)
        .map_err(|e| format!("encoding jpeg: {e}"))?;
    Ok(buf)
}

/// Counter making temp filenames unique, so two workers generating the same
/// thumbnail at once don't write over each other mid-file.
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Write `bytes` to `path` via a temp file and a rename, so a half-written
/// thumbnail is never visible to another thread. Failures are logged, not
/// returned — an uncached thumbnail is a slow request, not a broken one.
fn write_cached(path: &Path, bytes: &[u8]) {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    let tmp = path.with_file_name(format!(".tmp-{seq}-{name}"));
    if let Err(e) = fs::write(&tmp, bytes).and_then(|()| fs::rename(&tmp, path)) {
        eprintln!("[thumb] could not cache {}: {e}", path.display());
        let _ = fs::remove_file(&tmp);
    }
}

/// Pixel dimensions from a GIF's logical screen descriptor — the width and
/// height are little-endian `u16`s at bytes 6..10, so no decoding is needed.
fn gif_size(head: &[u8]) -> Option<(u32, u32)> {
    if head.len() < 10 || !head.starts_with(b"GIF") {
        return None;
    }
    let w = u16::from_le_bytes([head[6], head[7]]);
    let h = u16::from_le_bytes([head[8], head[9]]);
    (w > 0 && h > 0).then(|| (u32::from(w), u32::from(h)))
}

// --- Validation (also the path-traversal guard) ----------------------------

/// A valid session id is `photobooth-<digits>`; the digits double as the
/// timestamp we sort by. Anything else (including `..` or a slash) is rejected.
fn parse_id(name: &str) -> Option<u64> {
    let digits = name.strip_prefix("photobooth-")?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

fn valid_id(id: &str) -> bool {
    parse_id(id).is_some()
}

/// Servable filenames: the collage, a boomerang take, or a numbered shot.
/// Rejects anything else.
fn valid_file(file: &str) -> bool {
    file == "composite.jpg" || boomerang_index(file).is_some() || shot_index(file).is_some()
}

/// The `<n>` in `shot-<n>.jpg`, if `file` is one.
fn shot_index(file: &str) -> Option<u32> {
    file.strip_prefix("shot-")?
        .strip_suffix(".jpg")?
        .parse()
        .ok()
}

/// The take number of a boomerang file, if `file` is one. A repeat run's first
/// take is plain `boomerang.gif` (take 1); later takes are `boomerang-<n>.gif`.
fn boomerang_index(file: &str) -> Option<u32> {
    if file == "boomerang.gif" {
        return Some(1);
    }
    file.strip_prefix("boomerang-")?
        .strip_suffix(".gif")?
        .parse()
        .ok()
}

/// Friendly download filename: `<id>.jpg` for the collage, `<id>.gif` for the
/// first boomerang (`<id>-<n>.gif` for later takes), `<id>-shot-<n>.jpg` for a
/// single shot.
fn download_name(id: &str, file: &str) -> String {
    match boomerang_index(file) {
        Some(1) => return format!("{id}.gif"),
        Some(n) => return format!("{id}-{n}.gif"),
        None => {}
    }
    match file {
        "composite.jpg" => format!("{id}.jpg"),
        _ => format!("{id}-{file}"),
    }
}

/// MIME type for a servable file (only `.jpg` and `.gif` occur).
fn content_type(file: &str) -> &'static str {
    if file.ends_with(".gif") {
        "image/gif"
    } else {
        "image/jpeg"
    }
}

// --- Response + HTTP caching helpers ----------------------------------------

fn header(key: &str, value: &str) -> Header {
    // Static keys and ASCII values only; the unwrap can't fire in practice.
    Header::from_bytes(key.as_bytes(), value.as_bytes()).expect("valid header")
}

/// The value of request header `name`, if present.
fn header_value<'a>(req: &'a Request, name: &'static str) -> Option<&'a str> {
    req.headers()
        .iter()
        .find(|h| h.field.equiv(name))
        .map(|h| h.value.as_str())
}

/// A cheap, stable validator for a file: its size and mtime, tagged with
/// `prefix` so a thumbnail's tag can't be confused with its source's.
///
/// `Cache-Control: immutable` alone isn't enough in practice — browsers still
/// revalidate on an explicit reload, and with no validator to offer, the server
/// has to answer with the whole file. An `ETag` turns that into a bodiless 304.
fn etag_for(path: &Path, prefix: &str) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    let mtime = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    Some(format!(
        "\"{prefix}{:x}-{:x}\"",
        meta.len(),
        mtime.as_nanos()
    ))
}

/// Whether an `If-None-Match` header covers `etag`. The header is a
/// comma-separated list, may use `*`, and may weakly tag entries with `W/`.
fn matches_etag(if_none_match: Option<&str>, etag: &str) -> bool {
    let Some(header) = if_none_match else {
        return false;
    };
    header.split(',').any(|candidate| {
        let candidate = candidate.trim();
        candidate == "*" || candidate.trim_start_matches("W/") == etag
    })
}

/// Long-lived cache header for images: a session id is unique and its files
/// never change, so guests' phones can cache them forever.
fn immutable() -> Header {
    header("Cache-Control", "public, max-age=31536000, immutable")
}

/// An image body with its caching headers.
fn image_response(bytes: Vec<u8>, mime: &str, etag: Option<&str>) -> Resp {
    let mut resp = Response::from_data(bytes)
        .with_header(header("Content-Type", mime))
        .with_header(immutable());
    if let Some(tag) = etag {
        resp = resp.with_header(header("ETag", tag));
    }
    resp
}

/// The answer to a conditional request whose validator still matches: no body.
fn not_modified(etag: &str) -> Resp {
    Response::from_data(Vec::new())
        .with_status_code(304)
        .with_header(header("ETag", etag))
        .with_header(immutable())
}

fn html(body: &str) -> Resp {
    Response::from_data(body.as_bytes().to_vec())
        .with_header(header("Content-Type", "text/html; charset=utf-8"))
        // The gallery gains sessions over the event, so pages aren't cacheable.
        .with_header(header("Cache-Control", "no-cache"))
}

fn text(status: u16, body: &str) -> Resp {
    Response::from_data(body.as_bytes().to_vec())
        .with_status_code(status)
        .with_header(header("Content-Type", "text/plain; charset=utf-8"))
}

// --- HTML shell -------------------------------------------------------------

/// Wrap page `content` in the shared dark, mobile-first HTML shell.
fn page(title: &str, heading: &str, content: &str) -> String {
    format!(
        "<!doctype html><html lang=\"en\"><head>\
<meta charset=\"utf-8\">\
<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
<meta name=\"robots\" content=\"noindex, nofollow\">\
<title>{title}</title>\
<style>{CSS}</style>\
</head><body>\
<header><h1>{heading}</h1></header>\
<main>{content}</main>\
<script>{LAZY_JS}</script>\
</body></html>"
    )
}

/// Inline stylesheet — self-contained so the pages work with no external assets
/// (important behind a tunnel with a strict origin).
///
/// The `aspect-ratio` on the grid cells is load-bearing, not decoration: it
/// gives every card its full height *before* its image exists, so the page has
/// a real scroll height and deferred loading has somewhere to defer to.
const CSS: &str = "\
:root{color-scheme:dark}\
*{box-sizing:border-box}\
body{margin:0;background:#101014;color:#eee;font:16px/1.5 -apple-system,BlinkMacSystemFont,'Segoe UI',Roboto,sans-serif}\
header{padding:24px 20px 8px;text-align:center}\
h1{margin:0;font-size:1.6rem;letter-spacing:.5px}\
h2{margin:32px 0 4px;font-size:1.2rem}\
main{max-width:900px;margin:0 auto;padding:12px 16px 48px}\
.sub{color:#9a9aa6;margin:4px 0 16px;text-align:center}\
.empty{color:#9a9aa6;text-align:center;margin-top:48px}\
.grid{display:grid;grid-template-columns:repeat(auto-fill,minmax(150px,1fr));gap:12px}\
.grid.shots{grid-template-columns:repeat(auto-fill,minmax(110px,1fr))}\
.card,.shot{display:block;aspect-ratio:1;border-radius:12px;overflow:hidden;background:#1c1c24;box-shadow:0 1px 4px rgba(0,0,0,.4)}\
.card img,.shot img{width:100%;height:100%;object-fit:cover;display:block;opacity:0;transition:opacity .25s}\
.card img.on,.shot img.on{opacity:1}\
.hero{border-radius:14px;overflow:hidden;background:#1c1c24;margin:8px 0}\
.hero img{width:100%;height:auto;display:block}\
.actions{text-align:center;margin:16px 0 8px}\
.btn{display:inline-block;background:#0078d2;color:#fff;text-decoration:none;font-weight:600;padding:14px 28px;border-radius:12px}\
.btn:active{background:#0063ad}\
.back{color:#8ab4ff;text-decoration:none}\
";

/// Deferred image loading. Grid images ship with `data-src` and no `src`, so a
/// 200-session index costs one small HTML document instead of hundreds of
/// megabytes; an `IntersectionObserver` promotes each one as it nears the
/// viewport, and images fade in as they arrive.
///
/// (`loading=\"lazy\"` alone was not enough: the cards had no intrinsic height,
/// so every one of them sat inside the first viewport and the browser fetched
/// the lot. The CSS reserves the space; this decides when to fetch.)
const LAZY_JS: &str = "\
(function(){\
  function show(img){img.classList.add('on');}\
  function load(img){\
    var src=img.getAttribute('data-src');\
    if(!src)return;\
    img.removeAttribute('data-src');\
    img.addEventListener('load',function(){show(img);});\
    img.src=src;\
    if(img.complete)show(img);\
  }\
  var deferred=[].slice.call(document.querySelectorAll('img[data-src]'));\
  [].slice.call(document.querySelectorAll('img[src]')).forEach(show);\
  if(!('IntersectionObserver' in window)){deferred.forEach(load);return;}\
  var io=new IntersectionObserver(function(entries){\
    entries.forEach(function(e){\
      if(e.isIntersecting){io.unobserve(e.target);load(e.target);}\
    });\
  },{rootMargin:'400px 0px'});\
  deferred.forEach(function(img){io.observe(img);});\
})();\
";

/// Client-side share handler. On phones (iOS Safari, Android Chrome) the plain
/// `Content-Disposition: attachment` link only offers \"save to Files\" — never
/// the Photos app. The Web Share API hands the image to the native share sheet,
/// which *does* offer \"Save Image\" → Photos. We warm the blob on touch so
/// `navigator.share()` fires inside the tap's user-activation window, and fall
/// back to the ordinary download link on desktop or if sharing is unavailable.
const SHARE_JS: &str = "\
(function(){\
  if(!navigator.canShare||!navigator.share)return;\
  try{if(!navigator.canShare({files:[new File([new Blob()],'x.jpg',{type:'image/jpeg'})]}))return;}catch(e){return;}\
  var cache={};\
  function prime(a){\
    if(!cache[a.dataset.img]){\
      cache[a.dataset.img]=fetch(a.dataset.img).then(function(r){return r.blob();}).then(function(b){\
        return new File([b],a.dataset.name,{type:b.type||'image/jpeg'});\
      });\
    }\
    return cache[a.dataset.img];\
  }\
  document.querySelectorAll('a[data-share]').forEach(function(a){\
    a.addEventListener('touchstart',function(){prime(a);},{passive:true});\
    a.addEventListener('click',function(ev){\
      ev.preventDefault();\
      prime(a).then(function(file){\
        if(!navigator.canShare({files:[file]}))throw 0;\
        return navigator.share({files:[file]});\
      }).catch(function(err){\
        if(err&&err.name==='AbortError')return;\
        window.location.href=a.getAttribute('href');\
      });\
    });\
  });\
})();\
";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_valid_ids_and_files() {
        assert!(valid_id("photobooth-1785698079"));
        assert_eq!(parse_id("photobooth-42"), Some(42));
        assert!(valid_file("composite.jpg"));
        assert!(valid_file("shot-3.jpg"));
        assert_eq!(shot_index("shot-3.jpg"), Some(3));
    }

    #[test]
    fn rejects_traversal_and_junk() {
        assert!(!valid_id(".."));
        assert!(!valid_id("photobooth-"));
        assert!(!valid_id("photobooth-1/../.."));
        assert!(!valid_id("photobooth-abc"));
        assert!(!valid_file("../../Cargo.toml"));
        assert!(!valid_file("composite.png"));
        assert!(!valid_file("shot-.jpg"));
        assert!(!valid_file("shot-x.jpg"));
        assert!(!valid_file("boomerang-.gif"));
        assert!(!valid_file("boomerang-x.gif"));
    }

    #[test]
    fn numbers_boomerang_takes() {
        // A repeat run puts every take in one session directory.
        assert_eq!(boomerang_index("boomerang.gif"), Some(1));
        assert_eq!(boomerang_index("boomerang-3.gif"), Some(3));
        assert!(valid_file("boomerang.gif"));
        assert!(valid_file("boomerang-5.gif"));
    }

    #[test]
    fn orders_sessions_newest_first() {
        let got = order_newest_first(vec![
            "photobooth-100".into(),
            "not-a-session".into(),
            "photobooth-300".into(),
            "photobooth-200".into(),
        ]);
        assert_eq!(
            got,
            vec!["photobooth-300", "photobooth-200", "photobooth-100"]
        );
    }

    #[test]
    fn download_names_are_friendly() {
        assert_eq!(
            download_name("photobooth-7", "composite.jpg"),
            "photobooth-7.jpg"
        );
        assert_eq!(
            download_name("photobooth-7", "shot-2.jpg"),
            "photobooth-7-shot-2.jpg"
        );
        assert_eq!(
            download_name("photobooth-7", "boomerang.gif"),
            "photobooth-7.gif"
        );
        assert_eq!(
            download_name("photobooth-7", "boomerang-3.gif"),
            "photobooth-7-3.gif"
        );
    }

    #[test]
    fn conditional_requests_match_etags() {
        assert!(matches_etag(Some("\"abc\""), "\"abc\""));
        // Lists, weak tags and the wildcard all count as a hit.
        assert!(matches_etag(Some("\"xyz\", \"abc\""), "\"abc\""));
        assert!(matches_etag(Some("W/\"abc\""), "\"abc\""));
        assert!(matches_etag(Some("*"), "\"abc\""));
        // A stale or absent validator must re-send the body.
        assert!(!matches_etag(Some("\"old\""), "\"abc\""));
        assert!(!matches_etag(None, "\"abc\""));
    }

    #[test]
    fn reads_dimensions_from_a_gif_header() {
        let bytes = crate::animation::encode_boomerang(
            &[image::RgbaImage::new(64, 48), image::RgbaImage::new(64, 48)],
            60,
            480,
        )
        .unwrap();
        assert_eq!(gif_size(&bytes[..10]), Some((64, 48)));
        assert_eq!(gif_size(b"not a gif!"), None);
    }

    #[test]
    fn shrinks_a_gif_to_the_thumbnail_size() {
        let frames: Vec<_> = (0..3)
            .map(|i| image::RgbaImage::from_pixel(1280, 720, image::Rgba([i * 60, 30, 30, 255])))
            .collect();
        let full = crate::animation::encode_boomerang(&frames, 60, 1280).unwrap();
        let small = shrink_gif(&full, 360).unwrap();
        assert_eq!(gif_size(&small[..10]), Some((360, 203)));
        assert!(
            small.len() < full.len(),
            "thumbnail should be smaller: {} vs {}",
            small.len(),
            full.len()
        );
    }

    /// Frame-dropping has to stay quality-neutral: halve a fast GIF, leave a
    /// slow one alone rather than turning it into a slideshow.
    #[test]
    fn drops_frames_only_from_fast_gifs() {
        let frame = |ms: u32| {
            vec![Frame::from_parts(
                image::RgbaImage::new(8, 8),
                0,
                0,
                Delay::from_numer_denom_ms(ms, 1),
            )]
        };
        assert_eq!(thumb_stride(&frame(60)), 2);
        assert_eq!(thumb_stride(&frame(GIF_THUMB_MAX_DELAY_MS / 2)), 2);
        assert_eq!(thumb_stride(&frame(GIF_THUMB_MAX_DELAY_MS / 2 + 1)), 1);
        assert_eq!(thumb_stride(&frame(120)), 1);
        assert_eq!(thumb_stride(&[]), 1);
    }
}

