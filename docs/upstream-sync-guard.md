# Upstream sync — fork regression guards

When cherry-picking an upstream commit, keep these fork features; adapt upstream code to them
instead of reverting them. Run `scripts/sync/verify-fork.sh` plus `cargo check -p serein` and
the tests of every crate the commit touches. Behaviour changes only when upstream intentionally
improves them and the guard test still passes after updating it.

| Area | Invariant | Evidence |
|---|---|---|
| QoS/push | cold Identify = fast-connect shape (no qos_token/presence/compress); full reconnect replays READY derived; op40 ver 32, idle reasons `[]` | `discord-gateway` `qos_reports_use_once...`, `local_socket_identify...`; greps `fast =`, `p.reasons()` |
| Focus | minimized/tray-hidden/unmapped = unfocused (`raw_input.focused = app_focused`, `activity_focused`); Online shows Idle unfocused | gateway `presence_for_focus`, `outgoing_activity...`, `tray_window` test, desktop `tray_window` tests |
| Read state | no auto `/ack` while minimized (timeline gates on real focused input) | `raw_input.focused = app_focused`; manual: minimize, DM arrives, no `Ack` trace |
| Screen bitrate | auto cap 16 Mb/s, server READY `max_bitrate` lowers it; start 2 Mb/s + 50%/s ramp; static window re-keyframes on rise; viewer pixels scale; loss cuts | `client-core refit`, `ui screen`, `discord-voice screen::tests`, `StreamBitrate`/`VoiceReady` trace |
| Screen capture | minimized window restored before WGC; Source follows frame; resize refit 250 ms; DEB `SEREIN_SCREEN_MAX_BITRATE_KBPS` lower-only; HW MFT fallback loop up to 16 | `restore_if_minimized`, `ScreenRefit`, `bitrate_override...`, `screen::capture::imp::tests` |
| RTP/voice | ext body encrypted in payload prefix (abs-send-time/TWCC), TWCC 205/15 loss/REMB feeding Rate, RTX original sequence goes after the ext body, stream audio 64k, op1 experiments/rtc id, voice ack16, channel_id identify | `crypto::tests`, `video::tests`, `transport::tests::stream_negotiation...` |
| Calls/gateway | CALL_CREATE/UPDATE `ongoing_rings`, CALL_DELETE unavailable keeps call, op4 flags 0 trace, analytics_location on ring but never on stop-ringing | `discord-gateway` voice/call tests; `client-core` unavailable test |
| Agent previews | agent-host tools/account/messages/people/changes/audit, UI agent access tabs, extension host extraction (`extension-host` crate) stay wired | `cargo test -p agent-host`; `extensions` sdk tests; `agent` grep |
| Extensions | quiet-call `MediaItem::Tick` 100 ms for `speech_recognition`; per-batch network budget (`HostImports::begin` + `PluginNetwork::renew`); network workers use long backlog | `extension-host` network/media tests; `extensions` tests; `media_tap` test |
| Live captions fork | `crates/speech` + `speech_request`/`speech_submit` when present; keep capability ordering/UI label | `extensions` tests; grep `SpeechRecognition` |
| Docs/trace | parity doc `docs/official-client-diff.md`; trace events Keep names: Identify/READY/ReadyDone/op40/op3/op4/Ack/GatewayClose/ScreenStart/ScreenRefit/VoiceReady/StreamAnnounce/VoiceHeartbeat | keep parity::event kinds; don't rename without updating `scripts/parity` |

Notes: upstream `davey 0.2.1` / `vendor/` / `capture_windows_dxgi.rs` / settings reorg are additive; merge
them around our hooks, never delete the hooks. Never push or open PRs from a sync agent.

## Per-commit sync agent procedure

1. `git show --stat <sha>` then `git cherry-pick -x <sha>` (worktree must be clean; never touch untracked files).
2. On conflict: read both sides; keep fork invariants (above) and adapt upstream code around them; `git add` resolved files + `GIT_EDITOR=true git cherry-pick --continue`.
   If cherry-pick reports empty (`--skip`), run `git cherry-pick --skip` and report skipped.
   If genuinely blocked, `git cherry-pick --abort` and report blocked; do NOT force.
3. `CARGO_TARGET_DIR=C:/st cargo check --locked -j 12 -p serein` must pass.
4. Run `CARGO_TARGET_DIR=C:/st scripts/sync/verify-fork.sh` (fast guard; fix regressions by keeping fork behaviour, update guard only if upstream intentionally improved it).
5. Run tests for touched crates if practical (`cargo test --locked -j 12 -p <crate> --lib <relevant filter>`); fix breakage and amend (`git commit --amend --no-edit`) so each upstream commit lands clean.
6. Never push, never reset/rebase, never delete fork hooks/parity trace kinds. Final report: sha, status applied/skipped/blocked, conflicts, tests run, notes.
