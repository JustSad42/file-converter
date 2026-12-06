#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."
version=$(sed -n 's/^version = "\([^"]*\)"/\1/p' rust/Cargo.toml | head -n 1)
binary=${1:-rust/target/release/FileConverter}
[[ "$(lipo -archs "$binary")" == arm64 ]]
minimum_os=$(xcrun vtool -show-build "$binary" | awk '$1 == "minos" { print $2; exit }')
test -n "$minimum_os"
staging=$(mktemp -d)
trap 'rm -rf "$staging"' EXIT
app="$staging/File Converter.app"
mkdir -p "$app/Contents/MacOS" dist
install -m 755 "$binary" "$app/Contents/MacOS/FileConverter"
cat > "$app/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>File Converter</string>
  <key>CFBundleDisplayName</key><string>File Converter</string>
  <key>CFBundleIdentifier</key><string>io.github.justsad42.file-converter</string>
  <key>CFBundleExecutable</key><string>FileConverter</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleVersion</key><string>$version</string>
  <key>CFBundleShortVersionString</key><string>$version</string>
  <key>LSMinimumSystemVersion</key><string>$minimum_os</string>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
EOF
plutil -lint "$app/Contents/Info.plist"

if [[ -n ${MACOS_SIGNING_IDENTITY:-} ]]; then
    codesign --force --keychain "${SIGNING_KEYCHAIN:?}" --sign "$MACOS_SIGNING_IDENTITY" --options runtime --timestamp "$app"
else
    codesign --force --sign - "$app"
fi
codesign --verify --strict --verbose=2 "$app"
ln -s /Applications "$staging/Applications"
dmg="dist/FileConverter-$version-macOS-arm64.dmg"
hdiutil create -ov -volname "File Converter" -srcfolder "$staging" -format UDZO "$dmg"
if [[ -n ${MACOS_SIGNING_IDENTITY:-} ]]; then
    codesign --force --keychain "$SIGNING_KEYCHAIN" --sign "$MACOS_SIGNING_IDENTITY" --timestamp "$dmg"
    codesign --verify --strict --verbose=2 "$dmg"
fi
