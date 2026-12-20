//! RTK compression: shrink oversized tool results in a canonical
//! (OpenAI-shaped) request body before routing.
//!
//! Pure function, no I/O. The server resolves whether RTK applies
//! (config + `x-vibe-rtk` header) and hands the parameters in;
//! this module only rewrites, identically for every client
//! surface because all of them route the canonical body.
//!
//! Rules (deliberately conservative — a tool result is evidence
//! the model asked for, so compression must be visible, bounded,
//! and reversible in shape if not in content):
//! * only canonical `tool`/`function` message text is touched —
//!   a string content, or each `text` part of an array content
//!   independently. User/system/assistant text, `tool_calls`,
//!   and tool definitions are never touched;
//! * a text is eligible only when it is longer than `min_bytes`
//!   **and** spans at least [`RTK_MIN_LINES`] lines: a single
//!   huge line (minified JSON, base64) is left alone, because
//!   head/tail truncation at line boundaries cannot summarise it
//!   honestly;
//! * first, consecutive duplicate-line runs of
//!   [`RTK_DEDUPE_MIN_RUN`] or more collapse to the line plus an
//!   exact-count marker (when `dedupe_repeated_lines` is on).
//!   Non-consecutive repeats are preserved — repetition at a
//!   distance is structure, not noise. If dedupe alone brings
//!   the text to `min_bytes` or below, no truncation happens;
//! * otherwise the middle is omitted: whole lines from the head
//!   (up to `head_bytes`) and tail (up to `tail_bytes`) are kept
//!   verbatim, joined by a marker stating exactly how many bytes
//!   and lines were omitted. Truncation is at line boundaries
//!   only, so kept text is always whole lines and UTF-8 safe;
//! * a result carrying `cache_control` (on the message or the
//!   text part) is skipped — rewriting it would move a
//!   prompt-cache breakpoint the client placed. A text already
//!   carrying an RTK marker is skipped, which also makes the
//!   function idempotent;
//! * with `keep_latest`, tool results after the last assistant
//!   message are skipped: they are the newest evidence, not yet
//!   answered, and the model should see them whole. Older
//!   results (before that assistant turn) compress normally;
//! * verbatim Anthropic blocks (`_vibe_anthropic_blocks`) are
//!   dual-written: an Anthropic upstream replays those blocks
//!   instead of the canonical messages, so compressing only the
//!   canonical copy would save nothing there. The matching
//!   `tool_result` block (by `tool_use_id`) gets the same
//!   compressed text when its content is a plain string or
//!   all-text parts without `cache_control`/`citations`. A
//!   complex verbatim result (media parts, citations, cache
//!   breakpoints) skips that result entirely — canonical
//!   included — rather than letting the two copies diverge.
//!
//! Savings are reported in exact bytes of canonical text
//! removed. No token or dollar figure is derived anywhere:
//! bytes are what was measured.

use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

/// Minimum line count for a tool-result text to be eligible.
/// Below this, head/tail truncation would remove a large share
/// of the lines to save a bounded number of bytes.
pub const RTK_MIN_LINES: usize = 50;

/// Minimum run length for consecutive duplicate lines to
/// collapse. Shorter runs are ordinary repetition (blank lines,
/// separators) and stay.
pub const RTK_DEDUPE_MIN_RUN: usize = 4;

/// Marker prefix every RTK rewrite carries. Its presence marks a
/// text as already compressed (idempotence / skip rule).
const MARKER_PREFIX: &str = "[vibe-router rtk:";

/// RTK parameters, resolved by the server from `[rtk]` config.
/// This crate does not depend on the config crate (both depend
/// on core only), so the shape is mirrored here and the server
/// maps one onto the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtkConfig {
    /// A text must exceed this many bytes to be eligible.
    pub min_bytes: usize,
    /// Whole lines kept from the head, up to this many bytes.
    pub head_bytes: usize,
    /// Whole lines kept from the tail, up to this many bytes.
    pub tail_bytes: usize,
    /// Collapse consecutive duplicate-line runs before (and
    /// possibly instead of) truncating.
    pub dedupe_repeated_lines: bool,
    /// Skip tool results after the last assistant message.
    pub keep_latest: bool,
}

impl Default for RtkConfig {
    fn default() -> Self {
        Self {
            min_bytes: 16_384,
            head_bytes: 6_144,
            tail_bytes: 6_144,
            dedupe_repeated_lines: true,
            keep_latest: true,
        }
    }
}

/// What one [`apply_rtk`] call did, in exact bytes. Counts only
/// results that actually changed; `saved_bytes` is canonical
/// text bytes removed (`original_bytes` minus the compressed
/// length), never a token/dollar estimate. The verbatim
/// dual-write is not double-counted: it is the same text.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RtkStats {
    /// Tool results compressed (changed).
    pub tool_results: usize,
    /// Sum of the original canonical text bytes of those results.
    pub original_bytes: usize,
    /// Sum of canonical text bytes removed.
    pub saved_bytes: usize,
}

/// Compress eligible tool results in `body` in place. A body
/// without a `messages` array is left alone (shape validation
/// elsewhere rejects it).
pub fn apply_rtk(body: &mut Value, cfg: &RtkConfig) -> RtkStats {
    let mut stats = RtkStats::default();
    let Some(messages) = body.get("messages").and_then(Value::as_array) else {
        return stats;
    };
    let last_assistant = messages
        .iter()
        .rposition(|m| m.get("role").and_then(Value::as_str) == Some("assistant"));
    // Plan first (indices + compressed canonical content), then
    // apply: verbatim lookup reads the whole body while the
    // canonical rewrite mutates one message.
    let mut plans: Vec<Plan> = Vec::new();
    // Verbatim index built lazily on the first eligible result
    // (wave 68 audit): eligibility is decided before any
    // verbatim lookup, and the lookup itself is one index
    // build per call, not a whole-body scan per tool message
    // (that scan made many-tiny-tool histories quadratic).
    let mut verbatim_index: Option<VerbatimIndex> = None;
    for (index, msg) in messages.iter().enumerate() {
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
        if role != "tool" && role != "function" {
            continue;
        }
        if cfg.keep_latest && last_assistant.is_none_or(|last| index > last) {
            continue;
        }
        if msg.get("cache_control").is_some() {
            continue;
        }
        let Some(plan) = plan_message(body, index, msg, cfg, &mut verbatim_index) else {
            continue;
        };
        plans.push(plan);
    }
    for plan in plans {
        stats.tool_results += 1;
        stats.original_bytes += plan.original_bytes;
        stats.saved_bytes += plan.original_bytes - plan.compressed_bytes;
        apply_plan(body, plan);
    }
    stats
}

/// Compress eligible `tool_result` blocks in an
/// Anthropic-shaped body in place (wave 76 batch B:
/// `count_tokens` counts the Anthropic body itself, where
/// tool results are blocks inside user messages, not
/// canonical `tool` messages). Same eligibility, marker,
/// and `keep_latest` rule as [`apply_rtk`] — results after
/// the last assistant message stay whole — and the same
/// conservatism: a block carrying `cache_control` or
/// `citations`, or content that is not a plain string /
/// all-text parts, is left alone. Stats count each changed
/// block once, in exact bytes.
pub fn apply_rtk_anthropic(body: &mut Value, cfg: &RtkConfig) -> RtkStats {
    let mut stats = RtkStats::default();
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return stats;
    };
    let last_assistant = messages
        .iter()
        .rposition(|m| m.get("role").and_then(Value::as_str) == Some("assistant"));
    for (index, msg) in messages.iter_mut().enumerate() {
        if cfg.keep_latest && last_assistant.is_none_or(|last| index > last) {
            continue;
        }
        let Some(blocks) = msg.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        for block in blocks.iter_mut() {
            if block.get("type").and_then(Value::as_str) != Some("tool_result")
                || !verbatim_block_is_simple(block)
            {
                continue;
            }
            match block.get_mut("content") {
                Some(Value::String(text)) => {
                    if let Some(compressed) = compress_text(text, cfg) {
                        stats.tool_results += 1;
                        stats.original_bytes += text.len();
                        stats.saved_bytes += text.len() - compressed.len();
                        *text = compressed;
                    }
                }
                Some(Value::Array(parts)) => {
                    let mut original = 0usize;
                    let mut compressed_len = 0usize;
                    let mut changed = false;
                    for part in parts.iter_mut() {
                        let Some(text) = part.get_mut("text").and_then(|t| t.as_str()) else {
                            continue;
                        };
                        if let Some(compressed) = compress_text(text, cfg) {
                            original += text.len();
                            compressed_len += compressed.len();
                            changed = true;
                            part["text"] = Value::String(compressed);
                        }
                    }
                    if changed {
                        stats.tool_results += 1;
                        stats.original_bytes += original;
                        stats.saved_bytes += original - compressed_len;
                    }
                }
                _ => {}
            }
        }
    }
    stats
}

/// One compressed tool result, ready to write to the canonical
/// message and every matching verbatim block.
struct Plan {
    index: usize,
    /// Compressed canonical content (string or parts array).
    content: Value,
    /// Compressed text for the verbatim dual-write: the string
    /// itself, or the text parts joined exactly as the Anthropic
    /// translator joined them into the canonical string.
    verbatim_text: String,
    /// `(message index, block index)` of matching verbatim
    /// `tool_result` blocks.
    verbatim: Vec<(usize, usize)>,
    original_bytes: usize,
    compressed_bytes: usize,
}

fn plan_message(
    body: &Value,
    index: usize,
    msg: &Value,
    cfg: &RtkConfig,
    verbatim_index: &mut Option<VerbatimIndex>,
) -> Option<Plan> {
    // Eligibility first (wave 68 audit): compress the
    // canonical content before any verbatim work, so an
    // ineligible (tiny / single-line / already-marked) result
    // costs O(its own size), never a whole-body scan.
    let (content, verbatim_text, original_bytes, compressed_bytes, has_non_text) =
        match msg.get("content") {
            Some(Value::String(text)) => {
                let compressed = compress_text(text, cfg)?;
                (
                    Value::String(compressed.clone()),
                    compressed.clone(),
                    text.len(),
                    compressed.len(),
                    false,
                )
            }
            Some(Value::Array(parts)) => {
                let has_non_text = parts
                    .iter()
                    .any(|p| p.get("type").and_then(Value::as_str) != Some("text"));
                let mut new_parts = parts.clone();
                let mut original_bytes = 0usize;
                let mut compressed_bytes = 0usize;
                let mut changed = false;
                let mut texts: Vec<String> = Vec::new();
                for part in new_parts.iter_mut() {
                    if part.get("type").and_then(Value::as_str) != Some("text") {
                        continue;
                    }
                    let Some(text) = part.get("text").and_then(Value::as_str) else {
                        continue;
                    };
                    // A cache breakpoint on this part protects
                    // this part only; siblings still compress.
                    if part.get("cache_control").is_some() {
                        texts.push(text.to_string());
                        continue;
                    }
                    match compress_text(text, cfg) {
                        Some(compressed) => {
                            original_bytes += text.len();
                            compressed_bytes += compressed.len();
                            changed = true;
                            texts.push(compressed.clone());
                            part["text"] = Value::String(compressed);
                        }
                        None => texts.push(text.to_string()),
                    }
                }
                if !changed {
                    return None;
                }
                (
                    Value::Array(new_parts),
                    texts.join("\n"),
                    original_bytes,
                    compressed_bytes,
                    has_non_text,
                )
            }
            _ => return None,
        };
    // Verbatim counterpart(s), when this result rides in a
    // preserved Anthropic turn. A complex verbatim result
    // skips the whole result: the copies must not diverge.
    let verbatim_index = verbatim_index.get_or_insert_with(|| VerbatimIndex::build(body));
    let verbatim = match verbatim_index.lookup(msg) {
        Verbatim::None => Vec::new(),
        Verbatim::Simple(matches) => matches,
        Verbatim::Complex => return None,
    };
    // A verbatim counterpart is all-text (checked in the
    // index); a canonical array with non-text parts cannot be
    // dual-written faithfully, so skip the result.
    if !verbatim.is_empty() && has_non_text {
        return None;
    }
    Some(Plan {
        index,
        content,
        verbatim_text,
        verbatim,
        original_bytes,
        compressed_bytes,
    })
}

enum Verbatim {
    /// No preserved counterpart: canonical-only compression.
    None,
    /// Matching `tool_result` blocks, all simple enough to
    /// dual-write.
    Simple(Vec<(usize, usize)>),
    /// A counterpart exists but is complex (or a preserved
    /// turn carries no matching block): skip the result
    /// entirely.
    Complex,
}

/// Whole-body verbatim lookup, indexed once per
/// [`apply_rtk`] call (wave 68 audit): `tool_use_id` -> its
/// matching blocks (or complex), plus the set of preserved
/// turns. Semantics identical to the former per-message
/// scan; cost O(messages + blocks + eligible results).
struct VerbatimIndex {
    by_tool_use_id: HashMap<String, Verbatim>,
    preserved_turns: HashSet<String>,
}

/// Canonical key for a `_vibe_turn` value: object keys sorted
/// recursively, so key equality matches `Value` equality
/// (object order does not matter) for every JSON shape.
fn turn_key(value: &Value) -> String {
    match value {
        Value::Array(items) => {
            let inner: Vec<String> = items.iter().map(turn_key).collect();
            format!("[{}]", inner.join(","))
        }
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            let inner: Vec<String> = entries
                .iter()
                .map(|(k, v)| format!("{}:{}", Value::String((*k).clone()), turn_key(v)))
                .collect();
            format!("{{{}}}", inner.join(","))
        }
        other => other.to_string(),
    }
}

impl VerbatimIndex {
    fn build(body: &Value) -> Self {
        let mut by_tool_use_id: HashMap<String, Verbatim> = HashMap::new();
        let mut preserved_turns: HashSet<String> = HashSet::new();
        let Some(messages) = body.get("messages").and_then(Value::as_array) else {
            return Self {
                by_tool_use_id,
                preserved_turns,
            };
        };
        for (mi, carrier) in messages.iter().enumerate() {
            if carrier.get("_vibe_anthropic_blocks").is_some() {
                if let Some(turn) = carrier.get("_vibe_turn") {
                    preserved_turns.insert(turn_key(turn));
                }
            }
            let Some(blocks) = carrier
                .get("_vibe_anthropic_blocks")
                .and_then(Value::as_array)
            else {
                continue;
            };
            for (bi, block) in blocks.iter().enumerate() {
                if block.get("type").and_then(Value::as_str) != Some("tool_result") {
                    continue;
                }
                let Some(id) = block
                    .get("tool_use_id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                else {
                    continue;
                };
                if !verbatim_block_is_simple(block) {
                    by_tool_use_id.insert(id.to_string(), Verbatim::Complex);
                    continue;
                }
                // Already complex stays complex.
                if let Verbatim::Simple(matches) = by_tool_use_id
                    .entry(id.to_string())
                    .or_insert_with(|| Verbatim::Simple(Vec::new()))
                {
                    matches.push((mi, bi));
                }
            }
        }
        Self {
            by_tool_use_id,
            preserved_turns,
        }
    }

    fn lookup(&self, msg: &Value) -> Verbatim {
        if let Some(id) = msg
            .get("tool_call_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        {
            match self.by_tool_use_id.get(id) {
                Some(Verbatim::Simple(matches)) => {
                    return Verbatim::Simple(matches.clone());
                }
                Some(_) => return Verbatim::Complex,
                None => {}
            }
        }
        // No match. If this message belongs to a preserved
        // turn, its counterpart should exist; compressing
        // canonical-only would diverge from what an Anthropic
        // upstream replays, so skip. A tool result in an
        // unpreserved turn has no verbatim copy at all.
        if let Some(turn) = msg.get("_vibe_turn") {
            if self.preserved_turns.contains(&turn_key(turn)) {
                return Verbatim::Complex;
            }
        }
        Verbatim::None
    }
}

/// A verbatim `tool_result` block dual-writes only when replacing
/// its content with the compressed text loses nothing: plain
/// string content, or all-text parts, with no `cache_control`
/// or `citations` anywhere on the block or its parts.
fn verbatim_block_is_simple(block: &Value) -> bool {
    if block.get("cache_control").is_some() || block.get("citations").is_some() {
        return false;
    }
    match block.get("content") {
        Some(Value::String(_)) => true,
        Some(Value::Array(parts)) => parts.iter().all(|part| {
            part.get("type").and_then(Value::as_str) == Some("text")
                && part.get("text").is_some_and(Value::is_string)
                && part.get("cache_control").is_none()
                && part.get("citations").is_none()
        }),
        _ => false,
    }
}

fn apply_plan(body: &mut Value, plan: Plan) {
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    // Verbatim first: the carrier may be the canonical message
    // itself, and the content write must not disturb the blocks.
    for (mi, bi) in &plan.verbatim {
        let Some(block) = messages
            .get_mut(*mi)
            .and_then(|m| m.get_mut("_vibe_anthropic_blocks"))
            .and_then(Value::as_array_mut)
            .and_then(|blocks| blocks.get_mut(*bi))
        else {
            continue;
        };
        // Preserve the container shape: string stays string, an
        // all-text array becomes one text part (the translator
        // had joined the parts into the canonical string, so
        // there is no faithful split to restore).
        block["content"] = match block.get("content") {
            Some(Value::Array(_)) => {
                json!([{"type": "text", "text": plan.verbatim_text}])
            }
            _ => Value::String(plan.verbatim_text.clone()),
        };
    }
    if let Some(msg) = messages.get_mut(plan.index) {
        msg["content"] = plan.content;
    }
}

/// Compress one tool-result text, or `None` when it is not
/// eligible or compression would not shrink it.
fn compress_text(text: &str, cfg: &RtkConfig) -> Option<String> {
    if text.len() <= cfg.min_bytes || text.contains(MARKER_PREFIX) {
        return None;
    }
    let lines = split_lines(text);
    if lines.len() < RTK_MIN_LINES {
        return None;
    }
    let deduped = if cfg.dedupe_repeated_lines {
        dedupe_lines(&lines)
    } else {
        text.to_string()
    };
    if deduped.len() <= cfg.min_bytes {
        // Dedupe alone sufficed (or dedupe is off and the text
        // was already at the bound — excluded above). Only a
        // real shrink counts.
        return (deduped.len() < text.len()).then_some(deduped);
    }
    let deduped_lines = split_lines(&deduped);
    truncate_lines(&deduped, &deduped_lines, cfg).filter(|out| out.len() < text.len())
}

/// Split into lines keeping each line's terminator (`\n`, and a
/// preceding `\r` stays part of the line). The final line may
/// have no terminator. Concatenating the result reproduces the
/// input exactly.
fn split_lines(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0;
    for (i, byte) in text.bytes().enumerate() {
        if byte == b'\n' {
            lines.push(&text[start..=i]);
            start = i + 1;
        }
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

/// Collapse consecutive duplicate-line runs of
/// [`RTK_DEDUPE_MIN_RUN`] or more to the line plus an exact
/// marker. The marker goes first after the kept line, on its
/// own line, so the kept line itself is byte-identical.
fn dedupe_lines(lines: &[&str]) -> String {
    let mut out = String::new();
    let mut i = 0;
    while i < lines.len() {
        let mut j = i + 1;
        while j < lines.len() && lines[j] == lines[i] {
            j += 1;
        }
        let run = j - i;
        out.push_str(lines[i]);
        if run >= RTK_DEDUPE_MIN_RUN {
            // The kept line may lack a terminator only when it
            // is the final line — impossible inside a run of
            // ≥2, since every line but the last ends with `\n`
            // and duplicates share their bytes. Still, guard:
            // the marker must start on its own line.
            if !lines[i].ends_with('\n') {
                out.push('\n');
            }
            out.push_str(&format!(
                "{MARKER_PREFIX} repeated line collapsed: {run} identical consecutive lines shown once]\n"
            ));
        } else {
            for line in &lines[i + 1..j] {
                out.push_str(line);
            }
        }
        i = j;
    }
    out
}

/// Keep whole head/tail lines within the byte budgets and omit
/// the middle behind an exact marker. `None` when head and tail
/// would meet or overlap (nothing honest to omit).
fn truncate_lines(text: &str, lines: &[&str], cfg: &RtkConfig) -> Option<String> {
    let mut head_end = 0usize; // byte offset
    let mut head_count = 0usize;
    while head_count < lines.len() {
        let next = head_end + lines[head_count].len();
        if next > cfg.head_bytes {
            break;
        }
        head_end = next;
        head_count += 1;
    }
    let mut tail_start = text.len();
    let mut tail_count = 0usize;
    while tail_count < lines.len() - head_count {
        let line = lines[lines.len() - 1 - tail_count];
        if text.len() - (tail_start - line.len()) > cfg.tail_bytes {
            break;
        }
        tail_start -= line.len();
        tail_count += 1;
    }
    if head_count + tail_count >= lines.len() {
        return None;
    }
    let omitted_bytes = tail_start - head_end;
    let omitted_lines = lines.len() - head_count - tail_count;
    let mut out = String::with_capacity(head_end + (text.len() - tail_start) + 128);
    out.push_str(&text[..head_end]);
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&format!(
        "{MARKER_PREFIX} omitted {omitted_bytes} bytes ({omitted_lines} lines) from tool output; head and tail preserved]\n"
    ));
    out.push_str(&text[tail_start..]);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> RtkConfig {
        RtkConfig {
            min_bytes: 2_048,
            head_bytes: 512,
            tail_bytes: 512,
            dedupe_repeated_lines: true,
            keep_latest: true,
        }
    }

    /// `n` distinct numbered lines of roughly `width` bytes each.
    fn numbered_lines(n: usize, width: usize) -> String {
        let mut out = String::new();
        for i in 0..n {
            let mut line = format!("line {i:04} ");
            while line.len() < width - 1 {
                line.push('x');
            }
            line.push('\n');
            out.push_str(&line);
        }
        out
    }

    /// A body whose tool result is old (an assistant turn follows
    /// it), so `keep_latest` does not protect it.
    fn body_with_tool(content: Value) -> Value {
        json!({"model": "m", "messages": [
            {"role": "user", "content": "run it"},
            {"role": "assistant", "content": null,
             "tool_calls": [{"id": "c1", "type": "function",
                             "function": {"name": "f", "arguments": "{}"}}]},
            {"role": "tool", "tool_call_id": "c1", "content": content},
            {"role": "assistant", "content": "done"},
            {"role": "user", "content": "next"}
        ]})
    }

    #[test]
    fn anthropic_shape_compresses_tool_result_blocks() {
        // Wave 76 batch B (count_tokens): tool_result blocks
        // compress under the same eligibility/keep_latest
        // rules; the newest result and cache-controlled
        // blocks stay whole.
        let big = numbered_lines(100, 40);
        let anthropic_body = |content: Value| {
            json!({"model": "m", "messages": [
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "t1",
                     "content": content}]},
                {"role": "assistant", "content": "done"},
                {"role": "user", "content": "next"},
            ]})
        };
        let mut body = anthropic_body(json!(big.clone()));
        let stats = apply_rtk_anthropic(&mut body, &cfg());
        assert_eq!(stats.tool_results, 1);
        assert!(stats.saved_bytes > 0);
        let text = body["messages"][0]["content"][0]["content"]
            .as_str()
            .unwrap();
        assert!(text.len() < big.len(), "{text}");
        // Idempotent: the marker skips a second pass.
        assert_eq!(apply_rtk_anthropic(&mut body, &cfg()), RtkStats::default());
        // keep_latest: no assistant after the result.
        let mut latest = json!({"model": "m", "messages": [
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t1",
                 "content": big}]},
        ]});
        assert_eq!(
            apply_rtk_anthropic(&mut latest, &cfg()),
            RtkStats::default()
        );
    }

    #[test]
    fn identity_below_threshold_and_below_line_floor() {
        // Below min_bytes: untouched, zero stats.
        let small = numbered_lines(60, 20);
        assert!(small.len() <= cfg().min_bytes);
        let mut body = body_with_tool(json!(small));
        let before = body.clone();
        assert_eq!(apply_rtk(&mut body, &cfg()), RtkStats::default());
        assert_eq!(body, before);

        // Above min_bytes but under 50 lines (huge lines): left
        // alone — line-boundary truncation cannot summarise it.
        let huge_lines = numbered_lines(10, 400);
        assert!(huge_lines.len() > cfg().min_bytes);
        let mut body = body_with_tool(json!(huge_lines));
        let before = body.clone();
        assert_eq!(apply_rtk(&mut body, &cfg()), RtkStats::default());
        assert_eq!(body, before);
    }

    #[test]
    fn head_tail_truncation_exact_counts() {
        let text = numbered_lines(100, 40); // 4000 bytes, 100 lines
        let mut body = body_with_tool(json!(text.clone()));
        let stats = apply_rtk(&mut body, &cfg());
        let out = body["messages"][2]["content"].as_str().unwrap();
        // Head: 12 lines (480 bytes; a 13th would exceed 512).
        // Tail: 12 lines. Omitted: 76 lines, 3040 bytes.
        assert!(out.starts_with("line 0000 "), "{out}");
        assert!(out.contains("line 0011 "), "{out}");
        assert!(!out.contains("line 0012 "), "{out}");
        assert!(out.contains(
            "[vibe-router rtk: omitted 3040 bytes (76 lines) from tool output; head and tail preserved]"
        ), "{out}");
        assert!(out.contains("line 0088 "), "{out}");
        assert!(
            out.ends_with(&format!("line 0099 {}\n", "x".repeat(29))),
            "{out}"
        );
        assert_eq!(stats.tool_results, 1);
        assert_eq!(stats.original_bytes, text.len());
        assert_eq!(stats.saved_bytes, text.len() - out.len());
        assert!(stats.saved_bytes > 0);
    }

    #[test]
    fn dedupe_avoids_truncation() {
        // 200 identical lines: dedupe alone brings it far below
        // min_bytes, so no head/tail omission marker appears.
        let text = "same warning line here\n".repeat(200);
        assert!(text.len() > cfg().min_bytes);
        let mut body = body_with_tool(json!(text.clone()));
        let stats = apply_rtk(&mut body, &cfg());
        let out = body["messages"][2]["content"].as_str().unwrap();
        assert_eq!(
            out,
            "same warning line here\n[vibe-router rtk: repeated line collapsed: 200 identical consecutive lines shown once]\n"
        );
        assert!(!out.contains("omitted"), "{out}");
        assert_eq!(stats.saved_bytes, text.len() - out.len());
    }

    #[test]
    fn dedupe_then_truncate_when_still_large() {
        // A duplicate run plus many distinct lines: dedupe runs
        // first, truncation still applies to the remainder.
        let mut text = "dup\n".repeat(100);
        text.push_str(&numbered_lines(100, 40));
        let mut body = body_with_tool(json!(text));
        let stats = apply_rtk(&mut body, &cfg());
        let out = body["messages"][2]["content"].as_str().unwrap();
        assert!(out.contains("repeated line collapsed: 100"), "{out}");
        assert!(out.contains("omitted"), "{out}");
        assert!(stats.saved_bytes > 0);
    }

    #[test]
    fn non_consecutive_repeats_and_short_runs_preserved() {
        // Alternating lines never form a run; a run of 3 is
        // below the collapse floor. Truncation still applies,
        // and the head shows the alternation intact.
        let mut text = String::new();
        for i in 0..60 {
            text.push_str(if i % 2 == 0 {
                "alpha line padding padding\n"
            } else {
                "beta line padding padding\n"
            });
        }
        text.push_str(&"triple\n".repeat(3));
        text.push_str(&numbered_lines(60, 40));
        let mut body = body_with_tool(json!(text));
        apply_rtk(&mut body, &cfg());
        let out = body["messages"][2]["content"].as_str().unwrap();
        assert!(!out.contains("repeated line collapsed"), "{out}");
        assert!(out.contains("alpha line"), "{out}");
        assert!(out.contains("beta line"), "{out}");
    }

    #[test]
    fn dedupe_off_truncates_without_collapsing() {
        let text = "same warning line here\n".repeat(200);
        let mut body = body_with_tool(json!(text));
        let mut c = cfg();
        c.dedupe_repeated_lines = false;
        apply_rtk(&mut body, &c);
        let out = body["messages"][2]["content"].as_str().unwrap();
        assert!(out.contains("omitted"), "{out}");
        assert!(!out.contains("repeated line collapsed"), "{out}");
    }

    #[test]
    fn utf8_boundaries_kept_whole() {
        // Multi-byte lines: kept head/tail lines are whole, the
        // output is valid UTF-8 by construction, and no line is
        // split mid-character.
        let mut text = String::new();
        for i in 0..100 {
            text.push_str(&format!("líne {i:03} — ünïcode ✓✓✓✓✓✓✓✓\n"));
        }
        assert!(text.len() > cfg().min_bytes);
        let mut body = body_with_tool(json!(text));
        let stats = apply_rtk(&mut body, &cfg());
        let out = body["messages"][2]["content"].as_str().unwrap();
        assert!(stats.saved_bytes > 0);
        for line in out.lines() {
            if line.starts_with("líne") {
                assert!(line.ends_with("✓✓✓✓✓✓✓✓"), "whole line kept: {line}");
            }
        }
        assert!(out.contains("omitted"), "{out}");
    }

    #[test]
    fn idempotent_and_already_marked_skipped() {
        let text = numbered_lines(100, 40);
        let mut body = body_with_tool(json!(text));
        let first = apply_rtk(&mut body, &cfg());
        assert!(first.saved_bytes > 0);
        let once = body.clone();
        // Even with a much smaller threshold (so the compressed
        // text is still eligible by size), the marker skips it.
        let mut aggressive = cfg();
        aggressive.min_bytes = 1_024;
        aggressive.head_bytes = 256;
        aggressive.tail_bytes = 256;
        assert_eq!(apply_rtk(&mut body, &aggressive), RtkStats::default());
        assert_eq!(body, once);
    }

    #[test]
    fn cache_control_skips_message_and_part() {
        let text = numbered_lines(100, 40);
        // Message-level cache_control: whole result skipped.
        let mut body = body_with_tool(json!(text.clone()));
        body["messages"][2]["cache_control"] = json!({"type": "ephemeral"});
        let before = body.clone();
        assert_eq!(apply_rtk(&mut body, &cfg()), RtkStats::default());
        assert_eq!(body, before);

        // Part-level: that part is protected, its sibling still
        // compresses.
        let mut body = body_with_tool(json!([
            {"type": "text", "text": text.clone(),
             "cache_control": {"type": "ephemeral"}},
            {"type": "text", "text": text}
        ]));
        let stats = apply_rtk(&mut body, &cfg());
        assert_eq!(stats.tool_results, 1);
        let parts = body["messages"][2]["content"].as_array().unwrap();
        assert_eq!(parts[0]["text"].as_str().unwrap().len(), 4_000);
        assert!(parts[1]["text"].as_str().unwrap().contains("omitted"));
    }

    #[test]
    fn keep_latest_protects_newest_results() {
        let text = numbered_lines(100, 40);
        // Tool result after the last assistant: newest evidence.
        let mut body = json!({"messages": [
            {"role": "user", "content": "run"},
            {"role": "assistant", "content": null,
             "tool_calls": [{"id": "c1", "type": "function",
                             "function": {"name": "f", "arguments": "{}"}}]},
            {"role": "tool", "tool_call_id": "c1", "content": text.clone()}
        ]});
        let before = body.clone();
        assert_eq!(apply_rtk(&mut body, &cfg()), RtkStats::default());
        assert_eq!(body, before);

        // keep_latest off: the same result compresses.
        let mut c = cfg();
        c.keep_latest = false;
        let stats = apply_rtk(&mut body, &c);
        assert_eq!(stats.tool_results, 1);

        // No assistant at all: everything is "latest".
        let mut body = json!({"messages": [
            {"role": "tool", "tool_call_id": "c1", "content": text}
        ]});
        assert_eq!(apply_rtk(&mut body, &cfg()), RtkStats::default());
    }

    #[test]
    fn array_parts_compress_independently() {
        let big = numbered_lines(100, 40);
        let small = numbered_lines(60, 20);
        let mut body = body_with_tool(json!([
            {"type": "text", "text": big},
            {"type": "image_url", "image_url": {"url": "data:..."}},
            {"type": "text", "text": small.clone()}
        ]));
        let stats = apply_rtk(&mut body, &cfg());
        assert_eq!(stats.tool_results, 1);
        let parts = body["messages"][2]["content"].as_array().unwrap();
        assert!(parts[0]["text"].as_str().unwrap().contains("omitted"));
        assert_eq!(parts[1]["type"], "image_url", "non-text untouched");
        assert_eq!(parts[2]["text"], small, "small part untouched");
        // Stats count canonical text bytes only.
        assert_eq!(stats.original_bytes, 4_000);
    }

    #[test]
    fn verbatim_dual_write_string_and_array() {
        let text = numbered_lines(100, 40);
        // Preserved turn: first canonical message of the turn
        // carries the verbatim blocks; the tool message follows.
        for verbatim_content in [
            json!(text.clone()),
            json!([{"type": "text", "text": text.clone()}]),
        ] {
            let array_shape = verbatim_content.is_array();
            let mut body = json!({"messages": [
                {"role": "user", "content": "mixed",
                 "_vibe_turn": 1, "_vibe_anthropic_role": "user",
                 "_vibe_anthropic_blocks": [
                     {"type": "text", "text": "mixed"},
                     {"type": "tool_result", "tool_use_id": "c1",
                      "content": verbatim_content}
                 ]},
                {"role": "tool", "tool_call_id": "c1", "content": text.clone(),
                 "_vibe_turn": 1},
                {"role": "assistant", "content": "done"}
            ]});
            let stats = apply_rtk(&mut body, &cfg());
            assert_eq!(stats.tool_results, 1);
            let canonical = body["messages"][1]["content"].as_str().unwrap();
            assert!(canonical.contains("omitted"), "{canonical}");
            let block = &body["messages"][0]["_vibe_anthropic_blocks"][1];
            if array_shape {
                let parts = block["content"].as_array().unwrap();
                assert_eq!(parts.len(), 1);
                assert_eq!(parts[0]["text"], canonical, "dual-write matches");
            } else {
                assert_eq!(block["content"], canonical, "dual-write matches");
            }
            // Saved bytes counted once, not per copy.
            assert_eq!(stats.original_bytes, text.len());
        }
    }

    #[test]
    fn complex_verbatim_skips_result_entirely() {
        let text = numbered_lines(100, 40);
        for verbatim_content in [
            // Media part inside the verbatim result.
            json!([{"type": "text", "text": text.clone()},
                   {"type": "image", "source": {"type": "base64", "data": "..."}}]),
            // Citations on the text part.
            json!([{"type": "text", "text": text.clone(),
                    "citations": [{"type": "char_location"}]}]),
            // Cache breakpoint on the part.
            json!([{"type": "text", "text": text.clone(),
                    "cache_control": {"type": "ephemeral"}}]),
        ] {
            let mut body = json!({"messages": [
                {"role": "user", "content": "mixed",
                 "_vibe_turn": 1, "_vibe_anthropic_role": "user",
                 "_vibe_anthropic_blocks": [
                     {"type": "tool_result", "tool_use_id": "c1",
                      "content": verbatim_content}
                 ]},
                {"role": "tool", "tool_call_id": "c1", "content": text.clone(),
                 "_vibe_turn": 1},
                {"role": "assistant", "content": "done"}
            ]});
            let before = body.clone();
            assert_eq!(
                apply_rtk(&mut body, &cfg()),
                RtkStats::default(),
                "complex verbatim skips canonical too"
            );
            assert_eq!(body, before);
        }
    }

    #[test]
    fn untouched_roles_and_tool_definitions() {
        let text = numbered_lines(100, 40);
        let mut body = json!({
            "messages": [
                {"role": "system", "content": text.clone()},
                {"role": "user", "content": text.clone()},
                {"role": "assistant", "content": text.clone(),
                 "tool_calls": [{"id": "c1", "type": "function",
                                 "function": {"name": "f",
                                              "arguments": text.clone()}}]},
                {"role": "function", "name": "f", "content": text.clone()},
                {"role": "assistant", "content": "done"}
            ],
            "tools": [{"type": "function",
                       "function": {"name": "f", "description": text,
                                    "parameters": {"type": "object"}}}]
        });
        let stats = apply_rtk(&mut body, &cfg());
        // Only the legacy `function` result compresses.
        assert_eq!(stats.tool_results, 1);
        assert!(body["messages"][3]["content"]
            .as_str()
            .unwrap()
            .contains("omitted"));
        for i in [0, 1, 2] {
            assert_eq!(
                body["messages"][i]["content"].as_str().unwrap().len(),
                4_000,
                "message {i} untouched"
            );
        }
        assert_eq!(
            body["messages"][2]["tool_calls"][0]["function"]["arguments"]
                .as_str()
                .unwrap()
                .len(),
            4_000
        );
        assert_eq!(
            body["tools"][0]["function"]["description"]
                .as_str()
                .unwrap()
                .len(),
            4_000
        );
    }

    #[test]
    fn many_tiny_tool_results_stay_linear() {
        // Wave 68 audit regression: verbatim lookup used to
        // scan every message per tool result before checking
        // eligibility, so 30k tiny tool results cost ~10^9
        // message visits. Eligibility-first + one index
        // build is linear; the bound is generous (the old
        // code needs many seconds in a debug build, the new
        // code milliseconds).
        let mut messages: Vec<Value> = (0..30_000)
            .map(|i| {
                json!({"role": "tool", "tool_call_id": format!("c{i}"),
                       "content": "tiny"})
            })
            .collect();
        messages.push(json!({"role": "assistant", "content": "done"}));
        let mut body = json!({"messages": messages});
        let started = std::time::Instant::now();
        let stats = apply_rtk(&mut body, &cfg());
        let elapsed = started.elapsed();
        assert_eq!(stats, RtkStats::default());
        assert!(
            elapsed < std::time::Duration::from_secs(3),
            "30k tiny tool results took {elapsed:?} (quadratic verbatim scan?)"
        );
    }

    #[test]
    fn odd_shapes_do_not_corrupt() {
        let mut body = json!({"model": "m"});
        assert_eq!(apply_rtk(&mut body, &cfg()), RtkStats::default());
        assert_eq!(body, json!({"model": "m"}));
        // Null / numeric tool content: left alone.
        let mut body = body_with_tool(Value::Null);
        let before = body.clone();
        assert_eq!(apply_rtk(&mut body, &cfg()), RtkStats::default());
        assert_eq!(body, before);
    }
}
