# agent-wm

A Wayland desktop that people and AI agents use through the same surface, plus the tooling
to see what happened when they did.

> **Status: early and experimental.** Built and used by one developer; interfaces change
> without notice. No license has been granted yet: the code is public to read, but all rights
> are reserved.

## What's here

| Component | What it is |
|---|---|
| `wm/` — **agent-wm** | A [Smithay](https://github.com/Smithay/smithay) Wayland compositor. Humans and agents drive the same windows: agents through an HTTP/JSON input API (`/act`: click, drag, scroll, type, keys) and screen capture (`/frame.png`), people through a viewer that forwards their real input. Runs headless in Docker today. |
| `vm/`, `macos/vm-helper/` — **the Mac's Linux system** | A NixOS guest (`vm/guest.nix`) and the program that boots it and links its ports to the Mac, for running desktops without Docker Desktop. Experimental. |
| `macos/`, `wm/src/bin/agent-wm-view/` — **viewers** | Windows onto an agent-wm screen for macOS (Swift, Metal) and Linux (Wayland client, OpenGL ES). agent-wm sends the screen as layers; a viewer places them on the GPU, draws nothing of its own, and forwards raw keyboard/pointer input, so the experience is the same on both. `--snapshot out.png` writes what a viewer would show, for comparing with agent-wm's own screenshot. |
| `agent-harness` | Starts and controls workspaces (`open`, `wm …`), and profiles agent sessions from Claude Code, Codex, pi and agy into flamecharts, token usage and a step-by-step "journey" (`profile`, `sessions`, `models`, `status`). |
| `blind-check` | Puts a zero-context LLM actor (Codex, Claude Code or agy) in front of a real surface (a desktop task in agent-wm, a web page, a CLI) and records objective telemetry: actions, reasoning trace, tokens, errors, frames. No LLM grading. The actor runs in its own container with only its workspace and one credential, and reaches agent-wm only through `wm-act`. |
| `data-probe` | Profiles whole CSV/TSV/JSON/NDJSON/SQLite files for schema drift, mixed types, late nulls and malformed rows. |
| `evals/wm-daily/` | Everyday desktop tasks (file tidying, reading receipts, finding a password in a photo) run through `blind-check` against agent-wm, with deterministic checks. |

## Requirements

- Rust 1.85+ (for the CLIs)
- Docker (agent-wm is built and run inside `sandbox/Dockerfile`)
- macOS with Xcode command-line tools (`swiftc`) for the macOS viewer, or a Linux Wayland session
  for `agent-wm-view`

## Build

```bash
cargo install --path crates/harness-cli                   # agent-harness, blind-check, data-probe, harness-hook
cargo install --path wm --bin agent-wm-view               # Linux only: the native viewer (macOS builds its own on first use)
docker build -t agent-harness:latest -f sandbox/Dockerfile .  # portable environment: agent-wm + agent runtimes; runs all Rust tests
```

On macOS, `macos/build-app.sh` builds `target/Agent WM.app`. Opening it starts a desktop (on
Docker, with `~/.agent-harness/desktop` as its workspace) and shows it; quitting leaves the
desktop running, and the app's menu has "Stop Desktop and Quit". The build is signed for the
Mac it was built on only.

### Desktops without Docker Desktop (macOS, experimental)

With `AGENT_HARNESS_VM=1`, `agent-harness open` and `wm up` start the desktop in a small NixOS
system the harness runs itself on Apple's Virtualization framework, and `wm down` stops it there.
Everything else (`wm act`, the viewers, `blind-check`) works as before: the desktop's port is
reachable on the Mac at the same address.

```bash
vm/build.sh                    # the Linux system (kernel + read-only disk); Nix runs in a container
vm/build-helper.sh             # agent-wm-vm, the program that owns the system, beside agent-harness
agent-harness vm load-image    # copy this Mac's agent-harness:latest image into the system
AGENT_HARNESS_VM=1 agent-harness open ~/.agent-harness/desktop
agent-harness vm stop          # desktops stop; the system's data disk keeps what was installed
```

The app has the same choice in its menu ("Start Desktops in the Built-in Linux System"), for
the next desktop it starts. The system mounts `~/.agent-harness` at the same path and runs this same harness, so a desktop
is started by the code a Linux host runs. A workspace folder elsewhere on the Mac is shared with the system when a
desktop opens it. For now building the system still needs Docker, and agents that `blind-check` starts
still run in the Mac's Docker.

The harness never reads or writes your global agent config (`~/.claude`, `~/.codex`,
`~/.gemini`, `~/.pi`). Agents in the workspace get their own homes under
`~/.agent-harness/agents/` (rules, hooks and their sessions), tools that agents build for reuse
live in `~/.agent-harness/shared-tools/`, and `agent-harness sessions`/`profile` read those
homes alongside yours.

Logins for agents in the workspace:

- **Codex** uses your `~/.codex/auth.json` (mounted read-only).
- **Claude Code** keeps its Mac login in the Keychain, which Linux can't read: run
  `claude setup-token` and save the token to `~/.agent-harness/credentials/CLAUDE_CODE_OAUTH_TOKEN`.
- **API keys** go in the same folder, one file per variable (`OPENAI_API_KEY`, `ANTHROPIC_API_KEY`,
  `GEMINI_API_KEY`). The folder is mounted read-only and exported only when an agent starts, so
  keys don't appear in `docker inspect` or `ps`.
- **agy** logs in once inside the container: `sandbox/agy-login.sh`. A blind-check agy actor uses a
  copy of that login read only by the agy binary itself, as agy's
  [terms](https://antigravity.google/terms) require for headless use from another harness.

## Use

```bash
agent-harness ~/some/project            # open a workspace on that folder and show it
agent-harness wm act look --out s.png   # what an agent sees
agent-harness wm act click 640 400      # what an agent does

agent-harness profile latest --html profile.html   # flamechart + journey of your last agent session
agent-harness profile fleet --days 14              # usage across sessions

blind-check surface --wm http://127.0.0.1:8088 --task "Find the Wi-Fi password in the photo on the desktop"
blind-check user --dir .                           # first-time-user trial of a CLI/library

data-probe export.csv events.ndjson
```

## Tests

```bash
cargo test -p harness-core -p harness-cli   # host-side Rust tests
npm test                                    # CLI black-box tests, packaging hygiene, macOS key map
```

The compositor's tests run inside the Docker build.

## Known limitations

- agent-wm renders on the CPU into a virtual output; there is no DRM/libinput backend yet, so it
  cannot be a real Linux session compositor.
- Chromium inside the container runs with `--no-sandbox` (Docker's default profile blocks its
  sandbox).
- Tested on macOS with Docker Desktop (Apple Silicon). On a native Linux Docker Engine host:
  the container runs as uid 1000, so a host user with a different uid can't write to the mounted
  folders; and servers bound only to the host's `127.0.0.1` (a `--url` dev server,
  `blind-check --file`) aren't reachable from containers.
