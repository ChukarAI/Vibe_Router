//! Per-request hard price ceiling (wave 40 batch B).
//!
//! Failover must never silently escalate cost: a request may
//! carry a hard ceiling on the stated per-million-token price
//! of any candidate that may serve it — the primary, every
//! failover hop, auto combos, direct `provider/model`, side
//! endpoints, and cache pre-warms alike. This generalizes
//! `server.auto_free_only` (a ceiling of zero, generation
//! only) to an arbitrary ceiling enforced per request in the
//! driver hard gate, beside the data-policy gate.
//!
//! Sources, tightest wins per side: the operator floor
//! (`strategy.max_price_input_per_mtok` /
//! `strategy.max_price_output_per_mtok`, absent = no floor,
//! today's behaviour), the OpenRouter-compatible body field
//! `provider.max_price` (`prompt`/`input`,
//! `completion`/`output`, dollars per 1M tokens), and the
//! `x-vibe-max-price` header (`input=<dollars>,output=<dollars>`).
//! A client ceiling can only tighten the operator floor,
//! never loosen it — the data-policy header discipline.
//!
//! Eligibility is fail-closed, like the daily-budget gate's
//! known-free rule: a candidate whose stated price exceeds
//! the ceiling on either capped side is excluded, and a
//! candidate with *unknown* price is ineligible whenever a
//! ceiling is set — unknown is not cheap. The exceptions are
//! candidates that cannot meter-bill: known-free (stated
//! free with no known nonzero price) and operator-declared
//! subscription providers (`billing = "subscription"`, flat
//! already paid) pass any ceiling, including zero.
//!
//! Prices and ceilings share one unit internally:
//! micro-dollars per 1M tokens ([`PriceMicros`]). A stated
//! dollar figure converts by flooring to whole micros, so
//! the enforced ceiling never exceeds what was stated.

use serde::{Deserialize, Serialize};

use crate::model::{PriceMicros, MAX_PRICE_MICROS};

/// Largest ceiling value accepted from any source, dollars
/// per 1M tokens: the same bound stated prices obey
/// ([`MAX_PRICE_MICROS`]). Above it is malformed, not
/// "effectively unlimited" — omit the ceiling for that.
pub const MAX_PRICE_CEILING_DOLLARS: f64 = MAX_PRICE_MICROS as f64 / 1_000_000.0;

/// Convert a stated dollars-per-1M-tokens figure to
/// micro-dollars, flooring (fail-closed: the enforced
/// ceiling is never above the stated one). `Err` names the
/// problem: negative, non-finite, or above
/// [`MAX_PRICE_CEILING_DOLLARS`] are malformed, never
/// silently clamped or ignored.
pub fn dollars_to_micros(dollars: f64) -> Result<u64, String> {
    if !dollars.is_finite() {
        return Err("must be a finite number".to_string());
    }
    if dollars < 0.0 {
        return Err("must not be negative".to_string());
    }
    if dollars > MAX_PRICE_CEILING_DOLLARS {
        return Err(format!(
            "exceeds the maximum {MAX_PRICE_CEILING_DOLLARS} dollars per 1M tokens \
             (omit the ceiling for no limit)"
        ));
    }
    // Floor: 1.9999999 dollars caps at 1_999_999 micros, not
    // 2_000_000. The product is at most MAX_PRICE_MICROS, so
    // the cast cannot wrap.
    Ok((dollars * 1_000_000.0).floor() as u64)
}

/// Why a candidate was excluded by a ceiling. Counts by
/// reason ride the terminal `price_ceiling` error detail, so
/// an operator can tell "raise the ceiling" (over) from
/// "declare prices" (unknown).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PriceCeilingExclusion {
    /// Stated price above the ceiling on a capped side.
    OverCeiling,
    /// No stated price and not known-free/subscription:
    /// unknown is not cheap.
    UnknownPrice,
}

impl PriceCeilingExclusion {
    pub fn as_str(self) -> &'static str {
        match self {
            PriceCeilingExclusion::OverCeiling => "over_ceiling",
            PriceCeilingExclusion::UnknownPrice => "unknown_price",
        }
    }
}

/// A hard price ceiling: per-side caps in micro-dollars per
/// 1M tokens. `None` on a side = that side unrestricted;
/// both `None` (the default) restricts nothing — today's
/// behaviour.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PriceCeiling {
    /// Cap on the stated prompt/input price.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_micros: Option<u64>,
    /// Cap on the stated completion/output price.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_micros: Option<u64>,
}

impl PriceCeiling {
    /// True when this ceiling restricts nothing.
    pub fn is_empty(&self) -> bool {
        self.prompt_micros.is_none() && self.completion_micros.is_none()
    }

    /// Build from stated dollar figures (operator config).
    /// Each present side must convert cleanly; the error
    /// names the side.
    pub fn from_dollars(
        input_per_mtok: Option<f64>,
        output_per_mtok: Option<f64>,
    ) -> Result<Self, String> {
        let convert = |side: &str, value: Option<f64>| -> Result<Option<u64>, String> {
            match value {
                None => Ok(None),
                Some(dollars) => dollars_to_micros(dollars)
                    .map(Some)
                    .map_err(|e| format!("{side} {e}")),
            }
        };
        Ok(Self {
            prompt_micros: convert("input", input_per_mtok)?,
            completion_micros: convert("output", output_per_mtok)?,
        })
    }

    /// Tighten with another ceiling (a client ceiling over
    /// the operator floor, or two client spellings merged):
    /// each side takes the lower cap. Tightening can never
    /// loosen either side.
    pub fn tightened(&self, other: &PriceCeiling) -> PriceCeiling {
        let side = |a: Option<u64>, b: Option<u64>| match (a, b) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        PriceCeiling {
            prompt_micros: side(self.prompt_micros, other.prompt_micros),
            completion_micros: side(self.completion_micros, other.completion_micros),
        }
    }

    /// Judge one candidate. `price` is its stated price
    /// (`None` = unknown, never "free"), `free` its effective
    /// free state (a known price wins over a free flag, so
    /// `Some(true)` beside a known nonzero price is
    /// inconsistent data and the price judges), `subscription`
    /// the operator-declared flat-billing flag. `Ok(())` =
    /// eligible; an empty ceiling admits everyone.
    pub fn check(
        &self,
        price: Option<PriceMicros>,
        free: Option<bool>,
        subscription: bool,
    ) -> Result<(), PriceCeilingExclusion> {
        if self.is_empty() {
            return Ok(());
        }
        // Unmetered: a subscription's marginal cost is zero
        // whatever its stated list price says.
        if subscription {
            return Ok(());
        }
        match price {
            Some(price) => {
                let over = self.prompt_micros.is_some_and(|cap| price.prompt > cap)
                    || self
                        .completion_micros
                        .is_some_and(|cap| price.completion > cap);
                if over {
                    Err(PriceCeilingExclusion::OverCeiling)
                } else {
                    Ok(())
                }
            }
            // Known-free with no stated price cannot
            // meter-bill; anything else unknown is not cheap.
            None if free == Some(true) => Ok(()),
            None => Err(PriceCeilingExclusion::UnknownPrice),
        }
    }

    /// Canonical string form: the internal transport marker
    /// and the cache-key identity of the effective ceiling.
    /// Empty ceiling = empty string. Sides are micro-dollars:
    /// `input<=1500000;output<=6000000`.
    pub fn canonical(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(cap) = self.prompt_micros {
            parts.push(format!("input<={cap}"));
        }
        if let Some(cap) = self.completion_micros {
            parts.push(format!("output<={cap}"));
        }
        parts.join(";")
    }

    /// Parse [`Self::canonical`] back (the driver reads the
    /// server-injected marker). `None` on any malformed part:
    /// the marker is server-set only, so garbage means it was
    /// not set by the server and must not cap anything. An
    /// over-maximum cap is malformed too — the server never
    /// emits one.
    pub fn parse_canonical(raw: &str) -> Option<PriceCeiling> {
        let mut ceiling = PriceCeiling::default();
        if raw.is_empty() {
            return Some(ceiling);
        }
        for part in raw.split(';') {
            let (side, value) = part.split_once("<=")?;
            let micros: u64 = value.parse().ok()?;
            if micros > MAX_PRICE_MICROS {
                return None;
            }
            match side {
                "input" if ceiling.prompt_micros.is_none() => {
                    ceiling.prompt_micros = Some(micros);
                }
                "output" if ceiling.completion_micros.is_none() => {
                    ceiling.completion_micros = Some(micros);
                }
                _ => return None,
            }
        }
        Some(ceiling)
    }

    /// Parse the OpenRouter-compatible body field
    /// `provider.max_price`: an object with `prompt`/`input`
    /// and/or `completion`/`output` dollar figures per 1M
    /// tokens. Both spellings of one side may appear only if
    /// they agree after conversion. Unknown keys, non-object
    /// shapes, non-numeric / negative / non-finite / huge
    /// values, and an empty object are all loud errors — a
    /// client asking for a cap the router does not understand
    /// must never be silently served without it. Returns
    /// `Ok(None)` when the body carries no `provider.max_price`
    /// at all (other `provider` keys are not this parser's
    /// business and pass through untouched).
    pub fn parse_body_field(body: &serde_json::Value) -> Result<Option<PriceCeiling>, String> {
        let Some(provider) = body.get("provider") else {
            return Ok(None);
        };
        let Some(max_price) = provider.get("max_price") else {
            // A non-object `provider` carries no max_price;
            // it forwards as before. Only a stated max_price
            // is judged.
            return Ok(None);
        };
        let Some(obj) = max_price.as_object() else {
            return Err("`provider.max_price` must be an object like \
                 {\"prompt\": 1.5, \"completion\": 6} (dollars per 1M tokens)"
                .to_string());
        };
        if obj.is_empty() {
            return Err(
                "`provider.max_price` must state at least one of prompt/input or \
                 completion/output (omit it for no ceiling)"
                    .to_string(),
            );
        }
        let mut ceiling = PriceCeiling::default();
        for (key, value) in obj {
            let side = match key.as_str() {
                "prompt" | "input" => &mut ceiling.prompt_micros,
                "completion" | "output" => &mut ceiling.completion_micros,
                other => {
                    return Err(format!(
                        "`provider.max_price` key `{other}` is not recognized \
                         (expected prompt/input and/or completion/output, \
                         dollars per 1M tokens)"
                    ));
                }
            };
            let Some(dollars) = value.as_f64() else {
                return Err(format!(
                    "`provider.max_price.{key}` must be a number (dollars per 1M tokens)"
                ));
            };
            let micros = dollars_to_micros(dollars)
                .map_err(|e| format!("`provider.max_price.{key}` {e}"))?;
            match side {
                None => *side = Some(micros),
                Some(existing) if *existing == micros => {}
                Some(_) => {
                    return Err(format!(
                        "`provider.max_price` states conflicting {key} ceilings; \
                         state each side once"
                    ));
                }
            }
        }
        Ok(Some(ceiling))
    }

    /// Parse the per-request `x-vibe-max-price` header:
    /// comma-separated `input=<dollars>` / `output=<dollars>`
    /// pairs (`prompt`/`completion` accepted as the same
    /// sides), dollars per 1M tokens. Unknown keys, missing
    /// values, duplicates that disagree, and
    /// negative/non-finite/huge figures are loud errors, for
    /// the same reason as the body field. This is the
    /// spelling that works on every surface, including
    /// Anthropic messages, side endpoints, and multipart
    /// bodies with no JSON `provider` field to carry it.
    pub fn parse_header(raw: &str) -> Result<PriceCeiling, String> {
        let mut ceiling = PriceCeiling::default();
        for pair in raw.split(',') {
            let pair = pair.trim();
            let Some((key, value)) = pair.split_once('=') else {
                return Err(format!(
                    "`x-vibe-max-price` entry `{pair}` is not recognized \
                     (expected comma-separated input=<dollars> and/or \
                     output=<dollars>, dollars per 1M tokens)"
                ));
            };
            let side = match key.trim().to_ascii_lowercase().as_str() {
                "prompt" | "input" => &mut ceiling.prompt_micros,
                "completion" | "output" => &mut ceiling.completion_micros,
                other => {
                    return Err(format!(
                        "`x-vibe-max-price` key `{other}` is not recognized \
                         (expected input and/or output, dollars per 1M tokens)"
                    ));
                }
            };
            let dollars: f64 = value.trim().parse().map_err(|_| {
                format!(
                    "`x-vibe-max-price` value `{}` must be a number \
                     (dollars per 1M tokens)",
                    value.trim()
                )
            })?;
            let micros = dollars_to_micros(dollars)
                .map_err(|e| format!("`x-vibe-max-price` {} {e}", key.trim()))?;
            match side {
                None => *side = Some(micros),
                Some(existing) if *existing == micros => {}
                Some(_) => {
                    return Err("`x-vibe-max-price` states conflicting ceilings for one \
                         side; state each side once"
                        .to_string());
                }
            }
        }
        if ceiling.is_empty() {
            return Err("`x-vibe-max-price` must state input and/or output \
                 (dollars per 1M tokens)"
                .to_string());
        }
        Ok(ceiling)
    }

    /// Wire shape for `/api/status`: the operator ceiling as
    /// configured, dollars per 1M tokens (null side =
    /// unrestricted there). Rendered from micros, so it
    /// states the enforced bound exactly.
    pub fn to_json(&self) -> serde_json::Value {
        let dollars = |micros: Option<u64>| micros.map(|m| m as f64 / 1_000_000.0);
        serde_json::json!({
            "max_price_input_per_mtok": dollars(self.prompt_micros),
            "max_price_output_per_mtok": dollars(self.completion_micros),
        })
    }

    /// Human form for error details: `input <= $1.5/MTok,
    /// output <= $6/MTok`, unrestricted sides omitted.
    pub fn describe(&self) -> String {
        let dollars = |micros: u64| {
            let value = micros as f64 / 1_000_000.0;
            // Trim the float rendering: 1.500000 -> 1.5,
            // 6.000000 -> 6, 0.000001 stays exact.
            let text = format!("{value:.6}");
            text.trim_end_matches('0').trim_end_matches('.').to_string()
        };
        let mut parts: Vec<String> = Vec::new();
        if let Some(cap) = self.prompt_micros {
            parts.push(format!("input <= ${}/MTok", dollars(cap)));
        }
        if let Some(cap) = self.completion_micros {
            parts.push(format!("output <= ${}/MTok", dollars(cap)));
        }
        if parts.is_empty() {
            "no ceiling".to_string()
        } else {
            parts.join(", ")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn price(prompt: u64, completion: u64) -> Option<PriceMicros> {
        Some(PriceMicros { prompt, completion })
    }

    #[test]
    fn empty_ceiling_admits_unknown() {
        let ceiling = PriceCeiling::default();
        assert!(ceiling.is_empty());
        assert_eq!(ceiling.check(None, None, false), Ok(()));
        assert_eq!(ceiling.canonical(), "");
    }

    #[test]
    fn over_ceiling_and_unknown_are_excluded_free_and_subscription_pass() {
        let ceiling = PriceCeiling {
            prompt_micros: Some(1_500_000),
            completion_micros: Some(6_000_000),
        };
        // At the cap passes; above either side is over.
        assert_eq!(
            ceiling.check(price(1_500_000, 6_000_000), Some(false), false),
            Ok(())
        );
        assert_eq!(
            ceiling.check(price(1_500_001, 0), Some(false), false),
            Err(PriceCeilingExclusion::OverCeiling)
        );
        assert_eq!(
            ceiling.check(price(0, 6_000_001), Some(false), false),
            Err(PriceCeilingExclusion::OverCeiling)
        );
        // Unknown price is not cheap.
        assert_eq!(
            ceiling.check(None, None, false),
            Err(PriceCeilingExclusion::UnknownPrice)
        );
        assert_eq!(
            ceiling.check(None, Some(false), false),
            Err(PriceCeilingExclusion::UnknownPrice),
            "known-paid-but-unpriced is unknown-priced"
        );
        // Known-free and subscription are unmetered.
        assert_eq!(ceiling.check(None, Some(true), false), Ok(()));
        assert_eq!(ceiling.check(price(0, 0), Some(true), false), Ok(()));
        assert_eq!(
            ceiling.check(price(99_000_000, 99_000_000), Some(false), true),
            Ok(()),
            "subscription marginal cost is zero whatever the list price"
        );
        // A free flag beside a known nonzero price is
        // inconsistent data: the price judges.
        assert_eq!(
            ceiling.check(price(99_000_000, 0), Some(true), false),
            Err(PriceCeilingExclusion::OverCeiling)
        );
        // Zero ceiling = free-only, generalized.
        let zero = PriceCeiling {
            prompt_micros: Some(0),
            completion_micros: Some(0),
        };
        assert_eq!(zero.check(price(0, 0), Some(true), false), Ok(()));
        assert_eq!(zero.check(None, Some(true), false), Ok(()));
        assert_eq!(zero.check(None, None, true), Ok(()));
        assert_eq!(
            zero.check(price(1, 0), Some(false), false),
            Err(PriceCeilingExclusion::OverCeiling)
        );
        // One-sided ceiling leaves the other side alone, but
        // unknown price still cannot prove the capped side.
        let input_only = PriceCeiling {
            prompt_micros: Some(1_000_000),
            completion_micros: None,
        };
        assert_eq!(
            input_only.check(price(1_000_000, 999_000_000), Some(false), false),
            Ok(())
        );
        assert_eq!(
            input_only.check(None, None, false),
            Err(PriceCeilingExclusion::UnknownPrice)
        );
    }

    #[test]
    fn tightening_never_loosens() {
        let operator = PriceCeiling {
            prompt_micros: Some(2_000_000),
            completion_micros: Some(8_000_000),
        };
        let client = PriceCeiling {
            prompt_micros: Some(5_000_000),
            completion_micros: Some(4_000_000),
        };
        let effective = operator.tightened(&client);
        assert_eq!(effective.prompt_micros, Some(2_000_000), "floor holds");
        assert_eq!(
            effective.completion_micros,
            Some(4_000_000),
            "client tightens"
        );
        let one_sided = PriceCeiling {
            prompt_micros: Some(1_000_000),
            completion_micros: None,
        };
        let effective = operator.tightened(&one_sided);
        assert_eq!(effective.prompt_micros, Some(1_000_000));
        assert_eq!(effective.completion_micros, Some(8_000_000));
    }

    #[test]
    fn dollars_convert_by_flooring_and_reject_malformed() {
        assert_eq!(dollars_to_micros(0.0), Ok(0));
        assert_eq!(dollars_to_micros(1.5), Ok(1_500_000));
        assert_eq!(dollars_to_micros(1.9999999), Ok(1_999_999));
        assert_eq!(
            dollars_to_micros(0.0000001),
            Ok(0),
            "sub-micro floors to zero"
        );
        assert!(dollars_to_micros(-1.0).is_err());
        assert!(dollars_to_micros(f64::NAN).is_err());
        assert!(dollars_to_micros(f64::INFINITY).is_err());
        assert!(dollars_to_micros(MAX_PRICE_CEILING_DOLLARS).is_ok());
        assert!(dollars_to_micros(MAX_PRICE_CEILING_DOLLARS + 1.0).is_err());
        assert!(dollars_to_micros(1e30).is_err());
    }

    #[test]
    fn body_field_parses_openrouter_shape_and_rejects_malformed() {
        let body = serde_json::json!({
            "model": "auto",
            "provider": {"max_price": {"prompt": 1.5, "completion": 6}},
        });
        let ceiling = PriceCeiling::parse_body_field(&body).unwrap().unwrap();
        assert_eq!(ceiling.prompt_micros, Some(1_500_000));
        assert_eq!(ceiling.completion_micros, Some(6_000_000));
        // input/output spellings, one side only.
        let body = serde_json::json!({"provider": {"max_price": {"input": 0}}});
        let ceiling = PriceCeiling::parse_body_field(&body).unwrap().unwrap();
        assert_eq!(ceiling.prompt_micros, Some(0));
        assert_eq!(ceiling.completion_micros, None);
        // No max_price = no client ceiling; other provider
        // keys are not judged here.
        for body in [
            serde_json::json!({"model": "auto"}),
            serde_json::json!({"provider": {"order": ["a"]}}),
            serde_json::json!({"provider": "a"}),
        ] {
            assert_eq!(PriceCeiling::parse_body_field(&body), Ok(None));
        }
        // Malformed is loud, never ignored.
        for body in [
            serde_json::json!({"provider": {"max_price": 5}}),
            serde_json::json!({"provider": {"max_price": {}}}),
            serde_json::json!({"provider": {"max_price": {"prompt": -1}}}),
            serde_json::json!({"provider": {"max_price": {"prompt": "1.5"}}}),
            serde_json::json!({"provider": {"max_price": {"prompt": 1e30}}}),
            serde_json::json!({"provider": {"max_price": {"request": 1}}}),
            serde_json::json!({"provider": {"max_price": {"prompt": 1, "input": 2}}}),
            serde_json::json!({"provider": {"max_price": {"prompt": null}}}),
        ] {
            assert!(
                PriceCeiling::parse_body_field(&body).is_err(),
                "{body} must be a loud error"
            );
        }
        // Agreeing duplicate spellings are one ceiling.
        let body = serde_json::json!({"provider": {"max_price": {"prompt": 1, "input": 1}}});
        assert!(PriceCeiling::parse_body_field(&body).unwrap().is_some());
    }

    #[test]
    fn header_parses_and_rejects_malformed() {
        let ceiling = PriceCeiling::parse_header("input=1.5, output=6").unwrap();
        assert_eq!(ceiling.prompt_micros, Some(1_500_000));
        assert_eq!(ceiling.completion_micros, Some(6_000_000));
        let ceiling = PriceCeiling::parse_header("prompt=0").unwrap();
        assert_eq!(ceiling.prompt_micros, Some(0));
        for raw in [
            "",
            "input",
            "input=",
            "input=abc",
            "input=-1",
            "input=NaN",
            "input=inf",
            "input=1e30",
            "request=1",
            "input=1,input=2",
            "input=1,",
        ] {
            assert!(
                PriceCeiling::parse_header(raw).is_err(),
                "{raw:?} must be loud"
            );
        }
    }

    #[test]
    fn canonical_round_trips() {
        for ceiling in [
            PriceCeiling::default(),
            PriceCeiling {
                prompt_micros: Some(0),
                completion_micros: None,
            },
            PriceCeiling {
                prompt_micros: Some(1_500_000),
                completion_micros: Some(6_000_000),
            },
        ] {
            assert_eq!(
                PriceCeiling::parse_canonical(&ceiling.canonical()),
                Some(ceiling)
            );
        }
        for raw in [
            "bogus",
            "input<=-1",
            "input<=1.5",
            "input<=9999999999999",
            "input<=1;input<=2",
            "request<=1",
        ] {
            assert_eq!(PriceCeiling::parse_canonical(raw), None, "{raw}");
        }
    }

    #[test]
    fn describe_states_the_enforced_bound() {
        let ceiling = PriceCeiling {
            prompt_micros: Some(1_500_000),
            completion_micros: Some(6_000_000),
        };
        assert_eq!(ceiling.describe(), "input <= $1.5/MTok, output <= $6/MTok");
        assert_eq!(PriceCeiling::default().describe(), "no ceiling");
    }
}
