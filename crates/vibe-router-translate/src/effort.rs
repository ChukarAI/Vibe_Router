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
/// place. A body without a string `reasoning_effort` is left untouched,
/// except that a verbatim Anthropic thinking/output config with no
/// canonical effort beside it is still coerced (it would otherwise
/// bypass the clamp entirely toward an Anthropic upstream).
///
/// The verbatim `_vibe_thinking` / `_vibe_output_config` extensions
/// are adjusted consistently with the canonical field: clamping
/// `reasoning_effort` while the verbatim budget keeps the original
/// level would send exactly the level the model is known to reject.
/// `reasoning_effort: "none"` is honored as-is (never upgraded,
/// never stripped into a budget) and removes the verbatim thinking.
pub fn coerce_reasoning_effort(body: &mut Value, supported: &[String]) {
    let requested = body
        .get("reasoning_effort")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| verbatim_effort(body));
    let Some(requested) = requested else {
        return;
    };
    if requested.trim().eq_ignore_ascii_case("none") {
        strip_verbatim_thinking(body);
        return;
    }
    match clamp_reasoning_effort(&requested, supported) {
        // Already supported: normalize the canonical spelling
        // only — the verbatim budget is the client's exact ask
        // and must not be rewritten to the ladder's round number.
        Some(level) if level == requested.trim().to_ascii_lowercase() => {
            if body.get("reasoning_effort").and_then(Value::as_str) != Some(level.as_str()) {
                body["reasoning_effort"] = Value::String(level);
            }
        }
        Some(level) => {
            body["reasoning_effort"] = Value::String(level.clone());
            clamp_verbatim_thinking(body, &level);
        }
        None => {
            if let Some(obj) = body.as_object_mut() {
                obj.remove("reasoning_effort");
            }
            strip_verbatim_thinking(body);
        }
    }
}

/// The effort a verbatim Anthropic config asks for, in canonical
/// ladder terms, when no canonical `reasoning_effort` is present.
fn verbatim_effort(body: &Value) -> Option<String> {
    if let Some(effort) = body
        .get("_vibe_output_config")
        .and_then(|c| c.get("effort"))
        .and_then(Value::as_str)
    {
        return Some(match effort {
            "max" => "xhigh".to_string(),
            other => other.to_string(),
        });
    }
    let thinking = body.get("_vibe_thinking")?;
    match thinking.get("type").and_then(Value::as_str) {
        Some("disabled") => Some("none".to_string()),
        // Anthropic's adaptive default effort is high; without
        // this, a verbatim-only adaptive config bypassed coercion
        // entirely and kept asking for high.
        Some("adaptive") => Some("high".to_string()),
        Some("enabled") => thinking
            .get("budget_tokens")
            .and_then(Value::as_u64)
            .map(|b| crate::common::budget_to_effort(b).to_string()),
        _ => None,
    }
}

/// Remove verbatim thinking and the effort half of the verbatim
/// output config (its structured-output format is unrelated to
/// effort and survives).
fn strip_verbatim_thinking(body: &mut Value) {
    if let Some(obj) = body.as_object_mut() {
        obj.remove("_vibe_thinking");
        if let Some(config) = obj
            .get_mut("_vibe_output_config")
            .and_then(Value::as_object_mut)
        {
            config.remove("effort");
        }
    }
}

/// Bring the verbatim config down to `level` (canonical ladder):
/// thinking budget and output-config effort both move. Adaptive
/// thinking has no budget to rewrite and defaults to high, so the
/// clamped level is materialized as `output_config.effort`
/// (creating `_vibe_output_config` when absent) — otherwise the
/// verbatim adaptive config would re-ask for the unclamped default
/// on reconstruction toward an Anthropic upstream.
fn clamp_verbatim_thinking(body: &mut Value, level: &str) {
    let adaptive = body
        .get("_vibe_thinking")
        .and_then(|t| t.get("type"))
        .and_then(Value::as_str)
        == Some("adaptive");
    if let Some(thinking) = body
        .get_mut("_vibe_thinking")
        .and_then(Value::as_object_mut)
    {
        if thinking.get("type").and_then(Value::as_str) == Some("enabled") {
            if let Some(budget) = crate::common::effort_to_budget(level) {
                thinking.insert("budget_tokens".to_string(), Value::from(budget));
            }
        }
    }
    // Anthropic's effort vocabulary has no `minimal`.
    let anthropic_level = if level == "minimal" { "low" } else { level };
    if adaptive {
        match body
            .get_mut("_vibe_output_config")
            .and_then(Value::as_object_mut)
        {
            Some(config) => {
                config.insert(
                    "effort".to_string(),
                    Value::String(anthropic_level.to_string()),
                );
            }
            None => {
                if let Some(obj) = body.as_object_mut() {
                    let mut config = serde_json::Map::new();
                    config.insert(
                        "effort".to_string(),
                        Value::String(anthropic_level.to_string()),
                    );
                    obj.insert("_vibe_output_config".to_string(), Value::Object(config));
                }
            }
        }
    } else if let Some(config) = body
        .get_mut("_vibe_output_config")
        .and_then(Value::as_object_mut)
    {
        if config.contains_key("effort") {
            config.insert(
                "effort".to_string(),
                Value::String(anthropic_level.to_string()),
            );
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

    #[test]
    fn coerce_adaptive_thinking_uses_high_default() {
        // Adaptive thinking's Anthropic default effort is high, so
        // coercion must see it even with no canonical reasoning_effort
        // beside the verbatim config: a model accepting no effort
        // levels strips the verbatim thinking instead of receiving
        // the unclamped default.
        let mut body = json!({
            "model": "m",
            "_vibe_thinking": {"type": "adaptive"}
        });
        coerce_reasoning_effort(&mut body, &levels(&[]));
        assert!(body.get("_vibe_thinking").is_none(), "{body}");
        assert!(body.get("reasoning_effort").is_none(), "{body}");

        // Clamping adaptive down materializes the level as
        // output_config.effort (created when absent): the verbatim
        // adaptive config alone would otherwise re-ask for high on
        // reconstruction toward an Anthropic upstream.
        let mut body = json!({
            "model": "m", "reasoning_effort": "high",
            "_vibe_thinking": {"type": "adaptive"}
        });
        coerce_reasoning_effort(&mut body, &levels(&["low"]));
        assert_eq!(body["reasoning_effort"], "low", "{body}");
        assert_eq!(body["_vibe_output_config"]["effort"], "low", "{body}");
        assert_eq!(
            body["_vibe_thinking"],
            json!({"type": "adaptive"}),
            "{body}"
        );

        // An existing output_config keeps its other fields.
        let mut body = json!({
            "model": "m",
            "_vibe_thinking": {"type": "adaptive"},
            "_vibe_output_config": {"format": {"type": "json_schema", "schema": {}}}
        });
        coerce_reasoning_effort(&mut body, &levels(&["low"]));
        assert_eq!(body["reasoning_effort"], "low", "{body}");
        assert_eq!(body["_vibe_output_config"]["effort"], "low", "{body}");
        assert_eq!(
            body["_vibe_output_config"]["format"]["type"], "json_schema",
            "{body}"
        );
    }

    #[test]
    fn coerce_also_clamps_verbatim_thinking_and_output_config() {
        // The verbatim Anthropic config must not bypass coercion:
        // clamping reasoning_effort while _vibe_thinking keeps the
        // original budget would send the unclamped level upstream.
        let supported = levels(&["low", "medium"]);
        let mut body = json!({
            "model": "m", "reasoning_effort": "xhigh",
            "_vibe_thinking": {"type": "enabled", "budget_tokens": 32768},
            "_vibe_output_config": {"effort": "max", "format": {"type": "json_schema", "schema": {}}}
        });
        coerce_reasoning_effort(&mut body, &supported);
        assert_eq!(body["reasoning_effort"], "medium");
        assert_eq!(body["_vibe_thinking"]["budget_tokens"], 8192, "{body}");
        assert_eq!(body["_vibe_output_config"]["effort"], "medium", "{body}");
        assert_eq!(
            body["_vibe_output_config"]["format"]["type"], "json_schema",
            "format survives clamping: {body}"
        );

        // Stripping (nothing supported) removes the verbatim
        // thinking too, keeping only the output format.
        let mut body = json!({
            "model": "m", "reasoning_effort": "high",
            "_vibe_thinking": {"type": "enabled", "budget_tokens": 16384},
            "_vibe_output_config": {"effort": "high", "format": {"type": "json_schema", "schema": {}}}
        });
        coerce_reasoning_effort(&mut body, &levels(&[]));
        assert!(body.get("reasoning_effort").is_none(), "{body}");
        assert!(body.get("_vibe_thinking").is_none(), "{body}");
        assert!(
            body["_vibe_output_config"].get("effort").is_none(),
            "{body}"
        );
        assert_eq!(body["_vibe_output_config"]["format"]["type"], "json_schema");

        // reasoning_effort "none" is honored, never upgraded or
        // stripped into a thinking budget.
        let mut body = json!({
            "model": "m", "reasoning_effort": "none",
            "_vibe_thinking": {"type": "enabled", "budget_tokens": 8192}
        });
        coerce_reasoning_effort(&mut body, &levels(&["low", "high"]));
        assert_eq!(body["reasoning_effort"], "none", "{body}");
        assert!(body.get("_vibe_thinking").is_none(), "{body}");
    }
}
