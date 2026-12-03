#!/bin/sh
# Wrap a gify binary into gify.app.
# Usage: scripts/bundle-macos.sh <path/to/gify> <output-dir>
set -eu

BIN="$1"
OUT="$2"
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
APP="$OUT/gify.app"

rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$BIN" "$APP/Contents/MacOS/gify"

# Icon: build.rs renders a 1024 px PNG into OUT_DIR.
PNG=$(find target -name gify-1024.png -path '*release*' | head -1)
if [ -n "$PNG" ]; then
  SET=$(mktemp -d)/gify.iconset
  mkdir -p "$SET"
  for s in 16 32 128 256 512; do
    sips -z $s $s "$PNG" --out "$SET/icon_${s}x${s}.png" >/dev/null
    d=$((s * 2))
    sips -z $d $d "$PNG" --out "$SET/icon_${s}x${s}@2x.png" >/dev/null
  done
  iconutil -c icns "$SET" -o "$APP/Contents/Resources/gify.icns"
fi

cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>gify</string>
  <key>CFBundleDisplayName</key><string>gify</string>
  <key>CFBundleIdentifier</key><string>io.github.s7venz.gify</string>
  <key>CFBundleExecutable</key><string>gify</string>
  <key>CFBundleIconFile</key><string>gify</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$VERSION</string>
  <key>CFBundleVersion</key><string>$VERSION</string>
  <key>LSMinimumSystemVersion</key><string>12.3</string>
  <key>LSUIElement</key><true/>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSScreenCaptureUsageDescription</key><string>gify enregistre la zone de l'écran que vous sélectionnez.</string>
</dict>
</plist>
PLIST

# Ad-hoc signature with a designated requirement on the bundle identifier
# only. By default an ad-hoc signature is identified by its hash, which
# changes with every build: macOS would then forget the screen recording
# permission after each update and keep asking for it.
codesign --force --sign - --identifier io.github.s7venz.gify \
  -r='designated => identifier "io.github.s7venz.gify"' "$APP" >/dev/null 2>&1 || true
echo "$APP"
