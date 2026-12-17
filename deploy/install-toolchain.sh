#!/usr/bin/env bash
# Install the Rust toolchain (rustup, minimal profile) under ~/.cargo +
# ~/.rustup. Home persists across VM replacement; /usr/local does not,
# so never install the toolchain system-wide.
#
# Idempotent: exits 0 immediately if cargo is already usable.
# Downloads go through the Muse VM egress proxy.
set -uo pipefail
export PATH="$HOME/.cargo/bin:$PATH"
if command -v cargo >/dev/null 2>&1 && cargo --version >/dev/null 2>&1; then
  echo "OK toolchain present: $(rustc --version 2>/dev/null)"
  exit 0
fi
export http_proxy="${http_proxy:-http://hatch-egress-proxy:3128}"
export https_proxy="${https_proxy:-http://hatch-egress-proxy:3128}"
export HTTP_PROXY="${HTTP_PROXY:-$http_proxy}"
export HTTPS_PROXY="${HTTPS_PROXY:-$https_proxy}"
export NO_PROXY="${NO_PROXY:-localhost,127.0.0.1}"
echo "installing rustup (minimal) via egress proxy..." >&2
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
curl -fsSL https://sh.rustup.rs -o "$tmp/rustup-init.sh" || {
  echo "FAIL rustup download" >&2; exit 1; }
sh "$tmp/rustup-init.sh" -y --profile minimal --default-toolchain stable \
  --no-modify-path || { echo "FAIL rustup install" >&2; exit 1; }
export PATH="$HOME/.cargo/bin:$PATH"
cargo --version >/dev/null 2>&1 || { echo "FAIL cargo unusable after install" >&2; exit 1; }
echo "REPAIRED toolchain installed: $(rustc --version)"
