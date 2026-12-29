# Phone → PC control: app landscape

Research notes · December 2026 · for Lynko

Scope: apps that let a phone drive a computer's pointer and keyboard — swipe on the phone, cursor moves on the PC; type on the phone, text lands on the PC. Two adjacent families are included because users group them together: full remote-desktop clients (you see the PC screen on the phone too) and phone↔PC companion suites (files, notifications, mirroring).

Lynko today goes the other way — desktop controls the Android phone. This document maps the reverse direction.

**Primary use case requested:** phone shows the live PC screen while you touch/swipe the phone screen — cursor moves on the PC, typing goes to the PC. Apps that do exactly this (screen streamed to phone + touch-to-pointer + phone keyboard):
- Chrome Remote Desktop (free, all desktop OSes, anywhere)
- AnyDesk (free personal, low latency; Android 7+ for control)
- TeamViewer (free personal)
- RustDesk (free/open source, self-hostable)
- Parsec (free/low-latency; Android client experimental)
- Moonlight + Sunshine and Steam Link (game streaming with touch controls)
- Splashtop, Jump Desktop, Windows App / RDP (paid/business grade)
- SilkRemote (new 2026, local network, 120 fps — unverified)
- Tetramote (open source, browser/phone, screen + audio streamed, direct no-server pairing)
- Unified Remote Screen Viewer (Full purchase; screen view on phone) and Remote Mouse ScreenControl edition
- Lynko-style mirrors (Samsung Flow, Phone Link, AirDroid) go the opposite direction (PC shows phone).

---

## TL;DR

- The pure "phone as touchpad + keyboard" niche is old (Unified Remote 2010, Remote Mouse, Mobile Mouse 2009-era) and still active. Most charge once (≈ $5–10) or use free + ads/subscription.
- A 2023–2026 wave of small, local-first, no-account tools appeared: Tonttu, Batton, Glidemote, Glide, PC Deck, Tetramote. They compete on setup friction (QR / Bluetooth pairing, browser-only clients, no cloud), not on feature count.
- Remote-desktop suites (Chrome Remote Desktop, AnyDesk, TeamViewer, RustDesk, Parsec, Moonlight) solve the same job for free and add the screen; they win on "away from home", but are heavier and less pleasant as a couch trackpad.
- KDE Connect is the main free/open-source incumbent and already ships a "Virtual Input" touchpad plugin.
- Recurring expectations: one-finger move / tap click / two-finger scroll+right-click, drag without fighting the cursor, modifiers + arrows on the keyboard, media and presentation keys, clipboard, and a host piece that needs no account. Common complaints are lag, cursor-mapping quirks, ads in free tiers, and pairing friction.

---

## Category A — Phone as a touchpad / keyboard for the PC

These do not stream the screen (or only optionally). The PC runs a small receiver; the phone is the input surface.

### Unified Remote
- **Phone:** Android, iOS (+ smartwatch / voice extras). **PC:** Windows, macOS, Linux, Raspberry Pi.
- **Transport:** Wi-Fi or Bluetooth; automatic server discovery; password + encryption.
- **Price:** Free app, 18 basic remotes. Full version is a one-time purchase per platform (US$4.99).
- **Pointer/keyboard:** multi-touch trackpad, keyboard, extended keys (Ctrl/Alt/Cmd combos), media keys, third-party keyboards.
- **Extras:** 40+ remotes (media players, browsers, presentations, games), custom remotes, Screen Viewer, Wake-on-LAN/power, widgets, NFC/Siri/voice, themes.
- **Notes:** The feature benchmark of the category since 2010. Desktop server is a separate install; full unlock is per platform.

### Remote Mouse
- **Phone:** iPhone, iPad, Android. **PC:** Mac, Windows, Linux.
- **Transport:** Wi-Fi (local network) with a desktop helper; Bluetooth keyboard/mouse mode available on some platforms.
- **Price:** Free with basic features and ads; Pro unlocks via subscription or one-time lifetime purchase (App Store/Play; store price varies by region).
- **Pointer/keyboard:** touchpad, multi-touch gestures, full keyboard, cross-device clipboard.
- **Extras:** presentation remote, media controls, app switcher, browser/remote panels, watch app.
- **Notes:** Store claims 500k+ users. Very close feature parity with Unified Remote; good direct comparator for Lynko's UX bar.

### Monect PC Remote
- **Phone:** Android (+ iOS app). **PC:** Windows receiver.
- **Transport:** Wi-Fi / Bluetooth / USB (varies); can work over the internet for remote sessions.
- **Price:** Free, ad-supported, in-app purchases. 10M+ Android downloads.
- **Pointer/keyboard:** touchpad, virtual keyboard, presentation remote.
- **Extras:** gamepad layouts, gyro/sensor controls, PC screen and camera viewing, file transfer, media controls, remote desktop, racing wheel etc.
- **Notes:** Broadest "turn your phone into every peripheral" app. Heavier and ad-supported; not local-only.

### Mobile Mouse
- **Phone:** iPhone, iPad, Apple Watch. **PC:** macOS, Windows (Linux for the Bluetooth variant).
- **Transport:** separate apps for Wi-Fi/cloud, Bluetooth (no server software), and USB.
- **Price:** Each variant is a paid app.
- **Features:** cursor control, keyboard, media remote, presentation mode, app switching, clipboard.
- **Notes:** The polished iOS-native option; Apple-centric, not Android-first.

### KDE Connect
- **Phone:** Android, iOS. **PC:** Linux (KDE/GNOME/etc.), Windows, macOS, BSD.
- **Transport:** local network, TLS; device pairing via verification code.
- **Price:** Free and open source (GPLv2/3 components).
- **Pointer/keyboard:** "Virtual Input" plugin turns the phone into a touchpad + keyboard; presentation remote; phone can also be a remote control.
- **Extras:** notifications sync and reply, clipboard, file share, run commands, media control, find phone, battery status, and many plugins.
- **Notes:** The default free answer on Linux; on Windows/macOS it is functional but feels KDE-first. Bundles with KDE desktop.

### WiFi Mouse (and lookalikes)
- **Phone:** Android/iOS. **PC:** Windows/macOS.
- **Price:** Free (ads / Pro IAP) or one-time depending on listing.
- **Features:** touchpad, keyboard, media keys, presentation, voice typing, browser/file extras on some editions.
- **Notes:** Many similar store listings share names ("Remote Mouse", "WiFi Mouse", "PC Remote"). Treat store clones as noise; check developer and permission list.

### Remote WiFi Mouse (Brainasoft)
- Android → Windows over Wi-Fi. Free. Touchpad, keyboard, microphone input; ad-supported. Old but still referenced.

### PC Remote Controller (`pcremotecontroller.com`)
- Android → Windows. Free (Google Play, `com.aslanov.chloros.r`). Touchpad, keyboard, media/presentation keys. Small indie app, no cloud.

### DroidMote
- **Phone:** Android client. **PC/server:** Windows, Linux, Android (Android server requires root).
- **Transport:** Wi-Fi.
- **Price:** Paid client/server apps on Play.
- **Features:** emulates hardware input devices — mouse, keyboard, multi-touch trackpad, gamepad (16 buttons, 6 axes), touch-screen mode; can drive another Android or a PC.
- **Notes:** Power-user/root territory. Closest to "real HID" feel, least beginner-friendly.

### Tonttu Remote
- **Phone:** any modern mobile browser (no app install). **PC:** Windows host.
- **Price:** Free, no ads, no account; open download on GitHub.
- **Features:** wireless touchpad, click/drag/scroll, multitouch, phone keyboard typing with Esc/Tab/Ctrl/Alt/Win/arrow keys, app launcher, file transfer both directions, phone as microphone. QR pairing.
- **Notes:** Local network only; Windows only. Low-friction benchmark for onboarding.

### Batton
- **Phone:** iPhone, Android. **PC:** Windows, macOS (14+), Linux, Steam Deck.
- **Transport:** Bluetooth — no Wi-Fi, no account; small PC receiver.
- **Price:** Core trackpad/click/scroll free; Pro is one-time $4.99.
- **Features:** rotate phone → switches between trackpad, full two-thumb keyboard (with sticks for pointer), Xbox-style game controller, presenter/air pointer; drag lock, three-finger drag, momentum, hardware click/haptic feel, Mac/PC modifier legends, gamepad macros/turbo.
- **Notes:** Best example of orientation-driven modes; strong product-design comparator.

### Glidemote
- **Phone:** browser (nothing to install). **PC:** Mac, Windows.
- **Features:** trackpad, click, drag, scroll, type, point phone at screen to aim, voice ("talk to type"), play/pause/volume.
- **Notes:** Local network; pricing not captured on site snapshot — verify.

### Glide / GlidePad
- **Phone:** iPhone/iPad. **PC:** Mac companion.
- **Price:** Glide has free local trackpad/keyboard with daily allowances for screen view/mic; GlidePad is $9.99 with free Mac helper.
- **Features:** trackpad, keyboard, wireless microphone, media remote; motion pointer on some versions.
- **Notes:** Another browser-free iOS/Mac pairing; several same-name listings exist.

### PC Deck (NotchPixel)
- **Phone:** iPhone, Android (free app). **PC:** Windows host + free receiver; local network only.
- **Features:** trackpad with left/right click, keyboard, now-playing controls, app launcher, stream-deck-style buttons for games/slides/movies, Game Bar/screenshot/record/mic keys.
- **Notes:** Small, new, stream-deck flavor. Buttons are preset + pinned apps, not fully programmable.

### Tetramote
- **Phone:** iPhone, Android, or any browser. **PC:** macOS, Windows, Linux (and other computers). Open source (MIT, `tetramo-labs/tetramote`).
- **Transport:** direct QUIC via iroh — no account, no Tetramote server; pair by code/QR; works same Wi-Fi or over internet.
- **Features:** streamed screen + audio (H.264/Opus), trackpad or direct touch, drag with wait-for-haptic, two-finger scroll/right-click, modifier/arrow row, clipboard both ways, monitor picker, browser client, works on iPhone Duo half-fold as laptop.
- **Notes:** Closest recent project to "remote desktop quality + local-first no-server pairing". Free/MIT.

---

## Category B — Remote desktop suites (screen visible on phone)

The phone renders the PC desktop; touch maps to mouse and keyboard. Great for full access from anywhere, heavier than a pure trackpad, usually requires an account and/or relay for NAT traversal.

| App | License / Price | Phone → PC | How input works | Notes |
|---|---|---|---|---|
| **Chrome Remote Desktop** | Free (Google account) | Android, iOS → Windows, macOS, Linux, ChromeOS | Touch cursor, on-screen keyboard, direct touch | Easiest free "from anywhere" option; no LAN-only requirement |
| **AnyDesk** | Freemium (personal free) | Android 7+, iOS → Win/Mac/Linux | Trackpad/touch + keyboard; mobile control plugins | Low latency; commercial licensing for business |
| **TeamViewer** | Freemium (personal) | Android, iOS → Win/Mac/Linux | Touch gestures, keyboard, pointer | Mature management/file-transfer features; personal-use limits |
| **RustDesk** | Open source (AGPL client; OSS/Pro servers) | Android, iOS → Win/Mac/Linux | Touch mouse + keyboard | Self-hostable (own ID/relay server); free community server |
| **Parsec** | Freemium | Android (experimental, 9+, OpenGL ES3), iOS → Windows/macOS/Linux hosts | Virtual touchpad, pinch zoom, some mods add stylus/trackpad | Built for low-latency game/video streaming; Android cannot host |
| **Moonlight + Sunshine / Steam Link** | Free / open source | Android, iOS → PC game streaming | Gamepad-first, touch overlays | Game streaming, not desktop productivity |
| **Splashtop / Jump Desktop / Windows App (RDP)** | Paid / free tiers | Android, iOS → PC | Touch/trackpad, keyboard | Business/IT-grade options; RDP needs Windows Pro |

Adjacent newer names seen in 2026 round-ups: SilkRemote (local-network 120 fps streaming, host Mac/Win beta, native Android client) — verify before relying on it.

---

## Category C — Phone ↔ PC integration suites (not primarily pointer control)

Included because users compare them and because Lynko lives here.

- **Samsung Flow** — Galaxy phone ↔ Galaxy Book/Windows: mirror phone on PC, file transfer, unlock.
- **Microsoft Phone Link** — Windows + Android/iPhone: notifications, messages, calls, photos, screen mirror on some Samsung/Honor phones. Controls phone from PC, not PC from phone.
- **Intel Unison** — same job, Windows + iPhone/Android; discontinued/limited support status has been shaky — verify current status.
- **AirDroid** — Android ↔ PC: files, SMS, remote camera/screen, remote support; freemium, cloud account.
- **LocalSend** — cross-platform local file share only, open source.
- **Lynko** — controls/mirrors Android phone from Windows/Linux/macOS desktop over LAN: mirror, input, audio, clipboard, files, notifications. Apache-2.0. Opposite pointer direction to this document's focus.

---

## Side-by-side matrix (Category A + remote desktop)

| App | Host OS | Phone OS | Transport | Price | Live screen | Pointer + keyboard | Extras | Local-only option |
|---|---|---|---|---|---|---|---|---|
| Unified Remote | Win/Mac/Linux/Pi | Android/iOS | Wi-Fi/BT | Free + one-time ~$4.99/platform | Paid | Yes | 40+ remotes, WOL, custom | Yes |
| Remote Mouse | Win/Mac/Linux | iOS/Android | Wi-Fi | Free + Pro sub/lifetime | Screen control in Pro | Yes | Clipboard, presenter, media | Yes |
| Monect PC Remote | Windows | Android/iOS | Wi-Fi/BT/USB | Free + ads/IAP | Yes | Yes | Gamepad, gyro, camera, files | Partial (cloud option) |
| Mobile Mouse | Mac/Win/Linux (BT) | iOS (+watch) | Wi-Fi/BT/USB | Paid per variant | Limited | Yes | Presenter, media, clipboard | Yes (BT/USB) |
| KDE Connect | Linux/Win/Mac/BSD | Android/iOS | LAN TLS | Free (GPL) | No (separate tools) | Yes (Virtual Input) | Notifications, files, commands | Yes |
| DroidMote | Win/Linux/Android(root) | Android | Wi-Fi | Paid | No | Yes (HID-like) | Gamepad, touch screen | Yes |
| Tonttu Remote | Windows | Any browser | LAN | Free | No | Yes | Files, mic, app launcher | Yes |
| Batton | Win/Mac/Linux/Steam Deck | iOS/Android | Bluetooth | Free core, $4.99 Pro one-time | No | Yes | Gamepad, air pointer, presenter | Yes |
| Glidemote | Mac/Windows | Any browser | LAN | Verify | No | Yes | Voice typing, motion aim | Yes |
| PC Deck | Windows | iOS/Android | LAN | Free | No | Yes | Media/app controls, deck buttons | Yes |
| Tetramote | Win/Mac/Linux | iOS/Android/browser | Direct QUIC (iroh) | Free, MIT | Yes | Yes | Clipboard, monitors, audio | Yes |
| Chrome Remote Desktop | Win/Mac/Linux | Android/iOS | Through Google | Free | Yes | Yes | Full desktop | No (account/relay) |
| AnyDesk | Win/Mac/Linux | Android/iOS | Through AnyDesk | Freemium | Yes | Yes | Full desktop, files | No (relay) |
| RustDesk | Win/Mac/Linux | Android/iOS | Direct/relay/self-host | Free OSS / Pro server | Yes | Yes | Full desktop, files | Yes (self-host) |
| Parsec | Win/Mac/Linux | Android/iOS | Through Parsec | Freemium | Yes | Touchpad/pinch | Game/video streaming | No |
| Moonlight + Sunshine | Win/Mac/Linux | Android/iOS | LAN/internet | Free OSS | Yes | Gamepad/touch | Game streaming | Yes |

---

## What users expect (pattern notes)

1. **Onboarding:** QR code or short PIN on the PC is the modern default (Tonttu, Tetramote, PC Deck, Lynko PIN flow). Bluetooth-HID apps (Batton, Mobile Mouse BT) skip the host network setup entirely. mDNS discovery is common but not universal.
2. **Trackpad grammar:** one-finger drag moves; tap = click; two-finger scroll; two-finger tap = right-click; long-press/still-hold = drag lock; two-finger drag with momentum is a premium differentiator (Batton, Tetramote). Physical left/right buttons and drag lock are repeatedly requested.
3. **Keyboard:** third-party IME support, modifier rows (Ctrl/Alt/Win/Cmd/Esc/Tab/arrows), and hardware legends per OS matter more than a full QWERTY replica for short commands. Clipboard sync is a recurring wish.
4. **Extras that sell:** media keys, presentation remote (arrows, laser pointer, blackout), Wake-on-LAN, app launcher, file transfer, and using the phone as a microphone or webcam. Gamepad/gyro is a separate audience.
5. **Trust & price:** local-only, no-account tools lean free/open source or one-time $5–10 Pro. Cloud/relay remote-desktop tools use free personal tiers + subscription. Ads in free input apps are a common complaint.
6. **Architecture choices:** (a) companion host daemon injects OS input events — most flexible; (b) browser client + local helper — zero install (Tonttu, Glidemote); (c) Bluetooth HID — works without software on host but limited to platforms with the right profile; (d) remote-desktop stack — screen streaming + input; (e) Android accessibility service for the reverse direction (what Lynko already uses on the phone).
7. **Pain points in reviews/round-ups:** lag and jitter, cursor acceleration mismatch, connection drops when Wi-Fi sleeps, setup steps, per-platform paywalls, and remote-desktop clients being awkward as a touchpad (small controls, zoom).

---

## Position for Lynko (short)

- There is no shortage of phone→PC remote input. Differentiation would come from one of: zero-install friction (browser/QR like Tonttu), orientation-based modes and real click feel (Batton), local-only direct links with screen streaming (Tetramote), or tying it into Lynko's existing phone↔desktop relationship — same paired device, same PIN, PC controlling the phone and the phone acting as input for the PC.
- Screenshot-worthy gaps mentioned in this scan: drag-lock/haptics, modifier rows, clipboard, presentation mode, Wake-on-LAN, open-source self-host with no account.
- Keep the transport local (mDNS/PIN already in Lynko), and if a PC-side input injection is added, note the OS permission story (Accessibility on macOS, UIAccess/raw input on Windows, uinput/Wayland portals on Linux).

---

## Sources (checked Dec 2026)

- Unified Remote features — https://unifiedremote.com/features
- Remote Mouse — https://www.remotemouse.net/ ; terms https://www.remotemouse.net/terms
- Monect PC Remote — https://www.monect.com/pc-remote/ ; Play listing https://play.google.com/store/apps/details?id=com.monect.portable
- Mobile Mouse — https://mobilemouse.com/ ; compare https://mobilemouse.com/compare
- KDE Connect wiki — https://userbase.kde.org/KDEConnect/en
- DroidMote client — https://play.google.com/store/apps/details?id=org.videomap.droidmoteclient
- Tonttu — https://tontturemote.app/
- Batton — https://batton.app/
- Glidemote — https://glidemote.com/ (site blocks automated fetch; summary from search index)
- PC Deck — https://notchpixel.com/features/control-pc-from-phone
- Tetramote — https://tetramote.com/ ; repo https://github.com/tetramo-labs/tetramote
- Chrome Remote Desktop — https://remotedesktop.google.com/
- RustDesk Android docs — https://rustdesk.com/docs/en/client/android
- AnyDesk Android — https://support.anydesk.com/docs/anydesk-for-android
- Parsec Android install — https://support.parsec.app/hc/en-us/articles/32381582866452-Install-Parsec-App-on-Android
- Round-ups: handypeer.com control-PC-from-Android guide; tenorshare 2026 PC-from-phone list; rottenwifi 2026 list
