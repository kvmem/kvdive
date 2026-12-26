# Changelog

All notable changes to KV-Dive are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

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
