#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
VERSION="$(sed -n 's/^version = "\([^"]*\)"/\1/p' "$ROOT/Cargo.toml" | head -n 1)"
BINARY="${1:-$ROOT/target/release/agents-usage}"
DIST="$ROOT/dist/packages"
WORK="$ROOT/dist/.macos-package-work"
DMG_STAGE="$WORK/dmg"
APP="$DMG_STAGE/Agents Usage.app"

[[ "$(uname -s)" == Darwin ]] || { echo "macOS packaging must run on macOS." >&2; exit 1; }
test -x "$BINARY" || { echo "Missing executable: $BINARY" >&2; exit 1; }

ARCHS="$(lipo -archs "$BINARY" 2>/dev/null || uname -m)"
if [[ "$ARCHS" == *arm64* && "$ARCHS" == *x86_64* ]]; then
  ARCH_SUFFIX="universal"
else
  ARCH_SUFFIX="$(uname -m)"
fi

rm -rf "$WORK"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources" "$DIST"
install -m 0755 "$BINARY" "$APP/Contents/MacOS/agents-usage"
sed "s/@VERSION@/$VERSION/g" "$ROOT/packaging/macos/Info.plist.in" > "$APP/Contents/Info.plist"
install -m 0644 "$ROOT/packaging/linux/agents-usage.svg" "$APP/Contents/Resources/agents-usage.svg"

# Generate an .icns bundle icon from the 512x512 app icon for Finder/Spotlight.
ICONSET="$WORK/AgentsUsage.iconset"
mkdir -p "$ICONSET"
for size in 16 32 128 256 512; do
  sips -z "$size" "$size" "$ROOT/mobile/icon-512.png" --out "$ICONSET/icon_${size}x${size}.png" >/dev/null
  double=$((size * 2))
  if [[ "$double" -le 512 ]]; then
    sips -z "$double" "$double" "$ROOT/mobile/icon-512.png" --out "$ICONSET/icon_${size}x${size}@2x.png" >/dev/null
  fi
done
cp "$ROOT/mobile/icon-512.png" "$ICONSET/icon_512x512@2x.png"
iconutil -c icns "$ICONSET" -o "$APP/Contents/Resources/AgentsUsage.icns"

install -m 0644 "$ROOT/LICENSE" "$APP/Contents/Resources/LICENSE"
install -m 0644 "$ROOT/THIRD_PARTY_ASSETS.md" "$APP/Contents/Resources/"
cp -R "$ROOT/third_party" "$APP/Contents/Resources/third_party"
plutil -lint "$APP/Contents/Info.plist"
codesign --force --sign - --timestamp=none "$APP"

ZIP_OUT="$DIST/Agents_Usage-$VERSION-macos-$ARCH_SUFFIX.zip"
DMG_OUT="$DIST/Agents_Usage-$VERSION-macos-$ARCH_SUFFIX.dmg"
ditto -c -k --sequesterRsrc --keepParent "$APP" "$ZIP_OUT"
# Pass the staging folder containing Agents Usage.app so the .app bundle (not
# its inner Contents/ directory) appears at the root of the mounted DMG.
hdiutil create -quiet -volname "Agents Usage" -srcfolder "$DMG_STAGE" -ov -format UDZO "$DMG_OUT"
codesign --verify --deep --strict "$APP"
hdiutil verify -quiet "$DMG_OUT"
unzip -tq "$ZIP_OUT"
echo "macOS ZIP and DMG are ready in $DIST (ad-hoc signed, not notarized)."
