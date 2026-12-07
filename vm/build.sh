#!/bin/bash
# Builds the Linux system desktops run in on a Mac (kernel, ramdisk, kernel arguments and the
# read-only system disk) into <harness folder>/vm/system. Nix runs in a container, so nothing
# is installed on the Mac; its store is kept in the Docker volume agent-wm-nix between builds.
# Only files git knows about are built: `git add` new ones first. vm/ is writable to the build
# so that a new input lands in vm/flake.lock.
set -euo pipefail
cd "$(dirname "$0")/.."
out="${AGENT_HARNESS_HOME:-$HOME/.agent-harness}/vm/system"
mkdir -p "$out"
docker run --rm -v agent-wm-nix:/nix -v "$PWD":/src:ro -v "$PWD/vm":/src/vm -v "$out":/out nixos/nix sh -ec '
  git config --global --add safe.directory /src
  nix --extra-experimental-features "nix-command flakes" build "git+file:///src?dir=vm#packages.aarch64-linux.default" --out-link /tmp/result
  cp -fL /tmp/result/* /out/
'
ls -l "$out"
