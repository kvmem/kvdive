//! Optional Qwen-Omni request helpers.
//!
//! Omni support is deliberately model- and API-mode scoped. Regular models keep
//! the existing request shape, while an explicitly selected Omni model receives
//! the OpenAI-compatible modality fields required by Qwen-Omni.

use serde_json::{json, Value};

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
    model.to_ascii_lowercase().contains("omni")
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

/// Add optional Qwen-Omni output modality fields to an OpenAI-compatible
/// request. Non-Omni models are unchanged. Non-streaming and zero-token
/// requests remain text-only because Omni generation is streaming.
pub fn apply_omni_request_fields(payload: &mut Value, streaming: bool) {
    apply_omni_request_fields_with_output(payload, streaming, omni_audio_output_enabled());
}

fn apply_omni_request_fields_with_output(
    payload: &mut Value,
    streaming: bool,
    audio_output_enabled: bool,
) {
    let Some(model) = payload.get("model").and_then(Value::as_str) else {
        return;
    };
    if !is_omni_model(model) {
        return;
    }
    let model = model.to_string();
    let generating = payload
        .get("max_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(1)
        > 0;
    let with_audio = streaming && generating && audio_output_enabled;
    payload["modalities"] = if with_audio {
        json!(["text", "audio"])
    } else {
        json!(["text"])
    };

    if with_audio {
        // Qwen2.5-Omni and DashScope use the OpenAI audio object, while
        // vLLM-Omni accepts the top-level speaker field.
        let legacy_audio_api = model.to_ascii_lowercase().contains("qwen2.5")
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
    }

    #[test]
    fn adds_audio_modality_and_legacy_audio_config() {
        let mut payload = json!({"model": "qwen-omni-turbo", "max_tokens": 32});
        apply_omni_request_fields_with_output(&mut payload, true, true);
        assert_eq!(payload["modalities"], json!(["text", "audio"]));
        assert_eq!(payload["audio"]["format"], "wav");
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
