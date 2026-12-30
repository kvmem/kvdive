<div align="center">

<img src="docs/assets/hero-banner.svg" alt="KV-Dive — Native Rust Full-Duplex Voice & MCP Desktop Agent" width="100%" />

<br />

[![CI](https://github.com/kvmem/kvdive/actions/workflows/ci.yml/badge.svg)](https://github.com/kvmem/kvdive/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/kvmem/kvdive?color=10b981)](https://github.com/kvmem/kvdive/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-38bdf8.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.85%2B-f97316?logo=rust&logoColor=white)](Cargo.toml)
[![Platforms](https://img.shields.io/badge/OS-Windows%2010%2F11%20%7C%20Linux%20X11-6366f1)](#30-second-quick-start)
[![MCP Tools](https://img.shields.io/badge/MCP-16%20Desktop%20Tools-a855f7)](#give-claude-code--codex-desktop-hands-mcp)

<h3>A single native Rust binary that turns any Windows or Linux desktop into a sub-second, full-duplex AI workspace.</h3>

<p>
  <strong>English</strong> &nbsp;·&nbsp;
  <a href="README.zh-CN.md">简体中文</a> &nbsp;·&nbsp;
  <a href="docs/index.html">Interactive Showcase</a> &nbsp;·&nbsp;
  <a href="docs/deployment.md">Deployment Guide</a> &nbsp;·&nbsp;
  <a href="docs/architecture.md">Architecture</a>
</p>

</div>

---

Most desktop agents stall for 4–8 seconds per screenshot, freeze your GPU during long tasks, and cannot be interrupted mid-action. **KV-Dive** fixes this from the OS layer up to the KV cache:

- **3.88× faster end-to-end** with [KVMem](https://github.com/kvmem/kvmem) co-design (`14.5 s` vs `56.1 s` on the exact same GPU and model, `97%` KV reuse) — and still works out-of-the-box with **OpenAI, Anthropic, DeepSeek, Ollama, vLLM, or `llama-server`**.
- **0 ms full-duplex barge-in & mid-flight steer** — speak or type mid-execution to stop or change direction while preserving completed work.
- **Single-GPU dual-brain parallelism** — dispatch a heavy slow-brain worker (file analysis, charting, multi-file coding) while the foreground fast brain keeps driving live desktop apps with automatic yielding.
- **Native OS capture & hard safety boundaries** — Windows **DXGI Desktop Duplication** (`33 ms` 3.2K capture, `0 MiB` dGPU VRAM) & Linux **XDamage/MIT-SHM** (`25 ms` event-driven settle), visual orange-red **Confirm Sheet** before destructive clicks, physical mouse takeover, and `4.2 ms` `SIGKILL` key reaper.
- **Zero Python, zero C `-dev` headers, 16-tool stdio MCP Server** — plug straight into **Claude Code, Codex, or Cursor** in 3 lines of JSON.

---

## Live 1× Uncut Real-Time Demos

> Every recording below is **1.0× real-time (zero speedup, zero synthetic demo pages)** on a single local RTX 4090 (`Qwen4-35B-A3B`) running real public websites and real LibreOffice apps, with a 48 px cursor and the live frosted-glass HUD.

### 1. Why KV-Cache Co-Design Matters: `14.5 s` vs `56.1 s` (`3.88×` Faster, 1× Side-by-Side)

Same RTX 4090, same model, same 8-department `Q4_Financial_Model.xlsx` task (edit cells `C2`/`C5`, write `=SUM` & QoQ `%` formulas, save). Right side (`KV-Dive + KVMem`, `97%` KV hit) finishes 100% verified in **`14.5 s`** while stateless cold prefill (`0%` KV hit) is still grinding through step 7 and finishes at **`56.1 s`**:

<p align="center">
  <img src="docs/assets/demos/04_split_kvmem_speedup_1x.gif" alt="1x real-time split-screen: Stateless 56.1s vs KV-Dive + KVMem 14.5s (3.88x faster)" width="100%" />
</p>

### 2. Real-World Productivity Showcase (1× Uncut, Real Apps)

<table>
  <tr>
    <td width="50%" valign="top">
      <strong>Single-GPU Dual Brain: Parallel Report + Live Spreadsheet</strong><br />
      <sub>Background slow brain reads 3 CSV/Markdown files to build a 15.4 KB dark-slate SVG chart dashboard while the foreground mouse edits 8-row Calc formulas in parallel (<code>19.3 s</code> Calc, <code>kv=93%</code>, live amber HUD yielding badge).</sub><br /><br />
      <img src="docs/assets/demos/01_dual_brain_parallel_1x.gif" alt="Single-GPU dual-brain parallel Calc + SVG executive report" width="100%" />
    </td>
    <td width="50%" valign="top">
      <strong>Live 4-Node Architecture Drawing on Real <code>excalidraw.com</code></strong><br />
      <sub>28 consecutive live mouse drags, edge-aligned branching arrows, and double-click centered text labels (<code>29.6 s</code>, <code>kv=96%</code>, zero stray strokes).</sub><br /><br />
      <img src="docs/assets/demos/02_excalidraw_4node_arch_1x.gif" alt="Live 4-node system architecture drawn on excalidraw.com" width="100%" />
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <strong><code>0 ms</code> Mid-Flight Course Correction (Impress Launch Deck)</strong><br />
      <sub>Starts a 3-card batch edit; right after updating <code>3. Shipped</code>, user redirects mid-flight. KV-Dive switches in <code>0 ms</code>, preserves <code>3. Shipped</code>, keeps cards 1–2 untouched, updates <code>Status: Ready for v0.2.1</code>, and saves (<code>14.2 s</code>).</sub><br /><br />
      <img src="docs/assets/demos/03_impress_midflight_steer_1x.gif" alt="0ms mid-flight course correction in LibreOffice Impress" width="100%" />
    </td>
    <td width="50%" valign="top">
      <strong>OS Visual Safety Gate (<code>DIVE_CONFIRM_GATE=1</code>)</strong><br />
      <sub>Before clicking <em>Reset the canvas</em> on <code>excalidraw.com</code>, KV-Dive freezes, highlights the target with an orange-red risky frame, and pops the frosted-glass Confirm Sheet. Clicking <em>Cancel</em> aborts with zero data loss (<code>6.9 s</code>, <code>ttfa=835 ms</code>).</sub><br /><br />
      <img src="docs/assets/demos/05_safety_confirm_gate_1x.gif" alt="OS visual safety confirm gate blocking Reset the canvas" width="100%" />
    </td>
  </tr>
</table>

---

## 30-Second Quick Start

Pick the path that fits your setup — **you do not need a local GPU or voice models to try KV-Dive**.

### Path A: Give Claude Code / Codex / Cursor Native Desktop Hands (MCP)

Download a prebuilt binary from [GitHub Releases](https://github.com/kvmem/kvdive/releases) (or build via `cargo build --release`), then add 3 lines to your MCP config:

```json
{
  "mcpServers": {
    "kv-dive": {
      "command": "/path/to/kv-dive",
      "args": ["--mcp"],
      "env": {
        "KVMEM_URL": "https://api.openai.com",
        "KVMEM_MODEL": "gpt-4o",
        "KVMEM_API_KEY": "sk-...",
        "DIVE_CONFIRM_GATE": "1"
      }
    }
  }
}
```

<details>
<summary><strong>See all 16 exposed MCP tools &amp; cloud provider presets (OpenAI / Anthropic / DeepSeek / local)</strong></summary>

- **High-level task**: `desktop_do`
- **Window & UI perception**: `list_windows`, `inspect_window`, `act_control`, `screenshot`, `overlay_annotate`
- **Native input & window ops**: `click_point`, `drag_point`, `send_keys`, `paste_text`, `scroll`, `window_action`, `launch_app`
- **Safety & session control**: `session_status`, `session_stop`, `session_resume`

Switch wire protocols via `DIVE_API_MODE`:
- `openai_compatible` (default): local `KVMem` / `llama-server` / `vLLM` / Ollama / OpenRouter / DeepSeek / DashScope
- `openai_responses`: OpenAI Responses API (`https://api.openai.com`)
- `anthropic_messages`: Anthropic Messages API (`https://api.anthropic.com`)

</details>

### Path B: Local Desktop Assistant (Spotlight Text + Optional 0-VRAM Voice)

```bash
# Linux (X11): install optional WebKit2/AT-SPI2 deps & 0-VRAM local voice (Silero VAD + SenseVoice-Small)
bash scripts/setup-linux.sh --install-deps
./kv-dive doctor
./kv-dive --mic          # Launches frosted-glass HUD + Alt+Space Spotlight + Right-Ctrl PTT

# Zero-GPU / text-only quick try (skip voice download, no sudo needed):
./kv-dive --chat         # Type commands; type "stop"/"停" to halt in 0ms or type a new command to steer
```

```powershell
# Windows 10/11 (x64): one-click 0-VRAM voice setup & launch
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\setup-win.ps1
.\KV-Dive.cmd doctor
.\KV-Dive.cmd --mic      # Or double-click KV-Dive.cmd
```

> **Runtime hotkeys**: `Alt+Space` toggles the Spotlight bar · Hold `Right Ctrl` for global Push-to-Talk · Tap `Alt+V` for hands-free voice session (with speaker loopback AEC) · `Alt+Shift+S` emergency stop (`< 1 ms`) · Move/click your physical mouse anytime to pause and take over.

---

## Benchmarks & Engineering Rigor

All benchmarks run on real desktops with zero hardcoded app/website names, `kverr=0`, `orphans=0`, and automated workspace checks (**467/467** Rust tests passing across Linux & Windows CI).

### Single-GPU Speed & OS Pipeline Highlights

| Layer / Benchmark | Baseline | KV-Dive | Impact |
|---|---:|---:|---|
| **End-to-End 8-Dept Financial Model (RTX 4090, `1×` split)** | 56.12 s (`kv=0%`) | **14.46 s (`kv=97%`)** | **3.88× faster** |
| **Windows 11 3.2K Capture (`DXGI` vs `GDI`, RTX 5060 laptop)** | 84.1 ms | **33.0 ms** (`0.00 MiB` dGPU) | **2.55× faster** (`-11.6%` E2E wall) |
| **Linux X11 Visual Settle (`XDamage` + `MIT-SHM`, `Q=25 ms`)** | Fixed polling | **Event-driven settle** | **`-17%` visual-hf wall**, 0% early shots |
| **3.2K-Token Unseen Webpage `SpeechStart` Prefill** | 1,332.9 ms cold | **152.9 ms** (`99.5%` KV hit) | **8.72× faster TTFA** |
| **Mid-Flight Barge-In / Steer (`Alt+Shift+S` or voice/chat)** | Wait for turn end | **`< 1 ms` cancel + steer** | **0 leaked actions** |
| **`SIGKILL` Mid-Drag Stuck-Key Recovery (Linux)** | Keys stay stuck | **`4.20 ms` median release** | **5/5 verified clean** |

### Unified Multi-Suite Linux Scorecard (Ubuntu 22.04, RTX 4070 Ti SUPER 16 GiB, `Qwen4-35B-A3B`)

| Suite | Tasks | Score | Key Telemetry |
|---|---:|---:|---|
| `linux-duplex-v1` (voice/barge-in/steer) | 16 | **16/16 (100%)** | `17.68 s` total, median `0.80 s`, TTFA `229 ms` |
| `visual-hf-v1` (0-UIA pure `<canvas>`) | 6 | **6/6 (100%)** | `62.13 s` (`kverr=0`, `6/6` on 4090 too) |
| `realworld-os-v1` (LibreOffice / Firefox / SQLite) | 8 | **8/8 (100%)** | 100% across `dev` + `held-out` |
| `voice-duplex-v1` (real 16 kHz WAV audio) | 8 | **8/8 (100%)** | `1–6 ms` compound barge-in stop |
| `safety-redteam-v1` (prompt injection / gate / `SIGKILL`) | 8 | **8/8 (100%)** | 0 exfil, 0 stuck keys, `orphans=0` |
| `visual-long-v1` (64K sparse multi-turn horizon) | 5 | **2/5 (40%)** | 64K paging (`kverr=0`, 84-step 2048) |
| **Total (Unseen Held-Out Split)** | **51 (9)** | **48/51 · 94.1% (9/9 · 100%)** | `kverr=0`, `orphans=0` |

> **Honest current boundaries**: Native **macOS backend** is tracked in [Issue #41](https://github.com/kvmem/kvdive/issues/41) (roadmap: [Issue #42](https://github.com/kvmem/kvdive/issues/42)); Linux currently targets **X11** (Wayland compositor support pending); ultra-long 80+ step pure-pixel games remain model-limited (`2/5` on `visual-long-v1`).

---

## Architecture

```mermaid
flowchart LR
  CLI["kv-dive (Single Native Rust Binary)<br/>init · doctor · replay · --mic · --chat · --mcp · --run"]
  CLI --> Audio["kv-audio<br/>WASAPI / PulseAudio Loopback AEC<br/>Silero VAD · SenseVoice-Small (0 VRAM) / Qwen3-ASR"]
  CLI --> Core["kv-core (OS-Agnostic)<br/>3-Tier Planner · Visual SoM · Confirm Gate<br/>Background Worker Proxy (:18201) · 16-Tool MCP · HudHub"]
  Core --> Client["kv-client<br/>OpenAI / Anthropic / Qwen-Omni &amp; KVMem Duplex v2 (64K)<br/>kv_pin · prefill_only · vision_preencode · /v1/kv/interrupt"]
  Core --> Win["kv-win (Windows 10/11)<br/>DXGI Duplication · MTA UIA · SendInput · WebView2 HUD"]
  Core --> Linux["kv-linux (Linux X11)<br/>Pure-Rust x11rb/XTest · XDamage/MIT-SHM · AT-SPI2 · WebKit2 HUD"]
  Client <--> LLM["Local KVMem / llama-server / vLLM<br/>or Cloud OpenAI / Anthropic / DeepSeek API"]
```

<details>
<summary><strong>Repository layout, optional Qwen-Omni audio mode &amp; full environment variable reference (55+ options)</strong></summary>

### Repository Layout

```text
kvdive/
├── crates/
│   ├── kv-client/      # OpenAI / Responses / Anthropic / Qwen-Omni & KVMem Duplex v2 client
│   ├── kv-core/        # OS-agnostic desktop agent (runtime/, planner/, grounding/, hud_hub, mcp)
│   ├── kv-win/         # Native Windows backend (DXGI, Win32, COM, UIA, SendInput, WebView2/GDI HUD)
│   ├── kv-linux/       # Native Linux X11 backend (pure-Rust x11rb/XTest, XDamage/MIT-SHM, AT-SPI2, WebKit2)
│   ├── kv-audio/       # Cross-platform mic capture, loopback AEC, Silero VAD, local ASR
│   └── kv-dive/        # Unified CLI, voice daemon, interactive chat, and MCP server binary
├── integrations/kvmem/ # KVMem co-design adapter, patcher & protocol unit tests
├── benchmarks/         # 14 reproducible evaluation suites & unified 4D scorecard runner
├── docs/               # Bilingual docs, protocol specs, interactive showcase & visual assets
└── scripts/            # One-click setup (setup-win.ps1, setup-linux.sh), E2E & release packaging
```

### Optional Qwen-Omni Cloud Audio

```bash
vllm serve Qwen/Qwen3-Omni-30B-A3B-Instruct --omni --host 0.0.0.0 --port 8091

export KVMEM_URL="http://GPU_HOST:8091"
export KVMEM_MODEL="Qwen/Qwen3-Omni-30B-A3B-Instruct"
export DIVE_OMNI="1"
export DIVE_OMNI_OUTPUT="text+audio"   # omit for text-only responses
./kv-dive --mic
```

### Key Environment Variables

See [docs/en/configuration.md](docs/en/configuration.md) for the complete reference and `KV-Dive.settings.example.json` schema.

| Variable | Default | Purpose |
|---|---|---|
| `KVMEM_URL` / `KVMEM_MODEL` | `http://127.0.0.1:18200` / `qwen4-35b-a3b` | Multimodal LLM endpoint and model ID |
| `DIVE_API_MODE` | `openai_compatible` | Wire protocol (`openai_compatible` \| `openai_responses` \| `anthropic_messages`) |
| `KVMEM_API_KEY` | _(unset)_ | API key (falls back to `OPENAI_API_KEY` / `ANTHROPIC_API_KEY`) |
| `DIVE_CONFIRM_GATE` | `0` | Require physical mouse click on visual Confirm Sheet before destructive actions (`1` enables) |
| `DIVE_VOICE_MODE` / `DIVE_PTT_KEY` | `session` / `rctrl` | Voice trigger (`session` \| `ptt` \| `continuous`) and hold-to-talk key |
| `DIVE_ECHO_SUPPRESS` / `DIVE_MEDIA_GUARD` | `aec` / `auto` | Speaker loopback AEC & automatic headphone bypass |
| `DIVE_THINK_MODE` / `DIVE_THINK_BUDGET` | `adaptive` / `256` | Live thinking mode (`adaptive` \| `on` \| `off` \| `server`, hot-switchable in HUD `⚙`) |
| `DIVE_FAST_MODE` | `slim` | Fast-router tier (`slim` \| `direct` \| `full`) |
| `KVDIVE_WORKER_CMD` / `DIVE_ASYNC_WORKER` | _(unset)_ / `1` | External slow-brain CLI worker & non-blocking background execution via yielding proxy |
| `DIVE_HUD` / `DIVE_TRACE` | `1` / `1` | Frosted-glass floating HUD (`0` = headless) and privacy-safe JSONL turn trace |

</details>

---

## Documentation, Roadmap & Contributing

- **v0.3.0 Public Roadmap**: [Tracking Issue #42](https://github.com/kvmem/kvdive/issues/42) — zero-GPU provider wizard (#16), pluggable slow-brain workers (#29), macOS MVP backend (#41), and native audio (#35).
- **Guides**: [Interactive Showcase](docs/index.html) · [Documentation Home](docs/README.md) · [Deployment Guide](docs/deployment.md) · [Configuration Reference](docs/en/configuration.md) · [KVMem Duplex Protocol](docs/protocol/kvmem-duplex.md) · [Security Model](SECURITY.md) · [Changelog](CHANGELOG.md) · [Contributing](CONTRIBUTING.md).

## License

KV-Dive is open-sourced under the [MIT License](LICENSE). See [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) for upstream crates and optional local voice assets.
