//! Lynko phone simulator — the fake phone.
//!
//! Implements the three planes a real phone would:
//!   1. mDNS advertiser  (_lynko._tcp with capability TXT records)
//!   2. Pairing server   (POST /pair, PIN 1234)
//!   3. Control link     (ws://0.0.0.0:7913/link — commands, events, file chunks)
//!
//! Events it pushes so the desktop UI has something to chew on: battery ticks,
//! notifications every ~25s, clipboard replies on Paste.

use futures_util::{SinkExt, StreamExt};
use lynko_core::{
    decode_frame, encode_audio, encode_chunk, pairing_security_code, CallAction, CallEntry,
    Capabilities, Command, DecodedFrame, DiscoveryBeacon, Event, LocalIdentity, PairRequest,
    PairResponse, PhotoItem, SmsMessage, SmsThread, DISCOVERY_PORT, LINK_PORT, PAIR_PORT,
    PROTOCOL_VERSION, SERVICE_TYPE,
};
use mdns_sd::{ServiceDaemon, ServiceInfo};
use rustls::client::danger::HandshakeSignatureValid;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{DigitallySignedStruct, DistinguishedName, Error as TlsError, SignatureScheme};
use std::collections::HashMap;
use std::net::{IpAddr, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_rustls::server::TlsStream;
use tokio_rustls::TlsAcceptor;
use tokio_tungstenite::tungstenite::Message;

const SIM_INSTANCE: &str = "pixel-sim";
const SIM_FP_FILE: &str = "sim-desktop-pin.txt";

#[derive(Clone)]
struct SimIdentity {
    cert_der: Vec<u8>,
    key_pkcs8: Vec<u8>,
    fingerprint: String,
}

fn state_path(name: &str) -> PathBuf {
    if let Ok(dir) = std::env::var("LYNKO_SIM_STATE_DIR") {
        let p = PathBuf::from(dir);
        let _ = std::fs::create_dir_all(&p);
        p.join(name)
    } else {
        std::env::temp_dir().join(name)
    }
}

fn load_or_create_identity() -> SimIdentity {
    let path = state_path("lynko-sim-identity.json");
    if let Ok(text) = std::fs::read_to_string(&path) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
            if let (Some(cert), Some(key)) = (
                v.get("cert_der").and_then(|x| x.as_str()),
                v.get("key_pkcs8").and_then(|x| x.as_str()),
            ) {
                use base64::Engine;
                let engine = base64::engine::general_purpose::STANDARD;
                if let (Ok(cert_der), Ok(key_pkcs8)) = (engine.decode(cert), engine.decode(key)) {
                    if let Ok(fingerprint) = lynko_core::spki_sha256(&cert_der) {
                        return SimIdentity {
                            cert_der,
                            key_pkcs8,
                            fingerprint,
                        };
                    }
                }
            }
        }
    }
    let generated = LocalIdentity::generate().expect("generate sim TLS identity");
    let fingerprint = generated.fingerprint();
    use base64::Engine;
    let engine = base64::engine::general_purpose::STANDARD;
    let stored = serde_json::json!({
        "version": 1,
        "cert_der": engine.encode(&generated.cert_der),
        "key_pkcs8": engine.encode(&generated.key_pkcs8),
    });
    let _ = std::fs::write(
        &path,
        serde_json::to_vec_pretty(&stored).unwrap_or_default(),
    );
    // A fresh identity invalidates any desktop certificate pinned by an older sim.
    let _ = std::fs::remove_file(state_path(SIM_FP_FILE));
    SimIdentity {
        cert_der: generated.cert_der,
        key_pkcs8: generated.key_pkcs8,
        fingerprint,
    }
}

fn valid_fp(value: &str) -> Option<String> {
    let v = value.trim().to_ascii_lowercase();
    (v.len() == 64 && v.chars().all(|c| c.is_ascii_hexdigit())).then_some(v)
}

fn load_desktop_pin() -> Option<String> {
    std::fs::read_to_string(state_path(SIM_FP_FILE))
        .ok()
        .and_then(|s| valid_fp(&s))
}

fn save_desktop_pin(fp: &str) {
    let _ = std::fs::write(state_path(SIM_FP_FILE), fp);
}

/// Accepts any client certificate during pairing; the PIN handler records the
/// presented SPKI fingerprint and persists it as the pinned desktop identity.
/// For the control link (`require_pin = true`) only that exact certificate is
/// accepted.
#[derive(Debug)]
struct SimClientVerifier {
    pinned: Arc<Mutex<Option<String>>>,
    require_pin: bool,
}

impl ClientCertVerifier for SimClientVerifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, TlsError> {
        let fp = lynko_core::spki_sha256(end_entity.as_ref())
            .map_err(|e| TlsError::General(format!("bad client certificate: {e}")))?;
        if self.require_pin {
            let pinned = self.pinned.lock().unwrap();
            match pinned.as_deref() {
                Some(expected) if expected.eq_ignore_ascii_case(&fp) => {}
                Some(_) => {
                    return Err(TlsError::General("desktop certificate pin mismatch".into()))
                }
                None => {
                    return Err(TlsError::General(
                        "no paired desktop certificate pinned".into(),
                    ))
                }
            }
        }
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        Err(TlsError::General("TLS 1.3 is required".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        let provider = rustls::crypto::ring::default_provider();
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn server_config(
    identity: &SimIdentity,
    verifier: Arc<dyn ClientCertVerifier>,
) -> rustls::ServerConfig {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cert = CertificateDer::from(identity.cert_der.clone());
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(identity.key_pkcs8.clone()));
    rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("TLS 1.3 server config")
        .with_client_cert_verifier(verifier)
        .with_single_cert(vec![cert], key)
        .expect("sim server certificate")
}

fn sim_caps() -> Capabilities {
    Capabilities {
        screen_capture: true,
        input_injection: true,
        text_input: true,
        clipboard_sync: true,
        file_transfer: true,
        notifications: true,
        audio_capture: true,
        battery_status: true,
        messages: true,
        calls: true,
        media: true,
        photos: true,
        contacts: true,
        ring: true,
    }
}

fn pick_ipv4() -> Option<IpAddr> {
    let mdns = ServiceDaemon::new().ok()?;
    let rx = mdns.browse("_services._dns-sd._udp.local.").ok()?;
    let ip = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(1200);
        while std::time::Instant::now() < deadline {
            if let Ok(mdns_sd::ServiceEvent::ServiceResolved(info)) =
                rx.recv_timeout(deadline - std::time::Instant::now())
            {
                if let Some(ip) = info.get_addresses().iter().find(|i| i.is_ipv4()) {
                    return Some(*ip);
                }
            }
        }
        None
    }))
    .ok()
    .flatten();
    let _ = mdns.stop_browse("_services._dns-sd._udp.local.");
    ip
}

#[tokio::main]
async fn main() {
    println!("lynko-sim: fake phone starting (pinned TLS 1.3 + 3-lane QoS + UDP fallback)");

    let ip = pick_ipv4().unwrap_or_else(|| IpAddr::from([127, 0, 0, 1]));
    println!("sim: advertising on {ip}");

    let identity = Arc::new(load_or_create_identity());
    let pinned = Arc::new(Mutex::new(load_desktop_pin()));
    println!(
        "sim: TLS fingerprint {} security code {}",
        identity.fingerprint,
        pairing_security_code(&identity.fingerprint)
    );

    // 1) mDNS advertisement (TXT fp lets discovery know the expected pin)
    let mdns = ServiceDaemon::new().expect("mdns daemon");
    let caps_txt = sim_caps().to_txt();
    let props: HashMap<String, String> = [
        ("pretty_name", "Pixel Sim (Lynko)".to_string()),
        ("cap", caps_txt.clone()),
        ("caps", caps_txt.clone()),
        ("fp", identity.fingerprint.clone()),
        ("v", "1".to_string()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    let service = ServiceInfo::new(
        SERVICE_TYPE,
        SIM_INSTANCE,
        &format!("{}.local.", hostname()),
        ip,
        PAIR_PORT,
        Some(props),
    )
    .expect("service info")
    .enable_addr_auto();
    mdns.register(service).expect("register");
    println!("sim: mDNS registered (pair={PAIR_PORT}, link={LINK_PORT})");

    // 1b) UDP broadcast discovery fallback (works when mDNS is filtered)
    spawn_udp_beacon(identity.clone(), caps_txt);

    // 2) pairing server over TLS 1.3 (records the desktop's cert pin on success)
    tokio::spawn(run_pair_server(identity.clone(), pinned.clone()));

    // 3) pinned WSS control link server
    run_link_server(identity, pinned).await;
}

fn hostname() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_else(|_| SIM_INSTANCE.into())
}

fn discovery_socket() -> std::io::Result<UdpSocket> {
    let socket = socket2::Socket::new(
        socket2::Domain::IPV4,
        socket2::Type::DGRAM,
        Some(socket2::Protocol::UDP),
    )?;
    socket.set_reuse_address(true)?;
    #[cfg(unix)]
    let _ = socket.set_reuse_port(true);
    socket.set_broadcast(true)?;
    socket.bind(&std::net::SocketAddr::from(([0, 0, 0, 0], DISCOVERY_PORT)).into())?;
    Ok(socket.into())
}

fn spawn_udp_beacon(identity: Arc<SimIdentity>, caps_txt: String) {
    std::thread::spawn(move || {
        let socket = match discovery_socket() {
            Ok(s) => s,
            Err(e) => {
                eprintln!("sim: UDP discovery unavailable on :{DISCOVERY_PORT}: {e}");
                return;
            }
        };
        let _ = socket.set_read_timeout(Some(Duration::from_millis(500)));
        let mut beacon = DiscoveryBeacon::new(
            "phone",
            SIM_INSTANCE,
            &format!("{SIM_INSTANCE}.{SERVICE_TYPE}"),
            "Pixel Sim (Lynko)",
        );
        beacon.pair_port = PAIR_PORT;
        beacon.link_port = LINK_PORT;
        beacon.transfer_port = 7914;
        beacon.caps = caps_txt;
        beacon.fp = identity.fingerprint.clone();
        let payload = beacon.to_bytes();
        let mut last_beacon = std::time::Instant::now() - Duration::from_secs(10);
        let mut buf = [0u8; 2048];
        loop {
            if last_beacon.elapsed() >= Duration::from_secs(3) {
                let _ = socket.send_to(&payload, ("255.255.255.255", DISCOVERY_PORT));
                last_beacon = std::time::Instant::now();
            }
            if let Ok((n, src)) = socket.recv_from(&mut buf) {
                if let Some(b) = DiscoveryBeacon::from_bytes(&buf[..n]) {
                    if b.role == "desktop" {
                        // Unicast reply: gets through APs that drop broadcast.
                        let _ = socket.send_to(&payload, (src.ip(), DISCOVERY_PORT));
                    }
                }
            }
        }
    });
}

async fn run_pair_server(identity: Arc<SimIdentity>, pinned: Arc<Mutex<Option<String>>>) {
    let config = server_config(
        &identity,
        Arc::new(SimClientVerifier {
            pinned: pinned.clone(),
            require_pin: false,
        }),
    );
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind(("0.0.0.0", PAIR_PORT))
        .await
        .expect("pair listener");
    println!("sim: pairing server on https://…:{PAIR_PORT} (TLS 1.3, PIN 1234)");
    loop {
        let (tcp, addr) = match listener.accept().await {
            Ok(x) => x,
            Err(e) => {
                eprintln!("sim: pair accept error: {e}");
                continue;
            }
        };
        let acceptor = acceptor.clone();
        let identity = identity.clone();
        let pinned = pinned.clone();
        tokio::spawn(async move {
            let mut tls =
                match tokio::time::timeout(Duration::from_secs(8), acceptor.accept(tcp)).await {
                    Ok(Ok(t)) => t,
                    Ok(Err(e)) => {
                        println!("sim: pair TLS handshake failed from {addr}: {e}");
                        return;
                    }
                    Err(_) => {
                        println!("sim: pair TLS handshake timed out from {addr}");
                        return;
                    }
                };
            let peer_fp = tls
                .get_ref()
                .1
                .peer_certificates()
                .and_then(|certs| certs.first())
                .and_then(|c| lynko_core::spki_sha256(c.as_ref()).ok())
                .unwrap_or_default();
            let mut buf: Vec<u8> = Vec::new();
            let mut tmp = [0u8; 4096];
            let head_end = loop {
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break Some(pos);
                }
                if buf.len() > 128 * 1024 {
                    break None;
                }
                match tokio::time::timeout(Duration::from_secs(4), tls.read(&mut tmp)).await {
                    Ok(Ok(0)) | Err(_) => break None,
                    Ok(Ok(n)) => buf.extend_from_slice(&tmp[..n]),
                    Ok(Err(_)) => break None,
                }
            };
            let Some(head_end) = head_end else { return };
            let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
            let mut lines = head.split("\r\n");
            let mut first = lines.next().unwrap_or("").split_whitespace();
            let method = first.next().unwrap_or("").to_string();
            let path = first
                .next()
                .unwrap_or("/")
                .split('?')
                .next()
                .unwrap_or("/")
                .to_string();
            let mut content_length = 0usize;
            for line in lines {
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        content_length = value.trim().parse().unwrap_or(0);
                    }
                }
            }
            if content_length > 64 * 1024 {
                return;
            }
            let body_start = head_end + 4;
            while buf.len() < body_start + content_length {
                match tokio::time::timeout(Duration::from_secs(4), tls.read(&mut tmp)).await {
                    Ok(Ok(0)) | Err(_) => break,
                    Ok(Ok(n)) => buf.extend_from_slice(&tmp[..n]),
                    Ok(Err(_)) => break,
                }
            }
            let body = String::from_utf8_lossy(
                &buf[body_start..buf.len().min(body_start + content_length)],
            )
            .to_string();
            let (status, reply) =
                pair_http_reply(&method, &path, &body, &peer_fp, &identity, &pinned);
            let body = reply.into_bytes();
            let reason = match status {
                200 => "OK",
                404 => "Not Found",
                _ => "Error",
            };
            let head = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = tls.write_all(head.as_bytes()).await;
            let _ = tls.write_all(&body).await;
            let _ = tls.flush().await;
            let _ = tls.shutdown().await;
        });
    }
}

fn pair_http_reply(
    method: &str,
    path: &str,
    body: &str,
    peer_fp: &str,
    identity: &SimIdentity,
    pinned: &Arc<Mutex<Option<String>>>,
) -> (u16, String) {
    if path != "/pair" {
        return (404, "{\"ok\":false,\"error\":\"not found\"}".to_string());
    }
    let parsed = if method == "POST" {
        serde_json::from_str::<PairRequest>(body).ok()
    } else {
        None
    };
    let peer = valid_fp(peer_fp);
    let ok = match (&parsed, &peer) {
        (Some(pr), Some(_)) => pr.pin == "1234" && pr.protocol_version == PROTOCOL_VERSION,
        _ => false,
    };
    if ok {
        let pr = parsed.as_ref().unwrap();
        let fp = peer.clone().unwrap();
        *pinned.lock().unwrap() = Some(fp.clone());
        save_desktop_pin(&fp);
        println!(
            "sim: PAIRED by {} — pinned desktop {}",
            pr.desktop_name,
            &fp[..12]
        );
    } else if parsed.is_some() && peer.is_none() {
        println!("sim: pair REJECTED (no client certificate)");
    } else {
        println!("sim: pair REJECTED (GET probe, bad pin or version)");
    }
    let resp = PairResponse {
        ok,
        error: if ok {
            None
        } else if peer.is_none() {
            Some("client certificate required".into())
        } else {
            Some("bad pin".into())
        },
        device_name: "Pixel Sim (Lynko)".into(),
        capabilities: sim_caps(),
        link_port: LINK_PORT,
        transfer_port: 7914,
        fingerprint: identity.fingerprint.clone(),
    };
    (
        200,
        serde_json::to_string(&resp).unwrap_or_else(|_| "{}".into()),
    )
}

async fn run_link_server(identity: Arc<SimIdentity>, pinned: Arc<Mutex<Option<String>>>) {
    let config = server_config(
        &identity,
        Arc::new(SimClientVerifier {
            pinned: pinned.clone(),
            require_pin: true,
        }),
    );
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind(("0.0.0.0", LINK_PORT))
        .await
        .expect("link listener");
    println!("sim: control link on wss://…:{LINK_PORT}/link (TLS 1.3, pinned desktop cert)");
    loop {
        let (stream, addr) = match listener.accept().await {
            Ok(x) => x,
            Err(e) => {
                eprintln!("sim: accept error: {e}");
                continue;
            }
        };
        let acceptor = acceptor.clone();
        tokio::spawn(async move {
            match tokio::time::timeout(Duration::from_secs(8), acceptor.accept(stream)).await {
                Ok(Ok(tls)) => {
                    println!("sim: desktop connected from {addr} (TLS 1.3 pinned)");
                    handle_link(tls).await;
                }
                Ok(Err(e)) => println!("sim: link TLS rejected from {addr}: {e}"),
                Err(_) => println!("sim: link TLS handshake timed out from {addr}"),
            }
        });
    }
}

async fn handle_link(stream: TlsStream<TcpStream>) {
    let ws = tokio_tungstenite::accept_async(stream).await;
    let ws = match ws {
        Ok(w) => w,
        Err(e) => {
            eprintln!("sim: ws handshake failed: {e}");
            return;
        }
    };
    let (mut sink, mut stream_rx) = ws.split();

    let (tx, mut rx) = mpsc::unbounded_channel::<Message>();

    // screen stream state (activated by StartScreen)
    let streaming = Arc::new(AtomicU64::new(0)); // 0 = off, 1 = on
    let frame_tx = tx.clone();
    let stream_flag = streaming.clone();
    tokio::spawn(async move {
        let mut frame_n: u64 = 0;
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            if stream_flag.load(Ordering::Relaxed) != 1 {
                continue;
            }
            frame_n += 1;
            let jpeg = render_frame(frame_n);
            let mut msg = Vec::with_capacity(3 + jpeg.len());
            msg.extend_from_slice(b"LV1");
            msg.extend_from_slice(&jpeg);
            if frame_tx.send(Message::binary(msg)).is_err() {
                break;
            }
        }
    });

    // Audio stream (activated by StartAudio): real LA1 PCM frames at 48 kHz
    // mono, 20 ms per frame, so e2e can prove the desktop actually decodes
    // them as audio instead of swallowing them as file chunks.
    let audio_on = Arc::new(AtomicU64::new(0));
    let audio_flag = audio_on.clone();
    let audio_tx = tx.clone();
    tokio::spawn(async move {
        // 48 kHz mono, 20 ms frames — mirrors the real phone's AudioSession
        // (AudioPlaybackCapture runs at the mixer rate) so the harness
        // exercises the same framing the device produces.
        let rate: u16 = 48_000;
        let n: usize = (rate as usize) / 50; // 20 ms
        let mut t: usize = 0;
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            if audio_flag.load(Ordering::Relaxed) != 1 {
                continue;
            }
            // 440 Hz sine so a listener can hear it is real audio, not silence.
            let samples: Vec<i16> = (0..n)
                .map(|i| {
                    let p = 2.0 * std::f64::consts::PI * 440.0 * (t + i) as f64 / rate as f64;
                    ((p.sin() * 12_000.0) as i16).clamp(-32_768, 32_767)
                })
                .collect();
            t += n;
            if audio_tx
                .send(Message::binary(encode_audio(rate, 1, &samples)))
                .is_err()
            {
                break;
            }
        }
    });

    // battery + notification ticker
    tokio::spawn(async move {
        let mut pct: i8 = 78;
        let mut tick: u64 = 0;
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(6)).await;
            tick += 1;
            pct = (pct - 1).clamp(20, 100);
            let charging = tick % 3 == 0;
            if tx
                .send(Message::text(
                    serde_json::to_string(&Event::Battery {
                        pct: pct as u8,
                        charging,
                    })
                    .unwrap(),
                ))
                .is_err()
            {
                break;
            }
            if tick % 4 == 0 {
                let apps = ["Telegram", "WhatsApp", "Gmail", "Instagram"];
                let titles = [
                    "Sara: salam!",
                    "New message",
                    "Invoice #231",
                    "ali liked your photo",
                ];
                let bodies = [
                    "did you see the lynko repo?",
                    "Your package arrives tomorrow 10-14",
                    "Your internet bill is ready",
                    "nice shot 🔥",
                ];
                let i = (tick / 4) as usize % apps.len();
                if tx
                    .send(Message::text(
                        serde_json::to_string(&Event::Notification {
                            app: apps[i].into(),
                            title: titles[i].into(),
                            body: bodies[i].into(),
                            notif_id: 0,
                        })
                        .unwrap(),
                    ))
                    .is_err()
                {
                    break;
                }
            }
        }
    });

    let mut open_files: HashMap<String, (std::fs::File, u64)> = HashMap::new();
    let clip: Arc<std::sync::Mutex<String>> =
        Arc::new(std::sync::Mutex::new(String::from("sim initial clipboard")));

    loop {
        tokio::select! {
            out = rx.recv() => {
                match out {
                    Some(m) => { if sink.send(m).await.is_err() { break; } }
                    None => break,
                }
            }
            inc = stream_rx.next() => {
                match inc {
                    Some(Ok(Message::Text(txt))) => {
                        // The desktop announces itself with a `hello` frame that
                        // is not part of core's Command enum (the phone handles
                        // it as a plain JSON tag). Acknowledge-and-ignore here so
                        // it does not show up as a bad command.
                        let hello = serde_json::from_str::<serde_json::Value>(&txt)
                            .ok()
                            .filter(|v| v.get("t").and_then(|t| t.as_str()) == Some("hello"));
                        if let Some(v) = hello {
                            let alias = v.pointer("/d/alias").and_then(|a| a.as_str()).unwrap_or("");
                            println!("sim: desktop hello alias={alias}");
                            continue;
                        }
                        match serde_json::from_str::<Command>(&txt) {
                            Ok(cmd) => {
                                let reply = handle_command(cmd, &clip, &mut open_files, &streaming, &audio_on).await;
                                if let Some(ev) = reply {
                                    if sink.send(Message::text(serde_json::to_string(&ev).unwrap())).await.is_err() { break; }
                                }
                            }
                            Err(e) => println!("sim: bad command: {e} — {txt}"),
                        }
                    }
                    Some(Ok(Message::Binary(bin))) => {
                        if let DecodedFrame::Chunk { id, data } = decode_frame(&bin) {
                            let entry = open_files.entry(id.clone()).or_insert_with(|| {
                                let path = format!("downloads/{id}.bin");
                                println!("sim: file begin {id} -> {path}");
                                // Relative to the sim's cwd, which is the repo
                                // root when launched from there — create it or
                                // File::create panics and the transfer dies.
                                let _ = std::fs::create_dir_all("downloads");
                                (std::fs::File::create(&path).expect("create file"), 0u64)
                            });
                            use std::io::Write;
                            let _ = entry.0.write_all(&data);
                            entry.1 += data.len() as u64;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => {
                        println!("sim: desktop disconnected");
                        break;
                    }
                    _ => {}
                }
            }
        }
    }
}

async fn handle_command(
    cmd: Command,
    clip: &Arc<std::sync::Mutex<String>>,
    open_files: &mut HashMap<String, (std::fs::File, u64)>,
    streaming: &Arc<AtomicU64>,
    audio_on: &Arc<AtomicU64>,
) -> Option<Event> {
    match cmd {
        Command::Copy { text } => {
            *clip.lock().unwrap() = text.clone();
            println!("sim: clipboard set ({} chars)", text.len());
            Some(Event::Log {
                msg: format!("clipboard set ({} chars)", text.len()),
            })
        }
        Command::Paste => {
            let text = clip.lock().unwrap().clone();
            Some(Event::ClipboardReply { text })
        }
        Command::StatusGet => Some(Event::Battery {
            pct: 82,
            charging: false,
        }),
        Command::StartScreen => {
            streaming.store(1, Ordering::Relaxed);
            println!("sim: screen start → live JPEG frames (2fps)");
            Some(Event::Log {
                msg: "screen capture started (sim pattern)".into(),
            })
        }
        Command::StopScreen => {
            streaming.store(0, Ordering::Relaxed);
            Some(Event::Log {
                msg: "screen stopped".into(),
            })
        }
        Command::StartAudio => {
            audio_on.store(1, Ordering::Relaxed);
            Some(Event::Log {
                msg: "audio capture started (sim 440Hz tone)".into(),
            })
        }
        Command::StopAudio => {
            audio_on.store(0, Ordering::Relaxed);
            Some(Event::Log {
                msg: "audio stopped".into(),
            })
        }
        Command::FileBegin { id, name, size } => {
            let chunks = size.div_ceil(lynko_core::FILE_CHUNK_SIZE as u64);
            println!("sim: file begin {name} ({size} bytes, ~{chunks} chunks) id={id}");
            Some(Event::Log {
                msg: format!("receiving {name} ({size} bytes)"),
            })
        }
        Command::Tap { x, y } => {
            println!("sim: TAP at ({x:.3},{y:.3})");
            Some(Event::Log {
                msg: format!("tap ({x:.2}, {y:.2})"),
            })
        }
        Command::Swipe { x1, y1, x2, y2 } => {
            println!("sim: SWIPE ({x1:.2},{y1:.2})→({x2:.2},{y2:.2})");
            Some(Event::Log {
                msg: format!("swipe → ({x2:.2}, {y2:.2})"),
            })
        }
        Command::Key { key } => {
            println!("sim: KEY {key}");
            Some(Event::Log {
                msg: format!("key {key}"),
            })
        }
        Command::Text { text } => {
            println!("sim: TEXT {:?}", text);
            Some(Event::Log {
                msg: format!("text {:?}", text),
            })
        }
        Command::Signal { payload } => {
            println!("sim: SIGNAL {:?}", payload);
            None
        }
        Command::FileEnd { id } => {
            println!("sim: file end id={id}");
            Some(Event::Log {
                msg: format!("received file id={id}"),
            })
        }
        Command::DragStart { x, y, .. } => {
            println!("sim: DRAGSTART ({x:.3},{y:.3})");
            Some(Event::Log {
                msg: format!("drag start ({x:.2}, {y:.2})"),
            })
        }
        Command::DragMove { x, y, .. } => {
            println!("sim: DRAGMOVE ({x:.3},{y:.3})");
            None
        }
        Command::DragEnd { x, y, .. } => {
            println!("sim: DRAGEND ({x:.3},{y:.3})");
            Some(Event::Log {
                msg: format!("drag end ({x:.2}, {y:.2})"),
            })
        }
        Command::SetQuality { max_width, quality } => {
            println!("sim: SETQUALITY max_width={max_width} quality={quality}");
            Some(Event::Log {
                msg: format!("quality set ({}p, q{quality})", max_width),
            })
        }
        Command::NotifReply {
            app,
            notif_id,
            text,
        } => {
            println!("sim: NOTIFREPLY {app}#{notif_id} {:?}", text);
            Some(Event::Log {
                msg: format!("notif reply {app}"),
            })
        }
        Command::Dnd { on } => {
            println!("sim: DND {on}");
            Some(Event::Log {
                msg: format!("dnd {on}"),
            })
        }
        Command::ListApps => {
            println!("sim: LISTAPPS");
            Some(Event::AppList {
                apps: vec![
                    lynko_core::AppEntry {
                        package: "com.android.settings".into(),
                        label: "Settings".into(),
                    },
                    lynko_core::AppEntry {
                        package: "com.android.chrome".into(),
                        label: "Chrome".into(),
                    },
                    lynko_core::AppEntry {
                        package: "com.android.camera".into(),
                        label: "Camera".into(),
                    },
                ],
            })
        }
        Command::LaunchApp { package } => {
            println!("sim: LAUNCHAPP {package}");
            Some(Event::Log {
                msg: format!("launched {package}"),
            })
        }
        Command::SmsThreads => Some(Event::SmsThreads {
            items: sim_threads(),
        }),
        Command::SmsMessages { thread_id, limit } => Some(Event::SmsMessages {
            thread_id,
            items: sim_messages(thread_id, limit as usize),
        }),
        Command::SmsSend { address, body } => {
            println!("sim: SMS -> {address} ({} chars)", body.len());
            Some(Event::SmsSent {
                address,
                ok: true,
                error: None,
            })
        }
        Command::CallLog { limit } => Some(Event::CallLog {
            items: sim_calls().into_iter().take(limit as usize).collect(),
        }),
        Command::CallAction { action, number } => {
            let (name, num) = match action {
                CallAction::Dial => ("dial", number.unwrap_or_default()),
                CallAction::Answer => ("answer", String::new()),
                CallAction::End => ("end", String::new()),
            };
            println!("sim: CALL {name} {num}");
            Some(Event::CallState {
                state: if action == CallAction::End {
                    "idle"
                } else {
                    "offhook"
                }
                .into(),
                number: num,
                name: match action {
                    CallAction::Answer => "Sara".into(),
                    _ => String::new(),
                },
            })
        }
        Command::MediaGet => Some(sim_media()),
        Command::MediaControl { action } => {
            println!("sim: MEDIA {action:?}");
            Some(sim_media())
        }
        Command::PhotoList { offset, limit } => {
            let items = sim_photos();
            let total = items.len() as u32;
            Some(Event::Photos {
                items: items
                    .into_iter()
                    .skip(offset as usize)
                    .take(limit as usize)
                    .collect(),
                total,
            })
        }
        Command::PhotoFetch { id, full } => Some(Event::PhotoData {
            id,
            full,
            mime: "image/jpeg".into(),
            data_b64: {
                use base64::Engine;
                base64::engine::general_purpose::STANDARD.encode(render_frame(7))
            },
            error: None,
        }),
        Command::Ring { on } => {
            println!("sim: RING {on}");
            Some(Event::RingState { on })
        }
        Command::DeviceInfo => Some(Event::DeviceInfo {
            model: "Pixel Sim".into(),
            wifi: "sim-net".into(),
            bt: "Lynko Sim".into(),
            ip: "10.0.0.2".into(),
        }),
    }
    // encode_chunk is exercised by the desktop sender; sim just decodes.
    // (referenced so the import stays honest in this file)
    .map(|e| {
        let _ = encode_chunk;
        e
    })
}

fn sim_threads() -> Vec<SmsThread> {
    let now = 1_766_000_000_000i64;
    vec![
        SmsThread {
            id: 1,
            address: "+15550100".into(),
            name: "Sara".into(),
            snippet: "see you at 8".into(),
            ts: now,
            unread: 2,
        },
        SmsThread {
            id: 2,
            address: "+15550200".into(),
            name: "Delivery".into(),
            snippet: "Your parcel is on the way".into(),
            ts: now - 3_600_000,
            unread: 0,
        },
        SmsThread {
            id: 3,
            address: "7010".into(),
            name: String::new(),
            snippet: "Code: 55231".into(),
            ts: now - 86_400_000,
            unread: 0,
        },
    ]
}

fn sim_messages(thread_id: i64, limit: usize) -> Vec<SmsMessage> {
    let now = 1_766_000_000_000i64;
    let address = if thread_id == 2 {
        "+15550200"
    } else {
        "+15550100"
    };
    (0..6)
        .map(|i| SmsMessage {
            id: thread_id * 100 + i,
            address: address.into(),
            name: if thread_id == 1 {
                "Sara".into()
            } else {
                String::new()
            },
            body: format!("message {i} in thread {thread_id}"),
            ts: now - (6 - i as i64) * 600_000,
            outgoing: i % 2 == 1,
        })
        .skip(6usize.saturating_sub(limit))
        .collect()
}

fn sim_calls() -> Vec<CallEntry> {
    let now = 1_766_000_000_000i64;
    vec![
        CallEntry {
            id: 1,
            number: "+15550100".into(),
            name: "Sara".into(),
            ts: now,
            kind: "missed".into(),
            duration: 0,
        },
        CallEntry {
            id: 2,
            number: "+15550200".into(),
            name: "Delivery".into(),
            ts: now - 7_200_000,
            kind: "out".into(),
            duration: 42,
        },
        CallEntry {
            id: 3,
            number: "+15550100".into(),
            name: "Sara".into(),
            ts: now - 90_000_000,
            kind: "in".into(),
            duration: 183,
        },
    ]
}

fn sim_media() -> Event {
    Event::MediaState {
        playing: true,
        title: "Nights".into(),
        artist: "Sim Band".into(),
        album: "Test LP".into(),
        app: "Lynko Player".into(),
        position: 42_000,
        duration: 214_000,
    }
}

fn sim_photos() -> Vec<PhotoItem> {
    let now = 1_766_000_000_000i64;
    (0..6)
        .map(|i| PhotoItem {
            id: format!("sim-{i}"),
            name: format!("IMG_{i}.jpg"),
            mime: "image/jpeg".into(),
            size: 12_000,
            width: 108,
            height: 240,
            ts: now - i as i64 * 60_000,
        })
        .collect()
}

/// Generate a 108×240 JPEG test pattern that shifts hue per frame.
fn render_frame(frame: u64) -> Vec<u8> {
    use jpeg_encoder::{ColorType, Encoder};
    let w: u32 = 108;
    let h: u32 = 240;
    let mut pixels = vec![0u8; (w * h * 3) as usize];
    for y in 0..h {
        for x in 0..w {
            let hue = ((x as f64 / w as f64 * 360.0) + (frame as f64 * 15.0)) % 360.0;
            let val = ((y as f64 / h as f64) * 0.7 + 0.3) * 255.0;
            let (r, g, b) = hsv_to_rgb(hue, 0.8, val / 255.0);
            let idx = ((y * w + x) * 3) as usize;
            pixels[idx] = r;
            pixels[idx + 1] = g;
            pixels[idx + 2] = b;
        }
    }
    let mut buf = Vec::new();
    {
        let enc = Encoder::new(&mut buf, 85);
        enc.encode(&pixels, w as u16, h as u16, ColorType::Rgb)
            .unwrap();
    }
    buf
}

fn hsv_to_rgb(h: f64, s: f64, v: f64) -> (u8, u8, u8) {
    let c = v * s;
    let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
    let m = v - c;
    let (r1, g1, b1) = match h as u32 {
        0..=59 => (c, x, 0.0),
        60..=119 => (x, c, 0.0),
        120..=179 => (0.0, c, x),
        180..=239 => (0.0, x, c),
        240..=299 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    (
        ((r1 + m) * 255.0) as u8,
        ((g1 + m) * 255.0) as u8,
        ((b1 + m) * 255.0) as u8,
    )
}
