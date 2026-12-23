# Full Windows Session 1 End-to-End Integration Suite for Native Rust KV-Dive.
# Run inside an unlocked interactive desktop session (Session 1):
#   powershell -NoProfile -ExecutionPolicy Bypass -File scripts\e2e-win.ps1
param(
  [string]$BenchLabel = 'main-rust-e2e',
  [switch]$SkipBench
)

$ErrorActionPreference = 'Continue'
[Console]::OutputEncoding = [Text.Encoding]::UTF8
$repo = Split-Path -Parent $PSScriptRoot
Set-Location $repo

$failed = @()
function Record-Check([string]$Name, [bool]$Ok, [string]$Detail) {
  $tag = if ($Ok) { 'PASS' } else { 'FAIL' }
  Write-Output ("[{0}] {1} | {2}" -f $tag, $Name, $Detail)
  if (-not $Ok) { $script:failed += $Name }
}

Write-Output "=== [1/6] Cargo Workspace Unit & Native Win32/COM/Sherpa Integration Tests ==="
cargo test --workspace
Record-Check "cargo-test-workspace" ($LASTEXITCODE -eq 0) "exit=$LASTEXITCODE"

Write-Output "=== [2/6] Release Build & CLI --check / --list-inputs ==="
cargo build --release
Record-Check "cargo-build-release" ($LASTEXITCODE -eq 0) "exit=$LASTEXITCODE"
$bin = Join-Path $repo 'target\release\kv-dive.exe'
$chkOut = & $bin --check 2>&1 | Out-String
Record-Check "cli-check" ($LASTEXITCODE -eq 0 -and $chkOut -match 'KVMem.*OK' -and $chkOut -match 'Sherpa C-API (DLL|lib): OK') ($chkOut.Trim() -replace "`r?`n", " ; ")
$inpOut = & $bin --list-inputs 2>&1 | Out-String
Record-Check "cli-list-inputs" ($LASTEXITCODE -eq 0) ("lines=" + (($inpOut.Trim() -split "`r?`n") | Where-Object { $_ }).Count)

Write-Output "=== [3/6] Native Rust Silero VAD + Local ASR Hardware Test ==="
$wav = Join-Path $env:TEMP '_kvdive_e2e_zh.wav'
try {
  Add-Type -AssemblyName System.Speech
  $synth = New-Object System.Speech.Synthesis.SpeechSynthesizer
  try { $synth.SelectVoice('Microsoft Huihui Desktop') } catch {}
  $fmt = New-Object System.Speech.AudioFormat.SpeechAudioFormatInfo(16000, [System.Speech.AudioFormat.AudioBitsPerSample]::Sixteen, [System.Speech.AudioFormat.AudioChannel]::Mono)
  $synth.SetOutputToWaveFile($wav, $fmt)
  $synth.Speak("请帮我打开记事本")
  $synth.Dispose()
  $audOut = & $bin --test-audio $wav 2>&1 | Out-String
  $audOk = ($LASTEXITCODE -eq 0) -and ($audOut -match 'VAD OK:') -and ($audOut -match 'ASR OK[:\s\(]') -and ($audOut -match '记事本')
  Record-Check "audio-vad-asr-hw" $audOk ($audOut.Trim() -replace "`r?`n", " ; ")
} finally {
  Remove-Item $wav -Force -ErrorAction SilentlyContinue
}

Write-Output "=== [4/6] Live Session 1 Whole-Desktop Popup Dismissal (Positive + Negative) ==="
$popScript = Join-Path $env:TEMP '_kvdive_e2e_popup.ps1'
$popFlag = Join-Path $env:TEMP '_kvdive_e2e_popup_closed.txt'
$popFlagEsc = $popFlag -replace "'", "''"
$popCode = @"
Add-Type -AssemblyName System.Windows.Forms,System.Drawing
[System.Windows.Forms.Application]::EnableVisualStyles()
`$f = New-Object System.Windows.Forms.Form
`$f.Text = "Promo Ad Popup"
`$f.FormBorderStyle = [System.Windows.Forms.FormBorderStyle]::None
`$f.TopMost = `$true
`$f.StartPosition = [System.Windows.Forms.FormStartPosition]::Manual
`$f.Size = New-Object System.Drawing.Size(360, 220)
`$wa = [System.Windows.Forms.Screen]::PrimaryScreen.WorkingArea
`$f.Location = New-Object System.Drawing.Point((`$wa.Right - 380), (`$wa.Bottom - 240))
`$f.BackColor = [System.Drawing.Color]::FromArgb(30, 41, 59)
`$lbl = New-Object System.Windows.Forms.Label
`$lbl.Text = "限时特惠广告弹窗"
`$lbl.ForeColor = [System.Drawing.Color]::White
`$lbl.Font = New-Object System.Drawing.Font("Microsoft YaHei", 16, [System.Drawing.FontStyle]::Bold)
`$lbl.Location = New-Object System.Drawing.Point(24, 90)
`$lbl.Size = New-Object System.Drawing.Size(310, 40)
`$f.Controls.Add(`$lbl)
`$btn = New-Object System.Windows.Forms.Button
`$btn.Text = "×"
`$btn.Font = New-Object System.Drawing.Font("Segoe UI", 14, [System.Drawing.FontStyle]::Bold)
`$btn.ForeColor = [System.Drawing.Color]::White
`$btn.BackColor = [System.Drawing.Color]::FromArgb(220, 38, 38)
`$btn.FlatStyle = [System.Windows.Forms.FlatStyle]::Flat
`$btn.Size = New-Object System.Drawing.Size(36, 36)
`$btn.Location = New-Object System.Drawing.Point(316, 8)
`$btn.Add_Click({
  Set-Content -Path '$popFlagEsc' -Value "CLOSED_CLEANLY"
  `$f.Close()
})
`$f.Controls.Add(`$btn)
`$t = New-Object System.Windows.Forms.Timer
`$t.Interval = 45000
`$t.Add_Tick({ `$f.Close() })
`$t.Start()
[System.Windows.Forms.Application]::Run(`$f)
"@
[IO.File]::WriteAllBytes($popScript, [Text.Encoding]::UTF8.GetPreamble() + [Text.Encoding]::UTF8.GetBytes($popCode))
Remove-Item $popFlag -Force -ErrorAction SilentlyContinue
# Use one warmed --eval-server session for positive + negative overlay checks so cold prefill never races popup auto-close
$evPsi = New-Object System.Diagnostics.ProcessStartInfo
$evPsi.FileName = $bin
$evPsi.Arguments = "--eval-server"
$evPsi.WorkingDirectory = $repo
$evPsi.UseShellExecute = $false
$evPsi.RedirectStandardInput = $true
$evPsi.RedirectStandardOutput = $true
$evPsi.RedirectStandardError = $true
$evPsi.StandardOutputEncoding = [Text.Encoding]::UTF8
$evProc = [System.Diagnostics.Process]::Start($evPsi)
$evIn = New-Object System.IO.StreamWriter($evProc.StandardInput.BaseStream, (New-Object System.Text.UTF8Encoding($false)))
$evIn.AutoFlush = $true
$evIn.WriteLine('{"cmd":"warm"}')
$null = $evProc.StandardOutput.ReadLine()

$beforeChrome = @(Get-Process chrome -ErrorAction SilentlyContinue).Count
$popProc = Start-Process powershell.exe -ArgumentList '-NoProfile','-ExecutionPolicy','Bypass','-File',$popScript -PassThru
Start-Sleep -Seconds 2
$evIn.WriteLine('{"cmd":"run","spoken":"把右下角的弹窗广告关掉"}')
$popJson = $evProc.StandardOutput.ReadLine()
Start-Sleep -Milliseconds 600
$afterChrome = @(Get-Process chrome -ErrorAction SilentlyContinue).Count
$popClosed = Test-Path $popFlag
if (-not $popProc.HasExited) { Stop-Process -Id $popProc.Id -Force -ErrorAction SilentlyContinue }
Remove-Item $popScript, $popFlag -Force -ErrorAction SilentlyContinue
$popDetail = if ($popJson) { $popJson.Substring(0, [Math]::Min(140, $popJson.Length)) } else { "" }
Record-Check "overlay-popup-positive" ($popClosed -and ($afterChrome -le $beforeChrome)) ("closed=$popClosed chromeDelta=$($afterChrome - $beforeChrome) $popDetail")

$evIn.WriteLine('{"cmd":"reset"}')
$null = $evProc.StandardOutput.ReadLine()
$evIn.WriteLine('{"cmd":"run","spoken":"把右下角的弹窗广告关掉"}')
$negJson = $evProc.StandardOutput.ReadLine()
$evIn.WriteLine('{"cmd":"quit"}')
if (-not $evProc.WaitForExit(5000)) { $evProc.Kill() }
$negOk = ($negJson -match '未看到|没有看到|没看到|没有找到|未发现|未确认|已停止点击|未执行点击')
Record-Check "overlay-popup-negative" $negOk (($negJson.Trim() -replace "`r?`n", " ") | ForEach-Object { $_.Substring(0, [Math]::Min(140, $_.Length)) })

Write-Output "=== [5/6] Live Interactive --mic Lifecycle (HUD, Mute, Typed Command, Zero-Orphan Exit) ==="
$psi = New-Object System.Diagnostics.ProcessStartInfo
$psi.FileName = $bin
$psi.Arguments = "--mic"
$psi.WorkingDirectory = $repo
$psi.UseShellExecute = $false
$psi.RedirectStandardInput = $true
$psi.RedirectStandardOutput = $true
$psi.RedirectStandardError = $true
$psi.StandardOutputEncoding = [Text.Encoding]::UTF8
$micProc = [System.Diagnostics.Process]::Start($psi)
$readySeen = $false
$micLog = New-Object System.Collections.Generic.List[string]
$sw = [Diagnostics.Stopwatch]::StartNew()
$pendingRead = $micProc.StandardOutput.ReadLineAsync()
while ($sw.Elapsed.TotalSeconds -lt 60 -and -not $micProc.HasExited) {
  if ($pendingRead.Wait(400)) {
    $l = $pendingRead.Result
    if ($null -eq $l) { break }
    $micLog.Add($l)
    if ($l -match '就绪') { $readySeen = $true; break }
    $pendingRead = $micProc.StandardOutput.ReadLineAsync()
  }
}
$llamaAlive = @(Get-Process llama-server -ErrorAction SilentlyContinue).Count -gt 0
$micIn = New-Object System.IO.StreamWriter($micProc.StandardInput.BaseStream, (New-Object System.Text.UTF8Encoding($false)))
$micIn.AutoFlush = $true
$micIn.WriteLine("m")
Start-Sleep -Milliseconds 300
$micIn.WriteLine("算了，不用了。")
Start-Sleep -Seconds 5
$micIn.WriteLine("m")
Start-Sleep -Milliseconds 300
$micIn.WriteLine("")
$exitedClean = $micProc.WaitForExit(10000)
if (-not $exitedClean) { $micProc.Kill() }
Start-Sleep -Milliseconds 700
if ($pendingRead.IsCompleted -and -not $readySeen -and $null -ne $pendingRead.Result) {
  $micLog.Add($pendingRead.Result)
}
if ($readySeen -or $pendingRead.IsCompleted) {
  $restOut = $micProc.StandardOutput.ReadToEnd()
  foreach ($ln in ($restOut -split "`r?`n")) { if ($ln) { $micLog.Add($ln) } }
}
$allMic = $micLog -join " | "
$orphans = @(Get-Process llama-server,kv-dive -ErrorAction SilentlyContinue).Count
Record-Check "mic-live-lifecycle" ($readySeen -and $llamaAlive -and $exitedClean -and ($orphans -eq 0) -and ($allMic -match '已静音') -and ($allMic -match 'cancel')) ("ready=$readySeen llamaAlive=$llamaAlive cleanExit=$exitedClean orphans=$orphans")

if (-not $SkipBench) {
  Write-Output "=== [6/6] Full 17-Task Real Desktop Benchmark (benchmarks/suites/v1) ==="
  Get-Process chrome,notepad,WINWORD,CalculatorApp -ErrorAction SilentlyContinue | ForEach-Object {
    try { [void]$_.CloseMainWindow() } catch {}
  }
  Start-Sleep -Seconds 2
  Get-Process chrome,notepad -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
  Start-Sleep -Milliseconds 800
  # Clean ONLY test-created stale Notepad TabState entries + WindowState cache
  $npLocal = Join-Path $env:LOCALAPPDATA 'Packages\Microsoft.WindowsNotepad_8wekyb3d8bbwe\LocalState'
  $npTabDir = Join-Path $npLocal 'TabState'
  $npWinDir = Join-Path $npLocal 'WindowState'
  if (Test-Path $npTabDir) {
    Get-ChildItem $npTabDir -Filter '*.bin' -ErrorAction SilentlyContinue | ForEach-Object {
      try {
        $bytes = [IO.File]::ReadAllBytes($_.FullName)
        $u0 = [Text.Encoding]::Unicode.GetString($bytes)
        $u1 = if ($bytes.Length -gt 1) { [Text.Encoding]::Unicode.GetString($bytes, 1, $bytes.Length - 1) } else { '' }
        $a = [Text.Encoding]::ASCII.GetString($bytes)
        if (($u0 + $u1 + $a) -match 'kv-eval-|kvdive_|meeting_note\.txt') {
          Remove-Item $_.FullName -Force -ErrorAction SilentlyContinue
        }
      } catch {}
    }
  }
  if (Test-Path $npWinDir) {
    Remove-Item (Join-Path $npWinDir '*') -Force -ErrorAction SilentlyContinue
  }
  $sessDir = Join-Path $env:LOCALAPPDATA 'Google\Chrome\User Data\Default\Sessions'
  if (Test-Path $sessDir) { Remove-Item (Join-Path $sessDir '*') -Force -ErrorAction SilentlyContinue }
  $pref = Join-Path $env:LOCALAPPDATA 'Google\Chrome\User Data\Default\Preferences'
  if (Test-Path $pref) {
    try {
      $raw = [IO.File]::ReadAllText($pref, [Text.Encoding]::UTF8)
      $raw = $raw -replace '"exit_type"\s*:\s*"Crashed"', '"exit_type":"Normal"'
      [IO.File]::WriteAllText($pref, $raw, [Text.Encoding]::UTF8)
    } catch {}
  }
  node benchmarks\suites\v1\run.mjs --label $BenchLabel --pause-ms 2500
  $resPath = Join-Path $repo ("benchmarks\results\v1-$BenchLabel.json")
  if (Test-Path $resPath) {
    $j = Get-Content $resPath -Encoding UTF8 | ConvertFrom-Json
    $passAll = ($j.summary.passed -eq $j.summary.total -and $j.summary.total -eq 17)
    Record-Check "benchmark-17-tasks" $passAll ("passed=$($j.summary.passed)/$($j.summary.total) total=$([Math]::Round($j.summary.totalWallMs/1000,2))s median=$([Math]::Round($j.summary.medianMs/1000,2))s p90=$([Math]::Round($j.summary.p90Ms/1000,2))s")
  } else {
    Record-Check "benchmark-17-tasks" $false "result json missing"
  }
}

Write-Output "=== E2E SUMMARY ==="
if ($failed.Count -eq 0) {
  Write-Output "ALL_E2E_PASSED=True"
  exit 0
} else {
  Write-Output ("ALL_E2E_PASSED=False FAILED=" + ($failed -join ","))
  exit 1
}
