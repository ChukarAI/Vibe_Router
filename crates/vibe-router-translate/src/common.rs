//! Shared helpers for the two Anthropic translation directions.
//!
//! Canonical-form extensions (documented in the crate root): fields
//! prefixed `_vibe_` ride the OpenAI-shaped canonical body so an
//! Anthropic-shaped detail that OpenAI shape cannot express (thinking
//! signatures, document blocks, `tool_result.is_error`, mixed
//! text/tool_result ordering) survives Anthropic-client →
//! Anthropic-upstream round trips. They are stripped before an
//! OpenAI-shaped upstream ever sees the body (see `chat`).

use serde_json::{json, Value};

/// Outcome of reading an OpenAI tool call's `arguments`.
pub(crate) enum ToolArguments {
    /// A JSON object, ready to be an Anthropic `tool_use.input`.
    Object(Value),
    /// Valid JSON that is not an object (array, string, number…).
    /// Anthropic `input` must be an object; callers wrap it as
    /// `{"value": …}` so the data survives visibly instead of
    /// becoming a non-object `input` the API rejects.
    NonObject(Value),
    /// A string that is not valid JSON at all — typically truncated
    /// by a `length` finish. Never fabricate a callable `input: {}`
    /// out of this; callers surface it as incomplete.
    Unparseable(String),
}

/// Read `function.arguments`, which providers send as a JSON string,
/// occasionally as an already-decoded JSON object, and sometimes not
/// at all (a no-argument tool). Missing/null/empty means `{}`.
pub(crate) fn parse_tool_arguments(arguments: Option<&Value>) -> ToolArguments {
    match arguments {
        None | Some(Value::Null) => ToolArguments::Object(json!({})),
        Some(Value::Object(_)) => ToolArguments::Object(arguments.cloned().unwrap()),
        Some(Value::String(s)) => {
            if s.trim().is_empty() {
                return ToolArguments::Object(json!({}));
            }
            match serde_json::from_str::<Value>(s) {
                Ok(v @ Value::Object(_)) => ToolArguments::Object(v),
                Ok(v) => ToolArguments::NonObject(v),
                Err(_) => ToolArguments::Unparseable(s.clone()),
            }
        }
        // A bare non-object JSON value as `arguments` itself.
        Some(other) => ToolArguments::NonObject(other.clone()),
    }
}

/// `tool_use.input` for history translation: object as-is, non-object
/// wrapped as `{"value": …}`, unparseable preserved verbatim under
/// `_raw_arguments` so the tool_use/tool_result pairing survives and
/// the truncation stays visible instead of becoming a fabricated
/// callable `{}`.
pub(crate) fn history_tool_input(arguments: Option<&Value>) -> Value {
    match parse_tool_arguments(arguments) {
        ToolArguments::Object(v) => v,
        ToolArguments::NonObject(v) => json!({"value": v}),
        ToolArguments::Unparseable(s) => json!({"_raw_arguments": s}),
    }
}

/// Copy a `cache_control` breakpoint from one JSON object to another
/// when present. Prompt-cache breakpoints are positional: dropping
/// one silently turns a cached prefix into full-price input.
pub(crate) fn copy_cache_control(from: &Value, to: &mut Value) {
    if let Some(cc) = from.get("cache_control") {
        if !cc.is_null() {
            to["cache_control"] = cc.clone();
        }
    }
}

/// One native usage token field as stated (wave 79
/// audit): absent/`null` states nothing, a readable
/// count (provably-zero spellings included) states
/// itself, and any other stated spelling is unreadable
/// and rides canonical usage verbatim so the canonical
/// reader flags the bill unreadable (unpriced) exactly
/// like an OpenAI upstream's same spelling. Native
/// converters used to `unwrap_or(0)` all three alike,
/// booking absent/unreadable usage as a priced reported
/// $0 and partial usage's missing side as reported 0.
#[derive(Debug, Clone, Default)]
pub(crate) enum StatedToken {
    #[default]
    Absent,
    Readable(u64),
    Unreadable(Value),
}

pub(crate) fn stated_token(field: Option<&Value>) -> StatedToken {
    match field {
        None | Some(Value::Null) => StatedToken::Absent,
        Some(value) => match value.as_u64() {
            Some(count) => StatedToken::Readable(count),
            None if !vibe_router_core::token_field_unreadable(Some(value)) => {
                StatedToken::Readable(0)
            }
            None => StatedToken::Unreadable(value.clone()),
        },
    }
}

/// Anthropic thinking `budget_tokens` → OpenAI `reasoning_effort`
/// ladder level. Coarse by design: the exact budget is preserved in
/// `_vibe_thinking` for Anthropic upstreams; this only shapes what an
/// OpenAI-shaped upstream is asked for.
pub(crate) fn budget_to_effort(budget: u64) -> &'static str {
    match budget {
        0..=1024 => "minimal",
        1025..=4096 => "low",
        4097..=8192 => "medium",
        8193..=16384 => "high",
        _ => "xhigh",
    }
}

/// OpenAI `reasoning_effort` → Anthropic thinking `budget_tokens`
/// (Anthropic's minimum budget is 1024). `None` for unknown levels.
pub(crate) fn effort_to_budget(effort: &str) -> Option<u64> {
    match effort.trim().to_ascii_lowercase().as_str() {
        "minimal" => Some(1024),
        "low" => Some(2048),
        "medium" => Some(8192),
        "high" => Some(16384),
        "xhigh" | "max" => Some(32768),
        _ => None,
    }
}

/// Standard base64 encoding (for turning an Anthropic text document
/// into an OpenAI `file_data` data URI without a new dependency).
pub(crate) fn base64_encode(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// Standard base64 decoding; `None` on any invalid character or
/// padding. Used to turn a canonical `file_data` text data URI back
/// into an Anthropic text document source.
pub(crate) fn base64_decode(data: &str) -> Option<Vec<u8>> {
    fn value(b: u8) -> Option<u32> {
        match b {
            b'A'..=b'Z' => Some(u32::from(b - b'A')),
            b'a'..=b'z' => Some(u32::from(b - b'a') + 26),
            b'0'..=b'9' => Some(u32::from(b - b'0') + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes = data.as_bytes();
    if bytes.is_empty() || bytes.len() % 4 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    let chunk_count = bytes.len() / 4;
    for (i, chunk) in bytes.chunks(4).enumerate() {
        let padding = chunk.iter().filter(|&&b| b == b'=').count();
        // Padding terminates the encoding: `=` anywhere but the
        // final chunk (`AB==CD==`) is invalid, not two padded
        // groups concatenated.
        if padding > 2
            || (padding > 0 && i + 1 != chunk_count)
            || (padding > 0 && chunk[4 - padding..].iter().any(|&b| b != b'='))
        {
            return None;
        }
        let mut n: u32 = 0;
        for &b in chunk {
            n = (n << 6) | if b == b'=' { 0 } else { value(b)? };
        }
        out.push((n >> 16) as u8);
        if padding < 2 {
            out.push((n >> 8) as u8);
        }
        if padding < 1 {
            out.push(n as u8);
        }
    }
    Some(out)
}

/// True for Anthropic server-tool blocks (`server_tool_use` and
/// the `*_tool_result` family: `web_search_tool_result`,
/// `code_execution_tool_result`, …). These are executed by the
/// provider, never by the client: canonical form must not turn
/// them into callable OpenAI tool calls.
pub(crate) fn is_server_tool_block(kind: &str) -> bool {
    kind == "server_tool_use" || kind.ends_with("_tool_result")
}

/// Text representation of a server-tool block for OpenAI-shaped
/// clients, who have no server-tool concept: visible and
/// informative, but not an instruction to execute anything
/// locally. Anthropic clients get the verbatim block instead
/// (see `_vibe_server_blocks`); the back-conversion removes
/// exactly this placeholder text when it restores the block.
pub(crate) fn server_tool_placeholder(block: &Value) -> String {
    let kind = block.get("type").and_then(Value::as_str).unwrap_or("");
    if kind == "server_tool_use" {
        let name = block.get("name").and_then(Value::as_str).unwrap_or("");
        let input = block.get("input").cloned().unwrap_or(json!({}));
        format!("[server tool use: {name} {input}]")
    } else {
        // *_tool_result: surface the result text/titles.
        let mut pieces: Vec<String> = Vec::new();
        if let Some(items) = block.get("content").and_then(Value::as_array) {
            for item in items {
                for key in ["title", "url", "text"] {
                    if let Some(v) = item.get(key).and_then(Value::as_str) {
                        if !v.is_empty() {
                            pieces.push(v.to_string());
                        }
                    }
                }
            }
        } else if let Some(text) = block.get("content").and_then(Value::as_str) {
            if !text.is_empty() {
                pieces.push(text.to_string());
            }
        }
        if pieces.is_empty() {
            format!("[{kind}]")
        } else {
            format!("[{kind}: {}]", pieces.join(" — "))
        }
    }
}

/// One SSE frame: `event: <name>` + `data: <json>`.
pub(crate) fn frame(event: &str, data: Value) -> String {
    format!("event: {event}\ndata: {data}\n\n")
}

/// Merge a tool-call id fragment into the accumulated value.
/// Providers send identity three ways: complete once, as append
/// fragments (`call_` + `1`), or cumulative (`call_` + `call_1`).
/// A repeat of the accumulated value is a re-send, not a fragment.
pub(crate) fn merge_identity_fragment(accumulated: &str, fragment: &str) -> String {
    if fragment.is_empty() || fragment == accumulated {
        return accumulated.to_string();
    }
    if accumulated.is_empty() {
        return fragment.to_string();
    }
    if fragment.starts_with(accumulated) {
        return fragment.to_string();
    }
    if accumulated.starts_with(fragment) {
        return accumulated.to_string();
    }
    format!("{accumulated}{fragment}")
}

/// Merge a tool *name* fragment. Like ids, except a repeated
/// fragment with no id beside it is an append fragment, not a
/// re-send: `a` + `a` is the name `aa` arriving in two pieces. A
/// repeat that arrives with the call's id is the provider
/// re-stating the whole identity, and collapses.
pub(crate) fn merge_name_fragment(accumulated: &str, fragment: &str, id_resent: bool) -> String {
    if !fragment.is_empty() && fragment == accumulated && !id_resent {
        return format!("{accumulated}{fragment}");
    }
    merge_identity_fragment(accumulated, fragment)
}

/// Declared tools in a canonical body as `(name, kind)`:
/// function tools, custom tools, verbatim Anthropic tools
/// (kind `tool`), named non-function tools (their stated
/// type), and legacy `functions` definitions.
pub(crate) fn declared_tools(openai: &Value) -> Vec<(String, String)> {
    let mut declared = Vec::new();
    if let Some(tools) = openai.get("tools").and_then(Value::as_array) {
        for tool in tools {
            let verbatim = tool.get("_vibe_anthropic_tool");
            let name = tool
                .get("function")
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
                .or_else(|| {
                    tool.get("custom")
                        .and_then(|c| c.get("name"))
                        .and_then(Value::as_str)
                })
                .or_else(|| verbatim.and_then(|t| t.get("name")).and_then(Value::as_str))
                .or_else(|| tool.get("name").and_then(Value::as_str))
                .unwrap_or_default();
            if name.is_empty() {
                continue;
            }
            let kind = if verbatim.is_some() && tool.get("function").is_none() {
                "tool"
            } else {
                tool.get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("function")
            };
            declared.push((name.to_string(), kind.to_string()));
        }
    }
    if let Some(functions) = openai.get("functions").and_then(Value::as_array) {
        for function in functions {
            if let Some(name) = function.get("name").and_then(Value::as_str) {
                if !name.is_empty() {
                    declared.push((name.to_string(), "function".to_string()));
                }
            }
        }
    }
    declared
}

/// Declared tool names in a canonical body (see
/// [`declared_tools`]).
pub(crate) fn declared_tool_names(openai: &Value) -> Vec<String> {
    declared_tools(openai)
        .into_iter()
        .map(|(name, _)| name)
        .collect()
}

/// The name a named `tool_choice` or an `allowed_tools` entry
/// carries, in any accepted spelling (nested `function` /
/// `custom`, or flat `name`).
pub(crate) fn tool_choice_entry_name(entry: &Value) -> Option<&str> {
    entry
        .get("function")
        .and_then(|f| f.get("name"))
        .and_then(Value::as_str)
        .or_else(|| {
            entry
                .get("custom")
                .and_then(|c| c.get("name"))
                .and_then(Value::as_str)
        })
        .or_else(|| entry.get("name").and_then(Value::as_str))
        .filter(|name| !name.is_empty())
}

/// `(mode, entries)` of an `allowed_tools` choice in either
/// spelling: the OpenAI chat shape nests both under
/// `allowed_tools`; the Responses/canonical shape carries them
/// flat on the choice. `None` when this is not an
/// `allowed_tools` choice.
pub(crate) fn allowed_tools_parts(choice: &Value) -> Option<(Option<&Value>, Option<&Vec<Value>>)> {
    if choice.get("type").and_then(Value::as_str) != Some("allowed_tools") {
        return None;
    }
    let holder = choice
        .get("allowed_tools")
        .filter(|v| v.is_object())
        .unwrap_or(choice);
    Some((
        holder.get("mode"),
        holder.get("tools").and_then(Value::as_array),
    ))
}

/// Shared `tool_choice` validation for every surface: a
/// `required`/`any` choice, a named choice, or an
/// `allowed_tools` list with no (or undeclared) tools is a loud
/// error, never a silent downgrade to `auto`. `auto`/`none`
/// without tools are expressible no-ops and pass. The named
/// kind must match the declared tool's kind and every
/// `allowed_tools` entry must state a matching
/// `function`/`custom` type (wave 33 audit M4): a mismatched
/// spelling forwarded verbatim is an upstream 400 at best and
/// a silently different constraint at worst.
pub fn validate_canonical_tool_choice(openai: &Value) -> Result<(), String> {
    let Some(choice) = openai.get("tool_choice").filter(|v| !v.is_null()) else {
        return Ok(());
    };
    let declared = declared_tools(openai);
    let require_tools = |what: &str| -> Result<(), String> {
        if declared.is_empty() {
            Err(format!(
                "`tool_choice: {what}` without declared tools cannot be honoured; \
                 declare `tools` or use `tool_choice: auto`"
            ))
        } else {
            Ok(())
        }
    };
    if let Some(kind) = choice.as_str() {
        return match kind {
            "auto" | "none" => Ok(()),
            "required" | "any" => require_tools(kind),
            other => Err(format!("`tool_choice: {other}` is not supported")),
        };
    }
    let Some(kind) = choice.get("type").and_then(Value::as_str) else {
        return Err("`tool_choice` must be a string or an object with a `type`".to_string());
    };
    match kind {
        "auto" | "none" | "required" | "any" => {
            // Object spellings of the string choices: only
            // Anthropic's `disable_parallel_tool_use` may ride
            // along (it normalizes to `parallel_tool_calls`);
            // anything else would be dropped silently by
            // normalization, so refuse it loudly.
            if let Some(obj) = choice.as_object() {
                for key in obj.keys() {
                    if !matches!(key.as_str(), "type" | "disable_parallel_tool_use") {
                        return Err(format!(
                            "`tool_choice.{key}` is not supported on a `{kind}` choice"
                        ));
                    }
                }
            }
            if let Some(disable) = choice.get("disable_parallel_tool_use") {
                if !disable.is_boolean() {
                    return Err(
                        "`tool_choice.disable_parallel_tool_use` must be a boolean".to_string()
                    );
                }
            }
            match kind {
                "auto" | "none" => Ok(()),
                _ => require_tools(kind),
            }
        }
        "function" | "custom" | "tool" => {
            let Some(name) = tool_choice_entry_name(choice) else {
                return Err("named `tool_choice` without a function name".to_string());
            };
            let Some((_, declared_kind)) = declared.iter().find(|(n, _)| n == name) else {
                return Err(format!(
                    "`tool_choice` names undeclared tool `{name}`; \
                     a named choice is never silently downgraded to `auto`"
                ));
            };
            // `tool` is Anthropic's spelling and may name a
            // function, custom, or verbatim Anthropic tool; the
            // OpenAI kinds must match the declaration exactly
            // (a `function` choice naming a custom or
            // non-function tool is inexpressible as sent).
            let kind_ok = match kind {
                "tool" => matches!(declared_kind.as_str(), "function" | "custom" | "tool"),
                _ => declared_kind == kind,
            };
            if kind_ok {
                Ok(())
            } else {
                Err(format!(
                    "`tool_choice` of type `{kind}` names tool `{name}` declared as \
                     `{declared_kind}`; the kinds must match"
                ))
            }
        }
        "allowed_tools" => {
            let (mode, entries) = allowed_tools_parts(choice).unwrap_or((None, None));
            if let Some(mode) = mode {
                if !matches!(mode.as_str(), Some("auto" | "required")) {
                    return Err("`tool_choice.mode` must be \"auto\" or \"required\"".to_string());
                }
            }
            let entries = entries.filter(|tools| !tools.is_empty()).ok_or_else(|| {
                "`tool_choice: allowed_tools` without named tools cannot be honoured".to_string()
            })?;
            for entry in entries {
                let entry_kind = entry.get("type").and_then(Value::as_str).unwrap_or("");
                if !matches!(entry_kind, "function" | "custom") {
                    return Err(format!(
                        "`tool_choice: allowed_tools` entry type `{entry_kind}` is not \
                         supported; entries must state `function` or `custom`"
                    ));
                }
                let name = tool_choice_entry_name(entry).unwrap_or_default();
                let Some((_, declared_kind)) = declared.iter().find(|(n, _)| n == name) else {
                    return Err(format!(
                        "`tool_choice: allowed_tools` names undeclared tool `{name}`"
                    ));
                };
                if declared_kind != entry_kind {
                    return Err(format!(
                        "`tool_choice: allowed_tools` entry of type `{entry_kind}` names \
                         tool `{name}` declared as `{declared_kind}`; the kinds must match"
                    ));
                }
            }
            Ok(())
        }
        other => Err(format!("`tool_choice` of type `{other}` is not supported")),
    }
}

/// Normalize an accepted `tool_choice` spelling toward the
/// OpenAI chat shape before the identity forwards it (wave 33
/// audit M4): `any` → `required`, `{type: auto|none|required}`
/// → the string (Anthropic's `disable_parallel_tool_use`
/// becomes `parallel_tool_calls: false`), flat named choices
/// nest under `function`/`custom` (`tool` resolves through the
/// declaration), and flat `allowed_tools` nests into the chat
/// shape with nested entries. Already-shaped choices and
/// anything validation would refuse pass through untouched —
/// normalization never invents a constraint.
pub(crate) fn normalize_tool_choice_for_openai(body: &mut Value) {
    let Some(choice) = body.get("tool_choice").cloned() else {
        return;
    };
    if choice.is_null() {
        return;
    }
    let declared = declared_tools(body);
    let mut parallel_off = false;
    let normalized = normalize_choice(&choice, &declared, &mut parallel_off);
    if let Some(normalized) = normalized {
        body["tool_choice"] = normalized;
    }
    if parallel_off && body.get("parallel_tool_calls").is_none() {
        body["parallel_tool_calls"] = json!(false);
    }
}

fn normalize_choice(
    choice: &Value,
    declared: &[(String, String)],
    parallel_off: &mut bool,
) -> Option<Value> {
    if let Some(kind) = choice.as_str() {
        return (kind == "any").then(|| json!("required"));
    }
    let kind = choice.get("type").and_then(Value::as_str)?;
    match kind {
        "auto" | "none" | "required" | "any" => {
            if choice
                .get("disable_parallel_tool_use")
                .and_then(Value::as_bool)
                == Some(true)
            {
                *parallel_off = true;
            }
            Some(json!(if kind == "any" { "required" } else { kind }))
        }
        "function" | "custom" | "tool" => {
            let name = tool_choice_entry_name(choice)?;
            let nested_kind = match kind {
                "tool" => match declared.iter().find(|(n, _)| n == name) {
                    Some((_, declared_kind)) if declared_kind == "custom" => "custom",
                    _ => "function",
                },
                other => other,
            };
            // Already nested under the right kind: untouched.
            if kind == nested_kind && choice.get(nested_kind).is_some() {
                return None;
            }
            let mut out = choice.clone();
            if let Some(obj) = out.as_object_mut() {
                obj.remove("name");
                obj.insert("type".to_string(), json!(nested_kind));
                obj.insert(nested_kind.to_string(), json!({ "name": name }));
            }
            Some(out)
        }
        "allowed_tools" => {
            let (mode, entries) = allowed_tools_parts(choice)?;
            let entries = entries?;
            let normalized_entries: Vec<Value> =
                entries.iter().map(normalize_allowed_entry).collect();
            let mode = mode.and_then(Value::as_str).unwrap_or("auto");
            let nested = json!({
                "type": "allowed_tools",
                "allowed_tools": { "mode": mode, "tools": normalized_entries },
            });
            // Preserve any other top-level keys the client sent.
            let mut out = nested;
            if let (Some(src), Some(dst)) = (choice.as_object(), out.as_object_mut()) {
                for (key, value) in src {
                    if !matches!(key.as_str(), "type" | "mode" | "tools" | "allowed_tools") {
                        dst.entry(key.clone()).or_insert_with(|| value.clone());
                    }
                }
            }
            (out != *choice).then_some(out)
        }
        _ => None,
    }
}

fn normalize_allowed_entry(entry: &Value) -> Value {
    let Some(kind) = entry.get("type").and_then(Value::as_str) else {
        return entry.clone();
    };
    if !matches!(kind, "function" | "custom") || entry.get(kind).is_some() {
        return entry.clone();
    }
    let Some(name) = tool_choice_entry_name(entry) else {
        return entry.clone();
    };
    let mut out = entry.clone();
    if let Some(obj) = out.as_object_mut() {
        obj.remove("name");
        obj.insert(kind.to_string(), json!({ "name": name }));
    }
    out
}

/// Request fields a native (Anthropic/Gemini/Ollama) shape cannot
/// express: multiple choices, logit bias, logprobs, legacy
/// `functions`, non-text output `modalities`, output `audio`
/// config, `prediction`, non-default `verbosity`,
/// `safety_identifier`, `prompt_cache_key` (both normally
/// stripped + signalled by the transport before shaping,
/// wave 79 batch C; this Err is the converter-level
/// defense if one ever arrives), and a non-`auto`
/// `service_tier` (Anthropic additionally expresses its own
/// `standard_only`). Loud `Err` (the transport treats it as
/// not-contacted and the combo fails over) instead of silently
/// changing semantics. No-op values (`n: 1`, `logprobs: false`,
/// `modalities: ["text"]`, `verbosity: "medium"`,
/// `service_tier: "auto"`, empty identifier/key) pass. A
/// present, non-null field of the wrong type (`n: "2"`,
/// `logprobs: "true"`, `functions: {...}`,
/// `_vibe_anthropic_fields: [...]`) is likewise loud, never
/// silently dropped as if absent.
///
/// Deliberate known loss, NOT rejected here: `cache_control`
/// breakpoints and tool `strict` toward Gemini/Ollama have no
/// spelling in those shapes and are dropped (declared in the
/// conformance fixtures and docs). Rejecting them would block
/// Claude Code failover to Gemini/Ollama candidates entirely;
/// a cache breakpoint is a cost hint, not a semantic constraint.
pub(crate) fn reject_inexpressible(openai: &Value, shape: &str) -> Result<(), String> {
    if let Some(n) = openai.get("n").filter(|v| !v.is_null()) {
        match n.as_u64() {
            Some(1) => {}
            Some(n) => {
                return Err(format!(
                    "`n: {n}` cannot be expressed in {shape} shape (one choice only)"
                ));
            }
            None => {
                return Err(format!(
                    "`n` must be an integer; a non-integer `n` cannot be expressed in {shape} shape"
                ));
            }
        }
    }
    if let Some(functions) = openai.get("functions").filter(|v| !v.is_null()) {
        match functions.as_array() {
            Some(f) if f.is_empty() => {}
            Some(_) => {
                return Err(format!(
                    "legacy `functions` cannot be expressed in {shape} shape; use `tools`"
                ));
            }
            None => {
                return Err(format!(
                    "`functions` must be an array; a non-array `functions` cannot be expressed in {shape} shape; use `tools`"
                ));
            }
        }
    }
    if openai.get("logit_bias").is_some_and(|v| !v.is_null()) {
        return Err(format!("`logit_bias` cannot be expressed in {shape} shape"));
    }
    if let Some(logprobs) = openai.get("logprobs").filter(|v| !v.is_null()) {
        match logprobs.as_bool() {
            Some(false) => {}
            Some(true) => {
                return Err(format!("`logprobs` cannot be expressed in {shape} shape"));
            }
            None => {
                return Err(format!(
                    "`logprobs` must be a boolean; a non-boolean `logprobs` cannot be expressed in {shape} shape"
                ));
            }
        }
    }
    if let Some(modalities) = openai.get("modalities").filter(|v| !v.is_null()) {
        let text_only = modalities
            .as_array()
            .is_some_and(|items| items.iter().all(|item| item.as_str() == Some("text")));
        if !text_only {
            return Err(format!(
                "`modalities` beyond text cannot be expressed in {shape} shape"
            ));
        }
    }
    for field in ["audio", "prediction"] {
        if openai.get(field).is_some_and(|v| !v.is_null()) {
            return Err(format!("`{field}` cannot be expressed in {shape} shape"));
        }
    }
    if let Some(verbosity) = openai.get("verbosity").filter(|v| !v.is_null()) {
        if verbosity.as_str() != Some("medium") {
            return Err(format!(
                "`verbosity` other than the default \"medium\" cannot be expressed \
                 in {shape} shape"
            ));
        }
    }
    for field in ["safety_identifier", "prompt_cache_key"] {
        match openai.get(field).filter(|v| !v.is_null()) {
            None => {}
            Some(Value::String(s)) if s.is_empty() => {}
            Some(_) => {
                return Err(format!("`{field}` cannot be expressed in {shape} shape"));
            }
        }
    }
    // `service_tier`: `auto` is the no-op every shape accepts;
    // Anthropic also expresses its own `standard_only`. Anything
    // else (OpenAI `default`/`flex`/`priority`/`scale`, or an
    // Anthropic `standard_only` toward Gemini/Ollama, whether it
    // arrives canonically or as `_vibe_service_tier`) is a loud
    // failover, not a silent drop.
    let tier_ok = |tier: &str| tier == "auto" || (shape == "Anthropic" && tier == "standard_only");
    for field in ["service_tier", "_vibe_service_tier"] {
        if let Some(tier) = openai.get(field).filter(|v| !v.is_null()) {
            if !tier.as_str().is_some_and(tier_ok) {
                return Err(format!(
                    "`service_tier` other than \"auto\"{} cannot be expressed in {shape} shape",
                    if shape == "Anthropic" {
                        " or \"standard_only\""
                    } else {
                        ""
                    }
                ));
            }
        }
    }
    // Effort spellings: a wrong-typed `reasoning_effort` /
    // `reasoning` / `reasoning.effort` (or an empty string)
    // used to read as absent in every native converter — the
    // client's thinking ask vanished silently. Loud instead,
    // like the other wrong-typed fields above. (An unknown
    // *string* level is each converter's own loud Err, except
    // where effort coercion already stripped it against a
    // model's declared levels.)
    if let Some(effort) = openai.get("reasoning_effort").filter(|v| !v.is_null()) {
        if !effort.as_str().is_some_and(|s| !s.trim().is_empty()) {
            return Err(format!(
                "`reasoning_effort` must be a non-empty string; it cannot be expressed in {shape} shape otherwise"
            ));
        }
    }
    if let Some(reasoning) = openai.get("reasoning").filter(|v| !v.is_null()) {
        let Some(reasoning) = reasoning.as_object() else {
            return Err(format!(
                "`reasoning` must be an object; it cannot be expressed in {shape} shape otherwise"
            ));
        };
        if let Some(effort) = reasoning.get("effort").filter(|v| !v.is_null()) {
            if !effort.as_str().is_some_and(|s| !s.trim().is_empty()) {
                return Err(format!(
                    "`reasoning.effort` must be a non-empty string; it cannot be expressed in {shape} shape otherwise"
                ));
            }
        }
    }
    // Preserved unknown Anthropic top-level fields only restore
    // toward an Anthropic upstream (routing already refuses
    // other candidates via the require-anthropic mark; this is
    // the converter-level backstop). A wrong-typed carrier is
    // loud toward every shape, Anthropic included: restoring
    // nothing would silently drop fields the client sent.
    if let Some(fields) = openai
        .get("_vibe_anthropic_fields")
        .filter(|v| !v.is_null())
    {
        match fields.as_object() {
            Some(fields) if fields.is_empty() => {}
            Some(_) if shape == "Anthropic" => {}
            Some(_) => {
                return Err(format!(
                    "preserved Anthropic request fields cannot be expressed in {shape} shape"
                ));
            }
            None => {
                return Err(format!(
                    "preserved Anthropic request fields must be an object; a non-object carrier cannot be expressed in {shape} shape"
                ));
            }
        }
    }
    Ok(())
}

/// The client's explicit reasoning effort, flat
/// (`reasoning_effort`) or nested (`reasoning.effort`),
/// normalized. `None` when the client did not ask — callers must
/// not synthesize a thinking control unprompted.
pub(crate) fn explicit_reasoning_effort(openai: &Value) -> Option<String> {
    openai
        .get("reasoning_effort")
        .and_then(Value::as_str)
        .or_else(|| {
            openai
                .get("reasoning")
                .and_then(|r| r.get("effort"))
                .and_then(Value::as_str)
        })
        .map(|effort| effort.trim().to_ascii_lowercase())
        .filter(|effort| !effort.is_empty())
}

/// Split a `data:<media>[;params];base64,<data>` URI into its
/// normalized media type and base64 payload. `None` for anything
/// else (http URLs, non-base64 data URIs, a missing media type).
pub(crate) fn parse_data_uri(url: &str) -> Option<(String, String)> {
    let rest = url.strip_prefix("data:")?;
    let (meta, data) = rest.split_once(";base64,")?;
    let media_type = meta
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if media_type.is_empty() || data.is_empty() {
        return None;
    }
    Some((media_type, data.to_string()))
}

/// Text of a canonical content value: a plain string, or the
/// text/input_text/refusal parts of an array joined with `\n`.
/// `None` when an array carries a non-text part — callers that
/// cannot express media there reject instead of dropping it.
pub(crate) fn content_text(content: Option<&Value>) -> Option<String> {
    match content {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Array(parts)) => {
            let mut texts = Vec::new();
            for part in parts {
                match part.get("type").and_then(Value::as_str).unwrap_or("") {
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
                    _ => return None,
                }
            }
            Some(texts.join("\n"))
        }
        Some(Value::Null) | None => Some(String::new()),
        _ => None,
    }
}

/// Stop sequences from the canonical `stop` field (a bare string
/// or an array of strings). A non-string member is a loud error,
/// not a silent drop.
pub(crate) fn stop_sequences(openai: &Value, shape: &str) -> Result<Vec<String>, String> {
    match openai.get("stop") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::String(s)) => Ok(vec![s.clone()]),
        Some(Value::Array(items)) => {
            let mut seqs = Vec::new();
            for item in items {
                match item.as_str() {
                    Some(s) => seqs.push(s.to_string()),
                    None => return Err(format!("`stop` entries must be strings in {shape} shape")),
                }
            }
            Ok(seqs)
        }
        Some(_) => Err(format!("`stop` cannot be expressed in {shape} shape")),
    }
}

/// A synthesized stream/response id, unique enough per process
/// (nanosecond clock, like the Anthropic stream converter).
pub(crate) fn synthesized_id() -> String {
    format!(
        "chatcmpl-{:016x}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    )
}

pub(crate) fn now_unix_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// One OpenAI chunk JSON string for a streaming converter.
pub(crate) fn openai_chunk(
    id: &str,
    model: &str,
    delta: Value,
    finish_reason: Option<&str>,
) -> String {
    json!({
        "id": id,
        "object": "chat.completion.chunk",
        "model": model,
        "created": now_unix_seconds(),
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish_reason}]
    })
    .to_string()
}

/// [`openai_chunk`] with the finish-locked marker set
/// (wave 59 audit): the stated upstream label mapped to
/// `stop` outside the promotion allowlist, so the generic
/// stream normalizer must not re-promote it. It strips the
/// marker before the chunk reaches a client.
pub(crate) fn openai_chunk_finish_locked(
    id: &str,
    model: &str,
    delta: Value,
    finish_reason: Option<&str>,
) -> String {
    json!({
        "id": id,
        "object": "chat.completion.chunk",
        "model": model,
        "created": now_unix_seconds(),
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish_reason,
                     crate::finish::FINISH_LOCKED_MARKER: true}]
    })
    .to_string()
}

/// The terminal usage-only chunk (`choices: []`).
pub(crate) fn openai_usage_chunk(id: &str, model: &str, usage: Value) -> String {
    json!({
        "id": id,
        "object": "chat.completion.chunk",
        "model": model,
        "created": now_unix_seconds(),
        "choices": [],
        "usage": usage
    })
    .to_string()
}

/// An OpenAI-shaped in-stream error payload.
pub(crate) fn openai_error_payload(message: &str, err_type: &str) -> String {
    json!({"error": {"message": message, "type": err_type, "code": err_type}}).to_string()
}

/// An OpenAI-shaped error payload preserving the upstream
/// error's typed classification fields (wave 78 audit: the
/// native converters rebuilt the error from message/type
/// alone, dropping a numeric `code`/`status` and
/// `retry_after`, so a streamed 429/529 classified as a
/// generic 502 with no cooldown or stated wait). `code`
/// keeps its stated JSON value (numeric or string);
/// `status` and `retry_after` ride along when stated.
pub(crate) fn openai_error_payload_typed(error: &Value, default_type: &str) -> String {
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| error.as_str())
        .filter(|m| !m.trim().is_empty())
        .unwrap_or("upstream stream error");
    let err_type = error
        .get("type")
        .and_then(Value::as_str)
        .or_else(|| error.get("status").and_then(Value::as_str))
        .filter(|t| !t.trim().is_empty())
        .unwrap_or(default_type);
    let mut out = json!({"message": message, "type": err_type});
    match error.get("code") {
        Some(code) if !code.is_null() => out["code"] = code.clone(),
        _ => out["code"] = json!(err_type),
    }
    // The stated rejected parameter (wave 81 batch A),
    // bounded like the terminal envelope's: garbage reads
    // as no param, never echoed markup.
    out["param"] = json!(vibe_router_core::UpstreamErrorFields::from_error_value(error).param);
    for field in ["status", "retry_after"] {
        if let Some(value) = error.get(field).filter(|v| !v.is_null()) {
            out[field] = value.clone();
        }
    }
    json!({"error": out}).to_string()
}

/// Identity of one streamed choice across chunks: the stated
/// `index` when present, else its array position (the
/// `FinishLockedChoice` rule — position alone is not an
/// identity for interleaved choices, and an explicit 0 is
/// distinct from a positional 0).
pub(crate) type ChoiceIdentity = (bool, u64);

fn choice_identity(position: usize, choice: &Value) -> ChoiceIdentity {
    match choice.get("index").and_then(Value::as_u64) {
        Some(index) => (true, index),
        None => (false, position as u64),
    }
}

/// A choice a single-choice surface may convert: usable
/// payload, not error-finished, and stating no typed
/// error (wave 86 batch A: the selectors read the first
/// usable choice even when it error-finished, so a
/// mixed good+error body converted the error choice's
/// payload and terminal label instead of the good
/// sibling the non-streaming verdict serves).
fn convertible_choice(choice: &Value) -> bool {
    vibe_router_core::openai_choice_usable(choice)
        && !vibe_router_core::openai_choice_error_finished(choice)
        && vibe_router_core::openai_choice_stated_error(choice).is_none()
}

/// The choice a single-choice surface (Anthropic/Responses)
/// converts from a complete body: the first convertible
/// choice (wave 78 audit: conversion read `choices[0]`
/// while the usable predicate accepts any choice, so
/// content stated only on choice 1 became a clean empty
/// success; wave 86 batch A: an error-finished usable
/// choice is not convertible beside a good sibling),
/// else a usable non-error-finished choice stating an
/// error object under a clean finish, else `choices[0]`
/// only when no non-error usable choice exists, for
/// envelope/finish handling.
pub(crate) fn first_usable_choice(body: &Value) -> Option<&Value> {
    let choices = body.get("choices").and_then(Value::as_array)?;
    choices
        .iter()
        .find(|choice| convertible_choice(choice))
        .or_else(|| {
            choices.iter().find(|choice| {
                vibe_router_core::openai_choice_usable(choice)
                    && !vibe_router_core::openai_choice_error_finished(choice)
            })
        })
        .or_else(|| choices.first())
}

/// The choice a single-choice surface converts from one
/// streamed chunk, locking onto the first convertible
/// choice's identity for the rest of the stream so a
/// usable sibling never mixes into the message. Before
/// any convertible choice, `choices[0]` carries
/// envelope/finish handling as before — except a
/// same-frame good sibling always wins over an
/// error-finished choice 0 (wave 86 batch A). A locked
/// choice absent from a multi-choice chunk yields
/// `None` (nothing of another choice is converted); a
/// single-choice chunk is the locked choice continuing
/// under a shifted position / dropped index, unless it
/// explicitly names a different error choice.
pub(crate) fn select_stream_choice<'a>(
    body: &'a Value,
    locked: &mut Option<ChoiceIdentity>,
) -> Option<&'a Value> {
    let choices = body.get("choices").and_then(Value::as_array)?;
    if let Some(identity) = *locked {
        if let Some(choice) = choices
            .iter()
            .enumerate()
            .find(|(pos, choice)| choice_identity(*pos, choice) == identity)
            .map(|(_, choice)| choice)
        {
            return Some(choice);
        }
        return if choices.len() == 1 {
            let only = choices.first()?;
            let explicit_other = only
                .get("index")
                .and_then(Value::as_u64)
                .is_some_and(|index| (true, index) != identity);
            if explicit_other
                && (vibe_router_core::openai_choice_error_finished(only)
                    || vibe_router_core::openai_choice_stated_error(only).is_some())
            {
                None
            } else {
                Some(only)
            }
        } else {
            None
        };
    }
    if let Some((pos, choice)) = choices
        .iter()
        .enumerate()
        .find(|(_, choice)| convertible_choice(choice))
    {
        *locked = Some(choice_identity(pos, choice));
        return Some(choice);
    }
    choices.first()
}

#[cfg(test)]
mod selector_tests {
    use super::*;

    #[test]
    fn selectors_skip_error_choice_both_orders_wave86() {
        // Wave 86 batch A: an error-finished usable
        // choice converted ahead of the good sibling on
        // Anthropic/Responses, same frame and complete
        // body, in either order.
        let error = json!({"index": 0, "message": {"content": "bad"},
            "delta": {"content": "bad"}, "finish_reason": "error",
            "error": {"message": "slow down", "type": "rate_limit_error"}});
        let good = json!({"index": 1, "message": {"content": "real"},
            "delta": {"content": "real"}, "finish_reason": "stop"});
        for choices in [
            vec![error.clone(), good.clone()],
            vec![good.clone(), error.clone()],
        ] {
            let body = json!({"choices": choices});
            let picked = first_usable_choice(&body).expect("a choice");
            assert_eq!(picked["message"]["content"], json!("real"), "{body}");
            let mut locked = None;
            let picked = select_stream_choice(&body, &mut locked).expect("a choice");
            assert_eq!(picked["delta"]["content"], json!("real"), "{body}");
            assert_eq!(locked, Some((true, 1)));
        }
        // No non-error usable choice: choices[0] still
        // carries the error terminal handling.
        let body = json!({"choices": [error]});
        assert_eq!(
            first_usable_choice(&body).map(|c| c["finish_reason"].clone()),
            Some(json!("error"))
        );
        let mut locked = None;
        assert_eq!(
            select_stream_choice(&body, &mut locked).map(|c| c["finish_reason"].clone()),
            Some(json!("error"))
        );
        assert_eq!(locked, None, "an error choice never locks");
    }
}
