# KV-Dive Architecture

KV-Dive is organized around strict unidirectional boundaries so that OS automation, voice I/O, LLM transport, and evaluation can evolve independently without coupling.

## Crate Dependency Graph

```mermaid
graph TD
    CLI["kv-dive<br/>CLI & Live Voice Daemon"] --> CORE["kv-core<br/>Runtime · Planner · Grounding"]
    CLI --> AUDIO["kv-audio<br/>cpal · Silero VAD · Local ASR"]
    CLI --> WIN["kv-win<br/>Win32 · COM · UIA · GDI · HUD"]
    CLI --> CLIENT["kv-client<br/>OpenAI API + KVMem Protocol"]
    CORE --> CLIENT
    WIN --> CORE
```

### Crate Responsibilities

| Crate | Responsibility | OS-Specific? |
|---|---|---|
| `crates/kv-client` | OpenAI-compatible HTTP/SSE client, multi-lane KV prefix-cache tracking, eviction self-healing, and upcoming KVMem full-duplex protocol extensions (`kv_priority`, `prefill_only`, pinned lanes, steer rollback). Falls back seamlessly to standard OpenAI-compatible endpoints. | No |
| `crates/kv-core` | OS-agnostic desktop agent engine split into three pipeline layers: `runtime/` (`engine`, `intent`), `planner/` (`fast`, `loop_engine`, `agent`, `verify`), and `grounding/` (`surface`, `overlay`, `resolve`), plus shared `types`, `prefs`, and safe `folder` validation. | No |
| `crates/kv-win` | Windows implementation of `DesktopBackend` and HUD (`IUIAutomation` on a dedicated per-monitor-v2 DPI-aware MTA thread, `IShellWindows`, GDI capture, `SendInput`, global hotkeys, click-through overlay HUD). | Yes (`cfg(windows)`) |
| `crates/kv-audio` | 16 kHz microphone capture (`cpal`) with auto-reconnect, dual-threshold Silero VAD via dynamic `sherpa-onnx` C-API loading, and local `llama-server` ASR lifecycle management. | Cross-platform (DLLs on Windows) |
| `crates/kv-dive` | Single native executable (`--mic`, `--run`, `--eval-server`, `--check`, `--list-inputs`, `--test-audio`). | Thin wrapper |

## Three-Tier Execution Pipeline

1. **Fast Router (`planner::fast`)**: Handles single-shot actions (cancel, clarify, clipboard, window lifecycle, app launch, transactional Explorer folder ops, whole-desktop popup dismissal) in 1 model call (~0.9–1.9 s).
2. **Compact Control Loop (`planner::loop_engine` + `grounding::surface`)**: Projects the active window's UIA tree into compact 2D `@(x,y)` coordinates in visual reading order with `[i/N]` tab numbering, tracks an objective `before -> after` execution ledger and action counts, verifies state transitions via lightweight 48×32 frame/UIA checks (`planner::verify`), and escalates to visual point grounding (`grounding::overlay`) when UIA is sparse.
3. **General Desktop Agent (`planner::agent`)**: Compact 12-tool fallback for multi-window or open-ended workflows, guarded by output-aware loop detection and a zero-tool grounding invariant (forbids claiming visual observation or completion without inspecting screen state).

## Repository Boundaries

- `crates/` — Production Rust workspace only.
- `integrations/` — Cross-repo protocol adapters and development shims (e.g., KVMem server-side co-design contract; upstream server implementation lives in `kvmem/kvmem`).
- `benchmarks/` — Reproducible desktop evaluation suites (`suites/`), deterministic HTML/UI test fixtures (`fixtures/`), and gitignored local outputs (`results/`).
- `docs/` — Evergreen architecture and protocol specifications only (no dated scratch logs).
- `scripts/` — Build, environment setup, and Windows Session 1 end-to-end verification scripts.
