//! Lynko shared protocol — used by the desktop (Tauri) and the phone
//! companion (Kotlin, or the Rust simulator during development).

use serde::{Deserialize, Serialize};

pub mod discovery;
pub mod qos;
pub mod tls;

pub use discovery::{pairing_security_code, DiscoveryBeacon, BEACON_VERSION, DISCOVERY_PORT};
pub use qos::{
    classify_frame, DropOldestQueue, QosLane, BULK_QUEUE_CAPACITY, CONTROL_QUEUE_CAPACITY,
    MEDIA_QUEUE_CAPACITY,
};
pub use tls::{extract_spki, sha256_hex, spki_sha256, LocalIdentity};

/// Protocol version exchanged during pairing and the `hello` frame.
/// Version 2 requires TLS 1.3 with pinned certificates and includes the UDP
/// discovery fallback; version 1 plaintext endpoints are not accepted.
pub const PROTOCOL_VERSION: u32 = 2;

/// mDNS service type phones advertise.
pub const SERVICE_TYPE: &str = "_lynko._tcp.local.";

/// Default ports. Pairing is HTTPS on `pair_port`, the control link is a
/// pinned WSS (TLS 1.3) on `link_port`, and LAN discovery also uses UDP
/// `DISCOVERY_PORT` when mDNS is unavailable.
pub const PAIR_PORT: u16 = 7912;
pub const LINK_PORT: u16 = 7913;

/// Maximum file chunk payload (bytes) carried in one binary WS frame.
pub const FILE_CHUNK_SIZE: usize = 256 * 1024;

/// Capabilities a phone reports at discovery (TXT) and pairing (JSON).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Capabilities {
    pub screen_capture: bool,
    pub input_injection: bool,
    pub text_input: bool,
    pub clipboard_sync: bool,
    pub file_transfer: bool,
    pub notifications: bool,
    pub audio_capture: bool,
    pub battery_status: bool,
    /// Companion data (SMS, calls, gallery, contacts) and the ring command.
    /// A false flag means the matching Android permission was not granted —
    /// the desktop shows a reason instead of an empty panel.
    #[serde(default)]
    pub messages: bool,
    #[serde(default)]
    pub calls: bool,
    #[serde(default)]
    pub media: bool,
    #[serde(default)]
    pub photos: bool,
    #[serde(default)]
    pub contacts: bool,
    #[serde(default)]
    pub ring: bool,
}

impl Capabilities {
    /// Parse the `cap=` TXT value: comma-separated keys, e.g. `cap=clip,files,notif`.
    pub fn from_txt(val: &str) -> Self {
        let mut c = Capabilities::default();
        for k in val.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            match k {
                "screen" => c.screen_capture = true,
                "input" => c.input_injection = true,
                "text" => c.text_input = true,
                "clip" => c.clipboard_sync = true,
                "files" => c.file_transfer = true,
                "notif" => c.notifications = true,
                "audio" => c.audio_capture = true,
                "batt" => c.battery_status = true,
                "msg" => c.messages = true,
                "calls" => c.calls = true,
                "media" => c.media = true,
                "photos" => c.photos = true,
                "contacts" => c.contacts = true,
                "ring" => c.ring = true,
                _ => {}
            }
        }
        c
    }

    /// Render the TXT `cap=` value.
    pub fn to_txt(&self) -> String {
        let mut v = Vec::new();
        if self.screen_capture {
            v.push("screen");
        }
        if self.input_injection {
            v.push("input");
        }
        if self.text_input {
            v.push("text");
        }
        if self.clipboard_sync {
            v.push("clip");
        }
        if self.file_transfer {
            v.push("files");
        }
        if self.notifications {
            v.push("notif");
        }
        if self.audio_capture {
            v.push("audio");
        }
        if self.battery_status {
            v.push("batt");
        }
        if self.messages {
            v.push("msg");
        }
        if self.calls {
            v.push("calls");
        }
        if self.media {
            v.push("media");
        }
        if self.photos {
            v.push("photos");
        }
        if self.contacts {
            v.push("contacts");
        }
        if self.ring {
            v.push("ring");
        }
        v.join(",")
    }
}

/// Desktop → phone pairing request (HTTP POST /pair body).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairRequest {
    pub protocol_version: u32,
    pub pin: String,
    pub desktop_name: String,
}

/// Phone → desktop pairing response (HTTP body, 200 on success).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairResponse {
    pub ok: bool,
    pub error: Option<String>,
    pub device_name: String,
    pub capabilities: Capabilities,
    /// WS port for the control link (usually `LINK_PORT`).
    pub link_port: u16,
    /// HTTP port for the LocalSend-style transfer server (0 = unsupported).
    #[serde(default)]
    pub transfer_port: u16,
    /// Hex SHA-256 of the phone's TLS SPKI. The desktop also records the
    /// fingerprint it saw on the wire; if both are present they must match.
    #[serde(default)]
    pub fingerprint: String,
}

/// Commands desktop → phone over the control link (JSON text frames).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "t", content = "d", rename_all = "snake_case")]
pub enum Command {
    /// Phone should copy this text to its clipboard.
    Copy {
        text: String,
    },
    /// Phone should return its current clipboard text.
    Paste,
    /// Phone should start screen capture (returns an SDP offer response later
    /// via the signaling channel on the same socket).
    StartScreen,
    StopScreen,
    StartAudio,
    StopAudio,
    /// Ask for battery/status snapshot (phone also pushes `Event::Battery`).
    StatusGet,
    /// Binary file transfer preamble (chunks follow as binary frames).
    FileBegin {
        id: String,
        name: String,
        size: u64,
    },
    /// Last chunk sent — receiver flushes its buffer to disk now.
    FileEnd {
        id: String,
    },
    /// Screen/audio signaling payload (SDP offer/answer, ICE — opaque JSON).
    /// The real phone answers WebRTC; the simulator answers `{"kind":"sim-video"}`.
    Signal {
        payload: serde_json::Value,
    },
    /// Inject a tap at normalized screen coordinates (0..1).
    Tap {
        x: f32,
        y: f32,
    },
    /// Inject a swipe between normalized coordinates.
    Swipe {
        x1: f32,
        y1: f32,
        x2: f32,
        y2: f32,
    },
    /// Live-drag segments (stroke continuation): first segment starts the
    /// pointer down, `false` segments continue it, the last `true` one lifts.
    /// `dt` = real pointer-sample gaps in ms, measured on the DESKTOP — the
    /// phone sizes each segment from these, never from network arrival
    /// timing (arrivals batch and burst; arrival gaps lie about velocity).
    /// Missing dt (older desktop) → phone falls back to arrival timing.
    DragStart {
        x: f32,
        y: f32,
        #[serde(default)]
        dt: u32,
    },
    DragMove {
        x: f32,
        y: f32,
        #[serde(default)]
        dt: u32,
    },
    DragEnd {
        x: f32,
        y: f32,
        #[serde(default)]
        dt: u32,
    },
    /// Inject a key press (android keycode name or UI key, e.g. "Enter").
    Key {
        key: String,
    },
    /// Inject a text commit (IME string).
    Text {
        text: String,
    },
    /// Reply to a phone notification via its RemoteInput action.
    NotifReply {
        app: String,
        notif_id: i32,
        text: String,
    },
    /// Re-tune the phone's capture: cap the long edge and JPEG quality.
    /// 0 means "leave this knob alone", so the desktop can send only what
    /// changed. The phone applies it live, without dropping the projection.
    SetQuality {
        #[serde(default)]
        max_width: u32,
        #[serde(default)]
        quality: u32,
    },
    /// Smart View parity: mute the phone notification relay to the desktop
    /// while mirroring (Flow's "Do not disturb" in the Smart View bar).
    Dnd {
        on: bool,
    },
    /// Smart View parity: launch an app on the phone by package name
    /// (Flow's "Favorites" quick-launch inside the mirror window).
    LaunchApp {
        package: String,
    },
    /// Smart View parity: request the phone's launchable apps (for the
    /// Favorites picker). Phone replies with `Event::AppList`.
    ListApps,
    /// Companion: latest SMS threads, newest first. → `Event::SmsThreads`.
    SmsThreads,
    /// Companion: messages of one thread, oldest → newest. → `Event::SmsMessages`.
    SmsMessages {
        thread_id: i64,
        #[serde(default = "default_page")]
        limit: u32,
    },
    /// Companion: send an SMS through the phone's default SIM.
    /// → `Event::SmsSent` (delivery status is not tracked, only dispatch).
    SmsSend {
        address: String,
        body: String,
    },
    /// Companion: recent call log entries. → `Event::CallLog`.
    CallLog {
        #[serde(default = "default_page")]
        limit: u32,
    },
    /// Companion: dial/answer/hang up. `number` is required for `dial`.
    CallAction {
        action: CallAction,
        #[serde(default)]
        number: Option<String>,
    },
    /// Companion: current media session snapshot. → `Event::MediaState`.
    MediaGet,
    /// Companion: transport control of the active media session.
    MediaControl {
        action: MediaAction,
    },
    /// Companion: one page of gallery images, newest first. → `Event::Photos`.
    PhotoList {
        #[serde(default)]
        offset: u32,
        #[serde(default = "default_page")]
        limit: u32,
    },
    /// Companion: image bytes (thumb by default). → `Event::PhotoData`.
    PhotoFetch {
        id: String,
        #[serde(default)]
        full: bool,
    },
    /// Companion: ring the phone at max volume for a few seconds.
    Ring {
        on: bool,
    },
    /// Companion: read-only device facts (model / wifi / bluetooth / ip).
    DeviceInfo,
}

fn default_page() -> u32 {
    50
}

/// Target of `Command::CallAction`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallAction {
    Dial,
    Answer,
    End,
}

/// Target of `Command::MediaControl`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaAction {
    Toggle,
    Play,
    Pause,
    Next,
    Prev,
}

/// Events phone → desktop over the control link (JSON text frames).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "t", content = "d", rename_all = "snake_case")]
pub enum Event {
    Clipboard {
        text: String,
    },
    Battery {
        pct: u8,
        charging: bool,
    },
    Notification {
        app: String,
        title: String,
        body: String,
        /// Android notification id — needed to reply to this notification.
        /// `alias` keeps phones that emit the legacy camelCase `notifId`
        /// readable; without it `default` silently yields 0 and every reply
        /// targets a non-existent notification.
        #[serde(default, alias = "notifId")]
        notif_id: i32,
    },
    /// Authoritative phone-side state, pushed on every change. The desktop
    /// renders from THIS, never from guesswork about its own socket.
    PhoneState {
        link: bool,
        mirror: bool,
        locked: bool,
        /// Accessibility service is bound — gestures can actually be injected.
        /// False means "mirror is live but taps/swipes are dead": the desktop
        /// must say so instead of swallowing input commands.
        /// `default` keeps older phones (which don't send it) parseable.
        #[serde(default)]
        control: bool,
    },
    /// Reply to `Command::Paste`.
    ClipboardReply {
        text: String,
    },
    /// File transfer finished (phone-side).
    FileDone {
        id: String,
        ok: bool,
        error: Option<String>,
    },
    /// Screen signaling payload (SDP/ICE, opaque JSON blob).
    Signal {
        payload: serde_json::Value,
    },
    Log {
        msg: String,
    },
    /// Smart View parity: phone's launchable apps (for the Favorites picker).
    AppList {
        apps: Vec<AppEntry>,
    },
    /// Companion: full SMS thread list.
    SmsThreads {
        items: Vec<SmsThread>,
    },
    /// Companion: messages of one thread.
    SmsMessages {
        thread_id: i64,
        items: Vec<SmsMessage>,
    },
    /// Companion: a new inbound SMS arrived while linked.
    SmsIncoming {
        thread: SmsThread,
        message: SmsMessage,
    },
    /// Companion: SMS dispatch result from `Command::SmsSend`.
    SmsSent {
        address: String,
        ok: bool,
        #[serde(default)]
        error: Option<String>,
    },
    /// Companion: recent call log.
    CallLog {
        items: Vec<CallEntry>,
    },
    /// Companion: live call state pushed on every change.
    CallState {
        state: String,
        #[serde(default)]
        number: String,
        #[serde(default)]
        name: String,
    },
    /// Companion: media session snapshot.
    MediaState {
        playing: bool,
        #[serde(default)]
        title: String,
        #[serde(default)]
        artist: String,
        #[serde(default)]
        album: String,
        #[serde(default)]
        app: String,
        #[serde(default)]
        position: u64,
        #[serde(default)]
        duration: u64,
    },
    /// Companion: gallery page.
    Photos {
        items: Vec<PhotoItem>,
        total: u32,
    },
    /// Companion: image bytes as base64 (thumb, or original when `full`).
    PhotoData {
        id: String,
        full: bool,
        #[serde(default)]
        mime: String,
        #[serde(default)]
        data_b64: String,
        #[serde(default)]
        error: Option<String>,
    },
    /// Companion: ring state echo (so the desktop can release the button).
    RingState {
        on: bool,
    },
    /// Companion: read-only device facts.
    DeviceInfo {
        #[serde(default)]
        model: String,
        #[serde(default)]
        wifi: String,
        #[serde(default)]
        bt: String,
        #[serde(default)]
        ip: String,
    },
}

/// One SMS conversation (the phone's `sms` provider thread).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SmsThread {
    pub id: i64,
    /// Raw address; may be a short code.
    pub address: String,
    /// Contact display name when resolvable, else empty.
    #[serde(default)]
    pub name: String,
    pub snippet: String,
    /// Epoch ms of the newest message in the thread.
    pub ts: i64,
    #[serde(default)]
    pub unread: u32,
}

/// One SMS message.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SmsMessage {
    pub id: i64,
    pub address: String,
    #[serde(default)]
    pub name: String,
    pub body: String,
    pub ts: i64,
    /// True for sent messages, false for received.
    pub outgoing: bool,
}

/// One call log row.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CallEntry {
    pub id: i64,
    pub number: String,
    #[serde(default)]
    pub name: String,
    pub ts: i64,
    /// `in` | `out` | `missed` | `rejected` | `blocked` | `voicemail`.
    pub kind: String,
    /// Call duration in seconds (0 for missed).
    #[serde(default)]
    pub duration: u64,
}

/// One gallery image (metadata only; bytes come from `PhotoData`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PhotoItem {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub mime: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
    #[serde(default)]
    pub ts: i64,
}

/// Smart View parity: one entry in the phone's app list.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppEntry {
    pub package: String,
    pub label: String,
}

/// Binary WS frame header for file chunks (desktop → phone).
/// Layout: b"LF1" + id_len(u8) + id(utf8) + data…
pub const CHUNK_MAGIC: &[u8; 3] = b"LF1";

/// Binary WS frame header for screen frames (phone → desktop).
/// Layout: b"LV1" + jpeg bytes.
pub const FRAME_MAGIC: &[u8; 3] = b"LV1";

/// Binary WS frame header for audio chunks (phone → desktop).
/// Layout: b"LA1" + u16 LE rate + u16 LE channels + u32 LE sample count + PCM i16 LE.
///
/// MUST NOT be `LF1`: that magic is the file-chunk header, and `decode_frame`
/// claims `LF1` first. Sharing it meant every audio frame was misparsed as a
/// file chunk (the sample rate's low byte was read as the id length), so audio
/// never reached the player.
pub const AUDIO_MAGIC: &[u8; 3] = b"LA1";

/// Build an audio frame. The phone and the sim both use this, so the framing
/// cannot drift between them.
pub fn encode_audio(rate: u16, channels: u16, samples: &[i16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(11 + samples.len() * 2);
    out.extend_from_slice(AUDIO_MAGIC);
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&(samples.len() as u32).to_le_bytes());
    for s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

pub fn encode_chunk(id: &str, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(3 + 1 + id.len() + data.len());
    out.extend_from_slice(CHUNK_MAGIC);
    out.push(id.len() as u8);
    out.extend_from_slice(id.as_bytes());
    out.extend_from_slice(data);
    out
}

pub enum DecodedFrame {
    Chunk { id: String, data: Vec<u8> },
    Text,
}

/// Decode a binary WS frame; `Text` for anything that isn't a chunk.
pub fn decode_frame(frame: &[u8]) -> DecodedFrame {
    if frame.len() > 4 && &frame[..3] == CHUNK_MAGIC {
        let id_len = frame[3] as usize;
        if frame.len() > 4 + id_len {
            let id = String::from_utf8_lossy(&frame[4..4 + id_len]).into_owned();
            let data = frame[4 + id_len..].to_vec();
            return DecodedFrame::Chunk { id, data };
        }
    }
    DecodedFrame::Text
}

/// Audio chunk header after the `b"LA1"` magic (phone -> desktop):
/// u16 LE sample rate, u16 LE channels, u32 LE sample count, then PCM i16 LE.
pub fn parse_audio_chunk(bin: &[u8]) -> Option<(u16, u16, u32, Vec<i16>)> {
    if bin.len() < 3 + 8 || &bin[..3] != AUDIO_MAGIC {
        return None;
    }
    let rate = u16::from_le_bytes([bin[3], bin[4]]);
    let chans = u16::from_le_bytes([bin[5], bin[6]]);
    let count = u32::from_le_bytes([bin[7], bin[8], bin[9], bin[10]]) as usize;
    let bytes = &bin[11..];
    if bytes.len() < count * 2 || rate == 0 || chans == 0 {
        return None;
    }
    let samples: Vec<i16> = bytes[..count * 2]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| i16::from_le_bytes([c[0], c[1]]))
        .collect();
    Some((rate, chans, count as u32, samples))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caps_roundtrip() {
        let c = Capabilities {
            screen_capture: true,
            clipboard_sync: true,
            notifications: true,
            battery_status: true,
            ..Default::default()
        };
        let txt = c.to_txt();
        assert_eq!(txt, "screen,clip,notif,batt");
        assert_eq!(Capabilities::from_txt(&txt), c);
    }

    #[test]
    fn command_json_roundtrip() {
        let cmd = Command::Copy {
            text: "hello".into(),
        };
        let json = serde_json::to_string(&cmd).unwrap();
        assert!(json.contains(r#""t":"copy""#));
        let back: Command = serde_json::from_str(&json).unwrap();
        assert!(matches!(back, Command::Copy { text } if text == "hello"));
    }

    #[test]
    fn event_json_roundtrip() {
        let ev = Event::Battery {
            pct: 87,
            charging: true,
        };
        let json = serde_json::to_string(&ev).unwrap();
        let back: Event = serde_json::from_str(&json).unwrap();
        assert!(matches!(
            back,
            Event::Battery {
                pct: 87,
                charging: true
            }
        ));
    }

    #[test]
    fn chunk_roundtrip() {
        let data = vec![1u8, 2, 3, 250];
        let frame = encode_chunk("file-9", &data);
        match decode_frame(&frame) {
            DecodedFrame::Chunk { id, data: d } => {
                assert_eq!(id, "file-9");
                assert_eq!(d, data);
            }
            _ => panic!("expected chunk"),
        }
        // text passes through
        assert!(matches!(
            decode_frame(b"{\"t\":\"log\"}"),
            DecodedFrame::Text
        ));
    }

    #[test]
    fn pair_request_json() {
        let req = PairRequest {
            protocol_version: PROTOCOL_VERSION,
            pin: "1234".into(),
            desktop_name: "PC".into(),
        };
        let json = serde_json::to_string(&req).unwrap();
        let back: PairRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(back.pin, "1234");
        assert_eq!(back.protocol_version, 2);
    }

    #[test]
    fn pair_response_back_compat_fingerprint() {
        let old = r#"{"ok":true,"error":null,"device_name":"Phone","capabilities":{},"link_port":7913,"transfer_port":53317}"#;
        let parsed: PairResponse = serde_json::from_str(old).unwrap();
        assert!(parsed.ok);
        assert!(parsed.fingerprint.is_empty());
    }

    #[test]
    fn signal_and_input_roundtrip() {
        let sig = Command::Signal {
            payload: serde_json::json!({ "type": "offer", "sdp": "v=0" }),
        };
        let json = serde_json::to_string(&sig).unwrap();
        assert!(json.contains(r#""t":"signal""#));
        let back: Command = serde_json::from_str(&json).unwrap();
        assert!(matches!(back, Command::Signal { .. }));

        let tap = Command::Tap { x: 0.5, y: 0.25 };
        let json = serde_json::to_string(&tap).unwrap();
        let back: Command = serde_json::from_str(&json).unwrap();
        assert!(matches!(back, Command::Tap { x, y } if x == 0.5 && y == 0.25));

        let sw = Command::Swipe {
            x1: 0.1,
            y1: 0.2,
            x2: 0.3,
            y2: 0.4,
        };
        let json = serde_json::to_string(&sw).unwrap();
        let back: Command = serde_json::from_str(&json).unwrap();
        assert!(matches!(back, Command::Swipe { .. }));

        let k = Command::Key {
            key: "Enter".into(),
        };
        let json = serde_json::to_string(&k).unwrap();
        assert!(serde_json::from_str::<Command>(&json).is_ok());

        let t = Command::Text {
            text: "salam".into(),
        };
        let json = serde_json::to_string(&t).unwrap();
        assert!(serde_json::from_str::<Command>(&json).is_ok());
    }

    /// Regression: audio used to be framed `LF1`, the file-chunk magic that
    /// `decode_frame` claims first. The sample rate's low byte then acted as
    /// an id length, so every audio frame decoded as a file chunk with a
    /// garbage id — the audio branch was unreachable. Distinct magic fixes it.
    #[test]
    fn audio_frame_is_not_mistaken_for_a_file_chunk() {
        let samples: Vec<i16> = (0..960).map(|i| (i % 300) as i16).collect();
        let frame = encode_audio(48000, 1, &samples);

        assert_eq!(&frame[..3], AUDIO_MAGIC);
        assert!(&frame[..3] != CHUNK_MAGIC);
        // Must not decode as a file chunk — see the regression above.
        assert!(matches!(decode_frame(&frame), DecodedFrame::Text));

        let (rate, chans, count, pcm) = parse_audio_chunk(&frame).expect("parses as audio");
        assert_eq!((rate, chans, count), (48000, 1, 960));
        assert_eq!(pcm, samples);
    }

    /// A file chunk must still parse as a file chunk, and audio must not.
    #[test]
    fn file_and_audio_frames_stay_separate() {
        let chunk = encode_chunk("f-1", b"payload");
        assert!(matches!(decode_frame(&chunk), DecodedFrame::Chunk { .. }));
        assert!(
            parse_audio_chunk(&chunk).is_none(),
            "file chunk is not audio"
        );

        let audio = encode_audio(48000, 2, &[1, 2, 3, 4]);
        assert!(parse_audio_chunk(&audio).is_some());
        assert_ne!(&audio[..3], CHUNK_MAGIC);
    }

    #[test]
    fn set_quality_roundtrip() {
        let q = Command::SetQuality {
            max_width: 720,
            quality: 78,
        };
        let json = serde_json::to_string(&q).unwrap();
        assert!(json.contains(r#""t":"set_quality""#));
        let back: Command = serde_json::from_str(&json).unwrap();
        assert!(matches!(
            back,
            Command::SetQuality {
                max_width: 720,
                quality: 78
            }
        ));

        // Each field is independently defaulted, so the desktop can send only
        // the knob that changed. `tag`+`content` still needs the `d` key
        // present (serde requires it even when every field defaults) — an
        // older phone that never saw this variant simply ignores the tag.
        let only_dim = Command::SetQuality {
            max_width: 360,
            quality: 0,
        };
        let back: Command =
            serde_json::from_str(&serde_json::to_string(&only_dim).unwrap()).unwrap();
        assert!(matches!(
            back,
            Command::SetQuality {
                max_width: 360,
                quality: 0
            }
        ));

        // An unknown tag must fail cleanly, not panic.
        assert!(serde_json::from_str::<Command>(r#"{"t":"nope"}"#).is_err());
    }

    #[test]
    fn companion_capabilities_are_additive() {
        let caps = Capabilities::from_txt("msg,calls,media,photos,contacts,ring");
        assert!(caps.messages && caps.calls && caps.media);
        assert!(caps.photos && caps.contacts && caps.ring);
        // Old phones send none of the new keys; unknown keys are ignored.
        let old = Capabilities::from_txt("screen,audio,legacy_key");
        assert!(old.screen_capture && old.audio_capture);
        assert!(!old.messages);
        assert_eq!(caps.to_txt(), "msg,calls,media,photos,contacts,ring");
    }

    #[test]
    fn companion_commands_roundtrip() {
        let cases = [
            Command::SmsThreads,
            Command::SmsMessages {
                thread_id: 42,
                limit: 20,
            },
            Command::SmsSend {
                address: "+15551234".into(),
                body: "salam".into(),
            },
            Command::CallLog { limit: 10 },
            Command::CallAction {
                action: CallAction::Answer,
                number: None,
            },
            Command::MediaGet,
            Command::MediaControl {
                action: MediaAction::Next,
            },
            Command::PhotoList {
                offset: 60,
                limit: 30,
            },
            Command::PhotoFetch {
                id: "123".into(),
                full: true,
            },
            Command::Ring { on: true },
            Command::DeviceInfo,
        ];
        for cmd in cases {
            let json = serde_json::to_string(&cmd).unwrap();
            let back: Command = serde_json::from_str(&json).unwrap();
            assert_eq!(
                serde_json::to_string(&back).unwrap(),
                json,
                "roundtrip drift for {json}"
            );
        }
        // Defaults keep minimal payloads valid (desktop sending only the knob).
        let back: Command =
            serde_json::from_str(r#"{"t":"sms_messages","d":{"thread_id":7}}"#).unwrap();
        assert!(matches!(
            back,
            Command::SmsMessages {
                thread_id: 7,
                limit: 50
            }
        ));
        let back: Command = serde_json::from_str(r#"{"t":"photo_fetch","d":{"id":"9"}}"#).unwrap();
        assert!(matches!(back, Command::PhotoFetch { full: false, .. }));
    }

    #[test]
    fn companion_events_roundtrip() {
        let thread = SmsThread {
            id: 3,
            address: "+1555".into(),
            name: "Sara".into(),
            snippet: "hi".into(),
            ts: 1_700_000_000_000,
            unread: 2,
        };
        let msg = SmsMessage {
            id: 9,
            address: "+1555".into(),
            name: "Sara".into(),
            body: "hi".into(),
            ts: 1_700_000_000_000,
            outgoing: false,
        };
        let events = [
            Event::SmsThreads {
                items: vec![thread.clone()],
            },
            Event::SmsMessages {
                thread_id: 3,
                items: vec![msg.clone()],
            },
            Event::SmsIncoming {
                thread,
                message: msg,
            },
            Event::SmsSent {
                address: "+1555".into(),
                ok: false,
                error: Some("no sim".into()),
            },
            Event::CallLog {
                items: vec![CallEntry {
                    id: 1,
                    number: "+1555".into(),
                    name: "Sara".into(),
                    ts: 1_700_000_000_000,
                    kind: "missed".into(),
                    duration: 0,
                }],
            },
            Event::CallState {
                state: "ringing".into(),
                number: "+1555".into(),
                name: "Sara".into(),
            },
            Event::MediaState {
                playing: true,
                title: "Song".into(),
                artist: "Band".into(),
                album: "LP".into(),
                app: "Spotify".into(),
                position: 12_000,
                duration: 200_000,
            },
            Event::Photos {
                items: vec![PhotoItem {
                    id: "1".into(),
                    name: "IMG_1.jpg".into(),
                    mime: "image/jpeg".into(),
                    size: 42,
                    width: 4000,
                    height: 3000,
                    ts: 1_700_000_000_000,
                }],
                total: 1,
            },
            Event::PhotoData {
                id: "1".into(),
                full: false,
                mime: "image/jpeg".into(),
                data_b64: "AAAA".into(),
                error: None,
            },
            Event::RingState { on: true },
            Event::DeviceInfo {
                model: "Pixel".into(),
                wifi: "home".into(),
                bt: "Lynko".into(),
                ip: "10.0.0.2".into(),
            },
        ];
        for ev in events {
            let json = serde_json::to_string(&ev).unwrap();
            let back: Event = serde_json::from_str(&json).unwrap();
            assert_eq!(serde_json::to_string(&back).unwrap(), json);
        }
    }
}
