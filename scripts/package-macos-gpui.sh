#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
GPUI_DIR="$ROOT_DIR/client-gpui"
SWIFT_BRIDGE_DIR="$GPUI_DIR/swift-bridge"
DIST_DIR="${DESKPANE_DIST_DIR:-$ROOT_DIR/dist}"
APP_BUNDLE="$DIST_DIR/DeskPane.app"
APP_VERSION="${APP_VERSION:-0.1.0}"
APP_VERSION="${APP_VERSION#v}"

echo "==> [1/4] Building Swift bridge libDeskPaneMacBridge.dylib (arm64 release)..."
(
  cd "$SWIFT_BRIDGE_DIR"
  swift build -c release --arch arm64
)

DYLIB_SRC="$SWIFT_BRIDGE_DIR/.build/release/libDeskPaneMacBridge.dylib"
if [[ ! -f "$DYLIB_SRC" ]]; then
  echo "ERROR: libDeskPaneMacBridge.dylib not found at $DYLIB_SRC" >&2
  exit 1
fi

echo "==> [2/4] Building Rust GPUI client binary (arm64 release)..."
# The target is explicit so that an Intel Mac can build the same arm64 app.
TARGET="aarch64-apple-darwin"
CARGO_ARGS=(--locked --release --target "$TARGET")
# Only full Xcode ships the Metal compiler. Without it the app compiles the same
# shaders when it starts.
if ! xcrun --sdk macosx metal --version >/dev/null 2>&1; then
  echo "Metal compiler not found, embedding shader source (runtime_shaders)"
  CARGO_ARGS+=(--features gpui_apple/runtime_shaders)
fi
(
  cd "$GPUI_DIR"
  DESKPANE_VERSION="$APP_VERSION" cargo build "${CARGO_ARGS[@]}"
)

BIN_SRC="$GPUI_DIR/target/$TARGET/release/deskpane-gpui"
if [[ ! -f "$BIN_SRC" ]]; then
  echo "ERROR: deskpane-gpui binary not found at $BIN_SRC" >&2
  exit 1
fi

echo "==> [3/4] Assembling $APP_BUNDLE..."
rm -rf "$APP_BUNDLE"
mkdir -p "$APP_BUNDLE/Contents/MacOS" "$APP_BUNDLE/Contents/Frameworks" "$APP_BUNDLE/Contents/Resources"

cp "$GPUI_DIR/vendor/gpui_platform_apple/LICENSE-APACHE" "$APP_BUNDLE/Contents/Resources/gpui_platform_apple-LICENSE"
cp "$ROOT_DIR/LICENSE" "$ROOT_DIR/NOTICE" "$ROOT_DIR/THIRD-PARTY-NOTICES.txt" "$APP_BUNDLE/Contents/Resources/"
cp "$ROOT_DIR/assets/brand/DeskPane.icns" "$APP_BUNDLE/Contents/Resources/"
cp "$BIN_SRC" "$APP_BUNDLE/Contents/MacOS/DeskPaneGPUI"
chmod +x "$APP_BUNDLE/Contents/MacOS/DeskPaneGPUI"

cp "$DYLIB_SRC" "$APP_BUNDLE/Contents/Frameworks/libDeskPaneMacBridge.dylib"
chmod 755 "$APP_BUNDLE/Contents/Frameworks/libDeskPaneMacBridge.dylib"

# Ensure dylib install name and binary rpath resolve strictly inside the .app bundle.
install_name_tool -id "@rpath/libDeskPaneMacBridge.dylib" \
  "$APP_BUNDLE/Contents/Frameworks/libDeskPaneMacBridge.dylib"

OLD_DYLIB_DEP="$(otool -L "$APP_BUNDLE/Contents/MacOS/DeskPaneGPUI" | awk '/libDeskPaneMacBridge\.dylib/{print $1; exit}')"
if [[ -n "$OLD_DYLIB_DEP" && "$OLD_DYLIB_DEP" != "@rpath/libDeskPaneMacBridge.dylib" ]]; then
  install_name_tool -change "$OLD_DYLIB_DEP" "@rpath/libDeskPaneMacBridge.dylib" \
    "$APP_BUNDLE/Contents/MacOS/DeskPaneGPUI"
fi

# build.rs adds the Swift build directory for unbundled development runs.
# Strip it from the copy that ships, including when reusing a cached binary.
executable="$APP_BUNDLE/Contents/MacOS/DeskPaneGPUI"
rpaths="$(otool -l "$executable" | sed -n 's/^ *path \(.*\) (offset [0-9]*)$/\1/p')"
while IFS= read -r path; do
  if [[ "$path" == */swift-bridge/.build/release ]]; then
    install_name_tool -delete_rpath "$path" "$executable"
  fi
done <<< "$rpaths"
if ! grep -Fxq "@executable_path/../Frameworks" <<< "$rpaths"; then
  install_name_tool -add_rpath "@executable_path/../Frameworks" "$executable"
fi

cp -R "$ROOT_DIR"/assets/localizations/*.lproj "$APP_BUNDLE/Contents/Resources/"
cat > "$APP_BUNDLE/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleLocalizations</key>
  <array><string>en</string><string>zh-Hans</string><string>zh-Hant</string></array>
  <key>CFBundleDevelopmentRegion</key>
  <string>en</string>
  <key>CFBundleDisplayName</key>
  <string>DeskPane</string>
  <key>CFBundleExecutable</key>
  <string>DeskPaneGPUI</string>
  <key>CFBundleIconFile</key>
  <string>DeskPane.icns</string>
  <key>CFBundleIdentifier</key>
  <string>com.deskpane.client</string>
  <key>CFBundleInfoDictionaryVersion</key>
  <string>6.0</string>
  <key>CFBundleName</key>
  <string>DeskPane</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>${APP_VERSION}</string>
  <key>CFBundleVersion</key>
  <string>1</string>
  <key>LSMinimumSystemVersion</key>
  <string>13.0</string>
  <key>NSCameraUsageDescription</key>
  <string>DeskPane accesses your connected USB UVC HDMI capture card to display the remote computer screen at up to 4K60 NV12.</string>
  <key>NSMicrophoneUsageDescription</key>
  <string>DeskPane accesses the audio input of your connected USB HDMI capture card to play remote computer audio in sync with the video stream.</string>
  <key>NSAppleEventsUsageDescription</key>
  <string>DeskPane asks this Mac to shut down when a paired device requests it.</string>
  <key>NSLocalNetworkUsageDescription</key>
  <string>DeskPane discovers Windows Hosts and connects to paired devices for keyboard, mouse and clipboard control.</string>
  <key>NSScreenCaptureUsageDescription</key>
  <string>DeskPane shares this Mac's screen with a paired device while Remote access is on.</string>
  <key>NSBonjourServices</key>
  <array><string>_deskpane._udp</string><string>_deskpane-v2._udp</string></array>
  <key>NSHighResolutionCapable</key>
  <true/>
</dict>
</plist>
PLIST

echo "==> [4/4] Signing and verifying $APP_BUNDLE..."
codesign --force --sign - "$APP_BUNDLE/Contents/Frameworks/libDeskPaneMacBridge.dylib"
codesign --force --deep --sign - --identifier com.deskpane.client "$APP_BUNDLE"
codesign --verify --deep --strict --verbose=2 "$APP_BUNDLE"

echo "Packaged & signed macOS GPUI app bundle at: $APP_BUNDLE"
