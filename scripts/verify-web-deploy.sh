#!/bin/bash
# Verifies the live Cloudflare static deployment of the DeskPane browser client
# against an independently supplied expected SHA256SUMS manifest (and optionally
# the expected active Cloudflare Worker version ID).
#
#   scripts/verify-web-deploy.sh <base-url> <expected-sha256sums> \
#     [--expected-version <version-id>] [--worker <name>] [--cf-dir <dir>] \
#     [--wait-seconds <n>] [--retry-interval <s>] [--cf-timeout <s>] [--ca-bundle <pem>]
#
# Both <base-url> and <expected-sha256sums> are required so verification never
# trusts the live site's own /SHA256SUMS as ground truth.
set -euo pipefail

if [ $# -lt 2 ]; then
  echo "Usage: $0 <base-url> <expected-sha256sums> [--expected-version <uuid>] [--worker <name>] [--cf-dir <dir>] [--wait-seconds <n>] [--retry-interval <s>] [--cf-timeout <s>] [--ca-bundle <pem>]" >&2
  echo "Refusing to verify without an independent expected SHA256SUMS manifest." >&2
  exit 2
fi

base_url="$1"
expected_sums="$2"
shift 2

expected_version=""
worker_name="deskpane-web"
cf_dir="deploy/cloudflare"
wait_seconds="0"
retry_interval="5"
cf_timeout="30"
ca_bundle=""

while [ $# -gt 0 ]; do
  case "$1" in
    --expected-version)
      expected_version="${2:?Missing value for --expected-version}"
      shift 2
      ;;
    --worker)
      worker_name="${2:?Missing value for --worker}"
      shift 2
      ;;
    --cf-dir)
      cf_dir="${2:?Missing value for --cf-dir}"
      shift 2
      ;;
    --wait-seconds)
      wait_seconds="${2:?Missing value for --wait-seconds}"
      shift 2
      ;;
    --retry-interval)
      retry_interval="${2:?Missing value for --retry-interval}"
      shift 2
      ;;
    --cf-timeout)
      cf_timeout="${2:?Missing value for --cf-timeout}"
      shift 2
      ;;
    --ca-bundle)
      ca_bundle="${2:?Missing value for --ca-bundle}"
      shift 2
      ;;
    *)
      echo "Unknown option: $1" >&2
      exit 2
      ;;
  esac
done

python3 - "$base_url" "$expected_sums" "$expected_version" "$worker_name" "$cf_dir" "$wait_seconds" "$retry_interval" "$cf_timeout" "$ca_bundle" <<'PY'
import contextlib
import hashlib
import http.client
import json
import os
import pathlib
import signal
import ssl
import subprocess
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

base_url = sys.argv[1].rstrip("/")
expected_sums_path = pathlib.Path(sys.argv[2])
expected_version = sys.argv[3]
worker_name = sys.argv[4]
cf_dir = pathlib.Path(sys.argv[5])
wait_seconds = float(sys.argv[6])
retry_interval = float(sys.argv[7])
cf_timeout = float(sys.argv[8])
ca_bundle = sys.argv[9]

if wait_seconds < 0 or retry_interval <= 0 or cf_timeout <= 0:
    raise SystemExit("VERIFY FAILED: --wait-seconds must be >= 0 and --retry-interval/--cf-timeout must be > 0")

if not expected_sums_path.is_file():
    raise SystemExit(f"VERIFY FAILED: expected SHA256SUMS file not found: {expected_sums_path}")

parsed = urllib.parse.urlparse(base_url)
if parsed.scheme != "https" or not parsed.hostname:
    raise SystemExit(f"VERIFY FAILED: base-url must use https://, got: {base_url}")

host = parsed.hostname

ssl_ctx = ssl.create_default_context(cafile=ca_bundle if ca_bundle else None)


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


no_redirect_opener = urllib.request.build_opener(
    urllib.request.HTTPSHandler(context=ssl_ctx),
    NoRedirect(),
)


class VerifyError(Exception):
    pass


class DeadlineExceeded(Exception):
    pass


def fail(msg: str):
    raise VerifyError(msg)


# When --wait-seconds > 0, enforce a single monotonic total deadline across the
# entire verification run (control-plane checks, every HTTP request, retries,
# and final completion). When --wait-seconds == 0, run a single pass with no
# artificial total-budget cutoff.
deadline = (time.monotonic() + wait_seconds) if wait_seconds > 0 else None


def remaining_budget():
    if deadline is None:
        return None
    return deadline - time.monotonic()


def require_budget(stage: str, default_timeout: float) -> float:
    rem = remaining_budget()
    if rem is None:
        return default_timeout
    if rem <= 0:
        raise DeadlineExceeded(f"total wait budget ({wait_seconds:g}s) expired before {stage}")
    return min(default_timeout, rem)


def assert_within_deadline(stage: str):
    rem = remaining_budget()
    if rem is not None and rem <= 0:
        raise DeadlineExceeded(f"total wait budget ({wait_seconds:g}s) expired during {stage}")


def fetch(url: str):
    timeout = require_budget(f"GET {url}", 20.0)
    req = urllib.request.Request(
        url,
        headers={
            "Accept": "text/html,application/xhtml+xml,*/*;q=0.8",
            "User-Agent": "Mozilla/5.0 (compatible; DeskPane-Deploy-Verify/1.0)",
        },
    )
    try:
        with no_redirect_opener.open(req, timeout=timeout) as resp:
            body = resp.read()
            assert_within_deadline(f"GET {url}")
            return resp.status, {k.lower(): v for k, v in resp.headers.items()}, body
    except urllib.error.HTTPError as err:
        body = err.read()
        assert_within_deadline(f"GET {url}")
        return err.code, {k.lower(): v for k, v in err.headers.items()}, body


def check_security_headers(hdrs: dict, label: str):
    for name, expected in [
        ("x-content-type-options", "nosniff"),
        ("x-frame-options", "deny"),
        ("referrer-policy", "no-referrer"),
        ("content-security-policy", "frame-ancestors 'none'"),
    ]:
        actual = hdrs.get(name, "")
        if expected not in actual.lower():
            fail(f"Header {name} on {label} missing {expected!r}, got: {actual!r}")


def check_unversioned_cache(hdrs: dict, label: str):
    cc = hdrs.get("cache-control", "").lower()
    if "no-cache" not in cc or "immutable" in cc or "max-age=31536000" in cc:
        fail(f"Unexpected Cache-Control for unversioned resource {label}: {cc!r}")


def _arm_watchdog():
    if deadline is None or not (hasattr(signal, "SIGALRM") and hasattr(signal, "setitimer")):
        return
    rem = remaining_budget()
    if rem is None:
        return
    if rem <= 0:
        raise DeadlineExceeded(f"total wait budget ({wait_seconds:g}s) expired")
    signal.setitimer(signal.ITIMER_REAL, rem)


def _disarm_watchdog():
    if deadline is not None and hasattr(signal, "setitimer"):
        signal.setitimer(signal.ITIMER_REAL, 0)


@contextlib.contextmanager
def suspend_watchdog():
    """Disarm SIGALRM around subprocess creation, wait, and teardown without
    extending the fixed monotonic deadline."""
    _disarm_watchdog()
    try:
        yield
    finally:
        # Only re-arm if still within budget; callers check deadline explicitly.
        if deadline is not None and hasattr(signal, "setitimer"):
            rem = remaining_budget()
            if rem is not None and rem > 0:
                signal.setitimer(signal.ITIMER_REAL, rem)


def terminate_process_group(proc: subprocess.Popen):
    """Terminate and reap the isolated process group launched for cf checks."""
    pgid = proc.pid
    if proc.poll() is None:
        try:
            os.killpg(pgid, signal.SIGTERM)
        except ProcessLookupError:
            pass
        try:
            proc.wait(timeout=0.3)
        except subprocess.TimeoutExpired:
            pass
    # Unconditionally SIGKILL the isolated process group so TERM-resistant
    # launchers and any background children cannot outlive this check.
    try:
        os.killpg(pgid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    if proc.poll() is None:
        try:
            proc.wait(timeout=2.0)
        except subprocess.TimeoutExpired:
            pass
    for stream in (proc.stdout, proc.stderr):
        if stream is not None:
            try:
                stream.close()
            except OSError:
                pass


def check_expected_version():
    if not expected_version:
        return
    env = dict(os.environ, CF_SEND_TELEMETRY="false", NO_COLOR="1")
    with suspend_watchdog():
        # Fail fast before spawning if the total monotonic budget already expired.
        require_budget("cf workers deployments list", cf_timeout)
        cmd_deadline = time.monotonic() + cf_timeout
        proc = subprocess.Popen(
            ["npx", "cf", "workers", "deployments", "list", "--worker", worker_name],
            cwd=str(cf_dir),
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            start_new_session=True,
        )
        try:
            # Recompute both total and single-command remaining monotonic budgets
            # after Popen returns so a slow launch never grants extra wait time.
            total_rem = remaining_budget()
            if total_rem is not None and total_rem <= 0:
                raise DeadlineExceeded(
                    f"total wait budget ({wait_seconds:g}s) expired during cf process launch"
                )
            cmd_rem = cmd_deadline - time.monotonic()
            if cmd_rem <= 0:
                raise VerifyError(
                    f"cf workers deployments list timed out after {cf_timeout:g}s during launch"
                )
            comm_timeout = cmd_rem if total_rem is None else min(cmd_rem, total_rem)
            stdout, stderr = proc.communicate(timeout=comm_timeout)
        except subprocess.TimeoutExpired as exc:
            terminate_process_group(proc)
            if deadline is not None and (remaining_budget() or 0.0) <= 0:
                raise DeadlineExceeded(
                    f"cf workers deployments list exceeded total wait budget ({wait_seconds:g}s)"
                ) from exc
            if deadline is not None:
                raise VerifyError(
                    f"cf workers deployments list timed out after {cf_timeout:g}s"
                ) from exc
            fail(f"cf workers deployments list timed out after {cf_timeout:g}s")
        except BaseException:
            terminate_process_group(proc)
            raise
        else:
            terminate_process_group(proc)
    assert_within_deadline("cf workers deployments list")
    if proc.returncode != 0:
        fail(f"cf workers deployments list failed (exit {proc.returncode}): {stderr.strip()}")
    try:
        data = json.loads(stdout)
    except json.JSONDecodeError as exc:
        fail(f"Could not parse cf workers deployments list JSON: {exc}")
    deployments = data.get("deployments") if isinstance(data, dict) else None
    if not deployments:
        fail(f"No deployments returned for worker {worker_name}")
    active = deployments[0]
    versions = active.get("versions") or []
    if len(versions) != 1 or versions[0].get("version_id") != expected_version or versions[0].get("percentage") != 100:
        fail(f"Active deployment versions mismatch: expected 100% on {expected_version}, got {versions!r}")


# Outer real-time watchdog for HTTP / sleep work (suspended around subprocess
# creation and teardown so SIGALRM never interrupts process-group cleanup).
old_alarm_handler = None
if deadline is not None and hasattr(signal, "SIGALRM") and hasattr(signal, "setitimer"):
    def _on_alarm(signum, frame):
        raise DeadlineExceeded(f"total wait budget ({wait_seconds:g}s) expired")
    old_alarm_handler = signal.signal(signal.SIGALRM, _on_alarm)
    _arm_watchdog()

try:
    # Parse independent expected SHA256SUMS manifest as the sole source of truth.
    expected_bytes = expected_sums_path.read_bytes()
    entries = []
    for line in expected_bytes.decode("utf-8").splitlines():
        if not line.strip():
            continue
        try:
            digest, rel = line.split("  ", 1)
        except ValueError:
            fail(f"Malformed SHA256SUMS line in {expected_sums_path}: {line!r}")
        entries.append((digest, rel))

    if not entries:
        fail(f"Expected SHA256SUMS is empty: {expected_sums_path}")

    expected_map = {rel: digest for digest, rel in entries}
    if "index.html" not in expected_map:
        fail(f"Expected SHA256SUMS missing index.html entry: {expected_sums_path}")

    # 0. Control-plane check fails fast on version/traffic mismatch.
    if expected_version:
        check_expected_version()
        print(f"[ok] Active Cloudflare deployment routes 100% to expected version {expected_version}")

    def verify_edge_once():
        assert_within_deadline("start of edge pass")
        logs = []
        # 1. Verify HTTP -> HTTPS redirect on the root domain (standard port 443 only).
        if parsed.port is None:
            conn_timeout = require_budget(f"HEAD http://{host}/", 15.0)
            conn = http.client.HTTPConnection(host, 80, timeout=conn_timeout)
            try:
                conn.request("HEAD", "/", headers={"Host": host, "User-Agent": "DeskPane-Deploy-Verify/1.0"})
                resp = conn.getresponse()
                loc = resp.getheader("Location") or ""
                assert_within_deadline(f"HEAD http://{host}/")
                if resp.status not in (301, 302, 307, 308) or not loc.startswith(f"https://{host}"):
                    fail(f"Expected HTTP->HTTPS redirect for http://{host}/, got status={resp.status} location={loc!r}")
                logs.append(f"[ok] HTTP -> HTTPS redirect: {resp.status} -> {loc}")
            finally:
                conn.close()

        # 2. Verify root page (/) HTTPS response, headers, cache policy, and EXACT bytes.
        status_root, headers_root, root_body = fetch(f"{base_url}/")
        if status_root != 200:
            fail(f"GET {base_url}/ returned HTTP {status_root}")

        ct = headers_root.get("content-type", "")
        if "text/html" not in ct.lower():
            fail(f"Unexpected Content-Type for /: {ct!r}")

        check_unversioned_cache(headers_root, "/")
        check_security_headers(headers_root, "/")

        root_digest = hashlib.sha256(root_body).hexdigest()
        if root_digest != expected_map["index.html"]:
            fail(
                f"Root page / SHA-256 mismatch against expected index.html: "
                f"expected {expected_map['index.html']}, got {root_digest}"
            )

        root_text = root_body.decode("utf-8")
        if "RELAYS" in root_text or "Content-Security-Policy" not in root_text:
            fail("Root page / content check failed")
        logs.append(f"[ok] HTTPS root page /: 200, exact bytes + headers + cache policy verified ({headers_root.get('cache-control')})")

        # 3. Verify /SHA256SUMS matches independent manifest AND has no-cache + security headers.
        status_sums, headers_sums, sums_body = fetch(f"{base_url}/SHA256SUMS")
        if status_sums != 200:
            fail(f"GET {base_url}/SHA256SUMS returned HTTP {status_sums}")
        check_unversioned_cache(headers_sums, "/SHA256SUMS")
        check_security_headers(headers_sums, "/SHA256SUMS")
        if sums_body != expected_bytes:
            fail(f"Live /SHA256SUMS does not match independent manifest {expected_sums_path}")
        logs.append(f"[ok] Live /SHA256SUMS matches {expected_sums_path} (Cache-Control: {headers_sums.get('cache-control')})")

        # 4. Verify every file listed in the independent expected manifest.
        expected_mimes = {
            ".html": "text/html",
            ".js": "javascript",
            ".css": "text/css",
            ".wasm": "application/wasm",
            ".svg": "image/svg+xml",
            ".png": "image/png",
            ".webmanifest": "manifest+json",
        }

        wasm_checked = 0
        immutable_checked = 0
        for expected_digest, rel in entries:
            if rel == "index.html":
                # With Cloudflare htmlHandling="auto-trailing-slash", /index.html
                # canonicalizes to / (307). Verify its redirect/cache policy too (root
                # bytes were already verified above).
                st_idx, hdrs_idx, body_idx = fetch(f"{base_url}/index.html")
                if st_idx in (301, 302, 307, 308):
                    loc = hdrs_idx.get("location", "")
                    if loc not in ("/", f"{base_url}/"):
                        fail(f"Unexpected redirect target for /index.html: {loc!r}")
                    check_unversioned_cache(hdrs_idx, "/index.html")
                    check_security_headers(hdrs_idx, "/index.html")
                    continue
                if st_idx != 200:
                    fail(f"GET {base_url}/index.html returned HTTP {st_idx}")
                st, hdrs, body = st_idx, hdrs_idx, body_idx
            else:
                st, hdrs, body = fetch(f"{base_url}/{rel}")
                if st != 200:
                    fail(f"GET {base_url}/{rel} returned HTTP {st}")

            actual_digest = hashlib.sha256(body).hexdigest()
            if actual_digest != expected_digest:
                fail(f"SHA-256 mismatch for {rel}: expected {expected_digest}, got {actual_digest}")

            suffix = pathlib.Path(rel).suffix.lower()
            if suffix in expected_mimes:
                mime = hdrs.get("content-type", "").lower()
                if expected_mimes[suffix] not in mime:
                    fail(f"Unexpected Content-Type for {rel}: {mime!r} (expected {expected_mimes[suffix]!r})")
                if suffix == ".wasm":
                    wasm_checked += 1

            if rel.startswith("assets-"):
                asset_cc = hdrs.get("cache-control", "").lower()
                if "immutable" not in asset_cc or "max-age=31536000" not in asset_cc or "no-cache" in asset_cc:
                    fail(f"Unexpected Cache-Control for versioned asset {rel}: {asset_cc!r}")
                immutable_checked += 1
            else:
                check_unversioned_cache(hdrs, f"/{rel}")

            if hdrs.get("x-content-type-options", "").lower() != "nosniff":
                fail(f"Missing X-Content-Type-Options: nosniff on {rel}")

        if wasm_checked == 0:
            fail("No .wasm file verified in expected SHA256SUMS")
        if immutable_checked == 0:
            fail("No versioned /assets-* files verified in expected SHA256SUMS")

        logs.append(f"[ok] Verified {len(entries)} files (SHA-256 + MIME + Cache-Control; {wasm_checked} wasm, {immutable_checked} immutable assets)")

        # 5. Verify excluded / non-public paths return 404.
        for blocked in ("/serve.py", "/README.txt", "/test-pattern.html", "/test-pattern.js", "/_headers"):
            st, _, _ = fetch(f"{base_url}{blocked}")
            if st != 404:
                fail(f"Expected 404 for excluded path {blocked}, got HTTP {st}")

        logs.append("[ok] Excluded paths return 404")
        assert_within_deadline("completion of edge pass")
        return logs

    attempt = 0
    while True:
        assert_within_deadline(f"attempt {attempt + 1}")
        attempt += 1
        try:
            logs = verify_edge_once()
            # Always reconfirm target version still holds 100% traffic after the
            # full edge pass completes (covers first-pass, retried, and wait=0 runs).
            if expected_version:
                check_expected_version()
            assert_within_deadline("final verification check")
            for line in logs:
                print(line)
            break
        except DeadlineExceeded:
            raise
        except (VerifyError, urllib.error.URLError, TimeoutError, OSError) as exc:
            if deadline is None:
                raise SystemExit(f"VERIFY FAILED: {exc}")
            rem = remaining_budget()
            if rem is None or rem <= retry_interval:
                raise SystemExit(
                    f"VERIFY FAILED: {exc} (total wait budget {wait_seconds:g}s exhausted after {attempt} attempt(s); "
                    f"{max(0.0, rem or 0.0):.2f}s remaining < retry interval {retry_interval:g}s)"
                )
            print(f"[retry {attempt}] Edge propagation pending ({exc}); retrying in {retry_interval:g}s ({rem:.2f}s left)...", file=sys.stderr)
            time.sleep(retry_interval)
            assert_within_deadline(f"retry backoff after attempt {attempt}")
except DeadlineExceeded as exc:
    raise SystemExit(f"VERIFY FAILED: {exc}")
except VerifyError as exc:
    raise SystemExit(f"VERIFY FAILED: {exc}")
finally:
    if deadline is not None and hasattr(signal, "setitimer"):
        signal.setitimer(signal.ITIMER_REAL, 0)
        if old_alarm_handler is not None:
            signal.signal(signal.SIGALRM, old_alarm_handler)
PY
