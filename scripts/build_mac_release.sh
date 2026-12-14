#!/usr/bin/env bash
# Build universal (arm64 + x86_64) macOS release binaries for bahia:
#   - release/Bahia.app             (self-contained Tauri v2 app with bundled universal `bahia` CLI)
#   - release/Bahia-macos.dmg       (signed, notarized & stapled drag-and-drop installer)
#   - release/Bahia-CLI-macos.dmg   (signed, notarized & stapled standalone universal `bahia` CLI)
#   - release/SHA256SUMS-macos.txt
#
# Signing and notarization stay strictly local (never in CI) so Apple Developer
# credentials never leave your machine. Source `.env.signing` or export:
#   APPLE_SIGNING_IDENTITY, APPLE_ID, APPLE_PASSWORD, APPLE_TEAM_ID
set -euo pipefail

if [[ "$(uname -s)" != "Darwin" ]]; then
  echo "[build-mac] ERROR: macOS only (requires lipo, codesign, hdiutil, notarytool)." >&2
  exit 1
fi

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DESKTOP_DIR="$ROOT/desktop"
ENTITLEMENTS="$DESKTOP_DIR/entitlements.plist"
OUT_DIR="$ROOT/release"
APP_DIR="$OUT_DIR/Bahia.app"
APP_DMG="$OUT_DIR/Bahia-macos.dmg"
CLI_BIN="$OUT_DIR/bahia"
CLI_DMG="$OUT_DIR/Bahia-CLI-macos.dmg"
VERSION="$(awk -F '"' '/^version = / { print $2; exit }' "$ROOT/Cargo.toml")"
BUNDLE_ID="local.bahia.desktop"
TARGETS=(aarch64-apple-darwin x86_64-apple-darwin)

if [[ -f "$ROOT/.env.signing" ]]; then
  set -a
  # shellcheck disable=SC1091
  source "$ROOT/.env.signing"
  set +a
fi

# Fail fast on missing or ambiguous signing identity before compiling universal binaries.
if [[ -n "${APPLE_SIGNING_IDENTITY:-}" ]]; then
  matches="$(security find-identity -v -p codesigning | grep -c -F "$APPLE_SIGNING_IDENTITY" || true)"
  if [[ "$matches" -eq 0 ]]; then
    echo "[build-mac] ERROR: APPLE_SIGNING_IDENTITY matches no codesigning identity:" >&2
    echo "            $APPLE_SIGNING_IDENTITY" >&2
    security find-identity -v -p codesigning >&2
    exit 1
  fi
  if [[ "$matches" -gt 1 ]]; then
    echo "[build-mac] ERROR: APPLE_SIGNING_IDENTITY is ambiguous ($matches matches):" >&2
    echo "            $APPLE_SIGNING_IDENTITY" >&2
    security find-identity -v -p codesigning | grep -F "$APPLE_SIGNING_IDENTITY" >&2
    echo "            Use the full subject, e.g. 'Developer ID Application: Name (TEAMID)'." >&2
    exit 1
  fi
fi

mkdir -p "$OUT_DIR"

# 1. Build universal CLI (`bahia`)
CLI_SLICES=()
for target in "${TARGETS[@]}"; do
  echo "[build-mac] building bahia CLI ($target)"
  cargo build --release --locked --manifest-path "$ROOT/Cargo.toml" --target "$target"
  CLI_SLICES+=("$ROOT/target/$target/release/bahia")
done
echo "[build-mac] lipo → universal bahia CLI"
lipo -create -output "$CLI_BIN" "${CLI_SLICES[@]}"
chmod 755 "$CLI_BIN"

# 2. Build universal desktop GUI (`bahia-desktop`)
GUI_SLICES=()
for target in "${TARGETS[@]}"; do
  echo "[build-mac] building bahia-desktop ($target)"
  cargo build --release --locked --manifest-path "$DESKTOP_DIR/Cargo.toml" --target "$target"
  GUI_SLICES+=("$DESKTOP_DIR/target/$target/release/bahia-desktop")
done
echo "[build-mac] lipo → universal bahia-desktop"
GUI_BIN="$OUT_DIR/bahia-desktop"
lipo -create -output "$GUI_BIN" "${GUI_SLICES[@]}"
chmod 755 "$GUI_BIN"

# 3. Assemble self-contained Bahia.app (includes bundled universal `bahia` CLI)
rm -rf "$APP_DIR"
mkdir -p "$APP_DIR/Contents/MacOS" "$APP_DIR/Contents/Resources"
cp "$GUI_BIN" "$APP_DIR/Contents/MacOS/bahia-desktop"
cp "$CLI_BIN" "$APP_DIR/Contents/MacOS/bahia"
cp "$DESKTOP_DIR/icons/icon.icns" "$APP_DIR/Contents/Resources/icon.icns"
rm -f "$GUI_BIN"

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
	<string>bahia-desktop</string>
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

# 4. Codesign inside-out with Hardened Runtime + secure timestamp
if [[ -n "${APPLE_SIGNING_IDENTITY:-}" ]]; then
  echo "[build-mac] signing binaries and Bahia.app ($APPLE_SIGNING_IDENTITY)"
  codesign --force --options runtime --timestamp --entitlements "$ENTITLEMENTS" \
    --sign "$APPLE_SIGNING_IDENTITY" "$CLI_BIN"
  codesign --force --options runtime --timestamp --entitlements "$ENTITLEMENTS" \
    --sign "$APPLE_SIGNING_IDENTITY" "$APP_DIR/Contents/MacOS/bahia"
  codesign --force --options runtime --timestamp --entitlements "$ENTITLEMENTS" \
    --sign "$APPLE_SIGNING_IDENTITY" "$APP_DIR/Contents/MacOS/bahia-desktop"
  codesign --force --options runtime --timestamp --entitlements "$ENTITLEMENTS" \
    --sign "$APPLE_SIGNING_IDENTITY" "$APP_DIR"
else
  echo "[build-mac] APPLE_SIGNING_IDENTITY not set — ad-hoc signing for local testing only"
  codesign --force --deep --sign - "$APP_DIR"
fi

CAN_NOTARIZE=0
if [[ -n "${APPLE_SIGNING_IDENTITY:-}" && -n "${APPLE_ID:-}" && -n "${APPLE_PASSWORD:-}" && -n "${APPLE_TEAM_ID:-}" ]]; then
  CAN_NOTARIZE=1
fi

notarize_and_staple() {
  local target="$1"
  echo "[build-mac] notarizing $(basename "$target") (submitting to Apple)..."
  xcrun notarytool submit "$target" \
    --apple-id "$APPLE_ID" \
    --password "$APPLE_PASSWORD" \
    --team-id "$APPLE_TEAM_ID" \
    --wait
  echo "[build-mac] stapling $(basename "$target")"
  xcrun stapler staple "$target"
  xcrun stapler validate "$target"
}

# 5. Notarize & staple Bahia.app before packaging so the app inside the DMG verifies offline too
if [[ "$CAN_NOTARIZE" -eq 1 ]]; then
  APP_ZIP="$(mktemp -u /tmp/bahia-app.XXXXXX).zip"
  trap 'rm -f "$APP_ZIP"' EXIT
  ditto -c -k --keepParent "$APP_DIR" "$APP_ZIP"
  echo "[build-mac] notarizing Bahia.app..."
  xcrun notarytool submit "$APP_ZIP" \
    --apple-id "$APPLE_ID" \
    --password "$APPLE_PASSWORD" \
    --team-id "$APPLE_TEAM_ID" \
    --wait
  rm -f "$APP_ZIP"
  xcrun stapler staple "$APP_DIR"
  xcrun stapler validate "$APP_DIR"
fi

# 6. Package Bahia-macos.dmg (Bahia.app + /Applications symlink)
APP_STAGE="$(mktemp -d /tmp/bahia-dmg-stage.XXXXXX)"
trap 'rm -rf "$APP_STAGE"' EXIT
cp -R "$APP_DIR" "$APP_STAGE/Bahia.app"
ln -s /Applications "$APP_STAGE/Applications"
rm -f "$APP_DMG"
hdiutil create -volname "Bahia" -srcfolder "$APP_STAGE" -ov -format UDZO "$APP_DMG" >/dev/null
rm -rf "$APP_STAGE"

# 7. Package Bahia-CLI-macos.dmg (standalone universal `bahia` CLI)
CLI_STAGE="$(mktemp -d /tmp/bahia-cli-stage.XXXXXX)"
trap 'rm -rf "$CLI_STAGE"' EXIT
cp "$CLI_BIN" "$CLI_STAGE/bahia"
rm -f "$CLI_DMG"
hdiutil create -volname "Bahia CLI" -srcfolder "$CLI_STAGE" -ov -format UDZO "$CLI_DMG" >/dev/null
rm -rf "$CLI_STAGE"

if [[ -n "${APPLE_SIGNING_IDENTITY:-}" ]]; then
  codesign --force --timestamp --sign "$APPLE_SIGNING_IDENTITY" "$APP_DMG"
  codesign --force --timestamp --sign "$APPLE_SIGNING_IDENTITY" "$CLI_DMG"
fi

if [[ "$CAN_NOTARIZE" -eq 1 ]]; then
  notarize_and_staple "$APP_DMG"
  notarize_and_staple "$CLI_DMG"
else
  echo "[build-mac] notary env incomplete — skipping Apple notarization"
fi

# 8. Checksums
(
  cd "$OUT_DIR"
  shasum -a 256 "$(basename "$APP_DMG")" "$(basename "$CLI_DMG")" > SHA256SUMS-macos.txt
)

echo "[build-mac] done:"
ls -lh "$APP_DMG" "$CLI_DMG" "$OUT_DIR/SHA256SUMS-macos.txt"
cat "$OUT_DIR/SHA256SUMS-macos.txt"
