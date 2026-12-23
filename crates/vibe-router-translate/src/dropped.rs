//! Dropped-fields signalling: which top-level client fields a
//! native-format conversion cannot express and silently omits.
//!
//! The native converters (Anthropic/Gemini/Ollama) build a fresh
//! request object from the fields they know; a top-level field
//! outside that set — an unknown extension, or a known OpenAI
//! field with no native spelling that is not already a loud
//! `Err` (see `common::reject_inexpressible`) — used to vanish
//! with no signal to the client. This module names those fields
//! (names only, never values) so the server can signal them as
//! `x-vibe-dropped-fields` on the response.
//!
//! Nested losses are enumerated where they are known
//! exactly (wave 81 batch C, widened wave 83 batch D):
//! message `name`, citations toward Gemini/Ollama, tool
//! extra fields, tool `strict` and
//! `cache_control` breakpoints toward Gemini/Ollama,
//! `image_url.detail` toward every native shape, unsigned
//! `reasoning_content` toward Gemini, and a temperature
//! clamped into Anthropic's range (signalled as
//! `temperature`: the header means dropped-or-altered).
//! Wave 84 batch D adds a generic allowlist scan over
//! every container the native converters rebuild
//! (messages, content parts and their nested objects,
//! tool calls, `function_call`, `response_format`,
//! `tool_choice`, `stream_options`): an unknown extra
//! key, or a known key only some shapes carry, signals
//! by container path (`messages.vendor`,
//! `messages.content.vendor`,
//! `messages.tool_calls.function.vendor`,
//! `response_format.json_schema.strict`, …) instead of
//! vanishing. The allowlists mirror the converter
//! reads; verbatim-preserved Anthropic turns/system
//! blocks/output config are exempt toward Anthropic,
//! where the preserved form carries the key whole.
//! Fields that fail loudly
//! (the converter returns `Err` and the chain fails over) are
//! not "dropped" and never appear; neither do no-op spellings
//! (`n: 1`, `logprobs: false`, zero penalties toward Anthropic,
//! `service_tier: "auto"`, …), null values (absent in effect),
//! router-internal `_vibe_*` markers, or the router-consumed
//! `provider` routing object. The OpenAI identity forwards
//! unknown fields verbatim, so it drops nothing here except
//! the router-owned `prompt_cache_key` / `safety_identifier`
//! (wave 79 batch C: the transport strips both before every
//! upstream — Groq 400s on `prompt_cache_key`, and caching /
//! affinity are the Router's, not the upstream's — so they
//! signal on every format; the transport separately signals
//! a stripped `reasoning_effort`).

use serde_json::Value;
use vibe_router_core::WireFormat;

/// Most names signalled on one response.
pub const MAX_DROPPED_FIELDS: usize = 16;
/// Overflow sentinel (wave 84 batch A): when truncation
/// or an unsignalable name omits entries, the last slot
/// carries this instead of a list that looks complete.
/// `+` is outside the signalable name alphabet, so it
/// can never collide with a client field name.
pub const DROPPED_OVERFLOW_SENTINEL: &str = "+more";

/// Sort, deduplicate, and cap a dropped-fields list,
/// reserving the last slot for
/// [`DROPPED_OVERFLOW_SENTINEL`] when entries were
/// omitted (`omitted`, an unsignalable name) or the
/// list exceeds the cap. A sentinel already in the
/// list counts as omission and is re-placed last.
pub fn cap_dropped_fields(mut dropped: Vec<String>, omitted: bool) -> Vec<String> {
    let omitted = omitted || dropped.iter().any(|name| name == DROPPED_OVERFLOW_SENTINEL);
    dropped.retain(|name| name != DROPPED_OVERFLOW_SENTINEL);
    dropped.sort();
    dropped.dedup();
    if omitted || dropped.len() > MAX_DROPPED_FIELDS {
        dropped.truncate(MAX_DROPPED_FIELDS - 1);
        dropped.push(DROPPED_OVERFLOW_SENTINEL.to_string());
    }
    dropped
}
/// Longest field name signalled; longer names are omitted
/// rather than truncated into a name the client did not send.
const MAX_FIELD_NAME_BYTES: usize = 64;

/// Top-level fields every native converter consumes (maps to
/// its own spelling) — never dropped.
const CONSUMED: &[&str] = &[
    "model",
    "messages",
    "tools",
    "tool_choice",
    "stream",
    "temperature",
    "top_p",
    "top_k",
    "max_tokens",
    "max_completion_tokens",
    "stop",
    "response_format",
    "reasoning_effort",
    "parallel_tool_calls",
];

/// Fields that are loud (`Err`, failover) or no-op spellings on
/// every native shape, plus fields consumed by some native
/// shapes and loud on the others (`seed`, penalties): never a
/// silent drop, so never signalled.
const LOUD_OR_NOOP: &[&str] = &[
    "n",
    "functions",
    "logit_bias",
    "logprobs",
    "modalities",
    "audio",
    "prediction",
    "verbosity",
    "service_tier",
    "seed",
    "presence_penalty",
    "frequency_penalty",
    // Router-consumed routing preference, stripped at ingress.
    "provider",
];

/// Benign Ollama `options` keys (mirrors the converter's
/// allowlist): resource-shaping keys outside it are stripped
/// unless the operator allowed client options.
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

fn signalable(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_FIELD_NAME_BYTES
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// `reasoning` is only partly consumed: the converters read
/// `reasoning.effort` and ignore every other key.
fn reasoning_dropped(value: &Value) -> bool {
    match value.as_object() {
        Some(obj) => obj.keys().any(|k| k != "effort"),
        None => true,
    }
}

/// Anthropic `metadata` carries only a string `user_id`;
/// anything else in the object is omitted.
fn anthropic_metadata_dropped(value: &Value) -> bool {
    match value.as_object() {
        Some(obj) => obj
            .iter()
            .any(|(k, v)| k != "user_id" || !(v.is_string() || v.is_null())),
        None => true,
    }
}

/// Ollama `options`: resource-shaping keys are stripped unless
/// the operator allowed client options. A non-object `options`
/// is a loud converter `Err`, not a drop.
fn ollama_options_dropped(value: &Value, allow_client_options: bool) -> bool {
    if allow_client_options {
        return false;
    }
    match value.as_object() {
        Some(obj) => obj
            .keys()
            .any(|k| !k.starts_with("_vibe_") && !BENIGN_OLLAMA_OPTIONS.contains(&k.as_str())),
        None => false,
    }
}

/// Synthesized Anthropic thinking is skipped when the client
/// also set a temperature other than 1 (Anthropic rejects the
/// combination; the sampling choice wins) or when `max_tokens`
/// leaves no room for the minimum 1024 budget under it. The
/// effort is then dropped — signal it. A verbatim thinking
/// config wins over synthesis and is not a drop; `"none"` is
/// expressed as disabled thinking in both cases; an unknown
/// level is a loud converter `Err`, not a drop.
fn anthropic_effort_dropped(canonical: &Value) -> bool {
    let Some(effort) = crate::common::explicit_reasoning_effort(canonical) else {
        return false;
    };
    if effort == "none" || crate::common::effort_to_budget(&effort).is_none() {
        return false;
    }
    if canonical
        .get("_vibe_thinking")
        .is_some_and(Value::is_object)
    {
        return false;
    }
    let temperature_conflict = canonical
        .get("temperature")
        .and_then(Value::as_f64)
        .is_some_and(|t| (t - 1.0).abs() >= f64::EPSILON);
    let max_tokens = canonical
        .get("max_tokens")
        .and_then(Value::as_u64)
        .or_else(|| {
            canonical
                .get("max_completion_tokens")
                .and_then(Value::as_u64)
        })
        .unwrap_or(4096);
    temperature_conflict || max_tokens <= 1024
}

/// True when a non-null `cache_control` sits anywhere
/// under `value`, excluding schema subtrees (a
/// `cache_control` schema *property* is not a breakpoint)
/// and router-internal `_vibe_*` markers.
fn cache_control_present(value: &Value) -> bool {
    match value {
        Value::Object(obj) => obj.iter().any(|(key, value)| {
            if key.starts_with("_vibe_")
                || matches!(key.as_str(), "parameters" | "input_schema" | "schema")
            {
                return false;
            }
            (key == "cache_control" && !value.is_null()) || cache_control_present(value)
        }),
        Value::Array(items) => items.iter().any(cache_control_present),
        _ => false,
    }
}

/// A stated value: non-null and not an empty
/// string/array/object (those state nothing to lose).
pub(crate) fn stated(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
        _ => true,
    }
}

/// Whether a document `citations` config object states
/// something a non-Anthropic shape would lose (wave 85
/// batch A): `enabled: true`, any other stated key
/// (`{"enabled": false, "vendor": 1}` vanished
/// unsignalled), or a stated non-boolean `enabled`.
/// `enabled: false` alone, and null/empty spellings,
/// state nothing to lose.
pub(crate) fn citations_config_meaningful(config: &serde_json::Map<String, Value>) -> bool {
    config.iter().any(|(key, value)| {
        if key == "enabled" {
            value.as_bool() == Some(true) || (stated(value) && !value.is_boolean())
        } else {
            stated(value)
        }
    })
}

/// Record one dropped-field signal name, or mark
/// omission when the name is unsignalable.
fn push_signal(dropped: &mut Vec<String>, omitted: &mut bool, name: String) {
    if signalable(&name) {
        dropped.push(name);
    } else {
        *omitted = true;
    }
}

/// Scan one rebuilt container object: every stated,
/// non-router-internal key outside `allowed` signals
/// as `<prefix>.<key>`. Keys with format/role-specific
/// handling are listed in `allowed` by the caller and
/// signalled (or not) there, so nothing double-signals.
fn scan_keys(
    obj: &serde_json::Map<String, Value>,
    prefix: &str,
    allowed: &[&str],
    dropped: &mut Vec<String>,
    omitted: &mut bool,
) {
    for (key, value) in obj {
        if !stated(value) || key.starts_with("_vibe_") || allowed.contains(&key.as_str()) {
            continue;
        }
        push_signal(dropped, omitted, format!("{prefix}.{key}"));
    }
}

/// Gemini thought-signature container
/// (`extra_content.google.thought_signature`): the one
/// nested path the Gemini converter reads; every other
/// stated key inside it is dropped.
fn scan_extra_content(value: &Value, prefix: &str, dropped: &mut Vec<String>, omitted: &mut bool) {
    let Some(obj) = value.as_object() else {
        push_signal(dropped, omitted, prefix.to_string());
        return;
    };
    for (key, inner) in obj {
        if !stated(inner) || key.starts_with("_vibe_") {
            continue;
        }
        if key != "google" {
            push_signal(dropped, omitted, format!("{prefix}.{key}"));
            continue;
        }
        match inner.as_object() {
            Some(google) => scan_keys(
                google,
                &format!("{prefix}.google"),
                &["thought_signature"],
                dropped,
                omitted,
            ),
            None => push_signal(dropped, omitted, format!("{prefix}.google")),
        }
    }
}

/// One content part (wave 84 batch D): allowlist per
/// part type, mirroring what the native converters
/// read. `cache_control` toward Gemini/Ollama and
/// `citations` / `image_url.detail` keep their
/// established signal names (handled in
/// [`nested_dropped`]), so those keys are allowed here
/// and never double-signalled. Verbatim Anthropic
/// block types (`document`/`search_result`/`image`/
/// `tool_result`, thinking blocks) clone whole toward
/// Anthropic and are loud toward Gemini/Ollama, as is
/// an unknown part type everywhere: nothing to scan.
fn scan_content_part(
    format: WireFormat,
    part: &Value,
    dropped: &mut Vec<String>,
    omitted: &mut bool,
) {
    let Some(obj) = part.as_object() else {
        return;
    };
    let kind = part.get("type").and_then(Value::as_str).unwrap_or("");
    // `cache_control` is copied by the Anthropic
    // converter on text/media/file parts; on a refusal
    // or audio part it is dropped there too.
    let cache_carried = matches!(
        kind,
        "text" | "input_text" | "output_text" | "image_url" | "input_image" | "file" | "input_file"
    );
    if format == WireFormat::Anthropic
        && !cache_carried
        && part.get("cache_control").is_some_and(stated)
    {
        push_signal(
            dropped,
            omitted,
            "messages.content.cache_control".to_string(),
        );
    }
    match kind {
        "text" | "input_text" | "output_text" => scan_keys(
            obj,
            "messages.content",
            &["type", "text", "citations", "cache_control"],
            dropped,
            omitted,
        ),
        "refusal" => scan_keys(
            obj,
            "messages.content",
            &["type", "refusal", "citations", "cache_control"],
            dropped,
            omitted,
        ),
        "image_url" | "input_image" => {
            scan_keys(
                obj,
                "messages.content",
                &[
                    "type",
                    "image_url",
                    "file_id",
                    "detail",
                    "citations",
                    "cache_control",
                ],
                dropped,
                omitted,
            );
            if let Some(image) = part.get("image_url").and_then(Value::as_object) {
                scan_keys(
                    image,
                    "messages.content.image_url",
                    &["url", "detail"],
                    dropped,
                    omitted,
                );
            }
        }
        "file" | "input_file" => {
            // `filename` is Anthropic's document title;
            // Gemini's inline-data part has no name
            // spelling (Ollama refuses file parts whole).
            if format == WireFormat::Gemini && part.get("filename").is_some_and(stated) {
                push_signal(dropped, omitted, "messages.content.filename".to_string());
            }
            scan_keys(
                obj,
                "messages.content",
                &[
                    "type",
                    "file",
                    "filename",
                    "file_data",
                    "file_id",
                    "citations",
                    "cache_control",
                ],
                dropped,
                omitted,
            );
            if let Some(file) = part.get("file").and_then(Value::as_object) {
                if format == WireFormat::Gemini && file.get("filename").is_some_and(stated) {
                    push_signal(
                        dropped,
                        omitted,
                        "messages.content.file.filename".to_string(),
                    );
                }
                scan_keys(
                    file,
                    "messages.content.file",
                    &["filename", "file_data", "file_id", "citations"],
                    dropped,
                    omitted,
                );
            }
        }
        "input_audio" => {
            scan_keys(
                obj,
                "messages.content",
                &["type", "input_audio", "citations", "cache_control"],
                dropped,
                omitted,
            );
            if let Some(audio) = part.get("input_audio").and_then(Value::as_object) {
                scan_keys(
                    audio,
                    "messages.content.input_audio",
                    &["data", "format"],
                    dropped,
                    omitted,
                );
            }
        }
        _ => {}
    }
}

/// One assistant `tool_calls[]` entry: `id`/`type` plus
/// the `function` (`name`/`arguments`) or `custom`
/// (`name`/`input`) object the converters rebuild, a
/// `cache_control` Anthropic copies, and Gemini's
/// `extra_content` thought signature.
fn scan_tool_call(format: WireFormat, call: &Value, dropped: &mut Vec<String>, omitted: &mut bool) {
    let Some(obj) = call.as_object() else {
        return;
    };
    let kind = call
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("function");
    for (key, value) in obj {
        if !stated(value) || key.starts_with("_vibe_") {
            continue;
        }
        match key.as_str() {
            "id" | "type" | "cache_control" => {}
            "function" if kind == "function" => {
                if let Some(function) = value.as_object() {
                    scan_keys(
                        function,
                        "messages.tool_calls.function",
                        &["name", "arguments"],
                        dropped,
                        omitted,
                    );
                }
            }
            "custom" if kind == "custom" => {
                if let Some(custom) = value.as_object() {
                    scan_keys(
                        custom,
                        "messages.tool_calls.custom",
                        &["name", "input"],
                        dropped,
                        omitted,
                    );
                }
            }
            "extra_content" if format == WireFormat::Gemini => {
                scan_extra_content(value, "messages.tool_calls.extra_content", dropped, omitted)
            }
            _ => push_signal(dropped, omitted, format!("messages.tool_calls.{key}")),
        }
    }
}

/// Generic allowlist scan (wave 84 batch D) over the
/// containers the native converters rebuild from
/// canonical form. Mirrors the converter reads per
/// role/format; keys with an established signal name
/// (`messages.name`, `citations`, `cache_control`
/// toward Gemini/Ollama, `image_url.detail`, unsigned
/// `reasoning_content`, tool extras) are allowed here
/// and signalled there, never twice.
fn scan_containers(
    format: WireFormat,
    canonical: &Value,
    dropped: &mut Vec<String>,
    omitted: &mut bool,
) {
    let verbatim_system = format == WireFormat::Anthropic
        && canonical
            .get("_vibe_system_blocks")
            .is_some_and(Value::is_array);
    if let Some(messages) = canonical.get("messages").and_then(Value::as_array) {
        for message in messages {
            let Some(obj) = message.as_object() else {
                continue;
            };
            // A verbatim-preserved turn replays whole to
            // an Anthropic upstream; verbatim system
            // blocks replace the canonical system
            // messages there. Neither is rebuilt, so
            // neither drops its extra keys.
            if format == WireFormat::Anthropic && message.get("_vibe_anthropic_blocks").is_some() {
                continue;
            }
            let role = message
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or("user");
            if verbatim_system && matches!(role, "system" | "developer") {
                continue;
            }
            for (key, value) in obj {
                if !stated(value) || key.starts_with("_vibe_") {
                    continue;
                }
                match key.as_str() {
                    // Established names / always consumed.
                    "role" | "content" | "name" | "citations" => {}
                    "cache_control" => {
                        // Anthropic copies it only on a
                        // tool/function result block;
                        // Gemini/Ollama signal the bare
                        // name in `nested_dropped`.
                        if format == WireFormat::Anthropic && !matches!(role, "tool" | "function") {
                            push_signal(dropped, omitted, "messages.cache_control".to_string());
                        }
                    }
                    "tool_call_id" => {
                        if role != "tool" {
                            push_signal(dropped, omitted, "messages.tool_call_id".to_string());
                        }
                    }
                    "is_error" => {
                        // `false` states the default every
                        // shape already has.
                        if value.as_bool() != Some(false)
                            && (!matches!(role, "tool" | "function") || !value.is_boolean())
                        {
                            push_signal(dropped, omitted, "messages.is_error".to_string());
                        }
                    }
                    "tool_calls" => {
                        if role == "assistant" {
                            if let Some(calls) = value.as_array() {
                                for call in calls {
                                    scan_tool_call(format, call, dropped, omitted);
                                }
                            }
                        } else {
                            push_signal(dropped, omitted, "messages.tool_calls".to_string());
                        }
                    }
                    "function_call" => {
                        if role == "assistant" {
                            if let Some(call) = value.as_object() {
                                if format == WireFormat::Anthropic
                                    && call.get("cache_control").is_some_and(stated)
                                {
                                    push_signal(
                                        dropped,
                                        omitted,
                                        "messages.function_call.cache_control".to_string(),
                                    );
                                }
                                scan_keys(
                                    call,
                                    "messages.function_call",
                                    &["name", "arguments", "cache_control"],
                                    dropped,
                                    omitted,
                                );
                            }
                        } else {
                            push_signal(dropped, omitted, "messages.function_call".to_string());
                        }
                    }
                    "refusal" => {
                        // Anthropic/Gemini carry an
                        // assistant refusal as text; Ollama
                        // reads only content parts.
                        if role != "assistant" || format == WireFormat::Ollama {
                            push_signal(dropped, omitted, "messages.refusal".to_string());
                        }
                    }
                    "reasoning_content" | "reasoning" => {
                        if role != "assistant" {
                            push_signal(dropped, omitted, format!("messages.{key}"));
                        }
                    }
                    "reasoning_signature" => {
                        if role != "assistant" || format == WireFormat::Ollama {
                            push_signal(
                                dropped,
                                omitted,
                                "messages.reasoning_signature".to_string(),
                            );
                        }
                    }
                    "extra_content" => {
                        if role == "assistant" && format == WireFormat::Gemini {
                            scan_extra_content(value, "messages.extra_content", dropped, omitted);
                        } else {
                            push_signal(dropped, omitted, "messages.extra_content".to_string());
                        }
                    }
                    _ => push_signal(dropped, omitted, format!("messages.{key}")),
                }
            }
            if let Some(parts) = message.get("content").and_then(Value::as_array) {
                for part in parts {
                    scan_content_part(format, part, dropped, omitted);
                }
            }
        }
    }

    // `response_format`: the converters read `type` and,
    // for `json_schema`, the nested `schema` only;
    // `name`/`description`/`strict` (and any extra key)
    // drop toward every native shape. A verbatim
    // Anthropic `output_config` wins over the canonical
    // format there, so it is exempt toward Anthropic.
    let verbatim_output = format == WireFormat::Anthropic
        && canonical
            .get("_vibe_output_config")
            .is_some_and(Value::is_object);
    if !verbatim_output {
        if let Some(format_obj) = canonical.get("response_format").and_then(Value::as_object) {
            let kind = format_obj.get("type").and_then(Value::as_str).unwrap_or("");
            for (key, value) in format_obj {
                if !stated(value) || key.starts_with("_vibe_") {
                    continue;
                }
                match key.as_str() {
                    "type" => {}
                    "json_schema" if kind == "json_schema" => {
                        if let Some(schema_obj) = value.as_object() {
                            for (inner_key, inner) in schema_obj {
                                if !stated(inner) || inner_key.starts_with("_vibe_") {
                                    continue;
                                }
                                match inner_key.as_str() {
                                    "schema" => {}
                                    // `strict: false` is the
                                    // default; the schema
                                    // itself is enforced by
                                    // the native format.
                                    "strict" if inner.as_bool() == Some(false) => {}
                                    _ => push_signal(
                                        dropped,
                                        omitted,
                                        format!("response_format.json_schema.{inner_key}"),
                                    ),
                                }
                            }
                        }
                    }
                    _ => push_signal(dropped, omitted, format!("response_format.{key}")),
                }
            }
        }
    }

    // `tool_choice`: rebuilt per shape from `type` plus
    // the named/allowed entries. Unknown keys on a
    // string-spelling choice (`auto`/`none`/`required`)
    // are a loud converter `Err` (shared validation),
    // never a silent drop; `disable_parallel_tool_use`
    // validates but no native converter reads it (the
    // canonical spelling is top-level
    // `parallel_tool_calls`), so a stated `true` drops.
    if let Some(choice) = canonical.get("tool_choice").and_then(Value::as_object) {
        let kind = choice.get("type").and_then(Value::as_str).unwrap_or("");
        let scan_named = |holder: &serde_json::Map<String, Value>,
                          prefix: &str,
                          dropped: &mut Vec<String>,
                          omitted: &mut bool| {
            for (key, value) in holder {
                if !stated(value) || key.starts_with("_vibe_") {
                    continue;
                }
                match key.as_str() {
                    "type" | "name" => {}
                    "function" | "custom" => {
                        if let Some(nested) = value.as_object() {
                            scan_keys(
                                nested,
                                &format!("{prefix}.{key}"),
                                &["name"],
                                dropped,
                                omitted,
                            );
                        }
                    }
                    "disable_parallel_tool_use" => {
                        if value.as_bool() != Some(false) {
                            push_signal(
                                dropped,
                                omitted,
                                format!("{prefix}.disable_parallel_tool_use"),
                            );
                        }
                    }
                    _ => push_signal(dropped, omitted, format!("{prefix}.{key}")),
                }
            }
        };
        match kind {
            "auto" | "none" | "required" | "any" => {
                if choice
                    .get("disable_parallel_tool_use")
                    .is_some_and(|v| stated(v) && v.as_bool() != Some(false))
                {
                    push_signal(
                        dropped,
                        omitted,
                        "tool_choice.disable_parallel_tool_use".to_string(),
                    );
                }
            }
            "function" | "custom" | "tool" => {
                scan_named(choice, "tool_choice", dropped, omitted);
            }
            "allowed_tools" => {
                for (key, value) in choice {
                    if !stated(value) || key.starts_with("_vibe_") {
                        continue;
                    }
                    match key.as_str() {
                        "type" | "mode" => {}
                        "tools" => {
                            if let Some(entries) = value.as_array() {
                                for entry in entries {
                                    if let Some(entry) = entry.as_object() {
                                        scan_named(entry, "tool_choice.tools", dropped, omitted);
                                    }
                                }
                            }
                        }
                        "allowed_tools" => {
                            if let Some(nested) = value.as_object() {
                                for (inner_key, inner) in nested {
                                    if !stated(inner) || inner_key.starts_with("_vibe_") {
                                        continue;
                                    }
                                    match inner_key.as_str() {
                                        "mode" => {}
                                        "tools" => {
                                            if let Some(entries) = inner.as_array() {
                                                for entry in entries {
                                                    if let Some(entry) = entry.as_object() {
                                                        scan_named(
                                                            entry,
                                                            "tool_choice.allowed_tools.tools",
                                                            dropped,
                                                            omitted,
                                                        );
                                                    }
                                                }
                                            }
                                        }
                                        _ => push_signal(
                                            dropped,
                                            omitted,
                                            format!("tool_choice.allowed_tools.{inner_key}"),
                                        ),
                                    }
                                }
                            }
                        }
                        "disable_parallel_tool_use" => {
                            if value.as_bool() != Some(false) {
                                push_signal(
                                    dropped,
                                    omitted,
                                    "tool_choice.disable_parallel_tool_use".to_string(),
                                );
                            }
                        }
                        _ => push_signal(dropped, omitted, format!("tool_choice.{key}")),
                    }
                }
            }
            // Unknown/missing type: loud shared
            // validation, never a silent drop.
            _ => {}
        }
    }

    // `stream_options`: no native shape carries it, so
    // every stated key drops toward a native upstream,
    // named per key (wave 84 batch D; the whole-object
    // name signalled before, including for `{}`).
    match canonical.get("stream_options") {
        Some(Value::Object(options)) => {
            for (key, value) in options {
                if stated(value) && !key.starts_with("_vibe_") {
                    push_signal(dropped, omitted, format!("stream_options.{key}"));
                }
            }
        }
        Some(value) if stated(value) => {
            push_signal(dropped, omitted, "stream_options".to_string());
        }
        _ => {}
    }
}

/// Nested known losses toward `format` (wave 81 batch C),
/// as signal names. No-op spellings (`strict: false`,
/// `cache_control: null`, `detail: null`, signed
/// reasoning, in-range temperature) signal nothing.
fn nested_dropped(format: WireFormat, canonical: &Value) -> (Vec<String>, bool) {
    let mut dropped = Vec::new();
    let mut omitted = false;
    let messages = canonical
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let tools = canonical
        .get("tools")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if matches!(format, WireFormat::Gemini | WireFormat::Ollama) {
        // Neither shape has a strict-tool or cache-breakpoint
        // spelling; Anthropic expresses both, OpenAI forwards.
        if tools.iter().any(|tool| {
            tool.get("function")
                .and_then(|f| f.get("strict"))
                .is_some_and(|v| v.as_bool() == Some(true))
        }) {
            dropped.push("strict".to_string());
        }
        if messages.iter().any(cache_control_present) || tools.iter().any(cache_control_present) {
            dropped.push("cache_control".to_string());
        }
    }
    // No native shape carries an image detail hint.
    let detail_present = messages.iter().any(|message| {
        message
            .get("content")
            .and_then(Value::as_array)
            .is_some_and(|parts| {
                parts.iter().any(|part| {
                    part.get("image_url")
                        .and_then(|image| image.get("detail"))
                        .is_some_and(stated)
                        || (part.get("type").and_then(Value::as_str) == Some("input_image")
                            && part.get("detail").is_some_and(stated))
                })
            })
    });
    if detail_present {
        dropped.push("image_url.detail".to_string());
    }
    if format == WireFormat::Gemini {
        // Gemini only accepts reasoning it signed; unsigned
        // reasoning_content is omitted by the converter.
        let unsigned = messages.iter().any(|message| {
            let has_reasoning = ["reasoning_content", "reasoning"].iter().any(|field| {
                message
                    .get(field)
                    .and_then(Value::as_str)
                    .is_some_and(|text| !text.is_empty())
            });
            if !has_reasoning {
                return false;
            }
            let signed = message
                .get("extra_content")
                .and_then(|e| e.get("google"))
                .and_then(|g| g.get("thought_signature"))
                .and_then(Value::as_str)
                .is_some_and(|sig| !sig.is_empty())
                || message
                    .get("reasoning_signature")
                    .and_then(Value::as_str)
                    .is_some_and(|sig| !sig.is_empty());
            !signed
        });
        if unsigned {
            dropped.push("reasoning_content".to_string());
        }
    }
    // Message `name` (wave 83 batch D): only the legacy
    // `function` role consumes it (call pairing) toward
    // Anthropic/Gemini, and Ollama additionally carries a
    // tool result's name as `tool_name`; every other
    // stated name vanished silently toward native shapes.
    let name_dropped = messages.iter().any(|message| {
        let stated = message
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(|name| !name.is_empty());
        if !stated {
            return false;
        }
        let role = message.get("role").and_then(Value::as_str).unwrap_or("");
        match format {
            WireFormat::Ollama => !matches!(role, "tool" | "function"),
            _ => role != "function",
        }
    });
    if name_dropped {
        dropped.push("messages.name".to_string());
    }
    // Citations (wave 83 batch D, widened wave 84
    // batch D): Anthropic expresses a text part's
    // citations array and a document's citations
    // config; Gemini/Ollama have neither spelling, and
    // neither does Anthropic for a system or media
    // part. A message-level citations field has no
    // native spelling anywhere.
    let citations_present = messages.iter().any(|message| {
        let message_level = message
            .get("citations")
            .is_some_and(|v| !v.is_null() && !v.as_array().is_some_and(|a| a.is_empty()));
        if message_level {
            return true;
        }
        let role = message.get("role").and_then(Value::as_str).unwrap_or("");
        // Verbatim system blocks carry a system part's
        // citations to Anthropic whole.
        if format == WireFormat::Anthropic
            && matches!(role, "system" | "developer")
            && canonical
                .get("_vibe_system_blocks")
                .is_some_and(Value::is_array)
        {
            return false;
        }
        message
            .get("content")
            .and_then(Value::as_array)
            .is_some_and(|parts| {
                parts.iter().any(|part| {
                    let citations = part
                        .get("citations")
                        .or_else(|| part.get("file").and_then(|file| file.get("citations")));
                    let meaningful = match citations {
                        Some(Value::Array(items)) => !items.is_empty(),
                        Some(Value::Object(config)) => citations_config_meaningful(config),
                        Some(value) => stated(value),
                        None => false,
                    };
                    if !meaningful {
                        return false;
                    }
                    if format != WireFormat::Anthropic {
                        return true;
                    }
                    // Anthropic carries citations on text
                    // and document parts (and clones
                    // verbatim block types whole); a
                    // system part's citations and a media
                    // part's have no spelling there.
                    if matches!(role, "system" | "developer") {
                        return true;
                    }
                    !matches!(
                        part.get("type").and_then(Value::as_str),
                        Some(
                            "text"
                                | "input_text"
                                | "output_text"
                                | "file"
                                | "input_file"
                                | "document"
                                | "search_result"
                                | "image"
                                | "tool_result"
                                | "thinking"
                                | "redacted_thinking"
                        )
                    )
                })
            })
    });
    if citations_present {
        dropped.push("citations".to_string());
    }
    // Tool extra fields (wave 83 batch D): native
    // converters build a fresh tool from
    // type/function/cache_control/strict, so any other
    // stated key (on the tool or its function object)
    // vanished silently. A verbatim-preserved Anthropic
    // tool (`_vibe_anthropic_tool`) reaches an Anthropic
    // upstream whole, so it signals nothing there.
    for tool in tools {
        if format == WireFormat::Anthropic && tool.get("_vibe_anthropic_tool").is_some() {
            continue;
        }
        if let Some(obj) = tool.as_object() {
            for (key, value) in obj {
                if !stated(value)
                    || key.starts_with("_vibe_")
                    || matches!(
                        key.as_str(),
                        "type" | "function" | "cache_control" | "strict"
                    )
                {
                    continue;
                }
                let name = format!("tools.{key}");
                if signalable(&name) {
                    dropped.push(name);
                } else {
                    omitted = true;
                }
            }
        }
        // A custom tool definition is loud toward native
        // shapes, but its nested extras still name
        // precisely instead of only `tools.custom`.
        if let Some(custom) = tool.get("custom").and_then(Value::as_object) {
            scan_keys(
                custom,
                "tools.custom",
                &["name", "description", "format"],
                &mut dropped,
                &mut omitted,
            );
            if let Some(format) = custom.get("format").and_then(Value::as_object) {
                scan_keys(
                    format,
                    "tools.custom.format",
                    &["type", "syntax", "definition"],
                    &mut dropped,
                    &mut omitted,
                );
            }
        }
        if let Some(function) = tool.get("function").and_then(Value::as_object) {
            for (key, value) in function {
                if !stated(value)
                    || key.starts_with("_vibe_")
                    || matches!(
                        key.as_str(),
                        "name" | "description" | "parameters" | "strict"
                    )
                {
                    continue;
                }
                let name = format!("tools.function.{key}");
                if signalable(&name) {
                    dropped.push(name);
                } else {
                    omitted = true;
                }
            }
        }
    }
    scan_containers(format, canonical, &mut dropped, &mut omitted);
    if format == WireFormat::Anthropic
        && canonical
            .get("temperature")
            .and_then(Value::as_f64)
            .is_some_and(|t| !(0.0..=1.0).contains(&t))
    {
        // Altered, not dropped: clamped into 0..=1.
        dropped.push("temperature".to_string());
    }
    (dropped, omitted)
}

/// Canonical-body fields conversion toward `format`
/// drops or alters silently (top-level, plus the known
/// nested losses in [`nested_dropped`]), sorted,
/// deduplicated, capped at
/// [`MAX_DROPPED_FIELDS`] entries with the last slot
/// reserved for [`DROPPED_OVERFLOW_SENTINEL`] when
/// truncation or an unsignalable name omits entries.
/// `canonical` is the
/// body as the converter sees it (before shaping).
pub fn dropped_fields(
    format: WireFormat,
    canonical: &Value,
    allow_ollama_client_options: bool,
) -> Vec<String> {
    let Some(obj) = canonical.as_object() else {
        return Vec::new();
    };
    // Beta/version-header markers (wave 87 batch A;
    // `anthropic-version` mirrors the beta rule, wave 89
    // batch A — it dropped toward non-Anthropic formats
    // with no signal): the header
    // value rides the canonical body as an internal
    // marker before the cache key, so a cache HIT
    // recomputes the drop for its own request here; the
    // transport signals the same drop on the miss from
    // the extracted request fields (the markers are
    // stripped before it sees the body), and a differing
    // config pin is transport-only knowledge kept in the
    // stored list. A marker the format carries is not a
    // drop.
    let beta_dropped = |marker: &str, carries: bool| {
        (!carries
            && obj
                .get(marker)
                .and_then(Value::as_str)
                .is_some_and(|value| !value.is_empty()))
        .then(|| marker.trim_start_matches("_vibe_").replace('_', "-"))
    };
    if format == WireFormat::OpenAi {
        // Identity forwards everything else verbatim; only
        // the router-owned fields strip (see module doc).
        let mut dropped: Vec<String> = ["prompt_cache_key", "safety_identifier"]
            .iter()
            .filter(|name| obj.get(**name).is_some_and(|v| !v.is_null()))
            .map(|name| (*name).to_string())
            .collect();
        dropped.extend(beta_dropped("_vibe_anthropic_beta", false));
        dropped.extend(beta_dropped("_vibe_anthropic_version", false));
        dropped.sort();
        return dropped;
    }
    let (mut dropped, mut omitted) = nested_dropped(format, canonical);
    dropped.extend(beta_dropped(
        "_vibe_anthropic_beta",
        format == WireFormat::Anthropic,
    ));
    dropped.extend(beta_dropped(
        "_vibe_anthropic_version",
        format == WireFormat::Anthropic,
    ));
    dropped.extend(beta_dropped("_vibe_openai_beta", false));
    if format == WireFormat::Anthropic && anthropic_effort_dropped(canonical) {
        dropped.push("reasoning_effort".to_string());
    }
    for (name, value) in obj {
        if value.is_null() || name.starts_with("_vibe_") {
            continue;
        }
        if CONSUMED.contains(&name.as_str()) || LOUD_OR_NOOP.contains(&name.as_str()) {
            continue;
        }
        let is_dropped = match (format, name.as_str()) {
            // Per-key in `scan_containers` (wave 84 batch D).
            (_, "stream_options") => false,
            (_, "reasoning") => reasoning_dropped(value),
            (WireFormat::Anthropic, "user" | "cache_control") => false,
            (WireFormat::Anthropic, "metadata") => anthropic_metadata_dropped(value),
            // Boolean and level-string spellings are both
            // native Ollama `think`; an unknown level is a
            // loud converter `Err`, never a silent drop.
            (WireFormat::Ollama, "think") => {
                !value.is_boolean()
                    && !value.as_str().is_some_and(|level| {
                        matches!(
                            level.trim().to_ascii_lowercase().as_str(),
                            "low" | "medium" | "high" | "max"
                        )
                    })
            }
            (WireFormat::Ollama, "options") => {
                ollama_options_dropped(value, allow_ollama_client_options)
            }
            (WireFormat::Ollama, "keep_alive") => !allow_ollama_client_options,
            _ => true,
        };
        if is_dropped {
            if signalable(name) {
                dropped.push(name.clone());
            } else {
                omitted = true;
            }
        }
    }
    cap_dropped_fields(dropped, omitted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn web_search_and_cache_retention_drop_signal_wave91() {
        // Wave 91 batch C M3: valid shapes forward
        // verbatim toward OpenAI (no drop) and signal
        // as dropped toward every native format.
        let body = json!({
            "model": "m", "messages": [],
            "web_search_options": {"search_context_size": "high"},
            "prompt_cache_retention": "24h",
        });
        assert_eq!(
            dropped_fields(WireFormat::OpenAi, &body, false),
            Vec::<String>::new()
        );
        for format in [
            WireFormat::Anthropic,
            WireFormat::Gemini,
            WireFormat::Ollama,
        ] {
            assert_eq!(
                dropped_fields(format, &body, false),
                ["prompt_cache_retention", "web_search_options"],
                "{format}"
            );
        }
    }

    #[test]
    fn unknown_and_unmapped_fields_signal_per_format() {
        let body = json!({
            "model": "m", "messages": [], "temperature": 0.5,
            "user": "u-1", "store": true, "stream_options": {"include_usage": true},
            "custom_ext": {"x": 1}, "seed": 7, "n": 1, "logprobs": false,
            "provider": {"order": ["a"]}, "_vibe_thinking": {}, "null_field": null,
        });
        // Anthropic consumes `user`; seed/n/logprobs are loud-or-noop.
        assert_eq!(
            dropped_fields(WireFormat::Anthropic, &body, false),
            ["custom_ext", "store", "stream_options.include_usage"]
        );
        // Gemini/Ollama have no `user` spelling.
        assert_eq!(
            dropped_fields(WireFormat::Gemini, &body, false),
            [
                "custom_ext",
                "store",
                "stream_options.include_usage",
                "user"
            ]
        );
        assert_eq!(
            dropped_fields(WireFormat::Ollama, &body, false),
            [
                "custom_ext",
                "store",
                "stream_options.include_usage",
                "user"
            ]
        );
        // OpenAI identity forwards unknown fields verbatim
        // (and this body carries no router-owned fields).
        assert!(dropped_fields(WireFormat::OpenAi, &body, false).is_empty());
    }

    #[test]
    fn router_owned_cache_and_safety_fields_signal_on_every_format() {
        // Wave 79 batch C (Codex blocker): the transport strips
        // `prompt_cache_key` / `safety_identifier` before every
        // upstream (Groq 400s on the former; the Router owns
        // caching/affinity), so they signal as dropped on the
        // OpenAI identity too, not only native formats.
        let body = json!({
            "model": "m", "messages": [],
            "prompt_cache_key": "pck-1", "safety_identifier": "sid-1",
        });
        for format in [
            WireFormat::OpenAi,
            WireFormat::Anthropic,
            WireFormat::Gemini,
            WireFormat::Ollama,
        ] {
            assert_eq!(
                dropped_fields(format, &body, false),
                ["prompt_cache_key", "safety_identifier"],
                "{format:?}"
            );
        }
        // Null is absent in effect: nothing to strip or signal.
        let nulls = json!({
            "model": "m", "messages": [],
            "prompt_cache_key": null, "safety_identifier": null,
        });
        assert!(dropped_fields(WireFormat::OpenAi, &nulls, false).is_empty());
    }

    #[test]
    fn partial_objects_signal_only_when_part_is_dropped() {
        let body = json!({
            "model": "m", "messages": [],
            "reasoning": {"effort": "high", "summary": "auto"},
            "metadata": {"user_id": "u", "trace": "t"},
        });
        assert_eq!(
            dropped_fields(WireFormat::Anthropic, &body, false),
            ["metadata", "reasoning"]
        );
        let clean = json!({
            "model": "m", "messages": [],
            "reasoning": {"effort": "high"},
            "metadata": {"user_id": "u"},
        });
        assert!(dropped_fields(WireFormat::Anthropic, &clean, false).is_empty());
        // Gemini drops `metadata` whole.
        assert_eq!(
            dropped_fields(WireFormat::Gemini, &clean, false),
            ["metadata"]
        );
    }

    #[test]
    fn ollama_options_and_keep_alive_follow_operator_allowance() {
        let body = json!({
            "model": "m", "messages": [],
            "options": {"temperature": 0.5, "num_ctx": 8192},
            "keep_alive": -1, "think": true,
        });
        assert_eq!(
            dropped_fields(WireFormat::Ollama, &body, false),
            ["keep_alive", "options"]
        );
        assert!(dropped_fields(WireFormat::Ollama, &body, true).is_empty());
        let benign = json!({"model": "m", "messages": [], "options": {"seed": 1}});
        assert!(dropped_fields(WireFormat::Ollama, &benign, false).is_empty());
    }

    #[test]
    fn anthropic_effort_conflicts_and_ollama_think_levels() {
        // Wave 47 audit: synthesized Anthropic thinking is
        // skipped when the client also set a temperature other
        // than 1 (sampling wins, by design) or when max_tokens
        // leaves no room for the minimum budget — that effort
        // drop must signal, not vanish.
        let conflict = json!({
            "model": "m", "messages": [], "temperature": 0.2,
            "reasoning_effort": "high", "max_tokens": 8192,
        });
        assert_eq!(
            dropped_fields(WireFormat::Anthropic, &conflict, false),
            ["reasoning_effort"]
        );
        let cramped = json!({
            "model": "m", "messages": [],
            "reasoning_effort": "high", "max_tokens": 1024,
        });
        assert_eq!(
            dropped_fields(WireFormat::Anthropic, &cramped, false),
            ["reasoning_effort"]
        );
        // No conflict: effort is expressed, nothing signals.
        let fine = json!({
            "model": "m", "messages": [], "temperature": 1.0,
            "reasoning_effort": "high", "max_tokens": 8192,
        });
        assert!(dropped_fields(WireFormat::Anthropic, &fine, false).is_empty());
        // "none" is expressed as disabled thinking even with a
        // sampling temperature.
        let none = json!({
            "model": "m", "messages": [], "temperature": 0.2,
            "reasoning_effort": "none",
        });
        assert!(dropped_fields(WireFormat::Anthropic, &none, false).is_empty());

        // A valid Ollama think level is consumed, not dropped.
        let think = json!({"model": "m", "messages": [], "think": "high"});
        assert!(dropped_fields(WireFormat::Ollama, &think, false).is_empty());
    }

    #[test]
    fn nested_losses_signal_per_format() {
        // Wave 81 batch C: nested drops/alterations were
        // silent — tool `strict` and `cache_control`
        // toward Gemini/Ollama, `image_url.detail` toward
        // every native shape, unsigned reasoning toward
        // Gemini, and a temperature clamped into
        // Anthropic's range.
        let body = json!({
            "model": "m",
            "temperature": 1.7,
            "messages": [
                {"role": "assistant", "content": "hi",
                 "reasoning_content": "unsigned thought"},
                {"role": "user", "content": [
                    {"type": "image_url",
                     "image_url": {"url": "https://x.test/i.png", "detail": "high"},
                     "cache_control": {"type": "ephemeral"}},
                ]},
            ],
            "tools": [{"type": "function",
                       "cache_control": {"type": "ephemeral"},
                       "function": {"name": "t", "strict": true,
                                    "parameters": {"type": "object",
                                                   "properties": {
                                                       "cache_control": {"type": "string"}}}}}],
        });
        assert_eq!(
            dropped_fields(WireFormat::Gemini, &body, false),
            [
                "cache_control",
                "image_url.detail",
                "reasoning_content",
                "strict"
            ]
        );
        assert_eq!(
            dropped_fields(WireFormat::Ollama, &body, false),
            ["cache_control", "image_url.detail", "strict"]
        );
        // Anthropic expresses strict/cache_control/reasoning;
        // only the detail and the clamped temperature signal.
        assert_eq!(
            dropped_fields(WireFormat::Anthropic, &body, false),
            ["image_url.detail", "temperature"]
        );
        // OpenAI identity forwards all of it verbatim.
        assert!(dropped_fields(WireFormat::OpenAi, &body, false).is_empty());

        // No-op spellings signal nothing: strict:false,
        // cache_control:null, detail:null, signed reasoning,
        // in-range temperature, and a `cache_control` that
        // is only a schema property name.
        let clean = json!({
            "model": "m",
            "temperature": 0.7,
            "messages": [
                {"role": "assistant", "content": "hi",
                 "reasoning_content": "signed thought",
                 "reasoning_signature": "sig"},
                {"role": "user", "content": [
                    {"type": "image_url",
                     "image_url": {"url": "https://x.test/i.png", "detail": null},
                     "cache_control": null},
                ]},
            ],
            "tools": [{"type": "function",
                       "function": {"name": "t", "strict": false,
                                    "parameters": {"type": "object",
                                                   "properties": {
                                                       "cache_control": {"type": "string"}}}}}],
        });
        for format in [
            WireFormat::Anthropic,
            WireFormat::Gemini,
            WireFormat::OpenAi,
        ] {
            assert!(
                dropped_fields(format, &clean, false).is_empty(),
                "{format:?}"
            );
        }
        // Ollama carries the reasoning text but has no
        // signature spelling (wave 84 batch D).
        assert_eq!(
            dropped_fields(WireFormat::Ollama, &clean, false),
            ["messages.reasoning_signature"]
        );
        // The extra_content signature spelling also counts
        // as signed; an empty signature does not.
        let mut signed = clean.clone();
        signed["messages"][0]
            .as_object_mut()
            .unwrap()
            .remove("reasoning_signature");
        signed["messages"][0]["extra_content"] = json!({"google": {"thought_signature": "sig"}});
        assert!(dropped_fields(WireFormat::Gemini, &signed, false).is_empty());
        signed["messages"][0]["extra_content"] = json!({"google": {"thought_signature": ""}});
        assert_eq!(
            dropped_fields(WireFormat::Gemini, &signed, false),
            ["reasoning_content"]
        );
    }

    #[test]
    fn names_are_sanitized_and_capped() {
        let mut body = json!({"model": "m", "messages": []});
        for i in 0..30 {
            body[format!("ext_{i:02}")] = json!(i);
        }
        body["bad name with spaces"] = json!(1);
        body["x".repeat(100)] = json!(1);
        let dropped = dropped_fields(WireFormat::Gemini, &body, false);
        assert_eq!(dropped.len(), MAX_DROPPED_FIELDS);
        // Wave 84 batch A: the last slot is an overflow
        // sentinel, never a list that looks complete.
        assert_eq!(dropped[MAX_DROPPED_FIELDS - 1], "+more");
        assert!(dropped[..MAX_DROPPED_FIELDS - 1]
            .iter()
            .all(|n| signalable(n)));
        assert_eq!(dropped[0], "ext_00");
    }

    #[test]
    fn overflow_sentinel_marks_truncation_and_omission_wave84() {
        // Wave 84 batch A: truncation at the cap and
        // unsignalable names both faked completeness.
        // Exactly at the cap is complete: no sentinel.
        let mut body = json!({"model": "m", "messages": []});
        for i in 0..MAX_DROPPED_FIELDS {
            body[format!("ext_{i:02}")] = json!(i);
        }
        let dropped = dropped_fields(WireFormat::Gemini, &body, false);
        assert_eq!(dropped.len(), MAX_DROPPED_FIELDS);
        assert!(!dropped.iter().any(|n| n == "+more"), "{dropped:?}");
        // One over: 15 names plus the sentinel.
        body["ext_zz"] = json!(1);
        let dropped = dropped_fields(WireFormat::Gemini, &body, false);
        assert_eq!(dropped.len(), MAX_DROPPED_FIELDS);
        assert_eq!(dropped[MAX_DROPPED_FIELDS - 1], "+more");
        // A lone unsignalable name still signals omission.
        let body = json!({"model": "m", "messages": [],
                          "bad name": 1, "store": true});
        assert_eq!(
            dropped_fields(WireFormat::Gemini, &body, false),
            ["store", "+more"]
        );
        // An unsignalable nested tool extra likewise.
        let body = json!({"model": "m", "messages": [],
                          "tools": [{"type": "function",
                                     "bad extra": 1,
                                     "function": {"name": "f"}}]});
        assert_eq!(dropped_fields(WireFormat::Gemini, &body, false), ["+more"]);
    }

    #[test]
    fn name_citations_and_tool_extras_signal_wave83() {
        // Wave 83 batch D: messages[].name, citations, and
        // tool extra fields vanished silently toward
        // native shapes.
        let body = json!({
            "model": "m",
            "messages": [
                {"role": "user", "name": "alice", "content": [
                    {"type": "text", "text": "hi",
                     "citations": [{"type": "char_location"}]},
                    {"type": "file", "file": {"filename": "d.pdf",
                     "file_data": "data:application/pdf;base64,AA=="},
                     "citations": {"enabled": true}}
                ]},
                {"role": "tool", "name": "f", "tool_call_id": "c1",
                 "content": "ok"}
            ],
            "tools": [{"type": "function", "vendor_ext": 1,
                       "function": {"name": "f", "parameters": {},
                                    "vendor_fn": true}}]
        });
        assert_eq!(
            dropped_fields(WireFormat::Gemini, &body, false),
            [
                "citations",
                // Gemini inline data has no filename
                // spelling (wave 84 batch D).
                "messages.content.file.filename",
                "messages.name",
                "tools.function.vendor_fn",
                "tools.vendor_ext"
            ]
        );
        // Ollama carries a tool result's name but not a
        // user name; citations still drop.
        assert_eq!(
            dropped_fields(WireFormat::Ollama, &body, false),
            [
                "citations",
                "messages.name",
                "tools.function.vendor_fn",
                "tools.vendor_ext"
            ]
        );
        // Anthropic expresses citations (text part and
        // document config) but not the name or tool extras.
        assert_eq!(
            dropped_fields(WireFormat::Anthropic, &body, false),
            [
                "messages.name",
                "tools.function.vendor_fn",
                "tools.vendor_ext"
            ]
        );
        // OpenAI identity forwards everything.
        assert!(dropped_fields(WireFormat::OpenAi, &body, false).is_empty());

        // No-op spellings and consumed names signal
        // nothing: legacy function name pairs toward
        // Anthropic/Gemini, tool name toward Ollama,
        // citations [] / {enabled:false}, null extras.
        let clean = json!({
            "model": "m",
            "messages": [
                {"role": "function", "name": "f", "content": "ok"},
                {"role": "user", "content": [
                    {"type": "text", "text": "hi", "citations": []},
                    {"type": "file", "file": {"filename": "d.pdf",
                     "file_data": "data:application/pdf;base64,AA=="},
                     "citations": {"enabled": false}}
                ]}
            ],
            "tools": [{"type": "function", "vendor_ext": null,
                       "function": {"name": "f", "parameters": {}}}]
        });
        assert!(dropped_fields(WireFormat::Anthropic, &clean, false).is_empty());
        // The file filename still drops toward Gemini.
        assert_eq!(
            dropped_fields(WireFormat::Gemini, &clean, false),
            ["messages.content.file.filename"]
        );
        let ollama_clean = json!({
            "model": "m",
            "messages": [{"role": "tool", "name": "f",
                          "tool_call_id": "c1", "content": "ok"}]
        });
        assert!(dropped_fields(WireFormat::Ollama, &ollama_clean, false).is_empty());

        // A verbatim-preserved Anthropic tool reaches an
        // Anthropic upstream whole: no tool-extra signal.
        let preserved = json!({
            "model": "m",
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [{"type": "function", "vendor_ext": 1,
                       "_vibe_anthropic_tool": {"name": "f"},
                       "function": {"name": "f", "parameters": {},
                                    "vendor_fn": true}}]
        });
        assert!(dropped_fields(WireFormat::Anthropic, &preserved, false).is_empty());
        assert_eq!(
            dropped_fields(WireFormat::Gemini, &preserved, false),
            ["tools.function.vendor_fn", "tools.vendor_ext"]
        );
    }
    #[test]
    fn citations_config_extras_signal_wave85() {
        // Wave 85 batch A: `{"enabled": false, "vendor": 1}`
        // (and a non-boolean `enabled`) vanished toward
        // non-Anthropic shapes unsignalled, because only
        // `enabled: true` counted as meaningful. Any
        // stated extra key, or a stated non-boolean
        // `enabled`, is a citations loss there; toward
        // Anthropic the config rides verbatim.
        for citations in [
            json!({"enabled": false, "vendor": 1}),
            json!({"enabled": "yes"}),
        ] {
            let body = json!({
                "model": "m",
                "messages": [{"role": "user", "content": [
                    {"type": "file",
                     "file": {"file_data": "data:application/pdf;base64,AA=="},
                     "citations": citations}
                ]}]
            });
            for format in [WireFormat::Gemini, WireFormat::Ollama] {
                assert!(
                    dropped_fields(format, &body, false)
                        .iter()
                        .any(|f| f == "citations"),
                    "{format:?} {citations}: {:?}",
                    dropped_fields(format, &body, false)
                );
            }
            assert!(
                !dropped_fields(WireFormat::Anthropic, &body, false)
                    .iter()
                    .any(|f| f == "citations"),
                "anthropic carries it: {:?}",
                dropped_fields(WireFormat::Anthropic, &body, false)
            );
        }
    }

    #[test]
    fn unknown_nested_keys_signal_wave84() {
        // Wave 84 batch D: unknown extra keys on messages,
        // content parts, nested part objects, tool calls,
        // function_call, response_format, tool_choice, and
        // stream_options vanished silently toward every
        // native shape (only an enumerated handful was
        // signalled). A generic allowlist scan now names
        // each dropped key by its container path.
        let body = json!({
            "model": "m",
            "messages": [
                {"role": "user", "vendor_msg": 1, "content": [
                    {"type": "text", "text": "hi", "vendor_part": 1},
                    {"type": "image_url", "image_url": {
                        "url": "https://x.test/i.png", "vendor_img": 1}},
                    {"type": "file", "file": {
                        "filename": "d.pdf",
                        "file_data": "data:application/pdf;base64,AA==",
                        "vendor_file": 1}},
                    {"type": "input_audio", "input_audio": {
                        "data": "AA==", "format": "wav",
                        "vendor_audio": 1}}
                ]},
                {"role": "assistant", "content": "ok",
                 "tool_calls": [{"id": "c1", "type": "function",
                                 "vendor_call": 1,
                                 "function": {"name": "f",
                                              "arguments": "{}",
                                              "vendor_fn": 1}},
                                {"id": "c2", "type": "custom",
                                 "custom": {"name": "g", "input": "x",
                                            "vendor_custom": 1}}],
                 "function_call": {"name": "f", "arguments": "{}",
                                   "vendor_fc": 1}}
            ],
            "tools": [{"type": "function",
                       "function": {"name": "f", "parameters": {}}}],
            "tool_choice": {"type": "function", "vendor_choice": 1,
                            "function": {"name": "f",
                                         "vendor_choice_fn": 1}},
            "response_format": {"type": "json_schema",
                                "vendor_rf": 1,
                                "json_schema": {
                                    "name": "answer",
                                    "description": "d",
                                    "strict": true,
                                    "vendor_schema": 1,
                                    "schema": {"type": "object"}}},
            "stream_options": {"include_usage": true,
                               "vendor_stream": 1}
        });
        let expected = [
            "messages.content.file.vendor_file",
            "messages.content.image_url.vendor_img",
            "messages.content.input_audio.vendor_audio",
            "messages.content.vendor_part",
            "messages.function_call.vendor_fc",
            "messages.tool_calls.custom.vendor_custom",
            "messages.tool_calls.function.vendor_fn",
            "messages.tool_calls.vendor_call",
            "messages.vendor_msg",
            "response_format.json_schema.description",
            "response_format.json_schema.name",
            "response_format.json_schema.strict",
            "response_format.json_schema.vendor_schema",
            "response_format.vendor_rf",
            "stream_options.include_usage",
            "stream_options.vendor_stream",
        ];
        // Anthropic additionally drops the tool_choice
        // extras; the cap reserves the last slot for the
        // overflow sentinel once the list passes 16.
        let anthropic = dropped_fields(WireFormat::Anthropic, &body, false);
        assert_eq!(anthropic.len(), MAX_DROPPED_FIELDS, "{anthropic:?}");
        assert_eq!(anthropic[MAX_DROPPED_FIELDS - 1], "+more");
        for name in expected {
            assert!(
                anthropic.iter().any(|n| n == name) || name > "stream_options.include_usage",
                "{name} missing from {anthropic:?}"
            );
        }
        // Without the tool_choice/response_format extras
        // the full set fits and names every container.
        let mut smaller = body.clone();
        smaller.as_object_mut().unwrap().remove("tool_choice");
        smaller.as_object_mut().unwrap().remove("response_format");
        smaller.as_object_mut().unwrap().remove("stream_options");
        assert_eq!(
            dropped_fields(WireFormat::Anthropic, &smaller, false),
            [
                "messages.content.file.vendor_file",
                "messages.content.image_url.vendor_img",
                "messages.content.input_audio.vendor_audio",
                "messages.content.vendor_part",
                "messages.function_call.vendor_fc",
                "messages.tool_calls.custom.vendor_custom",
                "messages.tool_calls.function.vendor_fn",
                "messages.tool_calls.vendor_call",
                "messages.vendor_msg",
            ]
        );
        // tool_choice / response_format / stream_options
        // extras alone, exact per format (all native
        // converters rebuild these containers).
        let choice_body = json!({
            "model": "m",
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [{"type": "function",
                       "function": {"name": "f", "parameters": {}}}],
            "tool_choice": {"type": "allowed_tools",
                            "vendor_choice": 1,
                            "allowed_tools": {
                                "mode": "auto", "vendor_allowed": 1,
                                "tools": [{"type": "function",
                                           "vendor_entry": 1,
                                           "function": {
                                               "name": "f",
                                               "vendor_entry_fn": 1}}]}},
            "response_format": {"type": "json_schema",
                                "json_schema": {
                                    "name": "answer", "strict": true,
                                    "schema": {"type": "object"}}},
            "stream_options": {"include_obfuscation": true,
                               "vendor_stream": 1}
        });
        for format in [
            WireFormat::Anthropic,
            WireFormat::Gemini,
            WireFormat::Ollama,
        ] {
            assert_eq!(
                dropped_fields(format, &choice_body, false),
                [
                    "response_format.json_schema.name",
                    "response_format.json_schema.strict",
                    "stream_options.include_obfuscation",
                    "stream_options.vendor_stream",
                    "tool_choice.allowed_tools.tools.function.vendor_entry_fn",
                    "tool_choice.allowed_tools.tools.vendor_entry",
                    "tool_choice.allowed_tools.vendor_allowed",
                    "tool_choice.vendor_choice",
                ],
                "{format:?}"
            );
        }
        // OpenAI identity forwards all of it verbatim.
        assert!(dropped_fields(WireFormat::OpenAi, &body, false).is_empty());
        assert!(dropped_fields(WireFormat::OpenAi, &choice_body, false).is_empty());

        // Null / empty / router-internal spellings state
        // nothing to lose.
        let empty = json!({
            "model": "m",
            "messages": [{"role": "user", "vendor_msg": null,
                          "vendor_empty": "", "vendor_list": [],
                          "vendor_obj": {}, "_vibe_vendor": 1,
                          "content": [{"type": "text", "text": "hi",
                                       "vendor_part": null}]}],
            "stream_options": {}
        });
        for format in [
            WireFormat::Anthropic,
            WireFormat::Gemini,
            WireFormat::Ollama,
        ] {
            assert!(
                dropped_fields(format, &empty, false).is_empty(),
                "{format:?}"
            );
        }
        // An unsignalable nested name marks omission.
        let unsignalable = json!({
            "model": "m",
            "messages": [{"role": "user", "bad extra": 1,
                          "content": "hi"}]
        });
        assert_eq!(
            dropped_fields(WireFormat::Gemini, &unsignalable, false),
            ["+more"]
        );
        // A custom tool definition's nested extras name
        // their container too.
        let custom_tool = json!({
            "model": "m",
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [{"type": "custom",
                       "custom": {"name": "g", "description": "d",
                                  "vendor_custom": 1,
                                  "format": {"type": "grammar",
                                             "syntax": "lark",
                                             "definition": "start: \"x\"",
                                             "vendor_format": 1}}}]
        });
        assert_eq!(
            dropped_fields(WireFormat::Gemini, &custom_tool, false),
            [
                "tools.custom",
                "tools.custom.format.vendor_format",
                "tools.custom.vendor_custom"
            ]
        );
    }

    #[test]
    fn known_nested_keys_signal_nothing_where_carried_wave84() {
        // Conformance: every key a native converter reads
        // (and carries) produces no signal toward that
        // format; the same body plus one unknown key
        // signals exactly that key.
        let anthropic_body = json!({
            "model": "m",
            "messages": [
                {"role": "system", "content": [
                    {"type": "text", "text": "sys",
                     "cache_control": {"type": "ephemeral"}}]},
                {"role": "user", "content": [
                    {"type": "text", "text": "hi",
                     "citations": [{"type": "char_location"}],
                     "cache_control": {"type": "ephemeral"}},
                    {"type": "image_url",
                     "image_url": {"url": "https://x.test/i.png"},
                     "cache_control": {"type": "ephemeral"}},
                    {"type": "file",
                     "file": {"filename": "d.pdf",
                              "file_data": "data:application/pdf;base64,AA=="},
                     "citations": {"enabled": true},
                     "cache_control": {"type": "ephemeral"}}]},
                {"role": "assistant", "content": "ok",
                 "reasoning_content": "thought",
                 "reasoning_signature": "sig",
                 "refusal": "no",
                 "tool_calls": [{"id": "c1", "type": "function",
                                 "cache_control": {"type": "ephemeral"},
                                 "function": {"name": "f",
                                              "arguments": "{}"}}]},
                {"role": "tool", "tool_call_id": "c1",
                 "is_error": true, "content": "done",
                 "cache_control": {"type": "ephemeral"}},
                {"role": "function", "name": "f", "content": "done"}
            ],
            "tools": [{"type": "function",
                       "cache_control": {"type": "ephemeral"},
                       "function": {"name": "f", "description": "d",
                                    "parameters": {}, "strict": true}}],
            "tool_choice": {"type": "function",
                            "function": {"name": "f"}},
            "response_format": {"type": "json_schema",
                                "json_schema": {
                                    "schema": {"type": "object"}}}
        });
        assert!(
            dropped_fields(WireFormat::Anthropic, &anthropic_body, false).is_empty(),
            "{:?}",
            dropped_fields(WireFormat::Anthropic, &anthropic_body, false)
        );

        let gemini_body = json!({
            "model": "m",
            "messages": [
                {"role": "user", "content": [
                    {"type": "text", "text": "hi"},
                    {"type": "input_audio",
                     "input_audio": {"data": "AA==", "format": "wav"}},
                    {"type": "file",
                     "file": {"file_data": "data:application/pdf;base64,AA=="}}]},
                {"role": "assistant", "content": "ok",
                 "reasoning_content": "thought",
                 "extra_content": {"google": {
                     "thought_signature": "sig"}},
                 "refusal": "no",
                 "tool_calls": [{"id": "c1", "type": "function",
                                 "extra_content": {"google": {
                                     "thought_signature": "sig2"}},
                                 "function": {"name": "f",
                                              "arguments": "{}"}}]},
                {"role": "tool", "tool_call_id": "c1",
                 "is_error": true, "content": "done"}
            ],
            "tools": [{"type": "function",
                       "function": {"name": "f", "description": "d",
                                    "parameters": {}}}],
            "tool_choice": {"type": "function",
                            "function": {"name": "f"}},
            "response_format": {"type": "json_schema",
                                "json_schema": {
                                    "schema": {"type": "object"}}}
        });
        assert!(
            dropped_fields(WireFormat::Gemini, &gemini_body, false).is_empty(),
            "{:?}",
            dropped_fields(WireFormat::Gemini, &gemini_body, false)
        );

        let ollama_body = json!({
            "model": "m",
            "messages": [
                {"role": "user", "content": [
                    {"type": "text", "text": "hi"},
                    {"type": "image_url",
                     "image_url": {"url": "data:image/png;base64,AA=="}}]},
                {"role": "assistant", "content": "ok",
                 "reasoning_content": "thought",
                 "tool_calls": [{"id": "c1", "type": "function",
                                 "function": {"name": "f",
                                              "arguments": "{}"}}]},
                {"role": "tool", "tool_call_id": "c1", "name": "f",
                 "is_error": true, "content": "done"}
            ],
            "tools": [{"type": "function",
                       "function": {"name": "f", "description": "d",
                                    "parameters": {}}}],
            "tool_choice": "auto",
            "response_format": {"type": "json_schema",
                                "json_schema": {
                                    "schema": {"type": "object"}}}
        });
        assert!(
            dropped_fields(WireFormat::Ollama, &ollama_body, false).is_empty(),
            "{:?}",
            dropped_fields(WireFormat::Ollama, &ollama_body, false)
        );

        // One unknown key on a known body signals alone.
        for (format, mut body) in [
            (WireFormat::Anthropic, anthropic_body),
            (WireFormat::Gemini, gemini_body),
            (WireFormat::Ollama, ollama_body),
        ] {
            body["messages"][0]["vendor_msg"] = json!(1);
            assert_eq!(
                dropped_fields(format, &body, false),
                ["messages.vendor_msg"],
                "{format:?}"
            );
        }
    }

    #[test]
    fn format_specific_nested_losses_and_verbatim_exemption_wave84() {
        // Known keys only some native shapes carry:
        // message refusal / reasoning_signature toward
        // Ollama, extra_content toward Anthropic/Ollama,
        // a file filename toward Gemini, and a
        // tool_choice disable_parallel_tool_use toward
        // every native shape (the canonical spelling is
        // top-level parallel_tool_calls).
        let body = json!({
            "model": "m",
            "messages": [
                {"role": "user", "content": [
                    {"type": "file", "file": {
                        "filename": "d.pdf",
                        "file_data": "data:application/pdf;base64,AA=="}}]},
                {"role": "assistant", "content": "ok",
                 "refusal": "no", "reasoning_signature": "sig",
                 "extra_content": {"google": {
                     "thought_signature": "sig"}}}
            ],
            "tools": [{"type": "function",
                       "function": {"name": "f", "parameters": {}}}],
            "tool_choice": {"type": "auto",
                            "disable_parallel_tool_use": true}
        });
        assert_eq!(
            dropped_fields(WireFormat::Anthropic, &body, false),
            [
                "messages.extra_content",
                "tool_choice.disable_parallel_tool_use"
            ]
        );
        assert_eq!(
            dropped_fields(WireFormat::Gemini, &body, false),
            [
                "messages.content.file.filename",
                "tool_choice.disable_parallel_tool_use"
            ]
        );
        assert_eq!(
            dropped_fields(WireFormat::Ollama, &body, false),
            [
                "messages.extra_content",
                "messages.reasoning_signature",
                "messages.refusal",
                "tool_choice.disable_parallel_tool_use"
            ]
        );
        // disable_parallel_tool_use: false is a no-op.
        let mut noop = body.clone();
        noop["tool_choice"]["disable_parallel_tool_use"] = json!(false);
        assert!(
            !dropped_fields(WireFormat::Anthropic, &noop, false)
                .iter()
                .any(|n| n.contains("disable_parallel")),
            "{:?}",
            dropped_fields(WireFormat::Anthropic, &noop, false)
        );

        // Verbatim preservation carries the whole turn to
        // an Anthropic upstream: no signal there, signal
        // toward shapes that rebuild from canonical form.
        let preserved = json!({
            "model": "m",
            "_vibe_system_blocks": [{"type": "text", "text": "sys",
                                    "vendor_sys": 1}],
            "_vibe_output_config": {"format": {
                "type": "json_schema", "schema": {"type": "object"}}},
            "messages": [
                {"role": "system", "vendor_msg": 1, "content": [
                    {"type": "text", "text": "sys",
                     "vendor_part": 1}]},
                {"role": "user", "vendor_msg": 1,
                 "_vibe_turn": 0,
                 "_vibe_anthropic_blocks": [
                     {"type": "text", "text": "hi",
                      "vendor_part": 1}],
                 "_vibe_anthropic_role": "user",
                 "content": [{"type": "text", "text": "hi",
                              "vendor_part": 1}]}
            ],
            "response_format": {"type": "json_schema",
                                "json_schema": {
                                    "name": "answer",
                                    "schema": {"type": "object"}}}
        });
        assert!(
            dropped_fields(WireFormat::Anthropic, &preserved, false).is_empty(),
            "{:?}",
            dropped_fields(WireFormat::Anthropic, &preserved, false)
        );
        assert_eq!(
            dropped_fields(WireFormat::Gemini, &preserved, false),
            [
                "messages.content.vendor_part",
                "messages.vendor_msg",
                "response_format.json_schema.name"
            ]
        );
    }

    #[test]
    fn beta_markers_signal_toward_non_carrying_format_wave87() {
        // Wave 87 batch A: the cache-hit recomputation
        // reads the beta markers on the current body; a
        // marker the serving format carries is no drop.
        let body = json!({
            "model": "m", "messages": [],
            "_vibe_anthropic_beta": "flag-a-2025-01-01",
            "_vibe_anthropic_version": "2023-06-01",
            "_vibe_openai_beta": "assistants=v2",
        });
        // Wave 89 batch A: `anthropic-version` mirrors
        // the beta rule on every format.
        assert_eq!(
            dropped_fields(WireFormat::OpenAi, &body, false),
            ["anthropic-beta", "anthropic-version"]
        );
        assert_eq!(
            dropped_fields(WireFormat::Anthropic, &body, false),
            ["openai-beta"]
        );
        assert_eq!(
            dropped_fields(WireFormat::Gemini, &body, false),
            ["anthropic-beta", "anthropic-version", "openai-beta"]
        );
        assert_eq!(
            dropped_fields(WireFormat::Ollama, &body, false),
            ["anthropic-beta", "anthropic-version", "openai-beta"]
        );
    }
}
