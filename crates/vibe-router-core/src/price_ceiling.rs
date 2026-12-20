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
//! The judged price is not the declared price alone (wave 41
//! audit): an explicitly persisted operator rate
//! ([`PersistedRate`], the rate charging actually prices
//! usage at, ahead of any declaration) is judged beside it —
//! per side the higher of declared and persisted, so a
//! persisted-only price counts as known, and a known-free or
//! subscription candidate carrying a *nonzero* persisted
//! rate is judged by that rate instead of passing as
//! unmetered. The persisted rate's effective input side is
//! honest about prompt-cache terms: the highest of its
//! prompt, stated cache-read, and cache-creation rates
//! (stated, or the documented 1.25x prompt multiplier when
//! unstated) — cache-creation tokens are prompt tokens, so
//! their rate is an input price. Boundary: a declared-only
//! price carries no cache terms, so its stated prompt side
//! is judged as stated (the 1.25x convention charging
//! applies to it is an estimate, not a stated term); an
//! operator who wants cache-creation judged for such a
//! model persists a rate for it. Embedded frontier
//! *estimates* are never judged: they are not stated
//! prices, so a frontier-only model stays unknown-priced.
//!
//! Prices and ceilings share one unit internally:
//! micro-dollars per 1M tokens ([`PriceMicros`]). A stated
//! dollar figure converts by flooring to whole micros, so
//! the enforced ceiling never exceeds what was stated —
//! with one correction: a figure whose scaled value lands
//! within float-representation error of a whole micro
//! (`1.005` dollars scales to `1004999.999…`) converts to
//! that micro, not one below it.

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
    // 2_000_000. But a figure that *states* a whole number
    // of micros must not lose one to binary representation:
    // 1.005 has no exact f64 form and scales to
    // 1004999.999…, which floored to 1_004_999 — a ceiling
    // one micro below the stated $1.005 (wave 41 audit).
    // Within a few ulp of a whole micro the stated figure
    // is that micro; anything further away floors as
    // before. The tolerance scales with the value (f64
    // spacing does), staying far below the 0.1-micro gap of
    // a genuinely sub-micro figure like 1.9999999. The
    // product is at most MAX_PRICE_MICROS, so the cast
    // cannot wrap.
    let scaled = dollars * 1_000_000.0;
    let nearest = scaled.round();
    let tolerance = scaled.abs() * f64::EPSILON * 4.0;
    if (scaled - nearest).abs() <= tolerance.max(1e-9) {
        Ok(nearest as u64)
    } else {
        Ok(scaled.floor() as u64)
    }
}

/// An explicitly persisted operator rate (micro-dollars per
/// 1M tokens), as charging prices usage: prompt/completion
/// plus optional stated prompt-cache rates (`None` cache
/// rates price at the documented 0.1x / 1.25x prompt
/// multipliers). This is the ceiling gate's view of the
/// storage owner's persisted rate — a stated price the
/// operator set, never a frontier estimate.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PersistedRate {
    pub prompt_micros: u64,
    pub completion_micros: u64,
    pub cache_read_micros: Option<u64>,
    pub cache_creation_micros: Option<u64>,
    /// Optional unit rates (wave 58 batch B): per returned
    /// image, per 1M speech input characters, per
    /// transcription second, per rerank search unit. They
    /// carry no per-token price for the ceiling to judge;
    /// the side the served operation bills fails closed
    /// under any stated ceiling when nonzero (wave 60:
    /// other operations ignore it).
    pub image_micros: Option<u64>,
    pub speech_char_micros: Option<u64>,
    pub transcription_second_micros: Option<u64>,
    pub search_unit_micros: Option<u64>,
}

impl PersistedRate {
    /// True when any side (cache and unit sides included)
    /// states a nonzero rate: the candidate meter-bills at
    /// this rate whatever its free flag or subscription
    /// declaration says, so the ceiling judges it and the
    /// budget gate does not read it free. A unit-only rate
    /// (token sides zero) is nonzero here.
    pub fn is_nonzero(&self) -> bool {
        self.prompt_micros > 0
            || self.completion_micros > 0
            || self.cache_read_micros.is_some_and(|r| r > 0)
            || self.cache_creation_micros.is_some_and(|r| r > 0)
            || self.image_micros.is_some_and(|r| r > 0)
            || self.speech_char_micros.is_some_and(|r| r > 0)
            || self.transcription_second_micros.is_some_and(|r| r > 0)
            || self.search_unit_micros.is_some_and(|r| r > 0)
    }

    /// The stated unit rate for one operation's unit
    /// billing (wave 60 audit): outer `None` = the
    /// operation bills no unit side (chat, embeddings,
    /// moderations, count_tokens); inner `None` = unit
    /// billing exists but this rate does not state it.
    /// Mirrors storage's `Rates::unit_rate_for_operation`.
    pub fn unit_rate_for_operation(
        &self,
        operation: crate::UpstreamOperation,
    ) -> Option<Option<u64>> {
        use crate::UpstreamOperation as Op;
        match operation {
            Op::ImagesGenerations | Op::ImagesEdits => Some(self.image_micros),
            Op::AudioSpeech => Some(self.speech_char_micros),
            Op::AudioTranscriptions | Op::AudioTranslations => {
                Some(self.transcription_second_micros)
            }
            Op::Rerank => Some(self.search_unit_micros),
            Op::Chat | Op::Embeddings | Op::Moderations | Op::CountTokens => None,
        }
    }

    /// True when a token/cache side states a nonzero rate
    /// (unit sides excluded): the part of [`Self::is_nonzero`]
    /// a per-token ceiling can judge for any operation.
    fn token_nonzero(&self) -> bool {
        self.prompt_micros > 0
            || self.completion_micros > 0
            || self.cache_read_micros.is_some_and(|r| r > 0)
            || self.cache_creation_micros.is_some_and(|r| r > 0)
    }

    /// The honest effective input rate: the highest price a
    /// prompt token can carry under this rate — prompt,
    /// stated cache-read, and cache-creation (stated, or
    /// ceil(1.25x prompt) unstated, the multiplier charging
    /// applies). Saturating: rates are bounded far below
    /// `u64` overflow by the storage ceiling, and a hostile
    /// value must judge astronomically, never wrap cheap.
    pub fn effective_input_micros(&self) -> u64 {
        let creation = self.cache_creation_micros.unwrap_or_else(|| {
            // ceil(1.25 * prompt) = prompt + ceil(prompt / 4).
            self.prompt_micros
                .saturating_add(self.prompt_micros.div_ceil(4))
        });
        self.prompt_micros
            .max(self.cache_read_micros.unwrap_or(0))
            .max(creation)
    }
}

/// The price a ceiling judges: per side the higher of the
/// declared stated price and the persisted operator rate
/// (input side via [`PersistedRate::effective_input_micros`]).
/// `None` only when neither source states a price — a
/// persisted-only price is known, never unknown. Frontier
/// estimates are not an input here and stay ignored.
pub fn judged_price(
    declared: Option<PriceMicros>,
    persisted: Option<PersistedRate>,
) -> Option<PriceMicros> {
    match (declared, persisted) {
        (None, None) => None,
        (Some(price), None) => Some(price),
        (None, Some(rate)) => Some(PriceMicros {
            prompt: rate.effective_input_micros(),
            completion: rate.completion_micros,
        }),
        (Some(price), Some(rate)) => Some(PriceMicros {
            prompt: price.prompt.max(rate.effective_input_micros()),
            completion: price.completion.max(rate.completion_micros),
        }),
    }
}

/// Look up the persisted rate for a concrete model in a
/// persisted-rate snapshot, by the same key precedence
/// charging uses (storage's `price_keys_for`, which cannot
/// be called from here — storage depends on no workspace
/// crate and core must not depend on storage): exact
/// qualified `provider/model`, then `provider/<upstream
/// id>`, then the upstream id, then the bare last segment.
/// `served` may be qualified (`paid/m`, or
/// `openrouter/vendor/model`) or bare. Keep the two key
/// derivations in step; both are pinned by tests.
pub fn persisted_rate_for(
    rates: &std::collections::HashMap<String, PersistedRate>,
    provider: &str,
    served: &str,
) -> Option<PersistedRate> {
    if rates.is_empty() {
        return None;
    }
    let upstream = if !provider.is_empty() {
        served
            .strip_prefix(provider)
            .and_then(|rest| rest.strip_prefix('/'))
            .unwrap_or_else(|| served.split_once('/').map_or(served, |(_, m)| m))
    } else {
        served.split_once('/').map_or(served, |(_, m)| m)
    };
    let bare = served.rsplit_once('/').map_or(served, |(_, m)| m);
    let qualified;
    // Exact is the qualified id whenever the provider is
    // known and `served` is not already qualified by it: an
    // upstream id containing `/` (`vendor/model` served by
    // `prov`) must not shadow `prov/vendor/model`, the key
    // charging and candidate construction judge (wave 42
    // audit).
    let already_qualified = !provider.is_empty()
        && served
            .strip_prefix(provider)
            .is_some_and(|rest| rest.starts_with('/'));
    let exact = if already_qualified || provider.is_empty() {
        served
    } else {
        qualified = format!("{provider}/{served}");
        &qualified
    };
    if let Some(rate) = rates.get(exact) {
        return Some(*rate);
    }
    if !provider.is_empty() {
        if let Some(rate) = rates.get(&format!("{provider}/{upstream}")) {
            return Some(*rate);
        }
    }
    rates.get(upstream).or_else(|| rates.get(bare)).copied()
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

    /// Judge one candidate by its declared stated price
    /// alone. Prefer [`Self::check_judged`] wherever a
    /// persisted operator rate may exist; this spelling is
    /// that check with no persisted rate.
    pub fn check(
        &self,
        price: Option<PriceMicros>,
        free: Option<bool>,
        subscription: bool,
    ) -> Result<(), PriceCeilingExclusion> {
        self.check_judged(price, None, free, subscription)
    }

    /// Judge one candidate for chat (the operation auto
    /// combos, assignment, and chat routing serve): unit
    /// sides bill nothing here and are ignored. Side
    /// operations use [`Self::check_judged_for_operation`].
    pub fn check_judged(
        &self,
        declared: Option<PriceMicros>,
        persisted: Option<PersistedRate>,
        free: Option<bool>,
        subscription: bool,
    ) -> Result<(), PriceCeilingExclusion> {
        self.check_judged_for_operation(
            declared,
            persisted,
            free,
            subscription,
            crate::UpstreamOperation::Chat,
        )
    }

    /// Judge one candidate for one operation. `declared`
    /// is its stated price (`None` = unknown, never
    /// "free"), `persisted` the explicitly persisted
    /// operator rate charging prices usage at, when one
    /// exists (see [`judged_price`]), `free` its effective
    /// free state (a known price wins over a free flag, so
    /// `Some(true)` beside a known nonzero price is
    /// inconsistent data and the price judges),
    /// `subscription` the operator-declared flat-billing
    /// flag. `Ok(())` = eligible; an empty ceiling admits
    /// everyone.
    pub fn check_judged_for_operation(
        &self,
        declared: Option<PriceMicros>,
        persisted: Option<PersistedRate>,
        free: Option<bool>,
        subscription: bool,
        operation: crate::UpstreamOperation,
    ) -> Result<(), PriceCeilingExclusion> {
        if self.is_empty() {
            return Ok(());
        }
        // The unit side this operation bills, when it bills
        // one (wave 60 audit: operation-blind judging
        // excluded a unit-priced model from chat/auto/
        // assignment, where no unit charge can book, and
        // from side operations billing a different unit).
        let billed_unit = persisted.and_then(|rate| rate.unit_rate_for_operation(operation));
        // Unmetered: a subscription's marginal cost is zero
        // whatever its stated list price says — unless the
        // operator persisted a nonzero rate this operation
        // can bill (token/cache sides, or its unit side),
        // in which case usage meter-bills at that rate in
        // the budget accounting and the ceiling judges it
        // like any priced candidate (wave 41 audit). A
        // persisted zero rate states free and changes
        // nothing.
        if subscription
            && !persisted.is_some_and(|rate| rate.token_nonzero())
            && !billed_unit.flatten().is_some_and(|r| r > 0)
        {
            return Ok(());
        }
        // Wave 59 audit, narrowed wave 60: a nonzero billed
        // unit side meter-bills in units a per-token
        // ceiling cannot judge (per image / char / second /
        // search unit). Judging only the token sides let a
        // unit-only rate pass even a zero ceiling and book
        // its unit charge. Fail closed for that operation:
        // under any stated ceiling such a candidate is over
        // it, since compliance cannot be shown. Other unit
        // sides bill nothing on this operation.
        if billed_unit.flatten().is_some_and(|r| r > 0) {
            return Err(PriceCeilingExclusion::OverCeiling);
        }
        match judged_price(declared, persisted) {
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
        let Some(max_price) = provider.get("max_price").filter(|v| !v.is_null()) else {
            // `max_price: null` spells "unset" (wave 49 audit).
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
    fn persisted_lookup_qualified_key_wins_over_upstream_id() {
        // Wave 42 audit: `vendor/model` served by `prov` must
        // judge the `prov/vendor/model` rate (charging's key),
        // not a bare `vendor/model` rate.
        let mut rates = std::collections::HashMap::new();
        let cheap = PersistedRate {
            prompt_micros: 10,
            completion_micros: 10,
            cache_read_micros: None,
            cache_creation_micros: None,
            ..Default::default()
        };
        let dear = PersistedRate {
            prompt_micros: 999,
            ..cheap
        };
        rates.insert("prov/vendor/model".to_string(), cheap);
        rates.insert("vendor/model".to_string(), dear);
        assert_eq!(
            persisted_rate_for(&rates, "prov", "vendor/model"),
            Some(cheap)
        );
        assert_eq!(
            persisted_rate_for(&rates, "prov", "prov/vendor/model"),
            Some(cheap)
        );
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
    fn persisted_rate_is_judged_beside_declared() {
        // Wave 41 audit: the ceiling judged only the
        // declared price, so a persisted operator rate —
        // the rate charging actually prices usage at —
        // could exceed the ceiling (or price a "free" /
        // subscription / unknown model) and still serve.
        let ceiling = PriceCeiling {
            prompt_micros: Some(1_500_000),
            completion_micros: Some(6_000_000),
        };
        let rate = |prompt: u64, completion: u64| {
            Some(PersistedRate {
                prompt_micros: prompt,
                completion_micros: completion,
                cache_read_micros: None,
                cache_creation_micros: None,
                ..Default::default()
            })
        };
        // Persisted-only price counts as known: under the
        // ceiling it serves (not unknown), over it excludes.
        // Input judges the cache-creation multiplier too:
        // $1.2 prompt prices creations at $1.5, at the cap.
        assert_eq!(
            ceiling.check_judged(None, rate(1_200_000, 6_000_000), None, false),
            Ok(())
        );
        assert_eq!(
            ceiling.check_judged(None, rate(1_200_001, 0), None, false),
            Err(PriceCeilingExclusion::OverCeiling),
            "unstated cache-creation at 1.25x prompt is the effective input"
        );
        assert_eq!(
            ceiling.check_judged(None, rate(0, 6_000_001), None, false),
            Err(PriceCeilingExclusion::OverCeiling)
        );
        // Per side the higher of declared and persisted
        // judges, whichever source states it.
        assert_eq!(
            judged_price(price(1_000_000, 9_000_000), rate(800_000, 1_000_000)),
            price(1_000_000, 9_000_000),
            "declared higher on both sides (creation 1.25x0.8 = 1.0 ties)"
        );
        assert_eq!(
            ceiling.check_judged(price(100_000, 100_000), rate(2_000_000, 0), None, false),
            Err(PriceCeilingExclusion::OverCeiling),
            "cheap declaration cannot hide an expensive persisted rate"
        );
        // Known-free and subscription pass only while no
        // nonzero persisted rate meter-bills them.
        assert_eq!(
            ceiling.check_judged(None, rate(2_000_000, 0), Some(true), false),
            Err(PriceCeilingExclusion::OverCeiling),
            "free flag beside a nonzero persisted rate: the rate judges"
        );
        assert_eq!(
            ceiling.check_judged(
                price(99_000_000, 99_000_000),
                rate(2_000_000, 0),
                None,
                true
            ),
            Err(PriceCeilingExclusion::OverCeiling),
            "subscription beside a nonzero persisted rate: the rate judges"
        );
        assert_eq!(
            ceiling.check_judged(price(99_000_000, 99_000_000), rate(0, 0), None, true),
            Ok(()),
            "a persisted zero rate states free; subscription still passes"
        );
        assert_eq!(
            ceiling.check_judged(None, rate(0, 0), Some(true), false),
            Ok(())
        );
        // Stated cache rates judge as stated: an explicit
        // zero creation rate removes the multiplier, a
        // stated creation/read rate above the cap excludes.
        let stated = |read: Option<u64>, creation: Option<u64>| {
            Some(PersistedRate {
                prompt_micros: 1_500_000,
                completion_micros: 0,
                cache_read_micros: read,
                cache_creation_micros: creation,
                ..Default::default()
            })
        };
        assert_eq!(
            ceiling.check_judged(None, stated(None, Some(0)), None, false),
            Ok(()),
            "explicit free cache-creation: prompt at the cap passes"
        );
        assert_eq!(
            ceiling.check_judged(None, stated(None, Some(1_500_001)), None, false),
            Err(PriceCeilingExclusion::OverCeiling)
        );
        assert_eq!(
            ceiling.check_judged(None, stated(Some(1_500_001), Some(0)), None, false),
            Err(PriceCeilingExclusion::OverCeiling),
            "a stated cache-read rate is an input price too"
        );
        // Boundary (documented in the module docs): a
        // declared-only price carries no cache terms, so
        // its stated prompt side judges as stated — at the
        // cap passes. Persisting a rate makes the
        // cache-creation terms judged, as above.
        assert_eq!(
            ceiling.check(price(1_500_000, 6_000_000), Some(false), false),
            Ok(())
        );
        // Lookup precedence matches charging's price keys:
        // exact qualified, then provider/upstream, then
        // upstream, then bare — a bare-key rate prices (and
        // therefore ceiling-judges) every provider's model
        // of that name, exactly as it charges them.
        let snap: std::collections::HashMap<String, PersistedRate> = [
            ("m".to_string(), rate(1, 0).unwrap()),
            ("paid/m".to_string(), rate(2, 0).unwrap()),
            ("vendor/model".to_string(), rate(3, 0).unwrap()),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            persisted_rate_for(&snap, "paid", "paid/m").map(|r| r.prompt_micros),
            Some(2),
            "exact qualified wins over bare"
        );
        assert_eq!(
            persisted_rate_for(&snap, "other", "other/m").map(|r| r.prompt_micros),
            Some(1),
            "bare key matches any provider, as in charging"
        );
        assert_eq!(
            persisted_rate_for(&snap, "openrouter", "openrouter/vendor/model")
                .map(|r| r.prompt_micros),
            Some(3),
            "upstream id key"
        );
        assert_eq!(persisted_rate_for(&snap, "paid", "paid/absent"), None);
        // Neither source: unknown, exactly as before.
        assert_eq!(judged_price(None, None), None);
        assert_eq!(
            ceiling.check_judged(None, None, None, false),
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
        // Wave 41 audit: figures stating a whole number of
        // micros whose f64 form scales a hair below it must
        // not lose a micro to representation error.
        assert_eq!(dollars_to_micros(1.005), Ok(1_005_000));
        assert_eq!(dollars_to_micros(2.675), Ok(2_675_000));
        assert_eq!(dollars_to_micros(0.29), Ok(290_000));
        // Genuinely sub-micro figures still floor.
        assert_eq!(dollars_to_micros(1.0050001), Ok(1_005_000));
        assert_eq!(dollars_to_micros(1.0049999), Ok(1_004_999));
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
            // Wave 49 audit: null spells "unset" (the
            // provider-preference discipline).
            serde_json::json!({"provider": null}),
            serde_json::json!({"provider": {"max_price": null}}),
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
    fn unit_only_persisted_rate_meter_bills_not_free() {
        // Wave 58 batch B: a model priced only per image /
        // speech char / transcription second / search unit
        // (token sides zero) still meter-bills on side
        // operations: it is nonzero, clears a known-free
        // flag for the budget gate, and loses the
        // subscription ceiling exemption. An explicit zero
        // unit rate states free and changes nothing.
        use crate::UpstreamOperation as Op;
        for (rate, billed, unbilled) in [
            (
                PersistedRate {
                    image_micros: Some(40_000),
                    ..Default::default()
                },
                [Op::ImagesGenerations, Op::ImagesEdits],
                Op::Rerank,
            ),
            (
                PersistedRate {
                    speech_char_micros: Some(15_000_000),
                    ..Default::default()
                },
                [Op::AudioSpeech, Op::AudioSpeech],
                Op::ImagesGenerations,
            ),
            (
                PersistedRate {
                    transcription_second_micros: Some(100),
                    ..Default::default()
                },
                [Op::AudioTranscriptions, Op::AudioTranslations],
                Op::AudioSpeech,
            ),
            (
                PersistedRate {
                    search_unit_micros: Some(2_000),
                    ..Default::default()
                },
                [Op::Rerank, Op::Rerank],
                Op::AudioTranscriptions,
            ),
        ] {
            assert!(rate.is_nonzero(), "{rate:?}");
            // Wave 60 audit: the unit side fails closed only
            // for the operation that bills it. The plain
            // (chat) check ignores unit sides entirely — a
            // chat request cannot book an image/char/second/
            // search-unit charge, so a unit-only rate no
            // longer excludes the model from chat, auto
            // combos, or assignment under a ceiling.
            let zero = PriceCeiling {
                prompt_micros: Some(0),
                completion_micros: Some(0),
            };
            for subscription in [false, true] {
                assert_eq!(
                    zero.check_judged(None, Some(rate), Some(true), subscription),
                    Ok(()),
                    "{rate:?} subscription={subscription}"
                );
            }
            // The billed operation fails closed under any
            // stated ceiling, subscription or not; an
            // operation billing a different unit (or none:
            // embeddings/moderations/count_tokens) ignores
            // this side exactly like chat.
            for operation in billed {
                for subscription in [false, true] {
                    assert_eq!(
                        zero.check_judged_for_operation(
                            None,
                            Some(rate),
                            Some(true),
                            subscription,
                            operation,
                        ),
                        Err(PriceCeilingExclusion::OverCeiling),
                        "{rate:?} {operation:?} subscription={subscription}"
                    );
                }
            }
            for operation in [unbilled, Op::Embeddings, Op::Moderations, Op::CountTokens] {
                assert_eq!(
                    zero.check_judged_for_operation(None, Some(rate), Some(true), false, operation),
                    Ok(()),
                    "{rate:?} {operation:?}"
                );
            }
            // No ceiling stated: still eligible.
            assert!(PriceCeiling::default()
                .check_judged(None, Some(rate), Some(true), false)
                .is_ok());
            let candidate = crate::Candidate::direct("paid/m")
                .with_stated_metadata(None, None, Some(true))
                .with_persisted_rate(Some(rate));
            assert_eq!(candidate.free, Some(false), "{rate:?}");
        }
        let free_unit = PersistedRate {
            image_micros: Some(0),
            ..Default::default()
        };
        assert!(!free_unit.is_nonzero());
        let candidate = crate::Candidate::direct("paid/m")
            .with_stated_metadata(None, None, Some(true))
            .with_persisted_rate(Some(free_unit));
        assert_eq!(candidate.free, Some(true));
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
