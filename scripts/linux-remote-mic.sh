#!/usr/bin/env bash
# Forward the local microphone (16 kHz mono s16le PCM, low-latency chunks) over SSH
# into a PulseAudio `module-pipe-source` virtual microphone on a remote Linux desktop host.
#
# All VAD, SenseVoice ASR, KVMem co-design, and desktop execution stay 100% on the Linux host.
#
# Usage:
#   ./scripts/linux-remote-mic.sh <ssh-host> [avfoundation-device]
#
# Examples:
#   ./scripts/linux-remote-mic.sh my-linux-box
#   ./scripts/linux-remote-mic.sh my-linux-box :default
#   ./scripts/linux-remote-mic.sh my-linux-box ":MacBook Pro Microphone"
#
# Requirements:
#   - Local:  ffmpeg (macOS/Linux), python3, ssh
#   - Remote: PulseAudio (`pactl`, `module-pipe-source`)

set -euo pipefail

if [[ $# -lt 1 ]]; then
  echo "Usage: $0 <ssh-host> [input-device]" >&2
  exit 2
fi

HOST="$1"
INPUT_DEV="${2:-${KVDIVE_MIC_DEVICE:-:default}}"
SOURCE_NAME="${KVDIVE_MIC_SOURCE:-kvdive_mic}"

if ! command -v ffmpeg >/dev/null 2>&1; then
  echo "ERROR: 'ffmpeg' is required locally. Install via: brew install ffmpeg" >&2
  exit 1
fi
if ! command -v python3 >/dev/null 2>&1; then
  echo "ERROR: 'python3' is required locally." >&2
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
echo "[kvdive-mic] Capture input: ${INPUT_DEV} -> ${HOST} (16 kHz mono PCM, auto-recover on stall). Press Ctrl+C to stop."

exec python3 -u - "$HOST" "$REMOTE_FIFO" "$INPUT_DEV" << 'PY'
import math
import os
import platform
import select
import signal
import struct
import subprocess
import sys
import time

host, remote_fifo, input_dev = sys.argv[1], sys.argv[2], sys.argv[3]
is_macos = platform.system() == "Darwin"

def build_capture_cmd():
    if is_macos:
        dev = input_dev if input_dev.startswith(":") else f":{input_dev}"
        return [
            "ffmpeg", "-nostdin", "-loglevel", "error",
            "-fflags", "nobuffer", "-flags", "low_delay",
            "-f", "avfoundation", "-i", dev,
            "-ac", "1", "-ar", "16000", "-f", "s16le",
            "-flush_packets", "1", "-",
        ]
    dev = "default" if input_dev in ("", ":default") else input_dev
    return [
        "ffmpeg", "-nostdin", "-loglevel", "error",
        "-fflags", "nobuffer", "-flags", "low_delay",
        "-f", "pulse", "-i", dev,
        "-ac", "1", "-ar", "16000", "-f", "s16le",
        "-flush_packets", "1", "-",
    ]

ssh_cmd = [
    "ssh", "-o", "ConnectTimeout=8", "-o", "Compression=no",
    "-o", "IPQoS=lowdelay", "-o", "ServerAliveInterval=15",
    host, f"cat > '{remote_fifo}'",
]

stop = False
cap_proc = None
ssh_proc = None

def handle_sig(signum, frame):
    global stop
    stop = True

signal.signal(signal.SIGINT, handle_sig)
signal.signal(signal.SIGTERM, handle_sig)

def stop_proc(p):
    if p is None:
        return
    try:
        p.terminate()
        p.wait(timeout=1.5)
    except Exception:
        try:
            p.kill()
        except Exception:
            pass

def start_ssh():
    return subprocess.Popen(ssh_cmd, stdin=subprocess.PIPE)

def start_cap():
    return subprocess.Popen(build_capture_cmd(), stdout=subprocess.PIPE, stderr=subprocess.PIPE)

ssh_proc = start_ssh()
cap_proc = start_cap()

last_byte_t = time.monotonic()
last_ui_t = time.monotonic()
win_bytes = 0
win_peak = 0
win_sq = 0.0
win_samples = 0
restarts = 0

try:
    while not stop:
        if ssh_proc.poll() is not None:
            sys.stderr.write("\r\n[kvdive-mic] SSH stream closed, reconnecting...\n")
            stop_proc(ssh_proc)
            time.sleep(0.5)
            ssh_proc = start_ssh()
            last_byte_t = time.monotonic()

        r, _, _ = select.select([cap_proc.stdout], [], [], 0.25)
        now = time.monotonic()
        if not r:
            # Stall watchdog: recover automatically if audio driver stops delivering frames
            if now - last_byte_t > 2.5:
                restarts += 1
                err_txt = ""
                stop_proc(cap_proc)
                try:
                    err_txt = cap_proc.stderr.read().decode(errors="ignore").strip().splitlines()[-1]
                except Exception:
                    pass
                sys.stderr.write(
                    f"\r\n[kvdive-mic] Capture stalled (>2.5s), restarting (#{restarts})"
                    + (f": {err_txt}" if err_txt else "")
                    + "\n"
                )
                cap_proc = start_cap()
                last_byte_t = time.monotonic()
            continue

        chunk = cap_proc.stdout.read1(1024) if hasattr(cap_proc.stdout, "read1") else cap_proc.stdout.read(1024)
        if not chunk:
            restarts += 1
            stop_proc(cap_proc)
            time.sleep(0.3)
            cap_proc = start_cap()
            last_byte_t = time.monotonic()
            continue

        last_byte_t = now
        try:
            ssh_proc.stdin.write(chunk)
            ssh_proc.stdin.flush()
        except BrokenPipeError:
            stop_proc(ssh_proc)
            time.sleep(0.5)
            ssh_proc = start_ssh()
            continue

        win_bytes += len(chunk)
        n = len(chunk) // 2
        if n > 0:
            for i in range(n):
                s = struct.unpack_from("<h", chunk, 2 * i)[0]
                a = abs(s)
                if a > win_peak:
                    win_peak = a
                win_sq += s * s
            win_samples += n

        if now - last_ui_t >= 0.35:
            dt = max(now - last_ui_t, 0.01)
            kbps = (win_bytes / dt) / 1000.0
            rms = math.sqrt(win_sq / win_samples) if win_samples else 0.0
            # Log-scaled 16-bar VU meter so speech (rms 300-6000) shows clearly
            db = 20.0 * math.log10(max(rms, 1.0) / 32768.0)
            bars = int(max(0, min(16, (db + 64.0) / 3.5)))
            meter = "#" * bars + "." * (16 - bars)
            sys.stderr.write(
                f"\r[kvdive-mic] {kbps:5.1f} KB/s | [{meter}] rms={rms:6.0f} peak={win_peak:5d}   "
            )
            sys.stderr.flush()
            last_ui_t = now
            win_bytes = 0
            win_peak = 0
            win_sq = 0.0
            win_samples = 0
finally:
    sys.stderr.write("\r\n[kvdive-mic] Stopped.\n")
    stop_proc(cap_proc)
    stop_proc(ssh_proc)
PY
