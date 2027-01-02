# MiniCPM-o 5.5 (`llama.cpp-omni`) Serving Adapter

`kvdive` remains a **pure client** speaking standard OpenAI-compatible HTTP/SSE (`DIVE_API_MODE=openai_compatible`). Because upstream [`OpenBMB/llama.cpp-omni`](https://github.com/OpenBMB/llama.cpp-omni) (`llama-omni-server`) exposes its multimodal vision, audio, and 24 kHz Token2Wav speech pipeline over a custom `semantic-v5` WebSocket (`/backend`) rather than OpenAI `/v1/chat/completions`, this directory provides a self-contained, zero-dependency Python 3.9+ serving adapter so stock `kv-dive` runs **MiniCPM-o 5.5** out of the box.

## Files

- `bridge.py` — Pure-stdlib OpenAI-compatible HTTP/SSE adapter (`http://127.0.0.1:18088` -> `ws://127.0.0.1:18080/backend`):
  - **Zero-patch multimodal routing**: forwards desktop screenshots (`image_url`) to MiniCPM-o 5.5's native vision encoder (`max_slice_nums=4`) and spoken WAV input (`input_audio` for `DIVE_ASR_BACKEND=omni-chat`) to MiniCPM-o 5.5's native Whisper audio encoder, automatically folding media-turn user instructions into `system` so upstream `llama-omni-server` never drops prompt text alongside images or audio.
  - **KV-cache fast-path preservation**: keeps text-only follow-up steps on the shared-weight `/v1/chat/completions` fast path even when older screenshots remain in history, and trims only oldest middle turns near the context cap so the leading system prompt and prefix KV cache stay intact.
  - **Native 24 kHz Token2Wav voice streaming**: when `modalities` includes `"audio"` (`DIVE_OMNI_OUTPUT=text+audio`), wraps MiniCPM-o 5.5's 24 kHz Float32 audio stream into streaming 24 kHz mono 16-bit WAV chunks inside OpenAI SSE `choices[0].delta.audio.data`, while keeping internal routing, JSON, and tool steps strictly text-only.
  - **Tool-call & `<think>` hygiene**: strips `<think>...</think>` blocks and translates OpenAI `tools` <-> MiniCPM-o 5.5 `<tool_call>` blocks across both JSON and XML (`<tool_call><list_windows/></tool_call>`) dialects.
- `apply_to_llama_omni.py` — Optional idempotent C++ patcher (`--check` / `--revert` supported) adding a single-model shared-weight `POST /v1/chat/completions` fast path with prefix KV-cache reuse to `tools/server/server-omni.cpp` (zero duplicate VRAM allocation).
- `test_bridge.py` — Deterministic offline unit and mock-WebSocket/HTTP integration tests.

## Quick Start

### 1. Start `llama-omni-server` (MiniCPM-o 5.5 GGUF)

```bash
# Example for a 16 GB consumer GPU (e.g. RTX 4070 Ti SUPER 16GB):
OMNI_SLICE_CAP=4 ./build/bin/llama-omni-server \
  -m /path/to/MiniCPM-o-5_5-gguf/MiniCPM-o-5_5-mix_q3gud_im.gguf \
  -ngl 99 --n-cpu-moe 18 -c 16384 \
  --host 127.0.0.1 --port 18080
```

### 2. Start the KV-Dive OpenAI-compatible bridge

```bash
python3 integrations/minicpm-o/bridge.py \
  --host 127.0.0.1 --port 18088 \
  --omni-http http://127.0.0.1:18080 \
  --omni-ws ws://127.0.0.1:18080/backend
```

### 3. Configure & launch `kv-dive`

```bash
# Standard desktop agent + optional MiniCPM-o single-model ASR preset
kv-dive init --preset minicpm-o --asr-preset minicpm-o --yes
kv-dive doctor

# Option A: Turn-based + 24 kHz MiniCPM-o 5.5 spoken replies
DIVE_OMNI_OUTPUT=text+audio DIVE_ASR_BACKEND=omni-chat kv-dive --mic

# Option B: Native Rust full-duplex streaming mode (16 kHz mic + adaptive screen + 24 kHz Token2Wav + barge-in)
DIVE_OMNI_WS=ws://127.0.0.1:18080/backend kv-dive --omni-duplex

# Deterministic offline/CI WAV streaming probe (prints JSON metrics)
DIVE_OMNI_WS=ws://127.0.0.1:18080/backend kv-dive --omni-duplex-wav /path/to/sample.wav --headless
```

## Optional: Shared-Weight LCP KV-Cache Fast Path

For faster multi-step UIA/DOM agent turns without loading a second model, apply the reversible hook to an isolated `llama.cpp-omni` checkout before building `llama-omni-server`:

```bash
python3 integrations/minicpm-o/apply_to_llama_omni.py /path/to/llama.cpp-omni
# Build llama-omni-server as usual; bridge.py auto-detects /v1/chat/completions.
# Revert anytime:
python3 integrations/minicpm-o/apply_to_llama_omni.py --revert /path/to/llama.cpp-omni
```
