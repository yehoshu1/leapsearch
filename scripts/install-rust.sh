#!/usr/bin/env bash
# Install a Rust toolchain via rustup for building LeapSearch.
set -euo pipefail

log() { printf '\n== %s ==\n' "$*"; }

export CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}"
export RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"
export PATH="$CARGO_HOME/bin:$PATH"

if ! command -v rustup >/dev/null 2>&1; then
  log "Installing rustup"
  if command -v curl >/dev/null 2>&1; then
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
      | sh -s -- -y --profile minimal --default-toolchain stable
  elif command -v wget >/dev/null 2>&1; then
    wget -qO- https://sh.rustup.rs \
      | sh -s -- -y --profile minimal --default-toolchain stable
  else
    echo "error: curl or wget is required to install rustup" >&2
    exit 1
  fi
else
  log "Rustup already present"
fi

log "Ensuring stable toolchain with rustfmt and clippy"
rustup toolchain install stable --profile minimal --component rustfmt --component clippy
rustup default stable

log "Done"
echo "Rust: $(rustc --version)"
echo "Cargo: $(cargo --version)"
