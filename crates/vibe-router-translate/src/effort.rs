//! Reasoning-effort coercion against a model's declared capability.
//!
//! Defense in depth: a client may ask for any `reasoning_effort`, and a
//! combo may land on a member that supports less than the combo's first
//! member. When the *target* model's supported levels are known (see
//! `vibe_router_core::ModelSpec::effort_levels`), the outgoing request is
//! adjusted here — after candidate selection, before the wire — so an
//! upstream never receives a level it is known to reject:
//!
//!   * requested level is supported → passed through unchanged;
//!   * requested level is not supported → clamped to the highest
//!     supported level at or below it on the ladder
//!     (`minimal < low < medium < high < xhigh`);
//!   * no supported level is at or below the requested one (including an
//!     empty supported set, or an unrecognized requested value) → the
//!     field is stripped rather than upgraded.
//!
//! When the capability is unknown the caller does not invoke this at
//! all: the request passes through exactly as the client sent it.

use serde_json::Value;
use vibe_router_core::effort_rank;

/// The level a request may carry against `supported`: the requested one
/// when supported, else the highest supported level at or below it,
/// else `None` (strip the field).
pub fn clamp_reasoning_effort(requested: &str, supported: &[String]) -> Option<String> {
    // Client-sent levels are normalized (trim + ASCII-lowercase) before
    // ranking: `"High"` / `" high"` name the same ladder level as `"high"`,
    // and silently stripping them as "unknown" changed the request's
    // behavior with no signal. Supported levels are already canonical
    // (config validates them, the catalog sanitizes them).
    let normalized = requested.trim().to_ascii_lowercase();
    let requested_rank = effort_rank(&normalized)?;
    supported
        .iter()
        .filter_map(|l| effort_rank(l).map(|r| (r, l)))
        .filter(|(r, _)| *r <= requested_rank)
        .max_by_key(|(r, _)| *r)
        .map(|(_, l)| l.clone())
}

/// Apply [`clamp_reasoning_effort`] to an OpenAI-shaped request body in
/// place. A body without a string `reasoning_effort` is left untouched.
pub fn coerce_reasoning_effort(body: &mut Value, supported: &[String]) {
    let Some(requested) = body
        .get("reasoning_effort")
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        return;
    };
    match clamp_reasoning_effort(&requested, supported) {
        Some(level) if level == requested => {}
        Some(level) => {
            body["reasoning_effort"] = Value::String(level);
        }
        None => {
            if let Some(obj) = body.as_object_mut() {
                obj.remove("reasoning_effort");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn levels(xs: &[&str]) -> Vec<String> {
        xs.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn supported_levels_pass_through() {
        let supported = levels(&["low", "medium", "high"]);
        assert_eq!(
            clamp_reasoning_effort("medium", &supported).as_deref(),
            Some("medium")
        );
        assert_eq!(
            clamp_reasoning_effort("low", &supported).as_deref(),
            Some("low")
        );
    }

    #[test]
    fn unsupported_levels_clamp_down_to_nearest_supported() {
        let supported = levels(&["low", "medium", "high"]);
        assert_eq!(
            clamp_reasoning_effort("xhigh", &supported).as_deref(),
            Some("high")
        );
        let sparse = levels(&["minimal", "high"]);
        assert_eq!(
            clamp_reasoning_effort("medium", &sparse).as_deref(),
            Some("minimal")
        );
    }

    #[test]
    fn requested_levels_are_normalized_before_ranking() {
        let supported = levels(&["low", "medium", "high"]);
        assert_eq!(
            clamp_reasoning_effort("High", &supported).as_deref(),
            Some("high")
        );
        assert_eq!(
            clamp_reasoning_effort(" high", &supported).as_deref(),
            Some("high")
        );
        assert_eq!(
            clamp_reasoning_effort("MEDIUM ", &supported).as_deref(),
            Some("medium")
        );
        // Genuinely unknown values still strip.
        assert_eq!(clamp_reasoning_effort("turbo", &supported), None);
    }

    #[test]
    fn strips_when_nothing_supported_is_at_or_below() {
        // Everything supported is above the request: never upgrade.
        assert_eq!(clamp_reasoning_effort("low", &levels(&["high"])), None);
        // Known to accept no explicit effort at all.
        assert_eq!(clamp_reasoning_effort("low", &levels(&[])), None);
        // A requested value the router cannot order is not passed on.
        assert_eq!(
            clamp_reasoning_effort("turbo", &levels(&["low", "high"])),
            None
        );
    }

    #[test]
    fn coerce_rewrites_clamps_and_strips_the_body_field() {
        let supported = levels(&["low", "medium", "high"]);

        let mut body = json!({"model": "m", "reasoning_effort": "medium"});
        coerce_reasoning_effort(&mut body, &supported);
        assert_eq!(body["reasoning_effort"], json!("medium"));

        let mut body = json!({"model": "m", "reasoning_effort": "xhigh"});
        coerce_reasoning_effort(&mut body, &supported);
        assert_eq!(body["reasoning_effort"], json!("high"));

        let mut body = json!({"model": "m", "reasoning_effort": "low"});
        coerce_reasoning_effort(&mut body, &levels(&[]));
        assert!(body.get("reasoning_effort").is_none());

        // Absent stays absent; a non-string value is not ours to fix.
        let mut body = json!({"model": "m"});
        coerce_reasoning_effort(&mut body, &supported);
        assert!(body.get("reasoning_effort").is_none());
        let mut body = json!({"model": "m", "reasoning_effort": 3});
        coerce_reasoning_effort(&mut body, &supported);
        assert_eq!(body["reasoning_effort"], json!(3));
    }
}
