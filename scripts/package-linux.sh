#!/usr/bin/env bash
set -euo pipefail

# Build the client and headless Host together against the oldest supported glibc.
ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DIST_DIR="$ROOT_DIR/dist"
TARGET="x86_64-unknown-linux-gnu"
GLIBC="2.31"
VERSION="${APP_VERSION:-$(sed -n 's/^version = "\(.*\)"/\1/p' "$ROOT_DIR/host/Cargo.toml" | head -n 1)}"
VERSION="${VERSION#v}"
NAME="DeskPane-v$VERSION-linux-x86_64"

cd "$ROOT_DIR/client-gpui"
DESKPANE_VERSION="$VERSION" cargo zigbuild --locked --release \
    --target "$TARGET.$GLIBC" --bin deskpane-gpui
BIN="${CARGO_TARGET_DIR:-target}/$TARGET/release/deskpane-gpui"

reported="$("$BIN" --version)"
# Only the start is compared. Without DESKPANE_COMMIT it ends at the "(", so
# any commit or "unknown" passes. With it the start includes "<7 digits>)".
DETAIL="$VERSION (${DESKPANE_COMMIT:+${DESKPANE_COMMIT:0:7})}"
if [[ "$reported" != "deskpane $DETAIL"* ]]; then
  echo "ERROR: built program reports '$reported', expected version $VERSION" >&2
  exit 1
fi
required="$(readelf --version-info "$BIN" | grep -oE 'GLIBC_[0-9]+(\.[0-9]+)+' | sort -uV | tail -n 1)"
echo "$reported needs $required"
if [[ "$(printf '%s\n' "$required" "GLIBC_$GLIBC" | sort -V | tail -n 1)" != "GLIBC_$GLIBC" ]]; then
  echo "ERROR: $required is newer than the supported glibc $GLIBC" >&2
  exit 1
fi
while read -r lib; do
    case "$lib" in
        libc.so.6|libm.so.6|libdl.so.2|libpthread.so.0|libutil.so.1|ld-linux-x86-64.so.2) ;;
        *) echo "Unexpected runtime dependency: $lib" >&2; exit 1 ;;
    esac
done < <(readelf -d "$BIN" | sed -n 's/.*(NEEDED).*\[\(.*\)\].*/\1/p')

mkdir -p "$DIST_DIR"
work="$(mktemp -d)"
trap 'rm -rf -- "$work"' EXIT
STAGE="$work/$NAME"
mkdir -p "$STAGE/docs"
install -m 755 "$BIN" "$STAGE/deskpane"
ln -s deskpane "$STAGE/deskpane-host"
cp "$ROOT_DIR"/docs/linux-{client,host}.md "$STAGE/docs/"
cp "$ROOT_DIR/README.md" "$ROOT_DIR/LICENSE" "$ROOT_DIR/NOTICE" "$ROOT_DIR/THIRD-PARTY-NOTICES.txt" "$STAGE/"
tar -C "$work" --owner=0 --group=0 --numeric-owner -czf "$DIST_DIR/$NAME.tar.gz" "$NAME"
# Exercise the actual archive, including preservation of the compatibility link.
mkdir "$work/extracted"
tar -C "$work/extracted" -xzf "$DIST_DIR/$NAME.tar.gz"
app="$work/extracted/$NAME/deskpane"
test "$(readlink "$app-host")" = deskpane
env -i "$app" --host --state-dir "$work/profile" capabilities > "$work/direct"
env -i "$app-host" --state-dir "$work/profile" capabilities > "$work/legacy"
cmp "$work/direct" "$work/legacy"
test "$(env -i "$app" --host --version)" = "${reported/#deskpane /deskpane-host }"
test "$(env -i "$app-host" --version)" = "${reported/#deskpane /deskpane-host }"
(cd "$DIST_DIR" && sha256sum "$NAME.tar.gz" | tee "$NAME.tar.gz.sha256")
