// Prevent a console window on Windows release builds
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod adb;
mod preflight;
mod share_receive;
mod transfer_receive;

use futures_util::{SinkExt, StreamExt};
use lynko_core::{
    CallAction, Capabilities, Command, Event, MediaAction, PairRequest, PairResponse,
    LINK_PORT, PAIR_PORT, PROTOCOL_VERSION, SERVICE_TYPE,
};
/// HTTP port of the phone's LocalSend v2.2 transfer server.
const TRANSFER_PORT: u16 = 53317;
use sha2::Digest;

/// Disk-file body stream with an exact size_hint. reqwest sends
/// Content-Length (not chunked TE) when size_hint is exact — the phone's
/// upload reader consumes exactly Content-Length bytes. Emits cumulative
/// `file_progress` per chunk. Fully Unpin: poll_next does blocking reads,
/// which is fine for local disk at 256 KB chunks.
struct FileReadStream {
    file: Option<std::fs::File>,
    done: u64,
    total: u64,
    id: String,
    name: String,
    app: tauri::AppHandle,
}

impl futures_util::Stream for FileReadStream {
    type Item = Result<bytes::Bytes, std::io::Error>;
    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        use std::io::Read;
        let this = &mut *self;
        let Some(f) = this.file.as_mut() else {
            return std::task::Poll::Ready(None);
        };
        let mut buf = vec![0u8; 256 * 1024];
        match f.read(&mut buf) {
            Ok(0) => {
                this.file = None;
                std::task::Poll::Ready(None)
            }
            Ok(n) => {
                buf.truncate(n);
                this.done += n as u64;
                let _ = this.app.emit("file_progress", serde_json::json!({
                    "id": this.id, "name": this.name,
                    "written": this.done, "total": this.total,
                }));
                std::task::Poll::Ready(Some(Ok(buf.into())))
            }
            Err(e) => {
                this.file = None;
                std::task::Poll::Ready(Some(Err(e)))
            }
        }
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.total as usize, Some(self.total as usize))
    }
}
use mdns_sd::{ServiceDaemon, ServiceEvent};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager, State};
use tokio::sync::mpsc as tokio_mpsc;
use tokio_tungstenite::tungstenite::Message;

/// A phone as the UI sees it: discovered, paired, online/offline.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct Device {
    id: String,
    name: String,
    address: String,
    caps: Capabilities,
    paired: bool,
    online: bool,
    #[serde(default)]
    linked: bool,
    /// Stable app-install id shared by the phone's mDNS TXT (`did`) and its
    /// pairing server `/info`. Lets the desktop recognise the same handset on
    /// Wi-Fi and through an adb USB forward, so one pairing can fail over.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    phone_id: Option<String>,
}

/// Handle to the live control link (one phone at a time in v1).
struct LinkHandle {
    device_id: String,
    device_name: String,
    device_address: String,
    tx: tokio_mpsc::Sender<Message>,
    alive: Arc<AtomicBool>,
}

struct LynkoState {
    /// live mDNS browser results, keyed by instance id
    discovered: Mutex<HashMap<String, Device>>,
    /// remembered pairings, persisted to pairs.json
    paired: Mutex<HashMap<String, Device>>,
    /// active control link
    link: Mutex<Option<LinkHandle>>,
    app: Mutex<Option<AppHandle>>,
    /// Monotonic link generation counter. Each `connect_inner` bumps it;
    /// every spawned reconnect loop captures the value at spawn time and
    /// stops as soon as it no longer matches — exactly one reconnect chain
    /// per device can ever be alive, no matter how many drops stack up.
    link_gen: AtomicU64,
    /// User setting (Settings view): when false, a dropped link stays down
    /// until the user reconnects manually. Gates spawn_reconnect.
    auto_reconnect: AtomicBool,
    /// Latest screen frame (raw JPEG bytes), served to the WebView over a
    /// localhost HTTP endpoint. Tauri's asset protocol refused to serve
    /// percent-encoded Windows temp paths, and base64-in-JSON events
    /// bottlenecked at ~6fps; an in-memory HTTP endpoint lets Chromium load
    /// frames natively with zero serialization.
    latest_frame: Mutex<Vec<u8>>,
    /// Bumped every time latest_frame changes, so the frontend can skip
    /// re-fetching an identical frame.
    frame_seq: AtomicU64,
}

impl LynkoState {
    fn merged(&self) -> Vec<Device> {
          let disc = self.discovered.lock().unwrap();
          let paired = self.paired.lock().unwrap();
          let link_id = self.link.lock().unwrap().as_ref().map(|h| h.device_id.clone());
          // One phone can be visible twice: its mDNS Wi-Fi entry and a
          // `usb:<serial>` entry created by adb forward setup. When both carry
          // the same `phone_id`, show the Wi-Fi row only (advertised address =
          // what the user expects); the USB entry stays in `discovered` as the
          // fallback route looked up by `link_candidates`.
          let wifi_pids: std::collections::HashSet<String> = disc
              .values()
              .filter(|d| !d.id.starts_with("usb:") && d.online)
              .filter_map(|d| d.phone_id.clone())
              .collect();
          let paired_by_pid: HashMap<String, &Device> = paired
              .values()
              .filter_map(|d| d.phone_id.as_ref().map(|p| (p.clone(), d)))
              .collect();
          let mut out: HashMap<String, Device> = HashMap::new();
          for (k, d) in paired.iter() {
              if d.id.starts_with("usb:") {
                  if let Some(pid) = &d.phone_id {
                      if wifi_pids.contains(pid) { continue; }
                  }
              }
              out.insert(k.clone(), Device {
                  online: false,
                  paired: true,
                  linked: false,
                  ..d.clone()
              });
          }
          for (k, d) in disc.iter() {
              if d.id.starts_with("usb:") {
                  if let Some(pid) = &d.phone_id {
                      if wifi_pids.contains(pid) { continue; }
                  }
              }
              let mut d = d.clone();
              // Pairing is per handset, not per transport: a phone paired
              // while on USB is already paired when mDNS finds its Wi-Fi entry
              // (and vice-versa). The stored caps come from the paired alias.
              let pair = paired.get(k).or_else(|| {
                  d.phone_id.as_ref().and_then(|pid| paired_by_pid.get(pid).copied())
              });
              if let Some(p) = pair {
                  d.paired = true;
                  d.caps = p.caps.clone();
              }
              out.insert(k.clone(), d);
          }
          // A stale offline cached row (e.g. the mDNS id after Wi-Fi dozed)
          // should not sit beside the same handset's live USB row.
          let online_pids: std::collections::HashSet<String> = out
              .values()
              .filter(|d| d.online)
              .filter_map(|d| d.phone_id.clone())
              .collect();
          if !online_pids.is_empty() {
              out.retain(|_, d| d.online || d.phone_id.as_ref().map(|p| !online_pids.contains(p)).unwrap_or(true));
          }
          // The live-linked device is the one the desktop is talking to right
          // now — flag it so the UI can badge it instead of guessing from
          // `online` (a phone can be online but not the active link target).
          // If the link was opened on a transport row that is now hidden
          // behind its sibling (link on USB, mDNS row showing), match by
          // phone_id so the visible row still carries the connected state.
          if let Some(id) = link_id {
              let link_pid = disc.get(&id).or_else(|| paired.get(&id)).and_then(|d| d.phone_id.clone());
              for d in out.values_mut() {
                  if d.id == id || (link_pid.is_some() && d.phone_id.is_some() && d.phone_id == link_pid) {
                      d.linked = true;
                  }
              }
          }
          out.into_values().collect()
      }

    fn emit_devices(&self) {
        if let Some(app) = self.app.lock().unwrap().as_ref() {
            let _ = app.emit("discovery", &self.merged());
        }
    }
}

/* ------------------------------------------------------------------ */
/* USB transport — adb localhost forwards (method per Zfinix/another)  */
/* ------------------------------------------------------------------ */

/// One USB phone entry in the discovered map. Address is always
/// 127.0.0.1 because adb forwards localhost:791x → device:791x over the
/// cable; pair/link/transfer code paths are unchanged.
fn usb_device_entry(serial: &str, model: &str, phone_id: Option<String>) -> Device {
    Device {
        id: format!("usb:{serial}"),
        name: if model.is_empty() { format!("USB device {serial}") } else { model.to_string() },
        address: "127.0.0.1".into(),
        caps: Capabilities {
            screen_capture: true,
            input_injection: true,
            text_input: true,
            clipboard_sync: true,
            file_transfer: true,
            notifications: true,
            battery_status: true,
            // Companion data needs an in-app opt-in after pairing, so the
            // USB fast path starts with the same defaults as mDNS.
            ..Capabilities::default()
        },
        paired: false,
        online: true,
        linked: false,
        phone_id,
    }
}

/// Ask the phone (through the USB forward) for its stable app id. Old phone
/// builds answer 404, and a phone whose app has not started yet is not
/// reachable: both yield None and the USB entry simply has no Wi-Fi alias.
async fn fetch_usb_phone_id() -> Option<String> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_millis(1200))
        .build()
        .ok()?;
    let body: serde_json::Value = client
        .get(host_url("127.0.0.1", PAIR_PORT, "/info"))
        .send()
        .await
        .ok()?
        .json()
        .await
        .ok()?;
    body.get("device_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Poll `adb devices` every 2s. On appear: set up the three port forwards
/// and insert/refresh a `usb:<serial>` device. On disappear: mark offline,
/// tear down forwards, drop the live link if it pointed at this device.
fn start_usb_watch(app: AppHandle) {
    std::thread::spawn(move || {
        let state = app.state::<LynkoState>();
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        loop {
            let devices = match tauri::async_runtime::block_on(adb::list_devices()) {
                Ok(d) => d,
                Err(_) => {
                    // adb missing entirely → nothing to do this cycle
                    if !seen.is_empty() { seen.clear(); state.emit_devices(); }
                    std::thread::sleep(Duration::from_secs(4));
                    continue;
                }
            };

            let mut changed = false;
            let current: std::collections::HashSet<String> =
                devices.iter().map(|d| d.serial.clone()).collect();

            // Disappeared devices
            for gone in seen.difference(&current) {
                let id = format!("usb:{gone}");
                let mut disc = state.discovered.lock().unwrap();
                if let Some(d) = disc.get_mut(&id) { d.online = false; }
                drop(disc);
                let mut link = state.link.lock().unwrap();
                if let Some(l) = link.as_ref() {
                    if l.device_id == id {
                        l.alive.store(false, Ordering::SeqCst);
                        *link = None;
                        drop(link);
                        if let Some(a) = state.app.lock().unwrap().as_ref() {
                            let _ = a.emit("link_state", serde_json::json!({ "connected": false }));
                            let _ = a.emit("log", serde_json::json!({ "msg": "usb device unplugged" }));
                        }
                    }
                }
                let _ = tauri::async_runtime::block_on(adb::remove_all_forwards(gone));
                changed = true;
            }

            // Appeared / still-present devices
            for dev in &devices {
                let id = format!("usb:{}", dev.serial);
                if seen.contains(&dev.serial) {
                    // Refresh online flag if a previous cycle marked it offline
                    let mut disc = state.discovered.lock().unwrap();
                    if let Some(d) = disc.get_mut(&id) {
                        if !d.online { d.online = true; changed = true; }
                    }
                    let needs_pid = disc.get(&id).map(|d| d.phone_id.is_none()).unwrap_or(false);
                    drop(disc);
                    // The app may have started after adb first saw the cable.
                    if needs_pid {
                        if let Some(pid) = tauri::async_runtime::block_on(fetch_usb_phone_id()) {
                            if let Some(d) = state.discovered.lock().unwrap().get_mut(&id) {
                                d.phone_id = Some(pid);
                                changed = true;
                            }
                        }
                    }
                    continue;
                }
                match tauri::async_runtime::block_on(adb::setup_forwards(&dev.serial)) {
                    Ok(()) => {
                        let phone_id = tauri::async_runtime::block_on(fetch_usb_phone_id());
                        state.discovered.lock().unwrap().insert(
                            id.clone(),
                            usb_device_entry(&dev.serial, &dev.model, phone_id),
                        );
                        if let Some(a) = state.app.lock().unwrap().as_ref() {
                            let _ = a.emit("log", serde_json::json!({ "msg": format!("usb device connected: {}", dev.model) }));
                        }
                        seen.insert(dev.serial.clone());
                        changed = true;
                    }
                    Err(e) => {
                        if let Some(a) = state.app.lock().unwrap().as_ref() {
                            let _ = a.emit("log", serde_json::json!({ "msg": format!("usb forward setup failed for {}: {e}", dev.model) }));
                        }
                    }
                }
            }

            if changed { state.emit_devices(); }
            std::thread::sleep(Duration::from_secs(2));
        }
    });
}

fn pairs_path(app: &AppHandle) -> std::path::PathBuf {
    app.path().app_config_dir().unwrap().join("pairs.json")
}

fn load_pairs(app: &AppHandle) -> HashMap<String, Device> {
    let path = pairs_path(app);
    std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_pairs(app: &AppHandle, paired: &HashMap<String, Device>) {
    // Surface failures: silently losing the pairings file means the user has to
    // re-enter the phone PIN and blames the pairing, not the disk.
    use tauri::Emitter;
    let path = pairs_path(app);
    let result = serde_json::to_string_pretty(paired)
        .map_err(|e| e.to_string())
        .and_then(|json| {
            std::fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
            std::fs::write(&path, json).map_err(|e| e.to_string())
        });
    if let Err(e) = result {
        let _ = app.emit("log", serde_json::json!({ "msg": format!("could not save pairings: {e}") }));
    }
}

/* ------------------------------------------------------------------ */
/* discovery — continuous mDNS browser pushing events                  */
/* ------------------------------------------------------------------ */

fn start_discovery(app: AppHandle) {
    std::thread::spawn(move || {
        let state = app.state::<LynkoState>();
        let mdns = match ServiceDaemon::new() {
            Ok(m) => m,
            Err(e) => { eprintln!("mDNS daemon: {e}"); return; }
        };
        let receiver = match mdns.browse(SERVICE_TYPE) {
            Ok(r) => r,
            Err(e) => { eprintln!("mDNS browse: {e}"); return; }
        };
        loop {
            match receiver.recv_timeout(Duration::from_millis(800)) {
                Ok(ServiceEvent::ServiceResolved(info)) => {
                    let name = info
                        .get_property("pretty_name")
                        .map(|p| p.val_str().to_string())
                        .unwrap_or_else(|| info.get_fullname().to_string());
                    let addrs: Vec<_> = info.get_addresses().iter().cloned().collect();
                    // Prefer IPv4 for outbound HTTP/WS — Windows rejects IPv6
                    // link-local zone IDs in URLs even with %25 escaping.
                    let address = addrs
                        .iter()
                        .find(|ip| ip.is_ipv4())
                        .or_else(|| addrs.first())
                        .map(|ip| ip.to_string())
                        .unwrap_or_else(|| "unknown".into());
                    // Phone advertises "cap" (and legacy "caps") — read either.
                    let caps = info
                        .get_property("cap")
                        .or_else(|| info.get_property("caps"))
                        .map(|p| Capabilities::from_txt(p.val_str()))
                        .unwrap_or_default();
                    let id = info.get_fullname().to_string();
                    let phone_id = info
                        .get_property("did")
                        .map(|p| p.val_str().trim().to_string())
                        .filter(|s| !s.is_empty());
                    state.discovered.lock().unwrap().insert(
                        id.clone(),
                        Device { id, name, address, caps, paired: false, online: true, linked: false, phone_id },
                    );
                    state.emit_devices();
                }
                Ok(ServiceEvent::ServiceRemoved(_, fullname)) => {
                    let mut disc = state.discovered.lock().unwrap();
                    if let Some(d) = disc.get_mut(&fullname) { d.online = false; }
                    drop(disc);
                    state.emit_devices();
                }
                Ok(_) => {}
                Err(_) => {}
            }
        }
    });
}

/* ------------------------------------------------------------------ */
/* pairing                                                             */
/* ------------------------------------------------------------------ */

fn ws_host(address: &str) -> String {
    if address.matches(':').count() > 1 {
        format!("[{}]", address.replace('%', "%25"))
    } else {
        address.to_string()
    }
}

fn host_url(address: &str, port: u16, path: &str) -> String {
    format!("http://{}:{}{}", ws_host(address), port, path)
}

// A USB cable only proves ADB is reachable, not that Lynko has started.
async fn pairing_service_ready(address: &str) -> bool {
    let Ok(client) = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(2)).build() else { return false; };
    // GET carries no PIN and cannot approve pairing. The existing server
    // responds with its typed rejection, proving the pairing handler is live.
    let Ok(response) = client.get(host_url(address, PAIR_PORT, "/pair")).send().await else { return false; };
    if !response.status().is_success() { return false; }
    let Ok(body) = response.json::<serde_json::Value>().await else { return false; };
    body["ok"] == false && body["error"] == "bad pin"
}

#[tauri::command]
async fn check_pairing_ready(state: State<'_, LynkoState>, device_id: String) -> Result<bool, String> {
    let device = state.discovered.lock().unwrap().get(&device_id).cloned().ok_or("Device disconnected")?;
    Ok(pairing_service_ready(&device.address).await)
}

#[tauri::command]
async fn pair_device(
    state: State<'_, LynkoState>,
    device_id: String,
    pin: String,
    desktop_name: String,
) -> Result<Device, String> {
    let device = {
        let disc = state.discovered.lock().unwrap();
        disc.get(&device_id).cloned().ok_or("device not found — scan first")?
    };

    let req = PairRequest { protocol_version: PROTOCOL_VERSION, pin, desktop_name };
    let url = host_url(&device.address, PAIR_PORT, "/pair");
    let pair: PairResponse = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|e| e.to_string())?
        .post(&url)
        .json(&req)
        .send()
        .await
        .map_err(|e| format!("phone unreachable: {e}"))?
        .json()
        .await
        .map_err(|e| e.to_string())?;

    if !pair.ok {
        return Err(pair.error.unwrap_or_else(|| "phone rejected pairing".into()));
    }

    let mut device = device;
    device.paired = true;
    device.caps = pair.capabilities;
    device.name = pair.device_name;

    let app = state.app.lock().unwrap().clone().ok_or("app not ready")?;
    { let mut paired = state.paired.lock().unwrap(); paired.insert(device.id.clone(), device.clone()); save_pairs(&app, &paired); }
    state.emit_devices();
    connect_inner(&state, &device.id).ok();
    Ok(device)
}

#[tauri::command]
fn forget_device(state: State<'_, LynkoState>, device_id: String) -> Result<(), String> {
    let app = state.app.lock().unwrap().clone().ok_or("app not ready")?;
    { let mut paired = state.paired.lock().unwrap(); paired.remove(&device_id); save_pairs(&app, &paired); }
    // Drop the link lock BEFORE calling emit_devices — merged() re-locks it,
    // so holding it here deadlocks the entire UI (Tauri command thread hangs,
    // WebView freezes, app shows "Not Responding").
    {
        let mut link = state.link.lock().unwrap();
        if let Some(l) = link.as_ref() {
            if l.device_id == device_id { l.alive.store(false, Ordering::SeqCst); *link = None; }
        }
    }
    state.emit_devices();
    Ok(())
}

/* ------------------------------------------------------------------ */
/* control link — async WebSocket to the phone                         */
/* ------------------------------------------------------------------ */

/// Ordered dial candidates for one paired handset: **direct Wi-Fi first**,
/// then the adb USB forward (`127.0.0.1`) as fallback. The two entries are
/// correlated by `phone_id`; without it we only know the entry's own address.
/// Unit-tested in `transport_tests` without needing real Wi-Fi + cable.
fn link_candidates(state: &LynkoState, device: &Device) -> Vec<(String, &'static str)> {
    fn is_usb(d: &Device) -> bool { d.address == "127.0.0.1" || d.id.starts_with("usb:") }
    let mut out: Vec<(String, &'static str)> = Vec::new();
    fn push(out: &mut Vec<(String, &'static str)>, addr: String, transport: &'static str) {
        if !addr.is_empty() && addr != "unknown" && !out.iter().any(|(a, _)| *a == addr) {
            out.push((addr, transport));
        }
    }
    // 1. Direct LAN address (own entry, or a paired/discovered Wi-Fi alias of
    //    the same handset when this row came from USB).
    if !is_usb(device) {
        push(&mut out, device.address.clone(), "wifi");
    }
    if let Some(pid) = device.phone_id.as_deref() {
        {
            let disc = state.discovered.lock().unwrap();
            if let Some(sib) = disc.values().find(|d| !is_usb(d) && d.online && d.phone_id.as_deref() == Some(pid)) {
                push(&mut out, sib.address.clone(), "wifi");
            }
            if !is_usb(device) {
                if disc.values().any(|d| is_usb(d) && d.online && d.phone_id.as_deref() == Some(pid)) {
                    push(&mut out, "127.0.0.1".into(), "usb");
                }
            }
        }
        if is_usb(device) {
            // USB-paired phone: try its remembered Wi-Fi address first, when
            // we know it, then the cable.
            let paired = state.paired.lock().unwrap();
            if let Some(sib) = paired.values().find(|d| !is_usb(d) && d.phone_id.as_deref() == Some(pid)) {
                push(&mut out, sib.address.clone(), "wifi");
            }
        }
    }
    // 2. The cable itself.
    if is_usb(device) {
        push(&mut out, "127.0.0.1".into(), "usb");
    }
    if out.is_empty() {
        push(&mut out, device.address.clone(), "wifi");
    }
    out
}

/// Find the visible row for a device id. Reconnect timers keep the id they
/// started with, but once the same handset's other transport row takes over
/// (mDNS row replaces a USB row or vice-versa) that id is hidden by `merged`.
/// Resolve it through `phone_id` to the row the user can actually see.
fn resolve_device(state: &LynkoState, device_id: &str) -> Option<Device> {
    let merged = state.merged();
    if let Some(d) = merged.iter().find(|d| d.id == device_id) {
        return Some(d.clone());
    }
    let pid = {
        let disc = state.discovered.lock().unwrap();
        let paired = state.paired.lock().unwrap();
        disc.get(device_id).or_else(|| paired.get(device_id)).and_then(|d| d.phone_id.clone())
    }?;
    merged.iter().find(|d| d.phone_id.as_deref() == Some(pid.as_str()) && d.online)
        .or_else(|| merged.iter().find(|d| d.phone_id.as_deref() == Some(pid.as_str())))
        .cloned()
}

fn connect_inner(state: &LynkoState, device_id: &str) -> Result<(), String> {
    {
        let link = state.link.lock().unwrap();
        if let Some(l) = link.as_ref() {
            if l.device_id == device_id && l.alive.load(Ordering::SeqCst) { return Ok(()); }
        }
    }

    let device = resolve_device(state, device_id).ok_or("unknown device")?;
    // mDNS expiry is unreliable (Android dozes multicast) — a paired device
    // that stopped advertising may still be reachable at its cached address.
    // Try the dial anyway; run_link reports the failure if it's really gone.
    if !device.online && !device.paired {
        return Err(format!("{} is offline", device.name));
    }

    let app = state.app.lock().unwrap().clone().ok_or("app not ready")?;
    let (tx, rx) = tokio_mpsc::channel::<Message>(512);
    let alive = Arc::new(AtomicBool::new(true));

    { let mut link = state.link.lock().unwrap(); *link = Some(LinkHandle { device_id: device.id.clone(), device_name: device.name.clone(), device_address: device.address.clone(), tx: tx.clone(), alive: alive.clone() }); }

    let gen = state.link_gen.fetch_add(1, Ordering::SeqCst) + 1;
    let candidates = link_candidates(state, &device);
    let route_preview = candidates.iter().map(|(a, t)| format!("{} {a}", t)).collect::<Vec<_>>().join(" → ");
    let _ = app.emit("log", serde_json::json!({ "msg": format!("link connecting to {} ({})", device.name, route_preview) }));

    tauri::async_runtime::spawn(run_link(app.clone(), device, candidates, tx, rx, alive.clone(), gen));
    Ok(())
}

async fn run_link(
    app: AppHandle,
    device: Device,
    candidates: Vec<(String, &'static str)>,
    _tx: tokio_mpsc::Sender<Message>,
    mut rx: tokio_mpsc::Receiver<Message>,
    alive: Arc<AtomicBool>,
    gen: u64,
) {
    use tauri::{Emitter, Manager};

    // Direct-first fallback: walk the candidate routes in order (Wi-Fi then
    // adb-USB). Each dial is capped — a stale cached address can hang the OS
    // TCP connect ~20s and leave the UI on "Connecting…" forever.
    let mut chosen = None;
    let mut used_addr = device.address.clone();
    let mut used_transport = "wifi";
    let mut used_fallback = false;
    for (idx, (addr, transport)) in candidates.iter().enumerate() {
        let url = format!("ws://{}:{}/link", ws_host(addr), LINK_PORT);
        let cap = if *transport == "usb" { Duration::from_secs(4) } else { Duration::from_secs(6) };
        match tokio::time::timeout(cap, tokio_tungstenite::connect_async(&url)).await {
            Ok(Ok((s, _))) => {
                used_addr = addr.clone();
                used_transport = transport;
                used_fallback = idx > 0;
                chosen = Some(s);
                break;
            }
            Err(_) => {
                let _ = app.emit("log", serde_json::json!({ "msg": format!("link timed out on {transport} route ({addr})") }));
            }
            Ok(Err(e)) => {
                let _ = app.emit("log", serde_json::json!({ "msg": format!("link failed on {transport} route ({addr}): {e}") }));
            }
        }
    }
    let Some(ws_stream) = chosen else {
        alive.store(false, Ordering::SeqCst);
        let _ = app.emit("link_state", serde_json::json!({ "connected": false }));
        let _ = app.emit("log", serde_json::json!({ "msg": format!("link failed: no reachable route to {}", device.name) }));
        // Dial failed (e.g. VPN just came up) — retry with backoff instead
        // of silently giving up. The phone's VpnGuard recreates its
        // listeners within ~1s of a network change.
        spawn_reconnect(app.clone(), device.id.clone(), gen);
        return;
    };

    // File uploads reuse LinkHandle.device_address; point it at the transport
    // that actually came up (USB fallback => 127.0.0.1) so LocalSend prepare/
    // upload uses the same working route as the control link.
    {
        let state = app.state::<LynkoState>();
        let mut link = state.link.lock().unwrap();
        if let Some(l) = link.as_mut() {
            if l.device_id == device.id { l.device_address = used_addr.clone(); }
        }
    }
    let _ = app.emit("link_state", serde_json::json!({
        "connected": true,
        "device_id": &device.id,
        "transport": used_transport,
        "fallback": used_fallback,
        "address": used_addr,
    }));
    let _ = app.emit("log", serde_json::json!({ "msg": format!("link UP to {} via {}{}", device.name, used_transport, if used_fallback { " fallback" } else { "" }) }));
    app.state::<LynkoState>().emit_devices();

    let (mut ws_sink, mut ws_src) = ws_stream.split();

    // Announce ourselves on the wire so the phone can label the desktop in
    // its share-sheet peer picker (it otherwise only has the socket IP).
    {
        let hello = hello_frame(&desktop_name());
        let _ = ws_sink.send(Message::Text(hello.into())).await;
    }

    // writer: rx channel → ws_sink
    {
        let alive_w = alive.clone();
        tokio::spawn(async move {
            while alive_w.load(Ordering::SeqCst) {
                match tokio::time::timeout(Duration::from_millis(300), rx.recv()).await {
                    Ok(Some(msg)) => { if ws_sink.send(msg).await.is_err() { break; } }
                    Ok(None) => break,
                    Err(_) => continue,
                }
            }
        });
    }

    // reader: ws_src → Tauri events
    while alive.load(Ordering::SeqCst) {
        match tokio::time::timeout(Duration::from_secs(30), ws_src.next()).await {
            Ok(Some(Ok(Message::Text(txt)))) => {
                share_receive::expire(&app,gen);
                if txt.len() <= 70000 {
                    if let Ok(v)=serde_json::from_str::<serde_json::Value>(&txt) {
                        if let Some(t)=v.get("t").and_then(|v|v.as_str()).filter(|t|t.starts_with("share_")) {
                            share_receive::handle(&app,&_tx,gen,t,&v["d"]);
                            continue;
                        }
                    }
                }
                if let Ok(ev) = serde_json::from_str::<Event>(&txt) {
                    let _ = app.emit("link_event", &ev);
                }
            }
            Ok(Some(Ok(Message::Binary(bin)))) => {
                use lynko_core::DecodedFrame;
                match lynko_core::decode_frame(&bin) {
                    DecodedFrame::Chunk { id, data } => {
                        let _ = app.emit("file_chunk", serde_json::json!({ "id": &id, "len": data.len() }));
                    }
                    _ => {
                        // Screen frame (b"LV1" + raw JPEG bytes): stash the JPEG
                        // in memory and bump the sequence. The WebView loads it
                        // from the localhost frame server below — no base64, no
                        // JSON, no asset-protocol scope to fight.
                        if bin.len() > 3 && &bin[..3] == lynko_core::FRAME_MAGIC {
                            if let Some(st) = app.try_state::<LynkoState>() {
                                *st.latest_frame.lock().unwrap() = bin[3..].to_vec();
                                st.frame_seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            }
                        }
                        // Audio chunk (b"LA1" + header + PCM i16 LE): forward PCM to player.
                        // Raw bytes over the localhost audio server, NOT a Tauri
                        // event: at 48 kHz a 20ms chunk is 960 samples, and
                        // JSON-encoding that many numbers per chunk (plus the
                        // bridge's own overhead) is what made the audio stutter.
                        if let Some((rate, chans, count, samples)) = lynko_core::parse_audio_chunk(&bin) {
                            let mut body = Vec::with_capacity(samples.len() * 2);
                            for s in samples {
                                body.extend_from_slice(&s.to_le_bytes());
                            }
                            audio_server::push(rate, chans, body);
                        }
                    }
                }
            }
            // Idle for 30s is NOT death: with screen streaming off (or the user
            // just not typing) the phone sends nothing, and tearing the link
            // down here made desktop reconnect every 30s forever. Ping instead —
            // a dead TCP shows up as a failed send, a live one answers pong.
            Err(_) => {
                let _ = _tx.send(Message::Ping(Vec::new().into())).await;
            }
            Ok(Some(Ok(Message::Close(_)))) | Ok(None) => break,
            _ => {}
        }
    }

    share_receive::clear(gen);
    alive.store(false, Ordering::SeqCst);
    let _ = app.emit("link_state", serde_json::json!({ "connected": false }));
    let _ = app.emit("log", serde_json::json!({ "msg": "link dropped" }));

    // Auto-reconnect after a mid-session drop (VPN toggle, Wi-Fi blip, MIUI
    // doze). `disconnect`/`forget` REPLACE the handle or clear it; a stale
    // entry for the same device here means the drop was not user-forced.
    // (alive was just set false at the top — the entry's mere presence for
    // this device is what distinguishes drop from explicit disconnect.)
    {
        let state = app.state::<LynkoState>();
        let link = state.link.lock().unwrap();
        if let Some(l) = link.as_ref() {
            if l.device_id == device.id {
                spawn_reconnect(app.clone(), device.id.clone(), gen);
            }
        }
    }
}

/// Backoff-reconnect loop for a dropped link. Stops when a fresh link takes
/// over (connect_inner replaces the handle) or the device is forgotten.
/// Honors the Settings → auto-reconnect toggle.
fn spawn_reconnect(app: AppHandle, device_id: String, gen: u64) {
    if !app.state::<LynkoState>().auto_reconnect.load(Ordering::SeqCst) {
        let _ = app.emit("log", serde_json::json!({ "msg": "link dropped (auto-reconnect off)" }));
        return;
    }
    tauri::async_runtime::spawn(async move {
        // First attempt fires immediately: the phone's link server is still
        // alive (VpnGuard doesn't restart it), so the TCP reconnect should
        // succeed on first try. Only fall back to backoff on repeated failure.
        let mut delay = Duration::ZERO;
        loop {
            tokio::time::sleep(delay).await;
            // Stop if a new connection replaced us or the device was forgotten.
            {
                let state = app.state::<LynkoState>();
                if state.link_gen.load(Ordering::SeqCst) != gen { return; }
                let link = state.link.lock().unwrap();
                match link.as_ref() {
                    None => return,            // forgotten
                    Some(l) if l.device_id == device_id && !l.alive.load(Ordering::SeqCst) => {}
                    Some(_) => return,         // different device took over
                }
            }
            let state = app.state::<LynkoState>();
            match connect_inner(&state, &device_id) {
                Ok(()) => return,
                // First retry is immediate (delay starts ZERO); after the
                // first failure jump to 1s, then exponential to 15s cap.
                Err(_) => { delay = if delay.is_zero() { Duration::from_secs(1) } else { std::cmp::min(delay * 2, Duration::from_secs(15)) }; }
            }
        }
    });
}

#[tauri::command]
fn connect(state: State<'_, LynkoState>, device_id: String) -> Result<(), String> {
    connect_inner(&state, &device_id)
}

#[tauri::command]
fn disconnect(state: State<'_, LynkoState>) -> Result<(), String> {
    let mut link = state.link.lock().unwrap();
    if let Some(l) = link.take() { l.alive.store(false, Ordering::SeqCst); }
    if let Some(app) = state.app.lock().unwrap().as_ref() {
        let _ = app.emit("link_state", serde_json::json!({ "connected": false }));
    }
    Ok(())
}

/// Settings → auto-reconnect toggle (real, not decorative): false means a
/// dropped link stays down until the user reconnects manually.
#[tauri::command]
fn set_auto_reconnect(state: State<'_, LynkoState>, on: bool) -> Result<(), String> {
    state.auto_reconnect.store(on, Ordering::SeqCst);
    Ok(())
}

/// Async variant for high-rate commands (drag moves). Waits for channel
/// space instead of try_send silently dropping on Full — a dropped move is
/// an invisible dead swipe; a timed-out one is a visible error.
async fn send_cmd_a(state: State<'_, LynkoState>, cmd: &Command) -> Result<(), String> {
    let (tx, alive) = {
        let link = state.link.lock().unwrap();
        let l = link.as_ref().ok_or("no phone connected")?;
        (l.tx.clone(), l.alive.clone())
    };
    if !alive.load(Ordering::SeqCst) { return Err("link is down".into()); }
    let json = serde_json::to_string(cmd).map_err(|e| e.to_string())?;
    match tokio::time::timeout(Duration::from_millis(400), tx.send(Message::text(json))).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(e)) => Err(format!("send closed: {e}")),
        Err(_) => Err("send backpressure timeout".into()),
    }
}

/// Send a JSON command over the link.
fn send_cmd(state: &LynkoState, cmd: &Command) -> Result<(), String> {
    let link = state.link.lock().unwrap();
    let l = link.as_ref().ok_or("no phone connected")?;
    if !l.alive.load(Ordering::SeqCst) { return Err("link is down".into()); }
    let json = serde_json::to_string(cmd).map_err(|e| e.to_string())?;
    l.tx.try_send(Message::text(json)).map_err(|e| e.to_string())
}

/// Wire cap for clipboard text, shared with Android `ClipSync.MAX_TEXT_BYTES`.
/// Keeps a copied log/dump from blocking the single control WebSocket.
const MAX_CLIP_BYTES: usize = 64 * 1024;

#[tauri::command]
fn send_copy(state: State<'_, LynkoState>, text: String) -> Result<(), String> {
    if text.is_empty() { return Err("clipboard text is empty".into()); }
    if text.len() > MAX_CLIP_BYTES {
        return Err(format!("clipboard text is {} bytes; limit is {} KiB", text.len(), MAX_CLIP_BYTES / 1024));
    }
    send_cmd(&state, &Command::Copy { text })
}

#[tauri::command]
fn notif_reply(state: State<'_, LynkoState>, app: String, notifId: i32, text: String) -> Result<(), String> {
    send_cmd(&state, &Command::NotifReply { app, notif_id: notifId, text })
}

#[tauri::command]
fn request_paste(state: State<'_, LynkoState>) -> Result<(), String> {
    send_cmd(&state, &Command::Paste)
}

#[tauri::command]
fn request_status(state: State<'_, LynkoState>) -> Result<(), String> {
    send_cmd(&state, &Command::StatusGet)
}

/// Samsung Flow parity: "Do not disturb" in the Smart View bar. While on,
/// the phone stops relaying notifications to the desktop.
#[tauri::command]
fn set_dnd(state: State<'_, LynkoState>, on: bool) -> Result<(), String> {
    send_cmd(&state, &Command::Dnd { on })
}

/// Samsung Flow parity: request the phone's launchable apps so the desktop
/// can offer them as mirror-window favorites.
#[tauri::command]
fn request_app_list(state: State<'_, LynkoState>) -> Result<(), String> {
    send_cmd(&state, &Command::ListApps)
}

/// Samsung Flow parity: launch an app on the phone from the mirror window.
#[tauri::command]
fn launch_app(state: State<'_, LynkoState>, package: String) -> Result<(), String> {
    send_cmd(&state, &Command::LaunchApp { package })
}

#[tauri::command]
fn sms_threads(state: State<'_, LynkoState>) -> Result<(), String> {
    send_cmd(&state, &Command::SmsThreads)
}

#[tauri::command]
fn sms_messages(state: State<'_, LynkoState>, threadId: i64, limit: Option<u32>) -> Result<(), String> {
    send_cmd(&state, &Command::SmsMessages { thread_id: threadId, limit: limit.unwrap_or(50) })
}

#[tauri::command]
fn sms_send(state: State<'_, LynkoState>, address: String, body: String) -> Result<(), String> {
    send_cmd(&state, &Command::SmsSend { address, body })
}

#[tauri::command]
fn call_log(state: State<'_, LynkoState>, limit: Option<u32>) -> Result<(), String> {
    send_cmd(&state, &Command::CallLog { limit: limit.unwrap_or(50) })
}

/// `action` is `dial` | `answer` | `end`.
#[tauri::command]
fn call_action(state: State<'_, LynkoState>, action: String, number: Option<String>) -> Result<(), String> {
    let action = match action.as_str() {
        "dial" => CallAction::Dial,
        "answer" => CallAction::Answer,
        "end" => CallAction::End,
        _ => return Err(format!("unknown call action: {action}")),
    };
    send_cmd(&state, &Command::CallAction { action, number })
}

#[tauri::command]
fn media_get(state: State<'_, LynkoState>) -> Result<(), String> {
    send_cmd(&state, &Command::MediaGet)
}

/// `action` is `toggle` | `play` | `pause` | `next` | `prev`.
#[tauri::command]
fn media_control(state: State<'_, LynkoState>, action: String) -> Result<(), String> {
    let action = match action.as_str() {
        "toggle" => MediaAction::Toggle,
        "play" => MediaAction::Play,
        "pause" => MediaAction::Pause,
        "next" => MediaAction::Next,
        "prev" => MediaAction::Prev,
        _ => return Err(format!("unknown media action: {action}")),
    };
    send_cmd(&state, &Command::MediaControl { action })
}

#[tauri::command]
fn photo_list(state: State<'_, LynkoState>, offset: Option<u32>, limit: Option<u32>) -> Result<(), String> {
    send_cmd(&state, &Command::PhotoList { offset: offset.unwrap_or(0), limit: limit.unwrap_or(60) })
}

#[tauri::command]
fn photo_fetch(state: State<'_, LynkoState>, id: String, full: Option<bool>) -> Result<(), String> {
    send_cmd(&state, &Command::PhotoFetch { id, full: full.unwrap_or(false) })
}

#[tauri::command]
fn ring_phone(state: State<'_, LynkoState>, on: bool) -> Result<(), String> {
    send_cmd(&state, &Command::Ring { on })
}

#[tauri::command]
fn device_info(state: State<'_, LynkoState>) -> Result<(), String> {
    send_cmd(&state, &Command::DeviceInfo)
}

/// Save phone-provided image bytes (base64) into Pictures/Lynko.
/// The name comes from the phone, so it is reduced to a safe basename here.
#[tauri::command]
fn save_photo(app: AppHandle, name: String, dataB64: String) -> Result<String, String> {
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(dataB64)
        .map_err(|e| format!("bad image data: {e}"))?;
    let safe: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        .collect();
    let name = if safe.is_empty() || safe.starts_with('.') { "photo.jpg".to_string() } else { safe };
    let dir = app.path().picture_dir().map_err(|e| e.to_string())?.join("Lynko");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let mut path = dir.join(&name);
    // Never overwrite: append a counter when the name is taken.
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) => (s.to_string(), format!(".{e}")),
        None => (name.clone(), String::new()),
    };
    let mut n = 1;
    while path.exists() {
        path = dir.join(format!("{stem}-{n}{ext}"));
        n += 1;
    }
    std::fs::write(&path, bytes).map_err(|e| e.to_string())?;
    Ok(path.to_string_lossy().into_owned())
}

/// Samsung Flow parity: "Screen capture" in the Smart View bar. Writes the
/// newest mirrored frame to Pictures/Lynko and returns the path.
///
/// The frame is the exact JPEG the desktop is already painting — no second
/// capture, no re-encode, so the file matches what is on screen.
#[tauri::command]
fn capture_screenshot(app: AppHandle, state: State<'_, LynkoState>) -> Result<String, String> {
    let bytes = state.latest_frame.lock().unwrap().clone();
    if bytes.is_empty() { return Err("no frame yet".into()); }
    let dir = app.path().picture_dir().map_err(|e| e.to_string())?.join("Lynko");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    let path = dir.join(format!("lynko-{stamp}.jpg"));
    std::fs::write(&path, &bytes).map_err(|e| e.to_string())?;
    Ok(path.to_string_lossy().to_string())
}

#[tauri::command]
fn screen_start(state: State<'_, LynkoState>) -> Result<(), String> {
    send_cmd(&state, &Command::StartScreen)
}

#[tauri::command]
fn screen_stop(state: State<'_, LynkoState>) -> Result<(), String> {
    send_cmd(&state, &Command::StopScreen)
}

#[tauri::command]
fn audio_start(state: State<'_, LynkoState>) -> Result<(), String> {
    send_cmd(&state, &Command::StartAudio)
}

#[tauri::command]
fn audio_stop(state: State<'_, LynkoState>) -> Result<(), String> {
    send_cmd(&state, &Command::StopAudio)
}

/* ------------------------------------------------------------------ */
/* input injection + WebRTC signaling                                  */
/* ------------------------------------------------------------------ */

#[tauri::command]
fn inject_tap(state: State<'_, LynkoState>, x: f32, y: f32) -> Result<(), String> {
    send_cmd(&state, &Command::Tap { x, y })
}

#[tauri::command]
fn inject_swipe(state: State<'_, LynkoState>, x1: f32, y1: f32, x2: f32, y2: f32) -> Result<(), String> {
    send_cmd(&state, &Command::Swipe { x1, y1, x2, y2 })
}

#[tauri::command]
async fn inject_drag_start(state: State<'_, LynkoState>, x: f32, y: f32, dt: Option<u32>) -> Result<(), String> {
    send_cmd_a(state, &Command::DragStart { x, y, dt: dt.unwrap_or(0) }).await
}

#[tauri::command]
async fn inject_drag_move(state: State<'_, LynkoState>, x: f32, y: f32, dt: Option<u32>) -> Result<(), String> {
    send_cmd_a(state, &Command::DragMove { x, y, dt: dt.unwrap_or(0) }).await
}

#[tauri::command]
async fn inject_drag_end(state: State<'_, LynkoState>, x: f32, y: f32, dt: Option<u32>) -> Result<(), String> {
    send_cmd_a(state, &Command::DragEnd { x, y, dt: dt.unwrap_or(0) }).await
}

#[tauri::command]
fn inject_key(state: State<'_, LynkoState>, key: String) -> Result<(), String> {
    send_cmd(&state, &Command::Key { key })
}

#[tauri::command]
fn inject_text(state: State<'_, LynkoState>, text: String) -> Result<(), String> {
    send_cmd(&state, &Command::Text { text })
}

/// Forward a WebRTC SDP/ICE blob from the frontend to the phone.
#[tauri::command]
fn send_signal(state: State<'_, LynkoState>, payload: serde_json::Value) -> Result<(), String> {
    send_cmd(&state, &Command::Signal { payload })
}

/// Re-tune the phone's capture live (long-edge pixel cap + JPEG quality).
#[tauri::command]
fn set_quality(state: State<'_, LynkoState>, max_width: u32, quality: u32) -> Result<(), String> {
    send_cmd(&state, &Command::SetQuality { max_width, quality })
}

#[tauri::command]
fn send_file(state: State<'_, LynkoState>, path: String, request_id: Option<String>) -> Result<String, String> {
    send_files_v2(state, vec![path], request_id)
}

/// Stable per-install identity (LocalSend "fingerprint": random string when
/// encryption is off — here derived from the machine name so two desktop
/// instances on one box are still distinguishable from a phone).
fn state_fingerprint(_state: &State<'_, LynkoState>) -> String {
    let host = std::env::var("COMPUTERNAME")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("HOSTNAME").ok().filter(|s| !s.is_empty()))
        .unwrap_or_else(|| "lynko-desktop".into());
    format!("lynko-{}", host.to_lowercase())
}

/// LocalSend `fileType` is a MIME type (spec 4.1), not the v1 category enum.
fn mime_of(name: &str) -> &'static str {
    let ext = std::path::Path::new(name)
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "bmp" => "image/bmp",
        "heic" => "image/heic",
        "mp4" => "video/mp4",
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "avi" => "video/x-msvideo",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "flac" => "audio/flac",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "gz" | "tgz" => "application/gzip",
        "7z" => "application/x-7z-compressed",
        "rar" => "application/vnd.rar",
        "tar" => "application/x-tar",
        "apk" => "application/vnd.android.package-archive",
        "exe" | "msi" => "application/vnd.microsoft.portable-executable",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "txt" | "log" | "md" => "text/plain",
        "json" => "application/json",
        "xml" => "application/xml",
        "csv" => "text/csv",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "js" => "text/javascript",
        _ => "application/octet-stream",
    }
}

/// Spec 4.1 `metadata.modified`: ISO-8601 UTC (e.g. 2021-01-01T12:34:56Z).
fn modified_of(path: &str) -> String {
    let t = std::fs::metadata(path).and_then(|m| m.modified()).ok();
    match t {
        Some(time) => {
            let secs = time
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            // Days since epoch -> civil date (Howard Hinnant's algorithm).
            let days = (secs / 86_400) as i64;
            let rem = (secs % 86_400) as u32;
            let z = days + 719_468;
            let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
            let doe = (z - era * 146_097) as i64;
            let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
            let y = yoe + era * 400;
            let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
            let mp = (5 * doy + 2) / 153;
            let d = doy - (153 * mp + 2) / 5 + 1;
            let m = if mp < 10 { mp + 3 } else { mp - 9 };
            let year = if m <= 2 { y + 1 } else { y };
            format!(
                "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
                year, m, d, rem / 3600, (rem % 3600) / 60, rem % 60
            )
        }
        None => String::new(),
    }
}

/// LocalSend-style session file push (Apache-2.0, localsend.org):
/// POST /api/lynko/v2/prepare-upload with a sha256 manifest → phone consents
/// → POST /api/lynko/v2/upload?sessionId&fileId per file → cancel on abort.
#[tauri::command]
fn send_files_v2(state: State<'_, LynkoState>, paths: Vec<String>, request_id: Option<String>) -> Result<String, String> {
    let (addr, device_name, app) = {
        let link = state.link.lock().unwrap();
        let l = link.as_ref().ok_or("no phone connected")?;
        let app = state.app.lock().unwrap().clone().ok_or("app not ready")?;
        (l.device_address.clone(), l.device_name.clone(), app)
    };
    let session_id = uuid::Uuid::new_v4().to_string();
    let session_id_disp = session_id.clone();

    // Build the manifest: id, fileName, size, sha256 per file.
    let mut manifest_files = Vec::new();
    let mut metas = Vec::new();
    for p in &paths {
        let mut f = std::fs::File::open(p).map_err(|e| format!("cannot open {p}: {e}"))?;
        let size = f.metadata().map_err(|e| e.to_string())?.len();
        let name = std::path::Path::new(p)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "file.bin".into());
        let id = if paths.len() == 1 { request_id.clone().unwrap_or_else(|| uuid::Uuid::new_v4().to_string()) } else { uuid::Uuid::new_v4().to_string() };
        // hash while we still have the file open, then reopen for upload
        let mut hasher = sha2::Sha256::new();
        std::io::copy(&mut f, &mut hasher).map_err(|e| e.to_string())?;
        let sha256 = format!("{:x}", hasher.finalize());
        manifest_files.push(serde_json::json!({
            "id": id, "fileName": name, "size": size,
            "fileType": mime_of(&name), "sha256": sha256,
            "metadata": { "modified": modified_of(p) },
        }));
        metas.push((id, name, size, p.clone()));
    }

    // Exact LocalSend v2.2 prepare-upload body: info + files keyed by file id.
    let mut files_map = serde_json::Map::new();
    for f in &manifest_files {
        let id = f["id"].as_str().unwrap_or("").to_string();
        files_map.insert(id, f.clone());
    }
    let manifest = serde_json::json!({
        "info": {
            "alias": whoami::fallible::username().unwrap_or_else(|_| "Desktop".into()),
            "version": "2.2",
            "deviceModel": "PC",
            "deviceType": "desktop",
            "fingerprint": state_fingerprint(&state),
            "port": TRANSFER_PORT,
            "protocol": "http",
            "download": false,
        },
        "files": files_map,
    });

    let _ = app.emit("log", serde_json::json!({ "msg": format!("transfer: asking {device_name} to accept {} file(s)", metas.len()) }));

    tauri::async_runtime::spawn(async move {
        let base = format!("http://{}:{}", ws_host(&addr), TRANSFER_PORT);
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(120))
            .build()
            .unwrap();

        // 1) prepare-upload — blocks until the user answers on the phone.
        let prep: serde_json::Value = match client
            .post(format!("{base}/api/localsend/v2/prepare-upload"))
            .json(&manifest)
            .send()
            .await
        {
            Ok(r) if r.status().as_u16() == 200 => match r.json().await {
                Ok(v) => v,
                Err(e) => {
                    let _ = app.emit("log", serde_json::json!({ "msg": format!("transfer: bad manifest reply: {e}") }));
                    for (id, name, _, _) in &metas {
                        let _ = app.emit("file_done", serde_json::json!({ "id": id, "name": name, "ok": false, "error": "bad reply" }));
                    }
                    return;
                }
            },
            Ok(r) if r.status().as_u16() == 403 => {
                let _ = app.emit("log", serde_json::json!({ "msg": "transfer declined on the phone" }));
                for (id, name, _, _) in &metas {
                    let _ = app.emit("file_done", serde_json::json!({ "id": id, "name": name, "ok": false, "error": "declined on phone" }));
                }
                return;
            }
            // Spec 4.1: 401 PIN required/invalid, 409 blocked by another session,
            // 204 finished (no transfer needed), 422 checksum mismatch.
            Ok(r) if r.status().as_u16() == 401 => {
                let _ = app.emit("log", serde_json::json!({ "msg": "transfer: phone requires a PIN" }));
                for (id, name, _, _) in &metas {
                    let _ = app.emit("file_done", serde_json::json!({ "id": id, "name": name, "ok": false, "error": "PIN required" }));
                }
                return;
            }
            Ok(r) if r.status().as_u16() == 409 => {
                let _ = app.emit("log", serde_json::json!({ "msg": "transfer: phone is busy with another session" }));
                for (id, name, _, _) in &metas {
                    let _ = app.emit("file_done", serde_json::json!({ "id": id, "name": name, "ok": false, "error": "phone busy" }));
                }
                return;
            }
            Ok(r) if r.status().as_u16() == 204 => {
                let _ = app.emit("log", serde_json::json!({ "msg": "transfer: nothing to send" }));
                for (id, name, _, _) in &metas {
                    let _ = app.emit("file_done", serde_json::json!({ "id": id, "name": name, "ok": true }));
                }
                return;
            }
            Ok(r) => {
                let _ = app.emit("log", serde_json::json!({ "msg": format!("transfer: prepare failed: {}", r.status()) }));
                for (id, name, _, _) in &metas {
                    let _ = app.emit("file_done", serde_json::json!({ "id": id, "name": name, "ok": false, "error": format!("phone: {}", r.status()) }));
                }
                return;
            }
            Err(e) => {
                let _ = app.emit("log", serde_json::json!({ "msg": format!("transfer: unreachable: {e}") }));
                for (id, name, _, _) in &metas {
                    let _ = app.emit("file_done", serde_json::json!({ "id": id, "name": name, "ok": false, "error": "phone unreachable" }));
                }
                return;
            }
        };
        let _ = prep;
        // Spec 4.1 reply: {"sessionId": "...", "files": {"<fileId>": "<token>"}}
        let remote_session = prep["sessionId"].as_str().unwrap_or("").to_string();
        let tokens = prep["files"].clone();
        if remote_session.is_empty() {
            let _ = app.emit("log", serde_json::json!({ "msg": "transfer: phone returned no sessionId" }));
            for (id, name, _, _) in &metas {
                let _ = app.emit("file_done", serde_json::json!({ "id": id, "name": name, "ok": false, "error": "no session" }));
            }
            return;
        }

        // 2) upload each file's raw bytes, streaming for incremental progress
        for (id, name, size, p) in &metas {
            let id = id.clone();
            let name = name.clone();
            let size = *size;
            let p = p.clone();
            let token = tokens[id.as_str()].as_str().unwrap_or("").to_string();
            let file = match std::fs::File::open(&p) {
                Ok(f) => f,
                Err(e) => {
                    let _ = app.emit("file_done", serde_json::json!({ "id": id, "name": name, "ok": false, "error": format!("read: {e}") }));
                    continue;
                }
            };
            let stream = FileReadStream {
                file: Some(file),
                done: 0,
                total: size,
                id: id.clone(),
                name: name.clone(),
                app: app.clone(),
            };
            let url = format!("{base}/api/localsend/v2/upload?sessionId={remote_session}&fileId={id}&token={token}");
            match client.post(url).body(reqwest::Body::wrap_stream(stream)).send().await {
                Ok(r) if r.status().as_u16() == 200 => {
                    let _ = app.emit("file_done", serde_json::json!({ "id": id, "name": name, "ok": true }));
                }
                // Spec 4.2: 422 = checksum mismatch (sha256).
                Ok(r) if r.status().as_u16() == 422 => {
                    let _ = app.emit("file_done", serde_json::json!({ "id": id, "name": name, "ok": false, "error": "checksum mismatch" }));
                    let _ = client.post(format!("{base}/api/localsend/v2/cancel?sessionId={remote_session}")).send().await;
                    return;
                }
                // Spec 4.2: 403 = invalid token or IP address.
                Ok(r) if r.status().as_u16() == 403 => {
                    let _ = app.emit("file_done", serde_json::json!({ "id": id, "name": name, "ok": false, "error": "invalid token" }));
                    let _ = client.post(format!("{base}/api/localsend/v2/cancel?sessionId={remote_session}")).send().await;
                    return;
                }
                Ok(r) => {
                    let _ = app.emit("file_done", serde_json::json!({ "id": id, "name": name, "ok": false, "error": format!("upload: {}", r.status()) }));
                    let _ = client.post(format!("{base}/api/localsend/v2/cancel?sessionId={remote_session}")).send().await;
                    return;
                }
                Err(e) => {
                    let _ = app.emit("file_done", serde_json::json!({ "id": id, "name": name, "ok": false, "error": format!("upload: {e}") }));
                    let _ = client.post(format!("{base}/api/localsend/v2/cancel?sessionId={remote_session}")).send().await;
                    return;
                }
            }
        }
        let _ = app.emit("log", serde_json::json!({ "msg": format!("transfer complete: {} file(s) → {device_name}", metas.len()) }));
    });
    Ok(session_id_disp)
}

/* ------------------------------------------------------------------ */
/* misc commands                                                       */
/* ------------------------------------------------------------------ */

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct UpdateInfo {
    pub current_version: String,
    pub latest_version: String,
    pub release_name: String,
    pub release_notes: String,
    pub published_at: String,
    pub html_url: String,
    pub has_update: bool,
    /// Installer asset this build can fetch itself; empty when the release
    /// ships nothing runnable on this platform (the UI falls back to the page).
    pub download_url: String,
}

/// The installer to hand to `download_update`, for the platform we're on.
fn installer_asset(r: &serde_json::Value) -> String {
    let want: &[&str] = if cfg!(windows) {
        &["x64-setup.exe", ".msi"]
    } else if cfg!(target_os = "macos") {
        &[".dmg"]
    } else {
        &[".AppImage", ".deb"]
    };
    let empty = Vec::new();
    let assets = r.get("assets").and_then(|v| v.as_array()).unwrap_or(&empty);
    for suffix in want {
        if let Some(u) = assets
            .iter()
            .filter_map(|a| a.get("browser_download_url").and_then(|v| v.as_str()))
            .find(|u| u.ends_with(suffix))
        {
            return u.to_string();
        }
    }
    String::new()
}

/// Query the latest GitHub Release for Lynko. Fallback to /releases (taking the
/// first entry) if /latest 404s (e.g. only pre-releases/continuous tags exist).
/// Results cached for 10 minutes to respect the 60 req/hr unauth GitHub limit.
#[tauri::command]
async fn check_update() -> Result<UpdateInfo, String> {
    static CACHE: tokio::sync::Mutex<Option<(std::time::Instant, UpdateInfo)>> =
        tokio::sync::Mutex::const_new(None);

    let mut lock = CACHE.lock().await;
    if let Some((when, ref info)) = *lock {
        if when.elapsed() < std::time::Duration::from_secs(600) {
            return Ok(info.clone());
        }
    }

    let client = reqwest::Client::builder()
        .user_agent("Lynko-Desktop/0.1.0 (https://github.com/ErfanBagheri404/Lynko)")
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())?;

    // One deterministic source: the newest published semver release. `/latest`
    // and the list endpoint disagree (rate limits, the `continuous` tag), which
    // made the modal flip between a detailed body and a bare changelog link.
    let url = "https://api.github.com/repos/ErfanBagheri404/Lynko/releases?per_page=30";
    let resp = client.get(url).send().await.map_err(|e| format!("Network error: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("GitHub API returned {}", resp.status()));
    }
    let list: Vec<serde_json::Value> = resp.json().await.map_err(|e| e.to_string())?;
    let json_val = list
        .into_iter()
        .filter(|r| {
            r.get("draft").and_then(|v| v.as_bool()) != Some(true)
                && r.get("prerelease").and_then(|v| v.as_bool()) != Some(true)
                && parse_semver(tag_of(r)).is_some()
        })
        .max_by_key(|r| parse_semver(tag_of(r)))
        .ok_or_else(|| "No releases found".to_string())?;

    let tag = json_val
        .get("tag_name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let name = json_val
        .get("name")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(&tag)
        .to_string();
    let body = json_val
        .get("body")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let published_at = json_val
        .get("published_at")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let html_url = json_val
        .get("html_url")
        .and_then(|v| v.as_str())
        .unwrap_or("https://github.com/ErfanBagheri404/Lynko/releases")
        .to_string();

    let cur = env!("CARGO_PKG_VERSION").to_string();
    let clean_tag = tag.trim_start_matches('v').to_string();

    // Semver check: parse major.minor.patch. Fallback: string inequality.
    let has_update = is_newer(&cur, &clean_tag);

    let download_url = installer_asset(&json_val);

    let info = UpdateInfo {
        current_version: cur,
        latest_version: clean_tag,
        release_name: name,
        release_notes: body,
        published_at,
        html_url,
        has_update,
        download_url,
    };
    *lock = Some((std::time::Instant::now(), info.clone()));
    Ok(info)
}

fn tag_of(r: &serde_json::Value) -> &str {
    r.get("tag_name").and_then(|v| v.as_str()).unwrap_or("").trim_start_matches('v')
}

fn parse_semver(s: &str) -> Option<(u32, u32, u32)> {
    let parts: Vec<&str> = s.split('.').collect();
    if parts.len() < 2 {
        return None;
    }
    let maj = parts[0].parse().ok()?;
    let min = parts[1].parse().ok()?;
    let pat = parts.get(2).and_then(|p| p.split('-').next()).and_then(|p| p.parse().ok()).unwrap_or(0);
    Some((maj, min, pat))
}

fn is_newer(current: &str, candidate: &str) -> bool {
    if candidate.is_empty() || candidate == current {
        return false;
    }
    match (parse_semver(current), parse_semver(candidate)) {
        (Some((c1, c2, c3)), Some((n1, n2, n3))) => (n1, n2, n3) > (c1, c2, c3),
        // If candidate is a continuous build or non-semver tag, don't flag as newer than release
        _ => false,
    }
}

/// Build version from Cargo.toml — the only version the release workflow stamps
/// for every surface. The status bar used to hardcode v0.1.0 (issue #29, BUG-005).
#[tauri::command]
fn app_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[tauri::command]
fn protocol_info() -> serde_json::Value {
    serde_json::json!({ "protocol_version": PROTOCOL_VERSION, "service_type": SERVICE_TYPE })
}

#[tauri::command]
fn list_devices(state: State<'_, LynkoState>) -> Vec<Device> {
    state.merged()
}

/// Reveal a received file in the OS file manager. Uses the platform's own
/// opener so no shell plugin is needed: explorer /select on Windows,
/// open -R on macOS, xdg-open on Linux.
#[tauri::command]
fn reveal_path(path: String) -> Result<(), String> {
    let p = std::path::Path::new(&path);
    if !p.exists() {
        return Err("file no longer exists".into());
    }
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("explorer")
            .arg(format!("/select,{}", p.to_string_lossy()))
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .args(["-R", &p.to_string_lossy()])
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open")
            .arg(p.parent().unwrap_or(p))
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Open an external release page in the default browser. Tauri's WebView
/// swallows window.open because no on_new_window handler is registered.
#[tauri::command]
fn open_external(url: String) -> Result<(), String> {
    if !url.starts_with("https://github.com/ErfanBagheri404/Lynko") {
        return Err("blocked URL".into());
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        std::process::Command::new("cmd")
            .args(["/C", "start", "", &url])
            .creation_flags(0x08000000)
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(&url)
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open")
            .arg(&url)
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// `Content-Range: bytes <start>-<end>/<total>` → `(start, end, total)`.
fn content_range(resp: &reqwest::Response) -> Option<(u64, u64, u64)> {
    let value = resp.headers().get(reqwest::header::CONTENT_RANGE)?.to_str().ok()?;
    let (range, total) = value.trim().strip_prefix("bytes")?.trim().split_once('/')?;
    let (start, end) = range.split_once('-')?;
    Some((
        start.trim().parse().ok()?,
        end.trim().parse().ok()?,
        total.trim().parse().ok()?,
    ))
}

/// The asset length alone, from either `bytes 0-99/100` or `bytes */100`.
fn content_range_total(resp: &reqwest::Response) -> Option<u64> {
    let value = resp.headers().get(reqwest::header::CONTENT_RANGE)?.to_str().ok()?;
    value.rsplit('/').next()?.trim().parse().ok()
}

/// A fresh `.part` per download: two processes updating at once must never
/// share a file, and bytes left by an earlier asset can never be resumed.
fn unique_part(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    dir.join(format!("{name}.{}.{nonce}.part", std::process::id()))
}

/// The asset representation, so a resume can prove the bytes on disk and the
/// bytes the server is about to send belong to the same release.
fn asset_validator(resp: &reqwest::Response) -> Option<String> {
    ["etag", "last-modified"].iter().find_map(|h| {
        resp.headers()
            .get(*h)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    })
}

/// One pass over [download_to]'s URL: resume from whatever bytes this call
/// already wrote, or start over from zero. Streams into `part`; never renames.
async fn download_once(
    client: &reqwest::Client,
    url: &str,
    part: &std::path::Path,
    validator: &mut Option<String>,
    emit: &(dyn Fn(u64, u64) + Send + Sync),
) -> Result<u64, String> {
    use std::io::Write;
    let have = std::fs::metadata(part).map(|m| m.len()).unwrap_or(0);
    let mut req = client.get(url);
    if have > 0 {
        req = req.header(reqwest::header::RANGE, format!("bytes={have}-"));
        if let Some(v) = validator.as_deref() {
            req = req.header(reqwest::header::IF_RANGE, v);
        }
    }
    let resp = req.send().await.map_err(|e| format!("Network error: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        // "bytes */N" means the asset ended exactly where our .part does: the
        // body did arrive, only the connection closing looked like an error.
        if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE && have > 0 {
            let complete = content_range_total(&resp).is_some_and(|total| total == have);
            let same = match asset_validator(&resp) {
                Some(now) => validator.as_deref() == Some(now.as_str()),
                None => true,
            };
            if complete && same {
                emit(have, have);
                return Ok(have);
            }
            std::fs::remove_file(part).map_err(|e| e.to_string())?;
            *validator = None;
            return Err("stale download".into());
        }
        return Err(format!("Download failed: HTTP {status}"));
    }
    let asset = asset_validator(&resp);
    let (base, total) = if status == reqwest::StatusCode::PARTIAL_CONTENT {
        // Only a resume we asked for may answer 206.
        if have == 0 {
            return Err("Unexpected partial response".into());
        }
        // A 206 carries the asset length in Content-Range; its Content-Length
        // only covers this response, which may be a subset of what we asked
        // for (RFC 9110 §15.3.7). Appending a range that starts anywhere other
        // than `have` would splice unrelated bytes into the installer.
        let (start, _, total) = content_range(&resp)
            .ok_or_else(|| "Range response without Content-Range".to_string())?;
        if start != have || asset != *validator {
            // The asset or the offset changed under us; drop the prefix and
            // let the next pass start from zero.
            std::fs::remove_file(part).map_err(|e| e.to_string())?;
            *validator = None;
            return Err(format!("Range started at {start}, expected {have}"));
        }
        emit(have, total);
        (have, total)
    } else {
        // A plain 200 must announce the full asset length; guessing it from
        // whatever arrives would accept a truncated installer.
        if have > 0 {
            std::fs::remove_file(part).map_err(|e| e.to_string())?;
        }
        *validator = asset;
        let total = resp
            .content_length()
            .filter(|len| *len > 0)
            .ok_or_else(|| "Download has no length".to_string())?;
        (0, total)
    };
    let mut file = if base > 0 {
        std::fs::OpenOptions::new().append(true).open(part)
    } else {
        std::fs::File::create(part)
    }
    .map_err(|e| e.to_string())?;
    let mut written = 0u64;
    let mut last = std::time::Instant::now();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| format!("Download interrupted: {e}"))?;
        // Never write past the length the response announced for itself.
        let allowed = (total.saturating_sub(base + written)) as usize;
        let take = chunk.len().min(allowed);
        file.write_all(&chunk[..take]).map_err(|e| e.to_string())?;
        written += take as u64;
        if last.elapsed().as_millis() >= 150 {
            emit(base + written, total);
            last = std::time::Instant::now();
        }
        if take < chunk.len() {
            return Err("Response carried more bytes than it declared".into());
        }
        // Stop the moment the announced length is satisfied; some proxies keep
        // the socket open afterwards and the UI used to wait for the timeout.
        if base + written >= total {
            break;
        }
    }
    drop(file);
    emit(base + written, total);
    // A body shorter than its announced length is a truncation even when the
    // stream ends without an error.
    if base + written < total {
        return Err(format!(
            "Download stopped at {} of {total} bytes",
            base + written
        ));
    }
    Ok(total)
}

/// GitHub's release CDN drops long asset streams mid-body; reqwest surfaces
/// that as "error decoding response body" with every byte before the drop
/// lost, and the button stays dead. Resume with `Range` from the bytes already
/// on disk instead of restarting; three passes ride out a flaky link, all
/// sharing one deadline so a stalling connect cannot freeze the UI for hours.
async fn download_to(
    client: &reqwest::Client,
    url: &str,
    part: &std::path::Path,
    emit: &(dyn Fn(u64, u64) + Send + Sync),
) -> Result<u64, String> {
    let mut last = String::new();
    let mut validator = None;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1800);
    for attempt in 1..=3u32 {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            last = "Download timed out".into();
            break;
        }
        match tokio::time::timeout(
            left,
            download_once(client, url, part, &mut validator, emit),
        )
        .await
        {
            Ok(Ok(total)) => return Ok(total),
            Ok(Err(e)) => last = e,
            Err(_) => last = "Download timed out".into(),
        }
        if attempt < 3 {
            tokio::time::sleep(std::time::Duration::from_millis(500 * attempt as u64)).await;
        }
    }
    // The last pass can consume every byte and still surface a stream error.
    // Ask the CDN whether the file on disk is already the whole asset before
    // throwing the work away.
    if let Ok(meta) = std::fs::metadata(part) {
        let have = meta.len();
        if have > 0 && is_complete(client, url, have).await {
            emit(have, have);
            return Ok(have);
        }
    }
    // Never leave a half-written installer behind to be opened by accident.
    std::fs::remove_file(part).ok();
    Err(last)
}

/// Only a `416` whose `bytes */N` equals `have` proves the file is whole: a
/// `206` answering `bytes=have-` is non-empty whenever bytes are missing.
async fn is_complete(client: &reqwest::Client, url: &str, have: u64) -> bool {
    let req = client.get(url).header(reqwest::header::RANGE, format!("bytes={have}-"));
    let Ok(resp) = req.send().await else { return false };
    if resp.status() != reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
        return false;
    }
    content_range_total(&resp).is_some_and(|total| total == have)
}

/// Fetch the release installer to a temp file, emitting `update_progress`
/// ({downloaded,total} bytes) as it streams. Returns the local path; the UI
/// then calls `run_update` so it can show "installing" first.
#[tauri::command]
async fn download_update(app: tauri::AppHandle, url: String) -> Result<String, String> {
    const PREFIX: &str = "https://github.com/ErfanBagheri404/Lynko/releases/download/";
    if !url.starts_with(PREFIX) {
        return Err("blocked URL".into());
    }
    let name = url.rsplit('/').next().filter(|n| !n.is_empty()).ok_or("bad URL")?;
    let dir = std::env::temp_dir().join("lynko-update");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    // One writer per .part. Two overlapping downloads would interleave writes
    // into the same file and publish something neither of them finished.
    static DOWNLOADING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            DOWNLOADING.store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }
    if DOWNLOADING.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return Err("A download is already running".into());
    }
    let _guard = Guard;
    // Unique per process and call: another Lynko instance updating at the same
    // time cannot share (and corrupt) this file, and no stale `.part` from an
    // earlier asset can ever be resumed.
    let part = unique_part(&dir, name);

    let client = reqwest::Client::builder()
        .user_agent("Lynko-Desktop (https://github.com/ErfanBagheri404/Lynko)")
        .connect_timeout(std::time::Duration::from_secs(30))
        .timeout(std::time::Duration::from_secs(1800))
        .read_timeout(std::time::Duration::from_secs(120))
        .build()
        .map_err(|e| e.to_string())?;
    let emit = |got: u64, total: u64| {
        let _ = app.emit("update_progress", serde_json::json!({ "downloaded": got, "total": total }));
    };
    let total = download_to(&client, &url, &part, &emit).await?;
    let have = std::fs::metadata(&part).map_err(|e| e.to_string())?.len();
    if have != total {
        return Err(format!("Downloaded {have} of {total} bytes"));
    }
    let path = dir.join(name);
    std::fs::remove_file(&path).ok();
    std::fs::rename(&part, &path).map_err(|e| e.to_string())?;
    Ok(path.to_string_lossy().to_string())
}


#[cfg(test)]
mod transport_tests {
    use super::*;

    fn dev(id: &str, name: &str, address: &str, phone_id: Option<&str>) -> Device {
        Device {
            id: id.into(), name: name.into(), address: address.into(),
            caps: Capabilities::default(), paired: false, online: true, linked: false,
            phone_id: phone_id.map(str::to_string),
        }
    }

    fn state(discovered: Vec<Device>, paired: Vec<Device>) -> LynkoState {
        LynkoState {
            discovered: Mutex::new(discovered.into_iter().map(|d| (d.id.clone(), d)).collect()),
            paired: Mutex::new(paired.into_iter().map(|d| (d.id.clone(), d)).collect()),
            link: Mutex::new(None),
            app: Mutex::new(None),
            link_gen: AtomicU64::new(0),
            auto_reconnect: AtomicBool::new(false),
            latest_frame: Mutex::new(Vec::new()),
            frame_seq: AtomicU64::new(0),
        }
    }

    #[test]
    fn wifi_paired_phone_tries_direct_wifi_then_usb_alias() {
        let wifi = dev("phone._lynko._tcp.local.", "Phone", "192.168.1.50", Some("did-1"));
        let mut usb = dev("usb:abc", "Phone", "127.0.0.1", Some("did-1"));
        usb.paired = false;
        let mut paired = wifi.clone(); paired.paired = true;
        let st = state(vec![wifi.clone(), usb.clone()], vec![paired]);
        let merged = st.merged();
        // One handset, one row: the Wi-Fi row, shown paired via its own pairing.
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].id, wifi.id);
        assert!(merged[0].paired && merged[0].online);
        assert_eq!(
            link_candidates(&st, &merged[0]),
            vec![("192.168.1.50".to_string(), "wifi"), ("127.0.0.1".to_string(), "usb")]
        );
    }

    #[test]
    fn usb_paired_phone_prefers_direct_wifi_when_mdns_finds_it() {
        let wifi = dev("phone._lynko._tcp.local.", "Phone", "192.168.1.50", Some("did-2"));
        let usb = dev("usb:abc", "Phone", "127.0.0.1", Some("did-2"));
        let mut paired_usb = usb.clone(); paired_usb.paired = true; paired_usb.caps.clipboard_sync = true;
        let st = state(vec![wifi.clone(), usb.clone()], vec![paired_usb.clone()]);
        let merged = st.merged();
        assert_eq!(merged.len(), 1, "USB row is folded into the mDNS row");
        let row = &merged[0];
        assert_eq!(row.id, wifi.id);
        assert!(row.paired, "pairing made over USB applies to the Wi-Fi row");
        assert!(row.caps.clipboard_sync, "caps come from the paired alias");
        assert_eq!(
            link_candidates(&st, row),
            vec![("192.168.1.50".to_string(), "wifi"), ("127.0.0.1".to_string(), "usb")]
        );
    }

    #[test]
    fn usb_only_phone_with_cached_wifi_still_tries_wifi_first() {
        let usb = dev("usb:abc", "Phone", "127.0.0.1", Some("did-3"));
        let mut cached_wifi = dev("phone._lynko._tcp.local.", "Phone", "192.168.1.77", Some("did-3"));
        cached_wifi.online = false;
        let mut paired_usb = usb.clone(); paired_usb.paired = true;
        let mut paired_wifi = cached_wifi.clone(); paired_wifi.paired = true;
        let st = state(vec![usb.clone()], vec![paired_usb, paired_wifi]);
        let candidates = link_candidates(&st, &usb);
        assert_eq!(
            candidates,
            vec![("192.168.1.77".to_string(), "wifi"), ("127.0.0.1".to_string(), "usb")],
            "direct-first: remembered Wi-Fi address precedes the cable"
        );
        let merged = st.merged();
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].id, usb.id);
        assert!(merged[0].paired && merged[0].online);
    }

    #[test]
    fn wifi_only_phone_has_no_usb_candidate() {
        let wifi = dev("phone._lynko._tcp.local.", "Phone", "192.168.1.50", Some("did-4"));
        let mut paired = wifi.clone(); paired.paired = true;
        let st = state(vec![wifi.clone()], vec![paired]);
        assert_eq!(
            link_candidates(&st, &wifi),
            vec![("192.168.1.50".to_string(), "wifi")],
            "no cable sibling means no bogus 127.0.0.1 route"
        );
    }

    #[test]
    fn usb_only_phone_without_wifi_alias_goes_straight_to_cable() {
        let usb = dev("usb:abc", "Phone", "127.0.0.1", Some("did-5"));
        let mut paired = usb.clone(); paired.paired = true;
        let st = state(vec![usb.clone()], vec![paired]);
        assert_eq!(link_candidates(&st, &usb), vec![("127.0.0.1".to_string(), "usb")]);
    }

    #[test]
    fn legacy_devices_without_phone_id_are_not_merged() {
        let wifi = dev("phone._lynko._tcp.local.", "Phone", "192.168.1.50", None);
        let usb = dev("usb:abc", "Phone", "127.0.0.1", None);
        let st = state(vec![wifi.clone(), usb.clone()], vec![]);
        assert_eq!(st.merged().len(), 2, "without did, rows are only merged by exact id");
        assert_eq!(link_candidates(&st, &usb), vec![("127.0.0.1".to_string(), "usb")]);
    }

    #[test]
    fn offline_cached_wifi_row_hides_behind_live_usb_sibling() {
        let wifi = dev("phone._lynko._tcp.local.", "Phone", "192.168.1.50", Some("did-6"));
        let usb = dev("usb:abc", "Phone", "127.0.0.1", Some("did-6"));
        let mut paired_wifi = wifi.clone(); paired_wifi.paired = true;
        let mut paired_usb = usb.clone(); paired_usb.paired = true;
        let st = state(vec![usb.clone()], vec![paired_wifi, paired_usb]);
        let merged = st.merged();
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].id, usb.id);
        assert!(merged[0].online);
    }

    #[test]
    fn hidden_transport_id_resolves_to_visible_sibling() {
        let wifi = dev("phone._lynko._tcp.local.", "Phone", "192.168.1.50", Some("did-7"));
        let usb = dev("usb:abc", "Phone", "127.0.0.1", Some("did-7"));
        let mut paired_usb = usb.clone(); paired_usb.paired = true;
        let st = state(vec![wifi.clone(), usb.clone()], vec![paired_usb]);
        // The USB row is folded into the Wi-Fi row, but a reconnect timer may
        // still hold the old USB id.
        let resolved = resolve_device(&st, &usb.id).expect("should resolve via phone_id");
        assert_eq!(resolved.id, wifi.id);
        assert_eq!(resolved.address, "192.168.1.50");
        assert!(resolved.paired);
        assert!(resolve_device(&st, "usb:gone").is_none());
    }

    #[test]
    fn linked_flag_matches_sibling_row_when_link_started_on_hidden_transport() {
        let wifi = dev("phone._lynko._tcp.local.", "Phone", "192.168.1.50", Some("did-8"));
        let usb = dev("usb:abc", "Phone", "127.0.0.1", Some("did-8"));
        let mut paired_usb = usb.clone(); paired_usb.paired = true;
        let mut st = state(vec![wifi.clone(), usb.clone()], vec![paired_usb]);
        let (tx, _rx) = tokio_mpsc::channel(1);
        *st.link.lock().unwrap() = Some(LinkHandle {
            device_id: usb.id.clone(), device_name: usb.name.clone(), device_address: usb.address.clone(),
            tx, alive: Arc::new(AtomicBool::new(true)),
        });
        let merged = st.merged();
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].id, wifi.id);
        assert!(merged[0].linked, "visible Wi-Fi row is flagged linked for a USB-started link");
    }

    #[test]
    fn linked_flag_matches_sibling_row_when_wifi_link_hides_usb_row() {
        let wifi = dev("phone._lynko._tcp.local.", "Phone", "192.168.1.50", Some("did-9"));
        let usb = dev("usb:abc", "Phone", "127.0.0.1", Some("did-9"));
        let mut st = state(vec![usb.clone(), wifi.clone()], vec![]);
        let (tx, _rx) = tokio_mpsc::channel(1);
        *st.link.lock().unwrap() = Some(LinkHandle {
            device_id: wifi.id.clone(), device_name: wifi.name.clone(), device_address: wifi.address.clone(),
            tx, alive: Arc::new(AtomicBool::new(true)),
        });
        let merged = st.merged();
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].id, wifi.id);
        assert!(merged[0].linked);
    }

    #[test]
    fn old_pairs_json_without_phone_id_still_deserializes() {
        let old = r#"{"phone._lynko._tcp.local.":{"id":"phone._lynko._tcp.local.","name":"Phone","address":"192.168.1.50","caps":{},"paired":true,"online":false}}"#;
        let parsed: HashMap<String, Device> = serde_json::from_str(old).unwrap();
        let d = parsed.values().next().unwrap();
        assert_eq!(d.phone_id, None);
        assert!(d.paired);
    }
}

#[cfg(test)]
mod download_tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    /// A fake release asset: the first response lies about Content-Length and
    /// hangs up a third of the way in, the second honours `Range` with a 206.
    /// Proves an interrupted stream resumes instead of failing.
    #[test]
    fn download_resumes_after_dropped_stream() {
        let data: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let served = data.clone();
        let saw_range = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw = saw_range.clone();
        std::thread::spawn(move || {
            for n in 0..2 {
                let (mut s, _) = listener.accept().unwrap();
                let mut head = Vec::new();
                let mut buf = [0u8; 1024];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match s.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(k) => head.extend_from_slice(&buf[..k]),
                    }
                }
                let head = String::from_utf8_lossy(&head).to_string();
                if n == 0 {
                    let _ = write!(
                        s,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                        served.len()
                    );
                    s.write_all(&served[..100_000]).unwrap();
                    // Socket closes here, leaving the body short of its
                    // Content-Length - exactly what reqwest rejects.
                } else {
                    // A retry must resume, not silently refetch from zero.
                    saw.store(
                        head.to_lowercase().contains("range: bytes=100000-"),
                        std::sync::atomic::Ordering::SeqCst,
                    );
                    let start: usize = head
                        .split("bytes=")
                        .nth(1)
                        .unwrap_or("0-")
                        .split('-')
                        .next()
                        .unwrap()
                        .parse()
                        .unwrap_or(0);
                    let _ = write!(
                        s,
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\n\r\n",
                        served.len() - start,
                        start,
                        served.len() - 1,
                        served.len()
                    );
                    s.write_all(&served[start..]).unwrap();
                }
            }
        });
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .unwrap();
        let dir = std::env::temp_dir().join(format!("lynko-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let part = dir.join("asset.part");
        tauri::async_runtime::block_on(download_to(
            &client,
            &format!("http://{addr}/asset"),
            &part,
            &|_, _| {},
        ))
        .unwrap();
        assert!(
            saw_range.load(std::sync::atomic::Ordering::SeqCst),
            "retry refetched from zero instead of sending Range"
        );
        assert_eq!(std::fs::read(&part).unwrap(), data);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A proxy that keeps the socket open after the last byte used to leave
    /// the progress bar at 100% forever; the stream must end on Content-Length.
    #[test]
    fn download_stops_on_full_body() {
        let data: Vec<u8> = (0..50_000u32).map(|i| (i % 251) as u8).collect();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let served = data.clone();
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let mut head = Vec::new();
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                match s.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(k) => head.extend_from_slice(&buf[..k]),
                }
            }
            let _ = write!(
                s,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                served.len()
            );
            s.write_all(&served).unwrap();
            // Hold the connection open instead of closing it.
            std::thread::sleep(std::time::Duration::from_secs(10));
        });
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(15))
            .build()
            .unwrap();
        let dir = std::env::temp_dir().join(format!("lynko-test2-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let part = dir.join("asset.part");
        let started = std::time::Instant::now();
        tauri::async_runtime::block_on(download_to(
            &client,
            &format!("http://{addr}/asset"),
            &part,
            &|_, _| {},
        ))
        .unwrap();
        // The server holds the socket for 10s; anything approaching that means
        // the stream ran to the timeout instead of stopping on Content-Length.
        assert!(started.elapsed().as_secs() < 5, "stream never ended");
        assert_eq!(std::fs::read(&part).unwrap(), data);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// An asset with no declared length cannot be trusted: a short body and a
    /// complete one look identical, so the download is refused instead of
    /// writing bytes whose end nobody announced.
    #[test]
    fn download_without_length_is_rejected() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for _ in 0..3 {
                let (mut s, _) = listener.accept().unwrap();
                let mut buf = [0u8; 1024];
                let mut head = Vec::new();
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match s.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(k) => head.extend_from_slice(&buf[..k]),
                    }
                }
                let _ = write!(s, "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n");
                let _ = s.write_all(&[0u8; 64]);
            }
        });
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .unwrap();
        let dir = std::env::temp_dir().join(format!("lynko-test3-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let part = dir.join("asset.part");
        let err = tauri::async_runtime::block_on(download_to(
            &client,
            &format!("http://{addr}/asset"),
            &part,
            &|_, _| {},
        ))
        .unwrap_err();
        assert!(err.contains("no length"), "unexpected error: {err}");
        assert!(!part.exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The recovery path after three failed passes only trusts a 416 whose
    /// `bytes */N` matches the bytes on disk.
    #[test]
    fn is_complete_only_accepts_a_matching_416() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for n in 0..2 {
                let (mut s, _) = listener.accept().unwrap();
                let mut buf = [0u8; 1024];
                let mut head = Vec::new();
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match s.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(k) => head.extend_from_slice(&buf[..k]),
                    }
                }
                let total = if n == 0 { 100 } else { 101 };
                let _ = write!(
                    s,
                    "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total}\r\nContent-Length: 0\r\n\r\n"
                );
            }
        });
        let client = reqwest::Client::new();
        let url = format!("http://{addr}/asset");
        let ok = tauri::async_runtime::block_on(is_complete(&client, &url, 100));
        let wrong = tauri::async_runtime::block_on(is_complete(&client, &url, 100));
        assert!(ok);
        assert!(!wrong);
    }
}

/// Hand the downloaded installer to the OS and quit, so the installer can
/// replace our own binaries. The wizard stays visible on purpose: a silent
/// install would need elevation-proof NSIS flags we can't verify from here.
#[tauri::command]
fn run_update(app: tauri::AppHandle, path: String) -> Result<(), String> {
    if !std::path::Path::new(&path).is_file() {
        return Err("installer missing".into());
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        std::process::Command::new("cmd")
            .args(["/C", "start", "", &path])
            .creation_flags(0x08000000)
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open").arg(&path).spawn().map_err(|e| e.to_string())?;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open").arg(&path).spawn().map_err(|e| e.to_string())?;
    }
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(800));
        app.exit(0);
    });
    Ok(())
}

#[tauri::command]
fn desktop_name() -> String {
    std::env::var("COMPUTERNAME")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("HOSTNAME").ok().filter(|s| !s.is_empty()))
        .or_else(|| {
            // macOS / Linux: hostname(1)
            std::process::Command::new("hostname")
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "Lynko Desktop".into())
}

#[tauri::command]
fn set_pc_clipboard(app: tauri::AppHandle, text: String) -> Result<(), String> {
    use tauri_plugin_clipboard_manager::ClipboardExt;
    app.clipboard().write_text(text).map_err(|e| e.to_string())
}

#[tauri::command]
fn get_pc_clipboard(app: tauri::AppHandle) -> Result<String, String> {
    use tauri_plugin_clipboard_manager::ClipboardExt;
    app.clipboard().read_text().map_err(|e| e.to_string())
}

/* ------------------------------------------------------------------ */
/* frame server                                                        */
/* ------------------------------------------------------------------ */

/// Serves the newest screen frame as JPEG over http://127.0.0.1:7919/frame.jpg.
///
/// Why: the old path base64-encoded every frame into a Tauri event (+33%
/// inflation, JSON serialization, ~6fps ceiling), and Tauri's asset protocol
/// refused percent-encoded Windows temp paths outright (broken-image icon).
/// Chromium loads an <img> from localhost natively — no serialization at all,
/// and because only the latest frame is held, a slow renderer can never build
/// up a backlog of stale frames.
fn start_frame_server(app: tauri::AppHandle) {
    std::thread::spawn(move || {
        let server = match tiny_http::Server::http("127.0.0.1:7919") {
            Ok(s) => s,
            Err(e) => {
                let _ = app.emit("log", serde_json::json!({ "msg": format!("frame server failed to bind: {e}") }));
                return;
            }
        };
        let _ = app.emit("log", serde_json::json!({ "msg": "frame server on http://127.0.0.1:7919/frame.jpg" }));
        for req in server.incoming_requests() {
            // Any path serves the newest frame; the frontend only ever asks
            // for /frame.jpg but tolerating anything avoids 404 noise.
            let (bytes, seq) = {
                let st = match app.try_state::<LynkoState>() {
                    Some(st) => st,
                    None => continue,
                };
                let b = st.latest_frame.lock().unwrap().clone();
                let s = st.frame_seq.load(std::sync::atomic::Ordering::Relaxed);
                (b, s)
            };
            let header = tiny_http::Header::from_bytes(
                &b"Content-Type"[..],
                &b"image/jpeg"[..],
            )
            .unwrap();
            let seq_header = tiny_http::Header::from_bytes(
                &b"X-Frame-Seq"[..],
                seq.to_string().as_bytes(),
            )
            .unwrap();
            let no_store = tiny_http::Header::from_bytes(
                &b"Cache-Control"[..],
                &b"no-store"[..],
            )
            .unwrap();
            // CORS: the WebView origin (tauri://localhost / http://tauri.localhost)
            // is NOT same-origin with 127.0.0.1:7919 — without this header the
            // browser blocks reading the fetch() response and the mirror stays
            // stuck on "waiting for frames". GET + no custom headers = simple
            // request, so no OPTIONS preflight handling is needed.
            let cors = tiny_http::Header::from_bytes(
                &b"Access-Control-Allow-Origin"[..],
                &b"*"[..],
            )
            .unwrap();
            // X-Frame-Seq is the frame's version token — the poll loop compares
            // it to skip redundant repaints. It is NOT on the CORS safelist
            // (only Cache-Control/Content-Language/Content-Length/Content-Type/
            // Expires/Last-Modified/Pragma are), so a cross-origin fetch reads
            // it back as null. Without exposing it the comparison is always
            // -1 === -1, the loop never paints, and the mirror sits on
            // "waiting for frames" while JPEGs pile up behind it.
            let expose = tiny_http::Header::from_bytes(
                &b"Access-Control-Expose-Headers"[..],
                &b"X-Frame-Seq"[..],
            )
            .unwrap();
            let resp = tiny_http::Response::from_data(bytes)
                .with_header(header)
                .with_header(seq_header)
                .with_header(no_store)
                .with_header(cors)
                .with_header(expose);
            let _ = req.respond(resp);
        }
    });
}

/// Newest audio chunk as raw PCM (GET http://127.0.0.1:7920/audio.pcm).
///
/// Same localhost-native pattern as the frame server: the frontend fetches
/// raw i16 LE bytes (no Tauri bridge, no JSON-per-sample) and schedules them
/// on arrival. Only the latest chunk is held, so a slow renderer can never
/// build a backlog of stale audio. The X-Audio-Seq header exposes rate +
/// channel count + sequence so the player can re-sync without parsing bytes.
mod audio_server {
    use std::sync::{Mutex, OnceLock};
    use tauri::Emitter;

    struct Slot {
        seq: u64,
        rate: u16,
        chans: u16,
        bytes: Vec<u8>,
    }

    static LATEST: OnceLock<Mutex<Slot>> = OnceLock::new();

    fn slot() -> &'static Mutex<Slot> {
        LATEST.get_or_init(|| {
            Mutex::new(Slot {
                seq: 0,
                rate: 0,
                chans: 0,
                bytes: Vec::new(),
            })
        })
    }

    /// Called on the link thread for every audio chunk (20ms @ 48kHz).
    /// Steals the newest chunk; older ones are simply overwritten.
    pub fn push(rate: u16, chans: u16, pcm_bytes: Vec<u8>) {
        if let Ok(mut s) = slot().lock() {
            s.seq += 1;
            s.rate = rate;
            s.chans = chans;
            s.bytes = pcm_bytes;
        }
    }

    fn hdr(name: &[u8], value: &[u8]) -> tiny_http::Header {
        tiny_http::Header::from_bytes(name, value).unwrap()
    }

    /// Serve the newest chunk. `?seq=<n>` long-polls: when the client already
    /// has the current chunk, wait (max 500ms) for a newer one instead of
    /// returning 204 immediately — this replaces the desktop's old poll timer
    /// and drops idle fetch traffic to zero.
    pub fn start(handle: tauri::AppHandle) {
        std::thread::spawn(move || {
            let server = match tiny_http::Server::http("127.0.0.1:7920") {
                Ok(s) => s,
                Err(e) => {
                    let _ = handle.emit(
                        "log",
                        serde_json::json!({ "msg": format!("audio server failed to bind: {e}") }),
                    );
                    return;
                }
            };
            let _ = handle.emit(
                "log",
                serde_json::json!({ "msg": "audio server on http://127.0.0.1:7920/audio.pcm" }),
            );
            for req in server.incoming_requests() {
                let want: u64 = req
                    .url()
                    .split("seq=")
                    .nth(1)
                    .and_then(|s| s.split('&').next().and_then(|n| n.parse().ok()))
                    .unwrap_or(0);
                // Long-poll for a newer chunk; bail fast so restarts and stops
                // don't hang the loop.
                let mut waited = 0u32;
                let (seq, rate, chans, bytes) = loop {
                    let (s, r, c, b) = {
                        let g = match slot().lock() {
                            Ok(g) => g,
                            Err(_) => break (0, 0, 0, Vec::new()),
                        };
                        (g.seq, g.rate, g.chans, g.bytes.clone())
                    };
                    if s > want || waited >= 50 {
                        break (s, r, c, b);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    waited += 1;
                };
                let resp = if seq == 0 || bytes.is_empty() {
                    tiny_http::Response::from_data(Vec::new())
                        .with_status_code(204)
                        .with_header(hdr(b"Access-Control-Allow-Origin", b"*"))
                } else {
                    tiny_http::Response::from_data(bytes)
                        .with_header(hdr(b"Content-Type", b"application/octet-stream"))
                        .with_header(hdr(b"Cache-Control", b"no-store"))
                        .with_header(hdr(b"Access-Control-Allow-Origin", b"*"))
                        .with_header(hdr(
                            b"Access-Control-Expose-Headers",
                            b"X-Audio-Seq, X-Audio-Rate, X-Audio-Chans",
                        ))
                        .with_header(hdr(b"X-Audio-Seq", seq.to_string().as_bytes()))
                        .with_header(hdr(b"X-Audio-Rate", rate.to_string().as_bytes()))
                        .with_header(hdr(b"X-Audio-Chans", chans.to_string().as_bytes()))
                };
                let _ = req.respond(resp);
            }
        });
    }
}

/// Transfer PIN (LocalSend spec `?pin=` on prepare calls), set from Settings.
/// None = transfers need no PIN.
fn pin() -> Option<String> {
    PIN.get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap()
        .clone()
        .filter(|p| !p.is_empty())
}

static PIN: std::sync::OnceLock<Mutex<Option<String>>> = std::sync::OnceLock::new();

/// Global hotkeys. Ctrl+Shift+L shows/hides the window, Ctrl+Shift+M toggles
/// the mirror. Registration is ALL-OR-NOTHING: if one binding is already owned
/// by another app, every binding is rolled back and the error is returned, so
/// the caller never believes hotkeys are on when only half of them work.
/// Idempotent by construction — the previous registration is always dropped
/// first (Tauri treats a duplicate registration as a hard error).
#[tauri::command]
fn toggle_hotkeys(app: tauri::AppHandle, enabled: bool) -> Result<(), String> {
    use tauri::Emitter;
    use tauri_plugin_global_shortcut::{Code, GlobalShortcutExt, Modifiers, Shortcut, ShortcutState};
    let gs = app.global_shortcut();
    let binds = [
        (Shortcut::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::KeyL), "toggle_window"),
        (Shortcut::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::KeyM), "toggle_mirror"),
    ];
    for (sc, _) in &binds {
        let _ = gs.unregister(sc.clone());
    }
    if !enabled {
        return Ok(());
    }
    for (sc, action) in binds {
        let handle = app.clone();
        let result = gs.on_shortcut(sc.clone(), move |_app, _sc, event| {
            // Fire on KEY-DOWN only — the plugin also emits a key-up for the
            // same binding, and acting on both would double every toggle.
            if event.state() != ShortcutState::Pressed {
                return;
            }
            match action {
                "toggle_window" => {
                    if let Some(w) = handle.get_webview_window("main") {
                        match w.is_visible() {
                            Ok(true) => { let _ = w.hide(); }
                            _ => {
                                let _ = w.show();
                                let _ = w.set_focus();
                            }
                        }
                    }
                }
                "toggle_mirror" => {
                    let _ = handle.emit("lynko-hotkey", "toggle_mirror");
                }
                _ => {}
            }
        });
        if let Err(e) = result {
            // Roll back whatever already registered so the state matches the
            // error we are about to report.
            for (sc2, _) in &binds {
                let _ = gs.unregister(sc2.clone());
            }
            return Err(e.to_string());
        }
    }
    Ok(())
}

/// The `hello` frame the desktop pushes on link-up so the phone can label this
/// PC in its share-sheet picker (it otherwise only has the socket IP).
fn hello_frame(alias: &str) -> String {
    serde_json::json!({ "t": "hello", "d": { "alias": alias } }).to_string()
}

// ── window geometry ────────────────────────────────────────────────
// The 1100x750 default put the status bar under the taskbar on a 1366x768
// screen and the window forgot its place on every restart (issue #29, BUG-006).

/// Last *normal* rect (physical px) + maximized flag, tracked from window
/// events so closing while maximized keeps the restore rect.
static GEOM: std::sync::Mutex<Option<(i32, i32, u32, u32, bool)>> =
    std::sync::Mutex::new(None);

fn window_state_path(app: &tauri::AppHandle) -> Option<std::path::PathBuf> {
    app.path().app_config_dir().ok().map(|d| d.join("window.json"))
}

fn track_geometry(win: &tauri::WebviewWindow) {
    let max = win.is_maximized().unwrap_or(false);
    let mut g = GEOM.lock().unwrap();
    let rect = if max {
        // outer_* is the maximized rect now — keep the last normal one.
        match *g {
            Some((x, y, w, h, _)) => (x, y, w, h),
            None => return,
        }
    } else {
        match (win.outer_position(), win.outer_size()) {
            (Ok(p), Ok(s)) => (p.x, p.y, s.width, s.height),
            _ => return,
        }
    };
    *g = Some((rect.0, rect.1, rect.2, rect.3, max));
}

fn save_window(win: &tauri::WebviewWindow) {
    let Some(path) = window_state_path(&win.app_handle()) else {
        return;
    };
    let rect = match *GEOM.lock().unwrap() {
        Some(v) => v,
        None => match (win.outer_position(), win.outer_size()) {
            (Ok(p), Ok(s)) => (p.x, p.y, s.width, s.height, win.is_maximized().unwrap_or(false)),
            _ => return,
        },
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let body = serde_json::json!({
        "x": rect.0, "y": rect.1, "w": rect.2, "h": rect.3, "max": rect.4
    });
    // Write-then-rename: a crash or a full disk leaves the previous file
    // intact instead of a truncated one that fails to parse on next start.
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, body.to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

/// Clamp a rect into the monitor's work area (physical px) — the OS already
/// excludes the taskbar there, so there is no guessed reserve. `saved` None =
/// default 1100x750 centred. Pure so the fit rules are unit-tested below.
fn clamp_rect(saved: Option<(i64, i64, i64, i64)>, work: (i32, i32, i32, i32)) -> (i32, i32, u32, u32) {
    let (mx, my, mw, mh) = (work.0, work.1, work.2.max(1), work.3.max(1));
    let (min_w, min_h) = (800.min(mw), 560.min(mh));
    let (sx, sy, sw, sh) = saved.unwrap_or((i64::MIN, i64::MIN, 1100, 750));
    let w = sw.clamp(min_w as i64, mw as i64) as i32;
    let h = sh.clamp(min_h as i64, mh as i64) as i32;
    let cx = if sx == i64::MIN { mx + (mw - w) / 2 } else { sx as i32 };
    let cy = if sy == i64::MIN { my + (mh - h) / 2 } else { sy as i32 };
    let x = cx.clamp(mx, (mx + mw - w).max(mx));
    let y = cy.clamp(my, (my + mh - h).max(my));
    (x, y, w as u32, h as u32)
}

fn work_area(m: &tauri::Monitor) -> (i32, i32, i32, i32) {
    let a = m.work_area();
    (a.position.x, a.position.y, a.size.width as i32, a.size.height as i32)
}

/// Overlap of a saved rect with a monitor work area; 0 = different display.
fn overlap(work: (i32, i32, i32, i32), saved: (i64, i64, i64, i64)) -> i64 {
    let x0 = (work.0 as i64).max(saved.0);
    let y0 = (work.1 as i64).max(saved.1);
    let x1 = (work.0 as i64 + work.2 as i64).min(saved.0 + saved.2);
    let y1 = (work.1 as i64 + work.3 as i64).min(saved.1 + saved.3);
    if x1 <= x0 || y1 <= y0 { 0 } else { (x1 - x0) * (y1 - y0) }
}

/// Restore the saved rect on the monitor it was saved on, clamped into that
/// monitor's work area (a display may have been unplugged or resized since).
fn restore_window(win: &tauri::WebviewWindow) {
    let saved: Option<serde_json::Value> = window_state_path(&win.app_handle())
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str(&s).ok());
    let num = |k: &str| saved.as_ref().and_then(|s| s.get(k)).and_then(|v| v.as_i64());

    let saved_rect = match (num("x"), num("y"), num("w"), num("h")) {
        (Some(x), Some(y), Some(w), Some(h)) => Some((x, y, w, h)),
        _ => None,
    };
    let mons = win.available_monitors().unwrap_or_default();
    let area = saved_rect
        .and_then(|r| {
            mons.iter()
                .map(|m| (overlap(work_area(m), r), work_area(m)))
                .max_by_key(|(a, _)| *a)
                .filter(|(a, _)| *a > 0)
                .map(|(_, w)| w)
        })
        .or_else(|| win.current_monitor().ok().flatten().map(|m| work_area(&m)))
        .or_else(|| mons.first().map(work_area))
        .unwrap_or((0, 0, 1280, 720));
    let (x, y, w, h) = clamp_rect(saved_rect, area);
    let max = saved.as_ref().and_then(|s| s.get("max")).and_then(|v| v.as_bool()).unwrap_or(false);
    // Seed the tracker before any event fires: closing a restored-maximized
    // window must save this normal rect, not the maximized one.
    *GEOM.lock().unwrap() = Some((x, y, w, h, max));
    let _ = win.set_size(tauri::PhysicalSize::new(w, h));
    let _ = win.set_position(tauri::PhysicalPosition::new(x, y));
    if max {
        let _ = win.maximize();
    }
}

#[cfg(test)]
mod window_geometry_tests {
    use super::{clamp_rect, overlap};

    /// 1366x768 laptop, taskbar 80px: the old 750px default ran under it. The
    /// work area already excludes the taskbar, so the default just fits.
    #[test]
    fn default_fits_above_taskbar() {
        let (x, y, w, h) = clamp_rect(None, (0, 0, 1366, 688));
        assert_eq!((x, y), (133, 0));
        assert!(h as i32 <= 688, "status bar under the taskbar: {h}");
        assert!(x + w as i32 <= 1366);
    }

    /// A rect saved on a bigger monitor must land fully inside the current one.
    #[test]
    fn offscreen_saved_rect_is_pulled_back() {
        let (x, y, w, h) = clamp_rect(Some((5000, 4000, 2000, 2000)), (0, 0, 1366, 688));
        assert!(x >= 0 && y >= 0);
        assert!(x + w as i32 <= 1366 && y + h as i32 <= 688);
    }

    /// Absurdly small saved size is raised to the usable minimum, never inverted.
    #[test]
    fn tiny_saved_rect_is_raised() {
        let (x, y, w, h) = clamp_rect(Some((100, 100, 300, 300)), (0, 0, 1366, 688));
        assert_eq!((x, y, w, h), (100, 100, 800, 560));
    }

    /// A display smaller than the minimum gets the display, not an overflow.
    #[test]
    fn small_display_is_not_overflowed() {
        let (x, y, w, h) = clamp_rect(Some((0, 0, 1100, 750)), (0, 0, 700, 500));
        assert_eq!((x, y, w, h), (0, 0, 700, 500));
    }

    /// Second monitor: the saved rect matches that monitor, not (0,0).
    #[test]
    fn saved_rect_picks_its_own_monitor() {
        let left = (0, 0, 1366, 688);
        let right = (1366, 0, 1920, 1040);
        assert_eq!(overlap(left, (1500, 100, 900, 600)), 0);
        assert_eq!(overlap(right, (1500, 100, 900, 600)), 900 * 600);
    }
}

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .setup(|app| {
            let handle = app.handle().clone();
            let paired = load_pairs(&handle);
            app.manage(LynkoState {
                discovered: Mutex::new(HashMap::new()),
                paired: Mutex::new(paired),
                link: Mutex::new(None),
                app: Mutex::new(Some(handle.clone())),
                link_gen: AtomicU64::new(0),
                auto_reconnect: AtomicBool::new(true),
                latest_frame: Mutex::new(Vec::new()),
                frame_seq: AtomicU64::new(0),
            });
            if let Some(win) = app.get_webview_window("main") {
                restore_window(&win);
                let w = win.clone();
                win.on_window_event(move |ev| match ev {
                    tauri::WindowEvent::Moved(_) | tauri::WindowEvent::Resized(_) => {
                        track_geometry(&w)
                    }
                    tauri::WindowEvent::CloseRequested { .. } => save_window(&w),
                    _ => {}
                });
            }
            start_discovery(handle.clone());
            start_usb_watch(handle.clone());
            start_frame_server(handle.clone());
            audio_server::start(handle.clone());
            transfer_receive::start(handle.clone());
            transfer_receive::init_history(
                handle
                    .path()
                    .app_config_dir()
                    .unwrap()
                    .join("history.json"),
            );
            // White-window guard. WebView2 can open before the dev server
            // answers and then sit on about:blank forever — nothing retries
            // it, so the window stays an empty white rectangle. Re-navigate
            // until the page is no longer blank.
            #[cfg(windows)]
            if let Some(w) = handle.get_webview_window("main") {
                install_webview_crash_recovery(&w);
            }
            if let Some(w) = handle.get_webview_window("main") {
                let target = app.config().build.dev_url.clone();
                std::thread::spawn(move || {
                    for _ in 0..12 {
                        std::thread::sleep(std::time::Duration::from_millis(1200));
                        let blank = w
                            .url()
                            .map(|u| u.scheme() == "about")
                            .unwrap_or(true);
                        if !blank {
                            return;
                        }
                        match &target {
                            Some(u) => {
                                let _ = w.navigate(u.clone());
                            }
                            None => {
                                let _ = w.eval("location.reload()");
                            }
                        }
                    }
                });
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            share_receive::answer_share, check_pairing_ready,
            protocol_info,
            app_version,
            list_devices,
            desktop_name,
            reveal_path,
            pair_device,
            forget_device,
            connect,
            disconnect,
            set_auto_reconnect,
            send_copy,
            notif_reply,
            request_paste,
            request_status,
            screen_start,
            screen_stop,
            audio_start,
            audio_stop,
            inject_tap,
            inject_swipe,
            inject_drag_start,
            inject_drag_move,
            inject_drag_end,
            inject_key,
            inject_text,
            send_signal,
            set_quality,
            send_file,
            send_files_v2,
            transfer_receive::answer_transfer,
            transfer_receive::set_transfer_pin,
            transfer_receive::history_list,
            transfer_receive::history_clear,
            set_pc_clipboard,
            get_pc_clipboard,
            toggle_hotkeys,
            check_update,
            open_external,
            download_update,
            run_update,
            set_dnd,
            request_app_list,
            launch_app,
            sms_threads,
            sms_messages,
            sms_send,
            call_log,
            call_action,
            media_get,
            media_control,
            photo_list,
            photo_fetch,
            ring_phone,
            device_info,
            save_photo,
            capture_screenshot,
            preflight::preflight_state,
            preflight::set_firewall,
            preflight::set_autostart
        ])
        .run(tauri::generate_context!())
        .expect("error while running Lynko");
}

/// A WebView2 renderer that dies (OOM under sustained mirror decoding) leaves
/// a blank white window: the page's own error guards are gone with it, so
/// nothing in the frontend can react. Reload from the host side instead.
#[cfg(windows)]
fn install_webview_crash_recovery(w: &tauri::WebviewWindow) {
    use webview2_com::ProcessFailedEventHandler;
    let win = w.clone();
    let _ = w.with_webview(move |p| {
        let Ok(webview) = (unsafe { p.controller().CoreWebView2() }) else {
            return;
        };
        let win = win.clone();
        let handler = ProcessFailedEventHandler::create(Box::new(move |_, _| {
            let _ = win.reload();
            Ok(())
        }));
        let mut token = 0i64;
        unsafe {
            let _ = webview.add_ProcessFailed(&handler, &mut token);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Releases carry portable zips and Android APKs too; the in-app updater
    /// must pick the runnable installer, never the first asset it sees.
    #[test]
    fn installer_asset_picks_the_native_installer() {
        let rel = serde_json::json!({ "assets": [
            { "browser_download_url": "https://x/Lynko-0.2.4-windows-x64-portable.zip" },
            { "browser_download_url": "https://x/Lynko_0.2.4_amd64.deb" },
            { "browser_download_url": "https://x/Lynko_0.2.4_x64-setup.exe" },
            { "browser_download_url": "https://x/Lynko_0.2.4_x64_en-US.msi" },
        ]});
        let want = if cfg!(windows) {
            "https://x/Lynko_0.2.4_x64-setup.exe"
        } else if cfg!(target_os = "macos") {
            ""
        } else {
            "https://x/Lynko_0.2.4_amd64.deb"
        };
        assert_eq!(installer_asset(&rel), want);
        assert_eq!(installer_asset(&serde_json::json!({})), "");
    }

    /// The phone parses this with JSONObject, so it must be a single valid
    /// JSON object with t="hello" — a hand-rolled format! string with an
    /// unescaped PC name would break the link for any name with a quote.
    #[test]
    fn hello_frame_is_valid_json_with_the_alias() {
        let v: serde_json::Value = serde_json::from_str(&hello_frame("DESKTOP-ABC")).unwrap();
        assert_eq!(v["t"], "hello");
        assert_eq!(v["d"]["alias"], "DESKTOP-ABC");
    }

    #[test]
    fn hello_frame_escapes_hostile_alias_names() {
        let v: serde_json::Value = serde_json::from_str(&hello_frame(r#"My "PC"\x"#)).unwrap();
        assert_eq!(v["d"]["alias"], r#"My "PC"\x"#);
    }
}

mod update_tests {
    use super::{is_newer, parse_semver};

    #[test]
    fn semver_parsing() {
        assert_eq!(parse_semver("0.1.0"), Some((0, 1, 0)));
        assert_eq!(parse_semver("1.2.3"), Some((1, 2, 3)));
        // pre-release suffix is ignored
        assert_eq!(parse_semver("1.2.3-rc1"), Some((1, 2, 3)));
        assert_eq!(parse_semver("continuous"), None);
        assert_eq!(parse_semver(""), None);
        assert_eq!(parse_semver("1"), None);
    }

    #[test]
    fn flags_only_genuinely_newer_versions() {
        assert!(is_newer("0.1.0", "0.2.0"));
        assert!(is_newer("0.1.0", "1.0.0"));
        assert!(is_newer("0.9.9", "0.10.0"));
        assert!(!is_newer("0.1.0", "0.1.0"));
        assert!(!is_newer("0.2.0", "0.1.0"));
        // a `continuous` CI tag must never nag the user as an "update"
        assert!(!is_newer("0.1.0", "continuous"));
        assert!(!is_newer("0.1.0", ""));
    }
}
