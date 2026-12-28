#!/bin/bash
# Stages the static browser client produced by scripts/package-web.sh for
# Cloudflare Workers static assets hosting.
#
#   scripts/stage-web-cloudflare.sh [source-dir] [output-dir]
#
# Defaults:
#   source-dir: dist/DeskPane-Web
#   output-dir: dist/deskpane-web-site
set -euo pipefail
cd "$(dirname "$0")/.."

src="${1:-dist/DeskPane-Web}"
out="${2:-dist/deskpane-web-site}"
headers="deploy/cloudflare/_headers"

if [ ! -d "$src" ]; then
  echo "Missing packaged web directory: $src (run scripts/package-web.sh first)" >&2
  exit 1
fi

if [ ! -f "$headers" ]; then
  echo "Missing Cloudflare headers file: $headers" >&2
  exit 1
fi

rm -rf "$out"
mkdir -p "$out"

python3 - "$src" "$out" "$headers" <<'PY'
import hashlib
import json
import pathlib
import re
import shutil
import sys

src = pathlib.Path(sys.argv[1]).resolve()
out = pathlib.Path(sys.argv[2]).resolve()
headers_src = pathlib.Path(sys.argv[3]).resolve()

asset_dirs = sorted(p for p in src.iterdir() if p.is_dir() and p.name.startswith("assets-"))
if len(asset_dirs) != 1:
    raise SystemExit(f"Expected exactly one assets-* directory in {src}, found {len(asset_dirs)}")
assets_dir = asset_dirs[0]

required_files = ["index.html", "manifest.webmanifest", "LICENSE", "THIRD-PARTY-NOTICES.txt"]
optional_files = ["NOTICE"]

for name in required_files:
    path = src / name
    if not path.is_file():
        raise SystemExit(f"Missing required packaged file: {path}")
    shutil.copy2(path, out / name)

for name in optional_files:
    path = src / name
    if path.is_file():
        shutil.copy2(path, out / name)

shutil.copytree(assets_dir, out / assets_dir.name)

# Verify no unexpected or sensitive files exist in the staged output.
disallowed_names = {"serve.py", "README.txt", "test-pattern.html", "test-pattern.js"}
disallowed_suffixes = {".log", ".key", ".pem", ".env", ".py"}
staged_files = sorted(p for p in out.rglob("*") if p.is_file())

wasm_files = []
for path in staged_files:
    rel = path.relative_to(out).as_posix()
    if path.name in disallowed_names or path.name.startswith(".env") or path.suffix.lower() in disallowed_suffixes:
        raise SystemExit(f"Disallowed file in staged site: {rel}")
    if path.suffix == ".wasm":
        wasm_files.append(rel)

if not wasm_files:
    raise SystemExit("No .wasm asset found in staged output")

# Verify index.html and manifest.webmanifest integrity and references.
index_html = (out / "index.html").read_text(encoding="utf-8")
if "RELAYS" in index_html:
    raise SystemExit("Unreplaced RELAYS placeholder found in index.html")
if "Content-Security-Policy" not in index_html:
    raise SystemExit("Missing Content-Security-Policy meta tag in index.html")

for attr_val in re.findall(r'(?:href|src)="([^"]+)"', index_html):
    if attr_val.startswith("#") or "://" in attr_val:
        continue
    target = out / attr_val.lstrip("/")
    if not target.is_file():
        raise SystemExit(f"index.html references missing file: {attr_val}")

manifest = json.loads((out / "manifest.webmanifest").read_text(encoding="utf-8"))
for icon in manifest.get("icons", []):
    icon_src = icon.get("src", "")
    if icon_src and not (out / icon_src.lstrip("/")).is_file():
        raise SystemExit(f"manifest.webmanifest references missing icon: {icon_src}")

# Write SHA256SUMS for the published public files (excluding _headers, which
# Cloudflare consumes as configuration and does not serve publicly).
sums = [
    f"{hashlib.sha256(p.read_bytes()).hexdigest()}  {p.relative_to(out).as_posix()}\n"
    for p in staged_files
]
(out / "SHA256SUMS").write_text("".join(sums), encoding="utf-8")

# Add Cloudflare static asset response header rules last.
shutil.copy2(headers_src, out / "_headers")

print(f"Staged {len(staged_files) + 1} public files (+ _headers) in {out} (assets dir: {assets_dir.name}, wasm: {', '.join(wasm_files)})")
PY
