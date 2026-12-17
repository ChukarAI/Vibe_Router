//! OpenAI -> Anthropic translation for *upstream* providers that speak the
//! Anthropic Messages protocol natively.
//!
//! The routing core always carries an OpenAI-shaped body. When a provider's
//! configured `format` is `anthropic`, the transport converts the request to
//! `/v1/messages` shape on the way out and converts the response (JSON or SSE)
//! back to OpenAI shape on the way in, so health/usage/classification all keep
//! working unchanged.

use std::collections::HashMap;

use serde_json::{json, Value};

/// Convert an OpenAI chat-completions request to an Anthropic Messages request.
pub fn openai_to_anthropic_request(openai: &Value) -> Value {
    let model = openai
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default();

    let mut system_parts: Vec<String> = Vec::new();
    let mut messages: Vec<Value> = Vec::new();

    if let Some(msgs) = openai.get("messages").and_then(Value::as_array) {
        for msg in msgs {
            let role = msg.get("role").and_then(Value::as_str).unwrap_or("user");
            match role {
                "system" => {
                    // A system message may carry a string or an array of
                    // content parts; the old code dropped array parts
                    // entirely, silently losing the system prompt.
                    if let Some(t) = msg.get("content").and_then(Value::as_str) {
                        system_parts.push(t.to_string());
                    } else if let Some(arr) = msg.get("content").and_then(Value::as_array) {
                        let joined = arr
                            .iter()
                            .filter_map(|p| p.get("text").and_then(Value::as_str))
                            .collect::<Vec<_>>()
                            .join("\n");
                        if !joined.is_empty() {
                            system_parts.push(joined);
                        }
                    }
                }
                "tool" => {
                    let tool_call_id = msg
                        .get("tool_call_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let content = tool_result_content(msg.get("content"));
                    messages.push(json!({
                        "role": "user",
                        "content": [{"type": "tool_result", "tool_use_id": tool_call_id, "content": content}]
                    }));
                }
                "assistant" => {
                    let mut blocks: Vec<Value> = Vec::new();
                    if let Some(t) = msg.get("content").and_then(Value::as_str) {
                        if !t.is_empty() {
                            blocks.push(json!({"type": "text", "text": t}));
                        }
                    }
                    if let Some(tcs) = msg.get("tool_calls").and_then(Value::as_array) {
                        for tc in tcs {
                            let id = tc.get("id").and_then(Value::as_str).unwrap_or_default();
                            let func = tc.get("function").cloned().unwrap_or(json!({}));
                            let name = func.get("name").and_then(Value::as_str).unwrap_or_default();
                            let args = func
                                .get("arguments")
                                .and_then(Value::as_str)
                                .unwrap_or("{}");
                            let input: Value = serde_json::from_str(args).unwrap_or(json!({}));
                            blocks.push(
                                json!({"type": "tool_use", "id": id, "name": name, "input": input}),
                            );
                        }
                    }
                    if blocks.is_empty() {
                        blocks.push(json!({"type": "text", "text": ""}));
                    }
                    messages.push(json!({"role": "assistant", "content": blocks}));
                }
                _ => {
                    // user (or unknown): string or multimodal array.
                    let content = msg.get("content").cloned().unwrap_or(Value::Null);
                    let blocks = openai_user_content_to_anthropic(&content);
                    messages.push(json!({"role": "user", "content": blocks}));
                }
            }
        }
    }

    // Anthropic requires user/assistant alternation. OpenAI histories
    // routinely carry consecutive same-role messages (parallel tool
    // replies become consecutive user tool_result messages; a user
    // image turn after them likewise), so merge neighbours by
    // concatenating their content blocks in order.
    let messages = merge_consecutive_same_role(messages);

    let mut req = json!({"model": model, "messages": messages});
    if !system_parts.is_empty() {
        req["system"] = json!(system_parts.join("\n"));
    }
    let max_tokens = openai
        .get("max_tokens")
        .and_then(Value::as_u64)
        .or_else(|| openai.get("max_completion_tokens").and_then(Value::as_u64))
        .unwrap_or(4096);
    req["max_tokens"] = json!(max_tokens);

    if let Some(t) = openai.get("temperature").and_then(Value::as_f64) {
        req["temperature"] = json!(t);
    }
    if let Some(p) = openai.get("top_p").and_then(Value::as_f64) {
        req["top_p"] = json!(p);
    }
    if let Some(s) = openai.get("stream").and_then(Value::as_bool) {
        req["stream"] = json!(s);
    }
    // Anthropic takes an array of strings: a bare string must be wrapped
    // (the old code forwarded it verbatim and the upstream rejected the
    // request), and array members that are not strings are dropped.
    if let Some(stop) = openai.get("stop") {
        let seqs: Vec<Value> = match stop {
            Value::String(s) => vec![json!(s)],
            Value::Array(items) => items
                .iter()
                .filter_map(|v| v.as_str().map(|s| json!(s)))
                .collect(),
            _ => Vec::new(),
        };
        if !seqs.is_empty() {
            req["stop_sequences"] = json!(seqs);
        }
    }

    if let Some(tools) = openai.get("tools").and_then(Value::as_array) {
        let mut anth_tools = Vec::new();
        for t in tools {
            let func = t.get("function").cloned().unwrap_or(json!({}));
            let name = func.get("name").and_then(Value::as_str).unwrap_or_default();
            let desc = func
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let schema = func.get("parameters").cloned().unwrap_or(json!({}));
            anth_tools.push(json!({"name": name, "description": desc, "input_schema": schema}));
        }
        if !anth_tools.is_empty() {
            req["tools"] = json!(anth_tools);
        }
    }

    if let Some(choice) = openai.get("tool_choice") {
        if let Some(mapped) = openai_tool_choice_to_anthropic(choice) {
            req["tool_choice"] = mapped;
        }
    }

    req
}

/// Merge neighbouring messages with the same role into one, content
/// blocks concatenated in order (Anthropic alternation requirement).
fn merge_consecutive_same_role(messages: Vec<Value>) -> Vec<Value> {
    let mut merged: Vec<Value> = Vec::with_capacity(messages.len());
    for msg in messages {
        let role = msg.get("role").and_then(Value::as_str).unwrap_or_default();
        if let Some(last) = merged.last_mut() {
            if last.get("role").and_then(Value::as_str) == Some(role) {
                if let (Some(dst), Some(src)) = (
                    last.get_mut("content").and_then(Value::as_array_mut),
                    msg.get("content").and_then(Value::as_array),
                ) {
                    dst.extend(src.iter().cloned());
                    continue;
                }
            }
        }
        merged.push(msg);
    }
    merged
}

/// OpenAI tool-message content as Anthropic `tool_result` content: a
/// plain string stays a string; an array of parts keeps text and
/// converts `image_url` parts to image blocks (Anthropic tool_result
/// content may carry images), instead of dropping everything that is
/// not a bare string.
fn tool_result_content(content: Option<&Value>) -> Value {
    match content {
        Some(Value::String(s)) => json!(s),
        Some(Value::Array(parts)) => {
            let blocks = openai_user_content_to_anthropic(&Value::Array(parts.clone()));
            let has_image = blocks
                .iter()
                .any(|b| b.get("type").and_then(Value::as_str) == Some("image"));
            if has_image {
                json!(blocks)
            } else {
                // Text-only: keep the established plain-string shape.
                json!(blocks
                    .iter()
                    .filter_map(|b| b.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n"))
            }
        }
        _ => json!(""),
    }
}

fn openai_user_content_to_anthropic(content: &Value) -> Vec<Value> {
    if let Some(s) = content.as_str() {
        return vec![json!({"type": "text", "text": s})];
    }
    let mut blocks = Vec::new();
    if let Some(parts) = content.as_array() {
        for part in parts {
            match part.get("type").and_then(Value::as_str).unwrap_or("") {
                "text" => {
                    if let Some(t) = part.get("text").and_then(Value::as_str) {
                        blocks.push(json!({"type": "text", "text": t}));
                    }
                }
                "image_url" => {
                    let url = part
                        .get("image_url")
                        .and_then(|i| i.get("url"))
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if let Some(rest) = url.strip_prefix("data:") {
                        // data:<media>;base64,<data>
                        if let Some((meta, data)) = rest.split_once(";base64,") {
                            blocks.push(json!({"type": "image", "source": {"type": "base64", "media_type": meta, "data": data}}));
                        }
                    } else if !url.is_empty() {
                        blocks
                            .push(json!({"type": "image", "source": {"type": "url", "url": url}}));
                    }
                }
                _ => {}
            }
        }
    }
    if blocks.is_empty() {
        blocks.push(json!({"type": "text", "text": ""}));
    }
    blocks
}

fn openai_tool_choice_to_anthropic(choice: &Value) -> Option<Value> {
    if let Some(s) = choice.as_str() {
        return match s {
            "auto" => Some(json!({"type": "auto"})),
            "required" | "any" => Some(json!({"type": "any"})),
            "none" => Some(json!({"type": "none"})),
            _ => None,
        };
    }
    if choice.get("type").and_then(Value::as_str) == Some("function") {
        let name = choice
            .get("function")
            .and_then(|f| f.get("name"))
            .and_then(Value::as_str)?;
        return Some(json!({"type": "tool", "name": name}));
    }
    None
}

/// Convert an Anthropic Messages JSON response to OpenAI chat-completions shape.
pub fn anthropic_to_openai_response(anthropic: &Value, model: &str) -> Value {
    let id = anthropic
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("msg_default");
    let mut text_parts = Vec::new();
    let mut tool_calls = Vec::new();

    if let Some(blocks) = anthropic.get("content").and_then(Value::as_array) {
        for block in blocks {
            match block.get("type").and_then(Value::as_str).unwrap_or("") {
                "text" => {
                    if let Some(t) = block.get("text").and_then(Value::as_str) {
                        text_parts.push(t.to_string());
                    }
                }
                "tool_use" => {
                    let tc_id = block.get("id").and_then(Value::as_str).unwrap_or_default();
                    let name = block
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let input = block.get("input").cloned().unwrap_or(json!({}));
                    tool_calls.push(json!({
                        "id": tc_id,
                        "type": "function",
                        "function": {"name": name, "arguments": serde_json::to_string(&input).unwrap_or_else(|_| "{}".into())}
                    }));
                }
                _ => {}
            }
        }
    }

    let stop_reason = anthropic
        .get("stop_reason")
        .and_then(Value::as_str)
        .unwrap_or("end_turn");
    let finish_reason = match stop_reason {
        "tool_use" => "tool_calls",
        "max_tokens" => "length",
        _ => "stop",
    };

    let text = text_parts.join("\n");
    let mut message = json!({"role": "assistant", "content": if text.is_empty() { Value::Null } else { json!(text) }});
    if !tool_calls.is_empty() {
        message["tool_calls"] = json!(tool_calls);
    }

    let usage_src = anthropic.get("usage");
    let input_tokens = usage_src
        .and_then(|u| u.get("input_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output_tokens = usage_src
        .and_then(|u| u.get("output_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    // Cache tokens pass through: the old code dropped them, so a client
    // could not tell a cache hit from a full-price prompt.
    let mut usage = json!({"prompt_tokens": input_tokens, "completion_tokens": output_tokens, "total_tokens": input_tokens.saturating_add(output_tokens)});
    if let Some(v) = usage_src
        .and_then(|u| u.get("cache_read_input_tokens"))
        .and_then(Value::as_u64)
    {
        usage["cache_read_input_tokens"] = json!(v);
    }
    if let Some(v) = usage_src
        .and_then(|u| u.get("cache_creation_input_tokens"))
        .and_then(Value::as_u64)
    {
        usage["cache_creation_input_tokens"] = json!(v);
    }

    json!({
        "id": id,
        "object": "chat.completion",
        "model": model,
        "created": now_unix_seconds(),
        "choices": [{"index": 0, "message": message, "finish_reason": finish_reason}],
        "usage": usage
    })
}

fn now_unix_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// State for converting an Anthropic SSE event stream into OpenAI chunks.
#[derive(Debug, Default)]
pub struct AnthropicToOpenAiStream {
    pub id: String,
    pub model: String,
    started: bool,
    finished: bool,
    /// Anthropic content block index -> OpenAI tool_call index.
    tool_indices: HashMap<u64, u64>,
    next_tool_index: u64,
    finish_reason: String,
    input_tokens: u64,
    output_tokens: u64,
    cache_read: u64,
    cache_creation: u64,
}

impl AnthropicToOpenAiStream {
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            id: format!(
                "chatcmpl-{:016x}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            ),
            model: model.into(),
            finish_reason: "stop".to_string(),
            ..Default::default()
        }
    }

    fn chunk(&self, delta: Value, finish_reason: Option<&str>) -> String {
        json!({
            "id": self.id,
            "object": "chat.completion.chunk",
            "model": self.model,
            "created": now_unix_seconds(),
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish_reason}]
        })
        .to_string()
    }

    /// The terminal usage chunk: prompt/completion totals plus cache
    /// tokens when any were reported.
    fn usage_chunk(&self) -> String {
        let mut usage = json!({"prompt_tokens": self.input_tokens, "completion_tokens": self.output_tokens, "total_tokens": self.input_tokens.saturating_add(self.output_tokens)});
        if self.cache_read > 0 {
            usage["cache_read_input_tokens"] = json!(self.cache_read);
        }
        if self.cache_creation > 0 {
            usage["cache_creation_input_tokens"] = json!(self.cache_creation);
        }
        json!({
            "id": self.id,
            "object": "chat.completion.chunk",
            "model": self.model,
            "created": now_unix_seconds(),
            "choices": [],
            "usage": usage
        })
        .to_string()
    }

    /// Emit the terminal chunks when the upstream closes without
    /// `message_stop`: the finish-reason chunk and, when any usage was
    /// seen, the usage chunk — otherwise the client's usage (and the
    /// router's own usage accounting) silently loses the whole stream.
    /// Idempotent: a no-op once `message_stop` already arrived.
    pub fn finish(&mut self) -> Vec<String> {
        if self.finished {
            return Vec::new();
        }
        self.finished = true;
        let mut out = vec![self.chunk(json!({}), Some(&self.finish_reason))];
        if self.input_tokens > 0
            || self.output_tokens > 0
            || self.cache_read > 0
            || self.cache_creation > 0
        {
            out.push(self.usage_chunk());
        }
        out
    }

    /// Convert one Anthropic SSE `data:` payload into zero or more OpenAI chunk
    /// JSON strings. The terminal `[DONE]` token is emitted by the caller after
    /// `message_stop`.
    pub fn push(&mut self, data: &str) -> Vec<String> {
        let mut out = Vec::new();
        let ev: Value = match serde_json::from_str(data) {
            Ok(v) => v,
            Err(_) => return out,
        };
        let kind = ev.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "message_start" => {
                if !self.started {
                    self.started = true;
                    if let Some(m) = ev.get("message") {
                        if let Some(id) = m.get("id").and_then(Value::as_str) {
                            self.id = id.to_string();
                        }
                        if let Some(u) = m.get("usage") {
                            if let Some(it) = u.get("input_tokens").and_then(Value::as_u64) {
                                self.input_tokens = it;
                            }
                            if let Some(v) =
                                u.get("cache_read_input_tokens").and_then(Value::as_u64)
                            {
                                self.cache_read = v;
                            }
                            if let Some(v) =
                                u.get("cache_creation_input_tokens").and_then(Value::as_u64)
                            {
                                self.cache_creation = v;
                            }
                        }
                    }
                    out.push(self.chunk(json!({"role": "assistant", "content": ""}), None));
                }
            }
            "content_block_start"
                if ev
                    .get("content_block")
                    .and_then(|b| b.get("type"))
                    .and_then(Value::as_str)
                    == Some("tool_use") =>
            {
                let block_idx = ev.get("index").and_then(Value::as_u64).unwrap_or(0);
                let block = ev.get("content_block").cloned().unwrap_or(json!({}));
                let tool_idx = self.next_tool_index;
                self.next_tool_index += 1;
                self.tool_indices.insert(block_idx, tool_idx);
                let id = block.get("id").and_then(Value::as_str).unwrap_or_default();
                let name = block
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                out.push(self.chunk(
                    json!({"tool_calls": [{"index": tool_idx, "id": id, "type": "function", "function": {"name": name, "arguments": ""}}]}),
                    None,
                ));
            }
            "content_block_delta" => {
                let block_idx = ev.get("index").and_then(Value::as_u64).unwrap_or(0);
                let delta = ev.get("delta").cloned().unwrap_or(json!({}));
                match delta.get("type").and_then(Value::as_str).unwrap_or("") {
                    "text_delta" => {
                        if let Some(t) = delta.get("text").and_then(Value::as_str) {
                            out.push(self.chunk(json!({"content": t}), None));
                        }
                    }
                    "input_json_delta" => {
                        if let Some(&tool_idx) = self.tool_indices.get(&block_idx) {
                            if let Some(pj) = delta.get("partial_json").and_then(Value::as_str) {
                                out.push(self.chunk(
                                    json!({"tool_calls": [{"index": tool_idx, "function": {"arguments": pj}}]}),
                                    None,
                                ));
                            }
                        }
                    }
                    _ => {}
                }
            }
            "message_delta" => {
                if let Some(sr) = ev
                    .get("delta")
                    .and_then(|d| d.get("stop_reason"))
                    .and_then(Value::as_str)
                {
                    self.finish_reason = match sr {
                        "tool_use" => "tool_calls".to_string(),
                        "max_tokens" => "length".to_string(),
                        _ => "stop".to_string(),
                    };
                }
                if let Some(u) = ev.get("usage") {
                    if let Some(ot) = u.get("output_tokens").and_then(Value::as_u64) {
                        self.output_tokens = ot;
                    }
                    if let Some(v) = u.get("cache_read_input_tokens").and_then(Value::as_u64) {
                        self.cache_read = v;
                    }
                    if let Some(v) = u.get("cache_creation_input_tokens").and_then(Value::as_u64) {
                        self.cache_creation = v;
                    }
                }
            }
            "error" if !self.finished => {
                // Surface the upstream failure as an OpenAI error
                // payload instead of dropping it: the client (and the
                // relay's completion accounting) must see the stream
                // died. Terminal: no success finish chunk follows.
                self.finished = true;
                let err = ev.get("error").cloned().unwrap_or(json!({}));
                let message = err
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("upstream stream error");
                let err_type = err
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("api_error");
                out.push(
                    json!({"error": {"message": message, "type": err_type, "code": err_type}})
                        .to_string(),
                );
            }
            "message_stop" if !self.finished => {
                self.finished = true;
                out.push(self.chunk(json!({}), Some(&self.finish_reason)));
                out.push(self.usage_chunk());
            }
            _ => {}
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_request_tools_and_messages() {
        let openai = json!({
            "model": "m",
            "max_tokens": 100,
            "messages": [
                {"role": "system", "content": "be brief"},
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": null, "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "f", "arguments": "{\"x\":1}"}}]},
                {"role": "tool", "tool_call_id": "c1", "content": "ok"}
            ],
            "tools": [{"type": "function", "function": {"name": "f", "description": "d", "parameters": {"type": "object"}}}],
            "tool_choice": "required"
        });
        let anth = openai_to_anthropic_request(&openai);
        assert_eq!(anth["system"], "be brief");
        assert_eq!(anth["max_tokens"], 100);
        assert_eq!(anth["tool_choice"]["type"], "any");
        assert_eq!(anth["tools"][0]["name"], "f");
        let msgs = anth["messages"].as_array().unwrap();
        assert!(msgs.iter().any(|m| m["content"][0]["type"] == "tool_use"));
        assert!(msgs
            .iter()
            .any(|m| m["content"][0]["type"] == "tool_result"));
    }

    #[test]
    fn response_roundtrip_tool_use() {
        let anth = json!({
            "id": "msg_1",
            "content": [{"type": "tool_use", "id": "tu1", "name": "f", "input": {"x": 1}}],
            "stop_reason": "tool_use",
            "usage": {"input_tokens": 3, "output_tokens": 4}
        });
        let oa = anthropic_to_openai_response(&anth, "m");
        assert_eq!(oa["choices"][0]["finish_reason"], "tool_calls");
        assert_eq!(
            oa["choices"][0]["message"]["tool_calls"][0]["function"]["name"],
            "f"
        );
        assert_eq!(oa["usage"]["prompt_tokens"], 3);
        assert_eq!(oa["usage"]["completion_tokens"], 4);
    }

    #[test]
    fn stream_converts_text_and_tools() {
        let mut s = AnthropicToOpenAiStream::new("m");
        let start = json!({"type": "message_start", "message": {"id": "msg_1"}}).to_string();
        assert!(!s.push(&start).is_empty());
        let bs = json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}).to_string();
        s.push(&bs);
        let bd = json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "hi"}}).to_string();
        let chunks = s.push(&bd);
        assert!(chunks[0].contains("\"content\":\"hi\""));
        let tb = json!({"type": "content_block_start", "index": 1, "content_block": {"type": "tool_use", "id": "tu1", "name": "f", "input": {}}}).to_string();
        let tchunks = s.push(&tb);
        assert!(tchunks[0].contains("tool_calls"));
        let md = json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 9}}).to_string();
        s.push(&md);
        let stop = json!({"type": "message_stop"}).to_string();
        let final_chunks = s.push(&stop);
        assert!(final_chunks
            .iter()
            .any(|c| c.contains("tool_calls") && c.contains("finish_reason")));
        assert!(final_chunks
            .iter()
            .any(|c| c.contains("\"completion_tokens\":9")));
    }

    #[test]
    fn stream_captures_input_tokens_from_message_start() {
        let mut s = AnthropicToOpenAiStream::new("m");
        let start = json!({
            "type": "message_start",
            "message": {"id": "msg_1", "usage": {"input_tokens": 7, "output_tokens": 0}}
        })
        .to_string();
        s.push(&start);
        let md = json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 9}}).to_string();
        s.push(&md);
        let stop = json!({"type": "message_stop"}).to_string();
        let chunks = s.push(&stop);
        let usage = chunks
            .iter()
            .find(|c| c.contains("\"usage\""))
            .expect("usage chunk");
        assert!(usage.contains("\"prompt_tokens\":7"), "{usage}");
        assert!(usage.contains("\"completion_tokens\":9"), "{usage}");
        assert!(usage.contains("\"total_tokens\":16"), "{usage}");
    }

    #[test]
    fn stop_string_is_wrapped_in_an_array() {
        let req = json!({
            "model": "m",
            "messages": [{"role": "user", "content": "hi"}],
            "stop": "END"
        });
        let out = openai_to_anthropic_request(&req);
        assert_eq!(out["stop_sequences"], json!(["END"]));
    }

    #[test]
    fn stop_array_passes_through_and_drops_non_strings() {
        let req = json!({
            "model": "m",
            "messages": [{"role": "user", "content": "hi"}],
            "stop": ["END", 42, "STOP"]
        });
        let out = openai_to_anthropic_request(&req);
        assert_eq!(out["stop_sequences"], json!(["END", "STOP"]));
    }

    #[test]
    fn system_array_parts_are_joined_not_dropped() {
        let req = json!({
            "model": "m",
            "messages": [
                {"role": "system", "content": [{"type": "text", "text": "You are helpful."}, {"type": "text", "text": "Be brief."}]},
                {"role": "user", "content": "hi"}
            ]
        });
        let out = openai_to_anthropic_request(&req);
        assert_eq!(out["system"], "You are helpful.\nBe brief.");
    }

    #[test]
    fn finish_emits_usage_chunk_without_message_stop() {
        let mut s = AnthropicToOpenAiStream::new("m");
        let start = json!({
            "type": "message_start",
            "message": {"id": "msg_1", "usage": {"input_tokens": 7, "cache_read_input_tokens": 4, "output_tokens": 0}}
        })
        .to_string();
        s.push(&start);
        let md = json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 9}}).to_string();
        s.push(&md);
        // Upstream closes without message_stop: finish() must still emit
        // the terminal chunks, including cache tokens.
        let chunks = s.finish();
        assert!(
            chunks
                .iter()
                .any(|c| c.contains("\"finish_reason\":\"stop\"")),
            "{chunks:?}"
        );
        let usage = chunks
            .iter()
            .find(|c| c.contains("\"usage\""))
            .expect("usage chunk");
        assert!(usage.contains("\"prompt_tokens\":7"), "{usage}");
        assert!(usage.contains("\"completion_tokens\":9"), "{usage}");
        assert!(usage.contains("\"cache_read_input_tokens\":4"), "{usage}");
        // Idempotent: a second finish (or a late message_stop) emits nothing.
        assert!(s.finish().is_empty());
    }

    #[test]
    fn response_passes_cache_tokens_and_created_through() {
        let anthropic = json!({
            "id": "msg_1",
            "content": [{"type": "text", "text": "hi"}],
            "stop_reason": "end_turn",
            "usage": {
                "input_tokens": 10,
                "output_tokens": 2,
                "cache_read_input_tokens": 6,
                "cache_creation_input_tokens": 1
            }
        });
        let out = anthropic_to_openai_response(&anthropic, "m");
        assert_eq!(out["usage"]["prompt_tokens"], 10);
        assert_eq!(out["usage"]["cache_read_input_tokens"], 6);
        assert_eq!(out["usage"]["cache_creation_input_tokens"], 1);
        assert!(out.get("created").is_some(), "{out}");
    }

    #[test]
    fn chunks_carry_created() {
        let mut s = AnthropicToOpenAiStream::new("m");
        let start = json!({
            "type": "message_start",
            "message": {"id": "msg_1", "usage": {"input_tokens": 1, "output_tokens": 0}}
        })
        .to_string();
        let chunks = s.push(&start);
        assert!(!chunks.is_empty());
        assert!(chunks[0].contains("\"created\":"), "{}", chunks[0]);
    }
    #[test]
    fn consecutive_same_role_messages_merge_for_alternation() {
        // Parallel tool replies + a following user image turn are three
        // consecutive user messages in OpenAI shape; Anthropic requires
        // alternation, so they merge into one user message in order.
        let openai = json!({
            "model": "m",
            "messages": [
                {"role": "user", "content": "look"},
                {"role": "user", "content": "again"},
                {"role": "assistant", "content": null, "tool_calls": [
                    {"id": "c1", "type": "function", "function": {"name": "f", "arguments": "{}"}},
                    {"id": "c2", "type": "function", "function": {"name": "g", "arguments": "{}"}}
                ]},
                {"role": "tool", "tool_call_id": "c1", "content": "one"},
                {"role": "tool", "tool_call_id": "c2", "content": "two"},
                {"role": "user", "content": [
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}
                ]},
                {"role": "assistant", "content": "done"},
                {"role": "assistant", "content": "really done"}
            ]
        });
        let anth = openai_to_anthropic_request(&openai);
        let msgs = anth["messages"].as_array().unwrap();
        let roles: Vec<&str> = msgs.iter().map(|m| m["role"].as_str().unwrap()).collect();
        assert_eq!(roles, vec!["user", "assistant", "user", "assistant"]);
        // First user turn keeps both texts in order.
        assert_eq!(msgs[0]["content"][0]["text"], "look");
        assert_eq!(msgs[0]["content"][1]["text"], "again");
        // Tool results first, then the image block.
        assert_eq!(msgs[2]["content"][0]["type"], "tool_result");
        assert_eq!(msgs[2]["content"][0]["tool_use_id"], "c1");
        assert_eq!(msgs[2]["content"][1]["tool_use_id"], "c2");
        assert_eq!(msgs[2]["content"][2]["type"], "image");
        // Assistant neighbours merge too.
        assert_eq!(msgs[3]["content"][0]["text"], "done");
        assert_eq!(msgs[3]["content"][1]["text"], "really done");
    }

    #[test]
    fn tool_message_image_parts_become_tool_result_image_blocks() {
        let openai = json!({
            "model": "m",
            "messages": [
                {"role": "assistant", "content": null, "tool_calls": [
                    {"id": "c1", "type": "function", "function": {"name": "shot", "arguments": "{}"}}
                ]},
                {"role": "tool", "tool_call_id": "c1", "content": [
                    {"type": "text", "text": "taken"},
                    {"type": "image_url", "image_url": {"url": "https://example.test/x.png"}}
                ]}
            ]
        });
        let anth = openai_to_anthropic_request(&openai);
        let result = &anth["messages"][1]["content"][0];
        assert_eq!(result["type"], "tool_result");
        assert_eq!(result["content"][0]["text"], "taken");
        assert_eq!(result["content"][1]["type"], "image");
        assert_eq!(
            result["content"][1]["source"]["url"],
            "https://example.test/x.png"
        );
    }

    #[test]
    fn stream_error_event_surfaces_as_openai_error() {
        let mut s = AnthropicToOpenAiStream::new("m");
        let start = json!({"type": "message_start", "message": {"id": "msg_1"}}).to_string();
        s.push(&start);
        let err = json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}})
            .to_string();
        let chunks = s.push(&err);
        assert_eq!(chunks.len(), 1, "{chunks:?}");
        let v: Value = serde_json::from_str(&chunks[0]).unwrap();
        assert_eq!(v["error"]["message"], "Overloaded");
        assert_eq!(v["error"]["type"], "overloaded_error");
        // Terminal: no success finish/usage chunk afterwards.
        assert!(s.finish().is_empty());
        let stop = json!({"type": "message_stop"}).to_string();
        assert!(s.push(&stop).is_empty());
    }

    #[test]
    fn stream_parallel_tool_use_blocks_get_distinct_indices() {
        let mut s = AnthropicToOpenAiStream::new("m");
        s.push(&json!({"type": "message_start", "message": {"id": "msg_1"}}).to_string());
        let mut chunks = Vec::new();
        for ev in [
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": "c1", "name": "f", "input": {}}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": "{\"a\":1}"}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "content_block_start", "index": 1, "content_block": {"type": "tool_use", "id": "c2", "name": "g", "input": {}}}),
            json!({"type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": "{\"b\":2}"}}),
            json!({"type": "content_block_stop", "index": 1}),
            json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 4}}),
            json!({"type": "message_stop"}),
        ] {
            chunks.extend(s.push(&ev.to_string()));
        }
        let joined = chunks.join("");
        assert!(joined.contains("\"id\":\"c1\"") && joined.contains("\"id\":\"c2\""));
        assert!(joined.contains("\"index\":0") && joined.contains("\"index\":1"));
        assert!(joined.contains("\"finish_reason\":\"tool_calls\""));
    }
}
