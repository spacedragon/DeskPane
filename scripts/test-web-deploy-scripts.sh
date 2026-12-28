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
import signal
import ssl
import subprocess
import sys
import tempfile
import threading
import time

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

# 1a. Verify deploy job step-gating matrix (r5071323026): live verification MUST
# run when promotion succeeded, version_id is non-empty, and job is not cancelled
# — even if prepare_rollback or archive_rollback failed — while preserving failure.
for required_snippet in (
    "id: prepare_rollback",
    "if: ${{ steps.cf_deploy.outcome == 'success' && steps.cf_deploy.outputs.version_id != '' }}",
    "id: archive_rollback",
    "if: ${{ steps.cf_deploy.outcome == 'success' && steps.cf_deploy.outputs.version_id != '' && steps.prepare_rollback.outcome == 'success' }}",
    "if: ${{ !cancelled() && steps.cf_deploy.outcome == 'success' && steps.cf_deploy.outputs.version_id != '' }}",
):
    if required_snippet not in wf_text:
        raise SystemExit(f"FAIL [workflow-gating] missing expected condition in deploy-web.yml: {required_snippet}")
if "continue-on-error" in wf_text:
    raise SystemExit("FAIL [workflow-gating] continue-on-error must not swallow archive or verification failures")


def eval_deploy_matrix(*, cancelled: bool, cf_deploy_outcome: str, version_id: str, prepare_fails: bool, archive_fails: bool, verify_fails: bool):
    job_failed = cf_deploy_outcome == "failure"
    # prepare_rollback uses implicit success() + explicit condition.
    prep_runs = (not cancelled) and (not job_failed) and (cf_deploy_outcome == "success") and (version_id != "")
    prep_outcome = ("failure" if prepare_fails else "success") if prep_runs else "skipped"
    if prep_outcome == "failure":
        job_failed = True
    # archive_rollback uses implicit success() + explicit condition.
    arch_runs = (not cancelled) and (not job_failed) and (cf_deploy_outcome == "success") and (version_id != "") and (prep_outcome == "success")
    arch_outcome = ("failure" if archive_fails else "success") if arch_runs else "skipped"
    if arch_outcome == "failure":
        job_failed = True
    # Verify live deployment uses explicit !cancelled(), overriding implicit success().
    verify_runs = (not cancelled) and (cf_deploy_outcome == "success") and (version_id != "")
    verify_outcome = ("failure" if verify_fails else "success") if verify_runs else "skipped"
    if verify_outcome == "failure":
        job_failed = True
    return prep_runs, arch_runs, verify_runs, (not job_failed and not cancelled)


matrix_cases = [
    ("all succeed", dict(cancelled=False, cf_deploy_outcome="success", version_id="v1", prepare_fails=False, archive_fails=False, verify_fails=False), (True, True, True, True)),
    ("prepare fails -> verify still runs & job fails", dict(cancelled=False, cf_deploy_outcome="success", version_id="v1", prepare_fails=True, archive_fails=False, verify_fails=False), (True, False, True, False)),
    ("archive fails -> verify still runs & job fails", dict(cancelled=False, cf_deploy_outcome="success", version_id="v1", prepare_fails=False, archive_fails=True, verify_fails=False), (True, True, True, False)),
    ("verify fails -> archive ran & job fails", dict(cancelled=False, cf_deploy_outcome="success", version_id="v1", prepare_fails=False, archive_fails=False, verify_fails=True), (True, True, True, False)),
    ("promotion fails -> archive & verify skipped", dict(cancelled=False, cf_deploy_outcome="failure", version_id="", prepare_fails=False, archive_fails=False, verify_fails=False), (False, False, False, False)),
    ("empty version_id -> archive & verify skipped", dict(cancelled=False, cf_deploy_outcome="success", version_id="", prepare_fails=False, archive_fails=False, verify_fails=False), (False, False, False, True)),
    ("cancelled -> archive & verify skipped", dict(cancelled=True, cf_deploy_outcome="success", version_id="v1", prepare_fails=False, archive_fails=False, verify_fails=False), (False, False, False, False)),
]
for label, kwargs, expected in matrix_cases:
    actual = eval_deploy_matrix(**kwargs)
    if actual != expected:
        raise SystemExit(f"FAIL [workflow-gating] {label}: expected {expected}, got {actual}")
print(f"[ok] deploy step-gating matrix verified ({len(matrix_cases)} cases: archive failures preserve job failure while still running live verification)")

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
        "root_delay": 0.0,
        "per_request_delay": 0.0,
        "root_attempts": 0,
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
            if self.path == "/":
                state["root_attempts"] += 1
                if state["root_delay"] > 0:
                    time.sleep(state["root_delay"])
            if state["per_request_delay"] > 0:
                time.sleep(state["per_request_delay"])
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
        # version, 100% traffic, exact attempt count, and full byte-for-byte checks.
        deployments_json_file.write_text(
            json.dumps({"deployments": [{"versions": [{"version_id": "11111111-1111-4111-8111-111111111111", "percentage": 100}]}]}),
            encoding="utf-8",
        )
        state["root_attempts"] = 0
        state["transient_asset_404s"] = 1
        t0 = time.monotonic()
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
            "verify succeeds after transient edge propagation 404 with --wait-seconds + --expected-version",
        )
        elapsed = time.monotonic() - t0
        if state["root_attempts"] != 2:
            raise SystemExit(f"FAIL [transient-retry] expected exactly 2 attempts, got {state['root_attempts']}")
        if elapsed > 2.5:
            raise SystemExit(f"FAIL [transient-retry] unexpected slow recovery: {elapsed:.2f}s")
        print(f"[ok] transient recovery completed in {elapsed:.2f}s across exactly {state['root_attempts']} attempts")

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

        # Counterexample 9a (r5071323033): failure near deadline must NOT sleep to
        # the deadline and start another full pass (exact attempt count == 1).
        state["root_attempts"] = 0
        state["root_delay"] = 0.45
        state["transient_asset_404s"] = 1
        t0 = time.monotonic()
        assert_fail(
            run([
                "scripts/verify-web-deploy.sh", base, str(staged_good / "SHA256SUMS"),
                "--wait-seconds", "0.8", "--retry-interval", "0.5",
                "--ca-bundle", str(cert_pem),
            ]),
            "exhausted after 1 attempt",
            "verify fails near deadline without sleeping into a second pass",
        )
        elapsed = time.monotonic() - t0
        if state["root_attempts"] != 1:
            raise SystemExit(f"FAIL [near-deadline] expected 1 attempt, got {state['root_attempts']}")
        if elapsed > 0.9:
            raise SystemExit(f"FAIL [near-deadline] overran deadline: {elapsed:.2f}s")
        state["root_delay"] = 0.0
        state["transient_asset_404s"] = 0
        print(f"[ok] near-deadline failure stopped at 1 attempt in {elapsed:.2f}s (< 0.8s budget)")

        # Counterexample 9b (r5071323033): slow single request finishing past
        # deadline (even with valid 200 bytes) must be rejected — never pass late.
        state["root_attempts"] = 0
        state["root_delay"] = 0.8
        t0 = time.monotonic()
        assert_fail(
            run([
                "scripts/verify-web-deploy.sh", base, str(staged_good / "SHA256SUMS"),
                "--wait-seconds", "0.4", "--retry-interval", "0.2",
                "--ca-bundle", str(cert_pem),
            ]),
            "total wait budget",
            "verify rejects slow single request finishing past deadline",
        )
        elapsed = time.monotonic() - t0
        if state["root_attempts"] != 1:
            raise SystemExit(f"FAIL [slow-single] expected 1 attempt, got {state['root_attempts']}")
        if elapsed > 0.9:
            raise SystemExit(f"FAIL [slow-single] slow request was not bounded by remaining budget: {elapsed:.2f}s")
        state["root_delay"] = 0.0
        print(f"[ok] slow single request aborted at deadline in {elapsed:.2f}s (1 attempt)")

        # Counterexample 9c: cumulative time across many individually-fast requests
        # exceeding total deadline must fail within budget (no late success).
        state["root_attempts"] = 0
        state["per_request_delay"] = 0.12
        t0 = time.monotonic()
        assert_fail(
            run([
                "scripts/verify-web-deploy.sh", base, str(staged_good / "SHA256SUMS"),
                "--wait-seconds", "0.55", "--retry-interval", "0.2",
                "--ca-bundle", str(cert_pem),
            ]),
            "total wait budget",
            "verify rejects cumulative multi-request overrun past total deadline",
        )
        elapsed = time.monotonic() - t0
        if state["root_attempts"] != 1:
            raise SystemExit(f"FAIL [cumulative-timeout] expected 1 attempt, got {state['root_attempts']}")
        if elapsed > 1.0:
            raise SystemExit(f"FAIL [cumulative-timeout] cumulative requests overran deadline: {elapsed:.2f}s")
        state["per_request_delay"] = 0.0
        print(f"[ok] cumulative multi-request timeout enforced in {elapsed:.2f}s (1 attempt)")

        # Positive 9d: default single-pass mode (--wait-seconds omitted / 0) still
        # succeeds cleanly even when a request takes > 0.4s, and fails immediately
        # in 1 attempt on error.
        state["root_attempts"] = 0
        state["root_delay"] = 0.25
        assert_pass(
            run(["scripts/verify-web-deploy.sh", base, str(staged_good / "SHA256SUMS"), "--ca-bundle", str(cert_pem)]),
            "default single-pass mode (wait=0) succeeds without artificial deadline",
        )
        if state["root_attempts"] != 1:
            raise SystemExit(f"FAIL [default-single-pass] expected 1 attempt, got {state['root_attempts']}")
        state["root_delay"] = 0.0

        # 10 (r5071393881): First-pass post-verification version/traffic recheck.
        # Uses a stateful mock `npx` sequence so call 1 (pre-check) sees 100% v1,
        # while call 2 (post-pass recheck) sees stable v1, swapped v2, or 50/50 split
        # with unchanged HTTP bytes.
        seq_bin = tmp / "seq-bin"
        seq_bin.mkdir()
        seq_file = tmp / "seq.json"
        seq_count_file = tmp / "seq_count.txt"
        seq_npx = seq_bin / "npx"
        seq_npx.write_text(
            f"""#!/usr/bin/env python3
import json, pathlib, sys
seq_path = pathlib.Path({str(seq_file)!r})
cnt_path = pathlib.Path({str(seq_count_file)!r})
items = json.loads(seq_path.read_text())
idx = int(cnt_path.read_text()) if cnt_path.exists() else 0
cnt_path.write_text(str(idx + 1))
item = items[min(idx, len(items) - 1)]
print(json.dumps(item))
""",
            encoding="utf-8",
        )
        seq_npx.chmod(0o755)
        seq_env = dict(os.environ, PATH=f"{seq_bin}:{os.environ['PATH']}")

        v1_100 = {"deployments": [{"versions": [{"version_id": "11111111-1111-4111-8111-111111111111", "percentage": 100}]}]}
        v2_100 = {"deployments": [{"versions": [{"version_id": "22222222-2222-4222-8222-222222222222", "percentage": 100}]}]}
        split_50 = {"deployments": [{"versions": [
            {"version_id": "11111111-1111-4111-8111-111111111111", "percentage": 50},
            {"version_id": "22222222-2222-4222-8222-222222222222", "percentage": 50},
        ]}]}

        # 10a: stable version on first pass (wait=0) -> passes and checks version twice.
        seq_file.write_text(json.dumps([v1_100, v1_100]), encoding="utf-8")
        seq_count_file.unlink(missing_ok=True)
        assert_pass(
            run(
                [
                    "scripts/verify-web-deploy.sh", base, str(staged_good / "SHA256SUMS"),
                    "--expected-version", "11111111-1111-4111-8111-111111111111",
                    "--ca-bundle", str(cert_pem),
                ],
                env=seq_env,
            ),
            "first-pass stable version succeeds and rechecks after full edge pass",
        )
        if int(seq_count_file.read_text()) != 2:
            raise SystemExit(f"FAIL [first-pass-stable] expected 2 version checks (pre+post), got {seq_count_file.read_text()}")

        # 10b: first-pass unchanged bytes, version swapped mid-pass (wait=0) -> MUST FAIL.
        seq_file.write_text(json.dumps([v1_100, v2_100]), encoding="utf-8")
        seq_count_file.unlink(missing_ok=True)
        assert_fail(
            run(
                [
                    "scripts/verify-web-deploy.sh", base, str(staged_good / "SHA256SUMS"),
                    "--expected-version", "11111111-1111-4111-8111-111111111111",
                    "--ca-bundle", str(cert_pem),
                ],
                env=seq_env,
            ),
            "Active deployment versions mismatch",
            "first-pass catches version swap with unchanged bytes (wait=0)",
        )
        if int(seq_count_file.read_text()) != 2:
            raise SystemExit(f"FAIL [first-pass-swap] expected 2 version checks, got {seq_count_file.read_text()}")

        # 10c: first-pass unchanged bytes, traffic split mid-pass (with --wait-seconds) -> MUST FAIL.
        seq_file.write_text(json.dumps([v1_100, split_50]), encoding="utf-8")
        seq_count_file.unlink(missing_ok=True)
        assert_fail(
            run(
                [
                    "scripts/verify-web-deploy.sh", base, str(staged_good / "SHA256SUMS"),
                    "--expected-version", "11111111-1111-4111-8111-111111111111",
                    "--wait-seconds", "0.6", "--retry-interval", "0.2",
                    "--ca-bundle", str(cert_pem),
                ],
                env=seq_env,
            ),
            "Active deployment versions mismatch",
            "first-pass catches mid-pass traffic split with unchanged bytes",
        )

        # 11 (r5071393879): Process-group cleanup on both total-budget timeout and
        # single-command timeout when launcher spawns a separate slow child process,
        # without disturbing unrelated sibling processes.
        pg_bin = tmp / "pg-bin"
        pg_bin.mkdir()
        child_pid_file = tmp / "child_pid.txt"
        child_tick_file = tmp / "child_ticks.txt"
        pg_mode_file = tmp / "pg_mode.txt"
        pg_call_file = tmp / "pg_calls.txt"
        pg_npx = pg_bin / "npx"
        pg_npx.write_text(
            f"""#!/usr/bin/env python3
import json, pathlib, subprocess, sys, time
mode = pathlib.Path({str(pg_mode_file)!r}).read_text().strip()
call_path = pathlib.Path({str(pg_call_file)!r})
call = int(call_path.read_text()) if call_path.exists() else 0
call_path.write_text(str(call + 1))
if mode == "slow_second" and call == 0:
    print(json.dumps({{"deployments": [{{"versions": [{{"version_id": "11111111-1111-4111-8111-111111111111", "percentage": 100}}]}}]}}))
    sys.exit(0)
child_code = (
    "import os, pathlib, time\\n"
    "pathlib.Path({str(child_pid_file)!r}).write_text(str(os.getpid()))\\n"
    "ticks = pathlib.Path({str(child_tick_file)!r})\\n"
    "for i in range(200):\\n"
    "    with ticks.open('a') as f: f.write(f'{{i}}\\\\n'); f.flush()\\n"
    "    time.sleep(0.05)\\n"
)
child = subprocess.Popen([sys.executable, "-c", child_code])
child.wait()
print(json.dumps({{"deployments": [{{"versions": [{{"version_id": "11111111-1111-4111-8111-111111111111", "percentage": 100}}]}}]}}))
""",
            encoding="utf-8",
        )
        pg_npx.chmod(0o755)
        pg_env = dict(os.environ, PATH=f"{pg_bin}:{os.environ['PATH']}")

        def assert_child_terminated(label: str):
            if not child_pid_file.exists():
                raise SystemExit(f"FAIL [{label}] mock launcher never spawned child process")
            cpid = int(child_pid_file.read_text().strip())
            t_clean = time.monotonic()
            # Child process group must already be dead after verify-web-deploy.sh exits.
            alive = True
            for _ in range(10):
                try:
                    os.kill(cpid, 0)
                    time.sleep(0.05)
                except ProcessLookupError:
                    alive = False
                    break
            clean_ms = (time.monotonic() - t_clean) * 1000.0
            if alive:
                try:
                    os.kill(cpid, 9)
                except ProcessLookupError:
                    pass
                raise SystemExit(f"FAIL [{label}] spawned child pid {cpid} kept running after timeout")
            ticks_before = child_tick_file.read_text() if child_tick_file.exists() else ""
            time.sleep(0.15)
            ticks_after = child_tick_file.read_text() if child_tick_file.exists() else ""
            if ticks_before != ticks_after:
                raise SystemExit(f"FAIL [{label}] child continued writing after timeout")
            print(f"[ok] {label}: child pid {cpid} terminated & reaped (cleanup check {clean_ms:.1f}ms, zero post-exit work)")

        # Start an unrelated sibling process in its own session to prove isolation.
        sibling = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(30)"], start_new_session=True)
        try:
            # 11a: Total-budget timeout kills launcher + slow child cleanly.
            pg_mode_file.write_text("slow_always", encoding="utf-8")
            pg_call_file.unlink(missing_ok=True)
            child_pid_file.unlink(missing_ok=True)
            child_tick_file.unlink(missing_ok=True)
            t0 = time.monotonic()
            assert_fail(
                run(
                    [
                        "scripts/verify-web-deploy.sh", base, str(staged_good / "SHA256SUMS"),
                        "--expected-version", "11111111-1111-4111-8111-111111111111",
                        "--wait-seconds", "0.5", "--retry-interval", "0.2", "--cf-timeout", "30",
                        "--ca-bundle", str(cert_pem),
                    ],
                    env=pg_env,
                ),
                "wait budget",
                "total-budget timeout terminates npx launcher and slow child",
            )
            elapsed = time.monotonic() - t0
            if elapsed > 1.5:
                raise SystemExit(f"FAIL [pg-total-budget] overran total budget: {elapsed:.2f}s")
            assert_child_terminated("pg-total-budget")

            # 11b: Single-command timeout (wait=0, --cf-timeout 0.4) kills launcher + slow child.
            pg_mode_file.write_text("slow_always", encoding="utf-8")
            pg_call_file.unlink(missing_ok=True)
            child_pid_file.unlink(missing_ok=True)
            child_tick_file.unlink(missing_ok=True)
            t0 = time.monotonic()
            assert_fail(
                run(
                    [
                        "scripts/verify-web-deploy.sh", base, str(staged_good / "SHA256SUMS"),
                        "--expected-version", "11111111-1111-4111-8111-111111111111",
                        "--cf-timeout", "0.4",
                        "--ca-bundle", str(cert_pem),
                    ],
                    env=pg_env,
                ),
                "timed out after 0.4s",
                "single-command timeout (wait=0) terminates npx launcher and slow child",
            )
            elapsed = time.monotonic() - t0
            if elapsed > 1.5:
                raise SystemExit(f"FAIL [pg-single-cmd] overran single-command timeout: {elapsed:.2f}s")
            assert_child_terminated("pg-single-cmd")

            # 11c: Post-pass recheck exceeding total deadline rejects late success & kills child.
            pg_mode_file.write_text("slow_second", encoding="utf-8")
            pg_call_file.unlink(missing_ok=True)
            child_pid_file.unlink(missing_ok=True)
            child_tick_file.unlink(missing_ok=True)
            t0 = time.monotonic()
            assert_fail(
                run(
                    [
                        "scripts/verify-web-deploy.sh", base, str(staged_good / "SHA256SUMS"),
                        "--expected-version", "11111111-1111-4111-8111-111111111111",
                        "--wait-seconds", "0.6", "--retry-interval", "0.2", "--cf-timeout", "30",
                        "--ca-bundle", str(cert_pem),
                    ],
                    env=pg_env,
                ),
                "wait budget",
                "post-pass recheck past deadline rejects late success and kills slow child",
            )
            elapsed = time.monotonic() - t0
            if elapsed > 1.5:
                raise SystemExit(f"FAIL [pg-post-recheck] overran total budget: {elapsed:.2f}s")
            assert_child_terminated("pg-post-recheck")

            # 11d (r5071456035): Overlapping timeouts — command timeout fires FIRST
            # (--cf-timeout 0.65) and total budget (--wait-seconds 0.8) expires RIGHT
            # INSIDE the 300ms SIGTERM grace wait while BOTH launcher and child
            # ignore SIGTERM. Watchdog must NOT interrupt SIGKILL + reap.
            overlap_bin = tmp / "overlap-bin"
            overlap_bin.mkdir()
            overlap_lpid = tmp / "overlap_lpid.txt"
            overlap_cpid = tmp / "overlap_cpid.txt"
            overlap_ticks = tmp / "overlap_ticks.txt"
            overlap_npx = overlap_bin / "npx"
            overlap_npx.write_text(
                f"""#!/bin/sh
trap '' TERM
echo $$ > "{overlap_lpid}"
{sys.executable} -c "
import os, pathlib, signal, time
signal.signal(signal.SIGTERM, signal.SIG_IGN)
pathlib.Path({str(overlap_cpid)!r}).write_text(str(os.getpid()))
ticks = pathlib.Path({str(overlap_ticks)!r})
for i in range(200):
    with ticks.open('a') as f: f.write(f'{{i}}\\n'); f.flush()
    time.sleep(0.05)
" &
wait
""",
                encoding="utf-8",
            )
            overlap_npx.chmod(0o755)
            overlap_env = dict(os.environ, PATH=f"{overlap_bin}:{os.environ['PATH']}")

            def assert_pids_dead(pids, ticks_path, label):
                for name, pid_path in pids:
                    if pid_path.exists():
                        pid = int(pid_path.read_text().strip())
                        try:
                            os.kill(pid, 0)
                            try:
                                os.kill(pid, 9)
                            except ProcessLookupError:
                                pass
                            raise SystemExit(f"FAIL [{label}] {name} pid {pid} survived timeout")
                        except ProcessLookupError:
                            pass
                before = ticks_path.read_text() if ticks_path.exists() else ""
                time.sleep(0.2)
                after = ticks_path.read_text() if ticks_path.exists() else ""
                if before != after:
                    raise SystemExit(f"FAIL [{label}] child heartbeat continued after exit ({len(before.splitlines())} -> {len(after.splitlines())})")
                print(f"[ok] {label}: launcher & TERM-ignoring child dead, zero post-exit heartbeats")

            assert_fail(
                run(
                    [
                        "scripts/verify-web-deploy.sh", base, str(staged_good / "SHA256SUMS"),
                        "--expected-version", "11111111-1111-4111-8111-111111111111",
                        "--wait-seconds", "0.8", "--retry-interval", "0.5", "--cf-timeout", "0.65",
                        "--ca-bundle", str(cert_pem),
                    ],
                    env=overlap_env,
                ),
                "wait budget",
                "overlapping cf-timeout + total deadline cleans up TERM-ignoring launcher & child",
            )
            if not overlap_lpid.exists() or not overlap_cpid.exists():
                raise SystemExit("FAIL [pg-overlap] mock launcher/child did not start before command timeout")
            assert_pids_dead([("launcher", overlap_lpid), ("child", overlap_cpid)], overlap_ticks, "pg-overlap")

            # 11e & 11f (r5071513575): Deterministic slow second Popen launch tests
            # using a test-only PYTHONPATH sitecustomize wrapper (zero production
            # hooks) so HTTP never expires early and we strictly assert:
            #   - 2nd launch actually occurred & wrote BOTH launcher and child PIDs
            #   - Complete budget exhaustion during 2nd Popen skips communicate()
            #     and triggers immediate process-group cleanup
            #   - Partial budget exhaustion during 2nd Popen caps communicate()
            #     by the updated post-Popen remainder (not pre-launch budget)
            #   - Both launcher & TERM-ignoring child are dead with zero post-exit ticks
            slow_inj = tmp / "slow-inj"
            slow_inj.mkdir()
            slow_trace = tmp / "slow_trace.jsonl"
            (slow_inj / "sitecustomize.py").write_text(
                f"""import json, os, pathlib, subprocess, time
_orig_popen = subprocess.Popen
_trace_path = pathlib.Path({str(slow_trace)!r})
_orig_killpg = os.killpg
_kill_events = []

def _tracked_killpg(pgid, sig):
    _kill_events.append({{"event": "killpg", "pgid": pgid, "sig": int(sig), "t": time.monotonic()}})
    with _trace_path.open("a") as f:
        f.write(json.dumps(_kill_events[-1]) + "\\n")
    return _orig_killpg(pgid, sig)

os.killpg = _tracked_killpg

class _SlowSecondPopen(_orig_popen):
    _n = 0
    def __init__(self, *args, **kwargs):
        _SlowSecondPopen._n += 1
        self._idx = _SlowSecondPopen._n
        t_start = time.monotonic()
        super().__init__(*args, **kwargs)
        delay = float(os.environ.get("TEST_SLOW_SECOND_DELAY", "0"))
        if self._idx == 2 and delay > 0:
            time.sleep(delay)
        with _trace_path.open("a") as f:
            f.write(json.dumps({{
                "event": "popen_done",
                "idx": self._idx,
                "pid": self.pid,
                "spawn_elapsed": time.monotonic() - t_start,
            }}) + "\\n")

    def communicate(self, input=None, timeout=None):
        with _trace_path.open("a") as f:
            f.write(json.dumps({{
                "event": "communicate",
                "idx": self._idx,
                "pid": self.pid,
                "timeout": timeout,
            }}) + "\\n")
        return super().communicate(input=input, timeout=timeout)

subprocess.Popen = _SlowSecondPopen
""",
                encoding="utf-8",
            )

            boundary_bin = tmp / "boundary-bin"
            boundary_bin.mkdir()
            boundary_call = tmp / "boundary_call.txt"
            boundary_npx = boundary_bin / "npx"
            boundary_npx.write_text(
                f"""#!/bin/sh
trap '' TERM
if [ ! -f "{boundary_call}" ]; then
  echo 1 > "{boundary_call}"
  printf '{{"deployments":[{{"versions":[{{"version_id":"11111111-1111-4111-8111-111111111111","percentage":100}}]}}]}}\\n'
  exit 0
fi
echo $$ > "{overlap_lpid}"
{sys.executable} -c "
import os, pathlib, signal, time
signal.signal(signal.SIGTERM, signal.SIG_IGN)
pathlib.Path({str(overlap_cpid)!r}).write_text(str(os.getpid()))
ticks = pathlib.Path({str(overlap_ticks)!r})
for i in range(200):
    with ticks.open('a') as f: f.write(f'{{i}}\\n'); f.flush()
    time.sleep(0.05)
" &
wait
""",
                encoding="utf-8",
            )
            boundary_npx.chmod(0o755)

            # 11e: Complete exhaustion during slow 2nd Popen — communicate() MUST NOT
            # be called on call #2; immediate SIGKILL cleanup must run and reap both PIDs.
            boundary_call.unlink(missing_ok=True)
            overlap_lpid.unlink(missing_ok=True)
            overlap_cpid.unlink(missing_ok=True)
            overlap_ticks.unlink(missing_ok=True)
            slow_trace.unlink(missing_ok=True)
            env_11e = dict(
                os.environ,
                PATH=f"{boundary_bin}:{os.environ['PATH']}",
                PYTHONPATH=str(slow_inj),
                TEST_SLOW_SECOND_DELAY="0.85",
            )
            assert_fail(
                run(
                    [
                        "scripts/verify-web-deploy.sh", base, str(staged_good / "SHA256SUMS"),
                        "--expected-version", "11111111-1111-4111-8111-111111111111",
                        "--wait-seconds", "0.7", "--retry-interval", "0.2", "--cf-timeout", "30",
                        "--ca-bundle", str(cert_pem),
                    ],
                    env=env_11e,
                ),
                "expired during cf process launch",
                "11e complete exhaustion during slow 2nd Popen skips communicate and cleans up",
            )
            events_11e = [json.loads(line) for line in slow_trace.read_text().splitlines() if line.strip()]
            popen2 = [e for e in events_11e if e["event"] == "popen_done" and e["idx"] == 2]
            comm2 = [e for e in events_11e if e["event"] == "communicate" and e["idx"] == 2]
            kills2 = [e for e in events_11e if e["event"] == "killpg" and popen2 and e["pgid"] == popen2[0]["pid"]]
            if len(popen2) != 1:
                raise SystemExit(f"FAIL [11e] expected 2nd Popen launch to occur, got events={events_11e}")
            if comm2:
                raise SystemExit(f"FAIL [11e] communicate() must NOT run when budget expired during Popen: {comm2}")
            if not any(k["sig"] == int(signal.SIGKILL) for k in kills2):
                raise SystemExit(f"FAIL [11e] expected SIGKILL cleanup for 2nd launch pgid {popen2[0]['pid']}, got {kills2}")
            if not overlap_lpid.exists() or not overlap_cpid.exists():
                raise SystemExit("FAIL [11e] both launcher and child PID files must exist to prove 2nd launch actually spawned")
            assert_pids_dead([("launcher", overlap_lpid), ("child", overlap_cpid)], overlap_ticks, "11e-complete-exhaust")
            print(f"[ok] 11e trace verified: 2nd launch pid={popen2[0]['pid']}, comm_called=False, SIGKILL cleanup recorded")

            # 11f: Partial exhaustion during slow 2nd Popen — communicate() runs with
            # strictly updated remainder (min(cmd_rem, total_rem) << pre-launch cf_timeout),
            # then cleans up both launcher and TERM-ignoring child.
            boundary_call.unlink(missing_ok=True)
            overlap_lpid.unlink(missing_ok=True)
            overlap_cpid.unlink(missing_ok=True)
            overlap_ticks.unlink(missing_ok=True)
            slow_trace.unlink(missing_ok=True)
            env_11f = dict(
                os.environ,
                PATH=f"{boundary_bin}:{os.environ['PATH']}",
                PYTHONPATH=str(slow_inj),
                TEST_SLOW_SECOND_DELAY="0.45",
            )
            assert_fail(
                run(
                    [
                        "scripts/verify-web-deploy.sh", base, str(staged_good / "SHA256SUMS"),
                        "--expected-version", "11111111-1111-4111-8111-111111111111",
                        "--wait-seconds", "2.0", "--retry-interval", "0.5", "--cf-timeout", "0.75",
                        "--ca-bundle", str(cert_pem),
                    ],
                    env=env_11f,
                ),
                "timed out after 0.75s",
                "11f partial exhaustion during slow 2nd Popen caps communicate by updated remainder",
            )
            events_11f = [json.loads(line) for line in slow_trace.read_text().splitlines() if line.strip()]
            popen2_f = [e for e in events_11f if e["event"] == "popen_done" and e["idx"] == 2]
            comm2_f = [e for e in events_11f if e["event"] == "communicate" and e["idx"] == 2]
            kills2_f = [e for e in events_11f if e["event"] == "killpg" and popen2_f and e["pgid"] == popen2_f[0]["pid"]]
            if len(popen2_f) != 1 or len(comm2_f) != 1:
                raise SystemExit(f"FAIL [11f] expected 2nd Popen + 1 communicate call, got {events_11f}")
            used_timeout = comm2_f[0]["timeout"]
            if used_timeout is None or used_timeout > 0.35 or used_timeout <= 0:
                raise SystemExit(f"FAIL [11f] expected updated post-Popen timeout <= 0.35s (not pre-launch 0.75s), got {used_timeout}")
            if not any(k["sig"] == int(signal.SIGKILL) for k in kills2_f):
                raise SystemExit(f"FAIL [11f] expected SIGKILL cleanup for 2nd launch pgid {popen2_f[0]['pid']}, got {kills2_f}")
            if not overlap_lpid.exists() or not overlap_cpid.exists():
                raise SystemExit("FAIL [11f] both launcher and child PID files must exist to prove 2nd launch actually spawned")
            assert_pids_dead([("launcher", overlap_lpid), ("child", overlap_cpid)], overlap_ticks, "11f-partial-exhaust")
            print(f"[ok] 11f trace verified: 2nd launch pid={popen2_f[0]['pid']}, updated comm_timeout={used_timeout:.3f}s (<=0.35s vs 0.75s pre-launch), SIGKILL cleanup recorded")

            if sibling.poll() is not None:
                raise SystemExit("FAIL [pg-isolation] unrelated sibling process was affected by cleanup")
            print(f"[ok] process-group isolation verified: unrelated sibling pid {sibling.pid} unaffected")
        finally:
            sibling.terminate()
            sibling.wait(timeout=2)
    finally:
        server.shutdown()
        server.server_close()

print("All Cloudflare deployment staging/verification self-tests passed.")
PY
