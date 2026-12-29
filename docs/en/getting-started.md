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

## 3. Initialize settings

Run the first-run wizard from the repository or release directory:

```bash
./target/release/kv-dive init --yes
```

On Windows, use `KV-Dive.cmd init --yes` or `kv-dive.exe init --yes`. The wizard creates a per-user settings file and `~/KV-Dive-Workspace` when available. It also probes the configured endpoint and reports whether optional voice assets are ready.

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
