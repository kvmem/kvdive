#!/usr/bin/env bash
# One-click Linux (X11) setup wizard for KV-Dive (zero-VRAM local voice + settings init).
#
# Installs into ./audio/ (or --audio-dir):
#   - silero_vad.onnx                              (~2.2 MB, Silero VAD)
#   - libsherpa-onnx-c-api.so + libonnxruntime.so  (~35 MB, sherpa-onnx v2.0.4 shared CPU)
#   - sense-voice/model.int8.onnx + tokens.txt     (~228 MB, SenseVoice-Small INT8 CPU ASR)
# Initializes ~/.config/kv-dive/settings.json (preserving existing keys) and ~/KV-Dive-Workspace,
# optionally installs Debian/Ubuntu desktop enhancement packages, and runs `kv-dive doctor`.
#
# Usage:
#   bash scripts/setup-linux.sh
#   bash scripts/setup-linux.sh --mirror
#   bash scripts/setup-linux.sh --skip-voice --endpoint-url "https://api.example.com/v1" --model "qwen-vl-max" --api-key "sk-..."
#   bash scripts/setup-linux.sh --non-interactive --mirror --install-deps

set -euo pipefail

USE_MIRROR=0
SKIP_VOICE=0
INSTALL_DEPS=0
NON_INTERACTIVE=0
PRESET=""
ENDPOINT_URL=""
API_MODE=""
MODEL=""
API_KEY=""
AUDIO_DIR=""
SETTINGS_PATH="${KVDIVE_SETTINGS:-}"

usage() {
  cat <<'EOF'
Usage: bash scripts/setup-linux.sh [OPTIONS]

Options:
  --mirror                Prefer China-friendly mirror (hf-mirror.com) for VAD/ASR models
  --skip-voice            Skip downloading voice assets (~252 MB); Alt+Space text mode still works
  --preset NAME           Provider preset: kvmem, deepseek, gemini, zhipu, dashscope, openai, anthropic, openrouter, ollama, llama-server, minicpm-o
  --endpoint-url URL      Multimodal LLM base URL (default: http://127.0.0.1:18200)
  --api-mode MODE         Wire protocol: openai_compatible (default), openai_responses, or anthropic_messages
  --model NAME            Model ID sent to the endpoint (default: qwen4-35b-a3b)
  --api-key KEY           Optional API bearer key written to settings.json (chmod 600)
  --audio-dir DIR         Target directory for voice assets (default: <install_root>/audio)
  --settings PATH         Target settings.json path (default: ~/.config/kv-dive/settings.json)
  --install-deps          Install optional Ubuntu/Debian desktop packages (WebKit2 HUD, AT-SPI2, PulseAudio)
  --non-interactive       Do not prompt for confirmation
  -h, --help              Show this help
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --mirror) USE_MIRROR=1; shift ;;
    --skip-voice) SKIP_VOICE=1; shift ;;
    --install-deps) INSTALL_DEPS=1; shift ;;
    --non-interactive) NON_INTERACTIVE=1; shift ;;
    --preset) PRESET="${2:-}"; shift 2 ;;
    --endpoint-url) ENDPOINT_URL="${2:-}"; shift 2 ;;
    --api-mode) API_MODE="${2:-}"; shift 2 ;;
    --model) MODEL="${2:-}"; shift 2 ;;
    --api-key) API_KEY="${2:-}"; shift 2 ;;
    --audio-dir) AUDIO_DIR="${2:-}"; shift 2 ;;
    --settings) SETTINGS_PATH="${2:-}"; shift 2 ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown option: $1" >&2; usage >&2; exit 2 ;;
  esac
done

# Apply built-in provider preset defaults when --preset is passed (explicit flags win)
if [[ -n "$PRESET" ]]; then
  case "${PRESET,,}" in
    openai)
      : "${ENDPOINT_URL:=https://api.openai.com}"
      : "${API_MODE:=openai_responses}"
      : "${MODEL:=gpt-4o}"
      : "${API_KEY:=${OPENAI_API_KEY:-}}"
      ;;
    anthropic|claude)
      : "${ENDPOINT_URL:=https://api.anthropic.com}"
      : "${API_MODE:=anthropic_messages}"
      : "${MODEL:=claude-sonnet-4-20250514}"
      : "${API_KEY:=${ANTHROPIC_API_KEY:-}}"
      ;;
    dashscope|bailian|qwen)
      : "${ENDPOINT_URL:=https://dashscope.aliyuncs.com/compatible-mode}"
      : "${API_MODE:=openai_compatible}"
      : "${MODEL:=qwen-vl-max}"
      : "${API_KEY:=${DASHSCOPE_API_KEY:-}}"
      ;;
    openrouter)
      : "${ENDPOINT_URL:=https://openrouter.ai/api/v1}"
      : "${API_MODE:=openai_compatible}"
      : "${MODEL:=openai/gpt-4o}"
      : "${API_KEY:=${OPENROUTER_API_KEY:-}}"
      ;;
    gemini|google|aistudio)
      : "${ENDPOINT_URL:=https://generativelanguage.googleapis.com/v1beta/openai}"
      : "${API_MODE:=openai_compatible}"
      : "${MODEL:=gemini-2.5-flash}"
      : "${API_KEY:=${GEMINI_API_KEY:-}}"
      ;;
    zhipu|glm|bigmodel)
      : "${ENDPOINT_URL:=https://open.bigmodel.cn/api/paas/v4}"
      : "${API_MODE:=openai_compatible}"
      : "${MODEL:=glm-4v-flash}"
      : "${API_KEY:=${ZHIPU_API_KEY:-}}"
      ;;
    deepseek|ds)
      : "${ENDPOINT_URL:=https://api.deepseek.com}"
      : "${API_MODE:=openai_compatible}"
      : "${MODEL:=deepseek-chat}"
      : "${API_KEY:=${DEEPSEEK_API_KEY:-}}"
      ;;
    ollama)
      : "${ENDPOINT_URL:=http://127.0.0.1:11434}"
      : "${API_MODE:=openai_compatible}"
      : "${MODEL:=qwen2.5vl:7b}"
      ;;
    llama-server|llama.cpp|vllm)
      : "${ENDPOINT_URL:=http://127.0.0.1:8080}"
      : "${API_MODE:=openai_compatible}"
      : "${MODEL:=local-vlm}"
      ;;
    minicpm-o|minicpm)
      : "${ENDPOINT_URL:=http://127.0.0.1:18088}"
      : "${API_MODE:=openai_compatible}"
      : "${MODEL:=minicpm-o-5.5}"
      ;;
    kvmem|local)
      : "${ENDPOINT_URL:=http://127.0.0.1:18200}"
      : "${API_MODE:=openai_compatible}"
      : "${MODEL:=qwen4-35b-a3b}"
      ;;
    *)
      echo "Unknown --preset '$PRESET'. Expected: kvmem, deepseek, gemini, zhipu, dashscope, openai, anthropic, openrouter, ollama, llama-server, minicpm-o" >&2
      exit 2
      ;;
  esac
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
if [[ ! -x "$ROOT_DIR/kv-dive" && -x "$SCRIPT_DIR/kv-dive" ]]; then
  ROOT_DIR="$SCRIPT_DIR"
fi

if [[ -z "$AUDIO_DIR" ]]; then
  AUDIO_DIR="$ROOT_DIR/audio"
fi
SENSE_DIR="$AUDIO_DIR/sense-voice"

if [[ -z "$SETTINGS_PATH" ]]; then
  SETTINGS_PATH="${XDG_CONFIG_HOME:-$HOME/.config}/kv-dive/settings.json"
fi

echo ""
echo "=== KV-Dive Linux Setup ==="
echo "Install root : $ROOT_DIR"
echo "Audio dir    : $AUDIO_DIR"
echo "Settings     : $SETTINGS_PATH"
echo ""

# Optional Debian/Ubuntu desktop enhancement dependencies
if [[ "$INSTALL_DEPS" -eq 1 ]]; then
  if command -v apt-get >/dev/null 2>&1; then
    WEBKIT_PKG="gir1.2-webkit2-4.1"
    if ! apt-cache show "$WEBKIT_PKG" >/dev/null 2>&1; then
      WEBKIT_PKG="gir1.2-webkit2-4.0"
    fi
    PKGS=(python3 python3-gi gir1.2-atspi-2.0 "$WEBKIT_PKG" pulseaudio-utils xclip curl bzip2)
    echo "[DEPS] Installing optional desktop packages: ${PKGS[*]}"
    if [[ "$(id -u)" -eq 0 ]]; then
      apt-get update && apt-get install -y "${PKGS[@]}"
    elif command -v sudo >/dev/null 2>&1; then
      if [[ "$NON_INTERACTIVE" -eq 1 ]]; then
        sudo -n apt-get update && sudo -n apt-get install -y "${PKGS[@]}" || {
          echo "[WARN] Passwordless sudo unavailable; install manually: sudo apt-get install -y ${PKGS[*]}" >&2
        }
      else
        sudo apt-get update && sudo apt-get install -y "${PKGS[@]}"
      fi
    else
      echo "[WARN] sudo not found; install manually as root: apt-get install -y ${PKGS[*]}" >&2
    fi
  else
    echo "[WARN] --install-deps currently supports apt-based distros; install python3-gi, WebKit2, and pulseaudio-utils with your distro package manager." >&2
  fi
fi

download_with_fallback() {
  local dest="$1"
  local min_bytes="$2"
  local label="$3"
  shift 3
  local urls=("$@")

  if [[ -f "$dest" ]]; then
    local cur_size
    cur_size="$(wc -c < "$dest" | tr -d ' ')"
    if [[ "$cur_size" -ge "$min_bytes" ]]; then
      echo "[OK] $label already present ($dest)"
      return 0
    fi
  fi

  mkdir -p "$(dirname "$dest")"
  local tmp="${dest}.part"
  for url in "${urls[@]}"; do
    echo "[DL] $label <- $url"
    rm -f "$tmp"
    if curl -fL --retry 2 --connect-timeout 15 -o "$tmp" "$url"; then
      local got_size
      got_size="$(wc -c < "$tmp" | tr -d ' ')"
      if [[ "$got_size" -ge "$min_bytes" ]]; then
        mv -f "$tmp" "$dest"
        echo "[OK] $label downloaded ($(( got_size / 1048576 )) MB)"
        return 0
      fi
    fi
    echo "[WARN] Download failed from $url" >&2
    rm -f "$tmp"
  done
  echo "ERROR: Failed to download $label from all candidate URLs. Try re-running with --mirror or check proxy settings." >&2
  return 1
}

if [[ "$SKIP_VOICE" -eq 0 ]]; then
  if ! command -v curl >/dev/null 2>&1; then
    echo "ERROR: curl is required to download voice assets." >&2
    exit 1
  fi
  mkdir -p "$AUDIO_DIR" "$SENSE_DIR"

  # 1. Silero VAD (~2.2 MB)
  if [[ "$USE_MIRROR" -eq 1 ]]; then
    VAD_URLS=(
      "https://hf-mirror.com/csukuangfj/sherpa-onnx-vad-models/resolve/main/silero_vad.onnx"
      "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/silero_vad.onnx"
      "https://huggingface.co/csukuangfj/sherpa-onnx-vad-models/resolve/main/silero_vad.onnx"
    )
  else
    VAD_URLS=(
      "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/silero_vad.onnx"
      "https://huggingface.co/csukuangfj/sherpa-onnx-vad-models/resolve/main/silero_vad.onnx"
      "https://hf-mirror.com/csukuangfj/sherpa-onnx-vad-models/resolve/main/silero_vad.onnx"
    )
  fi
  download_with_fallback "$AUDIO_DIR/silero_vad.onnx" 500000 "Silero VAD" "${VAD_URLS[@]}"

  # 2. sherpa-onnx v2.0.4 Linux shared CPU libraries
  SHERPA_SO="$AUDIO_DIR/libsherpa-onnx-c-api.so"
  ORT_SO="$AUDIO_DIR/libonnxruntime.so"
  if [[ -f "$SHERPA_SO" && -f "$ORT_SO" ]]; then
    echo "[OK] sherpa-onnx C-API shared libraries already present ($AUDIO_DIR)"
  else
    ARCH="$(uname -m)"
    case "$ARCH" in
      x86_64|amd64)
        TAR_NAME="sherpa-onnx-v2.0.4-linux-x64-shared-no-tts-lib.tar.bz2"
        ;;
      aarch64|arm64)
        TAR_NAME="sherpa-onnx-v2.0.4-linux-aarch64-shared-cpu-lib.tar.bz2"
        ;;
      *)
        echo "ERROR: Unsupported Linux architecture for prebuilt sherpa-onnx v2.0.4: $ARCH" >&2
        exit 1
        ;;
    esac
    GH_URL="https://github.com/k2-fsa/sherpa-onnx/releases/download/v2.0.4/${TAR_NAME}"
    SHERPA_URLS=("$GH_URL")
    if [[ -n "${GITHUB_MIRROR:-}" ]]; then
      SHERPA_URLS=("${GITHUB_MIRROR%/}/${GH_URL}" "$GH_URL")
    fi
    TMP_DIR="$(mktemp -d)"
    trap 'rm -rf "$TMP_DIR"' EXIT
    TAR_PATH="$TMP_DIR/$TAR_NAME"
    download_with_fallback "$TAR_PATH" 5000000 "sherpa-onnx v2.0.4 ($ARCH)" "${SHERPA_URLS[@]}"
    tar -xjf "$TAR_PATH" -C "$TMP_DIR"
    FOUND_SHERPA="$(find "$TMP_DIR" -name 'libsherpa-onnx-c-api.so' -print -quit)"
    if [[ -z "$FOUND_SHERPA" ]]; then
      echo "ERROR: Extracted archive did not contain libsherpa-onnx-c-api.so" >&2
      exit 1
    fi
    LIB_DIR="$(dirname "$FOUND_SHERPA")"
    cp -a "$LIB_DIR"/libsherpa-onnx-c-api.so* "$AUDIO_DIR/" 2>/dev/null || cp -f "$FOUND_SHERPA" "$AUDIO_DIR/"
    cp -a "$LIB_DIR"/libonnxruntime.so* "$AUDIO_DIR/" 2>/dev/null || true
    # Ensure plain libonnxruntime.so exists for kv-audio sibling pre-loading
    if [[ ! -e "$ORT_SO" ]]; then
      VER_ORT="$(find "$AUDIO_DIR" -maxdepth 1 -name 'libonnxruntime.so.*' -print -quit)"
      if [[ -n "$VER_ORT" ]]; then
        ln -sf "$(basename "$VER_ORT")" "$ORT_SO"
      fi
    fi
    if [[ ! -f "$SHERPA_SO" || ! -e "$ORT_SO" ]]; then
      echo "ERROR: Failed to install libsherpa-onnx-c-api.so and libonnxruntime.so" >&2
      exit 1
    fi
    echo "[OK] Installed libsherpa-onnx-c-api.so and libonnxruntime.so into $AUDIO_DIR"
  fi

  # 3. SenseVoice-Small INT8 ONNX (~228 MB, 0 VRAM, ~40-130 ms CPU inference)
  if [[ "$USE_MIRROR" -eq 1 ]]; then
    HF_BASES=(
      "https://hf-mirror.com/csukuangfj/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-2024-07-17/resolve/main"
      "https://huggingface.co/csukuangfj/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-2024-07-17/resolve/main"
    )
  else
    HF_BASES=(
      "https://huggingface.co/csukuangfj/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-2024-07-17/resolve/main"
      "https://hf-mirror.com/csukuangfj/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-2024-07-17/resolve/main"
    )
  fi
  download_with_fallback "$SENSE_DIR/tokens.txt" 10000 "SenseVoice tokens.txt" \
    "${HF_BASES[0]}/tokens.txt" "${HF_BASES[1]}/tokens.txt"
  download_with_fallback "$SENSE_DIR/model.int8.onnx" 100000000 "SenseVoice-Small INT8 model" \
    "${HF_BASES[0]}/model.int8.onnx" "${HF_BASES[1]}/model.int8.onnx"
else
  echo "[SKIP] Voice model download skipped (--skip-voice); Alt+Space text mode remains ready."
fi

# 4. Initialize or merge settings.json (preserving existing keys) + ~/KV-Dive-Workspace
mkdir -p "$(dirname "$SETTINGS_PATH")" "$HOME/KV-Dive-Workspace"
python3 - "$SETTINGS_PATH" "$ENDPOINT_URL" "$API_MODE" "$MODEL" "$API_KEY" <<'PY'
import json, os, sys
path, ep, api_mode, model, api_key = sys.argv[1:6]
data = {}
if os.path.isfile(path):
    try:
        with open(path, encoding="utf-8") as f:
            parsed = json.load(f)
        if isinstance(parsed, dict):
            data = parsed
    except Exception:
        print(f"[WARN] Existing {path} could not be parsed; writing fresh defaults.", file=sys.stderr)

defaults = {
    "allowDesktopApps": True,
    "allowSystemInput": True,
    "confirmDestructive": True,
    "soundEnabled": True,
    "voiceMode": "session",
    "echoSuppress": "aec",
    "voiceIdleSec": 180,
}
for k, v in defaults.items():
    data.setdefault(k, v)

if ep:
    data["kvmemUrl"] = ep.rstrip("/")
else:
    data.setdefault("kvmemUrl", "http://127.0.0.1:18200")

if api_mode:
    data["apiMode"] = api_mode.strip()
else:
    data.setdefault("apiMode", "openai_compatible")

if model:
    data["model"] = model.strip()
else:
    data.setdefault("model", "qwen4-35b-a3b")

if api_key:
    data["apiKey"] = api_key.strip()

with open(path, "w", encoding="utf-8") as f:
    json.dump(data, f, ensure_ascii=False, indent=2)
    f.write("\n")
if api_key:
    os.chmod(path, 0o600)
print(f"[OK] Settings written to {path}")
PY

# 5. Locate kv-dive binary and run environment doctor
BIN=""
for cand in "$ROOT_DIR/kv-dive" "$ROOT_DIR/target/release/kv-dive"; do
  if [[ -x "$cand" ]]; then
    BIN="$cand"
    break
  fi
done

if [[ -n "$BIN" ]]; then
  echo ""
  echo "=== Running kv-dive doctor ==="
  DIVE_AUDIO_DIR="$AUDIO_DIR" KVDIVE_SETTINGS="$SETTINGS_PATH" "$BIN" doctor || {
    echo ""
    echo "[NOTE] Some checks reported warnings/errors (for example, DISPLAY or model endpoint)."
    echo "       Start your multimodal LLM endpoint or configure an API key in settings.json / HUD Settings."
  }
else
  echo "[NOTE] kv-dive binary not found yet; run 'cargo build --release' or unpack a release tar.gz."
fi

echo ""
echo "Setup complete! Launch KV-Dive inside your X11 desktop session:"
echo "  DIVE_AUDIO_DIR=\"$AUDIO_DIR\" ${BIN:-./kv-dive} --mic"
