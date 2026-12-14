#!/usr/bin/env bash
# Build the native Tauri v2 Bahia desktop app and install ~/Applications/Bahia.app.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
APP_DIR="${BAHIA_APP_DIR:-$HOME/Applications/Bahia.app}"
BIN_NAME="bahia-desktop"
BUNDLE_ID="local.bahia.desktop"
OLD_BUNDLE_ID="local.bahia.app"
VERSION="$(awk -F '"' '/^version = / { print $2; exit }' "$SCRIPT_DIR/Cargo.toml")"

if [[ "$(uname -s)" != "Darwin" ]]; then
  echo "install-desktop.sh bundles a macOS .app; on Linux build with:" >&2
  echo "  cargo build --release --manifest-path \"$SCRIPT_DIR/Cargo.toml\"" >&2
  exit 1
fi

echo "Building $BIN_NAME (release)..."
cargo build --release --manifest-path "$SCRIPT_DIR/Cargo.toml"

if [[ -e "$APP_DIR" ]]; then
  EXISTING_ID="$(plutil -extract CFBundleIdentifier raw "$APP_DIR/Contents/Info.plist" 2>/dev/null || true)"
  if [[ "$EXISTING_ID" != "$BUNDLE_ID" && "$EXISTING_ID" != "$OLD_BUNDLE_ID" ]]; then
    echo "Refusing to overwrite $APP_DIR (CFBundleIdentifier=$EXISTING_ID)." >&2
    exit 1
  fi
  rm -rf "$APP_DIR"
fi

# Also clean up lowercase bahia.app on case-sensitive filesystems if it belongs to us.
LOWER_APP="$(dirname "$APP_DIR")/bahia.app"
if [[ "$LOWER_APP" != "$APP_DIR" && -e "$LOWER_APP" ]]; then
  LOWER_ID="$(plutil -extract CFBundleIdentifier raw "$LOWER_APP/Contents/Info.plist" 2>/dev/null || true)"
  if [[ "$LOWER_ID" == "$OLD_BUNDLE_ID" || "$LOWER_ID" == "$BUNDLE_ID" ]]; then
    rm -rf "$LOWER_APP"
  fi
fi

mkdir -p "$APP_DIR/Contents/MacOS" "$APP_DIR/Contents/Resources"
cp "$SCRIPT_DIR/target/release/$BIN_NAME" "$APP_DIR/Contents/MacOS/$BIN_NAME"
chmod 755 "$APP_DIR/Contents/MacOS/$BIN_NAME"
cp "$SCRIPT_DIR/icons/icon.icns" "$APP_DIR/Contents/Resources/icon.icns"

cat >"$APP_DIR/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleDevelopmentRegion</key>
	<string>en</string>
	<key>CFBundleDisplayName</key>
	<string>Bahia</string>
	<key>CFBundleExecutable</key>
	<string>$BIN_NAME</string>
	<key>CFBundleIconFile</key>
	<string>icon.icns</string>
	<key>CFBundleIdentifier</key>
	<string>$BUNDLE_ID</string>
	<key>CFBundleInfoDictionaryVersion</key>
	<string>6.0</string>
	<key>CFBundleName</key>
	<string>Bahia</string>
	<key>CFBundlePackageType</key>
	<string>APPL</string>
	<key>CFBundleShortVersionString</key>
	<string>$VERSION</string>
	<key>CFBundleVersion</key>
	<string>$VERSION</string>
	<key>LSMinimumSystemVersion</key>
	<string>11.0</string>
	<key>NSAppTransportSecurity</key>
	<dict>
		<key>NSAllowsLocalNetworking</key>
		<true/>
	</dict>
	<key>NSHighResolutionCapable</key>
	<true/>
</dict>
</plist>
EOF

codesign --force --deep --sign - "$APP_DIR" >/dev/null 2>&1 || true
touch "$APP_DIR"

echo "Installed $APP_DIR ($BUNDLE_ID v$VERSION)"
