# KV-Dive

**KV-Dive** is a native Rust, local-first voice desktop agent for **Windows and Linux**, built to run cleanly on consumer laptops and workstations alongside [KVMem](https://github.com/kvmem/kvmem).

It compiles into a single native binary (`kv-dive.exe` on Windows, `kv-dive` on Linux) with direct Win32/COM/UI Automation on Windows, pure-Rust X11/XTest + native X11 overlay HUD/hotkeys/takeover + AT-SPI2 on Linux (zero C `-dev` headers required), local Silero VAD + in-process `SenseVoice-Small` INT8 ONNX (CPU, 0 VRAM) or `Qwen3-ASR` transcription, and **full-duplex KVMem co-design** (speculative `SpeechStart` zero-decode screen prefill, priority preemption, and millisecond server-side barge-in interrupt) — with zero PowerShell or Node.js runtime dependencies on the hot path and zero hardcoded app or website names.

---

## Architecture

```mermaid
flowchart LR
  CLI["kv-dive<br/>--mic / --chat / --run / --eval-server / --check"]
  CLI --> Audio["kv-audio<br/>cpal (Win/Mac) · parec/arecord (Linux)<br/>Silero VAD (sherpa-onnx C-API)<br/>SenseVoice-Small INT8 ONNX (CPU) or Qwen3-ASR"]
  CLI --> Core["kv-core<br/>runtime / planner / grounding<br/>fast · compact (2D) · overlay · agent"]
  Core --> Client["kv-client<br/>OpenAI-compatible &amp; KVMem Duplex v1<br/>prefill_only · kv_priority · /v1/kv/interrupt"]
  Core --> Win["kv-win (Windows)<br/>MTA IUIAutomation · IShellWindows<br/>BitBlt · SendInput · DPI HUD"]
  Core --> Linux["kv-linux (Linux)<br/>Pure-Rust x11rb/XTest · X11 HUD &amp; Hotkeys<br/>X11 Clipboard · AT-SPI2 · XDG .desktop"]
  Client <--> KV["Local KVMem Server (127.0.0.1:18200)<br/>Stock or Co-Designed PolyStrata"]
```

### Repository Layout

```text
kvdive/
├── crates/
│   ├── kv-client/      # OpenAI-compatible HTTP/SSE client & KVMem multi-lane cache protocol
│   ├── kv-core/        # OS-agnostic desktop agent (runtime/, planner/, grounding/, types)
│   ├── kv-win/         # Native Windows backend (Win32, COM, UIA, GDI, SendInput, DPI HUD)
│   ├── kv-linux/       # Native Linux backend (pure-Rust x11rb/XTest, X11 capture/clipboard, AT-SPI2)
│   ├── kv-audio/       # Cross-platform mic capture, Silero VAD, local ASR lifecycle
│   └── kv-dive/        # Unified CLI & interactive voice daemon binary
├── integrations/kvmem/ # Cross-repo KVMem co-design adapter, patcher & protocol unit tests
├── benchmarks/         # Reproducible desktop eval suites (v1, v2, public-win-v1, linux-duplex-v1, office-long-v1, daily-workflow-v1)
├── docs/               # Architecture overview & KVMem duplex protocol specification
└── scripts/            # Windows (e2e-win.ps1) and Linux (e2e-linux.sh) verification scripts
```

See [docs/architecture.md](docs/architecture.md) for the crate dependency graph and three-tier execution pipeline.

---

## Requirements

- **OS**:
  - **Windows 10 / 11 (x64)** — unlocked interactive desktop session (`kv-win`).
  - **Linux (x64, X11)** — Xorg or Xephyr desktop session with optional `python3-gi` + AT-SPI2 for UI tree inspection (`kv-linux`; compiles with zero C `-dev` headers).
- **Rust toolchain**: Rust 1.85+ (`cargo build --release`).
- **Local LLM server**: An OpenAI-compatible multimodal endpoint at `http://127.0.0.1:18200` (tested with KVMem running `Qwen4-35B-A3B` with `--retained-sessions 8` and vision enabled; override via `KVMEM_URL` and `KVMEM_MODEL`).
- **Local voice assets** (not bundled in Git; place under `./audio/` or set `DIVE_AUDIO_DIR`):
  - `audio/silero_vad.onnx`
  - `sherpa-onnx` C-API shared library + matching ONNX Runtime (`libsherpa-onnx-c-api.so` + `libonnxruntime.so` on Linux, `sherpa-onnx-c-api.dll` + `onnxruntime.dll` on Windows)
  - **ASR Option A (Recommended on Linux, 0 VRAM, ~40–130 ms CPU)**: `audio/sense-voice/model.int8.onnx` + `audio/sense-voice/tokens.txt` (auto-selected when present; requires `sherpa-onnx >= 2.0`)
  - **ASR Option B (GGUF via `llama-server`)**: `audio/gg/llama-server[.exe]` + `Qwen3-ASR-0.6B-Q8_0.gguf` + `mmproj-Qwen3-ASR-0.6B-Q8_0.gguf`
  - For remote Linux desktops without native microphone redirection, `scripts/linux-remote-mic.sh <ssh-host>` forwards raw 16 kHz PCM from a local microphone into a PulseAudio `module-pipe-source` virtual mic while keeping all VAD, ASR, and LLM inference on the Linux host.

See [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) for upstream project links and licenses.

---

## Quick Start

### 1. Build

```powershell
cargo build --release
```

### 2. Configure Permissions

Copy [KV-Dive.settings.example.json](KV-Dive.settings.example.json) to `%LOCALAPPDATA%\KV-Dive.settings.json` (Windows) or `~/.config/kv-dive/settings.json` (Linux, or set `KVDIVE_SETTINGS`) and review permissions before enabling desktop control:

```json
{
  "allowDesktopApps": true,
  "allowSystemInput": true,
  "inputDevice": "",
  "defaultApps": {
    "browser": {
      "name": "Google Chrome",
      "id": "chrome"
    }
  }
}
```

### 3. Verify Environment & Audio Inputs

```powershell
.\target\release\kv-dive.exe --check
.\target\release\kv-dive.exe --list-inputs
```

### 4. Start Full-Duplex Voice or Terminal Control

Voice mode (Windows & Linux):

```bash
./target/release/kv-dive --mic
```

Interactive full-duplex terminal mode (works even without a microphone; type commands, type `停`/`stop` mid-flight to barge in, type a new command mid-flight to steer, or type `:prewarm` to trigger speculative screen prefill):

```bash
./target/release/kv-dive --chat
```

Runtime controls (Windows & Linux X11):
- **`Alt+Shift+S`** — Emergency stop (cancels local actions + sends `POST /v1/kv/interrupt` in < 1 ms).
- **`Alt+Shift+M`** (or type `m` + Enter) — Toggle microphone mute.
- **Manual mouse click / scroll wheel** — Automatically pauses an active assistant turn (synthetic clicks are ignored).
- **Windows system tray & glass HUD** — Left-click tray icon to show/hide the HUD capsule; right-click for Mute, Stop, Cancel Background Worker, Open Workspace, and Quit. Active background slow-brain jobs appear directly inside the HUD capsule with a live elapsed timer, foreground-yield badge, clickable Cancel pill, and tray completion notifications, and audio capture reconnects automatically after OS sleep/wake.
- **Type a line + Enter** — Run or steer a text command directly; press Enter on an empty line to exit cleanly.

---

## Environment Variables

| Variable | Default | Purpose |
|---|---|---|
| `KVMEM_URL` | `http://127.0.0.1:18200` | Local OpenAI-compatible LLM endpoint (`DIVE_KVMEM_URL` also accepted) |
| `KVMEM_MODEL` | `qwen4-35b-a3b` | Model ID sent in chat completion requests (`DIVE_MODEL` also accepted) |
| `DIVE_AUDIO_DIR` | `./audio` | Directory holding Silero VAD, Sherpa shared libs, and SenseVoice / `gg/` ASR assets |
| `DIVE_ASR_BACKEND` | auto | Force ASR backend: `sensevoice` (in-process CPU ONNX) or `qwen3` (`llama-server`) |
| `DIVE_ASR_LANG` | `auto` | Language hint passed to SenseVoice-Small (`auto`, `zh`, `en`, `ja`, `ko`, `yue`) |
| `DIVE_ASR_THREADS` | `4` | CPU thread count for in-process SenseVoice-Small ONNX |
| `DIVE_ASR_DEV` | `Vulkan0` | `llama-server -dev` target for Qwen3-ASR (e.g., `Vulkan0` iGPU or `none` for CPU) |
| `DIVE_ASR_RECYCLE_REQS` | `80` | Recycle `llama-server` ASR process after N requests |
| `DIVE_VAD_THRESHOLD` | `0.45` | Silero VAD speech probability threshold (`0.25`–`0.85`) |
| `DIVE_VAD_SILENCE_MS` | `650` | End-of-utterance silence threshold (ms) for Silero VAD (`350`–`2000`) |
| `DIVE_VAD_PREROLL_MS` | `650` | Pre-speech audio buffer (ms) kept before VAD trigger to preserve leading syllables |
| `DIVE_STREAM_ASR` | `1` | Enable rolling preview ASR during speech for fast barge-in stop words (`0` disables) |
| `DIVE_STREAM_ASR_MS` | `960` | Rolling preview ASR emission interval (ms) while speaking |
| `DIVE_HUD` | `1` | Show native floating HUD capsule (`0` runs headless; same as `--headless`) |
| `DIVE_TAKEOVER` | `1` | Pause active turns on manual mouse click or scroll wheel (`0` disables) |
| `DIVE_COMPACT` | `1` | Enable the fast UIA/AT-SPI2 compact control loop (`0` routes straight into the unified tool-calling `agent` loop with Turn-1 `[Visible controls]` + post-action `ui_diff`) |
| `DIVE_SHELL` | `1` | Enable guarded local workspace/office tools (`list_dir`, `search_files`, `read_file` with zero-Python Windows `.NET` OOXML fallback, `edit_file`, `write_file`, `open_file`, `fetch_url`, `preview_doc` with Windows WinRT PDF fallback, and `run_command`) |
| `DIVE_PYTHON` | auto | Optional explicit Python interpreter path for office extraction (automatically skips broken Windows Store `WindowsApps` stubs) |
| `DIVE_WINDOW_REFINE` | `1` | Enable adaptive 520px 1:1 crop refinement for small/dense visual targets (`0` forces single-pass click) |
| `DIVE_CDP_PORTS` | `9222,9223,9229` | Localhost Chromium DevTools (CDP) ports probed by read-only `inspect_dom` (`DIVE_CDP_PORT` also accepted); non-CDP browsers fall back cleanly to UIA/AT-SPI2 and native-resolution `screenshot(region=...)` |
| `DIVE_VISUAL_MAX_EDGE` | `1024` | Maximum image edge (px) for window screenshots sent to the multimodal model |
| `DIVE_OVERLAY_MAX_EDGE` | `1024` | Maximum image edge (px) for full-screen desktop overlay screenshots |
| `KVDIVE_WORKER_CMD` | _(unset)_ | Optional external slow-brain CLI agent for deep research / office / coding tasks (also configurable via `"worker"` in `settings.json`) |
| `KVDIVE_WORKER_ARGS` | `[]` | JSON array of extra CLI arguments for `KVDIVE_WORKER_CMD` |
| `KVDIVE_WORKER_WORKDIR` | `~/KV-Dive-Workspace` | Isolated workspace directory for delegated worker artifacts |
| `KVDIVE_WORKER_TIMEOUT_SEC` | `240` | Hard timeout (seconds) for a delegated worker turn |
| `KVDIVE_WORKER_PROXY_PORT` | auto | Optional loopback port for the built-in slow-brain priority proxy (also configurable via `"proxyPort"` in `settings.json`); holds worker LLM requests while foreground voice/GUI is active, tags `kv_tenant="external"` + `X-KV-Cache-Key`, and injects `KVDIVE_KVMEM_PROXY_URL` / `{kvmem_proxy_url}` |
| `DIVE_ASYNC_WORKER` | `1` (interactive) | Run delegated slow-brain worker jobs asynchronously in the background so fast voice/GUI control stays non-blocking (`0` forces synchronous wait) |
| `DIVE_SHOW_WORKER_TERMINAL` | per `settings.json` (`false` default) | Override `"showTerminal"` for delegated slow-brain jobs (`0` hides console window and relies on the glass HUD slow-brain dock strip + system tray notifications) |
| `RUST_LOG` | `warn` | Tracing filter (e.g., `kv_core=info` for step-by-step decision logs) |

> **Tip — External slow-brain worker context budgets**: When pointing an external CLI worker (`KVDIVE_WORKER_CMD`) at the same local KVMem endpoint, align the worker's configured `contextWindow`, `maxTokens`, and auto-compaction `headroomTokens` with the server's actual context window so `contextWindow - maxTokens - headroomTokens > 0` (for example, `contextWindow: 65536`, `maxTokens: 8192`, `headroomTokens: 8192`). Otherwise, long multi-step tool runs can disable automatic compaction or clamp output budgets before summarization triggers.

---

## Testing & Evaluation

### Unit & Mock Engine Integration Tests (Cross-Platform)

```bash
cargo test --workspace
```

Includes:
- 24 async mock-KVMem end-to-end engine tests (fast guardrails, folder safety, guarded local shell + file-lock receipts, unified `agent` `[Visible controls]` + `ui_diff`, CheckBox state projection, compact-to-agent ledger & live-screenshot handoff, adaptive 1/2-pass visual grounding, `soft_hold` + backchannel resume, `SpeechStart` prefill for both `compact` and `agent` lanes, KVMem eviction auto-reseed, and server-side barge-in cancellation).
- Native Win32/COM/HUD/Sherpa integration tests (on Windows) plus zero-Python `.NET` OOXML & WinRT PDF unit tests.
- Automated static guards ensuring zero hardcoded app/website names in runtime sources and zero personal paths/secrets in repository files.

### Full End-to-End Verification

On Windows (unlocked Session 1 desktop with KVMem running):

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\e2e-win.ps1
```

On Linux (active X11 desktop or isolated `Xephyr` display with KVMem running):

```bash
bash scripts/e2e-linux.sh --xephyr :99
```

This runs 6 stages: workspace Cargo tests, release build + CLI checks, live Silero VAD + ASR hardware test, live whole-desktop popup dismissal (positive + negative), live `--mic` lifecycle (`0` orphan processes), and the 17-task real desktop benchmark ([benchmarks/suites/v1](benchmarks/suites/v1/README.md)).

### Reference Performance

#### Linux Full-Duplex Suite (`linux-duplex-v1`, Ubuntu 22.04 Workstation, RTX 4070 Ti SUPER 16 GiB, NVMe SSD, `Qwen4-35B-A3B`)

Paired A/B comparison on identical hardware & model (`benchmarks/suites/linux-duplex-v1`):

| Metric | Stock KVMem | Co-Designed KVMem (v1) |
|---|---:|---:|
| **Pass rate (16 tasks)** | 15 / 16 (93.8%) | **16 / 16 (100%)** |
| **Total wall time** | 17.28 s | **16.04 s** (median **0.80 s**, TTFA **229 ms**) |
| **Overall KV hit rate** | 88.9% | **92.5%** (0 evictions on pinned anchors) |
| **Mid-flight barge-in stop (`L15`)** | < 1 ms, 0 leaked | **< 1 ms, 0 leaked** |
| **Mid-flight steer redirect (`L16`)** | FAIL (in-flight race) | **PASS in 0.85 s** |
| **3.2K-token unseen webpage `SpeechStart` prefill** | 1,332.9 ms cold | **152.9 ms interactive (8.72× speedup, 99.5% KV hit)** |

#### Windows Baseline Suite (`v1`, Windows 11 Laptop, RTX 5060 8 GiB + iGPU ASR)

Measured on the 17-task real desktop benchmark (`Qwen4-35B-A3B` via KVMem, `--pause-ms 2500`):

- **Pass rate**: 17 / 17 (100%)
- **Total wall time**: 74.3 s (median **2.49 s**, P90 **9.49 s**)
- **Fast-path actions** (cancel, clarify, clipboard, Explorer transactions, window close): **0.9–1.9 s**
- **Single-step 2D UIA control selection**: **5.3–5.5 s** (0 screenshots, 1 model call)

---

## Documentation & Security

- [docs/architecture.md](docs/architecture.md) — Crate boundaries, three-tier execution pipeline, and repository layout conventions.
- [docs/protocol/kvmem-duplex.md](docs/protocol/kvmem-duplex.md) — Measurements and protocol specification for KV-Dive × KVMem full-duplex co-design.
- [SECURITY.md](SECURITY.md) — Local-only threat model, consent gates, emergency stop, and prompt-injection boundaries.
- [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) — Third-party runtime asset attributions.

## License

KV-Dive is available under the [MIT License](LICENSE). See [Third-Party Notices](THIRD_PARTY_NOTICES.md) for dependencies and external runtime assets.
