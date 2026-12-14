#!/usr/bin/env bash
# Verify the signed universal macOS build before publishing: codesign,
# architectures, Gatekeeper (spctl), notarization tickets (app + both DMGs),
# universal-slice guard, and Hardened Runtime entitlement guard.
#
# Usage: scripts/verify_mac.sh [APP] [APP_DMG] [CLI_DMG]
set -euo pipefail

if [[ "$(uname -s)" != "Darwin" ]]; then
  echo "ERROR: macOS only." >&2
  exit 1
fi

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
APP="${1:-$ROOT/release/Bahia.app}"
APP_DMG="${2:-$ROOT/release/Bahia-macos.dmg}"
CLI_DMG="${3:-$ROOT/release/Bahia-CLI-macos.dmg}"

if [[ ! -d "$APP" ]]; then
  echo "ERROR: $APP not found. Run scripts/build_mac_release.sh first." >&2
  exit 1
fi

indent() { sed 's/^/  /'; }
FAILED=0
fail() { echo "  FAIL: $*"; FAILED=1; }

echo "Verifying $APP"
echo "-- codesign --"
codesign -dv --verbose=4 "$APP" 2>&1 | indent
codesign --verify --deep --strict --verbose=2 "$APP" 2>&1 | indent || fail "codesign --verify failed"

echo "-- architectures --"
file "$APP/Contents/MacOS/"* 2>&1 | indent

echo "-- universal-slice guard --"
for bin in "$APP/Contents/MacOS/bahia-desktop" "$APP/Contents/MacOS/bahia"; do
  if [[ ! -f "$bin" ]]; then
    fail "missing bundled binary: $(basename "$bin")"
    continue
  fi
  slices="$(file "$bin" 2>/dev/null)"
  missing=""
  echo "$slices" | grep -q "arm64"  || missing="$missing arm64"
  echo "$slices" | grep -q "x86_64" || missing="$missing x86_64"
  if [[ -n "$missing" ]]; then
    fail "$(basename "$bin") is not universal — missing:$missing"
  else
    echo "  OK: $(basename "$bin") is universal (arm64 + x86_64)"
  fi
done

echo "-- entitlement guard --"
for bin in "$APP" "$APP/Contents/MacOS/bahia-desktop" "$APP/Contents/MacOS/bahia"; do
  ent="$(codesign -d --entitlements - --xml "$bin" 2>/dev/null || true)"
  bad="$(printf '%s' "$ent" | grep -oE 'com\.apple\.security\.cs\.[a-z-]+|com\.apple\.security\.get-task-allow' | sort -u || true)"
  if [[ -n "$bad" ]]; then
    fail "$(basename "$bin") carries Hardened Runtime exception entitlements: $bad"
  fi
done
echo "  OK: no Hardened Runtime exception entitlements"

echo "-- spctl (app) --"
spctl -a -t exec -vv "$APP" 2>&1 | indent || fail "Gatekeeper rejected $APP"

echo "-- stapler (app) --"
xcrun stapler validate "$APP" 2>&1 | indent || fail "no notarization ticket stapled to $APP"

for dmg in "$APP_DMG" "$CLI_DMG"; do
  echo "-- DMG: $(basename "$dmg") --"
  if [[ ! -f "$dmg" ]]; then
    fail "missing DMG: $dmg"
    continue
  fi
  spctl -a -t open --context context:primary-signature -vv "$dmg" 2>&1 | indent \
    || fail "Gatekeeper rejected $(basename "$dmg")"
  xcrun stapler validate "$dmg" 2>&1 | indent \
    || fail "no notarization ticket stapled to $(basename "$dmg")"
done

exit "$FAILED"
