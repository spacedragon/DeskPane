#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CLIENT_DIR="$ROOT_DIR/client-macos"
# Keep the AppKit preview separate from the shipping GPUI bundle.
DIST_DIR="$ROOT_DIR/dist/legacy"
APP_BUNDLE="$DIST_DIR/DeskPane.app"
APP_VERSION="${APP_VERSION:-0.1.0}"
APP_VERSION="${APP_VERSION#v}"

echo "Building DeskPaneApp (release, version ${APP_VERSION})..."
cd "$CLIENT_DIR"
swift build -c release --product DeskPaneApp

BIN_DIR="$(swift build -c release --show-bin-path)"
BIN_PATH="$BIN_DIR/DeskPaneApp"
if [[ ! -f "$BIN_PATH" ]]; then
  BIN_PATH="$CLIENT_DIR/.build/release/DeskPaneApp"
fi
if [[ ! -f "$BIN_PATH" ]]; then
  echo "ERROR: Built binary not found at $BIN_PATH" >&2
  exit 1
fi

rm -rf "$APP_BUNDLE"
mkdir -p "$APP_BUNDLE/Contents/MacOS" "$APP_BUNDLE/Contents/Resources"
cp "$BIN_PATH" "$APP_BUNDLE/Contents/MacOS/DeskPane"
chmod +x "$APP_BUNDLE/Contents/MacOS/DeskPane"
cp "$ROOT_DIR/assets/brand/DeskPane.icns" "$APP_BUNDLE/Contents/Resources/"
cp "$ROOT_DIR/LICENSE" "$ROOT_DIR/NOTICE" "$APP_BUNDLE/Contents/Resources/"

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
  <key>CFBundleExecutable</key>
  <string>DeskPane</string>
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
  <key>NSHighResolutionCapable</key>
  <true/>
</dict>
</plist>
PLIST

codesign --force --sign - "$APP_BUNDLE"
codesign --verify --deep --strict --verbose=2 "$APP_BUNDLE"

echo "Packaged macOS app bundle at: $APP_BUNDLE"
