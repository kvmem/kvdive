#!/bin/sh
set -eu

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
VERSION=${KVDIVE_RUST_VERSION:-1.85.1}
RUSTUP_HOME="$ROOT/.rustup"
CARGO_HOME="$ROOT/.cargo"
RUSTUP_BIN="$CARGO_HOME/bin/rustup"

mkdir -p "$RUSTUP_HOME" "$CARGO_HOME"

if [ ! -x "$RUSTUP_BIN" ]; then
    command -v curl >/dev/null 2>&1 || {
        echo "curl is required to bootstrap the project-local Rust toolchain" >&2
        exit 1
    }
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
        | RUSTUP_HOME="$RUSTUP_HOME" CARGO_HOME="$CARGO_HOME" sh -s -- \
            -y --no-modify-path --profile minimal --default-toolchain "$VERSION"
fi

RUSTUP_HOME="$RUSTUP_HOME" CARGO_HOME="$CARGO_HOME" "$RUSTUP_BIN" \
    toolchain install "$VERSION" --profile minimal

echo "Project-local Rust $VERSION is ready."
echo "Use ./scripts/cargo-local.sh for Cargo commands."
