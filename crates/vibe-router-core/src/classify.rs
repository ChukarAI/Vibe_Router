//! Classification vocabulary: how an upstream failure is interpreted.
//!
//! The *rules* are config (`vibe-router-config` builds a [`ErrorClassifier`] from the
//! TOML table); the *decision shape* is core vocabulary so `vibe-router-routing` can
//! consume a classifier without depending on the config crate.
//!
//! A classifier returns an [`Outcome`] directly: for a fallback that is an
//! [`Outcome::Fallback`] carrying the cooldown and backoff level the rules
//! decided, so the routing loop hands one value to health accounting with no
//! intermediate representation to keep in sync.

use std::time::Duration;

use crate::Outcome;

/// Attempts and delay for retrying the *same* candidate before giving up on
/// it and falling over. Kept separate from [`Outcome`] because retry is a
/// per-candidate concern decided by a different table than failover.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryHint {
    pub attempts: u32,
    pub delay: Duration,
}

/// Classifies upstream failures and knows the same-candidate retry policy.
///
/// Implementations must be pure (no I/O, no state) so the routing loop stays
/// deterministic and the classifier is trivially testable.
pub trait ErrorClassifier: Send + Sync {
    /// Decide from HTTP status + error text, given the candidate's current
    /// exponential-backoff level.
    fn classify(&self, status: u16, body_text: &str, prev_level: u32) -> Outcome;

    /// Same-candidate retry policy for a status, if any.
    fn retry_for(&self, status: u16) -> Option<RetryHint>;

    /// [`Self::classify`] with the upstream's stated wait
    /// (`Retry-After` / in-stream `retry_after`) applied as a
    /// floor on a fallback verdict's cooldown: the candidate
    /// must not reopen before the wait the upstream stated,
    /// and a short stated wait must not under-cool below the
    /// rule verdict either (floor, never replacement). A
    /// non-fallback verdict (client error, failover without
    /// cooldown, context overflow) is the operator's stated
    /// policy and stands unchanged. Implementations with a
    /// configured cooldown ceiling override this to cap the
    /// floored cooldown at that ceiling; the default floors
    /// uncapped (health recording caps at its own bound).
    fn classify_with_retry_after(
        &self,
        status: u16,
        body_text: &str,
        prev_level: u32,
        retry_after: Option<Duration>,
    ) -> Outcome {
        floor_fallback_cooldown(
            self.classify(status, body_text, prev_level),
            retry_after,
            None,
        )
    }
}

/// Apply a stated wait as a floor on a fallback cooldown,
/// capped at `max_cooldown` when the classifier states one.
/// Shared by the trait default and the config classifier so
/// pre-stream (driver) and mid-stream (pump) verdicts floor
/// identically.
pub fn floor_fallback_cooldown(
    outcome: Outcome,
    retry_after: Option<Duration>,
    max_cooldown: Option<Duration>,
) -> Outcome {
    match (outcome, retry_after) {
        (Outcome::Fallback(mut fallback), Some(stated)) => {
            let floored = fallback.cooldown.unwrap_or(Duration::ZERO).max(stated);
            fallback.cooldown = Some(match max_cooldown {
                Some(cap) => floored.min(cap.max(Duration::from_millis(1))),
                None => floored,
            });
            Outcome::Fallback(fallback)
        }
        (other, _) => other,
    }
}

/// The wait an error message states in its own text
/// (wave 88 quota-failover): "retry in 19618 seconds",
/// "retry after 2 hours", "try again in 5 minutes".
/// Some upstreams state the quota window only there — no
/// `Retry-After` header, no `retry_after` field — and the
/// candidate then cooled only the short rule window,
/// reopened inside the stated wait, and burned failover
/// attempts on every request. Narrow phrase shapes only
/// (a retry verb, an optional softener, a number, a time
/// unit): "retry in 3 attempts" and a bare "5 minutes"
/// state no wait. The longest stated wait wins; the
/// result is capped at 7 days here and at the operator's
/// cooldown ceiling by the caller that floors with it.
pub fn parse_stated_wait(text: &str) -> Option<Duration> {
    const VERBS: &[&str] = &[
        "retry in ",
        "retry after ",
        "retrying in ",
        "try again in ",
        "try again after ",
    ];
    const SOFTENERS: &[&str] = &[
        "about ",
        "approximately ",
        "approx. ",
        "approx ",
        "~",
        "in ",
    ];
    const UNITS: &[(&str, u64)] = &[
        ("seconds", 1),
        ("second", 1),
        ("secs", 1),
        ("sec", 1),
        ("minutes", 60),
        ("minute", 60),
        ("mins", 60),
        ("min", 60),
        ("hours", 3_600),
        ("hour", 3_600),
        ("hrs", 3_600),
        ("hr", 3_600),
        ("days", 86_400),
        ("day", 86_400),
        ("s", 1),
        ("m", 60),
        ("h", 3_600),
        ("d", 86_400),
    ];
    let lower = text.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut best: Option<Duration> = None;
    for verb in VERBS {
        let mut from = 0;
        while let Some(pos) = lower[from..].find(verb) {
            let start = from + pos;
            from = start + 1;
            // Token boundary before the verb: "xretry in"
            // is not the phrase.
            if start > 0 && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_') {
                continue;
            }
            let mut rest = &lower[start + verb.len()..];
            for softener in SOFTENERS {
                if let Some(stripped) = rest.strip_prefix(softener) {
                    rest = stripped;
                    break;
                }
            }
            let rest = rest.trim_start_matches([' ', '\t']);
            // Number: digits with an optional decimal part.
            let num_len = rest
                .find(|c: char| !(c.is_ascii_digit() || c == '.'))
                .unwrap_or(rest.len());
            let Ok(value) = rest[..num_len].parse::<f64>() else {
                continue;
            };
            if !value.is_finite() || value <= 0.0 {
                continue;
            }
            let unit_rest = rest[num_len..].trim_start_matches([' ', '\t']);
            // Longest unit first so "seconds" wins over "s"
            // and the unit must end at a token boundary
            // ("5 meters" states no wait).
            let mut units: Vec<&(&str, u64)> = UNITS.iter().collect();
            units.sort_by_key(|(unit, _)| std::cmp::Reverse(unit.len()));
            for (unit, secs) in units {
                let Some(tail) = unit_rest.strip_prefix(unit) else {
                    continue;
                };
                if tail
                    .bytes()
                    .next()
                    .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_')
                {
                    continue;
                }
                let wait = Duration::from_secs_f64((value * *secs as f64).min(7.0 * 86_400.0));
                best = Some(best.map_or(wait, |b: Duration| b.max(wait)));
                break;
            }
        }
    }
    best
}

/// The HTTP status an in-stream error payload stands for, so
/// the driver's classifier (text rules, retry table, terminal
/// ranking) judges it exactly like the same error returned
/// pre-stream: an explicit numeric `code`/`status` wins, then
/// the known type/code vocabulary (Anthropic `overloaded_error`
/// (wave 89 batch B: a generic numeric 400/409/422 does not
/// override a typed quota/billing vocabulary, and typed
/// `context_length_exceeded` / `invalid_model` stand for the
/// 400 the classifier judges as candidate-scoped context
/// overflow / invalid model, not a generic 502),
/// is 529, Gemini `RESOURCE_EXHAUSTED` is 429, …), then the
/// message's own rate-limit/overload wording, else 502. A
/// stated `retry_after` (seconds) rides along for the retry
/// floor / terminal `Retry-After`. One shared verdict for
/// every layer that meets the payload (commit gate, stream
/// pump health/key accounting, client-surface usage rows),
/// so a typed error cannot classify one way pre-content
/// and as a generic 502 after it (wave 76 audit).
pub fn in_stream_error_status(error: &serde_json::Value) -> (u16, Option<Duration>) {
    let retry_after = error
        .get("retry_after")
        .and_then(|v| {
            v.as_f64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
        })
        .filter(|secs| secs.is_finite() && *secs > 0.0)
        // Clamp before converting: `from_secs_f64` panics on
        // an absurd stated wait (1e300), and the error layer
        // caps the advertised wait at one day anyway.
        .map(|secs| Duration::from_secs_f64(secs.min(86_400.0)));
    let vocabulary = ["type", "code", "status"]
        .iter()
        .filter_map(|field| error.get(field).and_then(serde_json::Value::as_str))
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    for field in ["code", "status"] {
        let numeric = error.get(field).and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
        });
        if let Some(code) = numeric {
            if (400..=599).contains(&code) {
                // A generic client-error numeric does not
                // override a typed quota/billing verdict
                // (wave 89 batch B): `{"code":400,"type":
                // "insufficient_quota"}` is the account quota
                // fault, and judging it as a plain 400 made
                // it terminal. Typed context/invalid-model
                // vocabulary under a 400 stays 400 below via
                // the detail text, exactly as pre-stream.
                if matches!(code, 400 | 409 | 422) {
                    if vocabulary.contains("quota")
                        || vocabulary.contains("rate_limit")
                        || vocabulary.contains("resource_exhausted")
                    {
                        return (429, retry_after);
                    }
                    if vocabulary.contains("billing") || vocabulary.contains("payment") {
                        return (402, retry_after);
                    }
                }
                return (code as u16, retry_after);
            }
        }
    }
    // A string-shaped error (the Ollama spelling, and some
    // OpenAI-shaped gateways) states no type/code: its own
    // wording is the message evidence, exactly as the
    // top-level-error normalizer treats it.
    let message = error
        .get("message")
        .and_then(serde_json::Value::as_str)
        .or_else(|| error.as_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let status = if vocabulary.contains("rate_limit")
        || vocabulary.contains("too_many_requests")
        || vocabulary.contains("resource_exhausted")
        || vocabulary.contains("quota")
    {
        429
    } else if vocabulary.contains("overloaded") {
        529
    } else if vocabulary.contains("authentication")
        || vocabulary.contains("invalid_api_key")
        || vocabulary.contains("unauthenticated")
    {
        401
    } else if vocabulary.contains("permission") {
        403
    } else if vocabulary.contains("billing") || vocabulary.contains("payment") {
        402
    } else if vocabulary.contains("context_length_exceeded")
        || vocabulary.contains("context_window_exceeded")
        || vocabulary.contains("invalid_model")
        || vocabulary.contains("unknown_model")
        || vocabulary.contains("invalid_alias")
        || vocabulary.contains("unknown_alias")
    {
        // Candidate-scoped 400 shapes (wave 89 batch B): the
        // classifier's context-overflow / invalid-model
        // wording judges the detail text, which carries this
        // vocabulary as its code. A generic 502 here cooled
        // the candidate as a provider fault instead.
        400
    } else if vocabulary.contains("not_found") {
        404
    } else if vocabulary.contains("invalid_request") || vocabulary.contains("invalid_argument") {
        400
    } else if vocabulary.contains("unavailable") {
        503
    } else if vocabulary.contains("deadline") || vocabulary.contains("timeout") {
        504
    } else if message.contains("rate limit")
        || message.contains("too many requests")
        || message.contains("quota")
    {
        429
    } else if message.contains("overloaded") {
        529
    } else {
        // Includes `api_error`/`server_error`/`internal` and a
        // provider content block (`content_filter`): a
        // candidate-scoped 502 the chain can fail over from,
        // never a client-error verdict on the request itself.
        502
    };
    (status, retry_after)
}

/// Scrub credential shapes out of an upstream error message
/// before it reaches the client, the logs, or the classifier
/// (wave 89 batch A): an upstream that echoes the presented
/// key in its refusal (`invalid api key sk-…`, a signed URL,
/// `Authorization: Bearer …`) used to relay that secret
/// verbatim on every surface that surfaces the message. The
/// shapes are the guardrails API-key prefixes (mirrored from
/// `vibe-router-translate`'s `KEY_PREFIXES`, plus the AWS
/// access-key ids that scanner also knows), a `Bearer`
/// token, an `api_key=` / `key=` query value, and URL
/// userinfo (`scheme://user:pass@host`). Only the credential
/// span is replaced (`[redacted]`), so the provider's own
/// wording the classifier judges — quota, overloaded, retry
/// waits — survives intact. Placeholder tails (`sk-xxxx…`,
/// docs examples) are not credentials and stay, exactly as
/// the guardrails scanner reads them.
pub fn scrub_upstream_error_message(text: &str) -> String {
    // `(prefix, minimum tail length)`, tail charset
    // `[A-Za-z0-9_-]`: the guardrails `KEY_PREFIXES` table.
    const KEY_PREFIXES: &[(&str, usize)] = &[
        ("sk-ant-", 20),
        ("sk-proj-", 20),
        ("sk-", 20),
        ("sk_live_", 16),
        ("sk_test_", 16),
        ("rk_live_", 16),
        ("whsec_", 16),
        ("ghp_", 20),
        ("gho_", 20),
        ("ghu_", 20),
        ("ghs_", 20),
        ("ghr_", 20),
        ("github_pat_", 20),
        ("glpat-", 20),
        ("xoxb-", 10),
        ("xoxp-", 10),
        ("xoxa-", 10),
        ("xoxr-", 10),
        ("xoxs-", 10),
        ("AIza", 35),
    ];
    fn placeholder_word(tail: &str) -> bool {
        let lower = tail.to_ascii_lowercase();
        [
            "xxxx",
            "example",
            "placeholder",
            "your-",
            "your_",
            "changeme",
            "redacted",
        ]
        .iter()
        .any(|needle| lower.contains(needle))
    }
    fn placeholder_tail(tail: &str) -> bool {
        if placeholder_word(tail) {
            return true;
        }
        let mut distinct = [false; 128];
        let mut count = 0usize;
        for b in tail.bytes() {
            if (b as usize) < 128 && !distinct[b as usize] {
                distinct[b as usize] = true;
                count += 1;
            }
        }
        count < 4
    }
    let bytes = text.as_bytes();
    let boundary_before = |start: usize| {
        start == 0
            || !(bytes[start - 1].is_ascii_alphanumeric()
                || matches!(bytes[start - 1], b'_' | b'-'))
    };
    let mut spans: Vec<(usize, usize)> = Vec::new();
    // Known key prefixes.
    for (prefix, min_tail) in KEY_PREFIXES {
        for (start, _) in text.match_indices(prefix) {
            if !boundary_before(start) {
                continue;
            }
            let tail_start = start + prefix.len();
            let mut end = tail_start;
            while end < text.len()
                && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'_' | b'-'))
            {
                end += 1;
            }
            let tail = &text[tail_start..end];
            if tail.len() >= *min_tail && !placeholder_tail(tail) {
                spans.push((start, end));
            }
        }
    }
    // AWS access key ids: AKIA/ASIA + 16 uppercase/digits,
    // exactly 20 chars (the guardrails rule).
    for prefix in ["AKIA", "ASIA"] {
        for (start, _) in text.match_indices(prefix) {
            if !boundary_before(start) {
                continue;
            }
            let end = start + 20;
            let Some(candidate) = text.get(start..end) else {
                continue;
            };
            if candidate[4..]
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
                && !bytes.get(end).is_some_and(|b| b.is_ascii_alphanumeric())
                && !placeholder_tail(&candidate[4..])
            {
                spans.push((start, end));
            }
        }
    }
    // `Bearer <token>` (any case): the token span only, so
    // the scheme word the message states survives. A short
    // token is prose (`bearer token is invalid`), not a
    // credential.
    let lower = text.to_ascii_lowercase();
    for (start, _) in lower.match_indices("bearer") {
        if !boundary_before(start) {
            continue;
        }
        let mut token_start = start + "bearer".len();
        if !bytes
            .get(token_start)
            .is_some_and(|b| matches!(b, b' ' | b'\t'))
        {
            continue;
        }
        while bytes
            .get(token_start)
            .is_some_and(|b| matches!(b, b' ' | b'\t'))
        {
            token_start += 1;
        }
        let mut end = token_start;
        while end < text.len()
            && (bytes[end].is_ascii_alphanumeric()
                || matches!(bytes[end], b'_' | b'-' | b'.' | b'~' | b'+' | b'/' | b'='))
        {
            end += 1;
        }
        let token = &text[token_start..end];
        if token.len() >= 8 && !placeholder_word(token) {
            spans.push((token_start, end));
        }
    }
    // `api_key=` / `key=` query values. The `api_key`
    // spellings are credential names wherever they state a
    // value; a bare `key=` only in query position (`?`/`&`/
    // `;` before it), so prose (`key=value pairs`) and
    // longer names (`monkey=`) stay. The value runs to the
    // next query/quote/whitespace delimiter.
    for (name, query_only) in [
        ("api_key", false),
        ("apikey", false),
        ("api-key", false),
        ("key", true),
    ] {
        for (start, _) in lower.match_indices(name) {
            let value_start = start + name.len();
            if bytes.get(value_start) != Some(&b'=') {
                continue;
            }
            let before_ok = if query_only {
                start > 0 && matches!(bytes[start - 1], b'?' | b'&' | b';')
            } else {
                boundary_before(start)
            };
            if !before_ok {
                continue;
            }
            let value_start = value_start + 1;
            let mut end = value_start;
            while end < text.len()
                && !matches!(
                    bytes[end],
                    b'&' | b';'
                        | b'#'
                        | b' '
                        | b'\t'
                        | b'\n'
                        | b'\r'
                        | b'"'
                        | b'\''
                        | b'<'
                        | b'>'
                        | b')'
                        | b']'
                        | b'}'
                        | b','
                )
            {
                end += 1;
            }
            let value = &text[value_start..end];
            if !value.is_empty() && !placeholder_word(value) {
                spans.push((value_start, end));
            }
        }
    }
    // URL userinfo: `scheme://userinfo@host` — the whole
    // userinfo (user, password, or a bare token) goes, the
    // host and path the message names stay.
    for (scheme_end, _) in text.match_indices("://") {
        let authority_start = scheme_end + 3;
        let mut authority_end = authority_start;
        while authority_end < text.len()
            && !matches!(
                bytes[authority_end],
                b'/' | b'?' | b'#' | b' ' | b'\t' | b'\n' | b'\r' | b'"' | b'\'' | b'<' | b'>'
            )
        {
            authority_end += 1;
        }
        if let Some(at) = text[authority_start..authority_end].rfind('@') {
            if at > 0 {
                spans.push((authority_start, authority_start + at));
            }
        }
    }
    if spans.is_empty() {
        return text.to_string();
    }
    spans.sort_unstable();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    for (start, end) in spans {
        if end <= cursor {
            continue;
        }
        let start = start.max(cursor);
        out.push_str(&text[cursor..start]);
        out.push_str("[redacted]");
        cursor = end;
    }
    out.push_str(&text[cursor..]);
    out
}

/// The classifier-facing detail text for an in-stream error
/// payload: the same string the driver extracts from the
/// same error returned pre-stream (`error.message`, plus a
/// short machine `code` — or the `type` standing in for it,
/// as the commit gate fills — appended when the message does
/// not already carry it), so text rules and the narrow
/// invalid-model / context-overflow wording judge a
/// mid-stream error exactly like a pre-stream one. A string
/// error is its own message; an error with no message
/// renders compactly, capped like the driver's extraction.
pub fn in_stream_error_detail(error: &serde_json::Value, status: u16) -> String {
    fn truncate(s: &str) -> String {
        const MAX: usize = 300;
        if s.chars().count() <= MAX {
            s.to_string()
        } else {
            let mut out: String = s.chars().take(MAX).collect();
            out.push('…');
            out
        }
    }
    // Scrub before truncating (wave 89 batch A): a key
    // straddling the cap would otherwise leave a partial
    // tail too short for the prefix rule to catch.
    let clean = |s: &str| -> String {
        if s.trim_start().starts_with('<') {
            format!("upstream returned a non-JSON error response (HTTP {status})")
        } else {
            truncate(&scrub_upstream_error_message(s))
        }
    };
    if let Some(message) = error
        .get("message")
        .and_then(serde_json::Value::as_str)
        .or_else(|| error.as_str())
    {
        let message = clean(message);
        let code = error
            .get("code")
            .and_then(serde_json::Value::as_str)
            .or_else(|| error.get("type").and_then(serde_json::Value::as_str));
        if let Some(code) = code {
            let code = code.trim();
            if !code.is_empty()
                && code.chars().count() <= 64
                && code
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':'))
                && !message.contains(code)
            {
                return format!("{message} (code: {code})");
            }
        }
        return message;
    }
    truncate(&scrub_upstream_error_message(&error.to_string()))
}

#[cfg(test)]
mod in_stream_error_status_tests {
    use super::{in_stream_error_detail, in_stream_error_status, scrub_upstream_error_message};
    use serde_json::json;
    use std::time::Duration;

    #[test]
    fn typed_vocabulary_and_numeric_code_classify() {
        assert_eq!(
            in_stream_error_status(&json!({"type": "authentication_error"})),
            (401, None)
        );
        assert_eq!(
            in_stream_error_status(&json!({"type": "rate_limit_error", "retry_after": 120})),
            (429, Some(Duration::from_secs(120)))
        );
        assert_eq!(
            in_stream_error_status(&json!({"code": 529, "type": "api_error"})),
            (529, None)
        );
        assert_eq!(
            in_stream_error_status(&json!({"status": "RESOURCE_EXHAUSTED"})),
            (429, None)
        );
        assert_eq!(
            in_stream_error_status(&json!({"type": "api_error", "message": "boom"})),
            (502, None)
        );
    }

    #[test]
    fn typed_context_invalid_model_and_quota_vocabulary() {
        // Wave 89 batch B: typed in-stream vocabulary for
        // candidate-scoped shapes, and a numeric 400 must not
        // override a typed quota/billing verdict.
        for (error, want) in [
            (json!({"type": "context_length_exceeded"}), 400),
            (json!({"code": "context_length_exceeded"}), 400),
            (json!({"type": "invalid_model"}), 400),
            (json!({"code": "unknown_model"}), 400),
            (json!({"code": 400, "type": "insufficient_quota"}), 429),
            (json!({"code": 422, "type": "billing_error"}), 402),
            (json!({"code": 400, "type": "context_length_exceeded"}), 400),
            (json!({"code": 400, "type": "invalid_model"}), 400),
            // A specific numeric still wins over generic type.
            (json!({"code": 503, "type": "api_error"}), 503),
        ] {
            assert_eq!(in_stream_error_status(&error), (want, None), "{error}");
        }
    }

    #[test]
    fn string_shaped_error_classifies_by_its_wording() {
        // Wave 76 audit: a string error states no type/code,
        // so its wording is the only evidence; it used to
        // fall through to a generic 502.
        assert_eq!(
            in_stream_error_status(&json!("rate limit exceeded, retry later")),
            (429, None)
        );
        assert_eq!(
            in_stream_error_status(&json!("model exploded")),
            (502, None)
        );
    }

    #[test]
    fn upstream_error_credentials_scrub_wave89() {
        // Wave 89 batch A: an upstream echoing the presented
        // credential in its refusal relayed it verbatim to
        // the client and the logs. Every credential shape
        // goes; the quota wording the classifier judges
        // stays. Fixtures assembled from fragments.
        let key = format!("sk-{}", "abc123_def456-ghi789_jkl012-mno345");
        let cases: Vec<(String, &str)> = vec![
            (
                format!("quota exceeded for key {key}, retry in 60 seconds"),
                "quota exceeded for key [redacted], retry in 60 seconds",
            ),
            (
                "invalid Authorization: Bearer abc123.def456-ghi789".into(),
                "invalid Authorization: Bearer [redacted]",
            ),
            (
                "GET https://api.example/v1?key=abc123secret&model=m failed".into(),
                "GET https://api.example/v1?key=[redacted]&model=m failed",
            ),
            (
                "api_key=abc123secret rejected".into(),
                "api_key=[redacted] rejected",
            ),
            (
                "connect https://user:hunter2pass@api.example/v1 refused".into(),
                "connect https://[redacted]@api.example/v1 refused",
            ),
            (
                format!("token ghp_{} revoked", "abc123def456ghi789jkl012"),
                "token [redacted] revoked",
            ),
        ];
        for (input, want) in cases {
            assert_eq!(scrub_upstream_error_message(&input), want, "{input}");
        }
        // Prose and placeholders are not credentials.
        for clean in [
            "quota exceeded, retry in 60 seconds",
            "bearer token is invalid",
            "key=value pairs are not supported",
            "monkey=banana is not a query",
            "use sk-xxxxxxxxxxxxxxxxxxxx as a placeholder",
            "https://api.example/v1/models not found",
        ] {
            assert_eq!(scrub_upstream_error_message(clean), clean, "{clean}");
        }
        // The in-stream detail scrubs the same way, quota
        // wording intact for the classifier.
        let detail = in_stream_error_detail(
            &json!({"message": format!("quota exceeded for {key}"), "code": "insufficient_quota"}),
            429,
        );
        assert_eq!(
            detail,
            "quota exceeded for [redacted] (code: insufficient_quota)"
        );
        assert!(!detail.contains("abc123"), "{detail}");
    }

    #[test]
    fn stated_wait_parses_narrow_retry_phrases_only() {
        use super::parse_stated_wait;
        let secs = |text: &str| parse_stated_wait(text).map(|d| d.as_secs());
        assert_eq!(
            secs("daily allowance exhausted, retry in 19618 seconds"),
            Some(19_618)
        );
        assert_eq!(secs("try again in 5 minutes"), Some(300));
        assert_eq!(secs("quota exceeded; retry after 2 hours"), Some(7_200));
        assert_eq!(secs("retry in about 30s"), Some(30));
        assert_eq!(secs("Retry in 1.5 hours."), Some(5_400));
        assert_eq!(secs("retry in 1 day"), Some(86_400));
        // Longest stated wait wins.
        assert_eq!(
            secs("retry in 5 minutes; window resets, retry in 2 hours"),
            Some(7_200)
        );
        // Absurd waits cap at 7 days.
        assert_eq!(secs("retry in 99999 days"), Some(7 * 86_400));
        for text in [
            "retry in 3 attempts",
            "retry later",
            "5 minutes remaining",
            "retry in 5 meters",
            "retry in 0 seconds",
            "the request took 5 seconds, retry",
            "",
        ] {
            assert_eq!(secs(text), None, "{text}");
        }
    }
}
