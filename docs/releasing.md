# Releasing KV-Dive

This guide covers building, verifying, packaging, and publishing a KV-Dive release for **Linux (x64)** and **Windows (x64)**.

## Release Checklist

1. **Version & metadata**
   - Update `[workspace.package].version` in `Cargo.toml` (all 6 workspace crates inherit `version.workspace = true`).
   - Refresh `Cargo.lock` so all 6 workspace crate entries match the release version (`cargo check --workspace --locked` must pass).
   - Update `CHANGELOG.md` with the release version and date.
   - Verify `LICENSE` (MIT) and `THIRD_PARTY_NOTICES.md` cover all current dependencies and optional runtime assets.

2. **Privacy & repository hygiene audit**
   - Confirm `git status` is clean and no personal paths, emails, real screenshots, audio files, or runtime logs are tracked.
   - Verify all 6 crates report `license = "MIT"` and the expected release version via `cargo metadata --no-deps`.

3. **Dual-platform test & verification gates**
   - **Linux (x64)**:
     - `cargo clippy --workspace --all-targets -- -D warnings`
     - `cargo test --workspace --locked`
     - `python3 integrations/kvmem/test_codesign.py`
     - `python3 benchmarks/suites/visual-long-v1/run.py --verifier-self-test`
     - Live X11 checks: verify `kv-dive --version`, `kv-dive --check`, zero-token `/proc/<pid>/cmdline` HUD isolation, and desktop smoke benchmarks (`linux-duplex-v1`, `visual-hf-v1`) with `0` orphan processes.
   - **Windows (x64)**:
     - `cargo clippy --workspace --all-targets -- -D warnings`
     - `cargo test --workspace --locked` (or `-- --skip windows_native_tests` in non-interactive CI)
     - `python integrations/kvmem/test_codesign.py`
     - Live checks: verify `kv-dive.exe --version`, `--check`, `--mcp`, and `--eval-server` warm handshake.

4. **Package release archives locally**
   - Linux:
     ```bash
     bash scripts/package-release.sh
     # Produces dist/kv-dive-v<VERSION>-linux-x86_64.tar.gz and SHA256SUMS.txt
     ```
   - Windows:
     ```powershell
     powershell -NoProfile -ExecutionPolicy Bypass -File scripts\package-release.ps1
     # Produces dist\kv-dive-v<VERSION>-windows-x86_64.zip and SHA256SUMS.txt
     ```
   - Unpack each archive into a clean temporary directory and verify `kv-dive --version` outputs `kv-dive <VERSION>` and `LICENSE`, `THIRD_PARTY_NOTICES.md`, `README.md`, `SECURITY.md`, `CHANGELOG.md`, and `KV-Dive.settings.example.json` (plus `KV-Dive.cmd` on Windows) are present.

5. **Tag & publish (when ready)**
   - Push `main` and create an annotated tag:
     ```bash
     git tag -a v0.1.0 -m "KV-Dive v0.1.0"
     git push origin main
     git push origin v0.1.0
     ```
   - Pushing `v*` triggers `.github/workflows/release.yml`, which builds stripped Linux & Windows archives, generates a combined `SHA256SUMS.txt`, and opens a **draft** GitHub Release for final review before publishing.

---

## GitHub Release Notes Template (`v0.1.0`)

```markdown
# KV-Dive v0.1.0

First open-source release of **KV-Dive** — a native Rust, local-first voice & MCP desktop agent for **Windows (x64)** and **Linux (X11 x64)**, licensed under MIT.

## Highlights

- **Single native binary** (`kv-dive` / `kv-dive.exe`) with zero PowerShell or Node.js runtime on the hot path and zero C `-dev` headers required on Linux.
- **Full-duplex voice & KVMem co-design**: local Silero VAD + in-process CPU `SenseVoice-Small` INT8 ONNX (0 VRAM) or `Qwen3-ASR`, speculative `SpeechStart` screen prefill, priority preemption, `< 1 ms` server-side `/v1/kv/interrupt` barge-in, and seamless fallback to any standard OpenAI-compatible multimodal server.
- **16-tool stdio MCP server (`--mcp`)**: mount KV-Dive directly from external agents (Codex, Claude Code, etc.) for fast desktop inspection and action execution.
- **Cross-platform frosted-glass HUD & `Alt+Space` Spotlight**: Edge WebView2 (Windows) and GTK3/WebKit2 (Linux, with one-shot stdin-pipe token isolation), light/dark themes, audio chimes (`DIVE_SOUND`), artifact chips, and automatic pure-native GDI/X11 fallback (`DIVE_HUD_NATIVE=1`).
- **High-frequency visual servoing & `SessionMemory`**: MIT-SHM direct BT.601 grayscale capture (Linux) + scaled GDI capture (Windows), sub-10 ms `reanchor_point` tracking, adaptive 1:1 crop refinement, and cross-turn artifact/window memory.
- **Defense-in-depth safety**: `Alt+Shift+S` emergency stop, manual mouse/wheel takeover, optional physical-pointer local confirmation gate (`DIVE_CONFIRM_GATE=1`), Linux `InputReaperGuard` (SIGKILL-safe held-modifier cleanup), password-field filtering, and minimized read-only `inspect_dom` observations.

## Release Assets

| File | Platform | Contents |
|---|---|---|
| `kv-dive-v0.1.0-linux-x86_64.tar.gz` | Linux x64 (X11) | `kv-dive`, `LICENSE`, `THIRD_PARTY_NOTICES.md`, `README.md`, `SECURITY.md`, `CHANGELOG.md`, `KV-Dive.settings.example.json` |
| `kv-dive-v0.1.0-windows-x86_64.zip` | Windows 10/11 x64 | `kv-dive.exe`, `KV-Dive.cmd`, `LICENSE`, `THIRD_PARTY_NOTICES.md`, `README.md`, `SECURITY.md`, `CHANGELOG.md`, `KV-Dive.settings.example.json` |
| `SHA256SUMS.txt` | All | SHA-256 checksums for all release archives |

> **Note on runtime assets**: Local LLM weights/servers (such as [KVMem](https://github.com/kvmem/kvmem), Apache-2.0) and optional voice models (`silero_vad.onnx`, `sherpa-onnx`, `SenseVoice-Small`) are not bundled in the binary archives. See `README.md` and `THIRD_PARTY_NOTICES.md` for setup instructions.

## Verification

- Verified cleanly on both **Ubuntu Linux (X11)** and **Windows 11 (x64)**: zero `clippy -D warnings` warnings, full workspace unit/integration/safety test suites passing, KVMem co-design protocol tests passing, and end-to-end live desktop verification (`linux-duplex-v1`, `visual-hf-v1`, Windows `--check` / `--mcp` / `--eval-server`).
```
