//! Loopback priority-gating proxy for external slow-brain CLI workers sharing the same
//! local KVMem server as KV-Dive's real-time voice/GUI fast brain.
//!
//! Design goals (100% vendor-agnostic, zero extra crate dependencies):
//! - Holds slow-brain `POST /v1/chat/completions` requests cleanly in Rust while the user is
//!   speaking (`SpeechStart`) or while a foreground fast-brain turn is running (`ForegroundGate`),
//!   eliminating mid-turn GPU contention without returning HTTP errors to the worker CLI.
//! - Tags forwarded chat requests with `kv_tenant: "external"`, `kv_reason: "worker_bg"`, and
//!   a default `X-KV-Cache-Key: dive-worker` header (when absent) so KVMem's `PriorityFifoLock`
//!   always prioritizes foreground `fast` turns and preserves the worker's warm KV prefix.
//! - Transparently retries transient `409`/`429`/`503` busy responses before response headers are
//!   flushed, then streams SSE or JSON payloads byte-for-byte with zero buffering.

use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_FG_YIELD_WAIT_SECS: u64 = 300;
const MAX_BUSY_RETRIES: usize = 3;

/// Maximum time the worker priority proxy holds an external slow-brain request while
/// foreground fast-brain activity is running. Defaults to 300s (overridable via
/// `DIVE_PROXY_FG_YIELD_SEC`, clamped `5..=600`) so multi-step foreground GUI turns on
/// single-GPU (`--concurrency 1`) hosts are not interrupted mid-turn; `ForegroundGate`
/// wakes waiting workers within `< 1 ms` via `Notify` as soon as the foreground turn finishes.
pub(crate) fn max_fg_yield_wait() -> Duration {
    let secs = std::env::var("DIVE_PROXY_FG_YIELD_SEC")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_FG_YIELD_WAIT_SECS)
        .clamp(5, 600);
    Duration::from_secs(secs)
}

/// Reference-counted foreground activity gate shared between `DesktopEngine`, `VoicePipeline`,
/// and `WorkerPriorityProxy`.
pub struct ForegroundGate {
    boot: Instant,
    active_turns: AtomicUsize,
    speech_until_ms: AtomicU64,
    notify: Notify,
}

impl Default for ForegroundGate {
    fn default() -> Self {
        Self::new()
    }
}

impl ForegroundGate {
    pub fn new() -> Self {
        Self {
            boot: Instant::now(),
            active_turns: AtomicUsize::new(0),
            speech_until_ms: AtomicU64::new(0),
            notify: Notify::new(),
        }
    }

    fn now_ms(&self) -> u64 {
        self.boot.elapsed().as_millis() as u64
    }

    /// Enter a foreground fast-brain turn; holds the gate until the returned RAII permit drops.
    pub fn enter_foreground(self: &Arc<Self>) -> ForegroundPermit {
        self.active_turns.fetch_add(1, Ordering::SeqCst);
        self.speech_until_ms.store(0, Ordering::Release);
        ForegroundPermit {
            gate: Arc::clone(self),
        }
    }

    /// Temporarily yield one active foreground turn slot while a foreground turn is
    /// synchronously blocked awaiting its own delegated slow-brain worker.
    ///
    /// Without suspending this slot, the delegated worker's proxied LLM calls
    /// (`WorkerPriorityProxy`) and MCP desktop write calls (`McpServer`) would
    /// self-deadlock on `ForegroundGate` for `MAX_FG_YIELD_WAIT` (20s) per step.
    /// Concurrent `SpeechStart` or a new foreground turn still activates the gate.
    pub fn suspend_foreground(self: &Arc<Self>) -> ForegroundSuspendGuard {
        let mut did_suspend = false;
        let mut cur = self.active_turns.load(Ordering::SeqCst);
        while let Some(next) = cur.checked_sub(1) {
            match self.active_turns.compare_exchange_weak(
                cur,
                next,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => {
                    did_suspend = true;
                    break;
                }
                Err(actual) => cur = actual,
            }
        }
        if did_suspend {
            self.notify.notify_waiters();
        }
        ForegroundSuspendGuard {
            gate: Arc::clone(self),
            did_suspend,
        }
    }

    /// Mark that the user has begun speaking (`SpeechStart`), with a bounded safety expiry
    /// so a missed audio event can never stall background workers indefinitely.
    pub fn mark_speech_active(&self, ttl: Duration) {
        let deadline = self.now_ms().saturating_add(ttl.as_millis() as u64);
        self.speech_until_ms.store(deadline, Ordering::Release);
    }

    /// Clear the temporary `SpeechStart` window (e.g. on `SpeechEmpty`, `interrupt`, or turn start).
    pub fn clear_speech_active(&self) {
        if self.speech_until_ms.swap(0, Ordering::AcqRel) != 0 {
            self.notify.notify_waiters();
        }
    }

    /// Returns true if a foreground turn is executing or the user is actively speaking.
    pub fn is_active(&self) -> bool {
        if self.active_turns.load(Ordering::Acquire) > 0 {
            return true;
        }
        let until = self.speech_until_ms.load(Ordering::Acquire);
        until > 0 && self.now_ms() < until
    }

    /// Wait until foreground activity finishes (or `max_wait` elapses). Returns ms spent yielding.
    pub async fn wait_until_idle(&self, max_wait: Duration) -> u64 {
        if !self.is_active() {
            return 0;
        }
        let t0 = Instant::now();
        let deadline = t0 + max_wait;
        while self.is_active() {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let sleep_cap = (deadline - now).min(Duration::from_millis(60));
            tokio::select! {
                _ = self.notify.notified() => {}
                _ = tokio::time::sleep(sleep_cap) => {}
            }
        }
        t0.elapsed().as_millis() as u64
    }
}

/// RAII guard that releases a foreground turn slot on drop (even on panic or cancellation).
pub struct ForegroundPermit {
    gate: Arc<ForegroundGate>,
}

impl Drop for ForegroundPermit {
    fn drop(&mut self) {
        let prev = self.gate.active_turns.fetch_sub(1, Ordering::SeqCst);
        if prev <= 1 {
            self.gate.notify.notify_waiters();
        }
    }
}

/// RAII guard that restores a suspended foreground turn slot on drop (even on
/// cancellation or panic).
pub struct ForegroundSuspendGuard {
    gate: Arc<ForegroundGate>,
    did_suspend: bool,
}

impl Drop for ForegroundSuspendGuard {
    fn drop(&mut self) {
        if self.did_suspend {
            self.gate.active_turns.fetch_add(1, Ordering::SeqCst);
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WorkerProxyStats {
    pub listening_addr: String,
    pub forwarded_requests: u64,
    pub yielded_requests: u64,
    pub yielded_ms_total: u64,
    pub retries_on_busy: u64,
    pub currently_yielding: usize,
    pub active_inflight: usize,
}

struct ProxyMetrics {
    forwarded_requests: AtomicU64,
    yielded_requests: AtomicU64,
    yielded_ms_total: AtomicU64,
    retries_on_busy: AtomicU64,
    currently_yielding: AtomicUsize,
    active_inflight: AtomicUsize,
}

impl Default for ProxyMetrics {
    fn default() -> Self {
        Self {
            forwarded_requests: AtomicU64::new(0),
            yielded_requests: AtomicU64::new(0),
            yielded_ms_total: AtomicU64::new(0),
            retries_on_busy: AtomicU64::new(0),
            currently_yielding: AtomicUsize::new(0),
            active_inflight: AtomicUsize::new(0),
        }
    }
}

/// Type-erased JSON-RPC dispatcher hosted at `POST /mcp` by `WorkerPriorityProxy`.
/// Decouples the HTTP proxy from `McpServer`'s concrete async futures, avoiding
/// recursive opaque-type cycles with `DesktopEngine::ensure_worker_proxy`.
#[async_trait::async_trait]
pub trait McpRpcDispatcher: Send + Sync {
    async fn handle_rpc_line(&self, raw_line: &str) -> Option<Value>;
}

#[derive(Clone)]
struct WorkerMcpBridge {
    server: Arc<dyn McpRpcDispatcher>,
    token: String,
    session_id: String,
}

fn generate_mcp_bearer_token() -> String {
    use sha2::{Digest, Sha256};
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    use std::time::{SystemTime, UNIX_EPOCH};

    let mut hasher = Sha256::new();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    hasher.update(nanos.to_le_bytes());
    hasher.update(std::process::id().to_le_bytes());
    for _ in 0..4 {
        let mut h = RandomState::new().build_hasher();
        h.write_u64(nanos as u64);
        hasher.update(h.finish().to_le_bytes());
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        out.push_str(&format!("{:02x}", b));
    }
    out
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Loopback HTTP proxy giving KV-Dive's fast brain strict scheduling priority over
/// background slow-brain CLI workers sharing the same local KVMem endpoint, and
/// optionally hosting an authenticated Streamable HTTP MCP bridge (`POST /mcp`)
/// into the live in-process desktop backend.
pub struct WorkerPriorityProxy {
    addr: SocketAddr,
    cancel: CancellationToken,
    metrics: Arc<ProxyMetrics>,
    mcp_token: Option<String>,
}

impl WorkerPriorityProxy {
    pub async fn start(
        upstream_base_url: String,
        preferred_port: Option<u16>,
        gate: Arc<ForegroundGate>,
    ) -> Result<Self> {
        Self::start_with_mcp(upstream_base_url, preferred_port, gate, None).await
    }

    pub async fn start_with_mcp(
        upstream_base_url: String,
        preferred_port: Option<u16>,
        gate: Arc<ForegroundGate>,
        mcp_server: Option<Arc<dyn McpRpcDispatcher>>,
    ) -> Result<Self> {
        let upstream = upstream_base_url.trim_end_matches('/').to_string();
        let listener = match preferred_port {
            Some(p) if p > 0 => match TcpListener::bind(("127.0.0.1", p)).await {
                Ok(l) => l,
                Err(e) => {
                    tracing::warn!(
                        "worker priority proxy preferred port {} unavailable ({}); falling back to ephemeral port",
                        p,
                        e
                    );
                    TcpListener::bind(("127.0.0.1", 0))
                        .await
                        .context("bind ephemeral worker priority proxy port")?
                }
            },
            _ => TcpListener::bind(("127.0.0.1", 0))
                .await
                .context("bind ephemeral worker priority proxy port")?,
        };
        let addr = listener.local_addr()?;
        let client = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(5))
            .build()
            .context("build worker priority proxy HTTP client")?;
        let cancel = CancellationToken::new();
        let metrics = Arc::new(ProxyMetrics::default());
        let mcp_bridge = mcp_server.map(|server| WorkerMcpBridge {
            server,
            token: generate_mcp_bearer_token(),
            session_id: generate_mcp_bearer_token(),
        });
        let mcp_token = mcp_bridge.as_ref().map(|b| b.token.clone());

        let cancel_bg = cancel.clone();
        let metrics_bg = Arc::clone(&metrics);
        let bridge_bg = mcp_bridge.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel_bg.cancelled() => break,
                    res = listener.accept() => {
                        let Ok((stream, _)) = res else {
                            continue;
                        };
                        let upstream_c = upstream.clone();
                        let client_c = client.clone();
                        let gate_c = Arc::clone(&gate);
                        let metrics_c = Arc::clone(&metrics_bg);
                        let cancel_c = cancel_bg.clone();
                        let bridge_c = bridge_bg.clone();
                        tokio::spawn(async move {
                            if let Err(e) = handle_connection(
                                stream,
                                &upstream_c,
                                &client_c,
                                &gate_c,
                                &metrics_c,
                                cancel_c,
                                bridge_c,
                            ).await {
                                tracing::debug!("worker proxy connection closed: {}", e);
                            }
                        });
                    }
                }
            }
        });

        tracing::info!(
            "worker priority proxy listening on http://{} -> {} (mcp_bridge={})",
            addr,
            upstream_base_url,
            mcp_token.is_some()
        );
        Ok(Self {
            addr,
            cancel,
            metrics,
            mcp_token,
        })
    }

    pub fn mcp_url(&self) -> Option<String> {
        self.mcp_token
            .as_ref()
            .map(|_| format!("http://{}/mcp", self.addr))
    }

    pub fn mcp_token(&self) -> Option<&str> {
        self.mcp_token.as_deref()
    }

    pub fn origin_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn base_url(&self) -> String {
        format!("http://{}/v1", self.addr)
    }

    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    pub fn is_yielding(&self) -> bool {
        self.metrics.currently_yielding.load(Ordering::Acquire) > 0
    }

    pub fn stats(&self) -> WorkerProxyStats {
        WorkerProxyStats {
            listening_addr: self.addr.to_string(),
            forwarded_requests: self.metrics.forwarded_requests.load(Ordering::Relaxed),
            yielded_requests: self.metrics.yielded_requests.load(Ordering::Relaxed),
            yielded_ms_total: self.metrics.yielded_ms_total.load(Ordering::Relaxed),
            retries_on_busy: self.metrics.retries_on_busy.load(Ordering::Relaxed),
            currently_yielding: self.metrics.currently_yielding.load(Ordering::Acquire),
            active_inflight: self.metrics.active_inflight.load(Ordering::Acquire),
        }
    }
}

impl Drop for WorkerPriorityProxy {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

struct ParsedHttpRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

fn decode_chunked_body(raw: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < raw.len() {
        let crlf = raw[i..].windows(2).position(|w| w == b"\r\n")?;
        let size_line = std::str::from_utf8(&raw[i..i + crlf]).ok()?;
        let size_hex = size_line.split(';').next()?.trim();
        let sz = usize::from_str_radix(size_hex, 16).ok()?;
        i += crlf + 2;
        if sz == 0 {
            if raw[i..].len() >= 2 {
                return Some(out);
            }
            return None;
        }
        if i + sz + 2 > raw.len() {
            return None;
        }
        out.extend_from_slice(&raw[i..i + sz]);
        i += sz + 2;
    }
    None
}

async fn read_http_request(stream: &mut TcpStream) -> Result<ParsedHttpRequest> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let hdr_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > MAX_HEADER_BYTES {
            return Err(anyhow!("HTTP request headers exceeded limit"));
        }
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Err(anyhow!("EOF before HTTP request headers"));
        }
        buf.extend_from_slice(&tmp[..n]);
    };

    let head_str = std::str::from_utf8(&buf[..hdr_end - 4])
        .context("invalid UTF-8 in HTTP request headers")?;
    let mut lines = head_str.lines();
    let req_line = lines.next().ok_or_else(|| anyhow!("empty HTTP request"))?;
    let mut parts = req_line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| anyhow!("missing HTTP method"))?
        .to_string();
    let path = parts
        .next()
        .ok_or_else(|| anyhow!("missing HTTP path"))?
        .to_string();

    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    let is_chunked = headers
        .get("transfer-encoding")
        .map(|v| v.to_ascii_lowercase().contains("chunked"))
        .unwrap_or(false);
    let content_len = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    if content_len > MAX_BODY_BYTES {
        return Err(anyhow!(
            "HTTP request body exceeds {} bytes",
            MAX_BODY_BYTES
        ));
    }

    let mut body_buf = buf.split_off(hdr_end);
    let body = if is_chunked {
        loop {
            if let Some(decoded) = decode_chunked_body(&body_buf) {
                break decoded;
            }
            if body_buf.len() > MAX_BODY_BYTES {
                return Err(anyhow!("chunked HTTP body exceeds limit"));
            }
            let n = stream.read(&mut tmp).await?;
            if n == 0 {
                return Err(anyhow!("EOF while reading chunked HTTP body"));
            }
            body_buf.extend_from_slice(&tmp[..n]);
        }
    } else {
        while body_buf.len() < content_len {
            let n = stream.read(&mut tmp).await?;
            if n == 0 {
                return Err(anyhow!("EOF while reading HTTP body"));
            }
            body_buf.extend_from_slice(&tmp[..n]);
        }
        body_buf.truncate(content_len);
        body_buf
    };

    Ok(ParsedHttpRequest {
        method,
        path,
        headers,
        body,
    })
}

fn enrich_worker_chat_body(raw_body: &[u8], has_cache_hdr: bool) -> (Vec<u8>, bool) {
    let Ok(mut v) = serde_json::from_slice::<Value>(raw_body) else {
        return (raw_body.to_vec(), false);
    };
    let Some(obj) = v.as_object_mut() else {
        return (raw_body.to_vec(), false);
    };
    obj.entry("kv_tenant".to_string())
        .or_insert_with(|| Value::String("external".into()));
    obj.entry("kv_reason".to_string())
        .or_insert_with(|| Value::String("worker_bg".into()));
    let needs_cache_hdr = !has_cache_hdr
        && !obj.contains_key("prompt_cache_key")
        && !obj.contains_key("promptCacheKey");
    match serde_json::to_vec(&v) {
        Ok(bytes) => (bytes, needs_cache_hdr),
        Err(_) => (raw_body.to_vec(), needs_cache_hdr),
    }
}

async fn write_error_response(stream: &mut TcpStream, status: u16, reason: &str, msg: &str) {
    let body = serde_json::json!({"error": {"message": msg, "type": "proxy_error"}}).to_string();
    let resp = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        status,
        reason,
        body.len(),
        body
    );
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.flush().await;
}

struct InflightGuard(Arc<ProxyMetrics>);
impl Drop for InflightGuard {
    fn drop(&mut self) {
        self.0.active_inflight.fetch_sub(1, Ordering::AcqRel);
    }
}

struct YieldGuard(Arc<ProxyMetrics>);
impl Drop for YieldGuard {
    fn drop(&mut self) {
        self.0.currently_yielding.fetch_sub(1, Ordering::AcqRel);
    }
}

async fn handle_mcp_http_request(
    stream: &mut TcpStream,
    req: &ParsedHttpRequest,
    bridge: &WorkerMcpBridge,
) -> Result<()> {
    let expected = format!("Bearer {}", bridge.token);
    let auth_ok = req
        .headers
        .get("authorization")
        .map(|h| constant_time_eq(h.trim().as_bytes(), expected.as_bytes()))
        .unwrap_or(false);
    if !auth_ok {
        write_error_response(
            stream,
            401,
            "Unauthorized",
            "invalid or missing MCP bearer token",
        )
        .await;
        return Ok(());
    }

    if req.method.eq_ignore_ascii_case("GET") {
        let resp = "HTTP/1.1 405 Method Not Allowed\r\nAllow: POST, DELETE\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        stream.write_all(resp.as_bytes()).await?;
        stream.flush().await?;
        return Ok(());
    }
    if req.method.eq_ignore_ascii_case("DELETE") {
        let resp = format!(
            "HTTP/1.1 200 OK\r\nMcp-Session-Id: {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            bridge.session_id
        );
        stream.write_all(resp.as_bytes()).await?;
        stream.flush().await?;
        return Ok(());
    }
    if !req.method.eq_ignore_ascii_case("POST") {
        let resp = "HTTP/1.1 405 Method Not Allowed\r\nAllow: POST, DELETE\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        stream.write_all(resp.as_bytes()).await?;
        stream.flush().await?;
        return Ok(());
    }

    let body_str = match std::str::from_utf8(&req.body) {
        Ok(s) => s,
        Err(_) => {
            write_error_response(stream, 400, "Bad Request", "invalid UTF-8 JSON-RPC body").await;
            return Ok(());
        }
    };
    match bridge.server.handle_rpc_line(body_str).await {
        Some(rpc_resp) => {
            let payload = rpc_resp.to_string();
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                bridge.session_id,
                payload.len()
            );
            stream.write_all(head.as_bytes()).await?;
            stream.write_all(payload.as_bytes()).await?;
            stream.flush().await?;
        }
        None => {
            let head = format!(
                "HTTP/1.1 202 Accepted\r\nMcp-Session-Id: {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                bridge.session_id
            );
            stream.write_all(head.as_bytes()).await?;
            stream.flush().await?;
        }
    }
    Ok(())
}

async fn handle_connection(
    mut stream: TcpStream,
    upstream_base: &str,
    client: &reqwest::Client,
    gate: &Arc<ForegroundGate>,
    metrics: &Arc<ProxyMetrics>,
    cancel: CancellationToken,
    mcp_bridge: Option<WorkerMcpBridge>,
) -> Result<()> {
    let req = read_http_request(&mut stream).await?;
    let is_mcp_path = req.path == "/mcp" || req.path.starts_with("/mcp?");
    if is_mcp_path {
        if let Some(ref bridge) = mcp_bridge {
            return handle_mcp_http_request(&mut stream, &req, bridge).await;
        }
        write_error_response(&mut stream, 404, "Not Found", "MCP worker bridge disabled").await;
        return Ok(());
    }
    let is_chat = req.method.eq_ignore_ascii_case("POST") && req.path.contains("/chat/completions");

    let has_cache_hdr = req.headers.contains_key("x-kv-cache-key");
    let (forward_body, add_default_cache_hdr) = if is_chat {
        enrich_worker_chat_body(&req.body, has_cache_hdr)
    } else {
        (req.body.clone(), false)
    };

    let target_url = if req.path.starts_with('/') {
        format!("{}{}", upstream_base, req.path)
    } else {
        format!("{}/{}", upstream_base, req.path)
    };

    let method =
        reqwest::Method::from_bytes(req.method.as_bytes()).unwrap_or(reqwest::Method::POST);

    metrics.active_inflight.fetch_add(1, Ordering::AcqRel);
    let _inflight = InflightGuard(Arc::clone(metrics));

    let mut attempt = 0usize;
    let mut upstream_resp = loop {
        if cancel.is_cancelled() {
            write_error_response(
                &mut stream,
                503,
                "Service Unavailable",
                "proxy shutting down",
            )
            .await;
            return Ok(());
        }

        if is_chat && gate.is_active() {
            metrics.currently_yielding.fetch_add(1, Ordering::AcqRel);
            let _yg = YieldGuard(Arc::clone(metrics));
            let yielded_ms = gate.wait_until_idle(max_fg_yield_wait()).await;
            if yielded_ms > 0 {
                metrics.yielded_requests.fetch_add(1, Ordering::Relaxed);
                metrics
                    .yielded_ms_total
                    .fetch_add(yielded_ms, Ordering::Relaxed);
                tracing::info!(
                    "worker priority proxy yielded {}ms for foreground fast-brain turn",
                    yielded_ms
                );
            }
        }

        let mut builder = client.request(method.clone(), &target_url);
        for key in ["authorization", "content-type", "accept", "x-kv-cache-key"] {
            if let Some(val) = req.headers.get(key) {
                builder = builder.header(key, val);
            }
        }
        if add_default_cache_hdr {
            builder = builder.header("x-kv-cache-key", "dive-worker");
        }
        if !forward_body.is_empty() {
            builder = builder.body(forward_body.clone());
        }

        let send_res = tokio::select! {
            _ = cancel.cancelled() => {
                write_error_response(&mut stream, 503, "Service Unavailable", "proxy shutting down").await;
                return Ok(());
            }
            r = builder.send() => r,
        };

        match send_res {
            Ok(resp) => {
                let st = resp.status().as_u16();
                if is_chat && matches!(st, 409 | 429 | 503) && attempt < MAX_BUSY_RETRIES {
                    attempt += 1;
                    metrics.retries_on_busy.fetch_add(1, Ordering::Relaxed);
                    tracing::info!(
                        "worker priority proxy got HTTP {} from upstream; yielding and retrying ({}/{})",
                        st,
                        attempt,
                        MAX_BUSY_RETRIES
                    );
                    if gate.is_active() {
                        metrics.currently_yielding.fetch_add(1, Ordering::AcqRel);
                        let _yg = YieldGuard(Arc::clone(metrics));
                        let yielded_ms = gate.wait_until_idle(max_fg_yield_wait()).await;
                        if yielded_ms > 0 {
                            metrics.yielded_requests.fetch_add(1, Ordering::Relaxed);
                            metrics
                                .yielded_ms_total
                                .fetch_add(yielded_ms, Ordering::Relaxed);
                        }
                    } else {
                        tokio::time::sleep(Duration::from_millis(180 * attempt as u64)).await;
                    }
                    continue;
                }
                break resp;
            }
            Err(e) => {
                write_error_response(
                    &mut stream,
                    502,
                    "Bad Gateway",
                    &format!("upstream KVMem unreachable: {}", e),
                )
                .await;
                return Ok(());
            }
        }
    };

    metrics.forwarded_requests.fetch_add(1, Ordering::Relaxed);

    let status = upstream_resp.status();
    let content_type = upstream_resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/json")
        .to_string();
    let is_sse = content_type.contains("text/event-stream");

    if is_sse {
        let head = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nCache-Control: no-cache\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            status.as_u16(),
            status.canonical_reason().unwrap_or("OK"),
            content_type
        );
        stream.write_all(head.as_bytes()).await?;
        stream.flush().await?;
        while let Some(chunk) = upstream_resp.chunk().await? {
            if chunk.is_empty() {
                continue;
            }
            let prefix = format!("{:x}\r\n", chunk.len());
            stream.write_all(prefix.as_bytes()).await?;
            stream.write_all(&chunk).await?;
            stream.write_all(b"\r\n").await?;
            stream.flush().await?;
        }
        stream.write_all(b"0\r\n\r\n").await?;
        stream.flush().await?;
    } else {
        let bytes = upstream_resp.bytes().await?;
        let head = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            status.as_u16(),
            status.canonical_reason().unwrap_or("OK"),
            content_type,
            bytes.len()
        );
        stream.write_all(head.as_bytes()).await?;
        stream.write_all(&bytes).await?;
        stream.flush().await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    async fn spawn_mock_upstream(
        handler: impl Fn(String, HashMap<String, String>, Vec<u8>) -> Vec<u8> + Send + Sync + 'static,
    ) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = Arc::new(handler);
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let h = Arc::clone(&handler);
                tokio::spawn(async move {
                    if let Ok(req) = read_http_request(&mut sock).await {
                        let resp = h(req.path, req.headers, req.body);
                        let _ = sock.write_all(&resp).await;
                        let _ = sock.flush().await;
                    }
                });
            }
        });
        format!("http://{}", addr)
    }

    #[tokio::test]
    async fn proxy_yields_worker_request_while_foreground_active_and_injects_external_tenant() {
        let captured = Arc::new(std::sync::Mutex::new(
            None::<(HashMap<String, String>, Value)>,
        ));
        let cap_srv = Arc::clone(&captured);
        let upstream = spawn_mock_upstream(move |_path, hdrs, body| {
            let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            *cap_srv.lock().unwrap() = Some((hdrs, parsed));
            let reply = json!({
                "id": "chatcmpl-1",
                "choices": [{"message": {"role": "assistant", "content": "ok"}}]
            })
            .to_string();
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                reply.len(),
                reply
            )
            .into_bytes()
        })
        .await;

        let gate = Arc::new(ForegroundGate::new());
        let proxy = WorkerPriorityProxy::start(upstream, None, Arc::clone(&gate))
            .await
            .unwrap();

        // Hold foreground turn for 220ms while slow-brain worker fires a request
        let permit = gate.enter_foreground();
        let gate_rel = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(220)).await;
            drop(permit);
        });

        let t0 = Instant::now();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let resp = client
            .post(format!("{}/chat/completions", proxy.base_url()))
            .json(&json!({
                "model": "qwen4-35b-a3b",
                "messages": [{"role": "user", "content": "summarize"}]
            }))
            .send()
            .await
            .unwrap();
        let elapsed = t0.elapsed();
        let _ = gate_rel.await;

        assert_eq!(resp.status().as_u16(), 200);
        assert!(
            elapsed >= Duration::from_millis(180),
            "expected worker call to yield for foreground turn, elapsed={:?}",
            elapsed
        );
        let stats = proxy.stats();
        assert_eq!(stats.forwarded_requests, 1);
        assert_eq!(stats.yielded_requests, 1);
        assert!(stats.yielded_ms_total >= 150);

        let (hdrs, body) = captured.lock().unwrap().clone().expect("upstream received");
        assert_eq!(body["kv_tenant"], "external");
        assert_eq!(body["kv_reason"], "worker_bg");
        assert_eq!(
            hdrs.get("x-kv-cache-key").map(String::as_str),
            Some("dive-worker")
        );
    }

    #[tokio::test]
    async fn proxy_streams_sse_chunks_and_retries_transient_503_before_headers() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let att_srv = Arc::clone(&attempts);
        let upstream = spawn_mock_upstream(move |_path, _hdrs, _body| {
            let n = att_srv.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                let err = r#"{"error":"busy"}"#;
                return format!(
                    "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    err.len(),
                    err
                )
                .into_bytes();
            }
            let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\ndata: [DONE]\n\n";
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            )
            .into_bytes()
        })
        .await;

        let gate = Arc::new(ForegroundGate::new());
        let proxy = WorkerPriorityProxy::start(upstream, None, gate)
            .await
            .unwrap();

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let resp = client
            .post(format!("{}/chat/completions", proxy.base_url()))
            .json(&json!({"model": "test", "stream": true, "messages": []}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        assert!(resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .contains("text/event-stream"));
        let text = resp.text().await.unwrap();
        assert!(text.contains(r#""content":"hi""#));
        assert!(text.contains("[DONE]"));

        let stats = proxy.stats();
        assert_eq!(stats.retries_on_busy, 1);
        assert_eq!(stats.forwarded_requests, 1);
    }

    #[tokio::test]
    async fn proxy_hosts_authenticated_streamable_http_mcp_worker_bridge() {
        use crate::mcp::McpServer;
        use crate::types::{
            AppEntry, CropCapture, DesktopBackend, EngineConfig, FolderOp, OverlayClickResult,
            Rect, ScreenCapture, UiaTreeSnapshot, WindowAction, WindowInfo,
        };
        use async_trait::async_trait;

        struct TinyBackend;
        #[async_trait]
        impl DesktopBackend for TinyBackend {
            async fn list_windows(&self, _: bool, _: bool) -> Result<Vec<WindowInfo>> {
                Ok(vec![WindowInfo {
                    id: "w1".into(),
                    pid: 42,
                    name: "editor".into(),
                    title: "Draft.png".into(),
                    active: true,
                    min: false,
                    bounds: Some("0,0,1200,800".into()),
                    ..Default::default()
                }])
            }
            async fn list_apps(&self) -> Result<Vec<AppEntry>> {
                Ok(vec![])
            }
            async fn launch_app(&self, _: &str, _: Option<&str>) -> Result<Option<WindowInfo>> {
                Ok(None)
            }
            async fn window_action(&self, _: &WindowInfo, _: WindowAction) -> Result<bool> {
                Ok(true)
            }
            async fn read_uia(
                &self,
                target: &WindowInfo,
                _: usize,
                _: usize,
                _: bool,
            ) -> Result<UiaTreeSnapshot> {
                Ok(UiaTreeSnapshot {
                    window_id: target.id.clone(),
                    title: target.title.clone(),
                    bounds: "0,0,1200,800".into(),
                    truncated: false,
                    elements: vec![],
                })
            }
            async fn invoke_uia(&self, _: &WindowInfo, _: &str, _: bool) -> Result<bool> {
                Ok(true)
            }
            async fn click_uia(&self, _: &WindowInfo, _: &str) -> Result<bool> {
                Ok(true)
            }
            async fn set_value_uia(&self, _: &WindowInfo, _: &str, _: &str) -> Result<bool> {
                Ok(true)
            }
            async fn paste_text(&self, _: &WindowInfo, _: &str) -> Result<bool> {
                Ok(true)
            }
            async fn send_keys(
                &self,
                _: &WindowInfo,
                _: &[(String, Vec<String>)],
            ) -> Result<bool> {
                Ok(true)
            }
            async fn scroll_window(&self, _: &WindowInfo, _: i32) -> Result<bool> {
                Ok(true)
            }
            async fn click_window_relative(&self, _: &WindowInfo, _: i32, _: i32) -> Result<bool> {
                Ok(true)
            }
            async fn capture_window(&self, _: &WindowInfo, _: u32) -> Result<String> {
                Ok("data:image/jpeg;base64,/9j/4AAQ".into())
            }
            async fn capture_screen(&self, _: u32) -> Result<ScreenCapture> {
                Ok(ScreenCapture {
                    screen: Rect {
                        left: 0,
                        top: 0,
                        right: 1200,
                        bottom: 800,
                    },
                    protected: vec![],
                    overlays: vec![],
                    image_data_url: "data:image/png;base64,AA==".into(),
                })
            }
            async fn crop_screen(&self, _: i32, _: i32, _: u32) -> Result<CropCapture> {
                Ok(CropCapture {
                    crop_bounds: [0, 0, 400, 400],
                    image_data_url: "data:image/png;base64,AA==".into(),
                })
            }
            async fn click_screen(&self, x: i32, y: i32) -> Result<OverlayClickResult> {
                Ok(OverlayClickResult {
                    dispatched: true,
                    blocked: None,
                    x,
                    y,
                    changed: true,
                    changed_cells: 10,
                    max_delta: 40,
                    window_gone: false,
                })
            }
            async fn apply_folder(&self, _: &str, _: &FolderOp) -> Result<String> {
                Ok("ok".into())
            }
        }

        let gate = Arc::new(ForegroundGate::new());
        let events = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let ev_c = Arc::clone(&events);
        let mcp: Arc<dyn McpRpcDispatcher> = Arc::new(McpServer::new_worker_bridge(
            Arc::new(TinyBackend),
            EngineConfig::default(),
            Arc::clone(&gate),
            Some(Arc::new(move |ev| {
                ev_c.lock().unwrap().push(ev.tool);
            })),
        ));
        let proxy = WorkerPriorityProxy::start_with_mcp(
            "http://127.0.0.1:1".into(),
            None,
            Arc::clone(&gate),
            Some(mcp),
        )
        .await
        .unwrap();
        let mcp_url = proxy.mcp_url().expect("mcp_url should be present");
        let token = proxy
            .mcp_token()
            .expect("mcp_token should be present")
            .to_string();

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        // 1. Unauthenticated request must be rejected with 401
        let unauth = client
            .post(&mcp_url)
            .json(&json!({"jsonrpc":"2.0","id":1,"method":"ping"}))
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status().as_u16(), 401);

        // 2. GET /mcp returns 405 Method Not Allowed per Streamable HTTP spec
        let get_resp = client
            .get(&mcp_url)
            .header("authorization", format!("Bearer {}", token))
            .send()
            .await
            .unwrap();
        assert_eq!(get_resp.status().as_u16(), 405);

        // 3. Authenticated tools/list omits recursive desktop_do and includes draw_path/open_file
        let list_resp = client
            .post(&mcp_url)
            .header("authorization", format!("Bearer {}", token))
            .json(&json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}))
            .send()
            .await
            .unwrap();
        assert_eq!(list_resp.status().as_u16(), 200);
        let list_json: Value = list_resp.json().await.unwrap();
        let names: Vec<&str> = list_json["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert!(!names.contains(&"desktop_do"));
        assert!(!names.contains(&"session_stop"));
        assert!(names.contains(&"draw_path"));
        assert!(names.contains(&"open_file"));
        assert!(names.contains(&"screenshot"));

        // 4. Calling list_windows works and invokes worker telemetry callback
        let call_resp = client
            .post(&mcp_url)
            .header("authorization", format!("Bearer {}", token))
            .json(&json!({
                "jsonrpc":"2.0","id":3,"method":"tools/call",
                "params":{"name":"list_windows","arguments":{}}
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(call_resp.status().as_u16(), 200);
        assert_eq!(events.lock().unwrap().as_slice(), &["list_windows"]);

        // 5. Notification returns 202 Accepted
        let notif = client
            .post(&mcp_url)
            .header("authorization", format!("Bearer {}", token))
            .json(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
            .send()
            .await
            .unwrap();
        assert_eq!(notif.status().as_u16(), 202);
    }

    #[tokio::test]
    async fn suspend_foreground_prevents_sync_worker_self_deadlock_and_restores_on_drop() {
        let upstream = spawn_mock_upstream(move |_path, _hdrs, _body| {
            let reply = json!({
                "id": "chatcmpl-sync",
                "choices": [{"message": {"role": "assistant", "content": "fast"}}]
            })
            .to_string();
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                reply.len(),
                reply
            )
            .into_bytes()
        })
        .await;

        let gate = Arc::new(ForegroundGate::new());
        let proxy = WorkerPriorityProxy::start(upstream, None, Arc::clone(&gate))
            .await
            .unwrap();

        // Simulate a foreground turn synchronously awaiting its own delegated worker.
        let permit = gate.enter_foreground();
        assert!(gate.is_active());

        let suspend = gate.suspend_foreground();
        assert!(
            !gate.is_active(),
            "suspended foreground turn should not block its own synchronous worker"
        );

        let t0 = Instant::now();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let resp = client
            .post(format!("{}/chat/completions", proxy.base_url()))
            .json(&json!({
                "model": "qwen4-35b-a3b",
                "messages": [{"role": "user", "content": "run bash"}]
            }))
            .send()
            .await
            .unwrap();
        let elapsed = t0.elapsed();
        assert_eq!(resp.status().as_u16(), 200);
        assert!(
            elapsed < Duration::from_secs(2),
            "sync worker must not hit 20s self-deadlock, elapsed={:?}",
            elapsed
        );
        let stats = proxy.stats();
        assert_eq!(stats.forwarded_requests, 1);
        assert_eq!(stats.yielded_requests, 0);

        drop(suspend);
        assert!(
            gate.is_active(),
            "dropping suspend guard must restore foreground protection"
        );
        drop(permit);
        assert!(!gate.is_active());
    }

    #[test]
    fn suspend_foreground_preserves_concurrent_speech_second_turn_and_never_underflows() {
        let gate = Arc::new(ForegroundGate::new());

        // Suspending while idle is a safe no-op and never underflows active_turns.
        {
            let idle_suspend = gate.suspend_foreground();
            assert!(!gate.is_active());
            drop(idle_suspend);
            assert!(!gate.is_active());
        }

        let turn1 = gate.enter_foreground();
        let suspend1 = gate.suspend_foreground();
        assert!(!gate.is_active());

        // Concurrent user speech still activates the gate.
        gate.mark_speech_active(Duration::from_secs(5));
        assert!(gate.is_active());
        gate.clear_speech_active();
        assert!(!gate.is_active());

        // A concurrent steering/interrupt foreground turn still activates the gate,
        // and out-of-order drops leave active_turns cleanly at 0.
        let turn2 = gate.enter_foreground();
        assert!(gate.is_active());
        drop(suspend1);
        assert!(gate.is_active());
        drop(turn1);
        assert!(gate.is_active());
        drop(turn2);
        assert!(!gate.is_active());
    }

    #[test]
    fn max_fg_yield_wait_defaults_above_single_turn_horizon() {
        // Without an explicit env override, the yield budget must comfortably cover
        // multi-step foreground desktop turns (300s default) so single-GPU workers do not
        // break through mid-turn, while Notify still wakes workers immediately on drop.
        let wait = max_fg_yield_wait();
        assert!(wait >= Duration::from_secs(5) && wait <= Duration::from_secs(600));
        if std::env::var("DIVE_PROXY_FG_YIELD_SEC").is_err() {
            assert_eq!(wait, Duration::from_secs(DEFAULT_FG_YIELD_WAIT_SECS));
        }
    }
}
