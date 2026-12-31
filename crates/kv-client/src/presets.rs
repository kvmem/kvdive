//! Curated cloud and local multimodal provider presets for zero-GPU onboarding,
//! `kv-dive init`, HUD quick-switch, and endpoint-scoped API key resolution.

use crate::protocol::{is_loopback_url, LlmApiMode};

/// Declarative descriptor for a supported cloud or local LLM provider preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderPreset {
    pub id: &'static str,
    pub display_name: &'static str,
    pub api_mode: LlmApiMode,
    pub default_url: &'static str,
    pub default_model: &'static str,
    pub api_key_env: Option<&'static str>,
    pub requires_api_key: bool,
    pub is_local: bool,
    pub notes: &'static str,
}

/// Ordered list of built-in provider presets (cloud zero-GPU presets first, then local engines).
pub const PROVIDER_PRESETS: &[ProviderPreset] = &[
    ProviderPreset {
        id: "openai",
        display_name: "OpenAI (Responses API)",
        api_mode: LlmApiMode::OpenAiResponses,
        default_url: "https://api.openai.com",
        default_model: "gpt-4o",
        api_key_env: Some("OPENAI_API_KEY"),
        requires_api_key: true,
        is_local: false,
        notes: "Multimodal cloud API; zero local GPU required.",
    },
    ProviderPreset {
        id: "anthropic",
        display_name: "Anthropic Claude (Messages API)",
        api_mode: LlmApiMode::AnthropicMessages,
        default_url: "https://api.anthropic.com",
        default_model: "claude-sonnet-4-20250514",
        api_key_env: Some("ANTHROPIC_API_KEY"),
        requires_api_key: true,
        is_local: false,
        notes: "Multimodal cloud API with automatic prompt caching.",
    },
    ProviderPreset {
        id: "dashscope",
        display_name: "Alibaba Cloud DashScope (Qwen-VL)",
        api_mode: LlmApiMode::OpenAiCompatible,
        default_url: "https://dashscope.aliyuncs.com/compatible-mode",
        default_model: "qwen-vl-max",
        api_key_env: Some("DASHSCOPE_API_KEY"),
        requires_api_key: true,
        is_local: false,
        notes: "China-friendly multimodal OpenAI-compatible cloud API.",
    },
    ProviderPreset {
        id: "openrouter",
        display_name: "OpenRouter (Multi-Model Gateway)",
        api_mode: LlmApiMode::OpenAiCompatible,
        default_url: "https://openrouter.ai/api/v1",
        default_model: "openai/gpt-4o",
        api_key_env: Some("OPENROUTER_API_KEY"),
        requires_api_key: true,
        is_local: false,
        notes: "Single key for OpenAI, Claude, Qwen, and Gemini vision models.",
    },
    ProviderPreset {
        id: "gemini",
        display_name: "Google Gemini (OpenAI-Compat · Free Tier)",
        api_mode: LlmApiMode::OpenAiCompatible,
        default_url: "https://generativelanguage.googleapis.com/v1beta/openai",
        default_model: "gemini-2.5-flash",
        api_key_env: Some("GEMINI_API_KEY"),
        requires_api_key: true,
        is_local: false,
        notes: "Free-tier multimodal vision + tool calling via Google AI Studio OpenAI-compatible API.",
    },
    ProviderPreset {
        id: "zhipu",
        display_name: "Zhipu BigModel (GLM-4V-Flash · Free Tier)",
        api_mode: LlmApiMode::OpenAiCompatible,
        default_url: "https://open.bigmodel.cn/api/paas/v4",
        default_model: "glm-4v-flash",
        api_key_env: Some("ZHIPU_API_KEY"),
        requires_api_key: true,
        is_local: false,
        notes: "China-friendly free-tier multimodal vision API (GLM-4V-Flash).",
    },
    ProviderPreset {
        id: "deepseek",
        display_name: "DeepSeek API",
        api_mode: LlmApiMode::OpenAiCompatible,
        default_url: "https://api.deepseek.com",
        default_model: "deepseek-chat",
        api_key_env: Some("DEEPSEEK_API_KEY"),
        requires_api_key: true,
        is_local: false,
        notes: "Low-cost multimodal + tool-calling API with automatic prefix caching (supports deepseek-chat / deepseek-flash).",
    },
    ProviderPreset {
        id: "ollama",
        display_name: "Ollama (Local)",
        api_mode: LlmApiMode::OpenAiCompatible,
        default_url: "http://127.0.0.1:11434",
        default_model: "qwen2.5vl:7b",
        api_key_env: None,
        requires_api_key: false,
        is_local: true,
        notes: "Local OpenAI-compatible server on port 11434.",
    },
    ProviderPreset {
        id: "llama-server",
        display_name: "llama.cpp / vLLM (Local)",
        api_mode: LlmApiMode::OpenAiCompatible,
        default_url: "http://127.0.0.1:8080",
        default_model: "local-vlm",
        api_key_env: None,
        requires_api_key: false,
        is_local: true,
        notes: "Standard local OpenAI-compatible server on port 8080.",
    },
    ProviderPreset {
        id: "minicpm-o",
        display_name: "MiniCPM-o 5.5 (Local Omni Bridge)",
        api_mode: LlmApiMode::OpenAiCompatible,
        default_url: "http://127.0.0.1:18088",
        default_model: "minicpm-o-5.5",
        api_key_env: None,
        requires_api_key: false,
        is_local: true,
        notes: "Local MiniCPM-o 5.5 vision, audio & 24 kHz native speech via integrations/minicpm-o/bridge.py.",
    },
    ProviderPreset {
        id: "kvmem",
        display_name: "Local KVMem (Full-Duplex Flagship)",
        api_mode: LlmApiMode::OpenAiCompatible,
        default_url: "http://127.0.0.1:18200",
        default_model: "qwen4-35b-a3b",
        api_key_env: None,
        requires_api_key: false,
        is_local: true,
        notes: "3.88x KV-cache speedup, speculative prefill, and <1 ms server interrupt.",
    },
];

/// Look up a built-in provider preset by canonical ID or common alias.
pub fn find_provider_preset(query: &str) -> Option<&'static ProviderPreset> {
    let norm = query.trim().to_ascii_lowercase();
    if norm.is_empty() {
        return None;
    }
    let canonical = match norm.as_str() {
        "openai" | "gpt" | "gpt-4o" | "gpt4o" => "openai",
        "anthropic" | "claude" => "anthropic",
        "dashscope" | "bailian" | "aliyun" | "qwen" | "qwen-vl" => "dashscope",
        "openrouter" | "or" => "openrouter",
        "gemini" | "google" | "google-ai" | "aistudio" => "gemini",
        "zhipu" | "glm" | "bigmodel" | "chatglm" => "zhipu",
        "deepseek" | "ds" => "deepseek",
        "ollama" => "ollama",
        "llama-server" | "llama_server" | "llama" | "llama.cpp" | "llamacpp" | "vllm" => {
            "llama-server"
        }
        "minicpm-o" | "minicpm_o" | "minicpm" | "llama-omni" | "llama-omni-server" => "minicpm-o",
        "kvmem" | "local" | "strata" | "polystrata" => "kvmem",
        other => other,
    };
    PROVIDER_PRESETS.iter().find(|p| p.id == canonical)
}

/// Infer the closest built-in preset from a configured endpoint URL and wire protocol.
pub fn infer_provider_preset(url: &str, api_mode: LlmApiMode) -> Option<&'static ProviderPreset> {
    let lower = url.trim().to_ascii_lowercase();
    if lower.contains("api.anthropic.com") || api_mode == LlmApiMode::AnthropicMessages {
        return find_provider_preset("anthropic");
    }
    if lower.contains("api.openai.com") || api_mode == LlmApiMode::OpenAiResponses {
        return find_provider_preset("openai");
    }
    if lower.contains("dashscope.aliyuncs.com") || lower.contains("dashscope-intl.aliyuncs.com") {
        return find_provider_preset("dashscope");
    }
    if lower.contains("openrouter.ai") {
        return find_provider_preset("openrouter");
    }
    if lower.contains("generativelanguage.googleapis.com") {
        return find_provider_preset("gemini");
    }
    if lower.contains("open.bigmodel.cn") {
        return find_provider_preset("zhipu");
    }
    if lower.contains("api.deepseek.com") {
        return find_provider_preset("deepseek");
    }
    if is_loopback_url(&lower) {
        if lower.contains(":11434") {
            return find_provider_preset("ollama");
        }
        if lower.contains(":18088") {
            return find_provider_preset("minicpm-o");
        }
        if lower.contains(":18200") {
            return find_provider_preset("kvmem");
        }
        if lower.contains(":8080") || lower.contains(":8000") {
            return find_provider_preset("llama-server");
        }
    }
    None
}

/// Ordered environment variable names checked for API keys for a given endpoint URL & wire mode.
///
/// Always checks `KVMEM_API_KEY` first, then any provider-specific key inferred from `url`
/// (such as `DASHSCOPE_API_KEY`, `DEEPSEEK_API_KEY`, or `OPENROUTER_API_KEY`), followed by
/// `api_mode.api_key_env_vars()`. Never cross-sends `ANTHROPIC_API_KEY` to OpenAI endpoints
/// or `OPENAI_API_KEY` to Anthropic endpoints.
pub fn api_key_env_vars_for_endpoint(url: &str, api_mode: LlmApiMode) -> Vec<&'static str> {
    let mut vars = vec!["KVMEM_API_KEY"];
    if let Some(preset) = infer_provider_preset(url, api_mode) {
        if let Some(env_name) = preset.api_key_env {
            if !vars.contains(&env_name) {
                vars.push(env_name);
            }
        }
    }
    for &env_name in api_mode.api_key_env_vars() {
        if !vars.contains(&env_name) {
            vars.push(env_name);
        }
    }
    vars
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_all_presets_and_aliases() {
        assert_eq!(PROVIDER_PRESETS.len(), 11);
        assert_eq!(find_provider_preset("claude").unwrap().id, "anthropic");
        assert_eq!(find_provider_preset("bailian").unwrap().id, "dashscope");
        assert_eq!(find_provider_preset("google").unwrap().id, "gemini");
        assert_eq!(find_provider_preset("glm").unwrap().id, "zhipu");
        assert_eq!(find_provider_preset("ds").unwrap().id, "deepseek");
        assert_eq!(find_provider_preset("llama.cpp").unwrap().id, "llama-server");
        assert_eq!(find_provider_preset("vllm").unwrap().id, "llama-server");
        assert_eq!(find_provider_preset("minicpm").unwrap().id, "minicpm-o");
        assert_eq!(find_provider_preset("local").unwrap().id, "kvmem");
        assert!(find_provider_preset("nonexistent").is_none());

        for p in PROVIDER_PRESETS {
            assert_eq!(find_provider_preset(p.id), Some(p));
            assert!(!p.default_url.is_empty());
            assert!(!p.default_model.is_empty());
            assert_eq!(p.is_local, is_loopback_url(p.default_url));
        }
    }

    #[test]
    fn infers_presets_and_isolates_provider_api_keys() {
        assert_eq!(
            infer_provider_preset("https://api.openai.com/v1", LlmApiMode::OpenAiCompatible)
                .unwrap()
                .id,
            "openai"
        );
        assert_eq!(
            infer_provider_preset(
                "https://dashscope.aliyuncs.com/compatible-mode",
                LlmApiMode::OpenAiCompatible
            )
            .unwrap()
            .id,
            "dashscope"
        );
        assert_eq!(
            infer_provider_preset(
                "https://generativelanguage.googleapis.com/v1beta/openai",
                LlmApiMode::OpenAiCompatible
            )
            .unwrap()
            .id,
            "gemini"
        );
        assert_eq!(
            infer_provider_preset(
                "https://open.bigmodel.cn/api/paas/v4",
                LlmApiMode::OpenAiCompatible
            )
            .unwrap()
            .id,
            "zhipu"
        );
        assert_eq!(
            infer_provider_preset("http://127.0.0.1:11434/v1", LlmApiMode::OpenAiCompatible)
                .unwrap()
                .id,
            "ollama"
        );

        let ds_vars = api_key_env_vars_for_endpoint(
            "https://dashscope.aliyuncs.com/compatible-mode",
            LlmApiMode::OpenAiCompatible,
        );
        assert_eq!(ds_vars[0], "KVMEM_API_KEY");
        assert_eq!(ds_vars[1], "DASHSCOPE_API_KEY");
        assert!(!ds_vars.contains(&"ANTHROPIC_API_KEY"));

        let gem_vars = api_key_env_vars_for_endpoint(
            "https://generativelanguage.googleapis.com/v1beta/openai",
            LlmApiMode::OpenAiCompatible,
        );
        assert_eq!(gem_vars[0], "KVMEM_API_KEY");
        assert_eq!(gem_vars[1], "GEMINI_API_KEY");

        let zp_vars = api_key_env_vars_for_endpoint(
            "https://open.bigmodel.cn/api/paas/v4",
            LlmApiMode::OpenAiCompatible,
        );
        assert_eq!(zp_vars[0], "KVMEM_API_KEY");
        assert_eq!(zp_vars[1], "ZHIPU_API_KEY");

        let claude_vars = api_key_env_vars_for_endpoint(
            "https://api.anthropic.com",
            LlmApiMode::AnthropicMessages,
        );
        assert!(claude_vars.contains(&"ANTHROPIC_API_KEY"));
        assert!(!claude_vars.contains(&"OPENAI_API_KEY"));
    }
}
