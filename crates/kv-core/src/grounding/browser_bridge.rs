//! Localhost WebSocket Browser DOM Bridge (`127.0.0.1:18203`).
//!
//! Allows a lightweight Manifest V3 browser extension running inside the user's normal everyday
//! browser profile (without restarting the browser or opening `--remote-debugging-port`) to serve
//! read-only, privacy-hardened DOM layout geometry to `inspect_dom`.
//!
//! Security invariants:
//! - Loopback-only (`127.0.0.1`).
//! - WebSocket upgrade strictly validates `Origin` (accepting only browser extension schemes
//!   `*-extension://` / `extension://`, or absent `Origin` for native clients) to prevent
//!   Cross-Site WebSocket Hijacking (CSWSH) from arbitrary web pages.
//! - Optional shared-secret token via `DIVE_BROWSER_BRIDGE_TOKEN`.
//! - Unique-tab-match & read-only field redaction mirror `grounding::dom` and `dom_privacy.rs`.

use crate::grounding::dom::parse_bounds;
use crate::types::WindowInfo;
use anyhow::{anyhow, Result};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, Mutex};

pub const DEFAULT_BROWSER_BRIDGE_PORT: u16 = 18203;
const MAX_BRIDGE_PAYLOAD_BYTES: usize = 2 * 1024 * 1024;
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// Pure-Rust RFC 3174 SHA-1 used exclusively for RFC 6455 `Sec-WebSocket-Accept` handshake
/// calculation (zero extra crate dependencies).
fn sha1_digest(input: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [
        0x6745_2301,
        0xEFCD_AB89,
        0x98BA_DCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];
    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut msg = input.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 80];
    for chunk in msg.as_chunks::<64>().0 {
        for (i, slot) in w.iter_mut().take(16).enumerate() {
            let j = i * 4;
            *slot = u32::from_be_bytes([chunk[j], chunk[j + 1], chunk[j + 2], chunk[j + 3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }

    let mut out = [0u8; 20];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

pub(crate) fn ws_accept_key(client_key: &str) -> String {
    let mut buf = String::with_capacity(client_key.len() + WS_GUID.len());
    buf.push_str(client_key.trim());
    buf.push_str(WS_GUID);
    base64::engine::general_purpose::STANDARD.encode(sha1_digest(buf.as_bytes()))
}

/// Strictly permit only browser extension origins (`*-extension://...` / `extension://...`)
/// or absent `Origin` (native localhost tools), rejecting all web origins (`http://`, `https://`,
/// `file://`, `null`, etc.) to block Cross-Site WebSocket Hijacking.
pub(crate) fn is_allowed_bridge_origin(origin: Option<&str>) -> bool {
    let Some(raw) = origin.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    let low = raw.to_ascii_lowercase();
    let Some((scheme, host)) = low.split_once("://") else {
        return false;
    };
    let scheme_ok = scheme == "extension"
        || (scheme.ends_with("-extension")
            && scheme.len() > "-extension".len()
            && scheme
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b == b'-'));
    let host_clean = host.trim_end_matches('/');
    let host_ok = !host_clean.is_empty()
        && !host_clean.contains('/')
        && host_clean
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    scheme_ok && host_ok
}

pub fn configured_bridge_port() -> Option<u16> {
    match std::env::var("DIVE_BROWSER_BRIDGE_PORT") {
        Ok(raw) => {
            let trimmed = raw.trim();
            if trimmed == "0" || trimmed.eq_ignore_ascii_case("off") {
                None
            } else {
                trimmed.parse::<u16>().ok().filter(|&p| p > 0)
            }
        }
        Err(_) => Some(DEFAULT_BROWSER_BRIDGE_PORT),
    }
}

fn configured_bridge_token() -> Option<String> {
    std::env::var("DIVE_BROWSER_BRIDGE_TOKEN")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BridgeHealth {
    pub ok: bool,
    pub connected: bool,
    pub clients: usize,
    pub port: u16,
    pub bridge: String,
}

type ClientTx = mpsc::UnboundedSender<Vec<u8>>;
type PendingMap = HashMap<(u64, u64), oneshot::Sender<Value>>;

struct BridgeHub {
    port: u16,
    token: Option<String>,
    next_client_id: AtomicU64,
    next_req_id: AtomicU64,
    clients: Mutex<HashMap<u64, ClientTx>>,
    pending: Mutex<PendingMap>,
}

impl BridgeHub {
    fn new(port: u16, token: Option<String>) -> Self {
        Self {
            port,
            token,
            next_client_id: AtomicU64::new(1),
            next_req_id: AtomicU64::new(1),
            clients: Mutex::new(HashMap::new()),
            pending: Mutex::new(HashMap::new()),
        }
    }

    async fn client_count(&self) -> usize {
        self.clients.lock().await.len()
    }

    async fn inspect_dom(
        &self,
        target: &WindowInfo,
        filter: &str,
        selector: &str,
        max_items: usize,
    ) -> Option<(String, bool)> {
        let client_list: Vec<(u64, ClientTx)> = {
            let guard = self.clients.lock().await;
            if guard.is_empty() {
                return None;
            }
            guard.iter().map(|(&id, tx)| (id, tx.clone())).collect()
        };

        let req_id = self.next_req_id.fetch_add(1, Ordering::Relaxed);
        let wb = parse_bounds(target);
        let payload = json!({
            "id": req_id,
            "op": "inspect_dom",
            "target_title": target.title,
            "win_bounds": wb,
            "filter": filter,
            "selector": selector,
            "max_items": max_items.clamp(1, 120),
        });
        let frame = encode_ws_server_frame(0x1, payload.to_string().as_bytes());

        let mut receivers = Vec::with_capacity(client_list.len());
        {
            let mut pend = self.pending.lock().await;
            for (cid, tx) in client_list {
                let (otx, orx) = oneshot::channel();
                pend.insert((cid, req_id), otx);
                if tx.send(frame.clone()).is_ok() {
                    receivers.push((cid, orx));
                } else {
                    pend.remove(&(cid, req_id));
                }
            }
        }
        if receivers.is_empty() {
            return None;
        }

        let mut matched_dom: Option<Value> = None;
        let mut match_count = 0usize;
        let mut selector_err = false;
        let deadline = tokio::time::Instant::now() + Duration::from_millis(2200);

        for (cid, rx) in receivers {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            if rem.is_zero() {
                self.pending.lock().await.remove(&(cid, req_id));
                continue;
            }
            match tokio::time::timeout(rem, rx).await {
                Ok(Ok(val)) => {
                    if val.get("ok").and_then(|v| v.as_bool()) == Some(true) {
                        if let Some(dom) = val.get("dom").filter(|d| d.is_object()) {
                            match_count += 1;
                            if match_count == 1 {
                                matched_dom = Some(dom.clone());
                            }
                        }
                    } else if val
                        .get("error")
                        .and_then(|v| v.as_str())
                        .is_some_and(|e| e.to_ascii_lowercase().contains("invalid css selector"))
                    {
                        selector_err = true;
                    }
                }
                _ => {
                    self.pending.lock().await.remove(&(cid, req_id));
                }
            }
        }

        if selector_err && match_count == 0 {
            return Some((
                json!({
                    "ok": false,
                    "cdp_available": true,
                    "bridge": "extension",
                    "port": self.port,
                    "error": "DOM unavailable: verify the active tab and selector"
                })
                .to_string(),
                true,
            ));
        }

        // Preserve strict unique-match guarantee when multiple browser extensions are connected.
        if match_count != 1 {
            return None;
        }

        let dom = matched_dom?;
        Some((
            json!({
                "ok": true,
                "cdp_available": true,
                "bridge": "extension",
                "port": self.port,
                "window_id": target.id,
                "coord_note": "win_pt=[cx,cy] and win_box=[x1,y1,x2,y2] are exact normalized 0..1000 window coordinates — pass directly into click_point(x, y, refine=false) or drag_point.",
                "dom": dom,
            })
            .to_string(),
            false,
        ))
    }
}

fn encode_ws_server_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(payload.len() + 10);
    frame.push(0x80 | (opcode & 0x0f));
    let len = payload.len();
    if len < 126 {
        frame.push(len as u8);
    } else if len <= u16::MAX as usize {
        frame.push(126);
        frame.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        frame.push(127);
        frame.extend_from_slice(&(len as u64).to_be_bytes());
    }
    frame.extend_from_slice(payload);
    frame
}

fn parse_query_token(path_and_query: &str) -> Option<String> {
    let (_, query) = path_and_query.split_once('?')?;
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == "token" && !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

async fn read_exact_buf(
    reader: &mut tokio::net::tcp::OwnedReadHalf,
    extra: &mut Vec<u8>,
    n: usize,
) -> Result<Vec<u8>> {
    while extra.len() < n {
        let mut tmp = [0u8; 4096];
        let got = reader.read(&mut tmp).await?;
        if got == 0 {
            return Err(anyhow!("EOF"));
        }
        extra.extend_from_slice(&tmp[..got]);
    }
    let tail = extra.split_off(n);
    Ok(std::mem::replace(extra, tail))
}

async fn handle_bridge_conn(mut stream: TcpStream, hub: Arc<BridgeHub>) {
    let mut hdr_buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 2048];
    let hdr_end = match tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let n = stream.read(&mut tmp).await.ok()?;
            if n == 0 {
                return None;
            }
            hdr_buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = hdr_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                return Some(pos + 4);
            }
            if hdr_buf.len() > 16384 {
                return None;
            }
        }
    })
    .await
    {
        Ok(Some(pos)) => pos,
        _ => return,
    };

    let hdr_str = String::from_utf8_lossy(&hdr_buf[..hdr_end]).into_owned();
    let mut extra = hdr_buf.split_off(hdr_end);
    let mut lines = hdr_str.lines();
    let req_line = lines.next().unwrap_or("");
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path_query = parts.next().unwrap_or("");
    let path_only = path_query.split('?').next().unwrap_or(path_query);

    let mut headers: HashMap<String, String> = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    if method != "GET" {
        let _ = stream
            .write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await;
        return;
    }

    if path_only == "/health" {
        let clients = hub.client_count().await;
        let body = serde_json::to_string(&BridgeHealth {
            ok: true,
            connected: clients > 0,
            clients,
            port: hub.port,
            bridge: "kv-dive-browser-bridge".into(),
        })
        .unwrap_or_else(|_| "{}".into());
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = stream.write_all(resp.as_bytes()).await;
        return;
    }

    if path_only != "/ws" {
        let _ = stream
            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await;
        return;
    }

    // Strict CSWSH defense: reject web origins before completing WebSocket upgrade.
    if !is_allowed_bridge_origin(headers.get("origin").map(String::as_str)) {
        let _ = stream
            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await;
        return;
    }

    if let Some(ref want_tok) = hub.token {
        let provided = headers
            .get("x-kv-bridge-token")
            .cloned()
            .or_else(|| parse_query_token(path_query));
        if provided.as_deref() != Some(want_tok.as_str()) {
            let _ = stream
                .write_all(
                    b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await;
            return;
        }
    }

    let Some(ws_key) = headers.get("sec-websocket-key") else {
        let _ = stream
            .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await;
        return;
    };

    let accept = ws_accept_key(ws_key);
    let upgrade_resp = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
        accept
    );
    if stream.write_all(upgrade_resp.as_bytes()).await.is_err() {
        return;
    }

    let client_id = hub.next_client_id.fetch_add(1, Ordering::Relaxed);
    let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
    hub.clients.lock().await.insert(client_id, tx.clone());
    tracing::info!(
        "browser DOM bridge extension connected (client_id={}, port={})",
        client_id,
        hub.port
    );

    let (mut reader, mut writer) = stream.into_split();
    let writer_task = tokio::spawn(async move {
        while let Some(frame) = rx.recv().await {
            if writer.write_all(&frame).await.is_err() {
                break;
            }
        }
    });

    let mut msg_accum: Vec<u8> = Vec::new();
    loop {
        let Ok(h2) = read_exact_buf(&mut reader, &mut extra, 2).await else {
            break;
        };
        let fin = (h2[0] & 0x80) != 0;
        let opcode = h2[0] & 0x0f;
        let masked = (h2[1] & 0x80) != 0;
        let mut len = (h2[1] & 0x7f) as usize;
        if len == 126 {
            let Ok(b) = read_exact_buf(&mut reader, &mut extra, 2).await else {
                break;
            };
            len = u16::from_be_bytes([b[0], b[1]]) as usize;
        } else if len == 127 {
            let Ok(b) = read_exact_buf(&mut reader, &mut extra, 8).await else {
                break;
            };
            len = u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]) as usize;
        }
        if len > MAX_BRIDGE_PAYLOAD_BYTES {
            break;
        }
        let mask_key = if masked {
            let Ok(m) = read_exact_buf(&mut reader, &mut extra, 4).await else {
                break;
            };
            Some([m[0], m[1], m[2], m[3]])
        } else {
            None
        };
        let Ok(mut data) = read_exact_buf(&mut reader, &mut extra, len).await else {
            break;
        };
        if let Some(mk) = mask_key {
            for (i, b) in data.iter_mut().enumerate() {
                *b ^= mk[i & 3];
            }
        }

        match opcode {
            0x8 => {
                let _ = tx.send(encode_ws_server_frame(0x8, &[]));
                break;
            }
            0x9 => {
                let _ = tx.send(encode_ws_server_frame(0xA, &data));
            }
            0xA => {}
            0x1 | 0x0 => {
                msg_accum.extend_from_slice(&data);
                if msg_accum.len() > MAX_BRIDGE_PAYLOAD_BYTES {
                    break;
                }
                if fin {
                    if let Ok(val) = serde_json::from_slice::<Value>(&msg_accum) {
                        if val.get("op").and_then(|v| v.as_str()) == Some("ping") {
                            let pong = json!({"op": "pong", "port": hub.port}).to_string();
                            let _ = tx.send(encode_ws_server_frame(0x1, pong.as_bytes()));
                        } else if let Some(req_id) = val.get("id").and_then(|v| v.as_u64()) {
                            if let Some(reply_tx) =
                                hub.pending.lock().await.remove(&(client_id, req_id))
                            {
                                let _ = reply_tx.send(val);
                            }
                        }
                    }
                    msg_accum.clear();
                }
            }
            _ => {}
        }
    }

    writer_task.abort();
    hub.clients.lock().await.remove(&client_id);
    hub.pending.lock().await.retain(|(cid, _), _| *cid != client_id);
    tracing::info!(
        "browser DOM bridge extension disconnected (client_id={})",
        client_id
    );
}

static GLOBAL_HUB: OnceLock<Arc<BridgeHub>> = OnceLock::new();

/// Start the process-wide localhost Browser DOM Bridge listener once (idempotent).
/// Silently degrades if disabled (`DIVE_BROWSER_BRIDGE_PORT=0`) or if another KV-Dive instance
/// already owns the port.
pub fn ensure_started() {
    let Some(port) = configured_bridge_port() else {
        return;
    };
    if GLOBAL_HUB.get().is_some() {
        return;
    }
    let Ok(rt) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let hub = Arc::new(BridgeHub::new(port, configured_bridge_token()));
    if GLOBAL_HUB.set(hub.clone()).is_err() {
        return;
    }
    rt.spawn(async move {
        let addr = format!("127.0.0.1:{}", port);
        match TcpListener::bind(&addr).await {
            Ok(listener) => {
                tracing::info!("browser DOM bridge listening on ws://{}/ws", addr);
                while let Ok((stream, _)) = listener.accept().await {
                    let h = hub.clone();
                    tokio::spawn(handle_bridge_conn(stream, h));
                }
            }
            Err(e) => {
                tracing::debug!(
                    "browser DOM bridge port {} unavailable ({}); extension bridge inactive for this process",
                    port,
                    e
                );
            }
        }
    });
}

/// Query any connected browser extension through the global localhost bridge.
/// Returns `None` immediately (`< 0.1 ms`) when no extension is connected.
pub async fn inspect_via_bridge(
    target: &WindowInfo,
    filter: &str,
    selector: &str,
    max_items: usize,
) -> Option<(String, bool)> {
    let hub = GLOBAL_HUB.get()?;
    hub.inspect_dom(target, filter, selector, max_items).await
}

/// Query `GET http://127.0.0.1:<port>/health` to detect an active Browser DOM Bridge
/// (works both in-process and from separate CLI commands like `kv-dive doctor`).
pub async fn probe_bridge_health(port: u16) -> Option<BridgeHealth> {
    let mut stream = tokio::time::timeout(
        Duration::from_millis(250),
        TcpStream::connect(("127.0.0.1", port)),
    )
    .await
    .ok()?
    .ok()?;
    let req = format!(
        "GET /health HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
        port
    );
    tokio::time::timeout(Duration::from_millis(400), async move {
        stream.write_all(req.as_bytes()).await.ok()?;
        let mut raw = Vec::with_capacity(512);
        let mut tmp = [0u8; 512];
        loop {
            let n = stream.read(&mut tmp).await.ok()?;
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&tmp[..n]);
            if raw.len() > 8192 {
                break;
            }
        }
        let pos = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
        serde_json::from_slice::<BridgeHealth>(&raw[pos + 4..]).ok()
    })
    .await
    .ok()
    .flatten()
}

/// Standalone ephemeral test server instance for unit/integration tests without touching global state.
#[cfg(test)]
pub(crate) struct TestBridgeServer {
    pub port: u16,
    hub: Arc<BridgeHub>,
    handle: tokio::task::JoinHandle<()>,
}

#[cfg(test)]
impl TestBridgeServer {
    async fn start(token: Option<String>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let hub = Arc::new(BridgeHub::new(port, token));
        let h_clone = hub.clone();
        let handle = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let h = h_clone.clone();
                tokio::spawn(handle_bridge_conn(stream, h));
            }
        });
        Self { port, hub, handle }
    }
}

#[cfg(test)]
impl Drop for TestBridgeServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_client_ws(opcode: u8, payload: &[u8]) -> Vec<u8> {
        let mask = [0x11, 0x22, 0x33, 0x44];
        let mut out = Vec::with_capacity(payload.len() + 14);
        out.push(0x80 | (opcode & 0x0f));
        let len = payload.len();
        if len < 126 {
            out.push(0x80 | (len as u8));
        } else {
            out.push(0x80 | 126);
            out.extend_from_slice(&(len as u16).to_be_bytes());
        }
        out.extend_from_slice(&mask);
        for (i, &b) in payload.iter().enumerate() {
            out.push(b ^ mask[i & 3]);
        }
        out
    }

    #[test]
    fn rfc6455_websocket_accept_key_matches_standard_vector() {
        assert_eq!(
            ws_accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn origin_policy_allows_extensions_and_blocks_web_origins() {
        assert!(is_allowed_bridge_origin(None));
        assert!(is_allowed_bridge_origin(Some("chrome-extension://abcdefghijklmnop")));
        assert!(is_allowed_bridge_origin(Some("moz-extension://1234-5678-abcd")));
        assert!(is_allowed_bridge_origin(Some("extension://local-bridge")));
        assert!(!is_allowed_bridge_origin(Some("https://evil.example")));
        assert!(!is_allowed_bridge_origin(Some("http://127.0.0.1:8080")));
        assert!(!is_allowed_bridge_origin(Some("null")));
        assert!(!is_allowed_bridge_origin(Some("file:///tmp/page.html")));
    }

    #[tokio::test]
    async fn bridge_rejects_web_origin_and_serves_extension_dom_roundtrip() {
        let srv = TestBridgeServer::start(None).await;

        // 1. Health reports connected=false before any extension joins.
        let h0 = probe_bridge_health(srv.port).await.expect("health reachable");
        assert!(h0.ok && !h0.connected && h0.clients == 0);

        // 2. Arbitrary web origin must be rejected with 403 Forbidden (CSWSH protection).
        {
            let mut bad = TcpStream::connect(("127.0.0.1", srv.port)).await.unwrap();
            let req = format!(
                "GET /ws HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nOrigin: https://evil.example\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n",
                srv.port
            );
            bad.write_all(req.as_bytes()).await.unwrap();
            let mut buf = [0u8; 256];
            let n = bad.read(&mut buf).await.unwrap();
            let resp = String::from_utf8_lossy(&buf[..n]);
            assert!(resp.contains("403 Forbidden"), "resp={resp}");
        }

        // 3. Extension origin connects, sends ping -> receives pong, then answers inspect_dom.
        let mut ext = TcpStream::connect(("127.0.0.1", srv.port)).await.unwrap();
        let req = format!(
            "GET /ws HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nOrigin: chrome-extension://kvdivebridge0001\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n",
            srv.port
        );
        ext.write_all(req.as_bytes()).await.unwrap();
        let mut hdr = [0u8; 512];
        let n = ext.read(&mut hdr).await.unwrap();
        let resp = String::from_utf8_lossy(&hdr[..n]);
        assert!(resp.contains("101 Switching Protocols"), "resp={resp}");
        assert!(resp.contains("s3pPLMBiTxaQ9kYGzzhZRbK+xOo="), "resp={resp}");

        let h1 = probe_bridge_health(srv.port).await.expect("health reachable");
        assert!(h1.connected && h1.clients == 1);

        // Spawn mock extension responder
        let ext_task = tokio::spawn(async move {
            let (mut r, mut w) = ext.into_split();
            let mut extra = Vec::new();
            // Send app-level ping first
            w.write_all(&encode_client_ws(0x1, br#"{"op":"ping"}"#))
                .await
                .unwrap();
            let mut saw_pong = false;
            let mut saw_inspect = false;
            for _ in 0..4 {
                let h2 = read_exact_buf(&mut r, &mut extra, 2).await.unwrap();
                let mut len = (h2[1] & 0x7f) as usize;
                if len == 126 {
                    let b = read_exact_buf(&mut r, &mut extra, 2).await.unwrap();
                    len = u16::from_be_bytes([b[0], b[1]]) as usize;
                }
                let data = read_exact_buf(&mut r, &mut extra, len).await.unwrap();
                let msg: Value = serde_json::from_slice(&data).unwrap();
                if msg.get("op").and_then(|v| v.as_str()) == Some("pong") {
                    saw_pong = true;
                } else if msg.get("op").and_then(|v| v.as_str()) == Some("inspect_dom") {
                    let id = msg["id"].as_u64().unwrap();
                    let reply = json!({
                        "id": id,
                        "ok": true,
                        "dom": {
                            "url": "https://example.org",
                            "viewport": {"w": 1600, "h": 900, "dpr": 2},
                            "canvases": [],
                            "total_matched": 1,
                            "elements": [{
                                "tag": "textarea",
                                "role": "combobox",
                                "sel": "textarea",
                                "win_pt": [480, 310],
                                "win_box": [300, 290, 660, 330]
                            }]
                        }
                    });
                    w.write_all(&encode_client_ws(0x1, reply.to_string().as_bytes()))
                        .await
                        .unwrap();
                    saw_inspect = true;
                }
                if saw_pong && saw_inspect {
                    break;
                }
            }
            assert!(saw_pong, "extension must receive pong reply");
            assert!(saw_inspect, "extension must receive inspect_dom request");
        });

        let win = WindowInfo {
            id: "99".into(),
            title: "Search - Browser".into(),
            bounds: Some("0,0,3200,1917".into()),
            active: true,
            ..Default::default()
        };
        let (out, is_err) = srv
            .hub
            .inspect_dom(&win, "combobox", "", 40)
            .await
            .expect("extension bridge must return DOM");
        assert!(!is_err);
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["ok"], true);
        assert_eq!(parsed["cdp_available"], true);
        assert_eq!(parsed["bridge"], "extension");
        assert_eq!(parsed["dom"]["elements"][0]["win_pt"], json!([480, 310]));
        ext_task.await.unwrap();
    }
}
