#!/usr/bin/env bash
# Builds dist/QUANT.app and a zip next to it. The bundle is signed ad hoc, so
# Gatekeeper still warns on other Macs until it is signed and notarized.
set -euo pipefail
cd "$(dirname "$0")/../.."

version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)
app=dist/QUANT.app

cargo build --locked --release --bin quant-linux
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp target/release/quant-linux "$app/Contents/MacOS/QUANT"

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
icons="$work/QUANT.iconset"
mkdir "$icons"
for size in 16 32 128 256; do
  sips -z "$size" "$size" ui/mark.png --out "$icons/icon_${size}x${size}.png" >/dev/null
  double=$((size * 2))
  sips -z "$double" "$double" ui/mark.png --out "$icons/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "$icons" -o "$app/Contents/Resources/QUANT.icns"

cat > "$app/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>QUANT</string>
  <key>CFBundleDisplayName</key><string>QUANT</string>
  <key>CFBundleIdentifier</key><string>io.github.noqter.quant</string>
  <key>CFBundleExecutable</key><string>QUANT</string>
  <key>CFBundleIconFile</key><string>QUANT</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$version</string>
  <key>CFBundleVersion</key><string>$version</string>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSMicrophoneUsageDescription</key><string>QUANT uses the microphone for the sound and recording tools you start.</string>
  <key>NSAudioCaptureUsageDescription</key><string>QUANT changes the volume of single apps and sends the sound of this Mac to your phone.</string>
</dict>
</plist>
EOF
plutil -lint "$app/Contents/Info.plist"
# Ad hoc signatures change with every build, so macOS may ask for permissions
# again. Set QUANT_SIGN_IDENTITY to a certificate name to keep them.
codesign --force --sign "${QUANT_SIGN_IDENTITY:--}" "$app"

zip="dist/QUANT-$version-macos-$(uname -m).zip"
rm -f "$zip"
ditto -c -k --keepParent "$app" "$zip"
echo "$zip"
