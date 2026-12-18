//! Anthropic `/v1/messages` protocol translation.
//!
//! Full bidirectional bridge to the OpenAI chat-completions representation:
//! text, vision (image blocks), tool definitions, assistant `tool_use`, user
//! `tool_result`, and streaming tool-call deltas. This is what lets Claude
//! Code (which leans heavily on tool use) run against OpenAI-shaped upstreams.

use std::collections::HashMap;

use serde_json::{json, Value};

/// State tracker for Anthropic SSE stream generation.
///
/// Anthropic streams a sequence of content blocks (text and `tool_use`); OpenAI
/// streams a single choice with `delta.content` and `delta.tool_calls`. This
/// state maps OpenAI tool-call indices onto Anthropic block indices and keeps
/// exactly one block open at a time.
#[derive(Debug)]
pub struct AnthropicStreamState {
    pub message_id: String,
    pub model: String,
    pub started: bool,
    pub finished: bool,
    /// Approximate output tokens when the provider reports none.
    pub output_tokens: u32,
    /// Provider-reported output tokens, if a usage chunk arrives.
    pub reported_output_tokens: Option<u32>,
    /// Provider-reported input tokens, if a usage chunk arrives.
    pub reported_input_tokens: Option<u32>,
    /// Provider-reported cache-read input tokens, if a usage chunk carries them.
    pub reported_cache_read: u32,
    /// Provider-reported cache-creation input tokens, if a usage chunk carries them.
    pub reported_cache_creation: u32,
    /// OpenAI tool_call index -> its currently open Anthropic block.
    /// Identity (id/name) is kept so an interleaved call whose block
    /// was closed by another block can reopen as a fresh block instead
    /// of delta-ing into a closed one.
    tool_blocks: HashMap<u64, ToolBlock>,
    next_block_index: usize,
    current_open_block: Option<usize>,
    text_block_index: Option<usize>,
    pub stop_reason: String,
    /// A `finish_reason` arrived but the terminal `message_delta` /
    /// `message_stop` are deferred: canonical OpenAI `include_usage`
    /// streams send the usage chunk *after* the finish chunk, and
    /// finishing immediately dropped the reported tokens. The
    /// terminal events flush on the usage chunk, on `[DONE]`, or at
    /// stream end via [`anthropic_stream_finish_events`].
    finish_pending: bool,
    saw_tool_calls: bool,
    /// True once an error event has been emitted for this stream.
    pub errored: bool,
}

/// One open `tool_use` block and the identity needed to reopen it.
#[derive(Debug, Clone)]
struct ToolBlock {
    index: usize,
    id: String,
    name: String,
}

impl Default for AnthropicStreamState {
    fn default() -> Self {
        Self::new("unknown")
    }
}

impl AnthropicStreamState {
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            message_id: format!(
                "msg_{:016x}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            ),
            model: model.into(),
            started: false,
            finished: false,
            output_tokens: 0,
            reported_output_tokens: None,
            reported_input_tokens: None,
            reported_cache_read: 0,
            reported_cache_creation: 0,
            tool_blocks: HashMap::new(),
            next_block_index: 0,
            current_open_block: None,
            text_block_index: None,
            stop_reason: "end_turn".to_string(),
            finish_pending: false,
            saw_tool_calls: false,
            errored: false,
        }
    }

    fn final_output_tokens(&self) -> u32 {
        self.reported_output_tokens.unwrap_or(self.output_tokens)
    }
}

// ---------------------------------------------------------------- request

/// Convert an Anthropic `/v1/messages` request body to OpenAI chat completions.
pub fn anthropic_to_openai_request(anthropic: &Value) -> Result<Value, String> {
    let model = anthropic
        .get("model")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing `model` in Anthropic request".to_string())?;

    let mut openai_messages = Vec::new();

    if let Some(system) = anthropic.get("system") {
        let system_text = extract_text_content(system);
        if !system_text.is_empty() {
            openai_messages.push(json!({"role": "system", "content": system_text}));
        }
    }

    let messages = anthropic
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| "missing or invalid `messages` in Anthropic request".to_string())?;

    for msg in messages {
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("user");
        let content = msg.get("content").unwrap_or(&Value::Null);
        translate_message(role, content, &mut openai_messages);
    }

    let mut openai_req = json!({"model": model, "messages": openai_messages});

    if let Some(stream) = anthropic.get("stream").and_then(Value::as_bool) {
        openai_req["stream"] = json!(stream);
    }
    if let Some(temp) = anthropic.get("temperature").and_then(Value::as_f64) {
        openai_req["temperature"] = json!(temp);
    }
    if let Some(top_p) = anthropic.get("top_p").and_then(Value::as_f64) {
        openai_req["top_p"] = json!(top_p);
    }
    if let Some(max_tokens) = anthropic.get("max_tokens").and_then(Value::as_u64) {
        openai_req["max_tokens"] = json!(max_tokens);
    }
    if let Some(stop) = anthropic.get("stop_sequences").and_then(Value::as_array) {
        if !stop.is_empty() {
            openai_req["stop"] = json!(stop);
        }
    }

    if let Some(tools) = anthropic.get("tools").and_then(Value::as_array) {
        let mut openai_tools = Vec::new();
        for t in tools {
            let name = t.get("name").and_then(Value::as_str).unwrap_or_default();
            let desc = t
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let schema = t.get("input_schema").cloned().unwrap_or(json!({}));
            openai_tools.push(json!({
                "type": "function",
                "function": {"name": name, "description": desc, "parameters": schema}
            }));
        }
        if !openai_tools.is_empty() {
            openai_req["tools"] = json!(openai_tools);
        }
    }

    if let Some(choice) = anthropic.get("tool_choice") {
        if let Some(mapped) = translate_tool_choice(choice) {
            openai_req["tool_choice"] = mapped;
        }
    }

    Ok(openai_req)
}

/// Translate one Anthropic message (string or block array) into OpenAI messages.
fn translate_message(role: &str, content: &Value, out: &mut Vec<Value>) {
    // Plain string content.
    if let Some(s) = content.as_str() {
        out.push(json!({"role": role, "content": s}));
        return;
    }

    let Some(blocks) = content.as_array() else {
        out.push(json!({"role": role, "content": extract_text_content(content)}));
        return;
    };

    if role == "assistant" {
        let mut text_parts = Vec::new();
        let mut tool_calls = Vec::new();
        for block in blocks {
            match block.get("type").and_then(Value::as_str).unwrap_or("") {
                "text" => {
                    if let Some(t) = block.get("text").and_then(Value::as_str) {
                        text_parts.push(t.to_string());
                    }
                }
                "tool_use" => {
                    let id = block.get("id").and_then(Value::as_str).unwrap_or_default();
                    let name = block
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let input = block.get("input").cloned().unwrap_or(json!({}));
                    tool_calls.push(json!({
                        "id": id,
                        "type": "function",
                        "function": {
                            "name": name,
                            "arguments": serde_json::to_string(&input).unwrap_or_else(|_| "{}".into()),
                        }
                    }));
                }
                _ => {}
            }
        }
        let text = text_parts.join("\n");
        let mut msg = json!({"role": "assistant"});
        msg["content"] = if text.is_empty() {
            Value::Null
        } else {
            json!(text)
        };
        if !tool_calls.is_empty() {
            msg["tool_calls"] = json!(tool_calls);
        }
        out.push(msg);
        return;
    }

    // User (or other) role: text/image parts plus tool_result blocks.
    let mut user_parts: Vec<Value> = Vec::new();
    let mut has_non_text = false;
    for block in blocks {
        match block.get("type").and_then(Value::as_str).unwrap_or("") {
            "text" => {
                if let Some(t) = block.get("text").and_then(Value::as_str) {
                    user_parts.push(json!({"type": "text", "text": t}));
                }
            }
            "image" => {
                if let Some(part) = translate_image_block(block) {
                    user_parts.push(part);
                    has_non_text = true;
                }
            }
            "tool_result" => {
                let tool_call_id = block
                    .get("tool_use_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let result_content = block.get("content").unwrap_or(&Value::Null);
                let result_text = extract_text_content(result_content);
                out.push(json!({
                    "role": "tool",
                    "tool_call_id": tool_call_id,
                    "content": result_text,
                }));
                // Images inside a tool_result (e.g. a screenshot tool)
                // must not be dropped: an OpenAI tool message cannot
                // carry image_url parts, so they ride in the following
                // user message (emitted after every tool message of
                // this turn, keeping tool replies consecutive). This
                // also makes them visible to the vision capability
                // filter, which scans user content parts.
                if let Some(parts) = result_content.as_array() {
                    for part in parts {
                        if part.get("type").and_then(Value::as_str) == Some("image") {
                            if let Some(image) = translate_image_block(part) {
                                user_parts.push(image);
                                has_non_text = true;
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    if !user_parts.is_empty() {
        // Collapse to a plain string when it is text-only (max compatibility).
        if !has_non_text {
            let text = user_parts
                .iter()
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n");
            out.push(json!({"role": role, "content": text}));
        } else {
            out.push(json!({"role": role, "content": user_parts}));
        }
    }
}

/// Translate an Anthropic image block (base64 source or URL) to OpenAI image_url.
fn translate_image_block(block: &Value) -> Option<Value> {
    let source = block.get("source")?;
    let kind = source.get("type").and_then(Value::as_str).unwrap_or("");
    let url = match kind {
        "base64" => {
            let media = source
                .get("media_type")
                .and_then(Value::as_str)
                .unwrap_or("image/png");
            let data = source.get("data").and_then(Value::as_str)?;
            format!("data:{media};base64,{data}")
        }
        "url" => source.get("url").and_then(Value::as_str)?.to_string(),
        _ => return None,
    };
    Some(json!({"type": "image_url", "image_url": {"url": url}}))
}

fn translate_tool_choice(choice: &Value) -> Option<Value> {
    if let Some(s) = choice.as_str() {
        return match s {
            "auto" => Some(json!("auto")),
            "any" | "required" => Some(json!("required")),
            "none" => Some(json!("none")),
            _ => None,
        };
    }
    let kind = choice.get("type").and_then(Value::as_str)?;
    match kind {
        "auto" => Some(json!("auto")),
        "any" => Some(json!("required")),
        "none" => Some(json!("none")),
        "tool" => {
            let name = choice.get("name").and_then(Value::as_str)?;
            Some(json!({"type": "function", "function": {"name": name}}))
        }
        _ => None,
    }
}

// ---------------------------------------------------------------- response

/// Convert an OpenAI chat completions response into Anthropic `/v1/messages`.
pub fn openai_to_anthropic_response(openai: &Value, model_name: &str) -> Value {
    let id = openai
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("chatcmpl-default");
    let message = openai
        .get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("message"))
        .cloned()
        .unwrap_or(json!({}));

    let text = message
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let finish_reason = openai
        .get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("finish_reason"))
        .and_then(Value::as_str)
        .unwrap_or("stop");

    let mut content_blocks = Vec::new();
    if !text.is_empty() {
        content_blocks.push(json!({"type": "text", "text": text}));
    }

    let mut has_tool_use = false;
    if let Some(tool_calls) = message.get("tool_calls").and_then(Value::as_array) {
        for tc in tool_calls {
            let tc_id = tc.get("id").and_then(Value::as_str).unwrap_or_default();
            let func = tc.get("function").cloned().unwrap_or(json!({}));
            let name = func.get("name").and_then(Value::as_str).unwrap_or_default();
            let args_str = func
                .get("arguments")
                .and_then(Value::as_str)
                .unwrap_or("{}");
            let input: Value = serde_json::from_str(args_str).unwrap_or(json!({}));
            content_blocks
                .push(json!({"type": "tool_use", "id": tc_id, "name": name, "input": input}));
            has_tool_use = true;
        }
    }

    if content_blocks.is_empty() {
        content_blocks.push(json!({"type": "text", "text": ""}));
    }

    let stop_reason = if has_tool_use || finish_reason == "tool_calls" {
        "tool_use"
    } else {
        match finish_reason {
            "length" => "max_tokens",
            "content_filter" => "end_turn",
            _ => "end_turn",
        }
    };

    let usage_src = openai.get("usage");
    let prompt_tokens = usage_src
        .and_then(|u| u.get("prompt_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let completion_tokens = usage_src
        .and_then(|u| u.get("completion_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    // Cache tokens pass through (Anthropic names, or OpenAI's
    // `prompt_tokens_details.cached_tokens`): the old code dropped them.
    let mut usage = json!({"input_tokens": prompt_tokens, "output_tokens": completion_tokens});
    let read = usage_src
        .and_then(|u| u.get("cache_read_input_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .max(
            usage_src
                .and_then(|u| u.get("prompt_tokens_details"))
                .and_then(|d| d.get("cached_tokens"))
                .and_then(Value::as_u64)
                .unwrap_or(0),
        );
    if read > 0 {
        usage["cache_read_input_tokens"] = json!(read);
    }
    if let Some(v) = usage_src
        .and_then(|u| u.get("cache_creation_input_tokens"))
        .and_then(Value::as_u64)
    {
        usage["cache_creation_input_tokens"] = json!(v);
    }

    json!({
        "id": format!("msg_{id}"),
        "type": "message",
        "role": "assistant",
        "content": content_blocks,
        "model": model_name,
        "stop_reason": stop_reason,
        "stop_sequence": null,
        "usage": usage
    })
}

// ---------------------------------------------------------------- streaming

fn frame(event: &str, data: Value) -> String {
    format!("event: {event}\ndata: {data}\n\n")
}

/// Convert an incoming OpenAI SSE chunk (or `[DONE]`) into Anthropic SSE events.
pub fn openai_chunk_to_anthropic_events(
    chunk_str: &str,
    state: &mut AnthropicStreamState,
) -> Vec<String> {
    let mut out = Vec::new();

    if state.finished {
        return out;
    }
    if chunk_str.trim() == "[DONE]" {
        // An empty stream (or a terminal marker before any content chunk)
        // must still open the message before closing it, or the client
        // sees message_delta/message_stop with no message_start. This
        // also flushes a deferred finish (finish chunk seen, usage
        // chunk never came) with the best-known usage.
        ensure_started(state, &mut out);
        finish_stream(state, &mut out);
        return out;
    }

    let parsed: Value = match serde_json::from_str(chunk_str) {
        Ok(v) => v,
        Err(_) => return out,
    };

    ensure_started(state, &mut out);

    // An OpenAI-shaped in-stream error payload surfaces as an
    // Anthropic error event instead of being silently dropped for
    // having no choices.
    if let Some(err) = parsed.get("error").filter(|e| !e.is_null()) {
        let message = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("upstream stream error");
        out.extend(anthropic_stream_error_events(state, message));
        return out;
    }

    // Capture provider-reported usage when present (final usage chunk).
    // The old code kept only `completion_tokens` and silently dropped the
    // input side, so the client never learned its prompt cost.
    let mut saw_usage = false;
    if let Some(u) = parsed.get("usage") {
        saw_usage = u.get("prompt_tokens").is_some() || u.get("completion_tokens").is_some();
        let sat = |v: u64| u32::try_from(v).unwrap_or(u32::MAX);
        if let Some(p) = u.get("prompt_tokens").and_then(Value::as_u64) {
            state.reported_input_tokens = Some(sat(p));
        }
        if let Some(c) = u.get("completion_tokens").and_then(Value::as_u64) {
            state.reported_output_tokens = Some(sat(c));
        }
        let read = u
            .get("cache_read_input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .max(
                u.get("prompt_tokens_details")
                    .and_then(|d| d.get("cached_tokens"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
            );
        if read > 0 {
            state.reported_cache_read = sat(read);
        }
        if let Some(v) = u.get("cache_creation_input_tokens").and_then(Value::as_u64) {
            state.reported_cache_creation = sat(v);
        }
    }

    if state.finish_pending {
        // The finish chunk already closed the content block; only a
        // trailing usage chunk (or an error, handled above) may still
        // arrive. Content after finish_reason is not part of the
        // message and must not reopen a block after the terminal
        // events. Flush the deferred terminal events as soon as the
        // reported usage lands; `[DONE]` / stream end flush them
        // with the best-known usage if it never does.
        if saw_usage {
            finish_stream(state, &mut out);
        }
        return out;
    }

    let choice = parsed.get("choices").and_then(|c| c.get(0));
    let delta = choice.and_then(|c| c.get("delta"));

    // Text delta -> text content block.
    if let Some(text) = delta.and_then(|d| d.get("content")).and_then(Value::as_str) {
        if !text.is_empty() {
            let idx = ensure_text_block(state, &mut out);
            // Estimate output tokens at ~4 chars/token (the same rule the
            // SSE accumulator uses): counting one token per chunk
            // understated a long reply by orders of magnitude.
            state.output_tokens = state.output_tokens.saturating_add(
                u32::try_from(text.chars().count() / 4)
                    .unwrap_or(u32::MAX)
                    .max(1),
            );
            out.push(frame(
                "content_block_delta",
                json!({"type": "content_block_delta", "index": idx, "delta": {"type": "text_delta", "text": text}}),
            ));
        }
    }

    // Tool-call deltas -> tool_use content blocks with input_json_delta.
    if let Some(tool_calls) = delta
        .and_then(|d| d.get("tool_calls"))
        .and_then(Value::as_array)
    {
        for tc in tool_calls {
            let tc_index = tc.get("index").and_then(Value::as_u64).unwrap_or(0);
            let func = tc.get("function");
            let name = func.and_then(|f| f.get("name")).and_then(Value::as_str);
            let id = tc.get("id").and_then(Value::as_str);

            let block_idx = ensure_tool_block(state, &mut out, tc_index, id, name);

            if let Some(args) = func
                .and_then(|f| f.get("arguments"))
                .and_then(Value::as_str)
            {
                if !args.is_empty() {
                    state.output_tokens = state.output_tokens.saturating_add(
                        u32::try_from(args.chars().count() / 4)
                            .unwrap_or(u32::MAX)
                            .max(1),
                    );
                    out.push(frame(
                        "content_block_delta",
                        json!({"type": "content_block_delta", "index": block_idx, "delta": {"type": "input_json_delta", "partial_json": args}}),
                    ));
                }
            }
        }
    }

    // Finish reason signals the end of the message. The content
    // block closes now, but the terminal message_delta/message_stop
    // defer until the trailing usage chunk (canonical include_usage
    // order: finish, then usage with `choices: []`, then [DONE]) —
    // unless usage was already reported in this or an earlier chunk,
    // in which case nothing is left to wait for.
    if let Some(reason) = choice
        .and_then(|c| c.get("finish_reason"))
        .and_then(Value::as_str)
    {
        state.stop_reason = match reason {
            "tool_calls" => "tool_use".to_string(),
            "length" => "max_tokens".to_string(),
            _ => "end_turn".to_string(),
        };
        close_open_block(state, &mut out);
        if state.reported_input_tokens.is_some() || state.reported_output_tokens.is_some() {
            finish_stream(state, &mut out);
        } else {
            state.finish_pending = true;
        }
    }

    out
}

/// Emit the `message_start` event exactly once, before any content or terminal
/// events. Idempotent so both the first content chunk and an early `[DONE]`
/// produce a well-formed stream.
fn ensure_started(state: &mut AnthropicStreamState, out: &mut Vec<String>) {
    if state.started {
        return;
    }
    state.started = true;
    // No `usage` here: input tokens are not known until the provider's
    // final usage chunk arrives, and the old code fabricated
    // `input_tokens: 0` — a client that trusted it under-billed the
    // prompt by the full amount. Real usage is reported in `message_delta`.
    out.push(frame(
        "message_start",
        json!({
            "type": "message_start",
            "message": {
                "id": state.message_id,
                "type": "message",
                "role": "assistant",
                "content": [],
                "model": state.model,
                "stop_reason": null,
                "stop_sequence": null
            }
        }),
    ));
}

fn ensure_text_block(state: &mut AnthropicStreamState, out: &mut Vec<String>) -> usize {
    // Reuse the text block only while it is still the open block.
    // After a tool_use block closed it, a later text segment must
    // open a *new* text block: delta-ing into the stopped index is a
    // protocol violation strict clients reject.
    if let Some(idx) = state.text_block_index {
        if state.current_open_block == Some(idx) {
            return idx;
        }
    }
    close_open_block(state, out);
    let idx = state.next_block_index;
    state.next_block_index += 1;
    state.text_block_index = Some(idx);
    out.push(frame(
        "content_block_start",
        json!({"type": "content_block_start", "index": idx, "content_block": {"type": "text", "text": ""}}),
    ));
    state.current_open_block = Some(idx);
    idx
}

/// The open `tool_use` block for OpenAI tool-call `tc_index`, opening
/// (or reopening, when an interleaved block closed it) as needed.
/// Anthropic blocks are strictly sequential and cannot be resumed, so
/// a reopened call gets a fresh block index carrying the same id/name;
/// argument deltas already emitted stay in the earlier block.
fn ensure_tool_block(
    state: &mut AnthropicStreamState,
    out: &mut Vec<String>,
    tc_index: u64,
    id: Option<&str>,
    name: Option<&str>,
) -> usize {
    if let Some(block) = state.tool_blocks.get(&tc_index) {
        if state.current_open_block == Some(block.index) {
            return block.index;
        }
    }
    close_open_block(state, out);
    let idx = state.next_block_index;
    state.next_block_index += 1;
    let prior = state.tool_blocks.get(&tc_index).cloned();
    let block = ToolBlock {
        index: idx,
        id: id
            .map(str::to_string)
            .or_else(|| prior.as_ref().map(|b| b.id.clone()))
            .unwrap_or_default(),
        name: name
            .map(str::to_string)
            .or_else(|| prior.as_ref().map(|b| b.name.clone()))
            .unwrap_or_default(),
    };
    state.saw_tool_calls = true;
    out.push(frame(
        "content_block_start",
        json!({
            "type": "content_block_start",
            "index": idx,
            "content_block": {
                "type": "tool_use",
                "id": block.id,
                "name": block.name,
                "input": {}
            }
        }),
    ));
    state.tool_blocks.insert(tc_index, block);
    state.current_open_block = Some(idx);
    idx
}

fn close_open_block(state: &mut AnthropicStreamState, out: &mut Vec<String>) {
    if let Some(idx) = state.current_open_block.take() {
        out.push(frame(
            "content_block_stop",
            json!({"type": "content_block_stop", "index": idx}),
        ));
    }
}

/// Events for a mid-stream failure: `message_start` if the stream never
/// opened, `content_block_stop` for any block still open (leaving it
/// open made the stream malformed for strict clients), then an
/// `error` event and `message_stop`, so the client learns the stream
/// died instead of hanging on a silent truncation. No usage is
/// fabricated here — the error carries none. A stream that already
/// terminated (finished or errored) emits nothing further.
pub fn anthropic_stream_error_events(
    state: &mut AnthropicStreamState,
    message: &str,
) -> Vec<String> {
    let mut out = Vec::new();
    if state.finished {
        return out;
    }
    ensure_started(state, &mut out);
    close_open_block(state, &mut out);
    state.errored = true;
    state.finish_pending = false;
    out.push(frame(
        "error",
        json!({"type": "error", "error": {"type": "api_error", "message": message}}),
    ));
    state.finished = true;
    out.push(frame("message_stop", json!({"type": "message_stop"})));
    out
}

/// Terminal events for a stream that ended without `[DONE]` (the
/// upstream connection simply closed): flushes a deferred finish —
/// or a message that never saw a finish chunk at all — with the
/// best-known usage, so the client always gets `message_delta` /
/// `message_stop` instead of a silent truncation. Empty when the
/// stream already terminated (finished or errored).
pub fn anthropic_stream_finish_events(state: &mut AnthropicStreamState) -> Vec<String> {
    let mut out = Vec::new();
    if state.finished {
        return out;
    }
    ensure_started(state, &mut out);
    finish_stream(state, &mut out);
    out
}

fn finish_stream(state: &mut AnthropicStreamState, out: &mut Vec<String>) {
    state.finished = true;
    state.finish_pending = false;
    close_open_block(state, out);
    let stop_reason = if state.saw_tool_calls && state.stop_reason == "end_turn" {
        "tool_use"
    } else {
        state.stop_reason.as_str()
    };
    // Real usage, when the provider reported it: input tokens (dropped
    // by the old code), cache tokens, and output tokens — reported if
    // present, estimated (~4 chars/token) otherwise.
    let mut usage = json!({"output_tokens": state.final_output_tokens()});
    if let Some(input) = state.reported_input_tokens {
        usage["input_tokens"] = json!(input);
    }
    if state.reported_cache_read > 0 {
        usage["cache_read_input_tokens"] = json!(state.reported_cache_read);
    }
    if state.reported_cache_creation > 0 {
        usage["cache_creation_input_tokens"] = json!(state.reported_cache_creation);
    }
    out.push(frame(
        "message_delta",
        json!({
            "type": "message_delta",
            "delta": {"stop_reason": stop_reason, "stop_sequence": null},
            "usage": usage
        }),
    ));
    out.push(frame("message_stop", json!({"type": "message_stop"})));
}

fn extract_text_content(val: &Value) -> String {
    match val {
        Value::String(s) => s.clone(),
        Value::Array(arr) => {
            let mut parts = Vec::new();
            for item in arr {
                if let Some(t) = item.get("text").and_then(Value::as_str) {
                    parts.push(t);
                } else if let Some(s) = item.as_str() {
                    parts.push(s);
                }
            }
            parts.join("\n")
        }
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_translates_tools_and_tool_choice() {
        let req = json!({
            "model": "claude-3-7-sonnet",
            "system": "You are helpful.",
            "max_tokens": 512,
            "tools": [{"name": "get_weather", "description": "Weather", "input_schema": {"type": "object"}}],
            "tool_choice": {"type": "any"},
            "messages": [{"role": "user", "content": [{"type": "text", "text": "Hi"}]}]
        });
        let out = anthropic_to_openai_request(&req).unwrap();
        assert_eq!(out["tools"][0]["function"]["name"], "get_weather");
        assert_eq!(out["tool_choice"], "required");
        assert_eq!(out["messages"][0]["role"], "system");
        assert_eq!(out["max_tokens"], 512);
    }

    #[test]
    fn request_translates_tool_use_and_tool_result() {
        let req = json!({
            "model": "m",
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "weather?"}]},
                {"role": "assistant", "content": [
                    {"type": "text", "text": "Checking."},
                    {"type": "tool_use", "id": "tu_1", "name": "get_weather", "input": {"city": "Paris"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "tu_1", "content": [{"type": "text", "text": "sunny"}]}
                ]}
            ]
        });
        let out = anthropic_to_openai_request(&req).unwrap();
        let msgs = out["messages"].as_array().unwrap();
        let assistant = msgs.iter().find(|m| m["role"] == "assistant").unwrap();
        assert_eq!(assistant["tool_calls"][0]["id"], "tu_1");
        assert_eq!(
            assistant["tool_calls"][0]["function"]["name"],
            "get_weather"
        );
        let args: Value = serde_json::from_str(
            assistant["tool_calls"][0]["function"]["arguments"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(args["city"], "Paris");
        let tool_msg = msgs.iter().find(|m| m["role"] == "tool").unwrap();
        assert_eq!(tool_msg["tool_call_id"], "tu_1");
        assert_eq!(tool_msg["content"], "sunny");
    }

    #[test]
    fn request_translates_image_block() {
        let req = json!({
            "model": "m",
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "what is this?"},
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}}
            ]}]
        });
        let out = anthropic_to_openai_request(&req).unwrap();
        let content = out["messages"][0]["content"].as_array().unwrap();
        assert_eq!(content[1]["type"], "image_url");
        assert_eq!(content[1]["image_url"]["url"], "data:image/png;base64,AAAA");
    }

    #[test]
    fn response_translates_tool_calls_to_tool_use() {
        let resp = json!({
            "id": "c1",
            "choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [
                {"id": "call_1", "type": "function", "function": {"name": "get_weather", "arguments": "{\"city\":\"Paris\"}"}}
            ]}, "finish_reason": "tool_calls"}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5}
        });
        let out = openai_to_anthropic_response(&resp, "m");
        assert_eq!(out["stop_reason"], "tool_use");
        assert_eq!(out["content"][0]["type"], "tool_use");
        assert_eq!(out["content"][0]["name"], "get_weather");
        assert_eq!(out["content"][0]["input"]["city"], "Paris");
    }

    #[test]
    fn streaming_text_then_tool_call() {
        let mut state = AnthropicStreamState::new("m");
        let c1 = json!({"choices": [{"delta": {"content": "Hello"}, "finish_reason": null}]})
            .to_string();
        let evs = openai_chunk_to_anthropic_events(&c1, &mut state);
        assert!(evs.iter().any(|e| e.contains("message_start")));
        assert!(evs
            .iter()
            .any(|e| e.contains("content_block_start") && e.contains("\"text\"")));
        assert!(evs.iter().any(|e| e.contains("Hello")));

        let c2 = json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "call_1", "function": {"name": "get_weather", "arguments": "{\"city\":"}}]}, "finish_reason": null}]}).to_string();
        let evs2 = openai_chunk_to_anthropic_events(&c2, &mut state);
        assert!(evs2.iter().any(|e| e.contains("content_block_stop"))); // text block closed
        assert!(evs2
            .iter()
            .any(|e| e.contains("tool_use") && e.contains("get_weather")));

        let c3 = json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "function": {"arguments": "\"Paris\"}"}}]}, "finish_reason": null}]}).to_string();
        let evs3 = openai_chunk_to_anthropic_events(&c3, &mut state);
        assert!(evs3
            .iter()
            .any(|e| e.contains("input_json_delta") && e.contains("Paris")));

        let c4 = json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}).to_string();
        let evs4 = openai_chunk_to_anthropic_events(&c4, &mut state);
        // No usage reported yet: the block closes now, the terminal
        // events defer until [DONE] (a trailing usage chunk may
        // still arrive).
        assert!(evs4.iter().any(|e| e.contains("content_block_stop")));
        assert!(!evs4.iter().any(|e| e.contains("message_delta")));
        let evs5 = openai_chunk_to_anthropic_events("[DONE]", &mut state);
        assert!(evs5
            .iter()
            .any(|e| e.contains("message_delta") && e.contains("tool_use")));
        assert!(evs5.iter().any(|e| e.contains("message_stop")));
    }

    #[test]
    fn streaming_done_synthesizes_stop() {
        let mut state = AnthropicStreamState::new("m");
        let c1 =
            json!({"choices": [{"delta": {"content": "hi"}, "finish_reason": null}]}).to_string();
        openai_chunk_to_anthropic_events(&c1, &mut state);
        let evs = openai_chunk_to_anthropic_events("[DONE]", &mut state);
        assert!(evs.iter().any(|e| e.contains("message_delta")));
        assert!(evs.iter().any(|e| e.contains("message_stop")));
    }

    #[test]
    fn empty_stream_still_emits_message_start_before_stop() {
        // A provider that closes the stream with no content chunks must not
        // produce message_delta/message_stop without a preceding message_start.
        let mut state = AnthropicStreamState::new("m");
        let evs = openai_chunk_to_anthropic_events("[DONE]", &mut state);
        let start = evs.iter().position(|e| e.contains("message_start"));
        let stop = evs.iter().position(|e| e.contains("message_stop"));
        assert!(start.is_some(), "missing message_start: {evs:?}");
        assert!(stop.is_some(), "missing message_stop: {evs:?}");
        assert!(
            start.unwrap() < stop.unwrap(),
            "message_start must precede stop"
        );
        assert!(evs.iter().any(|e| e.contains("message_delta")));
    }

    #[test]
    fn message_start_does_not_fabricate_input_tokens() {
        let mut state = AnthropicStreamState::new("m");
        let c1 =
            json!({"choices": [{"delta": {"content": "hi"}, "finish_reason": null}]}).to_string();
        let evs = openai_chunk_to_anthropic_events(&c1, &mut state);
        let start = evs
            .iter()
            .find(|e| e.contains("message_start"))
            .expect("message_start");
        assert!(
            !start.contains("input_tokens"),
            "message_start must not invent usage before the provider reports it: {start}"
        );
    }

    #[test]
    fn usage_chunk_reports_prompt_and_cache_tokens() {
        let mut state = AnthropicStreamState::new("m");
        let usage = json!({
            "choices": [{"delta": {}, "finish_reason": "stop"}],
            "usage": {
                "prompt_tokens": 10,
                "completion_tokens": 5,
                "prompt_tokens_details": {"cached_tokens": 3}
            }
        })
        .to_string();
        let evs = openai_chunk_to_anthropic_events(&usage, &mut state);
        let delta = evs
            .iter()
            .find(|e| e.contains("message_delta"))
            .expect("message_delta");
        assert!(delta.contains("\"input_tokens\":10"), "{delta}");
        assert!(delta.contains("\"output_tokens\":5"), "{delta}");
        assert!(delta.contains("\"cache_read_input_tokens\":3"), "{delta}");
    }

    #[test]
    fn output_estimate_uses_chars_per_token_not_one_per_chunk() {
        let mut state = AnthropicStreamState::new("m");
        let text = "x".repeat(400);
        let c1 =
            json!({"choices": [{"delta": {"content": text}, "finish_reason": null}]}).to_string();
        openai_chunk_to_anthropic_events(&c1, &mut state);
        let evs = openai_chunk_to_anthropic_events("[DONE]", &mut state);
        let delta = evs
            .iter()
            .find(|e| e.contains("message_delta"))
            .expect("message_delta");
        // 400 chars at ~4 chars/token ≈ 100, not 1.
        assert!(delta.contains("\"output_tokens\":100"), "{delta}");
    }

    #[test]
    fn openai_response_passes_cache_tokens_through() {
        let openai = json!({
            "id": "cmpl-1",
            "choices": [{"message": {"role": "assistant", "content": "hi"}, "finish_reason": "stop"}],
            "usage": {
                "prompt_tokens": 12,
                "completion_tokens": 2,
                "prompt_tokens_details": {"cached_tokens": 7}
            }
        });
        let out = openai_to_anthropic_response(&openai, "m");
        assert_eq!(out["usage"]["input_tokens"], 12);
        assert_eq!(out["usage"]["cache_read_input_tokens"], 7);
    }

    #[test]
    fn stream_error_events_open_and_close_the_message() {
        let mut state = AnthropicStreamState::new("m");
        let evs = anthropic_stream_error_events(&mut state, "upstream exploded");
        assert!(
            evs.iter().any(|e| e.contains("message_start")),
            "error must open the message first: {evs:?}"
        );
        let err = evs
            .iter()
            .find(|e| e.contains("\"error\""))
            .expect("error event");
        assert!(err.contains("upstream exploded"), "{err}");
        assert!(evs.iter().any(|e| e.contains("message_stop")), "{evs:?}");
        assert!(
            !evs.iter().any(|e| e.contains("input_tokens")),
            "no usage is fabricated on the error path: {evs:?}"
        );
    }
    #[test]
    fn streaming_text_tool_text_opens_a_new_text_block() {
        // text -> tool -> text: the second text segment must not land
        // in the stopped first text block.
        let mut state = AnthropicStreamState::new("m");
        let mut all = Vec::new();
        for chunk in [
            json!({"choices": [{"delta": {"content": "before"}, "finish_reason": null}]}),
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "c1", "function": {"name": "f", "arguments": "{}"}}]}, "finish_reason": null}]}),
            json!({"choices": [{"delta": {"content": "after"}, "finish_reason": null}]}),
            json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}),
        ] {
            all.extend(openai_chunk_to_anthropic_events(
                &chunk.to_string(),
                &mut state,
            ));
        }
        let joined = all.join("");
        // Two distinct text block starts, indices 0 and 2.
        assert_eq!(joined.matches("\"type\":\"text\"").count(), 2, "{joined}");
        assert!(joined.contains("\"index\":2"), "{joined}");
        // The "after" delta targets the new block, not index 0.
        let after = all.iter().find(|e| e.contains("after")).unwrap();
        assert!(after.contains("\"index\":2"), "{after}");
        // Every started block is stopped exactly once.
        for idx in [0, 1, 2] {
            let stop = format!("\"index\":{idx},\"type\":\"content_block_stop\"");
            assert_eq!(joined.matches(&stop).count(), 1, "block {idx}: {joined}");
        }
    }

    #[test]
    fn streaming_parallel_tool_calls_get_distinct_blocks() {
        let mut state = AnthropicStreamState::new("m");
        let mut all = Vec::new();
        for chunk in [
            json!({"choices": [{"delta": {"tool_calls": [
                {"index": 0, "id": "c1", "function": {"name": "f", "arguments": "{\"a\":1}"}},
                {"index": 1, "id": "c2", "function": {"name": "g", "arguments": "{\"b\":2}"}}
            ]}, "finish_reason": null}]}),
            json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
        ] {
            all.extend(openai_chunk_to_anthropic_events(
                &chunk.to_string(),
                &mut state,
            ));
        }
        // Terminal events defer past the finish chunk (a trailing
        // usage chunk may follow); [DONE] flushes them.
        all.extend(openai_chunk_to_anthropic_events("[DONE]", &mut state));
        let joined = all.join("");
        assert!(joined.contains("\"id\":\"c1\"") && joined.contains("\"id\":\"c2\""));
        // Argument deltas land in their own blocks (0 for c1, 1 for c2).
        let a = all.iter().find(|e| e.contains("\\\"a\\\"")).unwrap();
        assert!(a.contains("\"index\":0"), "{a}");
        let b = all.iter().find(|e| e.contains("\\\"b\\\"")).unwrap();
        assert!(b.contains("\"index\":1"), "{b}");
        assert!(joined.contains("\"stop_reason\":\"tool_use\""));
    }

    #[test]
    fn streaming_interleaved_tool_args_reopen_a_fresh_block() {
        // Parallel calls whose argument deltas interleave: when call 0
        // resumes after call 1 closed its block, it reopens under the
        // same id instead of delta-ing into the stopped block.
        let mut state = AnthropicStreamState::new("m");
        let mut all = Vec::new();
        for chunk in [
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "c1", "function": {"name": "f", "arguments": "{\"a\":"}}]}, "finish_reason": null}]}),
            json!({"choices": [{"delta": {"tool_calls": [{"index": 1, "id": "c2", "function": {"name": "g", "arguments": "{}"}}]}, "finish_reason": null}]}),
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "function": {"arguments": "1}"}}]}, "finish_reason": null}]}),
        ] {
            all.extend(openai_chunk_to_anthropic_events(
                &chunk.to_string(),
                &mut state,
            ));
        }
        let joined = all.join("");
        assert_eq!(
            joined.matches("\"id\":\"c1\"").count(),
            2,
            "c1 reopens: {joined}"
        );
        let resumed = all.iter().find(|e| e.contains("1}")).unwrap();
        assert!(resumed.contains("\"index\":2"), "{resumed}");
    }

    #[test]
    fn tool_result_images_ride_in_a_following_user_message() {
        let req = json!({
            "model": "m",
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "tu_1", "name": "shot", "input": {}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "tu_1", "content": [
                        {"type": "text", "text": "screenshot taken"},
                        {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}}
                    ]}
                ]}
            ]
        });
        let out = anthropic_to_openai_request(&req).unwrap();
        let msgs = out["messages"].as_array().unwrap();
        let tool_pos = msgs.iter().position(|m| m["role"] == "tool").unwrap();
        assert_eq!(msgs[tool_pos]["content"], "screenshot taken");
        // The image follows the tool message as a user image_url part,
        // where vision models and the capability filter can see it.
        let user = &msgs[tool_pos + 1];
        assert_eq!(user["role"], "user");
        let parts = user["content"].as_array().unwrap();
        assert_eq!(parts[0]["type"], "image_url");
        assert_eq!(parts[0]["image_url"]["url"], "data:image/png;base64,AAAA");
    }

    #[test]
    fn finish_then_usage_then_done_reports_the_usage() {
        // Regression (batch 4a): canonical OpenAI include_usage
        // streams send the finish_reason chunk first, then a usage
        // chunk with `choices: []`, then [DONE]. Finishing on
        // finish_reason dropped the usage chunk, so message_delta
        // carried an estimated output count and no input at all.
        let mut state = AnthropicStreamState::new("m");
        let mut all = Vec::new();
        all.extend(openai_chunk_to_anthropic_events(
            &json!({"choices": [{"delta": {"content": "hello world"}, "finish_reason": null}]})
                .to_string(),
            &mut state,
        ));
        let finish = openai_chunk_to_anthropic_events(
            &json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}).to_string(),
            &mut state,
        );
        assert!(
            !finish.iter().any(|e| e.contains("message_delta")),
            "terminal events must wait for the trailing usage chunk: {finish:?}"
        );
        assert!(
            !finish.iter().any(|e| e.contains("message_stop")),
            "{finish:?}"
        );
        all.extend(finish);
        all.extend(openai_chunk_to_anthropic_events(
            &json!({
                "choices": [],
                "usage": {
                    "prompt_tokens": 11,
                    "completion_tokens": 7,
                    "prompt_tokens_details": {"cached_tokens": 3},
                    "cache_creation_input_tokens": 2
                }
            })
            .to_string(),
            &mut state,
        ));
        all.extend(openai_chunk_to_anthropic_events("[DONE]", &mut state));
        let delta = all
            .iter()
            .find(|e| e.contains("message_delta"))
            .expect("message_delta");
        assert!(delta.contains("\"input_tokens\":11"), "{delta}");
        assert!(delta.contains("\"output_tokens\":7"), "{delta}");
        assert!(delta.contains("\"cache_read_input_tokens\":3"), "{delta}");
        assert!(
            delta.contains("\"cache_creation_input_tokens\":2"),
            "{delta}"
        );
        assert_eq!(
            all.iter().filter(|e| e.contains("message_delta")).count(),
            1,
            "exactly one terminal delta: {all:?}"
        );
        assert_eq!(
            all.iter().filter(|e| e.contains("message_stop")).count(),
            1,
            "{all:?}"
        );
        // The open text block is stopped before the terminal events.
        let block_stop = all
            .iter()
            .position(|e| e.contains("content_block_stop"))
            .expect("content_block_stop");
        let delta_pos = all
            .iter()
            .position(|e| e.contains("message_delta"))
            .unwrap();
        assert!(block_stop < delta_pos, "{all:?}");
    }

    #[test]
    fn error_with_open_text_block_closes_the_block_first() {
        // Regression (batch 4a): a mid-stream error emitted
        // error + message_stop with the text block still open, which
        // strict Anthropic clients reject as a malformed stream.
        let mut state = AnthropicStreamState::new("m");
        openai_chunk_to_anthropic_events(
            &json!({"choices": [{"delta": {"content": "partial"}, "finish_reason": null}]})
                .to_string(),
            &mut state,
        );
        let evs = anthropic_stream_error_events(&mut state, "upstream exploded");
        let block_stop = evs
            .iter()
            .position(|e| e.contains("content_block_stop"))
            .expect("open block must be stopped before the error");
        let error = evs
            .iter()
            .position(|e| e.contains("\"error\""))
            .expect("error event");
        let stop = evs
            .iter()
            .position(|e| e.contains("message_stop"))
            .expect("message_stop");
        assert!(block_stop < error && error < stop, "{evs:?}");
    }

    #[test]
    fn stream_end_flushes_deferred_finish_with_best_known_usage() {
        // No usage chunk and no [DONE]: the pump's stream-end flush
        // still terminates the message (estimated output, no
        // fabricated input), exactly once.
        let mut state = AnthropicStreamState::new("m");
        openai_chunk_to_anthropic_events(
            &json!({"choices": [{"delta": {"content": "hello world"}, "finish_reason": null}]})
                .to_string(),
            &mut state,
        );
        openai_chunk_to_anthropic_events(
            &json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}).to_string(),
            &mut state,
        );
        let evs = anthropic_stream_finish_events(&mut state);
        let delta = evs
            .iter()
            .find(|e| e.contains("message_delta"))
            .expect("message_delta");
        assert!(delta.contains("\"output_tokens\":2"), "{delta}");
        assert!(!delta.contains("input_tokens"), "{delta}");
        assert!(evs.iter().any(|e| e.contains("message_stop")), "{evs:?}");
        assert!(
            anthropic_stream_finish_events(&mut state).is_empty(),
            "flush is idempotent after termination"
        );
        assert!(
            anthropic_stream_error_events(&mut state, "late error").is_empty(),
            "no error event after the message already stopped"
        );
    }

    #[test]
    fn streaming_error_payload_surfaces_as_error_event() {
        let mut state = AnthropicStreamState::new("m");
        let chunk =
            json!({"error": {"message": "upstream exploded", "type": "api_error"}}).to_string();
        let evs = openai_chunk_to_anthropic_events(&chunk, &mut state);
        assert!(state.errored);
        assert!(evs.iter().any(|e| e.contains("message_start")), "{evs:?}");
        assert!(
            evs.iter()
                .any(|e| e.contains("\"error\"") && e.contains("upstream exploded")),
            "{evs:?}"
        );
        assert!(evs.iter().any(|e| e.contains("message_stop")), "{evs:?}");
    }
}
