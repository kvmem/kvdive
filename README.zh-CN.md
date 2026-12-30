<div align="center">

<img src="docs/assets/hero-banner.svg" alt="KV-Dive — 纯 Rust 本地全双工语音与 MCP 桌面智能体" width="100%" />

<br />

[![CI](https://github.com/kvmem/kvdive/actions/workflows/ci.yml/badge.svg)](https://github.com/kvmem/kvdive/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/kvmem/kvdive?color=10b981)](https://github.com/kvmem/kvdive/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-38bdf8.svg)](LICENSE)
[![Platforms](https://img.shields.io/badge/OS-Windows%2010%2F11%20%7C%20Linux%20X11-6366f1)](#30-秒快速上手)
[![MCP](https://img.shields.io/badge/MCP-16%20个桌面工具-a855f7)](#1-三行配置给-claude-code--codex-装上桌面手脚mcp)

<h3>用语音、文字或 MCP 操控你的 Windows / Linux 电脑——<br/>响应接近实时、执行中随时 0 ms 改口打断、支持单卡本地运行。</h3>

<p>
  <a href="README.md">English</a> &nbsp;·&nbsp;
  <strong>简体中文</strong> &nbsp;·&nbsp;
  <a href="https://kvmem.github.io/kvdive/">交互式展示页</a> &nbsp;·&nbsp;
  <a href="docs/deployment.zh-CN.md">部署手册</a> &nbsp;·&nbsp;
  <a href="docs/architecture.zh-CN.md">架构设计</a>
</p>

</div>

---

## 79 秒一镜到底实录（1× 原速，无剪辑）

下面是一段在单张本地 RTX 4090（`Qwen4-35B-A3B`）上录制的完整日常工作流：**同一桌面连续操作 4 个真实软件、全程 1.0× 无加速、零假网页**，可见 48 px 实体鼠标与右上角毛玻璃 HUD：

<p align="center">
  <img src="docs/assets/demos/00_full_day_workflow_1x.gif" alt="79 秒一镜到底 1x 原速实录：Chrome 看发版、Impress 0ms 改口、单卡并行写 SVG 报告与改财务表、Excalidraw 高危拦截" width="100%" />
</p>

**79 秒里连续做了什么：**

1. **`00:00` 浏览真实网页（Chrome）** — 打开 `github.com/kvmem/kvdive/releases` 并滚动查看发版说明（`3.1 s`）。
2. **`00:04` 改 PPT + 执行中 `0 ms` 中途改口（LibreOffice Impress）** — 刚把 `3. Pending` 改成 `3. Shipped`，半路插话改需求；系统 **`0 ms`** 转向，保住 `3. Shipped` 且不碰卡片 1/2，把副标题改为 `Status: Ready for v0.2.1` 并保存（`10.6 s`）。
3. **`00:16` 派发后台分析报告** — 把工作区 3 份 CSV 与会议纪要交给后台慢脑，离线生成带 SVG 柱状图的暗色晨会报告（`1.3 s` 派发）。
4. **`00:19` 单卡真并行改财务表（LibreOffice Calc）** — 不等后台完，直接切到 8 部门财务表改 `C2`/`C5`、写 `=SUM` 与环比增长公式（`15,900`、`18,150`、`+14.2%`）并保存（`16.7 s`、`kv=96%`，右上角 HUD 实时显示橙色「正在避让前台操作」）。
5. **`00:52` 打开后台成品报告（Chrome）** — 自动切回 Chrome 新开标签，打开刚生成的 `Morning_Briefing.html`，展示 KPI 卡片、3 个红色超支警报和 8 部门 SVG 柱状图（`8.8 s`）。
6. **`01:05` 高危操作视觉拦截（Excalidraw）** — 切回白板标签尝试点「重置画布」，点击前当场冻结，按钮亮起橙红风险框并弹出毛玻璃确认卡片，鼠标移去点「取消」零丢失（`10.9 s`）。

---

## 为什么做 KV-Dive？

大多数桌面智能体用起来总卡在四件事上：每截一次图卡几秒、跑长任务时电脑锁死、做错了拦不住、误点高危按钮容易出事。KV-Dive 用一个原生 Rust 单文件把这四件事一起解了：

- **快到适合日用**：Windows 用原生 `DXGI`、Linux 用 `XDamage + MIT-SHM` 取代盲等截屏，再配合 [KVMem](https://github.com/kvmem/kvmem) 复用 KV Cache，多步操作实测快 **3.88×**；同时也开箱即用 OpenAI、Claude、DeepSeek、百炼、Ollama、vLLM 和 `llama-server`。
- **随时 `0 ms` 急停或改口**：干到一半喊「停」或直接提新要求，立刻保住已完成进度原地转向；手一动鼠标马上把控制权还给你。
- **单卡双脑真并行**：多文件分析、画图报告、写脚本交给后台慢脑，前台鼠标通过内置让路代理照样流畅干活。
- **默认自带硬安全边界**：删档、清空、外发前弹出橙红高亮框和确认卡，程序自身的模拟点击无法自批准；Linux 端即使拖拽中途被 `SIGKILL` 强杀，也能在 `4.2 ms` 内释放卡死按键。

---

## 30 秒快速上手

**直接接云端 API 就能跑起来**（本地大显卡和本地语音包都是可选项），按习惯任选一种：

### 1. 三行配置给 Claude Code / Codex 装上桌面手脚（MCP）

去 [GitHub Releases](https://github.com/kvmem/kvdive/releases) 下载单二进制（或 `cargo build --release`），可直接运行 `kv-dive mcp-config --client claude-code` 生成命令，或写入 MCP 配置：

```json
{
  "mcpServers": {
    "kv-dive": {
      "command": "/path/to/kv-dive",
      "args": ["--mcp"],
      "env": {
        "KVMEM_URL": "https://dashscope.aliyuncs.com/compatible-mode",
        "KVMEM_MODEL": "qwen-vl-max",
        "KVMEM_API_KEY": "sk-你的密钥",
        "DIVE_CONFIRM_GATE": "1"
      }
    }
  }
}
```

<details>
<summary>查看全部 16 个 MCP 工具与支持的模型协议</summary>

- **高层任务**：`desktop_do`
- **窗口与感知**：`list_windows`、`inspect_window`、`act_control`、`screenshot`、`overlay_annotate`
- **键鼠与窗口**：`click_point`、`drag_point`、`send_keys`、`paste_text`、`scroll`、`window_action`、`launch_app`
- **安全与会话**：`session_status`、`session_stop`、`session_resume`

用 `DIVE_API_MODE` 切换协议：`openai_compatible`（默认：KVMem / `llama-server` / vLLM / 百炼 / DeepSeek / OpenRouter）、`openai_responses`（OpenAI 官方）、`anthropic_messages`（Claude 官方）。

</details>

### 2. 作为日常桌面助手运行（Windows & Linux）

**Windows 10 / 11 (x64)** — 解压发布包，在 PowerShell 运行：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\setup-win.ps1 -Preset dashscope -UseMirror   # 或加 -SkipVoice 跳过语音包
.\KV-Dive.cmd doctor
.\KV-Dive.cmd --mic     # 启动毛玻璃悬浮窗与 Alt+Space 快捷栏（无语音包自动退化为文字模式）
```

**Linux (X11 x64)** — 解压发布包或 `cargo build --release`（无需任何 C `-dev` 头文件）：

```bash
./kv-dive init --preset dashscope --yes               # 直接跑 `./kv-dive init` 可交互选择 8 种云端/本地预设
./kv-dive doctor
./kv-dive --mic                                       # 终端交互对话可用 ./kv-dive --chat
```

### 日常 4 个快捷键

| 快捷键 | 作用 |
|---|---|
| `Alt+Space` | 呼出或收起 Spotlight 快捷指令栏 |
| 按住 `右 Ctrl` | 全局按住说话（待命态也随时可用） |
| 轻按 `Alt+V` | 开启/退出免按键连续语音会话（内置扬声器回声消除 AEC） |
| `Alt+Shift+S` | 紧急停止（`< 1 ms` 刹停）——执行中直接动鼠标或滚轮也能立刻接管 |

---

## 为什么这么快：同机同模型 `3.88×` 分屏实测（1× 原速）

同一张 RTX 4090、同一个 `Qwen4-35B-A3B` 模型、同一份 8 部门财务表任务。右侧开启 KVMem 协同（`97%` KV 命中）**`14.5 s`** 精确完工，左侧无缓存冷重算（`0%` 命中）跑了 **`56.1 s`**：

<p align="center">
  <img src="docs/assets/demos/04_split_kvmem_speedup_1x.gif" alt="1x 原速左右分屏：无 KV 复用 56.1s vs KV-Dive + KVMem 14.5s（快 3.88 倍）" width="100%" />
</p>

### 关键实测数字

| 实测项 | 基线 | KV-Dive |
|---|---:|---:|
| **8 部门财务表（RTX 4090，1× 分屏）** | 56.1 s（`0%` 命中） | **14.5 s**（`97%` 命中，**快 3.88×**） |
| **Windows 11 3.2K 抓屏（`DXGI` vs `GDI`）** | 84.1 ms | **33.0 ms**（独显 `0 MiB` 增量） |
| **说话期间网页投机预填** | 1,333 ms 冷算 | **153 ms**（首动 **快 8.72×**） |
| **Linux 6 套件 51 题真机评测（含 9 题未见措辞）** | 46/51（`v0.1.0`） | **48/51（94.1%）** · 未见措辞 **9/9（100%）** |
| **执行中急停 & `SIGKILL` 强杀释键** | 需干等 / 卡键 | **`< 1 ms` 急停** · **`4.2 ms` 释键** |

**坦诚说明当前边界**：原生 **macOS** 后端正在 [Issue #41](https://github.com/kvmem/kvdive/issues/41) 推进；Linux 目前仅支持 **X11**（Wayland 待适配）；80 步以上纯像素游戏仍受模型空间记忆限制（`2/5`）。完整 14 套评测脚本见 [benchmarks/README.md](benchmarks/README.md)。

<details>
<summary><strong>展开查看另外 4 条单场景 1× 实录（单卡双脑、4 节点架构图、0ms 改口、高危拦截）</strong></summary>

<br />

<table>
  <tr>
    <td width="50%" valign="top">
      <strong>单卡快慢脑并行（改表格 + 写 SVG 报告）</strong><br />
      <sub>单张 4090 后台写报告、前台同步用鼠标算表。</sub><br /><br />
      <img src="docs/assets/demos/01_dual_brain_parallel_1x.gif" alt="单卡双脑并行：Calc 财务表 + SVG 报告" width="100%" />
    </td>
    <td width="50%" valign="top">
      <strong>真实 <code>excalidraw.com</code> 手绘 4 节点架构图</strong><br />
      <sub>28 步连续鼠标画框连箭头、双击居中填字（<code>29.6 s</code>）。</sub><br /><br />
      <img src="docs/assets/demos/02_excalidraw_4node_arch_1x.gif" alt="Excalidraw 手绘 4 节点架构图" width="100%" />
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <strong>真实 PPT 执行中 <code>0 ms</code> 改口转向</strong><br />
      <sub>半路改需求立刻保留进度原地切换（<code>14.2 s</code>）。</sub><br /><br />
      <img src="docs/assets/demos/03_impress_midflight_steer_1x.gif" alt="LibreOffice Impress 0ms 改口转向" width="100%" />
    </td>
    <td width="50%" valign="top">
      <strong>高危点击视觉拦截（<code>DIVE_CONFIRM_GATE=1</code>）</strong><br />
      <sub>橙红框 + 毛玻璃确认卡拦住「重置画布」（<code>6.9 s</code>）。</sub><br /><br />
      <img src="docs/assets/demos/05_safety_confirm_gate_1x.gif" alt="高危点击橙红框与确认卡拦截" width="100%" />
    </td>
  </tr>
</table>

</details>

---

## 工作原理

```mermaid
flowchart LR
  User["语音 / Spotlight / 终端 / MCP"] --> Core["kv-core (Rust)<br/>规划器 · 安全确认门 · 慢脑让路代理 · 16 个 MCP 工具"]
  Core --> OS["原生系统后端<br/>Win11 (DXGI · UIA · WebView2) · Linux (XDamage · AT-SPI2 · WebKit2)"]
  Core --> LLM["任意多模态模型<br/>本地 KVMem (全双工协同) · llama-server · vLLM · 云端 API"]
```

<details>
<summary><strong>常用环境变量速查与 Qwen-Omni 语音直连说明</strong></summary>

完整配置见 [docs/zh-CN/configuration.md](docs/zh-CN/configuration.md) 与 [KV-Dive.settings.example.json](KV-Dive.settings.example.json)。

| 环境变量 | 默认值 | 说明 |
|---|---|---|
| `KVMEM_URL` / `KVMEM_MODEL` | `http://127.0.0.1:18200` / `qwen4-35b-a3b` | 模型地址与模型 ID |
| `DIVE_API_MODE` / `KVMEM_API_KEY` | `openai_compatible` / _(空)_ | 接口协议与密钥 |
| `DIVE_CONFIRM_GATE` | `0` | 设为 `1` 开启高危点击物理确认弹窗 |
| `DIVE_VOICE_MODE` / `DIVE_ECHO_SUPPRESS` | `session` / `aec` | 语音触发方式与外放回声消除 |
| `DIVE_THINK_MODE` / `DIVE_THINK_BUDGET` | `adaptive` / `256` | 实时思考模式（支持悬浮窗 `⚙` 热切换） |
| `KVDIVE_WORKER_CMD` / `DIVE_ASYNC_WORKER` | _(空)_ / `1` | 外部后台慢脑 CLI 及单卡让路并行 |
| `DIVE_OMNI` / `DIVE_OMNI_OUTPUT` | auto / `text` | 可选 Qwen-Omni 音频直连（`text+audio` 流式播报） |

</details>

---

## 文档、路线图与协议

- **文档**：[交互式展示页](https://kvmem.github.io/kvdive/) · [端到端部署手册](docs/deployment.zh-CN.md) · [配置参考](docs/zh-CN/configuration.md) · [架构设计](docs/architecture.zh-CN.md) · [KVMem 全双工协议](docs/protocol/kvmem-duplex.zh-CN.md) · [评测基准](benchmarks/README.md) · [安全说明](SECURITY.md)
- **社区与路线图**：[GitHub Discussions](https://github.com/kvmem/kvdive/discussions) · [v0.3.0 公开路线图 (Issue #42)](https://github.com/kvmem/kvdive/issues/42)（零 GPU 向导、可插拔慢脑、macOS MVP） · [更新日志](CHANGELOG.md) · [贡献指南](CONTRIBUTING.md) · [行为准则](CODE_OF_CONDUCT.md)
- **开源协议**：[MIT](LICENSE)（第三方组件与可选本地语音模型许可见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)）。
