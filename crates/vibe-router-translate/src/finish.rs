//! Tool-call finish-reason normalization (wave 57 batch B).
//!
//! Free OpenAI-compatible providers stream (or return) complete
//! tool calls but end `finish_reason: "stop"`. Clients key tool
//! execution on the terminal label, so the call is dropped and
//! the agent stalls. The normalizers here promote ONLY the
//! terminal label — `stop` becomes `tool_calls` on a choice
//! carrying at least one complete tool call (id and name both
//! seen), or a legacy `function_call` with a name. Nothing is
//! invented or repaired: a nameless/id-less call, malformed
//! arguments, and every other finish (`length`,
//! `content_filter`, `error`, …) pass through exactly as sent,
//! so a truncated call never becomes callable by relabelling.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};

use serde_json::Value;

/// Bounds on tracked stream state. Real completions carry a
/// handful of choices and parallel calls in the dozens; past
/// these caps new identities stop being tracked (promotion may
/// miss, state never grows with a hostile stream).
const MAX_TRACKED_CHOICES: usize = 128;
const MAX_TRACKED_CALLS_PER_CHOICE: usize = 1024;

/// Choice-level marker a format translator sets when the
/// upstream's stated terminal label is outside its promotion
/// allowlist and mapped to `stop` (wave 59 audit): without
/// it this generic pass re-promoted exactly the labels the
/// wave-58 allowlists refused (Gemini `OTHER`, Ollama
/// `load`, an unknown Anthropic stop reason), making a
/// blocked/failed turn callable downstream. The normalizers
/// strip it, so it never reaches a client or the cache; a
/// forged marker only suppresses relabelling, never widens
/// anything.
pub(crate) const FINISH_LOCKED_MARKER: &str = "_vibe_finish_locked";

/// A string field of `value` carrying non-whitespace
/// (wave 58 audit: a whitespace-only id/name is not a
/// complete identity — it promoted a call no client could
/// execute or correlate).
fn nonempty_str<'a>(value: &'a Value, field: &str) -> Option<&'a str> {
    value
        .get(field)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
}

/// The callable name of one tool-call entry: `function.name`,
/// or `custom.name` for custom tool calls.
fn call_name(call: &Value) -> Option<&str> {
    call.get("function")
        .and_then(|f| nonempty_str(f, "name"))
        .or_else(|| call.get("custom").and_then(|c| nonempty_str(c, "name")))
}

/// True when a complete (non-streaming) message carries a
/// complete tool call: a `tool_calls` entry with id and name,
/// or a legacy `function_call` with a name (the legacy shape
/// has no id; translators synthesize one, as before).
fn message_has_complete_tool_call(message: &Value) -> bool {
    if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
        if calls
            .iter()
            .any(|call| nonempty_str(call, "id").is_some() && call_name(call).is_some())
        {
            return true;
        }
    }
    message
        .get("function_call")
        .is_some_and(|call| nonempty_str(call, "name").is_some())
}

/// Normalize a complete OpenAI-shaped response body in place,
/// per choice. Returns true when any choice was promoted
/// (`stop` → `tool_calls`), so the caller can signal it
/// (response header) and cache the normalized body.
pub fn normalize_tool_finish_reason(body: &mut Value) -> bool {
    let Some(choices) = body.get_mut("choices").and_then(Value::as_array_mut) else {
        return false;
    };
    let mut promoted = false;
    for choice in choices {
        let locked = choice
            .as_object_mut()
            .is_some_and(|obj| obj.remove(FINISH_LOCKED_MARKER).is_some());
        if locked || choice.get("finish_reason").and_then(Value::as_str) != Some("stop") {
            continue;
        }
        let complete = choice
            .get("message")
            .is_some_and(message_has_complete_tool_call);
        if complete {
            choice["finish_reason"] = Value::String("tool_calls".to_string());
            promoted = true;
        }
    }
    promoted
}

/// Per-choice identity assembly for one streamed completion.
#[derive(Debug, Default)]
struct ChoiceState {
    /// A complete call (or named legacy call) has been seen.
    complete: bool,
    /// Partial identities by call key: `(id_seen, name_seen)`.
    /// The key is a hash of the explicit `index`, else of the
    /// `id`, so identity fragments split across chunks (id in
    /// one, name in the next, same index) still assemble.
    partial: HashMap<u64, (bool, bool)>,
}

impl ChoiceState {
    fn note_call(&mut self, call: &Value) {
        if self.complete {
            return;
        }
        let id = nonempty_str(call, "id");
        let name = call_name(call);
        if id.is_some() && name.is_some() {
            self.complete = true;
            self.partial.clear();
            return;
        }
        if id.is_none() && name.is_none() {
            return;
        }
        // Key by explicit index when present (fragments of one
        // call share it), else by id, else by name alone (a
        // name-only fragment can still complete if a later
        // fragment repeats the name beside an id... it keys
        // differently then, and that fragment completes on its
        // own; nothing is linked by guessing).
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        if let Some(index) = call.get("index").and_then(Value::as_u64) {
            (0u8, index).hash(&mut hasher);
        } else if let Some(id) = id {
            (1u8, id).hash(&mut hasher);
        } else if let Some(name) = name {
            (2u8, name).hash(&mut hasher);
        }
        let key = hasher.finish();
        if !self.partial.contains_key(&key) && self.partial.len() >= MAX_TRACKED_CALLS_PER_CHOICE {
            return;
        }
        let entry = self.partial.entry(key).or_insert((false, false));
        entry.0 |= id.is_some();
        entry.1 |= name.is_some();
        if entry.0 && entry.1 {
            self.complete = true;
            self.partial.clear();
        }
    }

    fn note_message(&mut self, message: &Value) {
        if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
            for call in calls {
                self.note_call(call);
            }
        }
        if message
            .get("function_call")
            .is_some_and(|call| nonempty_str(call, "name").is_some())
        {
            self.complete = true;
            self.partial.clear();
        }
    }
}

/// Stateful streaming normalizer: feed each canonical chunk
/// (parsed) in order; a terminal `stop` on a choice that
/// streamed a complete tool call is rewritten to `tool_calls`
/// in place. Returns true when this chunk was promoted.
#[derive(Debug, Default)]
pub struct ToolFinishStreamNormalizer {
    choices: HashMap<u64, ChoiceState>,
}

impl ToolFinishStreamNormalizer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn observe_chunk(&mut self, chunk: &mut Value) -> bool {
        let Some(choices) = chunk.get_mut("choices").and_then(Value::as_array_mut) else {
            return false;
        };
        let mut promoted = false;
        for (position, choice) in choices.iter_mut().enumerate() {
            // Translator-locked terminal label (wave 59
            // audit): strip the marker and never promote.
            if choice
                .as_object_mut()
                .is_some_and(|obj| obj.remove(FINISH_LOCKED_MARKER).is_some())
            {
                continue;
            }
            // Choice identity: explicit `index`, else position.
            // The tag keeps an explicit index 0 distinct from a
            // positional 0 in a mixed stream.
            let key = match choice.get("index").and_then(Value::as_u64) {
                Some(index) => index.wrapping_mul(2).wrapping_add(1),
                None => (position as u64).wrapping_mul(2),
            };
            if !self.choices.contains_key(&key) && self.choices.len() >= MAX_TRACKED_CHOICES {
                // Untracked choice: only a call completed inside
                // this very chunk can promote it.
                let complete_in_chunk = ["delta", "message"].iter().any(|field| {
                    choice
                        .get(field)
                        .is_some_and(message_has_complete_tool_call)
                });
                if complete_in_chunk
                    && choice.get("finish_reason").and_then(Value::as_str) == Some("stop")
                {
                    choice["finish_reason"] = Value::String("tool_calls".to_string());
                    promoted = true;
                }
                continue;
            }
            let state = self.choices.entry(key).or_default();
            // Delta first, then the terminal label on the same
            // chunk: a call completed by the finish chunk
            // itself still promotes.
            for field in ["delta", "message"] {
                if let Some(message) = choice.get(field) {
                    state.note_message(message);
                }
            }
            if state.complete && choice.get("finish_reason").and_then(Value::as_str) == Some("stop")
            {
                choice["finish_reason"] = Value::String("tool_calls".to_string());
                promoted = true;
            }
        }
        promoted
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn response_promotion_is_per_choice_and_stop_only() {
        let mut body = json!({"choices": [
            {"index": 0, "message": {"tool_calls": [
                {"id": "c1", "function": {"name": "f", "arguments": "{}"}}]},
             "finish_reason": "stop"},
            {"index": 1, "message": {"content": "hi"},
             "finish_reason": "stop"},
            {"index": 2, "message": {"tool_calls": [
                {"id": "c2", "function": {"name": "g", "arguments": "{}"}}]},
             "finish_reason": "length"},
            {"index": 3, "message": {"function_call": {"name": "h"}},
             "finish_reason": "stop"},
            {"index": 4, "message": {"tool_calls": [
                {"function": {"name": "f"}}]},
             "finish_reason": "stop"},
            {"index": 5, "message": {"tool_calls": [
                {"id": "c3", "type": "custom", "custom": {"name": "patch"}}]},
             "finish_reason": "stop"},
            {"index": 6, "message": {"tool_calls": [
                {"id": "c4", "function": {"name": "f", "arguments": "{bad"}}]},
             "finish_reason": "error"},
            // Wave 58 audit: whitespace-only id/name is not
            // a complete identity.
            {"index": 7, "message": {"tool_calls": [
                {"id": "  ", "function": {"name": "f"}}]},
             "finish_reason": "stop"},
            {"index": 8, "message": {"tool_calls": [
                {"id": "c5", "function": {"name": " \t"}}]},
             "finish_reason": "stop"},
            {"index": 9, "message": {"function_call": {"name": "  "}},
             "finish_reason": "stop"}
        ]});
        assert!(normalize_tool_finish_reason(&mut body));
        let reasons: Vec<&str> = body["choices"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["finish_reason"].as_str().unwrap())
            .collect();
        assert_eq!(
            reasons,
            [
                "tool_calls",
                "stop",
                "length",
                "tool_calls",
                "stop",
                "tool_calls",
                "error",
                "stop",
                "stop",
                "stop"
            ]
        );
        // Idempotent: a second pass promotes nothing.
        assert!(!normalize_tool_finish_reason(&mut body));
        // No choices / no object: untouched, no panic.
        assert!(!normalize_tool_finish_reason(&mut json!({})));
        assert!(!normalize_tool_finish_reason(&mut json!("x")));
    }

    #[test]
    fn stream_identity_fragments_assemble_by_index() {
        let mut normalizer = ToolFinishStreamNormalizer::new();
        // Id first, name fragment next, arguments, then stop.
        for chunk in [
            json!({"choices": [{"index": 0, "delta": {"tool_calls": [
                {"index": 0, "id": "call_1", "function": {"arguments": ""}}]},
                "finish_reason": null}]}),
            json!({"choices": [{"index": 0, "delta": {"tool_calls": [
                {"index": 0, "function": {"name": "get_"}}]},
                "finish_reason": null}]}),
            json!({"choices": [{"index": 0, "delta": {"tool_calls": [
                {"index": 0, "function": {"name": "weather",
                                          "arguments": "{}"}}]},
                "finish_reason": null}]}),
        ] {
            let mut chunk = chunk;
            assert!(!normalizer.observe_chunk(&mut chunk));
        }
        let mut finish = json!({"choices": [{"index": 0, "delta": {},
                                             "finish_reason": "stop"}]});
        assert!(normalizer.observe_chunk(&mut finish));
        assert_eq!(finish["choices"][0]["finish_reason"], "tool_calls");
    }

    #[test]
    fn stream_legacy_and_same_chunk_completion_promote() {
        let mut normalizer = ToolFinishStreamNormalizer::new();
        let mut chunk = json!({"choices": [{"delta": {
            "function_call": {"name": "f", "arguments": "{}"}},
            "finish_reason": "stop"}]});
        assert!(normalizer.observe_chunk(&mut chunk));
        assert_eq!(chunk["choices"][0]["finish_reason"], "tool_calls");

        // Whitespace-only identity fragments never assemble
        // into a complete call (wave 58 audit).
        let mut normalizer = ToolFinishStreamNormalizer::new();
        let mut chunk = json!({"choices": [{"index": 0, "delta": {"tool_calls": [
            {"index": 0, "id": "  ", "function": {"name": " "}}]},
            "finish_reason": "stop"}]});
        assert!(!normalizer.observe_chunk(&mut chunk));
        assert_eq!(chunk["choices"][0]["finish_reason"], "stop");

        // A usage-only / error chunk is never rewritten.
        let mut usage = json!({"choices": [], "usage": {"prompt_tokens": 1}});
        assert!(!normalizer.observe_chunk(&mut usage));
        let mut error = json!({"error": {"message": "boom"}});
        assert!(!normalizer.observe_chunk(&mut error));
    }
}
