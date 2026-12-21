//! OpenAI -> Ollama translation for *upstream* providers that
//! speak Ollama's native `/api/chat` protocol.
//!
//! Near-isomorphic with the canonical body: roles pass through,
//! tool calls carry argument objects, and streaming is NDJSON
//! (one JSON object per line, `done: true` terminal) instead of
//! SSE. `stream` is explicit in both directions — Ollama
//! streams by default, so a non-streaming request must say
//! `stream: false` on the wire.
//!
//! Conversion failures are loud, mirroring the Anthropic
//! converter: content Ollama shape cannot express (an http
//! image URL — Ollama `images` carries raw base64 — audio/file
//! parts, a required/named `tool_choice` Ollama has no spelling
//! for) returns `Err`, and the transport treats that as
//! not-contacted so a combo can fail over.

use std::collections::HashMap;

use serde_json::{json, Value};

use crate::anthropic::{
    reasoning_text, MAX_TOOL_CALLS_PER_STREAM, MAX_TOOL_ID_BYTES, MAX_TOOL_NAME_BYTES,
};
use crate::common::{
    content_text, explicit_reasoning_effort, history_tool_input, now_unix_seconds, openai_chunk,
    openai_chunk_finish_locked, openai_error_payload, openai_error_payload_typed,
    openai_usage_chunk, parse_data_uri, reject_inexpressible, stated_token, stop_sequences,
    synthesized_id, validate_canonical_tool_choice, StatedToken,
};

/// Convert an OpenAI chat-completions request to an Ollama
/// `/api/chat` request body, with client `keep_alive` and
/// resource-shaping `options` stripped (the safe default;
/// see [`openai_to_ollama_request_with_client_options`]).
pub fn openai_to_ollama_request(openai: &Value) -> Result<Value, String> {
    openai_to_ollama_request_with_client_options(openai, false)
}

/// [`openai_to_ollama_request`] with the operator's
/// `allow_ollama_client_options` decision. `stream` is
/// always present (explicit both ways); the transport
/// overwrites it with the request's actual streaming mode.
///
/// Client control boundary (wave 31 M7): `keep_alive` pins a
/// model in VRAM (`-1` forever) and resource `options`
/// (`num_ctx`, `num_gpu`, `num_thread`, `use_mlock`, …)
/// resize allocation on the operator's host, so both are
/// stripped unless the operator allowed them for this
/// provider. Benign sampling options (temperature, top_k,
/// seed, penalties, …) always pass; mapped OpenAI sampling
/// fields win over the client's `options` either way.
pub fn openai_to_ollama_request_with_client_options(
    openai: &Value,
    allow_client_options: bool,
) -> Result<Value, String> {
    reject_inexpressible(openai, "Ollama")?;
    validate_canonical_tool_choice(openai)?;
    let model = openai
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default();

    let mut messages: Vec<Value> = Vec::new();
    // Tool-call id -> function name, for `tool_name` on results
    // whose canonical message does not name the function.
    let mut tool_names: HashMap<String, String> = HashMap::new();
    if let Some(msgs) = openai.get("messages").and_then(Value::as_array) {
        for msg in msgs {
            let role = msg.get("role").and_then(Value::as_str).unwrap_or("user");
            match role {
                "system" | "developer" => {
                    let text = text_content(msg.get("content"), "system")?;
                    if !text.is_empty() {
                        messages.push(json!({"role": "system", "content": text}));
                    }
                }
                "user" => {
                    messages.push(user_message(msg.get("content"))?);
                }
                "assistant" => {
                    if let Some(message) = assistant_message(msg, &mut tool_names)? {
                        messages.push(message);
                    }
                }
                "tool" | "function" => {
                    messages.push(tool_message(msg, role, &tool_names)?);
                }
                other => {
                    return Err(format!(
                        "message role `{other}` cannot be expressed in Ollama shape"
                    ));
                }
            }
        }
    }
    if messages.is_empty() {
        return Err("request has no messages that can be expressed in Ollama shape".to_string());
    }

    let stream = openai
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut req = json!({"model": model, "messages": messages, "stream": stream});

    // `tool_choice: none` is expressed by omitting the tools;
    // required/named choices have no Ollama spelling.
    let choice = openai.get("tool_choice");
    let omit_tools = choice.and_then(Value::as_str) == Some("none");
    let tools = ollama_tools(openai)?;
    let has_tools = tools.is_some() && !omit_tools;
    if openai.get("parallel_tool_calls").and_then(Value::as_bool) == Some(false) && has_tools {
        return Err("`parallel_tool_calls: false` cannot be expressed in Ollama shape".to_string());
    }
    match choice {
        None => {}
        Some(Value::String(s)) => match s.as_str() {
            "auto" | "none" => {}
            "required" | "any" => {
                return Err(
                    "`tool_choice: required` cannot be expressed in Ollama shape".to_string(),
                );
            }
            other => {
                return Err(format!(
                    "`tool_choice: {other}` cannot be expressed in Ollama shape"
                ));
            }
        },
        Some(choice) => match choice.get("type").and_then(Value::as_str) {
            // Object spellings of the string choices: auto/none
            // are expressible, required is not.
            Some("auto" | "none") => {}
            Some("required" | "any") => {
                return Err(
                    "`tool_choice: required` cannot be expressed in Ollama shape".to_string(),
                );
            }
            _ => {
                return Err("named `tool_choice` cannot be expressed in Ollama shape".to_string());
            }
        },
    }
    if has_tools {
        req["tools"] = tools.unwrap();
    }

    let options = ollama_options(openai, allow_client_options)?;
    if !options.as_object().is_some_and(|o| o.is_empty()) {
        req["options"] = options;
    }
    // `keep_alive` is operator territory (VRAM pinning):
    // stripped unless allowed, in which case it validates
    // as before.
    if allow_client_options {
        if let Some(keep_alive) = openai.get("keep_alive") {
            if keep_alive.is_string() || keep_alive.is_number() {
                req["keep_alive"] = keep_alive.clone();
            } else if !keep_alive.is_null() {
                return Err("`keep_alive` cannot be expressed in Ollama shape".to_string());
            }
        }
    }
    if let Some(format) = openai.get("response_format") {
        match format.get("type").and_then(Value::as_str) {
            Some("text") => {}
            None if format.is_object() || format.is_null() => {}
            None => {
                return Err(
                    "`response_format` must be an object; a non-object `response_format` \
                     cannot be expressed in Ollama shape"
                        .to_string(),
                );
            }
            Some("json_object") => {
                req["format"] = json!("json");
            }
            Some("json_schema") => {
                let schema = format
                    .get("json_schema")
                    .and_then(|j| j.get("schema"))
                    .filter(|s| s.is_object())
                    .ok_or_else(|| {
                        "`response_format: json_schema` without a schema object cannot \
                         be expressed in Ollama shape"
                            .to_string()
                    })?;
                req["format"] = schema.clone();
            }
            Some(other) => {
                return Err(format!(
                    "`response_format: {other}` cannot be expressed in Ollama shape"
                ));
            }
        }
    }
    // Thinking is only ever asked for explicitly: an explicit
    // `reasoning_effort` maps to `think`, a client-sent `think`
    // passes in either native spelling (boolean, or a level
    // string on models that support levels, e.g. gpt-oss), and
    // nothing is synthesized unprompted (several Ollama models
    // reject `think` outright). An unknown level or a
    // wrong-typed `think` is loud, like an unknown effort.
    if let Some(effort) = explicit_reasoning_effort(openai) {
        if effort == "none" {
            req["think"] = json!(false);
        } else if crate::common::effort_to_budget(&effort).is_some() {
            req["think"] = json!(true);
        } else {
            return Err(format!(
                "`reasoning_effort: {effort}` cannot be expressed in Ollama shape"
            ));
        }
    } else if let Some(think) = openai.get("think").filter(|v| !v.is_null()) {
        match think {
            Value::Bool(think) => req["think"] = json!(think),
            Value::String(level) => {
                let level = level.trim().to_ascii_lowercase();
                if matches!(level.as_str(), "low" | "medium" | "high" | "max") {
                    req["think"] = json!(level);
                } else {
                    return Err(format!(
                        "`think: {level}` cannot be expressed in Ollama shape"
                    ));
                }
            }
            _ => {
                return Err(
                    "`think` must be a boolean or a level string; it cannot be expressed in Ollama shape"
                        .to_string(),
                );
            }
        }
    }
    Ok(req)
}

/// Text-only canonical content, loud on media parts.
fn text_content(content: Option<&Value>, what: &str) -> Result<String, String> {
    content_text(content).ok_or_else(|| {
        format!("{what} content with non-text parts cannot be expressed in Ollama shape")
    })
}

/// Canonical user content -> Ollama message. Images ride as
/// raw base64 in `images`; an http URL would need a fetch this
/// translator does not do.
fn user_message(content: Option<&Value>) -> Result<Value, String> {
    match content {
        Some(Value::String(s)) => Ok(json!({"role": "user", "content": s})),
        Some(Value::Array(parts)) => {
            let mut texts: Vec<String> = Vec::new();
            let mut images: Vec<Value> = Vec::new();
            for part in parts {
                let kind = part.get("type").and_then(Value::as_str).unwrap_or("");
                match kind {
                    "text" | "input_text" | "output_text" => {
                        if let Some(t) = part.get("text").and_then(Value::as_str) {
                            if !t.is_empty() {
                                texts.push(t.to_string());
                            }
                        }
                    }
                    "refusal" => {
                        if let Some(t) = part.get("refusal").and_then(Value::as_str) {
                            if !t.is_empty() {
                                texts.push(t.to_string());
                            }
                        }
                    }
                    "image_url" => {
                        let url = part
                            .get("image_url")
                            .and_then(|i| i.get("url"))
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        images.push(json!(image_base64(url, "image_url")?));
                    }
                    "input_image" => {
                        if part
                            .get("file_id")
                            .and_then(Value::as_str)
                            .is_some_and(|id| !id.is_empty())
                        {
                            return Err("input_image `file_id` cannot be expressed in \
                                 Ollama shape (images carry raw base64)"
                                .to_string());
                        }
                        let url = part
                            .get("image_url")
                            .and_then(|u| {
                                u.as_str().or_else(|| u.get("url").and_then(Value::as_str))
                            })
                            .unwrap_or_default();
                        images.push(json!(image_base64(url, "input_image")?));
                    }
                    other => {
                        return Err(format!(
                            "content part of type `{other}` cannot be expressed \
                             in Ollama shape"
                        ));
                    }
                }
            }
            let mut message = json!({"role": "user", "content": texts.join("\n")});
            if !images.is_empty() {
                message["images"] = json!(images);
            }
            Ok(message)
        }
        _ => Ok(json!({"role": "user", "content": ""})),
    }
}

fn image_base64(url: &str, what: &str) -> Result<String, String> {
    match parse_data_uri(url) {
        Some((_mime, data)) => Ok(data),
        None if url.starts_with("http://") || url.starts_with("https://") => Err(format!(
            "{what} part with an http(s) URL cannot be expressed in Ollama shape \
             (images carry raw base64 from a data URI)"
        )),
        None => Err(format!(
            "{what} part without a usable data URI cannot be expressed in Ollama shape"
        )),
    }
}

/// Canonical assistant message -> Ollama message, or `None`
/// for an empty turn.
fn assistant_message(
    msg: &Value,
    tool_names: &mut HashMap<String, String>,
) -> Result<Option<Value>, String> {
    let text = text_content(msg.get("content"), "assistant")?;
    let mut message = json!({"role": "assistant", "content": text});
    if let Some(thinking) = reasoning_text(msg).filter(|t| !t.is_empty()) {
        message["thinking"] = json!(thinking);
    }
    let mut tool_calls: Vec<Value> = Vec::new();
    if let Some(calls) = msg.get("tool_calls").and_then(Value::as_array) {
        for call in calls {
            let kind = call
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("function");
            if kind != "function" {
                return Err(format!(
                    "tool call of type `{kind}` cannot be expressed in Ollama shape"
                ));
            }
            let function = call.get("function").cloned().unwrap_or(json!({}));
            let name = function
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if name.is_empty() {
                return Err(
                    "tool call without a function name cannot be expressed in Ollama shape"
                        .to_string(),
                );
            }
            if let Some(id) = call
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                tool_names.insert(id.to_string(), name.to_string());
            }
            tool_calls.push(json!({"function": {
                "name": name,
                "arguments": history_tool_input(function.get("arguments"))
            }}));
        }
    }
    if let Some(call) = msg.get("function_call") {
        let name = call.get("name").and_then(Value::as_str).unwrap_or_default();
        if !name.is_empty() {
            tool_calls.push(json!({"function": {
                "name": name,
                "arguments": history_tool_input(call.get("arguments"))
            }}));
        }
    }
    if !tool_calls.is_empty() {
        message["tool_calls"] = json!(tool_calls);
    }
    let empty =
        text.is_empty() && message.get("thinking").is_none() && message.get("tool_calls").is_none();
    if empty {
        Ok(None)
    } else {
        Ok(Some(message))
    }
}

/// Canonical tool/function result -> Ollama `tool` message.
/// `tool_name` comes from the message's own name or the call it
/// answers; unknown is omitted (Ollama tolerates its absence,
/// unlike Gemini).
fn tool_message(
    msg: &Value,
    role: &str,
    tool_names: &HashMap<String, String>,
) -> Result<Value, String> {
    let mut text = text_content(msg.get("content"), "tool result")?;
    let is_error = msg.get("_vibe_is_error").and_then(Value::as_bool) == Some(true)
        || msg.get("is_error").and_then(Value::as_bool) == Some(true);
    if is_error && !text.starts_with("[tool error]") {
        text = if text.is_empty() {
            "[tool error]".to_string()
        } else {
            format!("[tool error] {text}")
        };
    }
    let mut message = json!({"role": "tool", "content": text});
    let name = msg
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            if role == "function" {
                None
            } else {
                msg.get("tool_call_id")
                    .and_then(Value::as_str)
                    .and_then(|id| tool_names.get(id).cloned())
            }
        });
    if let Some(name) = name {
        message["tool_name"] = json!(name);
    }
    Ok(message)
}

/// OpenAI tools -> Ollama tools: the same function shape minus
/// `strict` / `cache_control` / `_vibe_*`, which Ollama does
/// not know.
fn ollama_tools(openai: &Value) -> Result<Option<Value>, String> {
    let Some(tools) = openai.get("tools").and_then(Value::as_array) else {
        return Ok(None);
    };
    let mut out = Vec::new();
    for tool in tools {
        let kind = tool
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("function");
        if kind != "function" {
            return Err(format!(
                "tool of type `{kind}` cannot be expressed in Ollama shape"
            ));
        }
        let function = tool.get("function").cloned().unwrap_or(json!({}));
        let name = function
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if name.is_empty() {
            return Err("tool without a function name cannot be expressed in Ollama shape".into());
        }
        if out.iter().any(|t: &Value| {
            t.get("function")
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
                == Some(name)
        }) {
            return Err(format!(
                "duplicate tool name `{name}` cannot be expressed in Ollama shape"
            ));
        }
        let mut clean = json!({"name": name});
        if let Some(description) = function.get("description").and_then(Value::as_str) {
            if !description.is_empty() {
                clean["description"] = json!(description);
            }
        }
        if let Some(parameters) = function.get("parameters") {
            if !parameters.is_null() {
                if !parameters.is_object() {
                    return Err(format!(
                        "tool `{name}`: parameter schema must be a JSON object \
                         in Ollama shape"
                    ));
                }
                clean["parameters"] = parameters.clone();
            }
        }
        out.push(json!({"type": "function", "function": clean}));
    }
    if out.is_empty() {
        Ok(None)
    } else {
        Ok(Some(json!(out)))
    }
}

/// Client `options` keys that only shape sampling, never
/// host resources. Everything else (`num_ctx`, `num_gpu`,
/// `main_gpu`, `num_thread`, `num_batch`, `num_keep`,
/// `num_predict`, `numa`, `low_vram`, `f16_kv`, `use_mmap`,
/// `use_mlock`, `embedding_only`, rope scaling, …) is
/// stripped unless the operator allowed client options for
/// the provider. An allowlist, so a future Ollama resource
/// knob is stripped by default too.
const BENIGN_OLLAMA_OPTIONS: &[&str] = &[
    "temperature",
    "top_p",
    "top_k",
    "min_p",
    "typical_p",
    "tfs_z",
    "repeat_penalty",
    "repeat_last_n",
    "presence_penalty",
    "frequency_penalty",
    "seed",
    "stop",
    "mirostat",
    "mirostat_tau",
    "mirostat_eta",
    "penalize_newline",
];

/// Ollama `options`: a client-sent `options` object passes
/// loosely validated (scalar/array values only), filtered to
/// [`BENIGN_OLLAMA_OPTIONS`] unless the operator allowed
/// client options wholesale; the mapped OpenAI sampling
/// fields win over it either way.
fn ollama_options(openai: &Value, allow_client_options: bool) -> Result<Value, String> {
    let mut options = json!({});
    if let Some(client) = openai.get("options") {
        let Some(client) = client.as_object() else {
            return Err("`options` cannot be expressed in Ollama shape".to_string());
        };
        for (key, value) in client {
            if key.starts_with("_vibe_") {
                continue;
            }
            // Malformed values reject even when the key itself
            // would be stripped: a nested object is a client
            // bug, not a knob to silently drop.
            if value.is_object() {
                return Err(format!(
                    "`options.{key}` cannot be expressed in Ollama shape"
                ));
            }
            if !allow_client_options && !BENIGN_OLLAMA_OPTIONS.contains(&key.as_str()) {
                continue;
            }
            options[key] = value.clone();
        }
    }
    if let Some(v) = openai.get("temperature").and_then(Value::as_f64) {
        options["temperature"] = json!(v);
    }
    if let Some(v) = openai.get("top_p").and_then(Value::as_f64) {
        options["top_p"] = json!(v);
    }
    if let Some(v) = openai.get("top_k").and_then(Value::as_u64) {
        options["top_k"] = json!(v);
    }
    if let Some(seed) = openai.get("seed") {
        if seed.is_number() {
            options["seed"] = seed.clone();
        }
    }
    let stops = stop_sequences(openai, "Ollama")?;
    if !stops.is_empty() {
        options["stop"] = json!(stops);
    }
    if let Some(v) = openai.get("presence_penalty").and_then(Value::as_f64) {
        options["presence_penalty"] = json!(v);
    }
    if let Some(v) = openai.get("frequency_penalty").and_then(Value::as_f64) {
        options["frequency_penalty"] = json!(v);
    }
    let max_tokens = openai
        .get("max_tokens")
        .and_then(Value::as_u64)
        .or_else(|| openai.get("max_completion_tokens").and_then(Value::as_u64));
    if max_tokens == Some(0) {
        return Err("`max_tokens: 0` cannot be expressed in Ollama shape".to_string());
    }
    if let Some(v) = max_tokens {
        options["num_predict"] = json!(v);
    }
    Ok(options)
}

fn tool_call_value(call: &Value, index: usize) -> Value {
    let function = call.get("function").cloned().unwrap_or(json!({}));
    let id = call
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("call_{index}"));
    let name = function
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let arguments = match function.get("arguments") {
        Some(Value::String(s)) => s.clone(),
        Some(other) => serde_json::to_string(other).unwrap_or_else(|_| "{}".into()),
        None => "{}".to_string(),
    };
    json!({
        "id": id,
        "type": "function",
        "function": {"name": name, "arguments": arguments}
    })
}

/// OpenAI usage from Ollama's counts, when reported at
/// all (wave 79 audit): absent states nothing, partial
/// states only its side, an unreadable spelling rides
/// its canonical field verbatim.
fn usage_from_counts(body: &Value) -> Option<Value> {
    let prompt = stated_token(body.get("prompt_eval_count"));
    let completion = stated_token(body.get("eval_count"));
    let mut usage = json!({});
    match &prompt {
        StatedToken::Readable(count) => usage["prompt_tokens"] = json!(count),
        StatedToken::Unreadable(value) => usage["prompt_tokens"] = value.clone(),
        StatedToken::Absent => {}
    }
    match &completion {
        StatedToken::Readable(count) => usage["completion_tokens"] = json!(count),
        StatedToken::Unreadable(value) => usage["completion_tokens"] = value.clone(),
        StatedToken::Absent => {}
    }
    if let (StatedToken::Readable(prompt), StatedToken::Readable(completion)) =
        (&prompt, &completion)
    {
        usage["total_tokens"] = json!(prompt.saturating_add(*completion));
    }
    if usage.as_object().is_some_and(|obj| obj.is_empty()) {
        None
    } else {
        Some(usage)
    }
}

/// Convert an Ollama `/api/chat` JSON response to OpenAI
/// chat-completions shape.
pub fn ollama_to_openai_response(ollama: &Value, model: &str) -> Value {
    let message_src = ollama.get("message").cloned().unwrap_or(json!({}));
    let text = message_src
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let tool_calls: Vec<Value> = message_src
        .get("tool_calls")
        .and_then(Value::as_array)
        .map(|calls| {
            calls
                .iter()
                .enumerate()
                .map(|(index, call)| tool_call_value(call, index))
                .collect()
        })
        .unwrap_or_default();
    // Wave 57 batch B: `stop` beside a named tool call is a
    // tool-call finish; a nameless call and a length finish
    // never promote. Promotion is allowlisted to `stop`
    // alone (wave 58 audit): the catch-all promoted
    // `load`/`unload`, an absent reason, and any unknown
    // label beside a named call.
    let has_named_tool_call = tool_calls.iter().any(|call| {
        call.get("function")
            .and_then(|f| f.get("name"))
            .and_then(Value::as_str)
            .is_some_and(|name| !name.trim().is_empty())
    });
    // Trimmed (wave 73 audit): a padded `" length "` is
    // the truncation it states; blank states nothing.
    let done_reason = ollama
        .get("done_reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let finish_reason = match done_reason {
        Some("length") => "length",
        Some("stop") if has_named_tool_call => "tool_calls",
        _ => "stop",
    };
    let mut message = json!({"role": "assistant"});
    if text.is_empty() && !tool_calls.is_empty() {
        message["content"] = Value::Null;
    } else {
        message["content"] = json!(text);
    }
    if let Some(thinking) = message_src
        .get("thinking")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        message["reasoning_content"] = json!(thinking);
    }
    if !tool_calls.is_empty() {
        message["tool_calls"] = json!(tool_calls);
    }
    let mut choice = json!({"index": 0, "message": message, "finish_reason": finish_reason});
    // Wave 59 audit: lock a non-allowlisted `stop` against
    // the generic normalizer.
    if finish_reason == "stop" && done_reason != Some("stop") {
        choice[crate::finish::FINISH_LOCKED_MARKER] = json!(true);
    }
    let mut response = json!({
        "id": synthesized_id(),
        "object": "chat.completion",
        "model": model,
        "created": now_unix_seconds(),
        "choices": [choice]
    });
    if let Some(usage) = usage_from_counts(ollama) {
        response["usage"] = usage;
    }
    response
}

/// State for converting an Ollama NDJSON stream into OpenAI
/// chunks. Each line is a partial message; `done: true` is
/// terminal and carries the usage counts.
#[derive(Debug, Default)]
pub struct OllamaToOpenAiStream {
    pub id: String,
    pub model: String,
    started: bool,
    finished: bool,
    saw_tool_call: bool,
    next_tool_index: usize,
    finish_reason: Option<String>,
    usage: Option<Value>,
}

impl OllamaToOpenAiStream {
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            id: synthesized_id(),
            model: model.into(),
            ..Default::default()
        }
    }

    fn chunk(&self, delta: Value, finish_reason: Option<&str>) -> String {
        openai_chunk(&self.id, &self.model, delta, finish_reason)
    }

    fn terminal_chunks(&mut self) -> Vec<String> {
        // Allowlisted like the non-streaming map (wave 58
        // audit): only `stop` beside a named call promotes.
        let reason = match self.finish_reason.as_deref() {
            Some("length") => "length",
            Some("stop") if self.saw_tool_call => "tool_calls",
            _ => "stop",
        };
        // Wave 59 audit: lock a non-allowlisted `stop`.
        let terminal = if reason == "stop" && self.finish_reason.as_deref() != Some("stop") {
            openai_chunk_finish_locked(&self.id, &self.model, json!({}), Some(reason))
        } else {
            self.chunk(json!({}), Some(reason))
        };
        let mut out = vec![terminal];
        if let Some(usage) = self.usage.take() {
            out.push(openai_usage_chunk(&self.id, &self.model, usage));
        }
        out
    }

    /// Usage chunk first, then the error payload (wave 78
    /// audit): known counts must not vanish on an error or
    /// truncation terminal.
    fn error_chunks(&mut self, error_payload: String) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(usage) = self.usage.take() {
            out.push(openai_usage_chunk(&self.id, &self.model, usage));
        }
        out.push(error_payload);
        out
    }

    /// The upstream closed without `done: true`: the stream
    /// is truncated, so this emits an error payload — never a
    /// fabricated `finish_reason: "stop"` over a partial
    /// answer (wave 31 M2) — with any known counts before it
    /// (wave 78 audit). Idempotent; a stream that already
    /// terminated (`done: true`/error) emits nothing.
    pub fn finish(&mut self) -> Vec<String> {
        if self.finished {
            return Vec::new();
        }
        self.finished = true;
        self.error_chunks(openai_error_payload(
            "upstream Ollama stream truncated: connection closed without done:true",
            "api_error",
        ))
    }

    /// Terminal chunks for a truncated EOF, mirroring the
    /// Anthropic converter's `finish_truncated`: known
    /// counts survive beside the truncation error.
    pub fn finish_truncated(&mut self) -> Vec<String> {
        self.finish()
    }

    /// Convert one NDJSON line into zero or more OpenAI chunk
    /// JSON strings. The terminal `[DONE]` token is emitted by
    /// the caller after `done: true`. Once terminated, later
    /// lines are not forwarded.
    pub fn push(&mut self, line: &str) -> Vec<String> {
        let mut out = Vec::new();
        if self.finished {
            return out;
        }
        let chunk: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => return out,
        };
        // Capture counts before the error branch: same-line
        // counts beside an error are known usage (wave 78
        // audit). The shared predicate aligns the shapes:
        // an error object fails, a blank-string error beside
        // content succeeds (the non-stream rule).
        if let Some(usage) = usage_from_counts(&chunk) {
            self.usage = Some(usage);
        }
        if vibe_router_core::body_has_top_level_error(&chunk) {
            self.finished = true;
            let error = chunk.get("error").cloned().unwrap_or_else(|| json!({}));
            out.extend(self.error_chunks(openai_error_payload_typed(&error, "api_error")));
            return out;
        }
        let message = chunk.get("message").cloned().unwrap_or(json!({}));
        let mut delta = json!({});
        if let Some(text) = message
            .get("content")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            delta["content"] = json!(text);
        }
        if let Some(thinking) = message
            .get("thinking")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            delta["reasoning_content"] = json!(thinking);
        }
        if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
            let mut tool_deltas = Vec::new();
            for call in calls {
                let function = call.get("function").cloned().unwrap_or(json!({}));
                let name = function
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let id = call.get("id").and_then(Value::as_str).unwrap_or_default();
                if name.len() > MAX_TOOL_NAME_BYTES
                    || id.len() > MAX_TOOL_ID_BYTES
                    || self.next_tool_index >= MAX_TOOL_CALLS_PER_STREAM
                {
                    self.finished = true;
                    out.extend(self.error_chunks(openai_error_payload(
                        "upstream exceeded the per-stream tool-call limit",
                        "api_error",
                    )));
                    return out;
                }
                let index = self.next_tool_index;
                self.next_tool_index += 1;
                if !name.trim().is_empty() {
                    self.saw_tool_call = true;
                }
                let mut tool_call = tool_call_value(call, index);
                tool_call["index"] = json!(index);
                tool_deltas.push(tool_call);
            }
            if !tool_deltas.is_empty() {
                delta["tool_calls"] = json!(tool_deltas);
            }
        }
        if !delta.as_object().is_some_and(|o| o.is_empty()) {
            if !self.started {
                self.started = true;
                delta["role"] = json!("assistant");
            }
            out.push(self.chunk(delta, None));
        }
        if chunk.get("done").and_then(Value::as_bool) == Some(true) {
            if let Some(reason) = chunk
                .get("done_reason")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                self.finish_reason = Some(reason.to_string());
            }
            self.finished = true;
            out.extend(self.terminal_chunks());
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(body: Value) -> Value {
        openai_to_ollama_request(&body).unwrap()
    }

    #[test]
    fn request_maps_messages_images_tools_and_options() {
        let out = request(json!({
            "model": "llama3.2",
            "messages": [
                {"role": "system", "content": "be brief"},
                {"role": "user", "content": [
                    {"type": "text", "text": "look"},
                    {"type": "image_url",
                     "image_url": {"url": "data:image/png;base64,AAAA"}}
                ]},
                {"role": "assistant", "content": "",
                 "reasoning_content": "thinking",
                 "tool_calls": [{"id": "c1", "type": "function",
                                 "function": {"name": "f",
                                              "arguments": "{\"x\":1}"}}]},
                {"role": "tool", "tool_call_id": "c1", "content": "ok"},
                {"role": "tool", "tool_call_id": "unknown", "content": "orphan"}
            ],
            "tools": [{"type": "function", "cache_control": {"type": "ephemeral"},
                       "function": {"name": "f", "description": "d",
                                    "strict": true,
                                    "parameters": {"type": "object"}}}],
            "temperature": 0.5, "top_p": 0.9, "top_k": 40, "seed": 7,
            "stop": "END", "presence_penalty": 0.1,
            "frequency_penalty": -0.2, "max_tokens": 128,
            "options": {"num_ctx": 8192, "temperature": 9.9},
            "keep_alive": "5m",
            "response_format": {"type": "json_object"}
        }));
        assert_eq!(out["model"], "llama3.2");
        // Explicit stream:false — Ollama streams by default.
        assert_eq!(out["stream"], false, "{out}");
        let messages = out["messages"].as_array().unwrap();
        assert_eq!(messages[0]["role"], "system");
        assert_eq!(messages[1]["content"], "look");
        assert_eq!(messages[1]["images"], json!(["AAAA"]));
        assert_eq!(messages[2]["thinking"], "thinking");
        assert_eq!(messages[2]["tool_calls"][0]["function"]["name"], "f");
        assert_eq!(
            messages[2]["tool_calls"][0]["function"]["arguments"],
            json!({"x": 1})
        );
        assert_eq!(messages[3]["tool_name"], "f");
        // Unknown tool id: tool_name omitted, not an error.
        assert!(messages[4].get("tool_name").is_none(), "{out}");
        let function = &out["tools"][0]["function"];
        assert!(function.get("strict").is_none(), "{function}");
        assert!(out["tools"][0].get("cache_control").is_none(), "{out}");
        let options = &out["options"];
        assert!(
            options.get("num_ctx").is_none(),
            "resource options stripped by default: {out}"
        );
        assert_eq!(options["temperature"], 0.5, "mapped fields win: {out}");
        assert_eq!(options["top_p"], 0.9);
        assert_eq!(options["top_k"], 40);
        assert_eq!(options["seed"], 7);
        assert_eq!(options["stop"], json!(["END"]));
        assert_eq!(options["presence_penalty"], 0.1);
        assert_eq!(options["frequency_penalty"], -0.2);
        assert_eq!(options["num_predict"], 128);
        assert!(out.get("keep_alive").is_none(), "stripped: {out}");
        // Operator-allowed: keep_alive and resource options pass.
        let allowed = openai_to_ollama_request_with_client_options(
            &json!({
                "model": "m",
                "messages": [{"role": "user", "content": "hi"}],
                "keep_alive": "5m",
                "options": {"num_ctx": 8192, "num_gpu": 10}
            }),
            true,
        )
        .unwrap();
        assert_eq!(allowed["keep_alive"], "5m");
        assert_eq!(allowed["options"]["num_ctx"], 8192);
        assert_eq!(allowed["options"]["num_gpu"], 10);
        assert_eq!(out["format"], "json");
        // No think synthesized unprompted.
        assert!(out.get("think").is_none(), "{out}");
    }

    #[test]
    fn stream_think_and_tool_choice_spellings() {
        let out = request(json!({
            "model": "m", "stream": true,
            "messages": [{"role": "user", "content": "hi"}],
            "reasoning_effort": "none"
        }));
        assert_eq!(out["stream"], true);
        assert_eq!(out["think"], false);

        let out = request(json!({
            "model": "m",
            "messages": [{"role": "user", "content": "hi"}],
            "reasoning_effort": "high",
            "response_format": {"type": "json_schema", "json_schema": {
                "name": "r", "schema": {"type": "object"}}}
        }));
        assert_eq!(out["think"], true);
        assert_eq!(out["format"], json!({"type": "object"}));

        // Wave 47 audit: Ollama's native `think` also takes a
        // level string ("low"/"medium"/"high"/"max" on models
        // that support levels, e.g. gpt-oss); it used to be
        // dropped. An unknown level is loud, like an unknown
        // reasoning_effort.
        let out = request(json!({
            "model": "gpt-oss:20b",
            "messages": [{"role": "user", "content": "hi"}],
            "think": "high"
        }));
        assert_eq!(out["think"], "high", "{out}");
        let bad = json!({
            "model": "m",
            "messages": [{"role": "user", "content": "hi"}],
            "think": "turbo"
        });
        assert!(openai_to_ollama_request(&bad).is_err(), "{bad}");

        // tool_choice none omits the tools entirely.
        let out = request(json!({
            "model": "m",
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [{"type": "function",
                       "function": {"name": "f", "parameters": {"type": "object"}}}],
            "tool_choice": "none"
        }));
        assert!(out.get("tools").is_none(), "{out}");
    }

    #[test]
    fn inexpressible_requests_reject() {
        let user = json!([{"role": "user", "content": "hi"}]);
        let tools = json!([{"type": "function",
                            "function": {"name": "f", "parameters": {"type": "object"}}}]);
        for body in [
            json!({"model": "m", "messages": user, "n": 2}),
            json!({"model": "m", "messages": user, "logit_bias": {"1": 1}}),
            json!({"model": "m", "messages": user, "logprobs": true}),
            // Wrong-typed inexpressible fields reject too.
            json!({"model": "m", "messages": user, "n": "2"}),
            json!({"model": "m", "messages": user, "logprobs": 1}),
            json!({"model": "m", "messages": user, "functions": "f"}),
            json!({"model": "m", "messages": user,
                   "_vibe_anthropic_fields": "x"}),
            json!({"model": "m", "messages": user, "functions": [{"name": "f"}]}),
            json!({"model": "m", "messages": []}),
            json!({"model": "m", "messages": [
                {"role": "user", "content": [
                    {"type": "image_url",
                     "image_url": {"url": "https://example.test/x.png"}}]}]}),
            json!({"model": "m", "messages": [
                {"role": "user", "content": [
                    {"type": "input_audio",
                     "input_audio": {"data": "AAAA", "format": "wav"}}]}]}),
            json!({"model": "m", "messages": [
                {"role": "user", "content": [
                    {"type": "file",
                     "file": {"file_data": "data:application/pdf;base64,AAAA"}}]}]}),
            json!({"model": "m", "messages": user,
                   "tools": [{"type": "web_search_preview"}]}),
            json!({"model": "m", "messages": user, "tools": tools,
                   "tool_choice": "required"}),
            json!({"model": "m", "messages": user, "tools": tools,
                   "tool_choice": {"type": "function", "function": {"name": "f"}}}),
            json!({"model": "m", "messages": user, "tools": tools,
                   "parallel_tool_calls": false}),
            json!({"model": "m", "messages": user, "options": {"bad": {"nested": 1}}}),
            json!({"model": "m", "messages": user, "max_tokens": 0}),
            json!({"model": "m", "messages": user, "reasoning_effort": "turbo"}),
        ] {
            assert!(openai_to_ollama_request(&body).is_err(), "{body}");
        }
    }

    #[test]
    fn padded_native_done_reasons() {
        // Wave 73 audit: padded Ollama labels exact-matched
        // to locked `stop`: `" length "` hid truncation and
        // `" stop "` beside a named call never promoted.
        let truncated = ollama_to_openai_response(
            &json!({"message": {"role": "assistant", "content": "hi"},
                    "done": true, "done_reason": " length "}),
            "m",
        );
        assert_eq!(
            truncated["choices"][0]["finish_reason"], "length",
            "{truncated}"
        );
        let call = ollama_to_openai_response(
            &json!({"message": {"role": "assistant", "content": "",
                                "tool_calls": [{"function": {"name": "f",
                                                             "arguments": {}}}]},
                    "done": true, "done_reason": " stop "}),
            "m",
        );
        assert_eq!(call["choices"][0]["finish_reason"], "tool_calls", "{call}");
        let mut s = OllamaToOpenAiStream::new("m");
        let out = s.push(
            &json!({"message": {"role": "assistant", "content": "hi"},
                    "done": true, "done_reason": " length "})
            .to_string(),
        );
        assert!(
            out.iter()
                .any(|c| c.contains("\"finish_reason\":\"length\"")),
            "{out:?}"
        );
    }

    #[test]
    fn partial_unreadable_usage_never_books_reported_zero() {
        // Wave 79 audit, Ollama twin: one stated count
        // states only its side (the missing side was
        // booked reported 0), and an unreadable spelling
        // rides canonical usage as stated.
        let body = |extra: Value| {
            let mut ollama = json!({
                "message": {"role": "assistant", "content": "hi"},
                "done": true, "done_reason": "stop"
            });
            for (key, value) in extra.as_object().unwrap() {
                ollama[key] = value.clone();
            }
            ollama_to_openai_response(&ollama, "m")
        };
        assert!(body(json!({})).get("usage").is_none());
        let partial = body(json!({"prompt_eval_count": 7}));
        assert_eq!(partial["usage"]["prompt_tokens"], 7, "{partial}");
        assert!(
            partial["usage"].get("completion_tokens").is_none(),
            "{partial}"
        );
        let partial = body(json!({"eval_count": 2}));
        assert_eq!(partial["usage"]["completion_tokens"], 2, "{partial}");
        assert!(partial["usage"].get("prompt_tokens").is_none(), "{partial}");
        let unreadable = body(json!({"prompt_eval_count": 7, "eval_count": "2"}));
        assert_eq!(
            unreadable["usage"]["completion_tokens"], "2",
            "{unreadable}"
        );
        assert!(
            vibe_router_core::read_canonical_usage(&unreadable["usage"]).unreadable,
            "{unreadable}"
        );
    }

    #[test]
    fn response_maps_thinking_tools_and_usage() {
        let out = ollama_to_openai_response(
            &json!({
                "model": "llama3.2",
                "message": {"role": "assistant", "content": "",
                            "thinking": "hmm",
                            "tool_calls": [{"function": {"name": "f",
                                                         "arguments": {"x": 1}}}]},
                "done": true, "done_reason": "stop",
                "prompt_eval_count": 10, "eval_count": 5
            }),
            "m",
        );
        let message = &out["choices"][0]["message"];
        assert_eq!(out["choices"][0]["finish_reason"], "tool_calls");
        assert_eq!(message["content"], Value::Null);
        assert_eq!(message["reasoning_content"], "hmm");
        assert_eq!(message["tool_calls"][0]["id"], "call_0");
        assert_eq!(
            message["tool_calls"][0]["function"]["arguments"],
            "{\"x\":1}"
        );
        assert_eq!(out["usage"]["prompt_tokens"], 10);
        assert_eq!(out["usage"]["completion_tokens"], 5);
        assert_eq!(out["usage"]["total_tokens"], 15);

        // No counts reported: no usage object fabricated.
        let out = ollama_to_openai_response(
            &json!({"message": {"role": "assistant", "content": "hi"},
                    "done": true, "done_reason": "length"}),
            "m",
        );
        assert_eq!(out["choices"][0]["finish_reason"], "length");
        assert!(out.get("usage").is_none(), "{out}");
    }

    #[test]
    fn stop_with_tool_call_promotes_only_when_named() {
        // Wave 57 batch B pin: done_reason `stop` beside a
        // named tool call is already a tool_calls finish (both
        // shapes, see the mapping tests); a nameless call and
        // a length finish never promote.
        let nameless = ollama_to_openai_response(
            &json!({
                "message": {"role": "assistant", "content": "",
                            "tool_calls": [{"function": {"arguments": {}}}]},
                "done": true, "done_reason": "stop"
            }),
            "m",
        );
        assert_eq!(nameless["choices"][0]["finish_reason"], "stop");
        let truncated = ollama_to_openai_response(
            &json!({
                "message": {"role": "assistant", "content": "",
                            "tool_calls": [{"function": {"name": "f",
                                                         "arguments": {}}}]},
                "done": true, "done_reason": "length"
            }),
            "m",
        );
        assert_eq!(truncated["choices"][0]["finish_reason"], "length");
        // Wave 58 audit: promotion is allowlisted to `stop`.
        // `load`/`unload`, an unknown label, and an absent
        // done_reason beside a named call stay `stop`; a
        // whitespace-only name is not complete.
        for done_reason in [Some("load"), Some("unload"), Some("error"), None] {
            let mut body = json!({
                "message": {"role": "assistant", "content": "",
                            "tool_calls": [{"function": {"name": "f",
                                                         "arguments": {}}}]},
                "done": true
            });
            if let Some(reason) = done_reason {
                body["done_reason"] = json!(reason);
            }
            let mut out = ollama_to_openai_response(&body, "m");
            assert_eq!(
                out["choices"][0]["finish_reason"], "stop",
                "{done_reason:?}: {out}"
            );
            // Wave 59 audit: composed pipeline stays `stop`
            // through the generic normalizer, marker stripped.
            assert!(!crate::finish::normalize_tool_finish_reason(&mut out));
            assert_eq!(out["choices"][0]["finish_reason"], "stop");
            assert!(out["choices"][0]
                .get(crate::finish::FINISH_LOCKED_MARKER)
                .is_none());
        }
        let blank = ollama_to_openai_response(
            &json!({
                "message": {"role": "assistant", "content": "",
                            "tool_calls": [{"function": {"name": "  ",
                                                         "arguments": {}}}]},
                "done": true, "done_reason": "stop"
            }),
            "m",
        );
        assert_eq!(blank["choices"][0]["finish_reason"], "stop");

        let mut s = OllamaToOpenAiStream::new("m");
        let out = s.push(
            &json!({
                "message": {"role": "assistant", "content": "",
                            "tool_calls": [{"function": {"arguments": {}}}]},
                "done": true, "done_reason": "stop"
            })
            .to_string(),
        );
        assert!(
            out.iter().any(|c| c.contains("\"finish_reason\":\"stop\"")),
            "{out:?}"
        );
        // Streaming allowlist (wave 58): `load` beside a
        // named call does not promote.
        let mut s = OllamaToOpenAiStream::new("m");
        let out = s.push(
            &json!({
                "message": {"role": "assistant", "content": "",
                            "tool_calls": [{"function": {"name": "f",
                                                         "arguments": {}}}]},
                "done": true, "done_reason": "load"
            })
            .to_string(),
        );
        assert!(
            out.iter().any(|c| c.contains("\"finish_reason\":\"stop\"")),
            "{out:?}"
        );
        assert!(
            !out.iter()
                .any(|c| c.contains("\"finish_reason\":\"tool_calls\"")),
            "{out:?}"
        );
    }

    #[test]
    fn stream_eof_without_done_is_truncation_error() {
        // Wave 31 M2: EOF without done:true must not fake stop.
        let mut s = OllamaToOpenAiStream::new("m");
        s.push(&json!({"message": {"content": "hi"}, "done": false}).to_string());
        let tail = s.finish();
        assert!(
            tail.iter().all(|c| !c.contains("finish_reason")),
            "no fake finish: {tail:?}"
        );
        assert!(
            tail.iter()
                .any(|c| c.contains("\"error\"") && c.contains("truncated")),
            "truncation error expected: {tail:?}"
        );
    }

    #[test]
    fn client_keep_alive_and_dangerous_options_are_stripped() {
        // Wave 31 M7: keep_alive / resource options are the
        // operator's, not the inference client's; benign sampling
        // options still pass.
        let out = request(json!({
            "model": "m",
            "messages": [{"role": "user", "content": "hi"}],
            "keep_alive": -1,
            "options": {
                "num_ctx": 1048576, "num_gpu": 999, "num_thread": 64,
                "num_batch": 8192, "use_mlock": true, "numa": true,
                "temperature": 0.7, "top_k": 20, "seed": 3
            }
        }));
        assert!(out.get("keep_alive").is_none(), "{out}");
        let options = &out["options"];
        for key in [
            "num_ctx",
            "num_gpu",
            "num_thread",
            "num_batch",
            "use_mlock",
            "numa",
        ] {
            assert!(options.get(key).is_none(), "{key} stripped: {out}");
        }
        assert_eq!(options["temperature"], 0.7);
        assert_eq!(options["top_k"], 20);
        assert_eq!(options["seed"], 3);
    }

    #[test]
    fn wave78_error_object_blank_and_usage_preservation() {
        // Error OBJECT (not just string) is an error; known
        // counts ride before it, same-line counts included.
        let mut s = OllamaToOpenAiStream::new("m");
        s.push(
            &json!({"message": {"content": "hi"}, "done": false,
                    "prompt_eval_count": 10, "eval_count": 3})
            .to_string(),
        );
        let out = s.push(
            &json!({"error": {"message": "boom", "code": 503},
                    "prompt_eval_count": 10, "eval_count": 4})
            .to_string(),
        );
        assert_eq!(out.len(), 2, "usage + error: {out:?}");
        assert!(out[0].contains("\"prompt_tokens\":10"), "{out:?}");
        assert!(out[0].contains("\"completion_tokens\":4"), "{out:?}");
        let err: Value = serde_json::from_str(&out[1]).unwrap();
        assert_eq!(err["error"]["message"], "boom", "{err}");
        assert_eq!(err["error"]["code"], 503, "{err}");

        // Blank-string error beside content succeeds (the
        // non-stream predicate's rule).
        let mut s = OllamaToOpenAiStream::new("m");
        let out = s.push(
            &json!({"error": "  ",
                    "message": {"content": "hi"}, "done": true,
                    "done_reason": "stop",
                    "prompt_eval_count": 3, "eval_count": 2})
            .to_string(),
        );
        assert!(
            out.iter().any(|c| c.contains("hi")),
            "blank error beside content must convert: {out:?}"
        );
        assert!(!out.iter().any(|c| c.contains("\"error\"")), "{out:?}");

        // Truncation via finish(): counts survive beside
        // the truncation error.
        let mut s = OllamaToOpenAiStream::new("m");
        s.push(
            &json!({"message": {"content": "hi"}, "done": false,
                    "prompt_eval_count": 10, "eval_count": 3})
            .to_string(),
        );
        let tail = s.finish();
        assert_eq!(tail.len(), 2, "usage + truncation: {tail:?}");
        assert!(tail[0].contains("\"prompt_tokens\":10"), "{tail:?}");
        assert!(tail[1].contains("truncated"), "{tail:?}");
    }

    #[test]
    fn stream_deltas_done_and_error() {
        let mut s = OllamaToOpenAiStream::new("m");
        let first = s.push(
            &json!({"message": {"role": "assistant", "content": "Hel",
                                "thinking": "hmm"}, "done": false})
            .to_string(),
        );
        assert_eq!(first.len(), 1);
        let chunk: Value = serde_json::from_str(&first[0]).unwrap();
        assert_eq!(chunk["choices"][0]["delta"]["role"], "assistant");
        assert_eq!(chunk["choices"][0]["delta"]["content"], "Hel");
        assert_eq!(chunk["choices"][0]["delta"]["reasoning_content"], "hmm");

        let second = s.push(
            &json!({"message": {"role": "assistant", "content": "",
                                "tool_calls": [{"function": {"name": "f",
                                                             "arguments": {}}}]},
                    "done": true, "done_reason": "stop",
                    "prompt_eval_count": 3, "eval_count": 2})
            .to_string(),
        );
        assert_eq!(second.len(), 3, "{second:?}");
        let delta: Value = serde_json::from_str(&second[0]).unwrap();
        assert_eq!(delta["choices"][0]["delta"]["tool_calls"][0]["index"], 0);
        let finish: Value = serde_json::from_str(&second[1]).unwrap();
        assert_eq!(finish["choices"][0]["finish_reason"], "tool_calls");
        let usage: Value = serde_json::from_str(&second[2]).unwrap();
        assert_eq!(usage["usage"]["total_tokens"], 5);
        assert!(s.finish().is_empty());
        assert!(s
            .push(&json!({"message": {"content": "late"}, "done": false}).to_string())
            .is_empty());

        // EOF without done is truncation (wave 31 M2):
        // known counts, then one error payload, no
        // fabricated stop (wave 78 audit).
        let mut s = OllamaToOpenAiStream::new("m");
        s.push(
            &json!({"message": {"content": "hi"}, "done": false,
                    "prompt_eval_count": 2})
            .to_string(),
        );
        let tail = s.finish();
        assert_eq!(tail.len(), 2, "{tail:?}");
        assert!(tail[0].contains("\"prompt_tokens\":2"), "{tail:?}");
        assert!(tail[1].contains("truncated"), "{tail:?}");

        let mut s = OllamaToOpenAiStream::new("m");
        let out = s.push(&json!({"error": "model not found"}).to_string());
        assert!(out[0].contains("model not found"), "{out:?}");
        assert!(s.finish().is_empty());
    }
}
