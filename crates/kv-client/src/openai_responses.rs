//! OpenAI Responses API (`/v1/responses`) request/response/SSE adapter.

use crate::kvmem::{ChatResult, ToolCall, Usage};
use crate::protocol::{extract_error_message, normalize_finish_reason, value_to_text};
use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::collections::HashMap;

fn user_parts_to_responses(content: &Value) -> Vec<Value> {
    if let Some(text) = content.as_str() {
        return vec![json!({"type": "input_text", "text": text})];
    }
    let Some(parts) = content.as_array() else {
        return Vec::new();
    };
    parts
        .iter()
        .filter_map(|part| match part["type"].as_str().unwrap_or("text") {
            "text" | "input_text" => Some(json!({
                "type": "input_text",
                "text": part["text"].as_str().unwrap_or("")
            })),
            "image_url" | "input_image" => {
                let image_url = part["image_url"]["url"]
                    .as_str()
                    .or_else(|| part["image_url"].as_str())
                    .unwrap_or("");
                if image_url.is_empty() {
                    None
                } else {
                    Some(json!({"type": "input_image", "image_url": image_url}))
                }
            }
            _ => None,
        })
        .collect()
}

/// Convert assistant history content into Responses `output_text` items.
/// Empty/null text is omitted so tool-calling assistant turns (`content: null`)
/// emit only their `function_call` items rather than an invalid empty `input_text`.
fn assistant_parts_to_responses(content: &Value) -> Vec<Value> {
    if let Some(text) = content.as_str() {
        if text.is_empty() {
            return Vec::new();
        }
        return vec![json!({"type": "output_text", "text": text})];
    }
    let Some(parts) = content.as_array() else {
        return Vec::new();
    };
    parts
        .iter()
        .filter_map(|part| match part["type"].as_str().unwrap_or("text") {
            "text" | "output_text" | "input_text" => {
                let text = part["text"].as_str().unwrap_or("");
                if text.is_empty() {
                    None
                } else {
                    Some(json!({"type": "output_text", "text": text}))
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
        "type": "function",
        "name": name,
        "parameters": function
            .get("parameters")
            .cloned()
            .unwrap_or_else(|| json!({"type": "object"}))
    });
    if let Some(description) = function["description"].as_str() {
        out["description"] = Value::String(description.to_string());
    }
    if let Some(strict) = function["strict"].as_bool() {
        out["strict"] = Value::Bool(strict);
    }
    Some(out)
}

fn convert_tool_choice(choice: &Value) -> Option<Value> {
    if let Some(s) = choice.as_str() {
        return match s {
            "none" | "auto" | "required" => Some(Value::String(s.to_string())),
            _ => None,
        };
    }
    if choice.get("type").and_then(Value::as_str) == Some("function") {
        let name = choice
            .get("function")
            .and_then(|f| f.get("name"))
            .and_then(Value::as_str)
            .or_else(|| choice.get("name").and_then(Value::as_str))?;
        return Some(json!({"type": "function", "name": name}));
    }
    None
}

pub(crate) fn build_request(payload: &Value, stream: bool) -> Value {
    let mut out = json!({
        "model": payload["model"].as_str().unwrap_or(""),
        "input": [],
        "stream": stream,
    });
    let reasoning_effort = payload["reasoning_effort"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    // Official OpenAI `/v1/responses` rejects `temperature` on reasoning-enabled requests.
    let suppress_temperature = reasoning_effort.is_some_and(|e| !e.eq_ignore_ascii_case("none"));
    if !suppress_temperature {
        if let Some(v) = payload["temperature"].as_f64() {
            out["temperature"] = json!(v);
        }
    }
    if let Some(v) = payload["max_tokens"].as_u64() {
        out["max_output_tokens"] = json!(v);
    }
    if let Some(effort) = reasoning_effort {
        out["reasoning"] = json!({"effort": effort});
    }
    if let Some(format) = payload["response_format"].as_object() {
        match format.get("type").and_then(Value::as_str) {
            Some("json_object") => {
                out["text"] = json!({"format": {"type": "json_object"}});
            }
            Some("json_schema") => {
                if let Some(js) = format.get("json_schema").and_then(Value::as_object) {
                    let mut fmt = json!({"type": "json_schema"});
                    if let Some(name) = js.get("name") {
                        fmt["name"] = name.clone();
                    }
                    if let Some(schema) = js.get("schema") {
                        fmt["schema"] = schema.clone();
                    }
                    if let Some(strict) = js.get("strict") {
                        fmt["strict"] = strict.clone();
                    }
                    out["text"] = json!({"format": fmt});
                }
            }
            _ => {}
        }
    }
    if let Some(tools) = payload["tools"].as_array() {
        let converted: Vec<Value> = tools.iter().filter_map(convert_tool).collect();
        if !converted.is_empty() {
            out["tools"] = Value::Array(converted);
            if let Some(tc) = payload.get("tool_choice").and_then(convert_tool_choice) {
                out["tool_choice"] = tc;
            }
        }
    }

    let mut input = Vec::new();
    if let Some(messages) = payload["messages"].as_array() {
        for message in messages {
            let role = message["role"].as_str().unwrap_or("user");
            if role == "tool" {
                let call_id = message["tool_call_id"]
                    .as_str()
                    .or_else(|| message["id"].as_str())
                    .unwrap_or("");
                input.push(json!({
                    "type": "function_call_output",
                    "call_id": call_id,
                    "output": value_to_text(&message["content"])
                }));
                continue;
            }
            if role == "assistant" {
                let parts = assistant_parts_to_responses(&message["content"]);
                if !parts.is_empty() {
                    input.push(json!({
                        "role": "assistant",
                        "content": parts,
                    }));
                }
                if let Some(tool_calls) = message["tool_calls"].as_array() {
                    for call in tool_calls {
                        let function = &call["function"];
                        input.push(json!({
                            "type": "function_call",
                            "call_id": call["id"].as_str().unwrap_or(""),
                            "name": function["name"].as_str().unwrap_or(""),
                            "arguments": function["arguments"].as_str().unwrap_or("{}")
                        }));
                    }
                }
                continue;
            }

            let mut content_parts = user_parts_to_responses(&message["content"]);
            if content_parts.is_empty() {
                content_parts.push(json!({"type": "input_text", "text": ""}));
            }
            input.push(json!({
                "role": role,
                "content": content_parts,
            }));
        }
    }
    out["input"] = Value::Array(input);
    out
}

pub(crate) fn parse_response(body: &Value) -> Result<ChatResult> {
    let mut content = String::new();
    let mut tool_calls = Vec::new();
    if let Some(output) = body["output"].as_array() {
        for item in output {
            match item["type"].as_str().unwrap_or("") {
                "message" => {
                    if let Some(parts) = item["content"].as_array() {
                        for part in parts {
                            if let Some(text) = part["text"].as_str() {
                                content.push_str(text);
                            }
                        }
                    }
                }
                "function_call" => tool_calls.push(ToolCall {
                    id: item["call_id"]
                        .as_str()
                        .or_else(|| item["id"].as_str())
                        .unwrap_or("call_0")
                        .to_string(),
                    name: item["name"].as_str().unwrap_or("").to_string(),
                    arguments: item["arguments"].as_str().unwrap_or("{}").to_string(),
                }),
                _ => {}
            }
        }
    }
    // Fall back to top-level convenience `output_text` ONLY when `output` yielded no text
    // so gateways populating both fields never duplicate the reply.
    if content.is_empty() {
        if let Some(text) = body["output_text"].as_str() {
            content.push_str(text);
        }
    }

    let status = body["status"].as_str();
    if status == Some("failed") && content.is_empty() && tool_calls.is_empty() {
        let msg = extract_error_message(body).unwrap_or_else(|| "OpenAI Responses failed".into());
        return Err(anyhow!("LLM engine error: {}", msg));
    }

    let usage = Usage {
        prompt_tokens: body["usage"]["input_tokens"]
            .as_u64()
            .or_else(|| body["usage"]["prompt_tokens"].as_u64())
            .unwrap_or(0),
        completion_tokens: body["usage"]["output_tokens"]
            .as_u64()
            .or_else(|| body["usage"]["completion_tokens"].as_u64())
            .unwrap_or(0),
        cached_tokens: body["usage"]["input_tokens_details"]["cached_tokens"]
            .as_u64()
            .unwrap_or(0),
    };
    let finish_reason = match status {
        Some("incomplete") => Some("length".to_string()),
        Some("completed") if !tool_calls.is_empty() => Some("tool_calls".to_string()),
        other => normalize_finish_reason(other),
    };
    Ok(ChatResult {
        content,
        tool_calls,
        audio: None,
        usage,
        finish_reason,
        elapsed_ms: 0,
        ttft_ms: 0,
    })
}

#[derive(Debug, Default)]
struct ToolSlot {
    call_id: String,
    name: String,
    arguments: String,
}

/// Insertion-ordered SSE state machine for OpenAI Responses streams.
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
    final_response: Option<Value>,
    tools: Vec<ToolSlot>,
    by_item_id: HashMap<String, usize>,
    by_output_index: HashMap<u64, usize>,
}

impl SseAccumulator {
    fn get_or_create_slot(&mut self, item_id: Option<&str>, output_index: Option<u64>) -> usize {
        if let Some(id) = item_id.filter(|s| !s.is_empty()) {
            if let Some(&idx) = self.by_item_id.get(id) {
                if let Some(oi) = output_index {
                    self.by_output_index.entry(oi).or_insert(idx);
                }
                return idx;
            }
        }
        if let Some(oi) = output_index {
            if let Some(&idx) = self.by_output_index.get(&oi) {
                if let Some(id) = item_id.filter(|s| !s.is_empty()) {
                    self.by_item_id.insert(id.to_string(), idx);
                }
                return idx;
            }
        }
        let idx = self.tools.len();
        self.tools.push(ToolSlot::default());
        if let Some(id) = item_id.filter(|s| !s.is_empty()) {
            self.by_item_id.insert(id.to_string(), idx);
        }
        if let Some(oi) = output_index {
            self.by_output_index.insert(oi, idx);
        }
        idx
    }

    /// Process one parsed SSE JSON event. Returns `true` if first visible token/delta arrived.
    pub fn on_event(&mut self, kind: &str, v: &Value) -> bool {
        let mut produced_token = false;
        match kind {
            "response.output_text.delta" => {
                if let Some(delta) = v["delta"].as_str() {
                    if !delta.is_empty() {
                        produced_token = true;
                        self.content.push_str(delta);
                    }
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                if let Some(delta) = v["delta"].as_str() {
                    self.total_reasoning_bytes += delta.len();
                }
            }
            "response.output_item.added" | "response.output_item.done" => {
                let item = &v["item"];
                if item["type"].as_str() == Some("function_call") {
                    let item_id = item["id"].as_str().or_else(|| item["call_id"].as_str());
                    let output_index = v["output_index"].as_u64();
                    let slot = self.get_or_create_slot(item_id, output_index);
                    let entry = &mut self.tools[slot];
                    if let Some(id) = item["call_id"].as_str().or_else(|| item["id"].as_str()) {
                        if !id.is_empty() {
                            entry.call_id = id.to_string();
                        }
                    }
                    if let Some(name) = item["name"].as_str() {
                        if !name.is_empty() {
                            entry.name = name.to_string();
                            self.active_tool_name = entry.name.clone();
                        }
                    }
                    if let Some(args) = item["arguments"].as_str() {
                        // On `added`, arguments is usually "" unless pre-populated; on `done`,
                        // arguments is the authoritative completed JSON string.
                        if kind == "response.output_item.done" || entry.arguments.is_empty() {
                            entry.arguments = args.to_string();
                        }
                    }
                    self.total_args_bytes = self.tools.iter().map(|t| t.arguments.len()).sum();
                }
            }
            "response.function_call_arguments.delta" => {
                let item_id = v["item_id"].as_str();
                let output_index = v["output_index"].as_u64();
                let slot = self.get_or_create_slot(item_id, output_index);
                let entry = &mut self.tools[slot];
                if let Some(name) = v["name"].as_str() {
                    if !name.is_empty() {
                        entry.name = name.to_string();
                        self.active_tool_name = entry.name.clone();
                    }
                }
                if let Some(delta) = v["delta"].as_str() {
                    if !delta.is_empty() {
                        produced_token = true;
                        entry.arguments.push_str(delta);
                        self.total_args_bytes += delta.len();
                    }
                }
            }
            "response.function_call_arguments.done" => {
                let item_id = v["item_id"].as_str();
                let output_index = v["output_index"].as_u64();
                let slot = self.get_or_create_slot(item_id, output_index);
                let entry = &mut self.tools[slot];
                if let Some(id) = v["call_id"].as_str() {
                    if !id.is_empty() {
                        entry.call_id = id.to_string();
                    }
                }
                if let Some(name) = v["name"].as_str() {
                    if !name.is_empty() {
                        entry.name = name.to_string();
                        self.active_tool_name = entry.name.clone();
                    }
                }
                if let Some(args) = v["arguments"].as_str() {
                    entry.arguments = args.to_string();
                    self.total_args_bytes = self.tools.iter().map(|t| t.arguments.len()).sum();
                }
            }
            "response.completed" => {
                if v["response"].is_object() {
                    self.final_response = Some(v["response"].clone());
                }
                self.saw_done = true;
            }
            "response.incomplete" => {
                if v["response"].is_object() {
                    self.final_response = Some(v["response"].clone());
                }
                self.finish_reason = Some("length".to_string());
                self.saw_done = true;
            }
            "response.failed" | "error" => {
                if self.stream_error.is_none() {
                    self.stream_error = extract_error_message(v).or_else(|| Some(v.to_string()));
                }
                self.saw_done = true;
            }
            _ => {}
        }
        produced_token
    }

    pub fn finish(mut self, elapsed_ms: u64, ttft_ms: u64) -> Result<ChatResult> {
        if let Some(response) = self.final_response.take() {
            match parse_response(&response) {
                Ok(parsed) => {
                    if self.content.is_empty() {
                        self.content = parsed.content;
                    }
                    if self.usage.prompt_tokens == 0 && self.usage.completion_tokens == 0 {
                        self.usage = parsed.usage;
                    }
                    if self.finish_reason.is_none() {
                        self.finish_reason = parsed.finish_reason;
                    }
                    if self.tools.is_empty() {
                        for tc in parsed.tool_calls {
                            self.tools.push(ToolSlot {
                                call_id: tc.id,
                                name: tc.name,
                                arguments: tc.arguments,
                            });
                        }
                    } else if parsed.tool_calls.len() == self.tools.len() {
                        // Reconcile any call_id/name omitted from streaming delta events.
                        for (slot, tc) in self.tools.iter_mut().zip(parsed.tool_calls) {
                            if slot.call_id.is_empty() {
                                slot.call_id = tc.id;
                            }
                            if slot.name.is_empty() {
                                slot.name = tc.name;
                            }
                            if slot.arguments.is_empty() {
                                slot.arguments = tc.arguments;
                            }
                        }
                    }
                }
                Err(e) => {
                    if self.stream_error.is_none() {
                        self.stream_error = Some(e.to_string());
                    }
                }
            }
        }

        let tool_calls: Vec<ToolCall> = self
            .tools
            .into_iter()
            .enumerate()
            .filter_map(|(i, slot)| {
                if slot.name.is_empty() {
                    None
                } else {
                    Some(ToolCall {
                        id: if slot.call_id.is_empty() {
                            format!("call_{}", i)
                        } else {
                            slot.call_id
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
    fn multiturn_assistant_uses_output_text_and_skips_null_content_on_tool_turns() {
        let payload = json!({
            "model": "gpt-4.1",
            "max_tokens": 256,
            "tools": [{"type": "function", "function": {
                "name": "click_point", "description": "Click screen point",
                "parameters": {"type": "object"}
            }}],
            "tool_choice": "none",
            "messages": [
                {"role": "system", "content": "Be concise."},
                {"role": "user", "content": "Open calculator"},
                {"role": "assistant", "content": Value::Null, "tool_calls": [
                    {"id": "call_1", "type": "function", "function": {"name": "click_point", "arguments": "{\"x\":10}"}}
                ]},
                {"role": "tool", "tool_call_id": "call_1", "content": "clicked"},
                {"role": "assistant", "content": "Working on it."},
                {"role": "user", "content": "Summarize now"}
            ]
        });

        let req = build_request(&payload, true);
        assert_eq!(req["tool_choice"], "none");
        let input = req["input"].as_array().unwrap();
        // Should NOT contain any empty assistant message before function_call
        assert_eq!(input[0]["role"], "system");
        assert_eq!(input[1]["role"], "user");
        assert_eq!(input[2]["type"], "function_call");
        assert_eq!(input[2]["call_id"], "call_1");
        assert_eq!(input[3]["type"], "function_call_output");
        assert_eq!(input[3]["call_id"], "call_1");
        assert_eq!(input[4]["role"], "assistant");
        assert_eq!(input[4]["content"][0]["type"], "output_text");
        assert_eq!(input[4]["content"][0]["text"], "Working on it.");
        assert_eq!(input[5]["role"], "user");
    }

    #[test]
    fn parse_response_does_not_duplicate_output_text_and_output_array() {
        let body = json!({
            "status": "completed",
            "output_text": "hello world",
            "output": [
                {"type": "message", "content": [{"type": "output_text", "text": "hello world"}]}
            ],
            "usage": {"input_tokens": 10, "output_tokens": 2}
        });
        let parsed = parse_response(&body).unwrap();
        assert_eq!(parsed.content, "hello world");
        assert_eq!(parsed.finish_reason.as_deref(), Some("stop"));
    }

    #[test]
    fn sse_preserves_parallel_tool_order_even_without_item_id() {
        let mut acc = SseAccumulator::default();
        acc.on_event(
            "response.output_item.added",
            &json!({"output_index": 0, "item": {"type": "function_call", "call_id": "c1", "name": "list_windows", "arguments": ""}}),
        );
        acc.on_event(
            "response.output_item.added",
            &json!({"output_index": 1, "item": {"type": "function_call", "call_id": "c2", "name": "screenshot", "arguments": ""}}),
        );
        acc.on_event(
            "response.function_call_arguments.delta",
            &json!({"output_index": 0, "delta": "{\"a\":1}"}),
        );
        acc.on_event(
            "response.function_call_arguments.delta",
            &json!({"output_index": 1, "delta": "{\"full\":false}"}),
        );
        acc.on_event(
            "response.completed",
            &json!({"response": {"status": "completed", "usage": {"input_tokens": 8, "output_tokens": 4}, "output": []}}),
        );

        let res = acc.finish(50, 10).unwrap();
        assert_eq!(res.tool_calls.len(), 2);
        assert_eq!(res.tool_calls[0].id, "c1");
        assert_eq!(res.tool_calls[0].name, "list_windows");
        assert_eq!(res.tool_calls[0].arguments, "{\"a\":1}");
        assert_eq!(res.tool_calls[1].id, "c2");
        assert_eq!(res.tool_calls[1].name, "screenshot");
        assert_eq!(res.tool_calls[1].arguments, "{\"full\":false}");
    }

    #[test]
    fn maps_optional_reasoning_effort_and_ignores_chat_template_kwargs() {
        let with_effort = json!({
            "model": "gpt-5",
            "max_tokens": 4096,
            "chat_template_kwargs": {"enable_thinking": true},
            "reasoning_budget_tokens": 2048,
            "reasoning_effort": "high",
            "messages": [{"role": "user", "content": "hi"}]
        });
        let req1 = build_request(&with_effort, true);
        assert_eq!(req1["reasoning"], json!({"effort": "high"}));
        assert_eq!(req1["max_output_tokens"], json!(4096));
        assert!(req1.get("chat_template_kwargs").is_none());
        assert!(req1.get("reasoning_budget_tokens").is_none());
        assert!(req1.get("reasoning_effort").is_none());

        let server_mode = json!({
            "model": "gpt-5",
            "max_tokens": 4096,
            "messages": [{"role": "user", "content": "hi"}]
        });
        let req2 = build_request(&server_mode, true);
        assert!(req2.get("reasoning").is_none());
        assert!(req2.get("chat_template_kwargs").is_none());
        assert_eq!(req2["max_output_tokens"], json!(4096));
    }
}
