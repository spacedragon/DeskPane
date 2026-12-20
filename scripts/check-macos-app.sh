#!/usr/bin/env bash
# Check the actual product on an Apple silicon Mac, including after unzipping.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
app="${1:?Expected a path to DeskPane.app}"
contents="$app/Contents"
plist="$contents/Info.plist"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

fail() {
  echo "$app: $*" >&2
  exit 1
}

check_key() {
  local actual
  actual="$(plutil -extract "$1" raw "$plist")"
  [[ "$actual" == "$2" ]] || fail "$1 is '$actual', expected '$2'"
}

[[ "$(basename "$app")" == DeskPane.app ]] || fail "expected DeskPane.app"
plutil -lint "$plist"
check_key CFBundleIdentifier com.deskpane.client
check_key CFBundleName DeskPane
check_key CFBundleIconFile DeskPane.icns
for locale in en zh-Hans zh-Hant; do
  file="$locale.lproj/InfoPlist.strings"
  cmp "$root/assets/localizations/$file" "$contents/Resources/$file"
  plutil -lint "$contents/Resources/$file"
done
icon="$contents/Resources/DeskPane.icns"
cmp "$root/assets/brand/DeskPane.icns" "$icon"
iconutil -c iconset "$icon" -o "$work/DeskPane.iconset"
for size in 16 32 128 256 512; do
  for scale in 1 2; do
    suffix=""
    if [[ "$scale" == 2 ]]; then suffix="@2x"; fi
    png="$work/DeskPane.iconset/icon_${size}x${size}$suffix.png"
    pixels=$((size * scale))
    dimensions="$(sips -g pixelWidth -g pixelHeight "$png")"
    grep -Eq "pixelWidth: $pixels$" <<< "$dimensions" || fail "invalid width in $png"
    grep -Eq "pixelHeight: $pixels$" <<< "$dimensions" || fail "invalid height in $png"
  done
done

codesign --verify --deep --strict --verbose=2 "$app"
if [[ "${2:-}" == --legacy ]]; then
  check_key CFBundleExecutable DeskPane
  test -x "$contents/MacOS/DeskPane"
else
  check_key CFBundleDisplayName DeskPane
  check_key CFBundleExecutable DeskPaneGPUI
  binary="$contents/MacOS/DeskPaneGPUI"
  paths="$(otool -l "$binary")"
  [[ "$paths" != *"/swift-bridge/.build/"* ]] || fail "embedded Swift build directory"
  [[ "$paths" == *"path @executable_path/../Frameworks "* ]] || fail "missing bundle search path"
  for file in "$binary" "$contents/Frameworks/libDeskPaneMacBridge.dylib"; do
    [[ "$(lipo -archs "$file")" == arm64 ]] || fail "expected arm64 in $file"
  done
  version="$(plutil -extract CFBundleShortVersionString raw "$plist")"
  reported="$(DESKPANE_PROFILE_DIR="$work/profile" "$binary" --version)"
  # Only the start is compared. Without DESKPANE_COMMIT it ends at the "(", so
  # any commit or "unknown" passes. With it the start includes "<7 digits>)".
  expected="deskpane $version (${DESKPANE_COMMIT:+${DESKPANE_COMMIT:0:7})}"
  [[ "$reported" == "$expected"* ]] || fail "unexpected program version '$reported'"
fi
