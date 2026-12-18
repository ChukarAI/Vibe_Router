//! Usable-payload predicates for completion bodies and stream chunks.
//!
//! One definition, shared by every layer that must tell a real
//! completion from a shapeless 2xx: the transport's stream verdict
//! and JSON shape gate, the server relay's completion/cache gate,
//! and the prompt cache's worth-replaying test. It lives in core
//! because providers, server, and cache all depend downward on
//! core and on nothing of each other's.
//!
//! "Usable" means payload a client can act on: non-empty text /
//! reasoning / refusal, a tool or function call carrying a name,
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

/// A content value: a non-empty string, or a parts array with at
/// least one usable part.
fn content_value_usable(v: Option<&Value>) -> bool {
    match v {
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(parts)) => parts.iter().any(content_part_usable),
        _ => false,
    }
}

/// One content part (`{"type":"text","text":…}`,
/// `{"type":"image_url",…}`, audio/file parts, Anthropic-shaped
/// blocks riding in a parts array). A part whose payload fields
/// are all empty/missing is envelope, not content.
fn content_part_usable(part: &Value) -> bool {
    if non_empty_str(part.get("text"))
        || non_empty_str(part.get("refusal"))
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
        || non_empty_str(msg.get("reasoning_content"))
        || non_empty_str(msg.get("reasoning"))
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
    if non_empty_str(choice.get("text")) {
        return true;
    }
    choice.get("delta").is_some_and(message_like_usable)
        || choice.get("message").is_some_and(message_like_usable)
}

/// An OpenAI-shaped body/chunk: any choice with usable payload.
/// Usage-only chunks (`choices: []`) and shapeless choices
/// (`{"choices":[{}]}`) are not usable.
pub fn openai_body_usable(body: &Value) -> bool {
    body.get("choices")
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
            non_empty_str(block.get("text"))
                || block
                    .get("citations")
                    .and_then(Value::as_array)
                    .is_some_and(|c| !c.is_empty())
        }
        "thinking" => non_empty_str(block.get("thinking")),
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
    body.get("content")
        .and_then(Value::as_array)
        .is_some_and(|blocks| blocks.iter().any(anthropic_block_usable))
}

/// The inner `delta` of an Anthropic `content_block_delta`: usable
/// only when it carries non-empty text/thinking/partial_json or a
/// citation. A garbage or empty delta is not content, however the
/// frame was labelled.
pub fn anthropic_delta_usable(delta: &Value) -> bool {
    if non_empty_str(delta.get("text"))
        || non_empty_str(delta.get("thinking"))
        || non_empty_str(delta.get("partial_json"))
    {
        return true;
    }
    delta
        .get("citation")
        .is_some_and(|c| c.as_object().is_some_and(|o| !o.is_empty()))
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
}
