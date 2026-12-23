#!/bin/sh
# Builds target/Groove.app. Usage: sh macos/bundle.sh
set -eu
cd "$(dirname "$0")/.."
cargo build --release --locked
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)
app=target/Groove.app
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "${CARGO_TARGET_DIR:-target}/release/groove" "$app/Contents/MacOS/groove"
cp macos/Groove.icns "$app/Contents/Resources/Groove.icns"
cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>Groove</string>
  <key>CFBundleDisplayName</key><string>Groove</string>
  <key>CFBundleIdentifier</key><string>com.torstenalbrecht.groove</string>
  <key>CFBundleExecutable</key><string>groove</string>
  <key>CFBundleIconFile</key><string>Groove</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$version</string>
  <key>CFBundleVersion</key><string>$version</string>
  <key>LSApplicationCategoryType</key><string>public.app-category.music</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSLocalNetworkUsageDescription</key><string>Damit die Spotify-App beim Einrichten das Gerät „Groove“ findet.</string>
  <key>NSBonjourServices</key><array><string>_spotify-connect._tcp</string></array>
</dict>
</plist>
PLIST
# An ad hoc signature is enough on the computer that built the app.
if command -v codesign >/dev/null; then codesign --force --sign - "$app"; fi
echo "Fertig: $app"
