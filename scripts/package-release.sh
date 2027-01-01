#!/usr/bin/env bash
# Package a reproducible Linux or macOS release archive for KV-Dive.
#
# Usage:
#   bash scripts/package-release.sh [--no-build] [--out-dir dist]
set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO"

NO_BUILD=0
OUT_DIR="dist"
while [[ $# -gt 0 ]]; do
  case "$1" in
    --no-build) NO_BUILD=1; shift ;;
    --out-dir) OUT_DIR="$2"; shift 2 ;;
    *) echo "Unknown argument: $1" >&2; exit 2 ;;
  esac
done

VERSION="$(awk '
  /^\[workspace\.package\]/ { in_ws=1; next }
  /^\[/ { in_ws=0 }
  in_ws && /^version[[:space:]]*=/ {
    sub(/^[^"]*"/, "", $0); sub(/".*/, "", $0); print $0; exit
  }
' "$REPO/Cargo.toml")"

if [[ -z "$VERSION" ]]; then
  echo "ERROR: could not parse [workspace.package].version from Cargo.toml" >&2
  exit 1
fi

OS_RAW="$(uname -s)"
ARCH_RAW="$(uname -m)"
case "$OS_RAW" in
  Darwin)
    PLATFORM="macos"
    case "$ARCH_RAW" in
      arm64|aarch64) ARCH="arm64" ;;
      x86_64) ARCH="x86_64" ;;
      *) ARCH="$ARCH_RAW" ;;
    esac
    ;;
  Linux)
    PLATFORM="linux"
    ARCH="$ARCH_RAW"
    if [[ "$ARCH" != "x86_64" && "$ARCH" != "aarch64" ]]; then
      echo "WARN: unexpected architecture '$ARCH', packaging anyway" >&2
    fi
    ;;
  *)
    PLATFORM="$(echo "$OS_RAW" | tr '[:upper:]' '[:lower:]')"
    ARCH="$ARCH_RAW"
    ;;
esac

if [[ "$NO_BUILD" -eq 0 ]]; then
  echo "[package-release] Building kv-dive v${VERSION} (release, locked)..."
  cargo build --release --locked --bin kv-dive
fi

TARGET_ROOT="${CARGO_TARGET_DIR:-$REPO/target}"
BIN="$TARGET_ROOT/release/kv-dive"
if [[ ! -x "$BIN" ]]; then
  echo "ERROR: release binary not found or not executable: $BIN" >&2
  exit 1
fi

GOT_VER="$("$BIN" --version | tr -d '\r\n')"
EXPECTED_VER="kv-dive ${VERSION}"
if [[ "$GOT_VER" != "$EXPECTED_VER" ]]; then
  echo "ERROR: binary reported '$GOT_VER', expected '$EXPECTED_VER'" >&2
  exit 1
fi

mkdir -p "$OUT_DIR"
PKG_NAME="kv-dive-v${VERSION}-${PLATFORM}-${ARCH}"
ARCHIVE_NAME="${PKG_NAME}.tar.gz"
ARCHIVE_PATH="${OUT_DIR}/${ARCHIVE_NAME}"

STAGE_PARENT="$(mktemp -d)"
trap 'rm -rf "$STAGE_PARENT"' EXIT
STAGE_DIR="${STAGE_PARENT}/${PKG_NAME}"
mkdir -p "$STAGE_DIR"

install -m 0755 "$BIN" "$STAGE_DIR/kv-dive"
mkdir -p "$STAGE_DIR/scripts"
if [[ "$PLATFORM" == "macos" ]]; then
  install -m 0755 "$REPO/scripts/install-macos.sh" "$STAGE_DIR/scripts/install-macos.sh"
else
  install -m 0755 "$REPO/scripts/setup-linux.sh" "$STAGE_DIR/scripts/setup-linux.sh"
  install -m 0755 "$REPO/scripts/install-linux.sh" "$STAGE_DIR/scripts/install-linux.sh"
fi
for doc in LICENSE THIRD_PARTY_NOTICES.md README.md README.zh-CN.md SECURITY.md CHANGELOG.md KV-Dive.settings.example.json; do
  if [[ ! -f "$REPO/$doc" ]]; then
    echo "ERROR: required release file missing: $doc" >&2
    exit 1
  fi
  install -m 0644 "$REPO/$doc" "$STAGE_DIR/$doc"
done

tar -czf "$ARCHIVE_PATH" -C "$STAGE_PARENT" "$PKG_NAME"

if command -v sha256sum >/dev/null 2>&1; then
  (cd "$OUT_DIR" && sha256sum "$ARCHIVE_NAME" > SHA256SUMS.txt)
else
  (cd "$OUT_DIR" && shasum -a 256 "$ARCHIVE_NAME" > SHA256SUMS.txt)
fi

echo "[package-release] Created: $ARCHIVE_PATH ($(wc -c < "$ARCHIVE_PATH" | tr -d ' ') bytes)"
echo "[package-release] SHA256:"
cat "${OUT_DIR}/SHA256SUMS.txt"
echo "[package-release] Contents:"
tar -tzf "$ARCHIVE_PATH"
