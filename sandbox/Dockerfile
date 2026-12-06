# Stage 1: build self-contained pi & codex runtimes (hidden under /usr/libexec/* so agents don't scavenge `node`)
FROM node:24-bookworm-slim AS pi-runtime

RUN mkdir -p /usr/libexec/pi-agent /usr/libexec/codex-agent /usr/libexec/claude-agent \
    && cp /usr/local/bin/node /usr/libexec/pi-agent/rt \
    && npm install -g --prefix /usr/libexec/pi-agent @earendil-works/pi-coding-agent@1.6.0 \
    && npm install -g --prefix /usr/libexec/codex-agent @openai/codex \
    && npm install -g --prefix /usr/libexec/claude-agent @anthropic-ai/claude-code \
    && npm cache clean --force \
    && PI_ENTRY=$(readlink -f /usr/libexec/pi-agent/bin/pi) \
    && printf '#!/bin/sh\n. /usr/local/lib/agent-credentials.sh\nexec /usr/libexec/pi-agent/rt "%s" "$@"\n' "$PI_ENTRY" > /usr/libexec/pi-agent/pi-wrapper \
    && chmod +x /usr/libexec/pi-agent/pi-wrapper \
    && CODEX_ENTRY=$(readlink -f /usr/libexec/codex-agent/bin/codex) \
    && printf '#!/bin/sh\n. /usr/local/lib/agent-credentials.sh\nexec /usr/libexec/pi-agent/rt "%s" "$@"\n' "$CODEX_ENTRY" > /usr/libexec/codex-agent/codex-wrapper \
    && chmod +x /usr/libexec/codex-agent/codex-wrapper \
    && CLAUDE_ENTRY=$(readlink -f /usr/libexec/claude-agent/bin/claude) \
    # Claude Code now ships a native executable (claude.exe); older releases were a Node script.
    && if [ "$(head -c 4 "$CLAUDE_ENTRY" | tail -c 3)" = "ELF" ]; then CLAUDE_RUN="exec \"$CLAUDE_ENTRY\""; \
       else CLAUDE_RUN="exec /usr/libexec/pi-agent/rt \"$CLAUDE_ENTRY\""; fi \
    && printf '#!/bin/sh\n. /usr/local/lib/agent-credentials.sh\n%s "$@"\n' "$CLAUDE_RUN" > /usr/libexec/claude-agent/claude-wrapper \
    && chmod +x /usr/libexec/claude-agent/claude-wrapper

# Stage 1b: isolated google-colab-cli runtime (kept under /usr/libexec/colab-cli so python3 isn't exposed on PATH)
FROM python:3.12-slim-bookworm AS colab-runtime

RUN python3 -m venv --copies /usr/libexec/colab-cli \
    && /usr/libexec/colab-cli/bin/pip install --no-cache-dir google-colab-cli \
    && printf '#!/bin/sh\nif [ -n "${GOOGLE_APPLICATION_CREDENTIALS:-}" ]; then\n  case " $* " in\n    *" --auth "*|*" --auth="*) exec /usr/libexec/colab-cli/bin/colab "$@" ;;\n    *) exec /usr/libexec/colab-cli/bin/colab --auth=adc "$@" ;;\n  esac\nfi\nexec /usr/libexec/colab-cli/bin/colab "$@"\n' > /usr/libexec/colab-cli/colab-wrapper \
    && chmod +x /usr/libexec/colab-cli/colab-wrapper

# Stage 1c: build headless Smithay Wayland compositor (`agent-wm`) + `harness-core`
# Same Rust as rust-toolchain.toml.
FROM rust:1.100-slim-bookworm AS wm-builder

RUN apt-get update && apt-get install -y --no-install-recommends \
    git \
    libwayland-dev \
    libxkbcommon-dev \
    pkg-config \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /src
COPY Cargo.toml Cargo.lock /src/
COPY crates/ /src/crates/
COPY wm/ /src/wm/
# Files compiled into the binaries with include_str! (viewer sources, agent rules, pi extension).
COPY macos/ /src/macos/
COPY src/rules/ /src/src/rules/
COPY extensions/ /src/extensions/
# All targets: agent-wm is a bin crate, so `--lib` alone never ran its unit tests.
RUN cargo test --locked --workspace \
    && cargo build --locked --release -p agent-wm -p harness-cli \
    && strip /src/target/release/agent-wm /src/target/release/agent-wm-view /src/target/release/harness-hook /src/target/release/data-probe /src/target/release/agent-harness /src/target/release/blind-check

# Stage 2: clean blank-slate Debian devbox with passwordless sudo and zero preinstalled language/DB toolchains
FROM debian:bookworm-slim

ENV DEBIAN_FRONTEND=noninteractive

RUN apt-get update && apt-get install -y --no-install-recommends \
    bash \
    ca-certificates \
    chromium \
    curl \
    fonts-dejavu-core \
    foot \
    git \
    gnupg \
    libatomic1 \
    libwayland-client0 \
    libwayland-server0 \
    libxkbcommon0 \
    procps \
    sudo \
    tar \
    tzdata \
    unzip \
    xz-utils \
    && ln -snf /usr/share/zoneinfo/$TZ /etc/localtime && echo $TZ > /etc/timezone \
    && rm -rf /var/lib/apt/lists/*

# Everyday desktop apps (agent-wm is a general Linux desktop WM, not a dev-only shell):
# files, text, images, PDFs, media, calculator. Wayland-native or GTK3 (Wayland backend).
# xwayland: runs apps that only speak X11 (GIMP 2, xterm); agent-wm manages their windows.
# `file` + shared-mime-info: xdg-open (no DE) needs them to detect types, else "no method available".
RUN apt-get update && apt-get install -y --no-install-recommends \
    thunar \
    mousepad \
    xwayland \
    imv \
    zathura zathura-pdf-poppler \
    mpv \
    galculator \
    nano \
    less \
    xdg-utils \
    file \
    shared-mime-info \
    dbus-user-session \
    tumbler tumbler-plugins-extra \
    adwaita-icon-theme \
    && rm -rf /var/lib/apt/lists/*

# Container limitation, not WM behavior: Docker's default profile forbids the namespaces
# Chromium's sandbox needs (even with chromium-sandbox), so Chromium runs unsandboxed here.
COPY sandbox/desktop/chromium-agent-wm.conf /etc/chromium.d/agent-wm
COPY --chmod=0755 sandbox/desktop/agent-wm-session /usr/local/bin/agent-wm-session

# Headless Wayland compositor (`agent-wm`), native Linux Wayland viewport (`agent-wm-view`), and native Rust CLI tools
COPY --from=wm-builder /src/target/release/agent-wm /usr/local/bin/agent-wm
COPY --from=wm-builder /src/target/release/agent-wm-view /usr/local/bin/agent-wm-view
COPY --from=wm-builder /src/target/release/harness-hook /usr/local/bin/harness-hook
COPY --from=wm-builder /src/target/release/data-probe /usr/local/bin/data-probe
COPY --from=wm-builder /src/target/release/agent-harness /usr/local/bin/agent-harness
COPY --from=wm-builder /src/target/release/blind-check /usr/local/bin/blind-check
RUN chmod 0755 /usr/local/bin/agent-wm /usr/local/bin/agent-wm-view /usr/local/bin/harness-hook /usr/local/bin/data-probe /usr/local/bin/agent-harness /usr/local/bin/blind-check

# Isolated pi, codex, and claude runtimes (no `node` binary exposed on PATH)
COPY --from=pi-runtime /usr/libexec/pi-agent /usr/libexec/pi-agent
COPY --from=pi-runtime /usr/libexec/codex-agent /usr/libexec/codex-agent
COPY --from=pi-runtime /usr/libexec/claude-agent /usr/libexec/claude-agent
COPY sandbox/agent-credentials.sh /usr/local/lib/agent-credentials.sh
RUN ln -s /usr/libexec/pi-agent/pi-wrapper /usr/local/bin/pi \
    && ln -s /usr/libexec/codex-agent/codex-wrapper /usr/local/bin/codex \
    && ln -s /usr/libexec/claude-agent/claude-wrapper /usr/local/bin/claude \
    && chmod -R a+rX /usr/libexec/pi-agent /usr/libexec/codex-agent /usr/libexec/claude-agent

# Isolated google-colab-cli runtime (only `colab` exposed on PATH; python3 stays off PATH)
COPY --from=colab-runtime /usr/libexec/colab-cli /usr/libexec/colab-cli
COPY --from=colab-runtime /usr/local/lib/libpython3.12.so* /usr/local/lib/
COPY --from=colab-runtime /usr/local/lib/python3.12 /usr/local/lib/python3.12
RUN ldconfig \
    && ln -s /usr/libexec/colab-cli/colab-wrapper /usr/local/bin/colab \
    && chmod -R a+rX /usr/libexec/colab-cli /usr/local/lib/python3.12

# Auto-detect local apt-cacher-ng on host (falls back cleanly to DIRECT if stopped)
RUN printf '#!/bin/bash\nif timeout 0.2 bash -c "</dev/tcp/host.docker.internal/3142" 2>/dev/null; then\n  echo "http://host.docker.internal:3142"\nelse\n  echo "DIRECT"\nfi\n' > /usr/local/bin/apt-proxy-detect \
    && chmod +x /usr/local/bin/apt-proxy-detect \
    && printf 'Acquire::http::Proxy-Auto-Detect "/usr/local/bin/apt-proxy-detect";\n' > /etc/apt/apt.conf.d/01proxy

# App store ("Software" in the Menu) so people and agents can install apps the usual way. The
# last apt step, and it keeps the package lists: both the store and `sudo apt install` need them.
# PackageKit starts on demand over the system bus that agent-wm-session brings up.
RUN apt-get update && apt-get install -y --no-install-recommends \
    gnome-software packagekit appstream polkitd \
    && appstreamcli refresh --force
COPY sandbox/desktop/49-desktop-user-installs.rules /etc/polkit-1/rules.d/49-desktop-user-installs.rules

# Realistic non-root user with passwordless sudo to install any toolchain/DB freely
RUN groupadd -g 1000 agent \
    && useradd -m -u 1000 -g 1000 -s /bin/bash agent \
    && echo "agent ALL=(ALL) NOPASSWD:ALL" > /etc/sudoers.d/agent \
    && chmod 0440 /etc/sudoers.d/agent \
    && mkdir -p \
        /home/agent/projects \
        /home/agent/.local/bin \
        /home/agent/.agent-harness/shared-tools/bin \
        /home/agent/.pi/agent \
        /home/agent/.codex \
        /home/agent/.gemini/antigravity-cli \
        /home/agent/.config/colab-cli \
        /home/agent/.npm \
        /home/agent/.cache/pip \
        /home/agent/.cache/uv \
        /home/agent/.cache/go-build \
        /home/agent/.cache/zig \
        /home/agent/.cache/ms-playwright \
        /home/agent/.cargo/registry/cache \
    && chown -R agent:agent /home/agent

USER agent
ENV HOME=/home/agent
# Keeps Claude Code's state file (.claude.json) inside its agent home instead of $HOME.
ENV CLAUDE_CONFIG_DIR=/home/agent/.claude
ENV PATH="/home/agent/.local/bin:/home/agent/.agent-harness/shared-tools/bin:${PATH}"

# Neutral commit identity so git works for agents; not tied to any person.
RUN git config --global user.name "agent-wm" \
    && git config --global user.email "agent@localhost" \
    && git config --global init.defaultBranch main \
    && echo 'export PATH="$HOME/.local/bin:$HOME/.agent-harness/shared-tools/bin:$PATH"' >> /home/agent/.profile \
    && echo 'export PATH="$HOME/.local/bin:$HOME/.agent-harness/shared-tools/bin:$PATH"' >> /home/agent/.bashrc

# Antigravity CLI (agy) for Linux arm64
RUN curl -fsSL https://antigravity.google/cli/install.sh | bash

WORKDIR /home/agent/projects
CMD ["sleep", "infinity"]
