# Configuration reference

[简体中文](../zh-CN/configuration.md) | English | [Documentation home](../README.md)

KV-Dive combines a small JSON preferences file with environment variables. Use the file for durable user preferences and environment variables for per-process overrides, CI, or secret injection.

## Settings file

Start with [`KV-Dive.settings.example.json`](../../KV-Dive.settings.example.json), or let `kv-dive init --yes` create a minimal file. The default locations are:

| Platform | Default path |
| --- | --- |
| Windows | `%LOCALAPPDATA%\KV-Dive.settings.json` |
| Linux | `~/.config/kv-dive/settings.json` |
| Override | `KVDIVE_SETTINGS` |

The main keys are:

| Key | Purpose |
| --- | --- |
| `allowDesktopApps` | Allow application launch and desktop discovery. |
| `allowSystemInput` | Allow keyboard and pointer injection. |
| `kvmemUrl` | OpenAI-compatible, OpenAI Responses, Anthropic, or KVMem endpoint base URL. |
| `apiMode` | `openai_compatible`, `openai_responses`, or `anthropic_messages`. |
| `model` | Model identifier sent to the endpoint. |
| `apiKey` | Optional provider key. On Windows the HUD stores it with DPAPI protection. |
| `voiceMode` | `session`, `ptt`, or `continuous`. |
| `echoSuppress` | `aec`, `gate`, or `off`. |
| `voiceIdleSec` | Seconds before an idle voice session returns to standby. |
| `confirmDestructive` | Require physical pointer confirmation for high-risk actions. |
| `worker` | Optional external slow-brain command and isolated work directory. |

Settings updates are merged atomically so unrelated keys such as `defaultApps` and `worker` are preserved.

## Environment overrides

Environment variables are useful for a single run and for keeping secrets out of files. URL, model, API mode, API key, and the confirmation gate take precedence over corresponding preferences when set.

| Variable | Default | Notes |
| --- | --- | --- |
| `KVMEM_URL` | `http://127.0.0.1:18200` | Endpoint base URL. `DIVE_KVMEM_URL` is an alias. |
| `KVMEM_MODEL` | `qwen4-35b-a3b` | Model ID. `DIVE_MODEL` is an alias. |
| `DIVE_API_MODE` | `openai_compatible` | Select the wire protocol. `KVMEM_API_MODE`, `KVDIVE_API_MODE`, and `DIVE_LLM_API_MODE` are aliases. |
| `KVMEM_API_KEY` | unset | Provider key. `OPENAI_API_KEY` or `ANTHROPIC_API_KEY` are accepted for their matching mode. |
| `DIVE_AUDIO_DIR` | `./audio` | Directory containing VAD, Sherpa, and ASR assets. |
| `DIVE_VOICE_MODE` | `session` | `session`, `ptt`, or `continuous`. |
| `DIVE_ECHO_SUPPRESS` | `aec` | `aec`, `gate`, or `off`. |
| `DIVE_VOICE_IDLE_SEC` | `180` | Idle timeout in seconds. |
| `DIVE_CONFIRM_GATE` | `0` | Set to `1` to require local physical confirmation. |
| `DIVE_HUD` | `1` | Set to `0` for a headless run. |
| `DIVE_TRACE` | `1` | Set to `0` to disable privacy-safe per-turn JSONL tracing. |
| `DIVE_TRACE_PATH` | platform data directory | Override the trace file location. |
| `KVDIVE_WORKER_CMD` | unset | Enable the optional external worker. |
| `DIVE_ASYNC_WORKER` | `1` in interactive mode | Set to `0` to wait synchronously for worker turns. |

The full environment list, including visual, VAD, cache, and benchmark controls, remains in the [project README](../../README.md).

## Provider examples

```bash
# OpenAI-compatible local server
KVMEM_URL=http://127.0.0.1:18200 \
KVMEM_MODEL=local-vl \
./target/release/kv-dive --chat

# OpenAI Responses endpoint
DIVE_API_MODE=openai_responses \
KVMEM_URL=https://api.openai.com \
OPENAI_API_KEY='<your-key>' \
KVMEM_MODEL=gpt-4.1 \
./target/release/kv-dive --chat

# Anthropic Messages endpoint
DIVE_API_MODE=anthropic_messages \
KVMEM_URL=https://api.anthropic.com \
ANTHROPIC_API_KEY='<your-key>' \
KVMEM_MODEL=claude-sonnet-4-20250514 \
./target/release/kv-dive --chat
```

Loopback endpoints connect directly. Remote endpoints should use HTTPS so desktop observations are encrypted in transit. Never commit API keys, traces, screenshots, audio, or model assets.

## Inspect the effective configuration

```bash
./target/release/kv-dive --dump-config
./target/release/kv-dive doctor --json
```

`--dump-config` emits the validated runtime snapshot and warnings. `doctor --json` adds health checks for the display, permissions, endpoint, vision, audio, tracing, and worker layers.
