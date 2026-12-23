# Photobooth

A touchscreen photobooth that drives a tethered Nikon (or other gPhoto2-supported)
camera: live preview, a 3-2-1 countdown, then either a photo composite or an
animated **boomerang GIF** — the guest downloads it by **scanning a QR code**.

Built with [`gphoto2`](https://crates.io/crates/gphoto2),
[`egui`](https://github.com/emilk/egui)/`eframe`, `image`, `tiny_http`, `qrcode`,
and `clap`.

## Flow

1. **Take Photo** → live preview with a big 3-2-1 countdown overlay.
2. The camera autofocuses and captures — repeated for the chosen shot count.
3. The shots are composited into a single grid image, saved to `./captures/`.
4. The finished screen shows the result plus a **Download your photo!** button,
   which opens a full-screen **QR code** (with the URL spelled out underneath,
   and **Back to photobooth** to return). The guest scans it to open a mobile
   web page where they download their collage and individual shots — and can
   browse everything made at the party. **Take New Photo** resets for the
   next guest.

### Boomerang (GIF) mode

The round settings button (top-right, shown when idle) opens a picker with a
**Mode** row: **Photos** or **Boomerang**. In boomerang mode a single countdown
is followed by a short burst of live-preview frames, looped forward-and-back into
a seamless animated GIF (`boomerang.gif`) that plays on the finished screen and
in the web gallery. Everything else — the QR code, downloads, the gallery — works
the same; boomerang sessions just serve a GIF instead of a JPEG collage.

Frames come from the **live-preview stream**, not full captures: a tethered DSLR
shot is ~1 s each (mirror + shutter + USB download), so 16 full-res frames would
take ~16 s — far too slow for motion. The preview streams at ~15-25 fps, and its
native resolution is usually well above the GIF cap, so the quality lever is
`boomerang.resolution` (raising it keeps more liveview detail, up to whatever your
camera's liveview outputs). Tune the feel under the `boomerang` key:

| `boomerang.` key | Default | What it does                                              |
| ---------------- | ------- | --------------------------------------------------------- |
| `frames`         | `16`    | frames recorded before ping-ponging                       |
| `interval_ms`    | `0`     | delay between grabs; raise it to spread capture over a longer window (more motion per frame) |
| `frame_delay_ms` | `60`    | playback speed per frame (~16 fps) of the GIF + on-screen loop |
| `resolution`     | `480`   | GIF longest side in px; capped by the camera's liveview   |

Capture rate and playback rate are independent: if you slow capture with
`interval_ms`, raise `frame_delay_ms` to match if you want the loop to play at
natural speed rather than sped up.

#### Repeat runs (3× / 5×)

Next to the green take button, boomerang mode adds **Repeat** buttons — **3×**
and **5×** — that record that many boomerangs back-to-back without anyone having
to reach for the button between takes. A "Take N of M" badge tracks the run.

All the takes of a run land in **one session directory** (`boomerang.gif`,
`boomerang-2.gif`, …), so the single QR code at the end covers the whole set:
the guest scans once and their session page lists every take with its own
download button. Photo mode has no repeat buttons — its shot count already fills
that role.

### Autofocus timing

Autofocus runs at two points in every session: once after a short settle pause at
the start, and again immediately before each shutter release (photos) or before
recording starts (boomerangs). That last one matters — the countdown is exactly
when people move into their final pose, so a focus lock taken before it is
usually stale.

The settle pause (`focus.settle_ms`, default `2000`) is live preview and nothing
else: no countdown, no badge. Guests lean *in* to tap the button and then step
*back* to pose, so focusing the instant a session starts locks onto the wrong
distance — and because the AF drive blocks, the preview freezes on a close-up
face right when people are trying to frame themselves. Set it to `0` to focus
immediately.

## Photo distribution (QR + web gallery)

The booth *is* the web server. It runs a small HTTP server (see `src/server.rs`)
on a background thread that serves straight off the `./captures/` directory:

| Route             | Page                                                          |
| ----------------- | ------------------------------------------------------------- |
| `/`               | Gallery: every session (photo or boomerang), newest first.    |
| `/s/<id>`         | One session: the collage/GIF(s) + any shots, with downloads.  |
| `/img/<id>/<f>`   | Image bytes, shown inline.                                     |
| `/thumb/<id>/<f>` | A small cached thumbnail, for the gallery grids.              |
| `/dl/<id>/<f>`    | Image bytes as a download (attachment).                       |

The QR behind the finished screen's **Download your photo!** button encodes
`<public_url>/s/<session-id>`.

### Keeping a party-sized gallery fast

The raw media is far too heavy to put on one page — a 720p boomerang is 2-4 MB,
so an index of 200 sessions would be hundreds of megabytes over venue wi-fi.
Three things keep it usable, and they compound:

- **Thumbnails.** `/thumb/` re-encodes stills small and boomerangs as *smaller
  animated GIFs* (360 px longest side, and half the frames when the source plays
  fast enough to spare them, with delays stretched so playback speed is
  unchanged). That's typically **3-7× smaller** per card. Thumbnails are cached
  on disk under `./captures/.thumbs/` so they survive a restart, and a background
  thread pre-generates them — including for sessions shot while the booth runs.
- **Deferred loading.** Grid cards reserve their space in CSS and fetch their
  image only once scrolled near, so opening the index costs one small HTML
  document rather than every thumbnail at once.
- **Conditional requests.** Every image carries an `ETag`, so a reload answers
  `304 Not Modified` with no body instead of re-sending the bytes.

To force every thumbnail to regenerate (e.g. after changing the sizes in
`server.rs`), delete `./captures/.thumbs/` — or bump `THUMB_VERSION`, which
changes the cache filenames and the `ETag`s together.

> **Open gallery:** anyone with the URL can browse all of the party's photos —
> there's no per-guest authentication. That's intended for a shared event.

### Exposing it with a Cloudflare tunnel

The server listens locally (default port `8080`). To make the QR codes work on
guests' phones, put it on the public internet with a
[Cloudflare tunnel](https://developers.cloudflare.com/cloudflare-one/connections/connect-networks/)
pointed at that port, and set `public_url` to the tunnel's hostname so the QR
codes resolve.

Quick tunnel (throwaway `*.trycloudflare.com` URL, changes each run):

```sh
cloudflared tunnel --url http://localhost:8080
# → https://random-words.trycloudflare.com   ← use this as public_url
```

For a stable hostname at a real event, use a
[named tunnel](https://developers.cloudflare.com/cloudflare-one/connections/connect-networks/get-started/create-remote-tunnel/)
with your own domain instead. Either way the app doesn't manage `cloudflared` —
run it separately and point `public_url` at whatever hostname it gives you.

| Config key   | Default                   | Purpose                                             |
| ------------ | ------------------------- | --------------------------------------------------- |
| `public_url` | `http://localhost:<port>` | Base URL the QR codes point at — your tunnel hostname. Leave it unset and the app warns at startup (QR codes would point at localhost, which phones can't reach). |
| `http_port`  | `8080`                    | Port the gallery server listens on (aim the tunnel here). |

## Requirements

- Rust (edition 2024).
- A camera supported by libgphoto2, connected over USB and powered on.
- System libraries. On Fedora:

  ```sh
  sudo dnf install libgphoto2-devel clang-devel libxkbcommon-devel
  ```

  (`libgphoto2-devel` for the camera, `clang-devel` for the `-sys` bindgen step,
  `libxkbcommon-devel` for the window.)

## Configuration

All configuration lives in a single **`photobooth.yaml`** file — there are no
environment variables. The app loads `photobooth.yaml` from the current
directory automatically, or you can point at any file with `--config`/`-c`:

```sh
cargo run --release -- --config /etc/photobooth/photobooth.yaml
```

Copy [`photobooth.example.yaml`](photobooth.example.yaml) to `photobooth.yaml`
and edit it. Omit any key to keep its default. A missing default file is fine
(built-in defaults are used); a file you name explicitly that doesn't exist is a
hard error, as is an invalid file or an unknown key — so typos surface loudly
instead of being ignored.

```yaml
public_url: https://booth.example.com   # your Cloudflare tunnel hostname
http_port: 8080
captures_dir: ./captures                # where sessions are saved + served
fullscreen: true
debug: false                            # dump the gPhoto2 config tree at startup
webcam: false                           # force the Mac webcam (dev/testing)
composite:
  panel_width: 1000                     # per-shot width in the grid (pixels)
  inner_border: 24                      # gap between photos
  outer_border: 100                     # edge border (holds the caption)
  banner_box: 400                       # box the banner graphic fits in
  background: [250, 250, 250]           # RGB "paper" colour
banner:
  image: /path/to/banner.png            # graphic on the collage (omitted ⇒ none)
  text: "Joey's Wedding"                # top-border caption (omitted ⇒ none)
  font_size: 80
  bottom_text: "August 5, 2026"         # bottom-border caption (omitted ⇒ none)
  bottom_font_size: 60                  # defaults to font_size
```

## Running

```sh
cargo run --release
```

For an event, set `public_url` in `photobooth.yaml` (so QR codes resolve on
guests' phones) and run a Cloudflare tunnel pointed at the same port alongside
the booth:

```sh
# terminal 1 — the booth
cargo run --release
# terminal 2 — the tunnel
cloudflared tunnel --url http://localhost:8080
```

If `public_url` is unset the booth still runs, but it warns at startup that QR
codes point at localhost (which guests can't reach).

Set `debug: true` to print the camera's full gPhoto2 config tree at
startup (useful for finding capture/autofocus key names on a given body).

### Webcam fallback (testing)

If no DSLR is detected at startup, the app falls back to the Mac's built-in
webcam (via AVFoundation) so you can exercise the full flow — preview,
countdown, capture, composite, QR — without a camera attached. macOS will
prompt once for camera access; grant it to the terminal you launched from. Set
`webcam: true` in the config to skip the DSLR probe and use the webcam directly.
The fallback is macOS-only and intended for development, not the real booth.

## Composite layout

The finished image is a grid of the shots on a solid card with a white border.
The geometry is set under the `composite` key (all lengths in pixels of the
final image):

| `composite.` key | Default           | What it does                                      |
| ---------------- | ----------------- | ------------------------------------------------- |
| `panel_width`    | `1000`            | width each shot is scaled to in the grid          |
| `inner_border`   | `24`              | gap between adjacent photos                        |
| `outer_border`   | `100`             | border around the edge (the captions sit here)    |
| `banner_box`     | `400`             | box the banner graphic is scaled to fit           |
| `background`     | `[250, 250, 250]` | RGB "paper" colour behind the photos              |

Three optional banner overlays — all off by default — can be layered on top,
under the `banner` key:

| `banner.` key      | What it does                                                       |
| ------------------ | ------------------------------------------------------------------ |
| `image`            | path to a graphic overlaid on the bottom-left (omitted ⇒ no banner graphic) |
| `text`             | caption text, in black, centred along the top border (omitted/blank ⇒ no caption) |
| `font_size`        | top caption pixel size (default `80`)                              |
| `font`             | path to a `.ttf`/`.otf` font (default: bundled `assets/Tangerine-Regular.ttf`) |
| `bottom_text`      | caption centred along the *bottom* border (omitted/blank ⇒ no bottom caption) |
| `bottom_font_size` | bottom caption pixel size (default: `font_size`)                   |
| `bottom_font`      | bottom caption font (default: `font`, i.e. the bundled font unless overridden) |

The top and bottom captions are independent — set either, both, or neither.
Both are drawn inside the `outer_border` band, so widen that band if a caption
looks cramped. The banner graphic sits in the bottom-left corner, so a long
bottom caption can run into it; shrink `banner_box` or the caption if they
collide.

To preview the layout without a camera, render a template — black boxes in
place of the photos — to `./composite-template.jpg` (reads `composite` and
`banner` from your `photobooth.yaml`):

```sh
cargo run -- --template
```

## Notes

- On connect the camera is set, best-effort, to a small JPEG captured to internal
  RAM (faster transfers, no SD-card write). Full resolution is preserved in the
  saved composite.
- Autofocus is primed when a shoot begins and fired again right before each
  shutter release. It only works if the lens/body is in an AF mode.
- **Linux gotcha:** GNOME's `gvfs` auto-mounts cameras and locks the USB device.
  If the app reports "could not claim the USB device", run `gio mount -s gphoto2`
  (or `pkill -f gvfsd-gphoto2`) and hit **Retry**.
- Each session is saved to its own folder `./captures/photobooth-<timestamp>/`
  containing the original camera files (`shot-1.jpg` … `shot-4.jpg`) and the
  final `composite.jpg`. `./captures/` is git-ignored, but the web gallery serves
  every session in it — clear it out between events if you don't want old photos
  to carry over.
