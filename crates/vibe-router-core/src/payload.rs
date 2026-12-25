//! Usable-payload predicates for completion bodies and stream chunks.
//!
//! One definition, shared by every layer that must tell a real
//! completion from a shapeless 2xx: the transport's stream verdict
//! and JSON shape gate, the server relay's completion/cache gate,
//! and the prompt cache's worth-replaying test. It lives in core
//! because providers, server, and cache all depend downward on
//! core and on nothing of each other's.
//!
//! "Usable" means payload a client can act on: non-blank text /
//! reasoning / refusal (wave 72 audit: a whitespace-only answer
//! is no answer, however clean the finish beside it; the trade
//! is that a model whose entire genuine reply is whitespace
//! now fails over instead of succeeding, the same verdict an
//! empty reply already got), a tool or function call carrying a name,
//! id, or arguments, audio data, or a verbatim/redacted block with
//! actual data. Envelope alone is not payload: a role delta, an
//! empty delta, a bare `finish_reason`, a usage-only chunk, a
//! nameless tool call, or `{"choices":[{}]}` delivered no
//! completion, however clean the HTTP status looked. An
//! id-only tool call is not usable (wave 88 batch C): it is
//! the streaming id-before-name header, and a stream ending
//! there booked terminal success for a call that never
//! completed. The chunk carrying the name (or argument
//! content) is the commit point. A model that
//! truly returns only a finish reason with empty content is
//! therefore a failure here, consistent with the terminal-only
//! (`[DONE]` / `message_stop` with nothing before it) precedent:
//! booking it as success poisons health, the usage ledger, and
//! the stream cache with an empty answer.

use std::time::{Duration, Instant};

use serde_json::Value;

fn non_empty_str(v: Option<&Value>) -> bool {
    v.and_then(Value::as_str).is_some_and(|s| !s.is_empty())
}

/// Text / reasoning / refusal carriers: whitespace-only is
/// absence, not payload (wave 72 audit). Tool-call, audio,
/// and verbatim carriers keep [`non_empty_str`]: their
/// payload is opaque, and a whitespace argument fragment
/// can be a real continuation.
fn non_blank_str(v: Option<&Value>) -> bool {
    v.and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
}

/// A content value: a non-blank string, or a parts array with at
/// least one usable part.
fn content_value_usable(v: Option<&Value>) -> bool {
    match v {
        Some(Value::String(s)) => !s.trim().is_empty(),
        Some(Value::Array(parts)) => parts.iter().any(content_part_usable),
        _ => false,
    }
}

/// One content part (`{"type":"text","text":…}`,
/// `{"type":"image_url",…}`, audio/file parts, Anthropic-shaped
/// blocks riding in a parts array). A part whose payload fields
/// are all empty/missing is envelope, not content.
fn content_part_usable(part: &Value) -> bool {
    if non_blank_str(part.get("text"))
        || non_blank_str(part.get("refusal"))
        || non_empty_str(part.get("transcript"))
        || non_empty_str(part.get("data"))
    {
        return true;
    }
    // Nested payload carriers: image_url.url, input_audio.data,
    // audio.data/id, file.file_id/file_data, source.data/url.
    for carrier in ["image_url", "input_audio", "audio", "file", "source"] {
        if let Some(inner) = part.get(carrier) {
            if non_empty_str(inner.get("url"))
                || non_empty_str(inner.get("data"))
                || non_empty_str(inner.get("id"))
                || non_empty_str(inner.get("file_id"))
                || non_empty_str(inner.get("file_data"))
                || non_empty_str(inner.get("transcript"))
            {
                return true;
            }
        }
    }
    // Anthropic-shaped blocks in a parts array judge by block rules.
    anthropic_block_usable(part)
}

/// A tool/function call entry: usable when it names the
/// function or carries argument content. An id-only entry
/// is the streaming id-before-name header the provider may
/// still fill in (wave 88 batch C): a stream ending there
/// must not book terminal success for a call that never
/// completed. Argument fragments stay usable — they are
/// generated content, like an Anthropic input_json_delta,
/// and stamp TTFT as such.
fn tool_call_usable(call: &Value) -> bool {
    for carrier in ["function", "custom"] {
        if let Some(inner) = call.get(carrier) {
            if non_empty_str(inner.get("name"))
                || non_empty_str(inner.get("arguments"))
                || non_empty_str(inner.get("input"))
            {
                return true;
            }
        }
    }
    // Legacy/flattened shapes put name/arguments on the entry itself.
    non_empty_str(call.get("name")) || non_empty_str(call.get("arguments"))
}

fn tool_calls_usable(v: Option<&Value>) -> bool {
    v.and_then(Value::as_array)
        .is_some_and(|calls| calls.iter().any(tool_call_usable))
}

/// A delta/message object (the two carry the same payload fields).
fn message_like_usable(msg: &Value) -> bool {
    if content_value_usable(msg.get("content"))
        || content_value_usable(msg.get("refusal"))
        || non_blank_str(msg.get("reasoning_content"))
        || non_blank_str(msg.get("reasoning"))
        || tool_calls_usable(msg.get("tool_calls"))
    {
        return true;
    }
    if let Some(fc) = msg.get("function_call") {
        if non_empty_str(fc.get("name")) || non_empty_str(fc.get("arguments")) {
            return true;
        }
    }
    if let Some(audio) = msg.get("audio") {
        if non_empty_str(audio.get("data"))
            || non_empty_str(audio.get("transcript"))
            || non_empty_str(audio.get("id"))
        {
            return true;
        }
    }
    // Canonical-form carriers for Anthropic content an OpenAI
    // delta cannot express: verbatim server-tool blocks, their
    // input deltas, citations, and redacted thinking. Each must
    // carry actual data — an empty carrier is envelope.
    if non_empty_str(msg.get("redacted_thinking")) {
        return true;
    }
    if let Some(block) = msg.get("_vibe_anthropic_block") {
        if anthropic_block_usable(block) {
            return true;
        }
    }
    if let Some(block_delta) = msg.get("_vibe_anthropic_block_delta") {
        if block_delta.get("delta").is_some_and(anthropic_delta_usable) {
            return true;
        }
    }
    if let Some(citation) = msg.get("_vibe_citation") {
        if citation.as_object().is_some_and(|o| !o.is_empty()) {
            return true;
        }
    }
    for carrier in [
        "_vibe_thinking_blocks",
        "_vibe_server_blocks",
        "_vibe_text_blocks",
    ] {
        if msg
            .get(carrier)
            .and_then(Value::as_array)
            .is_some_and(|blocks| blocks.iter().any(anthropic_block_usable))
        {
            return true;
        }
    }
    false
}

/// One OpenAI choice, streaming (`delta`) or complete (`message`,
/// legacy `text`). `finish_reason` and `role` alone are not payload.
pub fn openai_choice_usable(choice: &Value) -> bool {
    if non_blank_str(choice.get("text")) {
        return true;
    }
    choice.get("delta").is_some_and(message_like_usable)
        || choice.get("message").is_some_and(message_like_usable)
}

/// A top-level error statement: an `error` object (or a
/// non-blank `error` string, the Ollama spelling), or the
/// Anthropic `type: "error"` envelope. `error: null` states
/// nothing. Wave 75 batch A: a 2xx body carrying this beside
/// a usable payload is the error it states, never a success
/// — the stream gate already checked error first; the JSON
/// usable predicates (and the cache) did not, so the body
/// was booked success, cached, and never failed over. One
/// error-finished *choice* beside a good choice is not a
/// top-level error and stays usable/cacheable.
pub fn body_has_top_level_error(body: &Value) -> bool {
    if body
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|kind| kind.trim() == "error")
    {
        return true;
    }
    match body.get("error") {
        Some(Value::Object(error)) => !error.is_empty(),
        Some(Value::String(error)) => !error.trim().is_empty(),
        // Wave 108 batch A: `error` as an array and a
        // non-empty `errors` container state the same
        // top-level error; beside a usable payload
        // they booked success and cached.
        Some(Value::Array(errors)) => !errors.is_empty(),
        _ => match body.get("errors") {
            Some(Value::Array(errors)) => !errors.is_empty(),
            Some(Value::Object(errors)) => !errors.is_empty(),
            Some(Value::String(errors)) => !errors.trim().is_empty(),
            _ => false,
        },
    }
}

/// True when one choice finished in error: a trimmed
/// `finish_reason: "error"` (a padded `" error "` is the
/// error it states, wave 83 batch B). Such a choice's
/// payload, however usable-shaped, is not a completion.
pub fn openai_choice_error_finished(choice: &Value) -> bool {
    choice
        .get("finish_reason")
        .and_then(Value::as_str)
        .map(str::trim)
        == Some("error")
}

/// An OpenAI-shaped body/chunk: any *non-error-finished*
/// choice with usable payload (wave 83 batch B: a body
/// whose every usable choice finished in error booked
/// success, cached, and never failed over; one good choice
/// beside an error-finished sibling still serves).
/// Usage-only chunks (`choices: []`) and shapeless choices
/// (`{"choices":[{}]}`) are not usable, and neither is a body
/// stating a top-level error beside its payload.
pub fn openai_body_usable(body: &Value) -> bool {
    !body_has_top_level_error(body)
        && body
            .get("choices")
            .and_then(Value::as_array)
            .is_some_and(|choices| {
                choices.iter().any(|choice| {
                    !openai_choice_error_finished(choice) && openai_choice_usable(choice)
                })
            })
}

/// One Anthropic content block (non-streaming `content[]` entry or
/// a streaming `content_block_start` block). A tool block needs a
/// name; redacted thinking needs its opaque data; an empty text
/// block start is a header, not content.
pub fn anthropic_block_usable(block: &Value) -> bool {
    match block.get("type").and_then(Value::as_str).unwrap_or("") {
        "text" => {
            non_blank_str(block.get("text"))
                || block
                    .get("citations")
                    .and_then(Value::as_array)
                    .is_some_and(|c| !c.is_empty())
        }
        "thinking" => non_blank_str(block.get("thinking")),
        "redacted_thinking" => non_empty_str(block.get("data")),
        "tool_use" | "server_tool_use" => non_empty_str(block.get("name")),
        kind if kind.ends_with("_tool_result") => {
            // Server-tool results: a non-empty content payload
            // (array of result items or a text string).
            match block.get("content") {
                Some(Value::Array(items)) => !items.is_empty(),
                Some(Value::String(s)) => !s.is_empty(),
                _ => false,
            }
        }
        _ => false,
    }
}

/// An Anthropic message body: a `content` array with at least one
/// usable block. `{"type":"message","content":[]}` is not usable.
pub fn anthropic_body_usable(body: &Value) -> bool {
    !body_has_top_level_error(body)
        && body
            .get("stop_reason")
            .and_then(Value::as_str)
            .map(str::trim)
            != Some("error")
        && body
            .get("content")
            .and_then(Value::as_array)
            .is_some_and(|blocks| blocks.iter().any(anthropic_block_usable))
}

/// The inner `delta` of an Anthropic `content_block_delta`: usable
/// only when it carries non-empty text/thinking/partial_json or a
/// citation. A garbage or empty delta is not content, however the
/// frame was labelled.
pub fn anthropic_delta_usable(delta: &Value) -> bool {
    if non_blank_str(delta.get("text"))
        || non_blank_str(delta.get("thinking"))
        || non_empty_str(delta.get("partial_json"))
    {
        return true;
    }
    delta
        .get("citation")
        .is_some_and(|c| c.as_object().is_some_and(|o| !o.is_empty()))
}

/// One Gemini content part: text (thought or plain), a named
/// function call, or inline/file media with actual data. A bare
/// `thoughtSignature`, an empty text part, or an unknown part
/// kind is envelope, not payload.
fn gemini_part_usable(part: &Value) -> bool {
    if non_blank_str(part.get("text")) {
        return true;
    }
    if let Some(call) = part.get("functionCall") {
        // Name only, like the OpenAI spelling (wave 88
        // batch C): id/args without a name execute nothing.
        if non_empty_str(call.get("name")) {
            return true;
        }
    }
    if let Some(inline) = part.get("inlineData") {
        if non_empty_str(inline.get("data")) {
            return true;
        }
    }
    if let Some(file) = part.get("fileData") {
        if non_empty_str(file.get("fileUri")) {
            return true;
        }
    }
    false
}

/// A Gemini `generateContent` body (or one streamed chunk): the
/// first candidate — the one conversion reads — carries at least
/// one usable part. Thought-only and function-call-only answers
/// are usable; a blocked prompt (`promptFeedback.blockReason`,
/// with or without a candidate beside it — wave 78 audit: the
/// stream path terminal-errors on the block, the JSON body
/// booked success), a finish-reason-only candidate, and a
/// usage-only chunk are not.
pub fn gemini_body_usable(body: &Value) -> bool {
    !body_has_top_level_error(body)
        && !body
            .get("promptFeedback")
            .and_then(|f| f.get("blockReason"))
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
        && body
            .get("candidates")
            .and_then(Value::as_array)
            .and_then(|candidates| candidates.first())
            .and_then(|candidate| candidate.get("finishReason"))
            .and_then(Value::as_str)
            .map(|r| r.trim().to_ascii_lowercase())
            .as_deref()
            != Some("error")
        && body
            .get("candidates")
            .and_then(Value::as_array)
            .and_then(|candidates| candidates.first())
            .and_then(|candidate| candidate.get("content"))
            .and_then(|content| content.get("parts"))
            .and_then(Value::as_array)
            .is_some_and(|parts| parts.iter().any(gemini_part_usable))
}

/// An Ollama `/api/chat` body (or one NDJSON stream line): the
/// `message` carries non-empty content, thinking, or a tool call
/// naming its function. An `error` line,
/// a `done: true` envelope with an empty message, and a
/// usage-only terminal line are not usable.
pub fn ollama_body_usable(body: &Value) -> bool {
    if body_has_top_level_error(body)
        || body
            .get("done_reason")
            .and_then(Value::as_str)
            .map(str::trim)
            == Some("error")
    {
        return false;
    }
    let Some(message) = body.get("message") else {
        return false;
    };
    if non_blank_str(message.get("content")) || non_blank_str(message.get("thinking")) {
        return true;
    }
    message
        .get("tool_calls")
        .and_then(Value::as_array)
        .is_some_and(|calls| {
            calls.iter().any(|call| {
                // Name only (wave 88 batch C), flattened or nested.
                non_empty_str(call.get("name"))
                    || call
                        .get("function")
                        .is_some_and(|function| non_empty_str(function.get("name")))
            })
        })
}

/// Post-terminal stream bound (wave 83 batch B): after
/// terminal evidence (every seen choice finished, or a
/// translator's finished/finish-pending state), a stream
/// may still legitimately deliver a pure trailing usage
/// chunk, an error payload, or a frame for a choice never
/// seen before. What it may not do is pin the relay, the
/// pump, the key slot, and the concurrency permit forever
/// with ignored/no-output frames that keep resetting the
/// per-chunk stall timeout and the client heartbeat: an
/// upstream sending content+finish and then junk forever,
/// never `[DONE]`, held all of them unbounded. Consecutive
/// ignored frames are bounded by count AND by elapsed time
/// since terminal evidence; preserved frames reset the
/// consecutive count but never the elapsed clock, so
/// alternating junk with usage-shaped frames cannot extend
/// the pin past the elapsed bound either. A frame that
/// reopens the stream (an unseen choice in the chat relay)
/// resets both via [`PostTerminalBound::reset`].
pub const POST_TERMINAL_MAX_IGNORED_FRAMES: usize = 128;
/// Elapsed half of the post-terminal bound: generous for a
/// trailing usage chunk (providers send it immediately),
/// far below any request budget.
pub const POST_TERMINAL_MAX_ELAPSED: Duration = Duration::from_secs(60);

/// The shared post-terminal bound tracker, one per relay /
/// pump. Callers classify each post-terminal frame as
/// ignored or preserved; this only counts and clocks.
#[derive(Debug, Default)]
pub struct PostTerminalBound {
    terminal_since: Option<Instant>,
    ignored: usize,
}

impl PostTerminalBound {
    pub fn new() -> Self {
        Self::default()
    }

    /// Terminal evidence stands from `now` (first call wins:
    /// later evidence does not restart the elapsed clock).
    pub fn observe_terminal(&mut self, now: Instant) {
        if self.terminal_since.is_none() {
            self.terminal_since = Some(now);
        }
    }

    /// The stream reopened (a choice never seen before is
    /// live content, not post-terminal junk): forget the
    /// bound until terminal evidence stands again.
    pub fn reset(&mut self) {
        self.terminal_since = None;
        self.ignored = 0;
    }

    /// True when the elapsed bound already passed at `now`.
    pub fn elapsed_exceeded(&self, now: Instant) -> bool {
        self.terminal_since
            .is_some_and(|since| now.saturating_duration_since(since) > POST_TERMINAL_MAX_ELAPSED)
    }

    /// Count one ignored/no-output post-terminal frame;
    /// true when either bound is exceeded and the caller
    /// must finish from the evidence it already has.
    pub fn note_ignored(&mut self, now: Instant) -> bool {
        self.observe_terminal(now);
        self.ignored = self.ignored.saturating_add(1);
        self.ignored > POST_TERMINAL_MAX_IGNORED_FRAMES || self.elapsed_exceeded(now)
    }

    /// A preserved post-terminal frame (trailing usage,
    /// error payload): resets the consecutive count, never
    /// the elapsed clock. True when the elapsed bound
    /// already passed, so the frame arrived too late to
    /// preserve and the caller finishes from prior evidence.
    pub fn note_preserved(&mut self, now: Instant) -> bool {
        self.observe_terminal(now);
        self.ignored = 0;
        self.elapsed_exceeded(now)
    }
}

/// The typed error one choice states, normalized to an
/// error object: a non-empty `choices[].error` object as
/// stated, or a non-blank string spelling as
/// `{"message": …}`. `None` when the choice states none.
/// The statement is read whether or not this same frame
/// error-finishes the choice (wave 86 batch A: the typed
/// error and the error finish split across frames in
/// either order must classify as the one verdict they
/// state, so [`ChoiceTracker`] remembers it per choice).
pub fn openai_choice_stated_error(choice: &Value) -> Option<Value> {
    match choice.get("error") {
        Some(Value::Object(error)) if !error.is_empty() => Some(Value::Object(error.clone())),
        Some(Value::String(message)) if !message.trim().is_empty() => {
            Some(serde_json::json!({"message": message}))
        }
        _ => None,
    }
}

/// The typed error one error-finished choice states
/// (wave 84 batch B), normalized to an error object.
/// `None` when no error-finished choice states one in
/// this same body. Shared by the non-streaming shape
/// gate and the driver, so a choice-level rate limit
/// classifies exactly like the top-level spelling.
/// Streaming consumers use [`ChoiceTracker`], which
/// also remembers a typed error stated in a different
/// frame than the error finish (wave 86 batch A).
pub fn openai_choice_error(body: &Value) -> Option<Value> {
    body.get("choices")
        .and_then(Value::as_array)?
        .iter()
        .filter(|choice| openai_choice_error_finished(choice))
        .find_map(openai_choice_stated_error)
}

/// Identity of one streamed choice across chunks: the
/// stated `index` when present, else its array position,
/// tagged so an explicit 0 never aliases a positional 0
/// (the finish normalizer's identity rule).
pub fn stream_choice_identity(position: usize, choice: &Value) -> (bool, u64) {
    match choice.get("index").and_then(Value::as_u64) {
        Some(index) => (true, index),
        None => (false, position as u64),
    }
}

/// Cap on distinct stream choice identities tracked for
/// the post-terminal gate (wave 84 batch B).
pub const MAX_TRACKED_STREAM_CHOICES: usize = 4096;

/// Whether one frame's choices tracked or overflowed the
/// cap (see [`ChoiceTracker`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChoiceTrackOutcome {
    Tracked,
    Overflow,
}

/// How a consumer relays the choices of one frame
/// (wave 86 batch A).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChoiceFrameMode {
    /// Chat / transport: an error-finished choice's
    /// frame relays as stated beside a good sibling;
    /// only already-finished choices strip.
    RelayAll,
    /// Anthropic/Responses: one choice converts, so an
    /// error-finished (or error-stating) choice strips
    /// whole and can never lock the surface onto itself
    /// ahead of a good sibling; the surface's terminal
    /// error is minted from the shared verdict at the
    /// end when no good choice ever arrived.
    SingleChoice,
}

/// What one processed frame stated, after stripping
/// (see [`ChoiceTracker::process_frame`]).
#[derive(Debug, Clone, Default)]
pub struct ChoiceFrameOutcome {
    /// The frame would exceed the identity cap: nothing
    /// was tracked or stripped; finish from prior
    /// evidence.
    pub overflow: bool,
    /// A top-level error statement: the frame is kept
    /// whole and its choices were not tracked (the
    /// top-level verdict overrides any choice verdict).
    pub top_level_error: bool,
    /// Every choice entry stripped (already finished,
    /// or error choice on a single-choice surface) and
    /// the frame originally carried choices: the caller
    /// drops the frame whole (usage included) unless it
    /// is a pure trailing usage frame or a single-choice
    /// usage carrier.
    pub all_choices_stripped: bool,
    /// A choice never seen before was live in this
    /// frame (reopens a post-terminal stream).
    pub has_unseen: bool,
    /// A live non-error choice carried usable payload
    /// in this frame.
    pub usable_good: bool,
    /// A live choice clean-finished in this frame
    /// (first finish only; duplicates strip).
    pub clean_finish: bool,
    /// A live choice error-finished in this frame
    /// (first finish only; a duplicate error terminal
    /// after a clean finish strips and states nothing).
    pub error_finish: bool,
    /// A typed error object arrived for a choice whose
    /// first finish was already error (wave 86 batch
    /// A): the sanitized entry is kept as a preserved
    /// frame so the classification upgrades.
    pub typed_upgrade: bool,
    /// The typed choice error now applicable from this
    /// frame (error finish with a remembered/stated
    /// typed error, or a typed upgrade), if any.
    pub typed_error: Option<Value>,
}

/// The shared per-choice stream verdict tracker
/// (wave 84 batch B identity cap; wave 86 batch A the
/// one mixed good+error verdict). Every streaming
/// surface — commit gate, transport pump, chat relay,
/// Anthropic/Responses relays — feeds each canonical
/// frame through [`ChoiceTracker::process_frame`] so
/// they cannot disagree:
///
///   * a non-error usable choice seen by the terminal
///     is success, whatever an error-finished sibling
///     stated, in any frame order (the non-streaming
///     `openai_body_usable` rule); the typed choice
///     error punishes only when no such choice exists;
///   * a typed error stated in any frame is remembered
///     per choice and applies when that choice
///     error-finishes, including a late error object
///     after the error finish;
///   * a finished choice is terminal-locked: later
///     content/tool/duplicate-terminal entries for it
///     strip (the frame drops when nothing live
///     remains), except the typed-error upgrade above.
///     An error finish for a clean-finished choice is
///     ignored exactly like a clean duplicate.
///
/// The 4097th distinct identity is a malformed stream:
/// processing reports overflow and mutates nothing, and
/// the caller stops relaying that frame and finishes
/// from the evidence already held, never an LRU/Bloom
/// approximation that could drop a live choice's state.
#[derive(Debug, Clone, Default)]
pub struct ChoiceTracker {
    seen: std::collections::HashSet<(bool, u64)>,
    finished_clean: std::collections::HashSet<(bool, u64)>,
    finished_error: std::collections::HashSet<(bool, u64)>,
    /// Choices that carried usable payload while not
    /// error-finished. A later error finish on the same
    /// choice revokes it (checked in
    /// [`ChoiceTracker::has_usable_good`]).
    usable: std::collections::HashSet<(bool, u64)>,
    /// Remembered typed error per choice identity, in
    /// first-statement order for a deterministic pick.
    typed_errors: Vec<((bool, u64), Value)>,
    /// Seen-but-unfinished count, maintained
    /// incrementally so `all_finished` is O(1) per
    /// frame (a scan per frame is quadratic over a
    /// 4096-choice stream).
    unfinished: usize,
}

impl ChoiceTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// True when the frame names a choice never seen
    /// before (a live interleaved choice reopens a
    /// post-terminal stream).
    pub fn has_unseen(&self, choices: &[((bool, u64), bool)]) -> bool {
        choices
            .iter()
            .any(|(identity, _)| !self.seen.contains(identity))
    }

    /// True when tracking this frame would exceed the
    /// distinct-identity cap (duplicates inside the
    /// frame count once).
    pub fn would_overflow(&self, choices: &[((bool, u64), bool)]) -> bool {
        let mut fresh = 0usize;
        for (index, (identity, _)) in choices.iter().enumerate() {
            if !self.seen.contains(identity)
                && !choices[..index].iter().any(|(prev, _)| prev == identity)
            {
                fresh += 1;
                if self.seen.len() + fresh > MAX_TRACKED_STREAM_CHOICES {
                    return true;
                }
            }
        }
        false
    }

    /// Track one frame's choices atomically: on
    /// overflow nothing is inserted, so the caller's
    /// evidence is exactly the pre-frame state it
    /// finishes from. A finished identity here records
    /// a clean finish (the pre-wave-86 spelling; frame
    /// processing records the error kind itself).
    pub fn observe(&mut self, choices: &[((bool, u64), bool)]) -> ChoiceTrackOutcome {
        if self.would_overflow(choices) {
            return ChoiceTrackOutcome::Overflow;
        }
        for (identity, finished) in choices {
            if self.seen.insert(*identity) && !self.is_finished(*identity) {
                self.unfinished += 1;
            }
            if *finished && self.finished_clean.insert(*identity) {
                if self.finished_error.remove(identity) {
                    // Was already counted finished.
                } else if self.seen.contains(identity) {
                    self.unfinished -= 1;
                }
            }
        }
        ChoiceTrackOutcome::Tracked
    }

    /// Every seen choice has finished (and at least one
    /// was seen): terminal evidence for the
    /// post-terminal gate.
    pub fn all_finished(&self) -> bool {
        !self.seen.is_empty() && self.unfinished == 0
    }

    /// The choice already reached a terminal finish
    /// (clean or error): later entries strip.
    pub fn is_finished(&self, identity: (bool, u64)) -> bool {
        self.finished_clean.contains(&identity) || self.finished_error.contains(&identity)
    }

    /// Any choice error-finished (first finish error).
    pub fn has_error_finish(&self) -> bool {
        !self.finished_error.is_empty()
    }

    /// A non-error usable choice has been seen: the
    /// mixed-verdict success half. Usable payload on a
    /// choice that later error-finished does not count.
    pub fn has_usable_good(&self) -> bool {
        self.usable
            .iter()
            .any(|identity| !self.finished_error.contains(identity))
    }

    /// A typed error was stated for some choice (it
    /// punishes only once that choice error-finishes
    /// and no usable good choice exists; on a client
    /// disconnect the stated verdict already stands).
    pub fn has_stated_typed_error(&self) -> bool {
        !self.typed_errors.is_empty()
    }

    /// The choice was seen in an earlier frame.
    pub fn is_seen(&self, identity: (bool, u64)) -> bool {
        self.seen.contains(&identity)
    }

    /// The choice's first finish was error.
    pub fn is_error_finished(&self, identity: (bool, u64)) -> bool {
        self.finished_error.contains(&identity)
    }

    /// A typed error is remembered for this choice.
    pub fn has_typed_error_for(&self, identity: (bool, u64)) -> bool {
        self.typed_error_for(identity).is_some()
    }

    /// The first stated typed error, whether or not
    /// its choice has error-finished yet.
    pub fn stated_typed_error(&self) -> Option<Value> {
        self.typed_errors.first().map(|(_, error)| error.clone())
    }

    /// The typed error of the first-stated choice that
    /// error-finished, if any stated one.
    pub fn typed_choice_error(&self) -> Option<Value> {
        self.typed_errors
            .iter()
            .find(|(identity, _)| self.finished_error.contains(identity))
            .map(|(_, error)| error.clone())
    }

    fn remember_typed_error(&mut self, identity: (bool, u64), error: Value) {
        if let Some((_, existing)) = self.typed_errors.iter_mut().find(|(id, _)| *id == identity) {
            // First classification stands, upgraded only
            // from the generic 502, or with a stated wait
            // the first spelling lacked (the pump's rule).
            let (prev_status, prev_wait) = crate::in_stream_error_status(existing);
            let (status, wait) = crate::in_stream_error_status(&error);
            if (prev_status == 502 && status != 502)
                || (prev_status == status && prev_wait.is_none() && wait.is_some())
            {
                *existing = error;
            }
            return;
        }
        self.typed_errors.push((identity, error));
    }

    fn typed_error_for(&self, identity: (bool, u64)) -> Option<Value> {
        self.typed_errors
            .iter()
            .find(|(id, _)| *id == identity)
            .map(|(_, error)| error.clone())
    }

    /// Process one canonical frame in place: track its
    /// choices, remember stated typed errors, and strip
    /// already-finished choices (plus, on a
    /// single-choice surface, error choices) from
    /// `body["choices"]`. The caller relays/records the
    /// stripped frame, so a cache replay states exactly
    /// what the client saw.
    pub fn process_frame(&mut self, body: &mut Value, mode: ChoiceFrameMode) -> ChoiceFrameOutcome {
        let mut outcome = ChoiceFrameOutcome::default();
        if body_has_top_level_error(body) {
            outcome.top_level_error = true;
            return outcome;
        }
        let Some(choices) = body.get("choices").and_then(Value::as_array).cloned() else {
            return outcome;
        };
        if choices.is_empty() {
            return outcome;
        }
        let identities: Vec<((bool, u64), bool)> = choices
            .iter()
            .enumerate()
            .map(|(position, choice)| (stream_choice_identity(position, choice), false))
            .collect();
        if self.would_overflow(&identities) {
            outcome.overflow = true;
            return outcome;
        }
        let mut kept: Vec<Value> = Vec::with_capacity(choices.len());
        for (position, choice) in choices.into_iter().enumerate() {
            let identity = stream_choice_identity(position, &choice);
            let finish = choice
                .get("finish_reason")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|finish| !finish.is_empty())
                .map(str::to_string);
            let stated_error = openai_choice_stated_error(&choice);
            if self.finished_clean.contains(&identity) {
                // Terminal lock: a duplicate terminal
                // (clean or error), post-finish content,
                // and a late error object for a
                // clean-finished choice all strip.
                continue;
            }
            if self.finished_error.contains(&identity) {
                // The one exception: a late typed error
                // object upgrades the classification.
                // Keep a sanitized entry (identity,
                // error finish, stated error; no
                // post-finish delta) as a preserved
                // frame; anything else strips.
                if let Some(error) = stated_error {
                    let is_new = self.typed_error_for(identity).is_none();
                    self.remember_typed_error(identity, error.clone());
                    if is_new {
                        outcome.typed_upgrade = true;
                        outcome.typed_error = Some(error.clone());
                        let mut entry = serde_json::Map::new();
                        if let Some(index) = choice.get("index") {
                            entry.insert("index".to_string(), index.clone());
                        }
                        entry.insert("delta".to_string(), Value::Object(serde_json::Map::new()));
                        entry.insert(
                            "finish_reason".to_string(),
                            Value::String("error".to_string()),
                        );
                        entry.insert("error".to_string(), error);
                        kept.push(Value::Object(entry));
                    }
                }
                continue;
            }
            if self.seen.insert(identity) {
                self.unfinished += 1;
                outcome.has_unseen = true;
            }
            if let Some(error) = &stated_error {
                self.remember_typed_error(identity, error.clone());
            }
            let error_finish = finish.as_deref() == Some("error");
            if !error_finish && openai_choice_usable(&choice) {
                self.usable.insert(identity);
                outcome.usable_good = true;
            }
            match finish.as_deref() {
                Some("error") => {
                    self.finished_error.insert(identity);
                    self.unfinished -= 1;
                    outcome.error_finish = true;
                    if outcome.typed_error.is_none() {
                        outcome.typed_error = self.typed_error_for(identity);
                    }
                }
                Some(_) => {
                    self.finished_clean.insert(identity);
                    self.unfinished -= 1;
                    outcome.clean_finish = true;
                }
                None => {}
            }
            // Single-choice surfaces never convert an
            // error choice: strip error-finished and
            // error-stating entries (and later entries
            // of a choice that stated an error) so the
            // good sibling, whenever it arrives, is the
            // converted choice.
            if mode == ChoiceFrameMode::SingleChoice
                && (error_finish || self.typed_error_for(identity).is_some())
            {
                continue;
            }
            kept.push(choice);
        }
        outcome.all_choices_stripped = kept.is_empty();
        if let Some(object) = body.as_object_mut() {
            object.insert("choices".to_string(), Value::Array(kept));
        }
        outcome
    }
}

/// A stated token field in a spelling `as_u64` cannot read —
/// float (`40.0`), string (`"40"`), negative, boolean — is a
/// stated bill, not an absent one (wave 55/56 audit, moved to
/// core wave 78 so stream and non-stream share it). Only a
/// provably-zero spelling (`0.0`, `"0"`) is zero; absent and
/// `null` state nothing.
pub fn token_field_unreadable(field: Option<&Value>) -> bool {
    match field {
        None | Some(Value::Null) => false,
        Some(value) if value.as_u64().is_some() => false,
        Some(Value::Number(n)) => n.as_f64().is_none_or(|v| v != 0.0),
        Some(Value::String(text)) => text.trim().parse::<f64>() != Ok(0.0),
        Some(_) => true,
    }
}

/// One usage object read into canonical prompt/completion
/// terms, whichever spelling stated it (wave 78 audit: the
/// stream accumulator and the Anthropic/Responses translators
/// read only `prompt_tokens`/`completion_tokens`, so an
/// input/output-spelled bill recorded prompt 0 beside its
/// cache counts and priced the row on that fabrication).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CanonicalUsage {
    /// Canonical prompt total, cache included. `None` when
    /// neither spelling stated a readable count.
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    /// Cache-read subset of the prompt total (every spelling
    /// recording accepts, max wins — they state one quantity).
    pub cache_read_input_tokens: u64,
    /// Cache-creation subset of the prompt total.
    pub cache_creation_input_tokens: u64,
    /// Reasoning subset of the completion total, when a
    /// detail spelling stated it (wave 83 batch D: clamped
    /// to the completion total like the cache subsets —
    /// an upstream stating reasoning 100 beside completion
    /// 5 echoed the impossible subset verbatim).
    pub reasoning_tokens: Option<u64>,
    /// A prompt/completion field key was present at all (the
    /// translators' trailing-usage deferral test).
    pub stated: bool,
    /// The prompt side was stated in either spelling
    /// (`prompt_tokens` / `input_tokens`, present and
    /// non-null — an explicit zero, provably-zero spelling
    /// included, counts as stated; wave 84 batch B). The
    /// stream accumulator aggregates these across chunks
    /// so a one-sided bill books partial like the
    /// non-streaming extractor, while sides arriving in
    /// different chunks still combine.
    pub prompt_stated: bool,
    /// The completion side was stated in either spelling
    /// (`completion_tokens` / `output_tokens`).
    pub completion_stated: bool,
    /// Some stated token field was unreadable (see
    /// [`token_field_unreadable`]): the bill is stated but
    /// cannot be priced from what was read — book unpriced,
    /// never the readable side alone.
    pub unreadable: bool,
    /// Some stated token field (either side, the total, or
    /// a cache side in any spelling) exceeded
    /// [`MAX_SANE_TOKEN_COUNT`] (wave 82 batch C), or the
    /// canonical prompt add-back pushed it over: the bill
    /// cannot be stated exactly in the u32 usage record,
    /// so it books unpriced with capped display counts,
    /// never priced at the saturation. Distinct from
    /// `unreadable` spelling: the counts are readable and
    /// kept, only their magnitude is not bookable.
    pub absurd: bool,
}

/// Sanity bound for a stated token count (wave 82 batch
/// C): `u32::MAX`, the largest count the u32 usage record
/// can state exactly. Deliberately not lower: a
/// multi-million-token bill is large but sane and prices
/// as reported; above the bound the stated bill cannot
/// be booked as stated.
pub const MAX_SANE_TOKEN_COUNT: u64 = u32::MAX as u64;

/// Read one `usage` object canonically. The prompt/completion
/// spelling wins when readable; input/output is the fallback;
/// the two are never added. Cache invariant: cache tokens are
/// a subset of the canonical prompt. Anthropic
/// `input_tokens` *excludes* its top-level
/// `cache_creation_input_tokens`/`cache_read_input_tokens`,
/// so when the prompt came from `input_tokens` beside those
/// fields the canonical total adds them back; Responses
/// `input_tokens` already includes cache (its detail rides
/// `input_tokens_details.cached_tokens`), and OpenAI
/// `prompt_tokens` includes it too.
pub fn read_canonical_usage(usage: &Value) -> CanonicalUsage {
    let get = |field: &str| usage.get(field).and_then(Value::as_u64);
    let detail = |details: &str, field: &str| {
        usage
            .get(details)
            .and_then(|d| d.get(field))
            .and_then(Value::as_u64)
            .unwrap_or(0)
    };
    let cache_read = get("cache_read_input_tokens")
        .unwrap_or(0)
        .max(detail("prompt_tokens_details", "cached_tokens"))
        .max(detail("input_tokens_details", "cached_tokens"));
    let cache_creation = get("cache_creation_input_tokens")
        .unwrap_or(0)
        .max(detail("prompt_tokens_details", "cache_write_tokens"))
        .max(detail("input_tokens_details", "cache_write_tokens"))
        .max(get("cache_write_tokens").unwrap_or(0));
    let prompt_tokens = match get("prompt_tokens") {
        Some(prompt) => Some(prompt),
        None => get("input_tokens").map(|input| {
            // Anthropic top-level cache fields beside
            // `input_tokens`: the input excludes them.
            let anthropic_cache = get("cache_read_input_tokens")
                .unwrap_or(0)
                .saturating_add(get("cache_creation_input_tokens").unwrap_or(0));
            input.saturating_add(anthropic_cache)
        }),
    };
    let completion_tokens = get("completion_tokens").or_else(|| get("output_tokens"));
    // Impossible subsets (wave 83 batch D): cache reads /
    // creations are subsets of the canonical prompt total
    // and reasoning of the completion total, but an
    // upstream stating cached 100 beside prompt 10 (or
    // reasoning 100 beside completion 5) was echoed and
    // booked verbatim. Clamp each subset to its total
    // (reads first, creations into what remains) whenever
    // the total is stated; an unstated total keeps the
    // stated subset (a partial bill, already unpriced).
    let (cache_read, cache_creation) = match prompt_tokens {
        Some(prompt) => {
            let read = cache_read.min(prompt);
            (read, cache_creation.min(prompt - read))
        }
        None => (cache_read, cache_creation),
    };
    let reasoning_raw = usage
        .get("completion_tokens_details")
        .and_then(|d| d.get("reasoning_tokens"))
        .and_then(Value::as_u64)
        .or_else(|| {
            usage
                .get("output_tokens_details")
                .and_then(|d| d.get("reasoning_tokens"))
                .and_then(Value::as_u64)
        });
    let reasoning_tokens = match (reasoning_raw, completion_tokens) {
        (Some(reasoning), Some(completion)) => Some(reasoning.min(completion)),
        (reasoning, _) => reasoning,
    };
    let stated = [
        "prompt_tokens",
        "input_tokens",
        "completion_tokens",
        "output_tokens",
    ]
    .iter()
    .any(|field| usage.get(field).is_some());
    let side_stated = |fields: [&str; 2]| {
        fields
            .iter()
            .any(|field| usage.get(field).is_some_and(|v| !v.is_null()))
    };
    let prompt_stated = side_stated(["prompt_tokens", "input_tokens"]);
    let completion_stated = side_stated(["completion_tokens", "output_tokens"]);
    let unreadable = [
        "prompt_tokens",
        "input_tokens",
        "completion_tokens",
        "output_tokens",
        "total_tokens",
        "cache_creation_input_tokens",
        "cache_read_input_tokens",
        "cache_write_tokens",
    ]
    .iter()
    .any(|field| token_field_unreadable(usage.get(field)))
        || [
            ("prompt_tokens_details", "cached_tokens"),
            ("prompt_tokens_details", "cache_write_tokens"),
            ("prompt_tokens_details", "audio_tokens"),
            ("prompt_tokens_details", "text_tokens"),
            ("input_tokens_details", "cached_tokens"),
            ("input_tokens_details", "cache_write_tokens"),
            ("input_tokens_details", "audio_tokens"),
            ("input_tokens_details", "text_tokens"),
            ("completion_tokens_details", "reasoning_tokens"),
            ("completion_tokens_details", "audio_tokens"),
            ("completion_tokens_details", "text_tokens"),
            ("completion_tokens_details", "accepted_prediction_tokens"),
            ("completion_tokens_details", "rejected_prediction_tokens"),
            ("output_tokens_details", "reasoning_tokens"),
            ("output_tokens_details", "audio_tokens"),
            ("output_tokens_details", "text_tokens"),
        ]
        .iter()
        .any(|(details, field)| {
            usage
                .get(details)
                .is_some_and(|d| token_field_unreadable(d.get(field)))
        })
        // A detail container of the wrong type states a
        // breakdown nothing can read (wave 83 batch D).
        || [
            "prompt_tokens_details",
            "input_tokens_details",
            "completion_tokens_details",
            "output_tokens_details",
        ]
        .iter()
        .any(|details| {
            usage
                .get(details)
                .is_some_and(|d| !d.is_object() && !d.is_null())
        });
    let absurd = [
        "prompt_tokens",
        "input_tokens",
        "completion_tokens",
        "output_tokens",
        "total_tokens",
        "cache_creation_input_tokens",
        "cache_read_input_tokens",
        "cache_write_tokens",
    ]
    .iter()
    .any(|field| get(field).is_some_and(|v| v > MAX_SANE_TOKEN_COUNT))
        || ["prompt_tokens_details", "input_tokens_details"]
            .iter()
            .any(|details| {
                ["cached_tokens", "cache_write_tokens"]
                    .iter()
                    .any(|field| detail(details, field) > MAX_SANE_TOKEN_COUNT)
            })
        || prompt_tokens.is_some_and(|v| v > MAX_SANE_TOKEN_COUNT)
        || completion_tokens.is_some_and(|v| v > MAX_SANE_TOKEN_COUNT)
        || cache_read > MAX_SANE_TOKEN_COUNT
        || cache_creation > MAX_SANE_TOKEN_COUNT
        || reasoning_raw.is_some_and(|v| v > MAX_SANE_TOKEN_COUNT);
    CanonicalUsage {
        prompt_tokens,
        completion_tokens,
        cache_read_input_tokens: cache_read,
        cache_creation_input_tokens: cache_creation,
        reasoning_tokens,
        stated,
        prompt_stated,
        completion_stated,
        unreadable,
        absurd,
    }
}

/// Normalize one emitted `usage` object in place (wave 83
/// batch D): impossible upstream usage was echoed verbatim
/// on every surface — cached 100 beside prompt 10,
/// reasoning 100 beside completion 5, total 999 beside
/// 10+5, float/string counts beside readable sides.
/// Subsets clamp to their totals (the canonical reader's
/// clamped values), a stated total recomputes from two
/// stated sides (and never sits below one stated side),
/// provably-zero spellings (`0.0`, `"0"`) become integer
/// 0, and a duplicate non-canonical spelling
/// (`input_tokens` beside a readable `prompt_tokens`)
/// drops rather than disagreeing in the same object.
/// An unreadable or absurd field drops alone (wave 88
/// batch C): the readable side and unit quantities
/// (`seconds`, `search_units`) beside it stay, instead of
/// the whole object stripping and discarding them. A total
/// beside a dropped side drops too — it no longer states
/// the sum of what remains. Returns false only when
/// nothing readable remains (no token side, cache count,
/// or unit quantity): the caller strips the whole object.
/// Booking still treats the same bill as unpriced — the
/// canonical internal form keeps the unreadable spelling
/// for that verdict; only the emitted copy salvages.
/// Unknown fields (cost, tier extras) ride untouched.
pub fn normalize_usage_object(usage: &mut Value) -> bool {
    if !usage.is_object() {
        return false;
    }
    // Salvage pass: drop every stated token field that is
    // unreadable or absurd, detail leaves included, before
    // the clamp/recompute pass below judges what remains.
    {
        let bad = |value: Option<&Value>| {
            token_field_unreadable(value)
                || value
                    .and_then(Value::as_u64)
                    .is_some_and(|v| v > MAX_SANE_TOKEN_COUNT)
        };
        let obj = usage.as_object_mut().expect("checked above");
        let mut side_dropped = false;
        for field in [
            "prompt_tokens",
            "input_tokens",
            "completion_tokens",
            "output_tokens",
            "total_tokens",
            "cache_read_input_tokens",
            "cache_creation_input_tokens",
            "cache_write_tokens",
        ] {
            if bad(obj.get(field)) {
                obj.remove(field);
                if matches!(
                    field,
                    "prompt_tokens" | "input_tokens" | "completion_tokens" | "output_tokens"
                ) {
                    side_dropped = true;
                }
            }
        }
        if side_dropped {
            obj.remove("total_tokens");
        }
        for details in [
            "prompt_tokens_details",
            "input_tokens_details",
            "completion_tokens_details",
            "output_tokens_details",
        ] {
            match obj.get_mut(details) {
                Some(Value::Object(detail)) => {
                    for field in [
                        "cached_tokens",
                        "cache_write_tokens",
                        "audio_tokens",
                        "text_tokens",
                        "reasoning_tokens",
                        "accepted_prediction_tokens",
                        "rejected_prediction_tokens",
                    ] {
                        if bad(detail.get(field)) {
                            detail.remove(field);
                        }
                    }
                }
                Some(value) if !value.is_null() => {
                    obj.remove(details);
                }
                _ => {}
            }
        }
        // Anthropic cache-creation breakdown counts are
        // token fields too: unreadable leaves drop alone.
        match obj.get_mut("cache_creation") {
            Some(Value::Object(breakdown)) => {
                for field in ["ephemeral_5m_input_tokens", "ephemeral_1h_input_tokens"] {
                    if bad(breakdown.get(field)) {
                        breakdown.remove(field);
                    }
                }
            }
            Some(value) if !value.is_null() => {
                obj.remove("cache_creation");
            }
            _ => {}
        }
        // Nothing readable remains: no token side/cache
        // count and no unit quantity. Extras alone (tier,
        // cost) state no bill.
        let readable = [
            "prompt_tokens",
            "input_tokens",
            "completion_tokens",
            "output_tokens",
            "cache_read_input_tokens",
            "cache_creation_input_tokens",
            "cache_write_tokens",
            "seconds",
            "search_units",
        ]
        .iter()
        .any(|field| obj.get(*field).is_some_and(|v| !v.is_null()))
            || [
                "prompt_tokens_details",
                "input_tokens_details",
                "completion_tokens_details",
                "output_tokens_details",
                "cache_creation",
            ]
            .iter()
            .any(|details| {
                obj.get(*details)
                    .and_then(Value::as_object)
                    .is_some_and(|detail| !detail.is_empty())
            });
        if !readable {
            return false;
        }
    }
    let canonical = read_canonical_usage(usage);
    let obj = usage.as_object_mut().expect("checked above");
    // Provably-zero spellings become integer 0.
    for field in [
        "prompt_tokens",
        "input_tokens",
        "completion_tokens",
        "output_tokens",
        "total_tokens",
        "cache_read_input_tokens",
        "cache_creation_input_tokens",
        "cache_write_tokens",
    ] {
        if let Some(value) = obj.get_mut(field) {
            if !value.is_null() && value.as_u64().is_none() {
                *value = Value::from(0);
            }
        }
    }
    for details in [
        "prompt_tokens_details",
        "input_tokens_details",
        "completion_tokens_details",
        "output_tokens_details",
    ] {
        if let Some(detail) = obj.get_mut(details).and_then(Value::as_object_mut) {
            // Only known token-count leaves normalize; an
            // unknown extension leaf rides untouched.
            for field in [
                "cached_tokens",
                "cache_write_tokens",
                "audio_tokens",
                "text_tokens",
                "reasoning_tokens",
                "accepted_prediction_tokens",
                "rejected_prediction_tokens",
            ] {
                if let Some(value) = detail.get_mut(field) {
                    if !value.is_null() && value.as_u64().is_none() {
                        *value = Value::from(0);
                    }
                }
            }
        }
    }
    // Duplicate spellings: the canonical spelling wins,
    // the disagreeing twin drops.
    if obj.get("prompt_tokens").and_then(Value::as_u64).is_some() {
        obj.remove("input_tokens");
    }
    if obj
        .get("completion_tokens")
        .and_then(Value::as_u64)
        .is_some()
    {
        obj.remove("output_tokens");
    }
    // Clamp subsets down to the canonical clamped values
    // (never up: a smaller stated subset beside a larger
    // twin spelling stays as stated).
    let clamp_down = |obj: &mut serde_json::Map<String, Value>, field: &str, cap: u64| {
        if let Some(value) = obj.get_mut(field) {
            if let Some(count) = value.as_u64() {
                if count > cap {
                    *value = Value::from(cap);
                }
            }
        }
    };
    clamp_down(
        obj,
        "cache_read_input_tokens",
        canonical.cache_read_input_tokens,
    );
    clamp_down(
        obj,
        "cache_creation_input_tokens",
        canonical.cache_creation_input_tokens,
    );
    clamp_down(
        obj,
        "cache_write_tokens",
        canonical.cache_creation_input_tokens,
    );
    for details in ["prompt_tokens_details", "input_tokens_details"] {
        if let Some(detail) = obj.get_mut(details).and_then(Value::as_object_mut) {
            clamp_down(detail, "cached_tokens", canonical.cache_read_input_tokens);
            clamp_down(
                detail,
                "cache_write_tokens",
                canonical.cache_creation_input_tokens,
            );
            if let Some(prompt) = canonical.prompt_tokens {
                clamp_down(detail, "audio_tokens", prompt);
                clamp_down(detail, "text_tokens", prompt);
            }
        }
    }
    for details in ["completion_tokens_details", "output_tokens_details"] {
        if let Some(detail) = obj.get_mut(details).and_then(Value::as_object_mut) {
            if let Some(reasoning) = canonical.reasoning_tokens {
                clamp_down(detail, "reasoning_tokens", reasoning);
            }
            if let Some(completion) = canonical.completion_tokens {
                clamp_down(detail, "audio_tokens", completion);
                clamp_down(detail, "text_tokens", completion);
                clamp_down(detail, "accepted_prediction_tokens", completion);
                let accepted = detail
                    .get("accepted_prediction_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                clamp_down(
                    detail,
                    "rejected_prediction_tokens",
                    completion.saturating_sub(accepted),
                );
            }
        }
    }
    // Cache-creation breakdown subsets of the creation total.
    if let Some(breakdown) = obj.get_mut("cache_creation").and_then(Value::as_object_mut) {
        for field in ["ephemeral_5m_input_tokens", "ephemeral_1h_input_tokens"] {
            if let Some(value) = breakdown.get_mut(field) {
                if !value.is_null() && value.as_u64().is_none() {
                    *value = Value::from(0);
                }
            }
        }
        clamp_down(
            breakdown,
            "ephemeral_5m_input_tokens",
            canonical.cache_creation_input_tokens,
        );
        let five = breakdown
            .get("ephemeral_5m_input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        clamp_down(
            breakdown,
            "ephemeral_1h_input_tokens",
            canonical.cache_creation_input_tokens.saturating_sub(five),
        );
    }
    // Total: recompute from two stated sides; beside one
    // stated side it never sits below that side.
    match (canonical.prompt_tokens, canonical.completion_tokens) {
        (Some(prompt), Some(completion)) => {
            if obj.contains_key("total_tokens") {
                obj.insert(
                    "total_tokens".to_string(),
                    Value::from(prompt.saturating_add(completion)),
                );
            }
        }
        (Some(side), None) | (None, Some(side)) => {
            clamp_down(obj, "total_tokens", u64::MAX);
            if let Some(total) = obj.get_mut("total_tokens") {
                if total.as_u64().is_some_and(|total| total < side) {
                    *total = Value::from(side);
                }
            }
        }
        (None, None) => {}
    }
    true
}

/// Normalize a body's emitted `usage` (see
/// [`normalize_usage_object`]): unreadable/absurd fields
/// drop alone, a usage with nothing readable (or a
/// non-object usage) strips whole; `usage: null` (the
/// streaming no-usage spelling) and an absent usage stay.
pub fn normalize_body_usage(body: &mut Value) {
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    let strip = match obj.get_mut("usage") {
        None | Some(Value::Null) => false,
        Some(usage) => !normalize_usage_object(usage),
    };
    if strip {
        obj.remove("usage");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn openai_shapeless_bodies_are_not_usable() {
        for body in [
            json!({"choices": [{}]}),
            json!({"choices": [{"delta": {"role": "assistant", "content": ""}}]}),
            json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}),
            json!({"choices": [{"message": {"role": "assistant", "content": ""},
                                "finish_reason": "stop"}]}),
            json!({"choices": [], "usage": {"prompt_tokens": 3, "completion_tokens": 0}}),
            json!({"choices": [{"delta": {"tool_calls": [
                {"index": 0, "type": "function",
                 "function": {"name": "", "arguments": ""}}]}}]}),
            json!({"choices": [{"delta": {"content": [
                {"type": "text", "text": ""}]}}]}),
            json!({}),
        ] {
            assert!(!openai_body_usable(&body), "{body}");
        }
    }

    #[test]
    fn openai_real_payloads_are_usable() {
        for body in [
            json!({"choices": [{"delta": {"content": "hi"}}]}),
            json!({"choices": [{"delta": {"content": [
                {"type": "text", "text": "hi"}]}}]}),
            json!({"choices": [{"delta": {"reasoning_content": "thinking"}}]}),
            json!({"choices": [{"delta": {"reasoning": "thinking"}}]}),
            json!({"choices": [{"message": {"refusal": "no"}}]}),
            json!({"choices": [{"delta": {"tool_calls": [
                {"index": 0, "function": {"name": "f", "arguments": "{\"x\":1}"}}]}}]}),
            json!({"choices": [{"delta": {"tool_calls": [
                {"index": 0, "id": "call_1", "function": {"name": "f"}}]}}]}),
            json!({"choices": [{"message": {"function_call": {"name": "f"}}}]}),
            json!({"choices": [{"text": "legacy"}]}),
            json!({"choices": [{"delta": {"redacted_thinking": "opaque"}}]}),
            json!({"choices": [{"delta": {"_vibe_anthropic_block":
                {"type": "server_tool_use", "name": "web_search"}}}]}),
            json!({"choices": [{"delta": {"audio": {"data": "AAAA"}}}]}),
        ] {
            assert!(openai_body_usable(&body), "{body}");
        }
    }

    #[test]
    fn id_or_arguments_only_tool_call_is_not_usable_wave88() {
        // Wave 88 batch C: an id-only tool call (the
        // streaming id-before-name header) counted as usable
        // payload, so a stream ending there booked terminal
        // success for a call no client can execute. A usable
        // call names its function; the name chunk that
        // follows an id header still commits.
        for body in [
            json!({"choices": [{"delta": {"tool_calls": [
                {"index": 0, "id": "call_1", "type": "function",
                 "function": {"name": "", "arguments": ""}}]},
                "finish_reason": "tool_calls"}]}),
            json!({"choices": [{"message": {"tool_calls": [
                {"id": "call_1", "type": "function"}]},
                "finish_reason": "tool_calls"}]}),
        ] {
            assert!(!openai_body_usable(&body), "{body}");
        }
        // Argument content is generated payload and commits;
        // name arriving in a later chunk (no id repeated)
        // is the commit point too.
        assert!(openai_body_usable(&json!({"choices": [{"delta": {
            "tool_calls": [{"index": 0, "function": {"name": "f"}}]}}]})));
        assert!(openai_body_usable(&json!({"choices": [{"delta": {
            "tool_calls": [{"index": 0,
                            "function": {"arguments": "{\"x\":1}"}}]}}]})));
        assert!(openai_body_usable(&json!({"choices": [{"message": {
            "tool_calls": [{"id": "call_1", "type": "function",
                            "function": {"name": "f", "arguments": "{}"}}]},
            "finish_reason": "tool_calls"}]})));
    }

    #[test]
    fn unreadable_usage_keeps_readable_side_wave88() {
        // Wave 88 batch C: one unreadable side stripped the
        // whole emitted usage object, discarding the
        // readable side (and unit quantities beside it).
        // The unreadable field drops; the readable side and
        // unit fields stay.
        let mut body = json!({"usage": {
            "prompt_tokens": "40", "completion_tokens": 5,
            "total_tokens": 45, "seconds": 2.5
        }});
        normalize_body_usage(&mut body);
        assert_eq!(body["usage"]["completion_tokens"], 5, "{body}");
        assert!(body["usage"].get("prompt_tokens").is_none(), "{body}");
        assert!(body["usage"].get("total_tokens").is_none(), "{body}");
        assert_eq!(body["usage"]["seconds"], 2.5, "{body}");
    }

    #[test]
    fn top_level_error_beside_usable_payload_is_not_usable() {
        // Wave 75 batch A: a 2xx body stating a top-level
        // error beside a usable payload is the error it
        // states, never a success (the stream gate already
        // checked error first; the JSON predicates did not).
        // `error: null` beside payload stays usable, and one
        // error-finished choice beside a good choice (no
        // top-level error) stays usable.
        let openai = json!({"error": {"message": "overloaded", "type": "overloaded_error"},
            "choices": [{"message": {"content": "partial"}, "finish_reason": "stop"}]});
        assert!(!openai_body_usable(&openai), "{openai}");
        let typed = json!({"type": "error",
            "choices": [{"message": {"content": "partial"}}]});
        assert!(!openai_body_usable(&typed), "{typed}");
        let anthropic = json!({"type": "error", "error": {"message": "x"},
            "content": [{"type": "text", "text": "partial"}]});
        assert!(!anthropic_body_usable(&anthropic), "{anthropic}");
        let gemini = json!({"error": {"code": 429, "message": "quota", "status": "RESOURCE_EXHAUSTED"},
            "candidates": [{"content": {"parts": [{"text": "partial"}]}}]});
        assert!(!gemini_body_usable(&gemini), "{gemini}");
        let null_error = json!({"error": null,
            "choices": [{"message": {"content": "hi"}, "finish_reason": "stop"}]});
        assert!(openai_body_usable(&null_error), "{null_error}");
        let mixed = json!({"choices": [
            {"message": {"content": ""}, "finish_reason": "error"},
            {"message": {"content": "real"}, "finish_reason": "stop"},
        ]});
        assert!(openai_body_usable(&mixed), "{mixed}");
    }

    #[test]
    fn error_array_and_errors_container_top_level_wave108() {
        // Wave 108 batch A: `error` as an array and a
        // non-empty `errors` container beside a usable
        // payload booked success (and cached), where
        // the error-object twin fails over; an empty
        // container states nothing and stays usable.
        for body in [
            json!({"error": [{"message": "overloaded"}],
                "choices": [{"message": {"content": "partial"}, "finish_reason": "stop"}]}),
            json!({"errors": [{"message": "overloaded"}],
                "choices": [{"message": {"content": "partial"}, "finish_reason": "stop"}]}),
            json!({"errors": {"message": "overloaded"},
                "choices": [{"message": {"content": "partial"}, "finish_reason": "stop"}]}),
        ] {
            assert!(body_has_top_level_error(&body), "{body}");
            assert!(!openai_body_usable(&body), "{body}");
        }
        for body in [
            json!({"error": [],
                "choices": [{"message": {"content": "hi"}, "finish_reason": "stop"}]}),
            json!({"errors": [],
                "choices": [{"message": {"content": "hi"}, "finish_reason": "stop"}]}),
        ] {
            assert!(!body_has_top_level_error(&body), "{body}");
            assert!(openai_body_usable(&body), "{body}");
        }
    }

    #[test]
    fn all_error_finished_choices_are_not_usable() {
        // Wave 83 batch B: usable-shaped content on choices
        // that all finished in error (padded spelling
        // included) is no completion; a good sibling serves.
        for body in [
            json!({"choices": [{"message": {"content": "hi"}, "finish_reason": "error"}]}),
            json!({"choices": [{"message": {"content": "hi"}, "finish_reason": " error "}]}),
            json!({"choices": [
                {"message": {"content": "hi"}, "finish_reason": "error"},
                {"message": {"content": ""}, "finish_reason": "stop"},
            ]}),
        ] {
            assert!(!openai_body_usable(&body), "{body}");
        }
        let mixed = json!({"choices": [
            {"message": {"content": "hi"}, "finish_reason": " error "},
            {"message": {"content": "real"}, "finish_reason": "stop"},
        ]});
        assert!(openai_body_usable(&mixed), "{mixed}");
        // Native spellings of an error finish are the same.
        assert!(!anthropic_body_usable(&json!({
            "type": "message", "stop_reason": "error",
            "content": [{"type": "text", "text": "hi"}]})));
        assert!(!gemini_body_usable(&json!({
            "candidates": [{"finishReason": "ERROR",
                "content": {"parts": [{"text": "hi"}]}}]})));
        assert!(!ollama_body_usable(&json!({
            "done": true, "done_reason": "error",
            "message": {"content": "hi"}})));
    }

    #[test]
    fn post_terminal_bound_counts_and_clocks() {
        let t0 = Instant::now();
        let mut bound = PostTerminalBound::new();
        bound.observe_terminal(t0);
        // Count bound: exactly the allowance passes, one
        // more exceeds.
        for _ in 0..POST_TERMINAL_MAX_IGNORED_FRAMES {
            assert!(!bound.note_ignored(t0));
        }
        assert!(bound.note_ignored(t0), "count bound");
        // A preserved frame resets the consecutive count...
        assert!(!bound.note_preserved(t0));
        assert!(!bound.note_ignored(t0));
        // ...but never the elapsed clock.
        let late = t0 + POST_TERMINAL_MAX_ELAPSED + Duration::from_secs(1);
        assert!(bound.note_preserved(late), "elapsed bound on preserved");
        assert!(bound.elapsed_exceeded(late));
        // Reopening resets both halves.
        bound.reset();
        assert!(!bound.elapsed_exceeded(late));
        bound.observe_terminal(late);
        assert!(!bound.note_ignored(late));
    }

    #[test]
    fn choice_tracker_overflow_is_atomic_and_bounded() {
        // Wave 84 batch B: the 4097th distinct identity
        // overflows and inserts nothing; under-cap
        // interleaved choices track and finish
        // independently.
        let mut tracker = ChoiceTracker::new();
        assert!(!tracker.all_finished());
        for index in 0..MAX_TRACKED_STREAM_CHOICES as u64 {
            assert_eq!(
                tracker.observe(&[((true, index), true)]),
                ChoiceTrackOutcome::Tracked
            );
        }
        assert!(tracker.all_finished());
        assert!(tracker.has_unseen(&[((true, 4096), false)]));
        assert!(tracker.would_overflow(&[((true, 4096), true)]));
        for _ in 0..200 {
            assert_eq!(
                tracker.observe(&[((true, 4096), true)]),
                ChoiceTrackOutcome::Overflow
            );
        }
        // Known identities still track after the overflow.
        assert_eq!(
            tracker.observe(&[((true, 0), true)]),
            ChoiceTrackOutcome::Tracked
        );
        assert!(tracker.all_finished());

        // One frame carrying the cap plus one more
        // distinct identity overflows whole (duplicates
        // count once).
        let mut tracker = ChoiceTracker::new();
        let frame: Vec<((bool, u64), bool)> = (0..=MAX_TRACKED_STREAM_CHOICES as u64)
            .map(|index| ((true, index), false))
            .collect();
        assert_eq!(tracker.observe(&frame), ChoiceTrackOutcome::Overflow);
        assert!(!tracker.all_finished());
        assert!(tracker.has_unseen(&[((true, 0), false)]));

        // Under cap: interleaved finish state is per choice.
        let mut tracker = ChoiceTracker::new();
        tracker.observe(&[((true, 0), false), ((true, 1), false)]);
        tracker.observe(&[((true, 0), true)]);
        assert!(!tracker.all_finished());
        assert!(!tracker.has_unseen(&[((true, 1), false)]));
        tracker.observe(&[((true, 1), true)]);
        assert!(tracker.all_finished());
    }

    #[test]
    fn choice_tracker_mixed_verdict_any_order_wave86() {
        // Wave 86 batch A: one shared mixed verdict. An
        // error-finished typed choice beside a usable
        // non-error choice is success in every order
        // (error first, good first, same frame); the
        // typed error applies only with no good choice.
        let err = json!({"choices": [{"index": 0, "delta": {},
            "finish_reason": "error",
            "error": {"message": "slow down", "type": "rate_limit_error", "retry_after": 120}}]});
        let good = json!({"choices": [{"index": 1,
            "delta": {"content": "real"}, "finish_reason": "stop"}]});
        let same = json!({"choices": [
            {"index": 0, "delta": {}, "finish_reason": "error",
             "error": {"message": "slow down", "type": "rate_limit_error"}},
            {"index": 1, "delta": {"content": "real"}, "finish_reason": "stop"}]});
        for frames in [vec![err.clone(), good.clone()], vec![good, err], vec![same]] {
            let mut tracker = ChoiceTracker::new();
            for mut frame in frames {
                tracker.process_frame(&mut frame, ChoiceFrameMode::RelayAll);
            }
            assert!(tracker.has_usable_good());
            assert!(tracker.has_error_finish());
            assert!(tracker.all_finished());
            assert!(tracker.typed_choice_error().is_some());
        }
        // All choices error: no good half.
        let mut tracker = ChoiceTracker::new();
        let mut frame = json!({"choices": [
            {"index": 0, "delta": {"content": "x"}, "finish_reason": "error"},
            {"index": 1, "delta": {}, "finish_reason": "error"}]});
        tracker.process_frame(&mut frame, ChoiceFrameMode::RelayAll);
        assert!(!tracker.has_usable_good());
        // Content on a choice that then error-finishes
        // is revoked; a clean sibling keeps the verdict.
        let mut tracker = ChoiceTracker::new();
        for mut frame in [
            json!({"choices": [{"index": 0, "delta": {"content": "x"}}]}),
            json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "error"}]}),
        ] {
            tracker.process_frame(&mut frame, ChoiceFrameMode::RelayAll);
        }
        assert!(!tracker.has_usable_good());
    }

    #[test]
    fn choice_tracker_split_typed_error_both_orders_wave86() {
        // Wave 86 batch A: the typed error object and
        // the error finish split across frames, either
        // order, classify as the stated 429 with its
        // wait; the late object is a preserved upgrade.
        let stated = json!({"choices": [{"index": 0, "delta": {},
            "error": {"message": "slow down", "type": "rate_limit_error", "retry_after": 120}}]});
        let finish = json!({"choices": [{"index": 0, "delta": {},
            "finish_reason": "error"}]});
        for frames in [vec![stated.clone(), finish.clone()], vec![finish, stated]] {
            let mut tracker = ChoiceTracker::new();
            let mut last = ChoiceFrameOutcome::default();
            for mut frame in frames {
                last = tracker.process_frame(&mut frame, ChoiceFrameMode::RelayAll);
                assert!(!last.all_choices_stripped, "{frame}");
            }
            let typed = tracker.typed_choice_error().expect("typed remembered");
            assert_eq!(crate::in_stream_error_status(&typed).0, 429);
            assert_eq!(
                crate::in_stream_error_status(&typed).1,
                Some(Duration::from_secs(120))
            );
            assert!(last.typed_error.is_some() || last.typed_upgrade);
        }
    }

    #[test]
    fn choice_tracker_terminal_lock_strips_wave86() {
        // Wave 86 batch A: a duplicate error terminal
        // after clean finishes strips whole (usage
        // included by the caller dropping the frame);
        // post-finish deltas strip while a sibling is
        // live; pure usage frames pass untouched.
        let mut tracker = ChoiceTracker::new();
        let mut frame = json!({"choices": [
            {"index": 0, "delta": {"content": "a"}, "finish_reason": "stop"},
            {"index": 1, "delta": {"content": "b"}, "finish_reason": null}]});
        tracker.process_frame(&mut frame, ChoiceFrameMode::RelayAll);
        // Post-finish delta for choice 0 beside live
        // choice 1: only the live entry remains.
        let mut frame = json!({"choices": [
            {"index": 0, "delta": {"content": "POST"}, "finish_reason": "error",
             "error": {"message": "late", "type": "rate_limit_error"}},
            {"index": 1, "delta": {"content": "more"}, "finish_reason": "stop"}]});
        let outcome = tracker.process_frame(&mut frame, ChoiceFrameMode::RelayAll);
        assert!(!outcome.all_choices_stripped);
        assert!(!outcome.error_finish, "duplicate error terminal ignored");
        assert_eq!(frame["choices"].as_array().map(Vec::len), Some(1));
        assert_eq!(frame["choices"][0]["index"], json!(1));
        assert!(tracker.has_usable_good() && !tracker.has_error_finish());
        // Duplicate terminal with inflated usage: every
        // choice strips, caller drops the frame whole.
        let mut frame = json!({"choices": [
            {"index": 0, "delta": {}, "finish_reason": "error"}],
            "usage": {"prompt_tokens": 999, "completion_tokens": 999}});
        let outcome = tracker.process_frame(&mut frame, ChoiceFrameMode::RelayAll);
        assert!(outcome.all_choices_stripped);
        assert!(!tracker.has_error_finish());
        // Pure trailing usage is not a choice frame.
        let mut frame = json!({"choices": [],
            "usage": {"prompt_tokens": 3, "completion_tokens": 1}});
        let outcome = tracker.process_frame(&mut frame, ChoiceFrameMode::RelayAll);
        assert!(!outcome.all_choices_stripped);
    }

    #[test]
    fn choice_tracker_single_choice_strips_error_choice_wave86() {
        // Wave 86 batch A: single-choice surfaces strip
        // the error choice in any order so the good
        // sibling converts; the verdict still records.
        let mut tracker = ChoiceTracker::new();
        let mut frame = json!({"choices": [
            {"index": 0, "delta": {}, "finish_reason": "error",
             "error": {"message": "slow down", "type": "rate_limit_error"}},
            {"index": 1, "delta": {"content": "real"}, "finish_reason": "stop"}]});
        let outcome = tracker.process_frame(&mut frame, ChoiceFrameMode::SingleChoice);
        assert!(outcome.error_finish && outcome.usable_good);
        assert_eq!(frame["choices"].as_array().map(Vec::len), Some(1));
        assert_eq!(frame["choices"][0]["index"], json!(1));
    }

    #[test]
    fn anthropic_shapeless_bodies_are_not_usable() {
        for body in [
            json!({"type": "message", "content": []}),
            json!({"type": "message", "content": [{"type": "text", "text": ""}]}),
            json!({"type": "message", "content": [
                {"type": "tool_use", "id": "tu1", "name": "", "input": {}}]}),
            json!({"type": "message", "content": [
                {"type": "redacted_thinking", "data": ""}]}),
            json!({"type": "error", "error": {"message": "x"}}),
            json!({}),
        ] {
            assert!(!anthropic_body_usable(&body), "{body}");
        }
    }

    #[test]
    fn anthropic_real_blocks_are_usable() {
        for body in [
            json!({"type": "message", "content": [{"type": "text", "text": "hi"}]}),
            json!({"type": "message", "content": [
                {"type": "tool_use", "id": "tu1", "name": "f", "input": {}}]}),
            json!({"type": "message", "content": [
                {"type": "redacted_thinking", "data": "opaque"}]}),
            json!({"type": "message", "content": [
                {"type": "thinking", "thinking": "hmm"}]}),
            json!({"type": "message", "content": [
                {"type": "web_search_tool_result", "content": [{"title": "t"}]}]}),
        ] {
            assert!(anthropic_body_usable(&body), "{body}");
        }
    }

    #[test]
    fn anthropic_delta_needs_a_payload_field() {
        for delta in [
            json!({"type": "text_delta", "text": ""}),
            json!({"type": "text_delta"}),
            json!({"type": "garbage", "whatever": 1}),
            json!({}),
            json!("not an object"),
        ] {
            assert!(!anthropic_delta_usable(&delta), "{delta}");
        }
        for delta in [
            json!({"type": "text_delta", "text": "hi"}),
            json!({"type": "thinking_delta", "thinking": "hmm"}),
            json!({"type": "input_json_delta", "partial_json": "{\"x\""}),
            json!({"type": "citations_delta", "citation": {"type": "char_location"}}),
        ] {
            assert!(anthropic_delta_usable(&delta), "{delta}");
        }
    }

    #[test]
    fn gemini_shapeless_and_blocked_bodies_are_not_usable() {
        for body in [
            json!({}),
            json!({"candidates": []}),
            json!({"candidates": [{"content": {"role": "model", "parts": []},
                                    "finishReason": "STOP"}]}),
            json!({"candidates": [{"content": {"parts": [{"text": ""}]},
                                    "finishReason": "STOP"}]}),
            json!({"candidates": [{"content": {"parts": [
                {"thoughtSignature": "sig"}]}, "finishReason": "STOP"}]}),
            json!({"candidates": [{"content": {"parts": [
                {"functionCall": {"name": "", "args": {}}}]}}]}),
            // Blocked prompt: feedback, no candidate.
            json!({"promptFeedback": {"blockReason": "SAFETY"}}),
            // Wave 78 audit: a safety block beside a usable
            // candidate is still a block — the stream path
            // terminal-errors on it; the JSON body used to
            // book success.
            json!({"promptFeedback": {"blockReason": "SAFETY"},
                   "candidates": [{"content": {"parts": [{"text": "hi"}]},
                                   "finishReason": "STOP"}]}),
            json!({"usageMetadata": {"promptTokenCount": 3,
                                      "candidatesTokenCount": 0}}),
            // The second candidate is never read by conversion.
            json!({"candidates": [
                {"content": {"parts": []}, "finishReason": "STOP"},
                {"content": {"parts": [{"text": "hi"}]}}
            ]}),
        ] {
            assert!(!gemini_body_usable(&body), "{body}");
        }
    }

    #[test]
    fn gemini_thought_tool_and_media_parts_are_usable() {
        for body in [
            json!({"candidates": [{"content": {"parts": [{"text": "hi"}]}}]}),
            json!({"candidates": [{"content": {"parts": [
                {"text": "hmm", "thought": true}]}}]}),
            json!({"candidates": [{"content": {"parts": [
                {"functionCall": {"name": "f", "args": {}}}]}}]}),
            json!({"candidates": [{"content": {"parts": [
                {"inlineData": {"mimeType": "image/png", "data": "AAAA"}}]}}]}),
            json!({"candidates": [{"content": {"parts": [
                {"fileData": {"mimeType": "image/png",
                              "fileUri": "https://example.test/x.png"}}]}}]}),
        ] {
            assert!(gemini_body_usable(&body), "{body}");
        }
    }

    #[test]
    fn ollama_shapeless_and_error_bodies_are_not_usable() {
        for body in [
            json!({}),
            json!({"message": {"role": "assistant", "content": ""}, "done": true,
                   "done_reason": "stop", "prompt_eval_count": 3, "eval_count": 0}),
            json!({"message": {"role": "assistant", "content": "",
                                "tool_calls": [{"function": {"name": "",
                                                              "arguments": {}}}]}}),
            json!({"error": "model not found"}),
            json!({"error": "boom",
                   "message": {"role": "assistant", "content": "hi"}}),
            json!({"response": "generate shape, not chat", "done": true}),
        ] {
            assert!(!ollama_body_usable(&body), "{body}");
        }
    }

    #[test]
    fn whitespace_only_text_reasoning_refusal_are_not_usable() {
        // Wave 72 audit: non-empty was not non-blank, so a
        // whitespace-only answer counted as usable payload
        // and committed streams / booked successes / pinned
        // cache entries with no answer in them. Text,
        // reasoning, and refusal carriers must carry
        // non-whitespace; tool-call, audio, and verbatim
        // carriers keep the non-empty rule (their payload is
        // opaque, and a whitespace argument fragment can be
        // a real continuation).
        for body in [
            json!({"choices": [{"delta": {"content": "  \n\t "}}]}),
            json!({"choices": [{"message": {"content": " "},
                                "finish_reason": "stop"}]}),
            json!({"choices": [{"delta": {"content": [
                {"type": "text", "text": "  "}]}}]}),
            json!({"choices": [{"delta": {"reasoning_content": " \n"}}]}),
            json!({"choices": [{"delta": {"reasoning": " "}}]}),
            json!({"choices": [{"message": {"refusal": "  "}}]}),
            json!({"choices": [{"text": " \t"}]}),
        ] {
            assert!(!openai_body_usable(&body), "{body}");
        }
        for body in [
            json!({"type": "message", "content": [{"type": "text", "text": "  "}]}),
            json!({"type": "message", "content": [
                {"type": "thinking", "thinking": " \n"}]}),
        ] {
            assert!(!anthropic_body_usable(&body), "{body}");
        }
        assert!(!anthropic_delta_usable(
            &json!({"type": "text_delta", "text": " "})
        ));
        assert!(!anthropic_delta_usable(
            &json!({"type": "thinking_delta", "thinking": "\n"})
        ));
        assert!(!gemini_body_usable(&json!({"candidates": [
            {"content": {"parts": [{"text": "  "}]}, "finishReason": "STOP"}]})));
        assert!(!gemini_body_usable(&json!({"candidates": [
            {"content": {"parts": [{"text": " ", "thought": true}]}}]})));
        assert!(!ollama_body_usable(&json!({
            "message": {"role": "assistant", "content": " \n"}, "done": true})));
        assert!(!ollama_body_usable(&json!({
            "message": {"role": "assistant", "content": "",
                        "thinking": " "}, "done": true})));
        // Unchanged carriers: opaque payload, non-empty rule.
        for body in [
            json!({"choices": [{"delta": {"tool_calls": [
                {"index": 0, "function": {"arguments": " "}}]}}]}),
            json!({"choices": [{"delta": {"audio": {"data": " "}}}]}),
            json!({"choices": [{"delta": {"redacted_thinking": " "}}]}),
        ] {
            assert!(openai_body_usable(&body), "{body}");
        }
        assert!(anthropic_delta_usable(
            &json!({"type": "input_json_delta", "partial_json": " "})
        ));
        // Text with whitespace around real content stays usable.
        assert!(openai_body_usable(
            &json!({"choices": [{"delta": {"content": " hi "}}]})
        ));
    }

    #[test]
    fn ollama_content_thinking_and_tool_calls_are_usable() {
        for body in [
            json!({"message": {"role": "assistant", "content": "hi"}}),
            json!({"message": {"role": "assistant", "content": "",
                                "thinking": "hmm"}}),
            json!({"message": {"role": "assistant", "content": "",
                                "tool_calls": [{"function": {"name": "f",
                                                              "arguments": {}}}]}}),
        ] {
            assert!(ollama_body_usable(&body), "{body}");
        }
    }

    #[test]
    fn impossible_usage_normalizes_and_unreadable_salvages() {
        // Wave 83 batch D audit case: cached 100 beside
        // prompt 10, reasoning 100 beside completion 5,
        // total 999 beside 15.
        let mut body = json!({
            "choices": [],
            "usage": {
                "prompt_tokens": 10,
                "completion_tokens": 5,
                "total_tokens": 999,
                "prompt_tokens_details": {"cached_tokens": 100, "cache_write_tokens": 100},
                "completion_tokens_details": {"reasoning_tokens": 100}
            }
        });
        normalize_body_usage(&mut body);
        assert_eq!(body["usage"]["prompt_tokens_details"]["cached_tokens"], 10);
        assert_eq!(
            body["usage"]["prompt_tokens_details"]["cache_write_tokens"],
            0
        );
        assert_eq!(
            body["usage"]["completion_tokens_details"]["reasoning_tokens"],
            5
        );
        assert_eq!(body["usage"]["total_tokens"], 15);
        let canonical = read_canonical_usage(&body["usage"]);
        assert_eq!(canonical.cache_read_input_tokens, 10);
        assert_eq!(canonical.reasoning_tokens, Some(5));

        // Float/string counts: the unreadable field drops
        // alone (wave 88 batch C), the readable side stays.
        for usage in [
            json!({"prompt_tokens": 10.5, "completion_tokens": 5}),
            json!({"prompt_tokens": "10", "completion_tokens": 5}),
        ] {
            let mut body = json!({"usage": usage});
            assert!(read_canonical_usage(&body["usage"]).unreadable);
            normalize_body_usage(&mut body);
            assert_eq!(body["usage"]["completion_tokens"], 5, "{body}");
            assert!(body["usage"].get("prompt_tokens").is_none(), "{body}");
        }
        // A wrong-typed detail container drops; its side stays.
        let mut body = json!({"usage": {
            "prompt_tokens": 10, "completion_tokens_details": "x"
        }});
        assert!(read_canonical_usage(&body["usage"]).unreadable);
        normalize_body_usage(&mut body);
        assert_eq!(body["usage"]["prompt_tokens"], 10, "{body}");
        assert!(
            body["usage"].get("completion_tokens_details").is_none(),
            "{body}"
        );
        // Nothing readable: strips whole.
        let mut body = json!({"usage": {
            "prompt_tokens": 10.5, "completion_tokens": "5", "total_tokens": 15
        }});
        normalize_body_usage(&mut body);
        assert!(body.get("usage").is_none(), "{body}");

        // Provably-zero spellings normalize to integer 0.
        let mut body = json!({"usage": {
            "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15,
            "prompt_tokens_details": {"cached_tokens": 0.0},
            "cache_read_input_tokens": "0"
        }});
        normalize_body_usage(&mut body);
        assert_eq!(body["usage"]["prompt_tokens_details"]["cached_tokens"], 0);
        assert_eq!(body["usage"]["cache_read_input_tokens"], 0);

        // Anthropic spelling: input excludes cache, so
        // cache_read above input is legitimate and stays.
        let mut body = json!({"usage": {
            "input_tokens": 10, "output_tokens": 5,
            "cache_read_input_tokens": 100,
            "cache_creation_input_tokens": 20,
            "cache_creation": {"ephemeral_5m_input_tokens": 100,
                               "ephemeral_1h_input_tokens": 100}
        }});
        normalize_body_usage(&mut body);
        assert_eq!(body["usage"]["input_tokens"], 10);
        assert_eq!(body["usage"]["cache_read_input_tokens"], 100);
        assert_eq!(
            body["usage"]["cache_creation"]["ephemeral_5m_input_tokens"],
            20
        );
        assert_eq!(
            body["usage"]["cache_creation"]["ephemeral_1h_input_tokens"],
            0
        );
        assert_eq!(
            read_canonical_usage(&body["usage"]).prompt_tokens,
            Some(130)
        );
    }
}
