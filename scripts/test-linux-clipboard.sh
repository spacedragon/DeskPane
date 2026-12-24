#!/usr/bin/env bash
# Run the Linux clipboard tests on private virtual displays and a private bus.
# No inherited desktop, portal, pairing profile or user clipboard is used.
set -euo pipefail
cd "$(dirname "$0")/../host"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
export CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}" RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"
export HOME="$work" XDG_RUNTIME_DIR="$work"
unset DISPLAY XAUTHORITY WAYLAND_DISPLAY WAYLAND_SOCKET DBUS_SESSION_BUS_ADDRESS XDG_SESSION_TYPE \
    XDG_CONFIG_HOME XDG_CACHE_HOME XDG_DATA_HOME XDG_STATE_HOME
cargo test --locked -p deskpane-host --lib --no-run --message-format=json-render-diagnostics >"$work/build"
test_bin=$(python3 -I - "$work/build" <<'PY'
import json, sys
for line in open(sys.argv[1]):
    obj = json.loads(line)
    if obj.get("target", {}).get("name") == "deskpane_host" and obj.get("executable"):
        print(obj["executable"])
PY
)
test -x "$test_bin"
env -i HOME="$work" XDG_RUNTIME_DIR="$work" PATH=/usr/bin LANG=C.UTF-8 \
    LIBGL_ALWAYS_SOFTWARE=1 KWIN_COMPOSE=Q DESKPANE_ISOLATED_CLIPBOARD=1 \
    dbus-run-session -- bash -euo pipefail -s "$test_bin" <<'SESSION'
"$1" --ignored isolated_no_display
kwin_wayland --virtual --no-lockscreen --no-global-shortcuts --no-kactivities -s wayland-clip &
kwin=$!
cleanup() {
    if [[ -n ${xwayland:-} ]]; then kill "$xwayland" 2>/dev/null || true; fi
    kill "$kwin" 2>/dev/null || true
    wait || true
}
trap cleanup EXIT
export WAYLAND_DISPLAY=wayland-clip
for _ in {1..100}; do
    [[ -S "$HOME/wayland-clip" ]] && break
    sleep 0.05
done
[[ -S "$HOME/wayland-clip" ]]
"$1" --ignored isolated_native_text
"$1" --ignored isolated_delayed_offer
"$1" --ignored isolated_portal_clipboard
export XAUTHORITY="$HOME/Xauthority"
touch "$XAUTHORITY"
cookie=$(python3 -I -c 'import secrets; print(secrets.token_hex(16))')
xauth add :9999 . "$cookie"
Xwayland -displayfd 3 -noreset -nolisten tcp -auth "$XAUTHORITY" 3>"$HOME/display" &
xwayland=$!
for _ in {1..100}; do
    [[ -s "$HOME/display" ]] && break
    sleep 0.05
done
read -r number <"$HOME/display"
[[ "$number" =~ ^[0-9]+$ ]]
export DISPLAY=":$number"
xauth add "$DISPLAY" . "$cookie"
WAYLAND_DISPLAY=wayland-not-granted "$1" --ignored isolated_wayland_denied
unset WAYLAND_DISPLAY
"$1" --ignored isolated_native_text
SESSION
