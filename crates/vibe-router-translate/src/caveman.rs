//! Caveman mode injection: append a terse-style directive to the
//! system prompt of a canonical (OpenAI-shaped) request body.
//!
//! Pure function, no I/O. The server resolves whether Caveman
//! applies (config + `x-vibe-caveman` header) and which directive
//! text to use; this module only places it, identically for both
//! client surfaces because both route the canonical body.
//!
//! Placement rules:
//! * the directive goes on the **last leading** `system`/`developer`
//!   message (the leading run only — a system message after user
//!   turns is conversation, not the system prompt), or a new system
//!   message is inserted at the head when there is none;
//! * string content gets `"\n\n" + directive` appended; array
//!   content gets a new `{"type":"text", ...}` part **without**
//!   `cache_control` (the directive must not move or extend a
//!   prompt-cache breakpoint the client placed);
//! * `_vibe_system_blocks` (the verbatim Anthropic system blocks an
//!   Anthropic upstream replays instead of the canonical messages)
//!   gets the directive appended as a text block too — both copies,
//!   so the style applies whichever upstream shape serves;
//! * idempotent: when the target already ends with the exact
//!   directive, nothing changes (a client that pasted the directive
//!   itself, or a retry through this path, never doubles it);
//! * user/tool/assistant messages, tool definitions, and
//!   `response_format` are never touched.

use serde_json::{json, Value};

/// Append `directive` to the system prompt of `body` in place.
/// A body without a `messages` array is left alone (shape
/// validation elsewhere rejects it); the verbatim system blocks
/// are still updated when present.
pub fn apply_caveman(body: &mut Value, directive: &str) {
    if directive.is_empty() {
        return;
    }
    apply_to_verbatim_system_blocks(body, directive);
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    // Last message of the leading system/developer run.
    let mut target: Option<usize> = None;
    for (i, msg) in messages.iter().enumerate() {
        match msg.get("role").and_then(Value::as_str) {
            Some("system" | "developer") => target = Some(i),
            _ => break,
        }
    }
    let Some(index) = target else {
        messages.insert(0, json!({"role": "system", "content": directive}));
        return;
    };
    let Some(msg) = messages.get_mut(index).and_then(Value::as_object_mut) else {
        return;
    };
    match msg.get_mut("content") {
        Some(Value::String(text)) => {
            if !text.trim_end().ends_with(directive) {
                if !text.is_empty() {
                    text.push_str("\n\n");
                }
                text.push_str(directive);
            }
        }
        Some(Value::Array(parts)) => {
            if !last_text_part_ends_with(parts, directive) {
                parts.push(json!({"type": "text", "text": directive}));
            }
        }
        // Null/absent content: the directive becomes the content.
        Some(slot @ Value::Null) => {
            *slot = Value::String(directive.to_string());
        }
        None => {
            msg.insert("content".to_string(), Value::String(directive.to_string()));
        }
        // A non-string/non-array content shape is the upstream's
        // dialect to judge; do not corrupt it. Insert a fresh
        // system message right after the leading run instead, so
        // the directive still lands in system position.
        Some(_) => {
            messages.insert(index + 1, json!({"role": "system", "content": directive}));
        }
    }
}

/// Append `directive` to the system prompt of an
/// Anthropic-shaped body in place (wave 76 batch B:
/// `count_tokens` counts the Anthropic body itself, so the
/// canonical [`apply_caveman`] cannot run on it — it would
/// insert a `system`-role message Anthropic forbids). The
/// placement mirrors what a generating request ultimately
/// sends an Anthropic upstream: a string `system` gets
/// `"\n\n" + directive`, a block array gets a trailing text
/// block without `cache_control`, and an absent `system`
/// becomes the directive. Idempotent, like the canonical
/// form. A wrong-typed `system` is shape validation's
/// error to name; it is left alone here.
pub fn apply_caveman_anthropic(body: &mut Value, directive: &str) {
    if directive.is_empty() {
        return;
    }
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    match obj.get_mut("system") {
        None | Some(Value::Null) => {
            obj.insert("system".to_string(), Value::String(directive.to_string()));
        }
        Some(Value::String(text)) => {
            if !text.trim_end().ends_with(directive) {
                if !text.is_empty() {
                    text.push_str("\n\n");
                }
                text.push_str(directive);
            }
        }
        Some(Value::Array(blocks)) => {
            if !last_text_part_ends_with(blocks, directive) {
                blocks.push(json!({"type": "text", "text": directive}));
            }
        }
        Some(_) => {}
    }
}

/// Append the directive to `_vibe_system_blocks` when present: an
/// Anthropic upstream replays those blocks verbatim instead of
/// reconstructing the system prompt from canonical messages, so
/// the canonical append alone would never reach it.
fn apply_to_verbatim_system_blocks(body: &mut Value, directive: &str) {
    let Some(blocks) = body
        .get_mut("_vibe_system_blocks")
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    if !last_text_part_ends_with(blocks, directive) {
        // No cache_control: appending after a cached block keeps
        // the client's breakpoint where they put it.
        blocks.push(json!({"type": "text", "text": directive}));
    }
}

/// Whether the last text part/block already ends with the exact
/// directive (the idempotence check for array content).
fn last_text_part_ends_with(parts: &[Value], directive: &str) -> bool {
    parts
        .iter()
        .rev()
        .find_map(|part| {
            (part.get("type").and_then(Value::as_str) == Some("text"))
                .then(|| part.get("text").and_then(Value::as_str))
                .flatten()
        })
        .is_some_and(|text| text.trim_end().ends_with(directive))
}

#[cfg(test)]
mod tests {
    use super::*;

    const D: &str = "DIRECTIVE: be terse.";

    #[test]
    fn inserts_system_message_when_none() {
        let mut body = json!({"model": "m", "messages": [
            {"role": "user", "content": "hi"}
        ]});
        apply_caveman(&mut body, D);
        assert_eq!(body["messages"][0], json!({"role": "system", "content": D}));
        assert_eq!(body["messages"][1]["content"], "hi");
    }

    #[test]
    fn appends_to_last_leading_system_string() {
        let mut body = json!({"messages": [
            {"role": "system", "content": "first"},
            {"role": "system", "content": "second"},
            {"role": "user", "content": "hi"},
            {"role": "system", "content": "mid-conversation"}
        ]});
        apply_caveman(&mut body, D);
        assert_eq!(body["messages"][0]["content"], "first");
        assert_eq!(body["messages"][1]["content"], format!("second\n\n{D}"));
        // A system message after user turns is conversation.
        assert_eq!(body["messages"][3]["content"], "mid-conversation");
    }

    #[test]
    fn developer_role_is_a_system_position() {
        let mut body = json!({"messages": [
            {"role": "developer", "content": "dev rules"},
            {"role": "user", "content": "hi"}
        ]});
        apply_caveman(&mut body, D);
        assert_eq!(body["messages"][0]["content"], format!("dev rules\n\n{D}"));
        assert_eq!(body["messages"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn array_content_gets_text_part_without_cache_control() {
        let mut body = json!({"messages": [
            {"role": "system", "content": [
                {"type": "text", "text": "cached prefix",
                 "cache_control": {"type": "ephemeral"}}
            ]},
            {"role": "user", "content": "hi"}
        ]});
        apply_caveman(&mut body, D);
        let parts = body["messages"][0]["content"].as_array().unwrap();
        assert_eq!(parts.len(), 2);
        // The client's cache breakpoint is untouched...
        assert_eq!(parts[0]["cache_control"], json!({"type": "ephemeral"}));
        // ...and the new part carries none.
        assert_eq!(parts[1], json!({"type": "text", "text": D}));
    }

    #[test]
    fn verbatim_system_blocks_get_the_directive_too() {
        // Dual append: canonical message (OpenAI upstream) AND
        // verbatim blocks (Anthropic upstream).
        let mut body = json!({
            "messages": [
                {"role": "system", "content": [
                    {"type": "text", "text": "sys",
                     "cache_control": {"type": "ephemeral"}}
                ]},
                {"role": "user", "content": "hi"}
            ],
            "_vibe_system_blocks": [
                {"type": "text", "text": "sys",
                 "cache_control": {"type": "ephemeral"}},
                {"type": "document", "source": {"type": "text", "data": "doc"}}
            ]
        });
        apply_caveman(&mut body, D);
        let blocks = body["_vibe_system_blocks"].as_array().unwrap();
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[2], json!({"type": "text", "text": D}));
        let parts = body["messages"][0]["content"].as_array().unwrap();
        assert_eq!(parts[1], json!({"type": "text", "text": D}));
        // Idempotent on both copies.
        apply_caveman(&mut body, D);
        assert_eq!(body["_vibe_system_blocks"].as_array().unwrap().len(), 3);
        assert_eq!(body["messages"][0]["content"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn idempotent_exact_suffix() {
        let mut body = json!({"messages": [
            {"role": "system", "content": format!("rules\n\n{D}")},
            {"role": "user", "content": "hi"}
        ]});
        let before = body.clone();
        apply_caveman(&mut body, D);
        assert_eq!(body, before);
        // Applying twice to a fresh body equals applying once.
        let mut body = json!({"messages": [{"role": "user", "content": "hi"}]});
        apply_caveman(&mut body, D);
        let once = body.clone();
        apply_caveman(&mut body, D);
        assert_eq!(body, once);
    }

    #[test]
    fn user_tool_and_response_format_untouched() {
        let mut body = json!({
            "messages": [
                {"role": "system", "content": "sys"},
                {"role": "user", "content": "explain"},
                {"role": "assistant", "content": null,
                 "tool_calls": [{"id": "c1", "type": "function",
                                 "function": {"name": "f", "arguments": "{}"}}]},
                {"role": "tool", "tool_call_id": "c1", "content": "result"}
            ],
            "tools": [{"type": "function",
                       "function": {"name": "f", "parameters": {"type": "object"}}}],
            "response_format": {"type": "json_object"}
        });
        let before = body.clone();
        apply_caveman(&mut body, D);
        for i in 1..4 {
            assert_eq!(body["messages"][i], before["messages"][i], "message {i}");
        }
        assert_eq!(body["tools"], before["tools"]);
        assert_eq!(body["response_format"], before["response_format"]);
        assert_eq!(body["messages"][0]["content"], format!("sys\n\n{D}"));
    }

    #[test]
    fn odd_shapes_do_not_corrupt() {
        // No messages array: left alone.
        let mut body = json!({"model": "m"});
        apply_caveman(&mut body, D);
        assert_eq!(body, json!({"model": "m"}));
        // Null system content becomes the directive.
        let mut body = json!({"messages": [
            {"role": "system", "content": null},
            {"role": "user", "content": "hi"}
        ]});
        apply_caveman(&mut body, D);
        assert_eq!(body["messages"][0]["content"], D);
        // Empty directive is a no-op.
        let mut body = json!({"messages": [{"role": "user", "content": "hi"}]});
        let before = body.clone();
        apply_caveman(&mut body, "");
        assert_eq!(body, before);
    }

    #[test]
    fn anthropic_shape_appends_to_system_never_a_system_message() {
        // Wave 76 batch B (count_tokens): string system,
        // block system, and absent system all take the
        // directive; messages are never touched and the
        // append is idempotent.
        let mut body = json!({"system": "sys",
                              "messages": [{"role": "user", "content": "hi"}]});
        apply_caveman_anthropic(&mut body, D);
        assert_eq!(body["system"], format!("sys\n\n{D}"));
        apply_caveman_anthropic(&mut body, D);
        assert_eq!(body["system"], format!("sys\n\n{D}"));
        assert_eq!(body["messages"][0]["content"], "hi");

        let mut body = json!({"system": [{"type": "text", "text": "sys",
                                          "cache_control": {"type": "ephemeral"}}],
                              "messages": []});
        apply_caveman_anthropic(&mut body, D);
        assert_eq!(body["system"][1], json!({"type": "text", "text": D}));
        assert!(body["system"][1].get("cache_control").is_none());

        let mut body = json!({"messages": [{"role": "user", "content": "hi"}]});
        apply_caveman_anthropic(&mut body, D);
        assert_eq!(body["system"], D);
        assert_eq!(body["messages"].as_array().unwrap().len(), 1);
    }
}
