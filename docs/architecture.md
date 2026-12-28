# KV-Dive Architecture

KV-Dive is organized around strict unidirectional boundaries so that OS automation, voice I/O, LLM transport, HUD presentation, MCP integration, and evaluation evolve independently without cross-layer coupling.

## Crate Dependency Graph

```mermaid
graph TD
    CLI["kv-dive<br/>clap CLI · init/doctor · Voice · Chat · MCP"] --> CORE["kv-core<br/>Runtime/Trace/Config · Planner/SoM/Guardrails · Grounding · HudHub · MCP"]
    CLI --> AUDIO["kv-audio<br/>cpal / parec · Silero VAD · ASR · Chimes"]
    CLI --> WIN["kv-win<br/>Win32 · COM · UIA · Scaled GDI · WebView2/GDI HUD"]
    CLI --> LINUX["kv-linux<br/>Pure-Rust X11/XTest · MIT-SHM · AT-SPI2 · InstanceLock · WebKit2 HUD"]
    CLI --> CLIENT["kv-client<br/>OpenAI API + KVMem Duplex v2 (64K Sparse Paging)"]
    CORE --> CLIENT
    WIN --> CORE
    LINUX --> CORE
```

### Crate Responsibilities

| Crate | Key Modules & Responsibility | OS-Specific? |
|---|---|---|
| `crates/kv-client` | `kvmem.rs`: OpenAI-compatible HTTP/SSE client, multi-lane KV prefix-cache tracking, eviction self-healing, and KVMem full-duplex v2 protocol extensions (`kv_priority`, `prefill_only`, `vision_preencode`, pinned lanes, `/v1/kv/interrupt`, and `max_context`/`kvmem_sparse_paging` capability negotiation). Falls back seamlessly to standard OpenAI-compatible endpoints. | No |
| `crates/kv-core` | `runtime/` (`engine`, `intent`, cross-turn `memory::SessionMemory`, `monitor::SpeedMetrics`, privacy-safe per-turn JSONL `trace`), `planner/` (`fast`, `loop_engine`, `agent` split cleanly across `mod`, `exec`, `guardrails`, `reanchor`, `visual_annotate`, `visual_som`, `tools_io`, `ui`, `schema`, `verify`, async `worker` + `worker_proxy`), `grounding/` (`surface`, `overlay`, `resolve`, read-only CDP `dom`), `config` (`RuntimeConfigSnapshot` validation & `--dump-config`), `hud_hub`, `mcp` (16-tool stdio JSON-RPC 2.0 server), `shell_guard`, `folder`, `prefs`, and `types` (including narrow `types::capabilities` sub-traits). | No |
| `crates/kv-win` | Windows `DesktopBackend` & HUD: dedicated per-monitor-v2 DPI-aware MTA `IUIAutomation` thread (`uia_win`), `IShellWindows` (`windows_win`, `folder`), scaled GDI capture + direct grayscale diffing (`capture_win`), `SendInput` (`input_win`), Edge WebView2 frosted-glass HUD (`hud_webview`) with native GDI fallback, cross-platform testable state projection (`hud_state`), tray (`hud_win`, `hud_render`), and Windows-native OOXML/WinRT PDF helpers (`shell_win`). | Yes (`cfg(windows)`) |
| `crates/kv-linux` | Linux X11 `DesktopBackend` & HUD using pure-Rust `x11rb` + `XTest` (zero C `-dev` headers): EWMH & bare-X11 window management (`windows_linux`), MIT-SHM RGB + direct BT.601 grayscale capture with `XComposite` self-exclusion (`capture_linux`), pure-Rust X11 `CLIPBOARD` UTF-8 paste & mouse/keyboard injection (`input_linux`), SIGKILL-safe `InputReaperGuard` (`safety_linux`), advisory `flock` single-instance guard (`instance_lock`), persistent AT-SPI2 bridge (`a11y_linux`), XDG `.desktop` launcher (`apps_linux`), and GTK3/WebKit2 glass HUD with stdin-pipe URL isolation & pure-Rust X11 fallback (`hud_linux`). | Yes (`cfg(target_os = "linux")`) |
| `crates/kv-audio` | 16 kHz microphone capture (`cpal` on Windows/macOS; `parec`/`arecord` pipe on Linux with zero `alsa-dev` requirement), dual-threshold Silero VAD via dynamic `sherpa-onnx` C-API loading (`vad`), in-process `SenseVoice-Small` INT8 ONNX or `llama-server` `Qwen3-ASR` lifecycle (`asr`), and subtle synthesized UI sound cues (`chime`). | Cross-platform |
| `crates/kv-dive` | Single native executable structured with `clap` (`cli/{mod,setup,eval,modes}`): `init`, `doctor [--json]`, `--dump-config`, `--mic`, `--chat`, `--mcp`, `--run`, `--eval-server`, `--check`, `--list-inputs`, `--test-audio`, `--headless`, `--version`, `--help`. | Thin wrapper |

## Three-Tier Execution Pipeline

1. **Fast Router (`planner::fast`)**: Handles single-shot actions (cancel, clarify, clipboard, window lifecycle, app launch, transactional Explorer/folder ops, whole-desktop popup dismissal) in 1 model call (~0.9–1.9 s).
   Speed telemetry in `runtime::monitor` emits measured per-turn `speed` labels in `TurnOutcome`, MCP `desktop_do`, and JSONL traces. Decode `tokens_per_second` uses completion tokens divided by decode time. `end_to_end_tokens_per_second`, `actions_per_second`, and `actions_per_minute` use the complete turn wall time. LLM-call and tool-call rates use that same wall-time boundary.
2. **Compact Control Loop (`planner::loop_engine` + `grounding::surface`)**: Projects the active window's UIA / AT-SPI2 tree into compact 2D `@(x,y)` coordinates in visual reading order with `[i/N]` tab numbering, tracks an objective `before -> after` execution ledger and action counts, verifies state transitions via lightweight 48×32 grayscale frame/UIA diffs (`planner::verify`), and escalates to visual point grounding (`grounding::overlay`) when accessibility data is sparse.
3. **Unified General Desktop Agent (`planner::agent`)**: Multimodal tool-calling loop for multi-window, pure-visual `<canvas>`, and open-ended workflows, featuring:
   - Turn-1 `[Visible controls]` injection and post-action `ui_diff` verification;
   - Adaptive 520 px 1:1 crop refinement, red-crosshair `last_pointer_marked` visual feedback (`visual_annotate`), and fast sub-10 ms grayscale template `reanchor_point` tracking (`reanchor`) for moving/dynamic targets;
   - Sliding visual frame window (`DIVE_VISION_WINDOW_MAX`), adaptive thinking budget (`DIVE_ADAPTIVE_THINK_BUDGET`), cross-turn `SessionMemory` (`runtime::memory`), and guarded workspace/office I/O (`tools_io`, `shell_guard`);
   - Optional background slow-brain delegation (`worker` + `worker_proxy`) that automatically yields LLM slots whenever foreground voice/GUI turns arrive.

## Repository Boundaries

- `crates/` — Production Rust workspace only.
- `integrations/` — Cross-repo protocol adapters and development shims (e.g., KVMem server-side co-design contract; upstream server implementation lives in `kvmem/kvmem`).
- `benchmarks/` — Reproducible desktop evaluation suites (`suites/`), deterministic HTML/UI test fixtures (`fixtures/`), and gitignored local outputs (`results/`).
- `docs/` — Evergreen architecture, protocol specifications, and release guides (no dated scratch logs).
- `scripts/` — End-to-end verification (`e2e-win.ps1`, `e2e-linux.sh`), remote mic forwarding (`linux-remote-mic.sh`), and release packaging (`package-release.sh`, `package-release.ps1`).
