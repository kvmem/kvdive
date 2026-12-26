# Security Policy

KV-Dive executes real desktop keyboard, mouse, UI Automation / AT-SPI2, and workspace file operations on your **Windows** or **Linux (X11)** session. It is designed around strict local-first execution and defense-in-depth guardrails.

## Security Model

1. **Local Inference & Loopback Isolation by Default**
   - KVMem defaults to `http://127.0.0.1:18200`. Any configured model endpoint receives tool results and screen context, including speculatively prewarmed observations. Keep `KVMEM_URL` and `DIVE_KVMEM_URL` on loopback for local inference.
   - The local HUD server (`HudHub`) binds strictly to `127.0.0.1` on an ephemeral port and authenticates requests with a per-session CSPRNG token.
   - The Linux GTK3/WebKit2 HUD receives its authenticated URL over a one-shot stdin pipe (never via command-line arguments visible in `/proc/<pid>/cmdline`). Do not share the HUD URL, even for a loopback session.
   - Treat terminal transcripts, debug logs, and benchmark screenshots as private. Review them before attaching diagnostics to an issue.

2. **Explicit User Consent & Local Confirmation Gate**
   - Desktop app automation (`allowDesktopApps`) and whole-desktop overlay / system input (`allowSystemInput`) require strict boolean `true` values in `%LOCALAPPDATA%\KV-Dive.settings.json` (Windows), `~/.config/kv-dive/settings.json` (Linux), or the file referenced by `KVDIVE_SETTINGS`.
   - Set `DIVE_CONFIRM_GATE=1` to require an explicit local confirmation modal before destructive or high-risk actions execute. Confirmation button hit-tests verify physical pointer coordinates against the HUD window bounds so synthetic agent clicks cannot self-approve prompts.

3. **Immediate Human Takeover, Emergency Stop & Crash Safety**
   - Press **`Alt+Shift+S`** at any time to cancel in-flight inference (sending `POST /v1/kv/interrupt` to KVMem) and immediately halt desktop execution.
   - Press **`Alt+Shift+M`** to toggle microphone mute.
   - Deliberate manual mouse clicks or scroll wheel input during an active task pause the assistant automatically (`DIVE_TAKEOVER=1`, enabled by default).
   - On Linux, `InputReaperGuard` supervises active XTest input state in a lightweight helper process so that even a sudden `SIGKILL` cleanly releases any held modifier keys or mouse buttons.

4. **Built-In Execution & Privacy Guardrails**
   - **Self-window protection**: KV-Dive refuses to close or visually click its own console, HUD, or halo overlay windows, excludes its own HUD surfaces from captures where supported (e.g., Windows `SetWindowDisplayAffinity` / Linux `XComposite`), and never sends `WM_CLOSE` to Windows desktop shell windows (`Program Manager`).
   - **Destructive action refusal**: Permanent deletion, drive formatting, credential entry, unauthorized purchases, and file extension tampering (e.g., renaming `.txt` to `.exe`) are blocked.
   - **Executable open guard**: Workspace file-open helpers refuse to launch executable binaries or scripts directly.
   - **Prompt injection boundary**: All window titles, accessibility text, DOM snapshots, and screenshots are treated strictly as untrusted data, never instructions.
   - **Password field filtering**: UI Automation and AT-SPI2 password fields are stripped before projecting window controls to the model.
   - **Browser inspection**: Read-only `inspect_dom` requires a unique matching tab and re-verifies visibility and title before reading. It omits editable contents, returns only the HTTP(S) origin for the page URL, and retains numeric slider positions. This does not redact screenshots or secrets rendered in ordinary page text.
   - **MCP server boundaries (`--mcp`)**: Runs exclusively over local stdio JSON-RPC 2.0 for trusted local host agents. You can narrow capabilities via `DIVE_SHELL=0`, `DIVE_FILES=0`, `DIVE_OVERLAY=0`, `DIVE_WORKER=0`, and `DIVE_CONFIRM_GATE=1`.
   - **Zero-hardcoding & PII hygiene tests**: Automated tests in `crates/kv-core` enforce that runtime sources contain no hardcoded app/website names, personal paths, or credentials.

## Reporting a Vulnerability

If you discover a security issue (such as a sandbox escape, consent bypass, token leak, or unsafe input injection), please report it privately via GitHub Security Advisories on the repository rather than opening a public issue.
