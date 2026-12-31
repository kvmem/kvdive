# KV-Dive End-to-End Deployment Guide (Humans & Agents)

[简体中文](deployment.zh-CN.md) | English | [Documentation home](README.md) | [Back to README](../README.md)

This guide provides a deterministic, non-interactive deployment flow from a fresh Windows or Linux machine to a verified running KV-Dive desktop agent. Both human operators and automated coding agents (Codex, Claude Code, Cursor) can execute these steps verbatim and verify health using machine-readable JSON exit codes.

---

## 1. Choose a Multimodal Model Backend

KV-Dive itself (native desktop driver + floating HUD + CPU `SenseVoice-Small` ASR) uses **0 MiB GPU VRAM** and ~**300–450 MiB RAM**. Pick one multimodal vision backend:

| Option | Best For | Requirements |
|---|---|---|
| **Option A: Cloud Vision API (Fastest)** | Laptops without a dedicated GPU | OpenAI-compatible (`/v1/chat/completions`), OpenAI Responses (`apiMode: "openai_responses"`), or Anthropic Messages (`apiMode: "anthropic_messages"`) + `apiKey` |
| **Option B: Local OpenAI-Compatible Server** | Offline local GPU (8–24 GiB VRAM) | `llama-server` (with `--mmproj`) or `vLLM` serving a vision-capable model |
| **Option C: Co-Designed KVMem (Recommended)** | Lowest latency & 64K sparse paging on NVIDIA GPU | [kvmem/kvmem](https://github.com/kvmem/kvmem) running with vision enabled on `:18200` |
| **Option D: Qwen-Omni on a GPU host** | Desktop machines without enough model memory | OpenAI-compatible Qwen-Omni endpoint, with optional streamed audio output |

> **Requirement**: The backend must support **image inputs (vision)** and streaming responses over one of the three supported protocols (`openai_compatible`, `openai_responses`, `anthropic_messages`). Remote HTTPS endpoints automatically honor system `HTTPS_PROXY` / `HTTP_PROXY` variables, while loopback endpoints (`127.0.0.1` / `localhost`) always connect directly.

Qwen-Omni is an optional OpenAI-compatible path. KV-Dive keeps text-only responses unless `DIVE_OMNI_OUTPUT=text+audio` is set. The Omni model can run on a separate GPU host, so the desktop only needs the existing microphone and VAD assets.

---

## 2. Step 1: Prepare or Launch the Model Backend

### Option A: Zero-GPU Cloud Vision API

No local model server is needed. Pass your `EndpointUrl`, `Model`, and `ApiKey` directly to the setup script in Step 2, and pre-check reachability:

```bash
curl -sf -H "Authorization: Bearer sk-YOUR_KEY" \
  "https://api.openai.com/v1/models" | head -c 300
```

### Option B: Local `llama-server` or `vLLM`

With `llama.cpp` (`llama-server`):

```bash
llama-server \
  --model /path/to/your-multimodal-model.gguf \
  --mmproj /path/to/mmproj-F16.gguf \
  --host 127.0.0.1 --port 18200 \
  --ctx-size 32768 --alias local-vl
```

Or with `vLLM`:

```bash
vllm serve Qwen/Qwen2.5-VL-7B-Instruct \
  --host 127.0.0.1 --port 18200 \
  --served-model-name local-vl \
  --max-model-len 32768
```

Verify readiness:

```bash
curl -sf http://127.0.0.1:18200/v1/models
```

### Option C: Co-Designed KVMem

Follow [kvmem/kvmem](https://github.com/kvmem/kvmem) to start the `polystrata` multimodal server on `127.0.0.1:18200` (recommended: `--context 65536 --budget 28672 --history-reuse --retained-sessions 16`), then verify duplex co-design capabilities:

```bash
curl -sf http://127.0.0.1:18200/v1/kv/capabilities
```

### Option D: Qwen-Omni on a separate GPU host

On the GPU host, start an Omni-capable OpenAI-compatible server. The vLLM Omni serving path is:

```bash
vllm serve Qwen/Qwen3-Omni-30B-A3B-Instruct \
  --omni --host 0.0.0.0 --port 8091
```

On the KV-Dive desktop machine, configure the remote endpoint and choose the optional output modality:

```bash
export KVMEM_URL="http://GPU_HOST:8091"
export KVMEM_MODEL="Qwen/Qwen3-Omni-30B-A3B-Instruct"
export DIVE_API_MODE="openai_compatible"
export DIVE_OMNI="1"
export DIVE_OMNI_OUTPUT="text+audio"  # use text for text-only modality requests
./kv-dive --mic
```

In Omni mode the final microphone segment is sent as a base64 WAV `input_audio` content part. Local ASR can be absent, while Silero VAD and the Sherpa capture library still provide utterance boundaries. Streamed audio fragments are played as they arrive when audio output is enabled. Existing local KVMem, screenshot vision, and provider adapters stay available through their existing settings.

---

## 3. Step 2: Deploy KV-Dive

### Windows 10 / 11 (x64)

1. Unpack `kv-dive-v<VERSION>-windows-x86_64.zip` from [GitHub Releases](https://github.com/kvmem/kvdive/releases) (or build from source with `cargo build --release`).
2. Run the one-click non-interactive setup script:

```powershell
# Local model + 0-VRAM local voice assets (~252 MB; add -UseMirror in mainland China)
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\setup-win.ps1 `
  -NonInteractive -EndpointUrl "http://127.0.0.1:18200" -Model "qwen4-35b-a3b"

# Cloud API (OpenAI Responses) + skip voice download (Alt+Space Spotlight text mode ready immediately)
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\setup-win.ps1 `
  -SkipVoice -NonInteractive -ApiMode "openai_responses" `
  -EndpointUrl "https://api.openai.com" -Model "gpt-4.1" -ApiKey "sk-YOUR_KEY"

# Cloud API (Anthropic Messages)
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\setup-win.ps1 `
  -SkipVoice -NonInteractive -ApiMode "anthropic_messages" `
  -EndpointUrl "https://api.anthropic.com" -Model "claude-sonnet-4-20250514" -ApiKey "sk-ant-YOUR_KEY"
```

3. Launch inside an unlocked desktop session via `.\KV-Dive.cmd --mic` (or double-click `KV-Dive.cmd`).

### Linux (Ubuntu / Debian X11 x64)

> **Display server note**: Linux support targets X11 (Xorg / Xephyr). Verify `echo "$XDG_SESSION_TYPE"` prints `x11`.

1. **One-line install or in-place upgrade** (downloads the latest Linux x64 release with SHA-256 verification, preserves `audio/` and `~/.config/kv-dive/settings.json`, creates `~/.local/bin/kv-dive` and a desktop entry):

```bash
# Latest GitHub Release (or pass --mirror / --preset openai / --skip-voice)
bash scripts/install-linux.sh --mirror

# Or upgrade in place from a local release build
cargo build --release --locked --bin kv-dive
bash scripts/install-linux.sh --local-binary target/release/kv-dive --skip-setup
```

   Or unpack `kv-dive-v<VERSION>-linux-x86_64.tar.gz` manually from [GitHub Releases](https://github.com/kvmem/kvdive/releases) (or build from source with zero C `-dev` headers using `cargo build --release`).
2. Run `scripts/setup-linux.sh`:

```bash
# Local model + 0-VRAM local voice assets + optional Ubuntu desktop enhancements (WebKit2 HUD, AT-SPI2, PulseAudio)
bash scripts/setup-linux.sh --install-deps --non-interactive \
  --endpoint-url "http://127.0.0.1:18200" --model "qwen4-35b-a3b"

# Cloud API (OpenAI Responses or Anthropic Messages) + skip voice download (no sudo needed)
bash scripts/setup-linux.sh --skip-voice --non-interactive \
  --api-mode "openai_responses" \
  --endpoint-url "https://api.openai.com" --model "gpt-4.1" --api-key "sk-YOUR_KEY"

bash scripts/setup-linux.sh --skip-voice --non-interactive \
  --api-mode "anthropic_messages" \
  --endpoint-url "https://api.anthropic.com" --model "claude-sonnet-4-20250514" --api-key "sk-ant-YOUR_KEY"
```

3. Launch inside your X11 session:

```bash
DIVE_AUDIO_DIR="$(pwd)/audio" ./kv-dive --mic
```

For headless/remote Linux boxes without microphone redirection, run `bash scripts/linux-remote-mic.sh <ssh-host> :default` on your local machine.

---

## 4. Machine-Verifiable Checklist for Automated Agents

Agents deploying KV-Dive can verify every layer deterministically without interactive prompts:

```bash
# 1. Binary & effective configuration check
./kv-dive --version
./kv-dive --dump-config

# 2. Structured 8-point health probe (expect JSON "ok": true)
DIVE_AUDIO_DIR="$(pwd)/audio" ./kv-dive doctor --json

# 3. Live single-turn desktop smoke check (non-empty window list, no 401/connection error)
./kv-dive --run "list open windows" --warm

# 4. Optional stdio MCP handshake & 16-tool verification
printf '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"verify","version":"1.0"}}}\n{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}\n' \
  | ./kv-dive --mcp
```

When voice assets are installed, optionally verify end-to-end Silero VAD + SenseVoice-Small inference with any 16 kHz mono WAV:

```bash
DIVE_AUDIO_DIR="$(pwd)/audio" ./kv-dive --test-audio sample.wav
```

---

## 5. Troubleshooting Matrix

| Symptom | Root Cause | Resolution |
|---|---|---|
| `doctor` fails on `display` (Linux) | Running over SSH without `DISPLAY`, or desktop session is Wayland | Switch session to Xorg (`XDG_SESSION_TYPE=x11`) and export `DISPLAY` + `XAUTHORITY` |
| `llm_endpoint` HTTP 401 | Missing or invalid cloud `apiKey` | Set `"apiKey"` in `settings.json` (or HUD `⚙` Settings drawer) |
| `llm_endpoint` connection refused | Local backend not started or port mismatch | Start KVMem / `llama-server` / `vLLM` and verify `curl -sf <url>/v1/models` |
| Slow or failing voice asset downloads | Restricted access to HuggingFace / GitHub | Re-run with `--mirror` (`-UseMirror` on Windows), optional `GITHUB_MIRROR` prefix, or `--skip-voice` |
| Linux HUD falls back to basic X11 card | Missing GTK3/WebKit2 GI bindings | Run `bash scripts/setup-linux.sh --install-deps` (auto-selects `gir1.2-webkit2-4.1` on 24.04 or `4.0` on 22.04) |
| Speaker playback triggers voice commands | `echoSuppress` off or `continuous` mode active | Set `voiceMode: "session"` and `echoSuppress: "aec"` (or `"gate"`); ensure `pulseaudio-utils` is installed on Linux |
| `doctor` warns on `local_gpu_kvmem` (Windows 8 GB GPU / BelowNormal priority) | Local 35B GGUF running under Task Scheduler `Priority=7` (`BelowNormal`) or tight WDDM VRAM (`< 900 MiB` free) | Set Task Scheduler `New-ScheduledTaskSettingsSet -Priority 4` (`Normal`), pass `--vision-elastic --elastic-physical-reserve-mib 1024`, or use a cloud API endpoint |
| `sherpa-onnx` load failure | Version mismatch (`v1.x` instead of `v2.0.4`) | Remove old `.so`/`.dll` and re-run `setup-linux.sh` / `setup-win.ps1` |
