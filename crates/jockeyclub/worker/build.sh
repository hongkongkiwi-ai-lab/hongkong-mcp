#!/usr/bin/env bash
set -euo pipefail

# Prefer rustup's Rust 1.89 toolchain (has wasm32-unknown-unknown) over Homebrew rustc.
if command -v rustup >/dev/null 2>&1 && rustup run 1.89.0 rustc --version >/dev/null 2>&1; then
  export RUSTUP_TOOLCHAIN=1.89.0
  export PATH="$(dirname "$(rustup which rustc)"):$PATH"
fi

if ! command -v worker-build >/dev/null 2>&1; then
  echo "worker-build is required: cargo install worker-build@0.8.0" >&2
  exit 1
fi

exec worker-build --release
