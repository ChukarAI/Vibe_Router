//! OpenAI Responses (`/v1/responses`) protocol translation.
//!
//! The third client surface. Like the Anthropic surface, the
//! canonical body stays OpenAI-chat-shaped: a Responses request is
//! translated into chat-completions shape on the way in and the
//! canonical answer is translated back on the way out. Unlike the
//! Anthropic surface there are **no `_vibe_*` canonical
//! extensions**: everything the response must echo (instructions,
//! original flat tools, tool choice, reasoning/text config, custom
//! tool names) rides server-side in [`ResponsesContext`], so the
//! canonical body is exactly what an OpenAI-shaped upstream — or an
//! Anthropic-shaped one, via the upstream converter — would have
//! received from a chat client.
//!
//! Deliberate v1 limits, all loud `400`s with a `param` instead of
//! silent degradation: server-side state (`previous_response_id`,
//! `conversation`, `prompt`, `background: true`, `item_reference`
//! input items — the Router stores no responses), built-in/server
//! tools (`web_search`, `file_search`, … — the Router cannot
//! execute them and must not pretend the client can), unknown or
//! server input item types, and Files-API `file_id`-only image/file
//! parts (the id is meaningless outside OpenAI's namespace).
//! `store` is accepted and echoes `false` (nothing is
//! stored), `client_metadata` (Codex bookkeeping, wave
//! 79) is accepted as an object of strings and stripped
//! (never forwarded, never echoed),
//! `truncation: "auto"` is accepted and echoes
//! `"disabled"` (the Router never truncates input). Unknown
//! top-level fields are a loud `400` naming the field — never
//! a silent drop (wave 31 M4); `include` accepts only
//! `reasoning.encrypted_content` (surfaced as
//! `encrypted_content: null` on reasoning items: the Router
//! has no encrypted reasoning to give, and says so in-band
//! rather than dropping the request), and `top_logprobs > 0`
//! rejects, since no logprobs are produced.
//!
//! Custom tools (Codex's `apply_patch` is the load-bearing one)
//! become canonical function tools with a single required string
//! `input` parameter; their names ride the context so a canonical
//! tool call can be unwrapped back into a `custom_tool_call` item
//! on the way out, in both the JSON and streaming shapes.
//!
//! Namespace tools (Codex's agent/MCP grouping, wave 79) flatten
//! the same way: each inner function tool becomes a canonical
//! function tool under a collision-safe encoded name (escaped
//! namespace + inner name, capped at 64 chars), the mapping
//! rides the context, and a canonical call returns as a
//! `function_call` item with the original name plus its
//! `namespace` field, in JSON and streaming shapes alike.
//! History `function_call` items carrying `namespace` map back
//! to the encoded canonical name.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};
use vibe_router_core::capped_echo;

use crate::anthropic::{
    ensure_object_schema, reasoning_text, MAX_TOOL_CALLS_PER_STREAM, MAX_TOOL_ID_BYTES,
    MAX_TOOL_NAME_BYTES,
};
use crate::common::{
    first_usable_choice, frame, merge_identity_fragment, merge_name_fragment, select_stream_choice,
    ChoiceIdentity,
};

/// Buffered-argument caps for one stream, mirroring the Anthropic
/// translator: a provider withholding tool identity (or a custom
/// tool's whole input, which buffers until the item closes) must
/// not retain unbounded text. Retained output text/arguments for
/// the terminal response snapshot share the total cap.
const MAX_BUFFERED_ARGS_BYTES_PER_CALL: usize = 8 * 1024 * 1024;
const MAX_RETAINED_OUTPUT_BYTES: usize = 16 * 1024 * 1024;
/// Retained-item caps (wave 78 audit): alternating 1-char
/// reasoning/text deltas mint a new retained item per delta
/// while charging only the delta bytes, so items (and the
/// per-delta scans over them) grew without limit inside the
/// byte cap. Content items cap like tool calls, every item
/// charges a fixed overhead against the retained budget,
/// and total items cap so tool reopening cannot mint
/// unbounded items either.
const MAX_CONTENT_ITEMS_PER_STREAM: usize = 256;
const MAX_STREAM_ITEMS: usize = 1024;
const RETAINED_ITEM_OVERHEAD_BYTES: usize = 1024;

/// A rejected Responses request: the OpenAI error envelope's
/// `message` / `param` / `code`, shaped by the server into a 400.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResponsesError {
    pub message: String,
    pub param: Option<String>,
    pub code: Option<String>,
}

impl ResponsesError {
    fn new(message: impl Into<String>, param: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            param: Some(param.into()),
            code: Some("invalid_request".to_string()),
        }
    }
}

impl std::fmt::Display for ResponsesError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ResponsesError {}

type Result<T> = std::result::Result<T, ResponsesError>;

/// Server-side echo/context for one Responses request: everything
/// the response object must carry that the canonical body cannot,
/// plus the custom-tool names needed to unwrap tool calls. Built
/// by [`responses_to_openai_request`]; never serialized upstream.
#[derive(Debug, Clone)]
pub struct ResponsesContext {
    /// The requested model name, echoed verbatim.
    pub model: String,
    /// `resp_…` id minted for this request.
    pub response_id: String,
    /// Unix seconds at request translation, for `created_at`.
    pub created_at: u64,
    pub instructions: Option<String>,
    /// Original flat tool definitions, echoed as sent.
    pub tools: Vec<Value>,
    /// Original `tool_choice`, echoed as sent (`"auto"` default).
    pub tool_choice: Value,
    pub parallel_tool_calls: bool,
    /// Echo shape: `{"effort": …, "summary": …}` (nulls when unset).
    pub reasoning: Value,
    /// A reasoning summary was requested (`reasoning.summary` /
    /// `generate_summary`): only then is a reasoning output item
    /// emitted, however much reasoning text the upstream produced.
    pub summary_requested: bool,
    /// Echo shape: `{"format": …, "verbosity": …}`.
    pub text: Value,
    pub max_output_tokens: Option<u64>,
    /// Echo values: the client's, or the API defaults (1 / 1) —
    /// the canonical body only carries them when the client sent
    /// them, so an upstream default is never overridden by an
    /// echo default.
    pub temperature: Value,
    pub top_p: Value,
    pub metadata: Value,
    pub service_tier: String,
    pub prompt_cache_key: Option<String>,
    pub safety_identifier: Option<String>,
    /// Names declared as `custom` tools: their canonical calls
    /// unwrap back into `custom_tool_call` items.
    pub custom_tool_names: HashSet<String>,
    /// Namespace tools (wave 79): encoded canonical function
    /// name → `(namespace, original inner name)`. A canonical
    /// call under an encoded name returns as a
    /// `function_call` with the original name + `namespace`.
    pub namespace_tools: HashMap<String, (String, String)>,
    /// `include: ["reasoning.encrypted_content"]` was sent:
    /// reasoning items carry `encrypted_content: null`.
    pub include_encrypted_reasoning: bool,
    /// An input reasoning item carried only
    /// `encrypted_content` (no summary/content text), so
    /// it dropped whole at translation (wave 89 batch A:
    /// silently — the history lost reasoning the client
    /// stated, with no signal). The server merges
    /// `input.reasoning.encrypted_content` into the
    /// dropped-fields signal; signal only, the item
    /// still drops (opaque to every upstream but its
    /// issuer).
    pub encrypted_reasoning_dropped: bool,
}

impl ResponsesContext {
    fn is_custom(&self, name: &str) -> bool {
        self.custom_tool_names.contains(name)
    }

    /// `(namespace, original name)` for an encoded canonical
    /// namespace-tool name, when this request declared it.
    fn namespace_identity(&self, encoded: &str) -> Option<(&str, &str)> {
        self.namespace_tools
            .get(encoded)
            .map(|(namespace, name)| (namespace.as_str(), name.as_str()))
    }

    /// The encoded canonical name declared for one
    /// `(namespace, inner name)` pair, when declared.
    fn encoded_for(&self, namespace: &str, name: &str) -> Option<&str> {
        self.namespace_tools
            .iter()
            .find(|(_, (ns, inner))| ns == namespace && inner == name)
            .map(|(encoded, _)| encoded.as_str())
    }
}

/// Collision-safe canonical name for one namespace tool
/// (wave 79): `ns__<escaped namespace>__<escaped name>`,
/// where escaping keeps `[A-Za-z0-9-]`, maps `_` to `_u`,
/// and every other byte to `_xHH` — so an escaped
/// component never contains `__` and the separator cannot
/// be forged by either side (`a__b`/`c` and `a`/`b__c`
/// encode differently). The result is a valid function
/// name on OpenAI- and Anthropic-shaped upstreams; over
/// 64 chars it truncates with a hash of the full pair
/// appended, and the caller still rejects any duplicate
/// encoded name loudly rather than merging two tools.
fn encode_namespace_tool_name(namespace: &str, name: &str) -> String {
    fn escape(component: &str) -> String {
        let mut out = String::new();
        for byte in component.bytes() {
            match byte {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' => out.push(byte as char),
                b'_' => out.push_str("_u"),
                other => out.push_str(&format!("_x{other:02x}")),
            }
        }
        out
    }
    let encoded = format!("ns__{}__{}", escape(namespace), escape(name));
    if encoded.len() <= 64 {
        return encoded;
    }
    // FNV-1a over the unescaped pair: deterministic across
    // requests, so history for an undeclared namespace
    // tool still encodes to the same canonical name.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in namespace.bytes().chain([0xff]).chain(name.bytes()) {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{}_{hash:016x}", &encoded[..47])
}

fn now_unix_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn mint_id(prefix: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    // Mix in a process-wide counter so two ids minted inside one
    // clock tick (cache hit + stream replay) still differ.
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{prefix}_{:016x}{:08x}", nanos as u64 ^ (n << 32), n as u32)
}

/// Item id derived from a call id (`call_abc` → `fc_abc`), so the
/// same call keeps a stable item id across the JSON and replayed
/// stream shapes. Non-alphanumeric bytes fold to `_`.
fn item_id(prefix: &str, call_id: &str, index: usize) -> String {
    let stem = call_id.strip_prefix("call_").unwrap_or(call_id);
    let cleaned: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        format!("{prefix}_{index}")
    } else {
        format!("{prefix}_{cleaned}")
    }
}

// ---------------------------------------------------------------- request

/// Convert a Responses request body to the canonical OpenAI chat
/// shape, returning the echo context beside it.
pub fn responses_to_openai_request(body: &Value) -> Result<(Value, ResponsesContext)> {
    let obj = body.as_object().ok_or_else(|| ResponsesError {
        message: "request body must be a JSON object".to_string(),
        param: None,
        code: Some("invalid_request".to_string()),
    })?;

    // Top-level allowlist (wave 31 M4): a field this surface
    // does not interpret must not be silently dropped — the
    // client believes it took effect. Loud 400 naming it.
    const KNOWN_FIELDS: &[&str] = &[
        "background",
        "client_metadata",
        "conversation",
        "include",
        "input",
        "instructions",
        "max_output_tokens",
        "metadata",
        "model",
        "parallel_tool_calls",
        "previous_response_id",
        "prompt",
        "prompt_cache_key",
        "reasoning",
        "safety_identifier",
        "service_tier",
        "store",
        "stream",
        "temperature",
        "text",
        "tool_choice",
        "tools",
        "top_logprobs",
        "top_p",
        "truncation",
    ];
    for field in obj.keys() {
        if !KNOWN_FIELDS.contains(&field.as_str()) {
            return Err(ResponsesError::new(
                format!(
                    "unknown field `{}` is not supported on this surface; \
                     remove it rather than having it silently ignored",
                    capped_echo(field)
                ),
                capped_echo(field),
            ));
        }
    }

    // Server-side state the Router does not keep. Each is a loud
    // 400 naming the parameter: silently ignoring
    // `previous_response_id` would answer without the history the
    // client believes it referenced.
    for field in ["previous_response_id", "conversation", "prompt"] {
        if obj.get(field).is_some_and(|v| !v.is_null()) {
            return Err(ResponsesError::new(
                format!(
                    "`{field}` is not supported: Vibe Router stores no responses, \
                     so send the full input history instead"
                ),
                field,
            ));
        }
    }
    match obj.get("background") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => {}
        Some(Value::Bool(true)) => {
            return Err(ResponsesError::new(
                "`background: true` is not supported: Vibe Router stores no responses",
                "background",
            ));
        }
        Some(_) => {
            return Err(ResponsesError::new(
                "`background` must be a boolean",
                "background",
            ));
        }
    }
    // `store` echoes false: nothing is stored.
    if obj
        .get("store")
        .is_some_and(|v| !v.is_boolean() && !v.is_null())
    {
        return Err(ResponsesError::new("`store` must be a boolean", "store"));
    }
    // `client_metadata` (wave 79 audit): Codex sends it on
    // every request as client bookkeeping (session/turn
    // ids). It is not a model knob and takes no effect
    // here, but rejecting it made Codex unusable at all.
    // Accept an object of strings (or null), validate the
    // shape loudly, and strip it: never forwarded
    // upstream (strict upstreams reject unknown fields)
    // and never echoed (it is not in the context).
    if let Some(client_metadata) = obj.get("client_metadata").filter(|v| !v.is_null()) {
        let valid = client_metadata
            .as_object()
            .is_some_and(|map| map.values().all(Value::is_string));
        if !valid {
            return Err(ResponsesError::new(
                "`client_metadata` must be an object of strings",
                "client_metadata",
            ));
        }
    }
    // `include`: only `reasoning.encrypted_content` is
    // handled (reasoning items then carry
    // `encrypted_content: null` — no encrypted reasoning
    // exists to give, surfaced in-band instead of dropped).
    // Every other include names output this surface cannot
    // produce (server-tool results, …): loud 400.
    let mut include_encrypted_reasoning = false;
    if let Some(include) = obj.get("include").filter(|v| !v.is_null()) {
        let Some(items) = include.as_array() else {
            return Err(ResponsesError::new(
                "`include` must be an array of strings",
                "include",
            ));
        };
        for item in items {
            match item.as_str() {
                Some("reasoning.encrypted_content") => {
                    include_encrypted_reasoning = true;
                }
                Some(other) => {
                    return Err(ResponsesError::new(
                        format!(
                            "`include` value `{other}` is not supported: \
                             this surface cannot produce it"
                        ),
                        "include",
                    ));
                }
                None => {
                    return Err(ResponsesError::new(
                        "`include` must be an array of strings",
                        "include",
                    ));
                }
            }
        }
    }
    // `top_logprobs`: no logprobs are produced, so a positive
    // request rejects loudly instead of echoing 0 over a
    // silently dropped knob. `0`/absent is the echo default.
    if let Some(top_logprobs) = obj.get("top_logprobs").filter(|v| !v.is_null()) {
        match top_logprobs.as_u64() {
            Some(0) => {}
            Some(_) => {
                return Err(ResponsesError::new(
                    "`top_logprobs` is not supported: this surface produces no logprobs",
                    "top_logprobs",
                ));
            }
            None => {
                return Err(ResponsesError::new(
                    "`top_logprobs` must be a non-negative integer",
                    "top_logprobs",
                ));
            }
        }
    }
    // `truncation: "auto"` is accepted; the echo is always
    // `"disabled"` because the Router never truncates input — an
    // over-long prompt fails at the upstream, visibly.
    match obj.get("truncation") {
        None | Some(Value::Null) => {}
        Some(Value::String(mode)) if mode == "auto" || mode == "disabled" => {}
        Some(_) => {
            return Err(ResponsesError::new(
                "`truncation` must be \"auto\" or \"disabled\"",
                "truncation",
            ));
        }
    }

    let model = obj
        .get("model")
        .and_then(Value::as_str)
        .filter(|m| !m.trim().is_empty())
        .ok_or_else(|| ResponsesError::new("`model` is required and must be a string", "model"))?
        .to_string();

    let mut ctx = ResponsesContext {
        model: model.clone(),
        response_id: mint_id("resp"),
        created_at: now_unix_seconds(),
        instructions: None,
        tools: Vec::new(),
        tool_choice: json!("auto"),
        parallel_tool_calls: true,
        reasoning: json!({"effort": null, "summary": null}),
        summary_requested: false,
        text: json!({"format": {"type": "text"}, "verbosity": "medium"}),
        max_output_tokens: None,
        temperature: json!(1),
        top_p: json!(1),
        metadata: json!({}),
        service_tier: "default".to_string(),
        prompt_cache_key: None,
        safety_identifier: None,
        custom_tool_names: HashSet::new(),
        namespace_tools: HashMap::new(),
        include_encrypted_reasoning,
        encrypted_reasoning_dropped: false,
    };

    let mut messages: Vec<Value> = Vec::new();
    if let Some(instructions) = obj.get("instructions").filter(|v| !v.is_null()) {
        let text = instructions.as_str().ok_or_else(|| {
            ResponsesError::new("`instructions` must be a string", "instructions")
        })?;
        ctx.instructions = Some(text.to_string());
        if !text.is_empty() {
            messages.push(json!({"role": "system", "content": text}));
        }
    }

    // Tools first: input translation needs the custom-tool names
    // only for validation symmetry, but tool_choice filtering
    // rewrites the canonical tool list, so build it before the
    // body is assembled.
    let (mut canonical_tools, tool_names) = translate_tools(obj, &mut ctx)?;
    let canonical_tool_choice = translate_tool_choice(obj, &mut ctx, &tool_names)?;
    if let Some(allowed) = &canonical_tool_choice.allowed_names {
        canonical_tools.retain(|tool| {
            tool.get("function")
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
                .is_some_and(|name| allowed.contains(name))
        });
    }

    translate_input(obj, &mut messages, &mut ctx)?;
    // Wave 77 batch B: a canonical body with no
    // user/assistant/tool message routed anyway
    // (instructions-only, an encrypted-reasoning-only
    // history, `input: ""`, a role with no content).
    // That is the loud 400 `input: []` already gave: the
    // client believes it sent a turn and nothing here
    // can answer it.
    if !messages.iter().any(canonical_message_counts) {
        return Err(ResponsesError::new(
            if obj.get("input").is_none_or(Value::is_null) {
                "`input` is required and must be a string or an array of items: \
                 `instructions` alone is not a turn"
            } else {
                "`input` must contain at least one user, assistant, or tool \
                 message with content"
            },
            "input",
        ));
    }

    let mut canonical = json!({"model": model, "messages": messages});
    if let Some(stream) = obj.get("stream").filter(|v| !v.is_null()) {
        let stream = stream
            .as_bool()
            .ok_or_else(|| ResponsesError::new("`stream` must be a boolean", "stream"))?;
        canonical["stream"] = json!(stream);
    }
    if !canonical_tools.is_empty() {
        canonical["tools"] = json!(canonical_tools);
        if let Some(choice) = canonical_tool_choice.choice {
            canonical["tool_choice"] = choice;
        }
        match obj.get("parallel_tool_calls").filter(|v| !v.is_null()) {
            None => {}
            Some(Value::Bool(parallel)) => {
                ctx.parallel_tool_calls = *parallel;
                canonical["parallel_tool_calls"] = json!(parallel);
            }
            Some(_) => {
                return Err(ResponsesError::new(
                    "`parallel_tool_calls` must be a boolean",
                    "parallel_tool_calls",
                ));
            }
        }
    } else if obj
        .get("parallel_tool_calls")
        .is_some_and(|v| !v.is_boolean() && !v.is_null())
    {
        return Err(ResponsesError::new(
            "`parallel_tool_calls` must be a boolean",
            "parallel_tool_calls",
        ));
    } else if let Some(parallel) = obj.get("parallel_tool_calls").and_then(Value::as_bool) {
        // Echoed even without tools; only the canonical field is
        // withheld (some upstreams reject it tool-less).
        ctx.parallel_tool_calls = parallel;
    }

    translate_reasoning(obj, &mut ctx, &mut canonical)?;
    translate_text(obj, &mut ctx, &mut canonical)?;

    if let Some(max) = obj.get("max_output_tokens").filter(|v| !v.is_null()) {
        let max = max.as_u64().filter(|n| *n > 0).ok_or_else(|| {
            ResponsesError::new(
                "`max_output_tokens` must be a positive integer",
                "max_output_tokens",
            )
        })?;
        ctx.max_output_tokens = Some(max);
        canonical["max_tokens"] = json!(max);
    }
    for field in ["temperature", "top_p"] {
        if let Some(value) = obj.get(field).filter(|v| !v.is_null()) {
            if !value.is_number() {
                return Err(ResponsesError::new(
                    format!("`{field}` must be a number"),
                    field,
                ));
            }
            canonical[field] = value.clone();
            if field == "temperature" {
                ctx.temperature = value.clone();
            } else {
                ctx.top_p = value.clone();
            }
        }
    }
    if let Some(metadata) = obj.get("metadata").filter(|v| !v.is_null()) {
        let map = metadata.as_object().ok_or_else(|| {
            ResponsesError::new("`metadata` must be an object of strings", "metadata")
        })?;
        // Wave 74 batch B: `metadata.tags` (client-stated
        // request tags, an array of strings validated at
        // ingress) is the one non-string value allowed;
        // every other metadata value stays a string. The
        // object forwards exactly as it arrived.
        let values_ok = map.iter().all(|(key, value)| {
            value.is_string()
                || (key == "tags"
                    && value
                        .as_array()
                        .is_some_and(|items| items.iter().all(Value::is_string)))
        });
        if !values_ok {
            return Err(ResponsesError::new(
                "`metadata` values must be strings",
                "metadata",
            ));
        }
        ctx.metadata = metadata.clone();
        if !map.is_empty() {
            canonical["metadata"] = metadata.clone();
        }
    }
    if let Some(tier) = obj.get("service_tier").filter(|v| !v.is_null()) {
        let tier = tier.as_str().ok_or_else(|| {
            ResponsesError::new("`service_tier` must be a string", "service_tier")
        })?;
        if !matches!(tier, "auto" | "default" | "flex" | "priority" | "scale") {
            return Err(ResponsesError::new(
                format!("`service_tier` value `{tier}` is not supported"),
                "service_tier",
            ));
        }
        ctx.service_tier = tier.to_string();
        canonical["service_tier"] = json!(tier);
    }
    for field in ["prompt_cache_key", "safety_identifier"] {
        if let Some(value) = obj.get(field).filter(|v| !v.is_null()) {
            let value = value
                .as_str()
                .ok_or_else(|| ResponsesError::new(format!("`{field}` must be a string"), field))?;
            canonical[field] = json!(value);
            if field == "prompt_cache_key" {
                ctx.prompt_cache_key = Some(value.to_string());
            } else {
                ctx.safety_identifier = Some(value.to_string());
            }
        }
    }

    Ok((canonical, ctx))
}

/// Declared tool names for `tool_choice` resolution:
/// plain function/custom names as sent, and every
/// canonical name (plain plus encoded namespace tools).
struct DeclaredTools {
    plain: HashSet<String>,
    canonical: HashSet<String>,
}

/// One tool's stated description, validated: a
/// wrong-typed description is loud, never dropped.
fn tool_description(tool: &Value, param: &str) -> Result<Option<String>> {
    match tool.get("description").filter(|v| !v.is_null()) {
        None => Ok(None),
        Some(Value::String(desc)) => Ok(Some(desc.clone())),
        Some(_) => Err(ResponsesError::new(
            format!("`{param}.description` must be a string"),
            format!("{param}.description"),
        )),
    }
}

/// One flat function tool (top-level, or a namespace's
/// inner tool under its encoded canonical name) → the
/// nested canonical function tool. `param` names the
/// tool in errors (`tools[1]` / `tools[1].tools[0]`).
fn canonical_function_tool(
    tool: &Value,
    canonical_name: &str,
    description: Option<String>,
    param: &str,
) -> Result<Value> {
    let mut function = json!({"name": canonical_name});
    if let Some(desc) = description {
        function["description"] = json!(desc);
    }
    let mut schema = tool
        .get("parameters")
        .filter(|v| !v.is_null())
        .cloned()
        .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
    ensure_object_schema(&mut schema).map_err(|e| {
        ResponsesError::new(
            format!("tool `{canonical_name}`: {e}"),
            format!("{param}.parameters"),
        )
    })?;
    function["parameters"] = schema;
    if let Some(strict) = tool.get("strict").filter(|v| !v.is_null()) {
        let strict = strict.as_bool().ok_or_else(|| {
            ResponsesError::new(
                format!("`{param}.strict` must be a boolean"),
                format!("{param}.strict"),
            )
        })?;
        function["strict"] = json!(strict);
    }
    Ok(json!({"type": "function", "function": function}))
}

/// Unknown keys on a tool / `tool_choice` object (and,
/// wave 84 batch D, on an input item / content part)
/// are a loud 400 naming `param.<key>` (wave 80 batch B):
/// `defer_loading` and friends vanished toward the
/// upstream with no signal, then the response echo
/// (`ctx.tools` / `ctx.tool_choice` verbatim) showed
/// them as honoured. Allowlist per spelling, like the
/// `reasoning` / `text` nested allowlists; a `null`
/// value spells unset and passes.
fn check_tool_keys(tool: &Value, param: &str, allowed: &[&str]) -> Result<()> {
    let Some(obj) = tool.as_object() else {
        return Ok(());
    };
    for (key, value) in obj {
        if !value.is_null() && !allowed.contains(&key.as_str()) {
            return Err(unknown_nested_key(param, key));
        }
    }
    Ok(())
}

/// Flat Responses tools → nested canonical function tools.
/// Returns the canonical list and the declared names.
/// Namespace tools (wave 79, Codex) flatten: each inner
/// function tool becomes a canonical function tool under
/// its encoded name (see [`encode_namespace_tool_name`]),
/// the mapping rides `ctx`, and the namespace description
/// folds into each inner tool's description so it
/// survives translation. Built-in / server tools are a
/// 400 listing the type: the Router cannot execute them,
/// and forwarding one as a client function tool would
/// ask the client to run a search locally. A duplicate
/// canonical name (a repeated namespace tool, or a plain
/// tool colliding with an encoded name) is a loud 400:
/// two tools must never merge into one canonical name.
fn translate_tools(
    obj: &serde_json::Map<String, Value>,
    ctx: &mut ResponsesContext,
) -> Result<(Vec<Value>, DeclaredTools)> {
    let mut declared = DeclaredTools {
        plain: HashSet::new(),
        canonical: HashSet::new(),
    };
    let Some(tools) = obj.get("tools").filter(|v| !v.is_null()) else {
        return Ok((Vec::new(), declared));
    };
    let tools = tools
        .as_array()
        .ok_or_else(|| ResponsesError::new("`tools` must be an array", "tools"))?;
    ctx.tools = tools.clone();

    let mut canonical = Vec::new();
    for (i, tool) in tools.iter().enumerate() {
        let kind = tool.get("type").and_then(Value::as_str).unwrap_or("");
        let name = tool.get("name").and_then(Value::as_str).unwrap_or("");
        match kind {
            "function" | "custom" => {
                check_tool_keys(
                    tool,
                    &format!("tools[{i}]"),
                    if kind == "function" {
                        &["type", "name", "description", "parameters", "strict"]
                    } else {
                        &["type", "name", "description", "format"]
                    },
                )?;
                if name.is_empty() {
                    return Err(ResponsesError::new(
                        format!("`tools[{i}].name` is required"),
                        format!("tools[{i}].name"),
                    ));
                }
                if !declared.plain.insert(name.to_string()) {
                    return Err(ResponsesError::new(
                        format!("duplicate tool name `{name}`"),
                        format!("tools[{i}].name"),
                    ));
                }
                if !declared.canonical.insert(name.to_string()) {
                    return Err(ResponsesError::new(
                        format!(
                            "tool name `{name}` collides with the encoded canonical name of a namespace tool"
                        ),
                        format!("tools[{i}].name"),
                    ));
                }
            }
            "namespace" => {
                check_tool_keys(
                    tool,
                    &format!("tools[{i}]"),
                    &["type", "name", "description", "tools"],
                )?;
                if name.is_empty() {
                    return Err(ResponsesError::new(
                        format!("`tools[{i}].name` is required"),
                        format!("tools[{i}].name"),
                    ));
                }
                let namespace_description = tool_description(tool, &format!("tools[{i}]"))?;
                let inner_tools = tool
                    .get("tools")
                    .and_then(Value::as_array)
                    .filter(|inner| !inner.is_empty())
                    .ok_or_else(|| {
                        ResponsesError::new(
                            format!(
                                "`tools[{i}].tools` is required and must be a non-empty array of function tools"
                            ),
                            format!("tools[{i}].tools"),
                        )
                    })?;
                for (j, inner) in inner_tools.iter().enumerate() {
                    let param = format!("tools[{i}].tools[{j}]");
                    let inner_kind = inner.get("type").and_then(Value::as_str).unwrap_or("");
                    if inner_kind != "function" {
                        return Err(ResponsesError::new(
                            if inner_kind.is_empty() {
                                format!("`{param}.type` is required")
                            } else {
                                format!(
                                    "namespace tool type `{inner_kind}` is not supported: only function tools may be declared inside a namespace"
                                )
                            },
                            format!("{param}.type"),
                        ));
                    }
                    check_tool_keys(
                        inner,
                        &param,
                        &["type", "name", "description", "parameters", "strict"],
                    )?;
                    let inner_name = inner.get("name").and_then(Value::as_str).unwrap_or("");
                    if inner_name.is_empty() {
                        return Err(ResponsesError::new(
                            format!("`{param}.name` is required"),
                            format!("{param}.name"),
                        ));
                    }
                    let encoded = encode_namespace_tool_name(name, inner_name);
                    if !declared.canonical.insert(encoded.clone()) {
                        return Err(ResponsesError::new(
                            format!(
                                "duplicate namespace tool `{inner_name}` in namespace `{name}` (encoded canonical name `{encoded}` is already declared)"
                            ),
                            format!("{param}.name"),
                        ));
                    }
                    ctx.namespace_tools
                        .insert(encoded.clone(), (name.to_string(), inner_name.to_string()));
                    let mut parts = vec![format!("[namespace: {name}]")];
                    if let Some(desc) = &namespace_description {
                        if !desc.is_empty() {
                            parts.push(desc.clone());
                        }
                    }
                    if let Some(desc) = tool_description(inner, &param)? {
                        if !desc.is_empty() {
                            parts.push(desc);
                        }
                    }
                    canonical.push(canonical_function_tool(
                        inner,
                        &encoded,
                        Some(parts.join("\n\n")),
                        &param,
                    )?);
                }
                continue;
            }
            "" => {
                return Err(ResponsesError::new(
                    format!("`tools[{i}].type` is required"),
                    format!("tools[{i}].type"),
                ));
            }
            other => {
                return Err(ResponsesError::new(
                    format!(
                        "tool type `{other}` is not supported: Vibe Router cannot execute built-in/server tools; declare a function, custom, or namespace tool instead"
                    ),
                    format!("tools[{i}].type"),
                ));
            }
        }
        let description = tool_description(tool, &format!("tools[{i}]"))?;
        if kind == "function" {
            canonical.push(canonical_function_tool(
                tool,
                name,
                description,
                &format!("tools[{i}]"),
            )?);
            continue;
        }
        let mut function = json!({"name": name});
        ctx.custom_tool_names.insert(name.to_string());
        // A grammar format is the model's only spec for the
        // free-form input (Codex's apply_patch): fold it into
        // the description so it survives translation.
        let mut desc = description.unwrap_or_default();
        if let Some(format) = tool.get("format").filter(|v| !v.is_null()) {
            // Wave 76 batch B: a wrong-typed format (or
            // grammar syntax/definition) used to default
            // silently — the grammar, the model's only
            // spec for the input, simply vanished.
            if !format.is_object() {
                return Err(ResponsesError::new(
                    format!("`tools[{i}].format` must be an object"),
                    format!("tools[{i}].format"),
                ));
            }
            check_tool_keys(
                format,
                &format!("tools[{i}].format"),
                &["type", "syntax", "definition"],
            )?;
            match format.get("type").and_then(Value::as_str) {
                Some("text") => {}
                Some("grammar") => {
                    let syntax = match format.get("syntax").filter(|v| !v.is_null()) {
                        None => "lark",
                        Some(Value::String(syntax)) => syntax.as_str(),
                        Some(_) => {
                            return Err(ResponsesError::new(
                                format!("`tools[{i}].format.syntax` must be a string"),
                                format!("tools[{i}].format.syntax"),
                            ));
                        }
                    };
                    let definition = match format.get("definition") {
                        Some(Value::String(definition)) if !definition.is_empty() => {
                            definition.as_str()
                        }
                        _ => {
                            return Err(ResponsesError::new(
                                format!(
                                    "`tools[{i}].format.definition` is required \
                                     for grammar format"
                                ),
                                format!("tools[{i}].format.definition"),
                            ));
                        }
                    };
                    if !desc.is_empty() {
                        desc.push_str("\n\n");
                    }
                    desc.push_str(&format!(
                        "Input format (grammar, syntax: {syntax}):\n{definition}"
                    ));
                }
                Some(other) => {
                    return Err(ResponsesError::new(
                        format!("custom tool format type `{other}` is not supported"),
                        format!("tools[{i}].format.type"),
                    ));
                }
                None => {
                    return Err(ResponsesError::new(
                        format!("`tools[{i}].format.type` is required"),
                        format!("tools[{i}].format.type"),
                    ));
                }
            }
        }
        if !desc.is_empty() {
            function["description"] = json!(desc);
        }
        function["parameters"] = json!({
            "type": "object",
            "properties": {
                "input": {
                    "type": "string",
                    "description": "The complete free-form input for this tool."
                }
            },
            "required": ["input"],
            "additionalProperties": false
        });
        canonical.push(json!({"type": "function", "function": function}));
    }
    Ok((canonical, declared))
}

struct CanonicalToolChoice {
    choice: Option<Value>,
    /// `allowed_tools`: canonical tools are filtered to this set
    /// and the mode becomes the canonical choice — the constraint
    /// is enforced by construction, not by hoping an upstream
    /// honours a spelling it may not know.
    allowed_names: Option<HashSet<String>>,
}

/// Resolve one `tool_choice` tool reference to its
/// canonical name (wave 79): a plain function/custom
/// name, an inner tool named with its `namespace`, or a
/// uniquely-named inner tool without one. Ambiguous or
/// undeclared references are loud, naming `param`.name`
/// (or `.namespace` for a wrong-typed namespace).
fn resolve_tool_choice_name(
    ctx: &ResponsesContext,
    declared: &DeclaredTools,
    reference: &Value,
    param: &str,
) -> Result<String> {
    let name = reference.get("name").and_then(Value::as_str).unwrap_or("");
    if name.is_empty() {
        return Err(ResponsesError::new(
            format!("`{param}.name` is required"),
            format!("{param}.name"),
        ));
    }
    if let Some(namespace) = reference.get("namespace").filter(|v| !v.is_null()) {
        let namespace = namespace
            .as_str()
            .filter(|ns| !ns.is_empty())
            .ok_or_else(|| {
                ResponsesError::new(
                    format!("`{param}.namespace` must be a non-empty string"),
                    format!("{param}.namespace"),
                )
            })?;
        return ctx
            .encoded_for(namespace, name)
            .map(str::to_string)
            .ok_or_else(|| {
                ResponsesError::new(
                    format!(
                        "`{param}` names undeclared tool `{name}` in \
                         namespace `{namespace}`"
                    ),
                    format!("{param}.name"),
                )
            });
    }
    if declared.plain.contains(name) {
        return Ok(name.to_string());
    }
    let mut inner: Vec<&str> = ctx
        .namespace_tools
        .iter()
        .filter(|(_, (_, inner_name))| inner_name == name)
        .map(|(encoded, _)| encoded.as_str())
        .collect();
    inner.sort_unstable();
    match inner.len() {
        1 => Ok(inner[0].to_string()),
        0 => Err(ResponsesError::new(
            format!("`{param}` names undeclared tool `{name}`"),
            format!("{param}.name"),
        )),
        _ => Err(ResponsesError::new(
            format!(
                "`{param}` names tool `{name}`, which is declared in \
                 more than one namespace; state its `namespace`"
            ),
            format!("{param}.name"),
        )),
    }
}

/// Every encoded canonical name declared in one
/// namespace, for a whole-namespace `tool_choice`.
fn namespace_choice_names(
    ctx: &ResponsesContext,
    reference: &Value,
    param: &str,
) -> Result<HashSet<String>> {
    let name = reference.get("name").and_then(Value::as_str).unwrap_or("");
    if name.is_empty() {
        return Err(ResponsesError::new(
            format!("`{param}.name` is required"),
            format!("{param}.name"),
        ));
    }
    let allowed: HashSet<String> = ctx
        .namespace_tools
        .iter()
        .filter(|(_, (namespace, _))| namespace == name)
        .map(|(encoded, _)| encoded.clone())
        .collect();
    if allowed.is_empty() {
        return Err(ResponsesError::new(
            format!("`{param}` names undeclared namespace `{name}`"),
            format!("{param}.name"),
        ));
    }
    Ok(allowed)
}

fn translate_tool_choice(
    obj: &serde_json::Map<String, Value>,
    ctx: &mut ResponsesContext,
    declared: &DeclaredTools,
) -> Result<CanonicalToolChoice> {
    let Some(choice) = obj.get("tool_choice").filter(|v| !v.is_null()) else {
        return Ok(CanonicalToolChoice {
            choice: None,
            allowed_names: None,
        });
    };
    ctx.tool_choice = choice.clone();
    if let Some(kind) = choice.as_str() {
        return match kind {
            // A required choice with no declared tools can never
            // be honoured; loud 400, never a silent `auto` (the
            // canonical body only carries `tool_choice` beside
            // tools, so this used to vanish entirely).
            "required" if declared.canonical.is_empty() => Err(ResponsesError::new(
                "`tool_choice: required` without declared tools cannot be honoured",
                "tool_choice",
            )),
            "auto" | "none" | "required" => Ok(CanonicalToolChoice {
                choice: Some(json!(kind)),
                allowed_names: None,
            }),
            _ => Err(ResponsesError::new(
                "`tool_choice` must be \"auto\", \"none\", \"required\", or an object",
                "tool_choice",
            )),
        };
    }
    let kind = choice.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "function" | "custom" => {
            check_tool_keys(choice, "tool_choice", &["type", "name", "namespace"])?;
            // A custom tool is a canonical function tool, and
            // a namespace inner tool resolves to its encoded
            // name, so every spelling lands on the same
            // canonical choice.
            let name = resolve_tool_choice_name(ctx, declared, choice, "tool_choice")?;
            Ok(CanonicalToolChoice {
                choice: Some(json!({"type": "function", "function": {"name": name}})),
                allowed_names: None,
            })
        }
        "namespace" => {
            check_tool_keys(choice, "tool_choice", &["type", "name"])?;
            // Choosing a namespace means calling one of its
            // tools: filter the canonical list to the
            // namespace and require a call, enforced by
            // construction like `allowed_tools`.
            let allowed = namespace_choice_names(ctx, choice, "tool_choice")?;
            Ok(CanonicalToolChoice {
                choice: Some(json!("required")),
                allowed_names: Some(allowed),
            })
        }
        "allowed_tools" => {
            check_tool_keys(choice, "tool_choice", &["type", "mode", "tools"])?;
            let mode = choice.get("mode").and_then(Value::as_str).unwrap_or("");
            if !matches!(mode, "auto" | "required") {
                return Err(ResponsesError::new(
                    "`tool_choice.mode` must be \"auto\" or \"required\"",
                    "tool_choice.mode",
                ));
            }
            let entries = choice
                .get("tools")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    ResponsesError::new("`tool_choice.tools` must be an array", "tool_choice.tools")
                })?;
            if entries.is_empty() {
                return Err(ResponsesError::new(
                    "`tool_choice.tools` must not be empty",
                    "tool_choice.tools",
                ));
            }
            let mut allowed = HashSet::new();
            for (i, entry) in entries.iter().enumerate() {
                let param = format!("tool_choice.tools[{i}]");
                let entry_kind = entry.get("type").and_then(Value::as_str).unwrap_or("");
                match entry_kind {
                    "function" | "custom" => {
                        check_tool_keys(entry, &param, &["type", "name", "namespace"])?;
                        allowed.insert(resolve_tool_choice_name(ctx, declared, entry, &param)?);
                    }
                    "namespace" => {
                        check_tool_keys(entry, &param, &["type", "name"])?;
                        allowed.extend(namespace_choice_names(ctx, entry, &param)?);
                    }
                    _ => {
                        return Err(ResponsesError::new(
                            format!(
                                "tool type `{entry_kind}` in `tool_choice.tools` \
                                 is not supported"
                            ),
                            format!("{param}.type"),
                        ));
                    }
                }
            }
            Ok(CanonicalToolChoice {
                choice: Some(json!(mode)),
                allowed_names: Some(allowed),
            })
        }
        "" => Err(ResponsesError::new(
            "`tool_choice.type` is required",
            "tool_choice.type",
        )),
        other => Err(ResponsesError::new(
            format!("`tool_choice` type `{other}` is not supported"),
            "tool_choice.type",
        )),
    }
}

/// An unknown nested key (`reasoning.bogus`,
/// `text.format.schema` on a text format, …): loud,
/// naming its param, with the echoed key capped (wave
/// 77 batch B — these were silently dropped, and the
/// text-format echo then claimed a constraint nothing
/// applied).
fn unknown_nested_key(parent: &str, key: &str) -> ResponsesError {
    ResponsesError::new(
        format!(
            "unknown field `{parent}.{}` is not supported on this surface; \
             remove it rather than having it silently ignored",
            capped_echo(key)
        ),
        format!("{parent}.{}", capped_echo(key)),
    )
}

/// Whether one canonical message is a real turn for the
/// zero-message check: a user/assistant message with
/// content (or reasoning, or tool calls), or any tool
/// message (an empty tool output is still an output).
/// System/developer messages and empty-content turns do
/// not count.
fn canonical_message_counts(message: &Value) -> bool {
    match message.get("role").and_then(Value::as_str) {
        Some("tool") => true,
        Some("user" | "assistant") => {
            message
                .get("tool_calls")
                .and_then(Value::as_array)
                .is_some_and(|calls| !calls.is_empty())
                || message
                    .get("reasoning_content")
                    .and_then(Value::as_str)
                    .is_some_and(|text| !text.is_empty())
                || match message.get("content") {
                    Some(Value::String(text)) => !text.is_empty(),
                    Some(Value::Array(parts)) => parts.iter().any(|part| {
                        part.get("type").and_then(Value::as_str) != Some("text")
                            || part
                                .get("text")
                                .and_then(Value::as_str)
                                .is_some_and(|text| !text.is_empty())
                    }),
                    _ => false,
                }
        }
        _ => false,
    }
}

fn translate_reasoning(
    obj: &serde_json::Map<String, Value>,
    ctx: &mut ResponsesContext,
    canonical: &mut Value,
) -> Result<()> {
    let Some(reasoning) = obj.get("reasoning").filter(|v| !v.is_null()) else {
        return Ok(());
    };
    let reasoning = reasoning
        .as_object()
        .ok_or_else(|| ResponsesError::new("`reasoning` must be an object", "reasoning"))?;
    // Nested allowlist (wave 77 batch B): an unknown key
    // here was silently dropped while the client
    // believed it took effect. `context` is a real
    // Responses field this surface cannot honour (the
    // Router keeps no server-side reasoning context to
    // scope), so it refuses by name; `null` spells unset.
    for (key, value) in reasoning {
        match key.as_str() {
            "effort" | "summary" | "generate_summary" => {}
            "context" if value.is_null() => {}
            "context" => {
                return Err(ResponsesError::new(
                    "`reasoning.context` is not supported: Vibe Router keeps no \
                     server-side reasoning context, so send the full input \
                     history instead",
                    "reasoning.context",
                ));
            }
            other => return Err(unknown_nested_key("reasoning", other)),
        }
    }
    let mut echo = json!({"effort": null, "summary": null});
    if let Some(effort) = reasoning.get("effort").filter(|v| !v.is_null()) {
        let effort = effort.as_str().ok_or_else(|| {
            ResponsesError::new("`reasoning.effort` must be a string", "reasoning.effort")
        })?;
        let mapped = match effort {
            "none" | "minimal" | "low" | "medium" | "high" | "xhigh" => effort,
            // The canonical ladder tops out at xhigh.
            "max" => "xhigh",
            other => {
                return Err(ResponsesError::new(
                    format!("`reasoning.effort` value `{other}` is not supported"),
                    "reasoning.effort",
                ));
            }
        };
        echo["effort"] = json!(effort);
        canonical["reasoning_effort"] = json!(mapped);
    }
    // `generate_summary` is the deprecated spelling of `summary`.
    // Both spellings validate even when one shadows the
    // other (wave 76 batch B: a wrong-typed
    // `generate_summary` beside a valid `summary` vanished),
    // and conflicting values are loud, never first-wins.
    let summary = reasoning.get("summary").filter(|v| !v.is_null());
    let generate_summary = reasoning.get("generate_summary").filter(|v| !v.is_null());
    if let Some(generate) = generate_summary {
        let generate = generate.as_str().ok_or_else(|| {
            ResponsesError::new(
                "`reasoning.generate_summary` must be a string",
                "reasoning.generate_summary",
            )
        })?;
        if !matches!(generate, "auto" | "concise" | "detailed") {
            return Err(ResponsesError::new(
                format!("`reasoning.generate_summary` value `{generate}` is not supported"),
                "reasoning.generate_summary",
            ));
        }
        if let Some(summary) = summary.and_then(Value::as_str) {
            if summary != generate {
                return Err(ResponsesError::new(
                    "`reasoning.summary` and `reasoning.generate_summary` disagree",
                    "reasoning.summary",
                ));
            }
        }
    }
    let summary = summary.or(generate_summary);
    if let Some(summary) = summary {
        let summary = summary.as_str().ok_or_else(|| {
            ResponsesError::new("`reasoning.summary` must be a string", "reasoning.summary")
        })?;
        if !matches!(summary, "auto" | "concise" | "detailed") {
            return Err(ResponsesError::new(
                format!("`reasoning.summary` value `{summary}` is not supported"),
                "reasoning.summary",
            ));
        }
        echo["summary"] = json!(summary);
        ctx.summary_requested = true;
    }
    ctx.reasoning = echo;
    Ok(())
}

fn translate_text(
    obj: &serde_json::Map<String, Value>,
    ctx: &mut ResponsesContext,
    canonical: &mut Value,
) -> Result<()> {
    let Some(text) = obj.get("text").filter(|v| !v.is_null()) else {
        return Ok(());
    };
    let text = text
        .as_object()
        .ok_or_else(|| ResponsesError::new("`text` must be an object", "text"))?;
    // Nested allowlist, as on `reasoning` above.
    for key in text.keys() {
        if !matches!(key.as_str(), "format" | "verbosity") {
            return Err(unknown_nested_key("text", key));
        }
    }
    let mut echo = ctx.text.clone();
    if let Some(format) = text.get("format").filter(|v| !v.is_null()) {
        if !format.is_object() {
            return Err(ResponsesError::new(
                "`text.format` must be an object",
                "text.format",
            ));
        }
        let kind = format.get("type").and_then(Value::as_str).unwrap_or("");
        // Extra keys per format type (wave 77 batch B): a
        // `schema` / `strict` / `name` riding a text or
        // json_object format was dropped from the
        // canonical body but echoed whole, claiming a
        // constraint nothing applied. Only json_schema
        // carries those keys.
        let format_keys: &[&str] = match kind {
            "text" | "json_object" => &["type"],
            "json_schema" => &["type", "name", "schema", "strict", "description"],
            _ => &[],
        };
        if !format_keys.is_empty() {
            if let Some(format_obj) = format.as_object() {
                for key in format_obj.keys() {
                    if !format_keys.contains(&key.as_str()) {
                        return Err(unknown_nested_key("text.format", key));
                    }
                }
            }
        }
        match kind {
            // Plain text is the canonical default; sending an
            // explicit response_format for it only risks an
            // upstream that rejects the spelling.
            "text" => {}
            "json_object" => {
                canonical["response_format"] = json!({"type": "json_object"});
            }
            "json_schema" => {
                let schema = format
                    .get("schema")
                    .filter(|v| !v.is_null())
                    .ok_or_else(|| {
                        ResponsesError::new(
                            "`text.format.schema` is required for json_schema format",
                            "text.format.schema",
                        )
                    })?;
                // Wave 76 batch B: wrong-typed known nested
                // fields defaulted silently (name became
                // "response", description dropped, a string
                // schema forwarded as-is).
                if !schema.is_object() {
                    return Err(ResponsesError::new(
                        "`text.format.schema` must be an object",
                        "text.format.schema",
                    ));
                }
                let name = match format.get("name").filter(|v| !v.is_null()) {
                    None => "response",
                    Some(Value::String(name)) if !name.is_empty() => name.as_str(),
                    Some(_) => {
                        return Err(ResponsesError::new(
                            "`text.format.name` must be a non-empty string",
                            "text.format.name",
                        ));
                    }
                };
                let mut json_schema = json!({"name": name, "schema": schema});
                if let Some(strict) = format.get("strict").filter(|v| !v.is_null()) {
                    let strict = strict.as_bool().ok_or_else(|| {
                        ResponsesError::new(
                            "`text.format.strict` must be a boolean",
                            "text.format.strict",
                        )
                    })?;
                    json_schema["strict"] = json!(strict);
                }
                if let Some(desc) = format.get("description").filter(|v| !v.is_null()) {
                    let desc = desc.as_str().ok_or_else(|| {
                        ResponsesError::new(
                            "`text.format.description` must be a string",
                            "text.format.description",
                        )
                    })?;
                    json_schema["description"] = json!(desc);
                }
                canonical["response_format"] =
                    json!({"type": "json_schema", "json_schema": json_schema});
            }
            "" => {
                return Err(ResponsesError::new(
                    "`text.format.type` is required",
                    "text.format.type",
                ));
            }
            other => {
                return Err(ResponsesError::new(
                    format!(
                        "`text.format` type `{}` is not supported",
                        capped_echo(other)
                    ),
                    "text.format.type",
                ));
            }
        }
        echo["format"] = format.clone();
    }
    if let Some(verbosity) = text.get("verbosity").filter(|v| !v.is_null()) {
        let verbosity = verbosity.as_str().ok_or_else(|| {
            ResponsesError::new("`text.verbosity` must be a string", "text.verbosity")
        })?;
        if !matches!(verbosity, "low" | "medium" | "high") {
            return Err(ResponsesError::new(
                format!("`text.verbosity` value `{verbosity}` is not supported"),
                "text.verbosity",
            ));
        }
        echo["verbosity"] = json!(verbosity);
        canonical["verbosity"] = json!(verbosity);
    }
    ctx.text = echo;
    Ok(())
}

/// One in-flight assistant turn being assembled from consecutive
/// reasoning / message / function_call / custom_tool_call items:
/// Responses splits what chat keeps in one assistant message, so
/// consecutive items merge back into one canonical message.
#[derive(Default)]
struct PendingAssistant {
    content: Option<Value>,
    reasoning: Option<String>,
    tool_calls: Vec<Value>,
}

impl PendingAssistant {
    fn is_empty(&self) -> bool {
        self.content.is_none() && self.reasoning.is_none() && self.tool_calls.is_empty()
    }

    fn flush(&mut self, messages: &mut Vec<Value>) {
        if self.is_empty() {
            return;
        }
        let mut message = json!({
            "role": "assistant",
            "content": self.content.take().unwrap_or_else(|| json!("")),
        });
        if let Some(reasoning) = self.reasoning.take() {
            if !reasoning.is_empty() {
                message["reasoning_content"] = json!(reasoning);
            }
        }
        if !self.tool_calls.is_empty() {
            message["tool_calls"] = json!(std::mem::take(&mut self.tool_calls));
        }
        messages.push(message);
    }
}

fn translate_input(
    obj: &serde_json::Map<String, Value>,
    messages: &mut Vec<Value>,
    ctx: &mut ResponsesContext,
) -> Result<()> {
    let Some(input) = obj.get("input").filter(|v| !v.is_null()) else {
        // Absent input: the caller's zero-message check
        // decides (instructions alone do not count).
        return Ok(());
    };
    if let Some(text) = input.as_str() {
        messages.push(json!({"role": "user", "content": text}));
        return Ok(());
    }
    let items = input.as_array().ok_or_else(|| {
        ResponsesError::new("`input` must be a string or an array of items", "input")
    })?;

    let mut pending = PendingAssistant::default();
    // Call ids declared by earlier items: a tool output naming a
    // call this history never made is an orphan — forwarding it
    // would earn an upstream 400 in the upstream's words, or worse,
    // attach the output to nothing.
    let mut seen_calls: HashSet<String> = HashSet::new();
    // Call ids already answered by an output item: a
    // second output for one call is a duplicate history,
    // not two results (wave 77 batch B).
    let mut seen_outputs: HashSet<String> = HashSet::new();

    for (i, item) in items.iter().enumerate() {
        let param = format!("input[{i}]");
        let Some(item_obj) = item.as_object() else {
            return Err(ResponsesError::new(
                format!("`input[{i}]` must be an object"),
                param,
            ));
        };
        // Easy-input messages omit `type` and carry `role`+`content`.
        // A present-but-wrong-typed `type` is loud (wave 76
        // batch B: `type: 42` beside a role silently became
        // a message).
        if let Some(kind) = item_obj.get("type").filter(|v| !v.is_null()) {
            if !kind.is_string() {
                return Err(ResponsesError::new(
                    format!("`input[{i}].type` must be a string"),
                    format!("input[{i}].type"),
                ));
            }
        }
        let kind = item_obj.get("type").and_then(Value::as_str).unwrap_or(
            if item_obj.contains_key("role") {
                "message"
            } else {
                ""
            },
        );
        match kind {
            "message" => {
                // Echo fields (`id`/`status`/`phase`) drop
                // by design on replay; any other extra key
                // is loud (wave 84 batch D), never silent.
                check_tool_keys(
                    item,
                    &param,
                    &["type", "role", "content", "id", "status", "phase"],
                )?;
                let role = item_obj.get("role").and_then(Value::as_str).unwrap_or("");
                if !matches!(role, "system" | "developer" | "user" | "assistant") {
                    return Err(ResponsesError::new(
                        format!("`input[{i}].role` value `{role}` is not supported"),
                        format!("input[{i}].role"),
                    ));
                }
                let content =
                    translate_content(item_obj.get("content"), &format!("input[{i}].content"))?;
                if role == "assistant" {
                    if pending.content.is_some() {
                        pending.flush(messages);
                    }
                    pending.content = Some(content);
                } else {
                    pending.flush(messages);
                    messages.push(json!({"role": role, "content": content}));
                }
            }
            "reasoning" => {
                check_tool_keys(
                    item,
                    &param,
                    &[
                        "type",
                        "id",
                        "status",
                        "summary",
                        "content",
                        "encrypted_content",
                    ],
                )?;
                // Summary (and any plain reasoning text) becomes
                // canonical reasoning_content on the assistant turn
                // it precedes. `encrypted_content` is dropped: it
                // is opaque to every upstream but its issuer. An
                // encrypted-only item drops whole.
                // Wave 86 batch B: summary and content are
                // two statements of the same reasoning (the
                // summary a digest of the content), so
                // joining both replayed the text twice when
                // a client echoed an item carrying both.
                // Content (the fuller statement) wins when
                // stated; summary-only and content-only
                // items are unchanged. Both fields still
                // validate loud below either way.
                let mut summary_pieces: Vec<String> = Vec::new();
                let mut content_pieces: Vec<String> = Vec::new();
                for field in ["summary", "content"] {
                    // Wave 76 batch B: a wrong-typed summary
                    // (string/object, or a part whose `text`
                    // is not a string) dropped silently, so
                    // the history lost the reasoning the
                    // client stated. Known fields are loud.
                    let Some(parts) = item_obj.get(field).filter(|v| !v.is_null()) else {
                        continue;
                    };
                    let parts = parts.as_array().ok_or_else(|| {
                        ResponsesError::new(
                            format!("`input[{i}].{field}` must be an array of parts"),
                            format!("input[{i}].{field}"),
                        )
                    })?;
                    for (j, part) in parts.iter().enumerate() {
                        if !part.is_object() {
                            return Err(ResponsesError::new(
                                format!("`input[{i}].{field}[{j}]` must be an object"),
                                format!("input[{i}].{field}[{j}]"),
                            ));
                        }
                        check_tool_keys(
                            part,
                            &format!("input[{i}].{field}[{j}]"),
                            &["type", "text"],
                        )?;
                        if let Some(text) = part.get("text").filter(|v| !v.is_null()) {
                            let text = text.as_str().ok_or_else(|| {
                                ResponsesError::new(
                                    format!("`input[{i}].{field}[{j}].text` must be a string"),
                                    format!("input[{i}].{field}[{j}].text"),
                                )
                            })?;
                            if !text.is_empty() {
                                if field == "content" {
                                    content_pieces.push(text.to_string());
                                } else {
                                    summary_pieces.push(text.to_string());
                                }
                            }
                        }
                    }
                }
                let mut encrypted_stated = false;
                if let Some(encrypted) = item_obj.get("encrypted_content").filter(|v| !v.is_null())
                {
                    if !encrypted.is_string() {
                        return Err(ResponsesError::new(
                            format!("`input[{i}].encrypted_content` must be a string"),
                            format!("input[{i}].encrypted_content"),
                        ));
                    }
                    encrypted_stated = encrypted.as_str().is_some_and(|text| !text.is_empty());
                }
                let pieces = if content_pieces.is_empty() {
                    summary_pieces
                } else {
                    content_pieces
                };
                if pieces.is_empty() {
                    // Encrypted-only reasoning drops whole;
                    // flag it for the dropped-fields signal
                    // (wave 89 batch A).
                    if encrypted_stated {
                        ctx.encrypted_reasoning_dropped = true;
                    }
                    continue;
                }
                if pending.content.is_some() || !pending.tool_calls.is_empty() {
                    pending.flush(messages);
                }
                let text = pieces.join("\n");
                match &mut pending.reasoning {
                    Some(existing) => {
                        existing.push('\n');
                        existing.push_str(&text);
                    }
                    None => pending.reasoning = Some(text),
                }
            }
            "function_call" | "custom_tool_call" => {
                check_tool_keys(
                    item,
                    &param,
                    if kind == "function_call" {
                        &[
                            "type",
                            "id",
                            "status",
                            "call_id",
                            "name",
                            "arguments",
                            "namespace",
                        ][..]
                    } else {
                        &[
                            "type",
                            "id",
                            "status",
                            "call_id",
                            "name",
                            "input",
                            // Kept allowed so the specific
                            // namespace refusal below fires.
                            "namespace",
                        ][..]
                    },
                )?;
                // A wrong-typed `call_id` beside a valid
                // `id` (or the reverse) is loud, never a
                // silent fallback to the other spelling
                // (wave 77 batch B).
                for field in ["call_id", "id"] {
                    if let Some(value) = item_obj.get(field).filter(|v| !v.is_null()) {
                        if !value.as_str().is_some_and(|id| !id.is_empty()) {
                            return Err(ResponsesError::new(
                                format!("`input[{i}].{field}` must be a non-empty string"),
                                format!("input[{i}].{field}"),
                            ));
                        }
                    }
                }
                let call_id = item_obj
                    .get("call_id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .or_else(|| {
                        item_obj
                            .get("id")
                            .and_then(Value::as_str)
                            .filter(|id| !id.is_empty())
                    })
                    .ok_or_else(|| {
                        ResponsesError::new(
                            format!("`input[{i}].call_id` is required"),
                            format!("input[{i}].call_id"),
                        )
                    })?;
                if seen_calls.contains(call_id) {
                    return Err(ResponsesError::new(
                        format!(
                            "duplicate `call_id` `{}` in `input`: each call \
                             may be declared once",
                            capped_echo(call_id)
                        ),
                        format!("input[{i}].call_id"),
                    ));
                }
                let name = item_obj
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|n| !n.is_empty())
                    .ok_or_else(|| {
                        ResponsesError::new(
                            format!("`input[{i}].name` is required"),
                            format!("input[{i}].name"),
                        )
                    })?;
                // A history call carrying `namespace`
                // (wave 79) maps back to the encoded
                // canonical name its declaration flattened
                // to, so the upstream sees the same tool
                // identity it was offered. An undeclared
                // namespace tool encodes deterministically
                // the same way. A wrong-typed namespace is
                // loud, never a silent plain-name fallback.
                let canonical_name = match item_obj.get("namespace").filter(|v| !v.is_null()) {
                    None => name.to_string(),
                    Some(_) if kind != "function_call" => {
                        // Only function tools live in a
                        // namespace; a custom call carrying
                        // one is a wrong shape, not an
                        // encoded identity.
                        return Err(ResponsesError::new(
                            format!(
                                "`input[{i}].namespace` is only valid on a \
                                 `function_call` item"
                            ),
                            format!("input[{i}].namespace"),
                        ));
                    }
                    Some(namespace) => {
                        let namespace =
                            namespace
                                .as_str()
                                .filter(|ns| !ns.is_empty())
                                .ok_or_else(|| {
                                    ResponsesError::new(
                                        format!(
                                            "`input[{i}].namespace` must be a \
                                         non-empty string"
                                        ),
                                        format!("input[{i}].namespace"),
                                    )
                                })?;
                        ctx.encoded_for(namespace, name)
                            .map(str::to_string)
                            .unwrap_or_else(|| encode_namespace_tool_name(namespace, name))
                    }
                };
                let arguments = if kind == "function_call" {
                    match item_obj.get("arguments") {
                        None | Some(Value::Null) => "{}".to_string(),
                        Some(Value::String(s)) => s.clone(),
                        // Object tolerance is by design (the
                        // chat surface accepts it too); a
                        // scalar/array/bool was stringified
                        // into a fabricated argument string
                        // (wave 77 batch A).
                        Some(other @ Value::Object(_)) => other.to_string(),
                        Some(_) => {
                            return Err(ResponsesError::new(
                                format!("`input[{i}].arguments` must be a string or an object"),
                                format!("input[{i}].arguments"),
                            ));
                        }
                    }
                } else {
                    // A wrong-typed custom input was
                    // stringified into a fabricated argument
                    // (wave 80 batch B; the function_call
                    // twin already refuses scalars).
                    let input = match item_obj.get("input") {
                        None | Some(Value::Null) => String::new(),
                        Some(Value::String(s)) => s.clone(),
                        Some(_) => {
                            return Err(ResponsesError::new(
                                format!("`input[{i}].input` must be a string"),
                                format!("input[{i}].input"),
                            ));
                        }
                    };
                    json!({"input": input}).to_string()
                };
                seen_calls.insert(call_id.to_string());
                pending.tool_calls.push(json!({
                    "id": call_id,
                    "type": "function",
                    "function": {"name": canonical_name, "arguments": arguments}
                }));
            }
            "function_call_output" | "custom_tool_call_output" => {
                check_tool_keys(item, &param, &["type", "id", "status", "call_id", "output"])?;
                let call_id = item_obj
                    .get("call_id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| {
                        ResponsesError::new(
                            format!("`input[{i}].call_id` is required"),
                            format!("input[{i}].call_id"),
                        )
                    })?;
                if !seen_calls.contains(call_id) {
                    return Err(ResponsesError::new(
                        format!(
                            "`input[{i}]` is an output for call `{}`, which \
                             no earlier input item declared",
                            capped_echo(call_id)
                        ),
                        format!("input[{i}].call_id"),
                    ));
                }
                if !seen_outputs.insert(call_id.to_string()) {
                    return Err(ResponsesError::new(
                        format!(
                            "duplicate output for `call_id` `{}` in `input`: \
                             each call may be answered once",
                            capped_echo(call_id)
                        ),
                        format!("input[{i}].call_id"),
                    ));
                }
                pending.flush(messages);
                let content =
                    translate_content(item_obj.get("output"), &format!("input[{i}].output"))?;
                messages.push(json!({
                    "role": "tool",
                    "tool_call_id": call_id,
                    "content": content
                }));
            }
            "item_reference" => {
                return Err(ResponsesError::new(
                    "`item_reference` input items are not supported: Vibe Router \
                     stores no responses, so send the referenced item inline",
                    format!("input[{i}].type"),
                ));
            }
            "" => {
                return Err(ResponsesError::new(
                    format!("`input[{i}].type` is required"),
                    format!("input[{i}].type"),
                ));
            }
            other => {
                return Err(ResponsesError::new(
                    format!(
                        "input item type `{other}` is not supported: server-tool \
                         history cannot be replayed through Vibe Router"
                    ),
                    format!("input[{i}].type"),
                ));
            }
        }
    }
    pending.flush(messages);
    Ok(())
}

/// Message/tool-output content: a plain string, or an array of
/// Responses parts → canonical chat content (a lone text part
/// collapses to a plain string, the shape every upstream takes).
fn translate_content(content: Option<&Value>, param: &str) -> Result<Value> {
    match content {
        None | Some(Value::Null) => Ok(json!("")),
        Some(Value::String(text)) => Ok(json!(text)),
        Some(Value::Array(parts)) => {
            let mut canonical: Vec<Value> = Vec::new();
            for (j, part) in parts.iter().enumerate() {
                canonical.push(translate_part(part, &format!("{param}[{j}]"))?);
            }
            if canonical.len() == 1
                && canonical[0].get("type").and_then(Value::as_str) == Some("text")
            {
                return Ok(canonical[0]
                    .get("text")
                    .cloned()
                    .unwrap_or_else(|| json!("")));
            }
            Ok(json!(canonical))
        }
        Some(_) => Err(ResponsesError::new(
            format!("`{param}` must be a string or an array of content parts"),
            param.to_string(),
        )),
    }
}

fn translate_part(part: &Value, param: &str) -> Result<Value> {
    let kind = part.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "input_text" | "output_text" | "text" => {
            // `annotations` / `logprobs` are the echo
            // fields an emitted output_text part carries;
            // empty spellings drop by design, stated
            // content is loud (wave 84 batch D) rather
            // than silently lost at ingress.
            check_tool_keys(
                part,
                param,
                if kind == "output_text" {
                    &["type", "text", "annotations", "logprobs"][..]
                } else {
                    &["type", "text"][..]
                },
            )?;
            for field in ["annotations", "logprobs"] {
                if let Some(value) = part.get(field).filter(|v| !v.is_null()) {
                    if !value.as_array().is_some_and(|items| items.is_empty()) {
                        return Err(ResponsesError::new(
                            format!(
                                "`{param}.{field}` is not supported: \
                                 content-bearing part fields cannot be \
                                 replayed through Vibe Router"
                            ),
                            format!("{param}.{field}"),
                        ));
                    }
                }
            }
            let text = part.get("text").and_then(Value::as_str).ok_or_else(|| {
                ResponsesError::new(
                    format!("`{param}.text` is required"),
                    format!("{param}.text"),
                )
            })?;
            // Wave 95 batch C: an empty nested text part
            // is empty content in part spelling (chat /
            // Anthropic parity), sole or beside a real
            // part, named by entry.
            if text.is_empty() {
                return Err(ResponsesError::new(
                    format!("`{param}.text` must not be empty"),
                    format!("{param}.text"),
                ));
            }
            Ok(json!({"type": "text", "text": text}))
        }
        "refusal" => {
            check_tool_keys(part, param, &["type", "refusal"])?;
            // Wave 76 batch B: a wrong-typed refusal became
            // an empty refusal silently.
            let refusal = part.get("refusal").and_then(Value::as_str).ok_or_else(|| {
                ResponsesError::new(
                    format!("`{param}.refusal` is required and must be a string"),
                    format!("{param}.refusal"),
                )
            })?;
            Ok(json!({"type": "refusal", "refusal": refusal}))
        }
        "input_image" => {
            check_tool_keys(part, param, &["type", "image_url", "file_id", "detail"])?;
            // Dual spellings (wave 84 batch A): both stated
            // and different silently picked the URL and
            // dropped the file id. Equal or empty sides
            // state one value and pass.
            if let (Some(url), Some(file_id)) = (
                part.get("image_url")
                    .and_then(Value::as_str)
                    .filter(|u| !u.is_empty()),
                part.get("file_id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty()),
            ) {
                if url != file_id {
                    return Err(ResponsesError::new(
                        format!(
                            "`{param}.image_url` and `{param}.file_id` \
                             disagree; state one image source"
                        ),
                        format!("{param}.file_id"),
                    ));
                }
            }
            let url = part
                .get("image_url")
                .and_then(Value::as_str)
                .filter(|u| !u.is_empty());
            let Some(url) = url else {
                if part
                    .get("file_id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| !id.is_empty())
                {
                    return Err(ResponsesError::new(
                        "image parts with only a `file_id` are not supported: the id \
                         is meaningless outside OpenAI's Files namespace; send \
                         `image_url` instead",
                        format!("{param}.file_id"),
                    ));
                }
                return Err(ResponsesError::new(
                    format!("`{param}.image_url` is required"),
                    format!("{param}.image_url"),
                ));
            };
            let mut image_url = json!({"url": url});
            if let Some(detail) = part.get("detail").filter(|v| !v.is_null()) {
                let detail = detail.as_str().ok_or_else(|| {
                    ResponsesError::new(
                        format!("`{param}.detail` must be a string"),
                        format!("{param}.detail"),
                    )
                })?;
                if !detail.is_empty() && detail != "auto" {
                    image_url["detail"] = json!(detail);
                }
            }
            Ok(json!({"type": "image_url", "image_url": image_url}))
        }
        "input_file" => {
            check_tool_keys(
                part,
                param,
                &["type", "file_data", "file_url", "file_id", "filename"],
            )?;
            // Dual spellings (wave 84 batch A), as
            // input_image above: both stated and different
            // is loud, never a silent pick.
            if let (Some(file_data), Some(file_url)) = (
                part.get("file_data")
                    .and_then(Value::as_str)
                    .filter(|d| !d.is_empty()),
                part.get("file_url")
                    .and_then(Value::as_str)
                    .filter(|u| !u.is_empty()),
            ) {
                if file_data != file_url {
                    return Err(ResponsesError::new(
                        format!(
                            "`{param}.file_data` and `{param}.file_url` \
                             disagree; state one file source"
                        ),
                        format!("{param}.file_url"),
                    ));
                }
            }
            let file_data = part
                .get("file_data")
                .and_then(Value::as_str)
                .filter(|d| !d.is_empty())
                .or_else(|| {
                    part.get("file_url")
                        .and_then(Value::as_str)
                        .filter(|u| !u.is_empty())
                });
            let Some(file_data) = file_data else {
                if part
                    .get("file_id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| !id.is_empty())
                {
                    return Err(ResponsesError::new(
                        "file parts with only a `file_id` are not supported: the id \
                         is meaningless outside OpenAI's Files namespace; send \
                         `file_data` or `file_url` instead",
                        format!("{param}.file_id"),
                    ));
                }
                return Err(ResponsesError::new(
                    format!("`{param}.file_data` or `{param}.file_url` is required"),
                    format!("{param}.file_data"),
                ));
            };
            let mut file = json!({"file_data": file_data});
            if let Some(filename) = part.get("filename").filter(|v| !v.is_null()) {
                let filename = filename.as_str().ok_or_else(|| {
                    ResponsesError::new(
                        format!("`{param}.filename` must be a string"),
                        format!("{param}.filename"),
                    )
                })?;
                if !filename.is_empty() {
                    file["filename"] = json!(filename);
                }
            }
            Ok(json!({"type": "file", "file": file}))
        }
        "input_audio" => {
            check_tool_keys(part, param, &["type", "data", "format"])?;
            let data = part.get("data").and_then(Value::as_str).unwrap_or("");
            let format = part.get("format").and_then(Value::as_str).unwrap_or("");
            if data.is_empty() || format.is_empty() {
                return Err(ResponsesError::new(
                    format!("`{param}.data` and `{param}.format` are required"),
                    param.to_string(),
                ));
            }
            Ok(json!({
                "type": "input_audio",
                "input_audio": {"data": data, "format": format}
            }))
        }
        "" => Err(ResponsesError::new(
            format!("`{param}.type` is required"),
            format!("{param}.type"),
        )),
        other => Err(ResponsesError::new(
            format!("content part type `{other}` is not supported"),
            format!("{param}.type"),
        )),
    }
}

// ---------------------------------------------------------------- response

/// Usage in Responses shape from a canonical usage object.
/// Unknown sides are never fabricated zeros (wave 80
/// batch B: absent usage reported 0/0 and partial usage
/// 10/0 beside a recorded cost): no known side is
/// `null` (the shape the stream snapshots and the error
/// terminal already use), a partial bill carries only
/// its known side(s) and no `total_tokens`. Stated zeros
/// stay reported zeros. Detail breakdowns ride their
/// known side (a stated cache/reasoning count rides even
/// when its side total was not stated).
fn responses_usage(usage: Option<&Value>) -> Value {
    // One canonical reader (wave 78 audit): input/output-
    // stated usage reported 0/0 here, and Anthropic
    // top-level cache fields add back into the input total.
    let canonical = usage.map(vibe_router_core::read_canonical_usage);
    // Unreadable/absurd bill (wave 83 batch D): strip
    // the emitted usage whole (null, the no-usage
    // spelling); booking treats the same bill as unpriced.
    if canonical.is_some_and(|u| u.unreadable || u.absurd) {
        return Value::Null;
    }
    let input = canonical.and_then(|u| u.prompt_tokens);
    let output = canonical.and_then(|u| u.completion_tokens);
    let cached = canonical.map(|u| u.cache_read_input_tokens).unwrap_or(0);
    let cache_write = canonical
        .map(|u| u.cache_creation_input_tokens)
        .unwrap_or(0);
    // Canonical reasoning is clamped to the completion
    // total (wave 83 batch D).
    let reasoning = canonical.and_then(|u| u.reasoning_tokens).or_else(|| {
        usage
            .and_then(|u| u.get("output_tokens_details"))
            .and_then(|d| d.get("reasoning_tokens"))
            .and_then(Value::as_u64)
    });
    if input.is_none()
        && output.is_none()
        && cached == 0
        && cache_write == 0
        && reasoning.is_none_or(|r| r == 0)
    {
        return Value::Null;
    }
    let mut value = json!({});
    if let Some(input) = input {
        value["input_tokens"] = json!(input);
    }
    if input.is_some() || cached > 0 || cache_write > 0 {
        value["input_tokens_details"] =
            json!({"cached_tokens": cached, "cache_write_tokens": cache_write});
    }
    if let Some(output) = output {
        value["output_tokens"] = json!(output);
    }
    if output.is_some() || reasoning.is_some_and(|r| r > 0) {
        value["output_tokens_details"] = json!({"reasoning_tokens": reasoning.unwrap_or(0)});
    }
    if let (Some(input), Some(output)) = (input, output) {
        value["total_tokens"] = json!(input.saturating_add(output));
    }
    value
}

/// The full response object. Echo fields come only from `ctx`;
/// `output`/`usage`/`status`/`error`/`incomplete_details` are the
/// caller's (the stream snapshots pass `output: []`, `usage: null`
/// until the terminal event).
fn response_snapshot(
    ctx: &ResponsesContext,
    response_id: &str,
    status: &str,
    output: Vec<Value>,
    usage: Value,
    error: Value,
    incomplete_details: Value,
) -> Value {
    json!({
        "id": response_id,
        "object": "response",
        "created_at": ctx.created_at,
        "status": status,
        "background": false,
        "error": error,
        "incomplete_details": incomplete_details,
        "instructions": ctx.instructions,
        "max_output_tokens": ctx.max_output_tokens,
        "model": ctx.model,
        "output": output,
        "parallel_tool_calls": ctx.parallel_tool_calls,
        "previous_response_id": null,
        "reasoning": ctx.reasoning,
        "store": false,
        "temperature": ctx.temperature,
        "text": ctx.text,
        "tool_choice": ctx.tool_choice,
        "tools": ctx.tools,
        "top_logprobs": 0,
        "top_p": ctx.top_p,
        "truncation": "disabled",
        "usage": usage,
        "metadata": ctx.metadata,
        "service_tier": ctx.service_tier,
        "prompt_cache_key": ctx.prompt_cache_key,
        "safety_identifier": ctx.safety_identifier
    })
}

/// Unwrap a custom tool's canonical arguments (`{"input": …}`)
/// back to the free-form input. Unparseable arguments surface
/// verbatim — never a fabricated empty input.
fn unwrap_custom_input(arguments: &str) -> String {
    match serde_json::from_str::<Value>(arguments) {
        Ok(Value::Object(map)) => match map.get("input") {
            Some(Value::String(input)) => input.clone(),
            Some(other) => other.to_string(),
            None => arguments.to_string(),
        },
        _ => arguments.to_string(),
    }
}

/// One canonical tool call → a `function_call` / `custom_tool_call`
/// output item. `status` is `completed`, or `incomplete` when the
/// finish was a truncation/filter.
fn tool_call_item(
    ctx: &ResponsesContext,
    index: usize,
    call_id: &str,
    name: &str,
    arguments: &str,
    status: &str,
) -> Value {
    if let Some((namespace, original)) = ctx.namespace_identity(name) {
        // Namespace tool (wave 79): the encoded canonical
        // name never reaches the client; the original
        // inner name + namespace field is the identity
        // Codex dispatches on.
        json!({
            "id": item_id("fc", call_id, index),
            "type": "function_call",
            "call_id": call_id,
            "name": original,
            "namespace": namespace,
            "arguments": arguments,
            "status": status
        })
    } else if ctx.is_custom(name) {
        json!({
            "id": item_id("ctc", call_id, index),
            "type": "custom_tool_call",
            "call_id": call_id,
            "name": name,
            "input": unwrap_custom_input(arguments),
            "status": status
        })
    } else {
        json!({
            "id": item_id("fc", call_id, index),
            "type": "function_call",
            "call_id": call_id,
            "name": name,
            "arguments": arguments,
            "status": status
        })
    }
}

fn message_item(index: usize, text: &str, refusal: &str, status: &str) -> Value {
    let mut content = Vec::new();
    if !text.is_empty() || refusal.is_empty() {
        content.push(json!({
            "type": "output_text",
            "text": text,
            "annotations": [],
            "logprobs": []
        }));
    }
    if !refusal.is_empty() {
        content.push(json!({"type": "refusal", "refusal": refusal}));
    }
    json!({
        "id": format!("msg_{index}"),
        "type": "message",
        "status": status,
        "role": "assistant",
        "content": content
    })
}

/// Assistant text/refusal from a canonical message (string content
/// or text/refusal parts, plus the top-level `refusal` field).
fn message_text_and_refusal(message: &Value) -> (String, String) {
    let mut text = String::new();
    let mut refusal = message
        .get("refusal")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    match message.get("content") {
        Some(Value::String(s)) => text = s.clone(),
        Some(Value::Array(parts)) => {
            for part in parts {
                match part.get("type").and_then(Value::as_str) {
                    Some("text" | "output_text") => {
                        if let Some(t) = part.get("text").and_then(Value::as_str) {
                            text.push_str(t);
                        }
                    }
                    Some("refusal") => {
                        if let Some(r) = part.get("refusal").and_then(Value::as_str) {
                            if refusal.is_empty() {
                                refusal = r.to_string();
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    (text, refusal)
}

/// Canonical tool calls of a message, legacy `function_call`
/// included, as `(call_id, name, arguments)` triples. A missing
/// call id is synthesized (`call_<index>`); a nameless call is not
/// callable and is skipped here (the stream path surfaces it as
/// text, like the Anthropic translator).
fn canonical_tool_calls(message: &Value) -> Vec<(String, String, String)> {
    let mut calls = Vec::new();
    if let Some(tool_calls) = message.get("tool_calls").and_then(Value::as_array) {
        for (i, tc) in tool_calls.iter().enumerate() {
            let func = tc.get("function").unwrap_or(&Value::Null);
            let name = func.get("name").and_then(Value::as_str).unwrap_or("");
            if name.is_empty() {
                continue;
            }
            let call_id = tc
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("call_{i}"));
            let arguments = match func.get("arguments") {
                None | Some(Value::Null) => "{}".to_string(),
                Some(Value::String(s)) => s.clone(),
                Some(other) => other.to_string(),
            };
            calls.push((call_id, name.to_string(), arguments));
        }
    } else if let Some(call) = message.get("function_call") {
        let name = call.get("name").and_then(Value::as_str).unwrap_or("");
        if !name.is_empty() {
            let arguments = match call.get("arguments") {
                None | Some(Value::Null) => "{}".to_string(),
                Some(Value::String(s)) => s.clone(),
                Some(other) => other.to_string(),
            };
            calls.push((format!("call_{name}"), name.to_string(), arguments));
        }
    }
    calls
}

/// A reasoning output item. When the client included
/// `reasoning.encrypted_content`, the item carries
/// `encrypted_content: null`: requested, answered in-band,
/// never silently dropped (wave 31 M4).
///
/// Honesty marker (wave 32 audit M5): the `summary_text` is
/// the upstream's reasoning text **verbatim**, not a summary
/// the Router produced — the canonical upstream gives raw
/// reasoning, and relabelling it a summary without saying so
/// would overclaim. Every reasoning item (JSON, stream
/// added/done, terminal snapshot) therefore carries
/// `x-vibe-reasoning-source: verbatim_upstream_reasoning`.
fn reasoning_item(ctx: &ResponsesContext, id: String, summary: Value) -> Value {
    let mut item = json!({
        "id": id,
        "type": "reasoning",
        "summary": summary,
        "x-vibe-reasoning-source": "verbatim_upstream_reasoning"
    });
    if ctx.include_encrypted_reasoning {
        item["encrypted_content"] = Value::Null;
    }
    item
}

/// Convert a canonical (OpenAI chat) response body to a Responses
/// response object. `finish_reason: "length"` / `"content_filter"`
/// become `status: "incomplete"` with the matching
/// `incomplete_details.reason`; `"error"` becomes
/// `status: "failed"`.
pub fn openai_to_responses_response(openai: &Value, ctx: &ResponsesContext) -> Value {
    let choice = first_usable_choice(openai);
    let message = choice
        .and_then(|c| c.get("message"))
        .cloned()
        .unwrap_or_else(|| json!({}));
    // Trimmed (wave 72 audit, mirroring the wave-71
    // streaming trim): a padded `" error "` / `" length "`
    // is the label it states, and exact-matching it beside
    // a complete call completed as callable.
    let finish = choice
        .and_then(|c| c.get("finish_reason"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|f| !f.is_empty())
        .unwrap_or("stop");
    // `stop` and `tool_calls` both complete (the function_call
    // item is present either way — no label to promote on this
    // surface, wave 57 batch B). An `error` finish fails the
    // response: its items must not read as callable. Wave 60
    // audit: a translator-locked `stop` (a non-allowlisted
    // label mapped to `stop`, Gemini `OTHER`) beside a
    // complete call is `incomplete`, never a completed
    // callable item; the marker is never copied out.
    let finish_locked = choice.is_some_and(crate::finish::choice_finish_locked);
    let (status, incomplete_details, error) = match finish {
        "length" => (
            "incomplete",
            json!({"reason": "max_output_tokens"}),
            Value::Null,
        ),
        "content_filter" => (
            "incomplete",
            json!({"reason": "content_filter"}),
            Value::Null,
        ),
        "error" => (
            "failed",
            Value::Null,
            json!({"code": "upstream_error",
                   "message": "upstream finished with an error"}),
        ),
        _ if finish_locked => (
            "incomplete",
            json!({"reason": "upstream_finish_locked"}),
            Value::Null,
        ),
        _ => ("completed", Value::Null, Value::Null),
    };
    let item_status = if status == "completed" {
        "completed"
    } else {
        "incomplete"
    };

    let mut output: Vec<Value> = Vec::new();
    if ctx.summary_requested {
        if let Some(reasoning) = reasoning_text(&message).filter(|t| !t.is_empty()) {
            output.push(reasoning_item(
                ctx,
                format!("rs_{}", output.len()),
                json!([{"type": "summary_text", "text": reasoning}]),
            ));
        }
    }
    let (text, refusal) = message_text_and_refusal(&message);
    let calls = canonical_tool_calls(&message);
    // A message item rides along when it carries text/refusal, and
    // also when there is nothing else — an output with no items
    // reads as a broken response to clients. Tool-only answers
    // omit the empty message, as the real API does.
    if !text.is_empty() || !refusal.is_empty() || calls.is_empty() {
        let index = output.len();
        output.push(message_item(index, &text, &refusal, item_status));
    }
    for (call_id, name, arguments) in &calls {
        let index = output.len();
        output.push(tool_call_item(
            ctx,
            index,
            call_id,
            name,
            arguments,
            item_status,
        ));
    }

    response_snapshot(
        ctx,
        &ctx.response_id,
        status,
        output,
        responses_usage(openai.get("usage")),
        error,
        incomplete_details,
    )
}

// ---------------------------------------------------------------- streaming

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ItemKind {
    Reasoning,
    Message,
    Tool,
}

/// One output item under construction. Items open lazily (the
/// `response.output_item.added` event) and close exactly once;
/// parallel tool items may be open together, reasoning/message
/// items close before a different kind opens.
#[derive(Debug)]
struct StreamItem {
    kind: ItemKind,
    id: String,
    output_index: usize,
    open: bool,
    done: bool,
    /// A nameless tool call surfaced as message text instead: it
    /// never becomes an output item.
    discarded: bool,
    // Reasoning summary text / message text.
    text: String,
    refusal: String,
    text_part_started: bool,
    text_part_open: bool,
    refusal_part_started: bool,
    refusal_part_open: bool,
    // Tool identity + arguments.
    call_id: String,
    name: String,
    arguments: String,
    /// Argument bytes already emitted as deltas (function tools;
    /// custom input buffers whole and emits once at close).
    emitted_args: usize,
    identity_stable: bool,
    /// Counted in the state's pending-tool total (created
    /// unopened, not yet flushed/opened/discarded).
    counted_pending: bool,
}

impl StreamItem {
    fn new(kind: ItemKind) -> Self {
        Self {
            kind,
            id: String::new(),
            output_index: 0,
            open: false,
            done: false,
            discarded: false,
            text: String::new(),
            refusal: String::new(),
            text_part_started: false,
            text_part_open: false,
            refusal_part_started: false,
            refusal_part_open: false,
            call_id: String::new(),
            name: String::new(),
            arguments: String::new(),
            emitted_args: 0,
            identity_stable: false,
            counted_pending: false,
        }
    }

    fn refusal_content_index(&self) -> usize {
        usize::from(self.text_part_started)
    }
}

/// State tracker for Responses SSE generation from canonical
/// OpenAI chunks. Events carry a monotonic `sequence_number` and
/// there is no `[DONE]` terminator: the terminal
/// `response.completed` / `response.incomplete` /
/// `response.failed` event ends the stream, deferred until the
/// usage chunk (or `[DONE]` / stream end) so reported usage lands
/// in it. `response.created` / `response.in_progress` emit lazily
/// on the first chunk the server hands over — the server's
/// usable-payload gate keeps envelope-only chunks away until real
/// content flows, so a shapeless stream becomes error events, not
/// a clean empty response.
#[derive(Debug)]
pub struct ResponsesStreamState {
    ctx: ResponsesContext,
    sequence: u64,
    pub started: bool,
    pub finished: bool,
    /// True once an error event has been emitted for this stream.
    pub errored: bool,
    items: Vec<StreamItem>,
    next_output_index: usize,
    /// Tool-call key (explicit index, or synthetic for index-less
    /// calls) → position in `items`.
    tool_keys: HashMap<u64, usize>,
    synthetic_keys: HashMap<String, u64>,
    next_synthetic_key: u64,
    last_tool_key: Option<u64>,
    finish_reason: Option<String>,
    /// The terminal chunk carried the translator finish
    /// lock (wave 60 audit): the response ends
    /// `incomplete`, its items never completed/callable.
    finish_locked: bool,
    finish_pending: bool,
    /// Canonical usage fields as reported (merged across chunks).
    usage_reported: bool,
    prompt_tokens: Option<u64>,
    completion_tokens: Option<u64>,
    cached_tokens: u64,
    cache_write_tokens: u64,
    reasoning_tokens: u64,
    retained_bytes: usize,
    /// The streamed choice this response converts (wave 78
    /// audit), locked onto the first usable choice.
    locked_choice: Option<ChoiceIdentity>,
    /// Positions of currently open items, so closing by
    /// kind scans open items only, never every retained
    /// item per delta.
    open_items: Vec<usize>,
    /// Open reasoning/message item position, if any (at
    /// most one of each is open at a time).
    open_reasoning: Option<usize>,
    open_message: Option<usize>,
    /// Reasoning/message items minted this stream.
    content_items: usize,
    /// Tool items created unopened and not yet flushed:
    /// flushing is a no-op while this is zero, instead of
    /// sorting every tool key per text delta.
    pending_tools: usize,
}

impl ResponsesStreamState {
    /// See `AnthropicStreamState::finish_pending`.
    pub fn finish_pending(&self) -> bool {
        self.finish_pending
    }

    pub fn new(ctx: ResponsesContext) -> Self {
        Self {
            ctx,
            sequence: 0,
            started: false,
            finished: false,
            errored: false,
            items: Vec::new(),
            next_output_index: 0,
            tool_keys: HashMap::new(),
            synthetic_keys: HashMap::new(),
            next_synthetic_key: 1 << 32,
            last_tool_key: None,
            finish_reason: None,
            finish_locked: false,
            finish_pending: false,
            usage_reported: false,
            prompt_tokens: None,
            completion_tokens: None,
            cached_tokens: 0,
            cache_write_tokens: 0,
            reasoning_tokens: 0,
            retained_bytes: 0,
            locked_choice: None,
            open_items: Vec::new(),
            open_reasoning: None,
            open_message: None,
            content_items: 0,
            pending_tools: 0,
        }
    }

    fn emit(&mut self, out: &mut Vec<String>, event: &str, mut data: Value) {
        data["type"] = json!(event);
        data["sequence_number"] = json!(self.sequence);
        self.sequence += 1;
        out.push(frame(event, data));
    }

    fn ensure_started(&mut self, out: &mut Vec<String>) {
        if self.started {
            return;
        }
        self.started = true;
        for event in ["response.created", "response.in_progress"] {
            let snapshot = response_snapshot(
                &self.ctx,
                &self.ctx.response_id.clone(),
                "in_progress",
                Vec::new(),
                Value::Null,
                Value::Null,
                Value::Null,
            );
            self.emit(out, event, json!({"response": snapshot}));
        }
    }

    fn usage_value(&self) -> Value {
        // Only stated sides ride (wave 80 batch B): an
        // unstated side is unknown, never a reported 0.
        let mut usage = json!({
            "prompt_tokens_details": {
                "cached_tokens": self.cached_tokens,
                "cache_write_tokens": self.cache_write_tokens
            },
            "completion_tokens_details": {"reasoning_tokens": self.reasoning_tokens}
        });
        if let Some(prompt) = self.prompt_tokens {
            usage["prompt_tokens"] = json!(prompt);
        }
        if let Some(completion) = self.completion_tokens {
            usage["completion_tokens"] = json!(completion);
        }
        responses_usage(Some(&usage))
    }

    /// Final shape of one item for `output_item.done` and the
    /// terminal response's `output`.
    fn item_final(&self, item: &StreamItem, status: &str) -> Value {
        match item.kind {
            ItemKind::Reasoning => reasoning_item(
                &self.ctx,
                item.id.clone(),
                json!([{"type": "summary_text", "text": item.text}]),
            ),
            ItemKind::Message => {
                let mut value = message_item(item.output_index, &item.text, &item.refusal, status);
                value["id"] = json!(item.id);
                value
            }
            ItemKind::Tool => tool_call_item(
                &self.ctx,
                item.output_index,
                &item.call_id,
                &item.name,
                &item.arguments,
                status,
            ),
        }
    }

    fn final_output(&self, status: &str) -> Vec<Value> {
        let mut items: Vec<&StreamItem> = self
            .items
            .iter()
            .filter(|item| item.open || item.done)
            .filter(|item| !item.discarded)
            .collect();
        items.sort_by_key(|item| item.output_index);
        items
            .iter()
            .map(|item| self.item_final(item, status))
            .collect()
    }

    fn open_item(&mut self, out: &mut Vec<String>, pos: usize) {
        if self.items[pos].open || self.items[pos].done {
            return;
        }
        let output_index = self.next_output_index;
        self.next_output_index += 1;
        let item = &mut self.items[pos];
        item.output_index = output_index;
        item.open = true;
        if item.counted_pending {
            item.counted_pending = false;
            self.pending_tools = self.pending_tools.saturating_sub(1);
        }
        self.open_items.push(pos);
        match item.kind {
            ItemKind::Reasoning => self.open_reasoning = Some(pos),
            ItemKind::Message => self.open_message = Some(pos),
            ItemKind::Tool => {}
        }
        item.id = match item.kind {
            ItemKind::Reasoning => format!("rs_{output_index}"),
            ItemKind::Message => format!("msg_{output_index}"),
            ItemKind::Tool => {
                if item.call_id.is_empty() {
                    item.call_id = format!("call_{output_index}");
                }
                let prefix = if self.ctx.is_custom(&item.name) {
                    "ctc"
                } else {
                    "fc"
                };
                item_id(prefix, &item.call_id.clone(), output_index)
            }
        };
        let added = match item.kind {
            ItemKind::Reasoning => reasoning_item(&self.ctx, item.id.clone(), json!([])),
            ItemKind::Message => json!({
                "id": item.id, "type": "message", "status": "in_progress",
                "role": "assistant", "content": []
            }),
            ItemKind::Tool => {
                if let Some((namespace, original)) = self.ctx.namespace_identity(&item.name) {
                    json!({
                        "id": item.id, "type": "function_call",
                        "call_id": item.call_id, "name": original,
                        "namespace": namespace,
                        "arguments": "", "status": "in_progress"
                    })
                } else if self.ctx.is_custom(&item.name) {
                    json!({
                        "id": item.id, "type": "custom_tool_call",
                        "call_id": item.call_id, "name": item.name,
                        "input": "", "status": "in_progress"
                    })
                } else {
                    json!({
                        "id": item.id, "type": "function_call",
                        "call_id": item.call_id, "name": item.name,
                        "arguments": "", "status": "in_progress"
                    })
                }
            }
        };
        self.emit(
            out,
            "response.output_item.added",
            json!({"output_index": output_index, "item": added}),
        );
    }

    /// Close one open item: part-done events, then
    /// `output_item.done` with the final item.
    fn close_item(&mut self, out: &mut Vec<String>, pos: usize, status: &str) {
        if !self.items[pos].open || self.items[pos].done {
            return;
        }
        // Snapshot the fields the events need; emitting borrows
        // `self` mutably.
        let (kind, id, output_index, text, arguments, name) = {
            let item = &self.items[pos];
            (
                item.kind,
                item.id.clone(),
                item.output_index,
                item.text.clone(),
                item.arguments.clone(),
                item.name.clone(),
            )
        };
        match kind {
            ItemKind::Reasoning => {
                if self.items[pos].text_part_open {
                    self.emit(
                        out,
                        "response.reasoning_summary_text.done",
                        json!({
                            "item_id": id, "output_index": output_index,
                            "summary_index": 0, "text": text
                        }),
                    );
                    self.emit(
                        out,
                        "response.reasoning_summary_part.done",
                        json!({
                            "item_id": id, "output_index": output_index,
                            "summary_index": 0,
                            "part": {"type": "summary_text", "text": text}
                        }),
                    );
                }
            }
            ItemKind::Message => {
                self.close_message_parts(out, pos);
            }
            ItemKind::Tool => {
                if self.ctx.is_custom(&name) {
                    // Custom input buffered whole: one delta at
                    // close (the unwrapped free-form input), then
                    // done. Streaming partial JSON-wrapper text as
                    // input would hand the client garbage.
                    let input = unwrap_custom_input(&arguments);
                    if !input.is_empty() {
                        self.emit(
                            out,
                            "response.custom_tool_call_input.delta",
                            json!({
                                "item_id": id, "output_index": output_index,
                                "delta": input
                            }),
                        );
                    }
                    self.emit(
                        out,
                        "response.custom_tool_call_input.done",
                        json!({
                            "item_id": id, "output_index": output_index,
                            "input": input
                        }),
                    );
                } else {
                    let mut data = json!({
                        "item_id": id, "output_index": output_index,
                        "arguments": arguments
                    });
                    if let Some((namespace, original)) = self.ctx.namespace_identity(&name) {
                        data["name"] = json!(original);
                        data["namespace"] = json!(namespace);
                    }
                    self.emit(out, "response.function_call_arguments.done", data);
                }
            }
        }
        self.open_items.retain(|&open| open != pos);
        if self.open_reasoning == Some(pos) {
            self.open_reasoning = None;
        }
        if self.open_message == Some(pos) {
            self.open_message = None;
        }
        let item = &mut self.items[pos];
        item.open = false;
        item.done = true;
        item.text_part_open = false;
        item.refusal_part_open = false;
        let final_item = self.item_final(&self.items[pos], status);
        self.emit(
            out,
            "response.output_item.done",
            json!({"output_index": output_index, "item": final_item}),
        );
    }

    fn close_message_parts(&mut self, out: &mut Vec<String>, pos: usize) {
        let (id, output_index, text, refusal, refusal_index) = {
            let item = &self.items[pos];
            (
                item.id.clone(),
                item.output_index,
                item.text.clone(),
                item.refusal.clone(),
                item.refusal_content_index(),
            )
        };
        if self.items[pos].text_part_open {
            self.items[pos].text_part_open = false;
            self.emit(
                out,
                "response.output_text.done",
                json!({
                    "item_id": id, "output_index": output_index,
                    "content_index": 0, "text": text, "logprobs": []
                }),
            );
            self.emit(
                out,
                "response.content_part.done",
                json!({
                    "item_id": id, "output_index": output_index,
                    "content_index": 0,
                    "part": {
                        "type": "output_text", "text": text,
                        "annotations": [], "logprobs": []
                    }
                }),
            );
        }
        if self.items[pos].refusal_part_open {
            self.items[pos].refusal_part_open = false;
            self.emit(
                out,
                "response.refusal.done",
                json!({
                    "item_id": id, "output_index": output_index,
                    "content_index": refusal_index, "refusal": refusal
                }),
            );
            self.emit(
                out,
                "response.content_part.done",
                json!({
                    "item_id": id, "output_index": output_index,
                    "content_index": refusal_index,
                    "part": {"type": "refusal", "refusal": refusal}
                }),
            );
        }
    }

    /// Close every open item of the given kinds, in output order.
    fn close_kinds(&mut self, out: &mut Vec<String>, kinds: &[ItemKind], status: &str) {
        let mut positions: Vec<usize> = self
            .open_items
            .iter()
            .copied()
            .filter(|&pos| kinds.contains(&self.items[pos].kind))
            .collect();
        positions.sort_by_key(|&pos| self.items[pos].output_index);
        for pos in positions {
            self.close_item(out, pos, status);
        }
    }

    fn retain(&mut self, bytes: usize) -> bool {
        self.retained_bytes = self.retained_bytes.saturating_add(bytes);
        self.retained_bytes <= MAX_RETAINED_OUTPUT_BYTES
    }

    /// The open (or newly created) item of `kind` for
    /// reasoning/message content. A closed item of the same
    /// kind is not reopened: later content is a new item.
    /// `None` when a retained-item cap is exceeded (wave 78
    /// audit): the caller fails the stream instead of
    /// minting items without limit.
    fn ensure_content_item(&mut self, out: &mut Vec<String>, kind: ItemKind) -> Option<usize> {
        let open = match kind {
            ItemKind::Reasoning => self.open_reasoning,
            ItemKind::Message => self.open_message,
            ItemKind::Tool => None,
        };
        if let Some(pos) = open {
            return Some(pos);
        }
        if self.content_items >= MAX_CONTENT_ITEMS_PER_STREAM
            || self.items.len() >= MAX_STREAM_ITEMS
            || !self.retain(RETAINED_ITEM_OVERHEAD_BYTES)
        {
            return None;
        }
        self.content_items += 1;
        self.items.push(StreamItem::new(kind));
        let pos = self.items.len() - 1;
        self.open_item(out, pos);
        Some(pos)
    }

    fn push_reasoning(&mut self, out: &mut Vec<String>, delta: &str) -> bool {
        if !self.ctx.summary_requested || delta.is_empty() {
            return true;
        }
        if !self.retain(delta.len()) {
            return false;
        }
        self.flush_pending_tools(out);
        self.close_kinds(out, &[ItemKind::Tool, ItemKind::Message], "completed");
        let Some(pos) = self.ensure_content_item(out, ItemKind::Reasoning) else {
            return false;
        };
        if !self.items[pos].text_part_open {
            self.items[pos].text_part_open = true;
            self.items[pos].text_part_started = true;
            let (id, output_index) = (self.items[pos].id.clone(), self.items[pos].output_index);
            self.emit(
                out,
                "response.reasoning_summary_part.added",
                json!({
                    "item_id": id, "output_index": output_index,
                    "summary_index": 0,
                    "part": {"type": "summary_text", "text": ""}
                }),
            );
        }
        self.items[pos].text.push_str(delta);
        let (id, output_index) = (self.items[pos].id.clone(), self.items[pos].output_index);
        self.emit(
            out,
            "response.reasoning_summary_text.delta",
            json!({
                "item_id": id, "output_index": output_index,
                "summary_index": 0, "delta": delta
            }),
        );
        true
    }

    fn push_text(&mut self, out: &mut Vec<String>, delta: &str, refusal: bool) -> bool {
        if delta.is_empty() {
            return true;
        }
        if !self.retain(delta.len()) {
            return false;
        }
        self.flush_pending_tools(out);
        self.close_kinds(out, &[ItemKind::Tool, ItemKind::Reasoning], "completed");
        let Some(pos) = self.ensure_content_item(out, ItemKind::Message) else {
            return false;
        };
        let (id, output_index) = (self.items[pos].id.clone(), self.items[pos].output_index);
        if refusal {
            // Parts are sequential: close an open text part first.
            if self.items[pos].text_part_open {
                self.close_message_parts(out, pos);
            }
            if !self.items[pos].refusal_part_open {
                self.items[pos].refusal_part_open = true;
                self.items[pos].refusal_part_started = true;
                let content_index = self.items[pos].refusal_content_index();
                self.emit(
                    out,
                    "response.content_part.added",
                    json!({
                        "item_id": id, "output_index": output_index,
                        "content_index": content_index,
                        "part": {"type": "refusal", "refusal": ""}
                    }),
                );
            }
            self.items[pos].refusal.push_str(delta);
            let content_index = self.items[pos].refusal_content_index();
            self.emit(
                out,
                "response.refusal.delta",
                json!({
                    "item_id": id, "output_index": output_index,
                    "content_index": content_index, "delta": delta
                }),
            );
        } else {
            if self.items[pos].refusal_part_open {
                self.close_message_parts(out, pos);
            }
            if !self.items[pos].text_part_open {
                // A text part after a refusal part would need a
                // fresh content index; the refusal-first shape is
                // rare enough that a second message item is the
                // honest representation.
                if self.items[pos].refusal_part_started {
                    self.close_item(out, pos, "completed");
                    return self.push_text(out, delta, false);
                }
                self.items[pos].text_part_open = true;
                self.items[pos].text_part_started = true;
                self.emit(
                    out,
                    "response.content_part.added",
                    json!({
                        "item_id": id, "output_index": output_index,
                        "content_index": 0,
                        "part": {
                            "type": "output_text", "text": "",
                            "annotations": [], "logprobs": []
                        }
                    }),
                );
            }
            self.items[pos].text.push_str(delta);
            self.emit(
                out,
                "response.output_text.delta",
                json!({
                    "item_id": id, "output_index": output_index,
                    "content_index": 0, "delta": delta, "logprobs": []
                }),
            );
        }
        true
    }

    /// Open every pending (unopened) named tool call in first-seen
    /// order, emitting buffered function arguments as one delta.
    /// A nameless call is not callable: its argument text surfaces
    /// as an incomplete-call message instead of a tool item with
    /// an empty name.
    fn flush_pending_tools(&mut self, out: &mut Vec<String>) {
        if self.pending_tools == 0 {
            return;
        }
        let mut keys: Vec<u64> = self.tool_keys.keys().copied().collect();
        keys.sort_by_key(|key| self.tool_keys[key]);
        for key in keys {
            let pos = self.tool_keys[&key];
            if self.items[pos].open || self.items[pos].done {
                continue;
            }
            if self.items[pos].name.is_empty() {
                let args = std::mem::take(&mut self.items[pos].arguments);
                self.items[pos].done = true;
                self.items[pos].discarded = true;
                if self.items[pos].counted_pending {
                    self.items[pos].counted_pending = false;
                    self.pending_tools = self.pending_tools.saturating_sub(1);
                }
                if !args.is_empty() {
                    self.push_text(out, &format!("[incomplete tool call: ({args})]"), false);
                }
                continue;
            }
            self.open_item(out, pos);
            self.emit_buffered_args(out, pos);
        }
    }

    fn emit_buffered_args(&mut self, out: &mut Vec<String>, pos: usize) {
        let item = &self.items[pos];
        if self.ctx.is_custom(&item.name) || item.emitted_args >= item.arguments.len() {
            return;
        }
        let delta = item.arguments[item.emitted_args..].to_string();
        let (id, output_index) = (item.id.clone(), item.output_index);
        let identity = self
            .ctx
            .namespace_identity(&item.name)
            .map(|(namespace, original)| (namespace.to_string(), original.to_string()));
        self.items[pos].emitted_args = self.items[pos].arguments.len();
        let mut data = json!({
            "item_id": id, "output_index": output_index, "delta": delta
        });
        if let Some((namespace, original)) = identity {
            data["name"] = json!(original);
            data["namespace"] = json!(namespace);
        }
        self.emit(out, "response.function_call_arguments.delta", data);
    }

    fn tool_key(&mut self, tc: &Value) -> u64 {
        if let Some(index) = tc.get("index").and_then(Value::as_u64) {
            return index;
        }
        if let Some(id) = tc
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        {
            if let Some(&key) = self.synthetic_keys.get(id) {
                return key;
            }
            let key = self.next_synthetic_key;
            self.next_synthetic_key += 1;
            self.synthetic_keys.insert(id.to_string(), key);
            return key;
        }
        let name = tc
            .get("function")
            .and_then(|f| f.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if name.is_empty() {
            if let Some(key) = self.last_tool_key {
                return key;
            }
        }
        let key = self.next_synthetic_key;
        self.next_synthetic_key += 1;
        key
    }

    /// Merge one tool-call delta. `Some(message)` when an
    /// upstream-controlled cap is exceeded: the caller fails the
    /// stream instead of retaining more state. Identity is
    /// buffered like the Anthropic translator's — a fragmented
    /// name / late id must be whole in `output_item.added`, which
    /// cannot be amended once sent.
    fn process_tool_delta(&mut self, out: &mut Vec<String>, tc: &Value) -> Option<&'static str> {
        let func = tc.get("function");
        let incoming_id = tc.get("id").and_then(Value::as_str).unwrap_or("");
        let incoming_name = func
            .and_then(|f| f.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let args_owned;
        let args = match func.and_then(|f| f.get("arguments")) {
            Some(Value::String(s)) => s.as_str(),
            Some(Value::Null) | None => "",
            Some(other) => {
                args_owned = other.to_string();
                &args_owned
            }
        };
        if incoming_id.len() > MAX_TOOL_ID_BYTES || incoming_name.len() > MAX_TOOL_NAME_BYTES {
            return Some("upstream tool-call id/name exceeded the per-stream size limit");
        }
        // Tool content closes reasoning/message items first, so
        // item order matches production order.
        self.close_kinds(out, &[ItemKind::Reasoning, ItemKind::Message], "completed");
        let key = self.tool_key(tc);
        self.last_tool_key = Some(key);

        // The same index reused for a new call (a fresh, unrelated
        // id after the old call settled): finalize the old item
        // instead of merging two calls into one.
        if let Some(&pos) = self.tool_keys.get(&key) {
            let existing = &self.items[pos];
            let settled = existing.open || existing.identity_stable;
            let new_call = !existing.call_id.is_empty()
                && !incoming_id.is_empty()
                && existing.call_id != incoming_id
                && ((!incoming_id.starts_with(&existing.call_id)
                    && !existing.call_id.starts_with(incoming_id))
                    || (settled
                        && incoming_id.len() > existing.call_id.len()
                        && incoming_id.starts_with(&existing.call_id)));
            if new_call {
                if existing.open {
                    self.close_item(out, pos, "completed");
                } else {
                    self.items[pos].done = true;
                    self.items[pos].discarded = true;
                    if self.items[pos].counted_pending {
                        self.items[pos].counted_pending = false;
                        self.pending_tools = self.pending_tools.saturating_sub(1);
                    }
                }
                self.tool_keys.remove(&key);
            }
        }

        let pos = match self.tool_keys.get(&key) {
            Some(&pos) => pos,
            None => {
                if self.tool_keys.len() >= MAX_TOOL_CALLS_PER_STREAM
                    || self.items.len() >= MAX_STREAM_ITEMS
                {
                    return Some("upstream exceeded the per-stream tool-call limit");
                }
                self.items.push(StreamItem::new(ItemKind::Tool));
                let pos = self.items.len() - 1;
                self.items[pos].counted_pending = true;
                self.pending_tools += 1;
                self.tool_keys.insert(key, pos);
                pos
            }
        };

        let id_resent = !incoming_id.is_empty() && incoming_id == self.items[pos].call_id;
        let merged_id = merge_identity_fragment(&self.items[pos].call_id, incoming_id);
        let merged_name = merge_name_fragment(&self.items[pos].name, incoming_name, id_resent);
        if merged_id.len() > MAX_TOOL_ID_BYTES || merged_name.len() > MAX_TOOL_NAME_BYTES {
            return Some("upstream tool-call id/name exceeded the per-stream size limit");
        }
        let identity_changed =
            merged_id != self.items[pos].call_id || merged_name != self.items[pos].name;
        // A nameless call already flushed as text can still open
        // properly if its name arrives late.
        if self.items[pos].discarded && !merged_name.is_empty() {
            self.items[pos].discarded = false;
            self.items[pos].done = false;
            if !self.items[pos].counted_pending {
                self.items[pos].counted_pending = true;
                self.pending_tools += 1;
            }
        }
        self.items[pos].call_id = merged_id;
        self.items[pos].name = merged_name;
        if identity_changed {
            self.items[pos].identity_stable = false;
        } else if !self.items[pos].call_id.is_empty() || !self.items[pos].name.is_empty() {
            self.items[pos].identity_stable = true;
        }

        if self.items[pos].discarded {
            if !args.is_empty() {
                let text = args.to_string();
                self.push_text(out, &text, false);
            }
            return None;
        }

        if self.items[pos].open && identity_changed {
            // The added event already went out with the old
            // identity: close it and reopen corrected under a new
            // output index. Arguments already emitted stay with
            // the old item; the new item starts fresh.
            if self.items.len() >= MAX_STREAM_ITEMS {
                return Some("upstream exceeded the per-stream tool-call limit");
            }
            self.close_item(out, pos, "completed");
            let (call_id, name) = (
                self.items[pos].call_id.clone(),
                self.items[pos].name.clone(),
            );
            self.items.push(StreamItem::new(ItemKind::Tool));
            let new_pos = self.items.len() - 1;
            self.items[new_pos].call_id = call_id;
            self.items[new_pos].name = name;
            self.items[new_pos].identity_stable = true;
            self.tool_keys.insert(key, new_pos);
            self.open_item(out, new_pos);
            return self.append_tool_args(out, new_pos, args);
        }

        if !args.is_empty()
            && self.items[pos].arguments.len() + args.len() > MAX_BUFFERED_ARGS_BYTES_PER_CALL
            && !self.items[pos].open
        {
            return Some("upstream tool-call arguments exceeded the per-stream buffer limit");
        }
        self.append_tool_args(out, pos, args)
    }

    fn append_tool_args(
        &mut self,
        out: &mut Vec<String>,
        pos: usize,
        args: &str,
    ) -> Option<&'static str> {
        if !args.is_empty() {
            if !self.retain(args.len()) {
                return Some("upstream output exceeded the per-stream size limit");
            }
            self.items[pos].arguments.push_str(args);
        }
        let item = &self.items[pos];
        if item.open {
            self.emit_buffered_args(out, pos);
        } else if !item.call_id.is_empty()
            && !item.name.is_empty()
            && item.identity_stable
            && !item.arguments.is_empty()
        {
            self.open_item(out, pos);
            self.emit_buffered_args(out, pos);
        }
        None
    }

    /// Terminal completed/incomplete event with the final output
    /// and best-known usage. Idempotent once finished.
    fn finish_terminal(&mut self, out: &mut Vec<String>) {
        if self.finished {
            return;
        }
        self.ensure_started(out);
        self.flush_pending_tools(out);
        let incomplete = self.finish_locked
            || matches!(
                self.finish_reason.as_deref(),
                Some("length" | "content_filter" | "error")
            );
        let item_status = if incomplete {
            "incomplete"
        } else {
            "completed"
        };
        self.close_kinds(
            out,
            &[ItemKind::Reasoning, ItemKind::Message, ItemKind::Tool],
            item_status,
        );
        if self.final_output(item_status).is_empty() {
            // Nothing usable became an item (e.g. reasoning the
            // client did not ask to see): an empty message item,
            // not an empty output.
            if let Some(pos) = self.ensure_content_item(out, ItemKind::Message) {
                self.close_item(out, pos, item_status);
            }
        }
        let (status, event, details, error) = match self.finish_reason.as_deref() {
            Some("length") => (
                "incomplete",
                "response.incomplete",
                json!({"reason": "max_output_tokens"}),
                Value::Null,
            ),
            Some("content_filter") => (
                "incomplete",
                "response.incomplete",
                json!({"reason": "content_filter"}),
                Value::Null,
            ),
            // An error finish fails the response; a function
            // call already streamed must not complete as
            // callable (wave 57 batch B).
            Some("error") => (
                "failed",
                "response.failed",
                Value::Null,
                json!({"code": "upstream_error",
                       "message": "upstream finished with an error"}),
            ),
            // Locked terminal label (wave 60 audit):
            // incomplete, items incomplete, never a
            // completed callable function_call.
            _ if self.finish_locked => (
                "incomplete",
                "response.incomplete",
                json!({"reason": "upstream_finish_locked"}),
                Value::Null,
            ),
            _ => ("completed", "response.completed", Value::Null, Value::Null),
        };
        let snapshot = response_snapshot(
            &self.ctx,
            &self.ctx.response_id.clone(),
            status,
            self.final_output(item_status),
            self.usage_value(),
            error,
            details,
        );
        self.finished = true;
        self.emit(out, event, json!({"response": snapshot}));
    }
}

/// Convert one canonical OpenAI SSE chunk (or `[DONE]`) into
/// Responses SSE events. No `[DONE]` is ever emitted.
pub fn openai_chunk_to_responses_events(
    chunk_str: &str,
    state: &mut ResponsesStreamState,
) -> Vec<String> {
    let mut out = Vec::new();
    if state.finished {
        return out;
    }
    if chunk_str.trim() == "[DONE]" {
        state.finish_terminal(&mut out);
        return out;
    }
    let parsed: Value = match serde_json::from_str(chunk_str) {
        Ok(v) => v,
        Err(_) => return out,
    };
    state.ensure_started(&mut out);

    // Shared top-level-error predicate (wave 78 audit):
    // bare `type: "error"` fails; `error: false` beside
    // usable content is a success envelope.
    if vibe_router_core::body_has_top_level_error(&parsed) {
        let err = parsed.get("error").cloned().unwrap_or_else(|| json!({}));
        let message = err
            .get("message")
            .and_then(Value::as_str)
            .or_else(|| err.as_str())
            .unwrap_or("upstream stream error");
        // Bounded stated fields (wave 81 batch A): a numeric
        // code stays numeric and the param rides along,
        // instead of flattening to a type string / null.
        let fields = vibe_router_core::UpstreamErrorFields::from_error_value(&err);
        let code = fields
            .code
            .clone()
            .or_else(|| fields.err_type.clone().map(Value::String))
            .unwrap_or_else(|| json!("server_error"));
        out.extend(responses_stream_error_events_typed(
            state,
            message,
            &code,
            fields.param.as_deref(),
        ));
        return out;
    }

    if state.finish_pending && !crate::sse::chunk_is_pure_trailing_usage(&parsed) {
        // Post-terminal frame ignored whole (wave 79
        // audit, Anthropic parity): only the pure
        // trailing usage chunk (or an error, handled
        // above) may complete the terminal usage.
        return out;
    }

    // Capture reported usage whenever it arrives; the terminal
    // event is deferred for it (see finish handling below).
    let mut saw_usage = false;
    // Final only when both sides stated (wave 85
    // batch A split terminal usage); unreadable/
    // absurd completes at once.
    let mut usage_final = false;
    if let Some(usage) = parsed.get("usage").filter(|u| u.is_object()) {
        // One canonical reader (wave 78 audit): the
        // input/output spelling captures too, Anthropic
        // cache fields added back into the prompt total.
        // A trailing 0 cache count does not overwrite a
        // stated one (wave 44 audit B4).
        let canonical = vibe_router_core::read_canonical_usage(usage);
        saw_usage = canonical.stated;
        usage_final = (canonical.prompt_stated && canonical.completion_stated)
            || canonical.unreadable
            || canonical.absurd;
        // Unreadable/absurd (wave 83 batch D): completes
        // the deferred terminal, emits no side of it.
        let capture_usage = !(canonical.unreadable || canonical.absurd);
        if capture_usage {
            if let Some(v) = canonical.prompt_tokens {
                state.prompt_tokens = Some(v);
            }
            if let Some(v) = canonical.completion_tokens {
                state.completion_tokens = Some(v);
            }
            if canonical.cache_read_input_tokens > 0 {
                state.cached_tokens = canonical.cache_read_input_tokens;
            }
            if canonical.cache_creation_input_tokens > 0 {
                state.cache_write_tokens = canonical.cache_creation_input_tokens;
            }
            if let Some(v) = canonical.reasoning_tokens {
                state.reasoning_tokens = v;
            }
            if saw_usage {
                state.usage_reported = true;
            }
        }
    }

    if state.finish_pending {
        // Only the trailing usage chunk (or an error, handled
        // above) may still arrive; content after finish_reason is
        // not part of the response.
        if saw_usage {
            state.finish_terminal(&mut out);
        }
        return out;
    }

    let choice = select_stream_choice(&parsed, &mut state.locked_choice);
    let delta = choice.and_then(|c| c.get("delta"));

    if let Some(delta) = delta {
        if let Some(reasoning) = reasoning_text(delta).filter(|t| !t.is_empty()) {
            if !state.push_reasoning(&mut out, &reasoning) {
                out.extend(responses_stream_error_events(
                    state,
                    "upstream output exceeded the per-stream size limit",
                ));
                return out;
            }
        }
        let text = match delta.get("content") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(parts)) => parts
                .iter()
                .filter(|p| {
                    matches!(
                        p.get("type").and_then(Value::as_str),
                        Some("text" | "output_text")
                    )
                })
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join(""),
            _ => String::new(),
        };
        if !text.is_empty() && !state.push_text(&mut out, &text, false) {
            out.extend(responses_stream_error_events(
                state,
                "upstream output exceeded the per-stream size limit",
            ));
            return out;
        }
        if let Some(refusal) = delta
            .get("refusal")
            .and_then(Value::as_str)
            .filter(|r| !r.is_empty())
        {
            if !state.push_text(&mut out, refusal, true) {
                out.extend(responses_stream_error_events(
                    state,
                    "upstream output exceeded the per-stream size limit",
                ));
                return out;
            }
        }
        if let Some(tool_calls) = delta.get("tool_calls").and_then(Value::as_array) {
            for tc in tool_calls {
                if let Some(message) = state.process_tool_delta(&mut out, tc) {
                    out.extend(responses_stream_error_events(state, message));
                    return out;
                }
            }
        } else if let Some(call) = delta.get("function_call") {
            // Legacy delta spelling, as one index-0 tool call.
            let tc = json!({
                "index": 0,
                "function": {
                    "name": call.get("name").cloned().unwrap_or_else(|| json!("")),
                    "arguments": call.get("arguments").cloned().unwrap_or_else(|| json!(""))
                }
            });
            if let Some(message) = state.process_tool_delta(&mut out, &tc) {
                out.extend(responses_stream_error_events(state, message));
                return out;
            }
        }
    }

    if let Some(finish) = choice
        .and_then(|c| c.get("finish_reason"))
        .and_then(Value::as_str)
        // Trimmed (wave 71 audit): a whitespace-only
        // finish is no terminal evidence, and a padded
        // `"error "` is the error it states.
        .map(str::trim)
        .filter(|f| !f.is_empty())
    {
        state.finish_reason = Some(finish.to_string());
        if choice.is_some_and(crate::finish::choice_finish_locked) {
            state.finish_locked = true;
        }
        // Close items now; defer only the terminal event so a
        // trailing usage chunk lands in it.
        state.flush_pending_tools(&mut out);
        let item_status =
            if state.finish_locked || matches!(finish, "length" | "content_filter" | "error") {
                "incomplete"
            } else {
                "completed"
            };
        state.close_kinds(
            &mut out,
            &[ItemKind::Reasoning, ItemKind::Message, ItemKind::Tool],
            item_status,
        );
        // Wave 44 audit B5: only usage carried by this finish
        // chunk itself is final; an earlier partial usage
        // chunk must not defeat the trailing-usage deferral
        // (`[DONE]` / stream end flush with best-known).
        // Wave 85 batch A: a one-sided finish usage is
        // not final either.
        if usage_final {
            state.finish_terminal(&mut out);
        } else {
            state.finish_pending = true;
        }
    }
    out
}

/// Error terminal: an `error` event followed by
/// `response.failed` with whatever output had accumulated.
pub fn responses_stream_error_events(
    state: &mut ResponsesStreamState,
    message: &str,
) -> Vec<String> {
    responses_stream_error_events_typed(state, message, &json!("server_error"), None)
}

/// [`responses_stream_error_events`] preserving an upstream error
/// code (string or numeric, wave 81 batch A) and its stated
/// rejected parameter.
pub fn responses_stream_error_events_typed(
    state: &mut ResponsesStreamState,
    message: &str,
    code: &Value,
    param: Option<&str>,
) -> Vec<String> {
    let mut out = Vec::new();
    if state.finished {
        return out;
    }
    state.ensure_started(&mut out);
    state.flush_pending_tools(&mut out);
    state.close_kinds(
        &mut out,
        &[ItemKind::Reasoning, ItemKind::Message, ItemKind::Tool],
        "incomplete",
    );
    let error = json!({"code": code, "message": message});
    state.emit(
        &mut out,
        "error",
        json!({"code": code, "message": message, "param": param}),
    );
    let usage = if state.usage_reported {
        state.usage_value()
    } else {
        Value::Null
    };
    let snapshot = response_snapshot(
        &state.ctx,
        &state.ctx.response_id.clone(),
        "failed",
        state.final_output("incomplete"),
        usage,
        error,
        Value::Null,
    );
    state.errored = true;
    state.finished = true;
    state.emit(&mut out, "response.failed", json!({"response": snapshot}));
    out
}

/// Flush the terminal event at stream end (channel closed
/// without `[DONE]`). Only a stream that saw a
/// `finish_reason` (deferred for its usage chunk) completes;
/// anything else was truncated mid-answer and ends in
/// `response.failed` — never a fabricated
/// `response.completed` (wave 31 M2). No-op once a terminal
/// event went out.
pub fn responses_stream_finish_events(state: &mut ResponsesStreamState) -> Vec<String> {
    let mut out = Vec::new();
    if state.finished {
        return out;
    }
    if state.finish_reason.is_some() {
        state.finish_terminal(&mut out);
        out
    } else {
        responses_stream_error_events(
            state,
            "upstream stream truncated: connection closed without a finish reason",
        )
    }
}

/// Synthesize a well-formed Responses SSE sequence from a
/// complete response object — the defensive path for a stream
/// request whose upstream answered plain JSON after the server
/// committed to SSE (early commit). Each item replays as
/// added / one delta / done with its full payload.
pub fn responses_response_to_stream_events(response: &Value) -> Vec<String> {
    let mut sequence = 0u64;
    let mut out: Vec<String> = Vec::new();
    let mut emit = |out: &mut Vec<String>, event: &str, mut data: Value| {
        data["type"] = json!(event);
        data["sequence_number"] = json!(sequence);
        sequence += 1;
        out.push(frame(event, data));
    };

    let mut in_progress = response.clone();
    in_progress["status"] = json!("in_progress");
    in_progress["output"] = json!([]);
    in_progress["usage"] = Value::Null;
    in_progress["error"] = Value::Null;
    in_progress["incomplete_details"] = Value::Null;
    emit(
        &mut out,
        "response.created",
        json!({"response": in_progress.clone()}),
    );
    emit(
        &mut out,
        "response.in_progress",
        json!({"response": in_progress}),
    );

    let items = response
        .get("output")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for (output_index, item) in items.iter().enumerate() {
        let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
        let id = item.get("id").cloned().unwrap_or_else(|| json!(""));
        let mut added = item.clone();
        match kind {
            "reasoning" => added["summary"] = json!([]),
            "message" => {
                added["status"] = json!("in_progress");
                added["content"] = json!([]);
            }
            "function_call" => {
                added["status"] = json!("in_progress");
                added["arguments"] = json!("");
            }
            "custom_tool_call" => {
                added["status"] = json!("in_progress");
                added["input"] = json!("");
            }
            _ => {}
        }
        emit(
            &mut out,
            "response.output_item.added",
            json!({"output_index": output_index, "item": added}),
        );
        match kind {
            "reasoning" => {
                let summary = item
                    .get("summary")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                for (summary_index, part) in summary.iter().enumerate() {
                    let text = part.get("text").and_then(Value::as_str).unwrap_or("");
                    emit(
                        &mut out,
                        "response.reasoning_summary_part.added",
                        json!({
                            "item_id": id, "output_index": output_index,
                            "summary_index": summary_index,
                            "part": {"type": "summary_text", "text": ""}
                        }),
                    );
                    if !text.is_empty() {
                        emit(
                            &mut out,
                            "response.reasoning_summary_text.delta",
                            json!({
                                "item_id": id, "output_index": output_index,
                                "summary_index": summary_index, "delta": text
                            }),
                        );
                    }
                    emit(
                        &mut out,
                        "response.reasoning_summary_text.done",
                        json!({
                            "item_id": id, "output_index": output_index,
                            "summary_index": summary_index, "text": text
                        }),
                    );
                    emit(
                        &mut out,
                        "response.reasoning_summary_part.done",
                        json!({
                            "item_id": id, "output_index": output_index,
                            "summary_index": summary_index, "part": part
                        }),
                    );
                }
            }
            "message" => {
                let parts = item
                    .get("content")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                for (content_index, part) in parts.iter().enumerate() {
                    let part_kind = part.get("type").and_then(Value::as_str).unwrap_or("");
                    let mut added_part = part.clone();
                    if part_kind == "output_text" {
                        added_part["text"] = json!("");
                    } else if part_kind == "refusal" {
                        added_part["refusal"] = json!("");
                    }
                    emit(
                        &mut out,
                        "response.content_part.added",
                        json!({
                            "item_id": id, "output_index": output_index,
                            "content_index": content_index, "part": added_part
                        }),
                    );
                    match part_kind {
                        "output_text" => {
                            let text = part.get("text").and_then(Value::as_str).unwrap_or("");
                            if !text.is_empty() {
                                emit(
                                    &mut out,
                                    "response.output_text.delta",
                                    json!({
                                        "item_id": id, "output_index": output_index,
                                        "content_index": content_index,
                                        "delta": text, "logprobs": []
                                    }),
                                );
                            }
                            emit(
                                &mut out,
                                "response.output_text.done",
                                json!({
                                    "item_id": id, "output_index": output_index,
                                    "content_index": content_index,
                                    "text": text, "logprobs": []
                                }),
                            );
                        }
                        "refusal" => {
                            let refusal = part.get("refusal").and_then(Value::as_str).unwrap_or("");
                            if !refusal.is_empty() {
                                emit(
                                    &mut out,
                                    "response.refusal.delta",
                                    json!({
                                        "item_id": id, "output_index": output_index,
                                        "content_index": content_index, "delta": refusal
                                    }),
                                );
                            }
                            emit(
                                &mut out,
                                "response.refusal.done",
                                json!({
                                    "item_id": id, "output_index": output_index,
                                    "content_index": content_index, "refusal": refusal
                                }),
                            );
                        }
                        _ => {}
                    }
                    emit(
                        &mut out,
                        "response.content_part.done",
                        json!({
                            "item_id": id, "output_index": output_index,
                            "content_index": content_index, "part": part
                        }),
                    );
                }
            }
            "function_call" => {
                let arguments = item.get("arguments").and_then(Value::as_str).unwrap_or("");
                // A namespace item replays its original
                // name + namespace on the argument events,
                // matching the live stream (wave 79).
                let identity = item
                    .get("namespace")
                    .and_then(Value::as_str)
                    .map(|namespace| {
                        (
                            namespace.to_string(),
                            item.get("name")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                        )
                    });
                if !arguments.is_empty() {
                    let mut data = json!({
                        "item_id": id, "output_index": output_index,
                        "delta": arguments
                    });
                    if let Some((namespace, original)) = &identity {
                        data["name"] = json!(original);
                        data["namespace"] = json!(namespace);
                    }
                    emit(&mut out, "response.function_call_arguments.delta", data);
                }
                let mut data = json!({
                    "item_id": id, "output_index": output_index,
                    "arguments": arguments
                });
                if let Some((namespace, original)) = &identity {
                    data["name"] = json!(original);
                    data["namespace"] = json!(namespace);
                }
                emit(&mut out, "response.function_call_arguments.done", data);
            }
            "custom_tool_call" => {
                let input = item.get("input").and_then(Value::as_str).unwrap_or("");
                if !input.is_empty() {
                    emit(
                        &mut out,
                        "response.custom_tool_call_input.delta",
                        json!({
                            "item_id": id, "output_index": output_index,
                            "delta": input
                        }),
                    );
                }
                emit(
                    &mut out,
                    "response.custom_tool_call_input.done",
                    json!({
                        "item_id": id, "output_index": output_index, "input": input
                    }),
                );
            }
            _ => {}
        }
        emit(
            &mut out,
            "response.output_item.done",
            json!({"output_index": output_index, "item": item}),
        );
    }

    let terminal = match response.get("status").and_then(Value::as_str) {
        Some("incomplete") => "response.incomplete",
        Some("failed") => "response.failed",
        _ => "response.completed",
    };
    emit(&mut out, terminal, json!({"response": response}));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn translate(body: Value) -> (Value, ResponsesContext) {
        responses_to_openai_request(&body).expect("translates")
    }

    fn reject(body: Value) -> ResponsesError {
        responses_to_openai_request(&body).expect_err("rejected")
    }

    #[test]
    fn nested_known_field_wrong_types_are_loud_not_defaulted() {
        // Wave 76 batch B: known nested fields with wrong
        // types silently defaulted (a grammar `definition:
        // 42` vanished, `detail: 42` dropped, a reasoning
        // summary string dropped whole). Each is a loud
        // error naming its param.
        for (body, param) in [
            (
                json!({"model": "m", "input": "hi", "tools": [
                    {"type": "custom", "name": "t", "format": "grammar"}]}),
                "tools[0].format",
            ),
            (
                json!({"model": "m", "input": "hi", "tools": [
                    {"type": "custom", "name": "t",
                     "format": {"type": "grammar", "definition": 42}}]}),
                "tools[0].format.definition",
            ),
            (
                json!({"model": "m", "input": "hi", "tools": [
                    {"type": "custom", "name": "t",
                     "format": {"type": "grammar", "syntax": 42,
                                "definition": "start: \"x\""}}]}),
                "tools[0].format.syntax",
            ),
            (
                json!({"model": "m", "input": "hi",
                       "text": {"format": {"type": "json_schema", "name": 42,
                                           "schema": {"type": "object"}}}}),
                "text.format.name",
            ),
            (
                json!({"model": "m", "input": "hi",
                       "text": {"format": {"type": "json_schema",
                                           "description": 42,
                                           "schema": {"type": "object"}}}}),
                "text.format.description",
            ),
            (
                json!({"model": "m", "input": "hi",
                       "text": {"format": {"type": "json_schema",
                                           "schema": "object"}}}),
                "text.format.schema",
            ),
            (
                json!({"model": "m", "input": "hi",
                       "reasoning": {"summary": "auto",
                                     "generate_summary": 42}}),
                "reasoning.generate_summary",
            ),
            (
                json!({"model": "m", "input": [
                    {"type": 42, "role": "user", "content": "hi"}]}),
                "input[0].type",
            ),
            (
                json!({"model": "m", "input": [
                    {"type": "reasoning", "summary": "thinking"},
                    {"type": "message", "role": "user", "content": "hi"}]}),
                "input[0].summary",
            ),
            (
                json!({"model": "m", "input": [
                    {"type": "reasoning",
                     "summary": [{"type": "summary_text", "text": 42}]},
                    {"type": "message", "role": "user", "content": "hi"}]}),
                "input[0].summary[0].text",
            ),
            (
                json!({"model": "m", "input": [
                    {"type": "message", "role": "assistant",
                     "content": [{"type": "refusal", "refusal": 42}]}]}),
                "input[0].content[0].refusal",
            ),
            (
                json!({"model": "m", "input": [
                    {"type": "message", "role": "user",
                     "content": [{"type": "input_image",
                                  "image_url": "data:image/png;base64,AA",
                                  "detail": 42}]}]}),
                "input[0].content[0].detail",
            ),
            (
                json!({"model": "m", "input": [
                    {"type": "message", "role": "user",
                     "content": [{"type": "input_file",
                                  "file_data": "data:text/plain;base64,AA",
                                  "filename": 42}]}]}),
                "input[0].content[0].filename",
            ),
        ] {
            let err = reject(body);
            assert_eq!(err.param.as_deref(), Some(param), "{}", err.message);
        }
    }

    #[test]
    fn instructions_and_string_input_become_system_and_user() {
        let (canonical, ctx) = translate(json!({
            "model": "m", "instructions": "be terse", "input": "hi"
        }));
        assert_eq!(
            canonical["messages"],
            json!([
                {"role": "system", "content": "be terse"},
                {"role": "user", "content": "hi"}
            ])
        );
        assert_eq!(ctx.instructions.as_deref(), Some("be terse"));
        assert!(ctx.response_id.starts_with("resp_"));
    }

    #[test]
    fn empty_nested_text_part_rejected_wave95() {
        // Wave 95 batch C: an empty text part is empty
        // content in part spelling (chat/Anthropic
        // parity), sole or beside a real part, and the
        // error names the entry.
        for (body, param) in [
            (
                json!({"model": "m", "input": [
                    {"type": "message", "role": "user", "content": [
                        {"type": "input_text", "text": ""}]}]}),
                "input[0].content[0].text",
            ),
            (
                json!({"model": "m", "input": [
                    {"type": "message", "role": "user", "content": [
                        {"type": "input_text", "text": "hi"},
                        {"type": "input_text", "text": ""}]}]}),
                "input[0].content[1].text",
            ),
            (
                json!({"model": "m", "input": [
                    {"type": "message", "role": "assistant", "content": [
                        {"type": "output_text", "text": ""}]},
                    {"type": "message", "role": "user", "content": "hi"}]}),
                "input[0].content[0].text",
            ),
            (
                json!({"model": "m", "input": [
                    {"type": "function_call", "call_id": "c1",
                     "name": "f", "arguments": "{}"},
                    {"type": "function_call_output", "call_id": "c1",
                     "output": [{"type": "input_text", "text": "ok"},
                                {"type": "input_text", "text": ""}]}]}),
                "input[1].output[1].text",
            ),
        ] {
            let err = reject(body);
            assert_eq!(err.param.as_deref(), Some(param), "{}", err.message);
            assert!(err.message.contains("must not be empty"), "{}", err.message);
        }
    }

    #[test]
    fn codex_shaped_history_merges_calls_and_wraps_custom() {
        // The Codex turn shape: developer message, user parts,
        // reasoning + custom apply_patch call, its output, then a
        // function call + output. Consecutive calls merge into one
        // assistant message; the custom input wraps as {"input":…}.
        let (canonical, ctx) = translate(json!({
            "model": "m",
            "instructions": "sys",
            "input": [
                {"type": "message", "role": "developer",
                 "content": [{"type": "input_text", "text": "dev"}]},
                {"type": "message", "role": "user",
                 "content": [{"type": "input_text", "text": "patch it"},
                             {"type": "input_image", "image_url": "data:image/png;base64,AA", "detail": "high"}]},
                {"type": "reasoning", "id": "rs_1",
                 "summary": [{"type": "summary_text", "text": "thinking"}],
                 "encrypted_content": "opaque"},
                {"type": "custom_tool_call", "call_id": "call_1",
                 "name": "apply_patch", "input": "*** Begin Patch"},
                {"type": "function_call", "call_id": "call_2",
                 "name": "shell", "arguments": "{\"cmd\":\"ls\"}"},
                {"type": "custom_tool_call_output", "call_id": "call_1",
                 "output": "done"},
                {"type": "function_call_output", "call_id": "call_2",
                 "output": [{"type": "input_text", "text": "file.txt"}]}
            ],
            "tools": [
                {"type": "custom", "name": "apply_patch",
                 "description": "patch",
                 "format": {"type": "grammar", "syntax": "lark",
                            "definition": "start: \"*** Begin Patch\""}},
                {"type": "function", "name": "shell",
                 "parameters": {"type": "object",
                                "properties": {"cmd": {"type": "string"}}},
                 "strict": true}
            ],
            "tool_choice": "auto",
            "parallel_tool_calls": false,
            "reasoning": {"effort": "max", "summary": "auto"},
            "include": ["reasoning.encrypted_content"],
            "store": true,
            "stream": true
        }));
        let messages = canonical["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 6, "{canonical}");
        assert_eq!(messages[1]["role"], "developer");
        assert_eq!(messages[2]["content"][1]["type"], "image_url");
        assert_eq!(messages[2]["content"][1]["image_url"]["detail"], "high");
        // Reasoning + both calls merged into one assistant message.
        assert_eq!(messages[3]["role"], "assistant");
        assert_eq!(messages[3]["reasoning_content"], "thinking");
        let calls = messages[3]["tool_calls"].as_array().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0]["id"], "call_1");
        assert_eq!(
            calls[0]["function"]["arguments"],
            "{\"input\":\"*** Begin Patch\"}"
        );
        assert_eq!(calls[1]["function"]["arguments"], "{\"cmd\":\"ls\"}");
        assert_eq!(messages[4]["role"], "tool");
        assert_eq!(messages[4]["tool_call_id"], "call_1");
        assert_eq!(messages[5]["content"], "file.txt");
        // Tools nested; custom gains the input schema + grammar.
        let tools = canonical["tools"].as_array().unwrap();
        assert_eq!(tools[0]["function"]["name"], "apply_patch");
        assert_eq!(
            tools[0]["function"]["parameters"]["required"],
            json!(["input"])
        );
        assert!(tools[0]["function"]["description"]
            .as_str()
            .unwrap()
            .contains("*** Begin Patch"));
        assert_eq!(tools[1]["function"]["strict"], true);
        assert_eq!(canonical["parallel_tool_calls"], false);
        assert_eq!(canonical["reasoning_effort"], "xhigh");
        assert_eq!(canonical["stream"], true);
        assert!(ctx.summary_requested);
        assert!(ctx.is_custom("apply_patch"));
        // No canonical extensions anywhere.
        assert!(!canonical.to_string().contains("_vibe_"), "{canonical}");
    }

    #[test]
    fn encrypted_only_reasoning_and_assistant_message_merge() {
        let (canonical, ctx) = translate(json!({
            "model": "m",
            "input": [
                {"role": "user", "content": "hi"},
                {"type": "reasoning", "encrypted_content": "opaque", "summary": []},
                {"type": "message", "role": "assistant",
                 "content": [{"type": "output_text", "text": "hello"}]},
                {"type": "function_call", "call_id": "call_9",
                 "name": "f", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "call_9", "output": "ok"}
            ]
        }));
        let messages = canonical["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3, "{canonical}");
        assert_eq!(messages[1]["content"], "hello");
        assert_eq!(messages[1]["tool_calls"][0]["id"], "call_9");
        assert!(messages[1].get("reasoning_content").is_none());
        // Wave 89 batch A: the whole-item drop flags for
        // the dropped-fields signal.
        assert!(ctx.encrypted_reasoning_dropped);
        // Encrypted beside stated summary text: the
        // reasoning survives as text, no flag. Empty
        // encrypted content states nothing to lose.
        for item in [
            json!({"type": "reasoning", "encrypted_content": "opaque",
                   "summary": [{"type": "summary_text", "text": "thinking"}]}),
            json!({"type": "reasoning", "encrypted_content": "",
                   "summary": []}),
            json!({"type": "reasoning", "encrypted_content": null,
                   "summary": []}),
        ] {
            let (_, ctx) = translate(json!({
                "model": "m",
                "input": [{"role": "user", "content": "hi"}, item]
            }));
            assert!(!ctx.encrypted_reasoning_dropped, "{item}");
        }
    }

    #[test]
    fn reasoning_summary_and_content_replay_once_wave86() {
        // Wave 86 batch B: an item stating both summary
        // and content replayed the reasoning twice (the
        // two fields joined). Content wins; each
        // single-field spelling is unchanged.
        let reasoning_of = |item: Value| {
            let (canonical, _) = translate(json!({
                "model": "m",
                "input": [
                    {"role": "user", "content": "hi"},
                    item,
                    {"type": "message", "role": "assistant",
                     "content": [{"type": "output_text", "text": "hello"}]}
                ]
            }));
            canonical["messages"][1]["reasoning_content"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        };
        assert_eq!(
            reasoning_of(json!({"type": "reasoning",
                "summary": [{"type": "summary_text", "text": "digest"}],
                "content": [{"type": "reasoning_text", "text": "full text"}]})),
            "full text"
        );
        assert_eq!(
            reasoning_of(json!({"type": "reasoning",
                "summary": [{"type": "summary_text", "text": "same"}],
                "content": [{"type": "reasoning_text", "text": "same"}]})),
            "same"
        );
        assert_eq!(
            reasoning_of(json!({"type": "reasoning",
                "summary": [{"type": "summary_text", "text": "digest"}]})),
            "digest"
        );
        assert_eq!(
            reasoning_of(json!({"type": "reasoning",
                "content": [{"type": "reasoning_text", "text": "full text"}]})),
            "full text"
        );
    }

    #[test]
    fn file_parts_and_file_id_only_reject() {
        let (canonical, _) = translate(json!({
            "model": "m",
            "input": [{"type": "message", "role": "user", "content": [
                {"type": "input_file", "filename": "a.pdf",
                 "file_data": "data:application/pdf;base64,AA"},
                {"type": "input_file", "file_url": "https://x.test/b.pdf"}
            ]}]
        }));
        let content = &canonical["messages"][0]["content"];
        assert_eq!(content[0]["type"], "file");
        assert_eq!(content[0]["file"]["filename"], "a.pdf");
        assert_eq!(content[1]["file"]["file_data"], "https://x.test/b.pdf");

        let err = reject(json!({
            "model": "m",
            "input": [{"type": "message", "role": "user", "content": [
                {"type": "input_file", "file_id": "file_1"}
            ]}]
        }));
        assert_eq!(err.param.as_deref(), Some("input[0].content[0].file_id"));
        let err = reject(json!({
            "model": "m",
            "input": [{"type": "message", "role": "user", "content": [
                {"type": "input_image", "file_id": "file_1"}
            ]}]
        }));
        assert_eq!(err.param.as_deref(), Some("input[0].content[0].file_id"));
    }

    #[test]
    fn stateful_and_server_features_reject_with_param() {
        for (field, value) in [
            ("previous_response_id", json!("resp_1")),
            ("conversation", json!("conv_1")),
            ("prompt", json!({"id": "pmpt_1"})),
            ("background", json!(true)),
        ] {
            let mut body = json!({"model": "m", "input": "hi"});
            body[field] = value;
            let err = reject(body);
            assert_eq!(err.param.as_deref(), Some(field), "{field}");
        }
        let err = reject(json!({
            "model": "m",
            "input": [{"type": "item_reference", "id": "msg_1"}]
        }));
        assert_eq!(err.param.as_deref(), Some("input[0].type"));
        assert!(err.message.contains("item_reference"), "{err}");
        for kind in ["web_search_call", "file_search_call", "mcp_call", "banana"] {
            let err = reject(json!({
                "model": "m",
                "input": [{"type": kind, "id": "x"}]
            }));
            assert_eq!(err.param.as_deref(), Some("input[0].type"), "{kind}");
            assert!(err.message.contains(kind), "{err}");
        }
        // background: false / store / include / truncation auto pass.
        let (_, ctx) = translate(json!({
            "model": "m", "input": "hi", "background": false,
            "store": true, "include": ["reasoning.encrypted_content"],
            "truncation": "auto"
        }));
        let resp = openai_to_responses_response(&json!({"choices": []}), &ctx);
        assert_eq!(resp["store"], false);
        assert_eq!(resp["truncation"], "disabled");
        assert_eq!(resp["background"], false);
        // Wave 93 batch C pin: the honest echo rides the
        // streaming snapshots too (`response.created`
        // first), not only the JSON response — a client
        // reading the stream must not believe the
        // response was stored or its input truncated.
        let mut state = ResponsesStreamState::new(ctx);
        let frames = openai_chunk_to_responses_events(
            r#"{"choices":[{"delta":{"content":"hi"}}]}"#,
            &mut state,
        );
        let joined = frames.join("");
        assert!(joined.contains("response.created"), "{joined}");
        assert!(joined.contains(r#""store":false"#), "{joined}");
        assert!(joined.contains(r#""truncation":"disabled""#), "{joined}");
        assert!(!joined.contains(r#""store":true"#), "{joined}");
    }

    #[test]
    fn built_in_tools_reject_listing_type() {
        for kind in [
            "web_search",
            "web_search_preview",
            "file_search",
            "code_interpreter",
            "computer_use_preview",
            "image_generation",
            "local_shell",
            "mcp",
        ] {
            let err = reject(json!({
                "model": "m", "input": "hi",
                "tools": [{"type": kind}]
            }));
            assert_eq!(err.param.as_deref(), Some("tools[0].type"), "{kind}");
            assert!(err.message.contains(kind), "{err}");
        }
    }

    #[test]
    fn orphan_tool_output_rejects() {
        let err = reject(json!({
            "model": "m",
            "input": [{"type": "function_call_output",
                       "call_id": "call_nope", "output": "x"}]
        }));
        assert_eq!(err.param.as_deref(), Some("input[0].call_id"));
    }

    #[test]
    fn tool_choice_forms() {
        let tools = json!([
            {"type": "function", "name": "a", "parameters": {"type": "object"}},
            {"type": "custom", "name": "b"}
        ]);
        let (canonical, ctx) = translate(json!({
            "model": "m", "input": "hi", "tools": tools.clone(),
            "tool_choice": {"type": "custom", "name": "b"}
        }));
        assert_eq!(
            canonical["tool_choice"],
            json!({"type": "function", "function": {"name": "b"}})
        );
        assert_eq!(ctx.tool_choice["type"], "custom");

        // allowed_tools filters the canonical list, mode enforced.
        let (canonical, _) = translate(json!({
            "model": "m", "input": "hi", "tools": tools.clone(),
            "tool_choice": {"type": "allowed_tools", "mode": "required",
                            "tools": [{"type": "function", "name": "a"}]}
        }));
        assert_eq!(canonical["tool_choice"], "required");
        let kept = canonical["tools"].as_array().unwrap();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0]["function"]["name"], "a");

        let err = reject(json!({
            "model": "m", "input": "hi", "tools": tools,
            "tool_choice": {"type": "function", "name": "ghost"}
        }));
        assert_eq!(err.param.as_deref(), Some("tool_choice.name"));
        let err = reject(json!({
            "model": "m", "input": "hi", "tool_choice": "sometimes"
        }));
        assert_eq!(err.param.as_deref(), Some("tool_choice"));
    }

    #[test]
    fn reasoning_text_and_sampling_mapping() {
        let (canonical, ctx) = translate(json!({
            "model": "m", "input": "hi",
            "reasoning": {"effort": "high", "summary": "concise"},
            "text": {"format": {"type": "json_schema", "name": "out",
                                "schema": {"type": "object"}, "strict": true},
                     "verbosity": "low"},
            "max_output_tokens": 512,
            "temperature": 0.2, "top_p": 0.9
        }));
        assert_eq!(canonical["reasoning_effort"], "high");
        assert_eq!(canonical["max_tokens"], 512);
        assert_eq!(canonical["verbosity"], "low");
        assert_eq!(canonical["response_format"]["json_schema"]["name"], "out");
        assert_eq!(
            ctx.reasoning,
            json!({"effort": "high", "summary": "concise"})
        );
        assert_eq!(ctx.max_output_tokens, Some(512));

        let err = reject(json!({
            "model": "m", "input": "hi", "reasoning": {"effort": "ludicrous"}
        }));
        assert_eq!(err.param.as_deref(), Some("reasoning.effort"));
        let err = reject(json!({
            "model": "m", "input": "hi", "text": {"verbosity": "chatty"}
        }));
        assert_eq!(err.param.as_deref(), Some("text.verbosity"));
        let err = reject(json!({
            "model": "m", "input": "hi",
            "text": {"format": {"type": "json_schema"}}
        }));
        assert_eq!(err.param.as_deref(), Some("text.format.schema"));
    }

    #[test]
    fn response_shape_completed_with_tools_and_usage() {
        let (_, ctx) = translate(json!({
            "model": "good/m", "instructions": "sys", "input": "hi",
            "tools": [{"type": "custom", "name": "apply_patch"},
                      {"type": "function", "name": "shell"}],
            "reasoning": {"effort": "low", "summary": "auto"}
        }));
        let resp = openai_to_responses_response(
            &json!({
                "id": "chatcmpl-1", "model": "m",
                "choices": [{
                    "message": {
                        "role": "assistant", "content": "",
                        "reasoning_content": "plan",
                        "tool_calls": [
                            {"id": "call_1", "type": "function",
                             "function": {"name": "apply_patch",
                                          "arguments": "{\"input\":\"*** Begin Patch\"}"}},
                            {"id": "call_2", "type": "function",
                             "function": {"name": "shell",
                                          "arguments": "{\"cmd\":\"ls\"}"}}
                        ]
                    },
                    "finish_reason": "tool_calls"
                }],
                "usage": {"prompt_tokens": 10, "completion_tokens": 5,
                          "prompt_tokens_details": {"cached_tokens": 4},
                          "completion_tokens_details": {"reasoning_tokens": 2}}
            }),
            &ctx,
        );
        assert!(resp["id"].as_str().unwrap().starts_with("resp_"));
        assert_eq!(resp["object"], "response");
        assert_eq!(resp["status"], "completed");
        assert_eq!(resp["model"], "good/m");
        assert_eq!(resp["instructions"], "sys");
        assert_eq!(resp["previous_response_id"], Value::Null);
        assert_eq!(resp["error"], Value::Null);
        let output = resp["output"].as_array().unwrap();
        assert_eq!(output.len(), 3, "{resp}");
        assert_eq!(output[0]["type"], "reasoning");
        assert_eq!(output[0]["summary"][0]["text"], "plan");
        // M5 honesty marker: verbatim upstream reasoning,
        // not a Router-produced summary.
        assert_eq!(
            output[0]["x-vibe-reasoning-source"],
            "verbatim_upstream_reasoning"
        );
        assert_eq!(output[1]["type"], "custom_tool_call");
        assert_eq!(output[1]["call_id"], "call_1");
        assert_eq!(output[1]["input"], "*** Begin Patch");
        assert_eq!(output[2]["type"], "function_call");
        assert_eq!(output[2]["arguments"], "{\"cmd\":\"ls\"}");
        assert_eq!(resp["usage"]["input_tokens"], 10);
        assert_eq!(resp["usage"]["input_tokens_details"]["cached_tokens"], 4);
        assert_eq!(resp["usage"]["output_tokens"], 5);
        assert_eq!(
            resp["usage"]["output_tokens_details"]["reasoning_tokens"],
            2
        );
        assert_eq!(resp["usage"]["total_tokens"], 15);
        // Tools echo flat, as sent.
        assert_eq!(resp["tools"][0]["type"], "custom");
    }

    #[test]
    fn response_usage_top_level_cache_write_spelling() {
        // Wave 46 audit: recording accepts a top-level
        // `cache_write_tokens`, but the Responses display
        // translation dropped it (always reported 0).
        let (_, ctx) = translate(json!({"model": "m", "input": "hi"}));
        let resp = openai_to_responses_response(
            &json!({
                "id": "chatcmpl-1", "model": "m",
                "choices": [{"message": {"role": "assistant", "content": "hi"},
                             "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 100, "completion_tokens": 5,
                          "cache_write_tokens": 25}
            }),
            &ctx,
        );
        assert_eq!(
            resp["usage"]["input_tokens_details"]["cache_write_tokens"], 25,
            "{resp}"
        );
    }

    #[test]
    fn wave78_input_output_usage_choice_one_and_item_cap() {
        let (_, ctx) = translate(json!({"model": "m", "input": "hi"}));
        // Non-stream usage in the input/output spelling,
        // Anthropic cache fields beside it: canonical input
        // includes cache (60 + 30 + 10).
        let resp = openai_to_responses_response(
            &json!({
                "choices": [{"message": {"role": "assistant", "content": "hi"},
                             "finish_reason": "stop"}],
                "usage": {"input_tokens": 60, "output_tokens": 5,
                          "cache_read_input_tokens": 30,
                          "cache_creation_input_tokens": 10}
            }),
            &ctx,
        );
        assert_eq!(resp["usage"]["input_tokens"], 100, "{resp}");
        assert_eq!(resp["usage"]["output_tokens"], 5, "{resp}");
        assert_eq!(resp["usage"]["input_tokens_details"]["cached_tokens"], 30);
        assert_eq!(
            resp["usage"]["input_tokens_details"]["cache_write_tokens"],
            10
        );

        // Content only on choice 1 (non-stream).
        let resp = openai_to_responses_response(
            &json!({
                "choices": [
                    {"index": 0, "message": {"role": "assistant", "content": ""},
                     "finish_reason": "stop"},
                    {"index": 1, "message": {"role": "assistant", "content": "second"},
                     "finish_reason": "stop"}
                ],
                "usage": {"prompt_tokens": 3, "completion_tokens": 1}
            }),
            &ctx,
        );
        assert!(resp.to_string().contains("second"), "{resp}");

        // Stream: choice-1 lock + input/output usage capture
        // + `error: false` beside content is success.
        let (_, ctx) = translate(json!({
            "model": "m", "input": "hi", "stream": true
        }));
        let mut state = ResponsesStreamState::new(ctx);
        let mut frames = Vec::new();
        for chunk in [
            r#"{"error":false,"choices":[{"index":0,"delta":{"role":"assistant","content":""}},{"index":1,"delta":{"content":"sec"}}]}"#,
            r#"{"choices":[{"index":1,"delta":{"content":"ond"}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"content":"WRONG"}},{"index":1,"delta":{},"finish_reason":"stop"}],"usage":{"input_tokens":60,"output_tokens":5,"cache_read_input_tokens":30,"cache_creation_input_tokens":10}}"#,
            "[DONE]",
        ] {
            frames.extend(openai_chunk_to_responses_events(chunk, &mut state));
        }
        let joined = frames.join("");
        assert!(joined.contains("sec"), "{joined}");
        assert!(joined.contains("ond"), "{joined}");
        assert!(!joined.contains("WRONG"), "{joined}");
        assert!(joined.contains("response.completed"), "{joined}");
        let events = parse_events(&frames);
        let completed = events.last().unwrap();
        assert_eq!(completed["response"]["usage"]["input_tokens"], 100);
        assert_eq!(completed["response"]["usage"]["output_tokens"], 5);

        // Alternating 1-char reasoning/text deltas mint a
        // new retained item per delta: bounded like tool
        // calls, the stream fails instead of growing items
        // (and quadratic scans) without limit.
        let (_, ctx) = translate(json!({
            "model": "m", "input": "hi", "stream": true,
            "reasoning": {"effort": "low", "summary": "auto"}
        }));
        let mut state = ResponsesStreamState::new(ctx);
        let mut frames = Vec::new();
        for i in 0..600 {
            let chunk = if i % 2 == 0 {
                r#"{"choices":[{"delta":{"reasoning_content":"r"}}]}"#
            } else {
                r#"{"choices":[{"delta":{"content":"t"}}]}"#
            };
            frames.extend(openai_chunk_to_responses_events(chunk, &mut state));
            if state.finished {
                break;
            }
        }
        assert!(
            state.items.len() <= 300,
            "retained items unbounded: {}",
            state.items.len()
        );
        assert!(
            frames.join("").contains("response.failed"),
            "item cap must fail the stream loudly"
        );
    }

    #[test]
    fn response_incomplete_and_unknown_usage_is_null() {
        let (_, ctx) = translate(json!({"model": "m", "input": "hi"}));
        for (finish, reason) in [
            ("length", "max_output_tokens"),
            ("content_filter", "content_filter"),
        ] {
            let resp = openai_to_responses_response(
                &json!({"choices": [{
                    "message": {"role": "assistant", "content": "partial"},
                    "finish_reason": finish
                }]}),
                &ctx,
            );
            assert_eq!(resp["status"], "incomplete", "{finish}");
            assert_eq!(resp["incomplete_details"]["reason"], reason);
            assert_eq!(resp["output"][0]["status"], "incomplete");
            assert_eq!(resp["output"][0]["content"][0]["text"], "partial");
            // No usage stated: null, never fabricated 0/0
            // (wave 80 batch B).
            assert!(resp["usage"].is_null(), "{resp}");
        }
        // Reasoning text without a summary request: no item.
        let resp = openai_to_responses_response(
            &json!({"choices": [{
                "message": {"role": "assistant", "content": "hi",
                            "reasoning_content": "secret"},
                "finish_reason": "stop"
            }]}),
            &ctx,
        );
        assert_eq!(resp["output"].as_array().unwrap().len(), 1);
        assert_eq!(resp["output"][0]["type"], "message");
    }

    #[test]
    fn stop_finish_with_function_call_completes_and_error_fails() {
        // Wave 57 batch B: the Responses surface has no
        // finish-reason label to promote — `stop` and
        // `tool_calls` both complete, and the function_call
        // item is present either way (pinned). Truncation /
        // filter finishes stay incomplete, and an `error`
        // finish must fail the response instead of completing
        // a callable item.
        let (_, ctx) = translate(json!({
            "model": "m", "input": "hi",
            "tools": [{"type": "function", "name": "shell"}]
        }));
        let body = |finish: &str| {
            json!({"choices": [{
                "message": {"role": "assistant", "content": null,
                            "tool_calls": [{"id": "call_1", "type": "function",
                                            "function": {"name": "shell",
                                                         "arguments": "{}"}}]},
                "finish_reason": finish
            }]})
        };
        for finish in ["stop", "tool_calls", "function_call"] {
            let resp = openai_to_responses_response(&body(finish), &ctx);
            assert_eq!(resp["status"], "completed", "{finish}: {resp}");
            assert_eq!(resp["output"][0]["type"], "function_call");
            assert_eq!(resp["output"][0]["status"], "completed");
            assert!(resp["error"].is_null(), "{resp}");
        }
        for (finish, reason) in [
            ("length", "max_output_tokens"),
            ("content_filter", "content_filter"),
        ] {
            let resp = openai_to_responses_response(&body(finish), &ctx);
            assert_eq!(resp["status"], "incomplete", "{finish}: {resp}");
            assert_eq!(resp["incomplete_details"]["reason"], reason);
            assert_eq!(resp["output"][0]["status"], "incomplete");
        }
        let resp = openai_to_responses_response(&body("error"), &ctx);
        assert_eq!(resp["status"], "failed", "{resp}");
        assert!(resp["error"].is_object(), "{resp}");
        assert_eq!(resp["output"][0]["status"], "incomplete", "{resp}");

        // Streaming: stop completes the item; error fails.
        for (finish, terminal, item_status) in [
            ("stop", "response.completed", "completed"),
            ("error", "response.failed", "incomplete"),
        ] {
            let (_, ctx) = translate(json!({
                "model": "m", "input": "hi", "stream": true,
                "tools": [{"type": "function", "name": "shell"}]
            }));
            let mut state = ResponsesStreamState::new(ctx);
            let mut frames = Vec::new();
            for chunk in [
                json!({"choices": [{"delta": {"tool_calls": [
                    {"index": 0, "id": "call_1",
                     "function": {"name": "shell", "arguments": "{}"}}]},
                    "finish_reason": null}]})
                .to_string(),
                json!({"choices": [{"delta": {}, "finish_reason": finish}]}).to_string(),
                "[DONE]".to_string(),
            ] {
                frames.extend(openai_chunk_to_responses_events(&chunk, &mut state));
            }
            let events = parse_events(&frames);
            let last = events.last().expect("terminal event");
            assert_eq!(last["type"], terminal, "{finish}: {events:?}");
            assert_eq!(
                last["response"]["output"][0]["status"], item_status,
                "{finish}: {last}"
            );
        }
    }

    #[test]
    fn padded_finish_labels_do_not_complete() {
        // Wave 72 audit: the non-streaming converter
        // exact-matched finish labels while the streaming
        // converter trims (wave 71), so `" error "` beside a
        // complete call completed as callable and
        // `" length "` hid the truncation.
        let (_, ctx) = translate(json!({
            "model": "m", "input": "hi",
            "tools": [{"type": "function", "name": "shell"}]
        }));
        let body = |finish: &str| {
            json!({"choices": [{
                "message": {"role": "assistant", "content": null,
                            "tool_calls": [{"id": "call_1", "type": "function",
                                            "function": {"name": "shell",
                                                         "arguments": "{}"}}]},
                "finish_reason": finish
            }]})
        };
        let resp = openai_to_responses_response(&body(" error "), &ctx);
        assert_eq!(resp["status"], "failed", "{resp}");
        assert!(resp["error"].is_object(), "{resp}");
        assert_eq!(resp["output"][0]["status"], "incomplete", "{resp}");
        let resp = openai_to_responses_response(&body(" length "), &ctx);
        assert_eq!(resp["status"], "incomplete", "{resp}");
        assert_eq!(
            resp["incomplete_details"]["reason"], "max_output_tokens",
            "{resp}"
        );
        assert_eq!(resp["output"][0]["status"], "incomplete", "{resp}");
    }

    #[test]
    fn finish_locked_stop_is_incomplete_never_completed() {
        // Wave 60 audit: a translator-locked `stop` (Gemini
        // `OTHER` beside a complete call) completed here
        // with a callable function_call item once the
        // generic normalizer stripped the lock. The
        // converter honors the marker itself, JSON and
        // stream, and never emits it.
        let (_, ctx) = translate(json!({
            "model": "m", "input": "hi",
            "tools": [{"type": "function", "name": "shell"}]
        }));
        let resp = openai_to_responses_response(
            &json!({"choices": [{
                "message": {"role": "assistant", "content": null,
                            "tool_calls": [{"id": "call_1", "type": "function",
                                            "function": {"name": "shell",
                                                         "arguments": "{}"}}]},
                "finish_reason": "stop",
                crate::finish::FINISH_LOCKED_MARKER: true
            }]}),
            &ctx,
        );
        assert_eq!(resp["status"], "incomplete", "{resp}");
        assert_eq!(resp["output"][0]["type"], "function_call");
        assert_eq!(resp["output"][0]["status"], "incomplete", "{resp}");
        assert!(
            !resp
                .to_string()
                .contains(crate::finish::FINISH_LOCKED_MARKER),
            "{resp}"
        );

        let (_, ctx) = translate(json!({
            "model": "m", "input": "hi", "stream": true,
            "tools": [{"type": "function", "name": "shell"}]
        }));
        let mut state = ResponsesStreamState::new(ctx);
        let mut frames = Vec::new();
        for chunk in [
            json!({"choices": [{"delta": {"tool_calls": [
                {"index": 0, "id": "call_1",
                 "function": {"name": "shell", "arguments": "{}"}}]},
                "finish_reason": null}]})
            .to_string(),
            json!({"choices": [{"delta": {}, "finish_reason": "stop",
                                crate::finish::FINISH_LOCKED_MARKER: true}]})
            .to_string(),
            "[DONE]".to_string(),
        ] {
            frames.extend(openai_chunk_to_responses_events(&chunk, &mut state));
        }
        let events = parse_events(&frames);
        let last = events.last().expect("terminal event");
        assert_eq!(last["type"], "response.incomplete", "{events:?}");
        assert_eq!(last["response"]["status"], "incomplete", "{last}");
        assert_eq!(
            last["response"]["output"][0]["status"], "incomplete",
            "{last}"
        );
        assert!(
            !frames
                .join("")
                .contains(crate::finish::FINISH_LOCKED_MARKER),
            "{frames:?}"
        );
    }

    fn parse_events(frames: &[String]) -> Vec<Value> {
        frames
            .iter()
            .map(|frame| {
                let data = frame
                    .lines()
                    .find_map(|line| line.strip_prefix("data: "))
                    .expect("data line");
                assert_ne!(data, "[DONE]", "responses streams have no [DONE]");
                serde_json::from_str(data).expect("event json")
            })
            .collect()
    }

    fn event_types(frames: &[String]) -> Vec<String> {
        parse_events(frames)
            .iter()
            .map(|e| e["type"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn stream_golden_sequence_reasoning_text_custom_tool() {
        let (_, ctx) = translate(json!({
            "model": "m", "input": "hi", "stream": true,
            "tools": [{"type": "custom", "name": "apply_patch"}],
            "reasoning": {"effort": "low", "summary": "auto"}
        }));
        let mut state = ResponsesStreamState::new(ctx);
        let mut frames = Vec::new();
        for chunk in [
            r#"{"choices":[{"delta":{"role":"assistant","reasoning_content":"pla"},"finish_reason":null}]}"#,
            r#"{"choices":[{"delta":{"reasoning_content":"n"},"finish_reason":null}]}"#,
            r#"{"choices":[{"delta":{"content":"Patching"},"finish_reason":null}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"apply_patch","arguments":""}}]},"finish_reason":null}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"input\":\"*** Begin"}}]},"finish_reason":null}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":" Patch\"}"}}]},"finish_reason":"tool_calls"}]}"#,
            r#"{"choices":[],"usage":{"prompt_tokens":9,"completion_tokens":4}}"#,
            "[DONE]",
        ] {
            frames.extend(openai_chunk_to_responses_events(chunk, &mut state));
        }
        assert_eq!(
            event_types(&frames),
            vec![
                "response.created",
                "response.in_progress",
                "response.output_item.added",
                "response.reasoning_summary_part.added",
                "response.reasoning_summary_text.delta",
                "response.reasoning_summary_text.delta",
                "response.reasoning_summary_text.done",
                "response.reasoning_summary_part.done",
                "response.output_item.done",
                "response.output_item.added",
                "response.content_part.added",
                "response.output_text.delta",
                "response.output_text.done",
                "response.content_part.done",
                "response.output_item.done",
                "response.output_item.added",
                "response.custom_tool_call_input.delta",
                "response.custom_tool_call_input.done",
                "response.output_item.done",
                "response.completed",
            ]
        );
        let events = parse_events(&frames);
        // Monotonic sequence numbers from 0.
        for (i, event) in events.iter().enumerate() {
            assert_eq!(event["sequence_number"], i, "{event}");
        }
        // Custom input arrives whole, unwrapped, in one delta.
        let delta = events
            .iter()
            .find(|e| e["type"] == "response.custom_tool_call_input.delta")
            .unwrap();
        assert_eq!(delta["delta"], "*** Begin Patch");
        let completed = events.last().unwrap();
        assert_eq!(completed["response"]["status"], "completed");
        assert_eq!(completed["response"]["usage"]["input_tokens"], 9);
        let output = completed["response"]["output"].as_array().unwrap();
        assert_eq!(output.len(), 3);
        assert_eq!(output[0]["summary"][0]["text"], "plan");
        assert_eq!(
            output[0]["x-vibe-reasoning-source"],
            "verbatim_upstream_reasoning"
        );
        // The marker rides the streamed added/done items too.
        for event in &events {
            if event["item"]["type"] == "reasoning" {
                assert_eq!(
                    event["item"]["x-vibe-reasoning-source"], "verbatim_upstream_reasoning",
                    "{event}"
                );
            }
        }
        assert_eq!(output[1]["content"][0]["text"], "Patching");
        assert_eq!(output[2]["type"], "custom_tool_call");
        assert_eq!(output[2]["call_id"], "call_1");
        assert_eq!(output[2]["input"], "*** Begin Patch");
        assert!(state.finished && !state.errored);
    }

    #[test]
    fn stream_function_arguments_and_incomplete_terminal() {
        let (_, ctx) = translate(json!({
            "model": "m", "input": "hi", "stream": true,
            "tools": [{"type": "function", "name": "shell"}]
        }));
        let mut state = ResponsesStreamState::new(ctx);
        let mut frames = Vec::new();
        for chunk in [
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"shell","arguments":"{\"cmd\":"}}]},"finish_reason":null}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"ls\"}"}}]},"finish_reason":"length"}]}"#,
            "[DONE]",
        ] {
            frames.extend(openai_chunk_to_responses_events(chunk, &mut state));
        }
        let types = event_types(&frames);
        assert_eq!(
            types.last().map(String::as_str),
            Some("response.incomplete")
        );
        let events = parse_events(&frames);
        let terminal = events.last().unwrap();
        assert_eq!(
            terminal["response"]["incomplete_details"]["reason"],
            "max_output_tokens"
        );
        assert_eq!(terminal["response"]["output"][0]["status"], "incomplete");
        assert_eq!(
            terminal["response"]["output"][0]["arguments"],
            "{\"cmd\":\"ls\"}"
        );
        // No usage reported: null in the terminal, never
        // fabricated zeros (wave 80 batch B).
        assert!(terminal["response"]["usage"].is_null(), "{terminal}");
    }

    #[test]
    fn stream_early_partial_usage_defers_and_cache_write_carries() {
        // Wave 44 audit B4/B5: streaming cache_write_tokens
        // was always 0 (never captured), and an early partial
        // usage chunk defeated the trailing-usage deferral,
        // so the terminal carried partial figures.
        let (_, ctx) = translate(json!({"model": "m", "input": "hi", "stream": true}));
        let mut state = ResponsesStreamState::new(ctx);
        let mut frames = Vec::new();
        frames.extend(openai_chunk_to_responses_events(
            r#"{"choices":[{"delta":{"content":"hi"},"finish_reason":null}],"usage":{"prompt_tokens":11,"completion_tokens":1}}"#,
            &mut state,
        ));
        let finish = openai_chunk_to_responses_events(
            r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
            &mut state,
        );
        assert!(
            !event_types(&finish)
                .iter()
                .any(|t| t == "response.completed"),
            "early partial usage must not defeat deferral: {finish:?}"
        );
        frames.extend(finish);
        frames.extend(openai_chunk_to_responses_events(
            r#"{"choices":[],"usage":{"prompt_tokens":11,"completion_tokens":7,"prompt_tokens_details":{"cached_tokens":3,"cache_write_tokens":5}}}"#,
            &mut state,
        ));
        frames.extend(openai_chunk_to_responses_events("[DONE]", &mut state));
        let events = parse_events(&frames);
        let terminal = events.last().unwrap();
        assert_eq!(terminal["type"], "response.completed");
        let usage = &terminal["response"]["usage"];
        assert_eq!(usage["input_tokens"], 11, "{usage}");
        assert_eq!(usage["output_tokens"], 7, "final usage: {usage}");
        assert_eq!(usage["input_tokens_details"]["cached_tokens"], 3, "{usage}");
        assert_eq!(
            usage["input_tokens_details"]["cache_write_tokens"], 5,
            "cache write carried through the stream: {usage}"
        );

        // The Anthropic spelling of cache-write carries too.
        let (_, ctx) = translate(json!({"model": "m", "input": "hi", "stream": true}));
        let mut state = ResponsesStreamState::new(ctx);
        let mut frames = Vec::new();
        for chunk in [
            r#"{"choices":[{"delta":{"content":"hi"},"finish_reason":"stop"}]}"#,
            r#"{"choices":[],"usage":{"prompt_tokens":11,"completion_tokens":7,"cache_creation_input_tokens":4}}"#,
            "[DONE]",
        ] {
            frames.extend(openai_chunk_to_responses_events(chunk, &mut state));
        }
        let events = parse_events(&frames);
        assert_eq!(
            events.last().unwrap()["response"]["usage"]["input_tokens_details"]
                ["cache_write_tokens"],
            4
        );
    }

    #[test]
    fn split_terminal_usage_defers_for_missing_side_wave85() {
        // Wave 85 batch A, Responses twin: a one-sided
        // finish usage must defer for the trailing
        // chunk stating the other side.
        let (_, ctx) = translate(json!({"model": "m", "input": "hi", "stream": true}));
        let mut state = ResponsesStreamState::new(ctx);
        let mut frames = Vec::new();
        frames.extend(openai_chunk_to_responses_events(
            r#"{"choices":[{"delta":{"content":"hi"},"finish_reason":null}]}"#,
            &mut state,
        ));
        let finish = openai_chunk_to_responses_events(
            r#"{"choices":[{"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":10}}"#,
            &mut state,
        );
        assert!(
            !event_types(&finish)
                .iter()
                .any(|t| t == "response.completed"),
            "one-sided finish usage must defer: {finish:?}"
        );
        frames.extend(finish);
        frames.extend(openai_chunk_to_responses_events(
            r#"{"choices":[],"usage":{"completion_tokens":5}}"#,
            &mut state,
        ));
        frames.extend(openai_chunk_to_responses_events("[DONE]", &mut state));
        let events = parse_events(&frames);
        let usage = &events.last().unwrap()["response"]["usage"];
        assert_eq!(usage["input_tokens"], 10, "{usage}");
        assert_eq!(usage["output_tokens"], 5, "{usage}");
    }

    #[test]
    fn stream_post_finish_content_frame_ignored_whole() {
        // Wave 79 audit, Responses twin of the Anthropic
        // rule: a post-finish content frame's usage/finish
        // must not become the terminal usage/status.
        let (_, ctx) = translate(json!({"model": "m", "input": "hi", "stream": true}));
        let mut state = ResponsesStreamState::new(ctx);
        let mut frames = Vec::new();
        for chunk in [
            r#"{"choices":[{"delta":{"content":"hi"},"finish_reason":"stop"}]}"#,
            r#"{"choices":[{"delta":{"content":"POST"},"finish_reason":"length"}],"usage":{"prompt_tokens":999,"completion_tokens":999}}"#,
            "[DONE]",
        ] {
            frames.extend(openai_chunk_to_responses_events(chunk, &mut state));
        }
        let joined = frames.join("\n");
        assert!(!joined.contains("POST"), "{joined}");
        assert!(!joined.contains("999"), "{joined}");
        let events = parse_events(&frames);
        assert_eq!(events.last().unwrap()["type"], "response.completed");
    }

    #[test]
    fn stream_error_preserves_numeric_code_and_param() {
        // Wave 81 batch A: a Gemini-shaped numeric code was
        // flattened to the type/server_error string and the
        // stated param dropped on the Responses surface.
        let (_, ctx) = translate(json!({"model": "m", "input": "hi", "stream": true}));
        let mut state = ResponsesStreamState::new(ctx);
        let frames = openai_chunk_to_responses_events(
            r#"{"error":{"message":"quota","code":429,"param":"temperature"}}"#,
            &mut state,
        );
        let events = parse_events(&frames);
        assert_eq!(events[2]["code"], 429, "{events:?}");
        assert_eq!(events[2]["param"], "temperature", "{events:?}");
        assert_eq!(events[3]["response"]["error"]["code"], 429, "{events:?}");
    }

    #[test]
    fn stream_error_and_finish_events() {
        let (_, ctx) = translate(json!({"model": "m", "input": "hi", "stream": true}));
        let mut state = ResponsesStreamState::new(ctx.clone());
        let frames =
            responses_stream_error_events(&mut state, "upstream stream ended without any content");
        assert_eq!(
            event_types(&frames),
            vec![
                "response.created",
                "response.in_progress",
                "error",
                "response.failed"
            ]
        );
        assert!(state.errored && state.finished);
        // Terminal already out: finish is a no-op.
        assert!(responses_stream_finish_events(&mut state).is_empty());

        // In-stream error payload keeps its code.
        let mut state = ResponsesStreamState::new(ctx.clone());
        let frames = openai_chunk_to_responses_events(
            r#"{"error":{"message":"boom","code":"rate_limit"}}"#,
            &mut state,
        );
        let events = parse_events(&frames);
        assert_eq!(events[2]["code"], "rate_limit");
        assert_eq!(events[3]["response"]["error"]["code"], "rate_limit");

        // Channel closed mid-stream without a finish_reason:
        // truncated — response.failed, never response.completed
        // (wave 31 M2).
        let mut state = ResponsesStreamState::new(ctx);
        let mut frames = openai_chunk_to_responses_events(
            r#"{"choices":[{"delta":{"content":"hi"},"finish_reason":null}]}"#,
            &mut state,
        );
        frames.extend(responses_stream_finish_events(&mut state));
        assert_eq!(
            event_types(&frames).last().map(String::as_str),
            Some("response.failed")
        );
        assert!(state.errored && state.finished);
    }

    #[test]
    fn unknown_top_level_fields_and_unsupported_knobs_reject() {
        // Wave 31 M4: unknown top-level fields are a loud 400
        // naming the field, not a silent drop.
        let err = reject(json!({
            "model": "m", "input": "hi", "banana_field": 1
        }));
        assert_eq!(err.param.as_deref(), Some("banana_field"), "{err}");
        assert!(err.message.contains("banana_field"), "{err}");
        // top_logprobs > 0 cannot be honoured: loud, param named.
        let err = reject(json!({
            "model": "m", "input": "hi", "top_logprobs": 5
        }));
        assert_eq!(err.param.as_deref(), Some("top_logprobs"), "{err}");
        // top_logprobs: 0 is the echo default and passes.
        translate(json!({"model": "m", "input": "hi", "top_logprobs": 0}));
        // Unsupported include values reject; the Codex-shaped
        // reasoning.encrypted_content is handled (null, below).
        let err = reject(json!({
            "model": "m", "input": "hi",
            "include": ["file_search_call.results"]
        }));
        assert_eq!(err.param.as_deref(), Some("include"), "{err}");
        let (_, ctx) = translate(json!({
            "model": "m", "input": "hi",
            "reasoning": {"summary": "auto"},
            "include": ["reasoning.encrypted_content"]
        }));
        let resp = openai_to_responses_response(
            &json!({"choices": [{"message": {
                "role": "assistant", "content": "go",
                "reasoning_content": "plan"}, "finish_reason": "stop"}]}),
            &ctx,
        );
        assert_eq!(resp["output"][0]["type"], "reasoning", "{resp}");
        assert!(
            resp["output"][0]
                .get("encrypted_content")
                .is_some_and(Value::is_null),
            "requested encrypted_content surfaces as null, not dropped: {resp}"
        );
    }

    #[test]
    fn codex_client_metadata_accepted_stripped_not_echoed() {
        // Wave 79 audit: Codex sends top-level
        // `client_metadata` (client bookkeeping) on every
        // /v1/responses request; the allowlist rejected it
        // 400, so Codex could not work at all. Accept an
        // object of strings (or null), strip it (never
        // forwarded upstream, never echoed), and keep a
        // loud param-named 400 for a wrong shape.
        let (canonical, ctx) = translate(json!({
            "model": "m", "input": "hi",
            "client_metadata": {"session_id": "s-1", "turn_id": "t-1"}
        }));
        assert!(canonical.get("client_metadata").is_none(), "{canonical}");
        assert!(!canonical.to_string().contains("s-1"), "{canonical}");
        let resp = openai_to_responses_response(
            &json!({"choices": [{"message": {"role": "assistant", "content": "go"},
                                  "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 3, "completion_tokens": 2}}),
            &ctx,
        );
        assert!(resp.get("client_metadata").is_none(), "{resp}");
        assert!(!resp.to_string().contains("s-1"), "{resp}");
        // Null and empty object state nothing and pass.
        translate(json!({"model": "m", "input": "hi", "client_metadata": null}));
        translate(json!({"model": "m", "input": "hi", "client_metadata": {}}));
        for bad in [json!("s-1"), json!(["s-1"]), json!(42), json!({"n": 42})] {
            let err = reject(json!({
                "model": "m", "input": "hi", "client_metadata": bad
            }));
            assert_eq!(err.param.as_deref(), Some("client_metadata"), "{err}");
            assert!(err.message.contains("client_metadata"), "{err}");
        }
    }

    #[test]
    fn usage_total_saturates_instead_of_overflowing() {
        // Wave 31 L4; wave 83 batch D: an absurd bill is
        // stripped whole (usage null, booking unpriced)
        // instead of saturating into a stated total.
        let (_, ctx) = translate(json!({"model": "m", "input": "hi"}));
        let resp = openai_to_responses_response(
            &json!({"choices": [{"message": {"role": "assistant", "content": "x"},
                                  "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": u64::MAX, "completion_tokens": 5}}),
            &ctx,
        );
        assert_eq!(resp["usage"], Value::Null, "{resp}");
    }

    #[test]
    fn response_replays_as_stream_events() {
        let (_, ctx) = translate(json!({
            "model": "m", "input": "hi",
            "tools": [{"type": "custom", "name": "apply_patch"}],
            "reasoning": {"summary": "auto"}
        }));
        let resp = openai_to_responses_response(
            &json!({"choices": [{
                "message": {"role": "assistant", "content": "go",
                            "reasoning_content": "plan",
                            "tool_calls": [{"id": "call_1", "type": "function",
                                "function": {"name": "apply_patch",
                                             "arguments": "{\"input\":\"P\"}"}}]},
                "finish_reason": "tool_calls"
            }], "usage": {"prompt_tokens": 3, "completion_tokens": 2}}),
            &ctx,
        );
        let frames = responses_response_to_stream_events(&resp);
        let types = event_types(&frames);
        assert_eq!(types.first().map(String::as_str), Some("response.created"));
        assert_eq!(types.last().map(String::as_str), Some("response.completed"));
        assert!(types.contains(&"response.custom_tool_call_input.delta".to_string()));
        let events = parse_events(&frames);
        for (i, event) in events.iter().enumerate() {
            assert_eq!(event["sequence_number"], i);
        }
        assert_eq!(events.last().unwrap()["response"], resp);
    }
    #[test]
    fn function_call_arguments_scalar_array_bool_are_loud() {
        // Wave 77 batch A: a non-string non-object
        // `arguments` was stringified into a fabricated
        // callable argument string. String and object
        // (tolerated by design) stay accepted.
        for arguments in [json!(42), json!([1]), json!(true)] {
            let err = reject(json!({"model": "m", "input": [
                {"type": "function_call", "call_id": "c1", "name": "f",
                 "arguments": arguments}]}));
            assert_eq!(
                err.param.as_deref(),
                Some("input[0].arguments"),
                "{}",
                err.message
            );
        }
        for arguments in [json!("{\"x\":1}"), json!({"x": 1}), Value::Null] {
            let (canonical, _) = translate(json!({"model": "m", "input": [
                {"type": "function_call", "call_id": "c1", "name": "f",
                 "arguments": arguments}]}));
            let rendered = &canonical["messages"][0]["tool_calls"][0]["function"]["arguments"];
            assert!(rendered.is_string(), "{canonical}");
        }
    }

    #[test]
    fn unknown_nested_reasoning_text_keys_are_loud() {
        // Wave 77 batch B: unknown keys inside `reasoning`
        // / `text` / `text.format` were silently dropped
        // (and the format echoed whole, claiming a
        // constraint nothing applied). Each is a loud
        // error naming its param; `reasoning.context`, a
        // real field this surface cannot honour, refuses
        // by name instead of dropping.
        for (body, param) in [
            (
                json!({"model": "m", "input": "hi",
                       "reasoning": {"effort": "low", "bogus": 1}}),
                "reasoning.bogus",
            ),
            (
                json!({"model": "m", "input": "hi",
                       "reasoning": {"context": "all_turns"}}),
                "reasoning.context",
            ),
            (
                json!({"model": "m", "input": "hi",
                       "text": {"verbosity": "low", "bogus": 1}}),
                "text.bogus",
            ),
            (
                json!({"model": "m", "input": "hi",
                       "text": {"format": {"type": "text",
                                           "schema": {"type": "object"}}}}),
                "text.format.schema",
            ),
            (
                json!({"model": "m", "input": "hi",
                       "text": {"format": {"type": "text", "strict": true}}}),
                "text.format.strict",
            ),
            (
                json!({"model": "m", "input": "hi",
                       "text": {"format": {"type": "json_object",
                                           "name": "out"}}}),
                "text.format.name",
            ),
            (
                json!({"model": "m", "input": "hi",
                       "text": {"format": {"type": "json_schema",
                                           "name": "out",
                                           "schema": {"type": "object"},
                                           "bogus": 1}}}),
                "text.format.bogus",
            ),
        ] {
            let err = reject(body);
            assert_eq!(err.param.as_deref(), Some(param), "{}", err.message);
        }
        // The known shapes still translate, and the echo
        // states only what was applied.
        let (canonical, ctx) = translate(json!({
            "model": "m", "input": "hi",
            "reasoning": {"effort": "low", "summary": "auto"},
            "text": {"format": {"type": "json_schema", "name": "out",
                                "schema": {"type": "object"},
                                "strict": true, "description": "d"},
                     "verbosity": "high"}
        }));
        assert_eq!(ctx.text["format"]["type"], "json_schema");
        assert_eq!(canonical["response_format"]["json_schema"]["strict"], true);
        let (_, ctx) = translate(json!({
            "model": "m", "input": "hi",
            "text": {"format": {"type": "json_object"}}
        }));
        assert_eq!(ctx.text["format"], json!({"type": "json_object"}));
    }

    #[test]
    fn zero_message_canonical_bodies_are_loud() {
        // Wave 77 batch B: instructions-only, an
        // encrypted-reasoning-only history, `input: ""`,
        // and a role with no content all routed a
        // canonical body with no user/assistant/tool
        // message. Each is the loud 400 `input: []`
        // already gave.
        for body in [
            json!({"model": "m", "instructions": "be terse"}),
            json!({"model": "m", "instructions": "be terse", "input": ""}),
            json!({"model": "m", "input": ""}),
            json!({"model": "m", "input": [
                {"type": "reasoning", "encrypted_content": "opaque",
                 "summary": []}]}),
            json!({"model": "m", "instructions": "be terse", "input": [
                {"type": "reasoning", "encrypted_content": "opaque"}]}),
            json!({"model": "m", "input": [{"role": "user"}]}),
            json!({"model": "m", "input": [
                {"type": "message", "role": "system", "content": "sys"}]}),
        ] {
            let err = reject(body.clone());
            assert_eq!(
                err.param.as_deref(),
                Some("input"),
                "{body}: {}",
                err.message
            );
        }
        // A real message beside the empty carriers still
        // translates (the encrypted-only item drops whole,
        // as before).
        let (canonical, _) = translate(json!({
            "model": "m", "instructions": "be terse",
            "input": [
                {"type": "reasoning", "encrypted_content": "opaque"},
                {"role": "user", "content": "hi"}
            ]
        }));
        assert_eq!(canonical["messages"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn duplicate_and_wrong_typed_call_ids_are_loud() {
        // Wave 77 batch B: a duplicate `call_id` in the
        // history merged two calls under one id, and a
        // wrong-typed `call_id` beside a valid `id`
        // silently fell back to the id.
        let err = reject(json!({"model": "m", "input": [
            {"type": "function_call", "call_id": "call_1",
             "name": "f", "arguments": "{}"},
            {"type": "function_call", "call_id": "call_1",
             "name": "g", "arguments": "{}"},
            {"role": "user", "content": "hi"}
        ]}));
        assert_eq!(
            err.param.as_deref(),
            Some("input[1].call_id"),
            "{}",
            err.message
        );
        assert!(err.message.contains("duplicate"), "{}", err.message);

        let err = reject(json!({"model": "m", "input": [
            {"type": "function_call", "call_id": "call_1",
             "name": "f", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "call_1",
             "output": "one"},
            {"type": "function_call_output", "call_id": "call_1",
             "output": "two"},
            {"role": "user", "content": "hi"}
        ]}));
        assert_eq!(
            err.param.as_deref(),
            Some("input[2].call_id"),
            "{}",
            err.message
        );

        for bad_call in [
            json!({"type": "function_call", "call_id": 42, "id": "call_1",
                   "name": "f", "arguments": "{}"}),
            json!({"type": "custom_tool_call", "call_id": 42, "id": "call_1",
                   "name": "f", "input": "x"}),
            json!({"type": "function_call", "call_id": "", "id": "call_1",
                   "name": "f", "arguments": "{}"}),
        ] {
            let err = reject(json!({"model": "m", "input": [
                bad_call,
                {"role": "user", "content": "hi"}
            ]}));
            assert_eq!(
                err.param.as_deref(),
                Some("input[0].call_id"),
                "{}",
                err.message
            );
        }
        // The id-only spelling still works.
        let (canonical, _) = translate(json!({"model": "m", "input": [
            {"type": "function_call", "id": "call_1",
             "name": "f", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "call_1",
             "output": "ok"},
            {"role": "user", "content": "hi"}
        ]}));
        assert_eq!(canonical["messages"][0]["tool_calls"][0]["id"], "call_1");
    }

    #[test]
    fn unknown_field_echo_is_capped() {
        // Wave 77 batch B: an unknown top-level field was
        // echoed whole in both the message and the param.
        let long_field = "f".repeat(500);
        let mut body = json!({"model": "m", "input": "hi"});
        body[&long_field] = json!(1);
        let err = reject(body);
        assert!(err.message.contains('…'), "{}", err.message);
        assert!(
            err.message.chars().count() < 300,
            "bounded message: {} chars",
            err.message.chars().count()
        );
        let param = err.param.expect("param names the field");
        assert!(param.contains('…'), "{param}");
        assert!(param.chars().count() <= 65, "bounded param: {param}");
    }

    fn namespace_body() -> Value {
        json!({
            "model": "m",
            "input": [
                {"role": "user", "content": "spawn one"},
                {"type": "function_call", "call_id": "call_0",
                 "name": "spawn_agent", "namespace": "multi_agent_v1",
                 "arguments": "{\"task\":\"old\"}"},
                {"type": "function_call_output", "call_id": "call_0",
                 "output": "done"},
                {"role": "user", "content": "again"}
            ],
            "tools": [
                {"type": "function", "name": "shell",
                 "parameters": {"type": "object", "properties": {}}},
                {"type": "namespace", "name": "multi_agent_v1",
                 "description": "Agent tools",
                 "tools": [
                    {"type": "function", "name": "spawn_agent",
                     "description": "Spawn",
                     "parameters": {"type": "object",
                        "properties": {"task": {"type": "string"}},
                        "required": ["task"]},
                     "strict": true},
                    {"type": "function", "name": "shell",
                     "description": "Namespaced shell",
                     "parameters": {"type": "object", "properties": {}}}
                 ]},
                {"type": "namespace", "name": "multi_agent",
                 "description": "Other",
                 "tools": [
                    {"type": "function", "name": "v1__spawn_agent",
                     "parameters": {"type": "object", "properties": {}}}
                 ]}
            ]
        })
    }

    #[test]
    fn namespace_tools_flatten_round_trip_and_stream() {
        // Wave 79 batch B (Codex blocker): Codex declares
        // namespace tools; rejecting the type made Codex
        // unusable. Inner functions flatten to distinct
        // canonical names, history maps back to the same
        // encoded name, and JSON + streaming answers
        // restore the original name + namespace.
        let (canonical, ctx) = translate(namespace_body());
        let tools = canonical["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 4, "{canonical}");
        let names: Vec<&str> = tools
            .iter()
            .map(|t| t["function"]["name"].as_str().unwrap())
            .collect();
        assert_eq!(names[0], "shell");
        let encoded = names[1];
        assert_ne!(encoded, "spawn_agent");
        assert_eq!(
            names.iter().collect::<HashSet<_>>().len(),
            4,
            "collision-safe names: {names:?}"
        );
        for name in &names {
            assert!(name.len() <= 64, "{name}");
            assert!(
                name.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')),
                "{name}"
            );
        }
        assert_eq!(tools[1]["function"]["strict"], true);
        assert!(tools[1]["function"]["description"]
            .as_str()
            .unwrap()
            .contains("Agent tools"));
        assert!(tools[1]["function"]["description"]
            .as_str()
            .unwrap()
            .contains("Spawn"));
        // History function_call carrying namespace maps to
        // the declared encoded canonical name.
        let history = canonical["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|m| m.get("tool_calls"))
            .unwrap();
        assert_eq!(history[0]["function"]["name"], encoded);
        // Original tools echo verbatim, namespace included.
        assert_eq!(ctx.tools[1]["type"], "namespace");

        // JSON answer restores name + namespace.
        let resp = openai_to_responses_response(
            &json!({"choices": [{
                "message": {"role": "assistant", "content": "",
                    "tool_calls": [{"id": "call_1", "type": "function",
                        "function": {"name": encoded,
                                     "arguments": "{\"task\":\"x\"}"}}]},
                "finish_reason": "tool_calls"}],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1}}),
            &ctx,
        );
        let item = &resp["output"][0];
        assert_eq!(item["type"], "function_call", "{resp}");
        assert_eq!(item["name"], "spawn_agent");
        assert_eq!(item["namespace"], "multi_agent_v1");
        assert_eq!(item["arguments"], "{\"task\":\"x\"}");
        // Replay as stream keeps name + namespace.
        let replay = parse_events(&responses_response_to_stream_events(&resp));
        let added = replay
            .iter()
            .find(|e| e["type"] == "response.output_item.added")
            .unwrap();
        assert_eq!(added["item"]["name"], "spawn_agent");
        assert_eq!(added["item"]["namespace"], "multi_agent_v1");

        // Live stream: added/done items and argument
        // delta/done carry the original identity, never
        // the encoded canonical name.
        let mut state = ResponsesStreamState::new(ctx);
        let mut frames = Vec::new();
        for chunk in [
            format!(
                "{{\"choices\":[{{\"delta\":{{\"tool_calls\":[{{\"index\":0,\"id\":\"call_2\",\"function\":{{\"name\":\"{encoded}\",\"arguments\":\"{{\\\"task\\\":\"}}}}]}},\"finish_reason\":null}}]}}"
            ),
            "{\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"y\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}"
                .to_string(),
            "[DONE]".to_string(),
        ] {
            frames.extend(openai_chunk_to_responses_events(&chunk, &mut state));
        }
        let events = parse_events(&frames);
        for event in &events {
            assert!(
                !event.to_string().contains(encoded),
                "encoded name leaked: {event}"
            );
        }
        let added = events
            .iter()
            .find(|e| e["type"] == "response.output_item.added")
            .unwrap();
        assert_eq!(added["item"]["name"], "spawn_agent");
        assert_eq!(added["item"]["namespace"], "multi_agent_v1");
        for kind in [
            "response.function_call_arguments.delta",
            "response.function_call_arguments.done",
        ] {
            let event = events.iter().find(|e| e["type"] == kind).unwrap();
            assert_eq!(event["name"], "spawn_agent", "{event}");
            assert_eq!(event["namespace"], "multi_agent_v1", "{event}");
        }
        let done = events
            .iter()
            .find(|e| e["type"] == "response.output_item.done")
            .unwrap();
        assert_eq!(done["item"]["name"], "spawn_agent");
        assert_eq!(done["item"]["namespace"], "multi_agent_v1");
        let completed = events.last().unwrap();
        assert_eq!(completed["response"]["output"][0]["name"], "spawn_agent");
        assert_eq!(
            completed["response"]["output"][0]["namespace"],
            "multi_agent_v1"
        );
    }

    #[test]
    fn namespace_tool_choice_and_wrong_shapes_are_loud() {
        // tool_choice naming an inner tool (with its
        // namespace), a whole namespace, and allowed_tools
        // entries all land on the encoded canonical names.
        let mut body = namespace_body();
        body["tool_choice"] = json!({"type": "function",
            "name": "spawn_agent", "namespace": "multi_agent_v1"});
        let (canonical, _) = translate(body.clone());
        let encoded = canonical["tools"][1]["function"]["name"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(
            canonical["tool_choice"]["function"]["name"], encoded,
            "{canonical}"
        );

        body["tool_choice"] = json!({"type": "namespace", "name": "multi_agent_v1"});
        let (canonical, _) = translate(body.clone());
        let names: Vec<&str> = canonical["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["function"]["name"].as_str().unwrap())
            .collect();
        assert_eq!(names.len(), 2, "namespace choice filters: {canonical}");
        assert!(names.contains(&encoded.as_str()));
        assert_eq!(canonical["tool_choice"], "required");

        body["tool_choice"] = json!({"type": "allowed_tools", "mode": "auto",
            "tools": [{"type": "function", "name": "spawn_agent",
                       "namespace": "multi_agent_v1"},
                      {"type": "function", "name": "shell"}]});
        let (canonical, _) = translate(body.clone());
        assert_eq!(canonical["tools"].as_array().unwrap().len(), 2);

        body["tool_choice"] = json!({"type": "function",
            "name": "nope", "namespace": "multi_agent_v1"});
        let err = reject(body.clone());
        assert_eq!(err.param.as_deref(), Some("tool_choice.name"));
        body["tool_choice"] = json!({"type": "namespace", "name": "nope"});
        let err = reject(body);
        assert_eq!(err.param.as_deref(), Some("tool_choice.name"));

        for (tools, param) in [
            (
                json!([{"type": "namespace", "name": "ns"}]),
                "tools[0].tools",
            ),
            (
                json!([{"type": "namespace", "name": "ns", "tools": []}]),
                "tools[0].tools",
            ),
            (
                json!([{"type": "namespace", "name": "ns",
                        "tools": [{"type": "custom", "name": "x"}]}]),
                "tools[0].tools[0].type",
            ),
            (
                json!([{"type": "namespace", "tools": [
                    {"type": "function", "name": "x"}]}]),
                "tools[0].name",
            ),
            (
                json!([{"type": "namespace", "name": "ns",
                        "tools": [{"type": "function"}]}]),
                "tools[0].tools[0].name",
            ),
            // Duplicate inner tool in one namespace.
            (
                json!([{"type": "namespace", "name": "ns", "tools": [
                    {"type": "function", "name": "x"},
                    {"type": "function", "name": "x"}]}]),
                "tools[0].tools[1].name",
            ),
        ] {
            let err = reject(json!({"model": "m", "input": "hi", "tools": tools}));
            assert_eq!(err.param.as_deref(), Some(param), "{}", err.message);
        }
        // Wrong-typed namespace in history is loud.
        let err = reject(json!({"model": "m", "input": [
            {"type": "function_call", "call_id": "c1", "name": "x",
             "namespace": 42, "arguments": "{}"},
            {"type": "function_call_output", "call_id": "c1", "output": "ok"},
            {"role": "user", "content": "hi"}
        ]}));
        assert_eq!(err.param.as_deref(), Some("input[0].namespace"));
        // A namespace on a custom call is a wrong shape.
        let err = reject(json!({"model": "m", "input": [
            {"type": "custom_tool_call", "call_id": "c1", "name": "x",
             "namespace": "ns", "input": "hi"},
            {"type": "custom_tool_call_output", "call_id": "c1", "output": "ok"},
            {"role": "user", "content": "hi"}
        ]}));
        assert_eq!(err.param.as_deref(), Some("input[0].namespace"));
    }

    #[test]
    fn wave80_usage_unknown_sides_and_tool_keys_and_custom_input() {
        // Wave 80 batch B: absent/partial usage fabricated
        // reported zeros; unknown tool/tool_choice keys
        // vanished then echoed as honoured; a wrong-typed
        // custom_tool_call.input was stringified.
        let (_, ctx) = translate(json!({"model": "m", "input": "hi"}));
        let resp = |usage: Value| {
            let mut body = json!({"choices": [{
                "message": {"role": "assistant", "content": "hi"},
                "finish_reason": "stop"
            }]});
            if !usage.is_null() {
                body["usage"] = usage;
            }
            openai_to_responses_response(&body, &ctx)
        };
        // No usage stated: null, like the stream snapshots.
        assert!(resp(Value::Null)["usage"].is_null());
        assert!(resp(json!({}))["usage"].is_null());
        // Partial: only the known side, no fabricated zero,
        // no total from one side.
        let partial = resp(json!({"prompt_tokens": 10}));
        assert_eq!(partial["usage"]["input_tokens"], 10, "{partial}");
        assert!(partial["usage"].get("output_tokens").is_none(), "{partial}");
        assert!(partial["usage"].get("total_tokens").is_none(), "{partial}");
        let partial = resp(json!({"completion_tokens": 5}));
        assert_eq!(partial["usage"]["output_tokens"], 5, "{partial}");
        assert!(partial["usage"].get("input_tokens").is_none(), "{partial}");
        // Stated zeros stay reported zeros.
        let zero = resp(json!({"prompt_tokens": 0, "completion_tokens": 0}));
        assert_eq!(zero["usage"]["input_tokens"], 0, "{zero}");
        assert_eq!(zero["usage"]["total_tokens"], 0, "{zero}");

        // Stream terminal with no usage: null, not 0/0.
        let (_, ctx) = translate(json!({"model": "m", "input": "hi", "stream": true}));
        let mut state = ResponsesStreamState::new(ctx);
        let mut frames = Vec::new();
        for chunk in [
            r#"{"choices":[{"delta":{"content":"hi"},"finish_reason":"stop"}]}"#,
            "[DONE]",
        ] {
            frames.extend(openai_chunk_to_responses_events(chunk, &mut state));
        }
        let events = parse_events(&frames);
        assert!(
            events.last().unwrap()["response"]["usage"].is_null(),
            "{events:?}"
        );

        // Unknown keys on every tool spelling + tool_choice.
        for (body, param) in [
            (
                json!({"model": "m", "input": "hi", "tools": [
                    {"type": "function", "name": "f", "defer_loading": true}]}),
                "tools[0].defer_loading",
            ),
            (
                json!({"model": "m", "input": "hi", "tools": [
                    {"type": "custom", "name": "f", "defer_loading": true}]}),
                "tools[0].defer_loading",
            ),
            (
                json!({"model": "m", "input": "hi", "tools": [
                    {"type": "namespace", "name": "ns", "tools": [
                        {"type": "function", "name": "f",
                         "defer_loading": true}]}]}),
                "tools[0].tools[0].defer_loading",
            ),
            (
                json!({"model": "m", "input": "hi", "tools": [
                    {"type": "namespace", "name": "ns", "defer_loading": true,
                     "tools": [{"type": "function", "name": "f"}]}]}),
                "tools[0].defer_loading",
            ),
            (
                json!({"model": "m", "input": "hi",
                       "tools": [{"type": "function", "name": "f"}],
                       "tool_choice": {"type": "function", "name": "f",
                                       "defer_loading": true}}),
                "tool_choice.defer_loading",
            ),
            (
                json!({"model": "m", "input": "hi",
                       "tools": [{"type": "function", "name": "f"}],
                       "tool_choice": {"type": "allowed_tools", "mode": "auto",
                                       "tools": [{"type": "function",
                                                  "name": "f", "bogus": 1}]}}),
                "tool_choice.tools[0].bogus",
            ),
            (
                json!({"model": "m", "input": "hi",
                       "tools": [{"type": "function", "name": "f"}],
                       "tool_choice": {"type": "allowed_tools", "mode": "auto",
                                       "bogus": 1,
                                       "tools": [{"type": "function",
                                                  "name": "f"}]}}),
                "tool_choice.bogus",
            ),
        ] {
            let err = reject(body);
            assert_eq!(err.param.as_deref(), Some(param), "{}", err.message);
        }
        // Null spells unset, as elsewhere on this surface.
        translate(json!({"model": "m", "input": "hi", "tools": [
            {"type": "function", "name": "f", "defer_loading": null}]}));

        // Wrong-typed custom input is loud, never stringified.
        for input in [json!(42), json!(true), json!(["x"]), json!({"x": 1})] {
            let err = reject(json!({"model": "m", "input": [
                {"type": "custom_tool_call", "call_id": "c1", "name": "f",
                 "input": input},
                {"type": "custom_tool_call_output", "call_id": "c1",
                 "output": "ok"},
                {"role": "user", "content": "hi"}
            ]}));
            assert_eq!(
                err.param.as_deref(),
                Some("input[0].input"),
                "{}",
                err.message
            );
            assert!(err.message.contains("must be a string"), "{}", err.message);
        }
    }

    #[test]
    fn dual_spelling_conflicts_are_loud_wave84() {
        // Wave 84 batch A: input_file file_data+file_url
        // and input_image image_url+file_id silently picked
        // one spelling. Both stated and different is a loud
        // error naming the param; equal or empty sides pass.
        let err = reject(json!({"model": "m", "input": [
            {"role": "user", "content": [
                {"type": "input_file",
                 "file_data": "data:text/plain;base64,AA",
                 "file_url": "https://x.test/f.txt"}]}]}));
        assert_eq!(
            err.param.as_deref(),
            Some("input[0].content[0].file_url"),
            "{}",
            err.message
        );
        let err = reject(json!({"model": "m", "input": [
            {"role": "user", "content": [
                {"type": "input_image",
                 "image_url": "https://x.test/i.png",
                 "file_id": "file_1"}]}]}));
        assert_eq!(
            err.param.as_deref(),
            Some("input[0].content[0].file_id"),
            "{}",
            err.message
        );
        // Equal spellings and an empty side state one value.
        for part in [
            json!({"type": "input_file",
                   "file_data": "https://x.test/f.txt",
                   "file_url": "https://x.test/f.txt"}),
            json!({"type": "input_file",
                   "file_data": "data:text/plain;base64,AA",
                   "file_url": ""}),
            json!({"type": "input_image",
                   "image_url": "file_1", "file_id": "file_1"}),
            json!({"type": "input_image",
                   "image_url": "https://x.test/i.png", "file_id": ""}),
        ] {
            let (out, _) = translate(json!({"model": "m", "input": [
                {"role": "user", "content": [part]}]}));
            assert!(out["messages"].is_array(), "{out}");
        }
    }
    #[test]
    fn input_item_and_part_extras_are_loud_wave84() {
        // Wave 84 batch D: unknown extra keys on input
        // items and content parts were silently dropped
        // at ingress (tools/reasoning/text already
        // reject loudly). Echo fields a replayed item
        // carries (id, status, phase) drop by design and
        // pass; content-bearing extras (annotations,
        // logprobs) are loud when they state anything.
        for (body, param) in [
            // Message item extra.
            (
                json!({"model": "m", "input": [
                    {"type": "message", "role": "user",
                     "content": "hi", "vendor_item": 1}]}),
                "input[0].vendor_item",
            ),
            // Easy-input message extra.
            (
                json!({"model": "m", "input": [
                    {"role": "user", "content": "hi",
                     "name": "alice"}]}),
                "input[0].name",
            ),
            // Part extra.
            (
                json!({"model": "m", "input": [
                    {"role": "user", "content": [
                        {"type": "input_text", "text": "hi",
                         "vendor_part": 1}]}]}),
                "input[0].content[0].vendor_part",
            ),
            // Non-empty annotations are content, not echo.
            (
                json!({"model": "m", "input": [
                    {"type": "message", "role": "assistant",
                     "content": [
                         {"type": "output_text", "text": "hi",
                          "annotations": [{"type": "url_citation",
                                           "url": "https://x.test"}]}]},
                    {"role": "user", "content": "next"}]}),
                "input[0].content[0].annotations",
            ),
            // Reasoning item + summary part extras.
            (
                json!({"model": "m", "input": [
                    {"type": "reasoning", "vendor_item": 1,
                     "summary": [{"type": "summary_text",
                                  "text": "thought"}]},
                    {"role": "user", "content": "hi"}]}),
                "input[0].vendor_item",
            ),
            (
                json!({"model": "m", "input": [
                    {"type": "reasoning",
                     "summary": [{"type": "summary_text",
                                  "text": "thought",
                                  "vendor_part": 1}]},
                    {"role": "user", "content": "hi"}]}),
                "input[0].summary[0].vendor_part",
            ),
            // Call / output item extras.
            (
                json!({"model": "m", "input": [
                    {"type": "function_call", "call_id": "c1",
                     "name": "f", "arguments": "{}",
                     "vendor_item": 1},
                    {"type": "function_call_output",
                     "call_id": "c1", "output": "ok"},
                    {"role": "user", "content": "hi"}]}),
                "input[0].vendor_item",
            ),
            (
                json!({"model": "m", "input": [
                    {"type": "function_call", "call_id": "c1",
                     "name": "f", "arguments": "{}"},
                    {"type": "function_call_output",
                     "call_id": "c1", "output": "ok",
                     "name": "f"},
                    {"role": "user", "content": "hi"}]}),
                "input[1].name",
            ),
            // Tool-output part extra.
            (
                json!({"model": "m", "input": [
                    {"type": "function_call", "call_id": "c1",
                     "name": "f", "arguments": "{}"},
                    {"type": "function_call_output",
                     "call_id": "c1",
                     "output": [{"type": "input_text",
                                 "text": "ok",
                                 "vendor_part": 1}]},
                    {"role": "user", "content": "hi"}]}),
                "input[1].output[0].vendor_part",
            ),
        ] {
            let err = reject(body);
            assert_eq!(err.param.as_deref(), Some(param), "{}", err.message);
        }

        // Echo fields and empty content-bearing spellings
        // pass: a replayed history item as the API
        // emitted it.
        let (out, _) = translate(json!({"model": "m", "input": [
            {"type": "reasoning", "id": "rs_1",
             "status": "completed",
             "summary": [{"type": "summary_text",
                          "text": "thought"}]},
            {"type": "message", "id": "msg_1",
             "status": "completed", "phase": "commentary",
             "role": "assistant",
             "content": [{"type": "output_text", "text": "hi",
                          "annotations": [], "logprobs": []}]},
            {"type": "function_call", "id": "fc_1",
             "status": "completed", "call_id": "c1",
             "name": "f", "arguments": "{}"},
            {"type": "function_call_output", "id": "fco_1",
             "status": "completed", "call_id": "c1",
             "output": "ok"},
            {"role": "user", "content": "next"}
        ]}));
        assert!(out["messages"].is_array(), "{out}");
        // A null extra spells unset, like tool keys.
        let (out, _) = translate(json!({"model": "m", "input": [
            {"role": "user", "content": "hi", "vendor_item": null}
        ]}));
        assert!(out["messages"].is_array(), "{out}");
    }
}
