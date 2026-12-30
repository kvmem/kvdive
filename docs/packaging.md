# Installing, Upgrading & Packaging KV-Dive (Windows & Linux)

KV-Dive ships as a single native Rust binary for **Windows (x64)** and **Linux (x64 X11)**.

> **Platform scope**: Official packages and installers target **Windows 10/11 (x64)** and **Linux (X11 x64)** only. macOS support is intentionally deferred.

---

## Windows (x64)

### Option A — WinGet (Manifest in `packaging/winget/`)

Once published to the WinGet community repository (or tested locally with `winget install --manifest packaging\winget`):

```powershell
# Install
winget install --id KVMem.KVDive -e

# Upgrade
winget upgrade --id KVMem.KVDive -e
```

To test the local WinGet 1.6 manifests directly from a checkout (requires Developer Mode or `winget settings --enable LocalManifestFiles`):

```powershell
winget validate --manifest packaging\winget
winget install --manifest packaging\winget
```

### Option B — Scoop (Manifest in `packaging/scoop/kv-dive.json`)

Install directly from the manifest URL or a bucket hosting `packaging/scoop/kv-dive.json`:

```powershell
# Install directly from the manifest URL
scoop install https://raw.githubusercontent.com/kvmem/kvdive/main/packaging/scoop/kv-dive.json

# Upgrade
scoop update kv-dive
```

### Option C — Portable GitHub Release ZIP (PowerShell One-Liner)

```powershell
$v = "0.2.1"; $zip = "$env:TEMP\kv-dive.zip"; $dst = "$env:LOCALAPPDATA\KV-Dive\bin"; New-Item -ItemType Directory -Force $dst | Out-Null; Invoke-WebRequest "https://github.com/kvmem/kvdive/releases/download/v$v/kv-dive-v$v-windows-x86_64.zip" -OutFile $zip; Expand-Archive $zip -DestinationPath $dst -Force; & "$dst\kv-dive-v$v-windows-x86_64\kv-dive.exe" --version
```

---

## Linux (X11 x64)

### Option A — Debian / Ubuntu `.deb` Package

Build locally or install a release `.deb`:

```bash
# Install or upgrade a .deb package
sudo apt install ./kv-dive_0.2.1_amd64.deb

# Verify binary on PATH
kv-dive --version
```

### Option B — Portable AppImage

```bash
chmod +x KV-Dive-0.2.1-x86_64.AppImage
./KV-Dive-0.2.1-x86_64.AppImage --version
```

To expose `kv-dive` on your `$PATH`, symlink or move the AppImage into `~/.local/bin/kv-dive`.

### Option C — GitHub Release Tarball (One-Liner)

```bash
v="0.2.1" && curl -fsSL "https://github.com/kvmem/kvdive/releases/download/v${v}/kv-dive-v${v}-linux-x86_64.tar.gz" | tar -xz -C /tmp && install -Dm0755 "/tmp/kv-dive-v${v}-linux-x86_64/kv-dive" "${HOME}/.local/bin/kv-dive" && kv-dive --version
```

---

## First-Run Setup, MCP Auto-Install & Verification

After installing on either Windows or Linux, run these three commands:

```bash
# 1. Choose a zero-GPU cloud preset (openai / anthropic / dashscope / deepseek) or local KVMem/Ollama
kv-dive init

# 2. (Optional) Register KV-Dive as an MCP server for your AI coding assistant
#    Safely merges only the kv-dive entry and saves a timestamped .bak backup first.
kv-dive mcp-config --client claude-code --install --dry-run
kv-dive mcp-config --client claude-code --install   # or --client codex | cursor | windsurf

# 3. Verify display backend, settings permissions, LLM endpoint, and optional voice assets
kv-dive doctor
```

---

## Maintainer Build & Release Commands

### Build Linux `.deb` Locally

```bash
bash packaging/linux/build-deb.sh
# Outputs: dist/kv-dive_<version>_amd64.deb and dist/kv-dive_<version>_amd64.deb.sha256
```

If you already built `target/release/kv-dive`:

```bash
bash packaging/linux/build-deb.sh --no-build
```

### Build Linux AppImage Locally

```bash
# Full AppImage (requires appimagetool in PATH or APPIMAGETOOL=/path/to/appimagetool)
bash packaging/linux/build-appimage.sh

# Stage AppDir only (useful in minimal CI containers without FUSE)
bash packaging/linux/build-appimage.sh --no-build --appdir-only
```

### Refreshing Windows Manifests on a New Release

1. Download `SHA256SUMS.txt` from the newly published GitHub Release (`v<VERSION>`).
2. Update `PackageVersion`, `InstallerUrl`, `RelativeFilePath`, `ReleaseDate`, and uppercase `InstallerSha256` in `packaging/winget/KVMem.KVDive*.yaml`.
3. Update `version`, `url`, `extract_dir`, and lowercase `hash` in `packaging/scoop/kv-dive.json` (or let Scoop's `autoupdate` stanza refresh it from `SHA256SUMS.txt`).
4. Validate locally:
   - `winget validate --manifest packaging\winget` (Windows)
   - `python3 -m json.tool packaging/scoop/kv-dive.json > /dev/null`
   - `bash -n packaging/linux/build-deb.sh && bash -n packaging/linux/build-appimage.sh`
