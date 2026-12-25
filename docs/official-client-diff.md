# Official desktop client vs Serein — API, transport, calls and push suppression

Original task prompt (2026-12-23, verbatim):

> reverse engineer the local discord app to document the differences between the official client and this repo. Focus on api, transport and call protocol. Also put additional focus on features such as rejoining a call we were already in via a different client and investigate why our mobile push notifications stop entirely after our serein is open where the regular client has a feature to pause only while discord is active

Static reverse-engineering notes, 2026-12-23.

Sources read:

- Installed stable desktop `1.0.9275` (`%LOCALAPPDATA%\Discord\app-1.0.9275`), including
  `resources/app`, `modules\discord_desktop_core\core.asar`, `modules\discord_voice`,
  `discord_erlpack`, `discord_zstd`.
- Public web bundle served by `/app` (`https://discord.com/app`):
  `web.c1abb343fd4e9e5d.js` (`BUILD_NUMBER` 700817) and `fast-connect.5ec2da14d8732527.js`.
  Line numbers below are for the prettier-formatted copies left at
  `%TEMP%\dweb.js` (13.6 MB) and `%TEMP%\dfast.js` (34 KB); re-extract from `/app` if they are
  gone.
- Live capture for gateway ETF/zstd checks: `%USERPROFILE%\Downloads\cdn.discordapp.com_2026_12_24_01_24_50.har`
  (`_webSocketMessages`, flow 1 = zstd-stream of ETF frames; flow 0 = raw/uncompressed frames).
  Root `official.json` + `serein.jsonl` are the latest redacted `scripts/parity` traces (untracked
  user files).
- Repo/remotes: fork pushed at `origin` = `https://github.com/BRUHItsABunny/Serein` on branch
  `feat/official-parity`; app-code sync source is `upstream` =
  `https://github.com/ViceVerse-cz/Serein` @ `cf390ce9` (fetch only — see
  `docs/upstream-sync-state.md`).
- Serein: `crates/discord-gateway/src/lib.rs`, `crates/discord-gateway/src/voice.rs`,
  `crates/discord-api/src/lib.rs`, `crates/discord-voice/src/transport.rs`,
  `crates/client-core/src/fingerprint.rs`, `crates/client-core/src/voice.rs`,
  `crates/discord-protocol/src/lib.rs`.

"Official" below means current bundle + installed fast-connect. Protocol claims the service
honours still need a live capture; the static bundle is exact about what the client sends.

## TL;DR — what to change for parity

| # | Area | Official | Serein now | Effect |
|---|------|----------|------------|--------|
| 1 | Identify `qos_token` | protobuf `QosToken{client_provided.is_active, derived from READY}` | hardcoded base64 `CgIIAQ==` = `client_provided.is_active=true` | **Primary cause of permanent mobile-push suppression** |
| 2 | READY `qos_token` | stored per user, replayed as `derived` on next Identify; null clears | READY decoder drops it | server-issued half of QoS token never returned |
| 3 | op40 QoS heartbeat | `ver: 32`, current/upcoming payload state | `ver: 31`, accumulated-bit mask | may be ignored/mismatched; active transition semantics differ on edges |
| 4 | Capabilities | `1767421` (adds bit 15) in both fast-connect and main | `1734653` (bit 15 absent) | main identify differs from current official |
| 5 | Gateway codec | desktop: `encoding=etf`, `compress=zstd-stream`; JSON/zlib only as web fallback | JSON + `compress=zlib-stream` | wire-visible, accepted; ETF+zstd required for exact parity |
| 6 | `CALL_CREATE/UPDATE` | `ongoing_rings: {recipient_id: caller_id}` map | expects `ringing: [ids]` | **ringing never parsed from real dispatches** |
| 7 | `CALL_DELETE {unavailable:true}` | keeps entry, marks unavailable | deletes known call | banner/incoming state differs |
| 8 | op4 voice state | always `flags`, optional `preferred_region(s)` + stage `tracks`; queued state commit on READY | 5 fields only | clips/recording/controller flags and region preferences omitted |
| 9 | DM call discovery | op13 on connection open + channel select + `CALL_CONNECT_MULTIPLE`; `GET /channels/{id}/call` for `ringable` | op13 on DM open only; no GET | initial selected DM call state and ringability missing |
| 10 | Ring body/timing | `{recipients: [...|null|omitted], analytics_location}`; queue ring until `CALL_CREATE` if not in voice | `{recipients: [...|null]}`, after transport+gateway confirm | `analytics_location` missing; ring deferred differently |
| 11 | Voice WS | `?v=9` (or `v=10` + op33 SFU update); op16 after READY; identify/resume carry `channel_id`; select_protocol carries `rtc_connection_id` + `experiments` | `?v=8`, no op16/op33, no `channel_id`, no rtc id/experiments | cannot take v9/v10 features (op16 proto ack, SFU migration) |
| 12 | RTC heartbeat | server interval × modifier, `t = Date.now()` | interval clamped to 5 s, `t = counter` | ~2.75× more heartbeats, non-timestamp `t` |
| 13 | Own-session takeover | immediate RTC destroy on other session in same guild; 30 s join timeout; no hangup sent | destroy only after local `session_confirmed`; custom leave-then-join recovery | mostly same UX, slower takeover detection while unconfirmed |
| 14 | Remote controls | op29 `REMOTE_COMMAND`, `DEVICE_INFO_*`, `WATCHED_STREAM_*`, `DISCONNECT`; console `/consoles/connect-request` handoff | absent | no cross-device mute/deaf/disconnect or handoff |
| 15 | Stale voice on reconnect | sends op4 null/current state after READY | none unless active call | server may keep last state until first local op4 |
| 16 | Version pin | 1.0.9275 installed | `desktop_version` Windows `1.0.9269` | super-properties/UA one release behind |
| 17 | Share quality presets | 480p=**640x480**, 720/1080/1440, Source; 5/15/30/60 fps; default video 720p30 | 854x480, 720/1080/1440/2160, Source; 15/30/60/90/120; default Source 30 | different aspect for 480, extra 2160/90/120, no presets/auto |
| 18 | Share bitrate | min 500k, **initial target 600k**, max 3.5M (≤720p30) or 9M; scales down with viewer `pixelCounts`; no manual UI cap | starts at max from 2/4/8/16M table, 500k–16M custom, floor 250k | Serein starts 3–4× higher, never reacts to viewer wants |
| 19 | Share encode | native H264 HW (AV1/H265 if signalled), payload 101+2i, viewer-want bitrate + maintain-framerate degradation | H264 only (MF/VT hardware Main, OpenH264 fallback); no sink-want scaling; bitrate-only loss controller | no AV1/H265 send, no resolution degrade |
| 20 | Share metadata/audio | `maxResolution` SOURCE(0x0) or FIXED; stream audio 64k | always FIXED actual pixels; stream audio 128k | metadata and audio rate differ |

---

## 1. Mobile push notifications stop while Serein is open

### What the official client sends

The desktop defines "active for push" from two local inputs:

1. Window focus / foreground app state (`WindowStore.isAppFocused`, bundle 566637; `APP_STATE_UPDATE`
   and `WINDOW_FOCUS` feed `SessionHeartbeatScheduler`, 195478–195480).
2. Live media RTC state: `RTCConnectionStore.getState() === RTC_CONNECTED`.

`SessionHeartbeatScheduler` (195300–195520) builds:

```js
function K() {                    // bundle 195406
  const reasons = [];
  if (token != null && isAppPath) {          // !__OVERLAY__ && matches app route
    if (focused) reasons.push("foregrounded");
    if (rtcState === RTC_CONNECTED) reasons.push("rtc_connected");
  }
  return { active: reasons.length > 0, ver: 32, reasons };
}
```

Everything else follows from two wire fields.

#### 1a. Identify `qos_token` (the one that matters most)

`_doIdentify` (334460–334512):

```js
// per-user store from READY (DerivedQosDataStore, 334790)
const stored = derivedQosStore.getForUser(userId);        // string from READY, base64
const derived = stored ? QosToken.DerivedQosData.fromBinary(b64decode(stored)) : undefined;
const clientProvided = ClientProvidedQosData.create({ isActive: getIsUserActive() });
const qosToken = base64(QosToken.toBinary({ clientProvided, derived }));
```

`getIsUserActive` (334541) is `upcomingState?.active ?? currentPayload?.active ?? false`.
So a cold unfocused launch sends `is_active: false`; focused launch or an RTC-connected call sends
`true`. The `derived` bytes are the initial `qos_token` Discord returned in READY, held per account
in persisted `DerivedQosDataStore` and cleared if READY omits it.

Protobuf (333829–333990):

```proto
message QosToken {
  ClientProvidedQosData client_provided = 1; // { bool is_active = 1; }
  DerivedQosData derived = 2;                // { bytes claims=1; bytes signature=2; uint32 key_id=3; }
}
```

`CgIIAQ==` decodes to `0a 02 08 01` → field 1, length 2, inner `08 01` → **`is_active = true`**.
Inactive is `0a 00` → `CgA=` (proto3 omits false). The official fast-connect identify contains no
`qos_token` at all; the main socket sends one only when it does its own identify.

#### 1b. op40 QoS heartbeats

`heartbeatQOSState = { currentPayload: null, upcomingState: null }` (334045, 334094–334102):

- `handleActiveStateChange(K())` runs whenever focus/RTC/token/path changes.
- If the new state is active, it merges `active: true` and union of `reasons` into `currentPayload`
  (sorted); if `currentPayload` was inactive and session is established it **immediately sends a
  heartbeat** and consumes it.
- `upcomingState` becomes the state for the next heartbeat.
- On a timer heartbeat, `_sendHeartbeat()` (334552) consumes `currentPayload`, sends
  `{"op":40,"d":{"seq":N,"qos":<payload>}}`, then installs `upcomingState`. Going active→inactive
  therefore sends one last `active:true` heartbeat before `active:false`; no `active:false` is sent
  immediately.
- Heartbeat replaces op1 everywhere (`_handleHeartbeatReceive` also sends op40 and restarts interval).

#### 1c. op41 time-spent session

Payload is `{initialization_timestamp, session_id, client_launch_id}` (334104–334110, 334507–334517).
Sent/updated on `CONNECTION_OPEN` and when the 15-minute analytics session changes; the client then
forces a heartbeat. `CLIENT_HEARTBEAT` analytics (15 min timer, `client_heartbeat_version:32`) is
separate and should not be conflated with op40/op41.

### What Serein does now

- `crates/discord-gateway/src/lib.rs:1823` hardcodes
  `"qos_token":"CgIIAQ=="` → every identify says `client_provided.is_active = true`.
- `crates/discord-protocol/src/ready.rs` has no `qos_token` field; READY value is discarded. No
  derived token is replayed on reconnect/re-identify.
- `Qos` (lib.rs:469–520) sends `ver:31`; reasons are a bitmask accumulated since last heartbeat
  (`reported |= reasons`, then `reported = next`) rather than official current/upcoming payloads.
- Focus comes from egui `raw_input.focused` (apps/desktop/src/main.rs:6764–6770) and call state
  `Phase::Connected`; functionally close to official for one window.
- op41 and 30-minute idle heartbeat session are implemented (lib.rs:220–260, 507–518).

### Why notifications stop "entirely"

Server-side push gate is keyed on the account being active in *some* session. Two independent
signals fail:

1. **Every** Serein identify asserts `is_active=true` in the signed `QosToken.client_provided`
   field. That is the new v2 QoS input; it is present even when Serein launches unfocused and there
   is no call.
2. Serein never echoes the READY `derived` token, so the server does not see the same token it
   issued, and its op40 uses old `ver:31`; the only correct "inactive" claim Serein ever makes is
   op40 `active:false` after focus is lost, which is weaker than and can be overridden by the
   identify claim. Starting focused then unfocusing leaves active=true in Identify for the whole
   connection because Identify never repeats (only auth/resume resets).

Official behavior matches the user-visible feature: pause push *only* while focused/foregrounded or
in a connected RTC call; unfocused background Serein should send `is_active:false` and
`{"active":false,"ver":32,"reasons":[]}`.

### Exact parity implementation

1. Add `crates/discord-protocol/src/qos.rs` (or in `fingerprint.rs`):
   - `encode_qos_token(active: bool, derived_raw: Option<&[u8]>) -> String`:
     - inner client: `if active { [0x08,0x01] } else { [] }`; wrap as `[0x0a, len, ...]`.
     - if derived: append `[0x12, len, ...derived_raw]` (preserve raw DerivedQosData bytes).
     - standard base64 (`QosToken` uses normal base64, not URL-safe; `CgIIAQ==`).
   - `decode_qos_token(raw_b64) -> (Option<bool>, Option<Vec<u8>>)`: base64-decode; walk fields 1/2;
     for field 1 read inner field 1 varint bool (default false); field 2 copy raw bytes.
2. In `discord_protocol::ready::Ready` add `qos_token: Option<String>` (bounded, ≤2 KiB) and emit
   it in the ready event. In gateway state store `Option<Zeroizing<String>>` per user; replace on
   every READY when present, clear when READY has null/absent (matches 334795–334815). Persisting
   across process restarts is optional (official persists via `PersistedStore`); not needed to stop
   suppression.
3. Build identify in `lib.rs:1810–1825` in official order:
   `token, capabilities, properties, presence, compress, client_state, qos_token`.
   Use `client_core::fingerprint::activity()` (`focused || rtc_connected`) for `active` on the
   initial identify, and store the initial payload in the same `Qos` current/upcoming model so a
   queued focus change before identify is respected. Do not hardcode.
4. Replace `Qos` with official two-slot model:
   ```rust
   struct Qos { current: Option<Payload>, upcoming: Option<Payload> }
   struct Payload { active: bool, reasons: [bool; 2] } // foregrounded, rtc_connected
   fn observe(&mut self, (focused, rtc)) -> bool {
       let next = Payload::from(focused, rtc);
       let was = self.current.as_ref().is_some_and(|p| p.active);
       if self.current.is_none() { self.current = Some(next.clone()); }
       if next.active {
           let cur = self.current.as_mut().unwrap();
           cur.active = true;
           cur.reasons |= next.reasons; // union, sorted output
           let began = !was;
           self.upcoming = Some(next);
           return began; // send immediately \u2014 matches t = !current.active
       }
       self.upcoming = Some(next);
       false
   }
   fn heartbeat(&mut self, seq: Option<u64>) -> String { /* consume current, current = upcoming, upcoming = None */ }
   ```
   `ver` must be `32`; `reasons` only `foregrounded` / `rtc_connected`; emit `active:false,reasons:[]`.
   Immediate heartbeat condition = previous current payload inactive and new active (only when
   session established; Serein can keep ready check).
5. Focus source parity: official uses *any* app window focused (`WindowStore.isAppFocused`) and
   requires non-overlay app route; Serein has one main window, so `raw_input.focused` is fine. If
   popout call windows are added, OR their focus in. Hidden/minimized window must report unfocused
   (egui does).
6. Keep `client_app_state` in super-properties exactly in sync (same `activity().0`).
7. Tests (bounded, high-signal):
   - vector: active=true no derived → `CgIIAQ==`; active=false → `CgA=`; with derived bytes round-trip.
   - READY with `qos_token` updates store; absent clears; identify uses stored raw derived.
   - `observe`: focus true sends immediately; focus false does not send and next heartbeat still
     carries `active:true`, following one carries false; RTC-connect while unfocused is active.

---

## 2. Gateway / REST transport

### REST

| Item | Official bundle | Serein |
|---|---|---|
| Base | `https://discord.com/api/v9` from `GLOBAL_ENV.API_VERSION` | hardcoded v9, same origin |
| Auth/fetch metadata | `X-Super-Properties` dynamically updated per request from `WindowStore`/session (`618651`, 195177), `X-Installation-ID` only if stored (`installation_id_v3` / `analytics_installation`) | fingerprint headers rebuilt per request (same fields), installation id only when obtained; version pinned 1.0.9269 vs installed 1.0.9275 |
| Browser hints | Chromium 152/Electron 44.10.2 (recorded); current stable shell same 1.0.9275 family | emulated Chromium 152, update `desktop_version` to 1.0.9275 |
| REST login page fetch | `/app` page for build number; both adopt `BUILD_NUMBER` | same (`adopt_build_number`) |
| Call routes | `GET /channels/{id}/call`, `POST .../call/ring`, `POST .../call/stop-ringing`, op4 leave | ring/stop-ringing, no GET |
| Analytics | `/science/*` optional; not required | omitted |

### Main Gateway connect

Official `_connect` (334114–334140):
`new URL(resumeUrl ?? GATEWAY_ENDPOINT)` + `encoding, v, compress`.
Desktop: `encoding=etf&v=9&compress=zstd-stream` (native `discord_erlpack` + `discord_zstd`;
zstd chosen whenever native zstd loads, 332071–332086). Web: `encoding=json&compress=zlib-stream`.
Serein: `wss://gateway.discord.gg/?v=9&encoding=json&compress=zlib-stream` (lib.rs:286).

Fast connect (fast-connect chunk):
```json
{"op":2,"d":{
  "token":"…",
  "capabilities":1767421,
  "properties":{ "...super_properties...", "is_fast_connect":true, "installation_id":"…" },
  "client_state":{"guild_versions":{}}
}}
```
No presence/qos/compress. The main bundle adopts that socket if gateway URL/user matches
(334137–334190), so there is usually only this initial identify. Fallback/main identify
(`handleIdentify`, 330016–330033) adds presence, `is_fast_connect:false`,
`gateway_connect_reasons: j.L7()`, and `qos_token`/`compress:false` in `_doIdentify`.
Current `L7` returns `COLD_START` until first successful connect then `NO_REASONS` (469177);
Serein hardcodes `AppSkeleton` from the older recording. Low impact, exact string differs.

Identify objects:
```json
// Official main
{"op":2,"d":{
 "token":"…","capabilities":1767421,
 "properties":{ "...", "client_app_state":"focused","is_fast_connect":false,
                "gateway_connect_reasons":"COLD_START","installation_id":"…" },
 "presence":{...},"compress":false,
 "client_state":{"guild_versions":{}},
 "qos_token":"<base64 QosToken>"
}}
// Serein (lib.rs:1816-1824)
{"op":2,"d":{"token":"…","capabilities":1734653,"properties":{...},
 "presence":{...},"compress":false,"client_state":{"guild_versions":{}},"qos_token":"CgIIAQ=="}}
```
Capability delta: `1767421 - 1734653 = 32768 = 1<<15` (channel obfuscation). Set
`CAPABILITIES = 1_767_421`.

`client_state`: with guild-version cache official sends
`guild_versions, highest_last_message_id, read_state_version, user_guild_settings_version,
user_settings_version, private_channels_version, api_code_version, initial_guild_id`
(334470–334487); empty `{guild_versions:{}}` otherwise. Serein's always-empty object is valid.

Resume: official stores `READY.resume_gateway_url` and prepends `encoding/v/compress` again; Serein
does too but validates host `gateway*.discord.gg` and uses JSON/zlib. RESUME payload `{token,
session_id, seq}` same.

Heartbeat scheduling: official interval from HELLO, first timer `rand*interval`, sends op40; a
server op1 is answered with op40 and restarts the timer; ACK timeout closes 4000 and reconnects
with exponential backoff 1s→60s. Serein matches structurally (op40/41/11); align `ver` and payload.

### Data model differences worth mirroring

- Official dispatches `VOICE_STATE_UPDATE_BATCH` (array in `voice_states`) and `PASSIVE_UPDATE_V2`
  with `updated_voice_states`/`removed_voice_states`; Serein handles PASSIVE_UPDATE_V2 and batches
  partially (`client_core`), but check `VOICE_STATE_UPDATE_BATCH` support if capability bits grow.
- Official READY is split: `READY` light + `READY_SUPPLEMENTAL` (members/presences/voice states).
  Serein already handles supplemental; keep capability bit 15 only if the decoder tolerates the
  same split (it does per existing recorded note).
- Official `VOICE_STATE_UPDATE` includes `discoverable`, `connected_at`; Serein ignores, harmless.

---

## 3. Calls and DM signaling

### 3.1 Discovery / state sync

Official DM call store (`CallStore`, 539180–539300):

- `CALL_CONNECT` → gateway op13 `{"channel_id": id}` (`callConnect`, 333762), sent:
  - on `CONNECTION_OPEN`/`CONNECTION_RESUMED` for the currently selected DM channel,
  - on `CHANNEL_SELECT` when a DM channel is selected,
  - for all selected channels via `CALL_CONNECT_MULTIPLE` on startup.
- `GET /channels/{id}/call` (95518) is called only when starting a call from a profile/popout to
  read `ringable`; then `selectVoiceChannel` + `ring`.
- Payload/handler shapes (331089–331130):
  - `CALL_CREATE`: `{channel_id, message_id, region, ongoing_rings:{recipient_id: caller_id}, voice_states?:[…]}`.
    `voice_states` are mapped with `guild_id: null`.
  - `CALL_UPDATE`: same without `voice_states`.
  - `CALL_DELETE`: `{channel_id, unavailable?}`. `unavailable:true` keeps the call object with
    `unavailable` and the existing message/region (banner goes unavailable); normal delete resets
    `{messageId:null, region:null, ringing:[]}` and keeps entry until removed by store logic.
- Incoming call badge (`IncomingCallStore`, 118085): `userId in ongoing_rings` and
  `ongoing_rings[userId]` is caller id; DND suppresses; window position etc.

Serein:

- `CallDto` (`crates/discord-protocol/src/lib.rs:2396`) has `ringing: Option<Vec<Id>>` but no
  `ongoing_rings`; **real dispatches carry `ongoing_rings`**, so incoming ringing and outgoing
  confirmation never see real data. Synthetic fixtures used `"ringing"` so tests passed.
- Sends op13 only from `Command::Sync` when opening a DM (`crates/discord-gateway/src/voice.rs:365`);
  no sync on READY/CHANNEL_SELECT, no `CALL_CONNECT_MULTIPLE`.
- `unavailable:true` in `Event::Call` calls `end_voice_channel(channel)` (removes call), unlike
  official marking unavailable.
- No `GET /channels/{id}/call`.

Parity fix:
```rust
#[derive(Deserialize)]
pub struct CallDto {
  pub channel_id: Id,
  #[serde(default)] pub message_id: Option<Id>,
  #[serde(default)] pub region: Option<String>,
  #[serde(default)] pub ongoing_rings: BTreeMap<Id, Id>, // recipient -> caller; keep `ringing` alias for old fixtures
  #[serde(default)] pub voice_states: Option<Vec<VoiceStateDto>>,
  #[serde(default)] pub unavailable: bool,
}
```
Use `ongoing_rings` keys as ringing recipients; incoming = `ongoing_rings.get(&own_id)` present.
For `unavailable:true` keep the call in `dm_calls` with `unavailable` and suppress ring/answer UI;
only normal delete removes. On READY/RESUMED and DM channel select, send op13 again.

### 3.2 Ringing REST

Official (`95535–95560`):

```
POST /channels/{id}/call/ring   { "recipients": ["<id>", …] | omitted, "analytics_location": "<location>" }
POST /channels/{id}/call/stop-ringing { "recipients": ["<id>", …] | omitted }
```
All-recipients is `recipients: null` on the deferred path (CallStore rewrites `["all"]` to `null`)
or `recipients` omitted when the direct UI caller passes `undefined`; both mean all. If not in
voice, `CALL_ENQUEUE_RING` stores recipients and waits for `CALL_CREATE`, then posts once
(`recipients: null` for all). If already connected, ring is posted immediately.
`analytics_location` is a UI click source string, not required semantically.

Serein `ring_call` (`discord-api/src/lib.rs:1119`):

```
ring:        {"recipients":[id]}   or  {"recipients":null}
stop-ringing:{"recipients":[id]}   or  {}
```
- `null` already matches official's deferred all-ring; omit the key instead only if matching the
  direct-UI path byte-for-byte.
- Add optional `analytics_location` if matching exact bytes.
- Serein sends the initial ring only after local transport Ready + main-gateway session
  confirmation (`outgoing_ring`, `notification_runtime.rs:167`), unlike official's immediate/
  CALL_CREATE-deferred ring. Functional latency difference; to match, queue ring on CALL_CREATE and
  do not gate on transport confirmation.

### 3.3 op4 `VOICE_STATE_UPDATE` (join/leave/mute/camera/regions)

Official (`voiceStateUpdate`, 333724–333742; `computeVoiceFlags`, 329927–329948):

```json
{"op":4,"d":{
  "guild_id": "g" | null,
  "channel_id": "c" | null,
  "self_mute": false,
  "self_deaf": false,
  "self_video": false,
  "flags": 0,
  "preferred_region": null,            // only if preferredRegions configured
  "preferred_regions": ["…"],           // only if configured
  "tracks": [{"type":"video","rid":"100","quality":100}] // only stage+video
}}
```
Flags bits (93944–93948): `CLIPS_ENABLED=1`, `ALLOW_VOICE_RECORDING=2`,
`PASS_THE_CONTROLLER_HOST=8`, `ALLOW_STREAM_DRAWING=16`.
`flags` is **always** present (0 default). Region keys appear if the user has preferredRegions
(latency test/config), both keys together. Tracks appear only when `videoStreamParameters` non-null
(main call: stage with video; `m.Ay.getVideoStreamParameters()` = `[{rid:"100",type:"video",quality:100}]`).
State is committed from a single ordered state machine on READY (`shouldCommit` = session
established) and on every VOICE_CHANNEL_SELECT; on READY it emits current/null op4 (the recorded op4
between READY and op41).

Serein `state_frame` (`voice.rs:502–506`):
```json
{"op":4,"d":{"guild_id":null,"channel_id":"c","self_mute":false,"self_deaf":false,"self_video":false}}
```
Missing `flags`; no regions/tracks; coalesces 200 ms and drops duplicate `(mute,deaf,camera)`.

Parity fix: serialize in the official order, always `flags` (compute bits Serein supports; at least
0), add region fields only when configured (Serein has no region setting → omit matches default),
stage-video `tracks`, and emit an initial op4 on READY if Serein wants byte parity (safe server
state reset).

### 3.4 Stream / Go Live opcodes

Both use op18 `STREAM_CREATE {type:"guild"|"call", guild_id, channel_id, preferred_region}`,
op19 `STREAM_DELETE {stream_key}`, op20 `STREAM_WATCH {stream_key}`. Official also exposes
op21 `STREAM_PING` and op22 `STREAM_SET_PAUSED {stream_key,paused}`; Serein has op21 stream heartbeat
but not pause. Add client-side pause by sending op22 and handling `STREAM_UPDATE.paused`.
Official `STREAM_CREATE` type is `"guild"`/`"call"` like Serein.

---

## 4. Voice signaling (RTC control socket)

Official `RTCControlSocket` (174235–174760), used for calls and streams:

| Aspect | Official | Serein `discord-voice/src/transport.rs` |
|---|---|---|
| URL | endpoint + `?v=9`, or `?v=10` when `UDP_ENDPOINT_UPDATE` experiment enabled | endpoint + `?v=8` (line 92) |
| Hello | JSON op8 `{heartbeat_interval, v}`; v<=3 interval×0.1 else ×modifier | op8, interval clamped `min(interval,5000)` |
| Ready | op2 `{ssrc, ip, port, modes, streams, experiments}`; then sends **op16 `{}`** if serverVersion>=6 | op2; no op16 |
| SFU update | v10: op33 `{primary:{address,port,modes},…}`; migrates endpoint without rejoin | unsupported opcode → call stops |
| Heartbeat | op3 `{t: Date.now(), seq_ack}`; server echo t used as RTT; ACK timeout 4800 reconnect; no-resume 4801 | op3 `{t: counter, seq_ack}`; two missed → resume; close 4800/4801? custom |
| Identify op0 | `{server_id, channel_id, user_id, session_id, token, max_dave_protocol_version, video, streams}` | same minus `channel_id`; `server_id = guild ?? channel`; `streams` only when camera exists, else `[]`; `video` only if camera/remote decoder |
| Resume op7 | `{token, session_id, server_id, channel_id, seq_ack}` | same minus `channel_id` |
| Codecs | media engine negotiated list (audio + video with rtx, encode/decode flags) | fixed opus 120 + H264 101/102 when video capable |
| select_protocol op1 | `protocol:"udp"` → `data:{address,port,mode}`, `codecs`, `rtc_connection_id` (UUID per connection), `experiments`; or `"webrtc"` → `{protocol:"webrtc", data:sdp, codecs, rtc_connection_id}` | always `protocol:"udp", data:{address,port,mode:"aead_xchacha20_poly1305_rtpsize"}, codecs`; no rtc_connection_id/experiments |
| Video announce op12 | `{audio_ssrc, video_ssrc, rtx_ssrc, streams}`; streams from media engine | same structurally (`streams` list) |
| Sink wants op15 | `{any/…}` from media sink manager; sent on RTC_CONNECTED and changes | only Go Live stream `{any:100}`; not sent for camera-only calls |
| Speaking op5 | `{speaking, delay, ssrc}`; serverVersion<=3 bool | `{speaking:0|1, delay:0, ssrc}` |
| Binary framing | >=v8: 2-byte BE seq + opcode + payload | same in DAVE handler |
| DAVE | libdave via native media engine; max protocol = negotiated version (1) | Davey, forces v1; binary ops 25/27/29/30 etc. aligned |
| Reconnect | same connection resume; SFU migration; backoff; 4800/4801/4803/4804/4805 | resume max 2 then leave+rejoin; custom error strings |

Parity fixes (highest value first):

1. Voice identify/resume add `channel_id` (channel id even for guild: `credentials.channel`); add
   `streams` default `[{type:"video",rid:"100",quality:100}]` whenever media supports H264 and
   `video:true` like official (`getVideoStreamParameters`), not only when camera captured.
2. Send op16 after Ready (`serverVersion>=6`); accept op33 `sfu_update` when v=10 and either
   re-SELECT_PROTOCOL/retarget UDP; at minimum do not fail on it.
3. select_protocol: generate `rtc_connection_id` UUID when connecting (new on endpoint/token change),
   include it in op1; include `experiments: []` for udp; use mode selected from Ready `modes`
   (keep xchacha preference). For exact official desktop, media engine chooses `udp`; keep native
   UDP path.
4. Do not clamp heartbeat to 5 s: use `interval * modifier` (default 1); send `t = unix ms` and
   measure RTT = now - echoed t. (Serein's nonce still works with server echo; parity only.)
5. Add op22 pause for streams and op15 for camera sink wants if matching video behavior.
6. Close codes: 4800 heartbeat timeout, 4801 cannot resume, 4802 reset backoff, 4803 invalid MLS,
   4804 DAVE downgrade, 4805 invalid DAVE.

---

## 5. Rejoining/taking over a call from another client

### Model

A voice state is keyed by `(guild_id, channel_id, user_id)`; each carries `session_id` = **main
gateway session** of the credential that owns it. One incumbent per user/guild/DM channel. A second
client of the same account simply sends op4 with the same channel; the server emits
`VOICE_STATE_UPDATE` for own user with the new `session_id` to both. There is no "join existing
session" call: rejoin = new op4, new `VOICE_SERVER_UPDATE` token/endpoint, new RTC identify with the
new main session id.

### Official state machine (552660–552760, 559440–559545)

- `r` = main READY `session_id`; voice state map `g[user][sessionId]` and per-user latest state.
- On own-user VSU (`userId == me`):
  - If an RTC connection `i` exists:
    - `sessionId == r`: null channel → destroy; same guild → `setNextChannelId(channel)` + `wasMoved` (RTC stays, `VOICE_SERVER_UPDATE` reconnects with new channel); changed guild → recreate RTC for new channel.
    - `sessionId != r` and `guildId == i.guildId` (true for DM `null==null`): set
      `remoteDisconnectVoiceChannelId = i.channelId`; destroy RTC (`w()`), **no op4 leave sent**.
  - If no RTC yet: only own-session (`sessionId == r`) non-null channel creates RTC; other-session
    updates do nothing until a connection exists.
  - `LocalVoiceStateManager` (331893–331910) independently: own state matching `sessionId == r` sets
    selected channel; any other session with same guild sets selection to null/null.
- `VOICE_CHANNEL_SELECT` destroys old RTC if changing/leaving, sets a 30 s timer waiting for own
  session's VSU; timeout logs and clears pending join. `VOICE_SERVER_UPDATE` only calls
  `i.connect(endpoint,token)` when `guildId` and `channelId === getNextChannelId()`.
- `CONNECTION_OPEN` (fresh READY) destroys RTC; `CONNECTION_CLOSED` same; `RESUMED` does not.
  On reconnect READY, earlier op4 with local current state is re-sent by the state queue.
- `CALL_DELETE {channelId}` destroys RTC if current channel.
- To rejoin after takeover: user clicks Join/channel → `VOICE_CHANNEL_SELECT` → op4; server gives new
  VSU session + `VOICE_SERVER_UPDATE`; new RTC created. No old departure ack needed because server
  state already replaced.

### Official call-transfer extras (230 Kb, optional for parity)

- op29 `REMOTE_COMMAND` `{target_session_id, payload}`; payloads (`218189`):
  `DEVICE_INFO_QUERY`, `DEVICE_INFO_STATE {platform, form_factor, name, remote_controls}`,
  `WATCHED_STREAM_QUERY/STATE {stream_key}`, `VOICE_STATE_UPDATE {self_mute,self_deaf}`,
  `DISCONNECT`, `AUDIO_SETTINGS_UPDATE`; almost all include `from_session_id`.
- `CallTransferManager` (213980–214170): on POST_CONNECTION_OPEN and any own VSU asks the other
  device `DEVICE_INFO_QUERY`; if remote controls enabled, desktop can mute/deaf/stop viewing;
  carrying a watched stream key across handoff.
- Console handoff REST (`89002` region, 806931):
  `POST /consoles/connect-request` body `{analytics_properties:{handoff_type: TRANSFER_EXISTING_CALL|CREATE_NEW_CALL}}`
  → `{nonce}`; `DELETE /consoles/connect-request/{nonce}`; `GET /consoles/{platform}/devices`;
  `POST /consoles/{platform}/devices/{id}/commands`; `DELETE .../commands/{cmd}`;
  `WAIT_FOR_REMOTE_SESSION` 60 s; `REMOTE_SESSION_CONNECT`; `REMOTE_COMMAND` drives target.
- Watch carry: old device sends `WATCHED_STREAM_STATE` with `stream_key`, new device resumes watch.

### Serein current behavior

- `DiscordGateway` `Calls::state` (voice.rs:952–1120):
  - Tracks `active_session` only after transport confirm; `session_confirmed` gate.
  - Other-session own VSU: `moved || changed_session` → `TakenOver` (clears active/media, no op4).
    Same-guild owned-session move → `Moved`, reuses call.
  - If local join not yet `session_confirmed`, a non-matching own channel update is ignored so the
    new join can win; older-state echoes from an old session are filtered by `departing_session`.
  - Departure barrier: Leave + rejoin allowed only after own VSU null or replaced; 10 s deadline.
  - Media drop: 3 auto rejoin attempts, each `Leave` then wait `Departed`, then `Join`.
- No 30 s pending-join UI timer (dialogs rely on transport deadline 30/90 s).
- No op29 remote controls / connect-request; same account second client still gets the core
  takeover via own VSU because server sends it, so basic "phone joins desktop call" works; desktop
  clears media when confirmed, and explicit Join re-sends op4.

### Parity changes for rejoin

1. Remove `session_confirmed` requirement from takeover detection? Official tears down an existing
   RTC as soon as another session owns the same guild, even before media connects. Serein's guard
   avoids a late old-session echo killing a fresh join; keep it but add: if `active_session` not
   set and no local `Command::Join` outstanding (or user already confirmed), tear down. Simplest:
   track `joining_request` and only ignore other-session updates while `pending && session not yet`
   seen; once any own-session VSU for this request arrives, arm takeover.
2. On READY, send op4 with current local state (matches official recorded op4). On RESUMED, confirm
   socket heartbeat then resend last op4.
3. Add 30 s `pending_join` timeout event so UI leaves "Connecting" if server never emits own VSU.
4. Implement op29 receiver/sender for remote controls only if needed:
   - `DEVICE_INFO_QUERY` → reply `DEVICE_INFO_STATE` with platform os, form factor desktop, name,
     `remote_controls:false` (until implemented).
   - `VOICE_STATE_UPDATE` → apply self mute/deaf; `DISCONNECT` → leave; send `from_session_id`.
5. For DM CALL_UPDATE `ongoing_rings`, keep call known while ringing; Join existing call sends op4
   only (never rings again), matching current Serein `ring = ring && !has_dm_call`.

---

## 6. Screen sharing (Go Live): resolution, encoding, bitrate

Official code lives in `753070` (enums/presets), `476697` (preset → res/fps via entitlement),
`466376`/`4511` (quality ladder + bitrate manager), `43900–44700` (native media connection),
`338220–338300` (entitlement check), `338300–338340` + `177870` (max bitrate cap),
`43454–43490` (codec list). Serein: `crates/client-core/src/screen.rs` (`Settings`,
`bit_rate()`), `crates/ui/src/screen.rs` (picker), `crates/discord-voice/src/screen.rs`
(encoder), `crates/discord-voice/src/video.rs` (`Rate`), `transport.rs:1399–1415,1490–1905`.

### 6.1 Resolution and frame-rate choices

| Choice | Official | Serein |
|---|---|---|
| Resolution values | `480` = **640x480** (4:3), `720`=1280x720, `1080`=1920x1080, `1440`=2560x1440, `SOURCE`=0x0 native | presets `854x480`, 1280x720, 1920x1080, 2560x1440, **3840x2160**, `Source` up to 3840x2160 |
| Width rule | `h<=480 ? h/3*4 : h/9*16` (44490–44493) | fixed preset table; aspect-preserving `fit_within` to bound, even pixels, min edge 16, never upscales |
| FPS choices | 5, 15, 30, 60 | 15, 30, 60, and 90/120 only if source refresh ≥ that |
| Default | `PRESET_VIDEO` → highest allowed of `[1440p60, 1080p60, 720p60, 720p30]` = **720p30** for base account (`338470–338500`) | `Resolution::Source` on Win/mac, 720p on Linux, 30 fps (`ui/screen.rs:626`) |
| Presets | `VIDEO`, `DOCUMENTS` (Source 15/5 fps), `AUTO` (entropy-driven switch), mobile default/performance/high | none; manual only |
| Entitlements | 1080/1440 require guild tier 2 or Nitro `MID_STREAMING_QUALITY`; 720p60/480p60 tier 1 or MID; Source@30/60/15 require `HIGH_STREAMING_QUALITY`; Source@5 free | no gating (UI says selection does not require Nitro) |
| Max discrepancies | 480p aspect differs; Serein adds 2160p preset; Serein allows 90/120; defaults differ (Source vs 720p30) | — |

Official `setGoLiveSource` converts selected height back to capture/encode width/height and passes
that to `setDesktopEncodingOptions`; native capture/encoder receives exact fixed WxH (or 0x0 for
source) plus fps. Serein’s native capture scales/crops by fitting inside bound, so an ultrawide at
1080p stays 1920x540 instead of official 1920x1080 constraints (official native may letterbox —
bundle passes constraints, native handles scaling).

Auto quality (`907926`, only `PRESET_AUTO`): every 10th stats event, after ≥30 s (or ≥15 s) with
enough datapoints and active remote wants, uses frame entropy: `<10` → Documents preset
(Source@5/15), `>20` → Video preset; calls `autoQualityChange()` + `setGoLiveSource`. Serein has
no entropy/auto preset.

### 6.2 Bitrate policy

Official constants (`eQ`, 42745–42758): `desktopBitrate = {min 500_000, target 600_000, max 3_500_000}`,
`videoBitrateFloor = 150_000`, `lo = 3_500_000`, `oL = 9_000_000`.

`setDesktopEncodingOptions(w,h,fps)` (44615–44643):

```
max = (h == 0 && fps >= 10) || h > 720 || fps > 30 ? 9_000_000 : 3_500_000
      // overridden by calcMaxBitrateFunc (177870):
      //   1080p30 frontier experiment: 3.5M or 5M (and masks quality to 720p)
      //   tier1 guild, no MID quality, h<=720, fps>30: 3.5M
      //   AV1 && ((source && fps<10) || (h<=720 && fps<=30)): 3.5M
goliveMaxQuality = { capture: w,h,fps, encode: w,h,fps,
                     bitrateMin: 500_000, bitrateTarget: 600_000, bitrateMax: max }
```
- Default stream is **1280x720@30, min 500 kbps, initial target 600 kbps, max 3.5 Mbps**.
  Anything `h>720`, `fps>30` or native source with `fps>=10` raises the *cap* to 9 Mbps; the
  initial target stays 600 kbps and WebRTC ramps toward max.
- Per-viewer scaling (`getGoliveQuality`, 43267–43289) when `remoteSinkWantsPixelCount = P` is
  below encode pixel count `N`: `min/max/target *= P/N`, max floored at
  `min(0.02 * N * fps, bitrateMax)` and all at `videoBitrateFloor` (150 kbps). The announced
  `max_bitrate`/`max_framerate`/`max_resolution` update via op12 and stream params.
- Native desktop degradation is `MAINTAIN_FRAMERATE` (`desktopDegradationPreference`, 43763),
  source preference `MAINTAIN_FRAMERATE_AND_RESOLUTION`: congestion drops resolution, keeps fps.
- No user-facing stream bitrate cap; `setCameraBitRate` overwrite is camera-only (`44391`).

Serein (`client-core/src/screen.rs:187–216`, `discord-voice/src/video.rs:122–190`):
- Auto ceiling by pixels/fps: 480→2M, 720→4M, 1080→8M, 2160→16M, between 1080–2160 linear
  8M→12M; ×2 at 60, ×3 at 90, ×4 at 120; capped 16M. Custom cap in Voice & Video
  `500_000..=16_000_000` (`SCREEN_BIT_RATES`).
- Starts `Rate.target = max` (not 600k). `Rate`: 5 s REMB limit×0.8, 250 kbps floor; ≥5% loss
  cuts 20%/s, <2% recovers 5%/s after 2 s. Encoder bitrate clamped `250_000..=settings.bit_rate()`.
- No `op15`/viewer pixel-count handling in `run_stream` (only sends `{"any":100}` as a *viewer*;
  as sender it ignores inbound op15), so no viewer-want scaling. No resolution/fps degradation;
  only bitrate + PLI keyframe. Windows-only env cap `SEREIN_SCREEN_MAX_BITRATE_KBPS`.
- Net: Serein 720p30 max 4M vs 3.5M (starts 4M vs 600k); 1080p30 8M vs 9M; 1080p60 16M vs 9M;
  480p30 2M vs 3.5M; floor 250k vs 500k min / 150k scaled floor.

Parity target:
```rust
// official-equivalent defaults
min = 500_000; target = 600_000;
max = (w == 0 && fps >= 10) || h > 720 || fps > 30 ? 9_000_000 : 3_500_000;
// on viewer pixel wants P < N = w*h:
scale = P / N;
min = max(min*scale, 150_000);
max = max(max*scale, min(0.02 * N * fps, max));
target = max(target*scale, 150_000);
```
Keep Serein’s manual cap as an *override* (apply after scaling) if the UI stays. Start `Rate.target`
at `target` (600k) and let pacing ramp; keep 250k absolute floor only if desired (official scaled
floor can reach 150k).

### 6.3 Encoding and codec negotiation

Official (`y/L/b`, 43440–43490; `getCodecOptions`, 44766):
- Candidate order for video: `AV1` (only if `SIGNAL_AV1_ENCODE/DECODE` experiments), `H265`
  (unless `H265_DISABLE_ENCODE`), then `H264`, `VP8`; intersect with native `getCodecCapabilities`
  (each keeps `encode`/`decode` boolean, `AV1X` aliases `AV1`). Payload types assigned
  `101 + 2*i`, RTX +1; priority = list position (AV1=1, H265=2, H264=3, VP8=4); select_protocol
  codecs carry `types`/`rtx` as above.
- H264 encoder params: `hardware-h264` when Electron/native video enabled, Android
  `profile-level-id 42e01f`, desktop `4d0033` (Main 5.1), packetization-mode 1; H265
  `software-h265=0`; AV1 hardware decode flag; fallback removes failing encoder and sends op14
  `updateSession {codecs}` (44048–44058, 178020). H264 native HW via NVENC/QSV/WMF/VideoToolbox
  with OpenH264/software fallback; encoder experiments passed as
  `"unk,nvNewPresets,nvRelaxRc=250,vaapi,linux-vulkan"` (stream relax 250 vs camera 75).
- Server op4 select-protocol-ack carries `keyframe_interval` → `setKeyframeInterval` and
  `alwaysSendVideo` when >0; fixed-keyframe experiment adds `fixed_keyframe_interval`.
- Source frame rate may be rate-reduced when all viewers silent for 15 s (`framerateReducer`);
  camera-only; stream not.

Serein:
- Sends H264 encode only (`encode:true, decode:decoder.is_some`, payload 101/102) plus receive-only
  H265 (103/104) and AV1 (105/106) when offered/watching; AV1/H265 priorities 1000/2000 vs H264
  3000 when receiving (`stream_codecs`, transport.rs:221–233). No VP8, no AV1/H265 send, no op14
  codec fallback message (local fallback only).
- Screen encoder `ScreenEncoder` (screen.rs:788–910): Windows Media Foundation / macOS
  VideoToolbox hardware H264 **Main**, mid-stream fallback to OpenH264; Linux GStreamer path.
  OpenH264 fallback config: `ScreenContentRealTime`, `RateControlMode::Bitrate`,
  complexity Low on Windows / Medium elsewhere, 2–8 threads, max fps settings.fps, no DTX,
  intra period `fps*2` (2 s). Hardware Windows: Main profile, peak 1.5× mean, VBV `bitrate/32`,
  safety keyframe every 10 s, only requested IDRs otherwise; macOS peak 1.5×/1 s window.
- Serein handles only requested/periodic keyframes; ignores server `keyframe_interval` (op4) and
  fixed-keyframe experiment; no silent-viewer framerate reduction.

### 6.4 Stream metadata, audio, sink wants

- `op12` stream entry official: `type, rid "100", ssrc, rtx_ssrc, active, quality 100,
  max_bitrate (=set max), max_framerate, max_resolution: {type:"source", width:0,height:0} |
  {type:"fixed",width,height}` (`initializeStreamParameters` 42360–42376, 44626–44634; enum
  `FIXED="fixed"`, `SOURCE="source"` at 42670).
  Serein `screen_video_announcement` (transport.rs:1399): always
  `max_bitrate = maximum_bitrate(settings)`, `max_framerate = settings.fps`,
  `max_resolution = {type:"fixed", width,height}` — Source is reported as fixed native pixels.
- Official stream audio: stream params `{type:"audio", ssrc, rid:"", maxBitrate:64_000,
  soundshare:true}` and codec opts `rate:64_000`, stereo 2ch (43865, 44770–44774).
  Serein stream system-audio Opus is `128_000` bps stereo (transport.rs:1509–1514).
- Official `remoteVideoSinkWants` from op15 `{ssrc: want, any, pixelCounts:{ssrc: pixels}}`;
  `getGoliveQuality` uses `pixelCounts` (with 5% hysteresis) to scale bitrates; desktop
  `MAINTAIN_FRAMERATE`/WebRTC BWE decides resolution. Serein sends `{any:100}` every 5 s (1 s
  stalled) when watching; as streamer it does not parse inbound op15.

### 6.5 Concrete parity checklist for Go Live

1. Replace Serein auto table with official: 480→640x480; default 720p30; add 5 fps option;
   gate 1080/1440/720p60 by tier/Nitro only if mirroring UI (otherwise keep free options but
   default 720p30 and use official caps).
2. Bitrates: min 500k, initial target 600k, max 3.5M/9M rule + frontier/AV1 experiment overrides;
   scale by viewer `pixelCounts` (`P/N`, floor `min(0.02*N*fps,max)` and 150k); apply user cap
   last. Set `Rate.target` to scaled target.
3. Parse op15 in `run_stream`; re-announce op12 when target/max changes. On degradation, follow
   `MAINTAIN_FRAMERATE`: drop encode resolution (reuse live reconfigure/keyframe path) before fps.
4. `max_resolution`: SOURCE `{type:"source",width:0,height:0}` (official enum value `SOURCE=0`,
   wire `"source"`) for Source preset; fixed exact WxH otherwise.
5. Audio: stream soundshare Opus 64 kbps stereo (official), not 128 kbps.
6. Encoding: H264 hardware Main stays; align payload order (H265/AV1 before H264 when offered),
   send op14 on encoder fallback if advertising AV1/H265; honour op4 `keyframe_interval`.
7. Optional: `PRESET_VIDEO` selection [1440p60→1080p60→720p60→720p30] and entropy AUTO; not
   needed for wire parity.

---

## 7. Exact packet examples (official → Serein target)

```json
// Identify (main, focused, no call, derived omitted)
{"op":2,"d":{"token":"…","capabilities":1767421,
 "properties":{…,"client_app_state":"focused","is_fast_connect":false,
   "gateway_connect_reasons":"COLD_START","installation_id":"…"},
 "presence":{…},"compress":false,"client_state":{"guild_versions":{}},
 "qos_token":"CgIIAQ=="}}

// Identify unfocused (client_provided only, false)
"qos_token":"CgA="
// with derived bytes D: base64(0x0a 0x02 0x08 0x01 | (if active) 0x12 len(D) D)

// op40 active, focused + call
{"op":40,"d":{"seq":12,"qos":{"active":true,"ver":32,"reasons":["foregrounded","rtc_connected"]}}}
// op40 idle
{"op":40,"d":{"seq":13,"qos":{"active":false,"ver":32,"reasons":[]}}}

// op41
{"op":41,"d":{"initialization_timestamp":1798000000000,"session_id":"<uuid>","client_launch_id":"<uuid>"}}

// op4 join (DM)
{"op":4,"d":{"guild_id":null,"channel_id":"123","self_mute":false,"self_deaf":false,
 "self_video":false,"flags":0}}
// op4 leave
{"op":4,"d":{"guild_id":null,"channel_id":null,"self_mute":true,"self_deaf":true,
 "self_video":false,"flags":0}}
// op4 stage with camera (flags omitted if zero? official sends 0)
{"op":4,"d":{"guild_id":"10","channel_id":"123","self_mute":false,"self_deaf":false,
 "self_video":true,"flags":0,"tracks":[{"type":"video","rid":"100","quality":100}]}}

// CALL_CREATE
{"channel_id":"123","message_id":"456","region":"rotterdam",
 "ongoing_rings":{"<recipient>":"<caller>"},
 "voice_states":[{"channel_id":"123","user_id":"<caller>","session_id":"<gw-session>",
   "self_mute":false,"self_deaf":false,"self_video":false}]}
// CALL_UPDATE
{"channel_id":"123","message_id":"456","region":"rotterdam","ongoing_rings":{}}
// CALL_DELETE
{"channel_id":"123","unavailable":true}

// ring / stop
POST /channels/123/call/ring {"recipients":["9"],"analytics_location":"call_button"}
POST /channels/123/call/ring {"recipients":null}      // deferred all, official CallStore path
POST /channels/123/call/ring {}                       // direct UI path with undefined recipients
POST /channels/123/call/stop-ringing {}

// Voice WS identify (v9)
{"op":0,"d":{"server_id":"123","channel_id":"123","user_id":"1","session_id":"<gw-session>",
 "token":"<voice-token>","max_dave_protocol_version":1,"video":true,
 "streams":[{"type":"video","rid":"100","quality":100}]}}
// Voice WS ready ack
{"op":16,"d":{}}
// select_protocol udp
{"op":1,"d":{"protocol":"udp","data":{"address":"1.2.3.4","port":50000,"mode":"aead_xchacha20_poly1305_rtpsize"},
 "codecs":[{"name":"opus","type":"audio","priority":1000,"payload_type":120},
           {"name":"H264","type":"video","priority":1000,"payload_type":101,"rtx_payload_type":102,"encode":true,"decode":true}],
 "rtc_connection_id":"<uuid>","experiments":[]}}
// voice heartbeat
{"op":3,"d":{"t":1798000000123,"seq_ack":12}}
// resume
{"op":7,"d":{"token":"<voice-token>","session_id":"<gw-session>","server_id":"123",
 "channel_id":"123","seq_ack":12}}
```

## 8. Verification plan

- Synthetic gateway test: READY returns `qos_token`; assert next identify base64 equals official
  bytes with same derived; mutate focus without RTC and assert one delayed inactive op40; assert no
  `active:true` identify after launch unfocused.
- Synthetic call test: feed real `ongoing_rings` map; assert incoming ring + caller id; feed
  `unavailable:true`; assert call retained; ring body omits recipients when all.
- Loopback voice WS: assert v9/10 URL, identify has `channel_id`, op16 sent, op1 has
  `rtc_connection_id`+`experiments`, resume has `channel_id`; mock op33 does not kill call.
- Live owner check for push: launch Serein unfocused with phone owner account, DM from another
  account → APNs/FCM still delivered; focus Serein → second DM paused; blur → resumes within one
  heartbeat; join call → paused while unfocused; leave call → resumes.
- Live takeover: phone joins same guild channel while desktop in call → desktop media stops without
  leave; desktop re-Join → phone stops; verify no ghost state and DM CALL_UPDATE ringing shows
  correctly while phone rings desktop.

---

## 9. Implemented parity slice (first pass) and measurement

Implemented in this branch:

- Dynamic Identify `qos_token` (`QosToken{client_provided.is_active, derived}`): READY token decoded
  and replayed, op40 `ver:32` + current/upcoming payload queue, `is_active = upcoming ?? current`,
  capabilities `1767421`, `COLD_START`/`NO_REASONS`, Windows `client_version` 1.0.9275.
- Call parity: `CallDto.ongoing_rings` map (legacy `ringing` still accepted for fixtures),
  `CALL_DELETE {unavailable:true}` retains the call marked unavailable, op4 carries `flags:0`,
  ring carries `analytics_location`.
- Voice WS: `channel_id` in identify/resume, op16 after Ready when server `v>=6`, op1 includes
  per-connection `rtc_connection_id` + `experiments:[]`, heartbeat `t = unix ms` and server interval
  (no 5 s clamp), voice identify logs/announces same shapes.
- Go Live: 480p=640x480, official 3.5M/9M caps with 500k min / 600k initial target, viewer
  `pixelCounts` op15 scaling (`P/N`, 2%-pixels floor/150k), stream audio 64 kbps, encoder clamps
  150k, `Rate` starts at target.
- Screen-share timing/feedback: outbound H.264 RTP carries the `0xBEDE` preamble in the clear
  with the 8-byte `abs-send-time` (id 3) + `transport-wide-cc` (id 5) body at the front of the
  encrypted payload (rtpsize, matching Serein's soundshare ext); inbound RTCP `205/15` TWCC is parsed (`received/total`) alongside
  RR loss + REMB and fed into `Rate` (loss = max(RR, TWCC), REMB×0.8 ceiling); the screen worker
  reads the atomic target each frame and calls hardware `set_bitrate` or restarts OpenH264 on
  ≥15% cut / ≥25% growth with a keyframe. `SelectProtocol` trace/compare now includes ordered
  `codec_names` (`opus,H264` stream; official `opus,AV1,H265,H264,VP8` filtered by caps).
- First-keyframe pacing: stream target starts at `max(2 Mb/s, 600k)` capped by max, ramps 1.5×/s
  when healthy, and no longer resets to 600k every tick; viewer `pixelCounts` changes apply once.
- READY `qos_token` is raw base64(DerivedQosData), wrapped as Identify field 2 (not a QosToken).
- Hardware encoder fallback: Windows enumerates up to 16 MFT hardware H.264 candidates
  (`MFTEnumEx SORTANDFILTER`) and initializes each in order; a mid-stream encode/bitrate failure
  retires that candidate and tries the next MFT before OpenH264 (screen and camera), requesting
  a keyframe on switch. macOS has one VideoToolbox hardware session (`new_skipping` skips only
  index 0), then software.
- Every wire event appends one bounded JSONL line when `SEREIN_PARITY_LOG=<file>` is set:
  `Identify, READY, op40, op4, CALL_CONNECT, CALL_CREATE/UPDATE/DELETE, ring, voice_identify,
  SelectProtocol, voice_ack16, VoiceHeartbeat, StreamAnnounce, StreamBitrate`.

Measurement on both sides:

```powershell
# Official: quit Discord, relaunch with debugging, reload once, exercise focus/call/ring/share
Discord.exe --remote-debugging-port=9222
node scripts/parity/capture-official.mjs --out official.jsonl   # Ctrl+C writes file

# Serein: same actions
$env:SEREIN_PARITY_LOG = "$PWD\serein.jsonl"; .\dist\serein.exe

node scripts/parity/compare.mjs serein.jsonl official.jsonl      # exits 1 on any DIFF
```

Left out of this pass: GET `/channels/{id}/call` ringable, ring queue on CALL_CREATE, op29 remote
commands, Source `max_resolution:{type:"source",0,0}`, H265/AV1 stream send + op14 fallback,
MAINTAIN_FRAMERATE resolution degradation, Nitro preset gating/auto entropy.
