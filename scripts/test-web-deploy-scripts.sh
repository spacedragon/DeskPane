#!/bin/bash
# Reproducible positive and negative (counterexample) self-tests for Cloudflare
# staging, live verification, rollback checks, and workflow concurrency isolation.
#
#   scripts/test-web-deploy-scripts.sh
set -euo pipefail
cd "$(dirname "$0")/.."

python3 - <<'PY'
import hashlib
import http.server
import json
import os
import pathlib
import re
import shutil
import ssl
import subprocess
import tempfile
import threading

ROOT = pathlib.Path.cwd()


def run(cmd, *, env=None):
    return subprocess.run(cmd, cwd=str(ROOT), env=env, capture_output=True, text=True, check=False)


def assert_pass(proc, label):
    if proc.returncode != 0:
        raise SystemExit(f"FAIL [{label}] expected exit 0, got {proc.returncode}\nSTDOUT:\n{proc.stdout}\nSTDERR:\n{proc.stderr}")
    print(f"[ok] {label}")


def assert_fail(proc, expected_substr, label):
    if proc.returncode == 0:
        raise SystemExit(f"FAIL [{label}] expected non-zero exit, got 0\nSTDOUT:\n{proc.stdout}")
    combined = proc.stdout + "\n" + proc.stderr
    if expected_substr.lower() not in combined.lower():
        raise SystemExit(f"FAIL [{label}] missing {expected_substr!r} in output:\n{combined}")
    print(f"[ok] {label} (rejected as expected)")


# 1. Verify workflow concurrency isolates dry-run from production main deploys,
# including the sequence: main push A active, main push B pending, manual dry-run C triggered.
wf_text = (ROOT / ".github/workflows/deploy-web.yml").read_text(encoding="utf-8")
m_group = re.search(r"concurrency:\n\s+group:\s*>-\n((?:\s+.*\n)+?)\s+cancel-in-progress:\s*(.*)", wf_text)
if not m_group:
    raise SystemExit("FAIL [workflow-concurrency] could not parse concurrency block in deploy-web.yml")
group_expr = " ".join(line.strip() for line in m_group.group(1).splitlines())
cancel_expr = m_group.group(2).strip()
for token in ("dry-run", "production", "inputs.dry_run", "refs/heads/main"):
    if token not in group_expr:
        raise SystemExit(f"FAIL [workflow-concurrency] concurrency group missing {token!r}: {group_expr}")
if "inputs.dry_run" not in cancel_expr or "refs/heads/main" not in cancel_expr:
    raise SystemExit(f"FAIL [workflow-concurrency] cancel-in-progress does not protect main prod deploys: {cancel_expr}")


def eval_concurrency(event_name: str, ref: str, dry_run: bool):
    is_dry_run = event_name == "workflow_dispatch" and dry_run
    is_main_prod = ref == "refs/heads/main" and (event_name == "push" or (event_name == "workflow_dispatch" and not dry_run))
    bucket = "dry-run" if is_dry_run else ("production" if is_main_prod else "pr")
    return f"deploy-web-{bucket}-{ref}", (not is_main_prod)


group_a, cancel_a = eval_concurrency("push", "refs/heads/main", False)
group_b, cancel_b = eval_concurrency("push", "refs/heads/main", False)
group_c, cancel_c = eval_concurrency("workflow_dispatch", "refs/heads/main", True)
if group_a != group_b or cancel_a or cancel_b:
    raise SystemExit(f"FAIL [workflow-concurrency] main pushes must share non-canceling prod group: {group_a}/{cancel_a}, {group_b}/{cancel_b}")
if group_c == group_b:
    raise SystemExit(f"FAIL [workflow-concurrency] manual dry-run on main must not share group with queued push B: {group_c}")
if not cancel_c:
    raise SystemExit("FAIL [workflow-concurrency] dry-run group should allow canceling superseded dry-runs")
print(f"[ok] workflow concurrency isolates dry-run ({group_c}) from queued main push B ({group_b}, cancel={cancel_b})")

# 1b. Verify committed baseline manifests (19daba9 & 0f0ae9b) are well-formed
# and contain only public staged web assets (no offline-only files).
for baseline_rel in (
    "deploy/cloudflare/initial-baseline-19daba9.SHA256SUMS",
    "deploy/cloudflare/release-baseline-0f0ae9b.SHA256SUMS",
):
    baseline_path = ROOT / baseline_rel
    if not baseline_path.is_file():
        raise SystemExit(f"FAIL [baseline] missing {baseline_path}")
    baseline_lines = [line for line in baseline_path.read_text(encoding="utf-8").splitlines() if line.strip()]
    baseline_files = []
    for line in baseline_lines:
        parts = line.split("  ", 1)
        if len(parts) != 2 or not re.fullmatch(r"[0-9a-f]{64}", parts[0]):
            raise SystemExit(f"FAIL [baseline] malformed line in {baseline_rel}: {line!r}")
        baseline_files.append(parts[1])
    for req in ("index.html", "manifest.webmanifest"):
        if req not in baseline_files:
            raise SystemExit(f"FAIL [baseline] {baseline_rel} missing required entry: {req}")
    if not any(f.endswith(".wasm") for f in baseline_files):
        raise SystemExit(f"FAIL [baseline] {baseline_rel} missing .wasm entry")
    for forbidden in ("serve.py", "README.txt", "test-pattern.html", "test-pattern.js", "_headers"):
        if forbidden in baseline_files:
            raise SystemExit(f"FAIL [baseline] {baseline_rel} contains excluded file: {forbidden}")
    print(f"[ok] committed baseline manifest verified: {baseline_rel} ({len(baseline_files)} public files, no offline files)")

with tempfile.TemporaryDirectory(prefix="deskpane-cf-test-") as td:
    tmp = pathlib.Path(td)

    # Helper to create a synthetic packaged DeskPane-Web directory.
    def make_pkg(name: str, *, relays_replaced=True, include_wasm=True, extra_asset_file=None):
        pkg = tmp / name
        assets = pkg / "assets-0123456789ab"
        (assets / "js" / "wasm").mkdir(parents=True)
        csp = "https://*.relay.n0.iroh.link" if relays_replaced else "RELAYS"
        (pkg / "index.html").write_text(
            f'<!doctype html><meta http-equiv="Content-Security-Policy" content="connect-src \'self\' {csp}">'
            '<link rel="manifest" href="manifest.webmanifest">'
            '<link rel="stylesheet" href="assets-0123456789ab/app.css">'
            '<script type="module" src="assets-0123456789ab/js/main.js"></script>',
            encoding="utf-8",
        )
        (pkg / "manifest.webmanifest").write_text(
            json.dumps({"name": "DeskPane", "icons": [{"src": "assets-0123456789ab/icon.svg"}]}),
            encoding="utf-8",
        )
        (assets / "app.css").write_text("body{}\n", encoding="utf-8")
        (assets / "icon.svg").write_text("<svg/>\n", encoding="utf-8")
        (assets / "js" / "main.js").write_text("export const ok = true;\n", encoding="utf-8")
        if include_wasm:
            (assets / "js" / "wasm" / "deskpane_web_bg.wasm").write_bytes(b"\x00asm\x01\x00\x00\x00")
        if extra_asset_file:
            (assets / extra_asset_file).write_text("secret=1\n", encoding="utf-8")
        (pkg / "LICENSE").write_text("license\n", encoding="utf-8")
        (pkg / "THIRD-PARTY-NOTICES.txt").write_text("notices\n", encoding="utf-8")
        (pkg / "serve.py").write_text("# local only\n", encoding="utf-8")
        (pkg / "README.txt").write_text("zip readme\n", encoding="utf-8")
        (pkg / "test-pattern.html").write_text("<html>test</html>\n", encoding="utf-8")
        (pkg / "test-pattern.js").write_text("console.log('test');\n", encoding="utf-8")
        return pkg

    # 2. Staging positive & negative tests.
    good_pkg = make_pkg("pkg-good")
    staged_good = tmp / "site-good"
    assert_pass(run(["scripts/stage-web-cloudflare.sh", str(good_pkg), str(staged_good)]), "stage valid bundle")
    for excluded in ("serve.py", "README.txt", "test-pattern.html", "test-pattern.js"):
        if (staged_good / excluded).exists():
            raise SystemExit(f"FAIL [stage valid bundle] excluded file leaked: {excluded}")

    assert_fail(
        run(["scripts/stage-web-cloudflare.sh", str(make_pkg("pkg-relays", relays_replaced=False)), str(tmp / "s1")]),
        "RELAYS",
        "stage rejects unreplaced RELAYS",
    )
    assert_fail(
        run(["scripts/stage-web-cloudflare.sh", str(make_pkg("pkg-nowasm", include_wasm=False)), str(tmp / "s2")]),
        ".wasm",
        "stage rejects missing .wasm",
    )
    assert_fail(
        run(["scripts/stage-web-cloudflare.sh", str(make_pkg("pkg-log", extra_asset_file="debug.log")), str(tmp / "s3")]),
        "disallowed file",
        "stage rejects leaked .log file",
    )

    # 3. Local HTTPS server for verify-web-deploy.sh positive & counterexample tests.
    cert_pem = tmp / "cert.pem"
    key_pem = tmp / "key.pem"
    assert_pass(
        run([
            "openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes",
            "-keyout", str(key_pem), "-out", str(cert_pem), "-days", "1",
            "-subj", "/CN=127.0.0.1", "-addext", "subjectAltName=IP:127.0.0.1",
        ]),
        "generate ephemeral TLS cert for local verify test",
    )

    state = {
        "site": staged_good,
        "tamper_root": False,
        "stale_root_with_200_index": False,
        "sums_cache_override": None,
        "bad_wasm_mime": False,
        "expose_serve_py": False,
        "transient_asset_404s": 0,
        "tamper_js_digest": False,
    }

    mimes = {
        ".html": "text/html",
        ".js": "text/javascript",
        ".css": "text/css",
        ".wasm": "application/wasm",
        ".svg": "image/svg+xml",
        ".png": "image/png",
        ".webmanifest": "application/manifest+json",
    }

    class MockCFHandler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def _send_sec_headers(self):
            self.send_header("X-Content-Type-Options", "nosniff")
            self.send_header("X-Frame-Options", "DENY")
            self.send_header("Referrer-Policy", "no-referrer")
            self.send_header("Content-Security-Policy", "frame-ancestors 'none'")

        def do_GET(self):
            site = state["site"]
            if self.path == "/index.html" and not state["stale_root_with_200_index"]:
                self.send_response(307)
                self.send_header("Location", "/")
                self.send_header("Cache-Control", "no-cache")
                self._send_sec_headers()
                self.end_headers()
                return
            if self.path == "/serve.py" and state["expose_serve_py"]:
                self.send_response(200)
                self.send_header("Content-Type", "text/plain")
                self.send_header("Cache-Control", "no-cache")
                self._send_sec_headers()
                self.end_headers()
                self.wfile.write(b"leaked")
                return
            if self.path == "/_headers":
                self.send_response(404)
                self.end_headers()
                return
            rel = "index.html" if self.path == "/" else self.path.lstrip("/")
            if rel.startswith("assets-") and state["transient_asset_404s"] > 0:
                state["transient_asset_404s"] -= 1
                self.send_response(404)
                self.end_headers()
                return
            target = site / rel
            if not target.is_file():
                self.send_response(404)
                self.end_headers()
                return
            body = target.read_bytes()
            if self.path == "/" and state["tamper_root"]:
                body += b"<script src='https://evil.example/x.js'></script>"
            elif self.path == "/" and state["stale_root_with_200_index"]:
                # Stale root page that still has valid CSP marker and headers,
                # while /index.html returns 200 with current bytes.
                body = body.replace(b"assets-0123456789ab", b"assets-stale0000000")
            elif target.suffix.lower() == ".js" and state["tamper_js_digest"]:
                body += b"\n// tampered\n"
            mime = mimes.get(target.suffix.lower(), "text/plain")
            if target.suffix.lower() == ".wasm" and state["bad_wasm_mime"]:
                mime = "application/octet-stream"
            if rel.startswith("assets-"):
                cc = "public, max-age=31536000, immutable"
            elif rel == "SHA256SUMS" and state["sums_cache_override"]:
                cc = state["sums_cache_override"]
            else:
                cc = "no-cache"
            self.send_response(200)
            self.send_header("Content-Type", mime)
            self.send_header("Cache-Control", cc)
            self._send_sec_headers()
            self.end_headers()
            self.wfile.write(body)

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), MockCFHandler)
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    ctx.load_cert_chain(certfile=str(cert_pem), keyfile=str(key_pem))
    server.socket = ctx.wrap_socket(server.socket, server_side=True)
    port = server.server_address[1]
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    base = f"https://127.0.0.1:{port}"

    # Create mock `npx` binary in a temp bin dir to test --expected-version matching,
    # mismatch, and partial traffic splits.
    mock_bin = tmp / "bin"
    mock_bin.mkdir()
    deployments_json_file = tmp / "deployments.json"
    deployments_json_file.write_text(
        json.dumps({"deployments": [{"versions": [{"version_id": "11111111-1111-4111-8111-111111111111", "percentage": 100}]}]}),
        encoding="utf-8",
    )
    mock_npx = mock_bin / "npx"
    mock_npx.write_text(
        f"""#!/bin/sh
cat "{deployments_json_file}"
""",
        encoding="utf-8",
    )
    mock_npx.chmod(0o755)
    mock_env = dict(os.environ, PATH=f"{mock_bin}:{os.environ['PATH']}")

    try:
        # Positive: clean site + independent manifest + matching version ID.
        assert_pass(
            run(
                [
                    "scripts/verify-web-deploy.sh", base, str(staged_good / "SHA256SUMS"),
                    "--expected-version", "11111111-1111-4111-8111-111111111111",
                    "--ca-bundle", str(cert_pem),
                ],
                env=mock_env,
            ),
            "verify passes clean site with independent manifest and expected version ID",
        )

        # Counterexample 1: omitting expected SHA256SUMS must fail (never trust live manifest).
        assert_fail(
            run(["scripts/verify-web-deploy.sh", base]),
            "without an independent expected SHA256SUMS",
            "verify rejects missing independent manifest",
        )

        # Counterexample 2: failed rollback (live site serves version B self-consistently,
        # but operator expects version A's independent manifest).
        alt_pkg = make_pkg("pkg-v2")
        (alt_pkg / "assets-0123456789ab" / "app.css").write_text("body{color:red}\n", encoding="utf-8")
        staged_v2 = tmp / "site-v2"
        assert_pass(run(["scripts/stage-web-cloudflare.sh", str(alt_pkg), str(staged_v2)]), "stage v2 bundle for rollback counterexample")
        state["site"] = staged_v2
        assert_fail(
            run(["scripts/verify-web-deploy.sh", base, str(staged_good / "SHA256SUMS"), "--ca-bundle", str(cert_pem)]),
            "does not match independent manifest",
            "verify catches failed rollback when live serves different self-consistent version",
        )
        state["site"] = staged_good

        # Counterexample 2b (r5070946573): pre-workflow rollback path with NO prior
        # workflow artifact — raw offline package SHA256SUMS (which includes
        # serve.py/README.txt/test-pattern.*) must fail, whereas staging the old
        # package with stage-web-cloudflare.sh produces a valid independent manifest
        # that passes for the old release and fails when a different release is live.
        raw_offline_sums = tmp / "offline-SHA256SUMS"
        raw_entries = [
            f"{hashlib.sha256(p.read_bytes()).hexdigest()}  {p.relative_to(good_pkg).as_posix()}\n"
            for p in sorted(p for p in good_pkg.rglob("*") if p.is_file())
        ]
        raw_offline_sums.write_text("".join(raw_entries), encoding="utf-8")
        assert_fail(
            run(["scripts/verify-web-deploy.sh", base, str(raw_offline_sums), "--ca-bundle", str(cert_pem)]),
            "does not match independent manifest",
            "verify rejects raw offline package SHA256SUMS containing excluded files",
        )
        restaged_old = tmp / "restaged-old"
        assert_pass(
            run(["scripts/stage-web-cloudflare.sh", str(good_pkg), str(restaged_old)]),
            "re-stage pre-workflow package without prior CI artifact",
        )
        assert_pass(
            run(
                [
                    "scripts/verify-web-deploy.sh", base, str(restaged_old / "SHA256SUMS"),
                    "--expected-version", "11111111-1111-4111-8111-111111111111",
                    "--ca-bundle", str(cert_pem),
                ],
                env=mock_env,
            ),
            "verify passes old release using re-staged manifest with no prior CI artifact",
        )
        state["site"] = staged_v2
        assert_fail(
            run(
                [
                    "scripts/verify-web-deploy.sh", base, str(restaged_old / "SHA256SUMS"),
                    "--expected-version", "11111111-1111-4111-8111-111111111111",
                    "--ca-bundle", str(cert_pem),
                ],
                env=mock_env,
            ),
            "does not match independent manifest",
            "verify rejects different live release against re-staged old manifest",
        )
        state["site"] = staged_good

        # Counterexample 3a: tampered root / bytes (e.g. edge-injected beacon script).
        state["tamper_root"] = True
        assert_fail(
            run(["scripts/verify-web-deploy.sh", base, str(staged_good / "SHA256SUMS"), "--ca-bundle", str(cert_pem)]),
            "Root page / SHA-256 mismatch",
            "verify catches tampered root page bytes",
        )
        state["tamper_root"] = False

        # Counterexample 3b (r5070901918): stale / with valid CSP/headers while /index.html returns 200 current.
        state["stale_root_with_200_index"] = True
        assert_fail(
            run(["scripts/verify-web-deploy.sh", base, str(staged_good / "SHA256SUMS"), "--ca-bundle", str(cert_pem)]),
            "Root page / SHA-256 mismatch",
            "verify catches stale / even when /index.html returns 200 current",
        )
        state["stale_root_with_200_index"] = False

        # Counterexample 4a (r5070901912): /SHA256SUMS served cacheable (max-age=300) with correct bytes.
        state["sums_cache_override"] = "public, max-age=300"
        assert_fail(
            run(["scripts/verify-web-deploy.sh", base, str(staged_good / "SHA256SUMS"), "--ca-bundle", str(cert_pem)]),
            "Cache-Control for unversioned resource /SHA256SUMS",
            "verify catches cacheable max-age=300 /SHA256SUMS",
        )

        # Counterexample 4b: /SHA256SUMS served immutable with correct bytes.
        state["sums_cache_override"] = "public, max-age=31536000, immutable"
        assert_fail(
            run(["scripts/verify-web-deploy.sh", base, str(staged_good / "SHA256SUMS"), "--ca-bundle", str(cert_pem)]),
            "Cache-Control for unversioned resource /SHA256SUMS",
            "verify catches immutable /SHA256SUMS",
        )
        state["sums_cache_override"] = None

        # Counterexample 5: wrong WASM MIME type.
        state["bad_wasm_mime"] = True
        assert_fail(
            run(["scripts/verify-web-deploy.sh", base, str(staged_good / "SHA256SUMS"), "--ca-bundle", str(cert_pem)]),
            "application/wasm",
            "verify catches wrong WASM MIME type",
        )
        state["bad_wasm_mime"] = False

        # Counterexample 6: excluded serve.py accidentally published.
        state["expose_serve_py"] = True
        assert_fail(
            run(["scripts/verify-web-deploy.sh", base, str(staged_good / "SHA256SUMS"), "--ca-bundle", str(cert_pem)]),
            "excluded path /serve.py",
            "verify catches exposed excluded file /serve.py",
        )
        state["expose_serve_py"] = False

        # Counterexample 7a (r5070901908): Cloudflare active deployment version ID mismatches rollback target.
        assert_fail(
            run(
                [
                    "scripts/verify-web-deploy.sh", base, str(staged_good / "SHA256SUMS"),
                    "--expected-version", "22222222-2222-4222-8222-222222222222",
                    "--ca-bundle", str(cert_pem),
                ],
                env=mock_env,
            ),
            "Active deployment versions mismatch",
            "verify catches mismatched active Cloudflare deployment version ID",
        )

        # Counterexample 7b (r5070901908): traffic split (not 100% on target version) must fail rollback check.
        deployments_json_file.write_text(
            json.dumps({
                "deployments": [{
                    "versions": [
                        {"version_id": "11111111-1111-4111-8111-111111111111", "percentage": 50},
                        {"version_id": "22222222-2222-4222-8222-222222222222", "percentage": 50},
                    ]
                }]
            }),
            encoding="utf-8",
        )
        assert_fail(
            run(
                [
                    "scripts/verify-web-deploy.sh", base, str(staged_good / "SHA256SUMS"),
                    "--expected-version", "11111111-1111-4111-8111-111111111111",
                    "--ca-bundle", str(cert_pem),
                ],
                env=mock_env,
            ),
            "Active deployment versions mismatch",
            "verify catches traffic split (<100% on rollback target version)",
        )

        # Positive 8: bounded propagation retry (--wait-seconds) rides out transient
        # edge 404s right after version promotion while still enforcing expected
        # version, 100% traffic, and full byte-for-byte checks.
        deployments_json_file.write_text(
            json.dumps({"deployments": [{"versions": [{"version_id": "11111111-1111-4111-8111-111111111111", "percentage": 100}]}]}),
            encoding="utf-8",
        )
        state["transient_asset_404s"] = 2
        assert_pass(
            run(
                [
                    "scripts/verify-web-deploy.sh", base, str(staged_good / "SHA256SUMS"),
                    "--expected-version", "11111111-1111-4111-8111-111111111111",
                    "--wait-seconds", "5", "--retry-interval", "0.2",
                    "--ca-bundle", str(cert_pem),
                ],
                env=mock_env,
            ),
            "verify succeeds after transient edge propagation 404s with --wait-seconds + --expected-version",
        )

        # Counterexample 8a: persistent 404 (missing deployed file or wrong path) still fails.
        state["transient_asset_404s"] = 9999
        assert_fail(
            run(
                [
                    "scripts/verify-web-deploy.sh", base, str(staged_good / "SHA256SUMS"),
                    "--expected-version", "11111111-1111-4111-8111-111111111111",
                    "--wait-seconds", "0.6", "--retry-interval", "0.2",
                    "--ca-bundle", str(cert_pem),
                ],
                env=mock_env,
            ),
            "returned HTTP 404",
            "verify fails cleanly on persistent 404 past --wait-seconds",
        )
        state["transient_asset_404s"] = 0

        # Counterexample 8b: persistent old/different version still fails after --wait-seconds.
        state["site"] = staged_v2
        assert_fail(
            run(
                [
                    "scripts/verify-web-deploy.sh", base, str(staged_good / "SHA256SUMS"),
                    "--expected-version", "11111111-1111-4111-8111-111111111111",
                    "--wait-seconds", "0.6", "--retry-interval", "0.2",
                    "--ca-bundle", str(cert_pem),
                ],
                env=mock_env,
            ),
            "does not match independent manifest",
            "verify fails cleanly when old/different version persists past --wait-seconds",
        )
        state["site"] = staged_good

        # Counterexample 8c: persistent wrong file digest (tampered JS asset) still fails after --wait-seconds.
        state["tamper_js_digest"] = True
        assert_fail(
            run(
                [
                    "scripts/verify-web-deploy.sh", base, str(staged_good / "SHA256SUMS"),
                    "--expected-version", "11111111-1111-4111-8111-111111111111",
                    "--wait-seconds", "0.6", "--retry-interval", "0.2",
                    "--ca-bundle", str(cert_pem),
                ],
                env=mock_env,
            ),
            "SHA-256 mismatch",
            "verify fails cleanly on persistent wrong file digest past --wait-seconds",
        )
        state["tamper_js_digest"] = False
    finally:
        server.shutdown()
        server.server_close()

print("All Cloudflare deployment staging/verification self-tests passed.")
PY
