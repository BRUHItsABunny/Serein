# Official parity measurement

Two redacted JSONL traces, one normalizer.

1. Official: quit Discord, start it with `--remote-debugging-port=9222` (e.g. run
   `Discord.exe --remote-debugging-port=9222`), then:

   ```
   node scripts/parity/capture-official.mjs --out official.jsonl
   ```

   Reload Discord once (Ctrl+R) so the hook sees Identify, then do the same actions as Serein:
   focus/blur, join + leave a call, ring a DM, share screen for ~5 s. Exit capture with Ctrl+C.

2. Serein: set `SEREIN_PARITY_LOG=serein.jsonl` for the run, do the same actions, quit.

   ```powershell
   $env:SEREIN_PARITY_LOG = "$PWD\serein.jsonl"; .\dist\serein.exe
   ```

3. Compare:

   ```
   node scripts/parity/compare.mjs serein.jsonl official.jsonl
   ```

   Fields: Identify capabilities/qos_token(active, derived bytes, presence, compress),
   op40 ver/payload shape, op4 keys/flags, ring body shape/analytics_location,
   voice identify channel_id/video/streams/max_dave, SelectProtocol rtc_connection_id/
   experiments, heartbeat unix-ms, op16 ack, op12 StreamAnnounce bitrate/fps/resolution.

Every trace line is bounded to 4 KiB and contains no token, voice secret or message content
(qos_token is the short public QoS protobuf; properties include browser metadata only).

Synthetic fallback (`cargo test -p discord-protocol qos`, gateway `qos_reports_use_once...`,
transport `voice_protocol` tests) covers the same fields without Discord.
