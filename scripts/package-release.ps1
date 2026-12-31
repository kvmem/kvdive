# Package a reproducible Windows x86_64 release archive for KV-Dive.
#
# Usage:
#   powershell -NoProfile -ExecutionPolicy Bypass -File scripts\package-release.ps1 [-NoBuild] [-OutDir dist]
param(
  [switch]$NoBuild,
  [string]$OutDir = "dist"
)

$ErrorActionPreference = "Stop"
[Console]::OutputEncoding = [Text.Encoding]::UTF8

$repo = Split-Path -Parent $PSScriptRoot
Set-Location $repo

# Parse [workspace.package].version from Cargo.toml
$inWs = $false
$version = $null
foreach ($line in (Get-Content -Path (Join-Path $repo "Cargo.toml") -Encoding UTF8)) {
  if ($line -match '^\[workspace\.package\]') { $inWs = $true; continue }
  if ($line -match '^\[') { $inWs = $false; continue }
  if ($inWs -and $line -match '^version\s*=\s*"([^"]+)"') {
    $version = $Matches[1]
    break
  }
}
if (-not $version) {
  throw "Could not parse [workspace.package].version from Cargo.toml"
}

if (-not $NoBuild) {
  Write-Output "[package-release] Building kv-dive v$version (release, locked)..."
  cargo build --release --locked --bin kv-dive
  if ($LASTEXITCODE -ne 0) {
    throw "cargo build --release --locked failed with exit code $LASTEXITCODE"
  }
}

$targetRoot = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $repo "target" }
$bin = Join-Path $targetRoot "release\kv-dive.exe"
if (-not (Test-Path $bin)) {
  throw "Release binary not found at $bin"
}

$gotVer = (& $bin --version | Out-String).Trim()
$expectedVer = "kv-dive $version"
if ($gotVer -ne $expectedVer) {
  throw "Binary reported '$gotVer', expected '$expectedVer'"
}

$outFull = if ([IO.Path]::IsPathRooted($OutDir)) { $OutDir } else { Join-Path $repo $OutDir }
New-Item -ItemType Directory -Path $outFull -Force | Out-Null

$pkgName = "kv-dive-v$version-windows-x86_64"
$archiveName = "$pkgName.zip"
$archivePath = Join-Path $outFull $archiveName

$stageParent = Join-Path ([IO.Path]::GetTempPath()) ("kvdive-pkg-" + [Guid]::NewGuid().ToString("N"))
$stageDir = Join-Path $stageParent $pkgName
New-Item -ItemType Directory -Path $stageDir -Force | Out-Null

try {
  Copy-Item -Path $bin -Destination (Join-Path $stageDir "kv-dive.exe") -Force
  $required = @(
    "KV-Dive.cmd",
    "LICENSE",
    "THIRD_PARTY_NOTICES.md",
    "README.md",
    "README.zh-CN.md",
    "SECURITY.md",
    "CHANGELOG.md",
    "KV-Dive.settings.example.json"
  )
  foreach ($item in $required) {
    $src = Join-Path $repo $item
    if (-not (Test-Path $src)) {
      throw "Required release file missing: $item"
    }
    Copy-Item -Path $src -Destination (Join-Path $stageDir $item) -Force
  }
  $scriptsOut = Join-Path $stageDir "scripts"
  New-Item -ItemType Directory -Path $scriptsOut -Force | Out-Null
  foreach ($sName in @("setup-win.ps1", "install-win.ps1")) {
    $sSrc = Join-Path $repo ("scripts\" + $sName)
    if (Test-Path $sSrc) {
      Copy-Item -Path $sSrc -Destination (Join-Path $scriptsOut $sName) -Force
    }
  }

  if (Test-Path $archivePath) { Remove-Item $archivePath -Force }
  # Use .NET ZipFile with explicit POSIX '/' separators instead of PowerShell 5.1
  # Compress-Archive (which writes '\' separators that trigger warnings on macOS/Linux).
  Add-Type -AssemblyName System.IO.Compression
  Add-Type -AssemblyName System.IO.Compression.FileSystem
  $zipOut = [IO.Compression.ZipFile]::Open($archivePath, [IO.Compression.ZipArchiveMode]::Create)
  try {
    $baseLen = $stageParent.TrimEnd('\', '/').Length + 1
    foreach ($f in (Get-ChildItem -Path $stageDir -Recurse -File | Sort-Object FullName)) {
      $relPosix = $f.FullName.Substring($baseLen).Replace('\', '/')
      [IO.Compression.ZipFileExtensions]::CreateEntryFromFile(
        $zipOut,
        $f.FullName,
        $relPosix,
        [IO.Compression.CompressionLevel]::Optimal
      ) | Out-Null
    }
  } finally {
    $zipOut.Dispose()
  }
} finally {
  if (Test-Path $stageParent) {
    Remove-Item -Path $stageParent -Recurse -Force -ErrorAction SilentlyContinue
  }
}

$hash = (Get-FileHash -Path $archivePath -Algorithm SHA256).Hash.ToLowerInvariant()
$sumLine = "$hash  $archiveName`n"
$sumPath = Join-Path $outFull "SHA256SUMS.txt"
[IO.File]::WriteAllText($sumPath, $sumLine, (New-Object Text.UTF8Encoding($false)))

$bytes = (Get-Item $archivePath).Length
Write-Output "[package-release] Created: $archivePath ($bytes bytes)"
Write-Output "[package-release] SHA256: $hash  $archiveName"
Add-Type -AssemblyName System.IO.Compression.FileSystem
$zip = [IO.Compression.ZipFile]::OpenRead($archivePath)
try {
  Write-Output "[package-release] Contents:"
  foreach ($entry in $zip.Entries) {
    Write-Output ("  " + $entry.FullName)
  }
} finally {
  $zip.Dispose()
}
