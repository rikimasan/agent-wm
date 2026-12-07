#!/bin/bash
# Builds agent-wm-vm, the Mac program that owns the Linux system desktops run in, beside
# agent-harness (target/release by default). Signed for this Mac only.
set -euo pipefail
cd "$(dirname "$0")/.."
out="${1:-target/release}"
mkdir -p "$out"
swiftc -O macos/vm-helper/main.swift -o "$out/agent-wm-vm"
codesign --force --sign - --entitlements macos/vm-helper/entitlements.plist "$out/agent-wm-vm"
echo "$out/agent-wm-vm"
