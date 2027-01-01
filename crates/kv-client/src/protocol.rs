//! Shared wire-protocol types and URL/text utilities for LLM backends.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::net::IpAddr;
use std::str::FromStr;

/// Wire protocol used for regular model turns.
///
/// `OpenAiCompatible` is the default and preserves local KVMem and standard
/// OpenAI-compatible `/v1/chat/completions` behavior. The other modes translate
/// KV-Dive's internal chat/tool payloads into each provider's native format
/// while keeping the planner-facing `ChatResult` and `ToolCall` types unchanged.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LlmApiMode {
    #[default]
    OpenAiCompatible,
    OpenAiResponses,
    AnthropicMessages,
}

impl LlmApiMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenAiCompatible => "openai_compatible",
            Self::OpenAiResponses => "openai_responses",
            Self::AnthropicMessages => "anthropic_messages",
        }
    }

    pub fn display_label(self) -> &'static str {
        match self {
            Self::OpenAiCompatible => "OpenAI-compatible",
            Self::OpenAiResponses => "OpenAI Responses",
            Self::AnthropicMessages => "Anthropic Messages",
        }
    }

    /// Strictly parse a recognized wire protocol name or alias.
    pub fn parse_strict(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "responses" | "openai_responses" | "openai-responses" | "openai-response"
            | "openai_responses_api" => Some(Self::OpenAiResponses),
            "anthropic" | "messages" | "anthropic_messages" | "anthropic-messages"
            | "anthropic-response" => Some(Self::AnthropicMessages),
            "openai_compatible" | "openai-compatible" | "chat_completions" | "chat-completions"
            | "openai" | "kvmem" => Some(Self::OpenAiCompatible),
            _ => None,
        }
    }

    /// Parse user-facing aliases accepted by environment variables and settings files.
    /// Unknown values deliberately fall back to `OpenAiCompatible`.
    pub fn parse(raw: &str) -> Self {
        Self::parse_strict(raw).unwrap_or_default()
    }

    pub fn from_env() -> Self {
        [
            "DIVE_API_MODE",
            "DIVE_LLM_API_MODE",
            "KVMEM_API_MODE",
            "KVDIVE_API_MODE",
        ]
        .iter()
        .find_map(|key| std::env::var(key).ok().filter(|v| !v.trim().is_empty()))
        .map(|v| Self::parse(&v))
        .unwrap_or_default()
    }

    pub fn supports_kvmem_extensions(self) -> bool {
        matches!(self, Self::OpenAiCompatible)
    }

    /// Mode-scoped API key environment variable search order.
    /// Deliberately avoids cross-sending `ANTHROPIC_API_KEY` to OpenAI endpoints
    /// or `OPENAI_API_KEY` to Anthropic endpoints.
    pub fn api_key_env_vars(self) -> &'static [&'static str] {
        match self {
            Self::AnthropicMessages => &["KVMEM_API_KEY", "ANTHROPIC_API_KEY"],
            Self::OpenAiResponses | Self::OpenAiCompatible => &["KVMEM_API_KEY", "OPENAI_API_KEY"],
        }
    }
}

fn extract_url_host(url: &str) -> &str {
    let trimmed = url.trim();
    let without_scheme = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
        .or_else(|| trimmed.strip_prefix("HTTP://"))
        .or_else(|| trimmed.strip_prefix("HTTPS://"))
        .unwrap_or(trimmed);
    let authority = without_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    if host_port.is_empty() {
        return "";
    }
    if let Some(rest) = host_port.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or("")
    }
}

/// Returns true when `raw` looks like an unexpanded environment variable placeholder
/// (such as `${OPENAI_API_KEY}`, `$DEEPSEEK_API_KEY`, or `%OPENAI_API_KEY%`) rather
/// than a real credential value.
///
/// MCP hosts that do not interpolate `${...}` inside static env maps pass these literal
/// strings to child processes; filtering them out prevents overriding a valid encrypted
/// API key already persisted in `settings.json`.
pub fn is_unexpanded_env_placeholder(raw: &str) -> bool {
    let t = raw.trim();
    if t.is_empty() {
        return false;
    }
    if let Some(inner) = t.strip_prefix("${").and_then(|s| s.strip_suffix('}')) {
        return !inner.is_empty()
            && inner
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_');
    }
    if let Some(inner) = t.strip_prefix('%').and_then(|s| s.strip_suffix('%')) {
        return !inner.is_empty()
            && inner
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
    }
    if let Some(rest) = t.strip_prefix('$') {
        return !rest.is_empty()
            && rest
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
            && rest.chars().any(|c| c.is_ascii_uppercase());
    }
    false
}

/// Returns true when `url` targets a loopback host (`localhost`, `127.0.0.0/8`, `[::1]`).
/// Loopback calls bypass system HTTP proxies so local KVMem/llama-server never gets
/// hijacked by Clash/corporate proxies, while remote cloud APIs honor `HTTPS_PROXY`.
pub fn is_loopback_url(url: &str) -> bool {
    let host = extract_url_host(url);
    if host.is_empty() {
        return false;
    }
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    IpAddr::from_str(host).is_ok_and(|ip| ip.is_loopback())
}

/// Returns true when `url` targets loopback, RFC 1918 LAN (`10/8`, `172.16/12`, `192.168/16`),
/// RFC 6598 CGNAT/mesh VPN (`100.64/10`), link-local, IPv6 ULA (`fc00::/7`), or `.local`/`.lan`/`.internal`.
/// Thin clients connecting to a LAN or campus GPU server bypass system HTTP proxies automatically
/// while public cloud endpoints continue honoring `HTTPS_PROXY`.
pub fn is_direct_local_or_private_url(url: &str) -> bool {
    if is_loopback_url(url) {
        return true;
    }
    let host = extract_url_host(url);
    if host.is_empty() {
        return false;
    }
    let lower = host.to_ascii_lowercase();
    if lower.ends_with(".local") || lower.ends_with(".lan") || lower.ends_with(".internal") {
        return true;
    }
    match IpAddr::from_str(host) {
        Ok(IpAddr::V4(v4)) => {
            let [a, b, _, _] = v4.octets();
            v4.is_private()
                || v4.is_link_local()
                || (a == 100 && (64..=127).contains(&b))
        }
        Ok(IpAddr::V6(v6)) => {
            let seg0 = v6.segments()[0];
            // Unique local (fc00::/7) or link-local unicast (fe80::/10)
            (seg0 & 0xfe00) == 0xfc00 || (seg0 & 0xffc0) == 0xfe80
        }
        Err(_) => false,
    }
}

/// Returns true when `base` already ends with a versioned OpenAI-compatible API prefix
/// (e.g. `/v1`, `/v4`, or `/v1beta/openai`) so appending `/v1/...` would duplicate the version.
fn base_has_versioned_api_suffix(base: &str) -> bool {
    let lower = base.to_ascii_lowercase();
    let trimmed = lower.trim_end_matches('/');
    let mut segs = trimmed.rsplit('/');
    let Some(last) = segs.next() else {
        return false;
    };
    let is_ver = |s: &str| {
        s.strip_prefix('v')
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
    };
    if is_ver(last) {
        return true;
    }
    if last == "openai" {
        if let Some(prev) = segs.next() {
            if let Some(rest) = prev.strip_prefix('v') {
                if rest.bytes().next().is_some_and(|b| b.is_ascii_digit()) {
                    return true;
                }
            }
        }
    }
    false
}

/// Join `base` and `path` cleanly without duplicating `/v1` when `base` already ends in a
/// versioned API prefix such as `/v1`, `/v4`, or `/v1beta/openai`.
pub fn join_endpoint_url(base: &str, path: &str) -> String {
    let base = base.trim().trim_end_matches('/');
    let norm_path = format!("/{}", path.trim_start_matches('/'));
    if base_has_versioned_api_suffix(base) && norm_path.starts_with("/v1/") {
        format!("{}{}", base, &norm_path[3..])
    } else {
        format!("{}{}", base, norm_path)
    }
}

/// Safely truncate a UTF-8 string to at most `max_bytes` bytes without panicking mid-char.
pub fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

pub fn value_to_text(value: &Value) -> String {
    if let Some(s) = value.as_str() {
        s.to_string()
    } else if value.is_null() {
        String::new()
    } else {
        value.to_string()
    }
}

/// Normalize provider-specific stop reasons into the OpenAI-style finish reasons
/// expected by `kv-core` (notably `"length"` for truncation recovery).
pub fn normalize_finish_reason(raw: Option<&str>) -> Option<String> {
    let s = raw?.trim();
    if s.is_empty() {
        return None;
    }
    let norm = match s {
        "max_tokens" | "incomplete" | "length" => "length",
        "tool_use" | "tool_calls" => "tool_calls",
        "end_turn" | "completed" | "stop" => "stop",
        other => other,
    };
    Some(norm.to_string())
}

/// Extract an error message from OpenAI Chat Completions, OpenAI Responses, or Anthropic
/// error payloads (both top-level `error` and Responses `response.error`).
pub(crate) fn extract_error_message(v: &Value) -> Option<String> {
    let err = v
        .get("error")
        .filter(|e| !e.is_null())
        .or_else(|| v.get("response").and_then(|r| r.get("error")).filter(|e| !e.is_null()))?;
    if let Some(s) = err.as_str() {
        let t = s.trim();
        if !t.is_empty() {
            return Some(t.to_string());
        }
    }
    if let Some(m) = err.get("message").and_then(|x| x.as_str()) {
        let t = m.trim();
        if !t.is_empty() {
            return Some(t.to_string());
        }
    }
    Some(err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_api_mode_aliases_and_scopes_api_keys() {
        assert_eq!(LlmApiMode::default(), LlmApiMode::OpenAiCompatible);
        assert_eq!(LlmApiMode::parse("responses"), LlmApiMode::OpenAiResponses);
        assert_eq!(
            LlmApiMode::parse("openai-responses"),
            LlmApiMode::OpenAiResponses
        );
        assert_eq!(LlmApiMode::parse("anthropic"), LlmApiMode::AnthropicMessages);
        assert_eq!(
            LlmApiMode::parse("anthropic-messages"),
            LlmApiMode::AnthropicMessages
        );
        assert_eq!(
            LlmApiMode::parse("openai_compatible"),
            LlmApiMode::OpenAiCompatible
        );
        assert_eq!(LlmApiMode::parse_strict("unknown"), None);
        assert!(!LlmApiMode::OpenAiResponses.supports_kvmem_extensions());
        assert!(!LlmApiMode::AnthropicMessages.supports_kvmem_extensions());
        assert!(LlmApiMode::OpenAiCompatible.supports_kvmem_extensions());

        assert!(!LlmApiMode::OpenAiResponses
            .api_key_env_vars()
            .contains(&"ANTHROPIC_API_KEY"));
        assert!(!LlmApiMode::AnthropicMessages
            .api_key_env_vars()
            .contains(&"OPENAI_API_KEY"));
    }

    #[test]
    fn detects_loopback_vs_remote_urls() {
        assert!(is_loopback_url("http://127.0.0.1:18200"));
        assert!(is_loopback_url("http://localhost:8080/v1"));
        assert!(is_loopback_url("http://[::1]:18200"));
        assert!(is_loopback_url("https://LOCALHOST:8443"));
        assert!(!is_loopback_url("https://api.openai.com"));
        assert!(!is_loopback_url("https://api.anthropic.com/v1"));
        assert!(!is_loopback_url("https://localhost.example.com"));

        assert!(is_direct_local_or_private_url("http://127.0.0.1:18200"));
        assert!(is_direct_local_or_private_url("http://10.129.4.8:18200"));
        assert!(is_direct_local_or_private_url("http://172.16.8.2:18200"));
        assert!(is_direct_local_or_private_url("http://192.168.1.50:18200"));
        assert!(is_direct_local_or_private_url("http://100.90.12.3:18200"));
        assert!(is_direct_local_or_private_url("http://gpu-box.local:18200"));
        assert!(is_direct_local_or_private_url("http://[fd00::1]:18200"));
        assert!(!is_direct_local_or_private_url("https://api.openai.com"));
        assert!(!is_direct_local_or_private_url("https://1.1.1.1/v1"));
        assert!(!is_direct_local_or_private_url("http://100.128.0.1:18200"));
    }

    #[test]
    fn joins_endpoint_urls_without_duplicate_v1() {
        assert_eq!(
            join_endpoint_url("https://api.openai.com", "/v1/responses"),
            "https://api.openai.com/v1/responses"
        );
        assert_eq!(
            join_endpoint_url("https://api.openai.com/v1/", "/v1/responses"),
            "https://api.openai.com/v1/responses"
        );
        assert_eq!(
            join_endpoint_url("https://proxy.example.com/openai/v1", "/v1/models"),
            "https://proxy.example.com/openai/v1/models"
        );
        assert_eq!(
            join_endpoint_url(
                "https://generativelanguage.googleapis.com/v1beta/openai",
                "/v1/chat/completions"
            ),
            "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions"
        );
        assert_eq!(
            join_endpoint_url("https://open.bigmodel.cn/api/paas/v4", "/v1/chat/completions"),
            "https://open.bigmodel.cn/api/paas/v4/chat/completions"
        );
        assert_eq!(
            join_endpoint_url(
                "https://dashscope.aliyuncs.com/compatible-mode",
                "/v1/chat/completions"
            ),
            "https://dashscope.aliyuncs.com/compatible-mode/v1/chat/completions"
        );
    }

    #[test]
    fn truncates_multibyte_utf8_without_panicking() {
        let zh = "请求失败：".repeat(40); // 600 bytes, 3 bytes per char
        let cut = truncate_utf8(&zh, 500);
        assert!(cut.len() <= 500);
        assert!(zh.starts_with(cut));
    }

    #[test]
    fn detects_unexpanded_env_placeholders() {
        assert!(is_unexpanded_env_placeholder("${DEEPSEEK_API_KEY}"));
        assert!(is_unexpanded_env_placeholder("  ${OPENAI_API_KEY}  "));
        assert!(is_unexpanded_env_placeholder("$ANTHROPIC_API_KEY"));
        assert!(is_unexpanded_env_placeholder("%KVMEM_API_KEY%"));
        assert!(!is_unexpanded_env_placeholder(""));
        assert!(!is_unexpanded_env_placeholder("sk-live-1234567890"));
        assert!(!is_unexpanded_env_placeholder("$not_all_caps"));
        assert!(!is_unexpanded_env_placeholder("${bad-name}"));
    }

    #[test]
    fn normalizes_provider_finish_reasons() {
        assert_eq!(normalize_finish_reason(Some("max_tokens")).as_deref(), Some("length"));
        assert_eq!(normalize_finish_reason(Some("incomplete")).as_deref(), Some("length"));
        assert_eq!(normalize_finish_reason(Some("tool_use")).as_deref(), Some("tool_calls"));
        assert_eq!(normalize_finish_reason(Some("end_turn")).as_deref(), Some("stop"));
        assert_eq!(normalize_finish_reason(Some("completed")).as_deref(), Some("stop"));
    }
}
