#!/bin/sh
# One-time Linux agy login for agents in the workspace, stored in the harness's agy home
# (~/.agent-harness/agents/.gemini/antigravity-cli). Run it in your terminal; follow the
# printed OAuth URL and paste the code.
set -e
AUTH_DIR="${AGENT_HARNESS_HOME:-$HOME/.agent-harness}/agents/.gemini/antigravity-cli"
mkdir -p "$AUTH_DIR"
exec docker run -it --rm \
  --hostname devbox \
  -v "$AUTH_DIR:/home/agent/.gemini/antigravity-cli" \
  "${AGENT_HARNESS_IMAGE:-agent-harness:latest}" \
  agy
