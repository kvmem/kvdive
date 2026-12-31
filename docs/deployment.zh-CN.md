# KV-Dive 端到端部署手册（人类 & Agent 通用）

简体中文 | [English](deployment.md) | [文档首页](README.zh-CN.md) | [返回中文 README](../README.zh-CN.md)

这份手册提供从零到验收通过的完整部署步骤。无论你是手动在 Windows / Linux 上安装，还是让外部 AI Agent（如 Codex、Claude Code、Cursor）自动把仓库部署起来，都可以按本文命令无交互跑通，并用统一的自检命令确认部署成功。

---

## 一、部署前选择一种模型方案

KV-Dive 自身（原生桌面驱动 + 悬浮窗 + CPU 语音识别 `SenseVoice-Small`）占 **0 MiB GPU 显存**、约 **300–450 MiB 内存**。你只需要先决定把多模态推理接到哪一种模型后端（支持 `openai_compatible`、`openai_responses`、`anthropic_messages` 三种协议）：

| 方案 | 适用条件 | 延迟与体验 | 需要准备什么 |
|---|---|---|---|
| **方案 A：云端多模态 API（最快上手）** | 无本地显卡 / 轻薄本 | 取决于网络与云端模型 | OpenAI 兼容 API（百炼 Qwen-VL / OpenRouter）、OpenAI Responses（`apiMode: "openai_responses"`）或 Anthropic Messages（`apiMode: "anthropic_messages"`）+ `apiKey` |
| **方案 B：本地开源推理引擎** | 本机有 8–24 GiB 显存 | 数据完全离线、延迟稳定 | `llama-server`（带 `--mmproj`）或 `vLLM` 加载视觉多模态模型 |
| **方案 C：KVMem 全双工协同（推荐）** | 本机/内网有 8–16+ GiB NVIDIA GPU | 最快：支持说话瞬间投机预填、64K 稀疏分页与 `< 1 ms` 急停 | 按 [kvmem/kvmem](https://github.com/kvmem/kvmem) 启动多模态服务监听 `:18200` |

> **关键要求**：模型必须支持**图像输入（Vision / Multimodal）**与流式工具调用。远程 HTTPS 端点会自动尊重系统的 `HTTPS_PROXY` / `HTTP_PROXY` 代理环境变量，本地 `127.0.0.1` / `localhost` 始终直连不走代理。

---

## 二、第一步：启动或准备模型后端

### 方案 A：零本地显卡，直接用云端多模态 API

无需启动本地模型服务，记下以下三个值，在第三步直接传给安装脚本即可：
- `ApiMode`（可选，默认 `openai_compatible`）：
  - `openai_compatible`：阿里云百炼、OpenRouter、vLLM、llama-server、本地 KVMem
  - `openai_responses`：OpenAI 官方 `/v1/responses`（端点填 `https://api.openai.com`）
  - `anthropic_messages`：Anthropic 官方 `/v1/messages`（端点填 `https://api.anthropic.com`）
- `EndpointUrl`：例如阿里云百炼 `https://dashscope.aliyuncs.com/compatible-mode`、OpenAI `https://api.openai.com` 或 Anthropic `https://api.anthropic.com`（带或不带 `/v1` 结尾均可）
- `Model`：例如 `qwen-vl-max` / `gpt-4.1` / `claude-sonnet-4-20250514`
- `ApiKey`：对应的密钥（也支持环境变量 `KVMEM_API_KEY`，OpenAI 模式自动回退 `OPENAI_API_KEY`，Anthropic 模式自动回退 `ANTHROPIC_API_KEY`）

验证云端端点连通性（替换成你的地址与密钥）：

```bash
curl -sf -H "Authorization: Bearer sk-YOUR_KEY" \
  "https://dashscope.aliyuncs.com/compatible-mode/v1/models" | head -c 300
```

### 方案 B：本地 `llama-server` 或 `vLLM` 启动多模态模型

使用 `llama.cpp` 的 `llama-server`（以任意 Qwen-VL / 多模态 GGUF 为例）：

```bash
llama-server \
  --model /path/to/your-multimodal-model.gguf \
  --mmproj /path/to/mmproj-F16.gguf \
  --host 127.0.0.1 --port 18200 \
  --ctx-size 32768 --alias local-vl
```

或者使用 `vLLM`：

```bash
vllm serve Qwen/Qwen2.5-VL-7B-Instruct \
  --host 127.0.0.1 --port 18200 \
  --served-model-name local-vl \
  --max-model-len 32768
```

验证本地端点就绪：

```bash
curl -sf http://127.0.0.1:18200/v1/models
```

### 方案 C：KVMem 全双工协同服务（最佳体验）

按 [kvmem/kvmem](https://github.com/kvmem/kvmem) 编译并启动带视觉 worker（`--mmproj`）的 `polystrata` 服务监听 `127.0.0.1:18200`（参考推荐参数：`--context 65536 --budget 28672 --history-reuse --retained-sessions 16`）。

验证 KVMem 全双工能力已激活：

```bash
curl -sf http://127.0.0.1:18200/v1/kv/capabilities
# 正常会返回包含 codesign_version、prefill_only、server_interrupt、sparse_context_paging 的 JSON
```

---

## 三、第二步：部署 KV-Dive（Windows 与 Linux）

### Windows 10 / 11（x64）一键部署

1. **获取程序**（二选一）：
   - **发布包（推荐）**：从 [GitHub Releases](https://github.com/kvmem/kvdive/releases) 下载 `kv-dive-v<版本>-windows-x86_64.zip` 解压；
   - **源码编译**：需要 Rust 1.85+ 与 MSVC 工具链，运行 `cargo build --release`。
2. **运行无交互一键配置脚本**：

```powershell
# 场景 1：本地 KVMem / llama-server + 下载 0 显存本地语音包（约 252 MB，国内建议加 -UseMirror）
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\setup-win.ps1 `
  -UseMirror -NonInteractive `
  -EndpointUrl "http://127.0.0.1:18200" -Model "qwen4-35b-a3b"

# 场景 2：零本地显卡，直连云端 API（OpenAI 兼容 / Responses / Anthropic Messages 均支持，这里以百炼和 Anthropic 为例）
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\setup-win.ps1 `
  -SkipVoice -NonInteractive -ApiMode "openai_compatible" `
  -EndpointUrl "https://dashscope.aliyuncs.com/compatible-mode" `
  -Model "qwen-vl-max" -ApiKey "sk-YOUR_KEY"

powershell -NoProfile -ExecutionPolicy Bypass -File scripts\setup-win.ps1 `
  -SkipVoice -NonInteractive -ApiMode "anthropic_messages" `
  -EndpointUrl "https://api.anthropic.com" `
  -Model "claude-sonnet-4-20250514" -ApiKey "sk-ant-YOUR_KEY"
```

脚本会自动完成：
- 下载 `audio\silero_vad.onnx`、`sherpa-onnx v2.0.4` Win-x64 共享 DLL（`sherpa-onnx-c-api.dll` + `onnxruntime.dll`）与 `audio\sense-voice\model.int8.onnx` + `tokens.txt`；
- 合并写入 `%LOCALAPPDATA%\KV-Dive.settings.json`（默认 `voiceMode: "session"`、`echoSuppress: "aec"`、`confirmDestructive: true`）；
- 运行 `kv-dive.exe doctor` 体检。
3. **启动**：在已解锁的桌面会话中双击 `KV-Dive.cmd`，或命令行执行 `.\KV-Dive.cmd --mic`（加 `--console` 可在前台保留日志窗口）。

---

### Linux（Ubuntu / Debian X11 x64）一键部署

> **显示服务器要求**：KV-Dive Linux 版基于 X11（Xorg / Xephyr）。请先确认 `echo "$XDG_SESSION_TYPE"` 为 `x11`（如果是 Ubuntu 默认 Wayland，请在登录界面右下角齿轮选择「Ubuntu on Xorg」）。

1. **一键安装或原地无痛升级**（自动拉取最新 Linux x64 Release 并校验 SHA-256，保留已有 `audio/` 与 `~/.config/kv-dive/settings.json`，自动建立 `~/.local/bin/kv-dive` 软链与桌面快捷入口）：
   ```bash
   # 拉取最新 Release 安装/升级（可附加 --mirror / --preset openai / --skip-voice）
   bash scripts/install-linux.sh --mirror

   # 或从本地编译产物直接原地升级
   cargo build --release --locked --bin kv-dive
   bash scripts/install-linux.sh --local-binary target/release/kv-dive --skip-setup
   ```
   也可手动从 [GitHub Releases](https://github.com/kvmem/kvdive/releases) 下载 `kv-dive-v<版本>-linux-x86_64.tar.gz` 并解压，或纯 Rust 源码编译（无需任何 C `-dev` 头文件，仅需 Rust 1.85+：`cargo build --release`）。
2. **运行一键配置脚本 `scripts/setup-linux.sh`**：

```bash
# 场景 1：本地模型 + 下载 0 显存本地语音包 + 安装桌面增强包（WebKit2 悬浮窗 / AT-SPI2 / PulseAudio）
bash scripts/setup-linux.sh --mirror --install-deps --non-interactive \
  --endpoint-url "http://127.0.0.1:18200" --model "qwen4-35b-a3b"

# 场景 2：无 sudo 权限、直连云端 API、先跳过语音包（可选 --api-mode openai_compatible / openai_responses / anthropic_messages）
bash scripts/setup-linux.sh --skip-voice --non-interactive \
  --api-mode "openai_compatible" \
  --endpoint-url "https://dashscope.aliyuncs.com/compatible-mode" \
  --model "qwen-vl-max" --api-key "sk-YOUR_KEY"

bash scripts/setup-linux.sh --skip-voice --non-interactive \
  --api-mode "anthropic_messages" \
  --endpoint-url "https://api.anthropic.com" \
  --model "claude-sonnet-4-20250514" --api-key "sk-ant-YOUR_KEY"
```

脚本会自动完成：
- （加 `--install-deps` 时）自动识别 Ubuntu 24.04（`gir1.2-webkit2-4.1`）或 Ubuntu 22.04（`gir1.2-webkit2-4.0`），并安装 `python3-gi`、`gir1.2-atspi-2.0`、`pulseaudio-utils`、`xclip`；
- （未加 `--skip-voice` 时）下载精确匹配的 `silero_vad.onnx`、`sherpa-onnx v2.0.4` Linux 共享库（`libsherpa-onnx-c-api.so` + `libonnxruntime.so`）与 `sense-voice/model.int8.onnx` + `tokens.txt` 到 `./audio/`；
- 生成或合并 `~/.config/kv-dive/settings.json`（带 `apiKey` 时自动设为 `chmod 600`）并创建 `~/KV-Dive-Workspace`；
- 自动执行 `kv-dive doctor` 体检。
3. **启动**：

```bash
# 在 X11 桌面终端内运行（若从 SSH 启动，需显式带上 DISPLAY=:0 或 :1 与 XAUTHORITY）
DIVE_AUDIO_DIR="$(pwd)/audio" ./kv-dive --mic
```

4. **可选：远端 Linux 无本地麦克风时转发本机麦克风**（在你的 Mac / 本地 Linux 上执行）：

```bash
bash scripts/linux-remote-mic.sh <ssh-host> :default
```

---

## 四、Agent 自动部署专用清单与确定性验收

如果你是正在执行自动化部署的 AI Agent（Codex / Claude Code / OpenClaw 等），请严格按以下 5 步无交互执行并校验退出码与 JSON 字段：

```bash
# 1. 验证二进制冷启动与生效配置（退出码必须为 0）
./kv-dive --version
./kv-dive --dump-config

# 2. 执行非交互安装（按用户是否有本地 GPU / 语音需求决定是否加 --skip-voice / --mirror）
bash scripts/setup-linux.sh --non-interactive --mirror \
  --endpoint-url "<ENDPOINT_URL>" --model "<MODEL_ID>"
# Windows 等价：
# powershell -NoProfile -ExecutionPolicy Bypass -File scripts\setup-win.ps1 -NonInteractive -UseMirror -EndpointUrl "<ENDPOINT_URL>" -Model "<MODEL_ID>"

# 3. 机器可读健康体检（检查 JSON 中 "ok": true，且 checks 全部为 "ok"）
DIVE_AUDIO_DIR="$(pwd)/audio" ./kv-dive doctor --json

# 4. 单条真实桌面冒烟测试（退出码 0 且 reply 非空）
./kv-dive --run "列出当前打开的窗口" --warm

# 5. （若挂载为 MCP Server）验证 stdio JSON-RPC 握手与 16 工具清单
printf '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"verify","version":"1.0"}}}\n{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}\n' \
  | ./kv-dive --mcp
```

验收通过标准：
- `kv-dive doctor --json` 返回 `"ok": true`（若跳过语音模式，允许 `audio_pipeline` 为提示，其余核心项为 `"ok"`）；
- `kv-dive --run "列出当前打开的窗口" --warm` 在无 401/连接拒绝报错的情况下返回桌面窗口列表；
- （若启用本地语音）用任意 16 kHz 单声道 WAV 运行 `DIVE_AUDIO_DIR="$(pwd)/audio" ./kv-dive --test-audio sample.wav` 输出 `VAD OK` 与 `ASR OK`。

---

## 五、常见问题与自愈对照表

| 报错 / 现象 | 原因 | 解决方式 |
|---|---|---|
| `doctor` 报 `display` 失败（Linux） | 在无桌面的纯 SSH 会话运行，或当前桌面是 Wayland | 确认登录会话为 `Xorg`（`echo $XDG_SESSION_TYPE` 应为 `x11`），从 SSH 启动时显式设置 `DISPLAY=:0`（或 `:1`）与 `XAUTHORITY` |
| `llm_endpoint` 返回 `401 Unauthorized` | 云端 API 缺少或填错了 `apiKey` | 在 `settings.json` 写入 `"apiKey": "sk-..."`（或在悬浮窗 `⚙ 偏好设置` 中填写并保存） |
| `llm_endpoint` 返回连接被拒绝 | 本地模型后端尚未启动或端口不一致 | 先启动 KVMem / `llama-server` / `vLLM`，确认 `curl -sf http://127.0.0.1:18200/v1/models` 有响应 |
| 下载语音包超时或速度极慢 | 直连 HuggingFace / GitHub 网络受限 | 加 `--mirror`（Linux）或 `-UseMirror`（Windows）；Linux 也可设 `GITHUB_MIRROR=https://...` 前缀；或先加 `--skip-voice` 用文字模式 |
| Linux 悬浮窗外观为简洁卡片而非现代圆角窗 | 未安装 GTK3 WebKit2 Python 绑定 | Ubuntu 24.04 安装 `gir1.2-webkit2-4.1`，Ubuntu 22.04 安装 `gir1.2-webkit2-4.0` 与 `python3-gi`（直接跑 `setup-linux.sh --install-deps` 自动识别） |
| 启动 `--mic` 提示已有实例在运行 | Linux `flock` 防重复抢麦锁生效 | 关闭已有 `kv-dive --mic` 进程，或调试时临时设 `DIVE_NO_LOCK=1` |
| 电脑外放视频/音乐触发语音误执行 | 外放防误触未开启或处于始终监听模式 | 在悬浮窗 `⚙` 确认触发方式为「语音会话」、外放防误触为「回声消除」（嘈杂外放切「强抑制」）；Linux 确认已装 `pulseaudio-utils` |
| `sherpa-onnx` 加载失败或段错误 | 手动下载了不匹配的 `v1.x` 动态库 | 删除旧 `.so`/`.dll` 后重新运行 `setup-linux.sh` / `setup-win.ps1` 自动获取精确匹配的 `v2.0.4` |
| `doctor` 提示 `local_gpu_kvmem` 告警（Windows 8 GB 显存或优先级偏低） | 本地推理服务落在 Windows 计划任务默认 `Priority=7`（`BelowNormal`）引发分页掉速，或 8 GB 显卡 WDDM 空闲显存低于 `900 MiB` | 将计划任务改为 `New-ScheduledTaskSettingsSet -Priority 4`（`Normal`），加 `--vision-elastic --elastic-physical-reserve-mib 1024` 留足显存余量，或切换云端 API |
