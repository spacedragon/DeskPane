#!/bin/bash
# Builds the static browser client and its ZIP in dist/.
#
#   scripts/package-web.sh [--name NAME] [--directory URL] [--relay URL]...
#
# --relay names the relays the page may contact, for Hosts with a relay of their
# own. Without it only the default relays are allowed.
set -euo pipefail
cd "$(dirname "$0")/.."

name=DeskPane-Web
directory=https://id.deskpane.app
relays=()
while [ $# -gt 0 ]; do
  case $1 in
    --name) name=$2; shift 2 ;;
    --relay) relays+=("$2"); shift 2 ;;
    --directory) directory=$2; shift 2 ;;
    *) sed -n '2,7p' "$0" >&2; exit 2 ;;
  esac
done

# Only one directory origin can enter the page and its connection policy.
python3 - "$directory" <<'PY'
import re, sys, urllib.parse
origin = sys.argv[1]
try:
    if not re.fullmatch(r'(https://[A-Za-z0-9.-]+|http://(localhost|127[.]0[.]0[.]1))(:[0-9]{1,5})?/?', origin):
        raise ValueError()
    url = urllib.parse.urlsplit(origin)
    if url.port == 0 or not all(url.hostname.split('.')):
        raise ValueError()
except ValueError:
    sys.exit('Expected one HTTPS directory origin or a local test server.')
PY
directory=${directory%/}

sources='https://*.relay.n0.iroh.link wss://*.relay.n0.iroh.link'
if [ ${#relays[@]} -gt 0 ]; then
  sources=
  for relay in "${relays[@]}"; do
    if ! [[ $relay =~ ^(https?)://([A-Za-z0-9.-]*[A-Za-z0-9-])\.?(:[0-9]+)?/?$ ]]; then
      echo "Not a relay URL: $relay" >&2
      exit 2
    fi
    # The page drops the final dot of a complete DNS name as well.
    host=${BASH_REMATCH[2]}${BASH_REMATCH[3]}
    scheme=ws; [ "${BASH_REMATCH[1]}" = http ] || scheme=wss
    sources+="${sources:+ }${BASH_REMATCH[1]}://$host $scheme://$host"
  done
fi

# Apple's clang cannot build the C part of ring for WebAssembly.
if [ -z "${CC_wasm32_unknown_unknown:-}" ] && [ "$(uname)" = Darwin ]; then
  llvm=$(brew --prefix llvm 2>/dev/null)/bin
  [ -x "$llvm/clang" ] || { echo 'Run: brew install llvm' >&2; exit 1; }
  export CC_wasm32_unknown_unknown=$llvm/clang AR_wasm32_unknown_unknown=$llvm/llvm-ar
fi

# The same sources give the same bytes on every machine, without its paths.
root=$PWD
cargo_home=${CARGO_HOME:-$HOME/.cargo}
sysroot=$(cd client-web && rustc --print sysroot)
export CARGO_ENCODED_RUSTFLAGS=$(printf '%s\x1f%s\x1f%s' "--remap-path-prefix=$cargo_home=/cargo" \
  "--remap-path-prefix=$root=/deskpane" "--remap-path-prefix=$sysroot=/rust")
export CFLAGS_wasm32_unknown_unknown="-ffile-prefix-map=$cargo_home=/cargo"
(cd client-web && cargo build --locked --profile web --target wasm32-unknown-unknown -p deskpane-web)
unset CARGO_ENCODED_RUSTFLAGS
(cd client-web && cargo build --locked --release -p web-bindgen)
target=$(cd client-web && cargo metadata --locked --no-deps --format-version 1 |
  python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')

out=$root/dist/$name
rm -rf "$out" "$out.zip" "$out.zip.sha256"
mkdir -p "$out/assets"
"$target/release/web-bindgen" "$target/wasm32-unknown-unknown/web/deskpane_web.wasm" "$out/assets/js/wasm"
cp client-web/web/js/*.js "$out/assets/js/"
cp client-web/web/app.css "$out/assets/"
cp assets/brand/deskpane-icon-windows.svg "$out/assets/icon.svg"
cp assets/brand/DeskPane-1024.png "$out/assets/icon.png"
cp client-web/web/{README.txt,serve.py,test-pattern.html,test-pattern.js} "$out/"
cp LICENSE THIRD-PARTY-NOTICES.txt "$out/"
[ ! -f NOTICE ] || cp NOTICE "$out/"

python3 - "$out" "$sources" client-web/web "$directory" <<'PY'
import hashlib, pathlib, sys, zipfile
out, sources, web = pathlib.Path(sys.argv[1]), sys.argv[2], pathlib.Path(sys.argv[3])
files = lambda root: sorted(p for p in root.rglob('*') if p.is_file())

# A new version gets new addresses, so caches can never mix two of them.
digest = hashlib.sha256()
for path in files(out / 'assets'):
    digest.update(path.relative_to(out).as_posix().encode() + b'\0' + hashlib.sha256(path.read_bytes()).digest())
assets = f'assets-{digest.hexdigest()[:12]}'
(out / 'assets').rename(out / assets)

page = (web / 'index.html').read_text()
assert page.count('https://id.deskpane.app') == 2
page = page.replace('https://id.deskpane.app', sys.argv[4])
assert page.count('RELAYS') == 1
page = page.replace('RELAYS', sources)
for name in ('icon.svg', 'icon.png', 'app.css', 'js/link.js', 'js/main.js'):
    assert f'"{name}"' in page, name
    page = page.replace(f'"{name}"', f'"{assets}/{name}"')
(out / 'index.html').write_text(page)
manifest = (web / 'manifest.webmanifest').read_text().replace('"icon.', f'"{assets}/icon.')
(out / 'manifest.webmanifest').write_text(manifest)

sums = [f'{hashlib.sha256(p.read_bytes()).hexdigest()}  {p.relative_to(out).as_posix()}\n' for p in files(out)]
(out / 'SHA256SUMS').write_text(''.join(sums))
archive = out.with_name(out.name + '.zip')
with zipfile.ZipFile(archive, 'w') as z:
    for path in files(out):
        info = zipfile.ZipInfo(f'{out.name}/{path.relative_to(out).as_posix()}', (1980, 1, 1, 0, 0, 0))
        info.external_attr = 0o644 << 16
        z.writestr(info, path.read_bytes(), zipfile.ZIP_DEFLATED, 9)
line = f'{hashlib.sha256(archive.read_bytes()).hexdigest()}  {archive.name}\n'
archive.with_name(archive.name + '.sha256').write_text(line)
print(line, end='')
PY
