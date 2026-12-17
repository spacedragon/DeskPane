#!/usr/bin/env bash
set -euo pipefail

# Packages the Linux Host as dist/DeskPaneHost-<tag>-linux-x86_64.tar.gz.
# Needs cargo-zigbuild and zig in PATH on a Linux x86_64 machine. Zig links against
# an old glibc, so the result does not depend on the distribution of the builder.

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DIST_DIR="$ROOT_DIR/dist"
TARGET="x86_64-unknown-linux-gnu"
GLIBC="2.31"
VERSION="${APP_VERSION:-$(sed -n 's/^version = "\(.*\)"/\1/p' "$ROOT_DIR/host/Cargo.toml" | head -n 1)}"
VERSION="${VERSION#v}"
NAME="DeskPaneHost-v$VERSION-linux-x86_64"

(
  cd "$ROOT_DIR/host"
  DESKPANE_VERSION="$VERSION" cargo zigbuild --locked --release \
    --target "$TARGET.$GLIBC" -p deskpane-host --bin deskpane-host
)
BIN="$ROOT_DIR/host/target/$TARGET/release/deskpane-host"

reported="$("$BIN" --version)"
if [[ "$reported" != "deskpane-host $VERSION" ]]; then
  echo "ERROR: built program reports '$reported', expected version $VERSION" >&2
  exit 1
fi

required="$(grep -aoE 'GLIBC_[0-9]+(\.[0-9]+)+' "$BIN" | sort -uV | tail -n 1)"
echo "$reported needs $required"
if [[ "$(printf '%s\n' "$required" "GLIBC_$GLIBC" | sort -V | tail -n 1)" != "GLIBC_$GLIBC" ]]; then
  echo "ERROR: $required is newer than the supported glibc $GLIBC" >&2
  exit 1
fi
ldd "$BIN"

STAGE="$DIST_DIR/$NAME"
rm -rf "$STAGE"
mkdir -p "$STAGE/docs"
install -m 755 "$BIN" "$STAGE/deskpane-host"
cp "$ROOT_DIR/docs/linux-host.md" "$STAGE/docs/"
cp "$ROOT_DIR/README.md" "$ROOT_DIR/LICENSE" "$ROOT_DIR/NOTICE" "$ROOT_DIR/THIRD-PARTY-NOTICES.txt" "$STAGE/"
tar -C "$DIST_DIR" --owner=0 --group=0 --numeric-owner -czf "$DIST_DIR/$NAME.tar.gz" "$NAME"
rm -rf "$STAGE"
(cd "$DIST_DIR" && sha256sum "$NAME.tar.gz" | tee "$NAME.tar.gz.sha256")
