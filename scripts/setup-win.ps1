# One-click Windows setup wizard for KV-Dive (zero-VRAM local voice + settings init).
#
# Installs into .\audio\:
#   - silero_vad.onnx                        (~2 MB, Silero VAD)
#   - sherpa-onnx-c-api.dll + onnxruntime    (~22 MB, sherpa-onnx v2.0.4 Win-x64 MT)
#   - sense-voice\model.int8.onnx + tokens   (~228 MB, SenseVoice-Small INT8 CPU ASR)
# Initializes %LOCALAPPDATA%\KV-Dive.settings.json (preserving existing keys), probes
# microphone + model endpoint, and optionally registers Windows login autostart.
#
# Usage:
#   powershell -NoProfile -ExecutionPolicy Bypass -File scripts\setup-win.ps1
#   powershell -NoProfile -ExecutionPolicy Bypass -File scripts\setup-win.ps1 -UseMirror
#   powershell -NoProfile -ExecutionPolicy Bypass -File scripts\setup-win.ps1 -SkipVoice -EndpointUrl "https://api.example.com" -Model "gpt-4o"

param(
  [switch]$UseMirror,
  [switch]$SkipVoice,
  [switch]$EnableAutostart,
  [switch]$NoShortcuts,
  [switch]$NonInteractive,
  [string]$Preset = "",
  [string]$EndpointUrl = "",
  [string]$ApiMode = "",
  [string]$Model = "",
  [string]$ApiKey = "",
  [string]$AudioDir = ""
)

$ErrorActionPreference = "Stop"
[Console]::OutputEncoding = [Text.Encoding]::UTF8
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12

if ($Preset) {
  switch ($Preset.Trim().ToLowerInvariant()) {
    "openai" {
      if (-not $EndpointUrl) { $EndpointUrl = "https://api.openai.com" }
      if (-not $ApiMode) { $ApiMode = "openai_responses" }
      if (-not $Model) { $Model = "gpt-4o" }
      if (-not $ApiKey -and $env:OPENAI_API_KEY) { $ApiKey = $env:OPENAI_API_KEY }
    }
    { $_ -in @("anthropic", "claude") } {
      if (-not $EndpointUrl) { $EndpointUrl = "https://api.anthropic.com" }
      if (-not $ApiMode) { $ApiMode = "anthropic_messages" }
      if (-not $Model) { $Model = "claude-sonnet-4-20250514" }
      if (-not $ApiKey -and $env:ANTHROPIC_API_KEY) { $ApiKey = $env:ANTHROPIC_API_KEY }
    }
    { $_ -in @("dashscope", "bailian", "qwen") } {
      if (-not $EndpointUrl) { $EndpointUrl = "https://dashscope.aliyuncs.com/compatible-mode" }
      if (-not $ApiMode) { $ApiMode = "openai_compatible" }
      if (-not $Model) { $Model = "qwen-vl-max" }
      if (-not $ApiKey -and $env:DASHSCOPE_API_KEY) { $ApiKey = $env:DASHSCOPE_API_KEY }
    }
    "openrouter" {
      if (-not $EndpointUrl) { $EndpointUrl = "https://openrouter.ai/api/v1" }
      if (-not $ApiMode) { $ApiMode = "openai_compatible" }
      if (-not $Model) { $Model = "openai/gpt-4o" }
      if (-not $ApiKey -and $env:OPENROUTER_API_KEY) { $ApiKey = $env:OPENROUTER_API_KEY }
    }
    { $_ -in @("gemini", "google", "aistudio") } {
      if (-not $EndpointUrl) { $EndpointUrl = "https://generativelanguage.googleapis.com/v1beta/openai" }
      if (-not $ApiMode) { $ApiMode = "openai_compatible" }
      if (-not $Model) { $Model = "gemini-2.5-flash" }
      if (-not $ApiKey -and $env:GEMINI_API_KEY) { $ApiKey = $env:GEMINI_API_KEY }
    }
    { $_ -in @("zhipu", "glm", "bigmodel") } {
      if (-not $EndpointUrl) { $EndpointUrl = "https://open.bigmodel.cn/api/paas/v4" }
      if (-not $ApiMode) { $ApiMode = "openai_compatible" }
      if (-not $Model) { $Model = "glm-4v-flash" }
      if (-not $ApiKey -and $env:ZHIPU_API_KEY) { $ApiKey = $env:ZHIPU_API_KEY }
    }
    { $_ -in @("deepseek", "ds") } {
      if (-not $EndpointUrl) { $EndpointUrl = "https://api.deepseek.com" }
      if (-not $ApiMode) { $ApiMode = "openai_compatible" }
      if (-not $Model) { $Model = "deepseek-chat" }
      if (-not $ApiKey -and $env:DEEPSEEK_API_KEY) { $ApiKey = $env:DEEPSEEK_API_KEY }
    }
    "ollama" {
      if (-not $EndpointUrl) { $EndpointUrl = "http://127.0.0.1:11434" }
      if (-not $ApiMode) { $ApiMode = "openai_compatible" }
      if (-not $Model) { $Model = "qwen2.5vl:7b" }
    }
    { $_ -in @("llama-server", "llama.cpp", "vllm") } {
      if (-not $EndpointUrl) { $EndpointUrl = "http://127.0.0.1:8080" }
      if (-not $ApiMode) { $ApiMode = "openai_compatible" }
      if (-not $Model) { $Model = "local-vlm" }
    }
    { $_ -in @("minicpm-o", "minicpm") } {
      if (-not $EndpointUrl) { $EndpointUrl = "http://127.0.0.1:18088" }
      if (-not $ApiMode) { $ApiMode = "openai_compatible" }
      if (-not $Model) { $Model = "minicpm-o-5.5" }
    }
    { $_ -in @("kvmem", "local") } {
      if (-not $EndpointUrl) { $EndpointUrl = "http://127.0.0.1:18200" }
      if (-not $ApiMode) { $ApiMode = "openai_compatible" }
      if (-not $Model) { $Model = "qwen4-35b-a3b" }
    }
    default {
      throw "Unknown -Preset '$Preset'. Expected: kvmem, deepseek, gemini, zhipu, dashscope, openai, anthropic, openrouter, ollama, llama-server, minicpm-o"
    }
  }
}

$repo = Split-Path -Parent $PSScriptRoot
if (-not (Test-Path (Join-Path $repo "kv-dive.exe")) -and (Test-Path (Join-Path $PSScriptRoot "kv-dive.exe"))) {
  $repo = $PSScriptRoot
}
$audioRoot = if ($AudioDir) { $AudioDir } else { Join-Path $repo "audio" }
$senseDir = Join-Path $audioRoot "sense-voice"

Write-Host ""
Write-Host "=== KV-Dive Windows Setup ===" -ForegroundColor Cyan
Write-Host "Install root : $repo"
Write-Host "Audio dir    : $audioRoot"
Write-Host ""

function Download-WithFallback {
  param(
    [string[]]$Urls,
    [string]$DestPath,
    [long]$MinBytes = 1024,
    [string]$Label = "asset"
  )
  if ((Test-Path $DestPath) -and ((Get-Item $DestPath).Length -ge $MinBytes)) {
    Write-Host "[OK] $Label already present ($DestPath)" -ForegroundColor Green
    return
  }
  $parent = Split-Path -Parent $DestPath
  if ($parent -and -not (Test-Path $parent)) {
    New-Item -ItemType Directory -Path $parent -Force | Out-Null
  }
  $tmp = "$DestPath.part"
  foreach ($url in $Urls) {
    Write-Host "[DL] $Label <- $url" -ForegroundColor Yellow
    try {
      if (Test-Path $tmp) { Remove-Item $tmp -Force -ErrorAction SilentlyContinue }
      if (Get-Command curl.exe -ErrorAction SilentlyContinue) {
        & curl.exe -fL --retry 2 --connect-timeout 15 --progress-bar -o $tmp $url
        if ($LASTEXITCODE -ne 0) { throw "curl exited with code $LASTEXITCODE" }
      } else {
        Invoke-WebRequest -Uri $url -OutFile $tmp -UseBasicParsing -TimeoutSec 180
      }
      if ((Test-Path $tmp) -and ((Get-Item $tmp).Length -ge $MinBytes)) {
        Move-Item -Path $tmp -Destination $DestPath -Force
        Write-Host "[OK] $Label downloaded ($([Math]::Round((Get-Item $DestPath).Length / 1MB, 2)) MB)" -ForegroundColor Green
        return
      }
      throw "downloaded file too small"
    } catch {
      Write-Warning "Download failed from $url : $_"
      if (Test-Path $tmp) { Remove-Item $tmp -Force -ErrorAction SilentlyContinue }
    }
  }
  throw "Failed to download $Label from all candidate URLs. Try re-running with -UseMirror or check your proxy."
}

if (-not $SkipVoice) {
  New-Item -ItemType Directory -Path $audioRoot -Force | Out-Null
  New-Item -ItemType Directory -Path $senseDir -Force | Out-Null

  # 1. Silero VAD (~2 MB)
  $vadUrls = if ($UseMirror) {
    @(
      "https://hf-mirror.com/csukuangfj/sherpa-onnx-vad-models/resolve/main/silero_vad.onnx",
      "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/silero_vad.onnx",
      "https://huggingface.co/csukuangfj/sherpa-onnx-vad-models/resolve/main/silero_vad.onnx"
    )
  } else {
    @(
      "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/silero_vad.onnx",
      "https://huggingface.co/csukuangfj/sherpa-onnx-vad-models/resolve/main/silero_vad.onnx",
      "https://hf-mirror.com/csukuangfj/sherpa-onnx-vad-models/resolve/main/silero_vad.onnx"
    )
  }
  Download-WithFallback -Urls $vadUrls -DestPath (Join-Path $audioRoot "silero_vad.onnx") -MinBytes 500000 -Label "Silero VAD"

  # 2. sherpa-onnx v2.0.4 Win-x64 shared DLLs (MT Release, zero extra VC++ runtime dependency)
  $sherpaDll = Join-Path $audioRoot "sherpa-onnx-c-api.dll"
  $ortDll = Join-Path $audioRoot "onnxruntime.dll"
  $existingDll = @(
    $sherpaDll,
    (Join-Path $audioRoot "lib\sherpa-onnx-c-api.dll"),
    (Join-Path $audioRoot "node_modules\sherpa-onnx-win-x64\sherpa-onnx-c-api.dll")
  ) | Where-Object { Test-Path $_ } | Select-Object -First 1

  if (-not $existingDll) {
    $tarPath = Join-Path $env:TEMP "sherpa-onnx-v2.0.4-win-x64-shared-MT-Release-no-tts-lib.tar.bz2"
    $extractDir = Join-Path $env:TEMP ("sherpa-extract-" + [Guid]::NewGuid().ToString("N"))
    $sherpaUrls = @(
      "https://github.com/k2-fsa/sherpa-onnx/releases/download/v2.0.4/sherpa-onnx-v2.0.4-win-x64-shared-MT-Release-no-tts-lib.tar.bz2"
    )
    Download-WithFallback -Urls $sherpaUrls -DestPath $tarPath -MinBytes 5000000 -Label "sherpa-onnx v2.0.4 Win-x64 DLLs"
    New-Item -ItemType Directory -Path $extractDir -Force | Out-Null
    try {
      & tar.exe -xjf $tarPath -C $extractDir
      if ($LASTEXITCODE -ne 0) { throw "tar extraction failed (exit $LASTEXITCODE)" }
      $dlls = Get-ChildItem -Path $extractDir -Recurse -Filter "*.dll"
      foreach ($d in $dlls) {
        if ($d.Name -match '^(sherpa-onnx-c-api|onnxruntime.*)\.dll$') {
          Copy-Item -Path $d.FullName -Destination (Join-Path $audioRoot $d.Name) -Force
        }
      }
      if (-not (Test-Path $sherpaDll) -or -not (Test-Path $ortDll)) {
        throw "Extracted archive did not contain sherpa-onnx-c-api.dll and onnxruntime.dll"
      }
      Write-Host "[OK] Installed sherpa-onnx-c-api.dll and onnxruntime.dll" -ForegroundColor Green
    } finally {
      Remove-Item $extractDir -Recurse -Force -ErrorAction SilentlyContinue
      Remove-Item $tarPath -Force -ErrorAction SilentlyContinue
    }
  } else {
    Write-Host "[OK] sherpa-onnx C-API DLL already present ($existingDll)" -ForegroundColor Green
  }

  # 3. SenseVoice-Small INT8 ONNX (~228 MB, 0 VRAM, ~40-130 ms CPU inference)
  $hfBases = if ($UseMirror) {
    @(
      "https://hf-mirror.com/csukuangfj/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-2024-07-17/resolve/main",
      "https://huggingface.co/csukuangfj/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-2024-07-17/resolve/main"
    )
  } else {
    @(
      "https://huggingface.co/csukuangfj/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-2024-07-17/resolve/main",
      "https://hf-mirror.com/csukuangfj/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-2024-07-17/resolve/main"
    )
  }
  Download-WithFallback -Urls ($hfBases | ForEach-Object { "$_/tokens.txt" }) -DestPath (Join-Path $senseDir "tokens.txt") -MinBytes 10000 -Label "SenseVoice tokens.txt"
  Download-WithFallback -Urls ($hfBases | ForEach-Object { "$_/model.int8.onnx" }) -DestPath (Join-Path $senseDir "model.int8.onnx") -MinBytes 100000000 -Label "SenseVoice-Small INT8 model"
} else {
  Write-Host "[SKIP] Voice model download skipped (-SkipVoice); Alt+Space text mode remains ready." -ForegroundColor DarkGray
}

# 4. Initialize or merge %LOCALAPPDATA%\KV-Dive.settings.json
$settingsPath = Join-Path $env:LOCALAPPDATA "KV-Dive.settings.json"
$settings = [ordered]@{}
if (Test-Path $settingsPath) {
  try {
    $parsed = Get-Content -Path $settingsPath -Raw -Encoding UTF8 | ConvertFrom-Json
    foreach ($p in $parsed.PSObject.Properties) {
      $settings[$p.Name] = $p.Value
    }
  } catch {
    Write-Warning "Existing settings file could not be parsed; creating fresh defaults."
  }
}
if (-not $settings.Contains("allowDesktopApps")) { $settings["allowDesktopApps"] = $true }
if (-not $settings.Contains("allowSystemInput")) { $settings["allowSystemInput"] = $true }
if (-not $settings.Contains("confirmDestructive")) { $settings["confirmDestructive"] = $true }
if (-not $settings.Contains("soundEnabled")) { $settings["soundEnabled"] = $true }
if (-not $settings.Contains("voiceMode")) { $settings["voiceMode"] = "session" }
if (-not $settings.Contains("echoSuppress")) { $settings["echoSuppress"] = "aec" }
if (-not $settings.Contains("voiceIdleSec")) { $settings["voiceIdleSec"] = 180 }
if (-not $settings.Contains("asrLang")) { $settings["asrLang"] = "zh" }

if ($EndpointUrl) {
  $settings["kvmemUrl"] = $EndpointUrl.TrimEnd("/")
} elseif (-not $settings.Contains("kvmemUrl")) {
  $settings["kvmemUrl"] = "http://127.0.0.1:18200"
}
if ($ApiMode) {
  $settings["apiMode"] = $ApiMode.Trim()
} elseif (-not $settings.Contains("apiMode")) {
  $settings["apiMode"] = "openai_compatible"
}
if ($Model) {
  $settings["model"] = $Model.Trim()
} elseif (-not $settings.Contains("model")) {
  $settings["model"] = "qwen4-35b-a3b"
}
if ($ApiKey) {
  $settings["apiKey"] = $ApiKey.Trim()
}

$jsonOut = $settings | ConvertTo-Json -Depth 10
[IO.File]::WriteAllText($settingsPath, $jsonOut, (New-Object Text.UTF8Encoding($false)))
Write-Host "[OK] Settings written to $settingsPath" -ForegroundColor Green

# 5. Locate kv-dive.exe and optionally register Windows login autostart
$bin = @(
  (Join-Path $repo "kv-dive.exe"),
  (Join-Path $repo "target\release\kv-dive.exe")
) | Where-Object { Test-Path $_ } | Select-Object -First 1

if ($EnableAutostart -and $bin) {
  $runKey = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Run"
  Set-ItemProperty -Path $runKey -Name "KV-Dive" -Value "`"$bin`" --mic --no-console"
  Write-Host "[OK] Registered console-free Windows sign-in autostart (HKCU\...\Run\KV-Dive)" -ForegroundColor Green
}

if (-not $NoShortcuts -and $bin) {
  try {
    $wsh = New-Object -ComObject WScript.Shell
    $workDir = Split-Path -Parent $bin
    foreach ($dir in @([Environment]::GetFolderPath('Desktop'), [Environment]::GetFolderPath('Programs'))) {
      if ($dir -and (Test-Path $dir)) {
        $lnkPath = Join-Path $dir "KV-Dive.lnk"
        $lnk = $wsh.CreateShortcut($lnkPath)
        $lnk.TargetPath = $bin
        $lnk.Arguments = "--mic --no-console"
        $lnk.WorkingDirectory = $workDir
        $lnk.Description = "KV-Dive Voice & Desktop Agent"
        $lnk.Save()
        Write-Host "[OK] Shortcut ready: $lnkPath" -ForegroundColor Green
      }
    }
  } catch {
    Write-Warning "Shortcut creation skipped: $_"
  }
}

# 6. Run live self-check if binary is available
if ($bin) {
  Write-Host ""
  Write-Host "=== Running kv-dive doctor ===" -ForegroundColor Cyan
  & $bin doctor
  if ($LASTEXITCODE -ne 0) {
    Write-Host ""
    Write-Host "[NOTE] Model endpoint is not reachable yet." -ForegroundColor Yellow
    Write-Host "       Start your local KVMem / OpenAI-compatible server, OR double-click KV-Dive.cmd and configure a remote" -ForegroundColor Yellow
    Write-Host "       OpenAI-compatible endpoint directly in the HUD Settings drawer (gear icon)." -ForegroundColor Yellow
  }
} else {
  Write-Host "[NOTE] kv-dive.exe not found yet; run 'cargo build --release' or unpack a release zip." -ForegroundColor Yellow
}

Write-Host ""
Write-Host "Setup complete! Double-click KV-Dive.cmd to launch (or run 'KV-Dive.cmd --console' for logs)." -ForegroundColor Green
