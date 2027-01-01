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
    $deadline = (Get-Date).AddSeconds(5)
    while ((Get-Date) -lt $deadline) {
      Start-Sleep -Milliseconds 200
      if (-not (Get-Process -Name "kv-dive" -ErrorAction SilentlyContinue)) { break }
    }
  }
}

function Copy-KvDiveBinarySafely {
  param(
    [Parameter(Mandatory=$true)][string]$SourcePath,
    [Parameter(Mandatory=$true)][string]$DestPath
  )
  if (Test-Path $DestPath) {
    Copy-Item -Path $DestPath -Destination "$DestPath.bak" -Force -ErrorAction SilentlyContinue
  }
  try {
    Copy-Item -Path $SourcePath -Destination $DestPath -Force
  } catch {
    # On Windows, a locked executable held by another session or scanner can still be renamed aside.
    $stale = "$DestPath.old"
    if (Test-Path $stale) { Remove-Item -Path $stale -Force -ErrorAction SilentlyContinue }
    if (Test-Path $DestPath) {
      Move-Item -Path $DestPath -Destination $stale -Force
      Write-Host "[WARN] Previous kv-dive.exe was still in use and moved to $stale (safe to delete after restart)." -ForegroundColor Yellow
    }
    Copy-Item -Path $SourcePath -Destination $DestPath -Force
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
  Copy-KvDiveBinarySafely -SourcePath $srcBin -DestPath $destExe
  if ($PSScriptRoot) {
    $localSetup = Join-Path $PSScriptRoot "setup-win.ps1"
    if (Test-Path $localSetup) {
      New-Item -ItemType Directory -Path (Join-Path $InstallDir "scripts") -Force | Out-Null
      Copy-Item -Path $localSetup -Destination $setupScript -Force
    }
  }
  Write-Host "[OK] Updated kv-dive.exe from local build ($srcBin)" -ForegroundColor Green
} else {
  if ($Tag -eq "latest") {
    Write-Host "[CHECK] Resolving latest release tag from https://github.com/$Repo/releases/latest" -ForegroundColor Yellow
    $relTag = ""
    if (Get-Command curl.exe -ErrorAction SilentlyContinue) {
      $finalUrl = (& curl.exe -fsSL -o NUL -w "%{url_effective}" --retry 2 --connect-timeout 15 "https://github.com/$Repo/releases/latest")
      if ($LASTEXITCODE -eq 0 -and $finalUrl) {
        $relTag = ($finalUrl.TrimEnd('/') -split '/')[-1]
      }
    }
    if (-not $relTag -or $relTag -eq "latest" -or $relTag -eq "releases") {
      $req = [System.Net.HttpWebRequest]::Create("https://github.com/$Repo/releases/latest")
      $req.UserAgent = "kv-dive-win-installer"
      $req.Timeout = 15000
      $req.AllowAutoRedirect = $true
      $resp = $req.GetResponse()
      try {
        $relTag = ($resp.ResponseUri.AbsoluteUri.TrimEnd('/') -split '/')[-1]
      } finally {
        $resp.Close()
      }
    }
    if (-not $relTag -or $relTag -eq "latest" -or $relTag -eq "releases") {
      throw "Failed to resolve latest release tag. Pass -Tag vX.Y.Z explicitly."
    }
  } else {
    $relTag = $Tag
  }

  $zipName = "kv-dive-$relTag-windows-x86_64.zip"
  $zipUrl = "https://github.com/$Repo/releases/download/$relTag/$zipName"
  $sumsUrl = "https://github.com/$Repo/releases/download/$relTag/SHA256SUMS.txt"

  $tmpDir = Join-Path $env:TEMP ("kvdive-install-" + [Guid]::NewGuid().ToString("N"))
  New-Item -ItemType Directory -Path $tmpDir -Force | Out-Null
  try {
    $zipPath = Join-Path $tmpDir $zipName
    Write-Host "[DL] $zipName ($relTag)..." -ForegroundColor Yellow
    if (Get-Command curl.exe -ErrorAction SilentlyContinue) {
      & curl.exe -fL --retry 2 --connect-timeout 15 --progress-bar -o $zipPath $zipUrl
      if ($LASTEXITCODE -ne 0) { throw "Download failed with exit code $LASTEXITCODE" }
    } else {
      Invoke-WebRequest -Uri $zipUrl -OutFile $zipPath -UseBasicParsing -TimeoutSec 180
    }

    $sumsPath = Join-Path $tmpDir "SHA256SUMS.txt"
    $sumsOk = $false
    try {
      Invoke-WebRequest -Uri $sumsUrl -OutFile $sumsPath -UseBasicParsing -TimeoutSec 30
      $sumsOk = $true
    } catch {
      $sumsOk = $false
    }
    if ($sumsOk -and (Test-Path $sumsPath)) {
      $expectedLine = Get-Content $sumsPath | Where-Object { $_ -match ([regex]::Escape($zipName)) } | Select-Object -First 1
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
    foreach ($item in (Get-ChildItem -Path $pkgRoot -Force)) {
      if ($item.Name -ieq "audio") { continue }
      $destItem = Join-Path $InstallDir $item.Name
      if ($item.Name -ieq "kv-dive.exe") {
        Copy-KvDiveBinarySafely -SourcePath $item.FullName -DestPath $destItem
      } else {
        Copy-Item -Path $item.FullName -Destination $destItem -Recurse -Force
      }
    }
    Write-Host "[OK] Installed $relTag into $InstallDir" -ForegroundColor Green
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
