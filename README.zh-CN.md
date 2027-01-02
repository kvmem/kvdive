<div align="center">

<img src="docs/assets/hero-banner.svg" alt="KV-Dive — 纯 Rust 本地全双工语音与 MCP 桌面智能体" width="100%" />

<br />

[![CI](https://github.com/kvmem/kvdive/actions/workflows/ci.yml/badge.svg)](https://github.com/kvmem/kvdive/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/kvmem/kvdive?color=10b981)](https://github.com/kvmem/kvdive/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-38bdf8.svg)](LICENSE)
[![Platforms](https://img.shields.io/badge/OS-Windows%2010%2F11%20%7C%20Linux%20X11%20%7C%20macOS%20ARM64-6366f1)](#30-秒快速上手)
[![MCP](https://img.shields.io/badge/MCP-18%20个桌面工具-a855f7)](#1-三行安装给-claude-code--codex-装上桌面手脚mcp)

<h3>用语音、文字、工作流或 MCP 操控你的 Windows / Linux / macOS 电脑——<br/>配合 KVMem 快 3.88×、执行中随时 0 ms 改口打断、本地与零 GPU 云端皆可即用。</h3>

<p>
  <a href="README.md">English</a> &nbsp;·&nbsp;
  <strong>简体中文</strong> &nbsp;·&nbsp;
  <a href="https://kvmem.github.io/kvdive/">交互式展示页</a> &nbsp;·&nbsp;
  <a href="docs/performance-tuning.md">硬件性能调优矩阵</a> &nbsp;·&nbsp;
  <a href="docs/deployment.zh-CN.md">部署手册</a> &nbsp;·&nbsp;
  <a href="docs/architecture.zh-CN.md">架构设计</a>
</p>

</div>

---

## 79 秒一镜到底实录（1× 原速，无剪辑）

单张本地 RTX 4090（`Qwen4-35B-A3B`）连续操作 **4 个真实软件**，全程 **1.0× 原速、零假网页**，可见 48 px 实体鼠标与右上角毛玻璃 HUD：

<p align="center">
  <img src="docs/assets/demos/00_full_day_workflow_1x.gif" alt="79 秒一镜到底 1x 原速实录：Chrome 看发版、Impress 0ms 改口、单卡并行写 SVG 报告与改财务表、Excalidraw 高危拦截" width="100%" />
</p>

1. **`00:00` 浏览真实网页（Chrome）** — 打开 `github.com/kvmem/kvdive/releases` 并滚动查看发版说明（`3.1 s`）。
2. **`00:04` 改 PPT + `0 ms` 中途改口（LibreOffice Impress）** — 改完 `3. Shipped` 后半路插话，系统 `0 ms` 转向保住已完成修改、不碰卡片 1/2，更新 `Status: Ready for v0.2.1` 并保存（`10.6 s`）。
3. **`00:16` 派发后台分析报告** — 将 3 份 CSV 与纪要交给后台慢脑生成暗色 SVG 晨会报告（`1.3 s` 派发）。
4. **`00:19` 单卡并行改财务表（LibreOffice Calc）** — 不等后台完，直接写 8 部门 `=SUM` 与环比公式（`15,900`、`18,150`、`+14.2%`）并保存（`16.7 s`、`kv=96%`，HUD 显示后台自动让路）。
5. **`00:52` 打开成品报告（Chrome）** — 新开标签加载 `Morning_Briefing.html`，呈现 KPI 卡片、超支告警和 SVG 柱状图（`8.8 s`）。
6. **`01:05` 高危点击视觉拦截（Excalidraw）** — 点击「重置画布」前当场冻结，高亮橙红风险框并弹出确认卡，鼠标点「取消」零丢失（`10.9 s`）。

---

## 复杂桌面操控 + HUD 2.0 实录（20.1 秒，1× 原速）

**20.1 秒原速一镜连贯完成 3 个高难度场景**——无 DOM 提示纯画布连线、看板右键菜单，以及支持鼠标穿透的全新 HUD 2.0：

<p align="center">
  <img src="docs/assets/demos/06_phase3_complex_hud2_1x.gif" alt="20.1 秒 1x 原速实录：HUD 2.0 鼠标穿透 S05、纯画布节点连线 V05、看板拖拽与右键菜单 V06" width="100%" />
</p>

- **右上角 HUD 2.0 鼠标穿透（`S05`）** — 悬浮窗实时显示麦克风电平条与 KV 复用率徽章，同时点击可直接穿透操作下方控件、不抢焦点。
- **纯画布节点连线（`V05`）** — 在无控件树的纯像素画布上精准落点、拖拽节点并连线。
- **看板拖拽与右键菜单（`V06`）** — 跨列拖拽卡片并连续操作原生右键上下文菜单。

---

## 为什么选择 KV-Dive？

- **快到适合日用**：原生抓屏（Windows `DXGI` / Linux `XDamage + MIT-SHM`）配合 [KVMem](https://github.com/kvmem/kvmem) 前缀复用实测提速 **3.88×**（KV 命中 `96–99%`）。可选流式 **Fast-DSL** 快车道（`--fast-dsl`）在纯像素画布上做到 **`1.3–1.6 秒/步`**（`V01..V08` 拿下 **`8/8 = 100%`、盲测 `3/3`**，中位耗时比 JSON 快 **`-63.3%`**、TTFA 快 **`-59.3%`**）；同时零显卡直连 Claude（自动挂 `<=3` 个 Prompt Cache 断点）、OpenAI、百炼、DeepSeek、OpenRouter、Ollama、vLLM 与 `llama-server`。
- **随时 `0 ms` 急停改口 + 听懂电脑声音与桌面视觉记忆**：干到一半随时喊停或改要求，手碰鼠标即刻接管。可选 **系统音频回环**（`--system-audio` / `--system-audio-probe`，支持 Windows WASAPI 与 Linux Pulse/PipeWire）零显存实时转写网页、会议和视频语音；**桌面视觉记忆**（`recall_screen`）可按时间/标题回查历史画面（自动跳过密码与无痕窗）；**零点击屏幕圈注**（`highlight_screen`）只框选不点击（只读模式可用）；Linux 端即使拖拽中被 `SIGKILL` 强杀也能 `4.2 ms` 释放按键。
- **HUD 2.0、多端点热切与鲁棒语音链路**：鼠标穿透悬浮窗内置 60 秒 3 步新手引导、用户自配常用端点一键热切（Win DPAPI / Unix `0600` 保护）、本机个人习惯、工作流与撤销面板、3 秒安全测麦与说错秒改、自适应停顿 VAD 与上下文 ASR 纠错、原生 `MiniCPM-o 5.5` 全双工 WebSocket 模式（`--omni-duplex`），支持可插拔 ASR（`sensevoice` / `qwen3` / `openai-audio` / `omni-chat`）。
- **声明式工作流、文件回滚、精细安全策略与优雅人工交接**：内置 **10 个**开箱即用工作流并支持在 HUD 2.0 一键将上次任务存为可复用工作流（`kv-dive routine`）；每次覆盖写自动落 SHA-256 备份快照（`kv-dive undo`）并实时呈现脱敏审计时间轴（`kv-dive audit`）；支持只读模式、可写目录白名单与抓取域名黑白名单（`DIVE_READ_ONLY` / `DIVE_WRITABLE_ROOTS` / `DIVE_ALLOWED_DOMAINS` / `DIVE_BLOCKED_DOMAINS`）；`kv-dive update --check` 一键查新版本；遇验证码/2FA/支付确认通过 `request_human_help` 礼貌交接，绝不硬绕。
- **单卡双脑并行 + 硬安全门禁**：可插拔后台慢脑（Claude Code / Codex / OpenCode / 通用 CLI）通过让路代理与前台共享单卡；高危操作弹出不可自批准的物理确认卡（`DIVE_CONFIRM_GATE=1`）。

---

## 30 秒快速上手

**无需本地大显卡或语音包**，直接接云端 API 或本地服务即可在 **Windows 10/11 (x64)**、**Linux X11 (x64)** 与 **macOS (Apple Silicon)** 上跑起来。

### 1. 三行安装：给 Claude Code / Codex 装上桌面手脚（MCP）

```bash
kv-dive init --preset deepseek --yes                   # 11 种预设：kvmem / deepseek / gemini / zhipu / dashscope / openai / anthropic / openrouter / ollama / llama-server / minicpm-o
kv-dive mcp-config --client claude-code --install      # 也支持 codex / antigravity / opencode / cursor / windsurf（自动留 .bak 备份，可先加 --dry-run 预览）
kv-dive doctor
```

仓库内置 3 套可复现的跨 Agent MCP 实战范例（[`examples/mcp-playbooks/`](examples/mcp-playbooks/README.md)：前端改代码+真浏览器点测、科研 CSV+SVG 图表视觉核验、跨网页与本地表格对账，均附确定性 `verify.py`）。

<details>
<summary>查看手动 MCP JSON 配置、全部 18 个桌面工具与支持的模型协议</summary>

```json
{
  "mcpServers": {
    "kv-dive": {
      "command": "/path/to/kv-dive",
      "args": ["--mcp"],
      "env": {
        "KVMEM_URL": "https://api.deepseek.com",
        "KVMEM_MODEL": "deepseek-chat",
        "DIVE_CONFIRM_GATE": "1"
      }
    }
  }
}
```

- **高层任务**：`desktop_do` · **窗口与感知**：`list_windows`、`inspect_window`、`act_control`、`screenshot`、`overlay_annotate`
- **键鼠、画布与文件**：`click_point`、`drag_point`、`draw_path`、`send_keys`、`paste_text`、`scroll`、`window_action`、`launch_app`、`open_file`
- **安全与会话**：`session_status`、`session_stop`、`session_resume`
- **协议（`DIVE_API_MODE`）**：`openai_compatible`（KVMem / `llama-server` / vLLM / DeepSeek / Gemini / 智谱 / 百炼 / OpenRouter）、`openai_responses`（OpenAI）、`anthropic_messages`（Claude，自动 `<=3` 缓存断点）。

</details>

### 2. Windows / Linux / macOS 一行安装与启动

**Windows 10 / 11 (x64)** — 支持 WinGet、Scoop 或 [GitHub Releases](https://github.com/kvmem/kvdive/releases) 一键安装：

```powershell
winget install --id KVMem.KVDive -e                                                             # 或: scoop install https://raw.githubusercontent.com/kvmem/kvdive/main/packaging/scoop/kv-dive.json
# 或一键下载并就地升级：powershell -NoProfile -ExecutionPolicy Bypass -File scripts\install-win.ps1 -Preset deepseek -UseMirror
kv-dive init --preset deepseek --yes && kv-dive doctor && kv-dive --mic
```

**Linux (X11 x64)** — 支持一键脚本、`.deb`、`AppImage`、压缩包或 `cargo build --release`（无需任何 C `-dev` 头文件）：

```bash
bash scripts/install-linux.sh --preset deepseek --mirror
kv-dive doctor && kv-dive --mic                         # 终端对话模式：kv-dive --chat
```

**macOS (Apple Silicon ARM64)** — 预编译原生 CoreGraphics / AXUIElement / MCP 二进制，支持一行脚本或 Homebrew：

```bash
curl -fsSL https://raw.githubusercontent.com/kvmem/kvdive/main/scripts/install-macos.sh | bash
# 或用 Homebrew：brew install --formula https://raw.githubusercontent.com/kvmem/kvdive/main/packaging/homebrew/kv-dive.rb
kv-dive init --preset deepseek --yes && kv-dive mcp-config --client claude-code --install && kv-dive doctor
```

### 3. 声明式工作流、文件撤销、审计、版本检查与脱敏诊断

```bash
kv-dive routine list && kv-dive routine run morning-briefing   # 列出并运行 10 个内置及 HUD 保存的参数化流程
kv-dive undo --list && kv-dive undo --dry-run                  # 安全预览并恢复编辑前工作区快照
kv-dive audit --tail 20                                        # 查看最近 20 条脱敏操作审计记录
kv-dive update --check                                         # 检查 GitHub 最新版并输出当前系统升级命令
kv-dive bugreport                                              # 生成可直接贴进 GitHub Issue 的脱敏诊断报告
```

| 快捷键 | 作用 |
|---|---|
| `Alt+Space` | 呼出或收起 Spotlight 快捷指令栏 |
| 按住 `右 Ctrl` / 轻按 `Alt+V` | 全局按住说话 / 开关免按键连续语音会话（内置回声消除 AEC） |
| `Alt+Shift+S` | 紧急停止（`< 1 ms` 刹停）——执行中直接动鼠标或滚轮即可立刻接管 |

---

## 为什么这么快：`3.88×` 分屏实测与跨平台评测快照

同一张 RTX 4090、同一个 `Qwen4-35B-A3B`、同一份 8 部门财务表：右侧开启 KVMem（`97%` KV 命中）**`14.5 s`** 完工，左侧无缓存冷算（`0%` 命中）需 **`56.1 s`**：

<p align="center">
  <img src="docs/assets/demos/04_split_kvmem_speedup_1x.gif" alt="1x 原速左右分屏：无 KV 复用 56.1s vs KV-Dive + KVMem 14.5s（快 3.88 倍）" width="100%" />
</p>

### 跨平台实测快照（`kverr=0`，`orphans=0`）

| 平台与显卡档位 | 模型与配置 | 实测结果 |
|---|---|---|
| **Linux · RTX 4070 Ti SUPER 16 GB** | `Qwen4-35B-A3B` · KVMem | 标准题 **`28/28`（`100%`）** · 口语脏输入 **`38/39`（`97.4%`）** |
| **Linux · RTX 4090 24 GB（Phase 3 复杂题）** | `Qwen4-35B-A3B` · KVMem | **`15/18`**（`web 4/4` 耗时 `50.4 s` / `1.05 s/步`，`complex 5/6`，`visual 3/4`，`safety 3/4`） |
| **Windows 11 · RTX 5060 8 GB（真实日用 15 题）** | `Qwen4-35B-A3B` · Hybrid Daily | **`10/15`（`66.7%`，峰值 `12/15 = 80.0%`）**（`v0.7.0`：公网网页 `6/7`、步均 **`3.86 s/步`**、KV 复用 **`97.8%`**、`0` 超时、`0` UIA 重启） |
| **Windows 11 · RTX 5060 8 GB（纯画布视觉 `V01..V08`）** | `Qwen4-35B-A3B` · `--fast-dsl` | **`8/8`（`100%`，Dev `5/5`，盲测 `3/3`）** 对比 JSON `4/8` —— 中位 **`34.7 s`（`-63.3%`）**、总耗时 **`-52.1%`**、TTFA **`3.33 s`（`-59.3%`）**、token **`-56.2%`**、KV **`94.4%`** |
| **Windows 11 · RTX 5060 8 GB（全量基线 + 语音）** | `Qwen4-35B-A3B` + SenseVoice | **`25/29`（`86.2%`）**（`safety+windows 8/8`，`research 9/9`）· 本地双语语音实体准确率 **`84.6%`**（CER `5.2%`） |
| **三端固定门禁（Linux · Win11 · macOS ARM64）** | Phase 4 + L2 耐力 + L3 首 5 分钟 | Phase 4 **`70/70`（`100%`）** · 20 轮连续耐力+撤销 **`60/60`（`100%`）** · 陌生上手 **`24/24`（`6.7–10.0 s`）** |
| **1× 分屏财务表（RTX 4090）** | KVMem 协同 vs 无状态冷重算 | **`14.5 s`**（`97%` 命中）vs `56.1 s`（`0%` 命中）—— **快 `3.88×`** |
| **原生抓屏与故障保护** | Win11 3.2K `DXGI` · Linux `SIGKILL` | **`33.0 ms`** 抓屏（独显 `0 MiB` 增量，对比 GDI `84.1 ms`）· **`< 1 ms`** 急停 · **`4.2 ms`** 释键 |

完整 0 GB 云端 / 8 GB / 16 GB / 24 GB 调优参数、Issue #17 分层路由实测 A/B（`LOW=0/HIGH=384` 快 `-14.7%`）及上游 `kvmem/kvmem` 协同开关（`#595`–`#601`）详见 **[docs/performance-tuning.md](docs/performance-tuning.md)**。

**坦诚说明当前边界**：原生 **macOS** 后端 MVP 已随 `#62` 合入（原生 AppKit 悬浮窗进度跟踪见 [Issue #41](https://github.com/kvmem/kvdive/issues/41)）；Linux 当前仅支持 **X11**（Wayland 待适配）；80 步以上纯像素游戏仍受模型空间记忆限制（`2/5`）。可复现评测脚本见 [benchmarks/README.md](benchmarks/README.md)。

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
  User["语音 / Spotlight / Routines / MCP"] --> Core["kv-core (Rust)<br/>规划器 · 分层路由 · 安全策略 · 快照回滚审计 · 18 个 MCP 工具"]
  Core --> OS["原生系统后端<br/>Win11 (DXGI · UIA · WebView2) · Linux (XDamage · AT-SPI2 · WebKit2) · macOS (CG · AX · HUD)"]
  Core --> LLM["任意多模态模型<br/>本地 KVMem (全双工协同) · llama-server · vLLM · 云端 API"]
```

<details>
<summary><strong>常用环境变量速查（含分层路由与语音管线参数）</strong></summary>

完整配置见 [docs/zh-CN/configuration.md](docs/zh-CN/configuration.md)、[docs/performance-tuning.md](docs/performance-tuning.md) 与 [KV-Dive.settings.example.json](KV-Dive.settings.example.json)。

| 环境变量 | 默认值 | 说明 |
|---|---|---|
| `KVMEM_URL` / `KVMEM_MODEL` | `http://127.0.0.1:18200` / `qwen4-35b-a3b` | 模型地址与模型 ID |
| `DIVE_API_MODE` / `KVMEM_API_KEY` | `openai_compatible` / _(空)_ | 接口协议与密钥 |
| `DIVE_CONFIRM_GATE` | `0` | 设为 `1` 开启高危点击物理确认弹窗 |
| `DIVE_READ_ONLY` / `DIVE_WRITABLE_ROOTS` | `0` / _(空)_ | 开启只读沙箱（`1` 拦截写入/Shell/Worker）或限制仅允许写入指定目录 |
| `DIVE_ALLOWED_DOMAINS` / `DIVE_BLOCKED_DOMAINS` | _(空)_ | 逗号分隔的 `fetch_url` 允许/拦截域名列表 |
| `DIVE_TIERED_THINKING` / `DIVE_FAST_MODEL` | `0` / _(空)_ | 可选自适应思考预算（`LOW`/`HIGH`）或双端点快慢路由（#17） |
| `DIVE_VAD_SILENCE_MS` / `DIVE_ASR_REPAIR` | `750` / `1` | 自适应停顿 VAD 阈值与上下文 ASR 纠错 |
| `DIVE_ASR_BACKEND` | `sensevoice` | 可插拔 ASR（本地 `sensevoice`、`openai-audio` Whisper/Groq、`omni-chat`） |
| `DIVE_SYSTEM_AUDIO` | `0` | 设为 `1`（或 `--system-audio`）开启系统扬声器回环转写（可用 `--system-audio-probe 6` 自检） |
| `DIVE_FAST_DSL` / `DIVE_FAST_DSL_GRAMMAR` | `off` / `0` | 流式 Action DSL 快车道（`auto` \| `force`）及面向 `llama.cpp` 的可选 GBNF 文法约束 |
| `DIVE_SCREEN_MEMORY` | `1` | 有界本地视觉记忆开关，供只读 `recall_screen` 回查（设 `0` 关闭，自动跳过密码与无痕窗） |
| `KVDIVE_WORKER_CMD` / `DIVE_ASYNC_WORKER` | _(空)_ / `1` | 外部后台慢脑 CLI 及单卡让路并行 |

</details>

---

## 文档、路线图与协议

- **文档**：[交互式展示页](https://kvmem.github.io/kvdive/) · [硬件性能调优矩阵](docs/performance-tuning.md) · [端到端部署手册](docs/deployment.zh-CN.md) · [配置参考](docs/zh-CN/configuration.md) · [架构设计](docs/architecture.zh-CN.md) · [KVMem 全双工协议](docs/protocol/kvmem-duplex.zh-CN.md) · [评测基准](benchmarks/README.md) · [安全说明](SECURITY.md)
- **社区与路线图**：[GitHub Discussions](https://github.com/kvmem/kvdive/discussions) · [v0.3.0 公开路线图 (Issue #42)](https://github.com/kvmem/kvdive/issues/42) · [macOS 延后跟踪 (Issue #41)](https://github.com/kvmem/kvdive/issues/41) · [更新日志](CHANGELOG.md) · [贡献指南](CONTRIBUTING.md) · [行为准则](CODE_OF_CONDUCT.md)
- **开源协议**：[MIT](LICENSE)（第三方组件与可选本地语音模型许可见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)）。
