# Lynko architecture

## Goal

Reproduce the Samsung Flow experience for any Android phone: install the companion app,
grant a few one-time permissions, and the desktop discovers and pairs with the phone
over the LAN. Wi-Fi is the default transport. USB debugging is never required, but when
a cable is already attached and adb is available the desktop may use a local port
forward as a fallback if the direct Wi-Fi route is unreachable. No root, no cloud service.

## Non-goals (v1)

- iOS (no MediaProjection/Accessibility equivalent exists for third parties)
- Cellular/remote access (LAN only)
- Google Play distribution initially (AccessibilityService policy + account constraints)

## Components

### Phone — `android/` (Kotlin, native)

Single app with a foreground `LinkService` hosting the link and capabilities:

- **Capture:** `MediaProjection` consent → `ImageReader` → JPEG frames (`LV1` binary
  frames over the link). Quality is adjusted under backpressure. Consent is required
  once per projection.
- **Input:** `AccessibilityService` gestures for taps/swipes/drags and text input;
  `LynkoIME` (an `InputMethodService`, labelled "Lynko Keyboard") for desktop keyboard
  input without root.
- **Notifications:** `NotificationListenerService` events and quick replies.
- **Clipboard:** `ClipboardManager` via `ClipboardBridge` / `ClipSync`. Android 10+ only
  grants clipboard access to the focused app or the active IME. Phone → PC therefore
  works while Lynko is open in front, or from any app while Lynko Keyboard is the active
  keyboard; a 2 s poll covers dropped listener callbacks. Desktop → phone writes are
  explicit and echo-suppressed. Clips flagged `EXTRA_IS_SENSITIVE` (API 33+) are skipped;
  text is capped at 64 KiB on both ends. See [clipboard-sync.md](clipboard-sync.md).
- **Files:** LocalSend-compatible HTTP flow on port 53317 (manifest → consent → upload →
  SHA-256 verification), plus `LF1` control-link chunks for phone → PC.
- **Audio:** PCM frames (`LA1`) captured on Android 10+.
- **Discovery:** `NsdManager` advertises `_lynko._tcp` with TXT records including the
  install id (`did=<id>`). `:7912` serves the PIN-gated `POST /pair` endpoint and an
  unauthenticated identity probe `GET /info` (`ok`, `device_id`, model name).
- **Link:** WebSocket server on `:7913/link`, JSON commands/events `{t, d}` matching
  `lynko-core`, plus binary frames (`LV1` JPEG, `LA1` audio, `LF1` files).
- **Battery/status:** `BatteryManager` and state pushes on the link.

Permissions the user grants once (plus per-session screen consent): Accessibility,
Notification access, optional SMS/call log/media for companion tabs. Min SDK 26; audio
capture requires 29+.

### Desktop — `desktop/` (Tauri 2, React/TS, Rust)

- WebView UI renders the mirror frames at `http://127.0.0.1:7919/frame.jpg` and all
  app views (Devices, Screen, Clipboard, Files, Notifications, Phone, Settings).
- Rust side: mDNS discovery (`mdns-sd`), pairing state, transport selection, link,
  LocalSend file transfer, updater and hotkeys.
- `merged()` correlates the same handset across transports using `phone_id` (from mDNS
  `did` or `GET /info` after an adb forward). A live USB row hides behind its Wi-Fi
  sibling instead of appearing twice.
- `link_candidates()` dials direct Wi-Fi first (6 s cap), then the adb-forwarded USB
  route at `127.0.0.1` (4 s cap). The chosen route, fallback flag and address are
  reported in `link_state` and shown in the UI.

### Shared — `core/` (Rust crate)

Protocol constants, capability flags (`Capabilities`), message enums and framing
helpers. The desktop links it directly; the Android app mirrors the wire format in Kotlin.

## Connection flow

```
1. Phone app starts the foreground service and advertises _lynko._tcp via NSD (TXT includes did)
2. Desktop browses mDNS (and, when available, watches adb devices for the USB fallback)
3. Desktop → phone HTTP POST /pair with the 4-digit PIN shown on the phone
4. Pairing succeeds → both sides store the pairing; desktop remembers the phone_id
5. Desktop dials ws://<phone>:7913/link, direct Wi-Fi first, then adb-forwarded 127.0.0.1
6. One WebSocket carries JSON control {t,d} and binary video/audio/file frames
7. Control events cover input, clipboard, notifications, files, battery and share
8. After pairing, the first-copy test proves clipboard sync in both directions
```

Pairing responses carry protocol/capability flags; mismatches warn without hard-failing
unless breaking.

## Clipboard sync

- PC → phone is explicit: `copy{text}` validates non-empty and ≤ 64 KiB, calls
  `ClipSync.markLocal` to suppress echo, then writes the phone clipboard.
- Phone → PC: `ClipSync` pushes `clipboard{text}` on change (or from the 2 s poll);
  desktop writes the PC clipboard and keeps an in-memory 30-item history. `paste`
  returns `clipboard_reply{text}` for the first-copy test and the Pull action.
- First-copy test after pairing: (1) token round-trip PC → phone → PC with exact content
  match, (2) a real phone copy arriving on the PC clipboard. Results show per-step
  latency, pass/fail, transport, and actionable errors.

## Versioning

Single source of truth: git tag. CI injects into `tauri.conf.json`, Gradle
`versionName`/`versionCode`. Pairing handshake exchanges protocol versions and
capability flags; mismatch warns but never hard-fails unless breaking.

## Threat model (LAN)

- **Transport is plaintext.** Discovery, HTTP pairing/info, WebSocket link, JPEG frames,
  audio, file transfer and clipboard text are unencrypted on the LAN. Anyone who can
  observe or tamper with the network path can read or modify data and commands. TLS on
  the link is on the roadmap; use Lynko only on trusted networks.
- mDNS discovery, `/info` and `/debug` (debug builds only) expose device names/ids to
  the LAN; `/pair` requires the 4-digit PIN. The PIN is persisted and not rotated, and
  there is no TLS or rate limit on `/pair` — it stops casual silent pairing, not a
  determined local attacker.
- No cloud relay, no account, no telemetry. Clipboard text is never logged or persisted
  to disk; the desktop clipboard history is in-memory only and clears when clipboard
  access is disabled.
- Clipboard sync shows a persistent warning about plaintext and untrusted networks. PC →
  phone sends are explicit only; phone → PC applies automatically while linked.
- Android 10+ limits background clipboard access; automatic sync from other apps needs
  Lynko Keyboard set as the active keyboard. This is documented in the UI.
- The optional adb fallback only forwards local ports when a cable is attached and USB
  debugging is enabled. Lynko never runs `adb tcpip` / adb-over-TCP.
