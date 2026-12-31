# One-line Windows 11 installer & painless in-place updater for KV-Dive.
#
# Installs or upgrades KV-Dive into %LOCALAPPDATA%\Programs\kv-dive while preserving
# existing audio models (audio\) and user settings (%LOCALAPPDATA%\KV-Dive.settings.json).
# Automatically creates OneDrive-safe Desktop & Start Menu console-free shortcuts.
#
# Usage (install or update to latest GitHub release):
#   powershell -NoProfile -ExecutionPolicy Bypass -File scripts\install-win.ps1
#   powershell -NoProfile -ExecutionPolicy Bypass -File scripts\install-win.ps1 -UseMirror -EnableAutostart
#   powershell -NoProfile -ExecutionPolicy Bypass -File scripts\install-win.ps1 -LocalBinary target\release\kv-dive.exe

param(
  [string]$InstallDir = "",
  [string]$Repo = "kvmem/kvdive",
  [string]$Tag = "latest",
  [string]$LocalBinary = "",
  [switch]$SkipVoice,
  [switch]$UseMirror,
  [switch]$EnableAutostart,
  [switch]$NoShortcuts,
  [string]$Preset = "",
  [switch]$Launch
)

$ErrorActionPreference = "Stop"
[Console]::OutputEncoding = [Text.Encoding]::UTF8
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12

if (-not $InstallDir) {
  $InstallDir = Join-Path $env:LOCALAPPDATA "Programs\kv-dive"
}
New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null

Write-Host ""
Write-Host "=== KV-Dive Windows Installer / Updater ===" -ForegroundColor Cyan
Write-Host "Target dir: $InstallDir"

function Stop-RunningKvDive {
  $procs = Get-Process -Name "kv-dive" -ErrorAction SilentlyContinue
  if ($procs) {
    Write-Host "[STOP] Stopping running kv-dive.exe instance(s) before upgrade..." -ForegroundColor Yellow
    $procs | Stop-Process -Force -ErrorAction SilentlyContinue
    Start-Sleep -Milliseconds 600
  }
}

$destExe = Join-Path $InstallDir "kv-dive.exe"
$setupScript = Join-Path $InstallDir "scripts\setup-win.ps1"

if ($LocalBinary) {
  $srcBin = (Resolve-Path $LocalBinary).Path
  if (-not (Test-Path $srcBin)) {
    throw "Local binary not found: $LocalBinary"
  }
  Stop-RunningKvDive
  if (Test-Path $destExe) {
    Copy-Item -Path $destExe -Destination "$destExe.bak" -Force
  }
  Copy-Item -Path $srcBin -Destination $destExe -Force
  $localSetup = Join-Path $PSScriptRoot "setup-win.ps1"
  if (Test-Path $localSetup) {
    New-Item -ItemType Directory -Path (Join-Path $InstallDir "scripts") -Force | Out-Null
    Copy-Item -Path $localSetup -Destination $setupScript -Force
  }
  Write-Host "[OK] Updated kv-dive.exe from local build ($srcBin)" -ForegroundColor Green
} else {
  $apiUrl = if ($Tag -eq "latest") {
    "https://api.github.com/repos/$Repo/releases/latest"
  } else {
    "https://api.github.com/repos/$Repo/releases/tags/$Tag"
  }
  Write-Host "[CHECK] Querying release metadata: $apiUrl" -ForegroundColor Yellow
  $headers = @{ "User-Agent" = "kv-dive-win-installer" }
  $release = Invoke-RestMethod -Uri $apiUrl -Headers $headers -TimeoutSec 25
  $zipAsset = $release.assets | Where-Object { $_.name -match '^kv-dive-.*-windows-x86_64\.zip$' } | Select-Object -First 1
  if (-not $zipAsset) {
    throw "No Windows x86_64 release zip found in release $($release.tag_name)"
  }
  $sumsAsset = $release.assets | Where-Object { $_.name -eq "SHA256SUMS.txt" } | Select-Object -First 1

  $tmpDir = Join-Path $env:TEMP ("kvdive-install-" + [Guid]::NewGuid().ToString("N"))
  New-Item -ItemType Directory -Path $tmpDir -Force | Out-Null
  try {
    $zipPath = Join-Path $tmpDir $zipAsset.name
    Write-Host "[DL] $($zipAsset.name) ($($release.tag_name))..." -ForegroundColor Yellow
    if (Get-Command curl.exe -ErrorAction SilentlyContinue) {
      & curl.exe -fL --retry 2 --connect-timeout 15 --progress-bar -o $zipPath $zipAsset.browser_download_url
      if ($LASTEXITCODE -ne 0) { throw "Download failed with exit code $LASTEXITCODE" }
    } else {
      Invoke-WebRequest -Uri $zipAsset.browser_download_url -OutFile $zipPath -UseBasicParsing -TimeoutSec 180
    }

    if ($sumsAsset) {
      $sumsPath = Join-Path $tmpDir "SHA256SUMS.txt"
      Invoke-WebRequest -Uri $sumsAsset.browser_download_url -OutFile $sumsPath -UseBasicParsing -TimeoutSec 30
      $expectedLine = Get-Content $sumsPath | Where-Object { $_ -match ([regex]::Escape($zipAsset.name)) } | Select-Object -First 1
      if ($expectedLine) {
        $expectedHash = ($expectedLine.Trim() -split '\s+')[0].ToLowerInvariant()
        $actualHash = (Get-FileHash -Path $zipPath -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($actualHash -ne $expectedHash) {
          throw "SHA-256 verification failed! expected=$expectedHash actual=$actualHash"
        }
        Write-Host "[OK] SHA-256 verified ($($actualHash.Substring(0, 12))...)" -ForegroundColor Green
      }
    }

    $extractDir = Join-Path $tmpDir "unpacked"
    Expand-Archive -Path $zipPath -DestinationPath $extractDir -Force
    $extractedExe = Get-ChildItem -Path $extractDir -Recurse -Filter "kv-dive.exe" | Select-Object -First 1
    if (-not $extractedExe) {
      throw "Archive did not contain kv-dive.exe"
    }
    $pkgRoot = $extractedExe.DirectoryName

    Stop-RunningKvDive
    if (Test-Path $destExe) {
      Copy-Item -Path $destExe -Destination "$destExe.bak" -Force
    }
    foreach ($item in (Get-ChildItem -Path $pkgRoot -Force)) {
      if ($item.Name -ieq "audio") { continue }
      Copy-Item -Path $item.FullName -Destination (Join-Path $InstallDir $item.Name) -Recurse -Force
    }
    Write-Host "[OK] Installed $($release.tag_name) into $InstallDir" -ForegroundColor Green
  } finally {
    Remove-Item -Path $tmpDir -Recurse -Force -ErrorAction SilentlyContinue
  }
}

# Ensure user PATH includes InstallDir so `kv-dive` works from any terminal too.
$userPath = [Environment]::GetEnvironmentVariable("Path", "User")
$segments = if ($userPath) { $userPath -split ';' | Where-Object { $_ } } else { @() }
if (-not ($segments | Where-Object { $_.TrimEnd('\') -ieq $InstallDir.TrimEnd('\') })) {
  $nextPath = ($segments + $InstallDir) -join ';'
  [Environment]::SetEnvironmentVariable("Path", $nextPath, "User")
  Write-Host "[OK] Added $InstallDir to User PATH" -ForegroundColor Green
}

if (Test-Path $setupScript) {
  $setupArgs = @("-NoProfile", "-ExecutionPolicy", "Bypass", "-File", $setupScript, "-NonInteractive")
  if ($SkipVoice) { $setupArgs += "-SkipVoice" }
  if ($UseMirror) { $setupArgs += "-UseMirror" }
  if ($EnableAutostart) { $setupArgs += "-EnableAutostart" }
  if ($NoShortcuts) { $setupArgs += "-NoShortcuts" }
  if ($Preset) { $setupArgs += @("-Preset", $Preset) }
  & powershell @setupArgs
} elseif (Test-Path $destExe) {
  & $destExe doctor
}

if ($Launch -and (Test-Path $destExe)) {
  Start-Process -FilePath $destExe -ArgumentList "--mic", "--no-console" -WorkingDirectory $InstallDir
  Write-Host "[OK] KV-Dive launched in tray/HUD mode (console-free)." -ForegroundColor Green
}
