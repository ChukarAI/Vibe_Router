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
//! completion, however clean the HTTP status looked. A model that
//! truly returns only a finish reason with empty content is
//! therefore a failure here, consistent with the terminal-only
//! (`[DONE]` / `message_stop` with nothing before it) precedent:
//! booking it as success poisons health, the usage ledger, and
//! the stream cache with an empty answer.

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

/// A tool/function call entry: usable when it names the function,
/// carries an id, or carries argument text. An entry with only an
/// index/type is a header the provider may still fill in — on its
/// own it is not a call.
fn tool_call_usable(call: &Value) -> bool {
    if non_empty_str(call.get("id")) {
        return true;
    }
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
        _ => false,
    }
}

/// An OpenAI-shaped body/chunk: any choice with usable payload.
/// Usage-only chunks (`choices: []`) and shapeless choices
/// (`{"choices":[{}]}`) are not usable, and neither is a body
/// stating a top-level error beside its payload.
pub fn openai_body_usable(body: &Value) -> bool {
    !body_has_top_level_error(body)
        && body
            .get("choices")
            .and_then(Value::as_array)
            .is_some_and(|choices| choices.iter().any(openai_choice_usable))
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
        if non_empty_str(call.get("name"))
            || non_empty_str(call.get("id"))
            || call
                .get("args")
                .and_then(Value::as_object)
                .is_some_and(|args| !args.is_empty())
        {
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
/// are usable; a blocked prompt (`promptFeedback.blockReason`
/// with no candidate), a finish-reason-only candidate, and a
/// usage-only chunk are not.
pub fn gemini_body_usable(body: &Value) -> bool {
    !body_has_top_level_error(body)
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
/// naming its function (or carrying arguments). An `error` line,
/// a `done: true` envelope with an empty message, and a
/// usage-only terminal line are not usable.
pub fn ollama_body_usable(body: &Value) -> bool {
    if body_has_top_level_error(body) {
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
                non_empty_str(call.get("id"))
                    || call.get("function").is_some_and(|function| {
                        non_empty_str(function.get("name"))
                            || function
                                .get("arguments")
                                .and_then(Value::as_object)
                                .is_some_and(|args| !args.is_empty())
                            || non_empty_str(function.get("arguments"))
                    })
            })
        })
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
                {"index": 0, "function": {"arguments": "{\"x\":1}"}}]}}]}),
            json!({"choices": [{"delta": {"tool_calls": [
                {"index": 0, "id": "call_1"}]}}]}),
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
}
