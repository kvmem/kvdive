#!/usr/bin/env bash
# Forward the local microphone (16 kHz mono s16le PCM, 32 ms chunks) over low-latency SSH
# into a PulseAudio `module-pipe-source` virtual microphone on a remote Linux desktop host.
#
# All VAD, SenseVoice ASR, KVMem co-design, and desktop execution stay 100% on the Linux host.
#
# Usage:
#   ./scripts/linux-remote-mic.sh <ssh-host> [source-name]
#
# Requirements:
#   - Local:  sox (`rec`) and ssh
#   - Remote: PulseAudio (`pactl`, `module-pipe-source`)

set -euo pipefail

if [[ $# -lt 1 ]]; then
  echo "Usage: $0 <ssh-host> [source-name]" >&2
  exit 2
fi

HOST="$1"
SOURCE_NAME="${2:-kvdive_mic}"

if ! command -v rec >/dev/null 2>&1; then
  echo "ERROR: 'rec' (from sox) is required locally. Install via: brew install sox" >&2
  exit 1
fi

REMOTE_FIFO="$(ssh -o ConnectTimeout=8 "$HOST" bash -s "$SOURCE_NAME" << 'EOF'
set -euo pipefail
SRC="$1"
UID_NUM="$(id -u)"
export XDG_RUNTIME_DIR="/run/user/${UID_NUM}"
export DBUS_SESSION_BUS_ADDRESS="unix:path=${XDG_RUNTIME_DIR}/bus"
FIFO="${XDG_RUNTIME_DIR}/${SRC}.fifo"

if ! pactl list short sources 2>/dev/null | awk '{print $2}' | grep -qx "$SRC"; then
  rm -f "$FIFO"
  pactl load-module module-pipe-source \
    "source_name=${SRC}" \
    "file=${FIFO}" \
    format=s16le rate=16000 channels=1 \
    "source_properties=device.description=KV-Dive_Remote_Mic" >/dev/null
fi
pactl set-default-source "$SRC"
echo "$FIFO"
EOF
)"

echo "[kvdive-mic] Virtual mic '${SOURCE_NAME}' ready on ${HOST} (${REMOTE_FIFO})"
echo "[kvdive-mic] Streaming local microphone -> ${HOST} (16 kHz mono, 32 ms chunks). Press Ctrl+C to stop."

exec rec -q --buffer 1024 -t raw -r 16000 -e signed-integer -b 16 -c 1 - \
  | ssh -o ConnectTimeout=8 -o Compression=no -o IPQoS=lowdelay -o ServerAliveInterval=15 \
      "$HOST" "cat > '${REMOTE_FIFO}'"
