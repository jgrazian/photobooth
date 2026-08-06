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
//! serialise behind one connection, and gallery thumbnails are generated once
//! and cached in memory so the index page stays light. Expose it to the internet
//! with a Cloudflare tunnel pointed at the local port (see the README).
//!
//! Routes:
//!   * `GET /`               — gallery index (every session, newest first)
//!   * `GET /s/<id>`         — one session: collage + individual shots
//!   * `GET /img/<id>/<f>`   — full-resolution image bytes, shown inline
//!   * `GET /thumb/<id>/<f>` — a small cached thumbnail, for the grids
//!   * `GET /dl/<id>/<f>`    — image bytes as a download (attachment)
//!
//! `<id>` and `<f>` are whitelisted (`photobooth-<digits>` and
//! `composite.jpg` / `shot-<n>.jpg`), so no request can escape the captures dir.

use std::collections::HashMap;
use std::fs;
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;

use image::imageops::FilterType;
use tiny_http::{Header, Method, Request, Response, Server};

/// The response type every handler returns (both HTML and image bodies fit).
type Resp = Response<Cursor<Vec<u8>>>;

/// Longest side of a generated gallery thumbnail, in pixels.
const THUMB_MAX: u32 = 480;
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

/// Serves the gallery off `dir`, with an in-memory thumbnail cache. Shared
/// across all worker threads behind an `Arc`.
struct Gallery {
    dir: PathBuf,
    /// `"<id>/<file>"` → encoded thumbnail JPEG. Generated lazily, once per
    /// process; images never change once written, so entries never invalidate.
    thumbs: Mutex<HashMap<String, Arc<Vec<u8>>>>,
}

impl Gallery {
    fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            thumbs: Mutex::new(HashMap::new()),
        }
    }

    /// Route one request and send the response.
    fn handle(&self, request: Request) {
        let resp = self.route(request.method(), request.url());
        let _ = request.respond(resp);
    }

    /// Map a (method, url) pair to a response.
    fn route(&self, method: &Method, url: &str) -> Resp {
        if *method != Method::Get {
            return text(405, "Method not allowed");
        }
        // Drop any query string, then split into non-empty path segments.
        let path = url.split('?').next().unwrap_or("");
        let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        match segs.as_slice() {
            [] => self.gallery_page(),
            ["s", id] => self.session_page(id),
            ["img", id, file] => self.serve_image(id, file, false),
            ["dl", id, file] => self.serve_image(id, file, true),
            ["thumb", id, file] => self.serve_thumb(id, file),
            _ => text(404, "Not found"),
        }
    }

    // --- Pages -------------------------------------------------------------

    /// The gallery index: a grid of every session's primary media, newest first.
    /// Boomerangs show the animated GIF; photos show a static thumbnail.
    fn gallery_page(&self) -> Resp {
        let ids = self.session_ids();
        let content = if ids.is_empty() {
            "<p class=\"empty\">No photos yet — strike a pose at the booth!</p>".to_string()
        } else {
            let cards: String = ids
                .iter()
                .map(|id| {
                    // Animated GIFs are served whole (a thumbnail would freeze
                    // them); JPEGs get the lightweight thumbnail.
                    let media = self.session_media(id).unwrap_or("composite.jpg");
                    let src = if media.ends_with(".gif") {
                        format!("/img/{id}/{media}")
                    } else {
                        format!("/thumb/{id}/{media}")
                    };
                    format!(
                        "<a class=\"card\" href=\"/s/{id}\">\
                           <img loading=\"lazy\" src=\"{src}\" alt=\"\">\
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
        let is_gif = media.ends_with(".gif");
        let (noun, download_label) = if is_gif {
            ("boomerang", "⬇ Download boomerang")
        } else {
            ("collage", "⬇ Download collage")
        };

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
                           <img loading=\"lazy\" src=\"/thumb/{id}/{f}\" alt=\"photo\">\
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
        let content = format!(
            "<p><a class=\"back\" href=\"/\">← All photos</a></p>\
             <div class=\"hero\"><img src=\"/img/{id}/{media}\" alt=\"your {noun}\"></div>\
             <div class=\"actions\">\
               <a class=\"btn\" data-share data-img=\"/img/{id}/{media}\" \
                  data-name=\"{dl_name}\" href=\"/dl/{id}/{media}\">{download_label}</a>\
             </div>\
             {shots_section}\
             <script>{SHARE_JS}</script>"
        );
        html(&page("Your Photos", "Your Photos", &content))
    }

    // --- Image serving -----------------------------------------------------

    /// Serve `<dir>/<id>/<file>` as JPEG. When `download` is set, mark it as an
    /// attachment with a friendly filename so phones save rather than preview it.
    fn serve_image(&self, id: &str, file: &str, download: bool) -> Resp {
        if !valid_id(id) || !valid_file(file) {
            return text(404, "Not found");
        }
        let Ok(bytes) = fs::read(self.dir.join(id).join(file)) else {
            return text(404, "Not found");
        };
        let mut resp = Response::from_data(bytes)
            .with_header(header("Content-Type", content_type(file)))
            .with_header(immutable());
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
    fn serve_thumb(&self, id: &str, file: &str) -> Resp {
        if !valid_id(id) || !valid_file(file) {
            return text(404, "Not found");
        }
        match self.thumbnail(id, file) {
            Some(bytes) => Response::from_data((*bytes).clone())
                .with_header(header("Content-Type", "image/jpeg"))
                .with_header(immutable()),
            None => text(404, "Not found"),
        }
    }

    /// Return the cached thumbnail JPEG for `<id>/<file>`, generating and
    /// caching it on first request. `None` if the source can't be read/decoded.
    fn thumbnail(&self, id: &str, file: &str) -> Option<Arc<Vec<u8>>> {
        let key = format!("{id}/{file}");
        if let Some(hit) = self.thumbs.lock().unwrap().get(&key) {
            return Some(Arc::clone(hit));
        }
        let img = image::open(self.dir.join(id).join(file)).ok()?;
        let thumb = img
            .resize(THUMB_MAX, THUMB_MAX, FilterType::Triangle)
            .to_rgb8();
        let mut buf = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 80)
            .encode_image(&thumb)
            .ok()?;
        let arc = Arc::new(buf);
        self.thumbs.lock().unwrap().insert(key, Arc::clone(&arc));
        Some(arc)
    }

    // --- captures/ scanning ------------------------------------------------

    /// The primary display/download file for a session: the collage, else the
    /// boomerang GIF, else `None` (the session isn't finished / has neither).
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
        let Ok(entries) = fs::read_dir(self.dir.join(id)) else {
            return Vec::new();
        };
        let mut shots: Vec<(u32, String)> = entries
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter_map(|name| shot_index(&name).map(|i| (i, name)))
            .collect();
        shots.sort_by_key(|(i, _)| *i);
        shots.into_iter().map(|(_, n)| n).collect()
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

/// Servable filenames: the collage, the boomerang GIF, or a numbered shot.
/// Rejects anything else.
fn valid_file(file: &str) -> bool {
    file == "composite.jpg" || file == "boomerang.gif" || shot_index(file).is_some()
}

/// The `<n>` in `shot-<n>.jpg`, if `file` is one.
fn shot_index(file: &str) -> Option<u32> {
    file.strip_prefix("shot-")?
        .strip_suffix(".jpg")?
        .parse()
        .ok()
}

/// Friendly download filename: `<id>.jpg` for the collage, `<id>.gif` for the
/// boomerang, `<id>-shot-<n>.jpg` for a single shot.
fn download_name(id: &str, file: &str) -> String {
    match file {
        "composite.jpg" => format!("{id}.jpg"),
        "boomerang.gif" => format!("{id}.gif"),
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

// --- Response + HTML helpers ------------------------------------------------

fn header(key: &str, value: &str) -> Header {
    // Static keys and ASCII values only; the unwrap can't fire in practice.
    Header::from_bytes(key.as_bytes(), value.as_bytes()).expect("valid header")
}

/// Long-lived cache header for images: a session id is unique and its files
/// never change, so guests' phones can cache them forever.
fn immutable() -> Header {
    header("Cache-Control", "public, max-age=31536000, immutable")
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
</body></html>"
    )
}

/// Inline stylesheet — self-contained so the pages work with no external assets
/// (important behind a tunnel with a strict origin).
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
.card,.shot{display:block;border-radius:12px;overflow:hidden;background:#1c1c24;box-shadow:0 1px 4px rgba(0,0,0,.4)}\
.card img,.shot img{width:100%;height:100%;object-fit:cover;display:block}\
.hero{border-radius:14px;overflow:hidden;background:#1c1c24;margin:8px 0}\
.hero img{width:100%;display:block}\
.actions{text-align:center;margin:16px 0 8px}\
.btn{display:inline-block;background:#0078d2;color:#fff;text-decoration:none;font-weight:600;padding:14px 28px;border-radius:12px}\
.btn:active{background:#0063ad}\
.back{color:#8ab4ff;text-decoration:none}\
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
    }
}
