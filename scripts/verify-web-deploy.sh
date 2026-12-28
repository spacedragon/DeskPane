#!/bin/bash
# Verifies the live Cloudflare static deployment of the DeskPane browser client.
#
#   scripts/verify-web-deploy.sh [base-url] [expected-sha256sums]
#
# Defaults:
#   base-url: https://deskpane.app
set -euo pipefail

base_url="${1:-https://deskpane.app}"
expected_sums="${2:-}"

python3 - "$base_url" "$expected_sums" <<'PY'
import hashlib
import http.client
import pathlib
import ssl
import sys
import urllib.error
import urllib.parse
import urllib.request

base_url = sys.argv[1].rstrip("/")
expected_sums_path = pathlib.Path(sys.argv[2]) if len(sys.argv) > 2 and sys.argv[2] else None

parsed = urllib.parse.urlparse(base_url)
if parsed.scheme != "https" or not parsed.hostname:
    raise SystemExit(f"base-url must use https://, got: {base_url}")

host = parsed.hostname
port = parsed.port or 443


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


no_redirect_opener = urllib.request.build_opener(NoRedirect)
ssl_ctx = ssl.create_default_context()


def fetch(url: str, *, follow_redirects: bool = False):
    req = urllib.request.Request(
        url,
        headers={
            "Accept": "text/html,application/xhtml+xml,*/*;q=0.8",
            "User-Agent": "Mozilla/5.0 (compatible; DeskPane-Deploy-Verify/1.0)",
        },
    )
    try:
        if follow_redirects:
            with urllib.request.urlopen(req, context=ssl_ctx, timeout=20) as resp:
                return resp.status, {k.lower(): v for k, v in resp.headers.items()}, resp.read()
        else:
            with no_redirect_opener.open(req, timeout=20) as resp:
                return resp.status, {k.lower(): v for k, v in resp.headers.items()}, resp.read()
    except urllib.error.HTTPError as err:
        return err.code, {k.lower(): v for k, v in err.headers.items()}, err.read()


def fail(msg: str):
    raise SystemExit(f"VERIFY FAILED: {msg}")


# 1. Verify HTTP -> HTTPS redirect on the root domain.
if parsed.port is None:
    conn = http.client.HTTPConnection(host, 80, timeout=15)
    try:
        conn.request("HEAD", "/", headers={"Host": host, "User-Agent": "DeskPane-Deploy-Verify/1.0"})
        resp = conn.getresponse()
        loc = resp.getheader("Location") or ""
        if resp.status not in (301, 302, 307, 308) or not loc.startswith(f"https://{host}"):
            fail(f"Expected HTTP->HTTPS redirect for http://{host}/, got status={resp.status} location={loc!r}")
        print(f"[ok] HTTP -> HTTPS redirect: {resp.status} -> {loc}")
    finally:
        conn.close()

# 2. Verify root page HTTPS response, headers, and CSP.
status_root, headers_root, root_body = fetch(f"{base_url}/")
if status_root != 200:
    fail(f"GET {base_url}/ returned HTTP {status_root}")

ct = headers_root.get("content-type", "")
if "text/html" not in ct.lower():
    fail(f"Unexpected Content-Type for /: {ct!r}")

cc = headers_root.get("cache-control", "")
if "no-cache" not in cc.lower():
    fail(f"Expected Cache-Control to include no-cache on /, got: {cc!r}")

for name, expected in [
    ("x-content-type-options", "nosniff"),
    ("x-frame-options", "deny"),
    ("referrer-policy", "no-referrer"),
    ("content-security-policy", "frame-ancestors 'none'"),
]:
    actual = headers_root.get(name, "")
    if expected not in actual.lower():
        fail(f"Header {name} on / missing {expected!r}, got: {actual!r}")

root_text = root_body.decode("utf-8")
if "RELAYS" in root_text or "Content-Security-Policy" not in root_text:
    fail("index.html content check failed")
print(f"[ok] HTTPS root page: 200, headers verified (Cache-Control: {cc})")

# 3. Verify SHA256SUMS and every published static asset.
status, sums_headers, sums_body = fetch(f"{base_url}/SHA256SUMS")
if status != 200:
    fail(f"GET {base_url}/SHA256SUMS returned HTTP {status}")

if expected_sums_path is not None:
    expected_bytes = expected_sums_path.read_bytes()
    if sums_body != expected_bytes:
        fail(f"Live /SHA256SUMS does not match {expected_sums_path}")
    print(f"[ok] Live /SHA256SUMS matches local staged build ({expected_sums_path})")

entries = []
for line in sums_body.decode("utf-8").splitlines():
    if not line.strip():
        continue
    digest, rel = line.split("  ", 1)
    entries.append((digest, rel))

if not entries:
    fail("SHA256SUMS is empty")

expected_mimes = {
    ".html": "text/html",
    ".js": "javascript",
    ".css": "text/css",
    ".wasm": "application/wasm",
    ".svg": "image/svg+xml",
    ".png": "image/png",
    ".webmanifest": "json",
}

wasm_checked = 0
immutable_checked = 0
for expected_digest, rel in entries:
    if rel == "index.html":
        # With Cloudflare htmlHandling="auto-trailing-slash", /index.html
        # canonicalizes to / (307). Verify both the redirect and root bytes.
        st_idx, hdrs_idx, body_idx = fetch(f"{base_url}/index.html")
        if st_idx in (301, 302, 307, 308):
            loc = hdrs_idx.get("location", "")
            if loc not in ("/", f"{base_url}/"):
                fail(f"Unexpected redirect target for /index.html: {loc!r}")
            st, hdrs, body = status_root, headers_root, root_body
        else:
            st, hdrs, body = st_idx, hdrs_idx, body_idx
    else:
        url = f"{base_url}/{rel}"
        st, hdrs, body = fetch(url)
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

    asset_cc = hdrs.get("cache-control", "").lower()
    if rel.startswith("assets-"):
        if "immutable" not in asset_cc or "max-age=31536000" not in asset_cc or "no-cache" in asset_cc:
            fail(f"Unexpected Cache-Control for versioned asset {rel}: {asset_cc!r}")
        immutable_checked += 1
    else:
        if "no-cache" not in asset_cc:
            fail(f"Unexpected Cache-Control for unversioned file {rel}: {asset_cc!r}")

    if hdrs.get("x-content-type-options", "").lower() != "nosniff":
        fail(f"Missing X-Content-Type-Options: nosniff on {rel}")

if wasm_checked == 0:
    fail("No .wasm file verified in SHA256SUMS")
if immutable_checked == 0:
    fail("No versioned /assets-* files verified in SHA256SUMS")

print(f"[ok] Verified {len(entries)} files (SHA-256 + MIME + Cache-Control; {wasm_checked} wasm, {immutable_checked} immutable assets)")

# 4. Verify excluded / non-public paths return 404.
for blocked in ("/serve.py", "/README.txt", "/test-pattern.html", "/test-pattern.js", "/_headers"):
    st, _, _ = fetch(f"{base_url}{blocked}")
    if st != 404:
        fail(f"Expected 404 for excluded path {blocked}, got HTTP {st}")

print("[ok] Excluded paths return 404")
PY
