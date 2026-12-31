# Hardware & KVMem Performance Tuning Guide

[Documentation home](README.md) | [Deployment guide](deployment.md) | [KVMem protocol](protocol/kvmem-duplex.md) | [Back to README](../README.md)

This guide provides reproducible, empirically verified runtime profiles for **KV-Dive** across four hardware tiers — from zero-GPU laptops running cloud vision APIs to 24 GB local NVIDIA GPUs running [KVMem](https://github.com/kvmem/kvmem) co-design. Every number below comes from real Windows 11 and Linux X11 desktop evaluations with orphan-process auditing (`orphans=0`) and KV integrity verification (`kverr=0`).

> **Platform scope**: Profiles below target **Windows 10/11 (x64)** and **Linux X11 (x64)**. Native macOS support is intentionally deferred and tracked in [Issue #41](https://github.com/kvmem/kvdive/issues/41).

---

## 1. Quick Hardware Matrix

| Tier | Reference Hardware | Recommended Model / Backend | Key Runtime Settings | Measured Result |
| --- | --- | --- | --- | --- |
| **Tier 0 · Zero-GPU Cloud** | Any Windows 10/11 or Linux X11 machine (`0 MiB` VRAM) | Anthropic Claude, OpenAI, DeepSeek, DashScope, OpenRouter | `kv-dive init --preset <name>`, auto `<=3` Claude prompt cache breakpoints | `0 MiB` GPU VRAM; ~`300–450 MiB` RAM for KV-Dive + HUD + optional CPU ASR |
| **Tier 1 · 8 GB Local GPU** | RTX 5060 8 GB (Windows 11) | `Qwen4-35B-A3B` via KVMem (`--concurrency 1`) | `DIVE_PROXY_FG_YIELD_SEC=300`, `DIVE_FAST_MODE=direct`, `DIVE_THINK_BUDGET=128`, `DIVE_VAD_SILENCE_MS=750` | **`25/29` (`86.2%`)** baseline; `safety+windows 8/8`, `research 9/9`; **`94–96%`** KV reuse; `kverr=0` |
| **Tier 2 · 16 GB Local GPU** | RTX 4070 Ti SUPER 16 GB (Linux X11) | `Qwen4-35B-A3B` or `Muse-Glimmer-1.5-30B` (`IQ3_S + DFlash2 + mmproj-Q4_K_M`) | Full KVMem co-design + `kv_pin` + `vision/preencode` | Qwen4: **`28/28` (`100%`)** clean, **`38/39` (`97.4%`)** dirty colloquial; Glimmer Opt3: **`123.6 tok/s`** median decode |
| **Tier 3 · 24 GB Local GPU** | RTX 4090 24 GB (Linux X11) | `Qwen4-35B-A3B` (`--mtp-drafts 3 --retained-sessions 16`) or `Muse-Glimmer-1.5-30B` (`UD-Q4_K_XL`) | Multi-token draft + 16 retained KV sessions + all KVMem synergy flags | **`3.88×`** KV speedup; Phase 3 complex **`15/18`** (`web 4/4` in `50.4 s` / `1.05 s/step`, `complex 5/6`); Glimmer **`254.8 tok/s`** decode |

---

## 2. Tier-by-Tier Configuration Profiles

### Tier 0: Zero-GPU Cloud API

KV-Dive itself (native `DXGI`/`XDamage` capture, frosted-glass HUD, MCP server, and optional CPU `SenseVoice-Small` ASR) requires **`0 MiB` GPU VRAM**. Use the built-in preset wizard to configure a cloud multimodal backend in under 30 seconds:

```bash
# Pick one built-in cloud preset: anthropic | openai | dashscope | deepseek | openrouter
kv-dive init --preset anthropic --yes
kv-dive doctor
```

Supported cloud presets and wire protocols:

| Preset | Wire Protocol (`DIVE_API_MODE`) | Notes |
| --- | --- | --- |
| `anthropic` | `anthropic_messages` | Automatically injects **`<= 3` prompt cache breakpoints** (`cache_control: {"type": "ephemeral"}`) across system instructions and stable turn prefixes so multi-step desktop loops avoid re-paying full prompt prefill |
| `openai` | `openai_responses` | Native OpenAI Responses API for GPT-4o / multimodal models |
| `deepseek` | `openai_compatible` | OpenAI-compatible chat completions |
| `dashscope` | `openai_compatible` | DashScope (`qwen-vl-max` / Qwen multimodal endpoints) |
| `openrouter` | `openai_compatible` | Multi-provider routing via OpenRouter |

Recommended environment settings for cloud usage:

```bash
export DIVE_CONFIRM_GATE=1          # Physical-click gate before destructive clicks
export DIVE_ASR_REPAIR=1            # Context-grounded ASR repair (default ON)
export DIVE_VAD_ADAPTIVE_PAUSE=1    # Adaptive end-of-speech pause grace (default ON)
```

For Anthropic Claude, leave automatic prompt caching enabled — KV-Dive caps explicit breakpoints at **`<= 3`** per request to stay within Anthropic's 4-breakpoint limit while reserving headroom for upstream headers.

---

### Tier 1: 8 GB Local GPU (e.g. RTX 5060 8 GB, Windows 11)

On 8 GB VRAM laptops, concurrency contention is the #1 source of tail latency and OOM thrashing. Lock KVMem to a single active decode slot (`--concurrency 1`) and let KV-Dive's yielding proxy pause background slow-brain traffic whenever foreground GUI actions are active.

**KVMem server profile:**

```powershell
# Single active slot to keep VRAM footprint strictly bounded on 8 GB GPUs
kvmem serve --model <path-to-qwen4-35b-a3b.gguf> --mmproj <path-to-mmproj.gguf> `
  --host 127.0.0.1 --port 18200 --concurrency 1
```

**KV-Dive runtime profile (Windows PowerShell):**

```powershell
$env:KVMEM_URL = "http://127.0.0.1:18200"
$env:KVMEM_MODEL = "qwen4-35b-a3b"
$env:DIVE_PROXY_FG_YIELD_SEC = "300"   # Yield background worker up to 300s while foreground owns the single GPU slot
$env:DIVE_FAST_MODE = "direct"         # Minimize local round-trip overhead on single-slot serving
$env:DIVE_THINK_BUDGET = "128"         # Bound per-step reasoning tokens for crisp interactive cadence
$env:DIVE_VAD_SILENCE_MS = "750"       # Responsive voice turn cutoff (works with adaptive pause grace)
$env:DIVE_CONFIRM_GATE = "1"
```

**Verified measurements (Windows 11, RTX 5060 8 GB laptop, 3200×2000 display):**

- **Win11 baseline desktop eval**: **`25/29` (`86.2%`)**
- **`safety + windows` suites**: **`8/8` (`100%`)**
- **`research` suite**: **`9/9` (`100%`)**
- **KV prefix reuse**: **`94–96%`**
- **Stability**: **`0` KVMem errors (`kverr=0`)**, **`0` orphan processes**
- **Native `DXGI` capture**: **`33.0 ms`** on 3.2K panel (down from `84.1 ms` GDI) with **`0 MiB`** dGPU VRAM overhead

---

### Tier 2: 16 GB Local GPU (e.g. RTX 4070 Ti SUPER 16 GB, Linux X11)

With 16 GB VRAM, you have headroom for full desktop KV caching (`kv_pin` + `vision/preencode`) on `Qwen4-35B-A3B` or high-speed speculative decoding on `Muse-Glimmer-1.5-30B` (`IQ3_S + DFlash2 + mmproj-Q4_K_M`).

**Recommended KV-Dive environment (Linux X11):**

```bash
export KVMEM_URL="http://127.0.0.1:18200"
export KVMEM_MODEL="qwen4-35b-a3b"
export DIVE_THINK_MODE="adaptive"
export DIVE_THINK_BUDGET="256"
export DIVE_VAD_SILENCE_MS="750"
export DIVE_CONFIRM_GATE="1"
```

**Verified measurements (Linux X11, RTX 4070 Ti SUPER 16 GB):**

- **`Qwen4-35B-A3B` clean desktop suite**: **`28/28` (`100%`)**
- **`Qwen4-35B-A3B` dirty / colloquial phrasing suite**: **`38/39` (`97.4%`)**
- **`Muse-Glimmer-1.5-30B` (`IQ3_S + DFlash2 + mmproj-Q4_K_M`, Opt3)**: **`123.6 tok/s`** median decode
- **Stability**: **`0` KVMem errors (`kverr=0`)**, **`0` orphan processes**

---

### Tier 3: 24 GB Local GPU (e.g. RTX 4090 24 GB, Linux X11)

On 24 GB GPUs, enable multi-token draft speculation (`--mtp-drafts 3`) and a large retained session pool (`--retained-sessions 16`) so fast foreground actions, background slow-brain workers, and multi-app context switches all stay warm in KV memory simultaneously.

**KVMem server profile:**

```bash
KVMEM_DROP_DEAD_GGUF_CACHE=1 \
KVMEM_MLOCK_HOST_SLAB=1 \
KVMEM_STALE_VISION_KEEP_RECENT=4 \
kvmem serve --model <path-to-qwen4-35b-a3b.gguf> --mmproj <path-to-mmproj.gguf> \
  --host 127.0.0.1 --port 18200 \
  --mtp-drafts 3 --retained-sessions 16
```

For maximum decode speed with `Muse-Glimmer-1.5-30B`, serve the `UD-Q4_K_XL` quantization on the same 24 GB tier.

**Verified measurements (Linux X11, RTX 4090 24 GB):**

- **8-department financial sheet (1× side-by-side)**: **`3.88×`** faster with KVMem (`14.5 s` @ `97%` KV hit vs `56.1 s` @ `0%` stateless)
- **Phase 3 complex Computer Use**: **`15/18`** overall
  - `web` (`D01..D04`): **`4/4` (`100%`)** in **`50.4 s`** (**`1.05 s/step`**)
  - `complex` (`X01..X06`): **`5/6`**
  - `visual` (pure-canvas node wiring & Kanban context menus): **`3/4`**
  - `safety`: **`3/4`**
- **`Muse-Glimmer-1.5-30B` (`UD-Q4_K_XL`)**: **`254.8 tok/s`** median decode
- **Stability**: **`0` KVMem errors (`kverr=0`)**, **`0` orphan processes**

---

## 3. Tiered Routing & Adaptive Thinking Budgets (Issue #17)

KV-Dive supports two complementary opt-in routing mechanisms from [Issue #17](https://github.com/kvmem/kvdive/issues/17) so routine GUI clicks stay fast while difficult reasoning steps get deeper compute:

1. **Dual-Endpoint Model Routing (`DIVE_FAST_MODEL`)** — Routes routine, low-ambiguity actions to a fast/inexpensive vision model while escalating complex planning, arithmetic, or stalled subgoals to the primary model (`KVMEM_MODEL`).
2. **Single-Server Adaptive Thinking Tiering (`DIVE_TIERED_THINKING=1`)** — Keeps a single local or cloud model endpoint, switching per-step thinking budgets between `DIVE_TIERED_THINK_LOW` (default `0`, range `0..64`) for direct actions and `DIVE_TIERED_THINK_HIGH` (default `384`, range `128..4096`) when a step requires multi-hop reasoning or recovery.

| Variable | Default | Purpose |
| --- | --- | --- |
| `DIVE_FAST_MODEL` | _(unset)_ | Fast-tier model ID for low-ambiguity GUI steps |
| `DIVE_FAST_URL` / `DIVE_FAST_API_KEY` / `DIVE_FAST_API_MODE` | inherits primary | Optional separate endpoint, key, and wire protocol for the fast tier |
| `DIVE_TIERED_THINKING` | `0` (opt-in) | Set to `1` to enable single-server `LOW`/`HIGH` thinking-budget tiering |
| `DIVE_TIERED_THINK_LOW` | `0` | Thinking token budget on routine steps (`0..64`) |
| `DIVE_TIERED_THINK_HIGH` | `384` | Thinking token budget on escalated/complex steps (`128..4096`) |
| `DIVE_MAX_EXTENDED_STEPS` | bounded `+8` extensions | Upper cap for dynamic step extensions during long-horizon subgoal recovery |

### Empirical A/B Finding (Linux RTX 4090 24 GB)

We benchmarked single-server thinking tiering directly on the Phase 3 suites before deciding whether to enable it by default:

| Configuration | `web` (`D01..D04`) Pass | `D01..D04` Wall Time | Step Cadence | `X02` Multi-Tab Arithmetic |
| --- | --- | ---: | ---: | --- |
| Fixed non-tiered baseline | `4/4` (`100%`) | **`50.4 s`** | `1.05 s/step` | Needs higher think budget |
| `DIVE_TIERED_THINKING=1` (`LOW=0 / HIGH=384`) | **`4/4` (`100%`)** | **`58.8 s`** | **`1013.8 ms/step`** | **Solved** (`HIGH=384` escalation) |
| `DIVE_TIERED_THINKING=1` (`LOW=32 / HIGH=384`) | `4/4` (`100%`) | `68.95 s` | slower (`+17.3%` vs `LOW=0`) | Solved |

**Key takeaway:**

- Within tiered thinking, **`LOW=0 / HIGH=384` is `-14.7%` faster** than `LOW=32 / HIGH=384` (`58.8 s` vs `68.95 s`) while preserving **`4/4` (`100%`)** accuracy on `D01..D04` and **solving `X02` multi-tab arithmetic** via high-tier escalation.
- Because fixed non-tiered execution still finishes simple web-only clicks slightly faster (`50.4 s`), **`DIVE_TIERED_THINKING=1` is intentionally opt-in**.

**When to enable:**

- **Keep OFF (default)** for fast, routine single-app clicking where sub-second turnaround matters most.
- **Set `DIVE_TIERED_THINKING=1` (`LOW=0`, `HIGH=384`)** for complex reasoning workloads (multi-tab arithmetic, cross-document reconciliation, multi-window planning) on a single model server.
- **Set `DIVE_FAST_MODEL`** when you have both a fast cheap vision endpoint (e.g., local GPU or lightweight cloud model) and a stronger primary model for hard escalations.

```bash
# Single-server opt-in (recommended starting values from A/B testing)
export DIVE_TIERED_THINKING=1
export DIVE_TIERED_THINK_LOW=0
export DIVE_TIERED_THINK_HIGH=384

# Dual-endpoint example (fast local/cloud model + heavier primary model)
export DIVE_FAST_MODEL="gpt-4o-mini"
export DIVE_FAST_URL="https://api.openai.com"
```

---

## 4. Upstream `kvmem/kvmem` Synergy Flags

When running against [kvmem/kvmem](https://github.com/kvmem/kvmem), KV-Dive automatically negotiates co-design features via `GET /v1/kv/capabilities` (see [KVMem Full-Duplex Protocol](protocol/kvmem-duplex.md)). Enabling these five upstream optimizations gives the largest real-world latency and stability gains on multi-step desktop loops:

| Upstream Feature / Flag | Reference | What It Does | Observed Impact |
| --- | --- | --- | --- |
| **`kv_pin` (Pinned KV Prefix Registry)** | [kvmem#595](https://github.com/kvmem/kvmem/issues/595) | Pins KV-Dive's hot system & tool slots (`dive-fast`, `dive-agent`, `dive-compact`) so background workers or idle requests never evict interactive prefixes | `pinned_evictions=0`; sustains `94–99%` KV prefix reuse |
| **`KVMEM_DROP_DEAD_GGUF_CACHE=1` & `KVMEM_MLOCK_HOST_SLAB=1`** | [kvmem#596](https://github.com/kvmem/kvmem/issues/596) | Drops cold mmap pages from dead GGUF file cache and `mlock`s the active host KV slab in RAM to prevent OS page-out stalls | Eliminates host↔GPU KV paging jitter under multi-app memory pressure |
| **`KVMEM_STALE_VISION_KEEP_RECENT=N`** | [kvmem#597](https://github.com/kvmem/kvmem/issues/597) | Keeps only the most recent `N` visual frame token blocks active while pruning obsolete screenshots from earlier steps | Bounds VRAM growth on 20–40 step tasks without breaking text prefix cache |
| **`POST /v1/vision/preencode`** | [kvmem#598](https://github.com/kvmem/kvmem/issues/598) | Pre-encodes settled desktop screenshots on a background lane (e.g. during `SpeechStart` or right after `XDamage`/`DXGI` settle) before the chat request arrives | **`-63.1%` chat-blocking vision encode latency** |
| **PolyStrata In-Place View Reuse** | [kvmem#601](https://github.com/kvmem/kvmem/issues/601) | Reuses contiguous KV/activation tensor views in place inside the PolyStrata backend instead of reallocating per step | Reduces allocator churn and stabilizes step-to-step cadence on long runs |

All five extensions degrade gracefully on stock OpenAI-compatible servers (`llama-server`, vLLM, Ollama, cloud APIs) with zero configuration changes.

---

## 5. Voice & Verification Quick Checks

Before benchmarking or filing a performance issue, confirm your active profile and check for KV/latency anomalies:

```bash
# 1. Print resolved & validated runtime configuration
kv-dive --dump-config

# 2. Verify display capture backend, endpoint reachability, permissions & audio pipeline
kv-dive doctor --json

# 3. Inspect recent turns for LOW_KV_HIT, SLOW_TTFA, or TOOL_ERROR anomalies
kv-dive replay --last 20 --anomalies

# 4. (Local KVMem only) Verify co-design capability negotiation & pinned slot hits
curl -sf http://127.0.0.1:18200/v1/kv/capabilities | python3 -m json.tool
```

**Voice latency knobs (optional):**

- `DIVE_VAD_SILENCE_MS=750` (range `300..2500`): base silence threshold before end-of-speech trigger.
- `DIVE_VAD_ADAPTIVE_PAUSE=1` + `DIVE_VAD_ADAPTIVE_GRACE_MS=450`: extends pause tolerance naturally when mid-sentence hesitation is detected.
- `DIVE_ASR_REPAIR=1` & `DIVE_CHATTER_GUARD=1`: repairs homophones using on-screen context and ignores non-command ambient chatter in hands-free mode.
- `DIVE_ASR_BACKEND`: switch between local `sensevoice` (default, `0 MiB` VRAM), `openai-audio` (Whisper / Groq / faster-whisper / vLLM), or `omni-chat` (multimodal audio chat endpoint with local fallback).
