#!/bin/bash
# Builds "Agent WM.app": the viewer, with the agent-harness tool inside it, so that opening the
# app starts a desktop and shows it. Usage: macos/build-app.sh [output folder, default target]
set -euo pipefail
cd "$(dirname "$0")/.."
app="${1:-target}/Agent WM.app"
cargo build --release -p harness-cli
rm -rf "$app"
mkdir -p "$app/Contents/MacOS"
swiftc -O -parse-as-library -framework AppKit macos/*.swift -o "$app/Contents/MacOS/agent-wm-view"
cp target/release/agent-harness "$app/Contents/MacOS/agent-harness"
# The program that owns the Linux system desktops can run in; agent-harness looks for it beside itself.
vm/build-helper.sh "$app/Contents/MacOS" >/dev/null
cat > "$app/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key><string>Agent WM</string>
    <key>CFBundleDisplayName</key><string>Agent WM</string>
    <key>CFBundleIdentifier</key><string>io.github.rikimasan.agent-wm</string>
    <key>CFBundleExecutable</key><string>agent-wm-view</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleShortVersionString</key><string>0.1.0</string>
    <key>CFBundleVersion</key><string>1</string>
    <key>LSMinimumSystemVersion</key><string>13.0</string>
    <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
PLIST
# Signed for this Mac only; a copy for other people needs a Developer ID and notarising.
codesign --force --sign - "$app"
echo "$app"
