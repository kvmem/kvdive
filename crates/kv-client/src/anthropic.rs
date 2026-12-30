//! Anthropic Messages API (`/v1/messages`) request/response/SSE adapter.

use crate::kvmem::{ChatResult, ToolCall, Usage};
use crate::protocol::{extract_error_message, normalize_finish_reason, value_to_text};
use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::collections::BTreeMap;

fn image_source(url: &str) -> Value {
    if let Some(rest) = url.strip_prefix("data:") {
        if let Some((media_type, data)) = rest.split_once(";base64,") {
            return json!({"type": "base64", "media_type": media_type, "data": data});
        }
    }
    json!({"type": "url", "url": url})
}

/// Convert OpenAI-style message content into Anthropic content blocks while
/// omitting empty text blocks (which Anthropic rejects with HTTP 400).
fn parts_to_anthropic(content: &Value) -> Vec<Value> {
    if let Some(text) = content.as_str() {
        if text.is_empty() {
            return Vec::new();
        }
        return vec![json!({"type": "text", "text": text})];
    }
    let Some(parts) = content.as_array() else {
        return Vec::new();
    };
    parts
        .iter()
        .filter_map(|part| match part["type"].as_str().unwrap_or("text") {
            "text" | "input_text" => {
                let text = part["text"].as_str().unwrap_or("");
                if text.is_empty() {
                    None
                } else {
                    Some(json!({"type": "text", "text": text}))
                }
            }
            "image_url" | "input_image" => {
                let url = part["image_url"]["url"]
                    .as_str()
                    .or_else(|| part["image_url"].as_str())
                    .unwrap_or("");
                if url.is_empty() {
                    None
                } else {
                    Some(json!({"type": "image", "source": image_source(url)}))
                }
            }
            _ => None,
        })
        .collect()
}

fn convert_tool(tool: &Value) -> Option<Value> {
    let function = tool.get("function").unwrap_or(tool);
    let name = function["name"].as_str()?.to_string();
    let mut out = json!({
        "name": name,
        "input_schema": function
            .get("parameters")
            .cloned()
            .unwrap_or_else(|| json!({"type": "object"}))
    });
    if let Some(description) = function["description"].as_str() {
        out["description"] = Value::String(description.to_string());
    }
    Some(out)
}

fn convert_tool_choice(choice: &Value) -> Option<Value> {
    if let Some(s) = choice.as_str() {
        return match s {
            "none" => Some(json!({"type": "none"})),
            "auto" => Some(json!({"type": "auto"})),
            "required" => Some(json!({"type": "any"})),
            _ => None,
        };
    }
    if choice.get("type").and_then(Value::as_str) == Some("function") {
        let name = choice
            .get("function")
            .and_then(|f| f.get("name"))
            .and_then(Value::as_str)
            .or_else(|| choice.get("name").and_then(Value::as_str))?;
        return Some(json!({"type": "tool", "name": name}));
    }
    None
}

fn anthropic_prompt_cache_enabled() -> bool {
    std::env::var("DIVE_ANTHROPIC_CACHE")
        .map(|v| {
            let t = v.trim();
            t != "0" && !t.eq_ignore_ascii_case("false")
        })
        .unwrap_or(true)
}

pub(crate) fn build_request(payload: &Value, stream: bool) -> Value {
    build_request_with_cache(payload, stream, anthropic_prompt_cache_enabled())
}

pub(crate) fn build_request_with_cache(payload: &Value, stream: bool, enable_cache: bool) -> Value {
    let mut system_parts = Vec::new();
    let mut messages = Vec::new();
    if let Some(items) = payload["messages"].as_array() {
        for message in items {
            let role = message["role"].as_str().unwrap_or("user");
            if role == "system" || role == "developer" {
                let text = value_to_text(&message["content"]);
                if !text.is_empty() {
                    system_parts.push(text);
                }
                continue;
            }
            if role == "tool" {
                messages.push(json!({
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": message["tool_call_id"].as_str().unwrap_or(""),
                        "content": value_to_text(&message["content"])
                    }]
                }));
                continue;
            }
            let mut content = parts_to_anthropic(&message["content"]);
            if let Some(tool_calls) = message["tool_calls"].as_array() {
                for call in tool_calls {
                    let function = &call["function"];
                    let parsed_input = serde_json::from_str::<Value>(
                        function["arguments"].as_str().unwrap_or("{}"),
                    )
                    .ok()
                    .filter(Value::is_object)
                    .unwrap_or_else(|| json!({}));
                    content.push(json!({
                        "type": "tool_use",
                        "id": call["id"].as_str().unwrap_or(""),
                        "name": function["name"].as_str().unwrap_or(""),
                        "input": parsed_input
                    }));
                }
            }
            if content.is_empty() {
                if role == "assistant" {
                    // Never send empty assistant messages to Anthropic.
                    continue;
                }
                // Anthropic rejects empty text blocks; preserve user turn slot with a single space.
                content.push(json!({"type": "text", "text": " "}));
            }
            messages.push(json!({
                "role": if role == "assistant" { "assistant" } else { "user" },
                "content": content
            }));
        }
    }

    // Combine consecutive same-role turns (for example multiple tool_result items plus
    // a follow-up screenshot user message) into one valid Anthropic turn.
    let mut normalized_messages: Vec<Value> = Vec::new();
    for message in messages {
        let can_merge = normalized_messages
            .last()
            .is_some_and(|last| last["role"].as_str() == message["role"].as_str());
        if can_merge {
            if let Some(last) = normalized_messages.last_mut() {
                if let (Some(existing), Some(incoming)) = (
                    last["content"].as_array_mut(),
                    message["content"].as_array(),
                ) {
                    existing.extend(incoming.iter().cloned());
                    continue;
                }
            }
        }
        normalized_messages.push(message);
    }

    // Attach up to 1 rolling conversation breakpoint on the penultimate user turn so
    // multi-step visual loops reuse prior screenshots & tool results cleanly on Anthropic
    // while staying strictly within the 4-breakpoint limit (1 system + 1 tools + 1 history = 3).
    if enable_cache {
        let user_indices: Vec<usize> = normalized_messages
            .iter()
            .enumerate()
            .filter_map(|(i, m)| (m["role"].as_str() == Some("user")).then_some(i))
            .collect();
        if user_indices.len() >= 2 {
            let prev_user_idx = user_indices[user_indices.len() - 2];
            if let Some(last_block) = normalized_messages[prev_user_idx]["content"]
                .as_array_mut()
                .and_then(|arr| arr.last_mut())
                .and_then(Value::as_object_mut)
            {
                last_block.insert("cache_control".into(), json!({"type": "ephemeral"}));
            }
        }
    }

    let mut out = json!({
        "model": payload["model"].as_str().unwrap_or(""),
        "max_tokens": payload["max_tokens"].as_u64().unwrap_or(4096).max(1),
        "messages": normalized_messages,
        "stream": stream,
    });
    let mut system_text = system_parts.join("\n\n");
    if payload["response_format"]["type"].as_str() == Some("json_object") {
        let suffix = "Respond with a single valid JSON object and no markdown fences.";
        if system_text.is_empty() {
            system_text = suffix.to_string();
        } else {
            system_text = format!("{}\n\n{}", system_text, suffix);
        }
    }
    if !system_text.is_empty() {
        if enable_cache {
            out["system"] = json!([{
                "type": "text",
                "text": system_text,
                "cache_control": {"type": "ephemeral"}
            }]);
        } else {
            out["system"] = Value::String(system_text);
        }
    }
    if let Some(v) = payload["temperature"].as_f64() {
        out["temperature"] = json!(v);
    }
    if let Some(tools) = payload["tools"].as_array() {
        let mut converted: Vec<Value> = tools.iter().filter_map(convert_tool).collect();
        if !converted.is_empty() {
            if enable_cache {
                if let Some(last_tool) = converted.last_mut().and_then(Value::as_object_mut) {
                    last_tool.insert("cache_control".into(), json!({"type": "ephemeral"}));
                }
            }
            out["tools"] = Value::Array(converted);
            if let Some(tc) = payload.get("tool_choice").and_then(convert_tool_choice) {
                out["tool_choice"] = tc;
            }
        }
    }
    out
}

pub(crate) fn parse_response(body: &Value) -> Result<ChatResult> {
    let mut content = String::new();
    let mut tool_calls = Vec::new();
    if let Some(blocks) = body["content"].as_array() {
        for block in blocks {
            match block["type"].as_str().unwrap_or("") {
                "text" => content.push_str(block["text"].as_str().unwrap_or("")),
                "tool_use" => tool_calls.push(ToolCall {
                    id: block["id"].as_str().unwrap_or("call_0").to_string(),
                    name: block["name"].as_str().unwrap_or("").to_string(),
                    arguments: block["input"].to_string(),
                }),
                _ => {}
            }
        }
    }
    let usage = Usage {
        prompt_tokens: body["usage"]["input_tokens"].as_u64().unwrap_or(0),
        completion_tokens: body["usage"]["output_tokens"].as_u64().unwrap_or(0),
        cached_tokens: body["usage"]["cache_read_input_tokens"]
            .as_u64()
            .unwrap_or(0),
    };
    Ok(ChatResult {
        content,
        tool_calls,
        audio: None,
        usage,
        finish_reason: normalize_finish_reason(body["stop_reason"].as_str()),
        elapsed_ms: 0,
        ttft_ms: 0,
    })
}

#[derive(Debug, Default)]
struct ToolSlot {
    id: String,
    name: String,
    arguments: String,
}

/// Ordered SSE state machine for Anthropic Messages streams (keyed by content block index).
#[derive(Debug, Default)]
pub(crate) struct SseAccumulator {
    pub content: String,
    pub usage: Usage,
    pub finish_reason: Option<String>,
    pub stream_error: Option<String>,
    pub saw_done: bool,
    pub active_tool_name: String,
    pub total_args_bytes: usize,
    pub total_reasoning_bytes: usize,
    tools: BTreeMap<usize, ToolSlot>,
}

impl SseAccumulator {
    /// Process one parsed SSE JSON event. Returns `true` if first visible token/delta arrived.
    pub fn on_event(&mut self, kind: &str, v: &Value) -> bool {
        let mut produced_token = false;
        match kind {
            "message_start" => {
                if let Some(u) = v["message"]["usage"].as_object() {
                    self.usage.prompt_tokens = u
                        .get("input_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    self.usage.cached_tokens = u
                        .get("cache_read_input_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                }
            }
            "content_block_start" => {
                let idx = v["index"].as_u64().unwrap_or(0) as usize;
                let block = &v["content_block"];
                if block["type"].as_str() == Some("tool_use") {
                    let id = block["id"].as_str().unwrap_or("").to_string();
                    let name = block["name"].as_str().unwrap_or("").to_string();
                    self.active_tool_name = name.clone();
                    self.tools.insert(
                        idx,
                        ToolSlot {
                            id,
                            name,
                            arguments: String::new(),
                        },
                    );
                }
            }
            "content_block_delta" => {
                let idx = v["index"].as_u64().unwrap_or(0) as usize;
                let delta = &v["delta"];
                match delta["type"].as_str().unwrap_or("") {
                    "text_delta" => {
                        if let Some(text) = delta["text"].as_str() {
                            if !text.is_empty() {
                                produced_token = true;
                                self.content.push_str(text);
                            }
                        }
                    }
                    "input_json_delta" => {
                        let entry = self.tools.entry(idx).or_default();
                        if let Some(partial) = delta["partial_json"].as_str() {
                            if !partial.is_empty() {
                                produced_token = true;
                                entry.arguments.push_str(partial);
                                self.total_args_bytes += partial.len();
                            }
                        }
                    }
                    "thinking_delta" => {
                        if let Some(thinking) = delta["thinking"].as_str() {
                            self.total_reasoning_bytes += thinking.len();
                        }
                    }
                    _ => {}
                }
            }
            "message_delta" => {
                self.finish_reason = normalize_finish_reason(v["delta"]["stop_reason"].as_str());
                if let Some(u) = v["usage"].as_object() {
                    self.usage.completion_tokens = u
                        .get("output_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                }
            }
            "message_stop" => {
                self.saw_done = true;
            }
            "error" => {
                if self.stream_error.is_none() {
                    self.stream_error = extract_error_message(v).or_else(|| Some(v.to_string()));
                }
                self.saw_done = true;
            }
            _ => {}
        }
        produced_token
    }

    pub fn finish(self, elapsed_ms: u64, ttft_ms: u64) -> Result<ChatResult> {
        let tool_calls: Vec<ToolCall> = self
            .tools
            .into_iter()
            .enumerate()
            .filter_map(|(i, (_, slot))| {
                if slot.name.is_empty() {
                    None
                } else {
                    Some(ToolCall {
                        id: if slot.id.is_empty() {
                            format!("call_{}", i)
                        } else {
                            slot.id
                        },
                        name: slot.name,
                        arguments: if slot.arguments.is_empty() {
                            "{}".to_string()
                        } else {
                            slot.arguments
                        },
                    })
                }
            })
            .collect();

        if let Some(err_msg) = self.stream_error {
            if self.content.is_empty() && tool_calls.is_empty() {
                return Err(anyhow!("LLM engine error: {}", err_msg));
            }
        }
        if !self.saw_done && self.content.is_empty() && tool_calls.is_empty() {
            return Err(anyhow!("Truncated SSE stream"));
        }
        if self.content.is_empty() && tool_calls.is_empty() && self.usage.completion_tokens == 0 {
            return Err(anyhow!("LLM empty completion (0 output tokens)"));
        }

        Ok(ChatResult {
            content: self.content,
            tool_calls,
            audio: None,
            usage: self.usage,
            finish_reason: self.finish_reason,
            elapsed_ms,
            ttft_ms: if ttft_ms == 0 { elapsed_ms } else { ttft_ms },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn omits_empty_text_blocks_and_translates_tool_choice_none() {
        let payload = json!({
            "model": "claude-sonnet-4-20250514",
            "max_tokens": 512,
            "tools": [{"type": "function", "function": {
                "name": "screenshot", "description": "Capture screen",
                "parameters": {"type": "object"}
            }}],
            "tool_choice": "none",
            "messages": [
                {"role": "system", "content": "Be brief."},
                {"role": "user", "content": "Check screen"},
                {"role": "assistant", "content": "", "tool_calls": [
                    {"id": "toolu_1", "type": "function", "function": {"name": "screenshot", "arguments": "{}"}}
                ]},
                {"role": "tool", "tool_call_id": "toolu_1", "content": "captured"},
                {"role": "user", "content": [
                    {"type": "text", "text": ""},
                    {"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,AAAA"}}
                ]}
            ]
        });

        let req = build_request(&payload, true);
        assert_eq!(req["tool_choice"], json!({"type": "none"}));
        let msgs = req["messages"].as_array().unwrap();
        // Assistant message must contain ONLY the tool_use block, no empty text block
        let assistant_blocks = msgs[1]["content"].as_array().unwrap();
        assert_eq!(assistant_blocks.len(), 1);
        assert_eq!(assistant_blocks[0]["type"], "tool_use");
        // Merged user message (tool_result + image) must contain NO empty text blocks
        let user_blocks = msgs[2]["content"].as_array().unwrap();
        assert_eq!(user_blocks.len(), 2);
        assert_eq!(user_blocks[0]["type"], "tool_result");
        assert_eq!(user_blocks[1]["type"], "image");
        assert_eq!(user_blocks[1]["source"]["type"], "base64");
        assert_eq!(user_blocks[1]["source"]["media_type"], "image/jpeg");
    }

    #[test]
    fn sse_preserves_tool_use_block_order_and_normalizes_max_tokens() {
        let mut acc = SseAccumulator::default();
        acc.on_event(
            "message_start",
            &json!({"message": {"usage": {"input_tokens": 12, "cache_read_input_tokens": 5}}}),
        );
        acc.on_event(
            "content_block_start",
            &json!({"index": 0, "content_block": {"type": "tool_use", "id": "t0", "name": "first"}}),
        );
        acc.on_event(
            "content_block_delta",
            &json!({"index": 0, "delta": {"type": "input_json_delta", "partial_json": "{\"k\":1}"}}),
        );
        acc.on_event(
            "content_block_start",
            &json!({"index": 1, "content_block": {"type": "tool_use", "id": "t1", "name": "second"}}),
        );
        acc.on_event(
            "content_block_delta",
            &json!({"index": 1, "delta": {"type": "input_json_delta", "partial_json": "{\"k\":2}"}}),
        );
        acc.on_event(
            "message_delta",
            &json!({"delta": {"stop_reason": "max_tokens"}, "usage": {"output_tokens": 9}}),
        );
        acc.on_event("message_stop", &json!({}));

        let res = acc.finish(80, 15).unwrap();
        assert_eq!(res.finish_reason.as_deref(), Some("length"));
        assert_eq!(res.usage.cached_tokens, 5);
        assert_eq!(res.tool_calls.len(), 2);
        assert_eq!(res.tool_calls[0].name, "first");
        assert_eq!(res.tool_calls[1].name, "second");
    }

    #[test]
    fn strips_thinking_extension_fields_and_handles_omitted_chat_template_kwargs() {
        let with_thinking = json!({
            "model": "claude-sonnet-4-20250514",
            "max_tokens": 4096,
            "chat_template_kwargs": {"enable_thinking": true},
            "reasoning_budget_tokens": 1024,
            "reasoning_effort": "high",
            "messages": [{"role": "user", "content": "hello"}]
        });
        let req1 = build_request(&with_thinking, true);
        assert!(req1.get("chat_template_kwargs").is_none());
        assert!(req1.get("reasoning_budget_tokens").is_none());
        assert!(req1.get("reasoning_effort").is_none());
        assert_eq!(req1["max_tokens"], json!(4096));

        let omitted = json!({
            "model": "claude-sonnet-4-20250514",
            "max_tokens": 4096,
            "messages": [{"role": "user", "content": "hello"}]
        });
        let req2 = build_request(&omitted, false);
        assert!(req2.get("chat_template_kwargs").is_none());
        assert_eq!(req2["max_tokens"], json!(4096));
    }

    #[test]
    fn injects_bounded_ephemeral_cache_control_breakpoints_and_supports_opt_out() {
        let payload = json!({
            "model": "claude-sonnet-4-20250514",
            "max_tokens": 1024,
            "tools": [
                {"type": "function", "function": {"name": "a", "description": "A", "parameters": {"type": "object"}}},
                {"type": "function", "function": {"name": "b", "description": "B", "parameters": {"type": "object"}}}
            ],
            "messages": [
                {"role": "system", "content": "System anchor."},
                {"role": "user", "content": "Step 1"},
                {"role": "assistant", "content": "Done 1"},
                {"role": "user", "content": "Step 2"}
            ]
        });

        let cached = build_request_with_cache(&payload, true, true);
        assert_eq!(
            cached["system"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        assert!(cached["tools"][0].get("cache_control").is_none());
        assert_eq!(
            cached["tools"][1]["cache_control"],
            json!({"type": "ephemeral"})
        );
        // Penultimate user turn (messages[0]) gets rolling cache breakpoint; latest turn does not
        assert_eq!(
            cached["messages"][0]["content"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        assert!(cached["messages"][2]["content"][0]
            .get("cache_control")
            .is_none());
        // Total breakpoints must stay <= 4 (Anthropic hard limit)
        let raw_json = cached.to_string();
        let bp_count = raw_json.matches("\"cache_control\"").count();
        assert_eq!(bp_count, 3);

        let uncached = build_request_with_cache(&payload, true, false);
        assert_eq!(uncached["system"], json!("System anchor."));
        assert!(!uncached.to_string().contains("\"cache_control\""));
    }
}
