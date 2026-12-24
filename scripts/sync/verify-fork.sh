#!/usr/bin/env bash
# Fork regression guard used while syncing upstream commits one at a time.
# Fast: greps for deliberate fork/parity invariants + focused unit tests.
set -u
cd "$(dirname "$0")/../.."
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-C:/st}"
fail=0
need() { if ! grep -Rqs -- "$1" "${@:2}"; then echo "MISSING INVARIANT: $1"; fail=1; fi; }
need 'raw_input.focused = app_focused' apps/desktop/src/main.rs
need 'presence_for_focus' crates/discord-gateway/src/lib.rs
need 'restore_if_minimized' crates/discord-voice/src/screen/capture_windows.rs
need 'ScreenRefit' crates/discord-voice/src/screen.rs
need 'VoiceReady' crates/discord-voice/src/transport.rs
need 'ScreenStart' crates/discord-voice/src/screen.rs
need 'SCREEN_BIT_RATES.end()' crates/client-core/src/screen.rs
need 'fn refit' crates/client-core/src/screen.rs
need 'SpeechRecognition' crates/extensions/src/lib.rs
need 'fn renew' crates/extension-host/src/network.rs
need 'MediaItem::Tick' apps/desktop/src/media_tap.rs crates/extension-host/src/media.rs
need 'fast = qos_derived.is_none()' crates/discord-gateway/src/lib.rs
need 'p.reasons()' crates/discord-gateway/src/lib.rs
need 'pub fn activity_focused' apps/desktop/src/tray_window.rs
run() { echo "== $*"; if ! "$@"; then fail=1; fi; }
run cargo test --locked -j 8 -q -p discord-gateway --lib qos_reports
run cargo test --locked -j 8 -q -p discord-gateway --lib local_socket_identify
run cargo test --locked -j 8 -q -p client-core --lib fingerprint
run cargo test --locked -j 8 -q -p client-core --lib refit
run cargo test --locked -j 8 -q -p discord-voice --lib screen::tests
run cargo test --locked -j 8 -q -p discord-voice --lib video::tests
run cargo test --locked -j 8 -q -p discord-voice --lib crypto::tests
run cargo test --locked -j 8 -q -p ui --lib screen::
run cargo test --locked -j 8 -q -p extensions --lib
run cargo test --locked -j 8 -q -p extension-host --lib network
run cargo test --locked -j 8 -q -p extension-host --lib media
run cargo test --locked -j 8 -q -p agent-host --lib
run cargo test --locked -j 8 -q -p serein --bin serein media_tap
run cargo test --locked -j 8 -q -p serein --bin serein tray_window
exit $fail
