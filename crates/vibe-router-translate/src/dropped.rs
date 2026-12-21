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
                        .is_some_and(|v| !v.is_null())
                        || (part.get("type").and_then(Value::as_str) == Some("input_image")
                            && part.get("detail").is_some_and(|v| !v.is_null()))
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
            let has_reasoning = message
                .get("reasoning_content")
                .and_then(Value::as_str)
                .is_some_and(|text| !text.is_empty());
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
    // Citations (wave 83 batch D): Anthropic expresses a
    // text part's citations array and a document's
    // citations config; Gemini/Ollama have neither
    // spelling. A message-level citations field has no
    // native spelling anywhere.
    let citations_present = messages.iter().any(|message| {
        let message_level = message
            .get("citations")
            .is_some_and(|v| !v.is_null() && !v.as_array().is_some_and(|a| a.is_empty()));
        if message_level {
            return true;
        }
        if format == WireFormat::Anthropic {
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
                    match citations {
                        Some(Value::Array(items)) => !items.is_empty(),
                        Some(Value::Object(config)) => {
                            config.get("enabled").and_then(Value::as_bool) == Some(true)
                        }
                        Some(value) => !value.is_null(),
                        None => false,
                    }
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
                if value.is_null()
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
        if let Some(function) = tool.get("function").and_then(Value::as_object) {
            for (key, value) in function {
                if value.is_null()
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
    if format == WireFormat::OpenAi {
        // Identity forwards everything else verbatim; only
        // the router-owned fields strip (see module doc).
        let mut dropped: Vec<String> = ["prompt_cache_key", "safety_identifier"]
            .iter()
            .filter(|name| obj.get(**name).is_some_and(|v| !v.is_null()))
            .map(|name| (*name).to_string())
            .collect();
        dropped.sort();
        return dropped;
    }
    let (mut dropped, mut omitted) = nested_dropped(format, canonical);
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
            ["custom_ext", "store", "stream_options"]
        );
        // Gemini/Ollama have no `user` spelling.
        assert_eq!(
            dropped_fields(WireFormat::Gemini, &body, false),
            ["custom_ext", "store", "stream_options", "user"]
        );
        assert_eq!(
            dropped_fields(WireFormat::Ollama, &body, false),
            ["custom_ext", "store", "stream_options", "user"]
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
            WireFormat::Ollama,
            WireFormat::OpenAi,
        ] {
            assert!(
                dropped_fields(format, &clean, false).is_empty(),
                "{format:?}"
            );
        }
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
        for format in [WireFormat::Anthropic, WireFormat::Gemini] {
            assert!(
                dropped_fields(format, &clean, false).is_empty(),
                "{format:?}"
            );
        }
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
}
