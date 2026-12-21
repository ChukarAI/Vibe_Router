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
//! `content_filter`, `error`, …) keep their meaning, so a
//! truncated call never becomes callable by relabelling.
//! Wave 74 audit: padded canonical labels (`" length "`) are
//! trimmed on egress — every judging consumer already trims,
//! so the untrimmed spelling only disagreed with them — and
//! a blank label beside a complete call in a complete body
//! promotes like `stop` (blank is absent, the wave-73 rule),
//! while blank without a call stays blank: no stop is
//! invented. In a stream blank is non-terminal (wave 80
//! audit): providers state `finish_reason: ""` on
//! tool-call delta chunks before the argument fragments
//! arrive, so only an actual terminal `stop` promotes.

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};

use serde_json::Value;
use vibe_router_core::FinishLockedChoice;

/// Bounds on tracked stream state. Real completions carry a
/// handful of choices and parallel calls in the dozens; past
/// these caps new identities stop being tracked (promotion may
/// miss, state never grows with a hostile stream).
const MAX_TRACKED_CHOICES: usize = 128;
const MAX_TRACKED_CALLS_PER_CHOICE: usize = 1024;
/// Cap on recorded finish-lock identities per stream: past
/// it a marker still suppresses its own chunk, but the
/// identity stops being retained (state never grows with a
/// hostile stream of distinct locked indices).
const MAX_TRACKED_LOCKED_CHOICES: usize = 4096;

/// Choice-level marker a format translator sets when the
/// upstream's stated terminal label is outside its promotion
/// allowlist and mapped to `stop` (wave 59 audit): without
/// it this generic pass re-promoted exactly the labels the
/// wave-58 allowlists refused (Gemini `OTHER`, Ollama
/// `load`, an unknown Anthropic stop reason), making a
/// blocked/failed turn callable downstream. Wave 60 audit:
/// stripping it in the normalizer lost the lock before the
/// Anthropic/Responses egress converters (which re-promoted
/// on tool presence) and before the cache (whose hit/replay
/// re-promoted). So the report form of the normalizer keeps
/// it for the converters to honor, the cache carries the
/// locked choice identities as entry metadata (never in the
/// stored body/frames) and reapplies it on hit/replay, and
/// every client-bound OpenAI body/frame has it stripped. A
/// forged marker only suppresses relabelling, never widens
/// anything.
pub(crate) const FINISH_LOCKED_MARKER: &str = "_vibe_finish_locked";

/// True when one canonical choice carries the finish lock.
pub(crate) fn choice_finish_locked(choice: &Value) -> bool {
    choice.get(FINISH_LOCKED_MARKER).is_some()
}

/// Remove the finish lock from every choice of a canonical
/// body/chunk: the client-bound OpenAI spelling. Returns
/// the locked choices removed, as body positions, in order.
pub fn strip_finish_locked_markers(body: &mut Value) -> Vec<FinishLockedChoice> {
    let mut locked = Vec::new();
    if let Some(choices) = body.get_mut("choices").and_then(Value::as_array_mut) {
        for (position, choice) in choices.iter_mut().enumerate() {
            if choice
                .as_object_mut()
                .is_some_and(|obj| obj.remove(FINISH_LOCKED_MARKER).is_some())
            {
                locked.push(FinishLockedChoice::BodyPosition(position));
            }
        }
    }
    locked
}

/// The stream identity of one choice: its explicit `index`
/// when stated, else its array position in the chunk. The
/// tag keeps an explicit index 0 distinct from a positional
/// 0 in a mixed stream (wave 61 audit: the lock keyed by
/// position alone, so interleaved choices at position 0
/// suppressed/promoted each other).
fn choice_identity(choice: &Value, position: usize) -> (bool, u64) {
    match choice.get("index").and_then(Value::as_u64) {
        Some(index) => (true, index),
        None => (false, position as u64),
    }
}

/// Reapply finish locks to the given choices (the
/// cache-entry metadata form) so a hit normalizes and
/// converts exactly like the live answer did. Body
/// positions match by position; stream identities match
/// the choice stating that identity.
pub fn apply_finish_locked_markers(body: &mut Value, locked_choices: &[FinishLockedChoice]) {
    if let Some(choices) = body.get_mut("choices").and_then(Value::as_array_mut) {
        for (position, choice) in choices.iter_mut().enumerate() {
            let identity = choice_identity(choice, position);
            let locked = locked_choices.iter().any(|locked| match locked {
                FinishLockedChoice::BodyPosition(locked_position) => *locked_position == position,
                FinishLockedChoice::StreamChoice {
                    explicit_index,
                    value,
                } => (*explicit_index, *value) == identity,
            });
            if locked {
                if let Some(obj) = choice.as_object_mut() {
                    obj.insert(FINISH_LOCKED_MARKER.to_string(), Value::Bool(true));
                }
            }
        }
    }
}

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

/// One choice's finish label as the egress surfaces may
/// state it: the trimmed canonical label when the stated
/// label trims to one (`stop`, `length`, `tool_calls`,
/// `content_filter`, `error`, `function_call`), and
/// whether the stated label was blank (`""` / whitespace
/// only — absent, wave-73 rule). Unknown labels are
/// neither: they pass through exactly as sent.
fn finish_label_state(choice: &Value) -> (Option<&'static str>, bool) {
    let Some(raw) = choice.get("finish_reason").and_then(Value::as_str) else {
        return (None, false);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (None, true);
    }
    let canonical = match trimmed {
        "stop" => Some("stop"),
        "length" => Some("length"),
        "tool_calls" => Some("tool_calls"),
        "content_filter" => Some("content_filter"),
        "error" => Some("error"),
        "function_call" => Some("function_call"),
        _ => None,
    };
    (canonical, false)
}

/// Rewrite a padded canonical label to its trimmed
/// spelling in place (wave 74 audit). Promotion is the
/// caller's decision; this never changes the label's
/// meaning and never touches blank or unknown labels.
fn trim_canonical_finish(choice: &mut Value, canonical: Option<&str>) {
    if let Some(canonical) = canonical {
        if choice.get("finish_reason").and_then(Value::as_str) != Some(canonical) {
            choice["finish_reason"] = Value::String(canonical.to_string());
        }
    }
}

/// Outcome of one normalization pass: whether any choice
/// was promoted, and the identities of the finish-locked
/// choices (cache-entry metadata; the markers themselves
/// stay on the body for the egress converters to honor
/// until the caller strips them client-bound).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FinishNormalization {
    pub promoted: bool,
    pub locked_choices: Vec<FinishLockedChoice>,
}

/// Normalize a complete OpenAI-shaped response body in place,
/// per choice, reporting promotions and locked choices.
/// Locked choices keep their marker (wave 60 audit): the
/// Anthropic/Responses converters honor it (`end_turn` /
/// `incomplete`), and the caller strips it before an
/// OpenAI client or the cache body sees the answer,
/// carrying `locked_choices` as cache-entry metadata.
pub fn normalize_tool_finish_reason_report(body: &mut Value) -> FinishNormalization {
    let mut report = FinishNormalization::default();
    let Some(choices) = body.get_mut("choices").and_then(Value::as_array_mut) else {
        return report;
    };
    for (position, choice) in choices.iter_mut().enumerate() {
        let (canonical, blank) = finish_label_state(choice);
        if choice_finish_locked(choice) {
            report
                .locked_choices
                .push(FinishLockedChoice::BodyPosition(position));
            // Trimming a locked label changes no meaning
            // and never promotes it.
            trim_canonical_finish(choice, canonical);
            continue;
        }
        // Trimmed (wave 73 audit): a padded `" stop "` is
        // the stop it states; exact-matching left a
        // complete call unpromoted for OpenAI clients.
        // Blank beside a complete call promotes the same
        // way (wave 74 audit: blank is absent); blank
        // without one stays blank, and every other
        // canonical label is trimmed, not relabelled.
        let complete = choice
            .get("message")
            .is_some_and(message_has_complete_tool_call);
        if complete && (canonical == Some("stop") || blank) {
            choice["finish_reason"] = Value::String("tool_calls".to_string());
            report.promoted = true;
        } else {
            trim_canonical_finish(choice, canonical);
        }
    }
    report
}

/// Normalize and strip every finish lock: the OpenAI-bound
/// form. Returns true when any choice was promoted
/// (`stop` → `tool_calls`), so the caller can signal it
/// (response header).
pub fn normalize_tool_finish_reason(body: &mut Value) -> bool {
    let report = normalize_tool_finish_reason_report(body);
    strip_finish_locked_markers(body);
    report.promoted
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
/// Finish-locked choices never promote; the marker is
/// stripped from the chunk (client/recording-bound) and
/// the locked choice identity recorded for cache-entry
/// metadata (wave 60 audit; identity-keyed wave 61 — a
/// position-keyed lock crossed interleaved choices). A
/// replay seeds the recorded identities with
/// [`Self::with_locked_choices`], so the recorded frames —
/// which carry no marker — replay locked.
#[derive(Debug, Default)]
pub struct ToolFinishStreamNormalizer {
    choices: HashMap<(bool, u64), ChoiceState>,
    locked_choices: Vec<FinishLockedChoice>,
    locked_identities: HashSet<(bool, u64)>,
}

impl ToolFinishStreamNormalizer {
    pub fn new() -> Self {
        Self::default()
    }

    /// A replay normalizer pre-locked at the choice
    /// identities a stream-cache entry recorded.
    pub fn with_locked_choices(locked_choices: &[FinishLockedChoice]) -> Self {
        let locked_identities = locked_choices
            .iter()
            .map(|locked| match locked {
                FinishLockedChoice::BodyPosition(position) => (false, *position as u64),
                FinishLockedChoice::StreamChoice {
                    explicit_index,
                    value,
                } => (*explicit_index, *value),
            })
            .collect();
        Self {
            choices: HashMap::new(),
            locked_choices: locked_choices.to_vec(),
            locked_identities,
        }
    }

    /// Locked choice identities seen (or seeded), in order:
    /// the stream-cache entry metadata for this stream.
    pub fn locked_choices(&self) -> &[FinishLockedChoice] {
        &self.locked_choices
    }

    pub fn observe_chunk(&mut self, chunk: &mut Value) -> bool {
        let Some(choices) = chunk.get_mut("choices").and_then(Value::as_array_mut) else {
            return false;
        };
        let mut promoted = false;
        for (position, choice) in choices.iter_mut().enumerate() {
            // Choice identity: explicit `index`, else
            // position, tagged so the two never alias (and
            // never wrap into each other at huge indices).
            let key = choice_identity(choice, position);
            // Translator-locked terminal label (wave 59
            // audit), or a replay-seeded lock (wave 60):
            // strip the marker, record the identity for
            // cache-entry metadata, and never promote. The
            // lock follows the choice identity, not the
            // array position it happens to sit at in this
            // chunk (wave 61 audit: interleaved choices).
            let marked = choice
                .as_object_mut()
                .is_some_and(|obj| obj.remove(FINISH_LOCKED_MARKER).is_some());
            if marked || self.locked_identities.contains(&key) {
                if self.locked_identities.len() < MAX_TRACKED_LOCKED_CHOICES
                    && self.locked_identities.insert(key)
                {
                    self.locked_choices.push(FinishLockedChoice::StreamChoice {
                        explicit_index: key.0,
                        value: key.1,
                    });
                }
                // Trim only: a locked label never promotes,
                // blank included.
                let (canonical, _) = finish_label_state(choice);
                trim_canonical_finish(choice, canonical);
                continue;
            }
            if !self.choices.contains_key(&key) && self.choices.len() >= MAX_TRACKED_CHOICES {
                // Untracked choice: only a call completed inside
                // this very chunk can promote it.
                let complete_in_chunk = ["delta", "message"].iter().any(|field| {
                    choice
                        .get(field)
                        .is_some_and(message_has_complete_tool_call)
                });
                let (canonical, _) = finish_label_state(choice);
                if complete_in_chunk && canonical == Some("stop") {
                    choice["finish_reason"] = Value::String("tool_calls".to_string());
                    promoted = true;
                } else {
                    trim_canonical_finish(choice, canonical);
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
            // Blank is absent/non-terminal in a stream
            // (wave 80 audit): only a stated terminal
            // `stop` promotes, never a blank delta label.
            let (canonical, _) = finish_label_state(choice);
            if state.complete && canonical == Some("stop") {
                choice["finish_reason"] = Value::String("tool_calls".to_string());
                promoted = true;
            } else {
                trim_canonical_finish(choice, canonical);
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
    fn padded_stop_promotes_beside_complete_call() {
        // Wave 73 audit: wave 72 trimmed padded labels at
        // the judging consumers, but the promoter exact-
        // matched `stop`, so a padded `" stop "` beside a
        // complete call reached OpenAI clients unpromoted
        // (and untrimmed) and the call was dropped.
        let mut body = json!({"choices": [{"message": {"tool_calls": [
            {"id": "c1", "function": {"name": "f", "arguments": "{}"}}]},
            "finish_reason": " stop "}]});
        assert!(normalize_tool_finish_reason(&mut body));
        assert_eq!(body["choices"][0]["finish_reason"], "tool_calls");
        let mut normalizer = ToolFinishStreamNormalizer::new();
        let mut call = json!({"choices": [{"index": 0, "delta": {"tool_calls": [
            {"index": 0, "id": "c1", "function": {"name": "f", "arguments": "{}"}}]},
            "finish_reason": null}]});
        assert!(!normalizer.observe_chunk(&mut call));
        let mut fin = json!({"choices": [{"index": 0, "delta": {},
            "finish_reason": " stop "}]});
        assert!(normalizer.observe_chunk(&mut fin));
        assert_eq!(fin["choices"][0]["finish_reason"], "tool_calls");
    }

    #[test]
    fn padded_canonical_labels_trim_blank_promotes_in_body_only() {
        // Wave 74 audit: the promoter rewrote only on
        // promotion, so padded canonical labels reached
        // OpenAI clients untrimmed while every judging
        // consumer trimmed them. Blank beside a complete
        // call is absent (wave-73 rule) and promotes like
        // stop; blank without a call stays blank — no
        // invented stop.
        let mut body = json!({"choices": [
            {"index": 0, "message": {"content": "hi"}, "finish_reason": " stop "},
            {"index": 1, "message": {"tool_calls": [
                {"id": "c1", "function": {"name": "f", "arguments": "{}"}}]},
             "finish_reason": " length "},
            {"index": 2, "message": {"tool_calls": [
                {"id": "c2", "function": {"name": "g", "arguments": "{}"}}]},
             "finish_reason": "  "},
            {"index": 3, "message": {"content": "hi"}, "finish_reason": "  "},
            {"index": 4, "message": {"content": "hi"}, "finish_reason": ""},
            {"index": 5, "message": {"content": "hi"}, "finish_reason": " tool_calls "},
            {"index": 6, "message": {"content": "hi"}, "finish_reason": " content_filter "},
            {"index": 7, "message": {"content": "hi"}, "finish_reason": " error "}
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
                "stop",
                "length",
                "tool_calls",
                "  ",
                "",
                "tool_calls",
                "content_filter",
                "error"
            ]
        );

        // Streaming: padded labels trim, but a blank
        // label is non-terminal and never promotes
        // (wave 80 audit), even beside a complete call.
        let mut normalizer = ToolFinishStreamNormalizer::new();
        let mut call = json!({"choices": [{"index": 0, "delta": {"tool_calls": [
            {"index": 0, "id": "c1", "function": {"name": "f", "arguments": "{}"}}]},
            "finish_reason": null}]});
        assert!(!normalizer.observe_chunk(&mut call));
        let mut fin = json!({"choices": [
            {"index": 0, "delta": {}, "finish_reason": " "},
            {"index": 1, "delta": {}, "finish_reason": " length "},
            {"index": 2, "delta": {}, "finish_reason": " stop "}
        ]});
        assert!(!normalizer.observe_chunk(&mut fin));
        assert_eq!(fin["choices"][0]["finish_reason"], " ");
        assert_eq!(fin["choices"][1]["finish_reason"], "length");
        assert_eq!(fin["choices"][2]["finish_reason"], "stop");
        // Blank without a call in the stream stays blank.
        let mut blank = json!({"choices": [{"index": 3, "delta": {},
            "finish_reason": "  "}]});
        assert!(!normalizer.observe_chunk(&mut blank));
        assert_eq!(blank["choices"][0]["finish_reason"], "  ");
    }

    #[test]
    fn blank_finish_mid_stream_never_promotes_tool_call() {
        // Wave 80 audit: a provider stating
        // `finish_reason: ""` on non-terminal tool-call
        // chunks had the call promoted to `tool_calls`
        // mid-stream, before its argument fragments
        // arrived. Blank is absent/non-terminal; only an
        // actual terminal `stop` promotes.
        let mut normalizer = ToolFinishStreamNormalizer::new();
        let mut call = json!({"choices": [{"index": 0, "delta": {"tool_calls": [
            {"index": 0, "id": "c1", "function": {"name": "f", "arguments": ""}}]},
            "finish_reason": ""}]});
        assert!(!normalizer.observe_chunk(&mut call), "{call}");
        assert_eq!(call["choices"][0]["finish_reason"], "");
        let mut args = json!({"choices": [{"index": 0, "delta": {"tool_calls": [
            {"index": 0, "function": {"arguments": "{}"}}]},
            "finish_reason": "  "}]});
        assert!(!normalizer.observe_chunk(&mut args), "{args}");
        assert_eq!(args["choices"][0]["finish_reason"], "  ");
        let mut fin = json!({"choices": [{"index": 0, "delta": {},
            "finish_reason": "stop"}]});
        assert!(normalizer.observe_chunk(&mut fin));
        assert_eq!(fin["choices"][0]["finish_reason"], "tool_calls");
    }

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

    #[test]
    fn stream_lock_follows_choice_index_not_array_position() {
        // Wave 61 audit: interleaved choices each sit at
        // array position 0 in their own chunk, distinguished
        // only by `index`. The lock was recorded by position,
        // so a locked choice 1 finishing first suppressed
        // choice 0's legitimate promotion (and, in the other
        // order, a locked choice arriving at a new position
        // promoted). The lock must follow the same choice
        // identity the call assembly keys on, live and on
        // cache replay (seeded from the recorded metadata).
        let call = |index: u64| {
            json!({"choices": [{"index": index, "delta": {"tool_calls": [
                {"index": 0, "id": "c1", "function": {"name": "f", "arguments": "{}"}}]},
                "finish_reason": null}]})
        };
        let mut locked_finish = json!({"choices": [{"index": 1, "delta": {},
            "finish_reason": "stop"}]});
        locked_finish["choices"][0][FINISH_LOCKED_MARKER] = json!(true);
        let plain_finish = json!({"choices": [{"index": 0, "delta": {},
            "finish_reason": "stop"}]});

        let mut normalizer = ToolFinishStreamNormalizer::new();
        let mut recorded = Vec::new();
        for chunk in [call(0), call(1), locked_finish.clone()] {
            let mut chunk = chunk;
            assert!(!normalizer.observe_chunk(&mut chunk), "{chunk}");
            recorded.push(chunk);
        }
        // Choice 0 is not locked: its complete call promotes
        // even though the locked choice occupied position 0.
        let mut finish = plain_finish.clone();
        assert!(normalizer.observe_chunk(&mut finish), "{finish}");
        assert_eq!(finish["choices"][0]["finish_reason"], "tool_calls");
        recorded.push(finish);

        // Replay of the recorded (marker-free) frames seeded
        // with the recorded lock metadata reproduces the
        // live verdicts exactly: choice 1 stays `stop`,
        // choice 0 still promotes.
        let mut replay =
            ToolFinishStreamNormalizer::with_locked_choices(normalizer.locked_choices());
        let mut verdicts = Vec::new();
        for chunk in &recorded {
            let mut chunk = chunk.clone();
            // Recorded frames carry the live finish labels;
            // reset choice 0's promotion so the replay must
            // re-derive it.
            if chunk["choices"][0]["index"] == 0
                && chunk["choices"][0]["finish_reason"] == "tool_calls"
            {
                chunk["choices"][0]["finish_reason"] = json!("stop");
            }
            verdicts.push(replay.observe_chunk(&mut chunk));
        }
        assert_eq!(verdicts, [false, false, false, true]);

        // A huge explicit index must not alias a small one
        // (the packed key wrapped): choice 2^63 with no call
        // of its own never promotes on choice 0's call.
        let mut normalizer = ToolFinishStreamNormalizer::new();
        let mut chunk = call(0);
        assert!(!normalizer.observe_chunk(&mut chunk));
        let mut finish = json!({"choices": [{"index": 9223372036854775808u64,
            "delta": {}, "finish_reason": "stop"}]});
        assert!(!normalizer.observe_chunk(&mut finish), "{finish}");
        assert_eq!(finish["choices"][0]["finish_reason"], "stop");
    }

    #[test]
    fn gemini_other_complete_call_never_callable_on_any_surface() {
        // Wave 60 audit, composed: Gemini `OTHER` beside a
        // complete function call, through the normalizer
        // into every egress surface — live JSON, the cache
        // metadata round trip, and streaming — must never
        // read callable (OpenAI `tool_calls`, Anthropic
        // `tool_use`, Responses completed function_call).
        let gemini = json!({"candidates": [{
            "content": {"parts": [
                {"functionCall": {"name": "f", "args": {}}}]},
            "finishReason": "OTHER"
        }]});
        let (_, ctx) = crate::responses::responses_to_openai_request(&json!({
            "model": "m", "input": "hi",
            "tools": [{"type": "function", "name": "f"}]
        }))
        .unwrap();

        // Live JSON.
        let mut body = crate::gemini_upstream::gemini_to_openai_response(&gemini, "m");
        let report = normalize_tool_finish_reason_report(&mut body);
        assert!(!report.promoted);
        assert_eq!(
            report.locked_choices,
            vec![FinishLockedChoice::BodyPosition(0)]
        );
        assert_eq!(body["choices"][0]["finish_reason"], "stop");
        let anthropic = crate::anthropic::openai_to_anthropic_response(&body, "m");
        assert_eq!(anthropic["stop_reason"], "end_turn", "{anthropic}");
        let responses = crate::responses::openai_to_responses_response(&body, &ctx);
        assert_eq!(responses["status"], "incomplete", "{responses}");
        assert_eq!(responses["output"][0]["status"], "incomplete");
        // OpenAI-bound: strip, still `stop`, no marker.
        let mut openai = body.clone();
        strip_finish_locked_markers(&mut openai);
        assert_eq!(openai["choices"][0]["finish_reason"], "stop");
        assert!(!openai.to_string().contains(FINISH_LOCKED_MARKER));

        // Cache round trip: stored body marker-free, lock
        // as metadata, reapplied on the hit.
        let mut stored = body.clone();
        strip_finish_locked_markers(&mut stored);
        assert!(!stored.to_string().contains(FINISH_LOCKED_MARKER));
        let mut hit = stored;
        apply_finish_locked_markers(&mut hit, &report.locked_choices);
        let hit_report = normalize_tool_finish_reason_report(&mut hit);
        assert!(!hit_report.promoted);
        assert_eq!(hit["choices"][0]["finish_reason"], "stop");
        assert_eq!(
            crate::anthropic::openai_to_anthropic_response(&hit, "m")["stop_reason"],
            "end_turn"
        );
        assert_eq!(
            crate::responses::openai_to_responses_response(&hit, &ctx)["status"],
            "incomplete"
        );

        // Streaming: Gemini chunks into each surface.
        let mut stream = crate::gemini_upstream::GeminiToOpenAiStream::new("m");
        let chunks = stream.push(&gemini.to_string());
        // OpenAI relay normalizer: no promotion, lock
        // recorded for cache metadata, marker stripped.
        let mut normalizer = ToolFinishStreamNormalizer::new();
        for raw in &chunks {
            let mut chunk: Value = serde_json::from_str(raw).unwrap();
            assert!(!normalizer.observe_chunk(&mut chunk), "{chunk}");
            assert!(!chunk.to_string().contains(FINISH_LOCKED_MARKER));
            assert!(
                !chunk
                    .to_string()
                    .contains("\"finish_reason\":\"tool_calls\""),
                "{chunk}"
            );
        }
        assert_eq!(
            normalizer.locked_choices(),
            [FinishLockedChoice::StreamChoice {
                explicit_index: true,
                value: 0
            }]
        );
        // Replay of the recorded (marker-free) frames with
        // the metadata lock: still no promotion.
        let mut replay =
            ToolFinishStreamNormalizer::with_locked_choices(&[FinishLockedChoice::StreamChoice {
                explicit_index: true,
                value: 0,
            }]);
        for raw in &chunks {
            let mut chunk: Value = serde_json::from_str(raw).unwrap();
            strip_finish_locked_markers(&mut chunk);
            assert!(!replay.observe_chunk(&mut chunk), "{chunk}");
        }
        // Anthropic stream converter.
        let mut state = crate::anthropic::AnthropicStreamState::new("m");
        let mut events = Vec::new();
        for raw in &chunks {
            events.extend(crate::anthropic::openai_chunk_to_anthropic_events(
                raw, &mut state,
            ));
        }
        events.extend(crate::anthropic::openai_chunk_to_anthropic_events(
            "[DONE]", &mut state,
        ));
        let joined = events.join("");
        assert!(joined.contains("\"stop_reason\":\"end_turn\""), "{joined}");
        assert!(!joined.contains("\"stop_reason\":\"tool_use\""), "{joined}");
        assert!(!joined.contains(FINISH_LOCKED_MARKER), "{joined}");
        // Responses stream converter.
        let mut state = crate::responses::ResponsesStreamState::new(ctx);
        let mut events = Vec::new();
        for raw in &chunks {
            events.extend(crate::responses::openai_chunk_to_responses_events(
                raw, &mut state,
            ));
        }
        events.extend(crate::responses::openai_chunk_to_responses_events(
            "[DONE]", &mut state,
        ));
        let joined = events.join("");
        assert!(joined.contains("response.incomplete"), "{joined}");
        assert!(!joined.contains("response.completed"), "{joined}");
        assert!(!joined.contains(FINISH_LOCKED_MARKER), "{joined}");
    }
}
