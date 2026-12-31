# KV-Dive Browser DOM Bridge (Manifest V3 Extension)

Lightweight, read-only localhost DOM geometry bridge for everyday Chromium browsers (Chrome / Edge / Brave) so KV-Dive's `inspect_dom` works in **your normal logged-in profile** without `--remote-debugging-port`.

## Why this exists

Modern Chromium (v136+) ignores `--remote-debugging-port` on the default `User Data` profile for security. Loading this 200-line unpacked extension once lets KV-Dive inspect exact visible button/input/link/slider coordinates (`~15 ms`) on live websites (search engines, web apps, docs) inside your everyday browser.

## 3-Step Install (One-Time)

1. Open `chrome://extensions` (or `edge://extensions`) and enable **Developer mode** (top-right).
2. Click **Load unpacked** and select this `integrations/browser-bridge` directory (run `kv-dive browser-bridge` to print the exact path).
3. Start KV-Dive (`kv-dive` / `kv-dive --mic` / `kv-dive --mcp`) — the extension badge turns **`ON`** automatically (`ws://127.0.0.1:18203/ws`).

## Alternative: Zero-Extension Managed CDP Browser

If you prefer not to load an extension, run:

```bash
kv-dive browser-bridge --launch
```

This opens a dedicated persistent KV-Dive browser profile with `--remote-debugging-port=9222` so `inspect_dom` connects via local CDP immediately.

## Security & Privacy Guarantees

- **Loopback only**: connects strictly to `127.0.0.1:18203` (configurable via `DIVE_BROWSER_BRIDGE_PORT` and optional `DIVE_BROWSER_BRIDGE_TOKEN`).
- **CSWSH protection**: KV-Dive rejects all web origins (`http://`, `https://`, `file://`) during WebSocket handshake.
- **Read-only & redacted**: never reads input values, passwords, textareas, or full URL query strings — only visible layout geometry (`win_pt` / `win_box`) and non-sensitive public labels/links.
