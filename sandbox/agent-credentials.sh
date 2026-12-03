# Sourced by each agent's launcher in the environment image (claude, codex, pi).
# agent-harness mounts ~/.agent-harness/credentials read-only at /run/agent-credentials, one file
# per environment variable (e.g. CLAUDE_CODE_OAUTH_TOKEN). Exporting them here, at agent start,
# keeps secrets out of `docker inspect` and the host's process list.
if [ -d /run/agent-credentials ]; then
  for f in /run/agent-credentials/*; do
    [ -f "$f" ] || continue
    name=${f##*/}
    case "$name" in '' | [0-9]* | *[!A-Z0-9_]*) continue ;; esac
    export "$name=$(cat "$f")"
  done
fi
