#!/usr/bin/env bash
# Isolated Linux CI/regression verifier for KV-Dive (zero interference with desktop :0/:1).
#
# Runs:
#   1. cargo clippy --workspace --all-targets --locked -- -D warnings
#   2. cargo test --workspace --locked
#   3. cargo build --release --locked --bin kv-dive
#   4. python3 integrations/kvmem/test_codesign.py
#   5. (optional, when --desktop-bench DIR is given) live desktop-bench suite on an isolated
#      Xvfb display with private D-Bus & XDG_CONFIG_HOME.
#
# Usage:
#   bash scripts/regress-linux.sh
#   bash scripts/regress-linux.sh --desktop-bench ../desktop-bench --profile real-daily-linux-native --display :96

set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DBENCH_DIR=""
PROFILE="real-daily-linux-native"
TRACK="pure_gui"
DISPLAY_NUM=":96"
KVMEM_URL="${KVMEM_URL:-http://127.0.0.1:18200}"
SEED="42"
CDP_PORT="9222"
OUT_DIR=""

usage() {
  cat <<'EOF'
Usage: bash scripts/regress-linux.sh [OPTIONS]

Options:
  --desktop-bench DIR   Optional path to desktop-bench repo for live isolated Xvfb run
  --profile NAME        desktop-bench profile (default: real-daily-linux-native)
  --track NAME          desktop-bench track: pure_gui or full_agent (default: pure_gui)
  --display :N          Isolated Xvfb display number (default: :96)
  --kvmem-url URL       Model server URL (default: http://127.0.0.1:18200)
  --seed N              Benchmark seed (default: 42)
  --cdp-port PORT       Local browser CDP port for live web tasks (default: 9222)
  --out-dir DIR         Output directory for desktop-bench scorecards
  -h, --help            Show this help
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --desktop-bench) DBENCH_DIR="${2:-}"; shift 2 ;;
    --profile) PROFILE="${2:-}"; shift 2 ;;
    --track) TRACK="${2:-}"; shift 2 ;;
    --display) DISPLAY_NUM="${2:-}"; shift 2 ;;
    --kvmem-url) KVMEM_URL="${2:-}"; shift 2 ;;
    --seed) SEED="${2:-}"; shift 2 ;;
    --cdp-port) CDP_PORT="${2:-}"; shift 2 ;;
    --out-dir) OUT_DIR="${2:-}"; shift 2 ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown option: $1" >&2; usage >&2; exit 2 ;;
  esac
done

cd "$ROOT_DIR"
export CARGO_TERM_COLOR=never

echo "=== [1/4] cargo clippy (-D warnings) ==="
cargo clippy --workspace --all-targets --locked -- -D warnings

echo "=== [2/4] cargo test --workspace --locked ==="
cargo test --workspace --locked

echo "=== [3/4] cargo build --release --locked --bin kv-dive ==="
cargo build --release --locked --bin kv-dive

echo "=== [4/4] python3 integrations/kvmem/test_codesign.py ==="
python3 integrations/kvmem/test_codesign.py

if [[ -n "$DBENCH_DIR" ]]; then
  if [[ ! -f "$DBENCH_DIR/desktop_bench.py" ]]; then
    echo "[ERR] desktop_bench.py not found in $DBENCH_DIR" >&2
    exit 1
  fi
  LABEL="linux-${PROFILE}-$(date +%Y%m%d-%H%M%S)"
  OUT_ARG=()
  if [[ -n "$OUT_DIR" ]]; then
    mkdir -p "$OUT_DIR"
    OUT_ARG=(--out-dir "$OUT_DIR")
  fi
  echo "=== [5/5] desktop-bench ($PROFILE, track=$TRACK, display=$DISPLAY_NUM, seed=$SEED) ==="
  (
    cd "$DBENCH_DIR"
    PYTHONUNBUFFERED=1 \
    DBENCH_BROWSER_CDP_PORT="$CDP_PORT" \
    DIVE_CDP_PORTS="$CDP_PORT" \
    python3 -u desktop_bench.py run \
      --label "$LABEL" \
      --adapter kvdive \
      --bin "$ROOT_DIR/target/release/kv-dive" \
      --kvmem-url "$KVMEM_URL" \
      --platform linux \
      --profile "$PROFILE" \
      --track "$TRACK" \
      --seed "$SEED" \
      --xvfb --xvfb-display "$DISPLAY_NUM" \
      "${OUT_ARG[@]}"
  )
fi

echo "[OK] Linux regression verification complete."
