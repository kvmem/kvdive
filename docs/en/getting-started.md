# Getting started

[简体中文](../zh-CN/getting-started.md) | English | [Documentation home](../README.md)

This guide takes a clean checkout to a verified text, desktop, or MCP session. For a non-interactive deployment on a fresh machine, use the [deployment guide](../deployment.md).

## 1. Choose a multimodal backend

KV-Dive needs an endpoint that accepts images and streams tool calls. Choose one of these options:

| Backend | When to use it | Endpoint example |
| --- | --- | --- |
| Cloud API | You do not want to run a local model | `https://api.openai.com` or another compatible provider |
| Local server | You have a local GPU and want offline inference | `http://127.0.0.1:18200` |
| KVMem | You want cache reuse, speculative prefill, and server-side interrupt | `http://127.0.0.1:18200` |

The client supports `openai_compatible`, `openai_responses`, and `anthropic_messages`. The KVMem-only extensions are probed automatically and are skipped when the endpoint does not advertise them.

## 2. Build or unpack

### Build from source

Install Rust 1.85 or newer, then run:

```bash
cargo build --release
```

The Linux backend targets X11 and does not require C `-dev` headers. On Windows, use the standard MSVC Rust toolchain.

### Use a release archive

Download the matching archive from [GitHub Releases](https://github.com/kvmem/kvdive/releases), verify `SHA256SUMS.txt`, and unpack it. The archive contains the native binary, project README files, and the metadata needed for local verification.

## 3. Initialize settings (60-second Zero-GPU or Local preset)

Run the guided provider wizard from the repository or release directory:

```bash
# Interactive provider menu (OpenAI, Anthropic, DashScope, OpenRouter, DeepSeek, Ollama, llama-server, KVMem)
./target/release/kv-dive init

# Or one-line non-interactive setup with any built-in preset
./target/release/kv-dive init --preset openai --api-key "$OPENAI_API_KEY" --yes
./target/release/kv-dive init --preset anthropic --yes      # auto-detects ANTHROPIC_API_KEY
./target/release/kv-dive init --preset ollama --yes         # local Ollama on :11434
```

You can also generate ready-to-paste MCP client snippets (`--client claude-code|codex|cursor|generic`) immediately:

```bash
./target/release/kv-dive mcp-config --client claude-code
```

On Windows, use `KV-Dive.cmd init --preset openai --yes` (or `scripts\setup-win.ps1 -Preset openai -SkipVoice`). API keys are encrypted via Windows DPAPI or stored with `chmod 0600` on Linux, and Anthropic Messages requests automatically enable prompt caching (`DIVE_ANTHROPIC_CACHE=0` to disable).

The settings path is:

- Windows: `%LOCALAPPDATA%\KV-Dive.settings.json`
- Linux: `~/.config/kv-dive/settings.json`
- Any platform: set `KVDIVE_SETTINGS` to override the path.

## 4. Verify the environment

Use the structured diagnostic before trying voice or desktop actions:

```bash
./target/release/kv-dive doctor --json
./target/release/kv-dive --dump-config
```

The diagnostic checks the display backend, permissions, LLM endpoint and vision support, audio assets, tracing, and optional worker configuration. A text-only session can work without local voice assets. Linux desktop sessions require an accessible X11 display.

## 5. Run a mode

```bash
# Interactive terminal and HUD chat
./target/release/kv-dive --chat

# One desktop task with a JSON result
./target/release/kv-dive --run "list open windows" --warm

# Full-duplex voice mode when audio assets are installed
DIVE_AUDIO_DIR="$PWD/audio" ./target/release/kv-dive --mic

# Stdio MCP server for an external agent
./target/release/kv-dive --mcp
```

On Windows, replace the executable with `KV-Dive.cmd` or `target\release\kv-dive.exe`. `--headless` disables the HUD when a terminal-only session is preferred.

## 6. Next steps

- Tune endpoint, voice, safety, and worker settings in [Configuration](configuration.md).
- Learn crate boundaries and the three-tier planner in [Architecture](../architecture.md).
- Follow the platform-specific recipes in the [Deployment guide](../deployment.md).
- Register `kv-dive --mcp` with your MCP client using the example in the project [README](../../README.md).
