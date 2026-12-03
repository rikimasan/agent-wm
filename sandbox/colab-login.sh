#!/usr/bin/env bash
# One-time interactive login for Google Colab CLI (saves ADC token into gitignored sandbox/.colab-auth/).
# Uses standard Application Default Credentials with Colab scopes so headless Docker sandboxes work
# without an OS keyring.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
AUTH_DIR="${SCRIPT_DIR}/.colab-auth"
ADC_OUT="${AUTH_DIR}/adc.json"
mkdir -p "$AUTH_DIR"

if [ -d "/opt/homebrew/share/google-cloud-sdk/bin" ]; then
  export PATH="/opt/homebrew/share/google-cloud-sdk/bin:$PATH"
elif [ -d "/usr/local/share/google-cloud-sdk/bin" ]; then
  export PATH="/usr/local/share/google-cloud-sdk/bin:$PATH"
fi

if ! command -v gcloud >/dev/null 2>&1; then
  echo "gcloud CLI not found. Install it (e.g. brew install --cask google-cloud-sdk) and re-run." >&2
  exit 1
fi

echo "Authenticating Google Colab CLI (opens browser)..."
TMP_CFG="$(mktemp -d)"
trap 'rm -rf "$TMP_CFG"' EXIT
CLOUDSDK_CONFIG="$TMP_CFG" gcloud auth application-default login \
  --scopes=openid,https://www.googleapis.com/auth/cloud-platform,https://www.googleapis.com/auth/userinfo.email,https://www.googleapis.com/auth/colaboratory

cp "$TMP_CFG/application_default_credentials.json" "$ADC_OUT"
chmod 600 "$ADC_OUT"

echo "Saved Colab credentials to ${ADC_OUT}"
echo "Verifying inside ${AGENT_HARNESS_IMAGE:-agent-harness:latest} via \`colab usage\`..."
docker run --rm \
  -v "${ADC_OUT}:/home/agent/.colab-adc.json:ro" \
  -e "GOOGLE_APPLICATION_CREDENTIALS=/home/agent/.colab-adc.json" \
  ${AGENT_HARNESS_IMAGE:-agent-harness:latest} colab usage
