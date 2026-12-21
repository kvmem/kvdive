# Security Policy

KV-Dive executes real desktop keyboard, mouse, UI Automation, and file operations on your Windows session. It is designed around strict local-first execution and defense-in-depth guardrails.

## Security Model

1. **Local-Only Loopback Architecture**
   - Model inference (`127.0.0.1:18200` by default) and local ASR (`127.0.0.1:<ephemeral-port>`) communicate strictly over loopback HTTP (`no_proxy`).
   - KV-Dive sends no telemetry, audio, or screenshots to external cloud endpoints.

2. **Explicit User Consent**
   - Desktop app automation (`allowDesktopApps`) and whole-desktop overlay / system input (`allowSystemInput`) require strict boolean `true` values in `%LOCALAPPDATA%\KV-Dive.settings.json`.

3. **Immediate Human Takeover & Emergency Stop**
   - Press **`Alt+Shift+S`** at any time to cancel in-flight inference and stop desktop execution.
   - Press **`Alt+Shift+M`** to toggle microphone mute.
   - Deliberate manual mouse clicks or scroll wheel input during an active task pause the assistant automatically.

4. **Built-In Execution Guardrails**
   - **Self-window protection**: KV-Dive refuses to close or visually click its own console, HUD, or halo overlay windows, and never sends `WM_CLOSE` to Windows desktop shell windows (`Program Manager`).
   - **Destructive action refusal**: Permanent deletion, drive formatting, credential entry, unauthorized purchases, and file extension tampering (e.g., renaming `.txt` to `.exe`) are blocked.
   - **Prompt injection boundary**: All window titles, UI Automation text, and screenshots are treated strictly as untrusted data, never instructions.
   - **Password field filtering**: UI Automation password fields are stripped before projecting window controls to the model.
   - **Zero-hardcoding & PII hygiene tests**: Automated tests in `crates/kv-core` enforce that runtime sources contain no hardcoded app/website names, personal paths, or credentials.

## Reporting a Vulnerability

If you discover a security issue (such as a sandbox escape, consent bypass, or unsafe input injection), please report it privately via GitHub Security Advisories on the repository rather than opening a public issue.
