#!/bin/sh
# Builds Form.swift into "$1/Tapify Form.app".
set -eu
app="$1/Tapify Form.app"
mkdir -p "$app/Contents/MacOS"
swiftc -O -o "$app/Contents/MacOS/form" "$(dirname "$0")/Form.swift"
cat > "$app/Contents/Info.plist" <<P
<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict><key>CFBundleExecutable</key><string>form</string><key>CFBundleIdentifier</key><string>dev.tapify.form</string>
<key>CFBundleName</key><string>Tapify Form</string><key>CFBundlePackageType</key><string>APPL</string><key>NSHighResolutionCapable</key><true/></dict></plist>
P
codesign -s - --force "$app" 2>/dev/null
echo "$app"
