# Companion features plan — messages, calls, media, photos, contacts, ring

Status: implementation plan for a single PR (`feat(companion): phone data, media and ring controls`).
Scope note: direction reference only — **no code is copied from tetheron** (GPL-3.0;
Lynko is Apache-2.0). Every bridge below is written against the public Android
SDK APIs, with the same protocol shape Lynko already uses.

## 1. Product surface

One new desktop rail item, **Phone**, with four tabs:

| Tab | Content | Actions |
| --- | --- | --- |
| Messages | SMS threads, message list, unread count, live inbound | open thread, send SMS |
| Calls | recent call log (missed/in/out), live call state | dial a number, answer/end while ringing |
| Media | current media app, title/artist/album, play state, position | play/pause, next, previous, seek (best effort) |
| Photos | paged grid of the phone gallery (thumbnails) | open full size, save to PC |

Plus, outside the tabs:

- **Ring my phone** button on the Phone header (and Devices view shortcut),
  max-volume ring for 10 s, stops on press again.
- Contacts are resolved on the phone for SMS/call labels (no separate address
  book sync). Names ride inside the `sms_*` and `call_log` payloads; a denied
  READ_CONTACTS just leaves `name` empty and the desktop shows the number.
- Existing **Do not disturb** and **launch app** stay where they are; this PR
  does not rework the mirror.

Permissions are requested once, on the phone, at app start, grouped as a single
"Companion data" ask. Denying is non-fatal: the capability flag stays false and
the desktop shows a one-line explanation instead of an empty tab. The system
dialogs are the only consent UI — no hidden access.

## 2. Protocol (core/src/lib.rs)

Additive only, same framing, protocol stays `1.x` (minors are compatible).

### Capabilities (`cap=` TXT keys)

`msg`, `calls`, `media`, `photos`, `contacts`, `ring` → new bools
`messages`, `calls`, `media`, `photos`, `contacts`, `ring`.

### Commands (desktop → phone)

| Variant | Payload | Notes |
| --- | --- | --- |
| `sms_threads` | — | latest 200 threads, newest first |
| `sms_messages` | `thread_id`, `limit` (default 50) | newest-last page |
| `sms_send` | `address`, `body` | `SmsSent` event acknowledges |
| `call_log` | `limit` (default 50) | `READ_CALL_LOG` |
| `call_action` | `action` (`dial`/`answer`/`end`), `number?` | dial uses `ACTION_CALL` when permitted |
| `media_get` | — | also polled by the desktop while the tab is open |
| `media_control` | `action` (`toggle`/`play`/`pause`/`next`/`prev`) | session transport, falls back to key events |
| `photo_list` | `offset`, `limit` (default 60) | newest first |
| `photo_fetch` | `id`, `full` | thumb (320 px JPEG) or original bytes |
| `ring` | `on` | max volume, auto-stop after 10 s |
| `device_info` | — | wifi SSID, BT name, IP, model (read-only) |

### Events (phone → desktop)

| Variant | Payload |
| --- | --- |
| `sms_threads` | `items: SmsThread[]` |
| `sms_messages` | `thread_id`, `items: SmsMessage[]` |
| `sms_incoming` | `thread`, `message` |
| `sms_sent` | `address`, `ok`, `error?` |
| `call_log` | `items: CallEntry[]` |
| `call_state` | `state` (`idle`/`ringing`/`offhook`), `number`, `name` |
| `media_state` | `playing`, `title`, `artist`, `album`, `app`, `position`, `duration` |
| `photos` | `items: PhotoItem[]`, `total` |
| `photo_data` | `id`, `full`, `mime`, `data_b64`, `error?` |
| `ring_state` | `on` |
| `device_info` | `model`, `wifi`, `bt`, `ip` |

Types (`SmsThread { id, address, name, snippet, ts, unread }`,
`SmsMessage { id, address, body, ts, outgoing, name? }`,
`CallEntry { id, number, name, ts, kind, duration }`, kind = `in`/`out`/`missed`/…,
`PhotoItem { id, name, mime, size, width, height, ts }`).
All timestamps are epoch milliseconds (UTC), matching the rest of the link.

## 3. Android side

New, self-contained bridges in `android/app/src/main/java/com/lynko/app/`:

- `SmsBridge` — `content://sms` queries, thread grouping, contact-name
  resolution, `SmsManager` send with sent-PendingIntent, inbound
  `SMS_RECEIVED` receiver.
- `CallBridge` — `CallLog.Calls` read, `ACTION_CALL`/`ACTION_DIAL`,
  `TelecomManager` answer/end, `PhoneStateListener` for live state.
- `MediaBridge` — `MediaSessionManager.getActiveSessions` (already-required
  notification access), transport controls with `AudioManager` key-event
  fallback.
- `PhotoBridge` — `MediaStore.Images` paging, `loadThumbnail` for grid thumbs,
  original bytes on demand (size-capped), no write access.
- `RingController` — alarm stream, saved original volume, 10 s timeout.
- `ContactResolver` — phone-number → display name, cached, best effort.

Wiring: capability flags in `LinkService.advertise()`, command dispatch in
`handleCommand()`, permission ask in `MainActivity` next to the notification
ask, manifest entries. All bridge calls happen off the WS reader thread.

## 4. Desktop side

- `PhoneView` (new file, mirrors the existing view style) + rail item with
  unread badge.
- Rust commands forwarding each protocol command, plus `save_photo` (base64 →
  `Downloads/Lynko/<name>`) and `ring_phone`.
- Events handled in the existing `link_event` listener; photos cached as data
  URLs in component state only (no disk cache, no DB).
- Strings added to en/fa/zh with parity kept.

## 5. Security & privacy

- Data flows only on the paired, PIN-established WS link; no new ports, no
  cloud, no telemetry.
- Phone-side reads are gated by real Android runtime permissions; a missing
  grant disables that capability instead of leaking empty data.
- Full-size photo bytes are capped (8 MB) and sent only on explicit user click.
- Nothing is uploaded; the desktop saves only when "Save" is pressed.
- SMS send is limited to the explicit compose action; no bulk endpoints.

## 6. Verification

1. `cargo test` in `core/` — new round-trip tests for every command/event.
2. `pnpm build` (tsc + vite) in `desktop/` — locale parity test included.
3. `./gradlew assembleDebug` in `android/` — compiles against SDK 35.
4. Simulator: `cargo run` + desktop pointed at it — fake threads/calls/media/
   photos exercise the full UI path, including empty/denied states.
5. Manual checklist on a real phone (permission grant/deny per bridge, SMS
   in/out, call answer/end, ring stop, photo save path, RTL + zh layout).

## 7. Out of scope

- MMS, SIM selection for dual-SIM send (default SIM only).
- Contact *editing*, call recording, gallery deletion.
- Desktop-initiated SMS read receipts and persisted message history: the phone
  stays the source of truth and the desktop is a view.
