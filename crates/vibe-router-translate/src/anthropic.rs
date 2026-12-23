//! Anthropic `/v1/messages` protocol translation (client-facing side).
//!
//! Full bidirectional bridge to the OpenAI chat-completions representation:
//! text, vision (image blocks), documents, thinking blocks, tool
//! definitions, assistant `tool_use`, user `tool_result`, prompt-cache
//! breakpoints, and streaming tool-call deltas. This is what lets Claude
//! Code (which leans heavily on tool use) run against OpenAI-shaped
//! upstreams, and — via the `_vibe_*` canonical extensions documented in
//! the crate root — against Anthropic-shaped upstreams without losing
//! signatures, documents, or cache breakpoints on the round trip.

use std::collections::HashMap;

use serde_json::{json, Value};

use crate::common::{
    base64_encode, budget_to_effort, copy_cache_control, first_usable_choice, frame,
    is_server_tool_block, merge_identity_fragment, merge_name_fragment, parse_tool_arguments,
    select_stream_choice, server_tool_placeholder, ChoiceIdentity, ToolArguments,
};
use crate::dropped::stated;

/// Bounds on upstream-controlled tool-call state in one stream.
/// A broken or hostile upstream could otherwise mint distinct
/// tool calls (each retaining id/name/buffered arguments) for the
/// life of the stream. Caps are generous against real traffic:
/// parallel tool calls in one message number in the dozens, tool
/// ids/names are short identifiers (MCP-namespaced names included),
/// and argument text only buffers until a call's identity is
/// stable — after that it streams through unbuffered, so the
/// buffered caps only bind a provider that withholds identity
/// while sending megabytes of arguments. Exceeding any cap fails
/// the stream with an Anthropic `error` event instead of growing.
pub(crate) const MAX_TOOL_CALLS_PER_STREAM: usize = 256;
pub(crate) const MAX_TOOL_ID_BYTES: usize = 512;
pub(crate) const MAX_TOOL_NAME_BYTES: usize = 512;
const MAX_BUFFERED_ARGS_BYTES_PER_CALL: usize = 8 * 1024 * 1024;
const MAX_BUFFERED_ARGS_BYTES_TOTAL: usize = 16 * 1024 * 1024;

/// State tracker for Anthropic SSE stream generation.
///
/// Anthropic streams a sequence of content blocks (thinking, text and
/// `tool_use`); OpenAI streams a single choice with `delta.content`,
/// `delta.reasoning_content` and `delta.tool_calls`. This state maps
/// OpenAI tool-call indices onto Anthropic block indices and keeps
/// exactly one block open at a time.
///
/// Tool-call identity is *buffered*, not emitted on first sight: some
/// providers fragment the tool name across chunks (`get_` then
/// `weather`) or deliver the id late, and Anthropic's
/// `content_block_start` cannot be amended once sent. A call's block
/// opens only once its identity has been stable for a chunk and
/// argument text is flowing, or at a flush point (text/thinking
/// arriving, finish, `[DONE]`, stream end). Identity that still
/// changes after the block opened closes it and reopens a corrected
/// block under the same call rather than silently dropping the
/// correction.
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
    /// Provider-reported input tokens (OpenAI semantics: *including*
    /// cached tokens), if a usage chunk arrives.
    pub reported_input_tokens: Option<u32>,
    /// Provider-reported cache-read input tokens, if a usage chunk carries them.
    pub reported_cache_read: u32,
    /// Provider-reported cache-creation input tokens, if a usage chunk carries them.
    pub reported_cache_creation: u32,
    /// Tool calls by key (explicit OpenAI index, or a synthetic key
    /// for calls that omit `index`), in first-seen order.
    tool_calls: HashMap<u64, ToolCallState>,
    tool_order: Vec<u64>,
    /// Id → synthetic key for index-less calls, so a parallel call
    /// that omits `index` is not merged into index 0.
    synthetic_keys: HashMap<String, u64>,
    next_synthetic_key: u64,
    /// Most recent tool key, for argument-only continuations that
    /// carry neither index nor id.
    last_tool_key: Option<u64>,
    next_block_index: usize,
    current_open_block: Option<usize>,
    text_block_index: Option<usize>,
    thinking_block_index: Option<usize>,
    pub stop_reason: String,
    stop_sequence: Option<String>,
    /// A `finish_reason` arrived but the terminal `message_delta` /
    /// `message_stop` are deferred: canonical OpenAI `include_usage`
    /// streams send the usage chunk *after* the finish chunk, and
    /// finishing immediately dropped the reported tokens. The
    /// terminal events flush on the usage chunk, on `[DONE]`, or at
    /// stream end via [`anthropic_stream_finish_events`].
    finish_pending: bool,
    /// A complete (named) tool_use block has been emitted:
    /// the evidence for a `tool_use` terminal label when the
    /// upstream finish says `stop` (wave 57 batch B). A
    /// nameless call surfaces as incomplete text and never
    /// sets this.
    saw_tool_use_block: bool,
    /// The upstream finish was `error`: it wins over any
    /// tool_use block already emitted, so the terminal label
    /// stays `end_turn`, never a callable `tool_use`.
    finish_error: bool,
    /// The terminal chunk carried the translator finish
    /// lock (wave 60 audit): a non-allowlisted label mapped
    /// to `stop` (Gemini `OTHER`) beside a complete call
    /// must end `end_turn`, never re-promote to `tool_use`
    /// on tool presence.
    finish_locked: bool,
    /// Verbatim Anthropic blocks (server tools) by upstream block
    /// index. Distinct indices retained are capped like tool
    /// calls (see `MAX_TOOL_CALLS_PER_STREAM`); the start block is
    /// kept so an interleaved delta can reopen the block.
    verbatim_blocks: HashMap<u64, VerbatimBlockState>,
    /// Container / usage extras preserved from the canonical
    /// stream for the terminal message_delta.
    container: Option<Value>,
    server_tool_use: Option<Value>,
    cache_creation_breakdown: Option<Value>,
    /// Anthropic usage extras (`service_tier` / `inference_geo`)
    /// preserved from the canonical stream for the terminal
    /// `message_delta` usage.
    usage_service_tier: Option<Value>,
    usage_inference_geo: Option<Value>,
    /// The request's stop sequences, for tail-match reporting
    /// parity with the JSON response path.
    requested_stops: Vec<String>,
    /// Bounded tail of streamed text (enough to test
    /// `ends_with` against the longest requested stop).
    text_tail: String,
    /// True once an error event has been emitted for this stream.
    pub errored: bool,
    /// The streamed choice this message converts (wave 78
    /// audit): locked onto the first usable choice, so
    /// content stated only on choice 1 is not lost and a
    /// usable sibling never mixes in.
    locked_choice: Option<ChoiceIdentity>,
}

/// One verbatim (server-tool) block: this stream's current block
/// index for it, and — for `server_tool_use`, the only kind that
/// receives later deltas — its `content_block_start` payload,
/// retained so a delta arriving after another block closed it
/// can reopen it under a fresh index (the same semantics as an
/// interleaved tool call) instead of delta-ing into a stopped
/// index. `Value::Null` for result blocks: nothing retained.
#[derive(Debug, Clone)]
struct VerbatimBlockState {
    index: usize,
    start_block: Value,
}

/// One streamed tool call: identity being assembled, argument text
/// buffered until the block opens, then the open block index.
#[derive(Debug, Clone)]
struct ToolCallState {
    id: String,
    name: String,
    /// Argument text received before the block opened.
    buffered_args: String,
    /// The Anthropic block index once opened.
    block_index: Option<usize>,
    /// A chunk for this call arrived that did not change id/name:
    /// identity is presumably complete.
    identity_stable: bool,
}

impl Default for AnthropicStreamState {
    fn default() -> Self {
        Self::new("unknown")
    }
}

impl AnthropicStreamState {
    /// A finish frame arrived and the terminal events
    /// await the pure trailing usage chunk (wave 79):
    /// the server relay ignores every other
    /// post-terminal frame whole, booking included.
    pub fn finish_pending(&self) -> bool {
        self.finish_pending
    }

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
            tool_calls: HashMap::new(),
            tool_order: Vec::new(),
            synthetic_keys: HashMap::new(),
            next_synthetic_key: 1 << 32,
            last_tool_key: None,
            next_block_index: 0,
            current_open_block: None,
            text_block_index: None,
            thinking_block_index: None,
            stop_reason: "end_turn".to_string(),
            stop_sequence: None,
            finish_pending: false,
            saw_tool_use_block: false,
            finish_error: false,
            finish_locked: false,
            verbatim_blocks: HashMap::new(),
            container: None,
            server_tool_use: None,
            cache_creation_breakdown: None,
            usage_service_tier: None,
            usage_inference_geo: None,
            requested_stops: Vec::new(),
            text_tail: String::new(),
            errored: false,
            locked_choice: None,
        }
    }

    /// As [`AnthropicStreamState::new`], with the request's stop
    /// sequences: when the stream finishes `stop` and the text
    /// tail ends with a requested stop string, the terminal
    /// `message_delta` reports `stop_reason: "stop_sequence"`
    /// with that string — the same evidence rule as the JSON
    /// response path (`openai_to_anthropic_response_with_stops`).
    pub fn with_stops(model: impl Into<String>, requested_stops: Vec<String>) -> Self {
        let mut state = Self::new(model);
        state.requested_stops = requested_stops;
        state
    }

    fn note_text(&mut self, text: &str) {
        if self.requested_stops.is_empty() {
            return;
        }
        self.text_tail.push_str(text);
        // Keep only enough tail to test every requested stop.
        let keep = self
            .requested_stops
            .iter()
            .map(|s| s.len())
            .max()
            .unwrap_or(0);
        if self.text_tail.len() > keep {
            let mut cut = self.text_tail.len() - keep;
            while cut < self.text_tail.len() && !self.text_tail.is_char_boundary(cut) {
                cut += 1;
            }
            self.text_tail.drain(..cut);
        }
    }

    fn final_output_tokens(&self) -> u32 {
        self.reported_output_tokens.unwrap_or(self.output_tokens)
    }

    fn count_output(&mut self, text: &str) {
        self.output_tokens = self.output_tokens.saturating_add(
            u32::try_from(text.chars().count() / 4)
                .unwrap_or(u32::MAX)
                .max(1),
        );
    }
}

// ---------------------------------------------------------------- request

/// The effective output cap: `max_tokens`, else the lone
/// OpenAI spelling `max_completion_tokens` (the ingress
/// validator guarantees agreement when both are stated).
/// A lone `max_completion_tokens: 0` is the same cache
/// pre-warm as `max_tokens: 0` (wave 89 batch A: it
/// canonicalized to `max_tokens: 0` without the pre-warm
/// flag, so it routed, cached, and streamed like a
/// generating request).
fn anthropic_effective_cap(anthropic: &Value) -> Option<u64> {
    anthropic
        .get("max_tokens")
        .and_then(Value::as_u64)
        .or_else(|| {
            anthropic
                .get("max_completion_tokens")
                .and_then(Value::as_u64)
        })
}

/// Why an Anthropic `max_tokens: 0` cache pre-warm cannot be
/// served as spelled, or `None` when the body is not a pre-warm
/// or the pre-warm is compatible. A pre-warm generates no
/// output, so combinations that require output are refused
/// locally (the server's shape check and the translator share
/// this one definition): streaming, thinking that is not
/// explicitly disabled (enabled/adaptive and non-standard
/// types alike), structured outputs
/// (`output_config.format`), and a forced tool choice
/// (`any`/`tool`, or the string spellings `any`/`required`).
/// `tool_choice: auto`/`none`, disabled thinking, and an
/// `output_config` carrying only effort stay compatible.
pub fn anthropic_prewarm_error(anthropic: &Value) -> Option<String> {
    if anthropic_effective_cap(anthropic) != Some(0) {
        return None;
    }
    if anthropic.get("stream").and_then(Value::as_bool) == Some(true) {
        return Some(
            "`max_tokens: 0` cache pre-warm cannot be combined with `stream: true`".into(),
        );
    }
    if let Some(thinking) = anthropic.get("thinking").filter(|v| !v.is_null()) {
        if thinking.get("type").and_then(Value::as_str) != Some("disabled") {
            return Some(
                "`max_tokens: 0` cache pre-warm cannot be combined with enabled thinking".into(),
            );
        }
    }
    if anthropic
        .get("output_config")
        .and_then(|config| config.get("format"))
        .is_some_and(|format| !format.is_null())
    {
        return Some(
            "`max_tokens: 0` cache pre-warm cannot be combined with structured outputs (`output_config.format`)"
                .into(),
        );
    }
    let forced_tool_choice = match anthropic.get("tool_choice") {
        Some(Value::String(kind)) => matches!(kind.as_str(), "any" | "required"),
        Some(choice) => matches!(
            choice.get("type").and_then(Value::as_str),
            Some("any" | "tool")
        ),
        None => false,
    };
    if forced_tool_choice {
        return Some(
            "`max_tokens: 0` cache pre-warm cannot be combined with a forced `tool_choice`".into(),
        );
    }
    None
}

/// The declared tool names of an Anthropic request, in
/// stated order: every tool must state a non-empty
/// `name`, and names must be unique. The exact errors
/// [`anthropic_to_openai_request`] answers, shared with
/// `count_tokens` (wave 87 batch A: a count described a
/// request `/v1/messages` rejects locally, and a native
/// count forwarded it upstream to be refused there).
fn declared_anthropic_tools(anthropic: &Value) -> Result<Vec<String>, String> {
    let mut declared: Vec<String> = Vec::new();
    if let Some(tools) = anthropic.get("tools").filter(|v| !v.is_null()) {
        let tools = tools
            .as_array()
            .ok_or_else(|| "`tools` must be an array".to_string())?;
        for t in tools {
            let name = t.get("name").and_then(Value::as_str).unwrap_or_default();
            if name.is_empty() {
                return Err("tool without a `name` in Anthropic request".to_string());
            }
            if declared.iter().any(|n| n == name) {
                return Err(format!("duplicate tool name `{name}` in Anthropic request"));
            }
            declared.push(name.to_string());
        }
    }
    Ok(declared)
}

/// Tool-declaration parity for `count_tokens` (wave 87
/// batch A): [`declared_anthropic_tools`] plus the
/// forced-`tool_choice` rule — `any`/`required` with no
/// declared tools and a named choice for an undeclared
/// tool are the identical local errors
/// [`anthropic_to_openai_request`] answers on
/// `/v1/messages`, never a native forward or an estimate
/// over a request that can never be sent. Shape errors
/// in `tool_choice` itself stay the caller's shape
/// check, exactly as on `/v1/messages`.
pub fn validate_anthropic_tool_declarations(anthropic: &Value) -> Result<(), String> {
    let declared_tools = declared_anthropic_tools(anthropic)?;
    if let Some(choice) = anthropic.get("tool_choice").filter(|v| !v.is_null()) {
        if let Some(mapped) = translate_tool_choice(choice) {
            match &mapped {
                Value::String(kind) if kind == "required" && declared_tools.is_empty() => {
                    return Err(
                        "`tool_choice: any` without declared tools cannot be honoured".to_string(),
                    );
                }
                Value::Object(_) => {
                    let name = mapped
                        .get("function")
                        .and_then(|f| f.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if !declared_tools.iter().any(|n| n == name) {
                        return Err(format!(
                            "`tool_choice` names undeclared tool `{name}`; \
                             a named choice is never silently downgraded to `auto`"
                        ));
                    }
                }
                _ => {}
            }
        }
    }
    Ok(())
}

/// Convert an Anthropic `/v1/messages` request body to OpenAI chat completions.
pub fn anthropic_to_openai_request(anthropic: &Value) -> Result<Value, String> {
    let model = anthropic
        .get("model")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing `model` in Anthropic request".to_string())?;
    // `max_tokens: 0` is Anthropic's cache pre-warm spelling:
    // incompatible combinations refuse locally here (and in
    // the server's shape check, same helper), before any
    // candidate is contacted.
    if let Some(message) = anthropic_prewarm_error(anthropic) {
        return Err(message);
    }
    let prewarm = anthropic_effective_cap(anthropic) == Some(0);

    let mut openai_messages = Vec::new();
    let mut system_verbatim: Option<Value> = None;
    // Actual offending fields/features (wave 79 audit):
    // the refusal message names these, not every
    // Anthropic-only family. Non-empty = require
    // Anthropic format.
    let mut anthropic_only_reasons: Vec<String> = Vec::new();

    if let Some(system) = anthropic.get("system") {
        if let Some(blocks) = system.as_array() {
            if let Some(reason) = blocks_require_anthropic_format(blocks, false) {
                push_anthropic_only_reason(&mut anthropic_only_reasons, reason);
            }
            // System block/source extra fields (wave 84
            // batch D): verbatim system blocks carry them
            // to an Anthropic upstream, but toward any
            // other shape they vanished at ingress.
            for reason in block_extra_reasons(blocks, true) {
                push_anthropic_only_reason(&mut anthropic_only_reasons, reason);
            }
        }
        if let Some(msg) = translate_system(system, &mut system_verbatim) {
            openai_messages.push(msg);
        }
    }

    let messages = anthropic
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| "missing or invalid `messages` in Anthropic request".to_string())?;
    if messages.is_empty() {
        return Err("`messages` in Anthropic request must not be empty".to_string());
    }

    // Anthropic-only features with no OpenAI shape (server tools,
    // mcp_servers/container/context_management, assistant
    // server-tool history, Files-API file_id blocks, url-sourced
    // documents, assistant-turn image/document blocks) ride the
    // canonical body verbatim for Anthropic upstreams, but toward
    // an OpenAI-shaped upstream they would silently degrade: a
    // server tool becomes a plain function tool with an empty
    // schema, the verbatim fields are stripped, server-tool
    // history and assistant image/document blocks drop, a
    // Files-API id lands in OpenAI's file namespace (or degrades
    // to placeholder text), a document URL lands in the base64
    // `file_data` field. Mark the request so routing refuses
    // non-Anthropic candidates instead (the driver extracts the
    // marker into `UpstreamRequest::require_anthropic_format`).
    for (turn, msg) in messages.iter().enumerate() {
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("user");
        let content = msg.get("content").unwrap_or(&Value::Null);
        if let Some(blocks) = content.as_array() {
            if let Some(reason) = blocks_require_anthropic_format(blocks, role == "assistant") {
                push_anthropic_only_reason(&mut anthropic_only_reasons, reason);
            }
            // Block/source extra fields (wave 84 batch
            // D): preserved verbatim for Anthropic
            // upstreams, but toward any other shape they
            // vanished at ingress, before the canonical
            // body (and any dropped-fields signal)
            // existed. Require Anthropic format, exactly
            // like a tool extra field.
            for reason in block_extra_reasons(blocks, false) {
                push_anthropic_only_reason(&mut anthropic_only_reasons, reason);
            }
        }
        // Message-level extra fields likewise: they ride
        // `_vibe_anthropic_message_fields` beside the
        // verbatim blocks (the blocks alone do not carry
        // the message object) and restore onto the
        // upstream message.
        let message_fields = message_extra_fields(msg);
        for field in message_fields.keys() {
            push_anthropic_only_reason(
                &mut anthropic_only_reasons,
                format!("message field `{}`", vibe_router_core::capped_echo(field)),
            );
        }
        translate_message(role, content, turn, &message_fields, &mut openai_messages);
    }

    let mut openai_req = json!({"model": model, "messages": openai_messages});
    if let Some(blocks) = system_verbatim {
        openai_req["_vibe_system_blocks"] = blocks;
    }

    if let Some(stream) = anthropic.get("stream").and_then(Value::as_bool) {
        openai_req["stream"] = json!(stream);
    }
    if let Some(temp) = anthropic.get("temperature").and_then(Value::as_f64) {
        openai_req["temperature"] = json!(temp);
    }
    if let Some(top_p) = anthropic.get("top_p").and_then(Value::as_f64) {
        openai_req["top_p"] = json!(top_p);
    }
    if let Some(top_k) = anthropic.get("top_k").and_then(Value::as_u64) {
        openai_req["top_k"] = json!(top_k);
    }
    // The OpenAI cap spelling (wave 84 batch A): the
    // ingress validator guarantees agreement when both
    // are stated, so a lone `max_completion_tokens` is
    // the canonical cap, not an unknown Anthropic field
    // to bag (which marked require-anthropic and left
    // the Anthropic converter fabricating 4096).
    if let Some(max_tokens) = anthropic
        .get("max_tokens")
        .and_then(Value::as_u64)
        .or_else(|| {
            anthropic
                .get("max_completion_tokens")
                .and_then(Value::as_u64)
        })
    {
        openai_req["max_tokens"] = json!(max_tokens);
    }
    if let Some(stop) = anthropic.get("stop_sequences").and_then(Value::as_array) {
        if !stop.is_empty() {
            openai_req["stop"] = json!(stop);
        }
    }
    // Anthropic `metadata` is `{user_id}`; OpenAI `metadata` is a
    // string map. Forward only the shape both sides accept; any
    // other non-null shape is preserved in the unknown-field bag
    // below instead of vanishing.
    let mut anthropic_fields = serde_json::Map::new();
    match anthropic.get("metadata") {
        // Wave 74 batch B: `metadata.tags` (client-stated
        // request tags, an array of strings validated at
        // ingress) forwards with the string map instead
        // of bagging as an Anthropic-only field, so body
        // tags behave the same on every JSON surface.
        Some(Value::Object(metadata))
            if !metadata.is_empty()
                && metadata.iter().all(|(key, value)| {
                    value.is_string()
                        || (key == "tags"
                            && value
                                .as_array()
                                .is_some_and(|items| items.iter().all(Value::is_string)))
                }) =>
        {
            openai_req["metadata"] = Value::Object(metadata.clone());
        }
        Some(value) if !value.is_null() && !value.as_object().is_some_and(|map| map.is_empty()) => {
            anthropic_fields.insert("metadata".to_string(), value.clone());
        }
        _ => {}
    }
    // Unenumerated top-level fields (`cache_control`,
    // `inference_geo`, `speed`, `diagnostics`, and
    // whatever Anthropic adds next) have no canonical spelling:
    // bag them verbatim for restoration toward an Anthropic
    // upstream and mark the request require-anthropic-format, so
    // they are never silently dropped toward another shape.
    // Client-supplied `_vibe_*` keys are router-internal and are
    // never bagged (a forged marker must not round-trip).
    const KNOWN_FIELDS: &[&str] = &[
        "model",
        "messages",
        "system",
        "stream",
        "temperature",
        "top_p",
        "top_k",
        "max_tokens",
        "max_completion_tokens",
        "stop_sequences",
        "metadata",
        "service_tier",
        "container",
        "mcp_servers",
        "context_management",
        "thinking",
        "output_config",
        "tools",
        "tool_choice",
    ];
    if let Some(obj) = anthropic.as_object() {
        for (field, value) in obj {
            // Empty containers carry no feature to degrade.
            let empty_container = value.as_array().is_some_and(|items| items.is_empty())
                || value.as_object().is_some_and(|map| map.is_empty());
            if !KNOWN_FIELDS.contains(&field.as_str())
                && !field.starts_with("_vibe_")
                && !value.is_null()
                && !empty_container
            {
                anthropic_fields.insert(field.clone(), value.clone());
            }
        }
    }
    if !anthropic_fields.is_empty() {
        for field in anthropic_fields.keys() {
            push_anthropic_only_reason(
                &mut anthropic_only_reasons,
                format!("`{}`", vibe_router_core::capped_echo(field)),
            );
        }
        openai_req["_vibe_anthropic_fields"] = Value::Object(anthropic_fields);
    }
    // A pre-warm only means anything to an Anthropic-shaped
    // upstream: require that format so non-Anthropic
    // candidates are skipped pre-contact instead of
    // reinterpreting the `0`. The explicit `_vibe_prewarm`
    // marker itself is set below, beside the
    // require-anthropic marker.
    if prewarm {
        push_anthropic_only_reason(
            &mut anthropic_only_reasons,
            "`max_tokens: 0` cache pre-warm".to_string(),
        );
    }

    // Anthropic-only request fields with no OpenAI shape ride the
    // canonical body verbatim; stripped toward OpenAI upstreams.
    // `service_tier` included (wave 77 batch C): it used to be
    // exempt from the require-anthropic mark, so a stated tier
    // silently vanished toward an OpenAI-shaped upstream; a
    // wrong-typed tier is a loud error, not a dropped field.
    // `service_tier: "auto"` is the exception (wave 85
    // batch A): it is the no-op every shape accepts
    // (common.rs), so it preserves without requiring an
    // Anthropic candidate; `standard_only` still does.
    if let Some(tier) = anthropic.get("service_tier").filter(|v| !v.is_null()) {
        if tier.as_str().is_none_or(|t| t.trim().is_empty()) {
            return Err("`service_tier` must be a non-empty string".to_string());
        }
    }
    for field in [
        "service_tier",
        "container",
        "mcp_servers",
        "context_management",
    ] {
        if let Some(value) = anthropic.get(field) {
            if !value.is_null() {
                openai_req[format!("_vibe_{field}")] = value.clone();
                // An empty array carries no feature to degrade,
                // and neither does the `auto` tier no-op.
                if !value.as_array().is_some_and(|items| items.is_empty())
                    && !(field == "service_tier" && value.as_str() == Some("auto"))
                {
                    push_anthropic_only_reason(&mut anthropic_only_reasons, format!("`{field}`"));
                }
            }
        }
    }

    // Thinking config: preserved verbatim for Anthropic upstreams and
    // mapped to `reasoning_effort` for OpenAI-shaped ones. Dropping
    // it (the old behaviour) silently turned extended thinking off.
    let mut adaptive_thinking = false;
    if let Some(thinking) = anthropic.get("thinking").filter(|v| !v.is_null()) {
        if !thinking.is_object() {
            return Err("`thinking` must be an object".to_string());
        }
        {
            // Non-standard thinking types (`between_tools`,
            // `compaction`, and future spellings) have no
            // canonical effort mapping: preserved verbatim in
            // `_vibe_thinking`, and the request requires an
            // Anthropic-format candidate rather than degrading
            // to a default-effort request elsewhere.
            if !matches!(
                thinking.get("type").and_then(Value::as_str),
                Some("enabled" | "disabled" | "adaptive")
            ) {
                let kind = thinking
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("<missing>");
                push_anthropic_only_reason(
                    &mut anthropic_only_reasons,
                    format!("`thinking.type` `{}`", vibe_router_core::capped_echo(kind)),
                );
            }
            // Wave 86 batch B: extra thinking keys (the
            // `display` control included) have no canonical
            // mapping either: only `type`/`budget_tokens`
            // map onto `reasoning_effort`, so a stated
            // `display: "omitted"` or any future key rode
            // verbatim for Anthropic upstreams but silently
            // vanished toward OpenAI ones. Like a
            // non-standard type, it requires an
            // Anthropic-format candidate. A null value
            // spells unset, as elsewhere.
            if let Some(obj) = thinking.as_object() {
                for (key, value) in obj {
                    if !matches!(key.as_str(), "type" | "budget_tokens") && !value.is_null() {
                        push_anthropic_only_reason(
                            &mut anthropic_only_reasons,
                            format!("`thinking.{}`", vibe_router_core::capped_echo(key)),
                        );
                    }
                }
            }
            // Anthropic requires `budget_tokens` for enabled
            // thinking; without it the request used to route
            // with no effort mapping and degrade silently
            // toward OpenAI-shaped upstreams (wave 77 batch C).
            if thinking.get("type").and_then(Value::as_str) == Some("enabled")
                && thinking
                    .get("budget_tokens")
                    .filter(|v| !v.is_null())
                    .is_none()
            {
                return Err(
                    "`thinking.budget_tokens` is required when `thinking.type` is `enabled`"
                        .to_string(),
                );
            }
            openai_req["_vibe_thinking"] = thinking.clone();
            match thinking.get("type").and_then(Value::as_str) {
                Some("enabled") => {
                    if let Some(budget) = thinking.get("budget_tokens").and_then(Value::as_u64) {
                        openai_req["reasoning_effort"] = json!(budget_to_effort(budget));
                    }
                }
                Some("disabled") => {
                    // Explicitly off is a signal, not an absence:
                    // OpenAI's spelling is reasoning_effort "none".
                    openai_req["reasoning_effort"] = json!("none");
                }
                Some("adaptive") => {
                    // No budget to map. Anthropic's adaptive
                    // default effort is high; omitting
                    // `reasoning_effort` would substitute the
                    // upstream's default instead. An explicit
                    // `output_config.effort` below wins over this
                    // default.
                    adaptive_thinking = true;
                    openai_req["reasoning_effort"] = json!("high");
                }
                _ => {}
            }
        }
    }
    // `output_config`: preserved verbatim; its structured-output
    // format and effort map onto the OpenAI shapes.
    if let Some(output_config) = anthropic.get("output_config").filter(|v| !v.is_null()) {
        if !output_config.is_object() {
            return Err("`output_config` must be an object".to_string());
        }
        {
            openai_req["_vibe_output_config"] = output_config.clone();
            // Wave 76 batch B: anything in `output_config`
            // with no canonical mapping (an unknown effort
            // spelling, a non-json_schema format, a
            // json_schema format without its schema, an
            // unenumerated key) rode verbatim for Anthropic
            // upstreams but silently vanished toward OpenAI
            // ones. Like non-standard thinking types, it
            // requires an Anthropic-format candidate instead
            // of degrading.
            let mut unmapped = output_config.as_object().is_some_and(|obj| {
                obj.iter().any(|(key, value)| {
                    !matches!(key.as_str(), "effort" | "format") && !value.is_null()
                })
            });
            if let Some(format) = output_config.get("format").filter(|v| !v.is_null()) {
                // Wave 86 batch B: the mapped branch carries
                // only `type`/`schema` onto `response_format`;
                // any extra format key (a future strictness
                // or naming control) vanished toward OpenAI
                // upstreams, so it is unmapped like a
                // non-json_schema format. Null spells unset.
                let extra_format_key = format.as_object().is_some_and(|obj| {
                    obj.iter().any(|(key, value)| {
                        !matches!(key.as_str(), "type" | "schema") && !value.is_null()
                    })
                });
                let mapped = !extra_format_key
                    && format.get("type").and_then(Value::as_str) == Some("json_schema")
                    && format.get("schema").is_some_and(Value::is_object);
                if mapped {
                    let schema = format.get("schema").expect("checked above");
                    openai_req["response_format"] = json!({
                        "type": "json_schema",
                        "json_schema": {"name": "response", "schema": schema}
                    });
                } else {
                    unmapped = true;
                }
            }
            if let Some(effort) = output_config.get("effort").filter(|v| !v.is_null()) {
                let mapped = match effort.as_str() {
                    Some(effort @ ("minimal" | "low" | "medium" | "high" | "xhigh")) => {
                        Some(effort)
                    }
                    Some("max") => Some("xhigh"),
                    _ => None,
                };
                match mapped {
                    Some(mapped)
                        if openai_req.get("reasoning_effort").is_none() || adaptive_thinking =>
                    {
                        openai_req["reasoning_effort"] = json!(mapped);
                    }
                    // Mapped but shadowed by an explicit
                    // thinking budget: the canonical effort
                    // already states a level, and the verbatim
                    // config still reaches Anthropic
                    // upstreams; not a silent loss.
                    Some(_) => {}
                    None => unmapped = true,
                }
            }
            if unmapped {
                push_anthropic_only_reason(
                    &mut anthropic_only_reasons,
                    "`output_config`".to_string(),
                );
            }
        }
    }

    let declared_tools = declared_anthropic_tools(anthropic)?;
    if let Some(tools) = anthropic.get("tools").filter(|v| !v.is_null()) {
        let tools = tools
            .as_array()
            .ok_or_else(|| "`tools` must be an array".to_string())?;
        let mut openai_tools = Vec::new();
        for t in tools {
            let name = t.get("name").and_then(Value::as_str).unwrap_or_default();
            let desc = t
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let mut schema = t.get("input_schema").cloned().unwrap_or(json!({}));
            ensure_object_schema(&mut schema).map_err(|e| format!("tool `{name}`: {e}"))?;
            let mut function = json!({"name": name, "description": desc, "parameters": schema});
            if let Some(strict) = t.get("strict").and_then(Value::as_bool) {
                function["strict"] = json!(strict);
            }
            let mut tool = json!({"type": "function", "function": function});
            copy_cache_control(t, &mut tool);
            // Server tools (`web_search_20250305`, …) and custom tools
            // carrying Anthropic-only fields cannot be expressed as an
            // OpenAI function tool: keep the function shape for
            // routing/OpenAI upstreams and the verbatim definition
            // for Anthropic upstreams.
            if tool_needs_preservation(t) {
                tool["_vibe_anthropic_tool"] = t.clone();
            }
            // A server tool (`web_search_20250305`, …) is executed
            // by the provider; an OpenAI-shaped upstream receiving
            // it as a function tool would ask the client to run it
            // locally with an empty schema. Custom tools carrying
            // Anthropic-only fields degrade less (the function
            // shape still works), so only server tools mark.
            if let Some(kind) = t
                .get("type")
                .and_then(Value::as_str)
                .filter(|kind| *kind != "custom")
            {
                push_anthropic_only_reason(
                    &mut anthropic_only_reasons,
                    format!("server tool `{}`", vibe_router_core::capped_echo(kind)),
                );
            }
            // Custom-tool `allowed_callers` / `defer_loading`
            // (wave 77 batch C): preserved verbatim above, but
            // toward an OpenAI-shaped upstream they vanished
            // with no mark, silently widening who may call the
            // tool / un-deferring its schema. Require Anthropic
            // format when either states a real restriction;
            // wrong types are loud, never dropped.
            if let Some(defer) = t.get("defer_loading").filter(|v| !v.is_null()) {
                match defer.as_bool() {
                    Some(true) => push_anthropic_only_reason(
                        &mut anthropic_only_reasons,
                        "`defer_loading`".to_string(),
                    ),
                    Some(false) => {}
                    None => {
                        return Err(format!("tool `{name}`: `defer_loading` must be a boolean"))
                    }
                }
            }
            if let Some(callers) = t.get("allowed_callers").filter(|v| !v.is_null()) {
                match callers.as_array() {
                    Some(items) if items.iter().all(Value::is_string) => {
                        if !items.is_empty() {
                            push_anthropic_only_reason(
                                &mut anthropic_only_reasons,
                                "`allowed_callers`".to_string(),
                            );
                        }
                    }
                    _ => {
                        return Err(format!(
                            "tool `{name}`: `allowed_callers` must be an array of strings"
                        ))
                    }
                }
            }
            // `input_examples` / `eager_input_streaming`
            // (wave 80 batch B): preserved verbatim above,
            // but toward a non-Anthropic upstream they
            // vanished unmarked — examples change model
            // behaviour, eager streaming changes delivery.
            // Require Anthropic format when either states
            // a real effect; wrong types are loud.
            if let Some(examples) = t.get("input_examples").filter(|v| !v.is_null()) {
                match examples.as_array() {
                    Some(items) if !items.is_empty() => push_anthropic_only_reason(
                        &mut anthropic_only_reasons,
                        "`input_examples`".to_string(),
                    ),
                    Some(_) => {}
                    None => {
                        return Err(format!("tool `{name}`: `input_examples` must be an array"))
                    }
                }
            }
            // Tool extra fields (wave 83 batch D): a key
            // outside the enumerated Anthropic tool fields
            // is preserved verbatim above, but toward a
            // non-Anthropic upstream it vanished unmarked
            // (the function shape still served). Like an
            // unknown top-level field, it requires
            // Anthropic format; null/empty-container
            // spellings state nothing to lose.
            if let Some(obj) = t.as_object() {
                for (key, value) in obj {
                    let empty_container = value.as_array().is_some_and(|items| items.is_empty())
                        || value.as_object().is_some_and(|map| map.is_empty());
                    if !matches!(
                        key.as_str(),
                        "name"
                            | "description"
                            | "input_schema"
                            | "cache_control"
                            | "strict"
                            | "type"
                            | "defer_loading"
                            | "allowed_callers"
                            | "input_examples"
                            | "eager_input_streaming"
                    ) && !key.starts_with("_vibe_")
                        && !value.is_null()
                        && !empty_container
                    {
                        push_anthropic_only_reason(
                            &mut anthropic_only_reasons,
                            format!("tool field `{}`", vibe_router_core::capped_echo(key)),
                        );
                    }
                }
            }
            if let Some(eager) = t.get("eager_input_streaming").filter(|v| !v.is_null()) {
                match eager.as_bool() {
                    Some(true) => push_anthropic_only_reason(
                        &mut anthropic_only_reasons,
                        "`eager_input_streaming`".to_string(),
                    ),
                    Some(false) => {}
                    None => {
                        return Err(format!(
                            "tool `{name}`: `eager_input_streaming` must be a boolean"
                        ))
                    }
                }
            }
            openai_tools.push(tool);
        }
        if !openai_tools.is_empty() {
            openai_req["tools"] = json!(openai_tools);
        }
    }

    if !anthropic_only_reasons.is_empty() {
        openai_req["_vibe_require_anthropic_format"] = json!(true);
        // The driver extracts and strips this beside the
        // require marker; execution's refusal names the
        // actual offending field(s) (wave 79 audit).
        openai_req["_vibe_require_anthropic_reason"] = json!(anthropic_only_reasons.join(", "));
    }
    if prewarm {
        // Set only here, only for an effective cap of 0
        // (`max_tokens: 0` or a lone
        // `max_completion_tokens: 0`): a client-supplied
        // `_vibe_prewarm` is never copied (unknown `_vibe_*`
        // fields are excluded from the bag above), so the
        // marker cannot be forged from any surface.
        openai_req["_vibe_prewarm"] = json!(true);
    }

    if let Some(choice) = anthropic.get("tool_choice").filter(|v| !v.is_null()) {
        // Unknown `tool_choice` keys are loud (wave 77 batch
        // C): they used to vanish toward every upstream,
        // Anthropic included, so a misspelled constraint
        // silently became unconstrained. `name` on a
        // non-`tool` choice is the same silent loss.
        if let Some(obj) = choice.as_object() {
            for key in obj.keys() {
                if !matches!(key.as_str(), "type" | "name" | "disable_parallel_tool_use") {
                    return Err(format!("unknown `tool_choice` field `{key}`"));
                }
            }
            if obj.get("name").is_some_and(|v| !v.is_null())
                && obj.get("type").and_then(Value::as_str) != Some("tool")
            {
                return Err(
                    "`tool_choice.name` is only valid when `tool_choice.type` is `tool`"
                        .to_string(),
                );
            }
        }
        // Shared validation: `any`/named with no declared tools,
        // a named choice for an undeclared tool, and unknown
        // choice types are loud errors, never a silent `auto`.
        let mapped = translate_tool_choice(choice).ok_or_else(|| {
            "`tool_choice` must be an object with `type` one of \
             `auto`/`any`/`tool`/`none` (`tool` requires a `name`)"
                .to_string()
        })?;
        match &mapped {
            Value::String(kind) if kind == "required" && declared_tools.is_empty() => {
                return Err(
                    "`tool_choice: any` without declared tools cannot be honoured".to_string(),
                );
            }
            Value::Object(_) => {
                let name = mapped
                    .get("function")
                    .and_then(|f| f.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if !declared_tools.iter().any(|n| n == name) {
                    return Err(format!(
                        "`tool_choice` names undeclared tool `{name}`; \
                         a named choice is never silently downgraded to `auto`"
                    ));
                }
            }
            _ => {}
        }
        openai_req["tool_choice"] = mapped;
        // `disable_parallel_tool_use` is Anthropic's spelling of
        // OpenAI's `parallel_tool_calls: false`.
        if let Some(disable) = choice
            .get("disable_parallel_tool_use")
            .and_then(Value::as_bool)
        {
            openai_req["parallel_tool_calls"] = json!(!disable);
        }
    }

    Ok(openai_req)
}

/// Anthropic tool definitions whose exact shape an OpenAI function
/// tool cannot carry: server tools and tools with Anthropic-only
/// fields (`defer_loading`, `allowed_callers`, …).
fn tool_needs_preservation(tool: &Value) -> bool {
    match tool.get("type").and_then(Value::as_str) {
        Some(kind) if kind != "custom" => return true,
        _ => {}
    }
    tool.as_object().is_some_and(|obj| {
        obj.keys().any(|k| {
            !matches!(
                k.as_str(),
                "name" | "description" | "input_schema" | "cache_control" | "strict" | "type"
            )
        })
    })
}

/// Make a tool parameter schema an object schema: Anthropic and
/// OpenAI both require `type: "object"` at the top level, and a
/// schema that merely omits it (common in the wild) 400s otherwise.
/// A schema that is not a JSON object at all (string, array,
/// number, …) is a loud `Err`: substituting an empty object
/// schema would silently widen the tool's inputs to anything.
pub(crate) fn ensure_object_schema(schema: &mut Value) -> Result<(), String> {
    match schema {
        Value::Object(map) => {
            match map.get("type").and_then(Value::as_str) {
                None => {
                    map.insert("type".to_string(), json!("object"));
                }
                Some("object") => {}
                Some(_) => {
                    // A non-object top-level schema cannot be a tool
                    // input schema; wrap it so the shape is legal
                    // and the original schema stays visible.
                    let original = std::mem::take(schema);
                    *schema = json!({
                        "type": "object",
                        "properties": {"value": original},
                        "required": ["value"]
                    });
                }
            }
            Ok(())
        }
        other => Err(format!(
            "tool parameter schema must be a JSON object, not {}",
            match other {
                Value::Null => "null",
                Value::Bool(_) => "a boolean",
                Value::Number(_) => "a number",
                Value::String(_) => "a string",
                Value::Array(_) => "an array",
                Value::Object(_) => unreachable!(),
            }
        )),
    }
}

/// Whether any block in `blocks` carries an Anthropic-only feature
/// that would silently degrade toward an OpenAI-shaped upstream:
/// assistant server-tool history, Files-API `file_id` image/document
/// blocks (the id is meaningless in OpenAI's file namespace, and a
/// file image degrades to placeholder text the vision filter cannot
/// see), url-sourced documents (the URL would land in `file_data`, a
/// base64 data-URI field), and — in an assistant turn — any
/// image/document block (assistant translation drops them; only the
/// verbatim preservation carries them). Recurses into
/// `tool_result.content` and into a content-source document's
/// nested blocks. Self-contained sources (base64/text/content
/// documents, base64/url images) translate faithfully and do not
/// mark. An unknown block type (wave 84 batch A) marks in
/// either role: it vanished from an assistant turn and
/// became placeholder text in a user turn, so only the
/// verbatim preservation toward an Anthropic upstream
/// carries it faithfully. The reason names the type.
fn blocks_require_anthropic_format(blocks: &[Value], assistant_turn: bool) -> Option<String> {
    blocks.iter().find_map(|block| {
        let kind = block.get("type").and_then(Value::as_str).unwrap_or("");
        // Citations (wave 83 batch D): an assistant text
        // block's citations array and a document's
        // `citations: {enabled: true}` config ride the
        // verbatim preservation for Anthropic upstreams
        // but vanished silently toward every other shape
        // (the canonical text/file part carries neither).
        // Require Anthropic format, like an unknown
        // top-level field. `enabled: false` alone and an
        // empty citations array state nothing to lose;
        // any other stated config key, or a non-boolean
        // `enabled`, does (wave 85 batch A).
        match block.get("citations") {
            Some(Value::Array(items)) if !items.is_empty() => {
                return Some("`citations`".to_string());
            }
            Some(Value::Object(config)) if crate::dropped::citations_config_meaningful(config) => {
                return Some("document `citations`".to_string());
            }
            _ => {}
        }
        // A tool_use `caller` (wave 80 batch B preserved
        // it verbatim; wave 83 batch D): toward a
        // non-Anthropic upstream the caller restriction
        // vanished unmarked, widening who may call.
        if kind == "tool_use" && block.get("caller").is_some_and(|v| !v.is_null()) {
            return Some("tool_use `caller`".to_string());
        }
        match kind {
            "image" | "document" => {
                if assistant_turn {
                    return Some("assistant-turn image/document block".to_string());
                }
                let source = block.get("source");
                let source_type = source
                    .and_then(|src| src.get("type"))
                    .and_then(Value::as_str);
                if source_type == Some("file") {
                    return Some("Files-API `file_id` block".to_string());
                }
                if kind == "document" && source_type == Some("url") {
                    return Some("url-sourced document block".to_string());
                }
                // Media nested in a content-source document is
                // extracted canonically, but a nested Files-API
                // or url-document block degrades exactly like a
                // top-level one: gate it too.
                if kind == "document" && source_type == Some("content") {
                    return source
                        .and_then(|src| src.get("content"))
                        .and_then(Value::as_array)
                        .and_then(|parts| blocks_require_anthropic_format(parts, false));
                }
                None
            }
            "tool_result" | "search_result" => block
                .get("content")
                .and_then(Value::as_array)
                .and_then(|parts| blocks_require_anthropic_format(parts, false)),
            _ if assistant_turn && is_server_tool_block(kind) => {
                Some("assistant server-tool history".to_string())
            }
            // Known block types translate faithfully (or
            // are gated above); anything else is unknown
            // to this translator and degrades either role.
            "text" | "tool_use" | "thinking" | "redacted_thinking" => None,
            _ if is_server_tool_block(kind) => None,
            _ => Some(format!(
                "unknown content block type `{}`",
                vibe_router_core::capped_echo(if kind.is_empty() { "<missing>" } else { kind })
            )),
        }
    })
}

/// Stated extra fields on one Anthropic message object
/// (wave 84 batch D): every key outside `role`/`content`
/// that states something. Null/empty spellings and
/// router-internal `_vibe_*` keys state nothing.
fn message_extra_fields(msg: &Value) -> serde_json::Map<String, Value> {
    let mut fields = serde_json::Map::new();
    if let Some(obj) = msg.as_object() {
        for (key, value) in obj {
            if !matches!(key.as_str(), "role" | "content")
                && !key.starts_with("_vibe_")
                && stated(value)
            {
                fields.insert(key.clone(), value.clone());
            }
        }
    }
    fields
}

/// Keys this translator reads (or already gates) per
/// Anthropic block type. `None` for an unknown type:
/// the unknown type itself already forces preservation
/// and requires Anthropic format, so its keys need no
/// separate reason.
fn block_allowed_keys(kind: &str) -> Option<&'static [&'static str]> {
    Some(match kind {
        "text" => &["type", "text", "cache_control", "citations"],
        "image" => &["type", "source", "cache_control"],
        "document" => &[
            "type",
            "source",
            "cache_control",
            "title",
            "context",
            "citations",
        ],
        "tool_use" | "server_tool_use" => {
            &["type", "id", "name", "input", "cache_control", "caller"]
        }
        "tool_result" => &[
            "type",
            "tool_use_id",
            "content",
            "is_error",
            "cache_control",
        ],
        "thinking" => &["type", "thinking", "signature"],
        "redacted_thinking" => &["type", "data"],
        "search_result" => &[
            "type",
            "title",
            "source",
            "content",
            "cache_control",
            "citations",
        ],
        kind if is_server_tool_block(kind) => &["type", "tool_use_id", "content", "cache_control"],
        _ => return None,
    })
}

/// Keys this translator reads per image/document source
/// type. An unknown source type reads only `type` (the
/// block degrades to a placeholder canonically and is
/// preserved verbatim), so every other stated key is
/// an extra.
fn source_allowed_keys(kind: &str, source_type: &str) -> &'static [&'static str] {
    match (kind, source_type) {
        ("image", "base64") | ("document", "base64" | "text") => &["type", "media_type", "data"],
        ("image", "url") | ("document", "url") => &["type", "url"],
        ("image", "file") | ("document", "file") => &["type", "file_id"],
        ("document", "content") => &["type", "content"],
        _ => &["type"],
    }
}

/// Require-Anthropic reasons for stated extra fields on
/// Anthropic content blocks and their sources (wave 84
/// batch D), recursing into `tool_result` /
/// `search_result` content and a content-source
/// document's nested blocks. `system` names the
/// top-level system blocks in the reason. Empty means
/// every stated key is one the translator reads or
/// already gates (`caller`, `cache_control`,
/// `citations`, …).
fn block_extra_reasons(blocks: &[Value], system: bool) -> Vec<String> {
    fn collect(blocks: &[Value], system: bool, reasons: &mut Vec<String>) {
        for block in blocks {
            let kind = block.get("type").and_then(Value::as_str).unwrap_or("");
            let Some(allowed) = block_allowed_keys(kind) else {
                continue;
            };
            if let Some(obj) = block.as_object() {
                for (key, value) in obj {
                    if stated(value)
                        && !key.starts_with("_vibe_")
                        && !allowed.contains(&key.as_str())
                    {
                        let scope = if system { "system block" } else { "block" };
                        reasons.push(format!(
                            "{scope} field `{}`",
                            vibe_router_core::capped_echo(key)
                        ));
                    }
                }
            }
            if matches!(kind, "image" | "document") {
                if let Some(source) = block.get("source").and_then(Value::as_object) {
                    let source_type = source.get("type").and_then(Value::as_str).unwrap_or("");
                    let allowed = source_allowed_keys(kind, source_type);
                    for (key, value) in source {
                        if stated(value)
                            && !key.starts_with("_vibe_")
                            && !allowed.contains(&key.as_str())
                        {
                            reasons.push(format!(
                                "source field `{}`",
                                vibe_router_core::capped_echo(key)
                            ));
                        }
                    }
                    if kind == "document" && source_type == "content" {
                        if let Some(nested) = source.get("content").and_then(Value::as_array) {
                            collect(nested, false, reasons);
                        }
                    }
                }
            }
            if matches!(kind, "tool_result" | "search_result") {
                if let Some(nested) = block.get("content").and_then(Value::as_array) {
                    collect(nested, false, reasons);
                }
            }
        }
    }
    let mut reasons = Vec::new();
    collect(blocks, system, &mut reasons);
    reasons
}

/// Record one Anthropic-only reason, deduplicated and
/// capped: the refusal message names the actual
/// offending fields, and a hostile request minting
/// thousands of unknown fields must not mint a
/// thousands-long message.
fn push_anthropic_only_reason(reasons: &mut Vec<String>, reason: String) {
    const MAX_REASONS: usize = 8;
    if reasons.len() < MAX_REASONS && !reasons.contains(&reason) {
        reasons.push(reason);
    }
}

/// Anthropic `system` (string or block array) → canonical system
/// message. Cache breakpoints ride on the content parts; a system
/// carrying non-text blocks is also preserved verbatim in
/// `_vibe_system_blocks` for Anthropic upstreams.
fn translate_system(system: &Value, verbatim: &mut Option<Value>) -> Option<Value> {
    if let Some(s) = system.as_str() {
        if s.is_empty() {
            return None;
        }
        return Some(json!({"role": "system", "content": s}));
    }
    let blocks = system.as_array()?;
    let mut parts: Vec<Value> = Vec::new();
    let mut has_cache_control = false;
    // A block/source extra field rides only the verbatim
    // system blocks (wave 84 batch D).
    let mut has_non_text = !block_extra_reasons(blocks, true).is_empty();
    for block in blocks {
        match block.get("type").and_then(Value::as_str).unwrap_or("") {
            "text" => {
                // Citations ride only the verbatim system
                // blocks (wave 83 batch D): without this a
                // cited system text block lost them even
                // Anthropic-to-Anthropic.
                if block.get("citations").is_some_and(|v| !v.is_null()) {
                    has_non_text = true;
                }
                if let Some(t) = block.get("text").and_then(Value::as_str) {
                    if t.is_empty() && block.get("cache_control").is_none() {
                        continue;
                    }
                    let mut part = json!({"type": "text", "text": t});
                    copy_cache_control(block, &mut part);
                    has_cache_control |= part.get("cache_control").is_some();
                    parts.push(part);
                }
            }
            _ => {
                has_non_text = true;
                // A document's `context` is prompt text an
                // OpenAI-shaped upstream should still see, exactly
                // as in a user turn.
                if block.get("type").and_then(Value::as_str) == Some("document") {
                    if let Some(context) = block.get("context").and_then(Value::as_str) {
                        if !context.is_empty() {
                            parts.push(json!({"type": "text", "text": context}));
                        }
                    }
                }
                if let Some(part) = translate_user_block(block) {
                    parts.push(part);
                }
                nested_document_media_parts(block, &mut parts);
            }
        }
    }
    if has_non_text {
        *verbatim = Some(system.clone());
    }
    if parts.is_empty() {
        return None;
    }
    if !has_cache_control && !has_non_text {
        let text = parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n");
        if text.is_empty() {
            return None;
        }
        return Some(json!({"role": "system", "content": text}));
    }
    Some(json!({"role": "system", "content": parts}))
}

/// Whether an Anthropic message's blocks contain anything the
/// canonical shape cannot faithfully represent, so the original
/// blocks must ride along in `_vibe_anthropic_blocks` for an
/// Anthropic upstream. Plain text/image/tool turns do not pay the
/// duplication.
fn message_needs_preservation(role: &str, blocks: &[Value]) -> bool {
    // A block/source extra field has no canonical
    // spelling (wave 84 batch D): preserve verbatim.
    if !block_extra_reasons(blocks, false).is_empty() {
        return true;
    }
    let mut saw_text = false;
    let mut saw_tool_result = false;
    for block in blocks {
        match block.get("type").and_then(Value::as_str).unwrap_or("") {
            "text" => {
                saw_text = true;
                if block.get("citations").is_some() {
                    return true;
                }
            }
            "image" => {
                // A Files-API image has no canonical shape, and an
                // image in an assistant turn cannot be represented
                // either: preserve both verbatim.
                if role == "assistant"
                    || block
                        .get("source")
                        .and_then(|src| src.get("type"))
                        .and_then(Value::as_str)
                        != Some("base64")
                        && block
                            .get("source")
                            .and_then(|src| src.get("type"))
                            .and_then(Value::as_str)
                            != Some("url")
                {
                    return true;
                }
            }
            "tool_use" => {
                // `caller` (wave 80 batch B) has no
                // canonical spelling: without preservation
                // it was lost even Anthropic-to-Anthropic.
                if block.get("cache_control").is_some()
                    || block.get("caller").is_some_and(|v| !v.is_null())
                    || !block.get("input").is_some_and(Value::is_object)
                {
                    return true;
                }
            }
            "tool_result" => {
                saw_tool_result = true;
                if block.get("is_error").and_then(Value::as_bool) == Some(true)
                    || block.get("cache_control").is_some()
                {
                    return true;
                }
                // Images inside a tool_result move to a following
                // user message canonically; verbatim keeps them
                // inside the result where Anthropic put them.
                if let Some(parts) = block.get("content").and_then(Value::as_array) {
                    if parts
                        .iter()
                        .any(|p| p.get("type").and_then(Value::as_str) != Some("text"))
                    {
                        return true;
                    }
                }
            }
            // thinking / redacted_thinking (signatures!), document,
            // search_result, server-tool blocks, and anything this
            // translator does not know: preserve, never drop.
            _ => return true,
        }
    }
    // Mixed [text, tool_result] ordering cannot survive the canonical
    // split into tool + user messages.
    role != "assistant" && saw_text && saw_tool_result
}

/// Mark the canonical messages of one turn as carrying
/// the verbatim Anthropic blocks (and any message-level
/// extra fields) for an Anthropic upstream.
fn mark_preserved(
    out: &mut [Value],
    turn: usize,
    role: &str,
    blocks: Vec<Value>,
    message_fields: &serde_json::Map<String, Value>,
) {
    for (i, msg) in out.iter_mut().enumerate() {
        msg["_vibe_turn"] = json!(turn);
        if i == 0 {
            msg["_vibe_anthropic_blocks"] = Value::Array(blocks.clone());
            msg["_vibe_anthropic_role"] = json!(role);
            if !message_fields.is_empty() {
                msg["_vibe_anthropic_message_fields"] = Value::Object(message_fields.clone());
            }
        }
    }
}

/// Translate one Anthropic message (string or block array) into OpenAI messages.
/// `message_fields` are the message object's stated
/// extra fields (wave 84 batch D): they force verbatim
/// preservation so an Anthropic upstream receives the
/// message object whole.
fn translate_message(
    role: &str,
    content: &Value,
    turn: usize,
    message_fields: &serde_json::Map<String, Value>,
    out: &mut Vec<Value>,
) {
    let start = out.len();
    // Plain string content.
    if let Some(s) = content.as_str() {
        out.push(json!({"role": role, "content": s}));
        if !message_fields.is_empty() {
            let blocks = if s.is_empty() {
                Vec::new()
            } else {
                vec![json!({"type": "text", "text": s})]
            };
            mark_preserved(&mut out[start..], turn, role, blocks, message_fields);
        }
        return;
    }

    let Some(blocks) = content.as_array() else {
        let text = extract_text_content(content);
        out.push(json!({"role": role, "content": text}));
        if !message_fields.is_empty() {
            let blocks = if text.is_empty() {
                Vec::new()
            } else {
                vec![json!({"type": "text", "text": text})]
            };
            mark_preserved(&mut out[start..], turn, role, blocks, message_fields);
        }
        return;
    };

    if role == "assistant" {
        translate_assistant_message(blocks, out);
    } else {
        translate_user_message(role, blocks, out);
    }

    if out.len() == start && (!blocks.is_empty() || !message_fields.is_empty()) {
        // A turn whose blocks produced nothing canonical (e.g. only
        // an unknown block type) must not vanish from the history;
        // an empty turn carrying message extra fields needs a
        // canonical carrier for the preservation markers.
        out.push(json!({
            "role": role,
            "content": if blocks.is_empty() {
                ""
            } else {
                "[unsupported Anthropic content block]"
            }
        }));
    }

    if message_needs_preservation(role, blocks) || !message_fields.is_empty() {
        mark_preserved(
            &mut out[start..],
            turn,
            role,
            blocks.to_vec(),
            message_fields,
        );
    }
}

fn translate_assistant_message(blocks: &[Value], out: &mut Vec<Value>) {
    let mut text_parts: Vec<Value> = Vec::new();
    let mut thinking_parts: Vec<String> = Vec::new();
    let mut tool_calls = Vec::new();
    for block in blocks {
        match block.get("type").and_then(Value::as_str).unwrap_or("") {
            "text" => {
                if let Some(t) = block.get("text").and_then(Value::as_str) {
                    let mut part = json!({"type": "text", "text": t});
                    copy_cache_control(block, &mut part);
                    text_parts.push(part);
                }
            }
            "thinking" => {
                if let Some(t) = block.get("thinking").and_then(Value::as_str) {
                    thinking_parts.push(t.to_string());
                }
            }
            "redacted_thinking" => {
                // Opaque by design; the verbatim blocks carry it to
                // Anthropic upstreams. Nothing readable to surface.
            }
            "tool_use" => {
                let id = block.get("id").and_then(Value::as_str).unwrap_or_default();
                let name = block
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let input = block.get("input").cloned().unwrap_or(json!({}));
                let mut call = json!({
                    "id": id,
                    "type": "function",
                    "function": {
                        "name": name,
                        "arguments": serde_json::to_string(&input).unwrap_or_else(|_| "{}".into()),
                    }
                });
                copy_cache_control(block, &mut call);
                tool_calls.push(call);
            }
            _ => {}
        }
    }
    if text_parts.is_empty() && thinking_parts.is_empty() && tool_calls.is_empty() {
        return;
    }
    let has_cache_control = text_parts.iter().any(|p| p.get("cache_control").is_some());
    let text = text_parts
        .iter()
        .filter_map(|p| p.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n");
    let mut msg = json!({"role": "assistant"});
    msg["content"] = if has_cache_control {
        json!(text_parts)
    } else if text.is_empty() && !tool_calls.is_empty() {
        Value::Null
    } else {
        // A thinking-only turn gets `content: ""`, never
        // `content: null` with no tool_calls (a shape several
        // OpenAI-shaped upstreams reject outright).
        json!(text)
    };
    if !thinking_parts.is_empty() {
        msg["reasoning_content"] = json!(thinking_parts.join("\n"));
    }
    if !tool_calls.is_empty() {
        msg["tool_calls"] = json!(tool_calls);
    }
    out.push(msg);
}

fn translate_user_message(role: &str, blocks: &[Value], out: &mut Vec<Value>) {
    // User (or other) role: text/image/document parts plus
    // tool_result blocks, in the order the client wrote them. A
    // mixed [text, tool_result, text] turn keeps that sequence
    // canonically (user, tool, user) instead of collapsing all
    // text after the tool replies.
    let mut user_parts: Vec<Value> = Vec::new();
    let mut has_non_text = false;
    // Flush the pending user segment as one canonical message.
    fn flush(role: &str, parts: &mut Vec<Value>, has_non_text: &mut bool, out: &mut Vec<Value>) {
        if parts.is_empty() {
            return;
        }
        if !*has_non_text {
            // Collapse to a plain string when it is text-only
            // (max compatibility).
            let text = parts
                .iter()
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n");
            out.push(json!({"role": role, "content": text}));
        } else {
            out.push(json!({"role": role, "content": std::mem::take(parts)}));
        }
        parts.clear();
        *has_non_text = false;
    }
    for block in blocks {
        match block.get("type").and_then(Value::as_str).unwrap_or("") {
            "tool_result" => {
                flush(role, &mut user_parts, &mut has_non_text, out);
                let tool_call_id = block
                    .get("tool_use_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let result_content = block.get("content").unwrap_or(&Value::Null);
                // Base64 documents below are extracted as file
                // parts, so their text form must not also leave a
                // "[document]" placeholder behind.
                let result_text = extract_text_content_inner(result_content, true);
                let mut tool_msg = json!({
                    "role": "tool",
                    "tool_call_id": tool_call_id,
                    "content": result_text,
                });
                if block.get("is_error").and_then(Value::as_bool) == Some(true) {
                    tool_msg["_vibe_is_error"] = json!(true);
                }
                copy_cache_control(block, &mut tool_msg);
                out.push(tool_msg);
                // Images and base64 documents inside a tool_result
                // (e.g. a screenshot or report tool) must not be
                // dropped: an OpenAI tool message cannot carry
                // image_url/file parts, so they ride in the
                // following user segment. This also makes images
                // visible to the vision capability filter, which
                // scans user content parts. File/url documents stay
                // gated to Anthropic format (their text form keeps
                // the placeholder); media nested in a content-source
                // document extracts the same way.
                if let Some(parts) = result_content.as_array() {
                    let before = user_parts.len();
                    for part in parts {
                        match part.get("type").and_then(Value::as_str).unwrap_or("") {
                            "image" => {
                                if let Some(image) = translate_image_block(part) {
                                    user_parts.push(image);
                                }
                            }
                            "document"
                                if part
                                    .get("source")
                                    .and_then(|src| src.get("type"))
                                    .and_then(Value::as_str)
                                    == Some("base64") =>
                            {
                                let mut file = translate_document_block(part);
                                copy_cache_control(part, &mut file);
                                user_parts.push(file);
                            }
                            "document" => {
                                nested_document_media_parts(part, &mut user_parts);
                            }
                            _ => {}
                        }
                    }
                    has_non_text |= user_parts.len() > before;
                }
            }
            _ => {
                // A document's `context` is prompt text an
                // OpenAI-shaped upstream should still see.
                if block.get("type").and_then(Value::as_str) == Some("document") {
                    if let Some(context) = block.get("context").and_then(Value::as_str) {
                        if !context.is_empty() {
                            user_parts.push(json!({"type": "text", "text": context}));
                        }
                    }
                }
                if let Some(part) = translate_user_block(block) {
                    has_non_text |= part.get("type").and_then(Value::as_str) != Some("text")
                        || part.get("cache_control").is_some();
                    user_parts.push(part);
                }
                // Media nested in a content-source document cannot
                // ride in its text part; extract it alongside.
                let before = user_parts.len();
                nested_document_media_parts(block, &mut user_parts);
                has_non_text |= user_parts.len() > before;
            }
        }
    }
    flush(role, &mut user_parts, &mut has_non_text, out);
}

/// Media nested inside a content-source document, extracted as
/// canonical parts. The document itself translates to a text part
/// (its nested text), which cannot carry an image or a base64
/// document; without extraction they would silently drop toward
/// an OpenAI-shaped upstream. Nested file/url documents are not
/// extracted — the require-Anthropic gate covers them, exactly
/// like top-level ones in a tool_result — and a nested text
/// document's data already rides in the text part. No-op for any
/// block that is not a content-source document.
fn nested_document_media_parts(block: &Value, out: &mut Vec<Value>) {
    let Some(content) = block
        .get("source")
        .filter(|src| src.get("type").and_then(Value::as_str) == Some("content"))
        .and_then(|src| src.get("content"))
        .and_then(Value::as_array)
    else {
        return;
    };
    for part in content {
        match part.get("type").and_then(Value::as_str).unwrap_or("") {
            "image" => {
                if let Some(image) = translate_image_block(part) {
                    out.push(image);
                }
            }
            "document" => match part
                .get("source")
                .and_then(|src| src.get("type"))
                .and_then(Value::as_str)
            {
                Some("base64") => {
                    let mut file = translate_document_block(part);
                    copy_cache_control(part, &mut file);
                    out.push(file);
                }
                Some("content") => nested_document_media_parts(part, out),
                _ => {}
            },
            _ => {}
        }
    }
}

/// One non-tool Anthropic content block → canonical OpenAI part.
/// Unknown block types become a visible placeholder text part (the
/// verbatim blocks preserve them for Anthropic upstreams) rather
/// than vanishing.
fn translate_user_block(block: &Value) -> Option<Value> {
    let kind = block.get("type").and_then(Value::as_str).unwrap_or("");
    let mut part = match kind {
        "text" => {
            let t = block.get("text").and_then(Value::as_str)?;
            json!({"type": "text", "text": t})
        }
        "image" => translate_image_block(block)?,
        "document" => translate_document_block(block),
        "search_result" => {
            let title = block.get("title").and_then(Value::as_str).unwrap_or("");
            let source = block.get("source").and_then(Value::as_str).unwrap_or("");
            let body = extract_text_content(block.get("content").unwrap_or(&Value::Null));
            let mut text = String::new();
            if !title.is_empty() {
                text.push_str(title);
            }
            if !source.is_empty() {
                if !text.is_empty() {
                    text.push_str(" (");
                    text.push_str(source);
                    text.push(')');
                } else {
                    text.push_str(source);
                }
            }
            if !body.is_empty() {
                if !text.is_empty() {
                    text.push_str("\n\n");
                }
                text.push_str(&body);
            }
            json!({"type": "text", "text": text})
        }
        _ => json!({
            "type": "text",
            "text": format!("[unsupported Anthropic content block: {kind}]")
        }),
    };
    copy_cache_control(block, &mut part);
    Some(part)
}

/// Anthropic `document` block → OpenAI `file` part. Every source
/// shape Anthropic defines maps onto the file part; an unrecognized
/// source degrades to a visible placeholder (verbatim preservation
/// still carries the original to Anthropic upstreams), never to a
/// silently dropped turn.
fn translate_document_block(block: &Value) -> Value {
    let title = block.get("title").and_then(Value::as_str);
    let source = block.get("source").cloned().unwrap_or(Value::Null);
    let kind = source.get("type").and_then(Value::as_str).unwrap_or("");
    let filename = title.unwrap_or("document.pdf").to_string();
    match kind {
        "base64" => {
            let media = source
                .get("media_type")
                .and_then(Value::as_str)
                .unwrap_or("application/pdf");
            let data = source.get("data").and_then(Value::as_str).unwrap_or("");
            json!({"type": "file", "file": {
                "filename": filename,
                "file_data": format!("data:{media};base64,{data}")
            }})
        }
        "text" => {
            let data = source.get("data").and_then(Value::as_str).unwrap_or("");
            let media = source
                .get("media_type")
                .and_then(Value::as_str)
                .unwrap_or("text/plain");
            json!({"type": "file", "file": {
                "filename": if title.is_some() { filename } else { "document.txt".to_string() },
                "file_data": format!("data:{media};base64,{}", base64_encode(data.as_bytes()))
            }})
        }
        "url" => {
            let url = source.get("url").and_then(Value::as_str).unwrap_or("");
            json!({"type": "file", "file": {"filename": filename, "file_data": url}})
        }
        "file" => {
            let file_id = source.get("file_id").and_then(Value::as_str).unwrap_or("");
            json!({"type": "file", "file": {"filename": filename, "file_id": file_id}})
        }
        "content" => {
            // A document whose content is itself blocks: surface the
            // text so an OpenAI-shaped upstream can read it. Every
            // caller extracts the nested media alongside this part
            // (`nested_document_media_parts`), so a nested base64
            // document leaves no "[document]" placeholder here.
            let text =
                extract_text_content_inner(source.get("content").unwrap_or(&Value::Null), true);
            json!({"type": "text", "text": text})
        }
        _ => json!({
            "type": "text",
            "text": format!("[unsupported document source: {kind}]")
        }),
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
        "file" => {
            // No OpenAI image_url shape for a Files-API id; keep it
            // visible instead of dropping the image silently. The
            // verbatim blocks preserve it for Anthropic upstreams.
            let file_id = source.get("file_id").and_then(Value::as_str).unwrap_or("");
            return Some(json!({
                "type": "text",
                "text": format!("[image file_id: {file_id}]")
            }));
        }
        _ => {
            return Some(json!({
                "type": "text",
                "text": format!("[unsupported image source: {kind}]")
            }));
        }
    };
    let mut part = json!({"type": "image_url", "image_url": {"url": url}});
    copy_cache_control(block, &mut part);
    Some(part)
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
///
/// Stop-reason precedence: `length` always wins (`max_tokens`) — a
/// truncated tool call must never be masked as a callable `tool_use`
/// — then refusal/content-filter, then an `error` finish, then
/// the translator finish lock (`end_turn`, wave 60), then pause, then a real tool call (so a complete call under a
/// `stop` finish still ends `tool_use`, wave 57 batch B), then a
/// stop sequence, then `end_turn`.
pub fn openai_to_anthropic_response(openai: &Value, model_name: &str) -> Value {
    openai_to_anthropic_response_with_stops(openai, model_name, &[])
}

/// As above, with the request's stop sequences: some upstreams
/// report the matched stop only by leaving it at the content
/// tail (or as vLLM-style `matched_stop`). When finish_reason is
/// `stop` and the text ends with a requested stop string, report
/// `stop_reason: "stop_sequence"` with that string — evidence,
/// never a guess among candidates.
pub fn openai_to_anthropic_response_with_stops(
    openai: &Value,
    model_name: &str,
    requested_stops: &[String],
) -> Value {
    let id = openai
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("chatcmpl-default");
    let choice = first_usable_choice(openai);
    let message = choice
        .and_then(|c| c.get("message"))
        .cloned()
        .unwrap_or(json!({}));
    // Trimmed (wave 72 audit, mirroring the wave-71
    // streaming trim): a padded `" error "` / `" length "`
    // is the label it states, and exact-matching it beside
    // a complete call reported callable `tool_use`.
    let finish_reason = choice
        .and_then(|c| c.get("finish_reason"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|f| !f.is_empty())
        .unwrap_or("stop");
    // Wave 60 audit: honor the translator finish lock — a
    // non-allowlisted terminal label mapped to `stop`
    // (Gemini `OTHER`) beside a complete call ends
    // `end_turn`, never re-promoted to callable `tool_use`
    // on tool presence. The marker itself is never copied
    // into the Anthropic output.
    let finish_locked = choice.is_some_and(crate::finish::choice_finish_locked);
    let mut stop_sequence = if finish_locked {
        None
    } else {
        choice
            .and_then(|c| c.get("stop_sequence").or_else(|| c.get("matched_stop")))
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    if stop_sequence.is_none()
        && !finish_locked
        && finish_reason == "stop"
        && !requested_stops.is_empty()
    {
        let text = message_text(&message);
        stop_sequence = requested_stops
            .iter()
            .filter(|s| !s.is_empty() && text.ends_with(s.as_str()))
            .max_by_key(|s| s.len())
            .cloned();
    }

    let mut content_blocks = Vec::new();

    // Thinking first: verbatim preserved blocks when the canonical
    // message carries them, else the reasoning text as one block.
    if let Some(blocks) = message
        .get("_vibe_thinking_blocks")
        .and_then(Value::as_array)
    {
        content_blocks.extend(blocks.iter().cloned());
    } else if let Some(reasoning) = reasoning_text(&message) {
        if !reasoning.is_empty() {
            content_blocks.push(json!({
                "type": "thinking",
                "thinking": reasoning,
                "signature": ""
            }));
        }
    }

    // Server-tool blocks preserved verbatim from an Anthropic
    // upstream: restore them as themselves, never as callable
    // tool_use. They precede the text they informed; the
    // placeholder text canonical form carried for OpenAI clients
    // is removed so it does not duplicate beside the real block.
    let server_blocks: Vec<Value> = message
        .get("_vibe_server_blocks")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    content_blocks.extend(server_blocks.iter().cloned());
    let placeholders: Vec<String> = server_blocks.iter().map(server_tool_placeholder).collect();
    let text = message_text(&message)
        .lines()
        .filter(|line| !placeholders.iter().any(|ph| ph == line))
        .collect::<Vec<_>>()
        .join("\n");
    // Cited text blocks preserved verbatim (citations have no
    // canonical shape); they replace the synthesized text block.
    if let Some(blocks) = message.get("_vibe_text_blocks").and_then(Value::as_array) {
        content_blocks.extend(blocks.iter().cloned());
    } else if !text.is_empty() {
        content_blocks.push(json!({"type": "text", "text": text}));
    }
    // A refusal is text the client must see, with stop_reason
    // `refusal` — not an empty `end_turn`.
    let refusal = message
        .get("refusal")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !refusal.is_empty() && refusal != text {
        content_blocks.push(json!({"type": "text", "text": refusal}));
    }

    let mut has_tool_use = false;
    // Legacy `function_call` is a tool call in older spelling.
    let legacy_call;
    let tool_calls_owned;
    let tool_calls: &[Value] = match message.get("tool_calls").and_then(Value::as_array) {
        Some(calls) => calls,
        None => {
            legacy_call = message.get("function_call").and_then(|call| {
                let name = call.get("name").and_then(Value::as_str).unwrap_or_default();
                if name.is_empty() {
                    None
                } else {
                    Some(json!({
                        "id": format!("call_{name}"),
                        "type": "function",
                        "function": {"name": name, "arguments": call.get("arguments").cloned().unwrap_or(json!("{}"))}
                    }))
                }
            });
            tool_calls_owned = legacy_call.into_iter().collect::<Vec<_>>();
            &tool_calls_owned
        }
    };
    {
        for (i, tc) in tool_calls.iter().enumerate() {
            let tc_id_owned;
            let tc_id = match tc.get("id").and_then(Value::as_str) {
                Some(id) if !id.is_empty() => id,
                _ => {
                    tc_id_owned = format!("toolu_{i}");
                    &tc_id_owned
                }
            };
            let func = tc.get("function").cloned().unwrap_or(json!({}));
            let name = func.get("name").and_then(Value::as_str).unwrap_or_default();
            if name.is_empty() {
                // A nameless call is not a callable tool_use
                // (streaming parity): surface it as incomplete
                // text and never promote the stop reason.
                let raw = match func.get("arguments") {
                    Some(Value::String(s)) => s.clone(),
                    Some(other) => other.to_string(),
                    None => String::new(),
                };
                content_blocks.push(json!({
                    "type": "text",
                    "text": format!("[incomplete tool call: ({raw})]")
                }));
                continue;
            }
            match parse_tool_arguments(func.get("arguments")) {
                ToolArguments::Object(input) => {
                    content_blocks.push(
                        json!({"type": "tool_use", "id": tc_id, "name": name, "input": input}),
                    );
                    has_tool_use = true;
                }
                ToolArguments::NonObject(value) => {
                    // `input` must be an object; wrap rather than
                    // emit a shape Anthropic clients reject.
                    content_blocks.push(json!({
                        "type": "tool_use", "id": tc_id, "name": name,
                        "input": {"value": value}
                    }));
                    has_tool_use = true;
                }
                ToolArguments::Unparseable(raw) => {
                    // Truncated/garbled arguments: never fabricate a
                    // callable `tool_use` with `input: {}`. Surface
                    // the partial call as text; the stop reason
                    // (max_tokens when truncated) tells the client
                    // it is incomplete.
                    content_blocks.push(json!({
                        "type": "text",
                        "text": format!("[incomplete tool call: {name}({raw})]")
                    }));
                }
            }
        }
    }

    if content_blocks.is_empty() {
        content_blocks.push(json!({"type": "text", "text": ""}));
    }

    let stated_stop_reason = choice
        .and_then(|c| c.get("stop_reason"))
        .and_then(Value::as_str)
        .map(str::trim);
    let pause_turn = stated_stop_reason == Some("pause_turn");
    let context_window_exceeded = stated_stop_reason == Some("model_context_window_exceeded");
    let stop_reason = if context_window_exceeded {
        "model_context_window_exceeded"
    } else if finish_reason == "length" {
        "max_tokens"
    } else if finish_reason == "content_filter" || !refusal.is_empty() {
        "refusal"
    } else if finish_reason == "error" {
        // An error finish wins over a tool call in the body:
        // the terminal label must not read as callable.
        "end_turn"
    } else if finish_locked {
        // Locked terminal label (wave 60 audit): end_turn
        // over any tool call in the body, exactly like an
        // error finish.
        "end_turn"
    } else if pause_turn {
        // Server-tool turn paused mid-flight: the client resumes
        // by sending the content back; end_turn would end it.
        "pause_turn"
    } else if has_tool_use {
        "tool_use"
    } else if stop_sequence.is_some() {
        "stop_sequence"
    } else {
        "end_turn"
    };

    // Usage semantics differ: the canonical prompt total
    // *includes* cached tokens; Anthropic `input_tokens`
    // *excludes* cache reads and creations, which are
    // reported separately. Subtract, or a cache-heavy
    // prompt is double-counted by Anthropic clients. One
    // canonical reader for every spelling (wave 78 audit:
    // input/output-stated usage reported 0/0 here).
    let usage_src = openai.get("usage");
    let canonical = usage_src.map(vibe_router_core::read_canonical_usage);
    let prompt_tokens = canonical.and_then(|u| u.prompt_tokens);
    let completion_tokens = canonical.and_then(|u| u.completion_tokens);
    let read = canonical.map(|u| u.cache_read_input_tokens).unwrap_or(0);
    let creation = canonical
        .map(|u| u.cache_creation_input_tokens)
        .unwrap_or(0);
    // Unknown sides are omitted, never fabricated zeros
    // (wave 80 batch B: absent usage reported 0/0 and
    // partial 10/0 beside a recorded cost). The usage
    // object itself stays — the Anthropic schema and
    // Claude Code expect it, and the stream path already
    // omits unknown sides the same way (`message_start`
    // carries no usage, `message_delta` only stated
    // sides). Stated zeros stay reported zeros.
    // Unreadable/absurd bill (wave 83 batch D, wave 88
    // batch C): booking treats it as unpriced, but the
    // readable side still emits — the canonical reader
    // only surfaces readable counts, and normalize drops
    // any absurd field it constructed. Nothing readable
    // leaves the empty object below.
    let mut usage = json!({});
    if let Some(prompt_tokens) = prompt_tokens {
        usage["input_tokens"] = json!(prompt_tokens.saturating_sub(read).saturating_sub(creation));
    }
    if let Some(completion_tokens) = completion_tokens {
        usage["output_tokens"] = json!(completion_tokens);
    }
    if read > 0 {
        usage["cache_read_input_tokens"] = json!(read);
    }
    if creation > 0 {
        usage["cache_creation_input_tokens"] = json!(creation);
    }
    if let Some(breakdown) = usage_src.and_then(|u| u.get("cache_creation")) {
        usage["cache_creation"] = breakdown.clone();
    }
    if let Some(server_tool_use) = usage_src.and_then(|u| u.get("server_tool_use")) {
        usage["server_tool_use"] = server_tool_use.clone();
    }
    // Anthropic usage extras carried through canonical form.
    for field in ["service_tier", "inference_geo"] {
        if let Some(value) = usage_src.and_then(|u| u.get(field)) {
            if !value.is_null() {
                usage[field] = value.clone();
            }
        }
    }

    if !vibe_router_core::normalize_usage_object(&mut usage) {
        usage = json!({});
    }
    let mut response = json!({
        "id": if id.starts_with("msg_") { id.to_string() } else { format!("msg_{id}") },
        "type": "message",
        "role": "assistant",
        "content": content_blocks,
        "model": model_name,
        "stop_reason": stop_reason,
        "stop_sequence": stop_sequence,
        "usage": usage
    });
    if let Some(container) = openai.get("_vibe_container") {
        response["container"] = container.clone();
    }
    response
}

/// Synthesize a well-formed Anthropic SSE event sequence from a
/// complete (non-streaming) Anthropic message — the defensive
/// path for a stream request whose upstream answered plain JSON
/// after the server already committed to SSE headers (early
/// commit). Text/thinking/tool_use blocks replay as
/// start/delta/stop with their full payload in one delta; any
/// other block type replays as start/stop with the block as-is.
pub fn anthropic_response_to_stream_events(message: &Value) -> Vec<String> {
    let mut usage = message.get("usage").cloned().unwrap_or_else(|| json!({}));
    if !vibe_router_core::normalize_usage_object(&mut usage) {
        usage = json!({});
    }
    // Only stated sides ride (wave 80 batch B): an
    // unknown side replayed as 0 is the fabricated-zero
    // bug in stream spelling. `message_start` keeps its
    // protocol `output_tokens: 0` placeholder only when
    // the output side is actually known to follow.
    let input_tokens = usage.get("input_tokens").and_then(Value::as_u64);
    let output_tokens = usage.get("output_tokens").and_then(Value::as_u64);
    // Cache / server-tool usage rides both usage objects, as in
    // the real stream (message_start carries the input side,
    // message_delta the cumulative totals).
    let mut start_usage = json!({});
    if let Some(input_tokens) = input_tokens {
        start_usage["input_tokens"] = json!(input_tokens);
    }
    if output_tokens.is_some() {
        start_usage["output_tokens"] = json!(0);
    }
    let mut delta_usage = json!({});
    if let Some(output_tokens) = output_tokens {
        delta_usage["output_tokens"] = json!(output_tokens);
    }
    for field in [
        "cache_read_input_tokens",
        "cache_creation_input_tokens",
        "cache_creation",
        "server_tool_use",
        "service_tier",
        "inference_geo",
    ] {
        if let Some(value) = usage.get(field) {
            start_usage[field] = value.clone();
            delta_usage[field] = value.clone();
        }
    }
    // Recorded router cost is terminal-only: it rides
    // message_delta, never message_start.
    for field in ["cost", "cost_micros"] {
        if let Some(value) = usage.get(field) {
            delta_usage[field] = value.clone();
        }
    }
    let mut start_message = json!({
        "id": message.get("id").cloned().unwrap_or_else(|| json!("msg_unknown")),
        "type": "message",
        "role": "assistant",
        "model": message.get("model").cloned().unwrap_or_else(|| json!("")),
        "content": [],
        "stop_reason": null,
        "stop_sequence": null,
        "usage": start_usage,
    });
    if let Some(container) = message.get("container") {
        start_message["container"] = container.clone();
    }
    let mut out = vec![frame(
        "message_start",
        json!({"type": "message_start", "message": start_message}),
    )];
    let blocks = message
        .get("content")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for (index, block) in blocks.iter().enumerate() {
        let block_type = block.get("type").and_then(Value::as_str).unwrap_or("");
        let (start_block, deltas): (Value, Vec<Value>) = match block_type {
            "text" => {
                let mut deltas = vec![json!({
                    "type": "text_delta",
                    "text": block.get("text").and_then(Value::as_str).unwrap_or(""),
                })];
                if let Some(citations) = block.get("citations").and_then(Value::as_array) {
                    for citation in citations {
                        deltas.push(json!({
                            "type": "citations_delta",
                            "citation": citation,
                        }));
                    }
                }
                (json!({"type": "text", "text": ""}), deltas)
            }
            "thinking" => {
                let mut deltas = vec![json!({
                    "type": "thinking_delta",
                    "thinking": block.get("thinking").and_then(Value::as_str).unwrap_or(""),
                })];
                // The signature must round-trip or the client
                // cannot echo the thinking block next turn.
                if let Some(signature) = block.get("signature").and_then(Value::as_str) {
                    if !signature.is_empty() {
                        deltas.push(json!({
                            "type": "signature_delta",
                            "signature": signature,
                        }));
                    }
                }
                (
                    json!({"type": "thinking", "thinking": "", "signature": ""}),
                    deltas,
                )
            }
            "tool_use" => (
                json!({
                    "type": "tool_use",
                    "id": block.get("id").cloned().unwrap_or_else(|| json!("")),
                    "name": block.get("name").cloned().unwrap_or_else(|| json!("")),
                    "input": {},
                }),
                vec![json!({
                    "type": "input_json_delta",
                    "partial_json": block
                        .get("input")
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "{}".to_string()),
                })],
            ),
            _ => (block.clone(), Vec::new()),
        };
        out.push(frame(
            "content_block_start",
            json!({"type": "content_block_start", "index": index, "content_block": start_block}),
        ));
        for delta in deltas {
            out.push(frame(
                "content_block_delta",
                json!({"type": "content_block_delta", "index": index, "delta": delta}),
            ));
        }
        out.push(frame(
            "content_block_stop",
            json!({"type": "content_block_stop", "index": index}),
        ));
    }
    let mut delta = json!({
        "stop_reason": message
            .get("stop_reason")
            .cloned()
            .unwrap_or_else(|| json!("end_turn")),
        "stop_sequence": message.get("stop_sequence").cloned().unwrap_or(Value::Null),
    });
    if let Some(container) = message.get("container") {
        delta["container"] = container.clone();
    }
    out.push(frame(
        "message_delta",
        json!({
            "type": "message_delta",
            "delta": delta,
            "usage": delta_usage,
        }),
    ));
    out.push(frame("message_stop", json!({"type": "message_stop"})));
    out
}

/// Reasoning text from a canonical message/delta, preferring
/// `reasoning_content` over `reasoning` when both are present: some
/// providers send the same text under both names, and concatenating
/// them doubles the thinking (and its estimated tokens).
pub(crate) fn reasoning_text(obj: &Value) -> Option<String> {
    if let Some(t) = obj.get("reasoning_content").and_then(Value::as_str) {
        if !t.is_empty() {
            return Some(t.to_string());
        }
    }
    obj.get("reasoning")
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// Assistant text from a canonical message: a plain string, or an
/// array of content parts (`text`/`refusal` parts).
fn message_text(message: &Value) -> String {
    match message.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter(|p| {
                matches!(
                    p.get("type").and_then(Value::as_str),
                    Some("text") | Some("refusal")
                )
            })
            .filter_map(|p| {
                p.get("text")
                    .and_then(Value::as_str)
                    .or_else(|| p.get("refusal").and_then(Value::as_str))
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

// ---------------------------------------------------------------- streaming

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
    // Shared top-level-error predicate (wave 78 audit):
    // a bare `type: "error"` chunk is the error it states,
    // and `error: false` beside usable content is a
    // success envelope, not a stream error.
    if vibe_router_core::body_has_top_level_error(&parsed) {
        let err = parsed.get("error").cloned().unwrap_or_else(|| json!({}));
        let message = err
            .get("message")
            .and_then(Value::as_str)
            .or_else(|| err.as_str())
            .unwrap_or("upstream stream error");
        let err_type = err
            .get("type")
            .and_then(Value::as_str)
            .or_else(|| err.get("code").and_then(Value::as_str))
            .unwrap_or("api_error");
        out.extend(anthropic_stream_error_events_typed(
            state, message, err_type,
        ));
        return out;
    }

    if state.finish_pending && !crate::sse::chunk_is_pure_trailing_usage(&parsed) {
        // Post-terminal frame (wave 79 audit): content, a
        // second finish, and any usage riding them are
        // ignored whole — capturing that usage showed a
        // terminal bill the message never stated. Only
        // the pure trailing usage chunk (or an error,
        // handled above) may still arrive; [DONE]/stream
        // end flush with the best-known usage.
        return out;
    }

    // Capture provider-reported usage when present (final usage chunk).
    // The old code kept only `completion_tokens` and silently dropped the
    // input side, so the client never learned its prompt cost.
    let mut saw_usage = false;
    // A finish chunk's usage is final only when it
    // states both sides (wave 85 batch A): one-sided
    // defers for the trailing chunk stating the other
    // side, like no usage. Unreadable/absurd completes
    // at once: no side of it is emitted either way.
    let mut usage_final = false;
    if let Some(u) = parsed.get("usage") {
        // One canonical reader (wave 78 audit): the
        // input/output spelling captures too, with the
        // Anthropic cache fields added back into the
        // reported input total.
        let canonical = vibe_router_core::read_canonical_usage(u);
        saw_usage = canonical.stated;
        usage_final = (canonical.prompt_stated && canonical.completion_stated)
            || canonical.unreadable
            || canonical.absurd;
        // Unreadable/absurd (wave 83 batch D): the chunk
        // still completes the deferred terminal, but no
        // side of it is emitted — booking's accumulator
        // saw the canonical chunk and books unpriced.
        let capture_usage = !(canonical.unreadable || canonical.absurd);
        let sat = |v: u64| u32::try_from(v).unwrap_or(u32::MAX);
        if capture_usage {
            if let Some(p) = canonical.prompt_tokens {
                state.reported_input_tokens = Some(sat(p));
            }
            if let Some(c) = canonical.completion_tokens {
                state.reported_output_tokens = Some(sat(c));
            }
            if canonical.cache_read_input_tokens > 0 {
                state.reported_cache_read = sat(canonical.cache_read_input_tokens);
            }
            // Wave 44 audit B6: a trailing 0 must not overwrite a
            // stated creation count (the cache-read guard above
            // already works this way).
            if canonical.cache_creation_input_tokens > 0 {
                state.reported_cache_creation = sat(canonical.cache_creation_input_tokens);
            }
            if let Some(v) = u.get("server_tool_use") {
                state.server_tool_use = Some(v.clone());
            }
            if let Some(v) = u.get("cache_creation") {
                state.cache_creation_breakdown = Some(v.clone());
            }
            if let Some(v) = u.get("service_tier").filter(|v| !v.is_null()) {
                state.usage_service_tier = Some(v.clone());
            }
            if let Some(v) = u.get("inference_geo").filter(|v| !v.is_null()) {
                state.usage_inference_geo = Some(v.clone());
            }
        }
    }
    if let Some(container) = parsed.get("_vibe_container") {
        state.container = Some(container.clone());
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

    let choice = select_stream_choice(&parsed, &mut state.locked_choice);
    let delta = choice.and_then(|c| c.get("delta"));

    // Reasoning delta -> thinking content block. `reasoning_content`
    // wins over `reasoning` when a provider sends both (same text,
    // two names — emitting both would double the thinking).
    if let Some(delta) = delta {
        if let Some(thinking) = reasoning_text(delta) {
            if !thinking.is_empty() {
                flush_pending_tools(state, &mut out);
                let idx = ensure_thinking_block(state, &mut out);
                state.count_output(&thinking);
                out.push(frame(
                    "content_block_delta",
                    json!({"type": "content_block_delta", "index": idx, "delta": {"type": "thinking_delta", "thinking": thinking}}),
                ));
            }
        }
        // A thinking signature forwarded by the Anthropic-upstream
        // converter rides the canonical delta as
        // `reasoning_signature`; hand it back as a signature_delta
        // so the client can echo the block verbatim next turn.
        if let Some(signature) = delta.get("reasoning_signature").and_then(Value::as_str) {
            if !signature.is_empty() {
                // Attach to the existing thinking block even if a
                // text block has since opened: the signature
                // belongs to that block, and reopening a second
                // thinking block would split the signed content.
                let idx = match state.thinking_block_index {
                    Some(idx) => idx,
                    None => ensure_thinking_block(state, &mut out),
                };
                out.push(frame(
                    "content_block_delta",
                    json!({"type": "content_block_delta", "index": idx, "delta": {"type": "signature_delta", "signature": signature}}),
                ));
            }
        }
        if let Some(data) = delta.get("redacted_thinking").and_then(Value::as_str) {
            flush_pending_tools(state, &mut out);
            close_open_block(state, &mut out);
            let idx = state.next_block_index;
            state.next_block_index += 1;
            out.push(frame(
                "content_block_start",
                json!({"type": "content_block_start", "index": idx, "content_block": {"type": "redacted_thinking", "data": data}}),
            ));
            state.current_open_block = Some(idx);
            close_open_block(state, &mut out);
        }
    }

    // Verbatim Anthropic blocks (server tools) preserved through
    // canonical form: replay start/delta/stop as themselves.
    if let Some(delta) = delta {
        if let Some(block) = delta.get("_vibe_anthropic_block") {
            let upstream_index = block
                .get("_vibe_index")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            // Bound upstream-controlled verbatim-block state like
            // tool calls: exceeding the cap fails the stream with
            // an error event instead of retaining more blocks.
            if !state.verbatim_blocks.contains_key(&upstream_index)
                && state.verbatim_blocks.len() >= MAX_TOOL_CALLS_PER_STREAM
            {
                out.extend(anthropic_stream_error_events(
                    state,
                    "upstream exceeded the per-stream server-tool block limit",
                ));
                return out;
            }
            flush_pending_tools(state, &mut out);
            close_open_block(state, &mut out);
            let mut start_block = block.clone();
            if let Some(obj) = start_block.as_object_mut() {
                obj.remove("_vibe_index");
            }
            let kind = start_block
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let idx = state.next_block_index;
            state.next_block_index += 1;
            state.verbatim_blocks.insert(
                upstream_index,
                VerbatimBlockState {
                    index: idx,
                    // Only a server_tool_use can receive later
                    // input deltas and need reopening; a result
                    // block is complete at start and may carry
                    // large content, so retain nothing for it
                    // (Null = no reopen payload).
                    start_block: if kind == "server_tool_use" {
                        start_block.clone()
                    } else {
                        Value::Null
                    },
                },
            );
            out.push(frame(
                "content_block_start",
                json!({"type": "content_block_start", "index": idx, "content_block": start_block}),
            ));
            state.current_open_block = Some(idx);
            // A server-tool result is complete at start; a
            // server_tool_use may still receive input deltas, so
            // only the result closes immediately.
            if kind.ends_with("_tool_result") {
                close_open_block(state, &mut out);
            }
        }
        if let Some(block_delta) = delta.get("_vibe_anthropic_block_delta") {
            let upstream_index = block_delta
                .get("index")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if let (Some(entry), Some(inner)) = (
                state.verbatim_blocks.get(&upstream_index).cloned(),
                block_delta.get("delta"),
            ) {
                // A delta for a block with no retained start
                // payload (a result block, complete at start)
                // arriving after it closed cannot reopen: drop it
                // rather than delta into a stopped index.
                let idx = if state.current_open_block == Some(entry.index) {
                    Some(entry.index)
                } else if entry.start_block.is_null() {
                    None
                } else {
                    // Another block closed this one since its start:
                    // reopen it under a fresh index with the start
                    // re-emitted, like an interleaved tool call.
                    // Delta-ing into the stopped index (the old
                    // behaviour) is a protocol violation strict
                    // clients reject.
                    close_open_block(state, &mut out);
                    let idx = state.next_block_index;
                    state.next_block_index += 1;
                    if let Some(stored) = state.verbatim_blocks.get_mut(&upstream_index) {
                        stored.index = idx;
                    }
                    out.push(frame(
                        "content_block_start",
                        json!({"type": "content_block_start", "index": idx,
                               "content_block": entry.start_block}),
                    ));
                    state.current_open_block = Some(idx);
                    Some(idx)
                };
                if let Some(idx) = idx {
                    out.push(frame(
                        "content_block_delta",
                        json!({"type": "content_block_delta", "index": idx, "delta": inner}),
                    ));
                }
            }
        }
        if let Some(citation) = delta.get("_vibe_citation") {
            let idx = match state.text_block_index {
                Some(idx) if state.current_open_block == Some(idx) => idx,
                _ => ensure_text_block(state, &mut out),
            };
            out.push(frame(
                "content_block_delta",
                json!({"type": "content_block_delta", "index": idx,
                       "delta": {"type": "citations_delta", "citation": citation}}),
            ));
        }
    }

    // Text delta -> text content block. A refusal delta is text
    // too, and is not dropped just because a (possibly empty)
    // content field is present beside it.
    let content_text = delta.and_then(|d| {
        d.get("content")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| {
                d.get("content").and_then(Value::as_array).map(|parts| {
                    parts
                        .iter()
                        .filter(|p| p.get("type").and_then(Value::as_str) == Some("text"))
                        .filter_map(|p| p.get("text").and_then(Value::as_str))
                        .collect::<Vec<_>>()
                        .join("")
                })
            })
    });
    let refusal_text = delta
        .and_then(|d| d.get("refusal"))
        .and_then(Value::as_str)
        .map(str::to_string);
    for text in [content_text, refusal_text].into_iter().flatten() {
        if !text.is_empty() {
            state.note_text(&text);
            flush_pending_tools(state, &mut out);
            let idx = ensure_text_block(state, &mut out);
            // Estimate output tokens at ~4 chars/token (the same rule the
            // SSE accumulator uses): counting one token per chunk
            // understated a long reply by orders of magnitude.
            state.count_output(&text);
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
            if let Some(message) = process_tool_delta(state, &mut out, tc) {
                out.extend(anthropic_stream_error_events(state, message));
                return out;
            }
        }
    }
    // Legacy `function_call` delta: same call, older spelling.
    if let Some(call) = delta.and_then(|d| d.get("function_call")) {
        let tc = json!({
            "index": 0,
            "function": {
                "name": call.get("name").cloned().unwrap_or(json!("")),
                "arguments": call.get("arguments").cloned().unwrap_or(json!("")),
            }
        });
        if let Some(message) = process_tool_delta(state, &mut out, &tc) {
            out.extend(anthropic_stream_error_events(state, message));
            return out;
        }
    }

    // Finish reason signals the end of the message. The content
    // block closes now, but the terminal message_delta/message_stop
    // defer until the trailing usage chunk (canonical include_usage
    // order: finish, then usage with `choices: []`, then [DONE]) —
    // unless this finish chunk itself carried the usage. Wave 44
    // audit B5: usage from an *earlier* chunk may be partial
    // (some providers stream running totals), so it must not
    // defeat the deferral; `[DONE]` / stream end still flush
    // with the best-known figures if no trailing usage lands.
    if let Some(reason) = choice
        .and_then(|c| c.get("finish_reason"))
        .and_then(Value::as_str)
        // Trimmed (wave 71 audit): a blank finish_reason
        // is no terminal evidence — closing the message
        // for it would fabricate the clean end the relay
        // refuses to count — and a padded `"error "` is
        // the error it states.
        .map(str::trim)
        .filter(|f| !f.is_empty())
    {
        // Wave 60 audit: the translator finish lock on the
        // terminal chunk — the label was mapped to `stop`
        // from outside the promotion allowlist, so it ends
        // `end_turn` over any tool_use block, with no
        // stop_sequence beside it.
        if choice.is_some_and(crate::finish::choice_finish_locked) {
            state.finish_locked = true;
            state.stop_sequence = None;
        } else if let Some(seq) = choice
            .and_then(|c| c.get("stop_sequence"))
            .and_then(Value::as_str)
        {
            state.stop_sequence = Some(seq.to_string());
        }
        let pause_turn = choice
            .and_then(|c| c.get("stop_reason"))
            .and_then(Value::as_str)
            .map(str::trim)
            == Some("pause_turn");
        // Wave 73 audit: restore the exact context-window
        // stop like the non-streaming converter; the
        // canonical `length` alone reported `max_tokens`
        // and lost the stated reason on streamed turns.
        let context_window_exceeded = choice
            .and_then(|c| c.get("stop_reason"))
            .and_then(Value::as_str)
            .map(str::trim)
            == Some("model_context_window_exceeded");
        state.stop_reason = match reason {
            _ if context_window_exceeded => "model_context_window_exceeded".to_string(),
            // A tool_calls finish with no tool call seen is not a
            // tool_use stop: the client would wait for a call
            // that does not exist.
            "tool_calls" | "function_call" if state.saw_tool_use_block && !state.finish_locked => {
                "tool_use".to_string()
            }
            // Length wins over any tool call in flight: the call is
            // truncated and must not read as callable.
            "length" => "max_tokens".to_string(),
            "content_filter" => "refusal".to_string(),
            // An error finish wins over a tool call already
            // emitted (and over pause/stop-sequence): the
            // terminal label must not read as callable.
            "error" => {
                state.finish_error = true;
                "end_turn".to_string()
            }
            // Locked label wins over pause/stop-sequence
            // and over the tool-presence promotion in
            // `finish_stream` (wave 60 audit).
            _ if state.finish_locked => "end_turn".to_string(),
            _ if pause_turn => "pause_turn".to_string(),
            _ if state.stop_sequence.is_some() => "stop_sequence".to_string(),
            _ => "end_turn".to_string(),
        };
        flush_pending_tools(state, &mut out);
        close_open_block(state, &mut out);
        if usage_final {
            finish_stream(state, &mut out);
        } else {
            state.finish_pending = true;
        }
    }

    out
}

/// Resolve the state key for one tool-call delta. Explicit `index`
/// wins; an index-less call keys by its id (parallel calls omitting
/// `index` must not merge into one another); an argument-only
/// continuation with neither continues the most recent call.
fn tool_key(state: &mut AnthropicStreamState, tc: &Value) -> u64 {
    if let Some(index) = tc.get("index").and_then(Value::as_u64) {
        return index;
    }
    if let Some(id) = tc.get("id").and_then(Value::as_str) {
        if !id.is_empty() {
            if let Some(&key) = state.synthetic_keys.get(id) {
                return key;
            }
            let key = state.next_synthetic_key;
            state.next_synthetic_key += 1;
            state.synthetic_keys.insert(id.to_string(), key);
            return key;
        }
    }
    let name = tc
        .get("function")
        .and_then(|f| f.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if name.is_empty() {
        if let Some(key) = state.last_tool_key {
            return key;
        }
    }
    let key = state.next_synthetic_key;
    state.next_synthetic_key += 1;
    key
}

/// True when `incoming` is a *different* call reusing an index:
/// both ids present and neither is a fragment/cumulative form of
/// the other — or the incoming id strictly extends the existing
/// one after that call's identity was already settled (block
/// opened, or a stable chunk passed): a settled call's id does
/// not grow, so a longer id with the old one as prefix is the
/// next call, not a cumulative fragment of this one.
fn is_new_call_id(existing: &ToolCallState, incoming: &str) -> bool {
    let existing_id = existing.id.as_str();
    if existing_id.is_empty() || incoming.is_empty() || existing_id == incoming {
        return false;
    }
    if !incoming.starts_with(existing_id) && !existing_id.starts_with(incoming) {
        return true;
    }
    (existing.block_index.is_some() || existing.identity_stable)
        && incoming.len() > existing_id.len()
        && incoming.starts_with(existing_id)
}

/// Merge one tool-call delta. Returns `Some(message)` when an
/// upstream-controlled size cap (see `MAX_TOOL_CALLS_PER_STREAM`)
/// is exceeded: the caller fails the stream with that error
/// instead of retaining more state.
fn process_tool_delta(
    state: &mut AnthropicStreamState,
    out: &mut Vec<String>,
    tc: &Value,
) -> Option<&'static str> {
    let func = tc.get("function");
    let incoming_id = tc.get("id").and_then(Value::as_str).unwrap_or("");
    let incoming_name = func
        .and_then(|f| f.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("");
    // Arguments arrive as a JSON string, or occasionally as an
    // already-decoded object: serialize the object instead of
    // discarding it (the non-stream parser accepts both).
    let args_owned;
    let args = match func.and_then(|f| f.get("arguments")) {
        Some(Value::String(s)) => s.as_str(),
        Some(Value::Null) | None => "",
        Some(other) => {
            args_owned = other.to_string();
            &args_owned
        }
    };
    // Length caps before `tool_key`: an index-less id becomes a
    // `synthetic_keys` map key verbatim.
    if incoming_id.len() > MAX_TOOL_ID_BYTES || incoming_name.len() > MAX_TOOL_NAME_BYTES {
        return Some("upstream tool-call id/name exceeded the per-stream size limit");
    }
    let key = tool_key(state, tc);
    state.last_tool_key = Some(key);

    // The same index reused for a new call (a fresh id): finalize
    // the old call — closing its block — before starting the new
    // one, instead of merging two distinct calls into one block.
    if let Some(existing) = state.tool_calls.get(&key) {
        if is_new_call_id(existing, incoming_id) {
            flush_tool(state, out, key);
            close_open_block(state, out);
            state.tool_calls.remove(&key);
            state.tool_order.retain(|k| *k != key);
        }
    }

    if !state.tool_calls.contains_key(&key) && state.tool_calls.len() >= MAX_TOOL_CALLS_PER_STREAM {
        return Some("upstream exceeded the per-stream tool-call limit");
    }
    if let std::collections::hash_map::Entry::Vacant(entry) = state.tool_calls.entry(key) {
        entry.insert(ToolCallState {
            id: String::new(),
            name: String::new(),
            buffered_args: String::new(),
            block_index: None,
            identity_stable: false,
        });
        state.tool_order.push(key);
    }

    let call = state.tool_calls.get_mut(&key).expect("just inserted");
    let id_resent = !incoming_id.is_empty() && incoming_id == call.id;
    let merged_id = merge_identity_fragment(&call.id, incoming_id);
    let merged_name = merge_name_fragment(&call.name, incoming_name, id_resent);
    // Identity fragments can each be under the cap while the
    // merged identity grows past it.
    if merged_id.len() > MAX_TOOL_ID_BYTES || merged_name.len() > MAX_TOOL_NAME_BYTES {
        return Some("upstream tool-call id/name exceeded the per-stream size limit");
    }
    let identity_changed = merged_id != call.id || merged_name != call.name;
    call.id = merged_id;
    call.name = merged_name;
    if identity_changed {
        call.identity_stable = false;
    } else if !call.id.is_empty() || !call.name.is_empty() {
        call.identity_stable = true;
    }
    // `usize::MAX` marks a nameless call already flushed as an
    // incomplete-call text block. If its name arrives late it can
    // still open properly; until then further argument text stays
    // text, never a tool_use block with an empty name.
    if call.block_index == Some(usize::MAX) && !call.name.is_empty() {
        call.block_index = None;
    }
    let opened = call.block_index.is_some();
    let identity_complete = !call.id.is_empty() && !call.name.is_empty();
    let stable = call.identity_stable;
    if !args.is_empty() {
        state.count_output(args);
    }

    if opened && state.tool_calls[&key].block_index == Some(usize::MAX) {
        if !args.is_empty() {
            let idx = ensure_text_block(state, out);
            out.push(frame(
                "content_block_delta",
                json!({"type": "content_block_delta", "index": idx, "delta": {"type": "text_delta", "text": args}}),
            ));
        }
        return None;
    }
    if opened {
        if identity_changed {
            // The block already went out with the old identity and
            // cannot be amended: close it and reopen corrected.
            // Argument text already emitted stays in the old block.
            close_open_block(state, out);
            open_tool_block(state, out, key);
        } else if state.current_open_block != state.tool_calls[&key].block_index {
            // An interleaved block closed this call's block; reopen
            // under the same identity for the resumed arguments.
            open_tool_block(state, out, key);
        }
        if !args.is_empty() {
            let idx = state.tool_calls[&key].block_index.expect("opened");
            out.push(frame(
                "content_block_delta",
                json!({"type": "content_block_delta", "index": idx, "delta": {"type": "input_json_delta", "partial_json": args}}),
            ));
        }
        return None;
    }

    // Not opened yet: buffer arguments until identity is complete
    // and stable, so a fragmented name / late id is whole in the
    // `content_block_start`. Bounded per call and in total: a
    // provider withholding identity cannot buffer without limit.
    let buffered_total: usize = state
        .tool_calls
        .values()
        .map(|c| c.buffered_args.len())
        .sum();
    if state.tool_calls[&key].buffered_args.len() + args.len() > MAX_BUFFERED_ARGS_BYTES_PER_CALL
        || buffered_total + args.len() > MAX_BUFFERED_ARGS_BYTES_TOTAL
    {
        return Some("upstream tool-call arguments exceeded the per-stream buffer limit");
    }
    state
        .tool_calls
        .get_mut(&key)
        .expect("present")
        .buffered_args
        .push_str(args);
    if identity_complete && stable && !state.tool_calls[&key].buffered_args.is_empty() {
        open_tool_block(state, out, key);
        emit_buffered_args(state, out, key);
    }
    None
}

/// Open the Anthropic `tool_use` block for a call (closing whatever
/// block is currently open). A missing id is synthesized at flush
/// time; a missing name cannot be invented and is handled by the
/// caller as an incomplete call.
fn open_tool_block(state: &mut AnthropicStreamState, out: &mut Vec<String>, key: u64) {
    close_open_block(state, out);
    let idx = state.next_block_index;
    state.next_block_index += 1;
    let call = state.tool_calls.get_mut(&key).expect("present");
    if call.id.is_empty() {
        call.id = format!("toolu_{key:016x}");
    }
    call.block_index = Some(idx);
    if !call.name.is_empty() {
        state.saw_tool_use_block = true;
    }
    let (id, name) = (call.id.clone(), call.name.clone());
    out.push(frame(
        "content_block_start",
        json!({
            "type": "content_block_start",
            "index": idx,
            "content_block": {
                "type": "tool_use",
                "id": id,
                "name": name,
                "input": {}
            }
        }),
    ));
    state.current_open_block = Some(idx);
}

fn emit_buffered_args(state: &mut AnthropicStreamState, out: &mut Vec<String>, key: u64) {
    let call = state.tool_calls.get_mut(&key).expect("present");
    if call.buffered_args.is_empty() {
        return;
    }
    let args = std::mem::take(&mut call.buffered_args);
    let idx = call.block_index.expect("opened before emitting");
    out.push(frame(
        "content_block_delta",
        json!({"type": "content_block_delta", "index": idx, "delta": {"type": "input_json_delta", "partial_json": args}}),
    ));
}

/// Flush one pending call: open its block (synthesizing an id if the
/// provider never sent one) and emit its buffered arguments. A call
/// with no name at all is not a callable tool_use; surface its
/// argument text as an incomplete-call text block instead.
fn flush_tool(state: &mut AnthropicStreamState, out: &mut Vec<String>, key: u64) {
    let Some(call) = state.tool_calls.get(&key) else {
        return;
    };
    if call.block_index.is_some() {
        return;
    }
    if call.name.is_empty() {
        let args = call.buffered_args.clone();
        state
            .tool_calls
            .get_mut(&key)
            .expect("present")
            .buffered_args
            .clear();
        // Mark as emitted so a second flush does not repeat it.
        state.tool_calls.get_mut(&key).expect("present").block_index = Some(usize::MAX);
        if !args.is_empty() {
            let idx = ensure_text_block(state, out);
            out.push(frame(
                "content_block_delta",
                json!({"type": "content_block_delta", "index": idx, "delta": {"type": "text_delta", "text": format!("[incomplete tool call: ({args})]")}}),
            ));
        }
        return;
    }
    open_tool_block(state, out, key);
    emit_buffered_args(state, out, key);
}

/// Flush every pending (unopened) tool call in first-seen order.
/// Called before text/thinking blocks and at finish, so block order
/// matches the order the provider produced content in.
fn flush_pending_tools(state: &mut AnthropicStreamState, out: &mut Vec<String>) {
    let keys = state.tool_order.clone();
    for key in keys {
        flush_tool(state, out, key);
    }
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

fn ensure_thinking_block(state: &mut AnthropicStreamState, out: &mut Vec<String>) -> usize {
    if let Some(idx) = state.thinking_block_index {
        if state.current_open_block == Some(idx) {
            return idx;
        }
    }
    close_open_block(state, out);
    let idx = state.next_block_index;
    state.next_block_index += 1;
    state.thinking_block_index = Some(idx);
    out.push(frame(
        "content_block_start",
        json!({"type": "content_block_start", "index": idx, "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
    ));
    state.current_open_block = Some(idx);
    idx
}

fn close_open_block(state: &mut AnthropicStreamState, out: &mut Vec<String>) {
    if let Some(idx) = state.current_open_block.take() {
        if idx != usize::MAX {
            out.push(frame(
                "content_block_stop",
                json!({"type": "content_block_stop", "index": idx}),
            ));
        }
    }
}

/// Events for a mid-stream failure: `message_start` if the stream never
/// opened, `content_block_stop` for any block still open (leaving it
/// open made the stream malformed for strict clients), then an
/// `error` event and `message_stop`, so the client learns the stream
/// died instead of hanging on a silent truncation. No usage is
/// fabricated here — the error carries none. A stream that already
/// terminated (finished or errored) emits nothing further. Pending
/// unopened tool calls are discarded: an incomplete call must not
/// become callable on the error path.
pub fn anthropic_stream_error_events(
    state: &mut AnthropicStreamState,
    message: &str,
) -> Vec<String> {
    anthropic_stream_error_events_typed(state, message, "api_error")
}

/// [`anthropic_stream_error_events`] preserving the upstream
/// error type where Anthropic has the same vocabulary
/// (`rate_limit_error`, `authentication_error`, …): flattening
/// every failure to `api_error` hides retryability from clients
/// that key on the type.
pub fn anthropic_stream_error_events_typed(
    state: &mut AnthropicStreamState,
    message: &str,
    err_type: &str,
) -> Vec<String> {
    let err_type = match err_type {
        "rate_limit_error"
        | "authentication_error"
        | "permission_error"
        | "invalid_request_error"
        | "not_found_error"
        | "overloaded_error"
        | "api_error"
        | "billing_error" => err_type,
        _ => "api_error",
    };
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
        json!({"type": "error", "error": {"type": err_type, "message": message}}),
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
    flush_pending_tools(state, out);
    close_open_block(state, out);
    // Stop-sequence tail-match parity with the JSON path: a
    // plain `end_turn` finish whose streamed text ends with a
    // requested stop string reports `stop_sequence`. Length,
    // refusal, pause, and tool finishes keep their precedence.
    if state.stop_sequence.is_none()
        && !state.finish_locked
        && state.stop_reason == "end_turn"
        && !state.saw_tool_use_block
        && !state.requested_stops.is_empty()
    {
        state.stop_sequence = state
            .requested_stops
            .iter()
            .filter(|s| !s.is_empty() && state.text_tail.ends_with(s.as_str()))
            .max_by_key(|s| s.len())
            .cloned();
        if state.stop_sequence.is_some() {
            state.stop_reason = "stop_sequence".to_string();
        }
    }
    // Wave 57 batch B: a complete tool_use block under a
    // `stop` finish (mapped to `end_turn`, or `stop_sequence`
    // when the upstream stated one) still ends `tool_use` —
    // clients drop the call on any other label. Length,
    // refusal, pause, and error finishes keep precedence.
    let stop_reason = if state.saw_tool_use_block
        && !state.finish_error
        && !state.finish_locked
        && matches!(state.stop_reason.as_str(), "end_turn" | "stop_sequence")
    {
        "tool_use"
    } else {
        state.stop_reason.as_str()
    };
    // Real usage, when the provider reported it: input tokens (dropped
    // by the old code), cache tokens, and output tokens — reported if
    // present, estimated (~4 chars/token) otherwise. Anthropic
    // `input_tokens` excludes cached tokens, which OpenAI's
    // `prompt_tokens` includes: subtract so the prompt is not
    // double-counted.
    let mut usage = json!({"output_tokens": state.final_output_tokens()});
    if let Some(input) = state.reported_input_tokens {
        usage["input_tokens"] = json!(input
            .saturating_sub(state.reported_cache_read)
            .saturating_sub(state.reported_cache_creation));
    }
    if state.reported_cache_read > 0 {
        usage["cache_read_input_tokens"] = json!(state.reported_cache_read);
    }
    if state.reported_cache_creation > 0 {
        usage["cache_creation_input_tokens"] = json!(state.reported_cache_creation);
    }
    if let Some(breakdown) = &state.cache_creation_breakdown {
        usage["cache_creation"] = breakdown.clone();
    }
    if let Some(server_tool_use) = &state.server_tool_use {
        usage["server_tool_use"] = server_tool_use.clone();
    }
    if let Some(service_tier) = &state.usage_service_tier {
        usage["service_tier"] = service_tier.clone();
    }
    if let Some(inference_geo) = &state.usage_inference_geo {
        usage["inference_geo"] = inference_geo.clone();
    }
    let mut delta = json!({"stop_reason": stop_reason, "stop_sequence": state.stop_sequence});
    if let Some(container) = &state.container {
        delta["container"] = container.clone();
    }
    out.push(frame(
        "message_delta",
        json!({
            "type": "message_delta",
            "delta": delta,
            "usage": usage
        }),
    ));
    out.push(frame("message_stop", json!({"type": "message_stop"})));
}

fn extract_text_content(val: &Value) -> String {
    extract_text_content_inner(val, false)
}

/// `base64_documents_extracted`: the caller extracts base64
/// documents in this block array (and, recursively, in
/// content-source documents) as canonical file parts, so their
/// text form keeps title/context but leaves no "[document]"
/// placeholder duplicating the extracted file. Extraction does
/// not enter `search_result` content, so the flag resets there.
fn extract_text_content_inner(val: &Value, base64_documents_extracted: bool) -> String {
    match val {
        Value::String(s) => s.clone(),
        Value::Array(arr) => {
            let mut parts: Vec<String> = Vec::new();
            for item in arr {
                match item.get("type").and_then(Value::as_str).unwrap_or("") {
                    // A document / search_result inside a
                    // tool_result is content the model must read,
                    // not an empty string: surface its text (and
                    // title/source for orientation).
                    "document" => {
                        if let Some(title) = item.get("title").and_then(Value::as_str) {
                            if !title.is_empty() {
                                parts.push(title.to_string());
                            }
                        }
                        if let Some(context) = item.get("context").and_then(Value::as_str) {
                            if !context.is_empty() {
                                parts.push(context.to_string());
                            }
                        }
                        if let Some(source) = item.get("source") {
                            match source.get("type").and_then(Value::as_str).unwrap_or("") {
                                "text" => {
                                    if let Some(data) = source.get("data").and_then(Value::as_str) {
                                        if !data.is_empty() {
                                            parts.push(data.to_string());
                                        }
                                    }
                                }
                                "content" => {
                                    let text = extract_text_content_inner(
                                        source.get("content").unwrap_or(&Value::Null),
                                        base64_documents_extracted,
                                    );
                                    if !text.is_empty() {
                                        parts.push(text);
                                    }
                                }
                                "url" => {
                                    if let Some(url) = source.get("url").and_then(Value::as_str) {
                                        parts.push(format!("[document: {url}]"));
                                    }
                                }
                                "base64" if base64_documents_extracted => {
                                    // Extracted as a file part by the
                                    // caller; title/context above
                                    // already orient the model.
                                }
                                _ => parts.push("[document]".to_string()),
                            }
                        }
                    }
                    "search_result" => {
                        let mut head = String::new();
                        if let Some(title) = item.get("title").and_then(Value::as_str) {
                            head.push_str(title);
                        }
                        if let Some(source) = item.get("source").and_then(Value::as_str) {
                            if !head.is_empty() {
                                head.push_str(" (");
                                head.push_str(source);
                                head.push(')');
                            } else {
                                head.push_str(source);
                            }
                        }
                        if !head.is_empty() {
                            parts.push(head);
                        }
                        let body =
                            extract_text_content(item.get("content").unwrap_or(&Value::Null));
                        if !body.is_empty() {
                            parts.push(body);
                        }
                    }
                    _ => {
                        if let Some(t) = item.get("text").and_then(Value::as_str) {
                            parts.push(t.to_string());
                        } else if let Some(s) = item.as_str() {
                            parts.push(s.to_string());
                        }
                    }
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
    fn tool_declarations_validate_for_count_parity_wave87() {
        // Wave 87 batch A: count_tokens shares the
        // translator's tool validations, exact messages.
        let ok = json!({
            "model": "m", "messages": [],
            "tools": [{"name": "lookup"}],
            "tool_choice": {"type": "tool", "name": "lookup"}
        });
        assert!(validate_anthropic_tool_declarations(&ok).is_ok());
        for (body, message) in [
            (
                json!({"tools": [{"description": "no name"}]}),
                "tool without a `name` in Anthropic request",
            ),
            (
                json!({"tools": [{"name": ""}]}),
                "tool without a `name` in Anthropic request",
            ),
            (
                json!({"tools": [{"name": "a"}, {"name": "a"}]}),
                "duplicate tool name `a` in Anthropic request",
            ),
            (
                json!({"tool_choice": {"type": "any"}}),
                "`tool_choice: any` without declared tools cannot be honoured",
            ),
            (
                json!({"tool_choice": "required", "tools": []}),
                "`tool_choice: any` without declared tools cannot be honoured",
            ),
            (
                json!({
                    "tools": [{"name": "lookup"}],
                    "tool_choice": {"type": "tool", "name": "ghost"}
                }),
                "`tool_choice` names undeclared tool `ghost`; \
                 a named choice is never silently downgraded to `auto`",
            ),
        ] {
            assert_eq!(
                validate_anthropic_tool_declarations(&body).unwrap_err(),
                message,
                "{body}"
            );
            // Identical to the generating translator.
            let mut generating = body.clone();
            generating["model"] = json!("m");
            generating["max_tokens"] = json!(16);
            generating["messages"] = json!([{"role": "user", "content": "hi"}]);
            assert_eq!(
                anthropic_to_openai_request(&generating).unwrap_err(),
                message,
                "{body}"
            );
        }
    }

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
    fn known_field_losses_are_loud_or_require_anthropic() {
        // Wave 77 batch C: thinking enabled without a budget,
        // unknown tool_choice keys, and a wrong-typed
        // service_tier are loud; a valid service_tier and a
        // custom tool's allowed_callers/defer_loading require
        // Anthropic format instead of vanishing toward
        // OpenAI-shaped upstreams (verbatim preservation for
        // Anthropic upstreams unchanged).
        let base = |extra: Value| {
            let mut body = json!({
                "model": "m", "max_tokens": 512,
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
            (json!({"thinking": {"type": "enabled"}}), "budget_tokens"),
            (
                json!({"tools": [{"name": "f", "input_schema": {"type": "object"}}],
                       "tool_choice": {"type": "auto", "bogus": 1}}),
                "bogus",
            ),
            (json!({"service_tier": 42}), "service_tier"),
            (json!({"service_tier": ""}), "service_tier"),
            (
                json!({"tools": [{"name": "f", "input_schema": {"type": "object"},
                                  "defer_loading": "yes"}]}),
                "defer_loading",
            ),
            (
                json!({"tools": [{"name": "f", "input_schema": {"type": "object"},
                                  "allowed_callers": "direct"}]}),
                "allowed_callers",
            ),
        ] {
            let err = anthropic_to_openai_request(&base(extra.clone()))
                .expect_err(&format!("{extra} must refuse"));
            assert!(err.contains(needle), "{extra}: {err}");
        }
        // Valid service_tier: preserved + require-anthropic.
        let out =
            anthropic_to_openai_request(&base(json!({"service_tier": "standard_only"}))).unwrap();
        assert_eq!(out["_vibe_service_tier"], "standard_only", "{out}");
        assert_eq!(out["_vibe_require_anthropic_format"], true, "{out}");
        // Custom tool restrictions: preserved + marked.
        for tool in [
            json!({"name": "f", "type": "custom",
                   "input_schema": {"type": "object"}, "defer_loading": true}),
            json!({"name": "f", "type": "custom",
                   "input_schema": {"type": "object"},
                   "allowed_callers": ["direct"]}),
        ] {
            let out = anthropic_to_openai_request(&base(json!({"tools": [tool.clone()]}))).unwrap();
            assert_eq!(out["_vibe_require_anthropic_format"], true, "{tool}: {out}");
            assert_eq!(out["tools"][0]["_vibe_anthropic_tool"], tool, "{out}");
        }
        // No restriction stated: no mark.
        let out = anthropic_to_openai_request(&base(json!({
            "tools": [{"name": "f", "type": "custom",
                       "input_schema": {"type": "object"},
                       "defer_loading": false, "allowed_callers": []}]
        })))
        .unwrap();
        assert!(out.get("_vibe_require_anthropic_format").is_none(), "{out}");
    }

    #[test]
    fn prewarm_marks_require_anthropic_and_rejects_incompatible() {
        let base = |extra: Value| {
            let mut body = json!({
                "model": "m", "max_tokens": 0,
                "system": [{"type": "text", "text": "sys",
                            "cache_control": {"type": "ephemeral"}}],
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
        let out = anthropic_to_openai_request(&base(json!({}))).unwrap();
        assert_eq!(out["max_tokens"], 0, "{out}");
        assert_eq!(out["_vibe_prewarm"], true, "{out}");
        assert_eq!(out["_vibe_require_anthropic_format"], true, "{out}");
        // Compatible combinations stay compatible.
        for extra in [
            json!({"stream": false}),
            json!({"thinking": {"type": "disabled"}}),
            json!({"output_config": {"effort": "low"}}),
            json!({"tools": [{"name": "f", "input_schema": {"type": "object"}}],
                   "tool_choice": {"type": "auto"}}),
            json!({"tools": [{"name": "f", "input_schema": {"type": "object"}}],
                   "tool_choice": {"type": "none"}}),
        ] {
            let out = anthropic_to_openai_request(&base(extra.clone()))
                .unwrap_or_else(|e| panic!("{extra} must be compatible: {e}"));
            assert_eq!(out["_vibe_prewarm"], true, "{extra}: {out}");
        }
        // Incompatible combinations refuse locally, each named.
        for (extra, needle) in [
            (json!({"stream": true}), "stream"),
            (
                json!({"thinking": {"type": "enabled", "budget_tokens": 2048}}),
                "thinking",
            ),
            (json!({"thinking": {"type": "adaptive"}}), "thinking"),
            (
                json!({"output_config": {"format": {"type": "json_schema",
                        "schema": {"type": "object"}}}}),
                "structured",
            ),
            (
                json!({"tools": [{"name": "f", "input_schema": {"type": "object"}}],
                    "tool_choice": {"type": "any"}}),
                "tool_choice",
            ),
            (
                json!({"tools": [{"name": "f", "input_schema": {"type": "object"}}],
                    "tool_choice": {"type": "tool", "name": "f"}}),
                "tool_choice",
            ),
        ] {
            let err = anthropic_to_openai_request(&base(extra.clone()))
                .expect_err(&format!("{extra} must refuse"));
            assert!(err.contains(needle), "{extra}: {err}");
            assert_eq!(
                anthropic_prewarm_error(&base(extra.clone())).as_deref(),
                Some(err.as_str()),
                "shape check and translator share one definition"
            );
        }
        // Wave 89 batch A: a lone
        // `max_completion_tokens: 0` is the same pre-warm:
        // flag, require-anthropic, and the incompatibility
        // refusals all apply.
        let lone = json!({
            "model": "m", "max_completion_tokens": 0,
            "messages": [{"role": "user", "content": "hi"}]
        });
        let out = anthropic_to_openai_request(&lone).unwrap();
        assert_eq!(out["max_tokens"], 0, "{out}");
        assert_eq!(out["_vibe_prewarm"], true, "{out}");
        assert_eq!(out["_vibe_require_anthropic_format"], true, "{out}");
        for (extra, needle) in [
            (json!({"stream": true}), "stream"),
            (
                json!({"thinking": {"type": "enabled", "budget_tokens": 2048}}),
                "thinking",
            ),
            (
                json!({"tools": [{"name": "f", "input_schema": {"type": "object"}}],
                    "tool_choice": {"type": "any"}}),
                "tool_choice",
            ),
        ] {
            let mut body = lone.clone();
            body.as_object_mut().unwrap().extend(
                extra
                    .as_object()
                    .unwrap()
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone())),
            );
            let err =
                anthropic_to_openai_request(&body).expect_err(&format!("{extra} must refuse"));
            assert!(err.contains(needle), "{extra}: {err}");
            assert_eq!(
                anthropic_prewarm_error(&body).as_deref(),
                Some(err.as_str())
            );
        }
        // A client-supplied marker is never copied: only an
        // effective cap of 0 mints it.
        let forged = json!({
            "model": "m", "max_tokens": 64, "_vibe_prewarm": true,
            "messages": [{"role": "user", "content": "hi"}]
        });
        let out = anthropic_to_openai_request(&forged).unwrap();
        assert!(out.get("_vibe_prewarm").is_none(), "{out}");
        assert!(anthropic_prewarm_error(&forged).is_none());
    }

    #[test]
    fn unmapped_output_config_requires_anthropic_format() {
        // Wave 76 batch B: an effort/format spelling with no
        // canonical mapping rode verbatim for Anthropic
        // upstreams but silently vanished toward OpenAI
        // ones (unlike non-standard thinking types, which
        // already require Anthropic format). Mapped values
        // stay routable everywhere.
        let base = |output_config: Value| {
            json!({"model": "m", "max_tokens": 64,
                   "messages": [{"role": "user", "content": "hi"}],
                   "output_config": output_config})
        };
        for output_config in [
            json!({"effort": "ultra"}),
            json!({"format": {"type": "regex", "pattern": "x"}}),
            json!({"format": {"type": "json_schema"}}),
        ] {
            let out = anthropic_to_openai_request(&base(output_config.clone())).unwrap();
            assert_eq!(
                out["_vibe_require_anthropic_format"], true,
                "{output_config}: {out}"
            );
            assert_eq!(out["_vibe_output_config"], output_config, "{out}");
        }
        let out = anthropic_to_openai_request(&base(json!({"effort": "low"}))).unwrap();
        assert!(out.get("_vibe_require_anthropic_format").is_none(), "{out}");
        assert_eq!(out["reasoning_effort"], "low", "{out}");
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
    fn response_reports_matched_stop_sequence_from_tail() {
        let resp = json!({
            "id": "c1",
            "choices": [{"message": {"role": "assistant", "content": "done\nSTOP"},
                         "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5}
        });
        let stops = vec!["STOP".to_string(), "HALT".to_string()];
        let out = openai_to_anthropic_response_with_stops(&resp, "m", &stops);
        assert_eq!(out["stop_reason"], "stop_sequence", "{out}");
        assert_eq!(out["stop_sequence"], "STOP", "{out}");
        // No tail evidence: never guess among candidates.
        let resp2 = json!({
            "id": "c1",
            "choices": [{"message": {"role": "assistant", "content": "done"},
                         "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5}
        });
        let out2 = openai_to_anthropic_response_with_stops(&resp2, "m", &stops);
        assert_eq!(out2["stop_reason"], "end_turn", "{out2}");
        assert!(out2["stop_sequence"].is_null(), "{out2}");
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
    fn stop_finish_with_tool_call_reports_tool_use() {
        // Wave 57 batch B: free OpenAI-compatible providers
        // stream complete tool calls but end `finish_reason:
        // "stop"`; the Anthropic terminal label must still be
        // `tool_use` or clients drop the call and the agent
        // stalls. Length/content_filter/error finishes always
        // win, and a nameless call never promotes.
        let tool = json!([{"id": "call_1", "type": "function",
                           "function": {"name": "f", "arguments": "{}"}}]);
        for (finish, expected) in [
            ("stop", "tool_use"),
            ("tool_calls", "tool_use"),
            ("length", "max_tokens"),
            ("content_filter", "refusal"),
            ("error", "end_turn"),
        ] {
            let resp = json!({"choices": [{"message": {
                "role": "assistant", "content": null, "tool_calls": tool},
                "finish_reason": finish}]});
            let out = openai_to_anthropic_response(&resp, "m");
            assert_eq!(out["stop_reason"], expected, "{finish}: {out}");
        }
        // Legacy function_call under `stop` is a tool call too.
        let legacy = json!({"choices": [{"message": {
            "role": "assistant", "content": null,
            "function_call": {"name": "f", "arguments": "{}"}},
            "finish_reason": "stop"}]});
        assert_eq!(
            openai_to_anthropic_response(&legacy, "m")["stop_reason"],
            "tool_use"
        );
        // An empty-name call is not callable: no promotion.
        let nameless = json!({"choices": [{"message": {
            "role": "assistant", "content": null, "tool_calls": [
                {"id": "call_1", "type": "function",
                 "function": {"name": "", "arguments": "{}"}}]},
            "finish_reason": "stop"}]});
        assert_eq!(
            openai_to_anthropic_response(&nameless, "m")["stop_reason"],
            "end_turn"
        );

        // Streaming: complete deltas, then each terminal label.
        let stream_stop_reason = |chunks: Vec<Value>| -> String {
            let mut state = AnthropicStreamState::new("m");
            let mut all = Vec::new();
            for chunk in chunks {
                all.extend(openai_chunk_to_anthropic_events(
                    &chunk.to_string(),
                    &mut state,
                ));
            }
            all.extend(openai_chunk_to_anthropic_events("[DONE]", &mut state));
            let delta = all
                .iter()
                .find(|e| e.contains("message_delta"))
                .expect("message_delta");
            let data: Value = serde_json::from_str(
                delta
                    .lines()
                    .find_map(|l| l.strip_prefix("data: "))
                    .expect("data line"),
            )
            .unwrap();
            data["delta"]["stop_reason"].as_str().unwrap().to_string()
        };
        let call_delta = json!({"choices": [{"delta": {"tool_calls": [
            {"index": 0, "id": "call_1",
             "function": {"name": "f", "arguments": "{}"}}]},
            "finish_reason": null}]});
        for (finish, expected) in [
            ("stop", "tool_use"),
            ("length", "max_tokens"),
            ("content_filter", "refusal"),
            ("error", "end_turn"),
        ] {
            let reason = stream_stop_reason(vec![
                call_delta.clone(),
                json!({"choices": [{"delta": {}, "finish_reason": finish}]}),
            ]);
            assert_eq!(reason, expected, "{finish}");
        }
        // A stated stop_sequence beside a complete call does
        // not demote the tool_use stop (JSON parity).
        let reason = stream_stop_reason(vec![
            call_delta.clone(),
            json!({"choices": [{"delta": {}, "finish_reason": "stop",
                                "stop_sequence": "END"}]}),
        ]);
        assert_eq!(reason, "tool_use");
        // Nameless streamed call: surfaced as incomplete text,
        // never a tool_use stop.
        let reason = stream_stop_reason(vec![
            json!({"choices": [{"delta": {"tool_calls": [
                {"index": 0, "id": "call_1",
                 "function": {"arguments": "{}"}}]},
                "finish_reason": null}]}),
            json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}),
        ]);
        assert_eq!(reason, "end_turn");
    }

    #[test]
    fn padded_finish_labels_are_not_callable_tool_use() {
        // Wave 72 audit: the non-streaming converter
        // exact-matched finish labels while the streaming
        // converter trims (wave 71), so `" error "` beside a
        // complete call reported callable `tool_use` and
        // `" length "` hid the truncation. Padded labels are
        // the labels they state.
        let tool = json!([{"id": "call_1", "type": "function",
                           "function": {"name": "f", "arguments": "{}"}}]);
        for (finish, expected) in [
            (" error ", "end_turn"),
            (" length ", "max_tokens"),
            (" content_filter ", "refusal"),
        ] {
            let resp = json!({"choices": [{"message": {
                "role": "assistant", "content": null, "tool_calls": tool},
                "finish_reason": finish}]});
            let out = openai_to_anthropic_response(&resp, "m");
            assert_eq!(out["stop_reason"], expected, "{finish:?}: {out}");
        }
    }

    #[test]
    fn finish_locked_stop_never_reports_tool_use() {
        // Wave 60 audit: a translator-locked `stop` (Gemini
        // `OTHER` beside a complete call) lost its lock in
        // the generic normalizer and this converter
        // re-promoted it to callable `tool_use` on tool
        // presence alone. The converter honors the marker
        // itself, JSON and stream, and never emits it.
        let resp = json!({"choices": [{
            "message": {"role": "assistant", "content": null, "tool_calls": [
                {"id": "call_1", "type": "function",
                 "function": {"name": "f", "arguments": "{}"}}]},
            "finish_reason": "stop",
            crate::finish::FINISH_LOCKED_MARKER: true}]});
        let out = openai_to_anthropic_response(&resp, "m");
        assert_eq!(out["stop_reason"], "end_turn", "{out}");
        assert!(
            !out.to_string()
                .contains(crate::finish::FINISH_LOCKED_MARKER),
            "{out}"
        );

        let mut state = AnthropicStreamState::new("m");
        let mut all = Vec::new();
        for chunk in [
            json!({"choices": [{"delta": {"tool_calls": [
                {"index": 0, "id": "call_1",
                 "function": {"name": "f", "arguments": "{}"}}]},
                "finish_reason": null}]}),
            json!({"choices": [{"delta": {}, "finish_reason": "stop",
                                crate::finish::FINISH_LOCKED_MARKER: true}]}),
        ] {
            all.extend(openai_chunk_to_anthropic_events(
                &chunk.to_string(),
                &mut state,
            ));
        }
        all.extend(openai_chunk_to_anthropic_events("[DONE]", &mut state));
        let joined = all.join("");
        assert!(joined.contains("\"stop_reason\":\"end_turn\""), "{joined}");
        assert!(!joined.contains("\"stop_reason\":\"tool_use\""), "{joined}");
        assert!(
            !joined.contains(crate::finish::FINISH_LOCKED_MARKER),
            "{joined}"
        );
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
        // Identity is buffered for one chunk (a fragmented name or
        // late id must not be baked into content_block_start), so
        // the tool block has not opened yet.
        assert!(evs2.is_empty(), "{evs2:?}");

        let c3 = json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "function": {"arguments": "\"Paris\"}"}}]}, "finish_reason": null}]}).to_string();
        let evs3 = openai_chunk_to_anthropic_events(&c3, &mut state);
        assert!(evs3.iter().any(|e| e.contains("content_block_stop"))); // text block closed
        assert!(evs3
            .iter()
            .any(|e| e.contains("tool_use") && e.contains("get_weather")));
        // Buffered + new argument text both arrive.
        assert!(evs3
            .iter()
            .any(|e| e.contains("input_json_delta") && e.contains("city")));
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
        // Anthropic input_tokens excludes the 3 cached tokens that
        // OpenAI's prompt_tokens=10 includes.
        assert!(delta.contains("\"input_tokens\":7"), "{delta}");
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
        // 12 prompt tokens include the 7 cached; Anthropic
        // input_tokens is the uncached remainder.
        assert_eq!(out["usage"]["input_tokens"], 5);
        assert_eq!(out["usage"]["cache_read_input_tokens"], 7);

        // Wave 46 audit: the non-stream translation read
        // cache creation only from the Anthropic spelling;
        // the OpenAI `prompt_tokens_details.cache_write_tokens`
        // (and top-level) spellings recording accepts were
        // dropped here, so input_tokens double-counted the
        // write and no cache_creation was reported.
        for usage in [
            json!({"prompt_tokens": 100, "completion_tokens": 5,
                   "prompt_tokens_details": {"cached_tokens": 40,
                                             "cache_write_tokens": 25}}),
            json!({"prompt_tokens": 100, "completion_tokens": 5,
                   "cache_read_input_tokens": 40, "cache_write_tokens": 25}),
        ] {
            let openai = json!({
                "id": "cmpl-1",
                "choices": [{"message": {"role": "assistant", "content": "hi"},
                             "finish_reason": "stop"}],
                "usage": usage
            });
            let out = openai_to_anthropic_response(&openai, "m");
            assert_eq!(out["usage"]["input_tokens"], 35, "{out}");
            assert_eq!(out["usage"]["cache_read_input_tokens"], 40, "{out}");
            assert_eq!(out["usage"]["cache_creation_input_tokens"], 25, "{out}");
        }
    }

    #[test]
    fn wave78_input_output_usage_and_choice_one() {
        // Usage stated only in the input/output spelling
        // (Responses/Anthropic-shaped gateway): non-stream
        // conversion used to report 0/0. Anthropic top-level
        // cache fields mean input excludes cache, so the
        // uncached remainder round-trips as stated.
        let openai = json!({
            "id": "cmpl-1",
            "choices": [{"message": {"role": "assistant", "content": "hi"},
                         "finish_reason": "stop"}],
            "usage": {"input_tokens": 60, "output_tokens": 5,
                      "cache_read_input_tokens": 30,
                      "cache_creation_input_tokens": 10}
        });
        let out = openai_to_anthropic_response(&openai, "m");
        assert_eq!(out["usage"]["input_tokens"], 60, "{out}");
        assert_eq!(out["usage"]["output_tokens"], 5, "{out}");
        assert_eq!(out["usage"]["cache_read_input_tokens"], 30, "{out}");
        assert_eq!(out["usage"]["cache_creation_input_tokens"], 10, "{out}");

        // Responses spelling: input includes cached tokens.
        let openai = json!({
            "id": "cmpl-1",
            "choices": [{"message": {"role": "assistant", "content": "hi"},
                         "finish_reason": "stop"}],
            "usage": {"input_tokens": 100, "output_tokens": 5,
                      "input_tokens_details": {"cached_tokens": 40,
                                               "cache_write_tokens": 25}}
        });
        let out = openai_to_anthropic_response(&openai, "m");
        assert_eq!(out["usage"]["input_tokens"], 35, "{out}");
        assert_eq!(out["usage"]["output_tokens"], 5, "{out}");

        // Stream capture, same spelling blindness.
        let mut state = AnthropicStreamState::new("m");
        let mut all = Vec::new();
        for chunk in [
            json!({"choices": [{"delta": {"content": "hi"}, "finish_reason": null}]}),
            json!({"choices": [{"delta": {}, "finish_reason": "stop"}],
                   "usage": {"input_tokens": 60, "output_tokens": 5,
                             "cache_read_input_tokens": 30,
                             "cache_creation_input_tokens": 10}}),
        ] {
            all.extend(openai_chunk_to_anthropic_events(
                &chunk.to_string(),
                &mut state,
            ));
        }
        let joined = all.join("");
        assert!(joined.contains("\"input_tokens\":60"), "{joined}");
        assert!(joined.contains("\"output_tokens\":5"), "{joined}");

        // Content only on choice 1: the usable predicate
        // accepts any choice, so conversion must not emit a
        // clean empty message from choice 0.
        let openai = json!({
            "id": "cmpl-1",
            "choices": [
                {"index": 0, "message": {"role": "assistant", "content": ""},
                 "finish_reason": "stop"},
                {"index": 1, "message": {"role": "assistant", "content": "second"},
                 "finish_reason": "stop"}
            ],
            "usage": {"prompt_tokens": 3, "completion_tokens": 1}
        });
        let out = openai_to_anthropic_response(&openai, "m");
        assert!(
            out.to_string().contains("second"),
            "choice-1 content lost: {out}"
        );

        // Streaming: lock onto the first usable choice and
        // stay there (later chunks carry it alone, then
        // beside a usable sibling that must not mix in).
        let mut state = AnthropicStreamState::new("m");
        let mut all = Vec::new();
        for chunk in [
            json!({"choices": [
                {"index": 0, "delta": {"role": "assistant", "content": ""}},
                {"index": 1, "delta": {"content": "sec"}}
            ]}),
            json!({"choices": [
                {"index": 1, "delta": {"content": "ond"}}
            ]}),
            json!({"choices": [
                {"index": 0, "delta": {"content": "WRONG"}},
                {"index": 1, "delta": {}, "finish_reason": "stop"}
            ], "usage": {"prompt_tokens": 3, "completion_tokens": 1}}),
        ] {
            all.extend(openai_chunk_to_anthropic_events(
                &chunk.to_string(),
                &mut state,
            ));
        }
        let joined = all.join("");
        assert!(joined.contains("sec"), "{joined}");
        assert!(joined.contains("ond"), "{joined}");
        assert!(!joined.contains("WRONG"), "{joined}");
        assert!(joined.contains("message_stop"), "{joined}");

        // `error: false` beside usable content is a success
        // envelope (shared predicate), not a stream error.
        let mut state = AnthropicStreamState::new("m");
        let mut all = Vec::new();
        let chunk = json!({"error": false,
                   "choices": [{"delta": {"content": "hi"}, "finish_reason": "stop"}],
                   "usage": {"prompt_tokens": 3, "completion_tokens": 1}});
        all.extend(openai_chunk_to_anthropic_events(
            &chunk.to_string(),
            &mut state,
        ));
        let joined = all.join("");
        assert!(joined.contains("hi"), "{joined}");
        assert!(!joined.contains("\"type\":\"error\""), "{joined}");
        assert!(!state.errored, "{joined}");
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
        // Parallel calls whose argument deltas interleave: identity
        // buffering opens each call whole (in first-seen order at
        // flush), so no call delta lands in a stopped block and no
        // reopen is needed. (Before buffering, this reopened c1 as
        // a second block with the same id.)
        let mut state = AnthropicStreamState::new("m");
        let mut all = Vec::new();
        for chunk in [
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "c1", "function": {"name": "f", "arguments": "{\"a\":"}}]}, "finish_reason": null}]}),
            json!({"choices": [{"delta": {"tool_calls": [{"index": 1, "id": "c2", "function": {"name": "g", "arguments": "{}"}}]}, "finish_reason": null}]}),
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "function": {"arguments": "1}"}}]}, "finish_reason": null}]}),
            json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
        ] {
            all.extend(openai_chunk_to_anthropic_events(
                &chunk.to_string(),
                &mut state,
            ));
        }
        all.extend(openai_chunk_to_anthropic_events("[DONE]", &mut state));
        let joined = all.join("");
        assert_eq!(joined.matches("\"id\":\"c1\"").count(), 1, "{joined}");
        assert_eq!(joined.matches("\"id\":\"c2\"").count(), 1, "{joined}");
        // c1's full arguments arrive in its one block.
        let a = all.iter().find(|e| e.contains("\\\"a\\\"")).unwrap();
        assert!(a.contains("1}"), "{a}");
    }

    #[test]
    fn anthropic_only_features_mark_require_anthropic_format() {
        // Server tools, mcp_servers/container/context_management,
        // assistant server-tool history, Files-API file_id blocks,
        // url-sourced documents, and assistant-turn image/document
        // blocks have no OpenAI shape: the
        // canonical body must carry the require-Anthropic marker so
        // routing refuses OpenAI-shaped candidates instead of
        // silently degrading them. Plain custom tools do not mark.
        let plain = anthropic_to_openai_request(&json!({
            "model": "m",
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [{"name": "f", "input_schema": {"type": "object"}}]
        }))
        .unwrap();
        assert!(
            plain.get("_vibe_require_anthropic_format").is_none(),
            "{plain}"
        );

        for extra in [
            json!({"tools": [{"type": "web_search_20250305", "name": "web_search"}]}),
            json!({"mcp_servers": [{"type": "url", "url": "https://mcp.example.com", "name": "x"}]}),
            json!({"container": {"id": "cont_1"}}),
            json!({"context_management": {"edits": [{"type": "clear_tool_uses_20250919"}]}}),
            // Wave 91 batch C M2: valid known fields
            // still bag and require Anthropic.
            json!({"cache_control": {"type": "ephemeral", "ttl": "1h"}}),
            json!({"inference_geo": "us"}),
            json!({"speed": "fast"}),
            json!({"diagnostics": {"previous_message_id": "msg_1"}}),
        ] {
            let mut req = json!({
                "model": "m",
                "messages": [{"role": "user", "content": "hi"}]
            });
            req.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let out = anthropic_to_openai_request(&req).unwrap();
            assert_eq!(
                out["_vibe_require_anthropic_format"],
                json!(true),
                "{extra} must mark: {out}"
            );
        }

        let history = anthropic_to_openai_request(&json!({
            "model": "m",
            "messages": [
                {"role": "user", "content": "search"},
                {"role": "assistant", "content": [
                    {"type": "server_tool_use", "id": "srv_1", "name": "web_search", "input": {}},
                    {"type": "web_search_tool_result", "tool_use_id": "srv_1", "content": []}
                ]},
                {"role": "user", "content": "continue"}
            ]
        }))
        .unwrap();
        assert_eq!(
            history["_vibe_require_anthropic_format"],
            json!(true),
            "{history}"
        );

        // Files-API ids live in Anthropic's namespace: a file-sourced
        // image/document (including nested in a tool_result, or in
        // system blocks) cannot be handed to an OpenAI-shaped
        // upstream, a url-sourced document would land in `file_data`
        // (a base64 data-URI field), and assistant-turn image/document
        // blocks drop entirely in OpenAI shape. All mark.
        for req in [
            json!({"model": "m", "messages": [{"role": "user", "content": [
                {"type": "image", "source": {"type": "file", "file_id": "file_1"}}
            ]}]}),
            json!({"model": "m", "messages": [{"role": "user", "content": [
                {"type": "document", "source": {"type": "file", "file_id": "file_1"}}
            ]}]}),
            json!({"model": "m", "messages": [{"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "tu_1", "content": [
                    {"type": "image", "source": {"type": "file", "file_id": "file_1"}}
                ]}
            ]}]}),
            json!({"model": "m", "messages": [{"role": "user", "content": [
                {"type": "document", "source": {"type": "url", "url": "https://example.test/d.pdf"}}
            ]}]}),
            json!({"model": "m",
                   "system": [{"type": "image", "source": {"type": "file", "file_id": "file_1"}}],
                   "messages": [{"role": "user", "content": "hi"}]}),
            json!({"model": "m", "messages": [
                {"role": "assistant", "content": [
                    {"type": "text", "text": "see this"},
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}}
                ]},
                {"role": "user", "content": "hi"}
            ]}),
            json!({"model": "m", "messages": [
                {"role": "assistant", "content": [
                    {"type": "document", "source": {"type": "text", "media_type": "text/plain", "data": "x"}}
                ]},
                {"role": "user", "content": "hi"}
            ]}),
        ] {
            let out = anthropic_to_openai_request(&req).unwrap();
            assert_eq!(
                out["_vibe_require_anthropic_format"],
                json!(true),
                "{req} must mark: {out}"
            );
        }

        // Self-contained sources translate faithfully: no marker.
        for req in [
            json!({"model": "m", "messages": [{"role": "user", "content": [
                {"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": "AAAA"}}
            ]}]}),
            json!({"model": "m", "messages": [{"role": "user", "content": [
                {"type": "document", "source": {"type": "text", "media_type": "text/plain", "data": "x"}},
                {"type": "image", "source": {"type": "url", "url": "https://example.test/i.png"}}
            ]}]}),
        ] {
            let out = anthropic_to_openai_request(&req).unwrap();
            assert!(
                out.get("_vibe_require_anthropic_format").is_none(),
                "{req} must not mark: {out}"
            );
        }
    }

    #[test]
    fn anthropic_only_reason_names_actual_offending_field() {
        // Wave 79 audit: the refusal message listed every
        // Anthropic-only feature family, misnaming the
        // cause (a `service_tier`-only request was told
        // about server tools/mcp_servers/...). The marker
        // carries the actual offending field/feature.
        for (extra, needle) in [
            (
                json!({"mcp_servers": [{"type": "url", "url": "https://mcp.example.com", "name": "x"}]}),
                "mcp_servers",
            ),
            (json!({"service_tier": "priority"}), "service_tier"),
            (json!({"container": {"id": "cont_1"}}), "container"),
            (
                json!({"tools": [{"type": "web_search_20250305", "name": "web_search"}]}),
                "web_search_20250305",
            ),
            (json!({"inference_geo": "us"}), "inference_geo"),
        ] {
            let mut req = json!({
                "model": "m",
                "messages": [{"role": "user", "content": "hi"}]
            });
            req.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let out = anthropic_to_openai_request(&req).unwrap();
            let reason = out["_vibe_require_anthropic_reason"]
                .as_str()
                .unwrap_or_default();
            assert!(
                reason.contains(needle),
                "{extra}: reason {reason:?} must name {needle}"
            );
            assert!(
                !reason.contains("server-tool history"),
                "{extra}: reason must not list unrelated families: {reason:?}"
            );
        }
        // Plain request: no reason marker.
        let plain = anthropic_to_openai_request(&json!({
            "model": "m",
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .unwrap();
        assert!(
            plain.get("_vibe_require_anthropic_reason").is_none(),
            "{plain}"
        );
    }

    #[test]
    fn thinking_extra_keys_and_format_extra_keys_require_anthropic_wave86() {
        // Wave 86 batch B: `thinking.display` (and any
        // extra thinking key) and extra
        // `output_config.format` keys vanished toward
        // OpenAI-shaped upstreams while riding verbatim
        // toward Anthropic ones. They now mark
        // require-Anthropic like a non-standard thinking
        // type; the plain mapped shapes do not mark.
        for (extra, needle) in [
            (
                json!({"thinking": {"type": "adaptive", "display": "omitted"}}),
                "thinking.display",
            ),
            (
                json!({"thinking": {"type": "enabled", "budget_tokens": 2048,
                                    "future_control": true}}),
                "thinking.future_control",
            ),
            (
                json!({"output_config": {"format": {
                    "type": "json_schema",
                    "schema": {"type": "object"},
                    "strict": true
                }}}),
                "output_config",
            ),
        ] {
            let mut req = json!({
                "model": "m", "max_tokens": 4096,
                "messages": [{"role": "user", "content": "hi"}]
            });
            req.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let out = anthropic_to_openai_request(&req).unwrap();
            assert_eq!(
                out["_vibe_require_anthropic_format"],
                json!(true),
                "{extra} must mark: {out}"
            );
            let reason = out["_vibe_require_anthropic_reason"]
                .as_str()
                .unwrap_or_default();
            assert!(reason.contains(needle), "{extra}: reason {reason:?}");
            // Verbatim preservation toward an Anthropic
            // candidate is unchanged.
            if let Some(thinking) = extra.get("thinking") {
                assert_eq!(&out["_vibe_thinking"], thinking, "{out}");
            }
            if let Some(config) = extra.get("output_config") {
                assert_eq!(&out["_vibe_output_config"], config, "{out}");
            }
        }
        // The plain mapped shapes (and a null extra key,
        // which spells unset) do not mark.
        for extra in [
            json!({"thinking": {"type": "enabled", "budget_tokens": 2048}}),
            json!({"thinking": {"type": "adaptive", "display": null}}),
            json!({"output_config": {"format": {
                "type": "json_schema", "schema": {"type": "object"}
            }}}),
        ] {
            let mut req = json!({
                "model": "m", "max_tokens": 4096,
                "messages": [{"role": "user", "content": "hi"}]
            });
            req.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let out = anthropic_to_openai_request(&req).unwrap();
            assert!(
                out.get("_vibe_require_anthropic_format").is_none(),
                "{extra} must not mark: {out}"
            );
        }
    }

    #[test]
    fn adaptive_thinking_defaults_to_high_effort() {
        // Anthropic's adaptive default effort is high; omitting
        // reasoning_effort would substitute the upstream's default.
        let req = json!({
            "model": "m", "max_tokens": 100,
            "thinking": {"type": "adaptive"},
            "messages": [{"role": "user", "content": "hi"}]
        });
        let canonical = anthropic_to_openai_request(&req).unwrap();
        assert_eq!(canonical["reasoning_effort"], "high", "{canonical}");
        assert_eq!(
            canonical["_vibe_thinking"],
            json!({"type": "adaptive"}),
            "verbatim thinking unchanged: {canonical}"
        );

        // An explicit output_config.effort wins over the default.
        let req = json!({
            "model": "m", "max_tokens": 100,
            "thinking": {"type": "adaptive"},
            "output_config": {"effort": "low"},
            "messages": [{"role": "user", "content": "hi"}]
        });
        let canonical = anthropic_to_openai_request(&req).unwrap();
        assert_eq!(canonical["reasoning_effort"], "low", "{canonical}");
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
    fn tool_result_base64_document_rides_in_following_user_message() {
        // Wave 25: a base64 document inside a tool_result degraded
        // to the literal text "[document]" toward OpenAI upstreams
        // (only images were extracted, and the gate does not mark
        // self-contained base64 documents). Like a tool-result
        // image, it must ride in the following user segment as a
        // file part, with no placeholder left in the tool text.
        let req = json!({
            "model": "m",
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "tu_1", "name": "fetch", "input": {}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "tu_1", "content": [
                        {"type": "text", "text": "report attached"},
                        {"type": "document", "title": "q3.pdf", "context": "Q3 report",
                         "source": {"type": "base64", "media_type": "application/pdf",
                                    "data": "JVBERi0="}}
                    ]}
                ]}
            ]
        });
        let out = anthropic_to_openai_request(&req).unwrap();
        assert!(
            out.get("_vibe_require_anthropic_format").is_none(),
            "base64 documents translate faithfully, no gate: {out}"
        );
        let msgs = out["messages"].as_array().unwrap();
        let tool_pos = msgs.iter().position(|m| m["role"] == "tool").unwrap();
        let tool_text = msgs[tool_pos]["content"].as_str().unwrap();
        assert!(tool_text.contains("report attached"), "{tool_text}");
        assert!(tool_text.contains("Q3 report"), "{tool_text}");
        assert!(
            !tool_text.contains("[document]"),
            "placeholder must not duplicate the extracted file: {tool_text}"
        );
        let user = &msgs[tool_pos + 1];
        assert_eq!(user["role"], "user");
        let parts = user["content"].as_array().unwrap();
        assert_eq!(parts[0]["type"], "file", "{parts:?}");
        assert_eq!(parts[0]["file"]["filename"], "q3.pdf");
        assert_eq!(
            parts[0]["file"]["file_data"],
            "data:application/pdf;base64,JVBERi0="
        );
        // Anthropic upstreams still get the verbatim turn: the
        // document stays inside the tool_result.
        let back = crate::anthropic_upstream::openai_to_anthropic_request(&out).unwrap();
        let back_text = back.to_string();
        assert!(back_text.contains("\"tool_result\""), "{back}");
        assert!(back_text.contains("JVBERi0="), "{back}");
    }

    #[test]
    fn content_document_nested_media_is_extracted_and_gated() {
        // Wave 25: media nested in a content-source document was
        // dropped toward OpenAI upstreams (only the text survived)
        // and a nested Files-API image was not gated either.
        let nested_image = anthropic_to_openai_request(&json!({
            "model": "m",
            "messages": [{"role": "user", "content": [
                {"type": "document", "source": {"type": "content", "content": [
                    {"type": "text", "text": "see figure"},
                    {"type": "image", "source": {"type": "base64",
                        "media_type": "image/png", "data": "AAAA"}}
                ]}}
            ]}]
        }))
        .unwrap();
        assert!(
            nested_image.get("_vibe_require_anthropic_format").is_none(),
            "{nested_image}"
        );
        let parts = nested_image["messages"][0]["content"].as_array().unwrap();
        assert!(
            parts.iter().any(|p| p["type"] == "image_url"
                && p["image_url"]["url"] == "data:image/png;base64,AAAA"),
            "nested image extracted: {parts:?}"
        );
        assert!(
            parts
                .iter()
                .any(|p| p["type"] == "text" && p["text"] == "see figure"),
            "{parts:?}"
        );

        // A nested base64 document extracts as a file part too,
        // with no "[document]" placeholder left behind.
        let nested_doc = anthropic_to_openai_request(&json!({
            "model": "m",
            "messages": [{"role": "user", "content": [
                {"type": "document", "source": {"type": "content", "content": [
                    {"type": "text", "text": "appendix"},
                    {"type": "document", "title": "a.pdf",
                     "source": {"type": "base64", "media_type": "application/pdf",
                                "data": "JVBERi0="}}
                ]}}
            ]}]
        }))
        .unwrap();
        let parts = nested_doc["messages"][0]["content"].as_array().unwrap();
        assert!(
            parts.iter().any(|p| p["type"] == "file"
                && p["file"]["file_data"] == "data:application/pdf;base64,JVBERi0="),
            "nested document extracted: {parts:?}"
        );
        assert!(
            !serde_json::to_string(parts).unwrap().contains("[document]"),
            "no placeholder duplication: {parts:?}"
        );

        // Nested media inside a tool_result's content document
        // rides in the following user segment, like a direct
        // tool-result image.
        let in_tool = anthropic_to_openai_request(&json!({
            "model": "m",
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "tu_1", "name": "fetch", "input": {}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "tu_1", "content": [
                        {"type": "document", "source": {"type": "content", "content": [
                            {"type": "text", "text": "figure"},
                            {"type": "image", "source": {"type": "base64",
                                "media_type": "image/png", "data": "BBBB"}}
                        ]}}
                    ]}
                ]}
            ]
        }))
        .unwrap();
        let msgs = in_tool["messages"].as_array().unwrap();
        let tool_pos = msgs.iter().position(|m| m["role"] == "tool").unwrap();
        let user_parts = msgs[tool_pos + 1]["content"].as_array().unwrap();
        assert!(
            user_parts.iter().any(|p| p["type"] == "image_url"
                && p["image_url"]["url"] == "data:image/png;base64,BBBB"),
            "tool-result nested image extracted: {msgs:?}"
        );

        // A nested Files-API image cannot translate: the gate
        // must recurse into the document content and mark.
        let nested_file = anthropic_to_openai_request(&json!({
            "model": "m",
            "messages": [{"role": "user", "content": [
                {"type": "document", "source": {"type": "content", "content": [
                    {"type": "image", "source": {"type": "file", "file_id": "file_1"}}
                ]}}
            ]}]
        }))
        .unwrap();
        assert_eq!(
            nested_file["_vibe_require_anthropic_format"],
            json!(true),
            "nested file image must gate: {nested_file}"
        );
    }

    #[test]
    fn system_document_context_reaches_openai_shape() {
        // Wave 25: a system-turn document's `context` was dropped
        // toward OpenAI upstreams (user turns and tool results
        // already surfaced it).
        let req = json!({
            "model": "m",
            "system": [
                {"type": "text", "text": "You are helpful."},
                {"type": "document", "title": "policy.pdf", "context": "Company policy",
                 "source": {"type": "base64", "media_type": "application/pdf",
                            "data": "JVBERi0="}}
            ],
            "messages": [{"role": "user", "content": "hi"}]
        });
        let out = anthropic_to_openai_request(&req).unwrap();
        let system = &out["messages"][0];
        assert_eq!(system["role"], "system");
        let parts = system["content"].as_array().unwrap();
        assert!(
            parts
                .iter()
                .any(|p| p["type"] == "text" && p["text"] == "Company policy"),
            "context surfaced: {parts:?}"
        );
        assert!(
            parts.iter().any(|p| p["type"] == "file"),
            "document still present: {parts:?}"
        );
        // Verbatim system blocks still win toward Anthropic.
        let back = crate::anthropic_upstream::openai_to_anthropic_request(&out).unwrap();
        assert_eq!(back["system"][1]["context"], "Company policy", "{back}");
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
        // 11 prompt - 3 cache-read - 2 cache-creation = 6 uncached.
        assert!(delta.contains("\"input_tokens\":6"), "{delta}");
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
    fn post_finish_content_frame_ignored_whole_usage_not_captured() {
        // Wave 79 audit: after the finish chunk, a content
        // frame carrying finish length + usage 999 was
        // dropped as content but its usage captured and
        // shown as the terminal usage. Post-terminal
        // frames are ignored whole; only a pure trailing
        // usage chunk completes the terminal usage.
        let mut state = AnthropicStreamState::new("m");
        let mut all = Vec::new();
        for chunk in [
            json!({"choices": [{"delta": {"content": "hi"}, "finish_reason": "stop"}]}),
            json!({"choices": [{"delta": {"content": "POST"},
                                 "finish_reason": "length"}],
                   "usage": {"prompt_tokens": 999, "completion_tokens": 999}}),
        ] {
            all.extend(openai_chunk_to_anthropic_events(
                &chunk.to_string(),
                &mut state,
            ));
        }
        all.extend(openai_chunk_to_anthropic_events("[DONE]", &mut state));
        let joined = all.join("\n");
        assert!(!joined.contains("POST"), "{joined}");
        assert!(!joined.contains("999"), "{joined}");
        assert!(!joined.contains("max_tokens"), "{joined}");
        assert!(joined.contains("end_turn"), "{joined}");
    }

    #[test]
    fn early_partial_usage_still_defers_for_trailing_final_usage() {
        // Wave 44 audit B5/B6: an early partial usage chunk
        // used to satisfy the finish check, so the terminal
        // events flushed on finish_reason with partial figures
        // and the trailing final usage was dropped. Defer
        // unless the finish chunk itself carried usage; a
        // trailing cache_creation 0 must not overwrite the
        // stated creation count either.
        let mut state = AnthropicStreamState::new("m");
        let mut all = Vec::new();
        all.extend(openai_chunk_to_anthropic_events(
            &json!({
                "choices": [{"delta": {"content": "hello"}, "finish_reason": null}],
                "usage": {"prompt_tokens": 11, "completion_tokens": 1,
                          "cache_creation_input_tokens": 5}
            })
            .to_string(),
            &mut state,
        ));
        let finish = openai_chunk_to_anthropic_events(
            &json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}).to_string(),
            &mut state,
        );
        assert!(
            !finish.iter().any(|e| e.contains("message_delta")),
            "early partial usage must not defeat deferral: {finish:?}"
        );
        all.extend(finish);
        all.extend(openai_chunk_to_anthropic_events(
            &json!({
                "choices": [],
                "usage": {"prompt_tokens": 11, "completion_tokens": 7,
                          "cache_creation_input_tokens": 0}
            })
            .to_string(),
            &mut state,
        ));
        all.extend(openai_chunk_to_anthropic_events("[DONE]", &mut state));
        let delta = all
            .iter()
            .find(|e| e.contains("message_delta"))
            .expect("message_delta");
        assert!(
            delta.contains("\"output_tokens\":7"),
            "final usage: {delta}"
        );
        assert!(
            delta.contains("\"cache_creation_input_tokens\":5"),
            "zero must not overwrite stated creation: {delta}"
        );
        assert!(delta.contains("\"input_tokens\":6"), "{delta}");
    }

    #[test]
    fn split_terminal_usage_defers_for_missing_side_wave85() {
        // Wave 85 batch A: finish chunk prompt-only
        // flushed the terminal at once, dropping the
        // trailing completion-only chunk. A one-sided
        // finish usage defers like no usage; the
        // trailing side completes it.
        let mut state = AnthropicStreamState::new("m");
        let mut all = Vec::new();
        all.extend(openai_chunk_to_anthropic_events(
            &json!({"choices": [{"delta": {"content": "hi"},
                                 "finish_reason": null}]})
            .to_string(),
            &mut state,
        ));
        let finish = openai_chunk_to_anthropic_events(
            &json!({"choices": [{"delta": {}, "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 10}})
            .to_string(),
            &mut state,
        );
        assert!(
            !finish.iter().any(|e| e.contains("message_delta")),
            "one-sided finish usage must defer: {finish:?}"
        );
        all.extend(finish);
        all.extend(openai_chunk_to_anthropic_events(
            &json!({"choices": [], "usage": {"completion_tokens": 5}}).to_string(),
            &mut state,
        ));
        all.extend(openai_chunk_to_anthropic_events("[DONE]", &mut state));
        let delta = all
            .iter()
            .find(|e| e.contains("message_delta"))
            .expect("message_delta");
        assert!(delta.contains("\"input_tokens\":10"), "{delta}");
        assert!(delta.contains("\"output_tokens\":5"), "{delta}");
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

    #[test]
    fn length_finish_never_masks_truncated_tool_call_as_tool_use() {
        // Regression (item 1): truncated arguments became input:{}
        // with stop_reason tool_use — a callable fabricated call.
        let resp = json!({
            "id": "c1",
            "choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [
                {"id": "call_1", "type": "function", "function": {"name": "get_weather", "arguments": "{\"city\": \"Par"}}
            ]}, "finish_reason": "length"}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5}
        });
        let out = openai_to_anthropic_response(&resp, "m");
        assert_eq!(out["stop_reason"], "max_tokens");
        assert!(
            !out["content"]
                .as_array()
                .unwrap()
                .iter()
                .any(|b| b["type"] == "tool_use"),
            "no fabricated callable tool_use: {out}"
        );
        assert!(
            out["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("incomplete tool call"),
            "{out}"
        );
    }

    #[test]
    fn tool_arguments_object_and_non_object_shapes() {
        // Arguments as a JSON object (not a string) must be accepted;
        // non-object arguments must not produce non-object input.
        let resp = json!({
            "id": "c1",
            "choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [
                {"id": "a", "type": "function", "function": {"name": "f", "arguments": {"x": 1}}},
                {"id": "b", "type": "function", "function": {"name": "g", "arguments": "[1,2]"}},
                {"id": "c", "type": "function", "function": {"name": "h", "arguments": "\"raw\""}}
            ]}, "finish_reason": "tool_calls"}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1}
        });
        let out = openai_to_anthropic_response(&resp, "m");
        assert_eq!(out["stop_reason"], "tool_use");
        assert_eq!(out["content"][0]["input"], json!({"x": 1}));
        assert_eq!(out["content"][1]["input"], json!({"value": [1, 2]}));
        assert_eq!(out["content"][2]["input"], json!({"value": "raw"}));
    }

    #[test]
    fn streaming_fragmented_name_and_late_id_are_buffered_whole() {
        // Regression (item 2): the block opened as id:"" name:"get_"
        // and the rest of the identity was dropped.
        let mut state = AnthropicStreamState::new("m");
        let mut all = Vec::new();
        for chunk in [
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "function": {"name": "get_"}}]}, "finish_reason": null}]}),
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "function": {"name": "weather"}}]}, "finish_reason": null}]}),
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "call_9", "function": {"arguments": "{\"city\":\"Paris\"}"}}]}, "finish_reason": null}]}),
            json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
        ] {
            all.extend(openai_chunk_to_anthropic_events(
                &chunk.to_string(),
                &mut state,
            ));
        }
        all.extend(openai_chunk_to_anthropic_events("[DONE]", &mut state));
        let joined = all.join("");
        assert!(joined.contains("\"name\":\"get_weather\""), "{joined}");
        assert!(joined.contains("\"id\":\"call_9\""), "{joined}");
        assert!(!joined.contains("\"name\":\"get_\""), "{joined}");
        assert!(joined.contains("Paris"), "{joined}");
    }

    #[test]
    fn streaming_same_index_new_id_opens_a_new_block() {
        // Regression (item 2): index reuse merged distinct calls.
        let mut state = AnthropicStreamState::new("m");
        let mut all = Vec::new();
        for chunk in [
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "c1", "function": {"name": "f", "arguments": "{}"}}]}, "finish_reason": null}]}),
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "function": {"arguments": ""}}]}, "finish_reason": null}]}),
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "c2", "function": {"name": "g", "arguments": "{\"y\":2}"}}]}, "finish_reason": null}]}),
            json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
        ] {
            all.extend(openai_chunk_to_anthropic_events(
                &chunk.to_string(),
                &mut state,
            ));
        }
        all.extend(openai_chunk_to_anthropic_events("[DONE]", &mut state));
        let joined = all.join("");
        assert!(joined.contains("\"id\":\"c1\""), "{joined}");
        assert!(joined.contains("\"id\":\"c2\""), "{joined}");
        assert!(joined.contains("\"name\":\"g\""), "{joined}");
        // c1's block is stopped before c2's opens.
        let c1_stop = joined.find("content_block_stop").unwrap();
        let c2_start = joined.find("\"id\":\"c2\"").unwrap();
        assert!(c1_stop < c2_start, "{joined}");
    }

    #[test]
    fn streaming_parallel_calls_without_index_do_not_merge() {
        // Regression (item 2): missing index defaulted to 0, merging
        // parallel calls into one block.
        let mut state = AnthropicStreamState::new("m");
        let mut all = Vec::new();
        for chunk in [
            json!({"choices": [{"delta": {"tool_calls": [
                {"id": "c1", "function": {"name": "f", "arguments": "{\"a\":1}"}},
                {"id": "c2", "function": {"name": "g", "arguments": "{\"b\":2}"}}
            ]}, "finish_reason": null}]}),
            json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
        ] {
            all.extend(openai_chunk_to_anthropic_events(
                &chunk.to_string(),
                &mut state,
            ));
        }
        all.extend(openai_chunk_to_anthropic_events("[DONE]", &mut state));
        let joined = all.join("");
        assert!(
            joined.contains("\"id\":\"c1\"") && joined.contains("\"id\":\"c2\""),
            "{joined}"
        );
        assert_eq!(
            joined.matches("\"type\":\"content_block_start\"").count(),
            2,
            "{joined}"
        );
    }

    #[test]
    fn streaming_length_finish_wins_over_tool_call() {
        let mut state = AnthropicStreamState::new("m");
        let mut all = Vec::new();
        for chunk in [
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "c1", "function": {"name": "f", "arguments": "{\"a\":"}}]}, "finish_reason": null}]}),
            json!({"choices": [{"delta": {}, "finish_reason": "length"}]}),
        ] {
            all.extend(openai_chunk_to_anthropic_events(
                &chunk.to_string(),
                &mut state,
            ));
        }
        all.extend(openai_chunk_to_anthropic_events("[DONE]", &mut state));
        let joined = all.join("");
        assert!(
            joined.contains("\"stop_reason\":\"max_tokens\""),
            "{joined}"
        );
    }

    #[test]
    fn thinking_config_and_blocks_survive_toward_anthropic_upstream() {
        // Regression (item 3): thinking config and signed thinking
        // blocks were dropped.
        let req = json!({
            "model": "m",
            "max_tokens": 8192,
            "thinking": {"type": "enabled", "budget_tokens": 4096},
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "hmm", "signature": "sig123"},
                    {"type": "tool_use", "id": "tu1", "name": "f", "input": {"x": 1}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "tu1", "content": "ok"}
                ]}
            ]
        });
        let canonical = anthropic_to_openai_request(&req).unwrap();
        assert_eq!(canonical["reasoning_effort"], "low");
        let assistant = canonical["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["role"] == "assistant")
            .unwrap();
        assert_eq!(assistant["reasoning_content"], "hmm");
        // Round trip back to Anthropic shape restores config + signature.
        let back = crate::anthropic_upstream::openai_to_anthropic_request(&canonical).unwrap();
        assert_eq!(
            back["thinking"],
            json!({"type": "enabled", "budget_tokens": 4096})
        );
        let blocks = back["messages"][1]["content"].as_array().unwrap();
        assert_eq!(blocks[0]["type"], "thinking");
        assert_eq!(blocks[0]["signature"], "sig123");
        assert_eq!(blocks[1]["type"], "tool_use");
    }

    #[test]
    fn thinking_only_assistant_turn_is_not_null_content() {
        let req = json!({
            "model": "m",
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "only thinking", "signature": "s"}
                ]},
                {"role": "user", "content": "go on"}
            ]
        });
        let out = anthropic_to_openai_request(&req).unwrap();
        let assistant = out["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["role"] == "assistant")
            .unwrap();
        assert_eq!(assistant["content"], "");
        assert_eq!(assistant["reasoning_content"], "only thinking");
        assert!(assistant.get("tool_calls").is_none());
    }

    #[test]
    fn streaming_reasoning_becomes_thinking_block_once() {
        // reasoning_content + reasoning carrying the same text must
        // not double the thinking.
        let mut state = AnthropicStreamState::new("m");
        let chunk = json!({"choices": [{"delta": {
            "reasoning_content": "thinking hard",
            "reasoning": "thinking hard",
            "content": "answer"
        }, "finish_reason": null}]})
        .to_string();
        let evs = openai_chunk_to_anthropic_events(&chunk, &mut state);
        let joined = evs.join("");
        assert!(joined.contains("\"type\":\"thinking\""), "{joined}");
        assert_eq!(joined.matches("thinking hard").count(), 1, "{joined}");
        assert!(joined.contains("thinking_delta"), "{joined}");
        assert!(joined.contains("answer"), "{joined}");
    }

    #[test]
    fn document_block_becomes_file_part_and_round_trips() {
        // Regression (item 4): document blocks were silently dropped;
        // a document-only turn vanished.
        let req = json!({
            "model": "m",
            "messages": [{"role": "user", "content": [
                {"type": "document", "title": "report.pdf",
                 "source": {"type": "base64", "media_type": "application/pdf", "data": "JVBERi0="}}
            ]}]
        });
        let canonical = anthropic_to_openai_request(&req).unwrap();
        let msgs = canonical["messages"].as_array().unwrap();
        assert_eq!(
            msgs.len(),
            1,
            "document-only turn must not vanish: {canonical}"
        );
        let part = &msgs[0]["content"][0];
        assert_eq!(part["type"], "file");
        assert_eq!(part["file"]["filename"], "report.pdf");
        assert_eq!(
            part["file"]["file_data"],
            "data:application/pdf;base64,JVBERi0="
        );
        let back = crate::anthropic_upstream::openai_to_anthropic_request(&canonical).unwrap();
        let block = &back["messages"][0]["content"][0];
        assert_eq!(block["type"], "document");
        assert_eq!(block["source"]["data"], "JVBERi0=");
        assert_eq!(block["title"], "report.pdf");
    }

    #[test]
    fn search_result_and_unknown_blocks_are_not_dropped() {
        let req = json!({
            "model": "m",
            "messages": [{"role": "user", "content": [
                {"type": "search_result", "source": "https://example.test",
                 "title": "Example", "content": [{"type": "text", "text": "found it"}]},
                {"type": "container_upload", "file_id": "file_1"}
            ]}]
        });
        let canonical = anthropic_to_openai_request(&req).unwrap();
        let text = canonical["messages"][0]["content"].to_string();
        assert!(text.contains("found it"), "{text}");
        assert!(
            text.contains("unsupported Anthropic content block"),
            "{text}"
        );
        // Verbatim round trip restores both blocks exactly.
        let back = crate::anthropic_upstream::openai_to_anthropic_request(&canonical).unwrap();
        let blocks = back["messages"][0]["content"].as_array().unwrap();
        assert_eq!(blocks[0]["type"], "search_result");
        assert_eq!(blocks[1]["type"], "container_upload");
    }

    #[test]
    fn cache_control_breakpoints_survive_round_trip() {
        // Regression (item 5): cache_control was dropped everywhere.
        let req = json!({
            "model": "m",
            "system": [{"type": "text", "text": "sys", "cache_control": {"type": "ephemeral"}}],
            "tools": [{"name": "f", "description": "d",
                       "input_schema": {"type": "object"},
                       "cache_control": {"type": "ephemeral"}}],
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "long context", "cache_control": {"type": "ephemeral"}},
                {"type": "text", "text": "question"}
            ]}]
        });
        let canonical = anthropic_to_openai_request(&req).unwrap();
        assert_eq!(
            canonical["messages"][0]["content"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        assert_eq!(
            canonical["tools"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        assert_eq!(
            canonical["messages"][1]["content"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        let back = crate::anthropic_upstream::openai_to_anthropic_request(&canonical).unwrap();
        assert_eq!(
            back["system"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        assert_eq!(
            back["tools"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        assert_eq!(
            back["messages"][0]["content"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
    }

    #[test]
    fn tool_result_is_error_and_mixed_ordering_round_trip() {
        // Regression (item 7): is_error dropped; [text, tool_result]
        // ordering scrambled by the canonical split.
        let req = json!({
            "model": "m",
            "messages": [
                {"role": "user", "content": "run it"},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "tu1", "name": "f", "input": {}}
                ]},
                {"role": "user", "content": [
                    {"type": "text", "text": "here is the result:"},
                    {"type": "tool_result", "tool_use_id": "tu1",
                     "content": "boom", "is_error": true}
                ]}
            ]
        });
        let canonical = anthropic_to_openai_request(&req).unwrap();
        let tool_msg = canonical["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["role"] == "tool")
            .unwrap();
        assert_eq!(tool_msg["_vibe_is_error"], true);
        let back = crate::anthropic_upstream::openai_to_anthropic_request(&canonical).unwrap();
        let blocks = back["messages"][2]["content"].as_array().unwrap();
        assert_eq!(blocks[0]["type"], "text");
        assert_eq!(blocks[0]["text"], "here is the result:");
        assert_eq!(blocks[1]["type"], "tool_result");
        assert_eq!(blocks[1]["is_error"], true);
    }

    #[test]
    fn refusal_and_content_filter_map_to_refusal_stop_reason() {
        // Regression (item 10): content_filter became end_turn and
        // the refusal text was lost.
        let resp = json!({
            "id": "c1",
            "choices": [{"message": {"role": "assistant", "content": null,
                                     "refusal": "I can't help with that."},
                         "finish_reason": "content_filter"}],
            "usage": {"prompt_tokens": 3, "completion_tokens": 4}
        });
        let out = openai_to_anthropic_response(&resp, "m");
        assert_eq!(out["stop_reason"], "refusal");
        assert_eq!(out["content"][0]["text"], "I can't help with that.");
    }

    #[test]
    fn params_top_k_parallel_and_output_config_map() {
        // Item 12: top_k, disable_parallel_tool_use, output_config.
        let req = json!({
            "model": "m",
            "top_k": 40,
            "tool_choice": {"type": "auto", "disable_parallel_tool_use": true},
            "output_config": {
                "effort": "max",
                "format": {"type": "json_schema",
                           "schema": {"type": "object", "properties": {"a": {"type": "string"}}}}
            },
            "messages": [{"role": "user", "content": "hi"}]
        });
        let canonical = anthropic_to_openai_request(&req).unwrap();
        assert_eq!(canonical["top_k"], 40);
        assert_eq!(canonical["parallel_tool_calls"], false);
        assert_eq!(canonical["reasoning_effort"], "xhigh");
        assert_eq!(canonical["response_format"]["type"], "json_schema");
        let back = crate::anthropic_upstream::openai_to_anthropic_request(&canonical).unwrap();
        assert_eq!(back["top_k"], 40);
        assert_eq!(back["tool_choice"]["disable_parallel_tool_use"], true);
        assert_eq!(back["output_config"]["effort"], "max");
        assert_eq!(back["output_config"]["format"]["type"], "json_schema");
    }

    #[test]
    fn response_reasoning_becomes_thinking_block() {
        let resp = json!({
            "id": "c1",
            "choices": [{"message": {"role": "assistant", "content": "done",
                                     "reasoning_content": "worked it out",
                                     "reasoning": "worked it out"},
                         "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 3, "completion_tokens": 4}
        });
        let out = openai_to_anthropic_response(&resp, "m");
        assert_eq!(out["content"][0]["type"], "thinking");
        assert_eq!(out["content"][0]["thinking"], "worked it out");
        assert_eq!(out["content"][1]["text"], "done");
    }

    #[test]
    fn streaming_name_fragment_after_open_reopens_corrected() {
        // Identity that changes after the block opened closes it and
        // reopens with the corrected name instead of dropping the
        // fragment.
        let mut state = AnthropicStreamState::new("m");
        let mut all = Vec::new();
        for chunk in [
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "c1", "function": {"name": "get_", "arguments": "{\"a\":"}}]}, "finish_reason": null}]}),
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "function": {"arguments": "1}"}}]}, "finish_reason": null}]}),
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "function": {"name": "weather", "arguments": ""}}]}, "finish_reason": null}]}),
            json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
        ] {
            all.extend(openai_chunk_to_anthropic_events(
                &chunk.to_string(),
                &mut state,
            ));
        }
        all.extend(openai_chunk_to_anthropic_events("[DONE]", &mut state));
        let joined = all.join("");
        assert!(joined.contains("\"name\":\"get_weather\""), "{joined}");
    }

    #[test]
    fn document_context_and_file_image_are_preserved() {
        let req = json!({
            "model": "m",
            "messages": [{"role": "user", "content": [
                {"type": "document", "context": "Q3 numbers",
                 "source": {"type": "url", "url": "https://example.test/r.pdf"}},
                {"type": "image", "source": {"type": "file", "file_id": "file_9"}}
            ]}]
        });
        let canonical = anthropic_to_openai_request(&req).unwrap();
        let text = canonical["messages"][0]["content"].to_string();
        assert!(text.contains("Q3 numbers"), "{text}");
        assert!(text.contains("file_9"), "{text}");
        let back = crate::anthropic_upstream::openai_to_anthropic_request(&canonical).unwrap();
        let blocks = back["messages"][0]["content"].as_array().unwrap();
        assert_eq!(blocks[0]["context"], "Q3 numbers");
        assert_eq!(blocks[1]["source"]["file_id"], "file_9");
    }

    #[test]
    fn stream_tool_call_caps_fail_cleanly() {
        // Distinct tool calls per stream are capped: the 257th
        // distinct index fails the stream with an error event
        // instead of retaining state, and the stream stays
        // terminated afterwards.
        let mut state = AnthropicStreamState::new("m");
        let mut errored = false;
        for i in 0..=MAX_TOOL_CALLS_PER_STREAM {
            let chunk = json!({"choices": [{"delta": {"tool_calls": [
                {"index": i, "id": format!("call_{i}"),
                 "function": {"name": "f", "arguments": "{}"}}
            ]}, "finish_reason": null}]})
            .to_string();
            let evs = openai_chunk_to_anthropic_events(&chunk, &mut state);
            if evs.iter().any(|e| e.contains("event: error")) {
                assert_eq!(
                    i, MAX_TOOL_CALLS_PER_STREAM,
                    "cap binds exactly at the limit"
                );
                errored = true;
            }
        }
        assert!(errored, "stream failed at the tool-call cap");
        assert!(state.errored && state.finished);
        assert!(state.tool_calls.len() <= MAX_TOOL_CALLS_PER_STREAM);
        let chunk =
            json!({"choices": [{"delta": {"content": "late"}, "finish_reason": null}]}).to_string();
        assert!(
            openai_chunk_to_anthropic_events(&chunk, &mut state).is_empty(),
            "nothing after the terminal error"
        );

        // Oversized id (which would become a synthetic_keys key)
        // and oversized name fail the same way, before retention.
        for tc in [
            json!({"id": "x".repeat(MAX_TOOL_ID_BYTES + 1),
                   "function": {"name": "f", "arguments": "{}"}}),
            json!({"index": 0, "id": "c1",
                   "function": {"name": "n".repeat(MAX_TOOL_NAME_BYTES + 1),
                                "arguments": "{}"}}),
        ] {
            let mut state = AnthropicStreamState::new("m");
            let chunk = json!({"choices": [{"delta": {"tool_calls": [tc]},
                                            "finish_reason": null}]})
            .to_string();
            let evs = openai_chunk_to_anthropic_events(&chunk, &mut state);
            assert!(
                evs.iter().any(|e| e.contains("event: error")),
                "oversized identity fails cleanly: {evs:?}"
            );
            assert!(state.synthetic_keys.is_empty(), "oversized id never keyed");
        }

        // Buffered arguments: identity withheld (no id/name) while
        // argument text streams in — the per-call buffer cap fails
        // the stream instead of buffering without bound.
        let mut state = AnthropicStreamState::new("m");
        let big = "a".repeat(MAX_BUFFERED_ARGS_BYTES_PER_CALL + 1);
        let chunk = json!({"choices": [{"delta": {"tool_calls": [
            {"index": 0, "function": {"arguments": big}}
        ]}, "finish_reason": null}]})
        .to_string();
        let evs = openai_chunk_to_anthropic_events(&chunk, &mut state);
        assert!(
            evs.iter().any(|e| e.contains("event: error")),
            "buffer cap fails cleanly"
        );
        assert!(
            state.tool_calls[&0].buffered_args.len() <= MAX_BUFFERED_ARGS_BYTES_PER_CALL,
            "buffer never grew past the cap"
        );
    }

    #[test]
    fn stream_verbatim_block_state_is_capped() {
        // Batch C audit: verbatim_blocks (distinct upstream
        // server-tool block indices) grew without bound, unlike
        // tool_calls. Past the cap the stream fails with an error
        // event instead of retaining more state.
        let mut state = AnthropicStreamState::new("m");
        let mut errored = false;
        for i in 0..=MAX_TOOL_CALLS_PER_STREAM {
            let chunk = json!({"choices": [{"delta": {
                "_vibe_anthropic_block": {"type": "server_tool_use",
                    "id": format!("srv_{i}"), "name": "web_search",
                    "input": {}, "_vibe_index": i}
            }, "finish_reason": null}]})
            .to_string();
            let evs = openai_chunk_to_anthropic_events(&chunk, &mut state);
            if evs.iter().any(|e| e.contains("event: error")) {
                assert_eq!(
                    i, MAX_TOOL_CALLS_PER_STREAM,
                    "cap binds exactly at the limit"
                );
                errored = true;
            }
        }
        assert!(errored, "stream failed at the verbatim-block cap");
        assert!(state.errored && state.finished);
        assert!(state.verbatim_blocks.len() <= MAX_TOOL_CALLS_PER_STREAM);
    }

    #[test]
    fn verbatim_delta_after_interleaving_reopens_block() {
        // Batch C audit: a verbatim delta arriving after another
        // block had closed the verbatim block was emitted against
        // the stopped index with no new content_block_start — a
        // protocol violation strict clients reject. Like an
        // interleaved tool call (and text/thinking), the block
        // reopens under a fresh index with its start re-emitted.
        let mut state = AnthropicStreamState::new("m");
        let mut all: Vec<String> = Vec::new();
        let start = json!({"choices": [{"delta": {
            "_vibe_anthropic_block": {"type": "server_tool_use",
                "id": "srv_1", "name": "web_search", "input": {},
                "_vibe_index": 0}
        }, "finish_reason": null}]})
        .to_string();
        all.extend(openai_chunk_to_anthropic_events(&start, &mut state));
        // Text interleaves: closes the verbatim block (index 0),
        // opens a text block (index 1).
        let text = json!({"choices": [{"delta": {"content": "hi"},
                                       "finish_reason": null}]})
        .to_string();
        all.extend(openai_chunk_to_anthropic_events(&text, &mut state));
        // The verbatim block's input delta resumes.
        let delta = json!({"choices": [{"delta": {
            "_vibe_anthropic_block_delta": {"index": 0, "delta": {
                "type": "input_json_delta",
                "partial_json": "{\"query\":\"rust\"}"}}
        }, "finish_reason": null}]})
        .to_string();
        all.extend(openai_chunk_to_anthropic_events(&delta, &mut state));
        all.extend(openai_chunk_to_anthropic_events("[DONE]", &mut state));

        // Parse the frames and check the block lifecycle: every
        // delta targets a block that is currently open (started
        // and not yet stopped), and the resumed delta rides a
        // re-emitted server_tool_use start at a fresh index.
        let mut open: Option<u64> = None;
        let mut server_starts: Vec<u64> = Vec::new();
        let mut resumed_at: Option<u64> = None;
        for ev in &all {
            let data = ev
                .lines()
                .find_map(|l| l.strip_prefix("data: "))
                .expect("frame carries data");
            let v: Value = serde_json::from_str(data).unwrap();
            match v["type"].as_str() {
                Some("content_block_start") => {
                    let idx = v["index"].as_u64().unwrap();
                    assert!(open.is_none(), "start {idx} while {open:?} open: {all:?}");
                    open = Some(idx);
                    if v["content_block"]["type"] == "server_tool_use" {
                        server_starts.push(idx);
                    }
                }
                Some("content_block_delta") => {
                    let idx = v["index"].as_u64().unwrap();
                    assert_eq!(
                        open,
                        Some(idx),
                        "delta for stopped/unopened block {idx}: {all:?}"
                    );
                    if v["delta"]["partial_json"] == "{\"query\":\"rust\"}" {
                        resumed_at = Some(idx);
                    }
                }
                Some("content_block_stop") => {
                    let idx = v["index"].as_u64().unwrap();
                    assert_eq!(open, Some(idx), "stop for unopened block {idx}");
                    open = None;
                }
                _ => {}
            }
        }
        assert_eq!(server_starts.len(), 2, "start re-emitted: {all:?}");
        assert_ne!(server_starts[0], server_starts[1], "fresh index on reopen");
        assert_eq!(resumed_at, Some(server_starts[1]));
    }

    // -- wave 14 translate audit -------------------------------------------

    #[test]
    fn pause_turn_and_server_tool_blocks_round_trip() {
        let anthropic = json!({
            "id": "msg_1", "type": "message", "role": "assistant", "model": "m",
            "content": [
                {"type": "server_tool_use", "id": "srvtoolu_1", "name": "web_search",
                 "input": {"query": "rust"}},
                {"type": "web_search_tool_result", "tool_use_id": "srvtoolu_1",
                 "content": [{"type": "web_search_result", "title": "Rust",
                              "url": "https://rust-lang.org", "encrypted_content": "abc"}]},
                {"type": "text", "text": "searching"}
            ],
            "stop_reason": "pause_turn", "stop_sequence": null,
            "usage": {"input_tokens": 10, "output_tokens": 5}
        });
        let canonical = crate::anthropic_upstream::anthropic_to_openai_response(&anthropic, "m");
        // Toward OpenAI clients: never a callable tool call for a
        // server tool (the client must not execute it locally).
        assert!(
            canonical["choices"][0]["message"]
                .get("tool_calls")
                .is_none(),
            "{canonical}"
        );
        let back = openai_to_anthropic_response(&canonical, "m");
        assert_eq!(back["stop_reason"], "pause_turn", "{back}");
        assert_eq!(back["content"][0], anthropic["content"][0], "{back}");
        assert_eq!(back["content"][1], anthropic["content"][1], "{back}");
        assert_eq!(back["content"][2]["text"], "searching", "{back}");
        assert_eq!(back["id"], "msg_1", "no msg_ double prefix: {back}");
    }

    #[test]
    fn model_context_window_exceeded_stream_round_trip() {
        // Wave 73 audit: the non-streaming converter
        // restores `model_context_window_exceeded` from the
        // canonical choice, but the stream converter only
        // restored `pause_turn` and reported `max_tokens`,
        // losing the stated stop reason on streamed turns.
        let mut upstream = crate::anthropic_upstream::AnthropicToOpenAiStream::new("m");
        let mut chunks = Vec::new();
        for ev in [
            json!({"type": "message_start", "message": {"id": "msg_1", "usage": {"input_tokens": 3}}}),
            json!({"type": "content_block_start", "index": 0,
                   "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 0,
                   "delta": {"type": "text_delta", "text": "hi"}}),
            json!({"type": "message_delta",
                   "delta": {"stop_reason": "model_context_window_exceeded",
                             "stop_sequence": null},
                   "usage": {"output_tokens": 4}}),
            json!({"type": "message_stop"}),
        ] {
            chunks.extend(upstream.push(&ev.to_string()));
        }
        let mut state = AnthropicStreamState::new("m");
        let mut events = Vec::new();
        for chunk in &chunks {
            events.extend(openai_chunk_to_anthropic_events(chunk, &mut state));
        }
        events.extend(openai_chunk_to_anthropic_events("[DONE]", &mut state));
        let joined = events.join("");
        assert!(
            joined.contains("\"stop_reason\":\"model_context_window_exceeded\""),
            "{joined}"
        );
    }

    #[test]
    fn pause_turn_stream_round_trip() {
        let mut upstream = crate::anthropic_upstream::AnthropicToOpenAiStream::new("m");
        let mut chunks = Vec::new();
        for ev in [
            json!({"type": "message_start", "message": {"id": "msg_1", "usage": {"input_tokens": 3}}}),
            json!({"type": "content_block_start", "index": 0,
                   "content_block": {"type": "server_tool_use", "id": "srvtoolu_1",
                                     "name": "web_search", "input": {}}}),
            json!({"type": "content_block_delta", "index": 0,
                   "delta": {"type": "input_json_delta", "partial_json": "{\"query\":\"rust\"}"}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "content_block_start", "index": 1,
                   "content_block": {"type": "web_search_tool_result",
                                     "tool_use_id": "srvtoolu_1", "content": []}}),
            json!({"type": "content_block_stop", "index": 1}),
            json!({"type": "message_delta",
                   "delta": {"stop_reason": "pause_turn", "stop_sequence": null},
                   "usage": {"output_tokens": 4}}),
            json!({"type": "message_stop"}),
        ] {
            chunks.extend(upstream.push(&ev.to_string()));
        }
        let joined = chunks.join("\n");
        assert!(
            !joined.contains("\"tool_calls\""),
            "no callable call: {joined}"
        );
        let mut state = AnthropicStreamState::new("m");
        let mut events = Vec::new();
        for chunk in &chunks {
            events.extend(openai_chunk_to_anthropic_events(chunk, &mut state));
        }
        events.extend(openai_chunk_to_anthropic_events("[DONE]", &mut state));
        let joined = events.join("");
        assert!(joined.contains("server_tool_use"), "{joined}");
        assert!(joined.contains("web_search_tool_result"), "{joined}");
        assert!(
            joined.contains("\\\"query\\\":\\\"rust\\\"") || joined.contains("query"),
            "{joined}"
        );
        assert!(
            joined.contains("\"stop_reason\":\"pause_turn\""),
            "{joined}"
        );
    }

    #[test]
    fn request_fields_and_response_usage_extras_round_trip() {
        let req = json!({
            "model": "m", "max_tokens": 100,
            "service_tier": "standard_only",
            "container": {"id": "cont_1"},
            "mcp_servers": [{"type": "url", "url": "https://mcp.example", "name": "x"}],
            "context_management": {"edits": [{"type": "clear_tool_uses_20250919"}]},
            "messages": [{"role": "user", "content": "hi"}]
        });
        let canonical = anthropic_to_openai_request(&req).unwrap();
        let back = crate::anthropic_upstream::openai_to_anthropic_request(&canonical).unwrap();
        assert_eq!(back["service_tier"], "standard_only", "{back}");
        assert_eq!(back["container"]["id"], "cont_1", "{back}");
        assert_eq!(back["mcp_servers"][0]["name"], "x", "{back}");
        assert_eq!(
            back["context_management"]["edits"][0]["type"], "clear_tool_uses_20250919",
            "{back}"
        );
        // Stripped toward OpenAI upstreams.
        let stripped = crate::chat::translate_request(
            vibe_router_core::WireFormat::OpenAi,
            vibe_router_core::WireFormat::OpenAi,
            canonical,
            false,
        );
        assert!(!stripped.to_string().contains("_vibe_"), "{stripped}");

        let anthropic = json!({
            "id": "msg_2", "type": "message", "role": "assistant", "model": "m",
            "content": [{"type": "text", "text": "hi"}],
            "stop_reason": "end_turn", "stop_sequence": null,
            "container": {"id": "cont_1", "expires_at": "2027-01-01T00:00:00Z"},
            "usage": {"input_tokens": 10, "output_tokens": 5,
                      "cache_creation_input_tokens": 7,
                      "cache_creation": {"ephemeral_5m_input_tokens": 3,
                                         "ephemeral_1h_input_tokens": 4},
                      "server_tool_use": {"web_search_requests": 2}}
        });
        let canonical = crate::anthropic_upstream::anthropic_to_openai_response(&anthropic, "m");
        let back = openai_to_anthropic_response(&canonical, "m");
        assert_eq!(back["container"]["id"], "cont_1", "{back}");
        assert_eq!(
            back["usage"]["server_tool_use"]["web_search_requests"], 2,
            "{back}"
        );
        assert_eq!(
            back["usage"]["cache_creation"]["ephemeral_1h_input_tokens"], 4,
            "{back}"
        );
    }

    #[test]
    fn streamed_tool_arguments_as_object_are_not_discarded() {
        let mut state = AnthropicStreamState::new("m");
        let mut all = Vec::new();
        for chunk in [
            json!({"choices": [{"delta": {"tool_calls": [
                {"index": 0, "id": "c1", "function": {"name": "f", "arguments": {"city": "Paris"}}}
            ]}, "finish_reason": null}]}),
            json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
        ] {
            all.extend(openai_chunk_to_anthropic_events(
                &chunk.to_string(),
                &mut state,
            ));
        }
        all.extend(openai_chunk_to_anthropic_events("[DONE]", &mut state));
        let joined = all.join("");
        assert!(
            joined.contains("Paris"),
            "object arguments survive: {joined}"
        );
    }

    #[test]
    fn response_to_stream_preserves_signature_citations_and_cache_usage() {
        let message = json!({
            "id": "msg_3", "type": "message", "role": "assistant", "model": "m",
            "content": [
                {"type": "thinking", "thinking": "hmm", "signature": "sig123"},
                {"type": "text", "text": "answer",
                 "citations": [{"type": "web_search_result_location",
                                "url": "https://example.test", "title": "T",
                                "cited_text": "answer"}]}
            ],
            "stop_reason": "end_turn", "stop_sequence": null,
            "usage": {"input_tokens": 10, "output_tokens": 5,
                      "cache_read_input_tokens": 3, "cache_creation_input_tokens": 2,
                      "server_tool_use": {"web_search_requests": 1}}
        });
        let joined = anthropic_response_to_stream_events(&message).join("");
        assert!(joined.contains("signature_delta"), "{joined}");
        assert!(joined.contains("sig123"), "{joined}");
        assert!(joined.contains("citations_delta"), "{joined}");
        assert!(joined.contains("example.test"), "{joined}");
        assert!(joined.contains("cache_read_input_tokens"), "{joined}");
        assert!(joined.contains("cache_creation_input_tokens"), "{joined}");
        assert!(joined.contains("server_tool_use"), "{joined}");
    }

    #[test]
    fn tool_identity_prefix_id_is_new_call_and_name_fragment_repeats() {
        // Prefix id after the first call opened: a new call, not a
        // cumulative id fragment merging into the old one.
        let mut state = AnthropicStreamState::new("m");
        let mut all = Vec::new();
        for chunk in [
            json!({"choices": [{"delta": {"tool_calls": [
                {"index": 0, "id": "call_1", "function": {"name": "f", "arguments": "{}"}}
            ]}, "finish_reason": null}]}),
            json!({"choices": [{"delta": {"tool_calls": [
                {"index": 0, "function": {"arguments": ""}}
            ]}, "finish_reason": null}]}),
            json!({"choices": [{"delta": {"tool_calls": [
                {"index": 0, "id": "call_12", "function": {"name": "g", "arguments": "{}"}}
            ]}, "finish_reason": null}]}),
            json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
        ] {
            all.extend(openai_chunk_to_anthropic_events(
                &chunk.to_string(),
                &mut state,
            ));
        }
        all.extend(openai_chunk_to_anthropic_events("[DONE]", &mut state));
        let joined = all.join("");
        assert!(joined.contains("\"name\":\"f\""), "{joined}");
        assert!(
            joined.contains("\"name\":\"g\""),
            "second call present: {joined}"
        );
        assert!(joined.contains("call_12"), "{joined}");

        // Name fragments "a" + "a" make "aa", not "a".
        let mut state = AnthropicStreamState::new("m");
        let mut all = Vec::new();
        for chunk in [
            json!({"choices": [{"delta": {"tool_calls": [
                {"index": 0, "id": "c1", "function": {"name": "a", "arguments": ""}}
            ]}, "finish_reason": null}]}),
            json!({"choices": [{"delta": {"tool_calls": [
                {"index": 0, "function": {"name": "a", "arguments": "{}"}}
            ]}, "finish_reason": null}]}),
            json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
        ] {
            all.extend(openai_chunk_to_anthropic_events(
                &chunk.to_string(),
                &mut state,
            ));
        }
        all.extend(openai_chunk_to_anthropic_events("[DONE]", &mut state));
        let joined = all.join("");
        assert!(joined.contains("\"name\":\"aa\""), "{joined}");
    }

    #[test]
    fn refusal_delta_with_empty_content_and_legacy_function_call() {
        let mut state = AnthropicStreamState::new("m");
        let chunk = json!({"choices": [{"delta": {"content": "", "refusal": "cannot help"},
                                         "finish_reason": "content_filter"}]});
        let mut all = openai_chunk_to_anthropic_events(&chunk.to_string(), &mut state);
        all.extend(openai_chunk_to_anthropic_events("[DONE]", &mut state));
        let joined = all.join("");
        assert!(joined.contains("cannot help"), "{joined}");
        assert!(joined.contains("\"stop_reason\":\"refusal\""), "{joined}");

        // Legacy function_call in a response.
        let resp = json!({
            "id": "c1",
            "choices": [{"message": {"role": "assistant", "content": null,
                "function_call": {"name": "get_weather", "arguments": "{\"city\":\"Paris\"}"}},
                "finish_reason": "function_call"}],
            "usage": {"prompt_tokens": 3, "completion_tokens": 4}
        });
        let out = openai_to_anthropic_response(&resp, "m");
        assert_eq!(out["stop_reason"], "tool_use", "{out}");
        assert_eq!(out["content"][0]["type"], "tool_use", "{out}");
        assert_eq!(out["content"][0]["name"], "get_weather", "{out}");
        assert_eq!(out["content"][0]["input"]["city"], "Paris", "{out}");

        // Legacy function_call streamed.
        let mut state = AnthropicStreamState::new("m");
        let mut all = Vec::new();
        for chunk in [
            json!({"choices": [{"delta": {"function_call": {"name": "get_weather", "arguments": ""}},
                                 "finish_reason": null}]}),
            json!({"choices": [{"delta": {"function_call": {"arguments": "{\"city\":\"Paris\"}"}},
                                 "finish_reason": null}]}),
            json!({"choices": [{"delta": {}, "finish_reason": "function_call"}]}),
        ] {
            all.extend(openai_chunk_to_anthropic_events(
                &chunk.to_string(),
                &mut state,
            ));
        }
        all.extend(openai_chunk_to_anthropic_events("[DONE]", &mut state));
        let joined = all.join("");
        assert!(joined.contains("tool_use"), "{joined}");
        assert!(joined.contains("get_weather"), "{joined}");
        assert!(joined.contains("Paris"), "{joined}");
    }

    #[test]
    fn effort_vocabulary_none_xhigh_and_disabled() {
        // output_config effort xhigh maps toward OpenAI.
        let req = json!({
            "model": "m", "max_tokens": 100,
            "thinking": {"type": "adaptive"},
            "output_config": {"effort": "xhigh"},
            "messages": [{"role": "user", "content": "hi"}]
        });
        let canonical = anthropic_to_openai_request(&req).unwrap();
        assert_eq!(canonical["reasoning_effort"], "xhigh", "{canonical}");

        // thinking disabled -> reasoning_effort none toward OpenAI.
        let req = json!({
            "model": "m", "max_tokens": 100,
            "thinking": {"type": "disabled"},
            "messages": [{"role": "user", "content": "hi"}]
        });
        let canonical = anthropic_to_openai_request(&req).unwrap();
        assert_eq!(canonical["reasoning_effort"], "none", "{canonical}");

        // reasoning_effort none toward Anthropic: thinking disabled,
        // never upgraded to a budget.
        let openai = json!({
            "model": "m", "max_tokens": 4096, "reasoning_effort": "none",
            "_vibe_thinking": {"type": "enabled", "budget_tokens": 8192},
            "messages": [{"role": "user", "content": "hi"}]
        });
        let back = crate::anthropic_upstream::openai_to_anthropic_request(&openai).unwrap();
        assert_eq!(back["thinking"]["type"], "disabled", "{back}");
    }

    #[test]
    fn mixed_user_turn_ordering_and_tool_result_documents() {
        let req = json!({
            "model": "m",
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "tu_1", "name": "f", "input": {}}
                ]},
                {"role": "user", "content": [
                    {"type": "text", "text": "before"},
                    {"type": "tool_result", "tool_use_id": "tu_1", "content": [
                        {"type": "document", "title": "Report",
                         "source": {"type": "text", "media_type": "text/plain",
                                    "data": "quarterly numbers"}},
                        {"type": "search_result", "title": "Hit",
                         "source": "https://example.test",
                         "content": [{"type": "text", "text": "found it"}]}
                    ]},
                    {"type": "text", "text": "after"}
                ]}
            ]
        });
        let out = anthropic_to_openai_request(&req).unwrap();
        let msgs = out["messages"].as_array().unwrap();
        let roles: Vec<&str> = msgs.iter().map(|m| m["role"].as_str().unwrap()).collect();
        assert_eq!(roles, ["assistant", "user", "tool", "user"], "{out}");
        assert_eq!(msgs[1]["content"], "before");
        let tool_text = msgs[2]["content"].as_str().unwrap();
        assert!(tool_text.contains("quarterly numbers"), "{tool_text}");
        assert!(tool_text.contains("found it"), "{tool_text}");
        assert_eq!(msgs[3]["content"], "after");
    }

    #[test]
    fn citations_preserved_in_response_and_stream() {
        let anthropic = json!({
            "id": "msg_4", "type": "message", "role": "assistant", "model": "m",
            "content": [{"type": "text", "text": "answer",
                         "citations": [{"type": "web_search_result_location",
                                        "url": "https://example.test", "title": "T",
                                        "cited_text": "answer"}]}],
            "stop_reason": "end_turn", "stop_sequence": null,
            "usage": {"input_tokens": 3, "output_tokens": 2}
        });
        let canonical = crate::anthropic_upstream::anthropic_to_openai_response(&anthropic, "m");
        let back = openai_to_anthropic_response(&canonical, "m");
        assert_eq!(
            back["content"][0]["citations"][0]["url"], "https://example.test",
            "{back}"
        );

        // Streamed citations_delta round-trips.
        let mut upstream = crate::anthropic_upstream::AnthropicToOpenAiStream::new("m");
        let mut chunks = Vec::new();
        for ev in [
            json!({"type": "message_start", "message": {"id": "msg_4", "usage": {"input_tokens": 3}}}),
            json!({"type": "content_block_start", "index": 0,
                   "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 0,
                   "delta": {"type": "text_delta", "text": "answer"}}),
            json!({"type": "content_block_delta", "index": 0,
                   "delta": {"type": "citations_delta",
                             "citation": {"type": "web_search_result_location",
                                          "url": "https://example.test", "title": "T",
                                          "cited_text": "answer"}}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "message_delta",
                   "delta": {"stop_reason": "end_turn", "stop_sequence": null},
                   "usage": {"output_tokens": 2}}),
            json!({"type": "message_stop"}),
        ] {
            chunks.extend(upstream.push(&ev.to_string()));
        }
        let mut state = AnthropicStreamState::new("m");
        let mut events = Vec::new();
        for chunk in &chunks {
            events.extend(openai_chunk_to_anthropic_events(chunk, &mut state));
        }
        events.extend(openai_chunk_to_anthropic_events("[DONE]", &mut state));
        let joined = events.join("");
        assert!(joined.contains("citations_delta"), "{joined}");
        assert!(joined.contains("example.test"), "{joined}");
    }

    #[test]
    fn signature_delta_attaches_to_existing_thinking_block() {
        let mut state = AnthropicStreamState::new("m");
        let mut all = Vec::new();
        for chunk in [
            json!({"choices": [{"delta": {"reasoning_content": "hmm"}, "finish_reason": null}]}),
            json!({"choices": [{"delta": {"content": "answer"}, "finish_reason": null}]}),
            json!({"choices": [{"delta": {"reasoning_signature": "sig9"}, "finish_reason": null}]}),
            json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}),
        ] {
            all.extend(openai_chunk_to_anthropic_events(
                &chunk.to_string(),
                &mut state,
            ));
        }
        all.extend(openai_chunk_to_anthropic_events("[DONE]", &mut state));
        let joined = all.join("");
        // Exactly one thinking block start; the signature delta
        // targets its index (0), not a reopened block.
        assert_eq!(
            joined.matches("\"type\":\"thinking\"").count(),
            1,
            "{joined}"
        );
        assert!(
            joined.contains("\"type\":\"signature_delta\"")
                && joined
                    .contains("\"signature\":\"sig9\",\"type\":\"signature_delta\"},\"index\":0"),
            "{joined}"
        );
    }

    #[test]
    fn finish_tool_calls_without_tool_call_is_end_turn() {
        let mut state = AnthropicStreamState::new("m");
        let chunk = json!({"choices": [{"delta": {"content": "hi"},
                                         "finish_reason": "tool_calls"}]});
        let mut all = openai_chunk_to_anthropic_events(&chunk.to_string(), &mut state);
        all.extend(openai_chunk_to_anthropic_events("[DONE]", &mut state));
        let joined = all.join("");
        assert!(joined.contains("\"stop_reason\":\"end_turn\""), "{joined}");
    }

    #[test]
    fn stream_error_type_preserved_toward_anthropic_client() {
        let mut state = AnthropicStreamState::new("m");
        let chunk = json!({"error": {"message": "slow down", "type": "rate_limit_error",
                                      "code": "rate_limit_exceeded"}});
        let joined = openai_chunk_to_anthropic_events(&chunk.to_string(), &mut state).join("");
        assert!(joined.contains("rate_limit_error"), "{joined}");
        assert!(joined.contains("slow down"), "{joined}");
    }

    #[test]
    fn wave80_usage_partial_tool_examples_and_caller() {
        // Wave 80 batch B: absent/partial usage fabricated
        // zeros; input_examples/eager_input_streaming
        // vanished toward non-Anthropic upstreams unmarked;
        // tool_use.caller was lost even Anthropic-to-
        // Anthropic (no preservation trigger).
        let resp = |usage: Value| {
            let mut body = json!({"id": "chatcmpl-1", "choices": [{
                "message": {"role": "assistant", "content": "hi"},
                "finish_reason": "stop"
            }]});
            if !usage.is_null() {
                body["usage"] = usage;
            }
            openai_to_anthropic_response(&body, "m")
        };
        // Usage object stays (schema), unknown sides omitted.
        assert_eq!(resp(Value::Null)["usage"], json!({}));
        let partial = resp(json!({"prompt_tokens": 10}));
        assert_eq!(partial["usage"]["input_tokens"], 10, "{partial}");
        assert!(partial["usage"].get("output_tokens").is_none(), "{partial}");
        let partial = resp(json!({"completion_tokens": 5}));
        assert_eq!(partial["usage"]["output_tokens"], 5, "{partial}");
        assert!(partial["usage"].get("input_tokens").is_none(), "{partial}");
        let zero = resp(json!({"prompt_tokens": 0, "completion_tokens": 0}));
        assert_eq!(zero["usage"]["input_tokens"], 0, "{zero}");
        assert_eq!(zero["usage"]["output_tokens"], 0, "{zero}");
        // Replay-to-stream keeps the same honesty.
        let events = anthropic_response_to_stream_events(&resp(json!({
            "prompt_tokens": 10
        })));
        let joined = events.join("");
        assert!(!joined.contains("\"output_tokens\":0"), "{joined}");
        assert!(joined.contains("\"input_tokens\":10"), "{joined}");

        let base = |extra: Value| {
            let mut body = json!({
                "model": "m", "max_tokens": 512,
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
        for tool in [
            json!({"name": "f", "type": "custom",
                   "input_schema": {"type": "object"},
                   "input_examples": [{"x": 1}]}),
            json!({"name": "f", "type": "custom",
                   "input_schema": {"type": "object"},
                   "eager_input_streaming": true}),
        ] {
            let out = anthropic_to_openai_request(&base(json!({"tools": [tool.clone()]}))).unwrap();
            assert_eq!(out["_vibe_require_anthropic_format"], true, "{tool}: {out}");
            assert_eq!(out["tools"][0]["_vibe_anthropic_tool"], tool, "{out}");
            let reason = out["_vibe_require_anthropic_reason"].as_str().unwrap();
            assert!(
                reason.contains("input_examples") || reason.contains("eager_input_streaming"),
                "{reason}"
            );
        }
        // Inert spellings do not mark; wrong types are loud.
        let out = anthropic_to_openai_request(&base(json!({"tools": [
            {"name": "f", "type": "custom",
             "input_schema": {"type": "object"},
             "input_examples": [], "eager_input_streaming": false}
        ]})))
        .unwrap();
        assert!(out.get("_vibe_require_anthropic_format").is_none(), "{out}");
        for tool in [
            json!({"name": "f", "input_schema": {"type": "object"},
                   "input_examples": {"x": 1}}),
            json!({"name": "f", "input_schema": {"type": "object"},
                   "eager_input_streaming": "yes"}),
        ] {
            let err = anthropic_to_openai_request(&base(json!({"tools": [tool]})))
                .expect_err("wrong type must refuse");
            assert!(
                err.contains("input_examples") || err.contains("eager_input_streaming"),
                "{err}"
            );
        }

        // caller triggers verbatim preservation.
        let out = anthropic_to_openai_request(&json!({
            "model": "m", "max_tokens": 512,
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "toolu_1", "name": "f",
                     "input": {"x": 1},
                     "caller": {"type": "code_execution_20250825",
                                "tool_id": "srvtoolu_1"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_1",
                     "content": "ok"}
                ]}
            ]
        }))
        .unwrap();
        let preserved = out["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|m| m.get("_vibe_anthropic_blocks"))
            .expect("caller blocks preserved");
        assert_eq!(preserved[0]["caller"]["tool_id"], "srvtoolu_1", "{out}");
    }

    #[test]
    fn citations_and_tool_extras_require_anthropic_wave83() {
        // Wave 83 batch D: assistant citations, document
        // citations config, tool extra fields, and a
        // tool_use caller were preserved verbatim for
        // Anthropic upstreams but vanished silently toward
        // non-Anthropic ones. They now require Anthropic
        // format like an unknown top-level field; the
        // verbatim preservation itself is unchanged.
        let marked = |req: Value| {
            let out = anthropic_to_openai_request(&req).unwrap();
            assert_eq!(
                out["_vibe_require_anthropic_format"],
                json!(true),
                "{req} must mark: {out}"
            );
            out
        };
        let assistant_citations = marked(json!({
            "model": "m", "max_tokens": 512,
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": [
                    {"type": "text", "text": "cited",
                     "citations": [{"type": "char_location",
                                    "document_index": 0,
                                    "start_char_index": 0,
                                    "end_char_index": 5,
                                    "cited_text": "cited"}]}
                ]}
            ]
        }));
        // Verbatim blocks still ride for Anthropic.
        assert!(
            assistant_citations["messages"][1]["_vibe_anthropic_blocks"].is_array(),
            "{assistant_citations}"
        );
        marked(json!({
            "model": "m", "max_tokens": 512,
            "messages": [{"role": "user", "content": [
                {"type": "document",
                 "source": {"type": "base64",
                            "media_type": "application/pdf",
                            "data": "AA=="},
                 "citations": {"enabled": true}}
            ]}]
        }));
        // Nested in a tool_result too.
        marked(json!({
            "model": "m", "max_tokens": 512,
            "messages": [{"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t1",
                 "content": [
                    {"type": "document",
                     "source": {"type": "text",
                                "media_type": "text/plain",
                                "data": "doc"},
                     "citations": {"enabled": true}}
                 ]}
            ]}]
        }));
        let tool_extra = marked(json!({
            "model": "m", "max_tokens": 512,
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [{"name": "f",
                       "input_schema": {"type": "object"},
                       "vendor_ext": {"x": 1}}]
        }));
        assert_eq!(
            tool_extra["tools"][0]["_vibe_anthropic_tool"]["vendor_ext"],
            json!({"x": 1}),
            "verbatim tool preserved: {tool_extra}"
        );
        marked(json!({
            "model": "m", "max_tokens": 512,
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "t1", "name": "f",
                     "input": {}, "caller": {"type": "direct"}}
                ]}
            ]
        }));

        // No-op spellings mark nothing.
        for req in [
            json!({"model": "m", "max_tokens": 512,
                   "messages": [{"role": "assistant", "content": [
                       {"type": "text", "text": "hi",
                        "citations": []}]}]}),
            json!({"model": "m", "max_tokens": 512,
                   "messages": [{"role": "user", "content": [
                       {"type": "document",
                        "source": {"type": "text",
                                   "media_type": "text/plain",
                                   "data": "doc"},
                        "citations": {"enabled": false}}]}]}),
            json!({"model": "m", "max_tokens": 512,
                   "messages": [{"role": "user", "content": "hi"}],
                   "tools": [{"name": "f",
                              "input_schema": {"type": "object"},
                              "vendor_ext": null}]}),
        ] {
            let out = anthropic_to_openai_request(&req).unwrap();
            assert!(
                out.get("_vibe_require_anthropic_format").is_none(),
                "{req} must not mark: {out}"
            );
        }
    }

    #[test]
    fn citations_config_extras_and_service_tier_auto_wave85() {
        // Wave 85 batch A: a citations config carrying
        // anything beyond a boolean `enabled` (an extra
        // key, or a non-boolean `enabled`) vanished
        // toward non-Anthropic candidates when
        // `enabled` was not literally true; it is an
        // Anthropic-only extra like `enabled: true`.
        // And `service_tier: "auto"` is the no-op every
        // shape accepts (common.rs), so it must not
        // require an Anthropic candidate;
        // `standard_only` still does.
        for citations in [
            json!({"enabled": false, "vendor": 1}),
            json!({"enabled": "yes"}),
            json!({"vendor": {"x": 1}}),
        ] {
            let out = anthropic_to_openai_request(&json!({
                "model": "m", "max_tokens": 512,
                "messages": [{"role": "user", "content": [
                    {"type": "document",
                     "source": {"type": "text",
                                "media_type": "text/plain",
                                "data": "doc"},
                     "citations": citations}
                ]}]
            }))
            .unwrap();
            assert_eq!(
                out["_vibe_require_anthropic_format"],
                json!(true),
                "{citations} must mark: {out}"
            );
        }
        let out = anthropic_to_openai_request(&json!({
            "model": "m", "max_tokens": 512, "service_tier": "auto",
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .unwrap();
        assert!(
            out.get("_vibe_require_anthropic_format").is_none(),
            "service_tier auto is a no-op: {out}"
        );
        let out = anthropic_to_openai_request(&json!({
            "model": "m", "max_tokens": 512,
            "service_tier": "standard_only",
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .unwrap();
        assert_eq!(out["_vibe_require_anthropic_format"], json!(true), "{out}");
    }

    #[test]
    fn max_completion_tokens_maps_to_canonical_max_tokens_wave84() {
        // Wave 84 batch A: the validator accepts the OpenAI
        // cap spelling on /v1/messages, but the translator
        // bagged it as an unknown Anthropic field, marked
        // require-anthropic, and the Anthropic converter
        // fabricated a 4096 cap. Lone and equal-pair
        // spellings are the canonical cap, nothing else.
        for req in [
            json!({"model": "m", "max_completion_tokens": 512,
                   "messages": [{"role": "user", "content": "hi"}]}),
            json!({"model": "m", "max_tokens": 512,
                   "max_completion_tokens": 512,
                   "messages": [{"role": "user", "content": "hi"}]}),
        ] {
            let out = anthropic_to_openai_request(&req).unwrap();
            assert_eq!(out["max_tokens"], json!(512), "{req}: {out}");
            assert!(out.get("_vibe_anthropic_fields").is_none(), "{out}");
            assert!(out.get("_vibe_require_anthropic_format").is_none(), "{out}");
            let back = crate::anthropic_upstream::openai_to_anthropic_request(&out).unwrap();
            assert_eq!(back["max_tokens"], json!(512), "{back}");
        }
    }

    #[test]
    fn unknown_block_types_require_anthropic_format_wave84() {
        // Wave 84 batch A: an unknown block type vanished
        // from an assistant turn and became placeholder
        // text in a user turn toward non-Anthropic
        // upstreams, unmarked. Either role (and nested in
        // a tool_result / content-source document) it now
        // requires Anthropic format, naming the type.
        for req in [
            json!({"model": "m", "messages": [
                {"role": "user", "content": [
                    {"type": "future_block", "data": "x"}]}]}),
            json!({"model": "m", "messages": [
                {"role": "assistant", "content": [
                    {"type": "text", "text": "hi"},
                    {"type": "future_block", "data": "x"}]},
                {"role": "user", "content": "hi"}]}),
            json!({"model": "m", "messages": [
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "t1",
                     "content": [{"type": "future_block"}]}]}]}),
            json!({"model": "m", "messages": [
                {"role": "user", "content": [
                    {"type": "document", "source": {
                        "type": "content",
                        "content": [{"type": "future_block"}]}}]}]}),
            json!({"model": "m",
                   "system": [{"type": "future_block"}],
                   "messages": [{"role": "user", "content": "hi"}]}),
        ] {
            let out = anthropic_to_openai_request(&req).unwrap();
            assert_eq!(
                out["_vibe_require_anthropic_format"],
                json!(true),
                "{req} must mark: {out}"
            );
            let reason = out["_vibe_require_anthropic_reason"]
                .as_str()
                .unwrap_or_default();
            assert!(reason.contains("future_block"), "{req}: {reason}");
        }
        // Known blocks keep translating unmarked.
        let out = anthropic_to_openai_request(&json!({
            "model": "m", "messages": [
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "t", "signature": "s"},
                    {"type": "text", "text": "hi"}]},
                {"role": "user", "content": [
                    {"type": "search_result", "source": "https://x.test",
                     "title": "T",
                     "content": [{"type": "text", "text": "found"}]}]}]
        }))
        .unwrap();
        assert!(out.get("_vibe_require_anthropic_format").is_none(), "{out}");
    }
    #[test]
    fn message_block_source_extras_preserve_and_require_anthropic_wave84() {
        // Wave 84 batch D: an unknown extra key on an
        // Anthropic message, content block, block source,
        // or system block was lost at ingress, before the
        // canonical body existed, so no dropped-fields
        // signal could ever name it. Each now forces
        // verbatim preservation and requires Anthropic
        // format, exactly like a tool extra field
        // (wave 83 batch D), and the extra reaches an
        // Anthropic upstream whole.
        let marked = |req: Value, reason_part: &str| {
            let out = anthropic_to_openai_request(&req).unwrap();
            assert_eq!(
                out["_vibe_require_anthropic_format"],
                json!(true),
                "{req} must mark: {out}"
            );
            let reason = out["_vibe_require_anthropic_reason"].as_str().unwrap();
            assert!(
                reason.contains(reason_part),
                "reason {reason:?} must name {reason_part:?}: {out}"
            );
            out
        };
        // Message-level extra, string content: preserved
        // and restored onto the upstream message object.
        let out = marked(
            json!({"model": "m", "max_tokens": 512,
                   "messages": [{"role": "user", "content": "hi",
                                 "vendor_msg": {"x": 1}}]}),
            "message field `vendor_msg`",
        );
        let back = crate::anthropic_upstream::openai_to_anthropic_request(&out).unwrap();
        assert_eq!(back["messages"][0]["vendor_msg"], json!({"x": 1}), "{back}");
        assert_eq!(back["messages"][0]["content"][0]["text"], "hi", "{back}");

        // Message extra on an empty block array still
        // gets a carrier and restores upstream.
        let out = marked(
            json!({"model": "m", "max_tokens": 512,
                   "messages": [{"role": "user", "content": [],
                                 "vendor_msg": 1},
                                {"role": "user", "content": "hi"}]}),
            "message field `vendor_msg`",
        );
        let back = crate::anthropic_upstream::openai_to_anthropic_request(&out).unwrap();
        assert_eq!(back["messages"][0]["vendor_msg"], json!(1), "{back}");

        // Block extra on a plain text block.
        let out = marked(
            json!({"model": "m", "max_tokens": 512,
                   "messages": [{"role": "user", "content": [
                       {"type": "text", "text": "hi",
                        "vendor_block": 1}]}]}),
            "block field `vendor_block`",
        );
        let back = crate::anthropic_upstream::openai_to_anthropic_request(&out).unwrap();
        assert_eq!(
            back["messages"][0]["content"][0]["vendor_block"],
            json!(1),
            "{back}"
        );

        // Image/document source extras.
        let out = marked(
            json!({"model": "m", "max_tokens": 512,
                   "messages": [{"role": "user", "content": [
                       {"type": "image",
                        "source": {"type": "base64",
                                   "media_type": "image/png",
                                   "data": "AA==",
                                   "vendor_source": 1}}]}]}),
            "source field `vendor_source`",
        );
        let back = crate::anthropic_upstream::openai_to_anthropic_request(&out).unwrap();
        assert_eq!(
            back["messages"][0]["content"][0]["source"]["vendor_source"],
            json!(1),
            "{back}"
        );
        marked(
            json!({"model": "m", "max_tokens": 512,
                   "messages": [{"role": "user", "content": [
                       {"type": "document", "title": "d",
                        "source": {"type": "text",
                                   "media_type": "text/plain",
                                   "data": "doc",
                                   "vendor_source": 1}}]}]}),
            "source field `vendor_source`",
        );

        // tool_use / tool_result extras other than the
        // already-gated caller / cache_control.
        marked(
            json!({"model": "m", "max_tokens": 512,
                   "messages": [
                       {"role": "user", "content": "hi"},
                       {"role": "assistant", "content": [
                           {"type": "tool_use", "id": "t1",
                            "name": "f", "input": {},
                            "vendor_block": 1}]}]}),
            "block field `vendor_block`",
        );
        marked(
            json!({"model": "m", "max_tokens": 512,
                   "messages": [{"role": "user", "content": [
                       {"type": "tool_result", "tool_use_id": "t1",
                        "content": "ok", "vendor_block": 1}]}]}),
            "block field `vendor_block`",
        );
        // Nested inside a tool_result's content too.
        marked(
            json!({"model": "m", "max_tokens": 512,
                   "messages": [{"role": "user", "content": [
                       {"type": "tool_result", "tool_use_id": "t1",
                        "content": [{"type": "text", "text": "ok",
                                     "vendor_block": 1}]}]}]}),
            "block field `vendor_block`",
        );

        // System text-block extra: verbatim system blocks
        // carry it to an Anthropic upstream.
        let out = marked(
            json!({"model": "m", "max_tokens": 512,
                   "system": [{"type": "text", "text": "sys",
                               "vendor_sys": 1}],
                   "messages": [{"role": "user", "content": "hi"}]}),
            "system block field `vendor_sys`",
        );
        let back = crate::anthropic_upstream::openai_to_anthropic_request(&out).unwrap();
        assert_eq!(back["system"][0]["vendor_sys"], json!(1), "{back}");

        // Known keys and null/empty extras mark nothing
        // and force no preservation.
        for req in [
            json!({"model": "m", "max_tokens": 512,
                   "system": [{"type": "text", "text": "sys",
                               "cache_control": {"type": "ephemeral"}}],
                   "messages": [{"role": "user", "content": [
                       {"type": "text", "text": "hi",
                        "cache_control": {"type": "ephemeral"}}]}]}),
            json!({"model": "m", "max_tokens": 512,
                   "messages": [{"role": "user", "content": "hi",
                                 "vendor_msg": null,
                                 "vendor_empty": []}]}),
            json!({"model": "m", "max_tokens": 512,
                   "messages": [{"role": "user", "content": [
                       {"type": "image",
                        "source": {"type": "url",
                                   "url": "https://x.test/i.png"}}]}]}),
        ] {
            let out = anthropic_to_openai_request(&req).unwrap();
            assert!(
                out.get("_vibe_require_anthropic_format").is_none(),
                "{req} must not mark: {out}"
            );
            assert!(
                out["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|m| m.get("_vibe_anthropic_blocks").is_none()),
                "{req} must not preserve: {out}"
            );
        }
    }
}
