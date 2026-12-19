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
/// place, across every effort spelling the body can carry: flat
/// `reasoning_effort`, nested `reasoning.effort`, the verbatim
/// Anthropic `_vibe_thinking` / `_vibe_output_config`, and Ollama's
/// `think`. Coercing only the flat field leaked the others: the
/// native converters read the nested spelling when the flat one is
/// absent (including right after it was stripped), the OpenAI
/// identity forwards both, a verbatim output effort can sit above
/// the canonical level, and `think: true` reached models known to
/// accept no effort at all.
///
/// Returns the names of fields stripped outright (for the
/// dropped-fields signal); a clamp to a supported level is an
/// alteration, not a drop, and is not named. `reasoning_effort:
/// "none"` is honored as-is (never upgraded, never stripped into
/// a budget) and removes the verbatim thinking and any `think`.
pub fn coerce_reasoning_effort(body: &mut Value, supported: &[String]) -> Vec<&'static str> {
    let mut stripped: Vec<&'static str> = Vec::new();
    let flat = body
        .get("reasoning_effort")
        .and_then(Value::as_str)
        .map(str::to_string);
    let nested = body
        .get("reasoning")
        .and_then(|r| r.get("effort"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let requested = flat
        .clone()
        .or_else(|| nested.clone())
        .or_else(|| verbatim_effort(body));
    let Some(requested) = requested else {
        // No canonical ask: an Ollama `think` spelling is the
        // only effort left to coerce.
        coerce_think(body, supported, None, &mut stripped);
        return stripped;
    };
    if requested.trim().eq_ignore_ascii_case("none") {
        if flat.is_some() {
            body["reasoning_effort"] = Value::String("none".to_string());
        }
        if nested.is_some() {
            set_nested_effort(body, "none");
        }
        strip_verbatim_thinking(body);
        if remove_think(body) {
            stripped.push("think");
        }
        return stripped;
    }
    match clamp_reasoning_effort(&requested, supported) {
        Some(level) => {
            // Align every spelling that is present to the
            // coerced level. The flat field is synthesized only
            // when a verbatim config was the source (the
            // pre-existing behavior); a nested-only ask stays
            // nested. The verbatim config is brought down only
            // where it sits above the level, so an exact budget
            // at or below it is never rewritten to a round
            // number.
            if flat.is_some() || nested.is_none() {
                body["reasoning_effort"] = Value::String(level.clone());
            }
            if nested.is_some() {
                set_nested_effort(body, &level);
            }
            clamp_verbatim_thinking(body, &level);
            coerce_think(body, supported, Some(&level), &mut stripped);
        }
        None => {
            if let Some(obj) = body.as_object_mut() {
                obj.remove("reasoning_effort");
            }
            remove_nested_effort(body);
            strip_verbatim_thinking(body);
            stripped.push("reasoning_effort");
            if remove_think(body) {
                stripped.push("think");
            }
        }
    }
    stripped
}

fn set_nested_effort(body: &mut Value, level: &str) {
    if let Some(reasoning) = body.get_mut("reasoning").and_then(Value::as_object_mut) {
        reasoning.insert("effort".to_string(), Value::String(level.to_string()));
    }
}

fn remove_nested_effort(body: &mut Value) {
    if let Some(reasoning) = body.get_mut("reasoning").and_then(Value::as_object_mut) {
        reasoning.remove("effort");
    }
}

/// Remove a boolean/string `think`; reports whether one was
/// present. A wrong-typed `think` is left for the converter to
/// reject loudly.
fn remove_think(body: &mut Value) -> bool {
    let present = body
        .get("think")
        .is_some_and(|t| t.is_boolean() || t.is_string());
    if present {
        if let Some(obj) = body.as_object_mut() {
            obj.remove("think");
        }
    }
    present
}

/// Coerce Ollama's `think` against the supported levels.
/// `canonical` is the already-coerced canonical level when the
/// body also carried one: a string `think` is then a redundant
/// spelling the Ollama converter ignores in favor of the
/// canonical effort, so it is removed rather than forwarded
/// (the OpenAI identity would otherwise leak it unclamped);
/// a boolean `think` carries no level and stays. With no
/// canonical ask, a string level clamps like any other effort
/// spelling, and any `think` strips when the model is known
/// to accept no effort levels.
fn coerce_think(
    body: &mut Value,
    supported: &[String],
    canonical: Option<&str>,
    stripped: &mut Vec<&'static str>,
) {
    let Some(think) = body.get("think").cloned() else {
        return;
    };
    if supported.is_empty() {
        if remove_think(body) && !stripped.contains(&"think") {
            stripped.push("think");
        }
        return;
    }
    let Some(level) = think.as_str() else {
        return;
    };
    if canonical.is_some() {
        remove_think(body);
        return;
    }
    match clamp_reasoning_effort(level, supported) {
        Some(clamped) => {
            // Ollama's level vocabulary: no `minimal`/`xhigh`.
            let ollama_level = match clamped.as_str() {
                "minimal" => "low",
                "xhigh" => "max",
                other => other,
            };
            body["think"] = Value::String(ollama_level.to_string());
        }
        None => {
            remove_think(body);
            stripped.push("think");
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

/// Bring the verbatim config down to `level` (canonical ladder),
/// moving only the parts that sit above it: an exact thinking
/// budget or output effort at or below the level is the client's
/// ask and is never rewritten (or upgraded) to a round number.
/// Adaptive thinking has no budget to rewrite and defaults to
/// high, so when the level is below that default and no output
/// effort already constrains it, the level is materialized as
/// `output_config.effort` (creating `_vibe_output_config` when
/// absent) — otherwise the verbatim adaptive config would
/// re-ask for the unclamped default on reconstruction toward an
/// Anthropic upstream.
fn clamp_verbatim_thinking(body: &mut Value, level: &str) {
    let Some(level_rank) = effort_rank(level) else {
        return;
    };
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
            let above = thinking
                .get("budget_tokens")
                .and_then(Value::as_u64)
                .is_some_and(|b| {
                    effort_rank(crate::common::budget_to_effort(b)).is_some_and(|r| r > level_rank)
                });
            if above {
                if let Some(budget) = crate::common::effort_to_budget(level) {
                    thinking.insert("budget_tokens".to_string(), Value::from(budget));
                }
            }
        }
    }
    // Anthropic's effort vocabulary has no `minimal`.
    let anthropic_level = if level == "minimal" { "low" } else { level };
    let output_effort = body
        .get("_vibe_output_config")
        .and_then(|c| c.get("effort"))
        .and_then(Value::as_str)
        .map(str::to_string);
    match output_effort {
        Some(effort) => {
            // Above the level, or a value the ladder cannot
            // order: bring it down. At or below: leave it.
            if effort_rank(&effort).is_none_or(|r| r > level_rank) {
                if let Some(config) = body
                    .get_mut("_vibe_output_config")
                    .and_then(Value::as_object_mut)
                {
                    config.insert(
                        "effort".to_string(),
                        Value::String(anthropic_level.to_string()),
                    );
                }
            }
        }
        None if adaptive && effort_rank("high").is_some_and(|r| level_rank < r) => {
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
        }
        None => {}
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

    #[test]
    fn coerce_covers_nested_reasoning_and_think_spellings() {
        // Wave 47 audit: nested `reasoning.effort` bypassed
        // coercion entirely — converters read it when the flat
        // field is absent (including after the flat field was
        // stripped), and the OpenAI identity forwards it.
        let mut body = json!({"model": "m", "reasoning": {"effort": "xhigh", "summary": "auto"}});
        coerce_reasoning_effort(&mut body, &levels(&["low"]));
        assert_eq!(body["reasoning"]["effort"], "low", "{body}");
        assert_eq!(body["reasoning"]["summary"], "auto", "{body}");

        // Flat stripped, nested must not resurrect the level.
        let mut body = json!({
            "model": "m", "reasoning_effort": "high",
            "reasoning": {"effort": "xhigh"}
        });
        coerce_reasoning_effort(&mut body, &levels(&[]));
        assert!(body.get("reasoning_effort").is_none(), "{body}");
        assert!(
            body["reasoning"].get("effort").is_none(),
            "nested effort leaked past strip: {body}"
        );

        // Flat supported but nested higher: nested comes down.
        let mut body = json!({
            "model": "m", "reasoning_effort": "low",
            "reasoning": {"effort": "xhigh"}
        });
        coerce_reasoning_effort(&mut body, &levels(&["low", "high"]));
        assert_eq!(body["reasoning_effort"], "low", "{body}");
        assert_eq!(body["reasoning"]["effort"], "low", "{body}");

        // Verbatim output effort above the supported canonical
        // level (thinking budget low + output_config max, as an
        // Anthropic client can send) must not leak either.
        let mut body = json!({
            "model": "m", "reasoning_effort": "low",
            "_vibe_thinking": {"type": "enabled", "budget_tokens": 2048},
            "_vibe_output_config": {"effort": "max"}
        });
        coerce_reasoning_effort(&mut body, &levels(&["low"]));
        assert_eq!(body["_vibe_output_config"]["effort"], "low", "{body}");
        assert_eq!(body["_vibe_thinking"]["budget_tokens"], 2048, "{body}");

        // Ollama `think` spellings: a model known to accept no
        // effort levels must not receive think at all; a string
        // level clamps like any other effort spelling.
        let mut body = json!({"model": "m", "think": true});
        coerce_reasoning_effort(&mut body, &levels(&[]));
        assert!(body.get("think").is_none(), "{body}");
        let mut body = json!({"model": "m", "think": "high"});
        coerce_reasoning_effort(&mut body, &levels(&["low", "medium"]));
        assert_eq!(body["think"], "medium", "{body}");
        let mut body = json!({"model": "m", "think": false});
        coerce_reasoning_effort(&mut body, &levels(&["low"]));
        assert_eq!(body["think"], false, "{body}");
    }
}
