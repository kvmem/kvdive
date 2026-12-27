# KV-Dive 架构

[English](architecture.md) | 简体中文 | [文档首页](README.zh-CN.md)

KV-Dive 通过严格的单向边界组织代码，让操作系统自动化、语音输入、模型传输、悬浮窗、MCP 集成和评测可以分别演进。英文页面保留完整模块清单，本页提供中文架构概览。

## crate 依赖关系

```mermaid
graph TD
    CLI["kv-dive<br/>clap CLI · init/doctor · Voice · Chat · MCP"] --> CORE["kv-core<br/>Runtime · Planner · Grounding · HUD · MCP"]
    CLI --> AUDIO["kv-audio<br/>cpal/parec · VAD · ASR · Chimes"]
    CLI --> WIN["kv-win<br/>Win32 · COM · UIA · GDI · WebView2"]
    CLI --> LINUX["kv-linux<br/>X11/XTest · MIT-SHM · AT-SPI2"]
    CLI --> CLIENT["kv-client<br/>LLM transport · KVMem Duplex v2"]
    CORE --> CLIENT
    WIN --> CORE
    LINUX --> CORE
```

| crate | 职责 | 平台相关 |
| --- | --- | --- |
| `kv-client` | 统一 OpenAI 兼容、OpenAI Responses、Anthropic Messages 和 KVMem 全双工协议。 | 否 |
| `kv-core` | 运行时、规划器、视觉定位、会话记忆、安全门禁、悬浮窗事件和 16 工具 MCP Server。 | 否 |
| `kv-win` | Win32、COM/UIA、缩放后的 GDI 截屏、`SendInput`、WebView2 HUD 和托盘。 | Windows |
| `kv-linux` | 纯 Rust X11/XTest、MIT-SHM/XComposite、AT-SPI2、输入回收器、`flock` 和 HUD。 | Linux X11 |
| `kv-audio` | 16 kHz 采集、Silero VAD、SenseVoice-Small 或 Qwen3-ASR 和提示音。 | 跨平台 |
| `kv-dive` | 薄 CLI 包装层，提供 `init`、`doctor`、语音、聊天、MCP 与评测模式。 | 跨平台 |

## 三层执行流水线

1. **快速路由器 `planner::fast`** 处理取消、澄清、剪贴板、窗口生命周期、应用启动、文件夹事务和弹窗清理等单次动作。
2. **紧凑控制循环 `planner::loop_engine`** 把 UIA 或 AT-SPI2 树投影为紧凑的二维坐标，维护 `before -> after` 执行账本，通过轻量帧差与 UIA 差异确认状态变化，在无障碍信息不足时升级到视觉点定位。
3. **通用桌面智能体 `planner::agent`** 处理跨窗口、纯视觉 `<canvas>` 和开放式任务，支持视觉帧窗口、视觉标注、移动目标重定位、跨轮 `SessionMemory`、受保护的工作区 I/O，以及可选的异步慢脑 worker。

## 代码边界

- `crates/` 只放生产 Rust workspace。
- `integrations/` 放跨仓库协议适配器和开发辅助工具，KVMem 服务端实现位于上游仓库。
- `benchmarks/` 放可复现评测套件与确定性 fixture，运行结果写入被 Git 忽略的 `benchmarks/results/`。
- `docs/` 放长期有效的架构、协议、部署和发布资料，不放带日期的临时日志。
- `scripts/` 放端到端验证、远程麦克风转发和发布打包入口。

要查看完整模块列表、环境变量和协议细节，请继续阅读英文[架构参考](architecture.md)与[KVMem 全双工协议](protocol/kvmem-duplex.md)。
