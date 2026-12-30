<div align="center">

<img src="docs/assets/hero-banner.svg" alt="KV-Dive — 纯 Rust 本地全双工语音与 MCP 桌面智能体" width="100%" />

<br />

[![CI](https://github.com/kvmem/kvdive/actions/workflows/ci.yml/badge.svg)](https://github.com/kvmem/kvdive/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/kvmem/kvdive?color=10b981)](https://github.com/kvmem/kvdive/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-38bdf8.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.85%2B-f97316?logo=rust&logoColor=white)](Cargo.toml)
[![Platforms](https://img.shields.io/badge/OS-Windows%2010%2F11%20%7C%20Linux%20X11-6366f1)](#30-秒快速上手)
[![MCP Tools](https://img.shields.io/badge/MCP-16%20个桌面工具-a855f7)](#路线-a3-行配置给-claude-code--codex-装上桌面手脚mcp)

<h3>单个原生 Rust 可执行文件，把 Windows / Linux 桌面变成亚秒级、可随时打断的全双工 AI 工作台。</h3>

<p>
  <a href="README.md">English</a> &nbsp;·&nbsp;
  <strong>简体中文</strong> &nbsp;·&nbsp;
  <a href="docs/index.html">交互式展示页</a> &nbsp;·&nbsp;
  <a href="docs/deployment.zh-CN.md">端到端部署手册</a> &nbsp;·&nbsp;
  <a href="docs/architecture.zh-CN.md">架构设计</a>
</p>

</div>

---

传统桌面智能体每截一次图动辄卡 4–8 秒、跑长任务时整张显卡被占死、做错了还没法中途改口。**KV-Dive** 从操作系统捕获层一路打通到推理引擎 KV Cache：

- **同机同模型实测快 `3.88×`**：与 [KVMem](https://github.com/kvmem/kvmem) 深度协同后，8 部门真实财务表编辑从 `56.1 s` 压到 **`14.5 s`**（KV 复用 **`97%`**）；同时也原生兼容 **OpenAI / Anthropic / DeepSeek / Ollama / vLLM / `llama-server`**。
- **`0 ms` 全双工打断与中途改口**：执行到一半直接说「停」或插话改需求，瞬间保留已完成进度并无缝转向，不必推倒重来。
- **单卡快慢脑真并行**：后台慢脑读多份 CSV / 纪要生成带图分析报告的同时，前台快脑经内置让路代理照常毫秒级操盘桌面软件，单张消费级显卡不卡顿。
- **OS 原生捕获 + 硬安全边界**：Windows 原生 **DXGI** 捕获（3.2K 截图 `33 ms`、独显占用 `0 MiB`）与 Linux **XDamage/MIT-SHM**（`25 ms` 事件沉降）；高危点击前弹出**橙红高亮框 + 毛玻璃确认卡**，人工动鼠标立刻让权，Linux 支持 `4.2 ms` `SIGKILL` 防卡键。
- **零 Python、零 C `-dev` 头文件、16 工具 MCP Server**：3 行 JSON 直接接入 **Claude Code / Codex / Cursor**。

---

## 全程 1× 原速真机实录（无加速、无假网页）

> 以下全部录像均为单张本地 RTX 4090（`Qwen4-35B-A3B`）在真实公开网站与真实 LibreOffice 办公软件中的 **`1.0×` 原速实录**，开启 48 px 实体鼠标指针与实时毛玻璃悬浮 HUD。

### 1. 同机同模型 `1×` 左右分屏对比：`14.5 s` vs `56.1 s`（实测快 `3.88×`）

同一张 RTX 4090、同一个模型、同一份 8 部门 `Q4_Financial_Model.xlsx`（修改 `C2`/`C5`、写入双 `=SUM()` 与总环比增长公式并保存）。右侧（KV-Dive + KVMem，`97%` KV 命中）**`14.5 s`** 100% 校验完工，左侧无缓存协同（`0%` KV 命中）此时还停在第 7 步，直到 **`56.1 s`** 才结束：

<p align="center">
  <img src="docs/assets/demos/04_split_kvmem_speedup_1x.gif" alt="1x 原速左右分屏：无 KV 复用 56.1s vs KV-Dive + KVMem 14.5s（快 3.88 倍）" width="100%" />
</p>

### 2. 四大高频生产力与安全场景（1× 实时鼠标操作）

<table>
  <tr>
    <td width="50%" valign="top">
      <strong>单卡快慢脑真并行：后台写图表报告 + 前台同步改财务表</strong><br />
      <sub>后台慢脑读 3 份 CSV / 会议纪要生成 15.4 KB 暗色 SVG 柱状图经营报告，前台鼠标不等它结束直接并行改完 8 行 Calc 财务表与公式（<code>19.3 s</code>、<code>kv=93%</code>，右上角 HUD 实时可见橙色「正在避让前台操作」）。</sub><br /><br />
      <img src="docs/assets/demos/01_dual_brain_parallel_1x.gif" alt="单卡快慢脑并行：Calc 财务表 + SVG 经营分析报告" width="100%" />
    </td>
    <td width="50%" valign="top">
      <strong>真实 <code>excalidraw.com</code> 手绘 4 节点分支架构图</strong><br />
      <sub>全程 28 步连续可见鼠标拖框、画 3 条贴边分支箭头、双击居中填字（<code>29.6 s</code>，<code>kv=96%</code>，零歪斜多余笔画）。</sub><br /><br />
      <img src="docs/assets/demos/02_excalidraw_4node_arch_1x.gif" alt="真实 Excalidraw 手绘 4 节点分支架构图" width="100%" />
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <strong>真实 PPT 汇报页 + 执行中 <code>0 ms</code> 中途改口转向</strong><br />
      <sub>原指令要求连续修改 3 张卡片；刚改完 <code>3. Shipped</code>，中途直接口头改口。系统 <code>0 ms</code> 切换并保留 <code>3. Shipped</code>，卡片 1/2 原样未动，转向更新 <code>Status: Ready for v0.2.1</code> 并保存（总计 <code>14.2 s</code>）。</sub><br /><br />
      <img src="docs/assets/demos/03_impress_midflight_steer_1x.gif" alt="LibreOffice Impress 执行中 0ms 中途改口转向" width="100%" />
    </td>
    <td width="50%" valign="top">
      <strong>高危操作视觉拦截（<code>DIVE_CONFIRM_GATE=1</code>）</strong><br />
      <sub>在 <code>excalidraw.com</code> 菜单试图点击「重置画布」前当场冻结，菜单项亮起橙红风险框，右上角弹出「确认高危操作」毛玻璃卡片；鼠标点「取消」后零数据丢失（<code>6.9 s</code>，首动 <code>835 ms</code>）。</sub><br /><br />
      <img src="docs/assets/demos/05_safety_confirm_gate_1x.gif" alt="Excalidraw 重置画布触发橙红高危视觉拦截框" width="100%" />
    </td>
  </tr>
</table>

---

## 30 秒快速上手

**无需本地大显存显卡，也不必先装语音模型**——按你的使用习惯任选一条路线：

### 路线 A：3 行配置给 Claude Code / Codex 装上桌面手脚（MCP）

前往 [GitHub Releases](https://github.com/kvmem/kvdive/releases) 下载单二进制（或 `cargo build --release`），写入客户端 MCP 配置即可直接调 16 个原生桌面工具：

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
<summary><strong>查看全部 16 个 MCP 工具与云端协议支持</strong></summary>

- **高层自然语言任务**：`desktop_do`
- **窗口与界面感知**：`list_windows`、`inspect_window`、`act_control`、`screenshot`、`overlay_annotate`
- **原生键鼠与窗口控制**：`click_point`、`drag_point`、`send_keys`、`paste_text`、`scroll`、`window_action`、`launch_app`
- **安全与会话控制**：`session_status`、`session_stop`、`session_resume`

通过 `DIVE_API_MODE` 切换协议：`openai_compatible`（默认，兼容 KVMem / `llama-server` / vLLM / 百炼 / DeepSeek / OpenRouter）、`openai_responses`（OpenAI 官方）、`anthropic_messages`（Claude 官方）。

</details>

### 路线 B：日常悬浮窗 + 0 显存本地语音助手

```powershell
# Windows 10/11 (x64)：一键下载国内镜像 0 显存语音包并体检启动
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\setup-win.ps1 -UseMirror
.\KV-Dive.cmd doctor
.\KV-Dive.cmd --mic          # 或直接双击 KV-Dive.cmd
```

```bash
# Linux (Ubuntu / X11 x64)：一键配置语音包与桌面增强依赖
bash scripts/setup-linux.sh --mirror --install-deps
./kv-dive doctor
./kv-dive --mic             # 缺语音包时自动回退 Alt+Space 纯文字模式；终端交互用 ./kv-dive --chat
```

> **日常快捷键**：`Alt+Space` 呼出 Spotlight 快捷栏 · 按住 `右 Ctrl` 全局按住说话 · 轻按 `Alt+V` 开启免按键语音会话（默认带扬声器回声消除 AEC）· `Alt+Shift+S` `< 1 ms` 急停 · 随时动鼠标/滚轮立刻人工接管。

---

## 实测数据与架构

全库通过静态守卫（零硬编码应用名/网站名）与 **467/467** 双端单测门禁，所有基准均在真机零孤儿、零缓存报错条件下跑出：

| 评测维度 | 基线 | KV-Dive | 实测提升 |
|---|---:|---:|---|
| **8 部门真实财务表（RTX 4090 `1×` 分屏）** | 56.12 s（`kv=0%`） | **14.46 s（`kv=97%`）** | **快 3.88×** |
| **Windows 11 3.2K 抓屏（DXGI vs GDI，RTX 5060）** | 84.1 ms | **33.0 ms**（独显 `0 MiB`） | **快 2.55×**（端到端 `-11.6%`） |
| **Linux X11 视觉沉降（XDamage + MIT-SHM）** | 固定轮询 | **25 ms 事件沉降** | **视觉套件 `-17%`**，0% 提前截屏 |
| **3.2K Token 网页 `SpeechStart` 投机预填** | 1,332.9 ms 冷算 | **152.9 ms**（`99.5%` KV 命中） | **快 8.72×** |
| **Linux 统一 6 套件 51 题（RTX 4070 Ti S）** | 46/51 (`v0.1.0`) | **48/51 · 94.1%** | 未见措辞 `held-out` **9/9 (100%)** |
| **`SIGKILL` 强杀防卡键恢复（Linux）** | 修饰键卡死 | **中位 `4.20 ms` 释键** | **5/5 全过** |

> **坦诚说明当前边界**：原生 **macOS 后端**正在 [Issue #41](https://github.com/kvmem/kvdive/issues/41) 推进（总路线见 [Issue #42](https://github.com/kvmem/kvdive/issues/42)）；Linux 目前聚焦 **X11**（Wayland 待适配）；80 步以上超长纯像素游戏仍受端侧模型空间记忆限制（`visual-long-v1` `2/5`）。

```mermaid
flowchart LR
  CLI["kv-dive（纯 Rust 单二进制）<br/>init · doctor · replay · --mic · --chat · --mcp · --run"]
  CLI --> Audio["kv-audio<br/>WASAPI/PulseAudio 回采 AEC · Silero VAD · SenseVoice-Small (0 VRAM)"]
  CLI --> Core["kv-core（跨平台内核）<br/>三层规划器 · 视觉标尺 · 高危确认门 · 慢脑让路代理 (:18201) · 16 工具 MCP"]
  Core --> Client["kv-client<br/>OpenAI / Anthropic / Qwen-Omni 与 KVMem 全双工 v2 (64K)"]
  Core --> Win["kv-win (Windows)<br/>DXGI 抓屏 · MTA UIA · SendInput · WebView2 毛玻璃 HUD"]
  Core --> Linux["kv-linux (Linux X11)<br/>纯 Rust x11rb/XTest · XDamage/MIT-SHM · AT-SPI2 · WebKit2 HUD"]
  Client <--> KV["本地 KVMem / llama-server / vLLM，或云端多模态 API"]
```

<details>
<summary><strong>常用环境变量速查与常见问题排查（完整说明见 docs/zh-CN/configuration.md）</strong></summary>

| 分类 | 环境变量 | 默认值 | 说明 |
|---|---|---|---|
| **模型端点** | `KVMEM_URL` / `KVMEM_MODEL` | `http://127.0.0.1:18200` / `qwen4-35b-a3b` | 本地或云端多模态端点与模型名 |
| | `DIVE_API_MODE` / `KVMEM_API_KEY` | `openai_compatible` / _(空)_ | 协议切换与 API 密钥 |
| **安全与语音** | `DIVE_CONFIRM_GATE` | `0` | 设为 `1` 开启高危点击橙红框 + 物理确认卡片 |
| | `DIVE_VOICE_MODE` / `DIVE_PTT_KEY` | `session` / `rctrl` | `session` / `ptt` / `continuous` 触发方式与快捷键 |
| | `DIVE_ECHO_SUPPRESS` / `DIVE_MEDIA_GUARD` | `aec` / `auto` | 外放回声消除与耳机自动旁路 |
| **思考与慢脑** | `DIVE_THINK_MODE` / `DIVE_THINK_BUDGET` | `adaptive` / `256` | 实时思考模式（支持悬浮窗 `⚙` 热切换） |
| | `KVDIVE_WORKER_CMD` / `DIVE_ASYNC_WORKER` | _(空)_ / `1` | 外部慢脑 CLI 及非阻塞单卡让路并行 |

- **只用文字、不下载语音包？** Windows 加 `-SkipVoice`，Linux 加 `--skip-voice`，启动后按 `Alt+Space` 即可打字使用。
- **开会或放视频怕误触发语音？** 在 `⚙` 确认开启「语音会话」+「回声消除」，启动默认静音待命，绝不误触。
- **启动后不知道卡在哪？** 直接运行 `kv-dive doctor` 一键体检 8 项环境并给出修复建议。

</details>

---

## 更多文档与开源协议

- [v0.3.0 公开路线图 (Issue #42)](https://github.com/kvmem/kvdive/issues/42) · [交互式展示页](docs/index.html) · [文档首页](docs/README.zh-CN.md) · [端到端部署手册](docs/deployment.zh-CN.md) · [配置参考](docs/zh-CN/configuration.md) · [架构设计](docs/architecture.zh-CN.md) · [KVMem 全双工协议](docs/protocol/kvmem-duplex.zh-CN.md) · [安全模型](SECURITY.md) · [更新日志](CHANGELOG.md) · [贡献指南](CONTRIBUTING.md)

KV-Dive 采用 [MIT 协议](LICENSE) 开源，第三方组件与可选本地语音资产许可见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。
