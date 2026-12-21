//! Request/response translation, and the translator registry shape.
//!
//! The canonical body is OpenAI-shaped, so the OpenAI edge is the
//! identity function (plus canonical-extension stripping). Native
//! Anthropic/Gemini/Ollama upstreams convert in their own
//! `*_upstream` modules at the transport; this module is the
//! OpenAI-shaped seam.

use serde_json::Value;
use vibe_router_core::WireFormat;

use crate::common::normalize_tool_choice_for_openai;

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
    surface_tool_errors(&mut body);
    strip_canonical_extensions(&mut body);
    // Router-owned fields never reach an upstream (wave 79
    // batch C): `prompt_cache_key` made Groq 400 the whole
    // Codex request, and caching/affinity are the Router's.
    // The transport strips + signals them before shaping;
    // this is the identity path's own guarantee.
    if let Some(obj) = body.as_object_mut() {
        obj.remove("prompt_cache_key");
        obj.remove("safety_identifier");
    }
    // Accepted non-OpenAI `tool_choice` spellings (`any`,
    // `{type: auto}`, flat named/allowed) normalize to the
    // chat shape instead of forwarding verbatim (wave 33 M4).
    normalize_tool_choice_for_openai(&mut body);
    body
}

/// `tool_result.is_error` rides the canonical body as
/// `_vibe_is_error`, which stripping removes; OpenAI shape has no
/// `is_error` field to carry it instead, so surface the signal as
/// a `[tool error] ` text prefix before the marker is stripped.
/// Idempotent: content already carrying the prefix is left alone.
fn surface_tool_errors(body: &mut Value) {
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    for message in messages {
        if message.get("_vibe_is_error").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        match message.get_mut("content") {
            Some(Value::String(text)) => {
                if !text.starts_with("[tool error] ") && text != "[tool error]" {
                    *text = format!("[tool error] {text}");
                }
            }
            Some(Value::Array(parts)) => {
                let already = parts.first().is_some_and(|part| {
                    part.get("type").and_then(Value::as_str) == Some("text")
                        && part
                            .get("text")
                            .and_then(Value::as_str)
                            .is_some_and(|t| t.starts_with("[tool error]"))
                });
                if !already {
                    parts.insert(
                        0,
                        serde_json::json!({"type": "text", "text": "[tool error]"}),
                    );
                }
            }
            Some(content) if content.is_null() => {
                *content = Value::String("[tool error]".to_string());
            }
            _ => {}
        }
    }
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
    fn identity_normalizes_tool_choice_spellings() {
        // Wave 33 audit M4: validation accepts Anthropic /
        // Responses spellings (`any`, `{type: auto}`, flat named,
        // flat allowed_tools) but the OpenAI identity forwarded
        // them verbatim — invalid on an OpenAI-shaped upstream.
        let tools = serde_json::json!([
            {"type": "function", "function": {"name": "f"}},
            {"type": "custom", "custom": {"name": "c"}}
        ]);
        let run = |choice: Value| {
            let body = serde_json::json!({
                "model": "gpt", "messages": [], "tools": tools, "tool_choice": choice
            });
            translate_request(WireFormat::OpenAi, WireFormat::OpenAi, body, false)
        };
        assert_eq!(run(serde_json::json!("any"))["tool_choice"], "required");
        assert_eq!(
            run(serde_json::json!({"type": "auto"}))["tool_choice"],
            "auto"
        );
        assert_eq!(
            run(serde_json::json!({"type": "none"}))["tool_choice"],
            "none"
        );
        assert_eq!(
            run(serde_json::json!({"type": "any"}))["tool_choice"],
            "required"
        );
        // disable_parallel_tool_use maps to parallel_tool_calls.
        let out = run(serde_json::json!({"type": "auto", "disable_parallel_tool_use": true}));
        assert_eq!(out["tool_choice"], "auto");
        assert_eq!(out["parallel_tool_calls"], false);
        // Flat named spellings nest under their kind.
        assert_eq!(
            run(serde_json::json!({"type": "function", "name": "f"}))["tool_choice"],
            serde_json::json!({"type": "function", "function": {"name": "f"}})
        );
        assert_eq!(
            run(serde_json::json!({"type": "tool", "name": "f"}))["tool_choice"],
            serde_json::json!({"type": "function", "function": {"name": "f"}})
        );
        assert_eq!(
            run(serde_json::json!({"type": "custom", "name": "c"}))["tool_choice"],
            serde_json::json!({"type": "custom", "custom": {"name": "c"}})
        );
        // Flat allowed_tools nests into the chat shape, entries
        // nested under their kind.
        assert_eq!(
            run(
                serde_json::json!({"type": "allowed_tools", "mode": "required",
                "tools": [{"type": "function", "name": "f"},
                          {"type": "custom", "name": "c"}]})
            )["tool_choice"],
            serde_json::json!({"type": "allowed_tools", "allowed_tools": {
                "mode": "required",
                "tools": [{"type": "function", "function": {"name": "f"}},
                          {"type": "custom", "custom": {"name": "c"}}]}})
        );
        // Already OpenAI-shaped choices pass through untouched.
        let shaped = serde_json::json!({"type": "allowed_tools", "allowed_tools": {
            "mode": "auto", "tools": [{"type": "function", "function": {"name": "f"}}]}});
        assert_eq!(run(shaped.clone())["tool_choice"], shaped);
    }

    #[test]
    fn tool_choice_entry_type_and_named_kind_are_validated() {
        // Wave 33 audit M4: an allowed_tools entry with a bogus
        // or mismatched type, and a named choice whose kind
        // does not match the declared tool, were accepted and
        // forwarded verbatim.
        let tools = serde_json::json!([
            {"type": "function", "function": {"name": "f"}},
            {"type": "custom", "custom": {"name": "c"}},
            {"type": "web_search_preview", "name": "web"}
        ]);
        let validate = |choice: Value| {
            crate::common::validate_canonical_tool_choice(&serde_json::json!({
                "tools": tools, "tool_choice": choice
            }))
        };
        for bad in [
            serde_json::json!({"type": "allowed_tools", "mode": "auto",
                "tools": [{"type": "banana", "name": "f"}]}),
            serde_json::json!({"type": "allowed_tools", "mode": "auto",
                "tools": [{"name": "f"}]}),
            serde_json::json!({"type": "allowed_tools", "mode": "auto",
                "tools": [{"type": "custom", "name": "f"}]}),
            serde_json::json!({"type": "allowed_tools", "mode": 3,
                "tools": [{"type": "function", "name": "f"}]}),
            serde_json::json!({"type": "function", "function": {"name": "c"}}),
            serde_json::json!({"type": "custom", "custom": {"name": "f"}}),
            serde_json::json!({"type": "function", "function": {"name": "web"}}),
        ] {
            assert!(validate(bad.clone()).is_err(), "rejected: {bad}");
        }
        for good in [
            serde_json::json!({"type": "allowed_tools", "mode": "auto",
                "tools": [{"type": "function", "name": "f"},
                          {"type": "custom", "name": "c"}]}),
            serde_json::json!({"type": "allowed_tools", "allowed_tools": {
                "mode": "required",
                "tools": [{"type": "function", "function": {"name": "f"}}]}}),
            serde_json::json!({"type": "function", "function": {"name": "f"}}),
            serde_json::json!({"type": "custom", "custom": {"name": "c"}}),
            serde_json::json!({"type": "tool", "name": "f"}),
        ] {
            assert!(validate(good.clone()).is_ok(), "accepted: {good}");
        }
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
    fn tool_error_marker_survives_stripping_as_text_prefix() {
        // `tool_result.is_error` rides canonically as `_vibe_is_error`;
        // stripping it toward an OpenAI-shaped upstream must not drop
        // the signal, and a bare `is_error` field is not OpenAI shape.
        let body = serde_json::json!({
            "model": "gpt",
            "messages": [
                {"role": "tool", "tool_call_id": "c1", "content": "boom", "_vibe_is_error": true},
                {"role": "tool", "tool_call_id": "c2", "content": "fine"},
                {"role": "tool", "tool_call_id": "c3", "content": "[tool error] already", "_vibe_is_error": true},
                {"role": "tool", "tool_call_id": "c4", "content": [
                    {"type": "text", "text": "part boom"}
                ], "_vibe_is_error": true}
            ]
        });
        let out = translate_request(WireFormat::OpenAi, WireFormat::OpenAi, body, false);
        let msgs = out["messages"].as_array().unwrap();
        assert_eq!(msgs[0]["content"], "[tool error] boom", "{out}");
        assert_eq!(msgs[1]["content"], "fine", "{out}");
        assert_eq!(msgs[2]["content"], "[tool error] already", "{out}");
        assert_eq!(msgs[3]["content"][0]["text"], "[tool error]", "{out}");
        assert_eq!(msgs[3]["content"][1]["text"], "part boom", "{out}");
        for msg in msgs {
            assert!(msg.get("_vibe_is_error").is_none(), "{out}");
            assert!(msg.get("is_error").is_none(), "{out}");
        }
    }

    #[test]
    fn only_openai_edge_resolves() {
        assert!(translator_for(WireFormat::OpenAi, WireFormat::OpenAi).is_some());
    }
}
