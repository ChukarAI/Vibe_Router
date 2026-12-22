//! OpenAI -> Gemini translation for *upstream* providers that
//! speak Google's native `generateContent` protocol.
//!
//! The routing core always carries an OpenAI-shaped body. When a
//! provider's configured `format` is `gemini`, the transport
//! converts the request to Gemini shape on the way out (the
//! model and streaming verb ride the URL, never the body) and
//! converts the response (JSON or SSE) back to OpenAI shape on
//! the way in.
//!
//! Conversion failures are loud, mirroring the Anthropic
//! converter: content Gemini shape cannot express (an http image
//! URL — Gemini inline data needs the bytes — an unknown part
//! type, a tool result whose call is not in the history, an
//! empty history) returns `Err`, and the transport treats that
//! as not-contacted so a combo can fail over instead of sending
//! a mutilated request upstream. Unsigned reasoning is the one
//! deliberate drop: Gemini rejects thought parts without the
//! signature it issued, so reasoning that did not come from
//! Gemini (no `thought_signature` / `reasoning_signature`
//! beside it) is omitted rather than forwarded to a 400.

use std::collections::HashMap;

use serde_json::{json, Value};

use crate::anthropic::{
    reasoning_text, MAX_TOOL_CALLS_PER_STREAM, MAX_TOOL_ID_BYTES, MAX_TOOL_NAME_BYTES,
};
use crate::common::{
    allowed_tools_parts, content_text, declared_tool_names, effort_to_budget,
    explicit_reasoning_effort, history_tool_input, now_unix_seconds, openai_chunk,
    openai_chunk_finish_locked, openai_error_payload, openai_error_payload_typed,
    openai_usage_chunk, parse_data_uri, reject_inexpressible, stated_token, stop_sequences,
    synthesized_id, tool_choice_entry_name, validate_canonical_tool_choice, StatedToken,
};

/// Convert an OpenAI chat-completions request to a Gemini
/// `generateContent` request body. No `model` or `stream`
/// field: both ride the effective URL (see
/// `vibe_router_core::gemini_effective_url`).
pub fn openai_to_gemini_request(openai: &Value) -> Result<Value, String> {
    reject_inexpressible(openai, "Gemini")?;
    validate_canonical_tool_choice(openai)?;

    let mut system_parts: Vec<Value> = Vec::new();
    let mut contents: Vec<Value> = Vec::new();
    // Tool-call id -> function name, from assistant history: a
    // Gemini `functionResponse` is named, and the name is only
    // knowable from the call it answers.
    let mut tool_names: HashMap<String, String> = HashMap::new();
    let mut responded_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut function_call_counts: HashMap<String, usize> = HashMap::new();
    let mut function_result_counts: HashMap<String, usize> = HashMap::new();

    if let Some(messages) = openai.get("messages").and_then(Value::as_array) {
        for msg in messages {
            let role = msg.get("role").and_then(Value::as_str).unwrap_or("user");
            match role {
                "system" | "developer" => {
                    let text = content_text(msg.get("content")).ok_or_else(|| {
                        "system content with non-text parts cannot be expressed \
                         in Gemini shape"
                            .to_string()
                    })?;
                    if !text.is_empty() {
                        system_parts.push(json!({"text": text}));
                    }
                }
                "assistant" => {
                    let parts = assistant_parts(msg, &mut tool_names, &mut function_call_counts)?;
                    if !parts.is_empty() {
                        contents.push(json!({"role": "model", "parts": parts}));
                    }
                }
                "tool" | "function" => {
                    let part = function_response_part(
                        msg,
                        role,
                        &tool_names,
                        &mut responded_ids,
                        &mut function_result_counts,
                    )?;
                    contents.push(json!({"role": "user", "parts": [part]}));
                }
                "user" => {
                    let parts = user_parts(msg.get("content"))?;
                    if !parts.is_empty() {
                        contents.push(json!({"role": "user", "parts": parts}));
                    }
                }
                other => {
                    return Err(format!(
                        "message role `{other}` cannot be expressed in Gemini shape"
                    ));
                }
            }
        }
    }

    // Gemini contents alternate user/model; parallel tool
    // replies and a following user turn are consecutive `user`
    // contents in OpenAI shape, so merge neighbours in order.
    let contents = merge_consecutive_same_role(contents);
    if contents.is_empty() {
        return Err("request has no messages that can be expressed in Gemini shape".to_string());
    }

    let mut req = json!({"contents": contents});
    if !system_parts.is_empty() {
        req["systemInstruction"] = json!({"parts": system_parts});
    }

    let tools = gemini_tools(openai)?;
    let has_tools = tools.is_some();
    if let Some(tools) = tools {
        req["tools"] = tools;
    }
    if let Some(config) = tool_config(openai, has_tools, &declared_tool_names(openai))? {
        req["toolConfig"] = config;
    }
    let generation = generation_config(openai)?;
    if !generation.as_object().is_some_and(|o| o.is_empty()) {
        req["generationConfig"] = generation;
    }
    Ok(req)
}

fn merge_consecutive_same_role(contents: Vec<Value>) -> Vec<Value> {
    let mut merged: Vec<Value> = Vec::with_capacity(contents.len());
    for content in contents {
        let role = content
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if let Some(last) = merged.last_mut() {
            if last.get("role").and_then(Value::as_str) == Some(role) {
                if let (Some(dst), Some(src)) = (
                    last.get_mut("parts").and_then(Value::as_array_mut),
                    content.get("parts").and_then(Value::as_array),
                ) {
                    dst.extend(src.iter().cloned());
                    continue;
                }
            }
        }
        merged.push(content);
    }
    merged
}

/// Canonical user content -> Gemini parts. Media must arrive as
/// a data URI: Gemini `inlineData` carries the bytes, and an
/// http URL would need a fetch this translator does not do —
/// loud `Err`, never a silent drop.
fn user_parts(content: Option<&Value>) -> Result<Vec<Value>, String> {
    match content {
        Some(Value::String(s)) => {
            if s.is_empty() {
                Ok(Vec::new())
            } else {
                Ok(vec![json!({"text": s})])
            }
        }
        Some(Value::Array(parts)) => {
            let mut out = Vec::new();
            for part in parts {
                let kind = part.get("type").and_then(Value::as_str).unwrap_or("");
                match kind {
                    "text" | "input_text" | "output_text" => {
                        if let Some(t) = part.get("text").and_then(Value::as_str) {
                            if !t.is_empty() {
                                out.push(json!({"text": t}));
                            }
                        }
                    }
                    "refusal" => {
                        if let Some(t) = part.get("refusal").and_then(Value::as_str) {
                            if !t.is_empty() {
                                out.push(json!({"text": t}));
                            }
                        }
                    }
                    "image_url" => {
                        let url = part
                            .get("image_url")
                            .and_then(|i| i.get("url"))
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        out.push(inline_data_part(url, "image_url")?);
                    }
                    "input_image" => {
                        if part
                            .get("file_id")
                            .and_then(Value::as_str)
                            .is_some_and(|id| !id.is_empty())
                        {
                            return Err("input_image `file_id` cannot be expressed in \
                                 Gemini shape (inline data needs the bytes)"
                                .to_string());
                        }
                        let url = part
                            .get("image_url")
                            .and_then(|u| {
                                u.as_str().or_else(|| u.get("url").and_then(Value::as_str))
                            })
                            .unwrap_or_default();
                        out.push(inline_data_part(url, "input_image")?);
                    }
                    "file" | "input_file" => {
                        let file = part.get("file").unwrap_or(part);
                        if file
                            .get("file_id")
                            .and_then(Value::as_str)
                            .is_some_and(|id| !id.is_empty())
                        {
                            return Err("file part `file_id` cannot be expressed in \
                                 Gemini shape (inline data needs the bytes)"
                                .to_string());
                        }
                        let data = file
                            .get("file_data")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        out.push(inline_data_part(data, "file")?);
                    }
                    "input_audio" => {
                        let audio = part.get("input_audio").cloned().unwrap_or(json!({}));
                        let data = audio
                            .get("data")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        if data.is_empty() {
                            return Err("input_audio part without data cannot be expressed \
                                 in Gemini shape"
                                .to_string());
                        }
                        let format = audio
                            .get("format")
                            .and_then(Value::as_str)
                            .unwrap_or("wav")
                            .trim()
                            .to_ascii_lowercase();
                        let mime = if format.contains('/') {
                            format
                        } else {
                            match format.as_str() {
                                "mp3" => "audio/mpeg".to_string(),
                                "m4a" => "audio/mp4".to_string(),
                                other => format!("audio/{other}"),
                            }
                        };
                        out.push(json!({"inlineData": {"mimeType": mime, "data": data}}));
                    }
                    other => {
                        return Err(format!(
                            "content part of type `{other}` cannot be expressed \
                             in Gemini shape"
                        ));
                    }
                }
            }
            Ok(out)
        }
        _ => Ok(Vec::new()),
    }
}

fn inline_data_part(url: &str, what: &str) -> Result<Value, String> {
    match parse_data_uri(url) {
        Some((mime, data)) => Ok(json!({"inlineData": {"mimeType": mime, "data": data}})),
        None if url.starts_with("http://") || url.starts_with("https://") => Err(format!(
            "{what} part with an http(s) URL cannot be expressed in Gemini shape \
             (inline data needs a data URI)"
        )),
        None => Err(format!(
            "{what} part without a usable data URI cannot be expressed in Gemini shape"
        )),
    }
}

/// The Gemini thought signature riding a canonical message or
/// tool call: `extra_content.google.thought_signature` (the
/// OpenAI-compatible Gemini spelling) or `reasoning_signature`.
fn thought_signature(obj: &Value) -> Option<String> {
    obj.get("extra_content")
        .and_then(|e| e.get("google"))
        .and_then(|g| g.get("thought_signature"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            obj.get("reasoning_signature")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .map(str::to_string)
}

/// Canonical assistant message -> Gemini `model` parts.
fn assistant_parts(
    msg: &Value,
    tool_names: &mut HashMap<String, String>,
    function_call_counts: &mut HashMap<String, usize>,
) -> Result<Vec<Value>, String> {
    let mut parts: Vec<Value> = Vec::new();
    let message_signature = thought_signature(msg);
    let reasoning = reasoning_text(msg).filter(|t| !t.is_empty());
    // Signed thought round-trips; unsigned reasoning is dropped
    // (see module docs).
    let mut signature_placed = false;
    if let (Some(text), Some(signature)) = (&reasoning, &message_signature) {
        parts.push(json!({"text": text, "thought": true, "thoughtSignature": signature}));
        signature_placed = true;
    }
    let text = content_text(msg.get("content")).ok_or_else(|| {
        let kind = msg
            .get("content")
            .and_then(Value::as_array)
            .and_then(|parts| {
                parts.iter().find_map(|part| {
                    let kind = part.get("type").and_then(Value::as_str).unwrap_or("");
                    (!matches!(kind, "text" | "input_text" | "output_text" | "refusal"))
                        .then_some(kind)
                })
            })
            .unwrap_or("");
        format!("assistant content part of type `{kind}` cannot be expressed in Gemini shape")
    })?;
    if !text.is_empty() {
        parts.push(json!({"text": text}));
    }
    if let Some(refusal) = msg.get("refusal").and_then(Value::as_str) {
        if !refusal.is_empty() && refusal != text {
            parts.push(json!({"text": refusal}));
        }
    }
    let mut tool_parts: Vec<Value> = Vec::new();
    if let Some(calls) = msg.get("tool_calls").and_then(Value::as_array) {
        for call in calls {
            let kind = call
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("function");
            if kind != "function" {
                return Err(format!(
                    "tool call of type `{kind}` cannot be expressed in Gemini shape"
                ));
            }
            let function = call.get("function").cloned().unwrap_or(json!({}));
            let name = function
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if name.is_empty() {
                return Err(
                    "tool call without a function name cannot be expressed as a \
                     Gemini functionCall"
                        .to_string(),
                );
            }
            let mut function_call = json!({
                "name": name,
                "args": history_tool_input(function.get("arguments"))
            });
            if let Some(id) = call
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                // A duplicate id makes the call/result pairing
                // ambiguous; Gemini functionResponse ids must be
                // unique per call.
                if tool_names.contains_key(id) {
                    return Err(format!(
                        "duplicate tool_call_id `{id}` cannot be expressed in Gemini shape"
                    ));
                }
                function_call["id"] = json!(id);
                tool_names.insert(id.to_string(), name.to_string());
            }
            let mut part = json!({"functionCall": function_call});
            if let Some(signature) = thought_signature(call) {
                part["thoughtSignature"] = json!(signature);
            }
            tool_parts.push(part);
        }
    }
    // Legacy `function_call` history: the synthesized id pairs
    // with the `function`-role result by occurrence count.
    if let Some(call) = msg.get("function_call") {
        let name = call.get("name").and_then(Value::as_str).unwrap_or_default();
        if !name.is_empty() {
            let count = function_call_counts.entry(name.to_string()).or_insert(0);
            let id = format!("call_{name}_{count}");
            *count += 1;
            tool_names.insert(id.clone(), name.to_string());
            tool_parts.push(json!({"functionCall": {
                "id": id,
                "name": name,
                "args": history_tool_input(call.get("arguments"))
            }}));
        }
    }
    // A message-level signature with no signed thought part to
    // carry it rides the first functionCall (where Gemini puts
    // it), else the first part.
    if !signature_placed {
        if let Some(signature) = &message_signature {
            let target = tool_parts
                .iter_mut()
                .find(|part| part.get("thoughtSignature").is_none())
                .or_else(|| parts.first_mut());
            if let Some(target) = target {
                target["thoughtSignature"] = json!(signature);
            }
        }
    }
    parts.extend(tool_parts);
    Ok(parts)
}

/// Canonical tool/function result -> Gemini `functionResponse`
/// part. The function name comes from the assistant call this
/// result answers; an unknown id is a loud error (Gemini
/// requires the name, and guessing one corrupts the pairing).
fn function_response_part(
    msg: &Value,
    role: &str,
    tool_names: &HashMap<String, String>,
    responded_ids: &mut std::collections::HashSet<String>,
    function_result_counts: &mut HashMap<String, usize>,
) -> Result<Value, String> {
    let id = if role == "function" {
        let name = msg.get("name").and_then(Value::as_str).unwrap_or_default();
        let count = function_result_counts.entry(name.to_string()).or_insert(0);
        let id = format!("call_{name}_{count}");
        *count += 1;
        id
    } else {
        msg.get("tool_call_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let Some(name) = tool_names.get(&id) else {
        return Err(format!(
            "tool message for unknown tool_call_id `{id}` cannot be expressed \
             in Gemini shape (the function name comes from the assistant call)"
        ));
    };
    if !responded_ids.insert(id.clone()) {
        return Err(format!(
            "duplicate tool result for tool_call_id `{id}` cannot be expressed in Gemini shape"
        ));
    }
    let value = tool_result_value(msg.get("content"))?;
    let is_error = msg.get("_vibe_is_error").and_then(Value::as_bool) == Some(true)
        || msg.get("is_error").and_then(Value::as_bool) == Some(true);
    let response = if is_error {
        json!({"error": value})
    } else if value.is_object() {
        value
    } else {
        json!({"output": value})
    };
    let mut function_response = json!({"name": name, "response": response});
    if !id.is_empty() {
        function_response["id"] = json!(id);
    }
    Ok(json!({"functionResponse": function_response}))
}

/// Tool-result content as a JSON value: an object as-is, a
/// string that parses as a JSON object as that object, any
/// other string as itself (the caller wraps it in `output`).
fn tool_result_value(content: Option<&Value>) -> Result<Value, String> {
    match content {
        Some(Value::Object(_)) => Ok(content.cloned().unwrap()),
        Some(Value::String(s)) => Ok(parse_json_object_or_string(s)),
        Some(Value::Array(_)) => {
            let text = content_text(content).ok_or_else(|| {
                "tool result with non-text parts cannot be expressed in Gemini shape".to_string()
            })?;
            Ok(parse_json_object_or_string(&text))
        }
        Some(Value::Null) | None => Ok(json!("")),
        Some(other) => Ok(other.clone()),
    }
}

fn parse_json_object_or_string(s: &str) -> Value {
    match serde_json::from_str::<Value>(s) {
        Ok(v @ Value::Object(_)) => v,
        _ => json!(s),
    }
}

/// OpenAI tools -> one Gemini `functionDeclarations` tool. The
/// parameter schema rides verbatim as `parametersJsonSchema`
/// (full JSON Schema, unlike the restricted `parameters`
/// dialect); `strict` / `cache_control` / `_vibe_*` have no
/// Gemini spelling and are stripped by construction.
fn gemini_tools(openai: &Value) -> Result<Option<Value>, String> {
    let Some(tools) = openai.get("tools").and_then(Value::as_array) else {
        return Ok(None);
    };
    let mut declarations = Vec::new();
    for tool in tools {
        let kind = tool
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("function");
        if kind != "function" {
            return Err(format!(
                "tool of type `{kind}` cannot be expressed in Gemini shape"
            ));
        }
        let function = tool.get("function").cloned().unwrap_or(json!({}));
        let name = function
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if name.is_empty() {
            return Err("tool without a function name cannot be expressed in Gemini shape".into());
        }
        if declarations
            .iter()
            .any(|d: &Value| d.get("name").and_then(Value::as_str) == Some(name))
        {
            return Err(format!(
                "duplicate tool name `{name}` cannot be expressed in Gemini shape"
            ));
        }
        let mut declaration = json!({"name": name});
        if let Some(description) = function.get("description").and_then(Value::as_str) {
            if !description.is_empty() {
                declaration["description"] = json!(description);
            }
        }
        if let Some(parameters) = function.get("parameters") {
            if !parameters.is_null() {
                if !parameters.is_object() {
                    return Err(format!(
                        "tool `{name}`: parameter schema must be a JSON object \
                         in Gemini shape"
                    ));
                }
                declaration["parametersJsonSchema"] = parameters.clone();
            }
        }
        declarations.push(declaration);
    }
    if declarations.is_empty() {
        Ok(None)
    } else {
        Ok(Some(json!([{"functionDeclarations": declarations}])))
    }
}

fn tool_config(
    openai: &Value,
    has_tools: bool,
    declared: &[String],
) -> Result<Option<Value>, String> {
    if openai.get("parallel_tool_calls").and_then(Value::as_bool) == Some(false) && has_tools {
        return Err("`parallel_tool_calls: false` cannot be expressed in Gemini shape".to_string());
    }
    let Some(choice) = openai.get("tool_choice") else {
        return Ok(None);
    };
    let config = |mode: &str, allowed: Option<Vec<String>>| {
        let mut inner = json!({"mode": mode});
        if let Some(allowed) = allowed {
            inner["allowedFunctionNames"] = json!(allowed);
        }
        json!({"functionCallingConfig": inner})
    };
    if let Some(s) = choice.as_str() {
        return match s {
            "auto" => Ok(has_tools.then(|| config("AUTO", None))),
            "none" => Ok(has_tools.then(|| config("NONE", None))),
            "required" | "any" => {
                if has_tools {
                    Ok(Some(config("ANY", None)))
                } else {
                    Err("`tool_choice: required` without tools cannot be expressed \
                         in Gemini shape"
                        .to_string())
                }
            }
            other => Err(format!(
                "`tool_choice: {other}` cannot be expressed in Gemini shape"
            )),
        };
    }
    match choice.get("type").and_then(Value::as_str).unwrap_or("") {
        "function" | "custom" | "tool" => {
            let name = tool_choice_entry_name(choice).ok_or_else(|| {
                "named `tool_choice` without a function name cannot be expressed \
                     in Gemini shape"
                    .to_string()
            })?;
            if !has_tools || !declared.iter().any(|n| n == name) {
                return Err(format!(
                    "`tool_choice` names undeclared tool `{name}`; a named choice \
                     is never silently downgraded to AUTO in Gemini shape"
                ));
            }
            Ok(Some(config("ANY", Some(vec![name.to_string()]))))
        }
        "auto" => Ok(has_tools.then(|| config("AUTO", None))),
        "none" => Ok(has_tools.then(|| config("NONE", None))),
        "required" | "any" => {
            if has_tools {
                Ok(Some(config("ANY", None)))
            } else {
                Err("`tool_choice: required` without tools cannot be expressed \
                     in Gemini shape"
                    .to_string())
            }
        }
        "allowed_tools" => {
            let (mode_value, entries) = allowed_tools_parts(choice).unwrap_or((None, None));
            let mode = match mode_value.and_then(Value::as_str).unwrap_or("auto") {
                "required" => "ANY",
                _ => "AUTO",
            };
            let allowed: Vec<String> = entries
                .map(|tools| {
                    tools
                        .iter()
                        .filter_map(|tool| tool_choice_entry_name(tool).map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            if allowed.is_empty() || !has_tools {
                return Err(
                    "`tool_choice: allowed_tools` without named tools cannot be \
                     expressed in Gemini shape"
                        .to_string(),
                );
            }
            for name in &allowed {
                if !declared.iter().any(|n| n == name) {
                    return Err(format!(
                        "`tool_choice: allowed_tools` names undeclared tool `{name}` \
                         in Gemini shape"
                    ));
                }
            }
            Ok(Some(config(mode, Some(allowed))))
        }
        other => Err(format!(
            "`tool_choice` of type `{other}` cannot be expressed in Gemini shape"
        )),
    }
}

fn generation_config(openai: &Value) -> Result<Value, String> {
    let mut config = json!({});
    if let Some(v) = openai.get("temperature").and_then(Value::as_f64) {
        config["temperature"] = json!(v);
    }
    if let Some(v) = openai.get("top_p").and_then(Value::as_f64) {
        config["topP"] = json!(v);
    }
    if let Some(v) = openai.get("top_k").and_then(Value::as_u64) {
        config["topK"] = json!(v);
    }
    let max_tokens = openai
        .get("max_tokens")
        .and_then(Value::as_u64)
        .or_else(|| openai.get("max_completion_tokens").and_then(Value::as_u64));
    if max_tokens == Some(0) {
        return Err("`max_tokens: 0` cannot be expressed in Gemini shape".to_string());
    }
    if let Some(v) = max_tokens {
        config["maxOutputTokens"] = json!(v);
    }
    let stops = stop_sequences(openai, "Gemini")?;
    if stops.len() > 5 {
        return Err(format!(
            "`stop` with {} sequences cannot be expressed in Gemini shape (at most 5)",
            stops.len()
        ));
    }
    if !stops.is_empty() {
        config["stopSequences"] = json!(stops);
    }
    if let Some(seed) = openai.get("seed") {
        if seed.is_number() {
            config["seed"] = seed.clone();
        }
    }
    if let Some(v) = openai.get("presence_penalty").and_then(Value::as_f64) {
        config["presencePenalty"] = json!(v);
    }
    if let Some(v) = openai.get("frequency_penalty").and_then(Value::as_f64) {
        config["frequencyPenalty"] = json!(v);
    }
    if let Some(format) = openai.get("response_format") {
        match format.get("type").and_then(Value::as_str) {
            Some("text") => {}
            None if format.is_object() || format.is_null() => {}
            None => {
                return Err(
                    "`response_format` must be an object; a non-object `response_format` \
                     cannot be expressed in Gemini shape"
                        .to_string(),
                );
            }
            Some("json_object") => {
                config["responseMimeType"] = json!("application/json");
            }
            Some("json_schema") => {
                // Wave 48 audit: a non-object schema was
                // forwarded verbatim as `responseJsonSchema`;
                // Ollama already requires a schema object.
                let schema = format
                    .get("json_schema")
                    .and_then(|j| j.get("schema"))
                    .filter(|s| s.is_object())
                    .ok_or_else(|| {
                        "`response_format: json_schema` without a schema object cannot be \
                         expressed in Gemini shape"
                            .to_string()
                    })?;
                config["responseMimeType"] = json!("application/json");
                config["responseJsonSchema"] = schema.clone();
            }
            Some(other) => {
                return Err(format!(
                    "`response_format: {other}` cannot be expressed in Gemini shape"
                ));
            }
        }
    }
    if let Some(effort) = explicit_reasoning_effort(openai) {
        config["thinkingConfig"] = thinking_config(openai, &effort)?;
    }
    Ok(config)
}

/// How the target model takes a thinking control. Gemini 3+
/// uses the `thinkingLevel` enum (`thinkingBudget` is
/// deprecated there and rejected on Gemini 4) and cannot
/// disable thinking; Gemini 2.5 uses a numeric budget with a
/// per-model ceiling, and 2.5 Pro cannot disable thinking
/// either. Unknown model names keep the legacy budget
/// spelling — the provider may not be Google at all.
enum GeminiThinking {
    Level { major: u32 },
    Budget { max: Option<u64>, can_disable: bool },
}

fn gemini_thinking(model: &str) -> GeminiThinking {
    let name = model
        .rsplit('/')
        .next()
        .unwrap_or(model)
        .to_ascii_lowercase();
    let Some(rest) = name.strip_prefix("gemini-") else {
        return GeminiThinking::Budget {
            max: None,
            can_disable: true,
        };
    };
    let major: String = rest.chars().take_while(char::is_ascii_digit).collect();
    let Ok(major) = major.parse::<u32>() else {
        return GeminiThinking::Budget {
            max: None,
            can_disable: true,
        };
    };
    if major >= 3 {
        return GeminiThinking::Level { major };
    }
    if rest.starts_with("2.5") {
        // Documented 2.5 ceilings: Pro 32768 (and thinking
        // cannot be switched off), Flash / Flash-Lite 24576.
        if rest.contains("pro") {
            return GeminiThinking::Budget {
                max: Some(32768),
                can_disable: false,
            };
        }
        return GeminiThinking::Budget {
            max: Some(24576),
            can_disable: true,
        };
    }
    GeminiThinking::Budget {
        max: None,
        can_disable: true,
    }
}

fn thinking_config(openai: &Value, effort: &str) -> Result<Value, String> {
    let model = openai.get("model").and_then(Value::as_str).unwrap_or("");
    match gemini_thinking(model) {
        GeminiThinking::Level { major } => {
            if effort == "none" {
                return Err(
                    "`reasoning_effort: none` cannot be expressed in Gemini shape:                      thinking cannot be disabled on Gemini 3 and later models"
                        .to_string(),
                );
            }
            // No xhigh on Gemini 3.x (HIGH is its ceiling);
            // some Gemini 4 models take XHIGH. A level the
            // specific model does not take (e.g. MINIMAL on
            // 3.8 Flash) is the upstream's loud 400, or the
            // declared effort_levels clamp upstream of here.
            let level = match effort {
                "minimal" => "MINIMAL",
                "low" => "LOW",
                "medium" => "MEDIUM",
                "high" => "HIGH",
                "xhigh" | "max" if major >= 4 => "XHIGH",
                "xhigh" | "max" => "HIGH",
                other => {
                    return Err(format!(
                        "`reasoning_effort: {other}` cannot be expressed in Gemini shape"
                    ));
                }
            };
            Ok(json!({"thinkingLevel": level, "includeThoughts": true}))
        }
        GeminiThinking::Budget { max, can_disable } => {
            if effort == "none" {
                if !can_disable {
                    return Err(
                        "`reasoning_effort: none` cannot be expressed in Gemini shape:                          thinking cannot be disabled on this model"
                            .to_string(),
                    );
                }
                return Ok(json!({"thinkingBudget": 0, "includeThoughts": false}));
            }
            let Some(budget) = effort_to_budget(effort) else {
                return Err(format!(
                    "`reasoning_effort: {effort}` cannot be expressed in Gemini shape"
                ));
            };
            let budget = max.map_or(budget, |max| budget.min(max));
            Ok(json!({"thinkingBudget": budget, "includeThoughts": true}))
        }
    }
}

/// Gemini `finishReason` -> OpenAI `finish_reason`. A complete
/// (named) function call under `STOP` is a tool-call finish
/// (wave 57 batch B); safety-family reasons are content
/// filtering, and truncation / a malformed-call finish always
/// win over promotion. Promotion is allowlisted to `STOP`
/// alone (wave 58 audit): the catch-all promoted every
/// other terminal label — `OTHER`, `LANGUAGE`,
/// `FINISH_REASON_UNSPECIFIED`, `IMAGE_OTHER`, `NO_IMAGE`,
/// an absent reason, any future label — to `tool_calls`
/// beside a named call, making a failed/blocked turn
/// callable. Unknown/absent labels map to `stop` as before,
/// never to `tool_calls`.
fn map_finish_reason(reason: Option<&str>, saw_tool_call: bool) -> &'static str {
    match reason {
        Some("MAX_TOKENS") => "length",
        Some(
            "SAFETY"
            | "RECITATION"
            | "BLOCKLIST"
            | "PROHIBITED_CONTENT"
            | "SPII"
            | "IMAGE_SAFETY"
            | "IMAGE_PROHIBITED_CONTENT"
            | "IMAGE_RECITATION",
        ) => "content_filter",
        Some("STOP") if saw_tool_call => "tool_calls",
        _ => "stop",
    }
}

/// OpenAI usage from Gemini `usageMetadata` (wave 79
/// audit): absent/empty metadata states nothing (no
/// usage object), partial states only its side, and an
/// unreadable spelling rides its canonical field
/// verbatim. Completion tokens are candidate + thought
/// tokens (thoughts are billed output the candidate
/// count excludes; an absent thought count beside a
/// stated candidate count is none, a stated thought
/// count without candidates leaves completion partial);
/// cached tokens ride the prompt total and are broken
/// out in the details.
fn usage_from_metadata(metadata: Option<&Value>) -> Option<Value> {
    let field = |key: &str| stated_token(metadata.and_then(|m| m.get(key)));
    let prompt = field("promptTokenCount");
    let candidates = field("candidatesTokenCount");
    let thoughts = field("thoughtsTokenCount");
    let cached = field("cachedContentTokenCount");
    let total = field("totalTokenCount");
    let readable = |token: &StatedToken| match token {
        StatedToken::Readable(count) => Some(*count),
        _ => None,
    };
    let mut usage = json!({});
    match &prompt {
        StatedToken::Readable(count) => usage["prompt_tokens"] = json!(count),
        StatedToken::Unreadable(value) => usage["prompt_tokens"] = value.clone(),
        StatedToken::Absent => {}
    }
    // Completion: candidates stated readable plus
    // readable/absent thoughts; either side unreadable
    // rides verbatim (the canonical unreadable verdict
    // prices nothing from the readable side alone).
    match (&candidates, &thoughts) {
        (StatedToken::Readable(count), StatedToken::Readable(thought)) => {
            usage["completion_tokens"] = json!(count.saturating_add(*thought));
        }
        (StatedToken::Readable(count), StatedToken::Absent) => {
            usage["completion_tokens"] = json!(count);
        }
        (StatedToken::Unreadable(value), _) | (_, StatedToken::Unreadable(value)) => {
            usage["completion_tokens"] = value.clone();
        }
        _ => {}
    }
    match &total {
        StatedToken::Readable(count) => usage["total_tokens"] = json!(count),
        StatedToken::Unreadable(value) => usage["total_tokens"] = value.clone(),
        StatedToken::Absent => {
            if let (Some(prompt), Some(completion)) = (
                readable(&prompt),
                usage.get("completion_tokens").and_then(Value::as_u64),
            ) {
                usage["total_tokens"] = json!(prompt.saturating_add(completion));
            }
        }
    }
    match &cached {
        StatedToken::Readable(count) if *count > 0 => {
            usage["prompt_tokens_details"] = json!({"cached_tokens": count});
            usage["cache_read_input_tokens"] = json!(count);
        }
        StatedToken::Unreadable(value) => {
            usage["cache_read_input_tokens"] = value.clone();
        }
        _ => {}
    }
    if let StatedToken::Readable(thought) = &thoughts {
        if *thought > 0 {
            usage["completion_tokens_details"] = json!({"reasoning_tokens": thought});
        }
    }
    // Impossible arithmetic (wave 83 batch D): cached
    // above prompt, a total disagreeing with its sides —
    // clamp/recompute here so every consumer (booking,
    // Anthropic/Responses synthesis, chat egress) sees
    // the same sane bill. An unreadable/absurd bill rides
    // verbatim for the booking verdict: normalize now
    // salvages the readable side for emission (wave 88
    // batch C), which here would erase the unreadable
    // signal before booking ever sees it.
    let canonical = vibe_router_core::read_canonical_usage(&usage);
    if !canonical.unreadable && !canonical.absurd {
        let _ = vibe_router_core::normalize_usage_object(&mut usage);
    }
    if usage.as_object().is_some_and(|obj| obj.is_empty()) {
        None
    } else {
        Some(usage)
    }
}

fn tool_call_value(call: &Value, signature: Option<&str>, index: usize) -> Value {
    let id = call
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("call_{index}"));
    let name = call.get("name").and_then(Value::as_str).unwrap_or_default();
    let args = call.get("args").cloned().unwrap_or(json!({}));
    let mut tool_call = json!({
        "id": id,
        "type": "function",
        "function": {
            "name": name,
            "arguments": serde_json::to_string(&args).unwrap_or_else(|_| "{}".into())
        }
    });
    if let Some(signature) = signature {
        tool_call["extra_content"] = json!({"google": {"thought_signature": signature}});
    }
    tool_call
}

/// The visible placeholder for a Gemini part kind with no
/// OpenAI shape — never a silent drop.
fn unknown_part_placeholder(part: &Value) -> String {
    let kind = part
        .as_object()
        .and_then(|obj| {
            obj.keys().find(|key| {
                !matches!(
                    key.as_str(),
                    "thought" | "thoughtSignature" | "partMetadata" | "mediaResolution"
                )
            })
        })
        .map(String::as_str)
        .unwrap_or("unknown");
    format!("[unsupported Gemini content part: {kind}]")
}

/// Convert a Gemini `generateContent` JSON response to OpenAI
/// chat-completions shape.
pub fn gemini_to_openai_response(gemini: &Value, model: &str) -> Value {
    let candidate = gemini
        .get("candidates")
        .and_then(Value::as_array)
        .and_then(|candidates| candidates.first());
    let parts = candidate
        .and_then(|c| c.get("content"))
        .and_then(|c| c.get("parts"))
        .and_then(Value::as_array);

    let mut text = String::new();
    let mut reasoning = String::new();
    let mut content_parts: Vec<Value> = Vec::new();
    let mut has_media = false;
    let mut tool_calls: Vec<Value> = Vec::new();
    let mut first_signature: Option<String> = None;

    if let Some(parts) = parts {
        for part in parts {
            let signature = part
                .get("thoughtSignature")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            if first_signature.is_none() {
                first_signature = signature.map(str::to_string);
            }
            if let Some(t) = part.get("text").and_then(Value::as_str) {
                if part.get("thought").and_then(Value::as_bool) == Some(true) {
                    reasoning.push_str(t);
                } else {
                    text.push_str(t);
                    content_parts.push(json!({"type": "text", "text": t}));
                }
            } else if let Some(call) = part.get("functionCall") {
                let index = tool_calls.len();
                tool_calls.push(tool_call_value(call, signature, index));
            } else if let Some(inline) = part.get("inlineData") {
                let mime = inline
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .unwrap_or("application/octet-stream");
                let data = inline
                    .get("data")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                has_media = true;
                content_parts.push(json!({
                    "type": "image_url",
                    "image_url": {"url": format!("data:{mime};base64,{data}")}
                }));
            } else if let Some(file) = part.get("fileData") {
                let uri = file
                    .get("fileUri")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                has_media = true;
                content_parts.push(json!({
                    "type": "image_url",
                    "image_url": {"url": uri}
                }));
            } else if signature.is_none() {
                let placeholder = unknown_part_placeholder(part);
                text.push_str(&placeholder);
                content_parts.push(json!({"type": "text", "text": placeholder}));
            }
        }
    }
    // A signature that rode a thought/text part still belongs
    // to the first tool call for the next turn's round trip.
    if let Some(signature) = &first_signature {
        if let Some(first) = tool_calls.first_mut() {
            if first.get("extra_content").is_none() {
                first["extra_content"] = json!({"google": {"thought_signature": signature}});
            }
        }
    }

    // Trimmed (wave 73 audit): a padded `" MAX_TOKENS "`
    // is the truncation it states; blank states nothing.
    let finish_reason_raw = candidate
        .and_then(|c| c.get("finishReason"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let finish_reason = map_finish_reason(
        finish_reason_raw,
        tool_calls.iter().any(|call| {
            call.get("function")
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
                .is_some_and(|name| !name.trim().is_empty())
        }),
    );

    let mut message = json!({"role": "assistant"});
    if has_media {
        message["content"] = json!(content_parts);
    } else if text.is_empty() && !tool_calls.is_empty() {
        message["content"] = Value::Null;
    } else {
        message["content"] = json!(text);
    }
    if !reasoning.is_empty() {
        message["reasoning_content"] = json!(reasoning);
    }
    if let Some(signature) = &first_signature {
        message["reasoning_signature"] = json!(signature);
    }
    if !tool_calls.is_empty() {
        message["tool_calls"] = json!(tool_calls);
    }

    let mut choice = json!({"index": 0, "message": message, "finish_reason": finish_reason});
    // Wave 59 audit: a non-allowlisted label mapped to
    // `stop` stays locked against the generic normalizer.
    if finish_reason == "stop" && finish_reason_raw != Some("STOP") {
        choice[crate::finish::FINISH_LOCKED_MARKER] = json!(true);
    }
    if let Some(raw) = finish_reason_raw {
        if !matches!(raw, "STOP" | "MAX_TOKENS") {
            choice["stop_reason"] = json!(raw);
        }
    }
    let mut response = json!({
        "id": gemini.get("responseId").and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(synthesized_id),
        "object": "chat.completion",
        "model": model,
        "created": now_unix_seconds(),
        "choices": [choice]
    });
    if let Some(usage) = usage_from_metadata(gemini.get("usageMetadata")) {
        response["usage"] = usage;
    }
    response
}

/// State for converting a Gemini SSE stream (`alt=sse` chunks,
/// each a partial `generateContent` response) into OpenAI
/// chunks. Usage metadata is cumulative — the last chunk's
/// numbers win — and a `finishReason` chunk is terminal.
#[derive(Debug, Default)]
pub struct GeminiToOpenAiStream {
    pub id: String,
    pub model: String,
    started: bool,
    finished: bool,
    saw_tool_call: bool,
    next_tool_index: usize,
    finish_reason: Option<String>,
    usage: Option<Value>,
}

impl GeminiToOpenAiStream {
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
        let reason = map_finish_reason(self.finish_reason.as_deref(), self.saw_tool_call);
        // Wave 59 audit: lock a non-allowlisted `stop`.
        let terminal = if reason == "stop" && self.finish_reason.as_deref() != Some("STOP") {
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
    /// audit): known usage must not vanish on an error,
    /// block, or truncation terminal.
    fn error_chunks(&mut self, error_payload: String) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(usage) = self.usage.take() {
            out.push(openai_usage_chunk(&self.id, &self.model, usage));
        }
        out.push(error_payload);
        out
    }

    fn capture_usage(&mut self, chunk: &Value) {
        if let Some(metadata) = chunk.get("usageMetadata") {
            // Cumulative: take the last report wholesale.
            // Cumulative last report wins, but an empty
            // metadata object states nothing and must not
            // erase an earlier stated bill (wave 79).
            if let Some(usage) = usage_from_metadata(Some(metadata)) {
                self.usage = Some(usage);
            }
        }
    }

    /// The upstream closed without a `finishReason`: the
    /// stream is truncated, so this emits an error payload —
    /// never a fabricated `finish_reason: "stop"` over a
    /// partial answer (wave 31 M2) — with any known usage
    /// before it (wave 78 audit). Idempotent; a stream that
    /// already terminated (finishReason/error/block) emits
    /// nothing.
    pub fn finish(&mut self) -> Vec<String> {
        if self.finished {
            return Vec::new();
        }
        self.finished = true;
        self.error_chunks(openai_error_payload(
            "upstream Gemini stream truncated: connection closed without finishReason",
            "api_error",
        ))
    }

    /// Terminal chunks for a truncated EOF, mirroring the
    /// Anthropic converter's `finish_truncated`: known
    /// usage survives beside the truncation error.
    pub fn finish_truncated(&mut self) -> Vec<String> {
        self.finish()
    }

    /// Convert one Gemini SSE `data:` payload into zero or more
    /// OpenAI chunk JSON strings. The terminal `[DONE]` token
    /// is emitted by the caller. Once terminated (finishReason,
    /// blocked prompt, or error), later chunks are not forwarded.
    pub fn push(&mut self, data: &str) -> Vec<String> {
        let mut out = Vec::new();
        if self.finished {
            return out;
        }
        let chunk: Value = match serde_json::from_str(data) {
            Ok(v) => v,
            Err(_) => return out,
        };
        // Capture usage before the terminal branches: a
        // same-chunk `usageMetadata` beside an error/block
        // is known usage, not decoration (wave 78 audit).
        self.capture_usage(&chunk);
        // Shared top-level-error predicate: `error: false`
        // beside a usable candidate is a success envelope.
        if vibe_router_core::body_has_top_level_error(&chunk) {
            self.finished = true;
            let error = chunk.get("error").cloned().unwrap_or_else(|| json!({}));
            out.extend(self.error_chunks(openai_error_payload_typed(&error, "api_error")));
            return out;
        }
        if let Some(reason) = chunk
            .get("promptFeedback")
            .and_then(|f| f.get("blockReason"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            self.finished = true;
            let detail = chunk
                .get("promptFeedback")
                .and_then(|f| f.get("blockReasonMessage"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let message = match detail {
                Some(detail) => format!("Gemini blocked the prompt ({reason}): {detail}"),
                None => format!("Gemini blocked the prompt ({reason})"),
            };
            out.extend(self.error_chunks(openai_error_payload(&message, "content_filter")));
            return out;
        }
        if let Some(id) = chunk
            .get("responseId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            if !self.started {
                self.id = id.to_string();
            }
        }
        let candidate = chunk
            .get("candidates")
            .and_then(Value::as_array)
            .and_then(|candidates| candidates.first());
        let mut delta = json!({});
        let mut text = String::new();
        let mut reasoning = String::new();
        let mut content_parts: Vec<Value> = Vec::new();
        let mut has_media = false;
        let mut tool_deltas: Vec<Value> = Vec::new();
        let mut signature: Option<String> = None;
        if let Some(parts) = candidate
            .and_then(|c| c.get("content"))
            .and_then(|c| c.get("parts"))
            .and_then(Value::as_array)
        {
            for part in parts {
                let part_signature = part
                    .get("thoughtSignature")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty());
                if signature.is_none() {
                    signature = part_signature.map(str::to_string);
                }
                if let Some(t) = part.get("text").and_then(Value::as_str) {
                    if part.get("thought").and_then(Value::as_bool) == Some(true) {
                        reasoning.push_str(t);
                    } else if !t.is_empty() {
                        text.push_str(t);
                        content_parts.push(json!({"type": "text", "text": t}));
                    }
                } else if let Some(call) = part.get("functionCall") {
                    let name = call.get("name").and_then(Value::as_str).unwrap_or_default();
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
                    // Gemini sends each functionCall whole: one
                    // delta per call, index incrementing.
                    let index = self.next_tool_index;
                    self.next_tool_index += 1;
                    if !name.trim().is_empty() {
                        self.saw_tool_call = true;
                    }
                    let mut tool_call = tool_call_value(call, part_signature, index);
                    tool_call["index"] = json!(index);
                    tool_deltas.push(tool_call);
                } else if let Some(inline) = part.get("inlineData") {
                    let mime = inline
                        .get("mimeType")
                        .and_then(Value::as_str)
                        .unwrap_or("application/octet-stream");
                    let data = inline
                        .get("data")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    has_media = true;
                    content_parts.push(json!({
                        "type": "image_url",
                        "image_url": {"url": format!("data:{mime};base64,{data}")}
                    }));
                } else if let Some(file) = part.get("fileData") {
                    let uri = file
                        .get("fileUri")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    has_media = true;
                    content_parts.push(json!({
                        "type": "image_url",
                        "image_url": {"url": uri}
                    }));
                } else if part_signature.is_none() {
                    let placeholder = unknown_part_placeholder(part);
                    text.push_str(&placeholder);
                    content_parts.push(json!({"type": "text", "text": placeholder}));
                }
            }
        }
        if has_media {
            delta["content"] = json!(content_parts);
        } else if !text.is_empty() {
            delta["content"] = json!(text);
        }
        if !reasoning.is_empty() {
            delta["reasoning_content"] = json!(reasoning);
        }
        if let Some(signature) = signature {
            delta["reasoning_signature"] = json!(signature);
            if let Some(first) = tool_deltas.first_mut() {
                if first.get("extra_content").is_none() {
                    first["extra_content"] = json!({"google": {"thought_signature": signature}});
                }
            }
        }
        if !tool_deltas.is_empty() {
            delta["tool_calls"] = json!(tool_deltas);
        }
        if !delta.as_object().is_some_and(|o| o.is_empty()) {
            if !self.started {
                self.started = true;
                delta["role"] = json!("assistant");
            }
            out.push(self.chunk(delta, None));
        }
        if let Some(reason) = candidate
            .and_then(|c| c.get("finishReason"))
            .and_then(Value::as_str)
            // A blank finishReason is no terminal evidence
            // (wave 71 audit): emitting terminal chunks for
            // it would fabricate the finish the pump verdict
            // now refuses to count.
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.finish_reason = Some(reason.to_string());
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
        openai_to_gemini_request(&body).unwrap()
    }

    #[test]
    fn request_maps_system_user_assistant_and_tools() {
        let out = request(json!({
            "model": "gemini-2.0-flash", "stream": true,
            "messages": [
                {"role": "system", "content": "be brief"},
                {"role": "user", "content": [
                    {"type": "text", "text": "look"},
                    {"type": "image_url",
                     "image_url": {"url": "data:image/png;base64,AAAA"}},
                    {"type": "file",
                     "file": {"filename": "a.pdf",
                              "file_data": "data:application/pdf;base64,JVBERi0="}},
                    {"type": "input_audio",
                     "input_audio": {"data": "UklGRg==", "format": "wav"}}
                ]},
                {"role": "assistant", "content": null,
                 "reasoning_content": "signed thought",
                 "reasoning_signature": "sig1",
                 "tool_calls": [{"id": "c1", "type": "function",
                                 "function": {"name": "f", "arguments": "{\"x\":1}"},
                                 "extra_content": {"google": {"thought_signature": "sig2"}}}]},
                {"role": "tool", "tool_call_id": "c1", "content": "{\"ok\":true}"},
                {"role": "user", "content": "again"}
            ],
            "tools": [{"type": "function", "function": {
                "name": "f", "description": "d", "strict": true,
                "parameters": {"type": "object",
                               "properties": {"x": {"type": "integer"}}}}}],
            "tool_choice": {"type": "function", "function": {"name": "f"}},
            "temperature": 0.5, "top_p": 0.9, "top_k": 40,
            "max_tokens": 128, "stop": ["END"], "seed": 7,
            "presence_penalty": 0.1, "frequency_penalty": -0.2,
            "reasoning_effort": "low"
        }));
        // Model/stream ride the URL, never the body.
        assert!(out.get("model").is_none(), "{out}");
        assert!(out.get("stream").is_none(), "{out}");
        assert_eq!(out["systemInstruction"]["parts"][0]["text"], "be brief");
        let contents = out["contents"].as_array().unwrap();
        assert_eq!(contents.len(), 3, "{out}");
        assert_eq!(contents[0]["role"], "user");
        assert_eq!(
            contents[0]["parts"][1]["inlineData"]["mimeType"],
            "image/png"
        );
        assert_eq!(
            contents[0]["parts"][2]["inlineData"]["mimeType"],
            "application/pdf"
        );
        assert_eq!(
            contents[0]["parts"][3]["inlineData"]["mimeType"],
            "audio/wav"
        );
        assert_eq!(contents[1]["role"], "model");
        assert_eq!(contents[1]["parts"][0]["text"], "signed thought");
        assert_eq!(contents[1]["parts"][0]["thought"], true);
        assert_eq!(contents[1]["parts"][0]["thoughtSignature"], "sig1");
        assert_eq!(contents[1]["parts"][1]["functionCall"]["name"], "f");
        assert_eq!(contents[1]["parts"][1]["functionCall"]["args"]["x"], 1);
        assert_eq!(contents[1]["parts"][1]["functionCall"]["id"], "c1");
        assert_eq!(contents[1]["parts"][1]["thoughtSignature"], "sig2");
        // Tool reply + following user turn merge into one user content.
        assert_eq!(contents[2]["role"], "user");
        assert_eq!(
            contents[2]["parts"][0]["functionResponse"]["name"], "f",
            "{out}"
        );
        assert_eq!(
            contents[2]["parts"][0]["functionResponse"]["response"],
            json!({"ok": true})
        );
        assert_eq!(contents[2]["parts"][1]["text"], "again");
        let declaration = &out["tools"][0]["functionDeclarations"][0];
        assert_eq!(declaration["name"], "f");
        assert_eq!(
            declaration["parametersJsonSchema"]["properties"]["x"]["type"],
            "integer"
        );
        assert!(declaration.get("strict").is_none(), "{declaration}");
        assert_eq!(
            out["toolConfig"]["functionCallingConfig"]["mode"], "ANY",
            "{out}"
        );
        assert_eq!(
            out["toolConfig"]["functionCallingConfig"]["allowedFunctionNames"],
            json!(["f"])
        );
        let generation = &out["generationConfig"];
        assert_eq!(generation["temperature"], 0.5);
        assert_eq!(generation["topP"], 0.9);
        assert_eq!(generation["topK"], 40);
        assert_eq!(generation["maxOutputTokens"], 128);
        assert_eq!(generation["stopSequences"], json!(["END"]));
        assert_eq!(generation["seed"], 7);
        assert_eq!(generation["presencePenalty"], 0.1);
        assert_eq!(generation["frequencyPenalty"], -0.2);
        assert_eq!(generation["thinkingConfig"]["thinkingBudget"], 2048);
        assert_eq!(generation["thinkingConfig"]["includeThoughts"], true);
    }

    #[test]
    fn unsigned_reasoning_is_dropped_signed_round_trips() {
        let out = request(json!({
            "model": "m",
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": "answer",
                 "reasoning_content": "unsigned"},
                {"role": "user", "content": "more"}
            ]
        }));
        let model = &out["contents"][1];
        assert_eq!(model["parts"].as_array().unwrap().len(), 1, "{out}");
        assert_eq!(model["parts"][0]["text"], "answer");
    }

    #[test]
    fn tool_result_wrapping_and_error() {
        let base = |content: Value, is_error: bool| {
            let mut tool = json!({"role": "tool", "tool_call_id": "c1",
                                  "content": content});
            if is_error {
                tool["_vibe_is_error"] = json!(true);
            }
            request(json!({
                "model": "m",
                "messages": [
                    {"role": "user", "content": "hi"},
                    {"role": "assistant", "content": null,
                     "tool_calls": [{"id": "c1", "type": "function",
                                     "function": {"name": "f", "arguments": "{}"}}]},
                    tool
                ]
            }))
        };
        let out = base(json!("plain text"), false);
        assert_eq!(
            out["contents"][2]["parts"][0]["functionResponse"]["response"],
            json!({"output": "plain text"})
        );
        let out = base(json!("[1,2]"), false);
        assert_eq!(
            out["contents"][2]["parts"][0]["functionResponse"]["response"],
            json!({"output": "[1,2]"})
        );
        let out = base(json!("boom"), true);
        assert_eq!(
            out["contents"][2]["parts"][0]["functionResponse"]["response"],
            json!({"error": "boom"})
        );
    }

    #[test]
    fn tool_choice_modes_and_response_format() {
        let with_choice = |choice: Value| {
            request(json!({
                "model": "m",
                "messages": [{"role": "user", "content": "hi"}],
                "tools": [{"type": "function",
                           "function": {"name": "f", "parameters": {"type": "object"}}}],
                "tool_choice": choice
            }))
        };
        assert_eq!(
            with_choice(json!("auto"))["toolConfig"]["functionCallingConfig"]["mode"],
            "AUTO"
        );
        assert_eq!(
            with_choice(json!("none"))["toolConfig"]["functionCallingConfig"]["mode"],
            "NONE"
        );
        assert_eq!(
            with_choice(json!("required"))["toolConfig"]["functionCallingConfig"]["mode"],
            "ANY"
        );

        let out = request(json!({
            "model": "m",
            "messages": [{"role": "user", "content": "hi"}],
            "response_format": {"type": "json_schema", "json_schema": {
                "name": "r", "schema": {"type": "object",
                                        "properties": {"a": {"type": "string"}}}}},
            "reasoning_effort": "none"
        }));
        assert_eq!(
            out["generationConfig"]["responseMimeType"], "application/json",
            "{out}"
        );
        assert_eq!(
            out["generationConfig"]["responseJsonSchema"]["properties"]["a"]["type"],
            "string"
        );
        assert_eq!(
            out["generationConfig"]["thinkingConfig"]["thinkingBudget"],
            0
        );

        let out = request(json!({
            "model": "m",
            "messages": [{"role": "user", "content": "hi"}],
            "response_format": {"type": "json_object"}
        }));
        assert_eq!(
            out["generationConfig"]["responseMimeType"],
            "application/json"
        );
        assert!(out["generationConfig"].get("responseJsonSchema").is_none());
    }

    #[test]
    fn inexpressible_requests_reject() {
        let user = json!([{"role": "user", "content": "hi"}]);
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
            json!({"model": "m", "messages": user,
                   "functions": [{"name": "f"}]}),
            json!({"model": "m", "messages": []}),
            json!({"model": "m", "messages": [
                {"role": "system", "content": "only system"}]}),
            json!({"model": "m", "messages": [
                {"role": "user", "content": [
                    {"type": "image_url",
                     "image_url": {"url": "https://example.test/x.png"}}]}]}),
            json!({"model": "m", "messages": [
                {"role": "user", "content": [{"type": "video", "video": {}}]}]}),
            json!({"model": "m", "messages": [
                {"role": "tool", "tool_call_id": "nope", "content": "x"}]}),
            json!({"model": "m", "messages": user,
                   "tools": [{"type": "web_search_preview"}]}),
            json!({"model": "m", "messages": user,
                   "tools": [{"type": "function",
                              "function": {"name": "f", "parameters": {}}}],
                   "parallel_tool_calls": false}),
            json!({"model": "m", "messages": user,
                   "stop": ["1", "2", "3", "4", "5", "6"]}),
            json!({"model": "m", "messages": user, "max_tokens": 0}),
            json!({"model": "m", "messages": user, "reasoning_effort": "turbo"}),
            json!({"model": "m", "messages": user,
                   "response_format": {"type": "json_schema", "json_schema": {}}}),
            // Wave 48 audit: a non-object schema was forwarded
            // verbatim as `responseJsonSchema` (a broken request
            // the upstream rejects), unlike Ollama's loud Err.
            json!({"model": "m", "messages": user,
                   "response_format": {"type": "json_schema", "json_schema":
                       {"schema": "object"}}}),
            json!({"model": "m", "messages": user,
                   "response_format": {"type": "json_schema", "json_schema":
                       {"schema": null}}}),
        ] {
            assert!(openai_to_gemini_request(&body).is_err(), "{body}");
        }
    }

    #[test]
    fn thinking_encoding_follows_gemini_generation() {
        // Wave 47 audit: Gemini 3+ takes `thinkingLevel`
        // (`thinkingBudget` is deprecated there and rejected
        // on Gemini 4), cannot disable thinking, and has no
        // xhigh on 3.x; Gemini 2.5 Flash caps the budget at
        // 24576 and 2.5 Pro cannot disable thinking. The old
        // converter sent a raw budget for every model.
        let user = json!([{"role": "user", "content": "hi"}]);
        let out = request(json!({
            "model": "gemini-3.6-flash", "messages": user,
            "reasoning_effort": "low"
        }));
        let thinking = &out["generationConfig"]["thinkingConfig"];
        assert_eq!(thinking["thinkingLevel"], "LOW", "{out}");
        assert!(thinking.get("thinkingBudget").is_none(), "{out}");
        assert_eq!(thinking["includeThoughts"], true, "{out}");

        // xhigh has no Gemini 3 spelling: HIGH is the ceiling.
        let out = request(json!({
            "model": "google/gemini-3.1-pro-preview", "messages": user,
            "reasoning_effort": "xhigh"
        }));
        assert_eq!(
            out["generationConfig"]["thinkingConfig"]["thinkingLevel"], "HIGH",
            "{out}"
        );

        // "none" cannot be expressed where thinking cannot be
        // switched off: loud, so the chain can fail over.
        for model in ["gemini-3.6-flash", "gemini-4-argon", "gemini-2.5-pro"] {
            let body = json!({
                "model": model, "messages": user, "reasoning_effort": "none"
            });
            assert!(openai_to_gemini_request(&body).is_err(), "{body}");
        }

        // 2.5 Flash budget ceiling.
        let out = request(json!({
            "model": "gemini-2.5-flash", "messages": user,
            "reasoning_effort": "xhigh"
        }));
        assert_eq!(
            out["generationConfig"]["thinkingConfig"]["thinkingBudget"], 24576,
            "{out}"
        );
    }

    #[test]
    fn absent_partial_unreadable_usage_never_books_reported_zero() {
        // Wave 79 audit, Gemini twin of the Anthropic
        // rule: no usageMetadata (or an empty one) states
        // nothing, partial states only its side, and an
        // unreadable spelling rides canonical usage as
        // stated for the canonical unreadable verdict.
        let body = |metadata: Value| {
            let mut gemini = json!({
                "candidates": [{
                    "content": {"role": "model", "parts": [{"text": "hi"}]},
                    "finishReason": "STOP"
                }]
            });
            if !metadata.is_null() {
                gemini["usageMetadata"] = metadata;
            }
            gemini_to_openai_response(&gemini, "m")
        };
        assert!(body(Value::Null).get("usage").is_none());
        assert!(body(json!({})).get("usage").is_none());
        let partial = body(json!({"promptTokenCount": 7}));
        assert_eq!(partial["usage"]["prompt_tokens"], 7, "{partial}");
        assert!(
            partial["usage"].get("completion_tokens").is_none(),
            "{partial}"
        );
        let partial = body(json!({"candidatesTokenCount": 2}));
        assert_eq!(partial["usage"]["completion_tokens"], 2, "{partial}");
        assert!(partial["usage"].get("prompt_tokens").is_none(), "{partial}");
        let unreadable = body(json!({"promptTokenCount": 7, "candidatesTokenCount": "2"}));
        assert_eq!(
            unreadable["usage"]["completion_tokens"], "2",
            "{unreadable}"
        );
        assert!(
            vibe_router_core::read_canonical_usage(&unreadable["usage"]).unreadable,
            "{unreadable}"
        );
        let zero = body(json!({"promptTokenCount": 0, "candidatesTokenCount": 0}));
        assert_eq!(zero["usage"]["prompt_tokens"], 0, "{zero}");
        assert_eq!(zero["usage"]["completion_tokens"], 0, "{zero}");
        // Stream twin: an empty usageMetadata chunk states
        // nothing and mints no zero usage chunk.
        let mut s = GeminiToOpenAiStream::new("m");
        let out = s.push(
            &json!({"candidates": [{
                "content": {"role": "model", "parts": [{"text": "hi"}]},
                "finishReason": "STOP"}],
                "usageMetadata": {}})
            .to_string(),
        );
        assert!(!out.iter().any(|c| c.contains("\"usage\"")), "{out:?}");
    }

    #[test]
    fn response_maps_thought_tools_media_and_usage() {
        let out = gemini_to_openai_response(
            &json!({
                "responseId": "resp_1",
                "candidates": [{
                    "content": {"role": "model", "parts": [
                        {"text": "hmm", "thought": true, "thoughtSignature": "sig1"},
                        {"text": "look"},
                        {"inlineData": {"mimeType": "image/png", "data": "AAAA"}},
                        {"functionCall": {"name": "f", "args": {"x": 1}},
                         "thoughtSignature": "sig2"},
                        {"executableCode": {"language": "PYTHON", "code": "1+1"}}
                    ]},
                    "finishReason": "STOP"
                }],
                "usageMetadata": {"promptTokenCount": 10,
                                  "candidatesTokenCount": 5,
                                  "thoughtsTokenCount": 3,
                                  "cachedContentTokenCount": 4,
                                  "totalTokenCount": 18}
            }),
            "m",
        );
        let message = &out["choices"][0]["message"];
        assert_eq!(out["id"], "resp_1");
        assert_eq!(out["choices"][0]["finish_reason"], "tool_calls");
        assert_eq!(message["reasoning_content"], "hmm");
        assert_eq!(message["reasoning_signature"], "sig1");
        let content = message["content"].as_array().unwrap();
        assert_eq!(content[0]["text"], "look");
        assert_eq!(content[1]["type"], "image_url");
        assert_eq!(content[1]["image_url"]["url"], "data:image/png;base64,AAAA");
        assert!(
            content[2]["text"]
                .as_str()
                .unwrap()
                .contains("executableCode"),
            "{content:?}"
        );
        let call = &message["tool_calls"][0];
        assert_eq!(call["id"], "call_0");
        assert_eq!(call["function"]["name"], "f");
        assert_eq!(call["function"]["arguments"], "{\"x\":1}");
        assert_eq!(call["extra_content"]["google"]["thought_signature"], "sig2");
        assert_eq!(out["usage"]["prompt_tokens"], 10);
        // Completion = candidates + thoughts.
        assert_eq!(out["usage"]["completion_tokens"], 8);
        assert_eq!(out["usage"]["total_tokens"], 18);
        assert_eq!(out["usage"]["prompt_tokens_details"]["cached_tokens"], 4);
    }

    #[test]
    fn padded_and_blank_native_finish_reasons() {
        // Wave 73 audit: padded Gemini labels exact-matched
        // to locked `stop`: `" MAX_TOKENS "` hid truncation,
        // `" SAFETY "` hid filtering, `" STOP "` beside a
        // call never promoted; blank emitted an empty
        // stop_reason field absent never does.
        for (raw, expected) in [
            (" MAX_TOKENS ", "length"),
            (" SAFETY ", "content_filter"),
            (" STOP ", "stop"),
        ] {
            let out = gemini_to_openai_response(
                &json!({"candidates": [{"content": {"parts": [{"text": "hi"}]},
                                        "finishReason": raw}]}),
                "m",
            );
            assert_eq!(out["choices"][0]["finish_reason"], expected, "{raw}: {out}");
        }
        let call = gemini_to_openai_response(
            &json!({"candidates": [{"content": {"parts": [
                        {"functionCall": {"name": "f", "args": {}}}]},
                    "finishReason": " STOP "}]}),
            "m",
        );
        assert_eq!(call["choices"][0]["finish_reason"], "tool_calls", "{call}");
        let blank = gemini_to_openai_response(
            &json!({"candidates": [{"content": {"parts": [{"text": "hi"}]},
                                    "finishReason": "  "}]}),
            "m",
        );
        assert!(blank["choices"][0].get("stop_reason").is_none(), "{blank}");
        let mut s = GeminiToOpenAiStream::new("m");
        let out = s.push(
            &json!({"candidates": [{"content": {"parts": [{"text": "hi"}]},
                                    "finishReason": " MAX_TOKENS "}]})
            .to_string(),
        );
        assert!(
            out.iter()
                .any(|c| c.contains("\"finish_reason\":\"length\"")),
            "{out:?}"
        );
    }

    #[test]
    fn response_finish_reason_mapping() {
        for (raw, expected) in [
            ("STOP", "stop"),
            ("MAX_TOKENS", "length"),
            ("SAFETY", "content_filter"),
            ("RECITATION", "content_filter"),
            ("MALFORMED_FUNCTION_CALL", "stop"),
        ] {
            let out = gemini_to_openai_response(
                &json!({"candidates": [{
                    "content": {"parts": [{"text": "hi"}]},
                    "finishReason": raw
                }]}),
                "m",
            );
            assert_eq!(out["choices"][0]["finish_reason"], expected, "{raw}");
        }
    }

    #[test]
    fn stop_with_function_call_promotes_only_when_complete() {
        // Wave 57 batch B pin: STOP beside a named functionCall
        // is already a tool_calls finish (both shapes); a
        // nameless call, a truncation, a safety stop, and a
        // malformed-call finish never promote.
        let response = |part: Value, finish: &str| {
            gemini_to_openai_response(
                &json!({"candidates": [{
                    "content": {"parts": [part]},
                    "finishReason": finish
                }]}),
                "m",
            )["choices"][0]["finish_reason"]
                .clone()
        };
        let call = json!({"functionCall": {"name": "f", "args": {}}});
        assert_eq!(response(call.clone(), "STOP"), "tool_calls");
        assert_eq!(response(call.clone(), "MAX_TOKENS"), "length");
        assert_eq!(response(call.clone(), "SAFETY"), "content_filter");
        assert_eq!(response(call.clone(), "MALFORMED_FUNCTION_CALL"), "stop");
        // Wave 58 audit: promotion is allowlisted to STOP.
        // Every other terminal label beside a named call —
        // known non-stop reasons, an unknown/future label —
        // stays `stop`, never callable `tool_calls`.
        for finish in [
            "OTHER",
            "LANGUAGE",
            "FINISH_REASON_UNSPECIFIED",
            "IMAGE_OTHER",
            "NO_IMAGE",
            "SOME_FUTURE_REASON",
        ] {
            assert_eq!(response(call.clone(), finish), "stop", "{finish}");
        }
        // Wave 59 audit: the composed pipeline — translator
        // output through the generic normalizer — must also
        // stay `stop` (the allowlist was defeated downstream)
        // and the lock marker must not survive.
        let mut composed = gemini_to_openai_response(
            &json!({"candidates": [{
                "content": {"parts": [call.clone()]},
                "finishReason": "OTHER"
            }]}),
            "m",
        );
        assert!(!crate::finish::normalize_tool_finish_reason(&mut composed));
        assert_eq!(composed["choices"][0]["finish_reason"], "stop");
        assert!(composed["choices"][0]
            .get(crate::finish::FINISH_LOCKED_MARKER)
            .is_none());
        let nameless = json!({"functionCall": {"args": {}}});
        assert_eq!(response(nameless, "STOP"), "stop");
        // Whitespace-only name is not complete (wave 58).
        let blank = json!({"functionCall": {"name": "  ", "args": {}}});
        assert_eq!(response(blank, "STOP"), "stop");

        // Streaming: nameless call under STOP stays `stop`.
        let mut s = GeminiToOpenAiStream::new("m");
        let out = s.push(
            &json!({"candidates": [{
                "content": {"parts": [{"functionCall": {"args": {}}}]},
                "finishReason": "STOP"
            }]})
            .to_string(),
        );
        assert!(
            out.iter().any(|c| c.contains("\"finish_reason\":\"stop\"")),
            "{out:?}"
        );
        // Streaming: a named call under a non-STOP label
        // does not promote either (wave 58 allowlist).
        let mut s = GeminiToOpenAiStream::new("m");
        let out = s.push(
            &json!({"candidates": [{
                "content": {"parts": [{"functionCall": {"name": "f", "args": {}}}]},
                "finishReason": "OTHER"
            }]})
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
        // Wave 59 audit: composed streaming pipeline — the
        // generic stream normalizer must not re-promote the
        // locked terminal chunk, and strips the marker.
        let mut normalizer = crate::finish::ToolFinishStreamNormalizer::new();
        for raw in &out {
            let mut chunk: Value = serde_json::from_str(raw).unwrap();
            assert!(!normalizer.observe_chunk(&mut chunk), "{chunk}");
            assert!(
                !chunk
                    .to_string()
                    .contains("\"finish_reason\":\"tool_calls\""),
                "{chunk}"
            );
            assert!(
                !chunk
                    .to_string()
                    .contains(crate::finish::FINISH_LOCKED_MARKER),
                "{chunk}"
            );
        }
    }

    #[test]
    fn stream_deltas_usage_and_terminal() {
        let mut s = GeminiToOpenAiStream::new("m");
        let first = s.push(
            &json!({"responseId": "r1", "candidates": [{"content": {"parts": [
                {"text": "hmm", "thought": true},
                {"text": "Hel"}
            ]}}],
            "usageMetadata": {"promptTokenCount": 5, "candidatesTokenCount": 1}})
            .to_string(),
        );
        assert_eq!(first.len(), 1);
        let chunk: Value = serde_json::from_str(&first[0]).unwrap();
        assert_eq!(chunk["id"], "r1");
        assert_eq!(chunk["choices"][0]["delta"]["role"], "assistant");
        assert_eq!(chunk["choices"][0]["delta"]["content"], "Hel");
        assert_eq!(chunk["choices"][0]["delta"]["reasoning_content"], "hmm");

        let second = s.push(
            &json!({"candidates": [{"content": {"parts": [
                {"functionCall": {"name": "f", "args": {"x": 1}},
                 "thoughtSignature": "sig"},
                {"functionCall": {"name": "g", "args": {}}}
            ]}, "finishReason": "STOP"}],
            "usageMetadata": {"promptTokenCount": 5, "candidatesTokenCount": 4,
                              "thoughtsTokenCount": 2}})
            .to_string(),
        );
        // Delta + finish + usage; cumulative usage takes the last.
        assert_eq!(second.len(), 3, "{second:?}");
        let delta: Value = serde_json::from_str(&second[0]).unwrap();
        let calls = delta["choices"][0]["delta"]["tool_calls"]
            .as_array()
            .unwrap();
        assert_eq!(calls[0]["index"], 0);
        assert_eq!(calls[1]["index"], 1);
        assert_eq!(
            calls[0]["extra_content"]["google"]["thought_signature"],
            "sig"
        );
        assert_eq!(delta["choices"][0]["delta"]["reasoning_signature"], "sig");
        let finish: Value = serde_json::from_str(&second[1]).unwrap();
        assert_eq!(finish["choices"][0]["finish_reason"], "tool_calls");
        let usage: Value = serde_json::from_str(&second[2]).unwrap();
        assert_eq!(usage["usage"]["prompt_tokens"], 5);
        assert_eq!(usage["usage"]["completion_tokens"], 6);
        // Terminal: later chunks and finish() emit nothing.
        assert!(s
            .push(&json!({"candidates": [{"content": {"parts": [{"text": "late"}]}}]}).to_string())
            .is_empty());
        assert!(s.finish().is_empty());
    }

    #[test]
    fn stream_eof_without_finish_reason_is_truncation_error() {
        // Wave 31 M2: EOF without finishReason must not fake stop.
        let mut s = GeminiToOpenAiStream::new("m");
        s.push(&json!({"candidates": [{"content": {"parts": [{"text": "hi"}]}}]}).to_string());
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
    fn stream_error_payload_preserves_param() {
        // Wave 81 batch A: the typed error payload dropped
        // the stated `param`, so streamed clients could not
        // tell which field the upstream rejected.
        let mut s = GeminiToOpenAiStream::new("m");
        let out = s.push(
            &json!({"error": {"code": 400, "message": "bad temperature",
                              "status": "INVALID_ARGUMENT",
                              "param": "temperature"}})
            .to_string(),
        );
        let err: Value = serde_json::from_str(out.last().unwrap()).unwrap();
        assert_eq!(err["error"]["param"], "temperature", "{err}");
        assert_eq!(err["error"]["code"], 400, "{err}");
    }

    #[test]
    fn wave78_error_block_truncation_preserve_usage_and_code() {
        // Error after usage: usage chunk rides before the
        // error payload; the numeric code survives for
        // 429 classification/cooldown.
        let mut s = GeminiToOpenAiStream::new("m");
        s.push(
            &json!({"candidates": [{"content": {"parts": [{"text": "hi"}]}}],
                    "usageMetadata": {"promptTokenCount": 10,
                                      "candidatesTokenCount": 3}})
            .to_string(),
        );
        let out = s.push(
            &json!({"error": {"code": 429, "message": "quota",
                              "status": "RESOURCE_EXHAUSTED",
                              "retry_after": 9}})
            .to_string(),
        );
        assert_eq!(out.len(), 2, "usage + error: {out:?}");
        let usage: Value = serde_json::from_str(&out[0]).unwrap();
        assert_eq!(usage["usage"]["prompt_tokens"], 10, "{usage}");
        assert_eq!(usage["usage"]["completion_tokens"], 3, "{usage}");
        let err: Value = serde_json::from_str(&out[1]).unwrap();
        assert_eq!(err["error"]["code"], 429, "{err}");
        assert_eq!(err["error"]["retry_after"], 9, "{err}");

        // Same-chunk usageMetadata beside a block: the block
        // branch ran before capture and dropped it.
        let mut s = GeminiToOpenAiStream::new("m");
        let out = s.push(
            &json!({"promptFeedback": {"blockReason": "SAFETY"},
                    "usageMetadata": {"promptTokenCount": 10,
                                      "candidatesTokenCount": 0}})
            .to_string(),
        );
        assert_eq!(out.len(), 2, "usage + block error: {out:?}");
        assert!(out[0].contains("\"prompt_tokens\":10"), "{out:?}");
        assert!(out[1].contains("SAFETY"), "{out:?}");

        // Truncation via finish(): usage survives beside
        // the truncation error.
        let mut s = GeminiToOpenAiStream::new("m");
        s.push(
            &json!({"candidates": [{"content": {"parts": [{"text": "hi"}]}}],
                    "usageMetadata": {"promptTokenCount": 10,
                                      "candidatesTokenCount": 3}})
            .to_string(),
        );
        let tail = s.finish();
        assert_eq!(tail.len(), 2, "usage + truncation: {tail:?}");
        assert!(tail[0].contains("\"prompt_tokens\":10"), "{tail:?}");
        assert!(tail[1].contains("truncated"), "{tail:?}");

        // `error: false` / empty error beside a usable
        // candidate is a success envelope, not terminal.
        for error in [json!(false), json!({}), json!("")] {
            let mut s = GeminiToOpenAiStream::new("m");
            let out = s.push(
                &json!({"error": error,
                        "candidates": [{"content": {"parts": [{"text": "hi"}]},
                                        "finishReason": "STOP"}]})
                .to_string(),
            );
            assert!(
                out.iter().any(|c| c.contains("hi")),
                "error {error} beside content must convert: {out:?}"
            );
            assert!(
                !out.iter().any(|c| c.contains("\"error\"")),
                "error {error} beside content must not error: {out:?}"
            );
        }
    }

    #[test]
    fn stream_eof_finish_and_error_and_block() {
        let mut s = GeminiToOpenAiStream::new("m");
        s.push(
            &json!({"candidates": [{"content": {"parts": [{"text": "hi"}]}}],
                    "usageMetadata": {"promptTokenCount": 2,
                                      "candidatesTokenCount": 1}})
            .to_string(),
        );
        // EOF without finishReason is truncation (wave 31 M2):
        // known usage, then one error payload, no fabricated
        // stop terminal (wave 78 audit).
        let tail = s.finish();
        assert_eq!(tail.len(), 2, "{tail:?}");
        assert!(tail[0].contains("\"prompt_tokens\":2"), "{tail:?}");
        assert!(tail[1].contains("truncated"), "{tail:?}");
        assert!(s.finish().is_empty());

        let mut s = GeminiToOpenAiStream::new("m");
        let out =
            s.push(&json!({"error": {"message": "boom", "status": "UNAVAILABLE"}}).to_string());
        assert_eq!(out.len(), 1);
        assert!(out[0].contains("boom"), "{out:?}");
        assert!(s.finish().is_empty());

        let mut s = GeminiToOpenAiStream::new("m");
        let out = s.push(
            &json!({"promptFeedback": {"blockReason": "SAFETY",
                                       "blockReasonMessage": "nope"}})
            .to_string(),
        );
        assert!(
            out[0].contains("SAFETY") && out[0].contains("nope"),
            "{out:?}"
        );
        assert!(s.finish().is_empty());
    }
}
