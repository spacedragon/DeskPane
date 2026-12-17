"""Private SSH-side fixture for linux_quic.rs. Not a general Host launcher."""

import hashlib
import json
import os
from pathlib import Path
import re
import signal
import subprocess
import tempfile
import time

# No interpreter prompt, command execution, variable output or terminal echo.
# The second reply requires the first request in this same process.
ECHO = r"""#!/usr/bin/python3 -IS
import os, signal, sys, termios
signal.alarm(45)
attrs = termios.tcgetattr(0)
attrs[3] &= ~(termios.ECHO | termios.ECHONL)
termios.tcsetattr(0, termios.TCSANOW, attrs)
with open(os.path.join(os.path.dirname(__file__), 'pid'), 'x') as f:
    print(os.getpid(), file=f)
print("DP-READY", flush=True)
for token, reply in [(b"FIRST\n", "DP-ONE"), (b"SECOND\n", "DP-TWO")]:
    if sys.stdin.buffer.readline(16) != token:
        sys.exit(1)
    print(reply, flush=True)
sys.stdin.buffer.read(1)
"""


def timeout(*_):
    raise TimeoutError("fixture interrupted or deadline expired")


def run(host, root, client, echo):
    def command(line):
        print(line, file=host.stdin, flush=True)
        return host.stdout.readline().strip()

    def counts(attached, detached):
        for _ in range(60):
            status = json.loads(command("status"))
            assert not status["portal_video_active"] and not status["portal_audio_active"]
            assert status["control_client_id"] is None
            if (status["attached_terminals"], status["detached_terminals"]) == (attached, detached):
                return
            time.sleep(0.05)
        raise RuntimeError("unexpected PTY counts")

    def verify_shell():
        env = Path(f"/proc/{host.pid}/environ").read_bytes().split(b"\0")
        assert f"SHELL={echo}".encode() in env and echo.read_text() == ECHO

    def check_device(allowed):
        clients = json.loads((root / "host_state.json").read_text())["paired_clients"]
        assert len(clients) == 1 and clients[0]["client_id"] == client
        assert clients[0]["terminal_enabled"] is allowed

    ready = json.loads(host.stdout.readline())
    assert ready["listen_addr"].startswith("127.0.0.1:") and not ready["pairing_code"]
    verify_shell()
    counts(0, 0)
    info = ready["iroh"]
    for _ in range(30):
        if info["ticket"]:
            break
        time.sleep(0.1)
        info = json.loads(command("ticket"))
    assert info["ticket"] and not info["relay_url"]
    code = re.match(r"New pairing code: (\d{6}) ", command("pair"))
    assert code
    # stdout is the private SSH pipe to the test, never a test log.
    print(info["endpoint_id"], info["ticket"], code[1], flush=True)
    expected = f"Pairing request from 'Mac-Echo' ({client}). Type 'approve' or 'deny':"
    assert host.stdout.readline().strip() == expected
    assert command("approve") == "Approved 'Mac-Echo'."

    pid_file = root / "pid"
    for step in ("allow", "attached", "detached", "attached", "deny", "allow", "attached", "revoke"):
        assert input() == step
        if step == "allow":
            verify_shell()
            check_device(False)
            counts(0, 0)
            assert not pid_file.exists()
            assert command(f"terminal allow {client}").startswith("Terminal allowed for ")
            check_device(True)
        elif step in ("attached", "detached"):
            counts(int(step == "attached"), int(step == "detached"))
            pid = int(pid_file.read_text())
            assert str(echo).encode() in Path(f"/proc/{pid}/cmdline").read_bytes().split(b"\0")
        else:
            if step == "deny":
                assert command(f"terminal deny {client}").startswith("Terminal denied for ")
                check_device(False)
            else:
                assert command(f"revoke {client}") == f"Revoked {client}"
                assert not json.loads((root / "host_state.json").read_text())["paired_clients"]
            counts(0, 0)
            for _ in range(60):
                if not Path(f"/proc/{pid}").exists():
                    break
                time.sleep(0.05)
            else:
                raise RuntimeError("echo process survived withdrawal")
            pid_file.unlink()
        print("ok", flush=True)
    assert input() == "finish"


def main():
    if not __debug__:
        raise RuntimeError("fixture requires assertions")
    assert os.getuid() == os.geteuid() != 0
    os.umask(0o077)
    client, digest = input().split()
    assert re.fullmatch("iroh:[0-9a-f]{64}", client)
    binary = Path.home() / ".cache/deskpane-linux-target/debug/deskpane-host"
    with binary.open("rb") as f:
        assert hashlib.file_digest(f, "sha256").hexdigest() == digest
    with tempfile.TemporaryDirectory(prefix="dp-echo-", dir="/tmp") as directory:
        root = Path(directory)
        echo = root / "fixed-echo"
        echo.write_text(ECHO)
        echo.chmod(0o500)
        (root / "iroh.json").write_text('{"bind_port":0,"relay_url":"off"}')
        host = subprocess.Popen(
            [binary, "--state-dir", root, "serve", "--listen", "127.0.0.1:0",
             "--pairing-ttl-secs", "30", "--print-ready-json"],
            cwd=root, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
            env=dict(HOME=directory, HOSTNAME="DP-Echo", SHELL=str(echo),
                     PATH="/usr/bin:/bin", LANG="C.UTF-8", RUST_LOG="off"),
        )
        try:
            signal.signal(signal.SIGHUP, timeout)
            signal.signal(signal.SIGTERM, timeout)
            signal.signal(signal.SIGALRM, timeout)
            signal.alarm(90)
            run(host, root, client, echo)
        finally:
            signal.alarm(0)
            if host.poll() is None:
                try:
                    host.communicate("quit\n", timeout=8)
                except subprocess.TimeoutExpired:
                    host.kill()
                    host.wait()
            assert host.returncode == 0
    assert not root.exists()
    print("clean", flush=True)


if __name__ == "__main__":
    main()
