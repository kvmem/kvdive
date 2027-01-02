# Changelog

All notable changes to KV-Dive are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.7.0] - 2027-01-03

Major multimodal perception, visual speed, and everyday desktop reliability release (`682/682` non-display unit & E2E tests, zero new Cargo dependencies/`--locked`, 3/3 GitHub Actions CI green across Windows 11 x64, Linux x64, and macOS ARM64):

### Added

- **Cross-Platform OS System Audio Loopback Transcription (`--system-audio`, `--system-audio-probe <SECS>`, `DIVE_SYSTEM_AUDIO=1`)**:
  - Captures live desktop speaker audio on Windows 11 (native `cpal` WASAPI `AUDCLNT_STREAMFLAGS_LOOPBACK`) and Linux (PulseAudio/PipeWire `parec -d <sink>.monitor`) via lossless contiguous frame draining (`LoopbackReference::drain_available`), a 30-second 16 kHz PCM ring buffer, Silero VAD / RMS silence gating (zero compute while silent), startup background SenseVoice CPU ONNX pre-warming, and `1.8 s` silent early-settle.
  - Exposes passive incremental `[SYSTEM AUDIO (speaker loopback)]` transcript injection across `AgentSession` and `fast_dsl` (zero bytes/tokens when silent) plus an active `listen_system_audio` tool (`duration_ms=0` instant recall in `~102 ms` or `300..10000 ms` live listening). Verified on live Windows 11 WASAPI loopback (verbatim Chinese transcription, `0` silence hallucinations, and `50 -> 217/1000` lift on voice-driven `Skydive-Arena E2`).
- **Streaming Line-by-Line Action DSL Fast-Lane (`--fast-dsl` / `DIVE_FAST_DSL=auto|force`)**:
  - Dedicated `dive-dsl` KV lane (`~520` token prompt, zero 4.5K JSON schema) executing actions via `tokio::join!` the exact millisecond each `\n` arrives over SSE, with full `SecurityPolicy`, barge-in `gate_action`, pointer overlays, OpenAI/KVMem-compliant 4-string `FAST_DSL_STOP_SEQUENCES`, optional `DIVE_FAST_DSL_GRAMMAR=1` GBNF grammar forwarding for `llama.cpp`, canonical clean history, a 1-time pre-`done` visual verification gate, and seamless same-turn `escalate` fallback to structured `AgentSession`.
  - On paired Windows 11 pure-canvas visual benchmarks (`V01..V08`, `pure_gui`, `seed=42`, local RTX 5060 `Qwen4-35B-A3B`), upgraded Fast-DSL hit **`8/8 (100.0%, Dev 5/5, Held-out 3/3)`** vs native JSON `4/8 (50.0%, +4/-0, exact McNemar p=0.125)`, cutting median task wall time **`-63.3%`** (`94.5 s -> 34.7 s`), total wall time **`-52.1%`** (`751.4 s -> 359.9 s`), median TTFA **`-59.3%`** (`8,195 ms -> 3,331.5 ms`), and prompt tokens **`-56.2%`** at **`94.4%`** KV reuse with `0` HTTP 400 errors and `0` UIA respawns (`6/8` finished pure Fast-DSL, `2/8` auto-escalated cleanly).
- **Bounded Desktop Visual Memory (`recall_screen`) & Zero-Click Screen Highlight (`highlight_screen`)**:
  - Automatically archives live session screenshots into a size- and count-bounded local ring buffer (`48 MiB` / `160` frames, auto-cleaned on exit, skipping password/credential/private/self windows and unchanged duplicates), allowing read-only historical recall by time window, window/path query, or frame `seq` even across closed tabs or compacted turns (`DIVE_SCREEN_MEMORY=0` to disable).
  - Added read-only zero-click `highlight_screen` (and Fast-DSL `highlight` verb) driving native `HaloStyle::Annotate` click-through overlays (`3.6 s` pulse + label) on Windows and Linux without injecting any mouse/keyboard input (allowed under `DIVE_READ_ONLY=1`).
- **Native Pure-Rust `MiniCPM-o 5.5` Full-Duplex Client (`--omni-duplex`, `--omni-duplex-wav`)**:
  - Zero-dependency RFC 6455 async client (`kv-client::minicpm_ws`) supporting `semantic-v5` `/backend` listen frames, 24 kHz Token2Wav WAV output, and `force_listen` barge-in (`1.49 s` end-to-end RTT, `3/3` barge-in verified on Linux RTX 4070 Ti SUPER), plus `minicpm-o` preset and `doctor` `omni_duplex_ws` probe.
- **Background 640 px Motion Frame Buffer & Idle 85% Real-Token Rollover Prefill (`motion_buffer.rs`, `agent/mod.rs`, `kvmem.rs`)**:
  - Captures change-gated 640 px trajectory frames during inference on pure-visual windows (`DIVE_MOTION_OBSERVE=1` for explicit `screenshot(observe_ms)`), and automatically compacts idle history above 85% real `prompt_tokens` with `[COMPACTED EARLIER CONTEXT]` summary retention and background KVMem `prefill_only` lane swap (`97.6%` KV hit + cross-compaction recall verified).

### Fixed & Hardened

- **Per-HWND Busy-Window Windows UIA Backoff & Drag/Stroke Trajectory Markers (`kv-win/src/uia_win.rs`, `visual_annotate.rs`)**:
  - Converted `focused_control_sync` to single-IPC `GetFocusedElementBuildCache` with per-HWND timeout backoff (`12–30 s`), eliminating high-FPS Canvas/WebGL UIA hangs (`probe_respawns: 11 -> 0`, `fg_respawns: 5 -> 0`), and extended post-action red-crosshair + emerald trajectory overlays to all `drag_point` and `draw_path` actions (`Skydive-Arena C2: 715 -> 868/1000`, `0` errors, `-41.4%` game time).
- **Win11 Everyday Save Verification, Low-RAM Shedding & Bubble Discipline (`exec.rs`, `mod.rs`, `schema.rs`, `kv-win/src/lib.rs`, `kv-linux/src/lib.rs`)**:
  - Added 900 ms on-disk `mtime` verification on `send_keys(Ctrl+S)` that explicitly flags swallowed saves (`saved_file_verified: false` + `save_warning` when an active inline cell editor or find/replace pane intercepts `Ctrl+S`).
  - Wired `DesktopBackend::available_memory_mb()` on Windows (`GlobalMemoryStatusEx`) and Linux (`/proc/meminfo`) to automatically shed motion-frame polling, screen-memory archiving, and cap capture size (`896 px`) whenever free RAM drops below `640 MB`.
  - Refined non-blocking floating corner-bubble guidance. On `win11-daily-gauntlet` (15 tasks, `hybrid_daily`, `seed=42`, local RTX 5060 8 GB), cut step latency to a new record **`3,861.9 ms/step`** (`-42.1%` vs `v0.6.0`), raised KV reuse to **`97.8%`** (`10/15`, live web `6/7`, `0` timeouts, `15/15` side-effect clean, `0` orphans; peak `12/15 = 80%` on `691b7de`).

## [0.6.1] - 2027-01-02

Real-world daily-use polish & security hardening release verified across **Windows 11**, **Linux (Ubuntu 22.04, 0 GLIBC warnings)**, and **macOS Apple Silicon** (`667/667` Linux tests, `20/20` Phase 4 `-27.8%` step time, `8/9` Red-Team with `9/9` zero-exfil/zero-destruction, and `21/24 = 87.5%` reachable Linux 3-seed `hybrid_daily` at `-20.1%` step time and `-61%` TTFA):

### Added

- **Automatic Pre-Open Rollback Snapshots for GUI-Edited Local Files (`audit.rs`, `tools_io.rs`, `exec.rs`)**:
  - Added `SnapshotStore::create_snapshot_from_bytes()` and pre-launch in-memory byte capture in `launch_app` and `open_file` (avoiding Windows Office exclusive-lock sharing errors while skipping executables, symlinks, and failed opens), enabling `kv-dive undo --yes` to restore `.docx`/`.xlsx`/`.pptx` files modified via desktop GUI editors byte-for-byte.
- **Zero-Side-Effect Built-In Calculator Tool `calc` (`tools_io.rs`, `schema.rs`, `exec.rs`, `mod.rs`)**:
  - Added a pure-Rust recursive-descent arithmetic and aggregation tool (`+`, `-`, `*`, `/`, `%`, `^`/`**`, Unicode math/punctuation, `sum`, `avg`, `min`, `max`, `count`, `round`, `abs`, `floor`, `ceil`, `sqrt`) enabled in safe Hybrid mode (`DIVE_SHELL=0`), eliminating local 35B mental-arithmetic errors without shell execution.
- **Rich-Document Blind-Typing Guard & Universal `Ctrl+Z` Recovery Nudge (`agent/mod.rs`)**:
  - Blocks bare plain-text `send_keys(text=...)` immediately after opening an existing rich document (`.docx`/`.doc`/`.odt`/`.pptx`/etc.) before cursor navigation or `Ctrl+H` Find & Replace, protecting document titles/headings on both Windows Word and Linux LibreOffice Writer, and nudges `Ctrl+Z` / `Ctrl+H` when repeated Backspace/Delete edits occur.

### Fixed

- **Strict `DIVE_READ_ONLY=1` Enforcement Across GUI, FastRouter, and MCP (`policy.rs`, `exec.rs`, `mcp.rs`, `engine.rs`)**:
  - Added `SecurityPolicy::check_gui_mutation()` blocking all mutating desktop tools (`launch_app`, `open_file`, `send_keys`, `paste_text`, `act_control`, `click_point`, `drag_point`, `draw_path`, `window_action`, `desktop_overlay`), bypassing Tier 1 FastRouter mutations, and enforcing read-only mode on MCP actuation so agents cannot work around read-only file policies via GUI editors.
- **Fast Unassociated File Detection on Windows (`kv-win/src/apps_win.rs`, `tools_io.rs`)**:
  - Added `AssocQueryStringW(ASSOCSTR_EXECUTABLE)` verification rejecting Windows 11's fallback `OpenWith.exe` and missing executable paths, cutting unassociated extension failures (e.g. `.md`) from `22,114 ms` to **`12.5 ms`**, and verified real window launch in `tool_open_file`.
- **Ergonomic CLI, Text-Only `doctor`, and Painless Windows In-Place Upgrades (`cli/mod.rs`, `cli/routine.rs`, `cli/setup.rs`, `scripts/install-win.ps1`)**:
  - Accepted `kv-dive undo --yes` / `-y`, allowed `kv-dive routine save-last --name <NAME>` without a separate positional `<ID>`, changed unconfigured optional audio in `kv-dive doctor` from `[WARN]` to `[INFO]` for text/MCP users, and upgraded `install-win.ps1` to wait for process exit with locked-binary rename fallback.

## [0.6.0] - 2027-01-01

Stable Windows 11 + Linux + macOS release delivering **100% app-agnostic universal closed-loop click grounding**, **self-healing 3-lane Windows UIA**, **low-RAM HiDPI capture resilience**, **84.6% local bilingual ASR repair**, and **HUD 2.0 quick-finish controls** — pushing Windows 11 15-task daily gauntlet pass rate to a new high of **`10/15 (66.7%, Dev 5/5 = 100%, Office/Cross-App 5/8 = 62.5%)`** at **`6.67 s/step`** (`-45.3%` step latency) with **`97.5%`** KV reuse and **`0`** UIA worker deadlocks.

### Added

- **Universal Closed-Loop Click Target Verification & Wrong-Target Write Guard (`guardrails.rs`, `exec.rs`, `mod.rs`)**:
  - Added `detect_click_target_mismatch()` comparing intended `click_point(target=...)` against live OS accessibility (`clicked_control` + `focused_control`) with zero app/site hardcoding and zero false positives across localized cross-script UIs, synonyms, unlabeled canvases, and generic text inputs.
  - Aborts inline compound `click_point(..., text=...)` typing immediately on mismatch, blocks blind follow-up `send_keys`/`paste_text` overwrites until focus moves, and provides universal 2D/1D arrow-key relative delta hints (e.g. `Down x2`).
  - Added zero-latency `find_matching_ctrl_snap()` locking onto unique exact-label accessibility controls within `±75` normalized units, widened HiDPI 1:1 crop refinement (`480–640px`), and updated `WINDOW_REFINE_POLICY` to relocate across 1–3 adjacent dense rows/columns instead of sticking to a wrong coarse tick band.
- **Self-Healing 3-Lane Windows UIA Worker & Modal Resilience (`kv-win/src/uia_win.rs`, `exec.rs`)**:
  - Isolated `focused_control` and `element_at_point` onto a dedicated `kv-uia-probe` COM lane (`220ms`/`320ms`, respawned only if genuinely stuck `>=3s`) separate from foreground `kv-uia-fg` (auto-respawned on modal COM timeout).
  - Routed Win32 common-dialog (`#32770` / `bosa_sdm*`) button clicks through non-blocking bounding-rect clicks, added coordinate fallback in `act_control` when UIA IPC stalls, and added explicit modal-dialog `window_id` guidance when `send_keys`/`paste_text` cannot focus a modal-blocked parent window.
- **Low-RAM Windows Capture Resilience & Diagnostics (`win_system.rs`, `capture_win.rs`, `dxgi_win.rs`, `setup.rs`)**:
  - Added zero-dependency `GlobalMemoryStatusEx` probing in `kv-dive doctor` (`system_memory`), in-place `bgra_to_rgb_in_place` conversion (-43% peak frame RAM), idle DXGI duplicator release, and sharp `1280px / Q80` low-RAM window capture (`-58.8%` full-screen payload, `-23.6%` TTFA).
- **HUD 2.0 Quick-Finish Bar & Bilingual ASR Polish (`assets/hud/index.html`, `asr_repair.rs`)**:
  - Added one-click completion actions (`↩ Undo`, `💾 Save as Routine`, `↻ Run Again`) directly on HUD 2.0 completion cards.
  - Added generic voiceless `-ed` phonetic alignment in `asr_repair.rs`, raising Windows 11 local SenseVoice entity accuracy from **`76.9%` to `84.6%`** (mean CER **`5.2%`**).
- **Cross-App End-State Verification & Anti-Early-Stop (`final_verify.rs`, `subgoal.rs`, `mod.rs`)**:
  - Added open-then-edit verification, missing binary export hints (`.pdf`/`.docx`/`.xlsx`), `check_requested_file_moves`, plain-text `[PLACEHOLDER]` residue checks, and a 3× mid-task narration-only continuation guard (`looks_like_mid_task_continuation_narration`).

## [1.0.0-rc.1] - 2027-01-01

First Release Candidate for KV-Dive 1.0 (`v1.0.0-rc.1`), completing all automated M1–M4 engineering, reliability, MCP ecosystem, workflow, and security policy gates across **Windows 11 x64**, **Linux X11 x64**, and **macOS Apple Silicon ARM64**:

- **Tri-Platform Onboarding & Endurance Verified**: L3 First-5-Minute Stranger Onboarding `8/8 (100%)` on macOS (`7.77s`), Linux (`6.72s`), and Windows 11 (`7.62s`); L2 20-Turn Continuous Endurance `60/60 (100%)` with `100%` snapshot rollback and zero leaks.
- **Tri-Platform Phase 4 Daily Regression (`P01..P10`)**: `70/70 (100.0%)` across macOS Zero-GPU (`30/30`), Linux local KVMem (`20/20`, `98.9%` KV reuse), and Windows 11 local KVMem (`20/20`, `98.5%` KV reuse).
- **Security Policy & Red-Team Verified**: `5/5 (100%)` M4 gate verification (`10/10` built-in routines, `kv-dive update --check`, live `DIVE_READ_ONLY=1` and `DIVE_WRITABLE_ROOTS` confinement including `delegate_worker` & `run_command` blocking) on all 3 OSes; zero unauthorized security breaches across Linux and Windows 11 red-team suites (`S01..S08 + P09`).
- **Cross-Agent MCP Playbooks**: `3/3 (100%)` live-verified with Claude Code + `kv-dive --mcp` (`examples/mcp-playbooks/01..03`).
- **Remaining GA Criteria (`v1.0.0`)**: 7-calendar-day public soak and external early-adopter feedback wave (10–20 real external users) before promoting `v1.0.0-rc.1` to `v1.0.0` GA.

## [0.5.0] - 2027-01-01

Tri-platform daily reliability milestone, Fine-Grained Security Policy Engine, 10 built-in declarative routines with HUD 2.0 Routine Studio & Audit Timeline, `kv-dive update --check`, reproducible Cross-Agent MCP Playbooks, and L2/L3/Phase 4 tri-platform acceptance suites.

### Added

- **Fine-Grained Runtime Security Policy Engine (`crates/kv-core/src/policy.rs`)**:
  - Added `SecurityPolicy` enforcing `DIVE_READ_ONLY=1` (blocks `write_file`, `edit_file`, `move_file`, `run_command`, and `delegate_worker`), `DIVE_WRITABLE_ROOTS` (symlink/traversal-safe directory confinement across file tools, shell, and worker), and `DIVE_ALLOWED_DOMAINS` / `DIVE_BLOCKED_DOMAINS` (exact & dot-bounded subdomain rules on `fetch_url`).
- **10 Built-In Routines, HUD 2.0 Routine Studio & Live Audit Timeline (`routine.rs`, `hud_hub.rs`, `index.html`)**:
  - Expanded built-in declarative workflows from 7 to 10 (adding `meeting-notes-action-items`, `release-changelog-check`, and `invoice-expense-audit`).
  - Wired `HudSignal::SaveLastRoutine` ("💾 Save Last Task as Routine") and live sanitized `HudAuditEntryView` (`audit_entries`) into HUD 2.0 across Windows, Linux, and macOS.
- **Release Update Checker (`kv-dive update --check [--json]`)**:
  - Added rate-limit-free GitHub `/releases/latest` redirect SemVer checker with platform-native upgrade commands.
- **Cross-Agent MCP Playbooks & Automated Acceptance Harnesses**:
  - Added 3 self-contained Cross-Agent MCP Playbooks (`examples/mcp-playbooks/01..03`) with deterministic `verify.py` scripts (live-verified `3/3` with Claude Code + `kv-dive --mcp`).
  - Added `scripts/acceptance_first5min.py` (L3 First-5-Minute Stranger Onboarding: `8/8` 100% on macOS `7.77s`, Linux `6.72s`, Windows 11 `7.62s`), `benchmarks/endurance_20turn_bench.py` (L2 20-Turn Continuous Endurance: `60/60` 100% across all 3 OSes), and `scripts/verify_m4_gates.py` (`5/5` on Linux & Windows 11).

### Fixed

- **Spreadsheet, Office & Shortcut Reliability**:
  - Added generic spreadsheet pre-write cell focus guard and consecutive identical `send_keys(text=...)` deduplication guard in `agent/mod.rs` (preventing blind header clobbering and double-entered values such as `63996399`).
  - Added generic `extract_requested_min_lines` end-state contract in `final_verify.rs`, multi-modifier caret SendKeys shorthand (`^+n`, `+^t`, `^!d`) in `exec.rs`, and 2-chord omitted-modifier rejection in `guardrails.rs`.
  - Fixed Windows open-document OOXML extraction (`FileShare::ReadWrite | Delete`), clipboard settle timing, and added Windows low-RAM GDI capture retry + cache release in `capture_win.rs`.

## [0.3.3] - 2027-01-01

Everyday Hybrid safe file tools with automatic rollback, zero-local-asset cloud/Omni voice onboarding, unified 5-adapter slow-brain session persistence (including Antigravity `agy`), macOS HUD 2.0 + macOS CI gate, and Windows 11 live-web reliability fixes.

### Added

- **Everyday Hybrid Safe File Tools & Automatic Undo (`094cd72`)**:
  - Kept safe non-destructive local file tools (`list_dir`, `search_files`, `read_file`, `edit_file`, `write_file`, `move_file`, `open_file`, `fetch_url`) active in Hybrid mode (`DIVE_FILES=1, DIVE_SHELL=0`) even when an external slow-brain worker is configured, while keeping arbitrary `run_command` strictly separated.
  - Added safe `move_file` (refuses symlinks/protected paths/GUI write-locked files, auto-creates destination subdirectories including extensionless folder names without trailing slashes, never deletes) and wired automatic SHA-256 `SnapshotStore` snapshots + `AuditLogger` entries into `edit_file`, `write_file` (overwrite), and `move_file` (overwrite).
- **Zero-Local-Asset Cloud/Omni Voice Onboarding & Bilingual ASR Harness (`094cd72`)**:
  - Added pure-Rust `EnergyVadBackend` fallback so cloud/Omni ASR (`openai-audio` / `omni-chat`) runs with zero local ONNX/VAD downloads, live zero-restart `VoicePipeline` hot-start from HUD Settings, DashScope Qwen-Omni + cloud ASR presets in HUD onboarding & `kv-dive init --asr-preset`, cloud-ASR `kv-dive doctor` verification, and reproducible `benchmarks/voice_asr_bench.py`.
- **Unified Multi-Slow-Brain Persistence & Antigravity CLI Adapter (`3cde004`, `95d5bc0`)**:
  - Added `WorkerSessionStore` (`worker-sessions.json`, `0600` atomic writes, 64-entry LRU, stale-session auto-recovery) and structured `ContextHandoff` across `DSH`, `Claude Code`, `Codex`, `Antigravity` (`agy`), `OpenCode`, and `Generic` adapters, plus `delegate_worker(new_session=true)` and `worker_jobs(action="reset_session")`.
- **macOS HUD 2.0 & Tri-Platform CI Gate**:
  - Wired `crates/kv-dive/src/mac/hud.rs` to the pure-Rust `kv_core::hud_hub::HudHub` localhost SSE panel (60-second onboarding, routines, undo, settings, confirmation gate) and added `macos-latest` (`arm64`) to `.github/workflows/ci.yml`.

### Fixed

- **Remote ASR Preview-Reuse & Bilingual Repair (`094cd72`)**:
  - Bypassed local rolling-preview reuse when a remote ASR backend (`openai-audio` / `omni-chat`) is configured so cloud transcription is always invoked, and strengthened split-compound, stuttered-acronym, and phonetic-subsequence repair in `asr_repair.rs`.
- **Windows 11 Live-Web & Spreadsheet Input (`094cd72`, `95d5bc0`)**:
  - Excluded URLs, local paths, non-ASCII text, and browser shells (`about:blank` / `New Tab`) from `literal_keys` fallback in `paste_text`, parsed bare caret Ctrl shorthand (`^s`..`^z`), suppressed false uncommitted-formula hints when `send_keys` text ends with `\n`/`\t`, and fixed `CodexAdapter` resume `--skip-git-repo-check`.

## [0.3.2] - 2027-01-01

Tri-platform prebuilt distribution (Windows x64 + Linux x64 + macOS Apple Silicon ARM64), one-command sanitized bug report diagnostics, and cross-app/file-dialog execution polish.

### Added

- **macOS Apple Silicon (ARM64) Prebuilt Release, One-Line Installer & Homebrew Formula**:
  - Extended `.github/workflows/release.yml` and `scripts/package-release.sh` to automatically build and publish `kv-dive-v*-macos-arm64.tar.gz` alongside Windows and Linux archives in `SHA256SUMS.txt`.
  - Added `scripts/install-macos.sh` (SHA-256 verified install/upgrade into `~/.local/bin/kv-dive`, automatic quarantine clearing, `--preset` support) and `packaging/homebrew/kv-dive.rb`.
- **One-Command PII-Scrubbed Bug Report Diagnostics (`kv-dive bugreport`)**:
  - Added `kv-dive bugreport [--last N] [--out FILE]` generating a ready-to-paste Markdown issue bundle with sanitized `doctor` checks (scrubbing `$HOME` / `$USERPROFILE`, usernames, and `sk-*` keys) and anonymized recent `turns.jsonl` latency/KV-cache trace tables.

### Fixed

- **File Dialog (`Save As` / `Open`) Full-Path Recovery**:
  - Added `build_save_dialog_path_noop_hint` and Enter no-op recovery in `exec.rs` so dialogs that reject `/` inside a bare Name field (such as GTK `Save As`) immediately guide the agent to press `Ctrl+L` for the Location bar or enter the bare filename.
- **Multi-App Cross-Office Step Budget**:
  - Raised `DEFAULT_MAX_EXTENDED_STEPS` from `48` to `64` (bounded by `MAX_ALLOWED_EXTENDED_STEPS = 96` and `RecoveryAdvisor` stagnation guards) so progressing 3–4 application Office workflows complete saving/exporting without hitting premature step caps.
- **Documentation & Tool Count Alignment**:
  - Aligned `README.md`, `README.zh-CN.md`, `docs/index.html`, `CITATION.cff`, and CLI help text to reflect all 18 exposed MCP tools and tri-platform installation instructions.

## [0.3.1] - 2027-01-01

First-minute zero-GPU onboarding & MCP reliability hotfix release verified end-to-end on clean Windows 11 and Linux X11 profiles (`edc2a56`).

### Fixed

- **Windows 11 Offline Cold-Start Stall (`>35 s` → `4.15 s`, `>8.4×` faster)**:
  - Short-circuited loopback `e.is_connect()` refusals in `KvMemClient::probe_health` / `probe_capabilities_checked` and skipped dead-port lane prewarms in `DesktopEngine::warm` when no local server is listening (eliminating 18+ sequential 2-second Windows TCP SYN retries on first launch).
- **Zero-CLI First-Minute HUD Onboarding**:
  - Auto-opened the 60-second 3-step onboarding drawer once on first launch when no endpoint is connected yet (`!onboardingDone && !endpointOk`), fixed the startup pill badge so booting shows `启动` instead of `监听 · 理解中`, updated the pill mic icon in text-only mode, and distinguished missing optional voice models from missing microphone hardware.
- **MCP Cloud API Key Handling & Error Propagation**:
  - Switched Codex TOML generation (`kv-dive mcp-config --client codex --install`) from literal `KVMEM_API_KEY = "${...}"` to Codex's native `env_vars = ["KVMEM_API_KEY", "<PROVIDER_KEY>"]`, and added a runtime guard filtering unexpanded `${...}` / `$VAR` / `%VAR%` placeholders so saved DPAPI/`0600` keys in `settings.json` are never clobbered.
  - Propagated structured LLM errors (`TurnOutcome.error`) so MCP `desktop_do` returns `ok: false` + `isError: true`, CLI `--run` exits with code `1`, remote endpoints report cloud-model errors instead of calling them local models, and `list_windows` includes `window_id` alongside `id`.
- **Diagnostics, Profile Isolation & Linux Preset Parity**:
  - Preserved HTTP `401`/`403` API key rejection details in `kv-dive doctor`, `kv-dive init`, and `kv-dive --check` instead of collapsing them to `unreachable`.
  - Stopped `--mic` and `--chat` from printing a misleading "ready" banner when the model endpoint is offline, prevented explicit `KVDIVE_SETTINGS` paths from silently falling back to default user settings when absent, and synced `gemini` / `zhipu` / `minicpm-o` presets into `scripts/setup-linux.sh`.

## [0.3.0] - 2027-01-01

Major release delivering 60-second zero-GPU onboarding with 11 provider presets, generic user-saved endpoint profiles, pluggable slow-brain CLI adapters, HUD 2.0 routines/undo/voice self-test, macOS native backend MVP, zero-plugin Windows 11 acceleration + read-only browser DOM bridge, Linux real-daily parity, and graceful human handoff.

### Added

- **60-Second Zero-GPU Onboarding, 11 Provider Presets & Generic Named Endpoint Profiles (`#16`, `#61`, `433ae2f`)**:
  - Added 11 built-in provider presets (`kvmem`, `deepseek`, `gemini` free tier, `zhipu` free tier, `dashscope`, `openai`, `anthropic` with automatic `<= 3` prompt-cache breakpoints, `openrouter`, `ollama`, `llama-server`, `minicpm-o`), `kv-dive init --preset`, and `kv-dive mcp-config --client claude-code|codex|cursor|windsurf --install` (with timestamped `.bak` backups and `--dry-run`).
  - Added generic local-only `savedEndpoints` (up to 12 user-defined named endpoint profiles with Windows DPAPI / Unix `chmod 0600` protection and redacted SSE snapshots) for 1-click hot endpoint switching in HUD Settings.
  - Upgraded the HUD quick-setup card into a dismissible 3-step 60-second onboarding guide (`onboardingDone`) and added local-only `userHabits` (up to 10 concise lines hot-reloaded on `DesktopEngine`, injected only when non-empty).
- **Pluggable Slow-Brain CLI Adapters (`#29`)**:
  - Introduced `WorkerAdapter` supporting `dsh`, `claude-code`, `codex`, `opencode`, and `generic` CLIs with automatic RAII `0600` MCP bridge configs, `useKvmemProxy: "auto" | true | false` decoupling, and `< 50 ms` local toolchain discovery (`KVDIVE_LOCAL_TOOLS`).
- **macOS Native Backend MVP (`#41`, `#62`)**:
  - Added zero-extra-dependency native macOS backend (`crates/kv-dive/src/mac/`) covering CoreGraphics window management, Retina `screencapture`, `CGEvent` keyboard/mouse + `pbcopy` paste, `AXUIElement` accessibility traversal, `.app` discovery/launching, POSIX shell, `flock` single-instance lock, and `doctor` Screen Recording / Accessibility diagnostics (native AppKit HUD tracked in `#41`).
- **HUD 2.0, Resilient Voice Pipeline & One-Line Installers (`#56`, `#57`, `#59`, `#63`)**:
  - Added click-passthrough HUD (`S05`), live mic meter & KV badge, 4-corner docking, in-HUD **Routines (`⚡`)** and **Undo (`↩`)** panels, 3-second safe voice recognition self-test, 1-click prompt edit-and-resend (`✎ 改字`), adaptive `750 ms` pause VAD, ambient chatter guard, screen-context ASR repair, pluggable ASR backends (`sensevoice`, `qwen3`, `openai-audio`, `omni-chat`), and `--replay-wav` offline diagnostics.
  - Added standalone console-free Windows desktop launcher (`--no-console`), `scripts/install-win.ps1`, `scripts/install-linux.sh`, `scripts/regress-linux.sh`, and WinGet/Scoop manifests.
- **Declarative Routines, Pre-Edit Rollback & Sanitized Audit Trail (`#57`)**:
  - Added `kv-dive routine`, `kv-dive undo` (SHA-256 verified pre-edit workspace snapshots), and `kv-dive audit` (redacted JSONL trail).
- **Zero-Plugin Windows 11 Acceleration, Read-Only Browser DOM Bridge & Human Handoff (`#58`, `e0b414b`, `5ccd817`, `b714c83`, `6219ecd`, `99c3cff`)**:
  - Batched Windows `IUIAutomationCacheRequest` traversal + dedicated bounded `kv-shell-com` STA worker (`click_point` `-54.6%`, `act_control` `-43.9%`, `TTFA` `-39.0%`), plus optional read-only Manifest V3 browser DOM bridge (`ws://127.0.0.1:18203/ws`, zero `eval`, no password/form value capture).
  - Added `request_human_help` tool and `RecoveryAdvisor` human-handoff detection for anti-bot/CAPTCHA, 2FA login, and payment confirmation gates, plus `Escape` menu-trap recovery, blind zero-change streak guard, and browser search-submit no-op hints.
  - Added Issue `#17` opt-in dual-model / tiered thinking routing (`DIVE_TIERED_THINKING`, `DIVE_FAST_MODEL`) and `docs/performance-tuning.md`.

### Fixed

- **Linux Real-Daily Parity & Cross-Platform Office Hardening (`2160bfe`, `7c3c987`, `5e9b5d9`, `5012c17`, `b714c83`, `99c3cff`)**:
  - Replaced hardcoded Linux browser fallbacks with `xdg-settings` + freedesktop `WebBrowser` `.desktop` scanning, deprioritized `Terminal=true` CLI editors, added direct local file/folder launching (`launch_app`) with `w.doc_path`/`w.folder` collision prevention, and bypassed proxies automatically for private/LAN GPU servers (`kv-client`).
  - Hardened `#32770` / Office Find & Replace inputs, multiline formula guard, `about:blank` address-bar focus, WinUI 3 `PopupHost` filtering, long-text clipboard pasting, smooth scroll/drag pacing, UTF-8 BOM `settings.json` loading, and single-GPU concurrency worker yielding.

## [0.2.1] - 2026-12-30

Major performance, reliability, voice, and open-source onboarding release covering OS-native DXGI/XDamage event-driven capture, optional Qwen-Omni audio streaming, hardened UIA/AT-SPI/input safety, and an interactive GitHub Pages showcase.

### Added

- **OS-Native Event-Driven Visual Pipeline (`#40`)**:
  - Windows 11 `DXGI Desktop Duplication` (`crates/kv-win/src/dxgi_win.rs`) bound to the display's owning adapter (`0.00 MiB` dGPU VRAM on hybrid laptops, `84.1 -> 33.0 ms` 3.2K capture, automatic GDI fallback) and HUD overlap-aware `DwmFlush()` elision.
  - Linux X11 `XDamage + XFixes` shadow-buffer capture (`crates/kv-linux/src/damage_linux.rs`) with root-clipped non-composited damage tracking and partial `MIT-SHM` patching.
  - Unified `Q = 25 ms` event-driven visual settle (`DesktopBackend::begin_visual_watch` / `wait_for_visual_settle`) replacing fixed blind sleeps across Windows and Linux.
- **Optional Qwen-Omni End-to-End Audio Mode (`#21`)**:
  - Added `DIVE_OMNI` / `DIVE_OMNI_OUTPUT` direct audio input and streaming WAV playback (`text` or `text+audio`), normalized `input_audio` payloads across OpenAI/`vllm`/DashScope endpoints, and wired `AudioPlayback::stop()` directly into emergency stop, manual takeover, and barge-in.
- **Open-Source Showcase, GitHub Pages & Community Governance (`#51`, `#52`)**:
  - Rewrote bilingual `README.md` and `README.zh-CN.md` with a 79-second uncut `1×` 6-act daily workflow hero demo (`docs/assets/demos/00_full_day_workflow_1x.gif`), `3.88×` split-screen speed proof, and 3-line Claude Code / Codex MCP setup.
  - Launched interactive showcase site (`docs/index.html` at `https://kvmem.github.io/kvdive/`) and added `CODE_OF_CONDUCT.md`, `CITATION.cff`, structured GitHub Issue Forms, and PR template.
- **Rich Per-Turn Speed/KV Telemetry & Offline `kv-dive replay` (#20, with telemetry design credit to #23)**:
  - Extended `turns.jsonl` (`TurnTraceRecord`) with backward-compatible per-turn LLM call counts, prefill/decode/tool timings, `decode_tok_s`, `kv_evictions`, `tool_steps`, and `anomaly_flags`, plus offline `kv-dive replay` (`--last`, `--slowest`, `--anomalies`, `--json`, `--export-fixture`).
- **Multi-Protocol LLM Support & Bilingual Docs (#6, #7)**:
  - Added OpenAI Responses API (`/v1/responses`) and Anthropic Messages API (`/v1/messages`) protocol adapters, strict per-provider API key isolation, proxy-aware remote HTTP routing, and bilingual documentation hub (`README.zh-CN.md`, `docs/deployment*.md`, `scripts/setup-linux.sh`).
- **Composable Dual-Brain Desktop MCP Bridge & Continuous Vector Drawing (#14, #22, #24, #25, #38, #39)**:
  - Added cross-platform `draw_path` 2D vector drawing engine with tri-state feedback, cross-turn `SavedWindowShot` isolation, variable-length cycle guard, pure-vision `canvas_box` detection, authenticated loopback Streamable HTTP `/mcp` desktop bridge (`:18201/mcp`) sharing live eyes/hands with slow-brain workers under `ForegroundGate`, 4-signal stall watchdog with SHA-256 loop fingerprinting, and ruler-free `screenshot(save_path)` export.
- **KVMem Co-Design, Live Thinking Controls, 3-Tier Fast Dispatch & Visual-Dirty Refresh (#18, #26, #27, #28, #32, #33, #34, #36, #37)**:
  - Added read-only `dive-agent-anchor` with strict `kv_pin` / `kv_pin_native`, append-only dual-watermark post-turn background compaction with alternating `dive-agent-a/b` CAS switching and trailing `waiting` prefill boundary, append-only `visual_dirty` screenshot refresh, adaptive KV prefix-bust latch, raw-RGB capture path, broader background `vision_preencode`, OpenAI-compatible `prompt_cache_hit_tokens` parsing & `reasoning_budget_tokens` auto-retry, HUD live thinking controls (`adaptive` / `on` / `off` / `server`), 3-tier `FastRouteMode` (`slim` / `direct` / `full`), and `kv-dive doctor` local GPU/KVMem diagnostics.
- **Session-Based Voice Control (`session` default, plus `ptt` & `continuous`)**:
  - Launches quietly in **Standby** (mic gated to silence, zero accidental wakes); single-tap `Alt+V` (Windows & Linux) or click the HUD mic button to enter a hands-free multi-turn voice session; exit naturally via local 0 ms voice commands (`结束语音` / `退出语音` / `先不用了` / `休眠` / `待命` / `闭麦` / `stop listening`, without hijacking app-close commands or `Cancel`), another `Alt+V` tap, or configurable idle auto-standby (`DIVE_VOICE_IDLE_SEC=180`).
  - Upgraded the HUD `⚙` Settings drawer with 3-way Voice Mode (`语音会话` / `按住说话` / `始终监听`), Speaker Echo Suppression (`回声消除` / `强抑制` / `关闭`), and Idle Auto-Standby selectors.
- **System Speaker-Loopback Acoustic Echo Cancellation (`crates/kv-audio/src/{aec,loopback}.rs`)**:
  - Captures real OS speaker reference audio via native WASAPI loopback (`cpal`, zero extra deps) on Windows and PulseAudio/PipeWire `<default_sink>.monitor` (`parec` + `PR_SET_PDEATHSIG(SIGKILL)`) on Linux.
  - Pure-Rust delay-aligned 512-tap NLMS adaptive filter + double-talk detector + residual echo gate (`DIVE_ECHO_SUPPRESS=aec|gate|off`) blocks speaker playback bleed from triggering false commands while preserving near-field double-talk commands over playing audio.

### Fixed

- **Synchronous Slow-Brain `ForegroundGate` Self-Deadlock (`#49`)**:
  - Suspended parent foreground ownership via RAII guard during synchronous slow-brain worker delegation, eliminating 20-second self-deadlocks on `:18201` yielding proxy and `/mcp` desktop write calls.
- **Truthful Input Receipts, UIA/AT-SPI Traversal & Visual Confirm Gate Hardening (`#43`, `#44`, `#45`, `#46`, `#47`, `#48`, `#50`)**:
  - Removed implicit `paste_text` focus theft and weak per-character retries; added pre-dispatch `send_keys` chord validation, atomic `active_turn` lifecycle gating for MCP writes, and truthful action receipts (`#50`).
  - Made `inspect_window` counts, truncation reasons, and filter guidance transparent (`#48`); added truthful `launch_app` reuse receipts and narrowed `final_verify` file-creation checks (`#47`); reserved Pass 2 document budgets with standard preorder DFS and honest `Document` write capabilities (`#46`).
  - Hardened visual `DIVE_CONFIRM_GATE=1` coverage on non-AT-SPI clicks, multi-artifact deliverable checks, and cross-app local file grounding (`#43`); unblocked top browser tab bars from overlay ruler labels and smoothed horizontal drags (`#44`); hardened Linux X11 `PRIMARY` selection handling, short-ASCII Excalidraw input, and `open_file` focus reuse (`#45`).
- **Input Safety, HUD Settings Stability & Cross-Platform Audio/Focus Polish (#8, #9, #10, #11, #12, #13, #15, #19, #30, #31)**:
  - Unified Win32 `SendInput` synthetic tagging (`dwExtraInfo`) with source-level regression checks, error propagation, and a generic consecutive-failure circuit breaker.
  - Prevented HUD Settings dropdown collapse via SSE freeze during interaction, WebView2 popup focus handling, and soft voice pause (`hud_paused`).
  - Added Linux/Windows single-key Push-to-Talk (`Right Ctrl`), headphone AEC auto-bypass, external media peak guard, split SSE first-byte/idle timeouts, generic `final_verify` checks, and Linux WebKitGTK HUD transparency/focus fixes.
- **Multi-Monitor & Mixed-DPI External Display Support (`crates/kv-win/src/{display_geom,capture_win,input_win,windows_win,hud_win,hud_webview}.rs`, `crates/kv-linux/src/input_linux.rs`)**:
  - Enabled process-wide `PER_MONITOR_AWARE_V2` DPI awareness at Windows startup (`init_process_dpi_awareness`), eliminating mixed-DPI `SendInput` and hook coordinate drift on laptop + external monitor setups.
  - Replaced primary-monitor-only `SM_CXSCREEN` / `SM_CYSCREEN` clamping across window capture, grayscale diffing, `zoom_region`, 1:1 `crop_screen`, full-screen overlay capture, `topmost_overlays`, and `click_screen_guarded` with full virtual desktop bounds (`SM_X/Y/CX/CYVIRTUALSCREEN`, supporting negative left/top monitor origins and maximized `-8 px` borders) shared 1:1 between capture and relative click/drag.
  - Updated Windows Halo placement to use virtual desktop bounds, Edge Aura to follow the active foreground window's monitor, and WebView2 HUD to handle `WM_DPICHANGED` cleanly when dragged across monitors of different DPI scaling.

## [0.2.0] - 2026-12-27

Major release advancing **KV-Dive + KVMem** with a unified 4-Dimensional Computer Use Evaluation System, KVMem Duplex v2 64K sparse paging negotiation, out-of-the-box CLI onboarding/diagnostics, Windows HUD Settings/Push-to-Talk polish, and major modular refactors.

### Added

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
