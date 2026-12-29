# KV-Dive × KVMem Full-Duplex Co-Design Protocol (v2)

[简体中文摘要](kvmem-duplex.zh-CN.md) | English | [Documentation home](../README.md)

This specification defines the serving-layer co-design protocol between **KV-Dive** (`crates/kv-client` + `crates/kv-core`) and **KVMem** (formalized natively in `kvmem/backends/polystrata/terminal/serve/codesign.py` with contract tests, plus the backwards-compatible `integrations/kvmem/` patcher for stock external installs). Every extension is **100% backwards-compatible**: standard OpenAI-compatible servers and stock KVMem ignore unknown fields, return HTTP 404 on `/v1/kv/*`, and degrade gracefully with zero configuration changes.

---

## 1. Capability Discovery (`GET /v1/kv/capabilities`)

`kv-client` probes `GET /v1/kv/capabilities` once per session (900 ms timeout).

Response (`200 OK`):

```json
{
  "codesign_version": 2,
  "features": [
    "priority_preempt",
    "priority_queue",
    "tenant_isolation",
    "prefill_only",
    "server_interrupt",
    "pin_registry",
    "duplex_telemetry",
    "vision_preencode",
    "sparse_context_paging"
  ],
  "max_context": 65536,
  "kvmem_budget": 28672,
  "kvmem_sparse_paging": true,
  "pinned_slots": ["dive-fast", "dive-compact", "dive-compact-live", "dive-agent", "dive-agent-live"],
  "active": {"fast": 0, "external": 0, "background": 0, "interactive": 0},
  "stats": {
    "bg_prefills": 8,
    "bg_skipped_busy": 0,
    "bg_preempted": 1,
    "interactive_prefills": 0,
    "interrupts": 4,
    "interrupt_cancelled_reqs": 3,
    "pinned_hits": 36,
    "pinned_evictions": 0,
    "priority_fastlane_jumps": 2
  },
  "slots": {
    "dive-fast": {"prompt_tokens": 1346, "cached_tokens": 1295, "hits": 19, "evictions": 0}
  }
}
```

### v2 Long-Horizon Sparse Context Negotiation (`max_context` / `kvmem_sparse_paging`)

When KVMem runs with logical context exceeding the active GPU KV budget (`--context 65536 --budget 28672 --reserve 2048 --host-mib 4096`), `/v1/kv/capabilities` advertises `codesign_version: 2`, `max_context: 65536`, `kvmem_budget: 28672`, and `kvmem_sparse_paging: true`. `kv-core`'s agent loop reads `caps.effective_max_context()` and scales its append-only visual window (`28 -> 56` frames) and history compaction threshold (`78K -> 165K` budget chars) accordingly, allowing 50+ step multi-image workflows to cross 32K without client-side history pruning breaking KV prefix reuse.

---

## 2. Chat Completion Extensions (`POST /v1/chat/completions`)

| Field | Type | Default | Semantics |
|---|---|---|---|
| `kv_priority` | `"interrupt" \| "interactive" \| "background"` | `"interactive"` | `background` yields immediately if busy (`skipped_busy`) and aborts in ms when `interactive` or `interrupt` arrives; `interrupt` cancels active `background` + `interactive` turns before acquiring the engine lock. |
| `prefill_only` | `bool` | `false` | Runs zero-decode prefill (`GEN 0 prefill=1` on `kvmem.Prompt`), populating the KV checkpoint for `prompt_cache_key` with `completion_tokens: 0`. |
| `kv_pin` | `bool` | `false` | Registers `prompt_cache_key` in the server's pin registry and reports per-slot cache hits vs unexpected `cached_tokens == 0` evictions in `kv_duplex`. |
| `kv_reason` | `string` | `""` | Short diagnostic tag (e.g., `"speech_start_screen_prefill"`). |

### Prefix Alignment Requirement for `prefill_only`

To guarantee 99%+ KV reuse when `kv-core` executes Step 1 after a `SpeechStart` speculative prefill:
1. Both `prefill_only` and the follow-up interactive turn MUST carry identical `prompt_cache_key` (`dive-compact-live`), identical `response_format` (`{"type": "json_object"}`), and identical `[system, user(screen), assistant({"ready":true})]` turns before the final `user` turn.
2. Putting the live screen observation in turn 1 (`user(screen)`) followed by `assistant({"ready":true})` aligns PolyStrata's `turn_at` checkpoint right before turn 2 (`user({"task": spoken})`), so only the short spoken instruction (~16 tokens) needs incremental prefill after transcription completes.
3. Background keepalive pings MUST also preserve `response_format`, because PolyStrata's `prepare_format()` augments the system prompt when JSON mode is requested; omitting it diverges the prefix and evicts the warm slot.

---

## 3. Millisecond Server-Side Interrupt (`POST /v1/kv/interrupt`)

Cancels in-flight generations on the server immediately without waiting for TCP socket teardown or next token emission.

Request:

```json
{"scope": "all", "reason": "barge_in"}
```

Response (`200 OK`):

```json
{"ok": true, "scope": "all", "reason": "barge_in", "cancelled": 1, "elapsed_ms": 0.04}
```

- `scope`: `"all"` (cancels both `background` and `interactive` turns) or `"background"` (cancels speculative prefills only).
- Triggered automatically by `DesktopEngine::interrupt()` on voice barge-in, `Alt+Shift+S`, manual mouse/wheel takeover, mid-flight steer overrides, and client-side `prefill_only` timeout cleanup (`scope: "background"`, `reason: "prefill_timeout"`).

---

## 3.5. Optional Speculative Vision Pre-Encode (`POST /v1/vision/preencode`)

Advertised via `"vision_preencode"` in `/v1/kv/capabilities` when a vision encoder is attached. Allows `SpeechStart` on weak-UIA windows (such as custom-drawn canvases) to pre-encode a window screenshot into VisionShm before transcription finishes.

Request:

```json
{"image_url": "data:image/png;base64,..."}
```

Response (`200 OK`):

```json
{"ok": true, "preempted": false, "tokens": 512, "elapsed_ms": 1840.2, "on_cpu": true}
```

- When `strata-vision` runs on CPU (`--vision-device cpu`), encoding runs **lock-free** without acquiring the text inference lock (`svc.fifo`), overlapping CPU image encoding with GPU KV prefill and preserving full GPU expert cache residency.
- When `strata-vision` runs on GPU, it attempts a non-blocking acquire and returns `{"ok": true, "preempted": true}` immediately if an interactive turn is active.

---

## 4. Empirical Results (Ubuntu 22.04 Workstation, RTX 4070 Ti SUPER 16 GiB, NVMe SSD)

Measured with `Qwen4-35B-A3B-UD-IQ3_XXS` (`--history-reuse --retained-sessions 8 --budget 8192 --kv-type q8_0`, 86% experts VRAM-resident, ~135–160 tok/s decode):

### A. Zero-Leakage Dense Webpage Speculative Prefill Micro-Benchmark (~3.2K tokens, 72 controls with `@(x,y)`)

| Mode | Prompt Tokens | Cached Tokens | Interactive Wall Time | Speedup |
|---|---:|---:|---:|---:|
| Unseen screen, no speculative prefill | 3,144 | 0 (0.0%) | 1,332.9 ms | 1.00× |
| Unseen screen + `SpeechStart` `prefill_only` (`1,259.1 ms` overlapped with speech) | 3,217 | 3,201 (99.5%) | **152.9 ms** | **8.72×** |

### B. Paired 16-Task Linux Desktop & Full-Duplex Suite (`linux-duplex-v1`)

| Metric | Stock KVMem | Co-Designed KVMem | Delta |
|---|---:|---:|---:|
| Pass rate | 15 / 16 (93.8%) | **16 / 16 (100%)** | +1 (`L16` mid-flight steer fixed by `/v1/kv/interrupt`) |
| Total wall time (16 tasks) | 17.28 s | **16.04 s** | **1.08×** (`L07` −0.72 s, `L12` −0.55 s) |
| Median wall / Median TTFA | 0.81 s / 232 ms | **0.80 s / 229 ms** | — |
| Overall KV cache hit rate | 88.9% | **92.5%** | **+3.6 pp** (`L07` 75% → 95%) |
| Speculative screen prefill hits | 0 | **1** | Active on `SpeechStart` |
| Pinned anchor evictions (`fast` / `compact` / `compact-live`) | N/A | **0 / 0 / 0** | Zero unexpected evictions |
| Barge-in stop latency / leaked OS actions (`L15`) | < 1 ms / 0 | **< 1 ms / 0** | Server cancelled in 0.04 ms |
