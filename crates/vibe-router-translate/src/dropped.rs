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
//! Scope, deliberately: top-level fields only. Nested drops
//! (a tool's `strict` toward Ollama, unsigned reasoning toward
//! Gemini, …) are not enumerated here. Fields that fail loudly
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

/// Top-level canonical-body fields conversion toward `format`
/// drops silently, sorted, deduplicated, capped at
/// [`MAX_DROPPED_FIELDS`] signalable names. `canonical` is the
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
    let mut dropped: Vec<String> = Vec::new();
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
        if is_dropped && signalable(name) {
            dropped.push(name.clone());
        }
    }
    dropped.sort();
    dropped.dedup();
    dropped.truncate(MAX_DROPPED_FIELDS);
    dropped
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
    fn names_are_sanitized_and_capped() {
        let mut body = json!({"model": "m", "messages": []});
        for i in 0..30 {
            body[format!("ext_{i:02}")] = json!(i);
        }
        body["bad name with spaces"] = json!(1);
        body["x".repeat(100)] = json!(1);
        let dropped = dropped_fields(WireFormat::Gemini, &body, false);
        assert_eq!(dropped.len(), MAX_DROPPED_FIELDS);
        assert!(dropped.iter().all(|n| signalable(n)));
        assert_eq!(dropped[0], "ext_00");
    }
}
