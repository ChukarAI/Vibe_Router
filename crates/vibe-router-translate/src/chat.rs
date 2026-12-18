//! Request/response translation, and the translator registry shape.
//!
//! v0.1 speaks OpenAI format in and out, so both directions are the identity
//! function. The point of this module is the seam: a `Translator` is a pair of
//! converters selected by (client format, provider format), and adding
//! Anthropic or Gemini later means registering a pair here — the router,
//! server and health layers never learn the names of formats.

use serde_json::Value;
use vibe_router_core::WireFormat;

/// Translate a client request body toward the provider.
///
/// Identity while both sides are OpenAI. Also the place where
/// `stream_options` is ensured for streaming requests so usage arrives on
/// the final chunk — providers differ on whether an absent `include_usage`
/// means usage on the last chunk or nowhere, and asking explicitly is the
/// only portable behaviour.
pub fn translate_request(
    from: WireFormat,
    to: WireFormat,
    mut body: Value,
    streaming: bool,
) -> Value {
    assert_eq!(
        (from, to),
        (WireFormat::OpenAi, WireFormat::OpenAi),
        "v0.1 translates only openai→openai"
    );
    if streaming && body.get("stream_options").is_none() {
        body["stream_options"] = serde_json::json!({ "include_usage": true });
    }
    strip_canonical_extensions(&mut body);
    body
}

/// Remove `_vibe_*` canonical-extension fields (see the crate root)
/// before an OpenAI-shaped upstream sees the body: they exist so an
/// Anthropic upstream can reconstruct what OpenAI shape cannot
/// express, and an OpenAI-shaped provider must never receive them.
/// Targeted at the locations the converters write — top level,
/// messages, content parts, tool calls, tool definitions — so a
/// tool's parameter schema that legitimately names a `_vibe_*`
/// property is not mutilated.
/// Strip `_vibe_*` canonical extensions from a client-supplied
/// OpenAI-shaped body at ingress. The markers are router-internal:
/// a client forging `_vibe_anthropic_blocks` / `_vibe_thinking` /
/// `_vibe_anthropic_tool` would otherwise have them honoured
/// verbatim by an Anthropic-shaped upstream. The server sets the
/// legitimate markers (judge retry, anthropic-beta) only after
/// this strip, from headers.
pub fn strip_canonical_extensions(body: &mut Value) {
    fn strip_obj(value: &mut Value) {
        if let Some(obj) = value.as_object_mut() {
            obj.retain(|key, _| !key.starts_with("_vibe_"));
        }
    }
    strip_obj(body);
    if let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) {
        for message in messages {
            strip_obj(message);
            if let Some(parts) = message.get_mut("content").and_then(Value::as_array_mut) {
                for part in parts {
                    strip_obj(part);
                }
            }
            if let Some(calls) = message.get_mut("tool_calls").and_then(Value::as_array_mut) {
                for call in calls {
                    strip_obj(call);
                }
            }
        }
    }
    if let Some(tools) = body.get_mut("tools").and_then(Value::as_array_mut) {
        for tool in tools {
            strip_obj(tool);
        }
    }
}

/// A request+response converter pair for one (source, target) format edge.
///
/// Only the request direction has a concrete function in v0.1; responses are
/// byte-forwarded because the client and provider formats match. When a
/// second format lands, `translate_response` joins this struct and the SSE
/// path starts running chunks through it instead of relaying frames.
#[derive(Clone, Copy)]
pub struct Translator {
    pub from: WireFormat,
    pub to: WireFormat,
    pub request: fn(WireFormat, WireFormat, Value, bool) -> Value,
}

/// The identity translator registered for openai→openai.
pub const OPENAI_IDENTITY: Translator = Translator {
    from: WireFormat::OpenAi,
    to: WireFormat::OpenAi,
    request: translate_request,
};

/// Pick the translator for a format edge. v0.1: only identity exists.
pub fn translator_for(from: WireFormat, to: WireFormat) -> Option<Translator> {
    matches!((from, to), (WireFormat::OpenAi, WireFormat::OpenAi)).then_some(OPENAI_IDENTITY)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_preserves_body() {
        let body =
            serde_json::json!({"model": "gpt", "messages": [{"role": "user", "content": "x"}]});
        let out = translate_request(WireFormat::OpenAi, WireFormat::OpenAi, body.clone(), false);
        assert_eq!(out, body);
    }

    #[test]
    fn streaming_gets_usage_options_added() {
        let body = serde_json::json!({"model": "gpt", "stream": true});
        let out = translate_request(WireFormat::OpenAi, WireFormat::OpenAi, body, true);
        assert_eq!(out["stream_options"]["include_usage"], Value::Bool(true));
    }

    #[test]
    fn explicit_stream_options_are_kept() {
        let body = serde_json::json!({"model": "gpt", "stream_options": {"include_usage": false}});
        let out = translate_request(WireFormat::OpenAi, WireFormat::OpenAi, body, true);
        assert_eq!(out["stream_options"]["include_usage"], Value::Bool(false));
    }

    #[test]
    fn canonical_extensions_are_stripped_toward_openai_upstreams() {
        // `_vibe_*` fields preserve Anthropic detail for Anthropic
        // upstreams; an OpenAI-shaped upstream must never see them.
        let body = serde_json::json!({
            "model": "gpt",
            "_vibe_thinking": {"type": "enabled", "budget_tokens": 4096},
            "messages": [{
                "role": "assistant",
                "content": "",
                "reasoning_content": "hmm",
                "_vibe_thinking_blocks": [{"type": "thinking", "thinking": "hmm", "signature": "s"}],
                "_vibe_turn": 0
            }],
            "tools": [{
                "type": "function",
                "function": {"name": "f", "parameters": {"type": "object", "properties": {"_vibe_x": {"type": "string"}}}},
                "_vibe_anthropic_tool": {"type": "web_search_20250305", "name": "web_search"}
            }]
        });
        let out = translate_request(WireFormat::OpenAi, WireFormat::OpenAi, body, false);
        assert!(out.get("_vibe_thinking").is_none(), "{out}");
        assert!(out["messages"][0].get("_vibe_thinking_blocks").is_none());
        assert!(out["messages"][0].get("_vibe_turn").is_none());
        // Standard-ish extensions stay: OpenAI-shaped upstreams may
        // honour reasoning_content, and a schema property that
        // happens to start with `_vibe_` is the client's own.
        assert_eq!(out["messages"][0]["reasoning_content"], "hmm");
        assert!(out["tools"][0].get("_vibe_anthropic_tool").is_none());
        assert!(out["tools"][0]["function"]["parameters"]["properties"]
            .get("_vibe_x")
            .is_some());
    }

    #[test]
    fn only_openai_edge_resolves() {
        assert!(translator_for(WireFormat::OpenAi, WireFormat::OpenAi).is_some());
    }
}
