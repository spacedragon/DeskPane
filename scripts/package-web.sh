#!/bin/bash
# Builds the static browser client and its ZIP in dist/.
#
#   scripts/package-web.sh [--name NAME] [--directory URL] [--relay URL]... [--stun URL|off]...
#
# --relay names the relays the page may contact, for Hosts with a relay of their
# own. Without it only the default relays are allowed.
# --stun sets STUN server(s) for public ICE discovery (repeatable, max 4), or
# `--stun off` to disable external STUN while preserving LAN and native host ICE.
set -euo pipefail
cd "$(dirname "$0")/.."

name=DeskPane-Web
directory=https://id.deskpane.app
relays=()
stuns=()
while [ $# -gt 0 ]; do
  case $1 in
    --name) name=$2; shift 2 ;;
    --relay) relays+=("$2"); shift 2 ;;
    --directory) directory=$2; shift 2 ;;
    --stun) stuns+=("$2"); shift 2 ;;
    *) sed -n '2,9p' "$0" >&2; exit 2 ;;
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

stun_meta=$(python3 - "${stuns[@]+"${stuns[@]}"}" <<'PY'
import ipaddress, re, sys

def is_public_ip(ip):
    if isinstance(ip, ipaddress.IPv4Address):
        a, b, c, _ = ip.packed
        if a in (0, 10, 127) or a >= 224: return False
        if a == 100 and 64 <= b < 128: return False
        if a == 169 and b == 254: return False
        if a == 172 and 16 <= b < 32: return False
        if a == 192 and b == 0 and c in (0, 2): return False
        if a == 192 and b == 88 and c == 99: return False
        if a == 192 and b == 168: return False
        if a == 198 and b in (18, 19): return False
        if a == 198 and b == 51 and c == 100: return False
        if a == 203 and b == 0 and c == 113: return False
        return True
    if isinstance(ip, ipaddress.IPv6Address):
        a = int.from_bytes(ip.packed[0:2], 'big')
        b = int.from_bytes(ip.packed[2:4], 'big')
        if not (0x2000 <= a < 0x4000): return False
        if (a == 0x2001 and (b <= 0x01ff or b == 0x0db8)) or a == 0x2002 or (a == 0x3fff and b <= 0x0fff):
            return False
        return True
    return False

args = sys.argv[1:]
if not args:
    print('stun:stun.cloudflare.com:3478')
    sys.exit(0)
if any(a.strip().lower() == 'off' for a in args):
    if len(args) != 1:
        sys.exit('Cannot combine --stun off with STUN server URLs.')
    print('off')
    sys.exit(0)
if len(args) > 4:
    sys.exit('At most 4 --stun URLs are supported.')

out = []
for raw in args:
    if not raw or len(raw) > 265 or re.search(r'[\s@/?#%]', raw) or not re.match(r'^stun:', raw, re.I):
        sys.exit(f'Not a valid STUN URL (expected stun:host[:port] or off): {raw}')
    rest = raw[5:]
    port_text = None
    if rest.startswith('['):
        close = rest.find(']')
        if close < 2:
            sys.exit(f'Invalid IPv6 STUN host: {raw}')
        host_raw = rest[1:close]
        if '%' in host_raw:
            sys.exit(f'IPv6 STUN zone IDs are not supported: {raw}')
        try:
            ip = ipaddress.IPv6Address(host_raw)
        except ValueError:
            sys.exit(f'Invalid IPv6 STUN host: {raw}')
        if not is_public_ip(ip):
            sys.exit(f'STUN IP literal must be a public address: {raw}')
        after = rest[close + 1:]
        if after:
            if not after.startswith(':'):
                sys.exit(f'Invalid STUN port syntax: {raw}')
            port_text = after[1:]
        host_norm = f'[{ip.compressed}]'
    else:
        if rest.count(':') > 1:
            sys.exit(f'Use brackets around IPv6 STUN literals: {raw}')
        host_raw, sep, maybe_port = rest.partition(':')
        if sep:
            port_text = maybe_port
        host_norm = host_raw.lower()
        if not host_norm or len(host_norm) > 253:
            sys.exit(f'Invalid STUN host: {raw}')
        if re.fullmatch(r'\d+(\.\d+)*', host_norm):
            if not re.fullmatch(r'(0|[1-9]\d{0,2})(\.(0|[1-9]\d{0,2})){3}', host_norm):
                sys.exit(f'Invalid IPv4 STUN host: {raw}')
            try:
                ip = ipaddress.IPv4Address(host_norm)
            except ValueError:
                sys.exit(f'Invalid IPv4 STUN host: {raw}')
            if not is_public_ip(ip):
                sys.exit(f'STUN IP literal must be a public address: {raw}')
            host_norm = str(ip)
        else:
            labels = host_norm.split('.')
            if any(not l or len(l) > 63 or not re.fullmatch(r'[a-z0-9](?:[a-z0-9-]*[a-z0-9])?', l) for l in labels) or labels[-1].isdigit():
                sys.exit(f'Invalid STUN hostname: {raw}')
    if port_text is not None:
        if not re.fullmatch(r'[1-9]\d{0,4}', port_text) or not (1 <= int(port_text) <= 65535):
            sys.exit(f'Invalid STUN port: {raw}')
        entry = f'stun:{host_norm}:{int(port_text)}'
    else:
        entry = f'stun:{host_norm}:3478'
    if entry not in out:
        out.append(entry)
print(' '.join(out))
PY
)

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

python3 - "$out" "$sources" client-web/web "$directory" "$stun_meta" <<'PY'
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
assert page.count('<meta name="stun" content="stun:stun.cloudflare.com:3478">') == 1
page = page.replace('<meta name="stun" content="stun:stun.cloudflare.com:3478">', f'<meta name="stun" content="{sys.argv[5]}">')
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
