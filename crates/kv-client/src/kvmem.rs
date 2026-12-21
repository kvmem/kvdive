use anyhow::{anyhow, Context, Result};
use futures_util::StreamExt;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

pub const LANE_FAST: &str = "dive-fast";
pub const LANE_COMPACT: &str = "dive-compact";
pub const LANE_AGENT: &str = "dive-agent";
pub const LANE_REVIEW: &str = "dive-review";
pub const LANE_SPEC: &str = "dive-spec";
pub const LANE_STEER: &str = "dive-steer";
pub const LANE_VISION: &str = "dive-vision";

pub const AGENT_SEED_USER: &str = "Desktop assistant session initialized and ready.";
pub const FAST_SEED_USER: &str = r#"{"defaults":{},"state":{},"text":"算了，刚才说错了"}"#;
pub const COMPACT_SEED_USER: &str =
    r#"{"task":"等待桌面控制指令","screen":{"revision":0,"title":"","more":false,"order":[],"added":[],"removed":[]}}"#;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Usage {
    #[serde(default)]
    pub prompt_tokens: u64,
    #[serde(default)]
    pub completion_tokens: u64,
    #[serde(default)]
    pub cached_tokens: u64,
}

#[derive(Debug, Clone)]
pub struct ChatResult {
    pub content: String,
    pub tool_calls: Vec<ToolCall>,
    pub usage: Usage,
    pub elapsed_ms: u64,
    pub ttft_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MetricsLive {
    pub state: Option<String>,
    pub queued: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MetricsResponse {
    pub live: Option<MetricsLive>,
}

#[derive(Debug, Clone)]
struct LaneSeed {
    sys_hash: String,
    seed_user: String,
    seed_assistant: String,
    warm_payload: Value,
}

#[derive(Debug, Default)]
struct CacheState {
    seeds: HashMap<String, LaneSeed>,
    seed_age: HashMap<String, u32>,
    needs_reseed: HashSet<String>,
    steering: bool,
    bg_cancel: Option<CancellationToken>,
}

#[derive(Clone)]
pub struct KvMemClient {
    http: Client,
    base_url: String,
    enabled: bool,
    keepalive_enabled: bool,
    state: Arc<Mutex<CacheState>>,
}

impl KvMemClient {
    pub fn new(base_url: impl Into<String>, enabled: bool, keepalive_enabled: bool) -> Self {
        let http = Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(5))
            .build()
            .expect("reqwest client");
        Self {
            http,
            base_url: base_url.into().trim_end_matches('/').to_string(),
            enabled,
            keepalive_enabled,
            state: Arc::new(Mutex::new(CacheState::default())),
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub async fn is_idle(&self, timeout: Duration) -> Result<bool> {
        let resp = self
            .http
            .get(format!("{}/metrics", self.base_url))
            .timeout(timeout)
            .send()
            .await
            .context("GET /metrics failed")?;
        if !resp.status().is_success() {
            return Ok(false);
        }
        let m: MetricsResponse = resp.json().await?;
        let live = m.live;
        Ok(live
            .as_ref()
            .and_then(|l| l.state.as_deref())
            .map(|s| s == "idle")
            .unwrap_or(false)
            && live.and_then(|l| l.queued).unwrap_or(1) == 0)
    }

    pub async fn set_steering(&self, steering: bool) {
        self.state.lock().await.steering = steering;
    }

    pub async fn cancel_background(&self) {
        let mut st = self.state.lock().await;
        if let Some(tok) = st.bg_cancel.take() {
            tok.cancel();
        }
    }

    pub async fn lane_key(&self, lane: &str) -> Option<String> {
        if !self.enabled {
            return None;
        }
        let st = self.state.lock().await;
        let resolved = if st.steering && matches!(lane, "fast" | "compact" | "agent") {
            "steer"
        } else {
            lane
        };
        let key = match resolved {
            "fast" => LANE_FAST,
            "compact" => LANE_COMPACT,
            "agent" => LANE_AGENT,
            "review" => LANE_REVIEW,
            "spec" => LANE_SPEC,
            "steer" => LANE_STEER,
            "vision" => LANE_VISION,
            other => other,
        };
        Some(key.to_string())
    }

    pub async fn touch_lane(&self, lane: &str, reset_seed: bool) {
        let mut st = self.state.lock().await;
        let keys: Vec<String> = st.seeds.keys().cloned().collect();
        for k in keys {
            let e = st.seed_age.entry(k).or_insert(0);
            *e = e.saturating_add(1);
        }
        if reset_seed {
            st.seed_age.insert(lane.to_string(), 0);
        }
    }

    pub async fn mark_evicted(&self, lane: &str) {
        let mut st = self.state.lock().await;
        if st.seeds.contains_key(lane) {
            st.seed_age.insert(lane.to_string(), 99);
            st.needs_reseed.insert(lane.to_string());
        }
    }

    /// Detect when a previously warmed lane suffered a complete KV cache eviction
    /// (`prompt_tokens >= 500 && cached_tokens == 0`) so idle keepalive restores
    /// its 1-turn prefix snapshot instead of staying stuck at 0% cache reuse.
    pub async fn observe_usage(&self, lane: &str, usage: &Usage) {
        if !self.enabled {
            return;
        }
        let mut st = self.state.lock().await;
        if !st.seeds.contains_key(lane) {
            return;
        }
        if usage.prompt_tokens >= 500 && usage.cached_tokens == 0 {
            tracing::info!(
                "kvmem lane '{}' missed prefix cache (prompt={}, cached=0); queuing 1-turn reseed",
                lane,
                usage.prompt_tokens
            );
            st.needs_reseed.insert(lane.to_string());
            st.seed_age.insert(lane.to_string(), 99);
        } else if usage.cached_tokens > 0 {
            st.needs_reseed.remove(lane);
        }
    }

    pub async fn anchored_messages(
        &self,
        lane: &str,
        sys_prompt: &str,
        tail: Vec<Value>,
    ) -> Vec<Value> {
        let mut msgs = vec![json!({"role": "system", "content": sys_prompt})];
        if self.enabled {
            let st = self.state.lock().await;
            if let Some(seed) = st.seeds.get(lane) {
                if seed.sys_hash == sys_prompt {
                    msgs.push(json!({"role": "user", "content": seed.seed_user}));
                    msgs.push(json!({"role": "assistant", "content": seed.seed_assistant}));
                }
            }
        }
        msgs.extend(tail);
        msgs
    }

    pub async fn warm_lane(
        &self,
        lane: &str,
        model: &str,
        sys_prompt: &str,
        seed_user: &str,
        json_mode: bool,
        tools: Option<Value>,
        max_tokens: u32,
        cancel: CancellationToken,
    ) -> Result<bool> {
        if !self.enabled {
            return Ok(false);
        }
        {
            let st = self.state.lock().await;
            if let Some(existing) = st.seeds.get(lane) {
                if existing.sys_hash == sys_prompt {
                    return Ok(true);
                }
            }
        }
        let cache_key = self.lane_key(lane).await;
        let mut payload = json!({
            "model": model,
            "stream": false,
            "temperature": 0,
            "max_tokens": max_tokens,
            "chat_template_kwargs": {"enable_thinking": false},
            "messages": [
                {"role": "system", "content": sys_prompt},
                {"role": "user", "content": seed_user}
            ]
        });
        if let Some(k) = cache_key {
            payload["prompt_cache_key"] = Value::String(k);
        }
        if json_mode {
            payload["response_format"] = json!({"type": "json_object"});
        }
        if let Some(t) = tools {
            payload["tools"] = t;
        }
        let res = self
            .complete_json_raw(&payload, Duration::from_secs(25), cancel)
            .await?;
        let reply = res.content.trim().to_string();
        if reply.is_empty() {
            return Ok(false);
        }
        let mut st = self.state.lock().await;
        st.seeds.insert(
            lane.to_string(),
            LaneSeed {
                sys_hash: sys_prompt.to_string(),
                seed_user: seed_user.to_string(),
                seed_assistant: reply,
                warm_payload: payload,
            },
        );
        st.seed_age.insert(lane.to_string(), 0);
        st.needs_reseed.remove(lane);
        Ok(true)
    }

    /// Background idle maintenance:
    /// 1) Re-seed any lane whose 1-turn KVMem prefix snapshot was evicted (`needs_reseed`).
    /// 2) Send cheap 2-turn `max_tokens=1` pings (~210-340ms) for aged lanes (`fast`/`compact`/`agent`),
    ///    promoting any silent miss straight into a 1-turn reseed.
    pub fn schedule_keepalive(&self, model: String, delay_ms: u64) {
        if !self.enabled || !self.keepalive_enabled {
            return;
        }
        let client = self.clone();
        tokio::spawn(async move {
            let token = CancellationToken::new();
            {
                let mut st = client.state.lock().await;
                if let Some(old) = st.bg_cancel.replace(token.clone()) {
                    old.cancel();
                }
            }
            tokio::select! {
                _ = token.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => {}
            }
            for _ in 0..3 {
                if token.is_cancelled() {
                    break;
                }
                let pick: Option<(String, bool, LaneSeed)> = {
                    let st = client.state.lock().await;
                    let mut chosen: Option<(String, bool, LaneSeed)> = None;
                    // Priority 1: restore any evicted 1-turn prefix snapshot
                    for lane in ["fast", "compact", "agent"] {
                        if st.needs_reseed.contains(lane) {
                            if let Some(seed) = st.seeds.get(lane) {
                                chosen = Some((lane.to_string(), true, seed.clone()));
                                break;
                            }
                        }
                    }
                    // Priority 2: keep aged warm lanes pinned in KVMem LRU
                    if chosen.is_none() {
                        let mut best: Option<(String, u32, LaneSeed)> = None;
                        for lane in ["fast", "compact", "agent"] {
                            let age = st.seed_age.get(lane).copied().unwrap_or(0);
                            if age >= 5 {
                                if let Some(seed) = st.seeds.get(lane) {
                                    if best.as_ref().map(|b| age > b.1).unwrap_or(true) {
                                        best = Some((lane.to_string(), age, seed.clone()));
                                    }
                                }
                            }
                        }
                        chosen = best.map(|(l, _, s)| (l, false, s));
                    }
                    chosen
                };
                let Some((lane, is_reseed, seed)) = pick else {
                    break;
                };
                let idle = client
                    .is_idle(Duration::from_millis(900))
                    .await
                    .unwrap_or(false);
                if !idle || token.is_cancelled() {
                    break;
                }
                if is_reseed {
                    let mut reseed = seed.warm_payload.clone();
                    reseed["model"] = Value::String(model.clone());
                    reseed["stream"] = Value::Bool(false);
                    match client
                        .complete_json_raw(&reseed, Duration::from_secs(20), token.clone())
                        .await
                    {
                        Ok(res) => {
                            let reply = res.content.trim().to_string();
                            {
                                let mut st = client.state.lock().await;
                                if !reply.is_empty() {
                                    if let Some(s) = st.seeds.get_mut(&lane) {
                                        s.seed_assistant = reply;
                                    }
                                }
                                st.needs_reseed.remove(&lane);
                            }
                            client.touch_lane(&lane, true).await;
                        }
                        Err(_) => break,
                    }
                } else {
                    let mut ping = seed.warm_payload.clone();
                    ping["model"] = Value::String(model.clone());
                    ping["stream"] = Value::Bool(false);
                    ping["max_tokens"] = Value::Number(1.into());
                    if let Some(obj) = ping.as_object_mut() {
                        obj.remove("response_format");
                    }
                    let mut msgs = seed.warm_payload["messages"]
                        .as_array()
                        .cloned()
                        .unwrap_or_default();
                    msgs.push(json!({"role": "assistant", "content": seed.seed_assistant}));
                    msgs.push(json!({"role": "user", "content": "keepalive ping check"}));
                    ping["messages"] = Value::Array(msgs);
                    match client
                        .complete_json_raw(&ping, Duration::from_secs(12), token.clone())
                        .await
                    {
                        Ok(res) => {
                            if res.usage.prompt_tokens >= 500 && res.usage.cached_tokens == 0 {
                                // Silent eviction caught by keepalive ping -> re-seed 1-turn snapshot next step
                                let mut st = client.state.lock().await;
                                st.needs_reseed.insert(lane.clone());
                            } else {
                                client.touch_lane(&lane, true).await;
                            }
                        }
                        Err(_) => break,
                    }
                }
            }
        });
    }

    pub async fn complete_json_raw(
        &self,
        payload: &Value,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<ChatResult> {
        let t0 = Instant::now();
        let req = self
            .http
            .post(format!("{}/v1/chat/completions", self.base_url))
            .header("authorization", "Bearer local")
            .header("content-type", "application/json")
            .timeout(timeout)
            .json(payload)
            .send();
        let resp = tokio::select! {
            _ = cancel.cancelled() => return Err(anyhow!("Inference cancelled")),
            r = req => r.context("KVMem HTTP error")?,
        };
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(anyhow!(
                "KVMem HTTP {}: {}",
                status,
                &body[..body.len().min(200)]
            ));
        }
        let body: Value = tokio::select! {
            _ = cancel.cancelled() => return Err(anyhow!("Inference cancelled")),
            b = resp.json() => b.context("KVMem invalid JSON")?,
        };
        let elapsed_ms = t0.elapsed().as_millis() as u64;
        let msg = &body["choices"][0]["message"];
        let content = msg["content"].as_str().unwrap_or("").to_string();
        let tool_calls = parse_tool_calls(&msg["tool_calls"]);
        let usage = parse_usage(&body["usage"]);
        Ok(ChatResult {
            content,
            tool_calls,
            usage,
            elapsed_ms,
            ttft_ms: elapsed_ms,
        })
    }

    /// Streaming SSE completion with instant mid-prefill / mid-decode abort.
    pub async fn complete_stream(
        &self,
        payload: &Value,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<ChatResult> {
        self.cancel_background().await;
        let mut p = payload.clone();
        p["stream"] = Value::Bool(true);
        p["stream_options"] = json!({"include_usage": true});
        let t0 = Instant::now();
        let send_fut = self
            .http
            .post(format!("{}/v1/chat/completions", self.base_url))
            .header("authorization", "Bearer local")
            .header("content-type", "application/json")
            .timeout(timeout)
            .json(&p)
            .send();
        let resp = tokio::select! {
            _ = cancel.cancelled() => return Err(anyhow!("Inference cancelled")),
            r = send_fut => r.context("KVMem stream HTTP error")?,
        };
        if !resp.status().is_success() {
            let status = resp.status();
            return Err(anyhow!("KVMem stream HTTP {}", status));
        }
        let mut stream = resp.bytes_stream();
        let mut buf = String::new();
        let mut content = String::new();
        let mut usage = Usage::default();
        let mut ttft_ms = 0u64;
        let mut saw_done = false;
        let mut tc_map: HashMap<usize, (String, String, String)> = HashMap::new();

        loop {
            let next = tokio::select! {
                _ = cancel.cancelled() => return Err(anyhow!("Inference cancelled")),
                item = stream.next() => item,
            };
            let Some(chunk_res) = next else { break };
            let bytes = chunk_res.context("SSE read error")?;
            buf.push_str(&String::from_utf8_lossy(&bytes));
            while let Some(nl) = buf.find('\n') {
                let line = buf[..nl].trim().to_string();
                buf.drain(..=nl);
                if line.is_empty() || line.starts_with(':') {
                    continue;
                }
                let Some(data) = line.strip_prefix("data:") else {
                    continue;
                };
                let data = data.trim();
                if data == "[DONE]" {
                    saw_done = true;
                    break;
                }
                let Ok(v) = serde_json::from_str::<Value>(data) else {
                    continue;
                };
                if let Some(u) = v.get("usage").filter(|u| u.is_object()) {
                    usage = parse_usage(u);
                }
                let delta = &v["choices"][0]["delta"];
                if let Some(c) = delta["content"].as_str() {
                    if !c.is_empty() {
                        if ttft_ms == 0 {
                            ttft_ms = t0.elapsed().as_millis() as u64;
                        }
                        content.push_str(c);
                    }
                }
                if let Some(arr) = delta["tool_calls"].as_array() {
                    if ttft_ms == 0 {
                        ttft_ms = t0.elapsed().as_millis() as u64;
                    }
                    for tc in arr {
                        let idx = tc["index"].as_u64().unwrap_or(0) as usize;
                        let entry = tc_map.entry(idx).or_default();
                        if let Some(id) = tc["id"].as_str() {
                            entry.0.push_str(id);
                        }
                        if let Some(name) = tc["function"]["name"].as_str() {
                            entry.1.push_str(name);
                        }
                        if let Some(args) = tc["function"]["arguments"].as_str() {
                            entry.2.push_str(args);
                        }
                    }
                }
            }
            if saw_done {
                break;
            }
        }
        if !saw_done && content.is_empty() && tc_map.is_empty() {
            return Err(anyhow!("Truncated SSE stream"));
        }
        let mut indices: Vec<usize> = tc_map.keys().copied().collect();
        indices.sort_unstable();
        let tool_calls = indices
            .into_iter()
            .filter_map(|i| {
                let (id, name, arguments) = tc_map.remove(&i)?;
                if name.is_empty() {
                    None
                } else {
                    Some(ToolCall {
                        id: if id.is_empty() {
                            format!("call_{}", i)
                        } else {
                            id
                        },
                        name,
                        arguments,
                    })
                }
            })
            .collect();
        let elapsed_ms = t0.elapsed().as_millis() as u64;
        Ok(ChatResult {
            content,
            tool_calls,
            usage,
            elapsed_ms,
            ttft_ms: if ttft_ms == 0 { elapsed_ms } else { ttft_ms },
        })
    }
}

fn parse_usage(v: &Value) -> Usage {
    Usage {
        prompt_tokens: v["prompt_tokens"].as_u64().unwrap_or(0),
        completion_tokens: v["completion_tokens"].as_u64().unwrap_or(0),
        cached_tokens: v["prompt_tokens_details"]["cached_tokens"]
            .as_u64()
            .unwrap_or(0),
    }
}

fn parse_tool_calls(v: &Value) -> Vec<ToolCall> {
    let Some(arr) = v.as_array() else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|tc| {
            let id = tc["id"].as_str()?.to_string();
            let name = tc["function"]["name"].as_str()?.to_string();
            let arguments = tc["function"]["arguments"]
                .as_str()
                .unwrap_or("{}")
                .to_string();
            Some(ToolCall {
                id,
                name,
                arguments,
            })
        })
        .collect()
}

pub fn strip_json_fence(raw: &str) -> &str {
    let t = raw.trim();
    if let Some(rest) = t.strip_prefix("```") {
        let rest = rest
            .strip_prefix("json")
            .or_else(|| rest.strip_prefix("JSON"))
            .unwrap_or(rest);
        if let Some(inner) = rest.trim().strip_suffix("```") {
            return inner.trim();
        }
    }
    t
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_markdown_json_fences() {
        assert_eq!(strip_json_fence("```json\n{\"op\":\"cancel\"}\n```"), "{\"op\":\"cancel\"}");
        assert_eq!(strip_json_fence("  {\"op\":\"keys\"} "), "{\"op\":\"keys\"}");
    }

    #[test]
    fn seed_constants_meet_kvmem_backtrack_threshold() {
        assert!(AGENT_SEED_USER.len() >= 12);
        assert!(FAST_SEED_USER.len() >= 12);
        assert!(COMPACT_SEED_USER.len() >= 12);
    }
}
