# 配置参考

[English](../en/configuration.md) | 简体中文 | [文档首页](../README.zh-CN.md)

KV-Dive 使用一个 JSON 用户配置文件和环境变量。配置文件适合保存长期偏好，环境变量适合单次运行、CI 或注入密钥。

## 配置文件

可以从 [`KV-Dive.settings.example.json`](../../KV-Dive.settings.example.json) 开始，也可以让 `kv-dive init --yes` 创建最小配置。默认路径如下：

| 平台 | 默认路径 |
| --- | --- |
| Windows | `%LOCALAPPDATA%\KV-Dive.settings.json` |
| Linux | `~/.config/kv-dive/settings.json` |
| 覆盖路径 | `KVDIVE_SETTINGS` |

主要字段如下：

| 字段 | 作用 |
| --- | --- |
| `allowDesktopApps` | 允许启动应用和发现桌面窗口。 |
| `allowSystemInput` | 允许注入键盘和鼠标输入。 |
| `kvmemUrl` | OpenAI 兼容、OpenAI Responses、Anthropic 或 KVMem 端点基址。 |
| `apiMode` | `openai_compatible`、`openai_responses` 或 `anthropic_messages`。 |
| `model` | 发送给端点的模型标识。 |
| `apiKey` | 可选的服务商密钥。Windows 悬浮窗会使用 DPAPI 保护保存的密钥。 |
| `voiceMode` | `session`、`ptt` 或 `continuous`。 |
| `echoSuppress` | `aec`、`gate` 或 `off`。 |
| `voiceIdleSec` | 语音会话空闲后回到待命的秒数。 |
| `confirmDestructive` | 对高危操作要求物理鼠标确认。 |
| `worker` | 可选的外部慢脑命令和隔离工作目录。 |

配置更新采用原子合并，会保留 `defaultApps`、`worker` 等无关字段。

## 环境变量覆盖

环境变量适合单次运行，也可以避免把密钥写入文件。设置后，端点、模型、API 模式、API 密钥和确认门禁会覆盖对应的用户配置。

| 变量 | 默认值 | 说明 |
| --- | --- | --- |
| `KVMEM_URL` | `http://127.0.0.1:18200` | 端点基址，`DIVE_KVMEM_URL` 为别名。 |
| `KVMEM_MODEL` | `qwen4-35b-a3b` | 模型 ID，`DIVE_MODEL` 为别名。 |
| `DIVE_API_MODE` | `openai_compatible` | 选择协议，`KVMEM_API_MODE`、`KVDIVE_API_MODE` 和 `DIVE_LLM_API_MODE` 为别名。 |
| `KVMEM_API_KEY` | 未设置 | 服务商密钥。对应模式也接受 `OPENAI_API_KEY` 或 `ANTHROPIC_API_KEY`。 |
| `DIVE_AUDIO_DIR` | `./audio` | VAD、Sherpa 和 ASR 资产目录。 |
| `DIVE_VOICE_MODE` | `session` | `session`、`ptt` 或 `continuous`。 |
| `DIVE_ECHO_SUPPRESS` | `aec` | `aec`、`gate` 或 `off`。 |
| `DIVE_VOICE_IDLE_SEC` | `180` | 空闲待命超时，单位为秒。 |
| `DIVE_CONFIRM_GATE` | `0` | 设为 `1` 后要求本地物理确认。 |
| `DIVE_HUD` | `1` | 设为 `0` 后关闭悬浮窗。 |
| `DIVE_TRACE` | `1` | 设为 `0` 后关闭隐私安全的逐轮 JSONL 追踪。 |
| `DIVE_TRACE_PATH` | 平台数据目录 | 覆盖追踪文件路径。 |
| `KVDIVE_WORKER_CMD` | 未设置 | 启用可选的外部慢脑。 |
| `KVDIVE_WORKER_ADAPTER` | `auto` | 指定慢脑适配器（`auto`、`dsh`、`claude-code`、`codex`、`opencode`、`generic`）。 |
| `KVDIVE_WORKER_USE_PROXY` | `auto` | 控制是否把 `OPENAI_BASE_URL` 指向本地 KVMem 让路代理（`auto` / `true` / `false`），与 `:18201/mcp` 桌面桥接解耦。 |
| `DIVE_ASYNC_WORKER` | 交互模式下为 `1` | 设为 `0` 后同步等待慢脑任务。 |

包含视觉、VAD、缓存和基准测试控制项的完整变量清单仍保留在[项目 README](../../README.zh-CN.md)中。

## 可插拔慢脑适配器（WorkerAdapter）

KV-Dive 支持一键接入 **Claude Code**、**OpenAI Codex CLI**、**OpenCode**、**DSH** 或任意自定义 CLI 作为后台慢脑（可直接运行 `kv-dive init --worker claude-code --yes`，或在 `settings.json` 中改 `worker` 字段）。云端慢脑在 `useKvmemProxy: "auto"` 下不会劫持自身模型端点，同时自动接入 `:18201/mcp` 桌面桥接：

```json
// Claude Code（自动生成 0600 临时 --mcp-config、stream-json 实时进度、stdin 传递提示词）
{ "worker": { "adapter": "claude-code", "cmd": "claude", "workdir": "~/KV-Dive-Workspace" } }

// OpenAI Codex CLI（codex exec --json -、环境变量传递 MCP Token、stdin 传递提示词）
{ "worker": { "adapter": "codex", "cmd": "codex", "workdir": "~/KV-Dive-Workspace" } }

// OpenCode CLI
{ "worker": { "adapter": "opencode", "cmd": "opencode", "workdir": "~/KV-Dive-Workspace" } }

// DSH + 本地 KVMem 让路代理（完全兼容旧配置）
{ "worker": { "adapter": "dsh", "cmd": "dsh", "args": ["--json", "{prompt}"], "workdir": "~/KV-Dive-Workspace" } }
```

## 服务商示例

```bash
# OpenAI 兼容的本地服务
KVMEM_URL=http://127.0.0.1:18200 \
KVMEM_MODEL=local-vl \
./target/release/kv-dive --chat

# OpenAI Responses 端点
DIVE_API_MODE=openai_responses \
KVMEM_URL=https://api.openai.com \
OPENAI_API_KEY='<your-key>' \
KVMEM_MODEL=gpt-4.1 \
./target/release/kv-dive --chat

# Anthropic Messages 端点
DIVE_API_MODE=anthropic_messages \
KVMEM_URL=https://api.anthropic.com \
ANTHROPIC_API_KEY='<your-key>' \
KVMEM_MODEL=claude-sonnet-4-20250514 \
./target/release/kv-dive --chat
```

回环端点会直连。远程端点应使用 HTTPS，保证桌面观察数据在传输中加密。不要提交 API 密钥、追踪日志、截图、音频或模型资产。

## 查看最终生效配置

```bash
./target/release/kv-dive --dump-config
./target/release/kv-dive doctor --json
```

`--dump-config` 输出经过校验的运行时快照和警告。`doctor --json` 还会检查显示、权限、端点、视觉、音频、追踪和慢脑层。
