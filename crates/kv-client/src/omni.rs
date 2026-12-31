//! Optional Qwen-Omni request helpers.
//!
//! Omni support is deliberately model- and API-mode scoped. Regular models keep
//! the existing request shape, while an explicitly selected Omni model receives
//! the OpenAI-compatible modality fields required by Qwen-Omni.

use serde_json::{json, Value};

/// Internal caller hint stripped before sending HTTP requests.
/// Set to `false` on non-user-facing JSON/warmup calls redirected to SSE so
/// internal routing, warmup, and verification requests never synthesize speech.
pub(crate) const INTERNAL_ALLOW_AUDIO_KEY: &str = "_kv_allow_audio";

/// A decoded audio fragment from an OpenAI-compatible streamed completion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioChunk {
    pub data: Vec<u8>,
    pub first: bool,
    pub last: bool,
}

/// Model-name detection with an explicit environment override.
///
/// `DIVE_OMNI=0` disables the optional path even for an Omni-looking model.
/// `DIVE_OMNI=1` enables it for a compatible endpoint whose model name does not
/// contain `omni`.
pub fn is_omni_model(model: &str) -> bool {
    if let Ok(raw) = std::env::var("DIVE_OMNI") {
        let value = raw.trim().to_ascii_lowercase();
        if matches!(value.as_str(), "0" | "false" | "off" | "no") {
            return false;
        }
        if matches!(value.as_str(), "1" | "true" | "on" | "yes") {
            return true;
        }
    }
    let lower = model.to_ascii_lowercase();
    lower.contains("omni") || lower.contains("minicpm-o") || lower.contains("minicpm_o")
}

/// Whether an Omni request should ask the model to synthesize speech as well as
/// text. Text remains the default so existing desktop actions stay fast and
/// deterministic. Set `DIVE_OMNI_OUTPUT=audio` or `text+audio` to enable the
/// streamed audio path.
pub fn omni_audio_output_enabled() -> bool {
    std::env::var("DIVE_OMNI_OUTPUT")
        .or_else(|_| std::env::var("DIVE_OMNI_AUDIO_OUTPUT"))
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "audio" | "text+audio" | "text_audio" | "both" | "1" | "true" | "on"
            )
        })
        .unwrap_or(false)
}

fn is_dashscope_endpoint(base_url: &str) -> bool {
    let lower = base_url.to_ascii_lowercase();
    lower.contains("dashscope.aliyuncs.com") || lower.contains("dashscope-intl.aliyuncs.com")
}

/// Normalize `input_audio.data` fields for the target endpoint dialect:
/// - Standard OpenAI / `vllm serve --omni` expect raw base64 payloads.
/// - DashScope Qwen-Omni expects a `data:audio/<fmt>;base64,...` URI prefix.
pub fn normalize_input_audio_parts(payload: &mut Value, base_url: &str) {
    let want_data_uri = is_dashscope_endpoint(base_url);
    let Some(msgs) = payload.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    for msg in msgs {
        let Some(parts) = msg.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        for part in parts {
            if part.get("type").and_then(Value::as_str) != Some("input_audio") {
                continue;
            }
            let Some(audio_obj) = part.get_mut("input_audio").and_then(Value::as_object_mut) else {
                continue;
            };
            let fmt = audio_obj
                .get("format")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("wav")
                .to_string();
            let Some(raw) = audio_obj.get("data").and_then(Value::as_str) else {
                continue;
            };
            let stripped = raw
                .strip_prefix("data:")
                .and_then(|rest| rest.split_once(";base64,"))
                .map(|(_, b64)| b64)
                .unwrap_or(raw);
            let normalized = if want_data_uri {
                format!("data:audio/{};base64,{}", fmt, stripped)
            } else {
                stripped.to_string()
            };
            audio_obj.insert("data".into(), Value::String(normalized));
        }
    }
}

fn is_audio_output_permitted(payload: &Value, explicit_allow: Option<bool>) -> bool {
    if explicit_allow == Some(false) {
        return false;
    }
    if payload.get("response_format").is_some() {
        return false;
    }
    if payload.get("prefill_only").and_then(Value::as_bool) == Some(true) {
        return false;
    }
    if payload.get("kv_pin").and_then(Value::as_bool) == Some(true) {
        return false;
    }
    if payload.get("tool_choice").and_then(Value::as_str) == Some("required") {
        return false;
    }
    if payload.get("max_tokens").and_then(Value::as_u64).unwrap_or(32) < 32 {
        return false;
    }
    if let Some(key) = payload.get("prompt_cache_key").and_then(Value::as_str) {
        if matches!(
            key,
            "dive-fast"
                | "dive-compact"
                | "dive-compact-live"
                | "dive-agent-anchor"
                | "dive-review"
                | "dive-spec"
                | "dive-vision"
        ) {
            return false;
        }
    }
    true
}

/// Add optional Qwen-Omni output modality fields to an OpenAI-compatible
/// request. Non-Omni models are unchanged. Non-streaming, warmup, structured
/// JSON, and zero-token requests always remain text-only.
pub fn apply_omni_request_fields(payload: &mut Value, streaming: bool) {
    apply_omni_request_fields_with_output(payload, streaming, omni_audio_output_enabled(), "");
}

/// Endpoint-aware variant of [`apply_omni_request_fields`] that also normalizes
/// `input_audio.data` between raw base64 (OpenAI / `vllm serve --omni`) and
/// `data:audio/wav;base64,...` (DashScope).
pub fn apply_omni_request_fields_for_endpoint(
    payload: &mut Value,
    streaming: bool,
    base_url: &str,
) {
    apply_omni_request_fields_with_output(
        payload,
        streaming,
        omni_audio_output_enabled(),
        base_url,
    );
}

fn apply_omni_request_fields_with_output(
    payload: &mut Value,
    streaming: bool,
    audio_output_enabled: bool,
    base_url: &str,
) {
    let explicit_allow = payload
        .as_object_mut()
        .and_then(|o| o.remove(INTERNAL_ALLOW_AUDIO_KEY))
        .and_then(|v| v.as_bool());

    let Some(model) = payload.get("model").and_then(Value::as_str).map(str::to_string) else {
        return;
    };
    if !is_omni_model(&model) {
        return;
    }
    normalize_input_audio_parts(payload, base_url);

    let generating = payload
        .get("max_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(1)
        > 0;
    let with_audio = streaming
        && generating
        && audio_output_enabled
        && is_audio_output_permitted(payload, explicit_allow);
    payload["modalities"] = if with_audio {
        json!(["text", "audio"])
    } else {
        json!(["text"])
    };

    if with_audio {
        // Qwen2.5-Omni and DashScope use the OpenAI audio object, while
        // vLLM-Omni accepts the top-level speaker field.
        let legacy_audio_api = is_dashscope_endpoint(base_url)
            || model.to_ascii_lowercase().contains("qwen2.5")
            || model.to_ascii_lowercase().contains("omni-turbo");
        if legacy_audio_api {
            payload["audio"] = json!({"format": "wav"});
        }
        if let Ok(voice) = std::env::var("DIVE_OMNI_SPEAKER") {
            let voice = voice.trim();
            if !voice.is_empty() {
                payload["speaker"] = Value::String(voice.to_string());
                if legacy_audio_api {
                    payload["audio"]["voice"] = Value::String(voice.to_string());
                }
            }
        }
    }
}

/// Remove KVMem-only request extensions when Omni is used through a stock
/// OpenAI-compatible API. Co-designed KVMem requests keep these fields.
pub fn strip_stock_extensions(payload: &mut Value, codesign: bool) {
    let is_omni = payload
        .get("model")
        .and_then(Value::as_str)
        .is_some_and(is_omni_model);
    if codesign || !is_omni {
        return;
    }
    for key in [
        "prompt_cache_key",
        "strata_checkpoint",
        "kv_priority",
        "kv_pin",
        "kv_reason",
        "prefill_only",
        "chat_template_kwargs",
        "reasoning_budget_tokens",
    ] {
        if let Some(object) = payload.as_object_mut() {
            object.remove(key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_omni_model_and_adds_text_modality() {
        let mut payload = json!({"model": "Qwen/Qwen3-Omni-30B-A3B-Instruct", "max_tokens": 32});
        apply_omni_request_fields(&mut payload, true);
        assert_eq!(payload["modalities"], json!(["text"]));

        let mut minicpm = json!({"model": "minicpm-o-5.5", "max_tokens": 128});
        apply_omni_request_fields_with_output(&mut minicpm, true, true, "http://127.0.0.1:18088");
        assert_eq!(minicpm["modalities"], json!(["text", "audio"]));
        assert!(is_omni_model("openbmb/MiniCPM-o-5_5"));
        assert!(!is_omni_model("openbmb/MiniCPM-V-2_6"));
    }

    #[test]
    fn adds_audio_modality_and_legacy_audio_config() {
        let mut payload = json!({"model": "qwen-omni-turbo", "max_tokens": 128});
        apply_omni_request_fields_with_output(&mut payload, true, true, "");
        assert_eq!(payload["modalities"], json!(["text", "audio"]));
        assert_eq!(payload["audio"]["format"], "wav");
    }

    #[test]
    fn keeps_structured_warmup_and_fast_lanes_text_only_even_when_audio_output_enabled() {
        // Structured JSON (fast router / compact / overlay)
        let mut fast = json!({
            "model": "Qwen/Qwen3-Omni-30B-A3B-Instruct",
            "max_tokens": 128,
            "response_format": {"type": "json_object"}
        });
        apply_omni_request_fields_with_output(&mut fast, true, true, "");
        assert_eq!(fast["modalities"], json!(["text"]));
        assert!(fast.get("audio").is_none());

        // Warmup / pinned anchor
        let mut warm = json!({
            "model": "Qwen/Qwen3-Omni-30B-A3B-Instruct",
            "max_tokens": 64,
            "kv_pin": true
        });
        apply_omni_request_fields_with_output(&mut warm, true, true, "");
        assert_eq!(warm["modalities"], json!(["text"]));

        // Redirected complete_json_raw call with internal hint
        let mut redirected = json!({
            "model": "Qwen/Qwen3-Omni-30B-A3B-Instruct",
            "max_tokens": 256,
            "_kv_allow_audio": false
        });
        apply_omni_request_fields_with_output(&mut redirected, true, true, "");
        assert_eq!(redirected["modalities"], json!(["text"]));
        assert!(redirected.get(INTERNAL_ALLOW_AUDIO_KEY).is_none());
    }

    #[test]
    fn normalizes_input_audio_between_vllm_raw_base64_and_dashscope_data_uri() {
        let base_payload = json!({
            "model": "Qwen/Qwen3-Omni-30B-A3B-Instruct",
            "max_tokens": 128,
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": "hello"},
                    {"type": "input_audio", "input_audio": {"data": "data:audio/wav;base64,UklGRg==", "format": "wav"}}
                ]
            }]
        });

        // vLLM-Omni / OpenAI expects raw base64 (no data: prefix)
        let mut vllm = base_payload.clone();
        apply_omni_request_fields_with_output(&mut vllm, true, false, "http://127.0.0.1:8091");
        assert_eq!(
            vllm["messages"][0]["content"][1]["input_audio"]["data"],
            "UklGRg=="
        );

        // DashScope expects data:audio/wav;base64,... prefix
        let mut ds = base_payload;
        ds["messages"][0]["content"][1]["input_audio"]["data"] = json!("UklGRg==");
        apply_omni_request_fields_with_output(
            &mut ds,
            true,
            false,
            "https://dashscope.aliyuncs.com/compatible-mode",
        );
        assert_eq!(
            ds["messages"][0]["content"][1]["input_audio"]["data"],
            "data:audio/wav;base64,UklGRg=="
        );
    }

    #[test]
    fn stock_extensions_are_removed_only_for_omni() {
        let mut payload = json!({
            "model": "qwen-omni-turbo",
            "prompt_cache_key": "dive-agent",
            "chat_template_kwargs": {"enable_thinking": false}
        });
        strip_stock_extensions(&mut payload, false);
        assert!(payload.get("prompt_cache_key").is_none());
        assert!(payload.get("chat_template_kwargs").is_none());
    }
}
