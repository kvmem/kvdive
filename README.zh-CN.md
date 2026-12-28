# KV-Dive

简体中文 | [English](README.md) | [文档首页](docs/README.zh-CN.md) | [端到端部署手册（含 Agent 自动部署）](docs/deployment.zh-CN.md)

**KV-Dive** 是一款基于 Rust 编写、本地优先的 **Windows / Linux** 桌面语音与 MCP 智能体，面向低延迟电脑操控设计，可与 [KVMem](https://github.com/kvmem/kvmem) 深度协同运行，也兼容任意 OpenAI 协议的多模态大模型端点。

整个程序编译为单个原生可执行文件（Windows 为 `kv-dive.exe`，Linux 为 `kv-dive`）：Windows 直接调用原生 Win32 / COM / UI Automation 与 WebView2，Linux 使用纯 Rust X11 / XTest + MIT-SHM / XComposite 截屏 + AT-SPI2（编译无需 C `-dev` 头文件）。内置 0 显存 CPU 本地语音链路（Silero VAD + 进程内 `SenseVoice-Small` INT8 ONNX）、系统外放回声消除（AEC）、跨平台圆角悬浮 HUD 与 `Alt+Space` 快捷指令栏，以及可直接接入外部 Agent 的 **16 工具 stdio MCP Server**。

---

## 核心特性

- **开箱即用与一键体检**：内置 `kv-dive init` 首次配置向导、`kv-dive doctor` 七项环境体检与 `--dump-config` 配置导出；Windows 附带 `scripts\setup-win.ps1` 一键下载 0 显存语音包（支持 `-UseMirror` 国内镜像），缺少语音模型时 `--mic` 会自动退化为 `Alt+Space` 纯文字悬浮模式，不会直接报错退出。
- **不误触的语音会话与外放回声消除（AEC）**：默认启动处于安静待命态，轻按 `Alt+V`（或点悬浮窗麦克风）进入免按键多轮连续语音，说完喊「结束语音 / 先不用了 / 休眠」即可 0 ms 本地退回待命（也支持 3 分钟无交互自动待命、按住说话 `ptt` 与始终监听）。内置系统扬声器回采（Windows 原生 WASAPI Loopback、Linux PulseAudio `<sink>.monitor`）与延迟对齐 NLMS 回声消除，边放视频或开会时不会把电脑外放声音误当成语音指令，同时保留用户近场人声打断。
- **多屏混合 DPI 与无 UIA 视觉操作**：全链路支持多显示器虚拟桌面坐标（含左侧/上方负坐标外接屏与混合缩放 DPI）、按需本地 Set-of-Mark 视觉标号、`<canvas>` 粘贴无变化自动降级逐字键入、以及突发遮挡弹窗清理。
- **与 KVMem 全双工协同（64K 稀疏分页）**：支持说话瞬间零解码投机预填（`SpeechStart`）、视觉预编码流水线、优先级抢占与 `< 1 ms` 服务端急停（`POST /v1/kv/interrupt`）；通过 `/v1/kv/capabilities` 自动协商 64K 稀疏上下文分页，50 步以上多图长程任务不触发全量前缀重算。
- **本地安全边界与 16 工具 MCP Server**：默认全部数据与推理留在本地，Windows 密钥走 DPAPI 本机加密；提供高危操作物理点击确认门禁（`DIVE_CONFIRM_GATE=1`）、人工鼠标/滚轮即刻接管、Linux `InputReaperGuard` 防强杀卡键，并可通过 `kv-dive --mcp` 作为通用桌面操作手挂载到 Codex / Claude Code 等外部 Agent。

---

## 五分钟快速开始

### 前置准备：大模型端点（三选一）

KV-Dive 支持三类多模态模型后端，详见完整部署配方与启动命令 **[docs/deployment.zh-CN.md](docs/deployment.zh-CN.md)**：
1. **零本地显卡（最快体验）**：直接接云端 OpenAI 兼容多模态 API（如阿里云百炼 Qwen-VL、OpenRouter、OpenAI），通过 `--endpoint-url` / `--model` / `--api-key` 或悬浮窗 `⚙ 偏好设置` 填入即可；
2. **通用本地开源引擎**：使用 `llama-server`（带 `--mmproj`）或 `vLLM` 启动多模态模型监听 `127.0.0.1:18200`；
3. **KVMem 全双工协同（推荐）**：按 [kvmem/kvmem](https://github.com/kvmem/kvmem) 启动服务监听 `127.0.0.1:18200`，享受投机预填、64K 稀疏分页与 `< 1 ms` 急停。

---

### Windows 快速上手（Windows 10 / 11 x64）

1. **下载发布包**：前往 [GitHub Releases](https://github.com/kvmem/kvdive/releases) 下载 `kv-dive-v<版本>-windows-x86_64.zip`（建议用 `SHA256SUMS.txt` 校验完整性）并解压到任意英文或中文目录。
2. **一键初始化语音与配置**（在解压目录打开 PowerShell）：

```powershell
# 推荐（国内网络加速下载约 252 MB 0 显存本地语音包：Silero VAD + Sherpa-ONNX + SenseVoice-Small）
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\setup-win.ps1 -UseMirror

# 如果只想先用 Alt+Space 文字模式（跳过语音包下载），直接指定模型端点：
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\setup-win.ps1 -SkipVoice -EndpointUrl "http://127.0.0.1:18200" -Model "qwen4-35b-a3b"
```

3. **体检并启动**：

```powershell
.\KV-Dive.cmd doctor       # 检查显示、权限、模型端点、语音与配置
.\KV-Dive.cmd --mic        # 启动悬浮窗与本地语音助手（或直接双击 KV-Dive.cmd）
```

> 提示：如果系统已安装 Edge WebView2 Runtime（Win11 自带），悬浮窗会自动启用毛玻璃界面；否则自动回退到轻量原生 GDI 界面。左下/右下系统托盘左键可显隐悬浮窗，右键可快捷静音、急停、打开工作区或退出。

---

### Linux 快速上手（Ubuntu / X11 x64）

1. **下载发布包或从源码编译**（编译无需任何 C `-dev` 头文件，仅需 Rust 1.85+）：

```bash
# 方式 A：解压 GitHub Releases 中的 kv-dive-v<版本>-linux-x86_64.tar.gz 后直接运行 ./kv-dive
# 方式 B：从源码构建
cargo build --release
```

2. **一键安装语音资产、系统增强依赖与初始化配置**（脚本支持 `--mirror` 国内镜像、`--skip-voice`、`--non-interactive`、`--api-key`，人类与 Agent 均可直接执行）：

```bash
# 推荐：下载 0 显存本地语音包（约 252 MB：Silero VAD + sherpa-onnx v2.0.4 + SenseVoice-Small）+ 安装可选桌面包（WebKit2/AT-SPI2/PulseAudio）
bash scripts/setup-linux.sh --mirror --install-deps

# 零显卡连云端 API 且暂不需要语音（跳过语音下载、无需 sudo）：
bash scripts/setup-linux.sh --skip-voice --endpoint-url "https://dashscope.aliyuncs.com/compatible-mode" --model "qwen-vl-max" --api-key "sk-你的密钥"
```

3. **启动运行**（若通过远程桌面连接且无麦克风重定向，可在本地运行 `scripts/linux-remote-mic.sh <ssh-host> :default` 转发麦克风）：

```bash
DIVE_AUDIO_DIR="$(pwd)/audio" ./kv-dive --mic
```

---

## 五种运行模式

| 使用场景 | 命令 | 说明 |
|---|---|---|
| **首次配置与体检** | `kv-dive init` / `kv-dive doctor [--json]` | 生成配置文件、工作区目录，并逐项检查 8 项依赖与本机 GPU/KVMem 状态 |
| **离线轨迹回放与脱敏导出** | `kv-dive replay [--anomalies] [--export-fixture out.json]` | 离线分析 `turns.jsonl` 延迟/KV 命中/工具耗时，并导出已脱敏回归样例 |
| **桌面语音 + 悬浮窗** | `kv-dive --mic` | 日常主力模式：悬浮胶囊、语音会话、外放 AEC、`Alt+Space` 快捷栏（Linux 自带 `flock` 防重复启动） |
| **终端交互对话** | `kv-dive --chat` | 非阻塞命令行与悬浮窗联动，运行中输 `停`/`stop` 可急停，输入新指令可中途改口 |
| **挂载为 MCP Server** | `kv-dive --mcp` | 标准 stdio JSON-RPC 2.0，向外暴露 16 个桌面操作与视觉定位工具 |
| **单条命令执行** | `kv-dive --run "打开计算器" --warm` | 执行单条自然语言桌面任务并输出结构化 JSON 结果 |

---

## 日常交互、快捷键与防误触

### 默认语音会话流程（推荐）

为了兼顾「平时电脑放视频/聊天绝不误触」与「干活时不用每句话都按按键」，KV-Dive 默认采用 **语音会话模式（`session`）**：

1. **启动默认待命**：悬浮胶囊显示「待命 · `Alt+V`」，麦克风处于门控关闭状态，不会响应周围人声或外放音频。
2. **一键开启连续对话**：轻按一下 **`Alt+V`**（或点击悬浮窗上的麦克风图标），无需一直按住，可以直接连续说多轮指令。
3. **随时退出待命**：说完直接讲一句 **「结束语音」 / 「退出语音」 / 「先不用了」 / 「休眠」 / 「待命」 / 「闭麦」 / `stop listening`**，本地 0 ms 立即切回待命（不经过大模型，也不会误伤「停下」或「退出浏览器」）；也可以再按一次 `Alt+V`，或连续 3 分钟无交互后自动待命。
4. **外放防误触（默认开启 `aec`）**：在连续对话期间，系统会自动回采电脑扬声器输出做自适应回声消除，过滤掉视频、会议和音乐外放，同时保留你对着麦克风说出的指令或急停词。戴耳机时可在悬浮窗 `⚙` 设置里切为「关闭」，特别嘈杂的外放环境可切为「强抑制」。

### 全局快捷键速查（Windows & Linux X11）

| 快捷键 / 操作 | 作用 |
|---|---|
| **`右 Ctrl`（Win / Linux 默认）** | 全局按住说话（`DIVE_PTT_KEY` 可配置，支持 `session` 待命态与 `ptt` 模式；自带 140 ms 尾音保护与静音误触过滤） |
| **`Alt+V`** | `session` 模式：轻按开启/退出连续语音会话；`ptt` 模式：与 `右 Ctrl` 并行支持按住说话、松开执行 |
| **`Alt+Space`** | 在屏幕中上方呼出 / 收起 Spotlight 快捷指令栏（Linux 冲突时自动退让为 `Alt+Shift+Space`） |
| **`Alt+Shift+S`** | **全局急停**：立即中止键鼠操作，并向 KVMem 发送 `< 1 ms` 服务端中断 |
| **`Alt+Shift+M`** | 切换语音待命 / 麦克风静音（终端内输入 `m` 回车等效） |
| **人工点击鼠标 / 滚轮** | 助手执行期间只要你手动动鼠标点击或滚动，立即自动暂停让权（程序自身模拟点击不会误触发） |
| **悬浮窗 `⚙` 偏好设置** | 实时调整模型端点、语音触发方式（会话 / 按住说话 / 始终监听）、外放防误触、自动待命时长、热切麦克风、高危确认门禁、深浅主题与开机自启（Win） |

---

## 作为 MCP Server 接入外部 Agent

在 Codex、Claude Code 或其他支持 stdio MCP 的客户端中加入以下配置，即可让外部 Agent 直接获得高速跨平台桌面操控能力：

```json
{
  "mcpServers": {
    "kv-dive": {
      "command": "/path/to/kv-dive",
      "args": ["--mcp"],
      "env": {
        "KVMEM_URL": "http://127.0.0.1:18200",
        "DIVE_CONFIRM_GATE": "1"
      }
    }
  }
}
```

暴露的 **16 个工具**：
- **高层自然语言任务**：`desktop_do`
- **窗口与控件感知**：`list_windows`、`inspect_window`、`act_control`、`screenshot`、`overlay_annotate`
- **键鼠与窗口原语**：`click_point`、`drag_point`、`send_keys`、`paste_text`、`scroll`、`window_action`、`launch_app`
- **安全与会话控制**：`session_status`、`session_stop`、`session_resume`

---

## 整体架构

```mermaid
flowchart LR
  CLI["kv-dive CLI<br/>init · doctor · --mic · --chat · --mcp · --run"]
  CLI --> Audio["kv-audio<br/>WASAPI/PulseAudio 回采 · 64ms 前瞻 NLMS AEC<br/>Silero VAD · SenseVoice-Small (CPU ONNX) / Qwen3-ASR"]
  CLI --> Core["kv-core<br/>运行引擎 · 意图路由 · 会话记忆 · JSONL Trace<br/>三层规划器 (快轨/控件环/视觉代理+SoM) · 慢脑代理 · 16 工具 MCP"]
  Core --> Client["kv-client<br/>OpenAI 兼容 / Responses / Anthropic Messages 协议 &amp; KVMem 全双工 v2"]
  Core --> Win["kv-win (Windows)<br/>MTA UIA · 虚拟桌面多屏 DPI · GDI · SendInput · WebView2 HUD"]
  Core --> Linux["kv-linux (Linux X11)<br/>纯 Rust x11rb/XTest · MIT-SHM · AT-SPI2 · InputReaper · WebKit2 HUD"]
  Client <--> KV["多模态推理后端<br/>本地 KVMem / llama-server / vLLM，或 OpenAI / Anthropic 云端 API"]
```

核心仓库结构：
- `crates/kv-client/`：统一多模态 HTTP/SSE 传输层（OpenAI Chat Completions / OpenAI Responses / Anthropic Messages）与 KVMem 多通道缓存协议
- `crates/kv-core/`：跨平台智能体内核、三层规划器、视觉重锚、HUD Hub 与 MCP Server
- `crates/kv-win/` / `crates/kv-linux/`：双端原生桌面感知、键鼠驱动、多屏几何与悬浮窗
- `crates/kv-audio/`：跨平台录音、系统外放回采、自适应 AEC、Silero VAD 与本地 ASR
- `crates/kv-dive/`：统一命令行入口、配置向导、体检与后台主循环
- `benchmarks/`：14 套可复现评测基准与统一四维记分卡脚本 `benchmarks/run_all.py`

更多模块边界与设计细节见 [docs/architecture.md](docs/architecture.md) 与 [docs/protocol/kvmem-duplex.md](docs/protocol/kvmem-duplex.md)。

---

## 常用配置与环境变量

除悬浮窗 `⚙ 偏好设置` 和配置文件（Windows：`%LOCALAPPDATA%\KV-Dive.settings.json`，Linux：`~/.config/kv-dive/settings.json`，示例见 [KV-Dive.settings.example.json](KV-Dive.settings.example.json)）外，最常调整的环境变量如下：

| 分类 | 环境变量 | 默认值 | 说明 |
|---|---|---|---|
| **模型端点** | `KVMEM_URL` | `http://127.0.0.1:18200` | 本地或云端多模态模型地址（也支持 `DIVE_KVMEM_URL`） |
| | `KVMEM_MODEL` | `qwen4-35b-a3b` | 请求使用的模型 ID（也支持 `DIVE_MODEL`） |
| | `DIVE_API_MODE` | `openai_compatible` | 接口协议：`openai_compatible`（默认）/ `openai_responses` / `anthropic_messages`（也可在 `settings.json` 的 `apiMode` 或悬浮窗 `⚙` 中切换） |
| | `KVMEM_API_KEY` | _(空)_ | 云端接口密钥（OpenAI 模式自动回退 `OPENAI_API_KEY`，Anthropic 模式自动回退 `ANTHROPIC_API_KEY`） |
| **语音与防误触** | `DIVE_AUDIO_DIR` | `./audio` | 语音模型与 Sherpa 动态库目录 |
| | `DIVE_VOICE_MODE` | `session` | 触发模式：`session`（默认待命，按住 `右 Ctrl` 即说即发，或轻按 `Alt+V` 连续对话）/ `ptt`（按住说话）/ `continuous` |
| | `DIVE_PTT_KEY` | `rctrl` | Windows / Linux X11 全局单键按住说话键位（`rctrl` / `ralt` / `f2` / `f8` / `f9` / `pause` / `scrolllock` / `capslock` / `off`） |
| | `DIVE_MEDIA_GUARD` | `auto` | 外放媒体门控与耳机自动旁路 AEC（Windows WASAPI / Linux PulseAudio·PipeWire）：`auto` / `on` / `off` |
| | `DIVE_ECHO_SUPPRESS` | `aec` | 外放防误触：`aec`（自适应消除）/ `gate`（强抑制）/ `off`（关闭） |
| | `DIVE_VOICE_IDLE_SEC` | `180` | `session` 模式下空闲自动待命秒数（`0` 关闭） |
| | `DIVE_VAD_THRESHOLD` | `0.45` | Silero VAD 灵敏度（`0.25`–`0.85`，麦克风偏轻时可调到 `0.30`） |
| **安全与界面** | `DIVE_CONFIRM_GATE` | `0` | 设为 `1` 时，高危外发/删档/提交前弹窗等待人工物理点击确认 |
| | `DIVE_HUD` / `DIVE_SOUND` | `1` / `1` | 开关悬浮窗（`0` 等价 `--headless`）与提示音 |
| | `DIVE_TRACE` | `1` | 记录轻量脱敏 JSONL 耗时日志（默认不存语音与回复正文） |
| **慢脑协同** | `KVDIVE_WORKER_CMD` | _(空)_ | 可选外部慢脑 CLI（如复杂研报/多文件编程），配内置前台让路代理 |

运行 `kv-dive --dump-config` 可查看当前生效的全部配置，完整环境变量说明见 [英文 README](README.md#environment-variables)。

---

## 测试与参考基准

```bash
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
python3 integrations/kvmem/test_codesign.py
```

在 RTX 4070 Ti SUPER 16 GiB（Ubuntu 22.04，`Qwen4-35B-A3B` + KVMem v2 64K）与 RTX 5060 8 GiB（Windows 11 笔记本）上的核心实测参考：
- **Linux 统一 6 套件四维基准（51 题）**：`v0.2.0` 达 **48/51（94.1%）**，未见措辞 `held-out` 集 **9/9（100%）**，`realworld-os-v1` **8/8**、`voice-duplex-v1` **8/8**、`safety-redteam-v1` **8/8**、`linux-duplex-v1` **16/16（17.68 s，亚毫秒急停）**、`visual-hf-v1` **6/6（62.13 s）**，全部 `kverr=0`、`orphans=0`。
- **Linux 额外复杂套件实测**：`visual-games-v1`（5 款纯 `<canvas>` 视觉游戏）**4/5**、`office-long-v1`（12 题长程办公/SQLite/PPTX/PDF）**10/12**、`linux-daily-v1`（24 题日常桌面应用）**21/24（L3 4/4）**。
- **Windows 基准**：`v1` **17/17（100%，74.3 s，中位 2.49 s）**；`win-complex-v1` 开启 KVMem 协同后总耗时下降 **31.9%**（`560.4 s → 381.8 s`）、单题中位耗时下降 **49.0%**。

完整 14 套评测说明与复现命令见 [benchmarks/README.md](benchmarks/README.md)。

---

## 常见问题排查（FAQ）

- **语音包下载太慢，或者我暂时不需要语音？**
  Windows 运行 `scripts\setup-win.ps1 -UseMirror` 走镜像源；只想先体验桌面操控可以直接加 `-SkipVoice`，启动后按 `Alt+Space` 打字即可使用。
- **开视频或腾讯会议时，电脑声音被识别成了语音指令怎么办？**
  打开悬浮窗 `⚙ 偏好设置`，确认「触发方式」为 **语音会话**、「外放防误触」为 **回声消除**（外放特别大时可切 **强抑制**）。Linux 需确保系统已安装 `pactl` / `parec` 且默认音频输出设备有 `.monitor` 源。
- **笔记本外接了第二块屏幕，点不准或截屏错位怎么办？**
  KV-Dive 已启用 Per-Monitor DPI v2 与虚拟桌面全屏坐标映射（支持外接屏在主屏左/右/上方）；Windows 请避免在快捷方式属性里勾选“覆盖高 DPI 缩放行为”。
- **启动后不知道是模型没连上、缺权限还是缺语音文件？**
  直接运行 `kv-dive doctor`，它会逐项检查显示、权限、模型端点、视觉能力、VAD/ASR、日志与慢脑配置，并给出修复提示。
- **如何防止助手误点发送或删除重要文件？**
  开启 `DIVE_CONFIRM_GATE=1`（或在 `⚙` 打开「高危操作确认弹窗」），涉及外发消息、清空删除或敏感提交时必须由你本人物理鼠标点击确认按钮，且程序自身的合成点击无法自批准。随时按 `Alt+Shift+S` 或手动点一下鼠标都能立刻停住。

---

## 更多文档与开源协议

- [文档首页](docs/README.zh-CN.md) — 快速开始、配置、架构、部署和协议的中英文导航。
- [配置参考](docs/zh-CN/configuration.md) ([English configuration reference](docs/en/configuration.md)) — 配置文件、服务商模式、安全、语音、追踪和环境变量覆盖。
- [端到端部署手册（人类 & Agent 自动部署）](docs/deployment.zh-CN.md)
- [英文完整文档 (README.md)](README.md)
- [架构设计与三层执行链路](docs/architecture.zh-CN.md) ([English architecture](docs/architecture.md))
- [KV-Dive × KVMem 全双工协同协议中文摘要](docs/protocol/kvmem-duplex.zh-CN.md) ([English specification](docs/protocol/kvmem-duplex.md))
- [版本变更记录 (CHANGELOG.md)](CHANGELOG.md)
- [安全模型与权限边界 (SECURITY.md)](SECURITY.md)
- [贡献指南 (CONTRIBUTING.md)](CONTRIBUTING.md)
- [第三方组件与模型许可声明 (THIRD_PARTY_NOTICES.md)](THIRD_PARTY_NOTICES.md)

KV-Dive 采用 [MIT 协议](LICENSE) 开源。第三方依赖与可选运行资产的许可见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。
