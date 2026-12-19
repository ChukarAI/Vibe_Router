//! Translation conformance suite (wave 32 batch D).
//!
//! Table-driven fixtures over the canonical (OpenAI-shaped) body
//! toward each native upstream shape (Anthropic / Gemini /
//! Ollama), plus Anthropic/Responses ingress tables and usage
//! extras. Every case declares its expected outcome per shape;
//! a conversion that succeeds where the table says `Err` (or
//! vice versa) fails the suite, so a fidelity gap cannot reopen
//! silently.
//!
//! Invariants checked on every successful conversion:
//! * no `_vibe_*` key leaks into any native shape (schema
//!   subtrees are exempt: a tool parameter may legitimately be
//!   named `_vibe_*`);
//! * a `required`/`any`/named `tool_choice` in the input means
//!   the output carries a non-empty tool list (the constraint
//!   was honoured, not downgraded to `auto`);
//! * declared known loss (`KnownLoss`) really is lost in that
//!   shape — and only there: `cache_control` / `strict` toward
//!   Gemini/Ollama are the deliberate known loss (rejecting
//!   them would block Claude Code failover; a cache breakpoint
//!   is a cost hint, not a semantic constraint).

use serde_json::{json, Value};
use vibe_router_translate::{
    anthropic_to_openai_request, anthropic_to_openai_response, gemini_to_openai_response,
    openai_chunk_to_anthropic_events, openai_to_anthropic_request, openai_to_anthropic_response,
    openai_to_gemini_request, openai_to_ollama_request, openai_to_responses_response,
    responses_to_openai_request, AnthropicStreamState, AnthropicToOpenAiStream,
};

#[derive(Clone, Copy, Debug)]
enum Expect {
    /// Conversion succeeds, nothing declared lost.
    Ok,
    /// Conversion succeeds with the named fields dropped
    /// (declared known loss; the fields must be absent).
    KnownLoss(&'static [&'static str]),
    /// Conversion fails loudly; the error contains this text.
    Err(&'static str),
}

struct Case {
    name: &'static str,
    canonical: Value,
    anthropic: Expect,
    gemini: Expect,
    ollama: Expect,
}

fn base() -> Value {
    json!({
        "model": "m",
        "max_tokens": 1024,
        "messages": [{"role": "user", "content": "hi"}]
    })
}

fn with_tools() -> Value {
    let mut body = base();
    body["tools"] = json!([
        {"type": "function", "function": {"name": "f", "description": "d",
            "parameters": {"type": "object", "properties": {}}}},
        {"type": "function", "function": {"name": "g", "description": "d",
            "parameters": {"type": "object", "properties": {}}}}
    ]);
    body
}

fn mutated(mut body: Value, key: &str, value: Value) -> Value {
    body[key] = value;
    body
}

fn cases() -> Vec<Case> {
    use Expect::{Err, KnownLoss, Ok};
    vec![
        Case {
            name: "plain",
            canonical: base(),
            anthropic: Ok,
            gemini: Ok,
            ollama: Ok,
        },
        // -- tool_choice validation (shared) -------------------
        Case {
            name: "required without tools",
            canonical: mutated(base(), "tool_choice", json!("required")),
            anthropic: Err("without declared tools"),
            gemini: Err("without declared tools"),
            ollama: Err("without declared tools"),
        },
        Case {
            name: "any without tools",
            canonical: mutated(base(), "tool_choice", json!("any")),
            anthropic: Err("without declared tools"),
            gemini: Err("without declared tools"),
            ollama: Err("without declared tools"),
        },
        Case {
            name: "named without tools",
            canonical: mutated(
                base(),
                "tool_choice",
                json!({"type": "function", "function": {"name": "f"}}),
            ),
            anthropic: Err("undeclared tool"),
            gemini: Err("undeclared tool"),
            ollama: Err("undeclared tool"),
        },
        Case {
            name: "named undeclared tool",
            canonical: mutated(
                with_tools(),
                "tool_choice",
                json!({"type": "function", "function": {"name": "ghost"}}),
            ),
            anthropic: Err("undeclared tool"),
            gemini: Err("undeclared tool"),
            ollama: Err("undeclared tool"),
        },
        Case {
            name: "required with tools",
            canonical: mutated(with_tools(), "tool_choice", json!("required")),
            anthropic: Ok,
            gemini: Ok,
            // Ollama has no required spelling at all.
            ollama: Err("tool_choice: required"),
        },
        Case {
            name: "named declared tool",
            canonical: mutated(
                with_tools(),
                "tool_choice",
                json!({"type": "function", "function": {"name": "f"}}),
            ),
            anthropic: Ok,
            gemini: Ok,
            ollama: Err("named `tool_choice`"),
        },
        Case {
            name: "allowed_tools declared",
            canonical: mutated(
                with_tools(),
                "tool_choice",
                json!({"type": "allowed_tools", "mode": "required",
                       "tools": [{"type": "function", "name": "f"}]}),
            ),
            anthropic: Ok,
            gemini: Ok,
            ollama: Err("named `tool_choice`"),
        },
        Case {
            name: "allowed_tools undeclared",
            canonical: mutated(
                with_tools(),
                "tool_choice",
                json!({"type": "allowed_tools", "mode": "auto",
                       "tools": [{"type": "function", "name": "ghost"}]}),
            ),
            anthropic: Err("undeclared tool"),
            gemini: Err("undeclared tool"),
            ollama: Err("undeclared tool"),
        },
        Case {
            name: "auto without tools is a no-op",
            canonical: mutated(base(), "tool_choice", json!("auto")),
            anthropic: Ok,
            gemini: Ok,
            ollama: Ok,
        },
        // -- non-function / duplicate / schema -----------------
        Case {
            name: "non-function tool",
            canonical: mutated(base(), "tools", json!([{"type": "web_search_preview"}])),
            anthropic: Err("web_search_preview"),
            gemini: Err("web_search_preview"),
            ollama: Err("web_search_preview"),
        },
        Case {
            name: "duplicate tool names",
            canonical: mutated(
                base(),
                "tools",
                json!([
                    {"type": "function", "function": {"name": "f", "parameters": {}}},
                    {"type": "function", "function": {"name": "f", "parameters": {}}}
                ]),
            ),
            anthropic: Err("duplicate tool name"),
            gemini: Err("duplicate tool name"),
            ollama: Err("duplicate tool name"),
        },
        Case {
            name: "non-object tool schema",
            canonical: mutated(
                base(),
                "tools",
                json!([{"type": "function",
                        "function": {"name": "f", "parameters": "nope"}}]),
            ),
            anthropic: Err("must be a JSON object"),
            gemini: Err("must be a JSON object"),
            ollama: Err("must be a JSON object"),
        },
        // -- inexpressible fields ------------------------------
        Case {
            name: "modalities beyond text",
            canonical: mutated(base(), "modalities", json!(["text", "audio"])),
            anthropic: Err("modalities"),
            gemini: Err("modalities"),
            ollama: Err("modalities"),
        },
        Case {
            name: "modalities text only",
            canonical: mutated(base(), "modalities", json!(["text"])),
            anthropic: Ok,
            gemini: Ok,
            ollama: Ok,
        },
        Case {
            name: "audio output config",
            canonical: mutated(base(), "audio", json!({"voice": "alloy"})),
            anthropic: Err("audio"),
            gemini: Err("audio"),
            ollama: Err("audio"),
        },
        Case {
            name: "prediction",
            canonical: mutated(
                base(),
                "prediction",
                json!({"type": "content", "content": "x"}),
            ),
            anthropic: Err("prediction"),
            gemini: Err("prediction"),
            ollama: Err("prediction"),
        },
        Case {
            name: "verbosity low",
            canonical: mutated(base(), "verbosity", json!("low")),
            anthropic: Err("verbosity"),
            gemini: Err("verbosity"),
            ollama: Err("verbosity"),
        },
        Case {
            name: "verbosity medium is the default",
            canonical: mutated(base(), "verbosity", json!("medium")),
            anthropic: Ok,
            gemini: Ok,
            ollama: Ok,
        },
        Case {
            name: "safety_identifier",
            canonical: mutated(base(), "safety_identifier", json!("user-1")),
            anthropic: Err("safety_identifier"),
            gemini: Err("safety_identifier"),
            ollama: Err("safety_identifier"),
        },
        Case {
            name: "prompt_cache_key",
            canonical: mutated(base(), "prompt_cache_key", json!("k")),
            anthropic: Err("prompt_cache_key"),
            gemini: Err("prompt_cache_key"),
            ollama: Err("prompt_cache_key"),
        },
        Case {
            name: "service_tier flex",
            canonical: mutated(base(), "service_tier", json!("flex")),
            anthropic: Err("service_tier"),
            gemini: Err("service_tier"),
            ollama: Err("service_tier"),
        },
        Case {
            name: "service_tier auto",
            canonical: mutated(base(), "service_tier", json!("auto")),
            anthropic: Ok,
            gemini: Ok,
            ollama: Ok,
        },
        Case {
            name: "service_tier standard_only",
            canonical: mutated(base(), "service_tier", json!("standard_only")),
            anthropic: Ok,
            gemini: Err("service_tier"),
            ollama: Err("service_tier"),
        },
        Case {
            name: "preserved anthropic fields bag",
            canonical: mutated(
                base(),
                "_vibe_anthropic_fields",
                json!({"inference_geo": "us", "speed": "fast"}),
            ),
            anthropic: Ok,
            gemini: Err("preserved Anthropic"),
            ollama: Err("preserved Anthropic"),
        },
        // -- declared known loss: cache_control / strict -------
        Case {
            name: "cache_control and strict (Claude Code shape)",
            canonical: {
                let mut body = with_tools();
                body["messages"] = json!([{"role": "user", "content": [
                    {"type": "text", "text": "hi",
                     "cache_control": {"type": "ephemeral"}}
                ]}]);
                body["tools"][0]["cache_control"] = json!({"type": "ephemeral"});
                body["tools"][0]["function"]["strict"] = json!(true);
                body
            },
            anthropic: Ok,
            gemini: KnownLoss(&["cache_control", "strict"]),
            ollama: KnownLoss(&["cache_control", "strict"]),
        },
        // -- history shapes ------------------------------------
        Case {
            name: "gemini duplicate tool_call_id",
            canonical: {
                let mut body = with_tools();
                body["messages"] = json!([
                    {"role": "user", "content": "hi"},
                    {"role": "assistant", "content": null, "tool_calls": [
                        {"id": "c1", "type": "function",
                         "function": {"name": "f", "arguments": "{}"}},
                        {"id": "c1", "type": "function",
                         "function": {"name": "g", "arguments": "{}"}}
                    ]},
                    {"role": "tool", "tool_call_id": "c1", "content": "ok"}
                ]);
                body
            },
            anthropic: Ok,
            gemini: Err("duplicate tool_call_id"),
            ollama: Ok,
        },
        Case {
            name: "tool_result cache_control keeps block array",
            canonical: {
                let mut body = with_tools();
                body["messages"] = json!([
                    {"role": "user", "content": "hi"},
                    {"role": "assistant", "content": null, "tool_calls": [
                        {"id": "c1", "type": "function",
                         "function": {"name": "f", "arguments": "{}"}}
                    ]},
                    {"role": "tool", "tool_call_id": "c1", "content": [
                        {"type": "text", "text": "result",
                         "cache_control": {"type": "ephemeral"}}
                    ]}
                ]);
                body
            },
            anthropic: Ok,
            gemini: KnownLoss(&["cache_control"]),
            ollama: KnownLoss(&["cache_control"]),
        },
    ]
}

/// No `_vibe_*` key anywhere outside schema subtrees.
fn assert_no_vibe_leak(value: &Value, case: &str, shape: &str) {
    fn walk(value: &Value, case: &str, shape: &str) {
        match value {
            Value::Object(map) => {
                for (key, val) in map {
                    assert!(
                        !key.starts_with("_vibe_"),
                        "{case} toward {shape}: `_vibe_` leak via key `{key}` in {value}"
                    );
                    // A tool schema may legitimately name a
                    // `_vibe_*` property; do not descend.
                    if !matches!(
                        key.as_str(),
                        "parameters" | "input_schema" | "parametersJsonSchema" | "schema"
                    ) {
                        walk(val, case, shape);
                    }
                }
            }
            Value::Array(items) => {
                for item in items {
                    walk(item, case, shape);
                }
            }
            _ => {}
        }
    }
    walk(value, case, shape);
}

fn output_tool_count(shape: &str, out: &Value) -> usize {
    match shape {
        "Gemini" => out
            .get("tools")
            .and_then(Value::as_array)
            .map(|tools| {
                tools
                    .iter()
                    .filter_map(|t| t.get("functionDeclarations").and_then(Value::as_array))
                    .map(|decls| decls.len())
                    .sum()
            })
            .unwrap_or(0),
        _ => out
            .get("tools")
            .and_then(Value::as_array)
            .map(|tools| tools.len())
            .unwrap_or(0),
    }
}

fn choice_constrains_tools(canonical: &Value) -> bool {
    match canonical.get("tool_choice") {
        Some(Value::String(kind)) => matches!(kind.as_str(), "required" | "any"),
        Some(choice) => matches!(
            choice.get("type").and_then(Value::as_str),
            Some("function" | "custom" | "tool" | "allowed_tools" | "required" | "any")
        ),
        None => false,
    }
}

fn check(case: &Case, shape: &str, expect: Expect, result: Result<Value, String>) {
    match (expect, result) {
        (Expect::Err(needle), Err(err)) => {
            assert!(
                err.contains(needle),
                "{} toward {shape}: error {err:?} does not contain {needle:?}",
                case.name
            );
        }
        (Expect::Err(needle), Ok(out)) => {
            panic!(
                "{} toward {shape}: expected Err containing {needle:?}, got Ok {out}",
                case.name
            );
        }
        (Expect::Ok, Err(err)) => {
            panic!("{} toward {shape}: expected Ok, got Err {err:?}", case.name);
        }
        (Expect::KnownLoss(_), Err(err)) => {
            panic!(
                "{} toward {shape}: declared known loss must not block conversion, got Err {err:?}",
                case.name
            );
        }
        (Expect::Ok, Ok(out)) => {
            assert_no_vibe_leak(&out, case.name, shape);
            if choice_constrains_tools(&case.canonical) {
                assert!(
                    output_tool_count(shape, &out) > 0,
                    "{} toward {shape}: constraining tool_choice but no tools in {out}",
                    case.name
                );
            }
        }
        (Expect::KnownLoss(fields), Ok(out)) => {
            assert_no_vibe_leak(&out, case.name, shape);
            let serialized = out.to_string();
            for field in fields {
                assert!(
                    !serialized.contains(&format!("\"{field}\"")),
                    "{} toward {shape}: known loss `{field}` declared but present in {out}",
                    case.name
                );
            }
            if choice_constrains_tools(&case.canonical) {
                assert!(
                    output_tool_count(shape, &out) > 0,
                    "{} toward {shape}",
                    case.name
                );
            }
        }
    }
}

#[test]
fn canonical_to_native_conformance() {
    for case in cases() {
        check(
            &case,
            "Anthropic",
            case.anthropic,
            openai_to_anthropic_request(&case.canonical),
        );
        check(
            &case,
            "Gemini",
            case.gemini,
            openai_to_gemini_request(&case.canonical),
        );
        check(
            &case,
            "Ollama",
            case.ollama,
            openai_to_ollama_request(&case.canonical),
        );
    }
}

#[test]
fn anthropic_ingress_unknown_fields_bag_and_restore() {
    let body = json!({
        "model": "claude",
        "max_tokens": 1024,
        "messages": [{"role": "user", "content": "hi"}],
        "cache_control": {"type": "ephemeral", "ttl": "1h"},
        "inference_geo": "us",
        "speed": "fast",
        "diagnostics": {"previous_message_id": "msg_1"},
        "fallbacks": [{"model": "claude-small"}],
        "_vibe_forged": {"evil": true}
    });
    let canonical = anthropic_to_openai_request(&body).unwrap();
    let bag = &canonical["_vibe_anthropic_fields"];
    assert_eq!(bag["cache_control"]["ttl"], "1h", "{canonical}");
    assert_eq!(bag["inference_geo"], "us");
    assert_eq!(bag["speed"], "fast");
    assert_eq!(bag["diagnostics"]["previous_message_id"], "msg_1");
    assert_eq!(bag["fallbacks"][0]["model"], "claude-small");
    assert!(
        bag.get("_vibe_forged").is_none(),
        "forged marker bagged: {bag}"
    );
    assert_eq!(canonical["_vibe_require_anthropic_format"], true);

    // Restores toward an Anthropic upstream, no `_vibe_` leak.
    let restored = openai_to_anthropic_request(&canonical).unwrap();
    assert_eq!(restored["cache_control"]["ttl"], "1h", "{restored}");
    assert_eq!(restored["inference_geo"], "us");
    assert_eq!(restored["speed"], "fast");
    assert_eq!(restored["fallbacks"][0]["model"], "claude-small");
    assert_no_vibe_leak(&restored, "bag restore", "Anthropic");

    // Loud toward other native shapes, never silently dropped.
    assert!(openai_to_gemini_request(&canonical).is_err());
    assert!(openai_to_ollama_request(&canonical).is_err());
}

#[test]
fn anthropic_prewarm_round_trip_and_other_shapes_refuse() {
    // `max_tokens: 0` pre-warm: canonical marker +
    // require-anthropic, Anthropic upstream emits exactly 0
    // with no `_vibe_` leak, and the other native shapes
    // refuse the zero loudly instead of reinterpreting it.
    let body = json!({
        "model": "claude", "max_tokens": 0,
        "system": [{"type": "text", "text": "sys",
                    "cache_control": {"type": "ephemeral"}}],
        "messages": [{"role": "user", "content": "hi"}]
    });
    let canonical = anthropic_to_openai_request(&body).unwrap();
    assert_eq!(canonical["max_tokens"], 0, "{canonical}");
    assert_eq!(canonical["_vibe_prewarm"], true, "{canonical}");
    assert_eq!(
        canonical["_vibe_require_anthropic_format"], true,
        "{canonical}"
    );
    let restored = openai_to_anthropic_request(&canonical).unwrap();
    assert_eq!(restored["max_tokens"], 0, "{restored}");
    assert_no_vibe_leak(&restored, "prewarm", "Anthropic");
    assert!(openai_to_gemini_request(&canonical).is_err());
    assert!(openai_to_ollama_request(&canonical).is_err());
    // A bare canonical zero (no marker) is not a pre-warm.
    let bare = json!({
        "model": "m", "max_tokens": 0,
        "messages": [{"role": "user", "content": "hi"}]
    });
    assert!(openai_to_anthropic_request(&bare).is_err());
}

#[test]
fn anthropic_ingress_thinking_types_require_anthropic_format() {
    for kind in ["between_tools", "compaction", "some_future_type"] {
        let body = json!({
            "model": "claude",
            "max_tokens": 1024,
            "messages": [{"role": "user", "content": "hi"}],
            "thinking": {"type": kind}
        });
        let canonical = anthropic_to_openai_request(&body).unwrap();
        assert_eq!(
            canonical["_vibe_require_anthropic_format"], true,
            "thinking type {kind}: {canonical}"
        );
        assert_eq!(canonical["_vibe_thinking"]["type"], kind);
        let restored = openai_to_anthropic_request(&canonical).unwrap();
        assert_eq!(restored["thinking"]["type"], kind, "{restored}");
    }
    // Standard types do not mark.
    let body = json!({
        "model": "claude",
        "max_tokens": 1024,
        "messages": [{"role": "user", "content": "hi"}],
        "thinking": {"type": "adaptive"}
    });
    let canonical = anthropic_to_openai_request(&body).unwrap();
    assert!(canonical.get("_vibe_require_anthropic_format").is_none());
}

#[test]
fn anthropic_ingress_tool_choice_and_tools_validate() {
    let tool = json!({"name": "f", "description": "d",
                      "input_schema": {"type": "object", "properties": {}}});
    // any / named with no tools; named undeclared; unknown type.
    for choice in [
        json!({"type": "any"}),
        json!({"type": "tool", "name": "f"}),
        json!({"type": "bogus"}),
    ] {
        let body = json!({
            "model": "claude", "max_tokens": 1024,
            "messages": [{"role": "user", "content": "hi"}],
            "tool_choice": choice
        });
        assert!(anthropic_to_openai_request(&body).is_err(), "{body}");
    }
    let body = json!({
        "model": "claude", "max_tokens": 1024,
        "messages": [{"role": "user", "content": "hi"}],
        "tools": [tool.clone()],
        "tool_choice": {"type": "tool", "name": "ghost"}
    });
    assert!(anthropic_to_openai_request(&body).is_err(), "{body}");
    // Duplicate names and non-object schema.
    let body = json!({
        "model": "claude", "max_tokens": 1024,
        "messages": [{"role": "user", "content": "hi"}],
        "tools": [tool.clone(), tool.clone()]
    });
    let err = anthropic_to_openai_request(&body).unwrap_err();
    assert!(err.contains("duplicate tool name"), "{err}");
    let body = json!({
        "model": "claude", "max_tokens": 1024,
        "messages": [{"role": "user", "content": "hi"}],
        "tools": [{"name": "f", "input_schema": "nope"}]
    });
    let err = anthropic_to_openai_request(&body).unwrap_err();
    assert!(err.contains("must be a JSON object"), "{err}");
}

#[test]
fn responses_ingress_required_without_tools_rejects() {
    let body = json!({"model": "m", "input": "hi", "tool_choice": "required"});
    let err = responses_to_openai_request(&body).unwrap_err();
    assert_eq!(err.param.as_deref(), Some("tool_choice"));
    // Non-object schema rejects with the tool param.
    let body = json!({
        "model": "m", "input": "hi",
        "tools": [{"type": "function", "name": "f", "parameters": "nope"}]
    });
    let err = responses_to_openai_request(&body).unwrap_err();
    assert_eq!(err.param.as_deref(), Some("tools[0].parameters"));
}

#[test]
fn usage_extras_anthropic_json_and_stream() {
    // Anthropic upstream JSON -> canonical -> Anthropic client.
    let upstream = json!({
        "id": "msg_1", "type": "message", "role": "assistant",
        "model": "claude",
        "content": [{"type": "text", "text": "hi"}],
        "stop_reason": "end_turn", "stop_sequence": null,
        "usage": {"input_tokens": 10, "output_tokens": 5,
                  "service_tier": "standard", "inference_geo": "us"}
    });
    let canonical = anthropic_to_openai_response(&upstream, "claude");
    assert_eq!(
        canonical["usage"]["service_tier"], "standard",
        "{canonical}"
    );
    assert_eq!(canonical["usage"]["inference_geo"], "us");
    let client = openai_to_anthropic_response(&canonical, "claude");
    assert_eq!(client["usage"]["service_tier"], "standard", "{client}");
    assert_eq!(client["usage"]["inference_geo"], "us");

    // Anthropic upstream stream -> canonical chunks -> Anthropic
    // client stream: extras land in the terminal message_delta.
    let mut upstream_stream = AnthropicToOpenAiStream::new("claude");
    let mut chunks = Vec::new();
    for event in [
        json!({"type": "message_start", "message": {
            "id": "msg_1", "type": "message", "role": "assistant",
            "model": "claude", "content": [],
            "usage": {"input_tokens": 10, "output_tokens": 0,
                      "service_tier": "standard", "inference_geo": "eu"}
        }}),
        json!({"type": "content_block_start", "index": 0,
               "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0,
               "delta": {"type": "text_delta", "text": "hi"}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta",
               "delta": {"stop_reason": "end_turn", "stop_sequence": null},
               "usage": {"output_tokens": 5}}),
        json!({"type": "message_stop"}),
    ] {
        chunks.extend(upstream_stream.push(&event.to_string()));
    }
    let mut client_stream = AnthropicStreamState::new("claude");
    let mut events = Vec::new();
    for chunk in &chunks {
        events.extend(openai_chunk_to_anthropic_events(chunk, &mut client_stream));
    }
    events.extend(openai_chunk_to_anthropic_events(
        "[DONE]",
        &mut client_stream,
    ));
    let joined = events.join("");
    assert!(joined.contains("\"service_tier\":\"standard\""), "{joined}");
    assert!(joined.contains("\"inference_geo\":\"eu\""), "{joined}");
}

#[test]
fn usage_extras_gemini_thoughts_and_responses_cache_write() {
    let gemini = json!({
        "candidates": [{
            "content": {"role": "model", "parts": [{"text": "hi"}]},
            "finishReason": "STOP"
        }],
        "usageMetadata": {"promptTokenCount": 10, "candidatesTokenCount": 5,
                          "thoughtsTokenCount": 7, "totalTokenCount": 22}
    });
    let canonical = gemini_to_openai_response(&gemini, "gemini");
    assert_eq!(canonical["usage"]["completion_tokens"], 12, "{canonical}");
    assert_eq!(
        canonical["usage"]["completion_tokens_details"]["reasoning_tokens"], 7,
        "{canonical}"
    );

    // Responses usage carries the cache-write detail.
    let (_, ctx) = responses_to_openai_request(&json!({"model": "m", "input": "hi"})).unwrap();
    let canonical = json!({
        "id": "chatcmpl-1", "object": "chat.completion", "model": "m",
        "choices": [{"index": 0, "finish_reason": "stop",
                     "message": {"role": "assistant", "content": "hi"}}],
        "usage": {"prompt_tokens": 100, "completion_tokens": 5, "total_tokens": 105,
                  "cache_read_input_tokens": 40,
                  "cache_creation_input_tokens": 25}
    });
    let response = openai_to_responses_response(&canonical, &ctx);
    assert_eq!(
        response["usage"]["input_tokens_details"]["cached_tokens"], 40,
        "{response}"
    );
    assert_eq!(
        response["usage"]["input_tokens_details"]["cache_write_tokens"], 25,
        "{response}"
    );
}

#[test]
fn anthropic_stream_stop_sequence_tail_match() {
    let mut state =
        AnthropicStreamState::with_stops("claude", vec!["STOP".to_string(), "END".to_string()]);
    let mut events = Vec::new();
    for chunk in [
        json!({"id": "c1", "choices": [{"index": 0,
               "delta": {"content": "hello ST"}, "finish_reason": null}]}),
        json!({"id": "c1", "choices": [{"index": 0,
               "delta": {"content": "OP"}, "finish_reason": "stop"}]}),
        json!({"id": "c1", "choices": [],
               "usage": {"prompt_tokens": 10, "completion_tokens": 3}}),
    ] {
        events.extend(openai_chunk_to_anthropic_events(
            &chunk.to_string(),
            &mut state,
        ));
    }
    let joined = events.join("");
    assert!(
        joined.contains("\"stop_reason\":\"stop_sequence\""),
        "{joined}"
    );
    assert!(joined.contains("\"stop_sequence\":\"STOP\""), "{joined}");

    // No tail match: plain end_turn, no fabricated stop_sequence.
    let mut state = AnthropicStreamState::with_stops("claude", vec!["STOP".to_string()]);
    let mut events = Vec::new();
    for chunk in [
        json!({"id": "c1", "choices": [{"index": 0,
               "delta": {"content": "hello"}, "finish_reason": "stop"}]}),
        json!({"id": "c1", "choices": [],
               "usage": {"prompt_tokens": 10, "completion_tokens": 3}}),
    ] {
        events.extend(openai_chunk_to_anthropic_events(
            &chunk.to_string(),
            &mut state,
        ));
    }
    let joined = events.join("");
    assert!(joined.contains("\"stop_reason\":\"end_turn\""), "{joined}");
    assert!(joined.contains("\"stop_sequence\":null"), "{joined}");
}

#[test]
fn tool_result_cache_control_keeps_block_array_toward_anthropic() {
    let canonical = cases()
        .into_iter()
        .find(|c| c.name == "tool_result cache_control keeps block array")
        .unwrap()
        .canonical;
    let anthropic = openai_to_anthropic_request(&canonical).unwrap();
    let messages = anthropic["messages"].as_array().unwrap();
    let tool_result = messages
        .iter()
        .flat_map(|m| m["content"].as_array().cloned().unwrap_or_default())
        .find(|b| b["type"] == "tool_result")
        .expect("tool_result block");
    let content = tool_result["content"]
        .as_array()
        .unwrap_or_else(|| panic!("tool_result content must stay a block array: {tool_result}"));
    assert_eq!(
        content[0]["cache_control"]["type"], "ephemeral",
        "{tool_result}"
    );
}
