#!/usr/bin/env bash
# Run the Linux clipboard tests on private virtual displays and a private bus.
# No inherited desktop, portal, pairing profile or user clipboard is used.
# --renewal-checks runs the controller against both private displays with an in-memory peer.
# --image-checks runs negotiated PNG and legacy text cases without input.
# --access-checks runs the focused denial and reconnect checks, without input.
set -euo pipefail
cd "$(dirname "$0")/../host"
new_dir() {
    local dir
    if ! dir=$(mktemp -d -- "$1.XXXXXXXX") ||
        [[ $dir != "$1".???????? || ${dir#"$1".} == */* || ! -d $dir || -L $dir ]]; then
        echo "Cannot create private directory for $1" >&2
        return 1
    fi
    printf '%s\n' "$dir"
}
work=$(new_dir "${TMPDIR:-/tmp}/deskpane") || exit 1
trap 'rm -rf -- "$work"' EXIT
declare -f new_dir >"$work/fixture.sh"
cat >>"$work/fixture.sh" <<'FIXTURE'
cleanup() {
    local status=$?
    # Pin each direct child before checking ownership so PID reuse cannot redirect signals.
    python3 -I - "$@" <<'PYTHON' || { (( status )) || status=1; }
import os, select, signal, sys, time
children = set()
for pid in map(int, sys.argv[1:]):
    try:
        fd = os.pidfd_open(pid)
        with open(f"/proc/{pid}/stat") as stat:
            if int(stat.read().rsplit(")", 1)[1].split()[1]) == os.getppid():
                children.add(fd)
    except (ProcessLookupError, FileNotFoundError):
        pass
for sig, grace in ((signal.SIGTERM, 2), (signal.SIGKILL, 1)):
    for fd in children:
        try:
            signal.pidfd_send_signal(fd, sig)
        except ProcessLookupError:
            pass
    deadline = time.monotonic() + grace
    while children:
        exited, _, _ = select.select(list(children), [], [], max(0, deadline - time.monotonic()))
        if not exited:
            break
        children.difference_update(exited)
if children:
    sys.exit("Fixture children did not exit")
PYTHON
    exit "$status"
}
FIXTURE
export CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}" RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"
export HOME="$work" XDG_RUNTIME_DIR="$work"
unset DISPLAY XAUTHORITY WAYLAND_DISPLAY WAYLAND_SOCKET DBUS_SESSION_BUS_ADDRESS XDG_SESSION_TYPE \
    XDG_CONFIG_HOME XDG_CACHE_HOME XDG_DATA_HOME XDG_STATE_HOME
cargo test --locked -p deskpane-host --lib --no-run --message-format=json-render-diagnostics >"$work/build"
test_binary() {
    python3 -I - "$work/build" "$1" <<'PY'
import json, sys
for line in open(sys.argv[1]):
    obj = json.loads(line)
    if obj.get("target", {}).get("name") == sys.argv[2] and obj.get("executable"):
        print(obj["executable"])
PY
}
test_bin=$(test_binary deskpane_host)
test -x "$test_bin"
client_bin=
mode=${1:-}
backend=${2:-both}
if [[ $mode == --renewal-checks ]]; then
    backend=renewal
    mode=--access-checks
elif [[ $mode == --image-checks ]]; then
    backend=images
    mode=--access-checks
elif [[ $mode == --access-checks ]]; then
    backend=access
elif [[ $backend != both ]]; then
    exit 2
fi
if [[ $mode == --access-checks ]]; then
    cargo test --manifest-path ../client-gpui/Cargo.toml --locked --lib \
        --no-run --message-format=json-render-diagnostics >"$work/build"
    client_bin=$(test_binary deskpane_gpui)
    test -x "$client_bin"
elif [[ $mode == --client ]]; then
    cargo test --manifest-path ../client-gpui/Cargo.toml --locked --test linux_clipboard \
        --no-run --message-format=json-render-diagnostics >"$work/build"
    client_bin=$(test_binary linux_clipboard)
    test -x "$client_bin"
fi
env -i HOME="$work" XDG_RUNTIME_DIR="$work" PATH=/usr/bin LANG=C.UTF-8 \
    LIBGL_ALWAYS_SOFTWARE=1 KWIN_COMPOSE=Q DESKPANE_ISOLATED_CLIPBOARD=1 \
    dbus-run-session -- bash -euo pipefail -s "$test_bin" "$client_bin" "$mode" "$backend" <<'SESSION'
source "$HOME/fixture.sh"
export DESKPANE_TEST_OWNER="$1"
if [[ $3 != --access-checks || $4 == images ]]; then "$1" --ignored isolated_no_display; fi
kwin_wayland --virtual --no-lockscreen --no-global-shortcuts --no-kactivities -s wayland-clip &
kwin=$!
trap 'cleanup "$kwin" ${xwayland:+"$xwayland"}' EXIT
export WAYLAND_DISPLAY=wayland-clip
for _ in {1..100}; do
    [[ -S "$HOME/wayland-clip" ]] && break
    sleep 0.05
done
[[ -S "$HOME/wayland-clip" ]]
if [[ $3 != --access-checks ]]; then
    "$1" --ignored isolated_native_ --test-threads=1
    if [[ -n $2 ]]; then timeout 20 "$2" --ignored isolated_client_ --test-threads=1; fi
    "$1" --ignored isolated_wayland_transfer --test-threads=1
    "$1" --ignored isolated_portal_clipboard
fi
if [[ $4 != Wayland ]]; then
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
    if [[ $3 != --access-checks ]]; then
        WAYLAND_DISPLAY=wayland-not-granted "$1" --ignored isolated_wayland_denied
    fi
fi
if [[ $4 == renewal ]]; then
    export DESKPANE_MOCK_DESKTOP=1 DESKPANE_LOOPBACK_ONLY=1
    case_name=ui::controller::paste_tests::linux_device::renewal::isolated_cached_copy
    "$2" --list --ignored --exact "$case_name" | grep -Fx "$case_name: test" >/dev/null
    status=0
    for backend in X11 Wayland; do
        echo "Same-session text renewal on $backend"
        if [[ $backend == X11 ]]; then
            unset WAYLAND_DISPLAY
        else
            unset DISPLAY
            export WAYLAND_DISPLAY=wayland-clip
        fi
        profile=$(new_dir "$HOME/profile") || exit "$((status ? status : 1))"
        DESKPANE_PROFILE_DIR="$profile" timeout 30 "$2" --ignored --exact "$case_name" --nocapture || {
            result=$?
            (( status )) || status=$result
        }
    done
    exit "$status"
fi
# Use a second private compositor so no native selection is shared between
# the two endpoints. Even the no-display client pairs to a capable Host.
if [[ $3 == --access-checks ]]; then
    DESKPANE_MOCK_DESKTOP=1 DESKPANE_LOOPBACK_ONLY=1 dbus-run-session -- bash -euo pipefail -s "$2" "$3" "$4" <<'QUIC'
source "$HOME/fixture.sh"
env -u DISPLAY -u WAYLAND_DISPLAY kwin_wayland --virtual --no-lockscreen --no-global-shortcuts --no-kactivities -s wayland-host-test &
host_display=$!
trap 'cleanup "$host_display"' EXIT
for _ in {1..100}; do
    [[ -S "$HOME/wayland-host-test" ]] && break
    sleep .05
done
[[ -S "$HOME/wayland-host-test" ]]
run_link() {
    echo "Loopback clipboard test with $2 client"
    if [[ $4 == images && $2 != denied && $2 != headless ]]; then
        for name in isolated_quic_png isolated_reconnect_access; do
            local case_name=ui::controller::paste_tests::linux_device::$name
            "$1" --list --ignored --exact "$case_name" | grep -Fx "$case_name: test" >/dev/null
            if [[ $name == isolated_reconnect_access ]]; then export DESKPANE_TEST_TEXT_ONLY=1; fi
            profile=$(new_dir "$HOME/profile") || exit 1
            DESKPANE_PROFILE_DIR="$profile" timeout 45 "$1" --ignored --exact "$case_name" --nocapture
            unset DESKPANE_TEST_TEXT_ONLY
        done
    elif [[ $4 == access || $4 == images ]]; then
        local test_name=isolated_reconnect_access
        if [[ $2 == headless || $2 == denied ]]; then test_name=isolated_unavailable; fi
        local case_name=ui::controller::paste_tests::linux_device::$test_name
        "$1" --list --ignored --exact "$case_name" | grep -Fx "$case_name: test" >/dev/null
        profile=$(new_dir "$HOME/profile") || exit 1
        DESKPANE_PROFILE_DIR="$profile" timeout 45 "$1" --ignored --exact "$case_name" --nocapture
        if [[ $test_name == isolated_reconnect_access ]]; then
            case_name=ui::controller::paste_tests::linux_device::isolated_session_png
            "$1" --list --ignored --exact "$case_name" | grep -Fx "$case_name: test" >/dev/null
            profile=$(new_dir "$HOME/profile") || exit 1
            DESKPANE_PROFILE_DIR="$profile" timeout 25 "$1" --ignored --exact "$case_name" --nocapture
        fi
    else
        exit 2
    fi
}
unset WAYLAND_DISPLAY
if [[ $3 == access || $3 == images ]]; then
    if [[ $3 == images ]]; then
        WAYLAND_DISPLAY=wayland-not-granted "$DESKPANE_TEST_OWNER" --ignored isolated_wayland_denied
        "$DESKPANE_TEST_OWNER" --ignored isolated_native_png_ --test-threads=1 --nocapture
        WAYLAND_DISPLAY=wayland-clip "$DESKPANE_TEST_OWNER" --ignored isolated_native_png_ --test-threads=1 --nocapture
    fi
    # Leave a live X server available to detect an unsafe fallback.
    WAYLAND_DISPLAY=wayland-denied run_link "$1" denied "$2" "$3"
fi
if [[ $3 != Wayland ]]; then run_link "$1" X11 "$2" "$3"; fi
unset DISPLAY
if [[ $3 != X11 ]]; then WAYLAND_DISPLAY=wayland-clip run_link "$1" Wayland "$2" "$3"; fi
run_link "$1" headless "$2" "$3"
QUIC
fi
if [[ $3 == --access-checks ]]; then exit 0; fi
unset WAYLAND_DISPLAY
"$1" --ignored isolated_x11_incremental
"$1" --ignored isolated_native_ --test-threads=1
if [[ -n $2 ]]; then
    timeout 20 "$2" --ignored isolated_client_ --test-threads=1
    # The virtual seat has no pointer. Put a second compositor on the private
    # X server so an actual input event supplies the focused window's serial.
    dbus-run-session -- bash -euo pipefail -s "$2" <<'NESTED'
source "$HOME/fixture.sh"
kwin_wayland --x11-display "$DISPLAY" --width 960 --height 600 --no-lockscreen \
    --no-global-shortcuts --no-kactivities -s nested &
pid=$!
trap 'cleanup "$pid" ${client:+"$client"}' EXIT
export WAYLAND_DISPLAY=nested
for _ in {1..100}; do
    [[ -S "$HOME/nested" ]] && break
    sleep .05
done
[[ -S "$HOME/nested" ]]
timeout 20 "$1" --ignored --exact isolated_focused_local_copy &
client=$!
for attempt in {1..200}; do
    [[ -e "$HOME/ready" ]] && break
    kill -0 "$client"
    xdotool mousemove "$((400 + attempt % 2))" 350
    sleep .05
done
[[ -e "$HOME/ready" ]]
xdotool click 1
wait "$client"
NESTED
fi
SESSION
