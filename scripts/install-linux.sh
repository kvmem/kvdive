#!/usr/bin/env bash
# One-line Linux (X11) installer & painless in-place updater for KV-Dive.
#
# Installs or upgrades KV-Dive into ~/.local/share/kv-dive (with a symlink in ~/.local/bin/kv-dive)
# while preserving existing audio models (audio/) and user settings (~/.config/kv-dive/settings.json).
#
# Usage (install or update to latest GitHub release):
#   bash scripts/install-linux.sh
#   bash scripts/install-linux.sh --mirror --preset openai
#   bash scripts/install-linux.sh --local-binary target/release/kv-dive --install-dir ~/kvdive-runtime/bin

set -euo pipefail

INSTALL_DIR="${HOME}/.local/share/kv-dive"
BIN_LINK_DIR="${HOME}/.local/bin"
REPO="kvmem/kvdive"
TAG="latest"
LOCAL_BINARY=""
SKIP_VOICE=0
SKIP_SETUP=0
USE_MIRROR=0
NO_DESKTOP_ENTRY=0
NO_STOP=0
PRESET=""
LAUNCH=0

usage() {
  cat <<'EOF'
Usage: bash scripts/install-linux.sh [OPTIONS]

Options:
  --install-dir DIR      Installation directory (default: ~/.local/share/kv-dive)
  --bin-link-dir DIR     Directory for kv-dive PATH symlink (default: ~/.local/bin; "" to skip)
  --repo OWNER/REPO      GitHub repository for release downloads (default: kvmem/kvdive)
  --tag TAG              Release tag or "latest" (default: latest)
  --local-binary PATH    Install/upgrade from a local compiled kv-dive binary (skips download)
  --skip-voice           Pass --skip-voice to setup-linux.sh
  --skip-setup           Skip running setup-linux.sh (still runs `kv-dive doctor`)
  --mirror               Pass --mirror to setup-linux.sh (China-friendly voice asset mirror)
  --preset NAME          Pass --preset NAME to setup-linux.sh (openai, anthropic, deepseek, ...)
  --no-desktop-entry     Do not write ~/.local/share/applications/kv-dive.desktop
  --no-stop              Do not stop existing processes running the target kv-dive binary
  --launch               Launch kv-dive in HUD/tray mode after installation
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
    --skip-voice) SKIP_VOICE=1; shift ;;
    --skip-setup) SKIP_SETUP=1; shift ;;
    --mirror) USE_MIRROR=1; shift ;;
    --preset) PRESET="${2:-}"; shift 2 ;;
    --no-desktop-entry) NO_DESKTOP_ENTRY=1; shift ;;
    --no-stop) NO_STOP=1; shift ;;
    --launch) LAUNCH=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown option: $1" >&2; usage >&2; exit 2 ;;
  esac
done

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
mkdir -p "$INSTALL_DIR"
INSTALL_DIR="$(cd "$INSTALL_DIR" && pwd)"
DEST_BIN="$INSTALL_DIR/kv-dive"
SETUP_SCRIPT="$INSTALL_DIR/scripts/setup-linux.sh"

echo ""
echo "=== KV-Dive Linux Installer / Updater ==="
echo "Target dir: $INSTALL_DIR"

stop_running_kvdive() {
  [[ "$NO_STOP" -eq 1 ]] && return 0
  [[ ! -e "$DEST_BIN" ]] && return 0
  local target_real
  target_real="$(readlink -f "$DEST_BIN" 2>/dev/null || echo "$DEST_BIN")"
  local pids=()
  local proc_exe pid real_exe
  for proc_exe in /proc/[0-9]*/exe; do
    [[ -L "$proc_exe" ]] || continue
    pid="${proc_exe#/proc/}"
    pid="${pid%/exe}"
    [[ "$pid" == "$$" ]] && continue
    real_exe="$(readlink -f "$proc_exe" 2>/dev/null || true)"
    if [[ "$real_exe" == "$target_real" || "$real_exe" == "${target_real} (deleted)" ]]; then
      pids+=("$pid")
    fi
  done
  if [[ ${#pids[@]} -gt 0 ]]; then
    echo "[STOP] Stopping running kv-dive instance(s) at $DEST_BIN: ${pids[*]}"
    kill "${pids[@]}" 2>/dev/null || true
    sleep 0.6
    for pid in "${pids[@]}"; do
      if kill -0 "$pid" 2>/dev/null; then
        kill -9 "$pid" 2>/dev/null || true
      fi
    done
    sleep 0.2
  fi
}

backup_existing_bin() {
  if [[ -f "$DEST_BIN" ]]; then
    cp -f "$DEST_BIN" "${DEST_BIN}.bak"
    echo "[BACKUP] Saved previous binary to ${DEST_BIN}.bak"
  fi
}

if [[ -n "$LOCAL_BINARY" ]]; then
  if [[ ! -f "$LOCAL_BINARY" ]]; then
    echo "[ERR] Local binary not found: $LOCAL_BINARY" >&2
    exit 1
  fi
  SRC_BIN="$(readlink -f "$LOCAL_BINARY" 2>/dev/null || echo "$LOCAL_BINARY")"
  stop_running_kvdive
  backup_existing_bin
  install -m 0755 "$SRC_BIN" "$DEST_BIN"
  if [[ -f "$SCRIPT_DIR/setup-linux.sh" ]]; then
    mkdir -p "$INSTALL_DIR/scripts"
    cp -f "$SCRIPT_DIR/setup-linux.sh" "$SETUP_SCRIPT"
    chmod +x "$SETUP_SCRIPT"
  fi
  echo "[OK] Updated kv-dive from local build ($SRC_BIN)"
else
  command -v curl >/dev/null 2>&1 || { echo "[ERR] curl is required for release downloads" >&2; exit 1; }
  command -v python3 >/dev/null 2>&1 || { echo "[ERR] python3 is required to parse GitHub release metadata" >&2; exit 1; }
  command -v tar >/dev/null 2>&1 || { echo "[ERR] tar is required to unpack release archives" >&2; exit 1; }

  if [[ "$TAG" == "latest" ]]; then
    API_URL="https://api.github.com/repos/${REPO}/releases/latest"
  else
    API_URL="https://api.github.com/repos/${REPO}/releases/tags/${TAG}"
  fi

  echo "[CHECK] Querying release metadata: $API_URL"
  TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/kvdive-install.XXXXXX")"
  trap 'rm -rf "$TMP_DIR"' EXIT

  META_JSON="$TMP_DIR/release.json"
  curl -fsSL --retry 2 --connect-timeout 15 -H "User-Agent: kv-dive-linux-installer" "$API_URL" -o "$META_JSON"

  readarray -t ASSET_INFO < <(python3 - "$META_JSON" <<'PY'
import json, re, sys
with open(sys.argv[1], encoding="utf-8") as f:
    rel = json.load(f)
tag = rel.get("tag_name", "unknown")
assets = rel.get("assets", [])
tar_asset = next((a for a in assets if re.match(r"^kv-dive-.*-linux-x86_64\.tar\.gz$", a.get("name", ""))), None)
if not tar_asset:
    sys.exit(f"No Linux x86_64 .tar.gz asset found in release {tag}")
sums_asset = next((a for a in assets if a.get("name") == "SHA256SUMS.txt"), None)
print(tag)
print(tar_asset["name"])
print(tar_asset["browser_download_url"])
print(sums_asset["browser_download_url"] if sums_asset else "")
PY
  )

  REL_TAG="${ASSET_INFO[0]}"
  TAR_NAME="${ASSET_INFO[1]}"
  TAR_URL="${ASSET_INFO[2]}"
  SUMS_URL="${ASSET_INFO[3]:-}"
  TAR_PATH="$TMP_DIR/$TAR_NAME"

  echo "[DL] ${TAR_NAME} (${REL_TAG})..."
  curl -fL --retry 2 --connect-timeout 15 --progress-bar -o "$TAR_PATH" "$TAR_URL"

  if [[ -n "$SUMS_URL" ]]; then
    SUMS_PATH="$TMP_DIR/SHA256SUMS.txt"
    curl -fsSL --retry 2 --connect-timeout 15 -o "$SUMS_PATH" "$SUMS_URL"
    EXPECTED_HASH="$(awk -v name="$TAR_NAME" '$2 == name || $2 == "*"name { print tolower($1); exit }' "$SUMS_PATH")"
    if [[ -n "$EXPECTED_HASH" ]]; then
      ACTUAL_HASH="$(sha256sum "$TAR_PATH" | awk '{print tolower($1)}')"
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

  stop_running_kvdive
  backup_existing_bin
  for item in "$PKG_ROOT"/*; do
    base="$(basename "$item")"
    # Preserve existing downloaded local audio models across in-place upgrades.
    if [[ "$base" == "audio" && -d "$INSTALL_DIR/audio" ]]; then
      continue
    fi
    rm -rf "${INSTALL_DIR:?}/${base:?}"
    cp -a "$item" "$INSTALL_DIR/$base"
  done
  chmod +x "$DEST_BIN"
  echo "[OK] Installed ${REL_TAG} into $INSTALL_DIR"
fi

# Create or update ~/.local/bin/kv-dive symlink when distinct from INSTALL_DIR.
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

# Install desktop launcher entry (preserving user settings and audio/).
if [[ "$NO_DESKTOP_ENTRY" -eq 0 ]]; then
  APP_DIR="${HOME}/.local/share/applications"
  mkdir -p "$APP_DIR"
  cat > "$APP_DIR/kv-dive.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=KV-Dive
Comment=Zero-latency voice-and-vision desktop assistant
Exec=${DEST_BIN} --mic
Terminal=false
Categories=Utility;Accessibility;
StartupNotify=false
EOF
  echo "[OK] Wrote desktop entry $APP_DIR/kv-dive.desktop"
fi

echo "[VER] $("$DEST_BIN" --version 2>&1 || true)"

if [[ "$SKIP_SETUP" -eq 0 && -f "$SETUP_SCRIPT" ]]; then
  SETUP_ARGS=(--non-interactive)
  [[ "$SKIP_VOICE" -eq 1 ]] && SETUP_ARGS+=(--skip-voice)
  [[ "$USE_MIRROR" -eq 1 ]] && SETUP_ARGS+=(--mirror)
  [[ -n "$PRESET" ]] && SETUP_ARGS+=(--preset "$PRESET")
  bash "$SETUP_SCRIPT" "${SETUP_ARGS[@]}"
else
  echo ""
  echo "=== Running kv-dive doctor ==="
  "$DEST_BIN" doctor || true
fi

if [[ "$LAUNCH" -eq 1 ]]; then
  nohup "$DEST_BIN" --mic >/dev/null 2>&1 &
  echo "[OK] KV-Dive launched in background."
fi
