//! OpenAI -> Anthropic translation for *upstream* providers that speak the
//! Anthropic Messages protocol natively.
//!
//! The routing core always carries an OpenAI-shaped body. When a provider's
//! configured `format` is `anthropic`, the transport converts the request to
//! `/v1/messages` shape on the way out and converts the response (JSON or SSE)
//! back to OpenAI shape on the way in, so health/usage/classification all keep
//! working unchanged.
//!
//! Conversion failures are loud: content this translator cannot express
//! in Anthropic shape (audio input, unknown part types, an empty
//! history) returns `Err`, and the transport treats that as
//! not-contacted so a combo can fail over to a candidate that can
//! serve it — instead of silently dropping the content and sending a
//! mutilated request upstream.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};

use crate::anthropic::{
    ensure_object_schema, reasoning_text, MAX_TOOL_CALLS_PER_STREAM, MAX_TOOL_ID_BYTES,
    MAX_TOOL_NAME_BYTES,
};
use crate::common::{
    allowed_tools_parts, base64_decode, copy_cache_control, effort_to_budget,
    explicit_reasoning_effort, history_tool_input, is_server_tool_block,
    openai_error_payload_typed, reject_inexpressible, server_tool_placeholder, stated_token,
    tool_choice_entry_name, validate_canonical_tool_choice, StatedToken,
};

/// Total retained block-start tool input across a stream
/// (wave 78 audit): the per-block dedup copy is bounded in
/// aggregate, not just by the 256-block count — 256 blocks
/// carrying multi-MiB inputs retained ~1 GiB. Inputs past
/// the cap still emit as arguments; only the dedup copy is
/// dropped, and every entry evicts after its first delta
/// or at block stop.
const MAX_START_INPUT_BYTES_TOTAL: usize = 4 * 1024 * 1024;

/// Convert an OpenAI chat-completions request to an Anthropic Messages request.
pub fn openai_to_anthropic_request(openai: &Value) -> Result<Value, String> {
    let model = openai
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default();

    // Inexpressible request fields fail loudly (the transport
    // treats Err as not-contacted and the combo fails over)
    // instead of silently changing semantics: the shared set
    // (multiple choices, legacy functions, logit bias, logprobs,
    // non-text modalities, audio/prediction, non-default
    // verbosity, safety_identifier, prompt_cache_key, non-auto
    // service_tier), schema-less JSON mode, and sampling controls
    // Anthropic has no equivalent for (seed, penalties). No-op
    // values (n: 1, zero penalties) are expressible and pass.
    // A required/named `tool_choice` with no declared tools is
    // likewise loud, never a silent `auto`.
    reject_inexpressible(openai, "Anthropic")?;
    validate_canonical_tool_choice(openai)?;
    if let Some(format) = openai.get("response_format").filter(|v| !v.is_null()) {
        // Wave 48 audit: an unknown type was silently dropped
        // (Gemini/Ollama already Err), and a null/non-object
        // schema was forwarded into `output_config.format`.
        match format.get("type").and_then(Value::as_str) {
            Some("text") | None if format.is_object() => {}
            Some("json_object") => {
                return Err(
                    "`response_format: json_object` cannot be expressed in Anthropic shape \
                     (a JSON schema is required)"
                        .to_string(),
                );
            }
            Some("json_schema")
                if !format
                    .get("json_schema")
                    .and_then(|j| j.get("schema"))
                    .is_some_and(Value::is_object) =>
            {
                return Err(
                    "`response_format: json_schema` without a schema object cannot be \
                     expressed in Anthropic shape"
                        .to_string(),
                );
            }
            Some("json_schema") => {}
            Some(other) => {
                return Err(format!(
                    "`response_format: {other}` cannot be expressed in Anthropic shape"
                ));
            }
            None => {
                return Err(
                    "`response_format` must be an object; a non-object `response_format` \
                     cannot be expressed in Anthropic shape"
                        .to_string(),
                );
            }
        }
    }
    if openai.get("seed").is_some_and(|v| !v.is_null()) {
        return Err("`seed` cannot be expressed in Anthropic shape".to_string());
    }
    for field in ["presence_penalty", "frequency_penalty"] {
        if let Some(v) = openai.get(field).and_then(Value::as_f64) {
            if v != 0.0 {
                return Err(format!("`{field}` cannot be expressed in Anthropic shape"));
            }
        }
    }

    // Verbatim system blocks preserved from an Anthropic client win
    // over reconstructing from canonical system messages.
    let mut system_blocks: Vec<Value> = Vec::new();
    let verbatim_system = openai
        .get("_vibe_system_blocks")
        .and_then(Value::as_array)
        .cloned();
    let mut messages: Vec<Value> = Vec::new();
    // Turns already emitted from `_vibe_anthropic_blocks`; the other
    // canonical messages of the same turn are duplicates of it.
    let mut emitted_turns: HashSet<u64> = HashSet::new();
    // Synthesized tool ids must be unique across the whole
    // history, not per message: two turns each minting `toolu_0`
    // (or `call_<name>`) would alias distinct calls.
    let mut synth_tool_counter: usize = 0;
    let mut function_call_counts: HashMap<String, usize> = HashMap::new();
    let mut function_result_counts: HashMap<String, usize> = HashMap::new();

    if let Some(msgs) = openai.get("messages").and_then(Value::as_array) {
        for msg in msgs {
            if let Some(turn) = msg.get("_vibe_turn").and_then(Value::as_u64) {
                if emitted_turns.contains(&turn) {
                    continue;
                }
                if let Some(blocks) = msg.get("_vibe_anthropic_blocks") {
                    let role = match msg.get("_vibe_anthropic_role").and_then(Value::as_str) {
                        Some("assistant") => "assistant",
                        // Anthropic messages are user/assistant only;
                        // a preserved system/tool turn replays as user.
                        _ => "user",
                    };
                    let mut message = json!({"role": role, "content": blocks});
                    // Message-level extra fields preserved
                    // at Anthropic ingress (wave 84 batch
                    // D) restore onto the message object;
                    // they never overwrite role/content.
                    if let Some(fields) = msg
                        .get("_vibe_anthropic_message_fields")
                        .and_then(Value::as_object)
                    {
                        for (field, value) in fields {
                            if !field.starts_with("_vibe_") && message.get(field).is_none() {
                                message[field] = value.clone();
                            }
                        }
                    }
                    messages.push(message);
                    emitted_turns.insert(turn);
                    continue;
                }
            }
            let role = msg.get("role").and_then(Value::as_str).unwrap_or("user");
            match role {
                // `developer` is OpenAI's newer spelling of the
                // system role; Anthropic has only `system`. Demoting
                // it to `user` (the old behaviour) both lost its
                // priority and broke alternation.
                "system" | "developer" => {
                    if verbatim_system.is_none() {
                        system_blocks.extend(system_content_blocks(msg.get("content"))?);
                    }
                }
                "tool" | "function" => {
                    let tool_call_id = if role == "function" {
                        // Legacy function calling pairs by name;
                        // the occurrence count keeps repeated
                        // same-name calls distinct and paired.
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
                    if tool_call_id.is_empty() || tool_call_id == "call__0" {
                        return Err("tool message without `tool_call_id` cannot be expressed \
                             as an Anthropic tool_result"
                            .to_string());
                    }
                    let content = tool_result_content(msg.get("content"))?;
                    let mut block = json!({
                        "type": "tool_result",
                        "tool_use_id": tool_call_id,
                        "content": content
                    });
                    if msg.get("is_error").and_then(Value::as_bool) == Some(true)
                        || msg.get("_vibe_is_error").and_then(Value::as_bool) == Some(true)
                    {
                        block["is_error"] = json!(true);
                    }
                    copy_cache_control(msg, &mut block);
                    messages.push(json!({"role": "user", "content": [block]}));
                }
                "assistant" => {
                    if let Some(blocks) =
                        assistant_blocks(msg, &mut synth_tool_counter, &mut function_call_counts)?
                    {
                        messages.push(json!({"role": "assistant", "content": blocks}));
                    }
                }
                _ => {
                    // user (or unknown): string or multimodal array.
                    let content = msg.get("content").cloned().unwrap_or(Value::Null);
                    let blocks = openai_user_content_to_anthropic(&content)?;
                    // An empty user turn (empty string, only empty
                    // text parts) is dropped rather than emitted as
                    // an empty text block Anthropic rejects.
                    if !blocks.is_empty() {
                        messages.push(json!({"role": "user", "content": blocks}));
                    }
                }
            }
        }
    }

    // Anthropic requires user/assistant alternation. OpenAI histories
    // routinely carry consecutive same-role messages (parallel tool
    // replies become consecutive user tool_result messages; a user
    // image turn after them likewise), so merge neighbours by
    // concatenating their content blocks in order.
    let mut messages = merge_consecutive_same_role(messages);

    if messages.is_empty() {
        return Err("request has no messages that can be expressed in Anthropic shape".to_string());
    }
    // Anthropic requires the first message to be from the user. A
    // history starting with the assistant (legal OpenAI shape) gets
    // a minimal synthetic user turn instead of an upstream 400; the
    // assistant context itself is preserved.
    if messages[0].get("role").and_then(Value::as_str) == Some("assistant") {
        messages.insert(
            0,
            json!({"role": "user", "content": [{"type": "text", "text": "."}]}),
        );
    }

    let mut req = json!({"model": model, "messages": messages});
    if let Some(blocks) = verbatim_system {
        req["system"] = Value::Array(blocks);
    } else if !system_blocks.is_empty() {
        // Keep the plain-string shape when every block is uncached
        // text; cache breakpoints need the block array.
        let plain = system_blocks.iter().all(|b| {
            b.get("cache_control").is_none()
                && b.get("type").and_then(Value::as_str) == Some("text")
        });
        if plain {
            req["system"] = json!(system_blocks
                .iter()
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n"));
        } else {
            req["system"] = json!(system_blocks);
        }
    }
    // Anthropic requires `max_tokens`; when the client omitted
    // it a default must be fabricated (4096). The one explicit
    // zero that is expressible is a cache pre-warm, and only
    // with the internal `_vibe_prewarm` marker the Anthropic
    // translator sets for that exact spelling: marker + `0`
    // emits `0` (never the 4096 default), a bare `0` without
    // the marker (an OpenAI-shaped client's zero) stays loud,
    // and a marker whose `max_tokens` is missing or positive
    // is an internal inconsistency, also loud — a pre-warm
    // must never silently become a generating request.
    let prewarm = openai.get("_vibe_prewarm").and_then(Value::as_bool) == Some(true);
    if prewarm {
        // Defense in depth, mirroring the ingress refusals in
        // canonical spelling: a transform or a future caller
        // must not smuggle an output-requiring combination
        // into a zero-output request.
        if openai.get("stream").and_then(Value::as_bool) == Some(true) {
            return Err(
                "`max_tokens: 0` cache pre-warm cannot be combined with `stream: true`".to_string(),
            );
        }
        if let Some(thinking) = openai.get("_vibe_thinking").filter(|v| !v.is_null()) {
            if thinking.get("type").and_then(Value::as_str) != Some("disabled") {
                return Err(
                    "`max_tokens: 0` cache pre-warm cannot be combined with enabled thinking"
                        .to_string(),
                );
            }
        }
        let structured = openai
            .get("_vibe_output_config")
            .and_then(|config| config.get("format"))
            .is_some_and(|format| !format.is_null())
            || matches!(
                openai
                    .get("response_format")
                    .and_then(|format| format.get("type"))
                    .and_then(Value::as_str),
                Some("json_schema" | "json_object")
            );
        if structured {
            return Err(
                "`max_tokens: 0` cache pre-warm cannot be combined with structured outputs"
                    .to_string(),
            );
        }
        let forced_tool_choice = match openai.get("tool_choice") {
            Some(Value::String(kind)) => matches!(kind.as_str(), "required" | "any"),
            Some(choice) => {
                matches!(
                    choice.get("type").and_then(Value::as_str),
                    Some("function" | "custom" | "tool" | "any" | "required")
                ) || allowed_tools_parts(choice)
                    .and_then(|(mode, _)| mode)
                    .and_then(Value::as_str)
                    == Some("required")
            }
            None => false,
        };
        if forced_tool_choice {
            return Err(
                "`max_tokens: 0` cache pre-warm cannot be combined with a forced `tool_choice`"
                    .to_string(),
            );
        }
    }
    let stated_max_tokens = openai.get("max_tokens").and_then(Value::as_u64);
    let max_tokens = if prewarm {
        match stated_max_tokens {
            Some(0) => 0,
            _ => {
                return Err(
                    "cache pre-warm marker without `max_tokens: 0` cannot be expressed in Anthropic shape"
                        .to_string(),
                )
            }
        }
    } else {
        let max_tokens = stated_max_tokens
            .or_else(|| openai.get("max_completion_tokens").and_then(Value::as_u64));
        if max_tokens == Some(0) {
            return Err("`max_tokens: 0` cannot be expressed in Anthropic shape".to_string());
        }
        max_tokens.unwrap_or(4096)
    };
    req["max_tokens"] = json!(max_tokens);

    // Anthropic-only request fields preserved through canonical
    // form by an Anthropic client round-trip verbatim.
    for (canonical, anthropic) in [
        ("_vibe_service_tier", "service_tier"),
        ("_vibe_container", "container"),
        ("_vibe_mcp_servers", "mcp_servers"),
        ("_vibe_context_management", "context_management"),
    ] {
        if let Some(value) = openai.get(canonical) {
            req[anthropic] = value.clone();
        }
    }
    // A direct `service_tier` in Anthropic vocabulary passes;
    // OpenAI's values (default/flex/priority) were already
    // refused loudly by `reject_inexpressible` above.
    if req.get("service_tier").is_none() {
        if let Some(tier) = openai.get("service_tier").and_then(Value::as_str) {
            if matches!(tier, "auto" | "standard_only") {
                req["service_tier"] = json!(tier);
            }
        }
    }
    // Unenumerated Anthropic top-level fields preserved by an
    // Anthropic client restore verbatim (`cache_control`,
    // `inference_geo`, `speed`, `diagnostics`, …).
    // They never overwrite a field this converter produced, and
    // router-internal `_vibe_*` keys inside the bag are skipped.
    if let Some(fields) = openai
        .get("_vibe_anthropic_fields")
        .and_then(Value::as_object)
    {
        for (field, value) in fields {
            if !field.starts_with("_vibe_") && req.get(field).is_none() {
                req[field] = value.clone();
            }
        }
    }
    // A canonical top-level `cache_control` (OpenAI-shaped
    // client) is Anthropic's top-level cache breakpoint.
    if req.get("cache_control").is_none() {
        if let Some(cc) = openai.get("cache_control").filter(|v| !v.is_null()) {
            req["cache_control"] = cc.clone();
        }
    }

    // Anthropic temperature/top_p ranges are 0..=1; OpenAI clients
    // send temperature up to 2. Clamp instead of forwarding a value
    // the upstream 400s on.
    if let Some(t) = openai.get("temperature").and_then(Value::as_f64) {
        req["temperature"] = json!(t.clamp(0.0, 1.0));
    }
    if let Some(p) = openai.get("top_p").and_then(Value::as_f64) {
        req["top_p"] = json!(p.clamp(0.0, 1.0));
    }
    if let Some(k) = openai.get("top_k").and_then(Value::as_u64) {
        req["top_k"] = json!(k);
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
    // Anthropic `metadata` carries only `user_id`; OpenAI's
    // top-level `user` is the same identifier in other spelling.
    let user_id = openai
        .get("metadata")
        .and_then(|m| m.get("user_id"))
        .and_then(Value::as_str)
        .or_else(|| openai.get("user").and_then(Value::as_str));
    if let Some(user_id) = user_id {
        req["metadata"] = json!({"user_id": user_id});
    }

    // Thinking: the exact config preserved from an Anthropic client
    // wins. Otherwise an explicit OpenAI `reasoning_effort` maps to
    // a thinking budget — clamped below `max_tokens` (Anthropic
    // requires budget < max_tokens, minimum 1024) and skipped when
    // the client also set a temperature other than 1, which
    // Anthropic rejects in combination with thinking; in that
    // conflict the client's sampling choice wins and no thinking is
    // synthesized.
    // `reasoning_effort` may also arrive nested (`reasoning:
    // {effort}`); "none" is an explicit disable and wins over a
    // preserved thinking config — it must not be upgraded.
    // Normalized (trim + lowercase) like the Gemini/Ollama
    // converters: a case-variant "None" is the explicit
    // disable, not an unknown level to drop silently.
    let reasoning_effort = explicit_reasoning_effort(openai);
    if reasoning_effort.as_deref() == Some("none") {
        req["thinking"] = json!({"type": "disabled"});
    } else if let Some(thinking) = openai.get("_vibe_thinking") {
        if thinking.is_object() {
            req["thinking"] = thinking.clone();
        }
    } else if let Some(effort) = reasoning_effort.as_deref() {
        // An unknown level is loud here, as toward Gemini and
        // Ollama — it used to vanish silently. (When the
        // model's declared levels are known, coercion has
        // already stripped it and signalled the drop instead.)
        let Some(budget) = effort_to_budget(effort) else {
            return Err(format!(
                "`reasoning_effort: {effort}` cannot be expressed in Anthropic shape"
            ));
        };
        let temperature_ok = openai
            .get("temperature")
            .and_then(Value::as_f64)
            .is_none_or(|t| (t - 1.0).abs() < f64::EPSILON);
        // Skipped thinking (temperature conflict, or no room
        // for the minimum budget under max_tokens) is signalled
        // as a dropped `reasoning_effort` — see dropped.rs.
        if temperature_ok {
            let budget = budget.min(max_tokens.saturating_sub(1));
            if budget >= 1024 {
                req["thinking"] = json!({"type": "enabled", "budget_tokens": budget});
                // Anthropic requires temperature 1 (or unset)
                // with thinking; pin it explicitly when the
                // client set it to 1 already it is unchanged.
                if req.get("temperature").is_some() {
                    req["temperature"] = json!(1.0);
                }
            }
        }
    }
    // `output_config`: verbatim when preserved; otherwise a
    // `response_format` JSON-schema request maps onto it. A
    // `json_object` response format has no Anthropic equivalent
    // (the format requires a schema) and is not synthesized.
    if let Some(output_config) = openai.get("_vibe_output_config") {
        if output_config.is_object() {
            let mut output_config = output_config.clone();
            // A "none" effort strips the preserved effort too.
            if reasoning_effort.as_deref() == Some("none") {
                if let Some(obj) = output_config.as_object_mut() {
                    obj.remove("effort");
                }
            }
            if output_config.as_object().is_some_and(|obj| !obj.is_empty()) {
                req["output_config"] = output_config;
            }
        }
    } else if let Some(format) = openai.get("response_format") {
        if format.get("type").and_then(Value::as_str) == Some("json_schema") {
            if let Some(schema) = format.get("json_schema").and_then(|j| j.get("schema")) {
                req["output_config"] = json!({
                    "format": {"type": "json_schema", "schema": schema}
                });
            }
        }
    }

    let mut tool_names: Vec<String> = Vec::new();
    if let Some(tools) = openai.get("tools").and_then(Value::as_array) {
        let mut anth_tools = Vec::new();
        for t in tools {
            if let Some(verbatim) = t.get("_vibe_anthropic_tool") {
                let name = verbatim
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if name.is_empty() {
                    return Err(
                        "tool without a name cannot be expressed in Anthropic shape".to_string()
                    );
                }
                if tool_names.iter().any(|n| n == name) {
                    return Err(format!(
                        "duplicate tool name `{name}` cannot be expressed in Anthropic shape"
                    ));
                }
                tool_names.push(name.to_string());
                anth_tools.push(verbatim.clone());
                continue;
            }
            // Non-function tools (`web_search_preview`, `file_search`,
            // …) have no Anthropic tool shape: loud `Err` like
            // Gemini/Ollama, so the combo fails over instead of
            // silently serving without the tool the client asked for.
            let kind = t.get("type").and_then(Value::as_str).unwrap_or("function");
            if kind != "function" {
                return Err(format!(
                    "tool of type `{kind}` cannot be expressed in Anthropic shape"
                ));
            }
            let func = t.get("function").cloned().unwrap_or(json!({}));
            let name = func.get("name").and_then(Value::as_str).unwrap_or_default();
            if name.is_empty() {
                return Err(
                    "tool without a function name cannot be expressed in Anthropic shape"
                        .to_string(),
                );
            }
            if tool_names.iter().any(|n| n == name) {
                return Err(format!(
                    "duplicate tool name `{name}` cannot be expressed in Anthropic shape"
                ));
            }
            let desc = func
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let mut schema = func.get("parameters").cloned().unwrap_or(json!({}));
            ensure_object_schema(&mut schema).map_err(|e| format!("tool `{name}`: {e}"))?;
            let mut tool = json!({"name": name, "description": desc, "input_schema": schema});
            if let Some(strict) = func.get("strict").and_then(Value::as_bool) {
                tool["strict"] = json!(strict);
            }
            copy_cache_control(t, &mut tool);
            tool_names.push(name.to_string());
            anth_tools.push(tool);
        }
        // `allowed_tools` has no Anthropic spelling; enforce it
        // by construction (filter the tool list, mode becomes
        // the choice), exactly as the Responses surface does.
        if let Some(allowed) = allowed_tool_names(openai.get("tool_choice")) {
            anth_tools.retain(|tool| {
                tool.get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|name| allowed.iter().any(|n| n == name))
            });
        }
        if !anth_tools.is_empty() {
            req["tools"] = json!(anth_tools);
        }
    }

    // `validate_canonical_tool_choice` above already refused a
    // required/named choice with no (or undeclared) tools, so a
    // named choice here always names a declared tool.
    let mut choice = openai
        .get("tool_choice")
        .and_then(openai_tool_choice_to_anthropic);
    // `parallel_tool_calls: false` is OpenAI's spelling of
    // Anthropic's `tool_choice.disable_parallel_tool_use`.
    if openai.get("parallel_tool_calls").and_then(Value::as_bool) == Some(false) {
        let mut c = choice.unwrap_or_else(|| json!({"type": "auto"}));
        c["disable_parallel_tool_use"] = json!(true);
        choice = Some(c);
    }
    if let Some(choice) = choice {
        req["tool_choice"] = choice;
    }

    Ok(req)
}

/// Canonical system/developer message content → Anthropic system
/// text blocks (cache breakpoints preserved on the blocks).
fn system_content_blocks(content: Option<&Value>) -> Result<Vec<Value>, String> {
    let mut blocks = Vec::new();
    match content {
        Some(Value::String(s)) => {
            if !s.is_empty() {
                blocks.push(json!({"type": "text", "text": s}));
            }
        }
        Some(Value::Array(parts)) => {
            for part in parts {
                match part.get("type").and_then(Value::as_str).unwrap_or("") {
                    "text" | "input_text" | "output_text" => {
                        if let Some(t) = part.get("text").and_then(Value::as_str) {
                            if !t.is_empty() {
                                let mut block = json!({"type": "text", "text": t});
                                copy_cache_control(part, &mut block);
                                blocks.push(block);
                            }
                        }
                    }
                    other => {
                        return Err(format!(
                            "system content part of type `{other}` cannot be expressed \
                             in Anthropic shape"
                        ));
                    }
                }
            }
        }
        _ => {}
    }
    Ok(blocks)
}

/// Canonical assistant message → Anthropic content blocks, or `None`
/// for an empty assistant turn (dropped rather than emitted as an
/// empty text block, which Anthropic rejects).
fn assistant_blocks(
    msg: &Value,
    synth_tool_counter: &mut usize,
    function_call_counts: &mut HashMap<String, usize>,
) -> Result<Option<Vec<Value>>, String> {
    let mut blocks: Vec<Value> = Vec::new();
    // Thinking first: verbatim preserved blocks (with signatures)
    // when present, else the reasoning text as one unsigned block.
    if let Some(thinking) = msg.get("_vibe_thinking_blocks").and_then(Value::as_array) {
        blocks.extend(thinking.iter().cloned());
    } else if let Some(reasoning) = reasoning_text(msg) {
        if !reasoning.is_empty() {
            let signature = msg
                .get("reasoning_signature")
                .and_then(Value::as_str)
                .unwrap_or("");
            blocks.push(json!({
                "type": "thinking",
                "thinking": reasoning,
                "signature": signature
            }));
        }
    }
    match msg.get("content") {
        Some(Value::String(s)) => {
            if !s.is_empty() {
                blocks.push(json!({"type": "text", "text": s}));
            }
        }
        Some(Value::Array(parts)) => {
            for part in parts {
                match part.get("type").and_then(Value::as_str).unwrap_or("") {
                    "text" | "input_text" | "output_text" => {
                        if let Some(t) = part.get("text").and_then(Value::as_str) {
                            if !t.is_empty() {
                                let mut block = json!({"type": "text", "text": t});
                                copy_cache_control(part, &mut block);
                                if let Some(citations) = part.get("citations") {
                                    block["citations"] = citations.clone();
                                }
                                blocks.push(block);
                            }
                        }
                    }
                    "refusal" => {
                        if let Some(t) = part.get("refusal").and_then(Value::as_str) {
                            if !t.is_empty() {
                                blocks.push(json!({"type": "text", "text": t}));
                            }
                        }
                    }
                    "thinking" => blocks.push(part.clone()),
                    "redacted_thinking" => blocks.push(part.clone()),
                    other => {
                        return Err(format!(
                            "assistant content part of type `{other}` cannot be expressed \
                             in Anthropic shape"
                        ));
                    }
                }
            }
        }
        _ => {}
    }
    if let Some(refusal) = msg.get("refusal").and_then(Value::as_str) {
        if !refusal.is_empty() {
            blocks.push(json!({"type": "text", "text": refusal}));
        }
    }
    if let Some(tcs) = msg.get("tool_calls").and_then(Value::as_array) {
        for tc in tcs.iter() {
            let kind = tc.get("type").and_then(Value::as_str).unwrap_or("function");
            let (name, input) = match kind {
                "function" => {
                    let func = tc.get("function").cloned().unwrap_or(json!({}));
                    let name = func
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    (name, history_tool_input(func.get("arguments")))
                }
                "custom" => {
                    let custom = tc.get("custom").cloned().unwrap_or(json!({}));
                    let name = custom
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let input = custom.get("input").cloned().unwrap_or(json!(""));
                    (name, json!({"input": input}))
                }
                other => {
                    return Err(format!(
                        "tool call of type `{other}` cannot be expressed in Anthropic shape"
                    ));
                }
            };
            if name.is_empty() {
                return Err("tool call without a function name cannot be expressed \
                     as an Anthropic tool_use"
                    .to_string());
            }
            let id = tc
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| {
                    let id = format!("toolu_{synth_tool_counter}");
                    *synth_tool_counter += 1;
                    id
                });
            let mut block = json!({"type": "tool_use", "id": id, "name": name, "input": input});
            copy_cache_control(tc, &mut block);
            blocks.push(block);
        }
    }
    // Legacy `function_call` on the assistant message. The id
    // carries the occurrence count so repeated same-name calls
    // stay distinct and pair with their function-role results.
    if let Some(call) = msg.get("function_call") {
        let name = call.get("name").and_then(Value::as_str).unwrap_or_default();
        if !name.is_empty() {
            let count = function_call_counts.entry(name.to_string()).or_insert(0);
            let id = format!("call_{name}_{count}");
            *count += 1;
            blocks.push(json!({
                "type": "tool_use",
                "id": id,
                "name": name,
                "input": history_tool_input(call.get("arguments"))
            }));
        }
    }
    if blocks.is_empty() {
        return Ok(None);
    }
    Ok(Some(blocks))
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
/// converts `image_url`/`file` parts to image/document blocks
/// (Anthropic tool_result content may carry both), instead of
/// dropping everything that is not a bare string.
fn tool_result_content(content: Option<&Value>) -> Result<Value, String> {
    match content {
        Some(Value::String(s)) => Ok(json!(s)),
        Some(Value::Array(parts)) => {
            let blocks = openai_user_content_to_anthropic(&Value::Array(parts.clone()))?;
            // Keep the block array when any block is non-text OR
            // carries a cache breakpoint: collapsing to a plain
            // string would drop the breakpoint's position.
            let keep_blocks = blocks.iter().any(|b| {
                b.get("type").and_then(Value::as_str) != Some("text")
                    || b.get("cache_control").is_some()
            });
            if keep_blocks {
                Ok(json!(blocks))
            } else {
                // Text-only: keep the established plain-string shape.
                Ok(json!(blocks
                    .iter()
                    .filter_map(|b| b.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n")))
            }
        }
        _ => Ok(json!("")),
    }
}

/// Canonical user content → Anthropic blocks. Empty text parts are
/// dropped (Anthropic rejects empty text blocks); part types with no
/// Anthropic shape are a loud `Err`, never a silent drop.
fn openai_user_content_to_anthropic(content: &Value) -> Result<Vec<Value>, String> {
    if let Some(s) = content.as_str() {
        if s.is_empty() {
            return Ok(Vec::new());
        }
        return Ok(vec![json!({"type": "text", "text": s})]);
    }
    let mut blocks = Vec::new();
    if let Some(parts) = content.as_array() {
        for part in parts {
            let kind = part.get("type").and_then(Value::as_str).unwrap_or("");
            let mut block = match kind {
                "text" | "input_text" | "output_text" => {
                    let Some(t) = part.get("text").and_then(Value::as_str) else {
                        continue;
                    };
                    // An empty text part is dropped — unless it
                    // carries a cache breakpoint, whose position
                    // is the whole point of the part.
                    if t.is_empty() && part.get("cache_control").is_none() {
                        continue;
                    }
                    let mut block = json!({"type": "text", "text": t});
                    if let Some(citations) = part.get("citations") {
                        block["citations"] = citations.clone();
                    }
                    block
                }
                "image_url" => {
                    let url = part
                        .get("image_url")
                        .and_then(|i| i.get("url"))
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    image_block_from_url(url).ok_or_else(|| {
                        "image_url part without a usable URL cannot be expressed \
                         in Anthropic shape"
                            .to_string()
                    })?
                }
                "input_image" => {
                    // A `file_id` here is always OpenAI-client
                    // origin (an Anthropic client's file image is
                    // verbatim-preserved and never reaches this
                    // converter): forwarding it into Anthropic's
                    // Files namespace earns an upstream 400, so fail
                    // loudly and let the combo fail over. An empty
                    // file_id is absent, not a shadow over a usable
                    // image_url in the same part.
                    if part
                        .get("file_id")
                        .and_then(Value::as_str)
                        .is_some_and(|file_id| !file_id.is_empty())
                    {
                        return Err("input_image `file_id` cannot be expressed in Anthropic \
                             shape (an OpenAI file id is meaningless in Anthropic's \
                             Files namespace)"
                            .to_string());
                    }
                    let url = part
                        .get("image_url")
                        .and_then(|u| u.as_str().or_else(|| u.get("url").and_then(Value::as_str)))
                        .unwrap_or_default();
                    image_block_from_url(url).ok_or_else(|| {
                        "input_image part without a usable URL cannot be expressed \
                         in Anthropic shape"
                            .to_string()
                    })?
                }
                "file" | "input_file" => document_block_from_file_part(part)?,
                // Anthropic-shaped blocks a client may send verbatim
                // in an OpenAI-shaped body.
                "document" | "search_result" | "image" => part.clone(),
                "tool_result" => part.clone(),
                other => {
                    return Err(format!(
                        "content part of type `{other}` cannot be expressed \
                         in Anthropic shape"
                    ));
                }
            };
            copy_cache_control(part, &mut block);
            blocks.push(block);
        }
    }
    Ok(blocks)
}

fn image_block_from_url(url: &str) -> Option<Value> {
    if let Some(rest) = url.strip_prefix("data:") {
        // data:<media>[;params];base64,<data> — normalize the
        // media type (case, parameters) and validate it:
        // Anthropic accepts only jpeg/png/gif/webp images, and
        // forwarding `IMAGE/PNG;charset=...` or a TIFF verbatim
        // earns an upstream 400 instead of a loud local Err.
        let (meta, data) = rest.split_once(";base64,")?;
        let media_type = meta
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        if !matches!(
            media_type.as_str(),
            "image/jpeg" | "image/png" | "image/gif" | "image/webp"
        ) {
            return None;
        }
        return Some(
            json!({"type": "image", "source": {"type": "base64", "media_type": media_type, "data": data}}),
        );
    }
    // Only http(s) URLs are expressible as Anthropic URL sources.
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return None;
    }
    Some(json!({"type": "image", "source": {"type": "url", "url": url}}))
}

/// OpenAI `file`/`input_file` part → Anthropic `document` block.
fn document_block_from_file_part(part: &Value) -> Result<Value, String> {
    // Chat shape nests under `file`; Responses shape is flat.
    let file = part.get("file").unwrap_or(part);
    let filename = file.get("filename").and_then(Value::as_str);
    // A `file_id` here is always OpenAI-client origin (an
    // Anthropic client's file document is verbatim-preserved and
    // never reaches this converter): forwarding it into
    // Anthropic's Files namespace earns an upstream 400, so fail
    // loudly and let the combo fail over. An empty file_id is
    // absent, not a shadow over usable file_data in the same part.
    if file
        .get("file_id")
        .and_then(Value::as_str)
        .is_some_and(|file_id| !file_id.is_empty())
    {
        return Err(
            "file part `file_id` cannot be expressed in Anthropic shape \
             (an OpenAI file id is meaningless in Anthropic's Files namespace)"
                .to_string(),
        );
    }
    let mut block = if let Some(file_data) = file.get("file_data").and_then(Value::as_str) {
        if let Some(rest) = file_data.strip_prefix("data:") {
            let Some((meta, data)) = rest.split_once(";base64,") else {
                return Err(
                    "file_data data URI without base64 payload cannot be expressed \
                     in Anthropic shape"
                        .to_string(),
                );
            };
            // Normalize the media type (case, parameters) exactly
            // like the image path: `Text/Plain;charset=utf-8` is a
            // text document, and forwarding any other meta verbatim
            // as the Anthropic media_type earns an upstream 400
            // instead of a loud local Err. Anthropic base64
            // documents are PDF-only.
            let media_type = meta
                .split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            if media_type == "text/plain" {
                // Anthropic text documents carry the plain text.
                let decoded = base64_decode(data)
                    .and_then(|bytes| String::from_utf8(bytes).ok())
                    .ok_or_else(|| {
                        "file_data text payload is not valid base64 UTF-8".to_string()
                    })?;
                json!({"type": "document", "source": {
                    "type": "text", "media_type": "text/plain", "data": decoded
                }})
            } else if media_type == "application/pdf" {
                json!({"type": "document", "source": {
                    "type": "base64", "media_type": media_type, "data": data
                }})
            } else {
                return Err(format!(
                    "file_data document of media type `{media_type}` cannot be \
                     expressed in Anthropic shape (base64 documents are \
                     application/pdf, or text/plain)"
                ));
            }
        } else if file_data.starts_with("http://") || file_data.starts_with("https://") {
            json!({"type": "document", "source": {"type": "url", "url": file_data}})
        } else {
            return Err(
                "file_data that is neither a data URI nor an http(s) URL cannot be \
                 expressed in Anthropic shape"
                    .to_string(),
            );
        }
    } else {
        return Err("file part without file_data cannot be expressed \
             in Anthropic shape"
            .to_string());
    };
    if let Some(filename) = filename {
        if !filename.is_empty() && filename != "document.pdf" && filename != "document.txt" {
            block["title"] = json!(filename);
        }
    }
    // A stated citations config (`{enabled: true}`) is
    // Anthropic's own document field (wave 83 batch D):
    // carry it instead of dropping it toward the one
    // format that expresses it.
    if let Some(citations) = part
        .get("citations")
        .filter(|v| !v.is_null())
        .or_else(|| file.get("citations").filter(|v| !v.is_null()))
    {
        block["citations"] = citations.clone();
    }
    Ok(block)
}

/// Names in an `allowed_tools` choice, if that is the choice
/// (either spelling — see `allowed_tools_parts`).
fn allowed_tool_names(choice: Option<&Value>) -> Option<Vec<String>> {
    let (_, entries) = allowed_tools_parts(choice?)?;
    Some(
        entries
            .map(|tools| {
                tools
                    .iter()
                    .filter_map(|tool| tool_choice_entry_name(tool).map(str::to_string))
                    .collect()
            })
            .unwrap_or_default(),
    )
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
    match choice.get("type").and_then(Value::as_str) {
        Some("function" | "custom" | "tool") => {
            let name = tool_choice_entry_name(choice)?;
            Some(json!({"type": "tool", "name": name}))
        }
        Some("auto") => Some(json!({"type": "auto"})),
        Some("required" | "any") => Some(json!({"type": "any"})),
        Some("none") => Some(json!({"type": "none"})),
        // The tool list was filtered to the allowed set; the
        // mode is the choice.
        Some("allowed_tools") => {
            match allowed_tools_parts(choice)
                .and_then(|(mode, _)| mode)
                .and_then(Value::as_str)
            {
                Some("required") => Some(json!({"type": "any"})),
                _ => Some(json!({"type": "auto"})),
            }
        }
        _ => None,
    }
}

/// Convert an Anthropic Messages JSON response to OpenAI chat-completions shape.
///
/// Stop-reason mapping: `tool_use`→`tool_calls`, `max_tokens`→
/// `length`, `refusal`→`content_filter` (text in `message.refusal`),
/// `model_context_window_exceeded`→`length`, and `end_turn` /
/// `stop_sequence` / `pause_turn`→`stop` — unless a complete
/// tool_use block is present, which promotes the label to
/// `tool_calls` (wave 57 batch B). `stop_sequence` and
/// `pause_turn` have no OpenAI finish reason; the exact value rides
/// the choice as `stop_sequence` / `stop_reason` so an Anthropic
/// client round trip restores it.
/// Canonical usage from Anthropic token fields (wave 79
/// audit): absent states nothing (no usage object, so
/// extraction books estimated/unpriced like an OpenAI
/// upstream that reported none), partial states only
/// the stated side, and an unreadable spelling rides
/// its canonical field verbatim for the canonical
/// unreadable verdict. Anthropic `input_tokens`
/// excludes cache reads/creations; OpenAI
/// `prompt_tokens` includes them, so a readable input
/// adds the readable cache counts back. `extras` are
/// the Anthropic usage extras (breakdown, server tool
/// use, tier, geo) riding canonical usage for an
/// Anthropic client round trip.
fn anthropic_usage_value(
    input: &StatedToken,
    output: &StatedToken,
    cache_read: &StatedToken,
    cache_creation: &StatedToken,
    extras: &[(&str, Option<&Value>)],
) -> Option<Value> {
    let readable = |token: &StatedToken| match token {
        StatedToken::Readable(count) => Some(*count),
        _ => None,
    };
    let mut usage = json!({});
    let prompt = match input {
        StatedToken::Readable(count) => Some(json!(count
            .saturating_add(readable(cache_read).unwrap_or(0))
            .saturating_add(readable(cache_creation).unwrap_or(0)))),
        StatedToken::Unreadable(value) => Some(value.clone()),
        StatedToken::Absent => None,
    };
    if let Some(prompt) = &prompt {
        usage["prompt_tokens"] = prompt.clone();
    }
    match output {
        StatedToken::Readable(count) => usage["completion_tokens"] = json!(count),
        StatedToken::Unreadable(value) => usage["completion_tokens"] = value.clone(),
        StatedToken::Absent => {}
    }
    if let (Some(prompt), Some(completion)) =
        (prompt.as_ref().and_then(Value::as_u64), readable(output))
    {
        usage["total_tokens"] = json!(prompt.saturating_add(completion));
    }
    match cache_read {
        StatedToken::Readable(count) if *count > 0 => {
            usage["prompt_tokens_details"] = json!({"cached_tokens": count});
            usage["cache_read_input_tokens"] = json!(count);
        }
        StatedToken::Unreadable(value) => {
            usage["cache_read_input_tokens"] = value.clone();
        }
        _ => {}
    }
    match cache_creation {
        StatedToken::Readable(count) if *count > 0 => {
            usage["cache_creation_input_tokens"] = json!(count);
        }
        StatedToken::Unreadable(value) => {
            usage["cache_creation_input_tokens"] = value.clone();
        }
        _ => {}
    }
    for (field, value) in extras {
        if let Some(value) = value {
            usage[field] = (*value).clone();
        }
    }
    if usage.as_object().is_some_and(|obj| obj.is_empty()) {
        None
    } else {
        Some(usage)
    }
}

pub fn anthropic_to_openai_response(anthropic: &Value, model: &str) -> Value {
    let id = anthropic
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("msg_default");
    let mut text_parts = Vec::new();
    let mut thinking_parts: Vec<String> = Vec::new();
    let mut thinking_blocks: Vec<Value> = Vec::new();
    let mut server_blocks: Vec<Value> = Vec::new();
    let mut cited_text_blocks: Vec<Value> = Vec::new();
    let mut tool_calls = Vec::new();

    if let Some(blocks) = anthropic.get("content").and_then(Value::as_array) {
        for block in blocks {
            match block.get("type").and_then(Value::as_str).unwrap_or("") {
                "text" => {
                    if block
                        .get("citations")
                        .and_then(Value::as_array)
                        .is_some_and(|c| !c.is_empty())
                    {
                        cited_text_blocks.push(block.clone());
                    }
                    if let Some(t) = block.get("text").and_then(Value::as_str) {
                        text_parts.push(t.to_string());
                    }
                }
                "thinking" => {
                    thinking_blocks.push(block.clone());
                    if let Some(t) = block.get("thinking").and_then(Value::as_str) {
                        thinking_parts.push(t.to_string());
                    }
                }
                "redacted_thinking" => {
                    thinking_blocks.push(block.clone());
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
                other if is_server_tool_block(other) => {
                    // Server tools ran on Anthropic's side: never
                    // a callable tool_call (the client must not
                    // execute them locally). Preserve verbatim
                    // for Anthropic clients; OpenAI clients see
                    // an informative text placeholder.
                    server_blocks.push(block.clone());
                    text_parts.push(server_tool_placeholder(block));
                }
                other => {
                    // Future block types: visible placeholder,
                    // never a silent drop.
                    text_parts.push(format!("[unsupported Anthropic content block: {other}]"));
                }
            }
        }
    }

    // Trimmed (wave 73 audit, mirroring the wave-72
    // canonical trim): a padded `" max_tokens "` is the
    // truncation it states, and a blank label states
    // nothing, like an absent one.
    let stop_reason = anthropic
        .get("stop_reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("end_turn");
    // Wave 57 batch B: a complete tool_use block under an
    // `end_turn`/`stop_sequence`/`pause_turn` stop is still a
    // tool-call finish for OpenAI clients (they drop the call
    // on `stop`); truncation and refusal win, and pause keeps
    // its exact value on the choice below.
    let has_complete_tool_call = tool_calls.iter().any(|call| {
        call.get("id")
            .and_then(Value::as_str)
            .is_some_and(|id| !id.trim().is_empty())
            && call
                .get("function")
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
                .is_some_and(|name| !name.trim().is_empty())
    });
    // Promotion is allowlisted (wave 58 audit): only the
    // natural-stop labels (`end_turn` / `stop_sequence` /
    // `pause_turn`, plus `tool_use` itself) beside a
    // complete call become `tool_calls`. The catch-all
    // promoted any other stated label — an error/future
    // stop reason included — making a failed turn callable;
    // truncation and refusal still win above the allowlist.
    let finish_reason = match stop_reason {
        "max_tokens" | "model_context_window_exceeded" => "length",
        "refusal" => "content_filter",
        "end_turn" | "stop_sequence" | "pause_turn" | "tool_use" if has_complete_tool_call => {
            "tool_calls"
        }
        _ => "stop",
    };

    let text = text_parts.join("\n");
    let mut message = json!({"role": "assistant"});
    if stop_reason == "refusal" {
        message["content"] = Value::Null;
        message["refusal"] = json!(text);
    } else if text.is_empty() && !tool_calls.is_empty() {
        message["content"] = Value::Null;
    } else {
        // Thinking-only and empty turns get `content: ""`, never
        // `content: null` with no tool_calls.
        message["content"] = json!(text);
    }
    if !thinking_parts.is_empty() {
        message["reasoning_content"] = json!(thinking_parts.join("\n"));
    }
    if !thinking_blocks.is_empty() {
        message["_vibe_thinking_blocks"] = json!(thinking_blocks);
    }
    if !tool_calls.is_empty() {
        message["tool_calls"] = json!(tool_calls);
    }
    if !server_blocks.is_empty() {
        message["_vibe_server_blocks"] = json!(server_blocks);
    }
    if !cited_text_blocks.is_empty() {
        message["_vibe_text_blocks"] = json!(cited_text_blocks);
    }

    let usage_src = anthropic.get("usage");
    let usage_field = |field: &str| stated_token(usage_src.and_then(|u| u.get(field)));
    let extra = |field: &str| {
        usage_src
            .and_then(|u| u.get(field))
            .filter(|value| !value.is_null())
    };
    let usage = anthropic_usage_value(
        &usage_field("input_tokens"),
        &usage_field("output_tokens"),
        &usage_field("cache_read_input_tokens"),
        &usage_field("cache_creation_input_tokens"),
        &[
            ("cache_creation", extra("cache_creation")),
            ("server_tool_use", extra("server_tool_use")),
            ("service_tier", extra("service_tier")),
            ("inference_geo", extra("inference_geo")),
        ],
    );

    let mut choice = json!({"index": 0, "message": message, "finish_reason": finish_reason});
    // Wave 59 audit: lock a non-allowlisted `stop` against
    // the generic normalizer.
    if finish_reason == "stop"
        && !matches!(
            stop_reason,
            "end_turn" | "stop_sequence" | "pause_turn" | "tool_use"
        )
    {
        choice[crate::finish::FINISH_LOCKED_MARKER] = json!(true);
    }
    if let Some(seq) = anthropic.get("stop_sequence").and_then(Value::as_str) {
        choice["stop_sequence"] = json!(seq);
    }
    if stop_reason == "pause_turn" || stop_reason == "model_context_window_exceeded" {
        choice["stop_reason"] = json!(stop_reason);
    }

    let mut response = json!({
        "id": id,
        "object": "chat.completion",
        "model": model,
        "created": now_unix_seconds(),
        "choices": [choice]
    });
    if let Some(usage) = usage {
        response["usage"] = usage;
    }
    if let Some(container) = anthropic.get("container") {
        response["_vibe_container"] = container.clone();
    }
    response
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
    /// A complete (id + name) tool_use block was seen.
    saw_tool_use: bool,
    /// The stated `stop_reason` is outside the promotable
    /// allowlist (`end_turn`/`stop_sequence`/`pause_turn`/
    /// `tool_use`) — wave 58 audit: unknown labels mapped
    /// to `stop` and then promoted beside a tool_use block.
    /// False until a `message_delta` states otherwise, so a
    /// stream ending without one still promotes (the
    /// implicit natural stop, as before).
    stop_reason_not_promotable: bool,
    stop_sequence: Option<String>,
    pause_turn: bool,
    context_window_exceeded: bool,
    input_tokens: StatedToken,
    output_tokens: StatedToken,
    cache_read: StatedToken,
    cache_creation: StatedToken,
    container: Option<Value>,
    server_tool_use: Option<Value>,
    cache_creation_breakdown: Option<Value>,
    usage_service_tier: Option<Value>,
    usage_inference_geo: Option<Value>,
    /// Block-start input already emitted as arguments, per block
    /// index, so a delta repeating it is not duplicated.
    start_input: HashMap<u64, String>,
    /// Sum of `start_input` value lengths, capped at
    /// [`MAX_START_INPUT_BYTES_TOTAL`].
    start_input_bytes: usize,
    /// Upstream indices of verbatim server-tool blocks.
    server_blocks: std::collections::HashSet<u64>,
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
        let mut choice = json!({"index": 0, "delta": delta, "finish_reason": finish_reason});
        // Wave 59 audit: lock a non-allowlisted `stop`
        // against the generic stream normalizer.
        if finish_reason == Some("stop") && self.stop_reason_not_promotable {
            choice[crate::finish::FINISH_LOCKED_MARKER] = json!(true);
        }
        if finish_reason.is_some() {
            if let Some(seq) = &self.stop_sequence {
                choice["stop_sequence"] = json!(seq);
            }
            if self.pause_turn {
                choice["stop_reason"] = json!("pause_turn");
            }
            if self.context_window_exceeded {
                choice["stop_reason"] = json!("model_context_window_exceeded");
            }
        }
        json!({
            "id": self.id,
            "object": "chat.completion.chunk",
            "model": self.model,
            "created": now_unix_seconds(),
            "choices": [choice]
        })
        .to_string()
    }

    /// The finish reason to report: `tool_calls` when a
    /// complete tool_use block was seen and the mapped finish
    /// is `stop` — explicit `end_turn` included (wave 57
    /// batch B: clients drop the call on a plain stop), and a
    /// stream ending without `message_delta` likewise. Length
    /// and content-filter finishes always win.
    fn effective_finish_reason(&self) -> &str {
        if self.saw_tool_use && self.finish_reason == "stop" && !self.stop_reason_not_promotable {
            "tool_calls"
        } else {
            &self.finish_reason
        }
    }

    /// The terminal usage chunk (see
    /// [`anthropic_usage_value`]): only stated sides,
    /// unreadable spellings verbatim.
    fn usage_chunk(&self) -> String {
        let usage = anthropic_usage_value(
            &self.input_tokens,
            &self.output_tokens,
            &self.cache_read,
            &self.cache_creation,
            &[
                ("cache_creation", self.cache_creation_breakdown.as_ref()),
                ("server_tool_use", self.server_tool_use.as_ref()),
                ("service_tier", self.usage_service_tier.as_ref()),
                ("inference_geo", self.usage_inference_geo.as_ref()),
            ],
        )
        .unwrap_or_else(|| json!({}));
        let mut chunk = json!({
            "id": self.id,
            "object": "chat.completion.chunk",
            "model": self.model,
            "created": now_unix_seconds(),
            "choices": [],
            "usage": usage
        });
        if let Some(container) = &self.container {
            chunk["_vibe_container"] = container.clone();
        }
        chunk.to_string()
    }

    fn has_usage(&self) -> bool {
        // Any stated token field, stated zero and
        // unreadable spellings included (wave 79 audit):
        // absence alone states nothing.
        [
            &self.input_tokens,
            &self.output_tokens,
            &self.cache_read,
            &self.cache_creation,
        ]
        .iter()
        .any(|token| !matches!(token, StatedToken::Absent))
    }

    /// Usage chunk first, then the error payload (wave 78
    /// audit): known usage must not vanish on an error
    /// terminal.
    fn error_chunks(&self, error_payload: String) -> Vec<String> {
        let mut out = Vec::new();
        if self.has_usage() {
            out.push(self.usage_chunk());
        }
        out.push(error_payload);
        out
    }

    fn retain_start_input(&mut self, block_idx: u64, arguments: &str) {
        self.evict_start_input(block_idx);
        if self.start_input_bytes.saturating_add(arguments.len()) > MAX_START_INPUT_BYTES_TOTAL {
            return;
        }
        self.start_input_bytes += arguments.len();
        self.start_input.insert(block_idx, arguments.to_string());
    }

    fn evict_start_input(&mut self, block_idx: u64) {
        if let Some(evicted) = self.start_input.remove(&block_idx) {
            self.start_input_bytes = self.start_input_bytes.saturating_sub(evicted.len());
        }
    }

    fn capture_usage(&mut self, usage: &Value) {
        // Cumulative: a stated field replaces, an absent
        // one keeps the earlier statement (message_delta
        // states output only).
        for (field, slot) in [
            ("input_tokens", &mut self.input_tokens),
            ("output_tokens", &mut self.output_tokens),
            ("cache_read_input_tokens", &mut self.cache_read),
            ("cache_creation_input_tokens", &mut self.cache_creation),
        ] {
            match stated_token(usage.get(field)) {
                StatedToken::Absent => {}
                stated => *slot = stated,
            }
        }
        if let Some(v) = usage.get("server_tool_use").filter(|v| !v.is_null()) {
            self.server_tool_use = Some(v.clone());
        }
        if let Some(v) = usage.get("cache_creation").filter(|v| !v.is_null()) {
            self.cache_creation_breakdown = Some(v.clone());
        }
        if let Some(v) = usage.get("service_tier").filter(|v| !v.is_null()) {
            self.usage_service_tier = Some(v.clone());
        }
        if let Some(v) = usage.get("inference_geo").filter(|v| !v.is_null()) {
            self.usage_inference_geo = Some(v.clone());
        }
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
        let reason = self.effective_finish_reason().to_string();
        let mut out = vec![self.chunk(json!({}), Some(&reason))];
        if self.has_usage() {
            out.push(self.usage_chunk());
        }
        out
    }

    /// Terminal chunks for a truncated stream (EOF after content,
    /// no `message_stop`/`message_delta` stop_reason): the usage
    /// chunk only, when any usage was seen, so partial reported
    /// usage survives. No finish chunk: fabricating
    /// `finish_reason: "stop"` would mask the truncation as a
    /// clean end on every client surface.
    pub fn finish_truncated(&mut self) -> Vec<String> {
        if self.finished {
            return Vec::new();
        }
        self.finished = true;
        if self.has_usage() {
            vec![self.usage_chunk()]
        } else {
            Vec::new()
        }
    }

    /// Convert one Anthropic SSE `data:` payload into zero or more OpenAI chunk
    /// JSON strings. The terminal `[DONE]` token is emitted by the caller after
    /// `message_stop`. Once the stream has terminated (message_stop or
    /// error), further events — deltas after an error included — are
    /// not forwarded.
    pub fn push(&mut self, data: &str) -> Vec<String> {
        let mut out = Vec::new();
        if self.finished {
            return out;
        }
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
                            self.capture_usage(u);
                        }
                        if let Some(container) = m.get("container") {
                            self.container = Some(container.clone());
                        }
                    }
                    let opening = self.chunk(json!({"role": "assistant", "content": ""}), None);
                    // Carry the stated prompt side on the
                    // opening chunk as an internal marker
                    // (wave 85 batch A): booking reads it
                    // at once, so a mid-stream client
                    // disconnect keeps the exact prompt
                    // instead of booking 0/an estimate;
                    // the relay strips it client-side.
                    // The initial output count is not the
                    // completion bill and does not ride.
                    let stated_prompt = anthropic_usage_value(
                        &self.input_tokens,
                        &StatedToken::Absent,
                        &self.cache_read,
                        &self.cache_creation,
                        &[],
                    );
                    match stated_prompt {
                        Some(prompt) => {
                            let mut chunk: Value =
                                serde_json::from_str(&opening).unwrap_or_else(|_| json!({}));
                            chunk["_vibe_stated_prompt"] = prompt;
                            out.push(chunk.to_string());
                        }
                        None => out.push(opening),
                    }
                }
            }
            "content_block_start" => {
                let block_idx = ev.get("index").and_then(Value::as_u64).unwrap_or(0);
                let block = ev.get("content_block").cloned().unwrap_or(json!({}));
                match block.get("type").and_then(Value::as_str).unwrap_or("") {
                    kind if is_server_tool_block(kind) => {
                        // Verbatim through canonical form; never a
                        // callable tool_call. `_vibe_index` keys
                        // later deltas to this block. Distinct
                        // indices retained are capped like
                        // tool_indices: exceeding the cap fails the
                        // stream with the same OpenAI error payload
                        // instead of growing the set.
                        if !self.server_blocks.contains(&block_idx)
                            && self.server_blocks.len() >= MAX_TOOL_CALLS_PER_STREAM
                        {
                            self.finished = true;
                            out.extend(self.error_chunks(
                                json!({"error": {
                                    "message": "upstream exceeded the per-stream server-tool block limit",
                                    "type": "api_error",
                                    "code": "api_error"
                                }})
                                .to_string(),
                            ));
                            return out;
                        }
                        self.server_blocks.insert(block_idx);
                        let mut verbatim = block.clone();
                        verbatim["_vibe_index"] = json!(block_idx);
                        out.push(self.chunk(json!({"_vibe_anthropic_block": verbatim}), None));
                    }
                    "tool_use" => {
                        let id = block.get("id").and_then(Value::as_str).unwrap_or_default();
                        let name = block
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        // Bound upstream-controlled tool state (see
                        // MAX_TOOL_CALLS_PER_STREAM): distinct block
                        // indices retained in `tool_indices`, and
                        // id/name length. Exceeding a cap fails the
                        // stream with an OpenAI error payload, the
                        // same terminal shape as an upstream error
                        // event, instead of growing the map.
                        if id.len() > MAX_TOOL_ID_BYTES
                            || name.len() > MAX_TOOL_NAME_BYTES
                            || (!self.tool_indices.contains_key(&block_idx)
                                && self.tool_indices.len() >= MAX_TOOL_CALLS_PER_STREAM)
                        {
                            self.finished = true;
                            out.extend(self.error_chunks(
                                json!({"error": {
                                    "message": "upstream exceeded the per-stream tool-call limit",
                                    "type": "api_error",
                                    "code": "api_error"
                                }})
                                .to_string(),
                            ));
                            return out;
                        }
                        // Only a complete identity promotes the
                        // terminal label (wave 57 batch B).
                        if !id.trim().is_empty() && !name.trim().is_empty() {
                            self.saw_tool_use = true;
                        }
                        let tool_idx = self.next_tool_index;
                        self.next_tool_index += 1;
                        self.tool_indices.insert(block_idx, tool_idx);
                        // Some providers send the whole input in the
                        // block start with no deltas after it; that
                        // input is the arguments, not decoration.
                        let input = block.get("input").cloned().unwrap_or(json!({}));
                        let arguments = if input.as_object().is_some_and(|o| o.is_empty()) {
                            String::new()
                        } else {
                            serde_json::to_string(&input).unwrap_or_default()
                        };
                        if !arguments.is_empty() {
                            self.retain_start_input(block_idx, &arguments);
                        }
                        // A nameless block with no input is a
                        // header, not a call (wave 72 audit):
                        // emitting its id alone made the
                        // converted chunk usable (tool-call id
                        // counts) where the native block is
                        // shapeless, committing the gate on an
                        // empty completion. The index mapping
                        // stays, so a later input delta still
                        // lands; it carries the payload then.
                        if !name.trim().is_empty() || !arguments.is_empty() {
                            out.push(self.chunk(
                                json!({"tool_calls": [{"index": tool_idx, "id": id, "type": "function", "function": {"name": name, "arguments": arguments}}]}),
                                None,
                            ));
                        }
                    }
                    "text" => {
                        // Initial text in the block start is content,
                        // not a header to discard.
                        if let Some(t) = block.get("text").and_then(Value::as_str) {
                            if !t.is_empty() {
                                out.push(self.chunk(json!({"content": t}), None));
                            }
                        }
                        // Citations riding the block start are
                        // payload too (wave 72 audit): dropping
                        // them made a citations-only block
                        // native-usable but converted-empty, so
                        // the commit gate failed an attempt the
                        // pump booked as success. They ride the
                        // same carrier as `citations_delta`.
                        if let Some(citations) = block.get("citations").and_then(Value::as_array) {
                            for citation in citations {
                                out.push(self.chunk(json!({"_vibe_citation": citation}), None));
                            }
                        }
                    }
                    "thinking" => {
                        if let Some(t) = block.get("thinking").and_then(Value::as_str) {
                            if !t.is_empty() {
                                out.push(self.chunk(json!({"reasoning_content": t}), None));
                            }
                        }
                        if let Some(sig) = block.get("signature").and_then(Value::as_str) {
                            if !sig.is_empty() {
                                out.push(self.chunk(json!({"reasoning_signature": sig}), None));
                            }
                        }
                    }
                    "redacted_thinking" => {
                        if let Some(data) = block.get("data").and_then(Value::as_str) {
                            out.push(self.chunk(json!({"redacted_thinking": data}), None));
                        }
                    }
                    _ => {}
                }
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
                    "thinking_delta" => {
                        if let Some(t) = delta.get("thinking").and_then(Value::as_str) {
                            out.push(self.chunk(json!({"reasoning_content": t}), None));
                        }
                    }
                    "signature_delta" => {
                        if let Some(sig) = delta.get("signature").and_then(Value::as_str) {
                            out.push(self.chunk(json!({"reasoning_signature": sig}), None));
                        }
                    }
                    "citations_delta" => {
                        if let Some(citation) = delta.get("citation") {
                            out.push(self.chunk(json!({"_vibe_citation": citation}), None));
                        }
                    }
                    "input_json_delta" => {
                        if self.server_blocks.contains(&block_idx) {
                            out.push(self.chunk(
                                json!({"_vibe_anthropic_block_delta": {"index": block_idx, "delta": delta}}),
                                None,
                            ));
                        } else if let Some(&tool_idx) = self.tool_indices.get(&block_idx) {
                            if let Some(pj) = delta.get("partial_json").and_then(Value::as_str) {
                                // A delta repeating the block-start
                                // input (or carrying it as a prefix)
                                // must not duplicate the arguments.
                                let pj = match self.start_input.get(&block_idx) {
                                    Some(start) if pj == start => "",
                                    Some(start) => pj.strip_prefix(start.as_str()).unwrap_or(pj),
                                    None => pj,
                                }
                                .to_string();
                                // First delta consumed the dedup
                                // copy (wave 78 audit): evict it
                                // instead of retaining whole tool
                                // inputs for the stream's life.
                                self.evict_start_input(block_idx);
                                let pj = pj.as_str();
                                if !pj.is_empty() {
                                    out.push(self.chunk(
                                        json!({"tool_calls": [{"index": tool_idx, "function": {"arguments": pj}}]}),
                                        None,
                                    ));
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            "message_delta" => {
                if let Some(delta) = ev.get("delta") {
                    if let Some(sr) = delta
                        .get("stop_reason")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        self.finish_reason = match sr {
                            "tool_use" => "tool_calls".to_string(),
                            "max_tokens" | "model_context_window_exceeded" => "length".to_string(),
                            "refusal" => "content_filter".to_string(),
                            _ => "stop".to_string(),
                        };
                        self.stop_reason_not_promotable =
                            !matches!(sr, "end_turn" | "stop_sequence" | "pause_turn" | "tool_use");
                        self.pause_turn = sr == "pause_turn";
                        self.context_window_exceeded = sr == "model_context_window_exceeded";
                    }
                    if let Some(seq) = delta.get("stop_sequence").and_then(Value::as_str) {
                        self.stop_sequence = Some(seq.to_string());
                    }
                    if let Some(container) = delta.get("container") {
                        self.container = Some(container.clone());
                    }
                }
                // `message_delta` usage is cumulative and may restate
                // input/cache tokens, not only output: capture all.
                if let Some(u) = ev.get("usage") {
                    self.capture_usage(u);
                }
            }
            "content_block_stop" => {
                let block_idx = ev.get("index").and_then(Value::as_u64).unwrap_or(0);
                self.evict_start_input(block_idx);
            }
            "error" => {
                // Surface the upstream failure as an OpenAI error
                // payload instead of dropping it: the client (and the
                // relay's completion accounting) must see the stream
                // died. Terminal: no success finish chunk follows,
                // and later deltas are not forwarded. Captured
                // usage rides before the error and the typed
                // code/status/retry_after survive (wave 78
                // audit).
                self.finished = true;
                if let Some(u) = ev.get("usage") {
                    self.capture_usage(u);
                }
                let err = ev.get("error").cloned().unwrap_or(json!({}));
                out.extend(self.error_chunks(openai_error_payload_typed(&err, "api_error")));
            }
            "message_stop" => {
                self.finished = true;
                let reason = self.effective_finish_reason().to_string();
                out.push(self.chunk(json!({}), Some(&reason)));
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
    fn padded_and_blank_native_stop_reasons() {
        // Wave 73 audit: canonical padded labels were
        // trimmed wave 72, native Anthropic labels were
        // exact-matched: `" max_tokens "` read as a clean
        // locked `stop` (truncation dishonesty), padded
        // refusal/pause were lost, blank locked like an
        // unknown label instead of absent.
        for (raw, expected) in [
            (" max_tokens ", "length"),
            (" model_context_window_exceeded ", "length"),
            (" refusal ", "content_filter"),
        ] {
            let out = anthropic_to_openai_response(
                &json!({"content": [{"type": "text", "text": "hi"}],
                        "stop_reason": raw}),
                "m",
            );
            assert_eq!(out["choices"][0]["finish_reason"], expected, "{raw}: {out}");
        }
        let paused = anthropic_to_openai_response(
            &json!({"content": [{"type": "text", "text": "hi"}],
                    "stop_reason": " pause_turn "}),
            "m",
        );
        assert_eq!(
            paused["choices"][0]["stop_reason"], "pause_turn",
            "{paused}"
        );
        let blank = anthropic_to_openai_response(
            &json!({"content": [{"type": "tool_use", "id": "t1", "name": "f",
                                  "input": {}}],
                    "stop_reason": "  "}),
            "m",
        );
        assert_eq!(
            blank["choices"][0]["finish_reason"], "tool_calls",
            "{blank}"
        );
        // Streaming message_delta: padded max_tokens is length.
        let mut s = AnthropicToOpenAiStream::new("m");
        let mut out = Vec::new();
        for ev in [
            json!({"type": "message_start", "message": {"id": "msg_1", "usage": {"input_tokens": 1}}}),
            json!({"type": "content_block_start", "index": 0,
                   "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 0,
                   "delta": {"type": "text_delta", "text": "hi"}}),
            json!({"type": "message_delta",
                   "delta": {"stop_reason": " max_tokens "},
                   "usage": {"output_tokens": 1}}),
            json!({"type": "message_stop"}),
        ] {
            out.extend(s.push(&ev.to_string()));
        }
        assert!(
            out.iter()
                .any(|c| c.contains("\"finish_reason\":\"length\"")),
            "{out:?}"
        );
    }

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
        let anth = openai_to_anthropic_request(&openai).unwrap();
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
    fn absent_partial_unreadable_usage_never_books_reported_zero() {
        // Wave 79 audit: absent/unreadable native usage
        // synthesized a reported 0/0 canonical usage and
        // priced $0; partial usage booked the missing side
        // as reported 0. Absent states nothing (no usage
        // object: extraction books estimated/unpriced),
        // partial states only the stated side, and an
        // unreadable spelling rides canonical usage as
        // stated so the canonical reader flags it
        // unreadable (unpriced), exactly like an OpenAI
        // upstream's same spelling.
        let body = |usage: Value| {
            let mut anth = json!({
                "id": "msg_1",
                "content": [{"type": "text", "text": "hi"}],
                "stop_reason": "end_turn"
            });
            if !usage.is_null() {
                anth["usage"] = usage;
            }
            anthropic_to_openai_response(&anth, "m")
        };
        assert!(body(Value::Null).get("usage").is_none());
        assert!(body(json!({})).get("usage").is_none());
        assert!(body(json!({"input_tokens": null, "output_tokens": null}))
            .get("usage")
            .is_none());
        let partial = body(json!({"input_tokens": 7}));
        assert_eq!(partial["usage"]["prompt_tokens"], 7, "{partial}");
        assert!(
            partial["usage"].get("completion_tokens").is_none(),
            "{partial}"
        );
        let partial = body(json!({"output_tokens": 2}));
        assert_eq!(partial["usage"]["completion_tokens"], 2, "{partial}");
        assert!(partial["usage"].get("prompt_tokens").is_none(), "{partial}");
        let unreadable = body(json!({"input_tokens": 7, "output_tokens": "2"}));
        assert_eq!(
            unreadable["usage"]["completion_tokens"], "2",
            "{unreadable}"
        );
        assert!(
            vibe_router_core::read_canonical_usage(&unreadable["usage"]).unreadable,
            "{unreadable}"
        );
        // Stated zeros are reported zeros and stay.
        let zero = body(json!({"input_tokens": 0, "output_tokens": 0}));
        assert_eq!(zero["usage"]["prompt_tokens"], 0, "{zero}");
        assert_eq!(zero["usage"]["completion_tokens"], 0, "{zero}");
        // Stream twin: input-only usage emits no fabricated
        // completion side; unreadable output rides stated.
        let mut s = AnthropicToOpenAiStream::new("m");
        s.push(
            &json!({"type": "message_start", "message": {"id": "msg_1",
                "usage": {"input_tokens": 7}}})
            .to_string(),
        );
        s.push(
            &json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "text_delta", "text": "hi"}})
            .to_string(),
        );
        let out = s.push(&json!({"type": "message_stop"}).to_string());
        let usage: Value = out
            .iter()
            .filter_map(|c| serde_json::from_str::<Value>(c).ok())
            .find(|c| c.get("usage").is_some())
            .expect("usage chunk");
        assert_eq!(usage["usage"]["prompt_tokens"], 7, "{usage}");
        assert!(usage["usage"].get("completion_tokens").is_none(), "{usage}");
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
    fn message_start_carries_stated_prompt_marker_wave85() {
        // Wave 85 batch A: the stated input side was
        // captured in converter state and only emitted
        // on the terminal usage chunk, so a client
        // disconnect mid-stream booked prompt 0 (or an
        // estimate) despite the exact prompt being
        // known. The opening chunk now carries it as
        // an internal marker the booking accumulator
        // reads and the relay strips client-side; the
        // initial output count does not ride it (it is
        // not the completion bill).
        let mut s = AnthropicToOpenAiStream::new("m");
        let chunks = s.push(
            &json!({
                "type": "message_start",
                "message": {"id": "msg_1", "usage": {
                    "input_tokens": 7, "cache_read_input_tokens": 4,
                    "output_tokens": 1}}
            })
            .to_string(),
        );
        assert_eq!(chunks.len(), 1, "{chunks:?}");
        let chunk: Value = serde_json::from_str(&chunks[0]).unwrap();
        assert_eq!(
            chunk["_vibe_stated_prompt"]["prompt_tokens"],
            json!(11),
            "{chunk}"
        );
        assert_eq!(
            chunk["_vibe_stated_prompt"]["cache_read_input_tokens"],
            json!(4),
            "{chunk}"
        );
        assert!(
            chunk["_vibe_stated_prompt"]
                .get("completion_tokens")
                .is_none(),
            "{chunk}"
        );
        assert!(chunk.get("usage").is_none(), "{chunk}");
    }

    #[test]
    fn stop_string_is_wrapped_in_an_array() {
        let req = json!({
            "model": "m",
            "messages": [{"role": "user", "content": "hi"}],
            "stop": "END"
        });
        let out = openai_to_anthropic_request(&req).unwrap();
        assert_eq!(out["stop_sequences"], json!(["END"]));
    }

    #[test]
    fn stop_array_passes_through_and_drops_non_strings() {
        let req = json!({
            "model": "m",
            "messages": [{"role": "user", "content": "hi"}],
            "stop": ["END", 42, "STOP"]
        });
        let out = openai_to_anthropic_request(&req).unwrap();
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
        let out = openai_to_anthropic_request(&req).unwrap();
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
        // prompt_tokens includes the 4 cache-read tokens on top of
        // Anthropic's 7 uncached input tokens.
        assert!(usage.contains("\"prompt_tokens\":11"), "{usage}");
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
        // OpenAI prompt_tokens includes cached tokens: 10 uncached
        // + 6 cache-read + 1 cache-creation.
        assert_eq!(out["usage"]["prompt_tokens"], 17);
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
        let anth = openai_to_anthropic_request(&openai).unwrap();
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
        let anth = openai_to_anthropic_request(&openai).unwrap();
        // History starts with the assistant: a synthetic user turn
        // is prepended (Anthropic requires user first).
        assert_eq!(anth["messages"][0]["role"], "user");
        let result = &anth["messages"][2]["content"][0];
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
    fn wave78_error_preserves_usage_and_typed_fields() {
        // Captured message_start/message_delta usage used to
        // vanish on the error branch, and the typed error's
        // numeric code/status/retry_after were downgraded
        // away (429 classification/cooldown lost).
        let mut s = AnthropicToOpenAiStream::new("m");
        s.push(
            &json!({"type": "message_start", "message": {"id": "msg_1",
                    "usage": {"input_tokens": 60, "output_tokens": 0,
                              "cache_read_input_tokens": 30,
                              "cache_creation_input_tokens": 10}}})
            .to_string(),
        );
        s.push(
            &json!({"type": "content_block_start", "index": 0,
                    "content_block": {"type": "text", "text": "hi"}})
            .to_string(),
        );
        s.push(
            &json!({"type": "message_delta", "delta": {},
                    "usage": {"output_tokens": 7}})
            .to_string(),
        );
        let chunks = s.push(
            &json!({"type": "error", "error": {
                "type": "rate_limit_error", "message": "slow down",
                "code": 429, "status": 429, "retry_after": 17}})
            .to_string(),
        );
        assert_eq!(chunks.len(), 2, "usage chunk + error: {chunks:?}");
        let usage: Value = serde_json::from_str(&chunks[0]).unwrap();
        assert_eq!(usage["usage"]["prompt_tokens"], 100, "{usage}");
        assert_eq!(usage["usage"]["completion_tokens"], 7, "{usage}");
        let err: Value = serde_json::from_str(&chunks[1]).unwrap();
        assert_eq!(err["error"]["code"], 429, "{err}");
        assert_eq!(err["error"]["status"], 429, "{err}");
        assert_eq!(err["error"]["retry_after"], 17, "{err}");
        assert_eq!(err["error"]["type"], "rate_limit_error", "{err}");
    }

    #[test]
    fn wave78_start_input_bounded_and_evicted() {
        // Whole tool inputs retained per block for dedup:
        // 256 blocks x multi-MiB frames was ~1 GiB. Total
        // retained bytes are capped, and an entry is evicted
        // after its first delta / block stop.
        let mut s = AnthropicToOpenAiStream::new("m");
        s.push(&json!({"type": "message_start", "message": {"id": "msg_1"}}).to_string());
        let big = "x".repeat(1024 * 1024);
        for i in 0..16u64 {
            s.push(
                &json!({"type": "content_block_start", "index": i,
                        "content_block": {"type": "tool_use", "id": format!("c{i}"),
                                          "name": "f",
                                          "input": {"data": big}}})
                .to_string(),
            );
        }
        let retained: usize = s.start_input.values().map(|v| v.len()).sum();
        assert!(
            retained <= 4 * 1024 * 1024,
            "retained start_input unbounded: {retained}"
        );

        // Eviction after first input delta and block stop.
        let mut s = AnthropicToOpenAiStream::new("m");
        s.push(&json!({"type": "message_start", "message": {"id": "msg_1"}}).to_string());
        s.push(
            &json!({"type": "content_block_start", "index": 0,
                    "content_block": {"type": "tool_use", "id": "c0",
                                      "name": "f", "input": {"a": 1}}})
            .to_string(),
        );
        assert!(s.start_input.contains_key(&0));
        s.push(
            &json!({"type": "content_block_delta", "index": 0,
                    "delta": {"type": "input_json_delta",
                              "partial_json": "{\"a\":1}"}})
            .to_string(),
        );
        assert!(
            !s.start_input.contains_key(&0),
            "start_input not evicted after first delta"
        );
        s.push(
            &json!({"type": "content_block_start", "index": 1,
                    "content_block": {"type": "tool_use", "id": "c1",
                                      "name": "f", "input": {"b": 2}}})
            .to_string(),
        );
        assert!(s.start_input.contains_key(&1));
        s.push(&json!({"type": "content_block_stop", "index": 1}).to_string());
        assert!(
            !s.start_input.contains_key(&1),
            "start_input not evicted at block stop"
        );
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

    #[test]
    fn history_tool_arguments_object_non_object_and_truncated() {
        // Item 1, history path: object arguments accepted, non-object
        // wrapped, truncated preserved visibly — never input:{}.
        let openai = json!({
            "model": "m",
            "messages": [
                {"role": "user", "content": "go"},
                {"role": "assistant", "content": null, "tool_calls": [
                    {"id": "a", "type": "function", "function": {"name": "f", "arguments": {"x": 1}}},
                    {"id": "b", "type": "function", "function": {"name": "g", "arguments": "[1,2]"}},
                    {"id": "c", "type": "function", "function": {"name": "h", "arguments": "{\"x\":"}}
                ]},
                {"role": "tool", "tool_call_id": "a", "content": "ok"}
            ]
        });
        let anth = openai_to_anthropic_request(&openai).unwrap();
        let blocks = anth["messages"][1]["content"].as_array().unwrap();
        assert_eq!(blocks[0]["input"], json!({"x": 1}));
        assert_eq!(blocks[1]["input"], json!({"value": [1, 2]}));
        assert_eq!(blocks[2]["input"], json!({"_raw_arguments": "{\"x\":"}));
    }

    #[test]
    fn developer_role_becomes_system_not_user() {
        // Item 7: developer was demoted to a user message.
        let openai = json!({
            "model": "m",
            "messages": [
                {"role": "developer", "content": "be terse"},
                {"role": "user", "content": "hi"}
            ]
        });
        let anth = openai_to_anthropic_request(&openai).unwrap();
        assert_eq!(anth["system"], "be terse");
        assert_eq!(anth["messages"].as_array().unwrap().len(), 1);
        assert_eq!(anth["messages"][0]["role"], "user");
    }

    #[test]
    fn empty_text_and_leading_assistant_do_not_400() {
        // Item 6: empty text blocks and assistant-first histories
        // are Anthropic 400 shapes.
        let openai = json!({
            "model": "m",
            "messages": [
                {"role": "assistant", "content": "prefill"},
                {"role": "user", "content": [
                    {"type": "text", "text": ""},
                    {"type": "text", "text": "real"}
                ]},
                {"role": "assistant", "content": ""},
                {"role": "user", "content": ""}
            ]
        });
        let anth = openai_to_anthropic_request(&openai).unwrap();
        let msgs = anth["messages"].as_array().unwrap();
        assert_eq!(msgs[0]["role"], "user", "synthetic user turn first: {anth}");
        let joined = anth.to_string();
        assert!(
            !joined.contains("\"text\":\"\""),
            "no empty text blocks: {joined}"
        );
        assert!(joined.contains("prefill") && joined.contains("real"));
        // Empty history is a loud error, not an empty messages array.
        let empty = json!({"model": "m", "messages": [{"role": "user", "content": ""}]});
        assert!(openai_to_anthropic_request(&empty).is_err());
    }

    #[test]
    fn temperature_clamps_and_schema_gets_object_type() {
        // Item 6: temperature > 1 and input_schema without
        // type:object both 400 at Anthropic.
        let openai = json!({
            "model": "m",
            "temperature": 1.7,
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [
                {"type": "function", "function": {"name": "f", "description": "d",
                    "parameters": {"properties": {"x": {"type": "string"}}}}}
            ]
        });
        let anth = openai_to_anthropic_request(&openai).unwrap();
        assert_eq!(anth["temperature"], 1.0);
        let tools = anth["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1, "{anth}");
        assert_eq!(tools[0]["input_schema"]["type"], "object");
        // Non-function and nameless tools are loud errors like
        // Gemini/Ollama, never silently skipped (wave 32 D).
        for bad_tools in [
            json!([{"type": "web_search_preview"}]),
            json!([{"type": "function", "function": {"name": "", "parameters": {}}}]),
        ] {
            let bad = json!({
                "model": "m",
                "messages": [{"role": "user", "content": "hi"}],
                "tools": bad_tools
            });
            assert!(openai_to_anthropic_request(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn reasoning_effort_maps_to_thinking_budget() {
        // Item 3: effort toward Anthropic upstreams, clamped below
        // max_tokens; a conflicting temperature wins over synthesis.
        let openai = json!({
            "model": "m",
            "max_tokens": 4096,
            "reasoning_effort": "high",
            "messages": [{"role": "user", "content": "hi"}]
        });
        let anth = openai_to_anthropic_request(&openai).unwrap();
        assert_eq!(anth["thinking"]["type"], "enabled");
        assert_eq!(anth["thinking"]["budget_tokens"], 4095);

        let conflict = json!({
            "model": "m",
            "max_tokens": 8192,
            "temperature": 0.2,
            "reasoning_effort": "high",
            "messages": [{"role": "user", "content": "hi"}]
        });
        let anth = openai_to_anthropic_request(&conflict).unwrap();
        assert!(anth.get("thinking").is_none(), "{anth}");
        assert_eq!(anth["temperature"], 0.2);

        // Wave 47 audit: an unknown effort used to vanish
        // silently here while Gemini/Ollama reject it loudly;
        // a case-variant "none" was not recognized as the
        // explicit disable and also vanished. Wrong-typed
        // effort spellings reject like other inexpressible
        // fields.
        for bad in [
            json!({"model": "m", "reasoning_effort": "turbo",
                   "messages": [{"role": "user", "content": "hi"}]}),
            json!({"model": "m", "reasoning_effort": 3,
                   "messages": [{"role": "user", "content": "hi"}]}),
            json!({"model": "m", "reasoning": {"effort": 3},
                   "messages": [{"role": "user", "content": "hi"}]}),
            json!({"model": "m", "reasoning": "high",
                   "messages": [{"role": "user", "content": "hi"}]}),
        ] {
            assert!(openai_to_anthropic_request(&bad).is_err(), "{bad}");
        }
        let none = json!({
            "model": "m", "reasoning_effort": " None ",
            "messages": [{"role": "user", "content": "hi"}]
        });
        let anth = openai_to_anthropic_request(&none).unwrap();
        assert_eq!(anth["thinking"]["type"], "disabled", "{anth}");
    }

    #[test]
    fn file_and_input_file_parts_become_documents() {
        // Item 4: file/input_file toward Anthropic; unknown part
        // types fail loudly instead of vanishing.
        let openai = json!({
            "model": "m",
            "messages": [{"role": "user", "content": [
                {"type": "file", "file": {"filename": "a.pdf",
                    "file_data": "data:application/pdf;base64,JVBERi0="}},
                {"type": "input_file", "filename": "b.txt",
                    "file_data": "data:text/plain;base64,aGVsbG8="},
                {"type": "input_image", "image_url": "https://example.test/x.png"}
            ]}]
        });
        let anth = openai_to_anthropic_request(&openai).unwrap();
        let blocks = anth["messages"][0]["content"].as_array().unwrap();
        assert_eq!(blocks[0]["type"], "document");
        assert_eq!(blocks[0]["source"]["media_type"], "application/pdf");
        assert_eq!(blocks[1]["type"], "document");
        assert_eq!(blocks[1]["source"]["type"], "text");
        assert_eq!(blocks[1]["source"]["data"], "hello");
        assert_eq!(blocks[2]["type"], "image");

        let audio = json!({
            "model": "m",
            "messages": [{"role": "user", "content": [
                {"type": "input_audio", "input_audio": {"data": "AAAA", "format": "wav"}}
            ]}]
        });
        let err = openai_to_anthropic_request(&audio).unwrap_err();
        assert!(err.contains("input_audio"), "{err}");
    }

    #[test]
    fn openai_file_id_parts_fail_loudly_toward_anthropic() {
        // Wave 25: an OpenAI-client `file_id` was forwarded
        // verbatim into Anthropic's Files namespace, earning an
        // upstream 400 instead of a loud local Err the combo can
        // fail over from. Anthropic-client file blocks never reach
        // these branches (verbatim preservation carries them), so
        // every file_id here is OpenAI-origin and inexpressible.
        for part in [
            json!({"type": "input_image", "file_id": "file-openai-1"}),
            json!({"type": "file", "file": {"filename": "a.pdf",
                                            "file_id": "file-openai-1"}}),
            json!({"type": "input_file", "filename": "a.pdf",
                   "file_id": "file-openai-1"}),
        ] {
            let openai = json!({
                "model": "m",
                "messages": [{"role": "user", "content": [part]}]
            });
            let err = openai_to_anthropic_request(&openai).unwrap_err();
            assert!(err.contains("file_id"), "{err}");
        }

        // An empty file_id is absent, not a shadow: a usable
        // image_url / file_data in the same part still serves.
        let openai = json!({
            "model": "m",
            "messages": [{"role": "user", "content": [
                {"type": "input_image", "file_id": "",
                 "image_url": "https://example.test/x.png"},
                {"type": "file", "file": {"filename": "a.pdf", "file_id": "",
                    "file_data": "data:application/pdf;base64,JVBERi0="}}
            ]}]
        });
        let anth = openai_to_anthropic_request(&openai).unwrap();
        let blocks = anth["messages"][0]["content"].as_array().unwrap();
        assert_eq!(blocks[0]["type"], "image", "{blocks:?}");
        assert_eq!(blocks[0]["source"]["type"], "url", "{blocks:?}");
        assert_eq!(blocks[1]["type"], "document", "{blocks:?}");
        assert_eq!(blocks[1]["source"]["type"], "base64", "{blocks:?}");

        // Empty file_id with nothing usable behind it still Errs.
        for part in [
            json!({"type": "input_image", "file_id": ""}),
            json!({"type": "file", "file": {"filename": "a.pdf", "file_id": ""}}),
        ] {
            let openai = json!({
                "model": "m",
                "messages": [{"role": "user", "content": [part]}]
            });
            assert!(openai_to_anthropic_request(&openai).is_err(), "{part}");
        }
    }

    #[test]
    fn document_media_type_is_normalized_and_validated() {
        // Batch C audit: the document path compared the raw data-URI
        // meta to "text/plain" and forwarded any other meta verbatim
        // as the Anthropic media_type, unlike the image path.
        let request = |file_data: &str| {
            json!({
                "model": "m",
                "messages": [{"role": "user", "content": [
                    {"type": "file", "file": {"filename": "a.txt",
                        "file_data": file_data}}
                ]}]
            })
        };
        // Charset parameter (and case) must not defeat text/plain
        // detection: this is a text document, not a base64 blob
        // with media_type "Text/Plain;charset=utf-8".
        let anth =
            openai_to_anthropic_request(&request("data:Text/Plain;charset=utf-8;base64,aGVsbG8="))
                .unwrap();
        let source = &anth["messages"][0]["content"][0]["source"];
        assert_eq!(source["type"], "text", "{source}");
        assert_eq!(source["media_type"], "text/plain");
        assert_eq!(source["data"], "hello");

        // PDF with parameters normalizes to application/pdf.
        let anth = openai_to_anthropic_request(&request(
            "data:Application/PDF;name=a.pdf;base64,JVBERi0=",
        ))
        .unwrap();
        let source = &anth["messages"][0]["content"][0]["source"];
        assert_eq!(source["type"], "base64", "{source}");
        assert_eq!(source["media_type"], "application/pdf");

        // Any other base64 document media type is not expressible
        // as an Anthropic document: loud Err, not a verbatim
        // media_type the upstream 400s on.
        let err = openai_to_anthropic_request(&request("data:image/png;base64,iVBORw0KGgo="))
            .unwrap_err();
        assert!(err.contains("image/png"), "{err}");

        // Padding outside the final base64 chunk is invalid: the
        // decoder used to accept AB==CD== as two padded groups.
        assert_eq!(base64_decode("AB==CD=="), None);
        assert_eq!(base64_decode("aGVsbG8="), Some(b"hello".to_vec()));
    }

    #[test]
    fn cache_control_on_parts_tools_and_system_preserved() {
        // Item 5, OpenAI-client side.
        let openai = json!({
            "model": "m",
            "messages": [
                {"role": "system", "content": [
                    {"type": "text", "text": "sys", "cache_control": {"type": "ephemeral"}}
                ]},
                {"role": "user", "content": [
                    {"type": "text", "text": "ctx", "cache_control": {"type": "ephemeral"}},
                    {"type": "text", "text": "q"}
                ]}
            ],
            "tools": [{"type": "function",
                       "function": {"name": "f", "parameters": {"type": "object"}},
                       "cache_control": {"type": "ephemeral"}}]
        });
        let anth = openai_to_anthropic_request(&openai).unwrap();
        assert_eq!(
            anth["system"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        assert_eq!(
            anth["messages"][0]["content"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        assert_eq!(
            anth["tools"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
    }

    #[test]
    fn params_top_k_parallel_response_format_map() {
        // `json_object` has no Anthropic equivalent: loud Err so
        // the combo fails over instead of silently dropping it.
        let openai = json!({
            "model": "m",
            "top_k": 20,
            "parallel_tool_calls": false,
            "response_format": {"type": "json_schema",
                "json_schema": {"name": "r", "schema": {"type": "object"}}},
            "messages": [{"role": "user", "content": "hi"}]
        });
        let anth = openai_to_anthropic_request(&openai).unwrap();
        assert_eq!(anth["top_k"], 20);
        assert_eq!(anth["tool_choice"]["type"], "auto");
        assert_eq!(anth["tool_choice"]["disable_parallel_tool_use"], true);
        assert_eq!(anth["output_config"]["format"]["type"], "json_schema");

        let json_object = json!({
            "model": "m",
            "response_format": {"type": "json_object"},
            "messages": [{"role": "user", "content": "hi"}]
        });
        assert!(openai_to_anthropic_request(&json_object).is_err());
    }

    #[test]
    fn stream_thinking_delta_becomes_reasoning_content() {
        // Item 3, streaming toward OpenAI clients, signature included.
        let mut s = AnthropicToOpenAiStream::new("m");
        s.push(&json!({"type": "message_start", "message": {"id": "msg_1"}}).to_string());
        s.push(
            &json!({"type": "content_block_start", "index": 0,
                       "content_block": {"type": "thinking", "thinking": "", "signature": ""}})
            .to_string(),
        );
        let chunks = s.push(
            &json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "thinking_delta", "thinking": "hmm"}})
            .to_string(),
        );
        assert!(
            chunks[0].contains("\"reasoning_content\":\"hmm\""),
            "{chunks:?}"
        );
        let chunks = s.push(
            &json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "signature_delta", "signature": "sig1"}})
            .to_string(),
        );
        assert!(
            chunks[0].contains("\"reasoning_signature\":\"sig1\""),
            "{chunks:?}"
        );
    }

    #[test]
    fn stream_block_start_initial_text_and_tool_input_not_lost() {
        // Item 8: content carried in content_block_start.
        let mut s = AnthropicToOpenAiStream::new("m");
        s.push(&json!({"type": "message_start", "message": {"id": "msg_1"}}).to_string());
        let chunks = s.push(
            &json!({"type": "content_block_start", "index": 0,
            "content_block": {"type": "text", "text": "initial "}})
            .to_string(),
        );
        assert!(chunks[0].contains("initial"), "{chunks:?}");
        let chunks = s.push(
            &json!({"type": "content_block_start", "index": 1,
            "content_block": {"type": "tool_use", "id": "tu1", "name": "f",
                              "input": {"x": 1}}})
            .to_string(),
        );
        assert!(chunks[0].contains("\\\"x\\\":1"), "{chunks:?}");
    }

    #[test]
    fn stream_tool_use_without_message_delta_finishes_tool_calls() {
        // Item 8: no message_delta, EOF after a tool block.
        let mut s = AnthropicToOpenAiStream::new("m");
        s.push(&json!({"type": "message_start", "message": {"id": "msg_1"}}).to_string());
        s.push(
            &json!({"type": "content_block_start", "index": 0,
            "content_block": {"type": "tool_use", "id": "tu1", "name": "f", "input": {}}})
            .to_string(),
        );
        let chunks = s.finish();
        assert!(
            chunks
                .iter()
                .any(|c| c.contains("\"finish_reason\":\"tool_calls\"")),
            "{chunks:?}"
        );
        // And via message_stop with no delta either.
        let mut s = AnthropicToOpenAiStream::new("m");
        s.push(&json!({"type": "message_start", "message": {"id": "msg_1"}}).to_string());
        s.push(
            &json!({"type": "content_block_start", "index": 0,
            "content_block": {"type": "tool_use", "id": "tu1", "name": "f", "input": {}}})
            .to_string(),
        );
        let chunks = s.push(&json!({"type": "message_stop"}).to_string());
        assert!(
            chunks
                .iter()
                .any(|c| c.contains("\"finish_reason\":\"tool_calls\"")),
            "{chunks:?}"
        );
    }

    #[test]
    fn stream_deltas_after_error_are_not_forwarded() {
        // Item 8.
        let mut s = AnthropicToOpenAiStream::new("m");
        s.push(&json!({"type": "message_start", "message": {"id": "msg_1"}}).to_string());
        let err = s.push(
            &json!({"type": "error",
            "error": {"type": "api_error", "message": "boom"}})
            .to_string(),
        );
        assert_eq!(err.len(), 1);
        let after = s.push(
            &json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "text_delta", "text": "late"}})
            .to_string(),
        );
        assert!(after.is_empty(), "{after:?}");
    }

    #[test]
    fn stream_message_delta_usage_input_tokens_captured() {
        // Item 9: message_delta usage may restate input/cache tokens.
        let mut s = AnthropicToOpenAiStream::new("m");
        s.push(
            &json!({"type": "message_start",
            "message": {"id": "msg_1", "usage": {"input_tokens": 5, "output_tokens": 0}}})
            .to_string(),
        );
        s.push(
            &json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "text_delta", "text": "hi"}})
            .to_string(),
        );
        s.push(
            &json!({"type": "message_delta",
            "delta": {"stop_reason": "end_turn"},
            "usage": {"input_tokens": 8, "output_tokens": 3,
                      "cache_read_input_tokens": 2}})
            .to_string(),
        );
        let chunks = s.push(&json!({"type": "message_stop"}).to_string());
        let usage = chunks.iter().find(|c| c.contains("\"usage\"")).unwrap();
        // prompt = 8 uncached + 2 cache-read.
        assert!(usage.contains("\"prompt_tokens\":10"), "{usage}");
        assert!(usage.contains("\"cached_tokens\":2"), "{usage}");
    }

    #[test]
    fn refusal_pause_and_stop_sequence_mapping() {
        // Item 10: refusal -> content_filter with refusal text;
        // pause_turn/stop_sequence -> stop with the exact value
        // preserved on the choice.
        let refusal = json!({
            "id": "msg_1",
            "content": [{"type": "text", "text": "I can't do that."}],
            "stop_reason": "refusal",
            "usage": {"input_tokens": 3, "output_tokens": 4}
        });
        let out = anthropic_to_openai_response(&refusal, "m");
        assert_eq!(out["choices"][0]["finish_reason"], "content_filter");
        assert_eq!(out["choices"][0]["message"]["refusal"], "I can't do that.");

        let pause = json!({
            "id": "msg_2",
            "content": [{"type": "text", "text": "working"}],
            "stop_reason": "pause_turn",
            "usage": {"input_tokens": 3, "output_tokens": 4}
        });
        let out = anthropic_to_openai_response(&pause, "m");
        assert_eq!(out["choices"][0]["finish_reason"], "stop");
        assert_eq!(out["choices"][0]["stop_reason"], "pause_turn");

        let seq = json!({
            "id": "msg_3",
            "content": [{"type": "text", "text": "done"}],
            "stop_reason": "stop_sequence",
            "stop_sequence": "END",
            "usage": {"input_tokens": 3, "output_tokens": 4}
        });
        let out = anthropic_to_openai_response(&seq, "m");
        assert_eq!(out["choices"][0]["finish_reason"], "stop");
        assert_eq!(out["choices"][0]["stop_sequence"], "END");
        // And back to an Anthropic client.
        let back = crate::anthropic::openai_to_anthropic_response(&out, "m");
        assert_eq!(back["stop_reason"], "stop_sequence");
        assert_eq!(back["stop_sequence"], "END");
    }

    #[test]
    fn end_turn_with_tool_use_block_reports_tool_calls() {
        // Wave 57 batch B: an Anthropic-shaped upstream that
        // ends `end_turn`/`stop_sequence` beside a complete
        // tool_use block must not reach OpenAI clients as a
        // plain `stop` (they drop the call). Truncation and
        // refusal still win; pause_turn keeps its exact value
        // on the choice for the Anthropic round trip.
        for (stop_reason, expected) in [
            ("end_turn", "tool_calls"),
            ("stop_sequence", "tool_calls"),
            ("pause_turn", "tool_calls"),
            ("tool_use", "tool_calls"),
            ("max_tokens", "length"),
            ("refusal", "content_filter"),
            // Wave 58 audit: promotion is allowlisted; an
            // error/unknown stop label beside a complete
            // call stays `stop`, never callable.
            ("error", "stop"),
            ("some_future_reason", "stop"),
        ] {
            let anth = json!({
                "id": "msg_1",
                "content": [{"type": "tool_use", "id": "tu_1",
                             "name": "f", "input": {"x": 1}}],
                "stop_reason": stop_reason,
                "usage": {"input_tokens": 3, "output_tokens": 4}
            });
            let mut out = anthropic_to_openai_response(&anth, "m");
            assert_eq!(
                out["choices"][0]["finish_reason"], expected,
                "{stop_reason}: {out}"
            );
            // Wave 59 audit: composed pipeline — the generic
            // normalizer must not re-promote a locked `stop`,
            // and strips the marker.
            crate::finish::normalize_tool_finish_reason(&mut out);
            assert_eq!(
                out["choices"][0]["finish_reason"], expected,
                "composed {stop_reason}: {out}"
            );
            assert!(out["choices"][0]
                .get(crate::finish::FINISH_LOCKED_MARKER)
                .is_none());
            if stop_reason == "pause_turn" {
                assert_eq!(out["choices"][0]["stop_reason"], "pause_turn");
            }
        }
        // Incomplete identity (empty or whitespace-only id
        // or name, wave 58) never promotes.
        for block in [
            json!({"type": "tool_use", "id": "", "name": "f", "input": {}}),
            json!({"type": "tool_use", "id": "tu_1", "name": "", "input": {}}),
            json!({"type": "tool_use", "id": "  ", "name": "f", "input": {}}),
            json!({"type": "tool_use", "id": "tu_1", "name": " \t", "input": {}}),
        ] {
            let anth = json!({"content": [block], "stop_reason": "end_turn"});
            let out = anthropic_to_openai_response(&anth, "m");
            assert_eq!(out["choices"][0]["finish_reason"], "stop", "{out}");
        }

        // Streaming: explicit end_turn after a tool_use block.
        let mut s = AnthropicToOpenAiStream::new("m");
        let mut out = Vec::new();
        for ev in [
            json!({"type": "message_start", "message": {
                "id": "msg_1", "usage": {"input_tokens": 3}}}),
            json!({"type": "content_block_start", "index": 0,
                   "content_block": {"type": "tool_use", "id": "tu_1",
                                     "name": "f", "input": {}}}),
            json!({"type": "content_block_delta", "index": 0,
                   "delta": {"type": "input_json_delta",
                             "partial_json": "{\"x\":1}"}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "message_delta",
                   "delta": {"stop_reason": "end_turn"},
                   "usage": {"output_tokens": 4}}),
            json!({"type": "message_stop"}),
        ] {
            out.extend(s.push(&ev.to_string()));
        }
        assert!(
            out.iter()
                .any(|c| c.contains("\"finish_reason\":\"tool_calls\"")),
            "{out:?}"
        );

        // Streaming allowlist (wave 58): an unknown stop
        // label after a complete tool_use block, and a
        // whitespace-only identity under end_turn, both
        // finish `stop`.
        for (id, name, stop_reason) in [
            ("tu_1", "f", "some_future_reason"),
            ("  ", "f", "end_turn"),
            ("tu_1", "  ", "end_turn"),
        ] {
            let mut s = AnthropicToOpenAiStream::new("m");
            let mut out = Vec::new();
            for ev in [
                json!({"type": "content_block_start", "index": 0,
                       "content_block": {"type": "tool_use", "id": id,
                                         "name": name, "input": {}}}),
                json!({"type": "message_delta",
                       "delta": {"stop_reason": stop_reason},
                       "usage": {"output_tokens": 4}}),
                json!({"type": "message_stop"}),
            ] {
                out.extend(s.push(&ev.to_string()));
            }
            assert!(
                out.iter().any(|c| c.contains("\"finish_reason\":\"stop\"")),
                "{id:?}/{name:?}/{stop_reason}: {out:?}"
            );
            assert!(
                !out.iter()
                    .any(|c| c.contains("\"finish_reason\":\"tool_calls\"")),
                "{id:?}/{name:?}/{stop_reason}: {out:?}"
            );
            // Wave 59 audit: composed streaming pipeline.
            let mut normalizer = crate::finish::ToolFinishStreamNormalizer::new();
            for raw in &out {
                let mut chunk: Value = serde_json::from_str(raw).unwrap();
                normalizer.observe_chunk(&mut chunk);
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
    }

    #[test]
    fn thinking_response_becomes_reasoning_content_with_blocks() {
        // Item 3, non-streaming toward OpenAI clients.
        let anth = json!({
            "id": "msg_1",
            "content": [
                {"type": "thinking", "thinking": "hmm", "signature": "sig"},
                {"type": "redacted_thinking", "data": "opaque"},
                {"type": "text", "text": "answer"}
            ],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 3, "output_tokens": 4}
        });
        let out = anthropic_to_openai_response(&anth, "m");
        let message = &out["choices"][0]["message"];
        assert_eq!(message["reasoning_content"], "hmm");
        assert_eq!(message["content"], "answer");
        assert_eq!(
            message["_vibe_thinking_blocks"].as_array().unwrap().len(),
            2
        );
        // Thinking-only: content is "", not null without tool_calls.
        let only = json!({
            "id": "msg_2",
            "content": [{"type": "thinking", "thinking": "hmm", "signature": "sig"}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 3, "output_tokens": 4}
        });
        let out = anthropic_to_openai_response(&only, "m");
        assert_eq!(out["choices"][0]["message"]["content"], "");
    }

    #[test]
    fn stream_tool_block_caps_fail_cleanly() {
        // Distinct tool_use block indices retained in tool_indices
        // are capped; exceeding the cap emits the OpenAI error
        // payload and terminates the stream.
        let mut s = AnthropicToOpenAiStream::new("m");
        let mut errored = false;
        for i in 0..=MAX_TOOL_CALLS_PER_STREAM {
            let ev = json!({"type": "content_block_start", "index": i,
                            "content_block": {"type": "tool_use",
                                              "id": format!("tu_{i}"), "name": "f",
                                              "input": {}}})
            .to_string();
            let out = s.push(&ev);
            if out.iter().any(|c| c.contains("\"error\"")) {
                assert_eq!(
                    i, MAX_TOOL_CALLS_PER_STREAM,
                    "cap binds exactly at the limit"
                );
                errored = true;
            }
        }
        assert!(errored, "stream failed at the tool-block cap");
        assert!(s.tool_indices.len() <= MAX_TOOL_CALLS_PER_STREAM);
        let ev = json!({"type": "content_block_start", "index": 9999,
                        "content_block": {"type": "tool_use", "id": "tu_x",
                                          "name": "f", "input": {}}})
        .to_string();
        assert!(s.push(&ev).is_empty(), "nothing after the terminal error");

        // Oversized id/name fail the same way.
        let mut s = AnthropicToOpenAiStream::new("m");
        let ev = json!({"type": "content_block_start", "index": 0,
                        "content_block": {"type": "tool_use",
                                          "id": "x".repeat(MAX_TOOL_ID_BYTES + 1),
                                          "name": "f", "input": {}}})
        .to_string();
        let out = s.push(&ev);
        assert!(
            out.iter().any(|c| c.contains("\"error\"")),
            "oversized id fails cleanly: {out:?}"
        );
        assert!(s.tool_indices.is_empty());
    }

    #[test]
    fn stream_server_block_state_is_capped() {
        // Batch C audit: server_blocks (distinct verbatim
        // server-tool block indices) grew without bound, unlike
        // tool_indices. Past the cap the stream fails with the
        // same OpenAI error payload instead of retaining more.
        let mut s = AnthropicToOpenAiStream::new("m");
        let mut errored = false;
        for i in 0..=MAX_TOOL_CALLS_PER_STREAM {
            let ev = json!({"type": "content_block_start", "index": i,
                            "content_block": {"type": "server_tool_use",
                                              "id": format!("srv_{i}"),
                                              "name": "web_search",
                                              "input": {}}})
            .to_string();
            let out = s.push(&ev);
            if out.iter().any(|c| c.contains("\"error\"")) {
                assert_eq!(
                    i, MAX_TOOL_CALLS_PER_STREAM,
                    "cap binds exactly at the limit"
                );
                errored = true;
            }
        }
        assert!(errored, "stream failed at the server-block cap");
        assert!(s.server_blocks.len() <= MAX_TOOL_CALLS_PER_STREAM);
        let ev = json!({"type": "content_block_start", "index": 9999,
                        "content_block": {"type": "server_tool_use",
                                          "id": "srv_x", "name": "web_search",
                                          "input": {}}})
        .to_string();
        assert!(s.push(&ev).is_empty(), "nothing after the terminal error");
    }

    // -- wave 14 translate audit -------------------------------------------

    #[test]
    fn synthesized_tool_ids_unique_across_turns() {
        let openai = json!({
            "model": "m",
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": null, "tool_calls": [
                    {"type": "function", "function": {"name": "f", "arguments": "{}"}}
                ]},
                {"role": "tool", "tool_call_id": "toolu_0", "content": "ok"},
                {"role": "assistant", "content": null, "tool_calls": [
                    {"type": "function", "function": {"name": "f", "arguments": "{}"}}
                ]},
                {"role": "tool", "tool_call_id": "toolu_1", "content": "ok"},
                {"role": "assistant", "content": null,
                 "function_call": {"name": "g", "arguments": "{}"}},
                {"role": "function", "name": "g", "content": "ok"},
                {"role": "assistant", "content": null,
                 "function_call": {"name": "g", "arguments": "{}"}},
                {"role": "function", "name": "g", "content": "ok"}
            ]
        });
        let out = openai_to_anthropic_request(&openai).unwrap();
        let mut tool_use_ids = Vec::new();
        let mut result_ids = Vec::new();
        for msg in out["messages"].as_array().unwrap() {
            for block in msg["content"].as_array().unwrap() {
                match block["type"].as_str() {
                    Some("tool_use") => {
                        tool_use_ids.push(block["id"].as_str().unwrap().to_string())
                    }
                    Some("tool_result") => {
                        result_ids.push(block["tool_use_id"].as_str().unwrap().to_string())
                    }
                    _ => {}
                }
            }
        }
        let mut unique = tool_use_ids.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(
            unique.len(),
            tool_use_ids.len(),
            "ids unique: {tool_use_ids:?}"
        );
        assert_eq!(tool_use_ids, result_ids, "results pair with uses in order");
    }

    #[test]
    fn inexpressible_requests_err_toward_anthropic() {
        let base = |extra: Value| {
            let mut body = json!({
                "model": "m",
                "messages": [{"role": "user", "content": "hi"}]
            });
            body.as_object_mut().unwrap().extend(
                extra
                    .as_object()
                    .unwrap()
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone())),
            );
            body
        };
        for (extra, needle) in [
            (json!({"n": 2}), "n"),
            (
                json!({"response_format": {"type": "json_object"}}),
                "json_object",
            ),
            // Wave 48 audit: an unknown `response_format` type
            // was silently dropped (and `dropped_fields` calls
            // the field consumed, so nothing signalled it),
            // unlike Gemini/Ollama's loud Err; a null/non-object
            // schema was forwarded into `output_config.format`.
            (
                json!({"response_format": {"type": "yaml"}}),
                "response_format",
            ),
            (
                json!({"response_format": {"type": "json_schema",
                        "json_schema": {"schema": null}}}),
                "json_schema",
            ),
            (
                json!({"response_format": {"type": "json_schema",
                        "json_schema": {"schema": "object"}}}),
                "json_schema",
            ),
            (
                json!({"functions": [{"name": "f", "parameters": {"type": "object"}}]}),
                "functions",
            ),
            (json!({"seed": 42}), "seed"),
            (json!({"presence_penalty": 0.5}), "presence_penalty"),
            (json!({"frequency_penalty": -0.5}), "frequency_penalty"),
            (json!({"max_tokens": 0}), "max_tokens"),
            // Wrong-typed inexpressible fields are loud,
            // never silently dropped as if absent.
            (json!({"n": "2"}), "n"),
            (json!({"n": 1.5}), "n"),
            (json!({"logprobs": "true"}), "logprobs"),
            (json!({"functions": {"name": "f"}}), "functions"),
            (json!({"_vibe_anthropic_fields": ["x"]}), "Anthropic"),
        ] {
            let err = openai_to_anthropic_request(&base(extra.clone()))
                .expect_err(&format!("{extra} must err"));
            assert!(err.contains(needle), "{extra}: {err}");
        }
        // n: 1 and zero penalties are expressible (no-ops);
        // null wrong-type carriers are absent, not errors.
        openai_to_anthropic_request(&base(json!({"n": 1, "presence_penalty": 0.0}))).unwrap();
        openai_to_anthropic_request(&base(json!({
            "n": null, "logprobs": null, "functions": null,
            "_vibe_anthropic_fields": null
        })))
        .unwrap();
        // user -> metadata.user_id; reasoning.effort nested.
        let out = openai_to_anthropic_request(&base(json!({
            "user": "user-123",
            "reasoning": {"effort": "high"},
            "max_tokens": 32768
        })))
        .unwrap();
        assert_eq!(out["metadata"]["user_id"], "user-123", "{out}");
        assert_eq!(out["thinking"]["type"], "enabled", "{out}");
        assert_eq!(out["thinking"]["budget_tokens"], 16384, "{out}");
    }

    #[test]
    fn prewarm_emits_zero_only_with_marker() {
        let base = |extra: Value| {
            let mut body = json!({
                "model": "m",
                "messages": [{"role": "user", "content": "hi"}]
            });
            body.as_object_mut().unwrap().extend(
                extra
                    .as_object()
                    .unwrap()
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone())),
            );
            body
        };
        // Marker + 0: emits exactly 0, never the 4096 default,
        // and the marker itself never reaches the wire.
        let out = openai_to_anthropic_request(&base(json!({
            "max_tokens": 0, "_vibe_prewarm": true
        })))
        .unwrap();
        assert_eq!(out["max_tokens"], 0, "{out}");
        assert!(out.get("_vibe_prewarm").is_none(), "{out}");
        assert!(out.get("stream").is_none(), "{out}");
        // Bare 0 without the marker stays loud (an OpenAI
        // client's zero is not a pre-warm).
        let err = openai_to_anthropic_request(&base(json!({"max_tokens": 0}))).unwrap_err();
        assert!(err.contains("max_tokens"), "{err}");
        // Marker without 0 is an inconsistency, never a
        // generating request at the default or the stated cap.
        for extra in [
            json!({"_vibe_prewarm": true}),
            json!({"_vibe_prewarm": true, "max_tokens": 64}),
        ] {
            let err = openai_to_anthropic_request(&base(extra.clone())).unwrap_err();
            assert!(err.contains("pre-warm"), "{extra}: {err}");
        }
        // Canonical spellings of the incompatible combinations
        // refuse here too (defense in depth).
        for extra in [
            json!({"max_tokens": 0, "_vibe_prewarm": true, "stream": true}),
            json!({"max_tokens": 0, "_vibe_prewarm": true,
                   "_vibe_thinking": {"type": "enabled", "budget_tokens": 2048}}),
            json!({"max_tokens": 0, "_vibe_prewarm": true,
                   "_vibe_output_config": {"format": {"type": "json_schema",
                                                       "schema": {"type": "object"}}}}),
            json!({"max_tokens": 0, "_vibe_prewarm": true,
                   "response_format": {"type": "json_schema",
                                       "json_schema": {"schema": {"type": "object"}}}}),
            json!({"max_tokens": 0, "_vibe_prewarm": true,
                   "tools": [{"type": "function",
                              "function": {"name": "f",
                                           "parameters": {"type": "object"}}}],
                   "tool_choice": "required"}),
        ] {
            assert!(
                openai_to_anthropic_request(&base(extra.clone())).is_err(),
                "{extra} must refuse"
            );
        }
        // Disabled thinking + auto tool choice stay compatible.
        let out = openai_to_anthropic_request(&base(json!({
            "max_tokens": 0, "_vibe_prewarm": true,
            "_vibe_thinking": {"type": "disabled"},
            "tools": [{"type": "function",
                       "function": {"name": "f", "parameters": {"type": "object"}}}],
            "tool_choice": "auto"
        })))
        .unwrap();
        assert_eq!(out["max_tokens"], 0, "{out}");
        assert_eq!(out["thinking"]["type"], "disabled", "{out}");
        assert_eq!(out["tool_choice"]["type"], "auto", "{out}");
    }

    #[test]
    fn tool_input_in_start_not_duplicated_by_delta() {
        let mut stream = AnthropicToOpenAiStream::new("m");
        let mut chunks = Vec::new();
        for ev in [
            json!({"type": "message_start", "message": {"id": "msg_1", "usage": {"input_tokens": 3}}}),
            json!({"type": "content_block_start", "index": 0,
                   "content_block": {"type": "tool_use", "id": "tu_1", "name": "f",
                                     "input": {"city": "Paris"}}}),
            json!({"type": "content_block_delta", "index": 0,
                   "delta": {"type": "input_json_delta",
                             "partial_json": "{\"city\":\"Paris\"}"}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "message_delta",
                   "delta": {"stop_reason": "tool_use", "stop_sequence": null},
                   "usage": {"output_tokens": 2}}),
            json!({"type": "message_stop"}),
        ] {
            chunks.extend(stream.push(&ev.to_string()));
        }
        let joined = chunks.join("\n");
        assert_eq!(joined.matches("Paris").count(), 1, "{joined}");
    }

    #[test]
    fn data_uri_media_type_normalized_and_validated() {
        let body = |url: &str| {
            json!({
                "model": "m",
                "messages": [{"role": "user", "content": [
                    {"type": "image_url", "image_url": {"url": url}}
                ]}]
            })
        };
        let out = openai_to_anthropic_request(&body("data:IMAGE/PNG;charset=binary;base64,AAAA"))
            .unwrap();
        assert_eq!(
            out["messages"][0]["content"][0]["source"]["media_type"], "image/png",
            "{out}"
        );
        for url in [
            "data:image/tiff;base64,AAAA",
            "data:text/html;base64,AAAA",
            "file:///etc/passwd",
            "ftp://example.test/x.png",
        ] {
            assert!(
                openai_to_anthropic_request(&body(url)).is_err(),
                "{url} must err toward Anthropic"
            );
        }
    }

    #[test]
    fn output_text_parts_convert_as_text_everywhere_wave84() {
        // Wave 84 batch A: chat ingress validates
        // output_text parts, but every native converter
        // errored on them. They are text in system, user,
        // and assistant turns toward all three shapes.
        let body = json!({
            "model": "m",
            "messages": [
                {"role": "system", "content": [
                    {"type": "output_text", "text": "sys"}]},
                {"role": "user", "content": [
                    {"type": "output_text", "text": "question"}]},
                {"role": "assistant", "content": [
                    {"type": "output_text", "text": "answer"}]},
                {"role": "user", "content": "again"}
            ]
        });
        let anthropic = openai_to_anthropic_request(&body).unwrap();
        let anthropic_text = anthropic.to_string();
        for text in ["sys", "question", "answer"] {
            assert!(anthropic_text.contains(text), "{anthropic}");
        }
        let gemini = crate::gemini_upstream::openai_to_gemini_request(&body).unwrap();
        let gemini_text = gemini.to_string();
        for text in ["sys", "question", "answer"] {
            assert!(gemini_text.contains(text), "{gemini}");
        }
        let ollama = crate::ollama_upstream::openai_to_ollama_request(&body).unwrap();
        let ollama_text = ollama.to_string();
        for text in ["sys", "question", "answer"] {
            assert!(ollama_text.contains(text), "{ollama}");
        }
    }
}
