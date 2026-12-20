//! Bounded response healing (wave 70 batch B): opt-in,
//! syntax-only repair of JSON text a model was asked to
//! produce — message content when JSON was requested, and
//! tool-call argument strings whenever healing is on.
//!
//! The repair list is closed. Exactly five repairs exist:
//!
//! 1. strip one surrounding markdown fence;
//! 2. extract a single balanced top-level `{...}` / `[...]`
//!    when prose surrounds it (two candidate values, an extra
//!    closer, or a comment in the prose is unrepairable);
//! 3. remove trailing commas outside strings;
//! 4. escape raw control characters (U+0000–U+001F) inside
//!    strings;
//! 5. append missing closing `]` / `}` in stack order, only
//!    when the finish is not truncation and the text does not
//!    end mid-string, mid-number, or mid-literal.
//!
//! Nothing else is ever repaired: no single quotes, unquoted
//! keys, comments, `NaN` / `Infinity`, type coercion, added
//! or removed fields, duplicate-key removal, or schema /
//! semantic repair. A candidate is accepted only when the
//! repaired text parses as JSON and — for `json_object`
//! content and tool arguments — is a top-level object;
//! otherwise the original text is returned unchanged.
//! Healing therefore never fails a request and never
//! fabricates completeness for a truncated answer: an
//! unrepairable string passes through verbatim.
//!
//! Valid JSON passes byte-identical (no reserialization),
//! and healed text is the repaired text itself, so key
//! order and number formatting survive exactly. This module
//! is pure: no I/O, no logging (content is never logged),
//! no new dependencies.

use serde_json::Value;

/// One repair from the closed list. The wire spellings are
/// the `x-vibe-response-healed-kinds` vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HealKind {
    /// One surrounding markdown fence was stripped.
    Fence,
    /// A single balanced top-level value was extracted from
    /// surrounding prose.
    Extract,
    /// A trailing comma outside a string was removed.
    TrailingComma,
    /// A raw control character inside a string was escaped.
    ControlChar,
    /// Missing closing `]` / `}` were appended.
    MissingClose,
}

impl HealKind {
    /// Wire spelling in the healed-kinds header.
    pub fn as_str(self) -> &'static str {
        match self {
            HealKind::Fence => "fence",
            HealKind::Extract => "extract",
            HealKind::TrailingComma => "trailing_comma",
            HealKind::ControlChar => "control_char",
            HealKind::MissingClose => "missing_close",
        }
    }

    /// Canonical reporting order (the closed-list order),
    /// independent of pipeline order.
    const ORDER: [HealKind; 5] = [
        HealKind::Fence,
        HealKind::Extract,
        HealKind::TrailingComma,
        HealKind::ControlChar,
        HealKind::MissingClose,
    ];
}

/// Outcome of healing one eligible string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HealOutcome {
    /// Already valid (and, where required, a top-level
    /// object): passes byte-identical, no repair attempted.
    Valid,
    /// Repaired text plus the kinds applied, in canonical
    /// order. The text parses and meets the top-level rule.
    Healed(String, Vec<HealKind>),
    /// Not valid and not repairable within the closed list:
    /// the caller returns the original unchanged.
    Unrepairable,
}

/// What top-level shape healed message content must have,
/// derived from how JSON was requested. Tool arguments
/// always require an object and do not use this.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HealingContentMode {
    /// `json_object`: the result must be a top-level object.
    JsonObject,
    /// `json_schema` (or Anthropic `output_config.format`):
    /// any top-level JSON value the schema admits; syntax
    /// healing does not judge the schema.
    JsonAny,
}

/// Aggregate outcome of healing one canonical response body.
/// Counts are per eligible string: `attempted` counts only
/// strings that were not already valid-and-acceptable, so
/// `attempted == healed + unrepairable` always holds.
/// Empty / whitespace-only strings are not attempted (a
/// no-argument tool call's `""` is absence, not damage).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HealingStats {
    pub attempted: usize,
    pub healed: usize,
    pub unrepairable: usize,
    kinds: Vec<HealKind>,
}

impl HealingStats {
    /// True when at least one string was repaired.
    pub fn healed_any(&self) -> bool {
        self.healed > 0
    }

    /// Comma-joined kind spellings in canonical order
    /// (`fence,trailing_comma`), empty when nothing healed.
    pub fn kinds_summary(&self) -> String {
        self.kinds
            .iter()
            .map(|kind| kind.as_str())
            .collect::<Vec<_>>()
            .join(",")
    }

    fn record(&mut self, outcome: &HealOutcome) {
        match outcome {
            HealOutcome::Valid => {}
            HealOutcome::Healed(_, kinds) => {
                self.attempted += 1;
                self.healed += 1;
                for kind in kinds {
                    if !self.kinds.contains(kind) {
                        self.kinds.push(*kind);
                    }
                }
                self.kinds
                    .sort_by_key(|kind| HealKind::ORDER.iter().position(|k| k == kind));
            }
            HealOutcome::Unrepairable => {
                self.attempted += 1;
                self.unrepairable += 1;
            }
        }
    }
}

/// True when `text` parses as JSON and, when
/// `require_object`, is a top-level object.
fn acceptable(text: &str, require_object: bool) -> bool {
    match serde_json::from_str::<Value>(text) {
        Ok(value) => !require_object || value.is_object(),
        Err(_) => false,
    }
}

/// Strip one surrounding markdown fence, returning the inner
/// text verbatim. The opening fence must be its own line
/// (```` ``` ```` plus an optional language tag) and the
/// closing fence must end the trimmed text. A second fence
/// inside is not stripped here — only one fence is in the
/// closed list, so the caller treats that as unrepairable
/// rather than extracting through it.
fn strip_one_fence(text: &str) -> Option<&str> {
    let trimmed = text.trim();
    let after_open = trimmed.strip_prefix("```")?;
    let newline = after_open.find('\n')?;
    let tag = after_open[..newline].trim();
    if !tag
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'+' | b'.'))
    {
        return None;
    }
    let rest = after_open[newline + 1..].trim_end();
    let inner = rest.strip_suffix("```")?;
    // The closing fence is its own line (or the whole rest):
    // a ``` glued to the value is string content or prose,
    // not a fence this repair may claim.
    if !inner.is_empty() && !inner.ends_with('\n') {
        return None;
    }
    // The fence lines are the repair; whitespace that only
    // separated them from the value goes with them.
    Some(inner.trim())
}

/// Structural scan of `bytes` from the first opener:
/// string-aware (escapes honoured, raw control characters
/// do not end a string), stack of expected closers.
enum Scan {
    /// Balanced value ends at this byte index (exclusive).
    Balanced(usize),
    /// EOF with these closers still owed, innermost last.
    Unclosed(Vec<u8>),
    /// EOF inside a string.
    MidString,
    /// A closer that does not match the innermost opener.
    Mismatch,
}

fn scan_from(bytes: &[u8], start: usize) -> Scan {
    let mut stack: Vec<u8> = Vec::new();
    let mut in_string = false;
    let mut escaped = false;
    for (offset, &byte) in bytes[start..].iter().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'{' => stack.push(b'}'),
            b'[' => stack.push(b']'),
            b'}' | b']' => match stack.pop() {
                Some(expected) if expected == byte => {
                    if stack.is_empty() {
                        return Scan::Balanced(start + offset + 1);
                    }
                }
                _ => return Scan::Mismatch,
            },
            _ => {}
        }
    }
    if in_string {
        Scan::MidString
    } else if stack.is_empty() {
        // No opener was ever seen; the caller only scans
        // from an opener, so this is unreachable in
        // practice and treated as a mismatch, never healed.
        Scan::Mismatch
    } else {
        Scan::Unclosed(stack)
    }
}

/// Escape raw control bytes inside strings. Returns the
/// rewritten text and whether anything changed. Bytes
/// outside strings (JSON whitespace included) are copied
/// verbatim; a non-whitespace control outside a string
/// stays and the final parse rejects it.
fn escape_control_chars(text: &str) -> (String, bool) {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut in_string = false;
    let mut escaped = false;
    let mut changed = false;
    for &byte in bytes {
        if in_string && !escaped && byte < 0x20 {
            changed = true;
            match byte {
                0x08 => out.extend_from_slice(b"\\b"),
                0x0C => out.extend_from_slice(b"\\f"),
                b'\n' => out.extend_from_slice(b"\\n"),
                b'\r' => out.extend_from_slice(b"\\r"),
                b'\t' => out.extend_from_slice(b"\\t"),
                other => out.extend_from_slice(format!("\\u{other:04x}").as_bytes()),
            }
            continue;
        }
        out.push(byte);
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
        } else if byte == b'"' {
            in_string = true;
        }
    }
    // Byte-wise ASCII-only edits of a &str stay valid UTF-8.
    (
        String::from_utf8(out).unwrap_or_else(|_| text.to_string()),
        changed,
    )
}

/// Remove commas whose next non-whitespace byte is `}` or
/// `]`, outside strings only. Returns the rewritten text
/// and whether anything changed.
fn remove_trailing_commas(text: &str) -> (String, bool) {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut in_string = false;
    let mut escaped = false;
    let mut changed = false;
    for (index, &byte) in bytes.iter().enumerate() {
        if !in_string && byte == b',' {
            let next = bytes[index + 1..]
                .iter()
                .find(|b| !matches!(b, b' ' | b'\t' | b'\n' | b'\r'));
            if matches!(next, Some(b'}' | b']')) {
                changed = true;
                continue;
            }
        }
        out.push(byte);
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
        } else if byte == b'"' {
            in_string = true;
        }
    }
    (
        String::from_utf8(out).unwrap_or_else(|_| text.to_string()),
        changed,
    )
}

/// True when the trimmed text ends mid-number or
/// mid-literal, so appending closers would fabricate the
/// rest of a token. A digit or a complete literal at the
/// end is a finished token when the finish is not
/// truncation (the caller gates that separately); an
/// incomplete fraction/exponent (`1.`, `1e`, `1e+`) or a
/// proper prefix of `true` / `false` / `null` is not.
fn ends_mid_token(text: &str) -> bool {
    let trimmed = text.trim_end();
    let bytes = trimmed.as_bytes();
    let Some(&last) = bytes.last() else {
        return true;
    };
    if last == b'-' || last == b'+' {
        // `1e+` / a bare sign: the number never arrived.
        return true;
    }
    if last == b'.' && bytes.len() >= 2 && bytes[bytes.len() - 2].is_ascii_digit() {
        return true;
    }
    if (last == b'e' || last == b'E')
        && bytes.len() >= 2
        && (bytes[bytes.len() - 2].is_ascii_digit() || bytes[bytes.len() - 2] == b'.')
    {
        return true;
    }
    // Trailing bare word: a proper prefix of a literal is
    // mid-literal. A complete literal, `NaN`, `Infinity`,
    // or any other word is left to the final parse, which
    // rejects everything but the literals.
    let word_start = bytes
        .iter()
        .rposition(|b| !b.is_ascii_alphabetic())
        .map_or(0, |pos| pos + 1);
    let word = &trimmed[word_start..];
    !word.is_empty()
        && ["true", "false", "null"]
            .iter()
            .any(|literal| literal.len() > word.len() && literal.starts_with(word))
}

/// Heal one eligible string. `require_object` is set for
/// `json_object` content and every tool-argument string.
/// `truncated` is the choice's finish stating truncation
/// (`length` / `max_tokens` / `incomplete`): it disables
/// only the missing-closer repair, the one that could
/// dress a cut-off answer as complete.
pub fn heal_json_text(text: &str, require_object: bool, truncated: bool) -> HealOutcome {
    if acceptable(text, require_object) {
        return HealOutcome::Valid;
    }
    let mut kinds: Vec<HealKind> = Vec::new();
    let mut candidate = text.to_string();

    // (1) One surrounding markdown fence.
    if let Some(inner) = strip_one_fence(&candidate) {
        if inner.trim_start().starts_with("```") {
            return HealOutcome::Unrepairable;
        }
        candidate = inner.to_string();
        kinds.push(HealKind::Fence);
        if acceptable(&candidate, require_object) {
            return HealOutcome::Healed(candidate, kinds);
        }
    }

    // (2) Extract a single balanced top-level value from
    // surrounding prose. The first opener starts the only
    // candidate: a bracket in the trailing prose is a
    // second candidate value or an extra closer, and a
    // comment marker in either prose side is a comment —
    // none of those is in the closed list.
    let bytes = candidate.as_bytes();
    let Some(start) = bytes.iter().position(|b| matches!(b, b'{' | b'[')) else {
        return HealOutcome::Unrepairable;
    };
    let prefix = &candidate[..start];
    // A raw control character in the prose is damage, not
    // prose (the control-char repair covers strings only).
    let prose_has_control = |prose: &str| {
        prose
            .bytes()
            .any(|b| b < 0x20 && !matches!(b, b'\t' | b'\n' | b'\r'))
    };
    if prefix.contains("//") || prefix.contains("/*") || prose_has_control(prefix) {
        return HealOutcome::Unrepairable;
    }
    let prose_before = !prefix.trim().is_empty();
    match scan_from(bytes, start) {
        Scan::Mismatch | Scan::MidString => return HealOutcome::Unrepairable,
        Scan::Balanced(end) => {
            let suffix = &candidate[end..];
            if suffix.contains(['{', '}', '[', ']'])
                || suffix.contains("//")
                || suffix.contains("/*")
                || prose_has_control(suffix)
            {
                return HealOutcome::Unrepairable;
            }
            if prose_before || !suffix.trim().is_empty() {
                candidate = candidate[start..end].to_string();
                kinds.push(HealKind::Extract);
            }
        }
        Scan::Unclosed(_) => {
            if prose_before {
                candidate = candidate[start..].to_string();
                kinds.push(HealKind::Extract);
            }
        }
    }

    // (4) Raw control characters inside strings. (Done
    // before the missing-closer scan so that scan and the
    // trailing-comma pass see the same string boundaries
    // the final parse will.)
    let (escaped, changed) = escape_control_chars(&candidate);
    if changed {
        candidate = escaped;
        kinds.push(HealKind::ControlChar);
    }

    // (5) Missing closers, in stack order, only when the
    // finish is not truncation and the text does not end
    // mid-token. Mid-string was already refused above;
    // the rescan also catches a mismatch the control-char
    // pass could not have introduced but keeps this step
    // honest on its own.
    let bytes = candidate.as_bytes();
    if let Some(start) = bytes.iter().position(|b| matches!(b, b'{' | b'[')) {
        match scan_from(bytes, start) {
            Scan::Mismatch | Scan::MidString => return HealOutcome::Unrepairable,
            Scan::Balanced(_) => {}
            Scan::Unclosed(stack) => {
                if truncated || ends_mid_token(&candidate) {
                    return HealOutcome::Unrepairable;
                }
                for closer in stack.iter().rev() {
                    candidate.push(*closer as char);
                }
                kinds.push(HealKind::MissingClose);
            }
        }
    }

    // (3) Trailing commas outside strings. Last, so a
    // comma before an appended closer (`{"a":1,` with a
    // missing `}`) is judged against the completed shape.
    let (pruned, changed) = remove_trailing_commas(&candidate);
    if changed {
        candidate = pruned;
        kinds.push(HealKind::TrailingComma);
    }

    if kinds.is_empty() || candidate == text {
        return HealOutcome::Unrepairable;
    }
    if !acceptable(&candidate, require_object) {
        return HealOutcome::Unrepairable;
    }
    kinds.sort_by_key(|kind| HealKind::ORDER.iter().position(|k| k == kind));
    HealOutcome::Healed(candidate, kinds)
}

/// True when a canonical `finish_reason` states truncation:
/// `length` (the canonical spelling every upstream format
/// maps to), plus the `max_tokens` / `incomplete` spellings
/// should one ever reach the canonical body unmapped.
/// Trimmed (wave 72 audit, mirroring the wave-71 streaming
/// trim): a padded `" length "` is the truncation it
/// states, and exact-matching it let missing closers
/// fabricate completeness.
fn finish_is_truncation(finish_reason: Option<&str>) -> bool {
    matches!(
        finish_reason.map(str::trim),
        Some("length" | "max_tokens" | "incomplete")
    )
}

/// Heal one eligible string slot in place, booking the
/// outcome. Empty / whitespace-only strings are absence,
/// not damage, and are never attempted.
fn heal_slot(slot: &mut Value, require_object: bool, truncated: bool, stats: &mut HealingStats) {
    let Some(text) = slot.as_str() else {
        return;
    };
    if text.trim().is_empty() {
        return;
    }
    let outcome = heal_json_text(text, require_object, truncated);
    if let HealOutcome::Healed(healed, _) = &outcome {
        *slot = Value::String(healed.clone());
    }
    stats.record(&outcome);
}

/// Heal a canonical (OpenAI-shaped) non-streaming response
/// body in place, after finish-reason normalization and
/// before cost injection / surface conversion, so every
/// client surface serves the same healed text (Anthropic
/// `tool_use.input` and Responses `function_call.arguments`
/// derive from the canonical arguments healed here; an
/// already-object `input` is never touched because it is
/// never a string slot).
///
/// Eligible slots per choice: `message.content` when it is
/// a string and JSON was requested (`content_mode`), plus
/// every `tool_calls[].function.arguments` and the legacy
/// `function_call.arguments` whenever healing is on.
/// Content-part arrays, refusals, and reasoning fields are
/// untouched; plain-text requests (`content_mode: None`)
/// have their content left exactly as sent.
pub fn heal_canonical_response(
    body: &mut Value,
    content_mode: Option<HealingContentMode>,
) -> HealingStats {
    let mut stats = HealingStats::default();
    let Some(choices) = body.get_mut("choices").and_then(Value::as_array_mut) else {
        return stats;
    };
    for choice in choices.iter_mut() {
        let truncated = finish_is_truncation(choice.get("finish_reason").and_then(Value::as_str));
        let Some(message) = choice.get_mut("message") else {
            continue;
        };
        if let Some(mode) = content_mode {
            if let Some(content) = message.get_mut("content") {
                if content.is_string() {
                    heal_slot(
                        content,
                        mode == HealingContentMode::JsonObject,
                        truncated,
                        &mut stats,
                    );
                }
            }
        }
        if let Some(calls) = message.get_mut("tool_calls").and_then(Value::as_array_mut) {
            for call in calls.iter_mut() {
                if let Some(arguments) = call
                    .get_mut("function")
                    .and_then(|function| function.get_mut("arguments"))
                {
                    if arguments.is_string() {
                        heal_slot(arguments, true, truncated, &mut stats);
                    }
                }
            }
        }
        if let Some(arguments) = message
            .get_mut("function_call")
            .and_then(|call| call.get_mut("arguments"))
        {
            if arguments.is_string() {
                heal_slot(arguments, true, truncated, &mut stats);
            }
        }
    }
    stats
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn healed(text: &str, require_object: bool, truncated: bool) -> (String, Vec<&'static str>) {
        match heal_json_text(text, require_object, truncated) {
            HealOutcome::Healed(healed, kinds) => {
                (healed, kinds.iter().map(|k| k.as_str()).collect())
            }
            other => panic!("expected healed for {text:?}, got {other:?}"),
        }
    }

    fn unrepairable(text: &str, require_object: bool, truncated: bool) {
        assert_eq!(
            heal_json_text(text, require_object, truncated),
            HealOutcome::Unrepairable,
            "{text:?}"
        );
    }

    #[test]
    fn valid_json_passes_byte_identical() {
        // Key order, number formatting, duplicate keys, and
        // surrounding whitespace all survive: no repair is
        // attempted on valid JSON, so nothing reserializes.
        for text in [
            r#"{"b":1.50e2,"a":1}"#,
            r#"{"a":1,"a":2}"#,
            "  {\"a\": [1, 2]} \n",
            r#"{"a":"x,}] ``` // not a comment"}"#,
        ] {
            assert_eq!(
                heal_json_text(text, true, false),
                HealOutcome::Valid,
                "{text}"
            );
        }
        assert_eq!(heal_json_text("[1,2]", false, false), HealOutcome::Valid);
        assert_eq!(heal_json_text("42", false, false), HealOutcome::Valid);
    }

    #[test]
    fn fence_strip() {
        let (text, kinds) = healed("```json\n{\"a\":1}\n```", true, false);
        assert_eq!(text.trim(), "{\"a\":1}");
        assert_eq!(kinds, ["fence"]);
        let (text, kinds) = healed("```\n[1,2]\n```", false, false);
        assert_eq!(text.trim(), "[1,2]");
        assert_eq!(kinds, ["fence"]);
        // Only one fence: a double fence is not stripped
        // twice and not extracted through.
        unrepairable("```json\n```json\n{\"a\":1}\n```\n```", true, false);
        // An unclosed fence is not a surrounding fence; the
        // balanced value inside still extracts as prose.
        let (text, kinds) = healed("```json\n{\"a\":1}", true, false);
        assert_eq!(text, "{\"a\":1}");
        assert_eq!(kinds, ["extract"]);
    }

    #[test]
    fn prose_extract_single_value_only() {
        let (text, kinds) = healed(
            "Here is the result: {\"a\":1} Hope that helps!",
            true,
            false,
        );
        assert_eq!(text, "{\"a\":1}");
        assert_eq!(kinds, ["extract"]);
        let (text, kinds) = healed("{\"a\":1}\nDone.", true, false);
        assert_eq!(text, "{\"a\":1}");
        assert_eq!(kinds, ["extract"]);
        // Two candidate values: unrepairable, never a guess.
        unrepairable("{\"a\":1} {\"b\":2}", true, false);
        unrepairable("[1] and [2]", false, false);
        // An extra closer is syntax damage outside the list.
        unrepairable("{\"a\":1}}", true, false);
        // A bracketed aside before the value makes the aside
        // the first candidate: conservative refusal.
        unrepairable("[note] {\"a\":1}", true, false);
        // Comments are never repaired away as prose.
        unrepairable("// result\n{\"a\":1}", true, false);
        unrepairable("{\"a\":1} /* done */", true, false);
    }

    #[test]
    fn trailing_commas_outside_strings_only() {
        let (text, kinds) = healed(r#"{"a":[1,2,],"b":3,}"#, true, false);
        assert_eq!(text, r#"{"a":[1,2],"b":3}"#);
        assert_eq!(kinds, ["trailing_comma"]);
        // Commas/brackets inside strings are content.
        let (text, kinds) = healed(r#"{"a":"x,}]",}"#, true, false);
        assert_eq!(text, r#"{"a":"x,}]"}"#);
        assert_eq!(kinds, ["trailing_comma"]);
        // Escaped quotes do not end the string early.
        let (text, _) = healed(r#"{"a":"x\"},",}"#, true, false);
        assert_eq!(text, r#"{"a":"x\"},"}"#);
        // A doubled comma is not a trailing comma.
        unrepairable(r#"{"a":1,,}"#, true, false);
    }

    #[test]
    fn raw_control_chars_inside_strings_only() {
        let (text, kinds) = healed("{\"a\":\"line1\nline2\tend\"}", true, false);
        assert_eq!(text, r#"{"a":"line1\nline2\tend"}"#);
        assert_eq!(kinds, ["control_char"]);
        let (text, kinds) = healed("{\"a\":\"x\u{1}y\"}", true, false);
        assert_eq!(text, r#"{"a":"x\u0001y"}"#);
        assert_eq!(kinds, ["control_char"]);
        // A control character outside a string is not in
        // the closed list.
        unrepairable("{\"a\":1}\u{1}", true, false);
    }

    #[test]
    fn missing_closers_in_stack_order() {
        let (text, kinds) = healed(r#"{"a":{"b":[1,2]}"#, true, false);
        assert_eq!(text, r#"{"a":{"b":[1,2]}}"#);
        assert_eq!(kinds, ["missing_close"]);
        let (text, _) = healed(r#"{"a":[[1],[2]]"#, true, false);
        assert_eq!(text, r#"{"a":[[1],[2]]}"#);
        // A finished number/literal may take its closers.
        let (text, _) = healed(r#"{"a":12"#, true, false);
        assert_eq!(text, r#"{"a":12}"#);
        let (text, _) = healed(r#"{"a":true"#, true, false);
        assert_eq!(text, r#"{"a":true}"#);
        // Mismatched closers are never rearranged.
        unrepairable(r#"{"a":[1}}"#, true, false);
        unrepairable(r#"{"a":1]"#, true, false);
    }

    #[test]
    fn missing_closers_refuse_truncation_and_mid_token() {
        // Truncation finish: never dressed as complete.
        unrepairable(r#"{"a":1"#, true, true);
        // Mid-string, mid-number, mid-literal endings.
        unrepairable(r#"{"a":"x}"#, true, false);
        unrepairable(r#"{"a":1."#, true, false);
        unrepairable(r#"{"a":1e"#, true, false);
        unrepairable(r#"{"a":1e+"#, true, false);
        unrepairable(r#"{"a":tru"#, true, false);
        unrepairable(r#"{"a":nul"#, true, false);
        unrepairable(r#"{"a":-"#, true, false);
        // Other repairs still apply under a truncation
        // finish when the value itself is complete.
        let (text, kinds) = healed("```json\n{\"a\":1}\n```", true, true);
        assert_eq!(text.trim(), "{\"a\":1}");
        assert_eq!(kinds, ["fence"]);
    }

    #[test]
    fn never_repairs_outside_the_closed_list() {
        for text in [
            "{'a':1}",          // single quotes
            "{a:1}",            // unquoted key
            "{\"a\":/*c*/1}",   // comment
            "{\"a\":NaN}",      // NaN
            "{\"a\":Infinity}", // Infinity
            "{\"a\":undefined}",
            "{\"a\" 1}", // missing colon
            "{\"a\":}",  // missing value
            "",          // empty (caller skips; here unrepairable)
            "not json at all",
        ] {
            unrepairable(text, true, false);
        }
    }

    #[test]
    fn top_level_object_rule() {
        // json_object / tool arguments: an array result is
        // rejected back to the original, repaired or not.
        unrepairable("[1,2]", true, false);
        unrepairable("```json\n[1,2,]\n```", true, false);
        unrepairable("Here: [1,2]", true, false);
        // json_schema: an array may heal.
        let (text, kinds) = healed("[1,2,]", false, false);
        assert_eq!(text, "[1,2]");
        assert_eq!(kinds, ["trailing_comma"]);
    }

    #[test]
    fn repairs_compose_and_preserve_text() {
        let (text, kinds) = healed("```json\n{\"b\":1.50e2,\"a\":[1,],}\n```", true, false);
        assert_eq!(text.trim(), r#"{"b":1.50e2,"a":[1]}"#);
        assert_eq!(kinds, ["fence", "trailing_comma"]);
        // Missing closer plus the comma before it.
        let (text, kinds) = healed(r#"{"a":1,"#, true, false);
        assert_eq!(text, r#"{"a":1}"#);
        assert_eq!(kinds, ["trailing_comma", "missing_close"]);
        // Prose plus missing closer under a clean finish.
        let (text, kinds) = healed("Result: {\"a\":1", true, false);
        assert_eq!(text, r#"{"a":1}"#);
        assert_eq!(kinds, ["extract", "missing_close"]);
    }

    #[test]
    fn canonical_response_slots_and_stats() {
        let mut body = json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "```json\n{\"a\":1,}\n```",
                    "refusal": "{\"not\": \"healed\",}",
                    "reasoning_content": "{\"not\": \"healed\",}",
                    "tool_calls": [
                        {"id": "c1", "type": "function",
                         "function": {"name": "f", "arguments": "{\"x\":1,}"}},
                        {"id": "c2", "type": "function",
                         "function": {"name": "g", "arguments": ""}},
                        {"id": "c3", "type": "custom",
                         "custom": {"name": "h", "input": "{\"x\":1,}"}}
                    ],
                    "function_call": {"name": "legacy", "arguments": "[1,2]"}
                },
                "finish_reason": "stop"
            }]
        });
        let stats = heal_canonical_response(&mut body, Some(HealingContentMode::JsonObject));
        let message = &body["choices"][0]["message"];
        assert_eq!(message["content"].as_str().unwrap().trim(), "{\"a\":1}");
        assert_eq!(
            message["tool_calls"][0]["function"]["arguments"],
            "{\"x\":1}"
        );
        // Empty arguments: absence, untouched and uncounted.
        assert_eq!(message["tool_calls"][1]["function"]["arguments"], "");
        // Custom tool input is free-form: untouched.
        assert_eq!(message["tool_calls"][2]["custom"]["input"], "{\"x\":1,}");
        // Legacy arguments healing to an array is rejected
        // to the original (top-level object required).
        assert_eq!(message["function_call"]["arguments"], "[1,2]");
        assert_eq!(message["refusal"], "{\"not\": \"healed\",}");
        assert_eq!(message["reasoning_content"], "{\"not\": \"healed\",}");
        assert_eq!(stats.attempted, 3);
        assert_eq!(stats.healed, 2);
        assert_eq!(stats.unrepairable, 1);
        assert!(stats.healed_any());
        assert_eq!(stats.kinds_summary(), "fence,trailing_comma");
    }

    #[test]
    fn canonical_plain_text_and_truncation_untouched() {
        // Plain-text request: content never touched, tool
        // arguments still heal; a length finish keeps its
        // missing brace.
        let mut body = json!({
            "choices": [
                {"message": {"role": "assistant",
                             "content": "```json\n{\"a\":1,}\n```"},
                 "finish_reason": "stop"},
                {"message": {"role": "assistant", "content": null,
                             "tool_calls": [{"id": "c1", "type": "function",
                                 "function": {"name": "f",
                                              "arguments": "{\"x\":1"}}]},
                 "finish_reason": "length"}
            ]
        });
        let stats = heal_canonical_response(&mut body, None);
        assert_eq!(
            body["choices"][0]["message"]["content"],
            "```json\n{\"a\":1,}\n```"
        );
        assert_eq!(
            body["choices"][1]["message"]["tool_calls"][0]["function"]["arguments"],
            "{\"x\":1"
        );
        assert_eq!(stats.attempted, 1);
        assert_eq!(stats.healed, 0);
        assert_eq!(stats.unrepairable, 1);
        assert!(!stats.healed_any());
        assert_eq!(stats.kinds_summary(), "");
    }

    #[test]
    fn canonical_padded_length_finish_is_truncation() {
        // Wave 72 audit: the streaming consumers trim finish
        // labels (wave 71), but healing exact-matched, so a
        // padded `" length "` let missing closers fabricate
        // completeness for a truncated answer. The padded
        // label is the truncation it states: unrepairable,
        // byte-identical.
        let mut body = json!({
            "choices": [{
                "message": {"role": "assistant", "content": "{\"a\":1",
                            "tool_calls": [{"id": "c1", "type": "function",
                                "function": {"name": "f",
                                             "arguments": "{\"x\":1"}}]},
                "finish_reason": " length "
            }]
        });
        let stats = heal_canonical_response(&mut body, Some(HealingContentMode::JsonObject));
        assert_eq!(body["choices"][0]["message"]["content"], "{\"a\":1");
        assert_eq!(
            body["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"],
            "{\"x\":1"
        );
        assert_eq!(stats.attempted, 2);
        assert_eq!(stats.healed, 0);
        assert_eq!(stats.unrepairable, 2);
    }

    #[test]
    fn canonical_content_part_arrays_untouched() {
        let mut body = json!({
            "choices": [{
                "message": {"role": "assistant",
                            "content": [{"type": "text",
                                         "text": "{\"a\":1,}"}]},
                "finish_reason": "stop"
            }]
        });
        let stats = heal_canonical_response(&mut body, Some(HealingContentMode::JsonObject));
        assert_eq!(
            body["choices"][0]["message"]["content"][0]["text"],
            "{\"a\":1,}"
        );
        assert_eq!(stats, HealingStats::default());
    }
}
