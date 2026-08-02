//! Embedded HTTP server for **QR-code photo distribution**.
//!
//! When a session finishes, the booth shows a QR code (see `qr.rs`) that points
//! at `<public_url>/s/<session-id>`. Guests scan it to reach a mobile web page
//! where they can download their collage and individual shots, and browse every
//! collage made at the party.
//!
//! The booth *is* the web server: this module runs a blocking [`tiny_http`]
//! server on a background thread and serves straight off the `captures/`
//! directory that `composite.rs` writes into — no shared state with the UI
//! thread. Expose it to the internet with a Cloudflare tunnel pointed at the
//! local port (see the README); `public_url` in the config must match the
//! tunnel hostname so the QR codes resolve.
//!
//! Routes:
//!   * `GET /`               — gallery index (every session, newest first)
//!   * `GET /s/<id>`         — one session: collage + individual shots
//!   * `GET /img/<id>/<f>`   — image bytes, shown inline
//!   * `GET /dl/<id>/<f>`    — image bytes as a download (attachment)
//!
//! `<id>` and `<f>` are whitelisted (`photobooth-<digits>` and
//! `composite.jpg` / `shot-<n>.jpg`), so no request can escape `captures/`.

use std::fs;
use std::io::Cursor;
use std::path::PathBuf;
use std::thread;

use tiny_http::{Header, Method, Request, Response, Server};

/// The response type every handler returns (both HTML and image bodies fit).
type Resp = Response<Cursor<Vec<u8>>>;

/// Capture root — the same directory `composite.rs` saves sessions to
/// (`PHOTOBOOTH_CAPTURES_DIR`, default `./captures`).
fn captures_dir() -> PathBuf {
    crate::composite::captures_root()
}

/// Port the gallery listens on. `PHOTOBOOTH_HTTP_PORT` (config `http_port`),
/// defaulting to 8080 — point the Cloudflare tunnel at this.
pub const DEFAULT_PORT: u16 = 8080;

pub fn http_port() -> u16 {
    std::env::var("PHOTOBOOTH_HTTP_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_PORT)
}

/// Start the HTTP server on `port` on a background daemon thread. Binding
/// failures are logged (they don't take the booth down — the app still captures
/// photos, they just aren't web-served).
pub fn spawn(port: u16) {
    thread::spawn(move || {
        let addr = format!("0.0.0.0:{port}");
        let server = match Server::http(&addr) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("[server] could not bind {addr}: {e}");
                return;
            }
        };
        eprintln!("[server] gallery listening on http://{addr}");
        loop {
            match server.recv() {
                Ok(request) => handle(request),
                Err(e) => {
                    eprintln!("[server] recv error: {e}");
                    break;
                }
            }
        }
    });
}

/// Route one request and send the response.
fn handle(request: Request) {
    let resp = route(request.method(), request.url());
    let _ = request.respond(resp);
}

/// Map an (method, url) pair to a response.
fn route(method: &Method, url: &str) -> Resp {
    if *method != Method::Get {
        return text(405, "Method not allowed");
    }
    // Drop any query string, then split into non-empty path segments.
    let path = url.split('?').next().unwrap_or("");
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    match segs.as_slice() {
        [] => gallery_page(),
        ["s", id] => session_page(id),
        ["img", id, file] => serve_image(id, file, false),
        ["dl", id, file] => serve_image(id, file, true),
        _ => text(404, "Not found"),
    }
}

// --- Pages -----------------------------------------------------------------

/// The gallery index: a thumbnail grid of every session's collage, newest first.
fn gallery_page() -> Resp {
    let ids = session_ids();
    let content = if ids.is_empty() {
        "<p class=\"empty\">No photos yet — strike a pose at the booth!</p>".to_string()
    } else {
        let cards: String = ids
            .iter()
            .map(|id| {
                format!(
                    "<a class=\"card\" href=\"/s/{id}\">\
                       <img loading=\"lazy\" src=\"/img/{id}/composite.jpg\" alt=\"collage\">\
                     </a>"
                )
            })
            .collect();
        let n = ids.len();
        format!(
            "<p class=\"sub\">{n} collage{} from the party</p><div class=\"grid\">{cards}</div>",
            if n == 1 { "" } else { "s" }
        )
    };
    html(&page("Photo Booth Gallery", "Photo Booth", &content))
}

/// One session: the collage large with a download button, then the individual
/// shots (each a download link).
fn session_page(id: &str) -> Resp {
    if !valid_id(id) || !captures_dir().join(id).join("composite.jpg").is_file() {
        return text(404, "Not found");
    }

    let shots = session_shots(id);
    let shots_section = if shots.is_empty() {
        String::new()
    } else {
        let items: String = shots
            .iter()
            .map(|f| {
                format!(
                    "<a class=\"shot\" href=\"/dl/{id}/{f}\">\
                       <img loading=\"lazy\" src=\"/img/{id}/{f}\" alt=\"photo\">\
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

    let content = format!(
        "<p><a class=\"back\" href=\"/\">← All photos</a></p>\
         <div class=\"hero\"><img src=\"/img/{id}/composite.jpg\" alt=\"your collage\"></div>\
         <div class=\"actions\"><a class=\"btn\" href=\"/dl/{id}/composite.jpg\">⬇ Download collage</a></div>\
         {shots_section}"
    );
    html(&page("Your Photos", "Your Photos", &content))
}

/// Serve `captures/<id>/<file>` as JPEG. When `download` is set, mark it as an
/// attachment with a friendly filename so phones save rather than preview it.
fn serve_image(id: &str, file: &str, download: bool) -> Resp {
    if !valid_id(id) || !valid_file(file) {
        return text(404, "Not found");
    }
    let path = captures_dir().join(id).join(file);
    let Ok(bytes) = fs::read(&path) else {
        return text(404, "Not found");
    };
    let mut resp = Response::from_data(bytes).with_header(header("Content-Type", "image/jpeg"));
    if download {
        let name = download_name(id, file);
        resp = resp.with_header(header(
            "Content-Disposition",
            &format!("attachment; filename=\"{name}\""),
        ));
    }
    resp
}

// --- captures/ scanning ----------------------------------------------------

/// All session ids that have a finished collage, newest first.
fn session_ids() -> Vec<String> {
    let Ok(entries) = fs::read_dir(captures_dir()) else {
        return Vec::new();
    };
    let names = entries
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| captures_dir().join(name).join("composite.jpg").is_file())
        .collect();
    order_newest_first(names)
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

/// The `shot-<n>.jpg` files for a session, in shot order.
fn session_shots(id: &str) -> Vec<String> {
    let Ok(entries) = fs::read_dir(captures_dir().join(id)) else {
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

/// Servable filenames: the collage, or a numbered shot. Rejects anything else.
fn valid_file(file: &str) -> bool {
    file == "composite.jpg" || shot_index(file).is_some()
}

/// The `<n>` in `shot-<n>.jpg`, if `file` is one.
fn shot_index(file: &str) -> Option<u32> {
    file.strip_prefix("shot-")?.strip_suffix(".jpg")?.parse().ok()
}

/// Friendly download filename: `<id>.jpg` for the collage, `<id>-shot-<n>.jpg`
/// for a single shot.
fn download_name(id: &str, file: &str) -> String {
    if file == "composite.jpg" {
        format!("{id}.jpg")
    } else {
        format!("{id}-{file}")
    }
}

// --- Response + HTML helpers ------------------------------------------------

fn header(key: &str, value: &str) -> Header {
    // Static keys and ASCII values only; the unwrap can't fire in practice.
    Header::from_bytes(key.as_bytes(), value.as_bytes()).expect("valid header")
}

fn html(body: &str) -> Resp {
    Response::from_data(body.as_bytes().to_vec())
        .with_header(header("Content-Type", "text/html; charset=utf-8"))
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
        assert_eq!(got, vec!["photobooth-300", "photobooth-200", "photobooth-100"]);
    }

    #[test]
    fn download_names_are_friendly() {
        assert_eq!(download_name("photobooth-7", "composite.jpg"), "photobooth-7.jpg");
        assert_eq!(download_name("photobooth-7", "shot-2.jpg"), "photobooth-7-shot-2.jpg");
    }
}
