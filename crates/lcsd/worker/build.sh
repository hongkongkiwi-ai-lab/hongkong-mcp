#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")"
export PATH="$HOME/.cargo/bin:$PATH"

# Prefer Rust 1.89 when installed via rustup because it tracks the wasm32-unknown-unknown target used for deployment.
if command -v rustup >/dev/null 2>&1 && rustup run 1.89.0 rustc --version >/dev/null 2>&1; then
  export RUSTUP_TOOLCHAIN=1.89.0
  export PATH="$(dirname "$(rustup which rustc)"):$PATH"
fi

if ! command -v worker-build >/dev/null 2>&1; then
  echo "worker-build is required: cargo install worker-build@0.8.0" >&2
  exit 1
fi

exec worker-build --release
