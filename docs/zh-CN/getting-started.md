# 快速开始

[English](../en/getting-started.md) | 简体中文 | [文档首页](../README.zh-CN.md)

本指南把一个全新 checkout 带到可验证的文字、桌面或 MCP 会话。如果要在全新机器上无交互部署，请使用[部署手册](../deployment.zh-CN.md)。

## 一、选择多模态后端

KV-Dive 需要能够接收图像并流式返回工具调用的端点。可以选择以下方案：

| 后端 | 适用场景 | 端点示例 |
| --- | --- | --- |
| 云端 API | 不希望在本机运行模型 | `https://api.openai.com` 或其他兼容服务 |
| 本地服务 | 有本地显卡，希望离线推理 | `http://127.0.0.1:18200` |
| KVMem | 需要缓存复用、投机预填和服务端急停 | `http://127.0.0.1:18200` |

客户端支持 `openai_compatible`、`openai_responses` 和 `anthropic_messages`。只有端点声明支持时才会启用 KVMem 专用扩展，普通兼容端点会自动回退。

## 二、构建或解压发布包

### 从源码构建

安装 Rust 1.85 或更高版本，然后运行：

```bash
cargo build --release
```

Linux 后端面向 X11，编译不需要 C `-dev` 头文件。Windows 使用标准 MSVC Rust 工具链。

### 使用发布包

从 [GitHub Releases](https://github.com/kvmem/kvdive/releases) 下载对应平台的压缩包，使用 `SHA256SUMS.txt` 校验后解压。压缩包包含原生二进制和本地验收所需的运行文档。

## 三、初始化配置（60 秒零显卡云端或本地预设）

在仓库或发布目录中运行引导式服务商配置向导：

```bash
# 交互式选择服务商（OpenAI / Anthropic / 百炼 DashScope / OpenRouter / DeepSeek / Ollama / llama-server / KVMem）
./target/release/kv-dive init

# 或一条命令免交互写入预设
./target/release/kv-dive init --preset dashscope --yes      # 自动读取 DASHSCOPE_API_KEY
./target/release/kv-dive init --preset openai --api-key "$OPENAI_API_KEY" --yes
./target/release/kv-dive init --preset ollama --yes         # 本地 Ollama (:11434)
```

也可以直接生成适配 Claude Code / Codex CLI / Cursor 的 MCP 配置命令与 JSON：

```bash
./target/release/kv-dive mcp-config --client claude-code
```

Windows 使用 `KV-Dive.cmd init --preset dashscope --yes`（或一键脚本 `scripts\setup-win.ps1 -Preset dashscope -UseMirror`）。API Key 在 Windows 上通过 DPAPI 加密存储、在 Linux 上自动设为 `0600` 权限；Anthropic Messages 协议默认启用 Prompt Caching（`DIVE_ANTHROPIC_CACHE=0` 可关闭）。

配置文件路径如下：

- Windows：`%LOCALAPPDATA%\KV-Dive.settings.json`
- Linux：`~/.config/kv-dive/settings.json`
- 任意平台：设置 `KVDIVE_SETTINGS` 可以覆盖默认路径。

## 四、验收运行环境

在尝试语音或桌面操作前，先运行结构化体检：

```bash
./target/release/kv-dive doctor --json
./target/release/kv-dive --dump-config
```

体检会检查显示后端、权限、模型端点与视觉能力、语音资产、追踪和可选慢脑配置。没有本地语音资产时仍然可以使用文字模式。Linux 桌面会话必须能够访问 X11 显示。

## 五、选择运行模式

```bash
# 终端与悬浮窗交互聊天
./target/release/kv-dive --chat

# 执行一条桌面任务并输出 JSON 结果
./target/release/kv-dive --run "列出当前打开的窗口" --warm

# 安装语音资产后启动全双工语音模式
DIVE_AUDIO_DIR="$PWD/audio" ./target/release/kv-dive --mic

# 为外部 Agent 提供 stdio MCP Server
./target/release/kv-dive --mcp
```

Windows 请把可执行文件替换为 `KV-Dive.cmd` 或 `target\release\kv-dive.exe`。如果只需要终端模式，可以加 `--headless` 关闭悬浮窗。

## 六、继续阅读

- 在[配置参考](configuration.md)中调整端点、语音、安全和慢脑参数。
- 在[架构说明](../architecture.zh-CN.md)中了解 crate 边界与三层规划器。
- 按[部署手册](../deployment.zh-CN.md)完成平台专用部署。
- 参考项目 [README](../../README.zh-CN.md) 中的示例，把 `kv-dive --mcp` 注册到 MCP 客户端。
