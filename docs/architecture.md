# Lynko architecture

## Goal

Reproduce the Samsung Flow experience for any Android phone: install companion app,
grant a few one-time permissions, and the desktop discovers and pairs with the phone
over the LAN. No USB debugging, no ADB, no root, no cloud service.

## Non-goals (v1)

- iOS (no MediaProjection/Accessibility equivalent exists for third parties)
- Cellular/remote access (LAN only)
- Google Play distribution initially (AccessibilityService policy + account constraints)

## Components

### Phone — `android/` (Kotlin, native)

Single app, one foreground service hosting all capabilities:

- **Capture:** `MediaProjection` consent → `MediaCodec` H.264 encode → WebRTC video track.
  Consent dialog appears once per session (Android behavior, unavoidable without ADB).
- **Input:** `AccessibilityService.dispatchGesture` for taps/swipes/drags, `ACTION_SET_TEXT`
  for text fields. Multi-stroke pinch supported (API 26+). Raw key injection (games) is weaker
  than ADB — accepted v1 limitation.
- **Notifications:** `NotificationListenerService` → DataChannel JSON events.
- **Clipboard:** `ClipboardManager` reads in foreground service (Android 10+ blocks
  background reads; foreground exemption is the whole point of the service).
- **Files:** `MediaStore` writes; DataChannel binary chunks for transfer.
- **Discovery:** `NsdManager` mDNS advertise (`_lynko._tcp`, TXT `fp` = certificate SPKI
  fingerprint), plus a UDP broadcast beacon/responder on port 7915 as a multicast fallback.
- **Transport:** WSS link on `:7913` over TLS 1.3, requiring the pinned desktop client
  certificate; TLS pairing endpoint on `:7912`.
- **Battery/status:** `BatteryManager` + heartbeat on the DataChannel.

Permissions the user grants once (plus per-session screen consent): Accessibility,
Notification access. Min SDK 26; audio capture requires 29+.

### Desktop — `desktop/` (Tauri 2, React/TS, Rust)

- WebView2 renders the WebRTC `<video>` element (Chromium → full WebRTC support)
- Mouse/keyboard capture, drag & drop targets in the frontend
- Rust side: mDNS discovery (`mdns-sd` crate) + UDP broadcast fallback (`:7915`),
  pinned TLS 1.3 pairing/link, three-lane QoS writer, pairing state, file IO, updater
  (`tauri-plugin-updater`)

### Shared — `core/` (Rust crate)

Protocol version, capability flags, command/event types, framing (`LV1`/`LA1`/`LF1`),
three-lane QoS policy, discovery beacons and the pairing security code. Shared by the
desktop app, the simulator and (mirrored in Kotlin) the phone app.

## Connection flow

```
1. Phone app starts its foreground service, advertises `_lynko._tcp` via NSD and sends
   UDP beacons on `:7915`; desktop browses mDNS and listens for the same beacons
2. Desktop connects to the phone's pair port (`:7912`) over TLS 1.3 with its persistent
   self-signed client certificate, fetches the phone certificate and shows the 6-digit
   security code derived from its SPKI fingerprint
3. User compares the code with the phone, enters the 4-digit PIN; desktop POSTs `/pair`
   over the same pinned TLS connection
4. Phone pins the desktop certificate fingerprint and stores the pairing; desktop pins
   the phone SPKI fingerprint
5. Desktop opens the WSS link (`:7913`), mutually authenticated over TLS 1.3 — the phone
   requires the pinned desktop client certificate, the desktop requires the pinned phone SPKI
6. One WSS carries JSON control and binary media/bulk frames through the three QoS lanes
   (control > media drop-oldest > bounded bulk)
```

## Versioning

Single source of truth: git tag. CI injects into `tauri.conf.json`, Gradle
`versionName`/`versionCode`. Pairing handshake exchanges protocol versions and
capability flags; mismatch warns but never hard-fails unless breaking.

## Threat model (LAN)

- mDNS/UDP discovery is visible to everyone on the LAN — beacons expose only name,
  capabilities and the public SPKI fingerprint; the PIN is never advertised
- Pairing and the link run over TLS 1.3; after pairing both sides pin the other's
  certificate key, and a wrong/unpinned client certificate is rejected
- Legacy paired devices with no stored fingerprint must re-pair; there is no plaintext
  fallback
- No extra privileged access: clipboard and input keep using the foreground service,
  AccessibilityService and the Lynko input method (no `READ_LOGS`, no hidden privileged grants)
- No cloud relay, no account, no telemetry
