#!/bin/sh
# One-time Linux agy authentication into <repo>/sandbox/.agy-auth
# Run interactively in your terminal; follow the printed OAuth URL and paste the code.
set -e
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
AUTH_DIR="$SCRIPT_DIR/.agy-auth"
mkdir -p "$AUTH_DIR"
exec docker run -it --rm \
  --hostname devbox \
  -v "$AUTH_DIR:/home/agent/.gemini/antigravity-cli" \
  "${PI_SANDBOX_IMAGE:-pi-sandbox:latest}" \
  agy
