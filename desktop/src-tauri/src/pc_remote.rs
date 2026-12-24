//! Phone → PC remote (the reverse of Lynko's phone mirroring).
//!
//! A phone browser opens the URL shown in Settings. The page receives a
//! low-rate MJPEG stream of the primary monitor and posts touch, trackpad,
//! scroll and keyboard input back. Everything runs on the LAN, directly
//! between this PC and the browser — no cloud, no pairing with the Android app
//! yet. The Android native client is a later phase of issue #43.
//!
//! Security model for this first slice: a random 128-bit token in the URL is
//! required on every route (page, stream and input). The server binds the LAN
//! interface while running and is stopped explicitly by the user. The URL is
//! shown as a QR code, so treat it like a temporary password while running.

use enigo::{Axis, Button, Coordinate, Direction, Enigo, Key, Keyboard, Mouse, Settings};
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::net::{IpAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tiny_http::{Header, Response, Server, StatusCode};

/// Source frame is downscaled to at most this width before JPEG encoding.
/// 1280 keeps text legible while holding at roughly 1–4 MB/s on Wi-Fi.
const STREAM_MAX_WIDTH: u32 = 1280;
const STREAM_QUALITY: u8 = 55;
const STREAM_FPS: u64 = 10;
const MAX_BODY: u64 = 64 * 1024;

#[derive(Debug, Clone, Serialize)]
pub struct PcRemoteInfo {
    /// URL for the phone browser. Includes the access token.
    pub url: String,
    pub port: u16,
}

struct Frame {
    seq: u64,
    jpeg: Arc<Vec<u8>>,
}

struct Rect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

struct Shared {
    token: String,
    stop: AtomicBool,
    rect: Rect,
    frame: Mutex<Frame>,
    frame_cv: Condvar,
    viewers: AtomicUsize,
    input: Mutex<Option<Enigo>>,
}

pub struct Running {
    shared: Arc<Shared>,
    info: PcRemoteInfo,
}

#[derive(Default)]
pub struct RemoteState {
    running: Mutex<Option<Running>>,
}

impl RemoteState {
    fn info(&self) -> Option<PcRemoteInfo> {
        self.running.lock().unwrap().as_ref().map(|r| r.info.clone())
    }
}

/// Primary monitor rect. Falls back to the first monitor if none reports
/// itself as primary (some mixed-DPI setups).
fn primary_monitor_rect(monitor: &xcap::Monitor) -> Result<Rect, String> {
    let w = monitor.width().map_err(|e| e.to_string())? as i32;
    let h = monitor.height().map_err(|e| e.to_string())? as i32;
    let x = monitor.x().map_err(|e| e.to_string())?;
    let y = monitor.y().map_err(|e| e.to_string())?;
    if w <= 0 || h <= 0 {
        return Err("monitor reported an empty size".into());
    }
    Ok(Rect { x, y, w, h })
}

fn pick_monitor() -> Result<xcap::Monitor, String> {
    let monitors = xcap::Monitor::all().map_err(|e| e.to_string())?;
    if monitors.is_empty() {
        return Err("no monitor found".into());
    }
    let primary = monitors
        .iter()
        .position(|m| m.is_primary().unwrap_or(false))
        .unwrap_or(0);
    Ok(monitors.into_iter().nth(primary).unwrap())
}

fn encode_frame(image: xcap::image::RgbaImage) -> Result<(Vec<u8>, u32, u32), String> {
    use xcap::image::{codecs::jpeg::JpegEncoder, imageops::FilterType, DynamicImage};

    let dynimg = DynamicImage::ImageRgba8(image);
    let scaled = if dynimg.width() > STREAM_MAX_WIDTH {
        let nh = ((dynimg.height() as u64 * STREAM_MAX_WIDTH as u64) / dynimg.width() as u64).max(1) as u32;
        dynimg.resize(STREAM_MAX_WIDTH, nh, FilterType::Triangle)
    } else {
        dynimg
    };
    let (w, h) = (scaled.width(), scaled.height());
    let rgb = scaled.to_rgb8();
    let mut out = Vec::new();
    let encoder = JpegEncoder::new_with_quality(&mut out, STREAM_QUALITY);
    rgb.write_with_encoder(encoder).map_err(|e| e.to_string())?;
    Ok((out, w, h))
}

fn capture_one() -> Result<(Vec<u8>, Rect), String> {
    let mon = pick_monitor()?;
    let rect = primary_monitor_rect(&mon)?;
    let img = mon.capture_image().map_err(|e| e.to_string())?;
    let (jpeg, _, _) = encode_frame(img)?;
    Ok((jpeg, rect))
}

fn non_loopback_lan_ip() -> Option<IpAddr> {
    // UDP connect only selects a local route; it sends no packet.
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("192.0.2.1:80").ok()?;
    let ip = sock.local_addr().ok()?.ip();
    if ip.is_loopback() || ip.is_unspecified() {
        None
    } else {
        Some(ip)
    }
}

/// Start the phone browser remote server. Reuses the running server if it is
/// already active, so tapping Start twice never leaks a second listener.
fn start_in(state: &Mutex<Option<Running>>) -> Result<PcRemoteInfo, String> {
    let mut guard = state.lock().unwrap();
    if let Some(r) = guard.as_ref() {
        return Ok(r.info.clone());
    }

    // Validate capture + primary monitor before binding a listener, so a
    // capture failure is reported as a start error instead of a dead page.
    let (first_jpeg, rect) = capture_one()?;
    let token = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
    let shared = Arc::new(Shared {
        token,
        stop: AtomicBool::new(false),
        rect,
        frame: Mutex::new(Frame {
            seq: 1,
            jpeg: Arc::new(first_jpeg),
        }),
        frame_cv: Condvar::new(),
        viewers: AtomicUsize::new(0),
        input: Mutex::new(None),
    });

    let server = Server::http("0.0.0.0:0").map_err(|e| e.to_string())?;
    let tiny_http::ListenAddr::IP(addr) = server.server_addr();
    let port = addr.port();
    let lan_ip = non_loopback_lan_ip().unwrap_or(IpAddr::from([127, 0, 0, 1]));
    let url = format!("http://{}:{}/?t={}", lan_ip, port, shared.token);
    let info = PcRemoteInfo { url, port };

    // Capture worker. It only grabs frames while someone is watching, so an
    // idle remote costs nothing.
    {
        let shared = Arc::clone(&shared);
        thread::Builder::new()
            .name("lynko-pc-remote-capture".into())
            .spawn(move || capture_loop(shared))
            .map_err(|e| e.to_string())?;
    }

    // HTTP accept loop. recv_timeout lets it notice Stop without needing a
    // dummy connection to wake the listening socket.
    {
        let shared = Arc::clone(&shared);
        thread::Builder::new()
            .name("lynko-pc-remote-http".into())
            .spawn(move || {
                while !shared.stop.load(Ordering::SeqCst) {
                    match server.recv_timeout(Duration::from_millis(150)) {
                        Ok(Some(req)) => {
                            let shared = Arc::clone(&shared);
                            // Each request gets its own thread: /stream blocks
                            // for the life of the viewer and must never hold up
                            // /input POSTs.
                            let _ = thread::Builder::new()
                                .name("lynko-pc-remote-req".into())
                                .spawn(move || handle_request(shared, req));
                        }
                        Ok(None) => {}
                        Err(_) => break,
                    }
                }
            })
            .map_err(|e| e.to_string())?;
    }

    *guard = Some(Running { shared, info: info.clone() });
    Ok(info)
}

/// Shared by the Tauri command and the e2e tests.
fn stop_in(state: &Mutex<Option<Running>>) {
    let running = state.lock().unwrap().take();
    if let Some(r) = running {
        r.shared.stop.store(true, Ordering::SeqCst);
        r.shared.frame_cv.notify_all();
    }
}

#[tauri::command]
pub fn pc_remote_start(state: tauri::State<'_, RemoteState>) -> Result<PcRemoteInfo, String> {
    start_in(&state.running)
}

#[tauri::command]
pub fn pc_remote_stop(state: tauri::State<'_, RemoteState>) -> Result<(), String> {
    stop_in(&state.running);
    Ok(())
}

#[tauri::command]
pub fn pc_remote_status(state: tauri::State<'_, RemoteState>) -> Option<PcRemoteInfo> {
    state.info()
}

fn capture_loop(shared: Arc<Shared>) {
    let interval = Duration::from_millis(1000 / STREAM_FPS);
    while !shared.stop.load(Ordering::SeqCst) {
        if shared.viewers.load(Ordering::SeqCst) == 0 {
            let slot = shared.frame.lock().unwrap();
            let _ = shared.frame_cv.wait_timeout(slot, Duration::from_millis(100)).unwrap();
            continue;
        }
        let started = Instant::now();
        match capture_one() {
            Ok((jpeg, _)) => {
                let mut slot = shared.frame.lock().unwrap();
                slot.seq += 1;
                slot.jpeg = Arc::new(jpeg);
                drop(slot);
                shared.frame_cv.notify_all();
            }
            Err(e) => {
                eprintln!("lynko pc-remote capture failed: {e}");
                thread::sleep(Duration::from_millis(500));
                continue;
            }
        }
        let spent = started.elapsed();
        if spent < interval {
            thread::sleep(interval - spent);
        }
    }
}

fn query_token(url: &str) -> Option<String> {
    let query = url.split_once('?')?.1;
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == "t").then(|| v.to_string())
    })
}

fn header(name: &str, value: &str) -> Header {
    Header::from_bytes(name.as_bytes(), value.as_bytes()).unwrap()
}

fn text_response(status: u16, body: &'static str, content_type: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    Response::from_data(body.as_bytes().to_vec())
        .with_status_code(StatusCode(status))
        .with_header(header("Content-Type", content_type))
        .with_header(header("Cache-Control", "no-store"))
}

fn handle_request(shared: Arc<Shared>, mut req: tiny_http::Request) {
    let url = req.url().to_string();
    let path = url.split('?').next().unwrap_or("");
    let token_ok = query_token(&url).as_deref() == Some(shared.token.as_str());

    if !token_ok {
        let _ = req.respond(text_response(403, "Forbidden", "text/plain; charset=utf-8"));
        return;
    }

    match (req.method(), path) {
        (tiny_http::Method::Get, "/") | (tiny_http::Method::Get, "/index.html") => {
            let body = PAGE_HTML.replace("__TOKEN__", &shared.token);
            let res = Response::from_data(body.into_bytes())
                .with_header(header("Content-Type", "text/html; charset=utf-8"))
                .with_header(header("Cache-Control", "no-store"))
                .with_header(header("X-Content-Type-Options", "nosniff"));
            let _ = req.respond(res);
        }
        (tiny_http::Method::Get, "/ping") => {
            let _ = req.respond(text_response(200, "ok", "text/plain; charset=utf-8"));
        }
        (tiny_http::Method::Get, "/stream") => {
            shared.viewers.fetch_add(1, Ordering::SeqCst);
            shared.frame_cv.notify_all();
            let reader = StreamReader::new(Arc::clone(&shared));
            let res = Response::new(
                StatusCode(200),
                vec![
                    header("Content-Type", "multipart/x-mixed-replace; boundary=lynkoframe"),
                    header("Cache-Control", "no-store, no-cache, must-revalidate"),
                    header("Pragma", "no-cache"),
                    header("Connection", "close"),
                ],
                reader,
                None,
                None,
            );
            let _ = req.respond(res);
        }
        (tiny_http::Method::Post, "/input") => {
            let mut body = String::new();
            let read = req.as_reader().take(MAX_BODY).read_to_string(&mut body);
            if read.is_err() {
                let _ = req.respond(text_response(400, "Bad input", "application/json"));
                return;
            }
            match apply_input(&shared, &body) {
                Ok(()) => {
                    let _ = req.respond(text_response(200, "{\"ok\":true}", "application/json"));
                }
                Err(e) => {
                    let _ = req.respond(Response::from_data(e.into_bytes()).with_status_code(StatusCode(400)));
                }
            }
        }
        (_, "/") | (_, "/index.html") => {
            let _ = req.respond(text_response(405, "Method not allowed", "text/plain; charset=utf-8"));
        }
        _ => {
            let _ = req.respond(text_response(404, "Not found", "text/plain; charset=utf-8"));
        }
    }
}

/// Multipart MJPEG reader. Waits for newer frames from the capture worker and
/// emits `--lynkoframe` parts. Exits cleanly when the user stops the remote.
struct StreamReader {
    shared: Arc<Shared>,
    last_seq: u64,
    buf: Vec<u8>,
    pos: usize,
}

impl StreamReader {
    fn new(shared: Arc<Shared>) -> Self {
        Self { shared, last_seq: 0, buf: Vec::new(), pos: 0 }
    }
}

impl Read for StreamReader {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if self.pos >= self.buf.len() {
            self.buf.clear();
            self.pos = 0;
            let mut slot = self.shared.frame.lock().unwrap();
            loop {
                if self.shared.stop.load(Ordering::SeqCst) {
                    return Ok(0);
                }
                if slot.seq > self.last_seq {
                    break;
                }
                let (next, _) = self
                    .shared
                    .frame_cv
                    .wait_timeout(slot, Duration::from_millis(500))
                    .unwrap();
                slot = next;
            }
            self.last_seq = slot.seq;
            let jpeg = Arc::clone(&slot.jpeg);
            drop(slot);
            let head = format!(
                "--lynkoframe\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\n\r\n",
                jpeg.len()
            );
            self.buf.extend_from_slice(head.as_bytes());
            self.buf.extend_from_slice(&jpeg);
            self.buf.extend_from_slice(b"\r\n");
        }
        let n = (self.buf.len() - self.pos).min(out.len());
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

impl Drop for StreamReader {
    fn drop(&mut self) {
        self.shared.viewers.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum InputAction {
    MoveRel {
        dx: f64,
        dy: f64,
    },
    MoveTo {
        x: f64,
        y: f64,
    },
    Down {
        x: f64,
        y: f64,
        #[serde(default)]
        button: Option<String>,
    },
    Up {
        #[serde(default)]
        button: Option<String>,
    },
    Click {
        #[serde(default)]
        button: Option<String>,
    },
    Scroll {
        #[serde(default)]
        dx: f64,
        #[serde(default)]
        dy: f64,
    },
    Key {
        key: String,
        #[serde(default)]
        mods: Vec<String>,
        #[serde(default)]
        count: Option<u32>,
    },
    Text {
        text: String,
    },
}

fn map_button(name: Option<&str>) -> Button {
    match name.unwrap_or("left") {
        "right" => Button::Right,
        "middle" => Button::Middle,
        _ => Button::Left,
    }
}

fn map_mod(name: &str) -> Option<Key> {
    match name.to_ascii_lowercase().as_str() {
        "ctrl" | "control" => Some(Key::Control),
        "alt" => Some(Key::Alt),
        "shift" => Some(Key::Shift),
        "meta" | "win" | "cmd" => Some(Key::Meta),
        _ => None,
    }
}

fn map_key(name: &str) -> Option<Key> {
    let k = match name {
        "return" | "enter" => Key::Return,
        "backspace" => Key::Backspace,
        "escape" | "esc" => Key::Escape,
        "tab" => Key::Tab,
        "space" => Key::Space,
        "delete" => Key::Delete,
        "up" => Key::UpArrow,
        "down" => Key::DownArrow,
        "left" => Key::LeftArrow,
        "right" => Key::RightArrow,
        "home" => Key::Home,
        "end" => Key::End,
        "pageup" => Key::PageUp,
        "pagedown" => Key::PageDown,
        "f1" => Key::F1,
        "f2" => Key::F2,
        "f3" => Key::F3,
        "f4" => Key::F4,
        "f5" => Key::F5,
        "f6" => Key::F6,
        "f7" => Key::F7,
        "f8" => Key::F8,
        "f9" => Key::F9,
        "f10" => Key::F10,
        "f11" => Key::F11,
        "f12" => Key::F12,
        _ => return None,
    };
    Some(k)
}

fn abs_point(rect: &Rect, nx: f64, ny: f64) -> (i32, i32) {
    let nx = nx.clamp(0.0, 1.0);
    let ny = ny.clamp(0.0, 1.0);
    (
        rect.x + (nx * rect.w as f64).round() as i32,
        rect.y + (ny * rect.h as f64).round() as i32,
    )
}

/// Clamp abusive durations/counts while keeping normal use untouched.
fn bounded(value: Option<u32>, max: u32) -> u32 {
    value.unwrap_or(1).clamp(1, max)
}

fn apply_input(shared: &Shared, body: &str) -> Result<(), String> {
    let action: InputAction = serde_json::from_str(body).map_err(|e| e.to_string())?;
    let mut guard = shared.input.lock().unwrap();
    if guard.is_none() {
        let enigo = Enigo::new(&Settings::default()).map_err(|e| e.to_string())?;
        *guard = Some(enigo);
    }
    let enigo = guard.as_mut().unwrap();

    match action {
        InputAction::MoveRel { dx, dy } => {
            let (dx, dy) = (dx.clamp(-4000.0, 4000.0), dy.clamp(-4000.0, 4000.0));
            let (ix, iy) = (dx.round() as i32, dy.round() as i32);
            if ix != 0 || iy != 0 {
                enigo.move_mouse(ix, iy, Coordinate::Rel).map_err(|e| e.to_string())?;
            }
        }
        InputAction::MoveTo { x, y } => {
            let (px, py) = abs_point(&shared.rect, x, y);
            enigo.move_mouse(px, py, Coordinate::Abs).map_err(|e| e.to_string())?;
        }
        InputAction::Down { x, y, button } => {
            let (px, py) = abs_point(&shared.rect, x, y);
            enigo.move_mouse(px, py, Coordinate::Abs).map_err(|e| e.to_string())?;
            enigo.button(map_button(button.as_deref()), Direction::Press).map_err(|e| e.to_string())?;
        }
        InputAction::Up { button } => {
            enigo.button(map_button(button.as_deref()), Direction::Release).map_err(|e| e.to_string())?;
        }
        InputAction::Click { button } => {
            let b = map_button(button.as_deref());
            enigo.button(b, Direction::Click).map_err(|e| e.to_string())?;
        }
        InputAction::Scroll { dx, dy } => {
            let dy = dy.clamp(-100.0, 100.0).round() as i32;
            let dx = dx.clamp(-100.0, 100.0).round() as i32;
            if dy != 0 {
                enigo.scroll(dy, Axis::Vertical).map_err(|e| e.to_string())?;
            }
            if dx != 0 {
                enigo.scroll(dx, Axis::Horizontal).map_err(|e| e.to_string())?;
            }
        }
        InputAction::Key { key, mods, count } => {
            let k = map_key(&key).ok_or_else(|| format!("unknown key: {key}"))?;
            let pressed: Vec<Key> = mods.iter().filter_map(|m| map_mod(m)).collect();
            let repeat = bounded(count, 50);
            for m in &pressed {
                enigo.key(*m, Direction::Press).map_err(|e| e.to_string())?;
            }
            let mut result = Ok(());
            for _ in 0..repeat {
                if let Err(e) = enigo.key(k, Direction::Click) {
                    result = Err(e.to_string());
                    break;
                }
            }
            // Always release modifiers, even if the key itself failed, so the
            // desktop never gets stuck with Ctrl held down.
            for m in pressed.iter().rev() {
                let _ = enigo.key(*m, Direction::Release);
            }
            result?;
        }
        InputAction::Text { text } => {
            if text.chars().count() > 4096 {
                return Err("text too long".into());
            }
            if !text.is_empty() {
                enigo.text(&text).map_err(|e| e.to_string())?;
            }
        }
    }
    Ok(())
}

const PAGE_HTML: &str = include_str!("pc_remote.html");

/// Remote page served to the phone. `__TOKEN__` is replaced when served so
/// every fetch can carry the same short-lived token without JS URL parsing.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_query_parsing() {
        assert_eq!(query_token("/?t=abc").as_deref(), Some("abc"));
        assert_eq!(query_token("/?x=1&t=abc&y=2").as_deref(), Some("abc"));
        assert_eq!(query_token("/?x=1"), None);
        assert_eq!(query_token("/"), None);
    }

    #[test]
    fn normalized_points_map_inside_primary_rect() {
        let rect = Rect { x: -100, y: 20, w: 1000, h: 500 };
        assert_eq!(abs_point(&rect, 0.0, 0.0), (-100, 20));
        assert_eq!(abs_point(&rect, 0.5, 0.5), (400, 270));
        assert_eq!(abs_point(&rect, 1.0, 1.0), (900, 520));
        // Out-of-range values clamp instead of reaching another monitor.
        assert_eq!(abs_point(&rect, 2.0, -1.0), (900, 20));
    }

    #[test]
    fn key_names_and_modifiers() {
        assert_eq!(map_mod("Ctrl"), Some(Key::Control));
        assert!(map_key("return").is_some());
        assert!(map_key("f12").is_some());
        assert!(map_key("nope").is_none());
        assert_eq!(bounded(None, 50), 1);
        assert_eq!(bounded(Some(99), 50), 50);
    }
}

/// End-to-end tests over real HTTP sockets (not in-process mocks): the same
/// listener, page, MJPEG encoder and input validator the phone talks to.
#[cfg(test)]
mod e2e_tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpStream;

    struct Reply {
        status: u16,
        body: Vec<u8>,
    }

    fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
        hay.windows(needle.len()).position(|w| w == needle)
    }

    /// Reads HTTP headers, then exactly Content-Length body bytes when the
    /// response declares one, else reads to EOF. Avoids sleeping for a
    /// timeout on keep-alive connections.
    fn read_reply(s: &mut TcpStream) -> Vec<u8> {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            if let Some(i) = find(&buf, b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..i]).to_ascii_lowercase();
                if let Some(line) = head.lines().find(|l| l.starts_with("content-length:")) {
                    let len: usize = line.split_once(':').unwrap().1.trim().parse().unwrap();
                    let need = i + 4 + len;
                    while buf.len() < need {
                        match s.read(&mut chunk) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    }
                    return buf;
                }
                loop {
                    match s.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                }
                return buf;
            }
            match s.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
        buf
    }

    fn request(port: u16, method: &str, path: &str, body: Option<&str>) -> Reply {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let body = body.unwrap_or("");
        let raw = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\nContent-Length: {}\r\nContent-Type: application/json\r\n\r\n{body}",
            body.len()
        );
        s.write_all(raw.as_bytes()).unwrap();
        let raw = read_reply(&mut s);
        let (head, body) = raw.split_once_checked();
        let status: u16 = String::from_utf8_lossy(head)
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        Reply { status, body: body.to_vec() }
    }

    trait SplitOnceChecked {
        fn split_once_checked(&self) -> (&[u8], &[u8]);
    }
    impl SplitOnceChecked for Vec<u8> {
        fn split_once_checked(&self) -> (&[u8], &[u8]) {
            let i = find(self, b"\r\n\r\n").expect("response missing header terminator");
            (&self[..i], &self[i + 4..])
        }
    }

    #[test]
    fn server_serves_page_stream_input_and_stops() {
        let state = RemoteState::default();
        let info = start_in(&state.running).expect("start remote");
        let port = info.port;
        let token = query_token(&info.url).expect("token in URL");
        assert!(token.len() >= 32, "token should be a 128-bit random value");
        assert!(info.url.starts_with("http://"), "{}", info.url);
        assert!(info.url.ends_with(&format!(":{port}/?t={token}")), "{}", info.url);

        // Start is idempotent while running: same listener, no second bind.
        assert_eq!(start_in(&state.running).unwrap().url, info.url);

        // 1) Phone page, with the token injected for its fetch/stream URLs.
        let page = request(port, "GET", &format!("/?t={token}"), None);
        assert_eq!(page.status, 200);
        let html = String::from_utf8(page.body).unwrap();
        assert!(html.contains("<title>Lynko — Phone remote</title>"));
        assert!(html.contains(&format!("const TOKEN = \"{token}\";")));
        assert!(!html.contains("__TOKEN__"), "template placeholder must not leak");

        // 2) Every route requires the token.
        for path in [
            "/?t=wrong".to_string(),
            format!("/?t={token}x"),
            "/stream?t=wrong".into(),
            "/ping?t=wrong".into(),
            "/ping".into(),
            "/".into(),
            "/input?t=wrong".into(),
        ] {
            let method = if path.starts_with("/input") { "POST" } else { "GET" };
            let r = request(port, method, &path, if method == "POST" { Some("{}") } else { None });
            assert_eq!(r.status, 403, "{path}");
        }
        let missing = request(port, "POST", "/input", Some("{}"));
        assert_eq!(missing.status, 403);

        // 3) Health endpoint.
        let ping = request(port, "GET", &format!("/ping?t={token}"), None);
        assert_eq!((ping.status, ping.body.as_slice()), (200, b"ok".as_ref()));

        // 4) Real capture → MJPEG multipart, readable as a live stream.
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
        s.write_all(
            format!("GET /stream?t={token} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n").as_bytes(),
        )
        .unwrap();
        let mut got = Vec::new();
        let mut chunk = [0u8; 16384];
        let mut checked_jpeg = None;
        loop {
            match s.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => got.extend_from_slice(&chunk[..n]),
                Err(e) => panic!("stream read failed after {} bytes: {e}", got.len()),
            }
            let Some(pos) = find(&got, b"--lynkoframe\r\nContent-Type: image/jpeg\r\nContent-Length: ") else {
                assert!(got.len() < 1024 * 1024, "stream header never arrived");
                continue;
            };
            let len_start = pos + b"--lynkoframe\r\nContent-Type: image/jpeg\r\nContent-Length: ".len();
            let Some(crlf) = find(&got[len_start..], b"\r\n\r\n") else { continue };
            let len: usize = std::str::from_utf8(&got[len_start..len_start + crlf]).unwrap().trim().parse().unwrap();
            let jpeg_at = len_start + crlf + 4;
            if got.len() < jpeg_at + 2 { continue; }
            assert_eq!(&got[jpeg_at..jpeg_at + 2], &[0xFFu8, 0xD8][..], "frame must start with JPEG SOI");
            assert!(len > 1000, "captured JPEG is suspiciously small: {len} bytes");
            checked_jpeg = Some(len);
            break;
        }
        let jpeg_len = checked_jpeg.expect("no JPEG frame arrived within 15s");
        let head = String::from_utf8_lossy(&got[..find(&got, b"\r\n\r\n").unwrap()]);
        assert!(head.contains("multipart/x-mixed-replace; boundary=lynkoframe"), "{head}");
        assert!(head.to_ascii_lowercase().contains("content-type: multipart/x-mixed-replace"));
        drop(s);

        // 5) Input endpoint: valid no-op actions return ok, malformed ones 400.
        let ok = request(port, "POST", &format!("/input?t={token}"), Some(r#"{"type":"move_rel","dx":0,"dy":0}"#));
        assert_eq!(ok.body, br#"{"ok":true}"#.to_vec());
        let ok_text = request(port, "POST", &format!("/input?t={token}"), Some(r#"{"type":"text","text":""}"#));
        assert_eq!(ok_text.status, 200);
        for bad in [
            r#"{"type":"move_rel""#,
            r#"{"type":"nope"}"#,
            r#"{"type":"key","key":"not-a-key"}"#,
            r#"{"type":"text"}"#,
        ] {
            let r = request(port, "POST", &format!("/input?t={token}"), Some(bad));
            assert_eq!(r.status, 400, "payload should be rejected: {bad}");
        }

        // 6) Unknown path.
        assert_eq!(request(port, "GET", &format!("/nope?t={token}"), None).status, 404);

        // 7) Stop tears the listener down and reports no status.
        stop_in(&state.running);
        assert!(state.info().is_none());
        let mut closed = false;
        for _ in 0..80 {
            if TcpStream::connect(("127.0.0.1", port)).is_err() {
                closed = true;
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        assert!(closed, "listener still accepts connections after Stop");
    }

    /// Manual browser harness: starts the real server, prints its URL, and
    /// keeps it alive long enough for an external browser to open the page
    /// and prove the stream renders. Run with:
    ///   cargo test browser_e2e_harness -- --ignored --nocapture
    #[test]
    #[ignore = "manual harness: prints PC_REMOTE_URL and holds the server open"]
    fn browser_e2e_harness() {
        let state = RemoteState::default();
        let info = start_in(&state.running).expect("start remote");
        println!("PC_REMOTE_URL={}", info.url);
        for _ in 0..180 {
            thread::sleep(Duration::from_secs(1));
            if state.info().is_none() {
                break;
            }
        }
        stop_in(&state.running);
    }
}
