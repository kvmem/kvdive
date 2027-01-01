#!/usr/bin/env bash
# One-line macOS (Apple Silicon / arm64) installer & painless in-place updater for KV-Dive.
#
# Installs or upgrades KV-Dive into ~/.local/share/kv-dive (with a symlink in ~/.local/bin/kv-dive)
# while preserving existing user settings (~/.config/kv-dive/settings.json) and optional audio/.
#
# Usage (install or update to latest GitHub release):
#   bash scripts/install-macos.sh
#   bash scripts/install-macos.sh --preset deepseek
#   bash scripts/install-macos.sh --local-binary target/release/kv-dive

set -euo pipefail

INSTALL_DIR="${HOME}/.local/share/kv-dive"
BIN_LINK_DIR="${HOME}/.local/bin"
REPO="kvmem/kvdive"
TAG="latest"
LOCAL_BINARY=""
PRESET=""
SKIP_DOCTOR=0

usage() {
  cat <<'EOF'
Usage: bash scripts/install-macos.sh [OPTIONS]

Options:
  --install-dir DIR      Installation directory (default: ~/.local/share/kv-dive)
  --bin-link-dir DIR     Directory for kv-dive PATH symlink (default: ~/.local/bin; "" to skip)
  --repo OWNER/REPO      GitHub repository for release downloads (default: kvmem/kvdive)
  --tag TAG              Release tag or "latest" (default: latest)
  --local-binary PATH    Install/upgrade from a local compiled kv-dive binary (skips download)
  --preset NAME          Run `kv-dive init --preset NAME --yes` after installation
  --skip-doctor          Skip running `kv-dive doctor` after installation
  -h, --help             Show this help
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --install-dir) INSTALL_DIR="${2:-}"; shift 2 ;;
    --bin-link-dir) BIN_LINK_DIR="${2:-}"; shift 2 ;;
    --repo) REPO="${2:-}"; shift 2 ;;
    --tag) TAG="${2:-}"; shift 2 ;;
    --local-binary) LOCAL_BINARY="${2:-}"; shift 2 ;;
    --preset) PRESET="${2:-}"; shift 2 ;;
    --skip-doctor) SKIP_DOCTOR=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown option: $1" >&2; usage >&2; exit 2 ;;
  esac
done

ARCH_RAW="$(uname -m)"
case "$ARCH_RAW" in
  arm64|aarch64) ARCH="arm64" ;;
  x86_64) ARCH="x86_64" ;;
  *) echo "[ERR] Unsupported macOS architecture: $ARCH_RAW" >&2; exit 1 ;;
esac

mkdir -p "$INSTALL_DIR"
INSTALL_DIR="$(cd "$INSTALL_DIR" && pwd)"
DEST_BIN="$INSTALL_DIR/kv-dive"

echo ""
echo "=== KV-Dive macOS Installer / Updater ($ARCH) ==="
echo "Target dir: $INSTALL_DIR"

if [[ -f "$DEST_BIN" ]]; then
  cp -f "$DEST_BIN" "${DEST_BIN}.bak"
  echo "[BACKUP] Saved previous binary to ${DEST_BIN}.bak"
fi

if [[ -n "$LOCAL_BINARY" ]]; then
  if [[ ! -f "$LOCAL_BINARY" ]]; then
    echo "[ERR] Local binary not found: $LOCAL_BINARY" >&2
    exit 1
  fi
  install -m 0755 "$LOCAL_BINARY" "$DEST_BIN"
  echo "[OK] Installed kv-dive from local build ($LOCAL_BINARY)"
else
  command -v curl >/dev/null 2>&1 || { echo "[ERR] curl is required" >&2; exit 1; }
  command -v python3 >/dev/null 2>&1 || { echo "[ERR] python3 is required" >&2; exit 1; }
  command -v tar >/dev/null 2>&1 || { echo "[ERR] tar is required" >&2; exit 1; }

  if [[ "$TAG" == "latest" ]]; then
    API_URL="https://api.github.com/repos/${REPO}/releases/latest"
  else
    API_URL="https://api.github.com/repos/${REPO}/releases/tags/${TAG}"
  fi

  echo "[CHECK] Querying release metadata: $API_URL"
  TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/kvdive-macos-install.XXXXXX")"
  trap 'rm -rf "$TMP_DIR"' EXIT

  META_JSON="$TMP_DIR/release.json"
  curl -fsSL --retry 2 --connect-timeout 15 -H "User-Agent: kv-dive-macos-installer" "$API_URL" -o "$META_JSON"

  INFO_FILE="$TMP_DIR/asset_info.txt"
  python3 - "$META_JSON" "$ARCH" > "$INFO_FILE" <<'PY'
import json, re, sys
with open(sys.argv[1], encoding="utf-8") as f:
    rel = json.load(f)
arch = sys.argv[2]
tag = rel.get("tag_name", "unknown")
assets = rel.get("assets", [])
pat = rf"^kv-dive-.*-macos-{re.escape(arch)}\.tar\.gz$"
tar_asset = next((a for a in assets if re.match(pat, a.get("name", ""))), None)
if not tar_asset:
    sys.exit(f"No macOS {arch} .tar.gz asset found in release {tag}")
sums_asset = next((a for a in assets if a.get("name") == "SHA256SUMS.txt"), None)
print(tag)
print(tar_asset["name"])
print(tar_asset["browser_download_url"])
print(sums_asset["browser_download_url"] if sums_asset else "")
PY

  REL_TAG="$(sed -n '1p' "$INFO_FILE")"
  TAR_NAME="$(sed -n '2p' "$INFO_FILE")"
  TAR_URL="$(sed -n '3p' "$INFO_FILE")"
  SUMS_URL="$(sed -n '4p' "$INFO_FILE")"
  TAR_PATH="$TMP_DIR/$TAR_NAME"

  echo "[DL] ${TAR_NAME} (${REL_TAG})..."
  curl -fL --retry 2 --connect-timeout 15 --progress-bar -o "$TAR_PATH" "$TAR_URL"

  if [[ -n "$SUMS_URL" ]]; then
    SUMS_PATH="$TMP_DIR/SHA256SUMS.txt"
    curl -fsSL --retry 2 --connect-timeout 15 -o "$SUMS_PATH" "$SUMS_URL"
    EXPECTED_HASH="$(awk -v name="$TAR_NAME" '$2 == name || $2 == "*"name { print tolower($1); exit }' "$SUMS_PATH")"
    if [[ -n "$EXPECTED_HASH" ]]; then
      ACTUAL_HASH="$(shasum -a 256 "$TAR_PATH" | awk '{print tolower($1)}')"
      if [[ "$ACTUAL_HASH" != "$EXPECTED_HASH" ]]; then
        echo "[ERR] SHA-256 verification failed! expected=$EXPECTED_HASH actual=$ACTUAL_HASH" >&2
        exit 1
      fi
      echo "[OK] SHA-256 verified (${ACTUAL_HASH:0:12}...)"
    fi
  fi

  UNPACK_DIR="$TMP_DIR/unpacked"
  mkdir -p "$UNPACK_DIR"
  tar -xzf "$TAR_PATH" -C "$UNPACK_DIR"
  EXTRACTED_BIN="$(find "$UNPACK_DIR" -type f -name kv-dive | head -n 1)"
  if [[ -z "$EXTRACTED_BIN" ]]; then
    echo "[ERR] Release archive did not contain a kv-dive binary" >&2
    exit 1
  fi
  PKG_ROOT="$(dirname "$EXTRACTED_BIN")"

  for item in "$PKG_ROOT"/*; do
    base="$(basename "$item")"
    if [[ "$base" == "audio" && -d "$INSTALL_DIR/audio" ]]; then
      continue
    fi
    rm -rf "${INSTALL_DIR:?}/${base:?}"
    cp -a "$item" "$INSTALL_DIR/$base"
  done
  chmod +x "$DEST_BIN"
  xattr -dr com.apple.quarantine "$INSTALL_DIR" 2>/dev/null || true
  echo "[OK] Installed ${REL_TAG} into $INSTALL_DIR"
fi

if [[ -n "$BIN_LINK_DIR" ]]; then
  mkdir -p "$BIN_LINK_DIR"
  BIN_LINK_DIR_REAL="$(cd "$BIN_LINK_DIR" && pwd)"
  if [[ "$BIN_LINK_DIR_REAL" != "$INSTALL_DIR" ]]; then
    ln -sf "$DEST_BIN" "$BIN_LINK_DIR_REAL/kv-dive"
    echo "[OK] Linked $BIN_LINK_DIR_REAL/kv-dive -> $DEST_BIN"
  fi
  case ":${PATH}:" in
    *":${BIN_LINK_DIR_REAL}:"*) ;;
    *)
      echo "[NOTE] Add ${BIN_LINK_DIR_REAL} to your PATH (e.g. export PATH=\"\$HOME/.local/bin:\$PATH\")"
      ;;
  esac
fi

echo "[VER] $("$DEST_BIN" --version 2>&1 || true)"

if [[ -n "$PRESET" ]]; then
  "$DEST_BIN" init --preset "$PRESET" --yes || true
fi

if [[ "$SKIP_DOCTOR" -eq 0 ]]; then
  echo ""
  echo "=== Running kv-dive doctor ==="
  "$DEST_BIN" doctor || true
fi

echo ""
echo "Next steps on macOS:"
echo "  1. Grant Screen Recording & Accessibility to your terminal in System Settings -> Privacy & Security"
echo "  2. Configure a cloud or local model:  kv-dive init --preset deepseek"
echo "  3. Mount as MCP tool (Claude/Codex):  kv-dive mcp-config --client claude-code --install"
