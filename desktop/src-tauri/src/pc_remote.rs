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
use std::io::{Read, Write};
use std::net::{IpAddr, Shutdown, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tauri::Manager;

/// Source frame is downscaled to at most this width before JPEG encoding.
/// 1280 keeps text legible while holding at roughly 1–4 MB/s on Wi-Fi.
const STREAM_MAX_WIDTH: u32 = 1280;
const STREAM_QUALITY: u8 = 52;
const STREAM_FPS: u64 = 15;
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
    /// Monitor geometry paired with this exact frame. Resolution, DPI or
    /// monitor-layout changes must never leave input mapped to old coordinates.
    rect: Rect,
}

#[derive(Clone, Copy)]
struct Rect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

/// Which controller currently owns input injection. Link clients and browser
/// clients live in different id spaces so a page can never claim the phone's
/// controller slot by repeating its id.
#[derive(Debug, Clone, PartialEq, Eq)]
enum InputOwner {
    Link(String),
    Browser(String),
}

struct InputState {
    enigo: Option<Enigo>,
    /// Input is accepted from one browser tab at a time. A second controller
    /// cannot interleave presses between this controller's down/up or keys.
    owner: Option<InputOwner>,
    last_seen: Instant,
    /// Physical (injected) button state, released on expiry or server stop.
    held: [bool; 3],
}

impl InputState {
    fn new() -> Self {
        Self { enigo: None, owner: None, last_seen: Instant::now(), held: [false; 3] }
    }
}


const CONTROLLER_TIMEOUT: Duration = Duration::from_secs(5);
const INPUT_READ_TIMEOUT: Duration = Duration::from_secs(2);
const INPUT_WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_QUEUED_REQUESTS: usize = 128;

/// Frame sink owner: only one party may view the stream at a time so two
/// consumers cannot race each other with the same token.
const FRAME_OWNER_NONE: usize = 0;
const FRAME_OWNER_BROWSER: usize = 1;
const FRAME_OWNER_LINK: usize = 2;

struct Shared {
    token: String,
    stop: AtomicBool,
    capture_ok: AtomicBool,
    /// Mirrors the desktop Settings → Input preference. Turning it off must
    /// also stop the reverse remote from injecting input.
    input_enabled: AtomicBool,
    frame: Mutex<Frame>,
    frame_cv: Condvar,
    viewers: AtomicUsize,
    /// Native in-app client: frames are pushed over the live link socket.
    /// `link_active` keeps capture alive without an HTTP viewer, and the
    /// capacity-1 `link_frames` channel makes newest-frame-wins backpressure:
    /// a busy writer drops stale frames instead of growing a lag queue.
    link_frames: Mutex<Option<tokio::sync::mpsc::Sender<tokio_tungstenite::tungstenite::Message>>>,
    link_active: AtomicBool,
    /// Who currently owns the stream: 0 none, 1 browser, 2 native link. The
    /// native viewer and the browser page must not both consume frames.
    frame_owner: AtomicUsize,
    pending_requests: AtomicUsize,
    input: Mutex<InputState>,
}

pub struct Running {
    shared: Arc<Shared>,
    info: PcRemoteInfo,
}

pub struct RemoteState {
    running: Mutex<Option<Running>>,
    input_enabled: AtomicBool,
}

impl Default for RemoteState {
    fn default() -> Self {
        Self { running: Mutex::new(None), input_enabled: AtomicBool::new(true) }
    }
}

impl RemoteState {
    fn info(&self) -> Option<PcRemoteInfo> {
        self.running.lock().unwrap().as_ref().map(|r| r.info.clone())
    }

    /// Attach (or detach) the live control-link frame sink to the running
    /// session. Attaching wakes capture when it was idle.
    fn attach_link(&self, tx: Option<tokio::sync::mpsc::Sender<tokio_tungstenite::tungstenite::Message>>) {
        if let Some(r) = self.running.lock().unwrap().as_ref() {
            let active = tx.is_some();
            *r.shared.link_frames.lock().unwrap() = tx;
            r.shared.link_active.store(active, Ordering::SeqCst);
            r.shared.frame_owner.store(
                if active { FRAME_OWNER_LINK } else { FRAME_OWNER_NONE },
                Ordering::SeqCst,
            );
            if active {
                r.shared.frame_cv.notify_all();
            }
        }
    }

    /// Apply the desktop "Input" preference to an already-running session.
    fn set_input_enabled(&self, enabled: bool) {
        self.input_enabled.store(enabled, Ordering::SeqCst);
        if let Some(r) = self.running.lock().unwrap().as_ref() {
            r.shared.input_enabled.store(enabled, Ordering::SeqCst);
            if !enabled {
                if let Ok(mut input) = r.shared.input.lock() {
                    {
                        let InputState { enigo, held, .. } = &mut *input;
                        if let Some(enigo) = enigo.as_mut() {
                            release_all_buttons(enigo, held);
                        }
                    }
                    input.owner = None;
                }
            }
        }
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

fn default_route_ip() -> Option<IpAddr> {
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

/// Rank LAN candidates so the QR points at a phone-reachable adapter: real
/// Wi-Fi/Ethernet before VPN/virtual bridges, with the OS default-route
/// address as a tie-breaker. Without this, a VPN or WSL adapter can win and
/// the phone gets an address it can never open.
fn best_lan_candidate(candidates: &[(String, std::net::Ipv4Addr)], default_route: Option<std::net::Ipv4Addr>) -> Option<std::net::Ipv4Addr> {
    let mut ranked: Vec<(i32, String, std::net::Ipv4Addr)> = candidates
        .iter()
        .filter_map(|(name, ip)| {
            if !ip.is_private() {
                return None;
            }
            let n = name.to_ascii_lowercase();
            let virtual_bridge = [
                "vpn", "virtual", "vmware", "virtualbox", "hyper-v", "vethernet", "wsl",
                "docker", "br-", "veth", "tun", "tap", "tailscale", "zerotier", "wireguard",
                "nordlynx", "loopback", "bluetooth",
            ]
            .iter()
            .any(|word| n.contains(word));
            let physical_name = ["wi-fi", "wifi", "wireless", "wlan", "ethernet"]
                .iter()
                .any(|word| n.contains(word))
                || n == "eth0" || n.starts_with("en") || n.starts_with("eth");
            let mut score = if virtual_bridge { 20 } else if physical_name { 0 } else { 5 };
            if default_route == Some(*ip) {
                score -= 3;
            }
            Some((score, name.clone(), *ip))
        })
        .collect();
    ranked.sort();
    ranked.first().map(|(_, _, ip)| *ip)
}

fn non_loopback_lan_ip() -> Option<IpAddr> {
    let route = default_route_ip();
    let route_v4 = match route {
        Some(IpAddr::V4(v4)) => Some(v4),
        _ => None,
    };
    let candidates: Vec<(String, std::net::Ipv4Addr)> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|iface| match iface.addr {
            if_addrs::IfAddr::V4(v4) => Some((iface.name, v4.ip)),
            if_addrs::IfAddr::V6(_) => None,
        })
        .collect();
    if let Some(ip) = best_lan_candidate(&candidates, route_v4) {
        return Some(IpAddr::V4(ip));
    }
    route
}

/// Start the phone browser remote server. Reuses the running server if it is
/// already active, so tapping Start twice never leaks a second listener.
/// Capture is injectable so tests never need a physical desktop monitor.
fn start_in(
    state: &Mutex<Option<Running>>,
    input_enabled: bool,
    mut capture: impl FnMut() -> Result<(Vec<u8>, Rect), String> + Send + 'static,
) -> Result<PcRemoteInfo, String> {
    let mut guard = state.lock().unwrap();
    if let Some(r) = guard.as_ref() {
        return Ok(r.info.clone());
    }

    // Validate capture + primary monitor before binding a listener, so a
    // capture failure is reported as a start error instead of a dead page.
    let (first_jpeg, rect) = capture()?;
    let token = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
    let shared = Arc::new(Shared {
        token,
        stop: AtomicBool::new(false),
        capture_ok: AtomicBool::new(true),
        input_enabled: AtomicBool::new(input_enabled),
        frame: Mutex::new(Frame {
            seq: 1,
            jpeg: Arc::new(first_jpeg),
            rect,
        }),
        frame_cv: Condvar::new(),
        viewers: AtomicUsize::new(0),
        link_frames: Mutex::new(None),
        link_active: AtomicBool::new(false),
        frame_owner: AtomicUsize::new(FRAME_OWNER_NONE),
        pending_requests: AtomicUsize::new(0),
        input: Mutex::new(InputState::new()),
    });

    let listener = TcpListener::bind("0.0.0.0:0").map_err(|e| e.to_string())?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let lan_ip = non_loopback_lan_ip().unwrap_or(IpAddr::from([127, 0, 0, 1]));
    let url = format!("http://{}:{}/?t={}", lan_ip, port, shared.token);
    let info = PcRemoteInfo { url, port };

    // Capture worker. It only grabs frames while someone is watching, so an
    // idle remote costs nothing.
    {
        let shared = Arc::clone(&shared);
        thread::Builder::new()
            .name("lynko-pc-remote-capture".into())
            .spawn(move || capture_loop(shared, capture))
            .map_err(|e| e.to_string())?;
    }

    // Non-blocking accept loop notices Stop promptly. Each connection owns
    // socket read/write timeouts; the stream's writer is bounded by the write
    // timeout, so a phone vanishing without FIN cannot wedge a writer forever.
    {
        let http_shared = Arc::clone(&shared);
        if let Err(e) = thread::Builder::new()
            .name("lynko-pc-remote-http".into())
            .spawn(move || {
                while !http_shared.stop.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            if http_shared.stop.load(Ordering::SeqCst) {
                                let mut stream = stream;
                                let _ = respond(&mut stream, 503, "Service Unavailable", "text/plain; charset=utf-8", b"Remote stopped");
                                continue;
                            }
                            if http_shared.pending_requests.fetch_add(1, Ordering::SeqCst) >= MAX_QUEUED_REQUESTS {
                                http_shared.pending_requests.fetch_sub(1, Ordering::SeqCst);
                                let mut stream = stream;
                                let _ = respond(&mut stream, 503, "Service Unavailable", "text/plain; charset=utf-8", b"Too many requests");
                                continue;
                            }
                            let worker = Arc::clone(&http_shared);
                            let spawned = thread::Builder::new()
                                .name("lynko-pc-remote-req".into())
                                .spawn(move || {
                                    let _pending = Pending(Arc::clone(&worker));
                                    handle_connection(worker, stream);
                                });
                            if let Err(e) = spawned {
                                http_shared.pending_requests.fetch_sub(1, Ordering::SeqCst);
                                eprintln!("lynko pc-remote request spawn failed: {e}");
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(20));
                        }
                        Err(e) => {
                            if http_shared.stop.load(Ordering::SeqCst) {
                                break;
                            }
                            // A listener error must not silently leave the
                            // settings panel claiming a dead server is running.
                            eprintln!("lynko pc-remote accept failed: {e}");
                            thread::sleep(Duration::from_millis(50));
                        }
                    }
                }
            })
        {
            shared.stop.store(true, Ordering::SeqCst);
            shared.frame_cv.notify_all();
            return Err(e.to_string());
        }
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
        // The stop flag rejects new input; taking the input lock waits for an
        // injector call already in progress, then releases any held button.
        let mut input = r.shared.input.lock().unwrap();
        {
            let InputState { enigo, held, .. } = &mut *input;
            if let Some(enigo) = enigo.as_mut() {
                release_all_buttons(enigo, held);
            }
        }
        input.owner = None;
    }
}

/// Send a small control message to the phone over the live link.
fn notify_phone(app: &tauri::AppHandle, t: &str, d: serde_json::Value) {
    let st = app.state::<crate::LynkoState>();
    let link = st.link.lock().unwrap();
    if let Some(l) = link.as_ref().filter(|l| l.alive.load(Ordering::SeqCst)) {
        let msg = serde_json::json!({ "t": t, "d": d }).to_string();
        let _ = l.tx.try_send(tokio_tungstenite::tungstenite::Message::text(msg));
    }
}

/// Start remote desktop and, when a phone is linked, also push frames to the
/// native in-app viewer over the existing WebSocket (capacity-1 frame sink).
#[tauri::command]
pub fn pc_remote_start(app: tauri::AppHandle, state: tauri::State<'_, RemoteState>) -> Result<PcRemoteInfo, String> {
    let frame_tx = {
        let st = app.state::<crate::LynkoState>();
        let link = st.link.lock().unwrap();
        link.as_ref()
            .filter(|l| l.alive.load(Ordering::SeqCst))
            .map(|l| l.frame_tx.clone())
    };
    let info = start_in(&state.running, state.input_enabled.load(Ordering::SeqCst), capture_one)?;
    state.attach_link(frame_tx);
    notify_phone(&app, "pc_remote_started", serde_json::json!({ "port": info.port, "url": info.url }));
    Ok(info)
}

#[tauri::command]
pub fn pc_remote_stop(app: tauri::AppHandle, state: tauri::State<'_, RemoteState>) -> Result<(), String> {
    stop_in(&state.running);
    notify_phone(&app, "pc_remote_stopped", serde_json::json!({}));
    Ok(())
}

/// Called by the link reader when the phone asks to start controlling the PC.
pub fn start_for_link(app: &tauri::AppHandle, frame_tx: tokio::sync::mpsc::Sender<tokio_tungstenite::tungstenite::Message>) -> Result<PcRemoteInfo, String> {
    let state = app.state::<RemoteState>();
    let info = start_in(&state.running, state.input_enabled.load(Ordering::SeqCst), capture_one)?;
    state.attach_link(Some(frame_tx));
    notify_phone(app, "pc_remote_started", serde_json::json!({ "port": info.port, "url": info.url }));
    Ok(info)
}

pub fn stop_for_app(app: &tauri::AppHandle) {
    stop_in(&app.state::<RemoteState>().running);
    notify_phone(app, "pc_remote_stopped", serde_json::json!({}));
}

/// Detach the link sink on disconnect. Returns true when a native session was
/// using the link, so the caller can also tear down the HTTP server/session.
pub fn detach_link_for_app(app: &tauri::AppHandle) -> bool {
    let state = app.state::<RemoteState>();
    let guard = state.running.lock().unwrap();
    if let Some(r) = guard.as_ref() {
        if r.shared.link_active.swap(false, Ordering::SeqCst) {
            *r.shared.link_frames.lock().unwrap() = None;
            r.shared.frame_owner.store(FRAME_OWNER_NONE, Ordering::SeqCst);
            return true;
        }
    }
    false
}

/// Apply one native input action arriving on the link. Ownership is per link
/// client, so neither the HTTP page nor another connected desktop can steal an
/// in-progress drag.
pub fn input_for_app(app: &tauri::AppHandle, sender: Option<&str>, body: &str) -> Result<(), String> {
    let state = app.state::<RemoteState>();
    let guard = state.running.lock().unwrap();
    let r = guard.as_ref().ok_or("Remote is not running")?;
    let owner = InputOwner::Link(sender.unwrap_or("native").to_string());
    apply_input(&r.shared, owner, body).map_err(|e| match e {
        InputError::Conflict => "Another controller is active".to_string(),
        InputError::Bad(msg) => msg,
    })
}

#[tauri::command]
pub fn pc_remote_status(state: tauri::State<'_, RemoteState>) -> Option<PcRemoteInfo> {
    state.info()
}

/// Keep the running reverse remote in step with Settings → Input. Turning the
/// preference off releases held buttons and rejects further injection.
#[tauri::command]
pub fn pc_remote_set_input(state: tauri::State<'_, RemoteState>, enabled: bool) -> Result<(), String> {
    state.set_input_enabled(enabled);
    Ok(())
}

fn capture_loop(
    shared: Arc<Shared>,
    mut capture: impl FnMut() -> Result<(Vec<u8>, Rect), String> + Send + 'static,
) {
    let interval = Duration::from_millis(1000 / STREAM_FPS);
    while !shared.stop.load(Ordering::SeqCst) {
        expire_controller(&shared);
        if shared.viewers.load(Ordering::SeqCst) == 0 && !shared.link_active.load(Ordering::SeqCst) {
            let slot = shared.frame.lock().unwrap();
            let _ = shared.frame_cv.wait_timeout(slot, Duration::from_millis(100)).unwrap();
            continue;
        }
        let started = Instant::now();
        match capture() {
            Ok((jpeg, rect)) => {
                shared.capture_ok.store(true, Ordering::SeqCst);
                let mut slot = shared.frame.lock().unwrap();
                slot.seq += 1;
                slot.jpeg = Arc::new(jpeg);
                slot.rect = rect;
                let newest = Arc::clone(&slot.jpeg);
                drop(slot);
                shared.frame_cv.notify_all();
                // Native in-app stream: "LC1" + JPEG. try_send on the
                // capacity-1 channel drops this frame if the socket writer is
                // still busy, guaranteeing the phone always gets the newest
                // frame with at most one queued — no growing latency.
                if shared.link_active.load(Ordering::SeqCst) {
                    let tx = shared.link_frames.lock().unwrap().clone();
                    if let Some(tx) = tx {
                        let mut body = Vec::with_capacity(3 + newest.len());
                        body.extend_from_slice(b"LC1");
                        body.extend_from_slice(&newest);
                        let _ = tx.try_send(tokio_tungstenite::tungstenite::Message::Binary(body.into()));
                    }
                }
            }
            Err(e) => {
                shared.capture_ok.store(false, Ordering::SeqCst);
                eprintln!("lynko pc-remote capture failed: {e}");
                thread::sleep(Duration::from_millis(500));
                continue;
            }
        }
        let spent = started.elapsed();
        if spent < interval {
            // Sleep in short slices so Stop does not wait out the frame interval.
            let mut left = interval - spent;
            while !left.is_zero() && !shared.stop.load(Ordering::SeqCst) {
                let step = left.min(Duration::from_millis(50));
                thread::sleep(step);
                left = left.saturating_sub(step);
            }
        }
    }
    expire_controller(&shared);
}

/// Release input owned by a vanished controller (closed tab, Wi-Fi drop).
fn expire_controller(shared: &Shared) {
    let mut input = shared.input.lock().unwrap();
    if input.owner.is_some() && input.last_seen.elapsed() > CONTROLLER_TIMEOUT {
        {
            let InputState { enigo, held, .. } = &mut *input;
            if let Some(enigo) = enigo.as_mut() {
                release_all_buttons(enigo, held);
            }
        }
        input.owner = None;
    }
}

fn query_param(url: &str, wanted: &str) -> Option<String> {
    let query = url.split_once('?')?.1;
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == wanted).then(|| v.to_string())
    })
}

fn query_token(url: &str) -> Option<String> {
    query_param(url, "t")
}

struct Pending(Arc<Shared>);

impl Drop for Pending {
    fn drop(&mut self) {
        self.0.pending_requests.fetch_sub(1, Ordering::SeqCst);
    }
}

fn respond(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

struct HttpRequest {
    method: String,
    url: String,
    body: Vec<u8>,
}

fn read_request(stream: &mut TcpStream) -> Result<HttpRequest, String> {
    const MAX_HEAD: usize = 16 * 1024;
    let mut raw = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    let head_end = loop {
        if let Some(i) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        if raw.len() >= MAX_HEAD {
            return Err("request headers too large".into());
        }
        let n = stream.read(&mut chunk).map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("incomplete request".into());
        }
        raw.extend_from_slice(&chunk[..n]);
    };
    let head = std::str::from_utf8(&raw[..head_end]).map_err(|_| "request headers are not UTF-8")?;
    let mut lines = head.split("\r\n");
    let first = lines.next().ok_or("missing request line")?;
    let mut parts = first.split_whitespace();
    let method = parts.next().ok_or("missing method")?.to_string();
    let url = parts.next().ok_or("missing URL")?.to_string();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().map_err(|_| "invalid Content-Length")?;
            } else if name.eq_ignore_ascii_case("transfer-encoding") {
                return Err("chunked bodies are not supported".into());
            }
        }
    }
    if content_length > MAX_BODY as usize {
        return Err("request body too large".into());
    }
    let mut body = raw[head_end..].to_vec();
    if body.len() > content_length {
        body.truncate(content_length);
    }
    let mut more = vec![0u8; content_length.saturating_sub(body.len())];
    if !more.is_empty() {
        stream.read_exact(&mut more).map_err(|e| e.to_string())?;
        body.extend_from_slice(&more);
    }
    Ok(HttpRequest { method, url, body })
}

fn handle_connection(shared: Arc<Shared>, mut stream: TcpStream) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(INPUT_READ_TIMEOUT));
    let _ = stream.set_write_timeout(Some(INPUT_WRITE_TIMEOUT));
    let _ = stream.set_nonblocking(false);
    let req = match read_request(&mut stream) {
        Ok(req) => req,
        Err(e) => {
            let _ = respond(&mut stream, 400, "Bad Request", "text/plain; charset=utf-8", e.as_bytes());
            return;
        }
    };
    let url = req.url;
    let path = url.split('?').next().unwrap_or("");
    if query_token(&url).as_deref() != Some(shared.token.as_str()) {
        let _ = respond(&mut stream, 403, "Forbidden", "text/plain; charset=utf-8", b"Forbidden");
        return;
    }
    if shared.stop.load(Ordering::SeqCst) {
        let _ = respond(&mut stream, 503, "Service Unavailable", "text/plain; charset=utf-8", b"Remote stopped");
        return;
    }
    match (req.method.as_str(), path) {
        ("GET", "/") | ("GET", "/index.html") => {
            let body = PAGE_HTML.replace("__TOKEN__", &shared.token);
            let _ = respond(&mut stream, 200, "OK", "text/html; charset=utf-8", body.as_bytes());
        }
        ("GET", "/ping") => {
            let body: &[u8] = if shared.capture_ok.load(Ordering::SeqCst) { b"ok" } else { b"stale" };
            let _ = respond(&mut stream, 200, "OK", "text/plain; charset=utf-8", body);
        }
        ("GET", "/stream") => {
            // The native in-app viewer owns the frames while it is attached;
            // a page (another tab or stale browser session) must not race it.
            if shared.frame_owner.load(Ordering::SeqCst) == FRAME_OWNER_LINK {
                let _ = respond(
                    &mut stream,
                    409,
                    "Conflict",
                    "text/plain; charset=utf-8",
                    b"Native remote view is active",
                );
            } else {
                stream_frames(shared, stream);
            }
        }
        ("POST", "/input") => {
            let Ok(body) = String::from_utf8(req.body) else {
                let _ = respond(&mut stream, 400, "Bad Request", "text/plain; charset=utf-8", b"Input must be short UTF-8 JSON");
                return;
            };
            let client = query_param(&url, "c").unwrap_or_else(|| "legacy".into());
            match apply_input(&shared, InputOwner::Browser(client), &body) {
                Ok(()) => {
                    let _ = respond(&mut stream, 200, "OK", "application/json", b"{\"ok\":true}");
                }
                Err(InputError::Conflict) => {
                    let _ = respond(
                        &mut stream,
                        409,
                        "Conflict",
                        "text/plain; charset=utf-8",
                        b"Another phone is controlling the PC. Try again in a few seconds.",
                    );
                }
                Err(InputError::Bad(e)) => {
                    let _ = respond(&mut stream, 400, "Bad Request", "text/plain; charset=utf-8", e.as_bytes());
                }
            }
        }
        (_, "/") | (_, "/index.html") => {
            let _ = respond(&mut stream, 405, "Method Not Allowed", "text/plain; charset=utf-8", b"Method not allowed");
        }
        _ => {
            let _ = respond(&mut stream, 404, "Not Found", "text/plain; charset=utf-8", b"Not found");
        }
    }
}

/// Multipart MJPEG stream using this TCP connection's write timeout. The
/// viewer count drops on every return path, including a dead client.
fn stream_frames(shared: Arc<Shared>, mut stream: TcpStream) {
    // handle_connection already rejected this browser viewer when the native
    // link owns the stream (409). Store only if a link did not attach in the
    // meantime; the loop below exits as soon as the link takes over anyway.
    let _ = shared.frame_owner.compare_exchange(
        FRAME_OWNER_NONE,
        FRAME_OWNER_BROWSER,
        Ordering::SeqCst,
        Ordering::SeqCst,
    );
    shared.viewers.fetch_add(1, Ordering::SeqCst);
    shared.frame_cv.notify_all();
    struct Viewer(Arc<Shared>);
    impl Drop for Viewer {
        fn drop(&mut self) {
            self.0.viewers.fetch_sub(1, Ordering::SeqCst);
            let _ = self.0.frame_owner.compare_exchange(
                FRAME_OWNER_BROWSER,
                FRAME_OWNER_NONE,
                Ordering::SeqCst,
                Ordering::SeqCst,
            );
        }
    }
    let _viewer = Viewer(Arc::clone(&shared));
    let head = "HTTP/1.1 200 OK\r\nContent-Type: multipart/x-mixed-replace; boundary=lynkoframe\r\nCache-Control: no-store, no-cache, must-revalidate\r\nPragma: no-cache\r\nConnection: close\r\n\r\n";
    if stream.write_all(head.as_bytes()).is_err() {
        return;
    }
    let mut last_seq = 0u64;
    while !shared.stop.load(Ordering::SeqCst)
        && shared.frame_owner.load(Ordering::SeqCst) != FRAME_OWNER_LINK
    {
        let jpeg = {
            let mut slot = shared.frame.lock().unwrap();
            loop {
                if shared.stop.load(Ordering::SeqCst) {
                    let _ = stream.shutdown(Shutdown::Both);
                    return;
                }
                if slot.seq > last_seq {
                    last_seq = slot.seq;
                    break Arc::clone(&slot.jpeg);
                }
                slot = shared.frame_cv.wait_timeout(slot, Duration::from_millis(500)).unwrap().0;
            }
        };
        let part = format!("--lynkoframe\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\n\r\n", jpeg.len());
        // Don't hold the frame lock during network I/O: input and capture must
        // keep making progress while a phone on weak Wi-Fi drains this write.
        if stream.write_all(part.as_bytes()).is_err()
            || stream.write_all(&jpeg).is_err()
            || stream.write_all(b"\r\n").is_err()
            || stream.flush().is_err()
        {
            return;
        }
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
        #[serde(default)]
        mods: Vec<String>,
    },
}

fn button_parts(name: Option<&str>) -> (usize, Button) {
    match name.unwrap_or("left") {
        "right" => (1, Button::Right),
        "middle" => (2, Button::Middle),
        _ => (0, Button::Left),
    }
}

fn map_button(name: Option<&str>) -> Button {
    button_parts(name).1
}

fn button_for_slot(slot: usize) -> Button {
    match slot {
        1 => Button::Right,
        2 => Button::Middle,
        _ => Button::Left,
    }
}

fn release_all_buttons(enigo: &mut Enigo, held: &mut [bool; 3]) {
    for (slot, down) in held.iter_mut().enumerate() {
        if *down {
            *down = false;
            let _ = enigo.button(button_for_slot(slot), Direction::Release);
        }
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
        rect.x + (nx * (rect.w - 1).max(0) as f64).round() as i32,
        rect.y + (ny * (rect.h - 1).max(0) as f64).round() as i32,
    )
}

/// Clamp abusive durations/counts while keeping normal use untouched.
fn bounded(value: Option<u32>, max: u32) -> u32 {
    value.unwrap_or(1).clamp(1, max)
}

enum InputError {
    Bad(String),
    Conflict,
}

impl From<String> for InputError {
    fn from(message: String) -> Self {
        InputError::Bad(message)
    }
}

impl From<&str> for InputError {
    fn from(message: &str) -> Self {
        InputError::Bad(message.to_string())
    }
}

fn apply_input(shared: &Shared, owner: InputOwner, body: &str) -> Result<(), InputError> {
    let action: InputAction = serde_json::from_str(body).map_err(|e| e.to_string())?;
    let mut guard = shared.input.lock().unwrap();
    if shared.stop.load(Ordering::SeqCst) {
        return Err("Remote is stopped".into());
    }
    if !shared.input_enabled.load(Ordering::SeqCst) {
        return Err("Desktop input is turned off in Settings".into());
    }
    let now = Instant::now();
    if guard.owner.as_ref() != Some(&owner) {
        if guard.owner.is_some() {
            if now.duration_since(guard.last_seen) <= CONTROLLER_TIMEOUT {
                return Err(InputError::Conflict);
            }
            {
                let InputState { enigo, held, .. } = &mut *guard;
                if let Some(enigo) = enigo.as_mut() {
                    release_all_buttons(enigo, held);
                }
            }
            guard.owner = None;
        }
        guard.owner = Some(owner);
    }
    guard.last_seen = now;
    if guard.enigo.is_none() {
        let enigo = Enigo::new(&Settings::default()).map_err(|e| e.to_string())?;
        guard.enigo = Some(enigo);
    }
    // Pair input with the geometry of the newest frame, not first-frame size.
    let rect = shared.frame.lock().unwrap().rect;
    let InputState { enigo, held, .. } = &mut *guard;
    let enigo = enigo.as_mut().unwrap();

    match action {
        InputAction::MoveRel { dx, dy } => {
            let (dx, dy) = (dx.clamp(-4000.0, 4000.0), dy.clamp(-4000.0, 4000.0));
            let (ix, iy) = (dx.round() as i32, dy.round() as i32);
            if ix != 0 || iy != 0 {
                enigo.move_mouse(ix, iy, Coordinate::Rel).map_err(|e| e.to_string())?;
            }
        }
        InputAction::MoveTo { x, y } => {
            let (px, py) = abs_point(&rect, x, y);
            enigo.move_mouse(px, py, Coordinate::Abs).map_err(|e| e.to_string())?;
        }
        InputAction::Down { x, y, button } => {
            let (slot, b) = button_parts(button.as_deref());
            let (px, py) = abs_point(&rect, x, y);
            enigo.move_mouse(px, py, Coordinate::Abs).map_err(|e| e.to_string())?;
            enigo.button(b, Direction::Press).map_err(|e| e.to_string())?;
            held[slot] = true;
        }
        InputAction::Up { button } => {
            let (slot, b) = button_parts(button.as_deref());
            let result = enigo.button(b, Direction::Release);
            held[slot] = false;
            result.map_err(|e| e.to_string())?;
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
            let mut first_press_error = None;
            for (i, m) in pressed.iter().enumerate() {
                if let Err(e) = enigo.key(*m, Direction::Press) {
                    first_press_error = Some((i, e.to_string()));
                    break;
                }
            }
            let result = match first_press_error {
                Some((num_pressed, e)) => {
                    for m in pressed[..num_pressed].iter().rev() {
                        let _ = enigo.key(*m, Direction::Release);
                    }
                    Err(e)
                }
                None => {
                    let mut err = None;
                    for _ in 0..repeat {
                        if let Err(e) = enigo.key(k, Direction::Click) {
                            err = Some(e.to_string());
                            break;
                        }
                    }
                    // Always release modifiers, even if the key itself failed,
                    // so the desktop never gets stuck with Ctrl held down.
                    for m in pressed.iter().rev() {
                        let _ = enigo.key(*m, Direction::Release);
                    }
                    match err { Some(e) => Err(e), None => Ok(()) }
                }
            };
            result?;
        }
        InputAction::Text { text, mods } => {
            if text.chars().count() > 4096 {
                return Err("text too long".into());
            }
            if text.is_empty() {
                return Ok(());
            }
            let pressed: Vec<Key> = mods.iter().filter_map(|m| map_mod(m)).collect();
            let mut pressed_count = 0usize;
            let mut press_error = None;
            for m in &pressed {
                if let Err(e) = enigo.key(*m, Direction::Press) {
                    press_error = Some(e.to_string());
                    break;
                }
                pressed_count += 1;
            }
            let result = match press_error {
                Some(e) => Err(e),
                None => enigo.text(&text).map_err(|e| e.to_string()),
            };
            for m in pressed[..pressed_count].iter().rev() {
                let _ = enigo.key(*m, Direction::Release);
            }
            result?;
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
        // Normalized edges land on the last monitor pixel, not one past it.
        assert_eq!(abs_point(&rect, 1.0, 1.0), (899, 519));
        // Out-of-range values clamp instead of reaching another monitor.
        assert_eq!(abs_point(&rect, 2.0, -1.0), (899, 20));
    }

    #[test]
    fn lan_candidate_prefers_real_adapter_over_vpn_and_virtual() {
        let wifi = ("Wi-Fi".to_string(), std::net::Ipv4Addr::new(192, 168, 1, 20));
        let vpn = ("WireGuard Tunnel".to_string(), std::net::Ipv4Addr::new(10, 8, 0, 2));
        let wsl = ("vEthernet (WSL)".to_string(), std::net::Ipv4Addr::new(172, 22, 0, 1));
        let docker = ("docker0".to_string(), std::net::Ipv4Addr::new(172, 17, 0, 1));
        let candidates = vec![vpn.clone(), wsl.clone(), docker, wifi.clone()];
        assert_eq!(best_lan_candidate(&candidates, Some(vpn.1)), Some(wifi.1));
        // A VPN default route must not beat the physical LAN address.
        assert_eq!(best_lan_candidate(&[vpn.clone(), wifi.clone()], Some(vpn.1)), Some(wifi.1));
        // Public and link-local addresses are never offered to the phone.
        let public = ("Wi-Fi".to_string(), std::net::Ipv4Addr::new(8, 8, 8, 8));
        let link_local = ("Ethernet".to_string(), std::net::Ipv4Addr::new(169, 254, 1, 2));
        assert_eq!(best_lan_candidate(&[public, link_local], None), None);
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

    fn fake_capture() -> Result<(Vec<u8>, Rect), String> {
        let mut jpeg = Vec::with_capacity(2048);
        jpeg.extend_from_slice(&[0xFF, 0xD8]);
        jpeg.resize(2048, 0x42);
        Ok((jpeg, Rect { x: 0, y: 0, w: 1920, h: 1080 }))
    }

    #[test]
    fn server_serves_page_stream_input_and_stops() {
        let state = RemoteState::default();
        let info = start_in(&state.running, true, fake_capture).expect("start remote");
        let port = info.port;
        let token = query_token(&info.url).expect("token in URL");
        assert!(token.len() >= 32, "token should be a 128-bit random value");
        assert!(info.url.starts_with("http://"), "{}", info.url);
        assert!(info.url.ends_with(&format!(":{port}/?t={token}")), "{}", info.url);

        // Start is idempotent while running: same listener, no second bind.
        assert_eq!(start_in(&state.running, true, fake_capture).unwrap().url, info.url);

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
        // A second browser tab cannot interleave input with the active one.
        let other = request(
            port,
            "POST",
            &format!("/input?t={token}&c=other-phone"),
            Some(r#"{"type":"move_rel","dx":0,"dy":0}"#),
        );
        assert_eq!(other.status, 409);
        assert!(String::from_utf8_lossy(&other.body).contains("Another phone"));
        for bad in [
            r#"{"type":"move_rel""#,
            r#"{"type":"nope"}"#,
            r#"{"type":"key","key":"not-a-key"}"#,
            r#"{"type":"text"}"#,
        ] {
            let r = request(port, "POST", &format!("/input?t={token}"), Some(bad));
            assert_eq!(r.status, 400, "payload should be rejected: {bad}");
        }

        // 5b) Switching Input off in Settings blocks an already-running remote.
        state.set_input_enabled(false);
        let off = request(port, "POST", &format!("/input?t={token}"), Some(r#"{"type":"move_rel","dx":0,"dy":0}"#));
        assert_eq!(off.status, 400);
        assert!(String::from_utf8_lossy(&off.body).contains("turned off"));
        state.set_input_enabled(true);
        let on = request(port, "POST", &format!("/input?t={token}"), Some(r#"{"type":"move_rel","dx":0,"dy":0}"#));
        assert_eq!(on.status, 200);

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

    #[test]
    fn disabled_input_is_enforced_for_new_sessions() {
        let state = RemoteState::default();
        state.set_input_enabled(false);
        let info = start_in(&state.running, state.input_enabled.load(Ordering::SeqCst), fake_capture)
            .expect("start remote with input off");
        let token = query_token(&info.url).expect("token in URL");
        let r = request(info.port, "POST", &format!("/input?t={token}"), Some(r#"{"type":"move_rel","dx":0,"dy":0}"#));
        assert_eq!(r.status, 400);
        assert!(String::from_utf8_lossy(&r.body).contains("turned off"));
        stop_in(&state.running);
    }

    /// Manual browser harness: starts the real server, prints its URL, and
    /// keeps it alive long enough for an external browser to open the page
    /// and prove the stream renders. Run with:
    ///   cargo test browser_e2e_harness -- --ignored --nocapture
    #[test]
    #[ignore = "manual harness: prints PC_REMOTE_URL and holds the server open"]
    fn browser_e2e_harness() {
        let state = RemoteState::default();
        let info = start_in(&state.running, true, capture_one).expect("start remote");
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