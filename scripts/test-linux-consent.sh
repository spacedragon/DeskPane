#!/usr/bin/env bash
# Check how KDE remembers its consent, with the real portal on a private bus.
# Uses a virtual KWin, a private home and a private permission store. Nothing
# here reaches the desktop, the portal or the permissions of the user.
# Takes the unit test binary of deskpane-host, or builds it.
set -euo pipefail
cd "$(dirname "$0")/../host"
test_bin=${1:-}
if [[ -z "$test_bin" ]]; then
    test_bin=$(cargo test --locked -p deskpane-host --lib --no-run --message-format=json-render-diagnostics |
        python3 -I -c '
import json, sys
for line in sys.stdin:
    obj = json.loads(line)
    if obj.get("target", {}).get("name") == "deskpane_host" and obj.get("executable"):
        print(obj["executable"])')
fi
test -x "$test_bin"
work=$(mktemp -d)
finish() {
    # The bus also starts services that outlive it. All of them have this home.
    local environ
    for environ in /proc/[0-9]*/environ; do
        if grep -qszxF "HOME=$work" "$environ"; then
            environ=${environ%/environ}
            kill "${environ#/proc/}" 2>/dev/null || true
        fi
    done
    rm -rf "$work"
}
trap finish EXIT
mkdir -m 700 "$work/run"
mkdir -p "$work/.config/xdg-desktop-portal"
cat >"$work/.config/xdg-desktop-portal/portals.conf" <<'CONF'
[preferred]
default=none
org.freedesktop.impl.portal.RemoteDesktop=kde
org.freedesktop.impl.portal.ScreenCast=kde
CONF
# Every phase has its own bus, compositor and portal, as after a restart of the
# system. Only the home directory stays.
for phase in first again; do
    env -i HOME="$work" TMPDIR="$work" XDG_RUNTIME_DIR="$work/run" PATH=/usr/bin LANG=C.UTF-8 \
        XDG_CURRENT_DESKTOP=KDE XDG_MENU_PREFIX=plasma- XDG_SESSION_TYPE=wayland WAYLAND_DISPLAY=wayland-consent \
        QT_QPA_PLATFORM=wayland LIBGL_ALWAYS_SOFTWARE=1 KWIN_COMPOSE=O2 \
        DESKPANE_ISOLATED_CONSENT="$phase" ${DESKPANE_PORTAL_DIAGNOSTICS:+DESKPANE_PORTAL_DIAGNOSTICS=1} \
        dbus-run-session -- bash -euo pipefail -s "$test_bin" <<'SESSION'
started=()
cleanup() {
    kill "${started[@]}" 2>/dev/null || true
    wait || true
}
trap cleanup EXIT
pipewire >"$HOME/pipewire.log" 2>&1 &
started+=($!)
# Only the rules that link streams. Real devices stay with their owner.
wireplumber -p policy >"$HOME/wireplumber.log" 2>&1 &
started+=($!)
env -u WAYLAND_DISPLAY -u QT_QPA_PLATFORM kwin_wayland --virtual --width 1280 --height 800 \
    --no-lockscreen --no-global-shortcuts --no-kactivities -s "$WAYLAND_DISPLAY" >"$HOME/kwin.log" 2>&1 &
started+=($!)
for _ in {1..100}; do
    [[ -S "$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY" && -S "$XDG_RUNTIME_DIR/pipewire-0" ]] && break
    sleep 0.1
done
[[ -S "$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY" ]]
"$1" --ignored --exact linux::tests::isolated_kde_consent
SESSION
done
