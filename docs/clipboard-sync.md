# Clipboard sync: direct-first transport and first-copy verification

Issue: [#17 — Adapt UClip direct-first Wi-Fi clipboard sync fallback](https://github.com/ErfanBagheri404/agent-inbox/issues/17)

This document records the comparison against UClip v0.4.0, what was adopted or rejected and why, the transport/threat model, and what was actually verified on which hardware.

## Summary

Lynko already had its own direct LAN link (plain WebSocket, `:7913/link`) and an optional USB-adb fallback. The clipboard code on top of it was incomplete and partly reversed: `copy` read the phone clipboard instead of writing it, `paste` cleared it, phone-to-PC copies were surfaced only as a toast, and there was no way to prove a new pairing actually worked.

From UClip we adopted one product idea — **verify the first copy after pairing** — and implemented it in TypeScript/Kotlin/Rust with a stronger test than UClip's: a one-time token is written to the PC clipboard, written to the phone clipboard, read back from the phone, compared, and then a real phone copy must arrive on the PC clipboard. No UClip code was copied (UClip is Go; this is a clean reimplementation of the concept).

We did **not** adopt UClip's Android transport. UClip has no companion app: its Android path exists entirely over adb, and its "Wi-Fi" mode works by switching the phone's `adbd` into TCP mode (`adb tcpip:5555`). Lynko keeps its own socket and treats adb only as an optional USB fallback.

## What UClip v0.4.0 does

Checked against the `v0.4.0` tag of [narasaka/universal-clipboard](https://github.com/narasaka/universal-clipboard) (MIT):

- **Android:** pushes `uclip-server.dex` to `/data/local/tmp/uclip-server.dex` and starts it with `app_process / dev.uclip.Server` over adb (`internal/android/bridge.go`). There is no phone app and no user-granted permission flow.
- **"Wi-Fi" transport:** `adb tcpip:5555` restarts `adbd` on the phone in TCP mode and remembers it until reboot (`internal/android/adb.go:enableWifi`). Without a prior USB connection, this is not available.
- **Transport:** a direct path over a Tailscale mesh or an encrypted relay; loopback HTTP `/push` + SSE `/stream` between the helper and the desktop, 25 s keepalive, 45 s read deadline (`internal/phone/client.go`).
- **Limits / hygiene:** `maxTextBytes = 256 KiB` (`internal/android/bridge.go`), echo suppression, Apple revert guard, reconnect backoff 3 s → 1 min.
- **First-copy test:** a GUI greeting/arrival state machine (`GREETING = "Hello from UClip"`, `gui/src/state.rs`). It does not compare a unique token round-trip and does not prove phone → PC content equality.

## Adopted vs rejected

| UClip element | Decision | Reason |
|---|---|---|
| First-copy test after pairing | **Adopt the idea, strengthen it** | A pairing that has never moved a clipboard is unproven. Our test checks exact content in both directions and reports per-step latency and transport. |
| Desktop writes a token to phone clipboard; browser/helper echo suppression | **Adopted in Lynko's protocol** | `ClipSync.markLocal()` suppresses the echo; PC → phone is also explicit-only so passwords are not broadcast automatically. |
| `adb tcpip:5555` for "Wi-Fi" | **Rejected** | Requires USB + Developer Options, restarts `adbd`, persists until reboot, exposes an unauthenticated ADB port on the LAN, and is unnecessary because Lynko has its own authenticated-by-PIN socket. |
| `app_process` + pushed DEX, no app | **Rejected** | Root-like adb tricks are not a cross-platform product path. Lynko's companion app is the supported path. |
| 256 KiB text limit | **Rejected; kept 64 KiB** | A copied log/dump should never wedge the shared control link; both ends now enforce 64 KiB. |
| Tailscale / encrypted relay transport | **Out of scope** | Lynko is LAN-only and currently plaintext; the threat model below is explicit about that. |

## Explicit decision on adb-over-TCP

**Lynko does not enable adb-over-TCP, and this change does not add it.** `tcpip:5555` is never sent by Lynko. If it were ever added it would have to be opt-in with an explicit warning, because it turns adb into an unauthenticated network service on the phone until reboot. The supported transport is Lynko's own LAN WebSocket; adb is used only to forward local ports when a cable is already attached and USB debugging is already on.

## What changed

### Direct-first transport with USB fallback

- Android advertises a stable per-install id in its mDNS TXT record (`did=<id>`) and answers `GET :7912/info` with `{ok, device_id, name}` (no PIN, no clipboard data).
- Desktop stores `phone_id` on devices. `merged()` folds a live USB row into its Wi-Fi sibling with the same `phone_id` instead of showing two copies of one handset.
- `link_candidates()` dials direct Wi-Fi first (6 s cap), then the adb-forwarded USB route at `127.0.0.1` (4 s cap). `link_state` now reports `transport`, `fallback`, and the address actually used.
- A link started on a row that later gets folded into its sibling still resolves by `phone_id` for status, reconnect, and UI (covered by unit tests).
- UI: a transport chip in the Clipboard view and a "USB fallback" badge on the device row when the LAN route failed.

### Clipboard protocol fixes

- `copy{text}` now **writes** the phone clipboard (validated non-empty and ≤ 64 KiB, echo-suppressed via `ClipSync.markLocal`, logs only character count).
- `paste` now returns `clipboard_reply{text}`; the old handlers were reversed, so desktop "send to phone" actually read the phone and `paste` wrote an empty string.
- Incoming `clipboard` / `clipboard_reply` events on the desktop write the PC clipboard via `set_pc_clipboard` and add an in-memory history row (capped at 30, cleared when clipboard access is turned off). Clipboard text is never logged or persisted to disk.
- Android `ClipboardBridge.read()` returns plain text only and refuses clips marked `EXTRA_IS_SENSITIVE` (API 33+).
- PC → phone stays explicit (textarea + button); phone → PC applies automatically while the link is up. That asymmetry keeps desktop secrets from being pushed without intent, while phone copies remain sync-on-copy.

### First-copy pairing test

`desktop/src/enhancements/ClipboardPanel.tsx` implements a two-step checklist and shows it in a post-pairing modal and as a card in the Clipboard view:

1. **PC → phone → PC:** generates a random `Lynko test NNNNNN`, writes it to the PC clipboard, sends `copy` to the phone, waits 200 ms, sends `paste`, and requires the returned `clipboard_reply` text to equal the token and a re-read of the PC clipboard to still contain it.
2. **First copy from phone:** waits up to 60 s for a `clipboard` event whose text differs from the test token, then waits up to 1.5 s for the PC clipboard to read back that exact text (written by the App-level listener).

Each step has `pending / running / ok / fail` state, explicit failure reasons (no reply, wrong text, PC clipboard mismatch, phone copy not applied, link dropped, missing clipboard permission), Retry / Skip / Done actions, and the route that carried the test.

### Android 10+ background clipboard restriction (found during verification)

On the Android 15/API 36 emulator, with the phone app in the background (Settings in front), the phone returned an empty clipboard and rejected background writes, so step 1 timed out. This is the documented Android 10+ rule: only the focused app or the active IME may read/write the clipboard; a foreground service is **not** enough. The old code comments and architecture doc incorrectly claimed a foreground-service exemption.

Verified workaround, now documented in the UI and in the code:

- When **Lynko Keyboard** (`LynkoIME`) is the active keyboard, background clipboard reads/writes succeed from other apps. This was enabled with `ime set com.lynko.app/.LynkoIME` on the emulator; the test then passed in both directions while Settings was in the foreground.
- Without the IME active, sync works while the Lynko app itself has focus, but a copy made in another app will not be seen. The first-copy modal, the Clipboard view, and failure states now say this explicitly. `LynkoIME` also received the label "Lynko Keyboard" so users can find it in Android's keyboard picker.

Screenshots from the emulator run (Windows desktop, USB-adb fallback route):

![First-copy modal waiting for a phone copy](clipboard/first-copy-pairing.png)

![First-copy test passed over the USB fallback](clipboard/first-copy-passed.png)

![Clipboard view with route chip, hint, send/pull, and history](clipboard/clipboard-view.png)

Failure state when the phone app is backgrounded without Lynko Keyboard active:

![First-copy test failed because Android blocked background clipboard access](clipboard/first-copy-failed-no-ime.png)

## Verification and measurements

Environment: Windows 11 desktop binary built from this branch, Android emulator `emulator-5554` (`sdk_gphone64_x86_64`, API 36), link over the USB route (`127.0.0.1` via adb forward). Real phone `192.168.1.102` was unreachable, and the emulator's NAT network cannot be dialed from the host, so **direct Wi-Fi was not exercised at runtime**. Linux and macOS were not run.

| Run | Step 1 (PC → phone → PC) | Step 2 (phone copy → PC clipboard) | Result |
|---|---|---|---|
| Fresh pairing modal, Lynko Keyboard active | 233 ms | 6 ms | passed, "USB via adb forward" |
| Clipboard view, round 1 | 232 ms | 4 ms | passed |
| Clipboard view, round 2 | 233 ms | 5 ms | passed |
| Clipboard view, round 3 | 225 ms | 7 ms | passed |
| Final build check, Clipboard view | 242 ms | 7 ms | passed |

- Step 1 measures desktop token write → phone `copy` + 200 ms settle + `paste` → matching `clipboard_reply`.
- Step 2 measures the desktop receiving the phone's `clipboard` event → PC clipboard reading back the same text. It excludes human typing/copy time and the phone's up-to-2 s fallback poll if the clipboard listener is dropped.
- **Reliability:** 4/4 passes with Lynko Keyboard active. Without it, while the phone app was backgrounded, step 1 failed at the 6 s timeout twice (first test and a retry after switching to Settings). No flakes were seen otherwise.
- **Automated:** `cargo test` 39/39 passed, including 10 transport tests (USB-only, cached Wi-Fi + USB, legacy pairs without `phone_id`, hidden-transport resolution, linked flag on sibling rows); desktop `npm run build` (tsc + vite) passed; `node --test` locale/parity suite 36/36 passed; Android `:app:assembleBaseDebug` built and the x86_64 APK was installed on the emulator.

Unit tests cover the direct-first ordering and `phone_id` correlation; they do not replace a two-device LAN run. Real-phone Wi-Fi latency, MIUI background behavior, and Linux/macOS link paths remain unverified.

## Threat model

**Assets:** clipboard contents (may include passwords, 2FA codes, private text), screen frames, input events, notifications, files, and the pairing PIN.

**Trust boundary:** the local network is not trusted; the phone and desktop are trusted endpoints.

- **Transport is plaintext.** mDNS, HTTP pairing/info, the WebSocket link, JPEG frames, audio PCM, file transfers, and clipboard text all cross the LAN unencrypted. Anyone who can observe or tamper with the network path can read or modify clipboard contents and commands. TLS on the link is still on the roadmap. Use Lynko only on networks you control; the Clipboard view and pairing modal carry a visible warning.
- **No automatic plaintext sync on untrusted networks is enforced** — there is no network-trust detector, so the mitigation is explicit copy direction (PC → phone is manual only), the persistent warning, and the recommendation to disable clipboard access in Settings on public/shared Wi-Fi.
- **Pairing:** a 4-digit PIN shown on the phone gates `/pair`; the PIN is persisted across sessions and is not rotated. A LAN attacker can attempt guesses against `:7912/pair` without TLS or rate limiting; the PIN stops casual silent pairing, not a determined local attacker. `/info` is unauthenticated and exposes only the install id and model name. `/debug` is debug-build only.
- **adb fallback:** only works when a cable is attached and USB debugging is already enabled; it forwards ports to loopback on the desktop. It does not enable adb-over-TCP. The desktop exposes the fallback route in the UI so the user knows the link is over USB.
- **Android background clipboard:** Android 10+ blocks background reads/writes unless Lynko is the focused app or Lynko Keyboard is the active IME. This limits exposure in the background but also means "set and forget" clipboard sync requires making Lynko the active keyboard, which is a trust decision the user makes in Android settings.
- **Clipboard hygiene:** sensitive clips flagged by Android 13+ are skipped; text over 64 KiB or empty text is rejected on both ends; phone copies are kept only in an in-memory 30-item desktop history and are never written to logs or disk; test tokens are random per run and replace the PC clipboard only during the explicit test.

## Attribution

UClip (v0.4.0, MIT) inspired the first-copy verification idea and its Go implementation was read for comparison; no UClip source or binary is included or copied. Lynko's clipboard test, transport selection, and protocol handling are original Kotlin/Rust/TypeScript code.
