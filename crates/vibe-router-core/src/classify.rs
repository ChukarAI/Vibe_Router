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
}

/// The HTTP status an in-stream error payload stands for, so
/// the driver's classifier (text rules, retry table, terminal
/// ranking) judges it exactly like the same error returned
/// pre-stream: an explicit numeric `code`/`status` wins, then
/// the known type/code vocabulary (Anthropic `overloaded_error`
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
    for field in ["code", "status"] {
        let numeric = error.get(field).and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
        });
        if let Some(code) = numeric {
            if (400..=599).contains(&code) {
                return (code as u16, retry_after);
            }
        }
    }
    let vocabulary = ["type", "code", "status"]
        .iter()
        .filter_map(|field| error.get(field).and_then(serde_json::Value::as_str))
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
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

#[cfg(test)]
mod in_stream_error_status_tests {
    use super::in_stream_error_status;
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
}
