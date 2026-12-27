#!/bin/sh
set -eu

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
TOOLCHAIN=${KVDIVE_RUST_TOOLCHAIN:-1.85.1-aarch64-apple-darwin}
CARGO_BIN="$ROOT/.rustup/toolchains/$TOOLCHAIN/bin/cargo"

if [ ! -x "$CARGO_BIN" ]; then
    echo "Project-local Rust is missing at $CARGO_BIN" >&2
    echo "Install Rust 1.85.1 into .rustup and .cargo, then retry." >&2
    exit 1
fi

export RUSTUP_HOME="$ROOT/.rustup"
export CARGO_HOME="$ROOT/.cargo"
exec "$CARGO_BIN" "$@"
