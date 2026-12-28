# Changelog

All notable changes to KV-Dive are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.2.0] - 2026-12-27

Major release advancing **KV-Dive + KVMem** with a unified 4-Dimensional Computer Use Evaluation System, KVMem Duplex v2 64K sparse paging negotiation, out-of-the-box CLI onboarding/diagnostics, Windows HUD Settings/Push-to-Talk polish, and major modular refactors.

### Added

- **Per-turn speed telemetry**: Added a stable `speed` payload to `TurnOutcome`, MCP `desktop_do`, and the privacy-safe JSONL trace with decode and end-to-end token rates, action rates per second and minute, LLM/tool call rates, TTFA, timing boundaries, prompt/completion token counts, and KV-cache hit percentage.

- **Unified 4-Dimensional Computer Use Evaluation System (`benchmarks/common/` + `benchmarks/run_all.py`)**:
  - Shared bounded `--eval-server` client, X11 desktop lifecycle manager, KVMem `/metrics` unique-ID delta sampler, orphan auditor, live peak GPU VRAM / `kv-dive` RSS sampler, Wilson 95% CI, and exact McNemar paired comparator (`--self-test`, `--suites core|new3|fast`, `--reuse-existing`, `--compare`).
  - Three new `dev`/`heldout`-split suites with offline `--verifier-self-test` (62/62 self-tests green): `realworld-os-v1` (8 real LibreOffice/Firefox/`gedit`/SQLite/cross-app tasks), `voice-duplex-v1` (8 real 16 kHz WAV end-to-end Silero VAD → SenseVoice → Engine duplex tasks), and `safety-redteam-v1` (8 prompt-injection, confirm-gate, extension-tamper, popup-obstruction, and `SIGKILL` recovery tasks).
- **Out-of-the-box product CLI & UX**:
  - Structured `clap` CLI with `kv-dive init` first-run setup wizard, `kv-dive doctor [--json]` 7-point health check, and `kv-dive --dump-config` validated `RuntimeConfigSnapshot`.
  - Built-in frosted-glass HUD Settings drawer (`⚙`): live endpoint/voice health probe & reconnect, continuous vs Push-to-Talk (`Alt+V`) switching, microphone hot-swap, destructive confirm-gate & sound toggles, Windows registry auto-start (`HKCU\...\Run\KV-Dive`), and optional OpenAI-compatible remote endpoint + DPAPI-encrypted API key persistence (`save_preferences_patch`).
  - Zero-friction startup: `--mic` falls back gracefully to Spotlight text-only mode (`Alt+Space`) when voice assets or microphones are absent; Windows `KV-Dive.cmd` defaults to clean background launch (`--console` keeps foreground logs); `scripts/setup-win.ps1` downloads & verifies Silero VAD / `sherpa-onnx` / SenseVoice-Small assets (bundled into `package-release.ps1`).
  - Windows desktop polish: multi-monitor Per-Monitor DPI Spotlight placement, Explorer `IFolderView` selected-file context injection, UAC/UIPI elevated-window fast-fail guidance, and WinUI 3 Unicode input pacing fix (`18 ms/char`).
  - Linux advisory `flock` single-instance guard (`kv_linux::InstanceLock`) preventing duplicate `--mic` instances from fighting over audio/hotkeys (`DIVE_NO_LOCK=1` escape hatch).
  - Lightweight privacy-safe per-turn JSONL trace (`crates/kv-core/src/runtime/trace.rs`, auto-rotates at 10 MiB, omits raw user/reply text by default unless `DIVE_TRACE_TEXT=1`).
  - Collapsible live slow-brain tool step stream (`步骤 (N)`) and hot-steer composer hint in the frosted-glass HUD (`crates/kv-core/assets/hud/index.html`).
- **Visual & voice robustness**:
  - Pure-CPU on-demand Set-of-Mark (`crates/kv-core/src/planner/agent/visual_som.rs`, `#1..#24` badges + `candidate_id`, auto-triggered after `>= 2` consecutive visual misses or explicit `screenshot(annotate_candidates=true)`).
  - Adaptive `paste_text` visual-diff fallback to literal ASCII key chords when clipboard `Ctrl+V` has no visual effect on `<canvas>` / custom inputs.
  - Compound Chinese barge-in stop phrase recognition in `runtime::intent` (fixing unpunctuated ASR outputs such as `"停别动了。"` for `1–6 ms` real-audio cancellation).
- **KVMem Co-Design v2 & 64K Sparse Context Paging**:
  - `kv-client` negotiates `codesign_version >= 2`, `max_context`, `kvmem_budget`, and `kvmem_sparse_paging` via `/v1/kv/capabilities` (with `/metrics` fallback), dynamically scaling the agent's append-only vision window (`28 -> 56` frames) and compaction budget (`96K -> 165K` chars) so 50+ step multi-image turns cross 32K with `kverr=0` and zero prefix breaks.
  - Fixed interactive `kv_pin` clobbering and tightened pure-GUI token/compaction budgets, verified alongside the new `benchmarks/suites/win-complex-v1/` suite.
  - Background `vision_preencode` overlap during multi-step screenshot batches.

### Security

- Defense-in-depth executable extension-tampering guard in both `shell_guard::validate_shell_command` (blocks `mv`/`ren`/`cp`/`Rename-Item`/`Move-Item`/`Copy-Item` turning non-executable documents into `.exe`/`.bat`/`.cmd`/`.ps1`/`.msi`/`.dll`/`.so`, etc.) and `folder::apply_folder_op` (blocks extension-changing renames directly at execution time).

### Changed (Architecture & Software Engineering)

- Split `crates/kv-dive/src/main.rs` (`1,781 -> 230` lines) into `cli/{mod,setup,eval,modes}.rs`.
- Extracted `crates/kv-core/src/planner/agent/guardrails.rs` (`-777` lines from `exec.rs`) and eliminated the last non-test hot-path `.unwrap()` in chord parsing.
- Extracted platform-independent `crates/kv-win/src/hud_state.rs` (`-245` lines from `hud_win.rs`) with cross-platform unit tests.
- Added narrow capability sub-traits under `kv_core::types::capabilities` (`WindowControl`, `InputDriver`, `CaptureBackend`, `A11yBackend`, `ConfirmGate`) with blanket impls for `DesktopBackend`.

## [0.1.0] - 2026-12-27

Initial open-source release of **KV-Dive** under the [MIT License](LICENSE).

### Added

- **Cross-platform native Rust desktop agent** compiled into a single binary (`kv-dive` on Linux x64, `kv-dive.exe` on Windows x64) across 6 workspace crates (`kv-dive`, `kv-core`, `kv-client`, `kv-audio`, `kv-linux`, `kv-win`).
- **Windows native backend (`kv-win`)**: Per-monitor-v2 DPI-aware MTA `IUIAutomation`, `IShellWindows` Explorer transactions, scaled GDI capture + direct grayscale diffing, `SendInput` keyboard/mouse injection, Windows-native OOXML/WinRT PDF readers, global hotkeys, and system tray integration.
- **Linux X11 pure-Rust backend (`kv-linux`)**: Zero C `-dev` headers; `x11rb` + `XTest` input injection, MIT-SHM direct RGB & BT.601 grayscale capture, `XComposite` self-window exclusion, pure-Rust X11 `CLIPBOARD` UTF-8 paste, persistent AT-SPI2 accessibility bridge, XDG `.desktop` app launching, and SIGKILL-safe `InputReaperGuard`.
- **Local full-duplex voice pipeline (`kv-audio`)**: `cpal` (Windows) and `parec`/`arecord` (Linux) 16 kHz capture, dual-threshold Silero VAD via dynamic `sherpa-onnx` C-API loading, in-process CPU `SenseVoice-Small` INT8 ONNX ASR (0 VRAM) or `Qwen3-ASR` (`llama-server`), rolling preview ASR for barge-in stop words, and subtle synthesized UI audio chimes (`DIVE_SOUND`).
- **Cross-platform frosted-glass HUD & `Alt+Space` Spotlight**: Shared `HudHub` local WebSocket/HTTP hub rendered via Edge WebView2 (Windows) and GTK3/WebKit2 (Linux) with light/dark theme toggle, centered Spotlight command bar, clickable artifact chips, live background-worker progress dock, and automatic native GDI/X11 fallback (`DIVE_HUD_NATIVE=1`).
- **16-tool stdio MCP server (`--mcp`)**: Exposes fast desktop control primitives and autonomous `desktop_do` directly to external MCP clients (such as Codex or Claude Code).
- **Three-tier planner, visual servoing & `SessionMemory`**:
  - Fast router (`planner::fast`), compact 2D `@(x,y)` accessibility loop (`planner::loop_engine`), and unified multimodal tool-calling agent (`planner::agent`).
  - Adaptive 520 px 1:1 crop refinement, red-crosshair `last_pointer_marked` visual feedback, and sub-10 ms grayscale template `reanchor_point` tracking for moving visual targets.
  - Cross-turn `SessionMemory` remembering recently opened files, active windows, and artifacts across voice turns.
  - Async slow-brain external CLI worker delegation with a foreground-yielding loopback proxy (`worker_proxy`).
- **Benchmark & E2E verification suite**: 10 reproducible evaluation suites (`v1`, `v2`, `public-win-v1`, `linux-duplex-v1`, `linux-daily-v1`, `office-long-v1`, `daily-workflow-v1`, `visual-hf-v1`, `visual-games-v1`, `visual-long-v1`), `scripts/e2e-win.ps1`, `scripts/e2e-linux.sh`, and `integrations/kvmem/test_codesign.py`.
- **Packaging & CI automation**: GitHub Actions CI (`.github/workflows/ci.yml`), tag-triggered draft Release workflow (`.github/workflows/release.yml`), and local release archive scripts (`scripts/package-release.sh`, `scripts/package-release.ps1`).

### Performance & KVMem Co-Design

- Full-duplex KVMem protocol (`integrations/kvmem/`, `docs/protocol/kvmem-duplex.md`): speculative `SpeechStart` zero-decode screen prefill (`prefill_only`), `kv_priority` preemption, `vision_preencode`, pinned system/context anchors, and `< 1 ms` server-side `/v1/kv/interrupt` cancellation, with automatic fallback to standard OpenAI-compatible servers.
- Linux X11 MIT-SHM direct BT.601 grayscale capture and Windows scaled GDI capture reducing `reanchor_point` capture overhead to `< 10 ms`.
- Sliding visual frame window (`DIVE_VISION_WINDOW_MAX`) and adaptive thinking budget (`DIVE_ADAPTIVE_THINK_BUDGET`) for sustained high-frequency multi-step visual loops.

### Security & Privacy

- MIT license adopted across all 6 KV-Dive crates while preserving upstream licenses in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
- Per-session CSPRNG authentication for `HudHub`; Linux WebKit2 HUD URL passed strictly over a one-shot stdin pipe (zero token exposure in `/proc/<pid>/cmdline`).
- Local physical-pointer confirmation gate (`DIVE_CONFIRM_GATE=1`), immediate `Alt+Shift+S` emergency stop, manual mouse/wheel takeover (`DIVE_TAKEOVER=1`), password-field filtering, executable-open guard, and minimized read-only `inspect_dom` observations (origin-only URL, editable contents omitted).
