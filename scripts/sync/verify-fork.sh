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
# Labels upstream dropped from the catalogs while fork code still names them.
keys() { tr -d '\r' | sed -n 's/^\([a-z][A-Za-z0-9_-]*\) =.*/\1/p' | sort -u; }
catalog=crates/ui/locales/en-US/main.ftl
before="$(git show 0673777a:$catalog | keys)"
if [ -z "$before" ]; then echo "CANNOT READ THE FORK'S CATALOG AT 0673777a"; fail=1; fi
gone="$(comm -23 <(echo "$before") <(keys <$catalog) \
  | comm -12 - <(grep -rhoE --include='*.rs' '"[a-z][a-z0-9]*(-[a-z0-9]+)+"' crates apps | tr -d '"' | sort -u))"
if [ -n "$gone" ]; then echo "LABELS USED BUT MISSING FROM THE CATALOG:" $gone; fail=1; fi
# Code the ordinary build leaves out.
cargo check --locked -j 12 -q -p serein --features demo || { echo "DEMO BUILD FAILED"; fail=1; }
cargo check --locked -j 12 -q -p discord-voice --examples || { echo "VOICE EXAMPLES FAILED"; fail=1; }
# Seals, loses, resends and decodes synthetic video through the real packet code.
cargo run --locked -j 12 -q -p discord-voice --example video_interop || { echo "VIDEO ROUND TRIP FAILED"; fail=1; }
# Build every test binary once, then run the independent groups at the same time.
packages=(discord-gateway client-core discord-voice ui extensions extension-host agent-host discord-api test-support)
build() { cargo test --locked -j 12 -q --no-run --message-format=json "$@"; }
logs="$(mktemp -d)"
trap 'rm -rf "$logs"' EXIT
build "${packages[@]/#/-p=}" --lib >"$logs/lib.json" || { echo "TEST BUILD FAILED"; exit 1; }
build -p serein --bin serein >"$logs/bin.json" || { echo "TEST BUILD FAILED"; exit 1; }
pids=(); names=()
# run <crate directory> <target name> <filter>
run() {
  local exe log="$logs/${#pids[@]}.log"
  exe="$(cat "$logs/lib.json" "$logs/bin.json" | grep "\"name\":\"$2\"" \
    | sed -n 's/.*"executable":"\([^"]*\)".*/\1/p' | tail -1 | sed 's/\\\\/\//g')"
  if [ -z "$exe" ]; then echo "NO TEST BINARY: $2"; fail=1; return; fi
  (cd "$1" && "$exe" -q --test-threads=4 $3) >"$log" 2>&1 &
  pids+=("$!"); names+=("$2 $3")
}
run crates/discord-gateway discord_gateway qos_reports
run crates/discord-gateway discord_gateway local_socket_identify
run crates/client-core client_core fingerprint
run crates/client-core client_core refit
run crates/discord-voice discord_voice screen::tests
run crates/discord-voice discord_voice video::tests
run crates/discord-voice discord_voice crypto::tests
run crates/ui ui screen::
run crates/extensions extensions ""
run crates/extension-host extension_host network
run crates/extension-host extension_host media
run crates/agent-host agent_host ""
run crates/discord-api discord_api explicit_dm_ring
run crates/test-support test_support existing_dm_calls_survive
run apps/desktop serein media_tap
run apps/desktop serein tray_window
for i in "${!pids[@]}"; do
  if ! wait "${pids[$i]}"; then echo "FAILED: ${names[$i]}"; cat "$logs/$i.log"; fail=1
  elif ! grep -q 'ok\. [1-9][0-9]* passed' "$logs/$i.log"; then echo "NO TESTS MATCHED: ${names[$i]}"; fail=1
  else echo "== ${names[$i]}: $(grep 'test result' "$logs/$i.log")"; fi
done
exit $fail
