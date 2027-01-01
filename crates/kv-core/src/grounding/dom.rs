//! Read-only local Chromium DevTools Protocol (CDP) DOM & layout geometry grounding.
//!
//! Probes localhost CDP ports (`DIVE_CDP_PORTS` / `DIVE_CDP_PORT`, defaulting to
//! `9222,9223,9229`) with a strict short timeout so non-CDP browsers fail cleanly in <10 ms.
//! When attached, extracts exact visible DOM element bounds, labels, states, occlusion,
//! and `<canvas>` rectangles mapped directly into `0..1000` normalized window coordinates.

use crate::types::WindowInfo;
use anyhow::{anyhow, Result};
use base64::Engine;
use futures_util::future::join_all;
use serde_json::{json, Value};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const DEFAULT_CDP_PORTS: &[u16] = &[9222, 9223, 9229];
const MAX_WS_PAYLOAD_BYTES: usize = 2 * 1024 * 1024;
/// Listening loopback TCP ports accept in <2 ms; keep connect timeout tight so closed
/// ports never stall repeated DOM inspections (especially on Windows loopback SYN retries).
const LOOPBACK_CONNECT_TIMEOUT_MS: u64 = 60;
const OPEN_PORT_CACHE_TTL: Duration = Duration::from_secs(20);

#[derive(Clone)]
struct CachedOpenPorts {
    ports_key: Vec<u16>,
    open_ports: Vec<u16>,
    scanned_at: Instant,
}

static CDP_OPEN_PORT_CACHE: OnceLock<Mutex<Option<CachedOpenPorts>>> = OnceLock::new();

fn cached_open_ports_for(ports: &[u16]) -> Option<Vec<u16>> {
    if ports.len() <= 1 {
        return None;
    }
    let guard = CDP_OPEN_PORT_CACHE.get_or_init(|| Mutex::new(None)).lock().ok()?;
    let entry = guard.as_ref()?;
    if entry.ports_key == ports
        && entry.scanned_at.elapsed() < OPEN_PORT_CACHE_TTL
        && !entry.open_ports.is_empty()
        && entry.open_ports.len() < ports.len()
    {
        Some(entry.open_ports.clone())
    } else {
        None
    }
}

fn store_open_ports_cache(ports: &[u16], open_ports: Vec<u16>) {
    if ports.len() <= 1 {
        return;
    }
    if let Ok(mut guard) = CDP_OPEN_PORT_CACHE.get_or_init(|| Mutex::new(None)).lock() {
        if open_ports.is_empty() || open_ports.len() >= ports.len() {
            *guard = None;
        } else {
            *guard = Some(CachedOpenPorts {
                ports_key: ports.to_vec(),
                open_ports,
                scanned_at: Instant::now(),
            });
        }
    }
}

fn clear_open_ports_cache() {
    if let Ok(mut guard) = CDP_OPEN_PORT_CACHE.get_or_init(|| Mutex::new(None)).lock() {
        *guard = None;
    }
}

fn parse_cdp_ports() -> Vec<u16> {
    for key in ["DIVE_CDP_PORTS", "DIVE_CDP_PORT"] {
        if let Ok(raw) = std::env::var(key) {
            let ports: Vec<u16> = raw
                .split([',', ';', ' '])
                .filter_map(|p| p.trim().parse::<u16>().ok())
                .filter(|&p| p > 0)
                .collect();
            if !ports.is_empty() {
                return ports;
            }
        }
    }
    DEFAULT_CDP_PORTS.to_vec()
}

fn candidate_title_variants(title: &str) -> (String, String) {
    let full = title.trim().to_lowercase();
    let stripped = full
        .rsplit_once(" - ")
        .or_else(|| full.rsplit_once(" — "))
        .map(|(head, _)| head.trim().to_string())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| full.clone());
    (full, stripped)
}

pub(crate) fn parse_bounds(w: &WindowInfo) -> Option<[i32; 4]> {
    let nums: Vec<i32> = w
        .bounds
        .as_deref()?
        .split(',')
        .filter_map(|p| p.trim().parse::<i32>().ok())
        .collect();
    if nums.len() == 4 && nums[2] > nums[0] && nums[3] > nums[1] {
        Some([nums[0], nums[1], nums[2], nums[3]])
    } else {
        None
    }
}

struct CdpTarget {
    port: u16,
    ws_url: String,
    title: String,
}

// Only inspect a unique, exact match. Arbitrary or partial matches can
// expose an unrelated tab when multiple windows or profiles are open.
fn select_cdp_target(target_title: &str, pages: Vec<(u16, Vec<Value>)>) -> Option<CdpTarget> {
    let (full, stripped) = candidate_title_variants(target_title);
    let mut found = None;
    for (port, candidates) in pages {
        for page in candidates {
            if page["type"] != "page" {
                continue;
            }
            let title = page["title"].as_str().unwrap_or("").trim();
            let normalized = title.to_lowercase();
            if title.is_empty() || (normalized != full && normalized != stripped) {
                continue;
            }
            let url = page["url"].as_str().unwrap_or("");
            if url.starts_with("devtools://") || url.contains("-extension://") {
                continue;
            }
            let ws = page["webSocketDebuggerUrl"].as_str()?;
            if found.is_some()
                || !(ws.starts_with(&format!("ws://127.0.0.1:{port}/"))
                    || ws.starts_with(&format!("ws://localhost:{port}/")))
            {
                return None;
            }
            found = Some(CdpTarget {
                port,
                ws_url: ws.to_owned(),
                title: title.to_owned(),
            });
        }
    }
    found
}

fn parse_content_length(hdr: &str) -> Option<usize> {
    for line in hdr.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                return v.trim().parse::<usize>().ok();
            }
        }
    }
    None
}

fn decode_http_body(raw: &[u8]) -> Option<Vec<u8>> {
    let hdr_end = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let hdr = String::from_utf8_lossy(&raw[..hdr_end]);
    let status_ok = hdr
        .lines()
        .next()
        .map(|l| l.contains(" 200 "))
        .unwrap_or(false);
    if !status_ok {
        return None;
    }
    let body = &raw[hdr_end + 4..];
    if let Some(cl) = parse_content_length(&hdr) {
        if body.len() >= cl {
            return Some(body[..cl].to_vec());
        }
        return None;
    }
    if hdr
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        let mut out = Vec::new();
        let mut i = 0usize;
        while i < body.len() {
            let line_rel = body[i..].windows(2).position(|w| w == b"\r\n")?;
            let size_str = std::str::from_utf8(&body[i..i + line_rel])
                .ok()?
                .split(';')
                .next()?
                .trim();
            let sz = usize::from_str_radix(size_str, 16).ok()?;
            i += line_rel + 2;
            if sz == 0 {
                break;
            }
            if i + sz > body.len() {
                return None;
            }
            out.extend_from_slice(&body[i..i + sz]);
            i = (i + sz + 2).min(body.len());
        }
        Some(out)
    } else {
        Some(body.to_vec())
    }
}

async fn fetch_cdp_pages_on_port(port: u16) -> Option<(u16, Vec<Value>)> {
    // Fast loopback connect timeout: listening localhost ports accept in <2 ms, while closed
    // ports on Windows otherwise stall SYN retries for ~2 s.
    let mut stream = match tokio::time::timeout(
        Duration::from_millis(LOOPBACK_CONNECT_TIMEOUT_MS),
        TcpStream::connect(("127.0.0.1", port)),
    )
    .await
    {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            tracing::debug!("cdp port {} connect error: {}", port, e);
            return None;
        }
        Err(_) => {
            tracing::debug!(
                "cdp port {} not listening (>{}ms)",
                port,
                LOOPBACK_CONNECT_TIMEOUT_MS
            );
            return None;
        }
    };
    match tokio::time::timeout(Duration::from_millis(2500), async move {
        let req = format!(
            "GET /json/list HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
            port
        );
        stream.write_all(req.as_bytes()).await.ok()?;
        let mut raw = Vec::with_capacity(8192);
        let mut tmp = [0u8; 4096];
        let mut expected_total: Option<usize> = None;
        let mut is_chunked = false;
        loop {
            let n = stream.read(&mut tmp).await.ok()?;
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&tmp[..n]);
            if raw.len() > MAX_WS_PAYLOAD_BYTES {
                return None;
            }
            if expected_total.is_none() && !is_chunked {
                if let Some(hdr_end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    let hdr = String::from_utf8_lossy(&raw[..hdr_end]);
                    if let Some(cl) = parse_content_length(&hdr) {
                        expected_total = Some(hdr_end + 4 + cl);
                    } else if hdr
                        .to_ascii_lowercase()
                        .contains("transfer-encoding: chunked")
                    {
                        is_chunked = true;
                    }
                }
            }
            // Chromium's CDP HTTP server keeps HTTP/1.1 sockets open even when `Connection: close`
            // is sent — stop reading immediately once Content-Length bytes arrive!
            if let Some(tot) = expected_total {
                if raw.len() >= tot {
                    break;
                }
            } else if is_chunked && raw.ends_with(b"0\r\n\r\n") {
                break;
            }
        }
        let body = decode_http_body(&raw)?;
        let pages: Vec<Value> = serde_json::from_slice(&body).ok()?;
        Some((port, pages))
    })
    .await
    {
        Ok(Some(res)) => Some(res),
        Ok(None) => {
            tracing::warn!("cdp port {} /json/list parse/empty response", port);
            None
        }
        Err(_) => {
            tracing::warn!("cdp port {} /json/list read timed out (>2500ms)", port);
            None
        }
    }
}

async fn discover_cdp_target(target_title: &str, ports: &[u16]) -> Option<CdpTarget> {
    // Fast path: when a prior full scan found a strict subset of open CDP ports (e.g. only 9222
    // listening while 9223/9229 are closed), probe only the cached open port(s) first so repeated
    // `inspect_dom` calls skip closed-port connect stalls completely. Fall back to a full scan if
    // the cached port(s) stop responding or fail to yield a unique match.
    if let Some(cached) = cached_open_ports_for(ports) {
        let fast_results: Vec<(u16, Vec<Value>)> =
            join_all(cached.iter().copied().map(fetch_cdp_pages_on_port))
                .await
                .into_iter()
                .flatten()
                .collect();
        if fast_results.len() == cached.len() {
            if let Some(hit) = select_cdp_target(target_title, fast_results) {
                return Some(hit);
            }
        }
        clear_open_ports_cache();
    }

    let results: Vec<(u16, Vec<Value>)> =
        join_all(ports.iter().copied().map(fetch_cdp_pages_on_port))
            .await
            .into_iter()
            .flatten()
            .collect();
    let open_ports: Vec<u16> = results.iter().map(|(p, _)| *p).collect();
    store_open_ports_cache(ports, open_ports);
    select_cdp_target(target_title, results)
}

fn encode_ws_client_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
    // Localhost-only RFC 6455 masked client frame (FIN=1, MASK=1).
    let mask = [0x37u8, 0xfa, 0x21, 0x3d];
    let mut frame = Vec::with_capacity(payload.len() + 14);
    frame.push(0x80 | (opcode & 0x0f));
    let len = payload.len();
    if len < 126 {
        frame.push(0x80 | (len as u8));
    } else if len <= u16::MAX as usize {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        frame.push(0x80 | 127);
        frame.extend_from_slice(&(len as u64).to_be_bytes());
    }
    frame.extend_from_slice(&mask);
    for (i, &b) in payload.iter().enumerate() {
        frame.push(b ^ mask[i & 3]);
    }
    frame
}

async fn read_exact_buffered(
    stream: &mut TcpStream,
    extra: &mut Vec<u8>,
    n: usize,
) -> Result<Vec<u8>> {
    while extra.len() < n {
        let mut buf = [0u8; 8192];
        let got = stream.read(&mut buf).await?;
        if got == 0 {
            return Err(anyhow!("CDP WebSocket closed prematurely"));
        }
        extra.extend_from_slice(&buf[..got]);
    }
    let tail = extra.split_off(n);
    Ok(std::mem::replace(extra, tail))
}

async fn cdp_eval_readonly(ws_url: &str, expression: &str) -> Result<Value> {
    let rest = ws_url
        .strip_prefix("ws://")
        .ok_or_else(|| anyhow!("Unsupported CDP WebSocket URL"))?;
    let (host_port, path_part) = rest
        .split_once('/')
        .ok_or_else(|| anyhow!("Malformed CDP WebSocket URL"))?;
    let (host, port_s) = host_port
        .split_once(':')
        .ok_or_else(|| anyhow!("Missing CDP WebSocket port"))?;
    if host != "127.0.0.1" && host != "localhost" {
        return Err(anyhow!("Refusing non-localhost CDP WebSocket host"));
    }
    let port: u16 = port_s.parse()?;
    let path = format!("/{}", path_part);

    tokio::time::timeout(Duration::from_secs(3), async move {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await?;
        let key = base64::engine::general_purpose::STANDARD.encode(b"kvdive-cdp-01234");
        let req = format!(
            "GET {} HTTP/1.1\r\nHost: {}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {}\r\nSec-WebSocket-Version: 13\r\n\r\n",
            path, host_port, key
        );
        stream.write_all(req.as_bytes()).await?;

        let mut hdr_buf = Vec::with_capacity(1024);
        let mut tmp = [0u8; 2048];
        let hdr_end = loop {
            let n = stream.read(&mut tmp).await?;
            if n == 0 {
                return Err(anyhow!("CDP handshake EOF"));
            }
            hdr_buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = hdr_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
            if hdr_buf.len() > 16384 {
                return Err(anyhow!("CDP handshake header too large"));
            }
        };
        let hdr_str = String::from_utf8_lossy(&hdr_buf[..hdr_end]);
        if !hdr_str.contains("101") {
            return Err(anyhow!("CDP WebSocket upgrade rejected"));
        }
        let mut extra = hdr_buf.split_off(hdr_end);

        let rpc = json!({
            "id": 1,
            "method": "Runtime.evaluate",
            "params": {
                "expression": expression,
                "returnByValue": true,
                "awaitPromise": false
            }
        });
        let rpc_bytes = serde_json::to_vec(&rpc)?;
        stream
            .write_all(&encode_ws_client_frame(0x1, &rpc_bytes))
            .await?;

        let mut msg_accum: Vec<u8> = Vec::new();
        loop {
            let h2 = read_exact_buffered(&mut stream, &mut extra, 2).await?;
            let fin = (h2[0] & 0x80) != 0;
            let opcode = h2[0] & 0x0f;
            let masked = (h2[1] & 0x80) != 0;
            let mut len = (h2[1] & 0x7f) as usize;
            if len == 126 {
                let b = read_exact_buffered(&mut stream, &mut extra, 2).await?;
                len = u16::from_be_bytes([b[0], b[1]]) as usize;
            } else if len == 127 {
                let b = read_exact_buffered(&mut stream, &mut extra, 8).await?;
                len = u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]) as usize;
            }
            if len > MAX_WS_PAYLOAD_BYTES {
                return Err(anyhow!("CDP WebSocket frame too large: {} bytes", len));
            }
            let mask_key = if masked {
                let m = read_exact_buffered(&mut stream, &mut extra, 4).await?;
                Some([m[0], m[1], m[2], m[3]])
            } else {
                None
            };
            let mut data = read_exact_buffered(&mut stream, &mut extra, len).await?;
            if let Some(mk) = mask_key {
                for (i, b) in data.iter_mut().enumerate() {
                    *b ^= mk[i & 3];
                }
            }
            match opcode {
                0x8 => return Err(anyhow!("CDP WebSocket closed before response")),
                0x9 => {
                    let _ = stream.write_all(&encode_ws_client_frame(0xA, &data)).await;
                }
                0xA => {}
                0x1 | 0x0 => {
                    msg_accum.extend_from_slice(&data);
                    if fin {
                        let parsed: Value = serde_json::from_slice(&msg_accum)?;
                        msg_accum.clear();
                        if parsed.get("id").and_then(|v| v.as_i64()) == Some(1) {
                            let _ = stream.write_all(&encode_ws_client_frame(0x8, &[])).await;
                            return Ok(parsed
                                .get("result")
                                .and_then(|r| r.get("result"))
                                .and_then(|r| r.get("value"))
                                .cloned()
                                .unwrap_or(Value::Null));
                        }
                    }
                }
                _ => {}
            }
        }
    })
    .await
    .map_err(|_| anyhow!("CDP Runtime.evaluate timed out"))?
}

fn build_dom_inspect_js(
    expected_title: &str,
    win_bounds: Option<[i32; 4]>,
    filter: &str,
    selector: &str,
    max_items: usize,
) -> String {
    let wb_json = match win_bounds {
        Some([l, t, r, b]) => json!([l, t, r, b]),
        None => Value::Null,
    };
    let filter_json = serde_json::to_string(filter).unwrap_or_else(|_| "\"\"".into());
    let sel_json = serde_json::to_string(selector).unwrap_or_else(|_| "\"\"".into());
    format!(
        r#"(() => {{
  // Recheck before reading the page. The tab can change after discovery.
  if (document.visibilityState !== 'visible' || document.title.trim() !== {expected_title}) {{
    return {{ error: 'Browser target changed or is not visible' }};
  }}
  const wb = {wb_json};
  const filter = ({filter_json}).trim().toLowerCase();
  const customSel = ({sel_json}).trim();
  const maxItems = {max_items};
  const vw = window.innerWidth || 1;
  const vh = window.innerHeight || 1;
  const dpr = window.devicePixelRatio || 1;
  const ow = window.outerWidth || vw;
  const oh = window.outerHeight || vh;
  let winCssW = ow, winCssH = oh;
  if (wb && wb.length === 4 && wb[2] > wb[0] && wb[3] > wb[1]) {{
    winCssW = (wb[2] - wb[0]) / dpr;
    winCssH = (wb[3] - wb[1]) / dpr;
  }}
  const offX = Math.max(0, (winCssW - vw) / 2);
  const bottomBorder = Math.min(offX, 12);
  const offY = Math.max(0, winCssH - vh - bottomBorder);
  const toWinX = (x) => Math.max(0, Math.min(1000, Math.round(((offX + x) * 1000) / Math.max(1, winCssW))));
  const toWinY = (y) => Math.max(0, Math.min(1000, Math.round(((offY + y) * 1000) / Math.max(1, winCssH))));

  const cssPath = (el) => {{
    if (el.id) return '#' + el.id;
    const tag = el.tagName.toLowerCase();
    const cls = typeof el.className === 'string'
      ? el.className.trim().split(/\s+/).filter(Boolean).slice(0, 2).join('.')
      : '';
    return cls ? (tag + '.' + cls) : tag;
  }};

  const fields = 'input, textarea, select, option, [contenteditable], [role~="textbox" i], [role~="searchbox" i], [role~="combobox" i]';
  const defaultSel = 'button, a, input, textarea, select, [role="button"], [role="tab"], [role="menuitem"], [role="slider"], [role="separator"], [role="switch"], [role="checkbox"], [role="radio"], [role="option"], [role="list"], [role="listbox"], [role="combobox"], [role="searchbox"], [role="textbox"], [draggable="true"], [contenteditable="true"], h1, h2, h3, h4, label, [data-testid], [data-card], [data-tool]';

  // Bounded recursive traversal across open Shadow DOM roots and same-origin iframes
  // (max depth 6, max 80 nested roots) so modern Web Components and embedded app frames
  // expose pixel-exact geometry without stalling on huge documents.
  const collectDeep = (root, sel, ox, oy, depth, state, out, seen) => {{
    if (!root || depth > 6 || state.roots >= 80) return;
    state.roots++;
    let matched = [];
    try {{
      matched = root.querySelectorAll(sel);
    }} catch (e) {{
      if (depth === 0) throw e;
      return;
    }}
    for (const el of matched) {{
      if (!seen.has(el)) {{
        seen.add(el);
        out.push({{ el, ox, oy, root }});
      }}
    }}
    let allNodes = [];
    try {{
      allNodes = root.querySelectorAll('*');
    }} catch (_e) {{
      return;
    }}
    const cap = Math.min(allNodes.length, 2500);
    for (let i = 0; i < cap && state.roots < 80; i++) {{
      const ch = allNodes[i];
      if (ch.shadowRoot) {{
        collectDeep(ch.shadowRoot, sel, ox, oy, depth + 1, state, out, seen);
      }} else if (ch.tagName === 'IFRAME') {{
        try {{
          const idoc = ch.contentDocument;
          if (idoc) {{
            const ir = ch.getBoundingClientRect();
            if (ir.width >= 8 && ir.height >= 8) {{
              collectDeep(idoc, sel, ox + ir.left, oy + ir.top, depth + 1, state, out, seen);
            }}
          }}
        }} catch (_e) {{}}
      }}
    }}
  }};

  const isInsideFieldDeep = (el) => {{
    let cur = el;
    let hops = 0;
    while (cur && hops < 24) {{
      hops++;
      if (cur.nodeType === 1) {{
        if (cur.isContentEditable) return true;
        try {{
          if (cur.matches && cur.matches(fields)) return true;
        }} catch (_e) {{}}
      }}
      if (cur.parentElement) {{
        cur = cur.parentElement;
      }} else {{
        const rn = cur.getRootNode ? cur.getRootNode() : null;
        cur = (rn && rn.host) ? rn.host : null;
      }}
    }}
    return false;
  }};

  const containsFieldDeep = (el, depth) => {{
    if (!el || depth > 4) return false;
    try {{
      if (el.querySelector && el.querySelector(fields)) return true;
    }} catch (_e) {{}}
    if (el.shadowRoot) {{
      try {{
        if (el.shadowRoot.querySelector(fields)) return true;
      }} catch (_e) {{}}
      let sub = [];
      try {{
        sub = el.shadowRoot.querySelectorAll('*');
      }} catch (_e) {{}}
      const lim = Math.min(sub.length, 200);
      for (let i = 0; i < lim; i++) {{
        if (sub[i].shadowRoot && containsFieldDeep(sub[i], depth + 1)) return true;
      }}
    }}
    return false;
  }};

  const deepElementFromPoint = (root, rx, ry) => {{
    if (!root || typeof root.elementFromPoint !== 'function') return null;
    let hit = root.elementFromPoint(rx, ry);
    let hops = 0;
    while (hit && hit.shadowRoot && typeof hit.shadowRoot.elementFromPoint === 'function' && hops < 8) {{
      hops++;
      const inner = hit.shadowRoot.elementFromPoint(rx, ry);
      if (!inner || inner === hit) break;
      hit = inner;
    }}
    return hit;
  }};

  const canvasRefs = [];
  collectDeep(document, 'canvas', 0, 0, 0, {{ roots: 0 }}, canvasRefs, new Set());
  const canvases = [];
  for (const {{ el: c, ox, oy }} of canvasRefs) {{
    const r = c.getBoundingClientRect();
    const l = r.left + ox, t = r.top + oy, rt = r.right + ox, b = r.bottom + oy;
    if (r.width >= 40 && r.height >= 40 && b > 0 && t < vh && rt > 0 && l < vw) {{
      canvases.push({{
        id: c.id || '',
        win_box: [toWinX(l), toWinY(t), toWinX(rt), toWinY(b)]
      }});
    }}
  }}

  const nodeRefs = [];
  try {{
    collectDeep(document, customSel || defaultSel, 0, 0, 0, {{ roots: 0 }}, nodeRefs, new Set());
  }} catch (e) {{
    return {{ error: 'invalid CSS selector' }};
  }}

  // Block form text at its source, including custom selector results, Shadow DOM
  // wrappers, and ancestor innerText. Numeric sliders still expose their position.
  const items = [];
  for (const {{ el, ox, oy, root }} of nodeRefs) {{
    const r = el.getBoundingClientRect();
    const l = r.left + ox, t = r.top + oy, rt = r.right + ox, b = r.bottom + oy;
    if (r.width < 4 || r.height < 4 || b <= 0 || t >= vh || rt <= 0 || l >= vw) continue;
    const st = getComputedStyle(el);
    if (st.display === 'none' || st.visibility === 'hidden' || parseFloat(st.opacity) < 0.05) continue;
    const tag = el.tagName.toLowerCase();
    const role = el.getAttribute('role') || '';
    const field = isInsideFieldDeep(el);
    const slider = tag === 'input' && el.type === 'range';
    const mutableText = field || containsFieldDeep(el, 0);
    const text = mutableText ? '' : (el.innerText || '').replace(/\s+/g, ' ').trim().slice(0, 64);
    const label = mutableText && !slider ? '' :
      (el.getAttribute('aria-label') || el.getAttribute('title') || '').trim().slice(0, 64);
    const val = slider && Number.isFinite(el.valueAsNumber) ? String(el.valueAsNumber) : '';
    const sel = mutableText && !slider ? tag : cssPath(el);
    if (filter) {{
      const hay = (tag + ' ' + role + ' ' + text + ' ' + label + ' ' + val + ' ' + sel).toLowerCase();
      if (!hay.includes(filter)) continue;
    }}
    const cx = l + r.width / 2;
    const cy = t + r.height / 2;
    const hitRoot = (root && root.nodeType === 9) ? root : (el.ownerDocument || document);
    const topHit = deepElementFromPoint(hitRoot, cx - ox, cy - oy);
    const occluded = !!(topHit && topHit !== el && !el.contains(topHit) && !topHit.contains(el));
    const entry = {{
      tag,
      sel,
      win_pt: [toWinX(cx), toWinY(cy)],
      win_box: [toWinX(l), toWinY(t), toWinX(rt), toWinY(b)],
    }};
    if (role) entry.role = role;
    if (text) entry.text = text;
    if (label && label !== text) entry.label = label;
    if (val) entry.value = val;
    if (tag === 'input') entry.input_type = el.type;
    if (slider) {{
      entry.range = [Number(el.min || 0), Number(el.max || 100)];
    }} else if (!field && (role === 'slider' || role === 'separator')) {{
      const vmin = el.getAttribute('aria-valuemin');
      const vmax = el.getAttribute('aria-valuemax');
      const vnow = el.getAttribute('aria-valuenow');
      if (vmin !== null && vmax !== null && vmin !== '' && vmax !== '') {{
        const nmin = Number(vmin);
        const nmax = Number(vmax);
        if (!Number.isNaN(nmin) && !Number.isNaN(nmax)) entry.range = [nmin, nmax];
      }}
      if (vnow !== null && vnow.trim() && Number.isFinite(Number(vnow))) {{
        entry.value = String(Number(vnow));
      }}
    }}
    if (occluded) entry.occluded = true;
    if (el.disabled) entry.disabled = true;
    if (el.getAttribute('draggable') === 'true') entry.draggable = true;
    if (el.classList && el.classList.contains('active')) entry.active = true;
    if (el.getAttribute('aria-pressed') === 'true' || el.getAttribute('aria-selected') === 'true' || el.getAttribute('aria-checked') === 'true' || el.checked) entry.selected = true;
    items.push({{ row: Math.floor(t / 24), left: Math.round(l), entry }});
  }}
  items.sort((a, b) => (a.row - b.row) || (a.left - b.left));
  const total = items.length;
  return {{
    url: ['http:', 'https:'].includes(location.protocol) ? location.origin : '',
    viewport: {{ w: vw, h: vh, dpr, scrollX: Math.round(scrollX), scrollY: Math.round(scrollY), scrollH: document.documentElement.scrollHeight }},
    canvases,
    total_matched: total,
    elements: items.slice(0, maxItems).map((it) => it.entry)
  }};
}})()"#,
        expected_title = json!(expected_title),
        wb_json = wb_json,
        filter_json = filter_json,
        sel_json = sel_json,
        max_items = max_items,
    )
}

/// Probe which configured local CDP ports currently respond to `/json/list`.
pub async fn probe_cdp_ports_open() -> Vec<u16> {
    let ports = parse_cdp_ports();
    let results = join_all(ports.into_iter().map(fetch_cdp_pages_on_port)).await;
    results
        .into_iter()
        .flatten()
        .map(|(port, _)| port)
        .collect()
}

/// Inspect live DOM layout and exact `0..1000` window-mapped element coordinates of a browser
/// window. Tries the localhost Browser DOM Bridge extension first (`127.0.0.1:18203`, works in
/// normal default profiles without `--remote-debugging-port`), then falls back to local CDP ports
/// (`9222, 9223, 9229`). Cleanly reports `cdp_available: false` when neither bridge is active.
pub async fn inspect_browser_dom(
    target: &WindowInfo,
    filter: &str,
    selector: &str,
    max_items: usize,
) -> (String, bool) {
    if let Some(res) =
        crate::grounding::browser_bridge::inspect_via_bridge(target, filter, selector, max_items)
            .await
    {
        return res;
    }
    let ports = parse_cdp_ports();
    inspect_browser_dom_on_ports(target, filter, selector, max_items, &ports).await
}

pub async fn inspect_browser_dom_on_ports(
    target: &WindowInfo,
    filter: &str,
    selector: &str,
    max_items: usize,
    ports: &[u16],
) -> (String, bool) {
    let clamped_max = max_items.clamp(1, 120);
    let Some(CdpTarget {
        port,
        ws_url,
        title,
    }) = discover_cdp_target(&target.title, ports).await
    else {
        return (
            json!({
                "ok": false,
                "cdp_available": false,
                "hint": "No unique matching local browser tab. Fall back to inspect_window for accessible controls and screenshot(region=[x1,y1,x2,y2]) for high-resolution layout/alignment inspection."
            })
            .to_string(),
            false,
        );
    };
    let expr = build_dom_inspect_js(&title, parse_bounds(target), filter, selector, clamped_max);
    match cdp_eval_readonly(&ws_url, &expr).await {
        Ok(val) => {
            if !val.is_object() || val.get("error").is_some() {
                return (
                    json!({"ok": false, "cdp_available": true, "port": port, "error": "DOM unavailable: verify the active tab and selector"})
                        .to_string(),
                    true,
                );
            }
            (
                json!({
                    "ok": true,
                    "cdp_available": true,
                    "bridge": "cdp",
                    "port": port,
                    "window_id": target.id,
                    "coord_note": "win_pt=[cx,cy] and win_box=[x1,y1,x2,y2] are exact normalized 0..1000 window coordinates — pass directly into click_point(x, y, refine=false) or drag_point.",
                    "dom": val,
                })
                .to_string(),
                false,
            )
        }
        Err(_) => (
            json!({
                "ok": false,
                "cdp_available": false,
                "port": port,
                "error": "DOM inspection failed",
                "hint": "CDP evaluation failed; fall back to inspect_window and screenshot(region=...)."
            })
            .to_string(),
            false,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use tokio::net::TcpListener;

    #[test]
    fn require_one_matching_local_tab() {
        let page = |title: &str| {
            json!({
                "type": "page", "title": title, "url": "https://example.invalid/",
                "webSocketDebuggerUrl": "ws://127.0.0.1:9001/devtools/page/mock"
            })
        };
        let select = |tabs| select_cdp_target("Accounts - Browser", vec![(9001, tabs)]);
        assert!(select(vec![page("Account"), page("Other")]).is_none());
        assert!(select(vec![page("")]).is_none());
        assert!(select(vec![page("Accounts"), page("Accounts")]).is_none());
        let mut wrong_port = page("Accounts");
        wrong_port["webSocketDebuggerUrl"] = json!("ws://localhost:9002/devtools/page/mock");
        assert!(select(vec![wrong_port]).is_none());
        let found = select(vec![page("Other"), page("Accounts")]).unwrap();
        assert_eq!(found.title, "Accounts");
    }

    fn mock_ws_accept_header() -> String {
        // Minimal valid 101 handshake reply (our client checks HTTP 101 status).
        let digest = Sha256::digest(b"mock-cdp-accept");
        base64::engine::general_purpose::STANDARD.encode(&digest[..20])
    }

    fn encode_ws_server_text(payload: &[u8]) -> Vec<u8> {
        let mut frame = Vec::with_capacity(payload.len() + 10);
        frame.push(0x81);
        if payload.len() < 126 {
            frame.push(payload.len() as u8);
        } else {
            frame.push(126);
            frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        }
        frame.extend_from_slice(payload);
        frame
    }

    #[tokio::test]
    async fn inspect_browser_dom_connects_to_mock_cdp_and_returns_geometry() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                if req.starts_with("GET /json/list") {
                    let body = json!([{
                        "type": "page",
                        "title": "Dashboard Layout",
                        "url": "http://127.0.0.1:8080/dashboard",
                        "webSocketDebuggerUrl": format!("ws://127.0.0.1:{}/devtools/page/1", port)
                    }])
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    // Keep socket open like real Chromium CDP keep-alive to prove client stops
                    // immediately on Content-Length without waiting for EOF!
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        drop(sock);
                    });
                } else if req.contains("Upgrade: websocket") {
                    let resp = format!(
                        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
                        mock_ws_accept_header()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let mut ws_in = [0u8; 32768];
                    let _ = sock.read(&mut ws_in).await;
                    let payload = json!({
                        "id": 1,
                        "result": {
                            "result": {
                                "type": "object",
                                "value": {
                                    "url": "http://127.0.0.1:8080",
                                    "viewport": {"w": 1600, "h": 872, "dpr": 2},
                                    "canvases": [],
                                    "total_matched": 1,
                                    "elements": [{
                                        "tag": "button",
                                        "sel": "#align-center",
                                        "label": "Center Align",
                                        "win_pt": [520, 145],
                                        "win_box": [508, 132, 532, 158]
                                    }]
                                }
                            }
                        }
                    })
                    .to_string();
                    let _ = sock
                        .write_all(&encode_ws_server_text(payload.as_bytes()))
                        .await;
                    // Drain client close frame before dropping socket so Windows TCP does not
                    // send RST while unread request bytes or in-flight reply bytes remain buffered.
                    let _ = tokio::time::timeout(
                        Duration::from_millis(250),
                        sock.read(&mut ws_in),
                    )
                    .await;
                }
            }
        });

        let win = WindowInfo {
            id: "100".into(),
            name: "chrome".into(),
            title: "Dashboard Layout - Google Chrome".into(),
            bounds: Some("0,0,3200,1920".into()),
            active: true,
            ..Default::default()
        };
        let (out, is_err) = inspect_browser_dom_on_ports(&win, "center", "", 40, &[port]).await;
        assert!(!is_err, "expected ok DOM reply: {}", out);
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["ok"], true);
        assert_eq!(parsed["cdp_available"], true);
        assert_eq!(parsed["dom"]["elements"][0]["label"], "Center Align");
        assert_eq!(parsed["dom"]["elements"][0]["win_pt"], json!([520, 145]));
        srv.abort();
    }

    #[tokio::test]
    async fn inspect_browser_dom_reports_unavailable_cleanly_when_no_cdp_port_open() {
        // Bind and immediately drop a port so nothing listens on it
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_port = listener.local_addr().unwrap().port();
        drop(listener);
        let win = WindowInfo {
            id: "100".into(),
            name: "chrome".into(),
            title: "Normal Tab - Google Chrome".into(),
            active: true,
            ..Default::default()
        };
        let (out, is_err) = inspect_browser_dom_on_ports(&win, "", "", 40, &[closed_port]).await;
        assert!(!is_err);
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["cdp_available"], false);
        assert!(parsed["hint"].as_str().unwrap_or("").contains("screenshot"));
    }

    #[test]
    fn build_dom_inspect_js_includes_aria_roles_and_unifies_0_to_1000_coords() {
        let js = build_dom_inspect_js("Dashboard Layout", Some([0, 0, 2560, 1440]), "", "", 60);
        assert!(js.contains(r#"[role="separator"]"#));
        assert!(js.contains(r#"[role="switch"]"#));
        assert!(js.contains("aria-valuemin"));
        assert!(js.contains("aria-valuemax"));
        assert!(js.contains("aria-valuenow"));
        assert!(js.contains("aria-checked"));
        assert!(js.contains("shadowRoot"));
        assert!(js.contains("contentDocument"));
        assert!(js.contains("deepElementFromPoint"));
        assert!(js.contains("containsFieldDeep"));
        assert!(
            !js.contains("css_box"),
            "element output should expose only unified 0..1000 win_pt/win_box coordinates"
        );
    }

    #[tokio::test]
    async fn discover_cdp_target_caches_open_port_and_recovers_on_port_change() {
        let spawn_mock = |title: &'static str| async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let handle = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener.accept().await else {
                        break;
                    };
                    let mut buf = [0u8; 2048];
                    let _ = sock.read(&mut buf).await;
                    let body = json!([{
                        "type": "page",
                        "title": title,
                        "url": "https://example.com/",
                        "webSocketDebuggerUrl": format!("ws://127.0.0.1:{}/devtools/page/1", port)
                    }])
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            });
            (port, handle)
        };

        let (p1, h1) = spawn_mock("Cached Tab").await;
        let closed_l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_port = closed_l.local_addr().unwrap().port();
        drop(closed_l);

        let ports = [p1, closed_port];
        let first = discover_cdp_target("Cached Tab", &ports)
            .await
            .expect("initial scan should find p1");
        assert_eq!(first.port, p1);
        assert_eq!(cached_open_ports_for(&ports), Some(vec![p1]));

        // Second call hits cached open port p1 directly.
        let second = discover_cdp_target("Cached Tab", &ports)
            .await
            .expect("cached scan should find p1");
        assert_eq!(second.port, p1);

        // If p1 shuts down and another port in the list starts serving the tab, cache recovers.
        h1.abort();
        let (p2, h2) = spawn_mock("Moved Tab").await;
        let ports2 = [p1, p2];
        store_open_ports_cache(&ports2, vec![p1]);
        let recovered = discover_cdp_target("Moved Tab", &ports2)
            .await
            .expect("fallback full scan should discover newly open p2");
        assert_eq!(recovered.port, p2);
        assert_eq!(cached_open_ports_for(&ports2), Some(vec![p2]));
        h2.abort();
    }
}
