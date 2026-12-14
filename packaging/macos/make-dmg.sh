#!/bin/sh
# Wrap a built momcozy-desktop binary into "Momcozy Desktop.app" inside a
# drag-to-Applications disk image.
# Usage: packaging/macos/make-dmg.sh <binary> <version, e.g. v0.4.0> <output.dmg> [license files...]
# License files are copied into Contents/Resources so they stay with the installed app.
set -eu
binary=$1 version=${2#v} output=$3
shift 3
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
app="$work/dmg/Momcozy Desktop.app"
mkdir -p "$app/Contents/MacOS"
cp "$binary" "$app/Contents/MacOS/momcozy-desktop"
# The program shows its window in the browser. Start it in the background so
# the launcher exits and a later double-click can open another window.
cat > "$app/Contents/MacOS/launcher" <<'LAUNCHER'
#!/bin/sh
"$(dirname "$0")/momcozy-desktop" </dev/null >/dev/null 2>&1 &
LAUNCHER
chmod 755 "$app/Contents/MacOS/launcher" "$app/Contents/MacOS/momcozy-desktop"
mkdir -p "$app/Contents/Resources"
for file in "$@"; do cp "$file" "$app/Contents/Resources/"; done
cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>Momcozy Desktop</string>
  <key>CFBundleDisplayName</key><string>Momcozy Desktop</string>
  <key>CFBundleIdentifier</key><string>io.github.gamewalker.momcozy-desktop</string>
  <key>CFBundleExecutable</key><string>launcher</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$version</string>
  <key>CFBundleVersion</key><string>$version</string>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>LSUIElement</key><true/>
</dict>
</plist>
PLIST
plutil -lint "$app/Contents/Info.plist" >/dev/null
# Ad-hoc signature: required on Apple Silicon; there is no Developer ID here.
codesign --force --deep --sign - "$app"
ln -s /Applications "$work/dmg/Applications"
rm -f "$output"
hdiutil create -quiet -volname "Momcozy Desktop" -srcfolder "$work/dmg" -format UDZO "$output"
