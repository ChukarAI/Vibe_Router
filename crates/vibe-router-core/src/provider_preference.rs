//! Per-request provider preference (wave 45 batch B; `sort` and
//! `require_parameters` wave 47 batch B; `data_collection`,
//! `zdr`, and `quantizations` wave 49 batch B;
//! `preferred_max_latency` / `preferred_min_throughput`
//! wave 61 batch B; measured throughput judging both
//! throughput surfaces wave 63 batch B; `:nitro` / `:floor`
//! model suffixes wave 66 batch B).
//!
//! OpenRouter-compatible `provider: {order, only, ignore,
//! allow_fallbacks, sort, require_parameters, data_collection,
//! zdr, quantizations, preferred_max_latency,
//! preferred_min_throughput}`: clients already
//! send this object, and a gateway that silently ignores it
//! routes where the client explicitly said not to. The
//! preference can only narrow or reorder the candidate chain
//! the router already resolved — it never widens past the
//! data-policy gate, the price ceiling, guardrails, or
//! client-key model access, because the driver applies it
//! after those hard gates.
//!
//! Semantics (the documented OpenRouter subset):
//! - `order`: try these providers first, in this order;
//!   unlisted providers follow in chain order.
//! - `only`: allowlist — no other provider may serve.
//! - `ignore`: denylist — these providers never serve.
//! - `allow_fallbacks: false`: never leave the `order` list
//!   (or the `only` list when no order is given).
//! - `sort`: `"price"`, `"latency"`, or `"throughput"`, or
//!   the object form `{"by": ..., "partition": "model" |
//!   "none"}`. Price/latency sorting uses stated data only
//!   (see [`sort_candidates`]): an unknown price/latency is
//!   never treated as zero/free or fast — it sorts last, in
//!   chain order. `"throughput"` (wave 63 batch B) sorts by
//!   the router's own measured decode throughput p50,
//!   descending: a candidate needs at least
//!   [`MEASURED_THROUGHPUT_MIN_SAMPLES`] qualifying samples
//!   to move, unknown/below-floor sorts last in chain order,
//!   and a known-bad candidate (measured success below 0.5
//!   on at least that many total samples) demotes behind
//!   unknown — a fast decoder that usually fails must not
//!   win. No stated throughput figure exists in the
//!   catalog/config vocabulary and none is fabricated; with
//!   no measurements the sort is inert, never an error.
//! - `require_parameters: true`: a candidate that cannot
//!   honor a request parameter *per stated metadata* is
//!   excluded instead of demoted or served with the parameter
//!   dropped/coerced (the driver judges; see its gate).
//!   Unknown metadata is not stated incapability and is kept:
//!   there is no supported-parameters list to consult, so the
//!   router does not invent one.
//! - `data_collection: "deny"` / `zdr: true`: tighten the
//!   operator-declared data-policy gate (wave 39) for this
//!   request — `deny` requires a declared `training = false`,
//!   `zdr: true` requires declared zero retention; unknown
//!   declarations are ineligible, never guessed. They are
//!   the body-field spellings of the `x-vibe-data-policy:
//!   no-train,zdr` header tokens and merge with it and the
//!   operator floor by tightening only: `"allow"` /
//!   `zdr: false` state no client restriction and can never
//!   loosen the floor or the header. `deny` alone imposes
//!   no retention cap (that is what `zdr` states), and
//!   `zdr: true` alone imposes no training rule.
//! - `preferred_max_latency`: a soft preference, never an
//!   exclusion or a timeout. A number is a p50 ceiling in
//!   seconds (the OpenRouter spelling); the object form
//!   accepts `p50` only — no stated p75/p90/p99 latency
//!   exists to judge those cutoffs by, so stating one is a
//!   loud error rather than a silently ignored threshold.
//!   Judged by catalog-stated `latency_p50` only (the
//!   `sort: "latency"` figure), at millisecond precision:
//!   candidates stated at or under the ceiling are tried
//!   first, then candidates with no stated latency (unknown
//!   is neither meeting nor missing), then candidates
//!   stated over it — stable within each tier, applied
//!   inside the same (demotion-tier, order-rank, list-rank)
//!   segments as `sort`, so it never defeats an explicit
//!   `order`, a demotion, or the client's `models[]`
//!   ranking. Everyone remains reachable as fallback.
//! - `preferred_min_throughput`: a soft preference, never
//!   an exclusion, mirroring `preferred_max_latency`. A
//!   number is a p50 floor in tokens per second; the object
//!   form accepts `p50` only — no measured p75/p90/p99
//!   throughput exists to judge those cutoffs by, so stating
//!   one is a loud error. Judged by measured decode
//!   throughput p50 (same evidence floor as the sort):
//!   measured at/above the floor first, unknown (or
//!   below-floor) next, measured below it last, known-bad
//!   behind all — stable within tiers, inside the same
//!   segments as `sort`. Everyone remains reachable.
//!   `null` and `{}` spell unset.
//! - `quantizations`: a non-empty list is a loud error —
//!   no stated quantization data
//!   exists in the registry/catalog/config vocabulary to
//!   filter by, and guessing one from a model id (or keeping
//!   unknown candidates, the `require_parameters` rule, which
//!   here would silently serve any quantization) would
//!   fabricate the guarantee the client asked for. `null`
//!   and `[]` spell unset, like the other list fields.
//!
//! Model suffixes (wave 66 batch B): a trailing `:nitro` or
//! `:floor` on the requested model string is the OpenRouter
//! slug shorthand for `provider.sort: "throughput"` /
//! `"price"` respectively ([`ModelSortSuffix`]) — exactly
//! that sort, nothing more: no priority/flex tier is
//! invented (this router has no such endpoints to unlock),
//! no candidate outside the base model's resolved chain is
//! reached, and every hard gate (data policy, price
//! ceiling, daily budget, capability/context demotion,
//! `order`/`only`/`ignore`) applies exactly as it does to
//! the spelled-out sort, because the suffix merges into
//! this preference before routing. A spelled-out
//! `provider.sort` that states the same ordering is
//! redundant and accepted; one that states a different
//! ordering (another key, or `partition: "model"`) is a
//! loud conflict, never a silent winner. Whether a
//! suffixed string is a suffix at all is the server's
//! ingress call: an exact declared model / combo / alias
//! literally named `x:nitro` (or a passthrough provider's
//! upstream id) wins over the suffix reading, so existing
//! ids keep their meaning.
//!
//! Fail-loud discipline: malformed shapes, contradictory
//! lists, unsupported `provider.*` keys, and `only`/`order`
//! slugs matching no eligible candidate are errors naming
//! the problem — never silently dropped. `ignore` of an
//! unknown slug is harmless (it never serves anyway).
//! `provider.max_price` is the price ceiling's field, parsed
//! separately; it is the one other supported key.

use serde_json::Value;

use crate::{
    capped_echo, judged_price, Candidate, DataPolicyRequirement, MeasuredStats, Retention,
};

/// Bounds on client-supplied preference lists.
pub const MAX_PREFERENCE_SLUGS: usize = 64;
pub const MAX_PREFERENCE_SLUG_BYTES: usize = 128;

/// What `provider.sort` orders by. Price/latency judge
/// stated data; throughput judges the router's own measured
/// decode throughput (wave 63 batch B).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderSortBy {
    Price,
    Latency,
    Throughput,
}

impl ProviderSortBy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Price => "price",
            Self::Latency => "latency",
            Self::Throughput => "throughput",
        }
    }
}

/// Minimum qualifying measured samples before a throughput
/// figure may move a candidate (sort or preference tier),
/// mirroring the measured-latency ordering floor: below it
/// the figure is anecdote and the candidate ranks unknown.
pub const MEASURED_THROUGHPUT_MIN_SAMPLES: u64 = 5;

/// How `provider.sort` partitions the candidate segment it is
/// applied to. OpenRouter's default is `model` (sort providers
/// within each model, preserving the model fallback order);
/// this router's candidate chain spans models (a combo), so a
/// `model` default would silently no-op on the common chain.
/// The default here is therefore `none` — sort the whole
/// segment — and `model` is available explicitly for
/// same-model-across-providers chains. Documented divergence,
/// pinned by tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProviderSortPartition {
    #[default]
    None,
    Model,
}

impl ProviderSortPartition {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Model => "model",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderSort {
    pub by: ProviderSortBy,
    pub partition: ProviderSortPartition,
}

/// The OpenRouter model-slug sort suffixes (wave 66 batch
/// B): `:nitro` sorts the base model's resolved chain by
/// measured decode throughput, `:floor` by stated price —
/// each exactly the [`ProviderSort`] its `provider.sort`
/// spelling states (whole-segment partition), judged by
/// the same evidence rules: unknown throughput/price sorts
/// last in chain order, never treated as fast/free, and
/// with no qualifying data the sort is inert, never an
/// error and never a fabricated figure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelSortSuffix {
    Nitro,
    Floor,
}

impl ModelSortSuffix {
    /// The suffix token as written after the colon.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Nitro => "nitro",
            Self::Floor => "floor",
        }
    }

    /// The `provider.sort` this suffix is shorthand for.
    pub fn sort(self) -> ProviderSort {
        ProviderSort {
            by: match self {
                Self::Nitro => ProviderSortBy::Throughput,
                Self::Floor => ProviderSortBy::Price,
            },
            partition: ProviderSortPartition::None,
        }
    }

    /// Split a trailing `:nitro` / `:floor` off a requested
    /// model string, returning `(base, suffix)`. The token
    /// matches case-insensitively (the identity module's
    /// deal-suffix discipline); the base must be non-empty
    /// and is returned verbatim (no trimming inside the
    /// string — `x :nitro` names a base with a trailing
    /// space, which resolves to nothing loudly rather than
    /// being silently repaired). Any other trailing
    /// `:token` (`:free`, a Bedrock `:0` pin, …) is part of
    /// the model string, not a sort instruction. This is
    /// syntax only: the caller decides whether an exact
    /// declared name wins over the suffix reading.
    pub fn parse(model: &str) -> Option<(&str, Self)> {
        let (base, token) = model.rsplit_once(':')?;
        if base.is_empty() {
            return None;
        }
        if token.eq_ignore_ascii_case("nitro") {
            Some((base, Self::Nitro))
        } else if token.eq_ignore_ascii_case("floor") {
            Some((base, Self::Floor))
        } else {
            None
        }
    }
}

/// What `provider.data_collection` states. `Deny` tightens
/// the data-policy gate to declared no-training providers;
/// `Allow` states no client restriction (and never loosens
/// the operator floor or the header).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderDataCollection {
    Allow,
    Deny,
}

impl ProviderDataCollection {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Deny => "deny",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProviderPreference {
    pub order: Vec<String>,
    pub only: Vec<String>,
    pub ignore: Vec<String>,
    pub allow_fallbacks: Option<bool>,
    pub sort: Option<ProviderSort>,
    pub require_parameters: Option<bool>,
    pub data_collection: Option<ProviderDataCollection>,
    pub zdr: Option<bool>,
    /// `provider.preferred_max_latency` p50 ceiling in
    /// milliseconds (wave 61 batch B), parsed from seconds.
    pub preferred_max_latency_p50_ms: Option<u64>,
    /// `provider.preferred_min_throughput` p50 floor in
    /// milli-tokens per second (wave 63 batch B), parsed
    /// from tokens per second.
    pub preferred_min_throughput_p50_tps_milli: Option<u64>,
}

impl ProviderPreference {
    pub fn is_empty(&self) -> bool {
        self.order.is_empty()
            && self.only.is_empty()
            && self.ignore.is_empty()
            && self.allow_fallbacks.is_none()
            && self.sort.is_none()
            && self.require_parameters.is_none()
            && self.data_collection.is_none()
            && self.zdr.is_none()
            && self.preferred_max_latency_p50_ms.is_none()
            && self.preferred_min_throughput_p50_tps_milli.is_none()
    }

    /// Whether this preference's ordering is judged on the
    /// router's own measured stats (wave 79 batch C):
    /// `sort: "throughput"` (which `:nitro` merges into) and
    /// `preferred_min_throughput`. Price/latency sort and
    /// `preferred_max_latency` judge stated data, so they
    /// are not measured ordering. The server skips the
    /// prompt cache for measured ordering, exactly like
    /// combo latency ordering: the cache key carries the
    /// declared order, not the measured one, so a cached
    /// answer could replay a member the current stats no
    /// longer rank first for the whole TTL.
    pub fn measured_ordering(&self) -> bool {
        self.sort
            .is_some_and(|sort| sort.by == ProviderSortBy::Throughput)
            || self.preferred_min_throughput_p50_tps_milli.is_some()
    }

    /// The data-policy tightening this preference states
    /// (wave 49 batch B): `data_collection: "deny"` requires
    /// declared no-training, `zdr: true` requires declared
    /// zero retention — the body-field spellings of the
    /// `x-vibe-data-policy: no-train,zdr` header tokens.
    /// `"allow"` / `zdr: false` tighten nothing. The driver
    /// merges this with the operator floor and the header
    /// requirement by tightening only, so a client can never
    /// loosen either.
    pub fn data_policy_requirement(&self) -> DataPolicyRequirement {
        DataPolicyRequirement {
            require_no_training: self.data_collection == Some(ProviderDataCollection::Deny),
            max_retention: (self.zdr == Some(true)).then_some(Retention::Zero),
            regions: None,
        }
    }

    /// Merge a `:nitro` / `:floor` model suffix into this
    /// preference (wave 66 batch B): the suffix states the
    /// sort, so it fills an absent `sort`, agrees silently
    /// with the identical spelled-out sort, and conflicts
    /// loudly with any different one — two orderings for
    /// one request is a client bug, and picking a winner
    /// silently would route under an ordering the client
    /// did not unambiguously ask for. `model` is the
    /// requested string as sent, for the error message.
    pub fn with_model_sort_suffix(
        pref: Option<Self>,
        suffix: ModelSortSuffix,
        model: &str,
    ) -> Result<Self, String> {
        let mut pref = pref.unwrap_or_default();
        match pref.sort {
            None => pref.sort = Some(suffix.sort()),
            Some(sort) if sort == suffix.sort() => {}
            Some(sort) => {
                return Err(format!(
                    "`model` suffix `:{}` conflicts with `provider.sort` \
                     (\"{}\"{}): the suffix already states the sort; \
                     drop one of them (model `{}`)",
                    suffix.as_str(),
                    sort.by.as_str(),
                    if sort.partition == ProviderSortPartition::Model {
                        ", partition \"model\""
                    } else {
                        ""
                    },
                    capped_echo(model)
                ));
            }
        }
        Ok(pref)
    }

    /// Parse the `provider` object of a request body. `Ok(None)`
    /// when absent or carrying only `max_price`. Errors name
    /// the offending field.
    pub fn parse_body_field(body: &Value) -> Result<Option<Self>, String> {
        let Some(provider) = body.get("provider").filter(|v| !v.is_null()) else {
            // `provider: null` spells "unset" (wave 49 audit:
            // the allow_fallbacks/sort/require_parameters null
            // discipline, extended to the object itself).
            return Ok(None);
        };
        let Some(obj) = provider.as_object() else {
            return Err("`provider` must be an object".to_string());
        };
        let mut pref = Self::default();
        for (key, value) in obj {
            match key.as_str() {
                "max_price" => {}
                "order" => pref.order = parse_slugs("provider.order", value)?,
                "only" => pref.only = parse_slugs("provider.only", value)?,
                "ignore" => pref.ignore = parse_slugs("provider.ignore", value)?,
                "allow_fallbacks" => {
                    if !value.is_null() {
                        pref.allow_fallbacks = Some(value.as_bool().ok_or_else(|| {
                            "`provider.allow_fallbacks` must be a boolean".to_string()
                        })?);
                    }
                }
                "sort" => {
                    if !value.is_null() {
                        pref.sort = Some(parse_sort(value)?);
                    }
                }
                "require_parameters" => {
                    if !value.is_null() {
                        pref.require_parameters = Some(value.as_bool().ok_or_else(|| {
                            "`provider.require_parameters` must be a boolean".to_string()
                        })?);
                    }
                }
                "data_collection" => {
                    if !value.is_null() {
                        let raw = value.as_str().ok_or_else(|| {
                            "`provider.data_collection` must be \"allow\" or \"deny\"".to_string()
                        })?;
                        pref.data_collection =
                            Some(match raw.trim().to_ascii_lowercase().as_str() {
                                "allow" => ProviderDataCollection::Allow,
                                "deny" => ProviderDataCollection::Deny,
                                _ => {
                                    return Err("`provider.data_collection` must be \"allow\" or \
                                         \"deny\""
                                        .to_string())
                                }
                            });
                    }
                }
                "zdr" => {
                    if !value.is_null() {
                        pref.zdr = Some(
                            value
                                .as_bool()
                                .ok_or_else(|| "`provider.zdr` must be a boolean".to_string())?,
                        );
                    }
                }
                "quantizations" => parse_quantizations(value)?,
                "preferred_max_latency" => {
                    pref.preferred_max_latency_p50_ms = parse_preferred_max_latency(value)?;
                }
                "preferred_min_throughput" => {
                    pref.preferred_min_throughput_p50_tps_milli =
                        parse_preferred_min_throughput(value)?;
                }
                other => {
                    return Err(format!(
                        "`provider.{}` is not supported (supported: order, only, \
                         ignore, allow_fallbacks, sort, require_parameters, \
                         data_collection, zdr, quantizations, \
                         preferred_max_latency, preferred_min_throughput, max_price)",
                        capped_echo(other)
                    ));
                }
            }
        }
        pref.validate()?;
        Ok((!pref.is_empty()).then_some(pref))
    }

    fn validate(&self) -> Result<(), String> {
        for slug in &self.ignore {
            if self.only.contains(slug) || self.order.contains(slug) {
                return Err(format!(
                    "`provider.ignore` contradicts `provider.only`/`provider.order` \
                     for provider `{}`",
                    capped_echo(slug)
                ));
            }
        }
        if self.allow_fallbacks == Some(false) && self.order.is_empty() && self.only.is_empty() {
            return Err(
                "`provider.allow_fallbacks: false` requires `provider.order` or \
                 `provider.only`"
                    .to_string(),
            );
        }
        Ok(())
    }

    /// Canonical marker form (JSON) carried in the internal
    /// `_vibe_provider_pref` body field: part of the cache key,
    /// stripped before any upstream send. `sort` canonicalizes
    /// to the object form, so the string and object spellings
    /// of the same preference share one cache identity — and
    /// different sorts / `require_parameters` values never do.
    pub fn canonical(&self) -> String {
        serde_json::json!({
            "order": self.order,
            "only": self.only,
            "ignore": self.ignore,
            "allow_fallbacks": self.allow_fallbacks,
            "sort": self.sort.map(|sort| serde_json::json!({
                "by": sort.by.as_str(),
                "partition": sort.partition.as_str(),
            })),
            "require_parameters": self.require_parameters,
            "data_collection": self.data_collection.map(ProviderDataCollection::as_str),
            "zdr": self.zdr,
            // Seconds at millisecond precision; the parse
            // rounds to the nearest millisecond, so the
            // canonical form round-trips exactly and the
            // number/object spellings share one identity.
            "preferred_max_latency": self
                .preferred_max_latency_p50_ms
                .map(|ms| serde_json::json!({ "p50": ms as f64 / 1000.0 })),
            // Tokens/sec at milli precision, like the latency
            // ceiling: number/object spellings share one
            // identity and the form round-trips exactly.
            "preferred_min_throughput": self
                .preferred_min_throughput_p50_tps_milli
                .map(|milli| serde_json::json!({ "p50": milli as f64 / 1000.0 })),
        })
        .to_string()
    }

    pub fn parse_canonical(marker: &str) -> Option<Self> {
        let value: Value = serde_json::from_str(marker).ok()?;
        let body = serde_json::json!({ "provider": value });
        Self::parse_body_field(&body).ok().flatten()
    }

    /// Apply to a candidate list, judging each item by its
    /// provider slug. Returns `(kept, skipped)`; kept is
    /// reordered per `order`. Errors when an `only`/`order`
    /// slug matches no candidate, or nothing remains.
    /// `sort`/`require_parameters` are not applied here: sort
    /// needs candidate metadata and segment boundaries, and
    /// require-parameters needs the request body — the driver
    /// applies both after this gate. `data_collection`/`zdr`
    /// are not applied here either: they tighten the
    /// data-policy hard gate itself (see
    /// [`Self::data_policy_requirement`]), which runs before
    /// this preference gate.
    pub fn apply<T>(
        &self,
        items: Vec<T>,
        slug_of: impl for<'a> Fn(&'a T) -> &'a str,
    ) -> Result<(Vec<T>, Vec<T>), String> {
        for slug in self.only.iter().chain(&self.order) {
            if !items.iter().any(|item| slug_of(item) == slug) {
                return Err(format!(
                    "no eligible candidate from provider `{}` named in \
                     `provider.only`/`provider.order`",
                    capped_echo(slug)
                ));
            }
        }
        let restrict: Option<&[String]> = if !self.only.is_empty() {
            Some(&self.only)
        } else if self.allow_fallbacks == Some(false) {
            Some(&self.order)
        } else {
            None
        };
        let mut kept: Vec<T> = Vec::new();
        let mut skipped: Vec<T> = Vec::new();
        for item in items {
            let slug = slug_of(&item);
            let allowed = !self.ignore.iter().any(|s| s == slug)
                && restrict.is_none_or(|list| list.iter().any(|s| s == slug));
            if allowed {
                kept.push(item);
            } else {
                skipped.push(item);
            }
        }
        if kept.is_empty() && !skipped.is_empty() {
            // An already-empty input is not this preference's
            // doing (wave 49 batch B): `count_tokens` with a
            // data-policy requirement that emptied the chain
            // estimates locally, and a deny/zdr/sort preference
            // must not turn that into a 400. An `only`/`order`
            // slug still errors above, matching no candidate.
            return Err("provider preference excludes every eligible candidate".to_string());
        }
        if !self.order.is_empty() {
            // Stable: listed providers first by order index,
            // unlisted after in chain order.
            kept.sort_by_key(|item| {
                self.order
                    .iter()
                    .position(|s| s == slug_of(item))
                    .unwrap_or(usize::MAX)
            });
        }
        Ok((kept, skipped))
    }
}

/// The stated price a `sort: "price"` orders by, as
/// `(prompt + completion, prompt)` micro-dollars per million
/// tokens: the judged price (declared vs persisted operator
/// rate, the price-ceiling figure) when one is stated. A
/// known-free or subscription candidate with no judged price
/// states a zero marginal price and sorts first; a judged
/// nonzero price wins over a free/subscription flag (it
/// meter-bills). `None` = price unknown — never zero, never
/// free — and sorts last.
fn stated_price_key(cand: &Candidate) -> Option<(u64, u64)> {
    // Wave 94 batch E: a one-time credit candidate's zero
    // judged price / subscription flag states the grant
    // window, not zero marginal price; only a nonzero
    // judged price orders it, otherwise unknown (last).
    let judged = judged_price(cand.price_micros, cand.persisted_rate_for_ceiling())
        .filter(|price| !(cand.offer_blocks_known_free() && price.is_zero()));
    match judged {
        Some(price) => Some((price.prompt.saturating_add(price.completion), price.prompt)),
        None if !cand.offer_blocks_known_free()
            && (cand.free == Some(true) || cand.subscription) =>
        {
            Some((0, 0))
        }
        None => None,
    }
}

/// Measured decode throughput p50 (milli-tokens/sec) as
/// ordering evidence: present only with at least
/// [`MEASURED_THROUGHPUT_MIN_SAMPLES`] qualifying samples.
/// Below the floor the candidate is unknown, never slow.
fn measured_throughput_milli(stats: Option<MeasuredStats>) -> Option<u64> {
    stats
        .filter(|s| s.throughput_samples >= MEASURED_THROUGHPUT_MIN_SAMPLES)
        .and_then(|s| s.throughput_p50_tps_milli)
}

/// Known-bad measured evidence: success below 0.5 on at
/// least [`MEASURED_THROUGHPUT_MIN_SAMPLES`] total samples,
/// mirroring measured-latency ordering. A fast decoder that
/// usually fails demotes behind unknown on the measured
/// throughput surfaces; below the floor the rate is anecdote
/// and does not demote.
fn measured_known_bad(stats: Option<MeasuredStats>) -> bool {
    stats.is_some_and(|s| s.samples >= MEASURED_THROUGHPUT_MIN_SAMPLES && s.success_rate < 0.5)
}

/// Sort one candidate segment per `provider.sort`, stable
/// (equal and unknown keys keep chain order; unknown sorts
/// last, never first). Price/latency judge stated data only;
/// throughput judges measured decode throughput via
/// `measured` (the registry's trailing-window stats by
/// candidate model id), descending, with the evidence floor
/// and known-bad demotion above. The driver calls this per
/// (demotion-tier, order-rank, list-rank) segment, so
/// explicit `order` and safety demotions are never defeated
/// by sort; `partition: "model"` further groups by upstream
/// model id (groups in first-appearance order) and sorts
/// inside each group only.
pub fn sort_candidates(
    sort: ProviderSort,
    candidates: Vec<Candidate>,
    measured: impl Fn(&str) -> Option<MeasuredStats>,
) -> Vec<Candidate> {
    fn sort_group(
        sort: ProviderSort,
        mut group: Vec<Candidate>,
        measured: &impl Fn(&str) -> Option<MeasuredStats>,
    ) -> Vec<Candidate> {
        // `sort_by_key` is stable; `None` (unknown) after every
        // stated key via the leading bool.
        match sort.by {
            ProviderSortBy::Price => {
                group.sort_by_key(|cand| match stated_price_key(cand) {
                    Some((total, prompt)) => (false, total, prompt),
                    None => (true, 0, 0),
                });
            }
            ProviderSortBy::Latency => {
                group.sort_by_key(|cand| match cand.stated_latency_p50_ms {
                    Some(p50) => (false, p50),
                    None => (true, 0),
                });
            }
            ProviderSortBy::Throughput => {
                // Class: measured (descending p50), unknown,
                // known-bad (descending p50, unknown figure
                // last inside the class). Reverse the figure
                // for descending order inside an ascending key.
                group.sort_by_key(|cand| {
                    let stats = measured(&cand.model);
                    let figure = measured_throughput_milli(stats);
                    let class = if measured_known_bad(stats) {
                        2u8
                    } else if figure.is_some() {
                        0
                    } else {
                        1
                    };
                    (class, std::cmp::Reverse(figure))
                });
            }
        }
        group
    }
    match sort.partition {
        ProviderSortPartition::None => sort_group(sort, candidates, &measured),
        ProviderSortPartition::Model => {
            // Groups keyed by upstream model id (after the
            // first slash), in first-appearance order; a
            // malformed member groups under its whole string.
            let mut groups: Vec<(String, Vec<Candidate>)> = Vec::new();
            for cand in candidates {
                let upstream = cand
                    .model
                    .split_once('/')
                    .map_or(cand.model.as_str(), |(_, rest)| rest)
                    .to_string();
                match groups.iter_mut().find(|(key, _)| *key == upstream) {
                    Some((_, group)) => group.push(cand),
                    None => groups.push((upstream, vec![cand])),
                }
            }
            groups
                .into_iter()
                .flat_map(|(_, group)| sort_group(sort, group, &measured))
                .collect()
        }
    }
}

/// Stable three-tier partition for
/// `provider.preferred_max_latency` (wave 61 batch B),
/// judged by stated p50 only: stated at/under the ceiling
/// first, unknown next (unknown neither meets nor misses),
/// stated over last. Nobody is excluded — a soft
/// preference, not a timeout. The driver calls this per
/// (demotion-tier, order-rank, list-rank) segment after any
/// `sort`/measured-latency ordering, so that ordering is
/// preserved inside each tier and explicit `order`,
/// demotions, and `models[]` rank are never defeated.
pub fn apply_preferred_max_latency(
    ceiling_p50_ms: u64,
    candidates: Vec<Candidate>,
) -> Vec<Candidate> {
    let tier = |cand: &Candidate| match cand.stated_latency_p50_ms {
        Some(p50) if p50 <= ceiling_p50_ms => 0u8,
        None => 1,
        Some(_) => 2,
    };
    let mut candidates = candidates;
    candidates.sort_by_key(tier);
    candidates
}

/// Stable tier partition for
/// `provider.preferred_min_throughput` (wave 63 batch B),
/// judged by measured decode throughput p50 with the sort's
/// evidence floor: measured at/above the floor first,
/// unknown (or below-floor) next, measured below it after,
/// known-bad last. Nobody is excluded — a soft preference.
/// The driver calls this per segment after any sort /
/// measured-latency ordering and the stated-latency ceiling
/// tiers, so that ordering survives inside each tier and
/// explicit `order`, demotions, and `models[]` rank are
/// never defeated.
pub fn apply_preferred_min_throughput(
    floor_p50_tps_milli: u64,
    candidates: Vec<Candidate>,
    measured: impl Fn(&str) -> Option<MeasuredStats>,
) -> Vec<Candidate> {
    let tier = |cand: &Candidate| {
        let stats = measured(&cand.model);
        if measured_known_bad(stats) {
            3u8
        } else {
            match measured_throughput_milli(stats) {
                Some(p50) if p50 >= floor_p50_tps_milli => 0,
                None => 1,
                Some(_) => 2,
            }
        }
    };
    let mut candidates = candidates;
    candidates.sort_by_key(tier);
    candidates
}

/// One stated performance threshold in seconds/tokens-per-
/// second: a finite, non-negative number within a sane
/// bound. Returns the value; callers convert.
fn parse_threshold(field: &str, value: &Value) -> Result<f64, String> {
    let raw = value
        .as_f64()
        .ok_or_else(|| format!("`{field}` must be a number"))?;
    if !raw.is_finite() || raw < 0.0 || raw > 1_000_000.0 {
        return Err(format!(
            "`{field}` must be a finite number between 0 and 1000000"
        ));
    }
    Ok(raw)
}

/// `provider.preferred_max_latency` (wave 61 batch B):
/// `null` / `{}` / `{"p50": null}` spell unset, as does a
/// `null` p75/p90/p99 beside or without a stated p50
/// (wave 62 audit — the throughput spelling); a number is
/// the p50 ceiling in seconds; the object form judges
/// `p50` only. A stated p75/p90/p99 cutoff is a loud
/// refusal — no stated percentile beyond p50 exists to
/// judge it by (the `quantizations` precedent), and
/// silently ignoring it would serve under a preference the
/// client stated and the router never applied. Converted
/// to milliseconds at millisecond precision (nearest ms).
fn parse_preferred_max_latency(value: &Value) -> Result<Option<u64>, String> {
    if value.is_null() {
        return Ok(None);
    }
    if value.is_number() {
        let seconds = parse_threshold("provider.preferred_max_latency", value)?;
        return Ok(Some((seconds * 1000.0).round() as u64));
    }
    let Some(obj) = value.as_object() else {
        return Err(
            "`provider.preferred_max_latency` must be a number of seconds or an \
             object {\"p50\": seconds}"
                .to_string(),
        );
    };
    let mut ceiling = None;
    for (key, entry) in obj {
        match key.as_str() {
            "p50" if entry.is_null() => {}
            "p50" => {
                let seconds = parse_threshold("provider.preferred_max_latency.p50", entry)?;
                ceiling = Some((seconds * 1000.0).round() as u64);
            }
            "p75" | "p90" | "p99" if entry.is_null() => {}
            "p75" | "p90" | "p99" => {
                return Err(format!(
                    "`provider.preferred_max_latency.{key}` is not supported: only \
                     stated p50 latency exists to judge a ceiling by, and the \
                     router does not fabricate percentiles; use a number or \
                     {{\"p50\": seconds}}"
                ));
            }
            other => {
                return Err(format!(
                    "`provider.preferred_max_latency.{other}` is not supported \
                     (supported: p50)"
                ));
            }
        }
    }
    Ok(ceiling)
}

/// `provider.preferred_min_throughput` (wave 61 batch B
/// refusal; wave 63 batch B measured judging): `null` /
/// `{}` / `{"p50": null}` spell unset, as does a `null`
/// p75/p90/p99 beside or without a stated p50; a number is
/// the p50 floor in tokens per second; the object form
/// judges `p50` only. A stated p75/p90/p99 cutoff is a loud
/// refusal — no measured percentile beyond p50 exists to
/// judge it by, and silently ignoring it would serve under
/// a preference the client stated and the router never
/// applied. Converted to milli-tokens/sec at milli
/// precision (nearest milli).
fn parse_preferred_min_throughput(value: &Value) -> Result<Option<u64>, String> {
    if value.is_null() {
        return Ok(None);
    }
    if value.is_number() {
        let tps = parse_threshold("provider.preferred_min_throughput", value)?;
        return Ok(Some((tps * 1000.0).round() as u64));
    }
    let Some(obj) = value.as_object() else {
        return Err(
            "`provider.preferred_min_throughput` must be a number of tokens per \
             second or an object {\"p50\": tokens-per-second}"
                .to_string(),
        );
    };
    let mut floor = None;
    for (key, entry) in obj {
        match key.as_str() {
            "p50" if entry.is_null() => {}
            "p50" => {
                let tps = parse_threshold("provider.preferred_min_throughput.p50", entry)?;
                floor = Some((tps * 1000.0).round() as u64);
            }
            "p75" | "p90" | "p99" if entry.is_null() => {}
            "p75" | "p90" | "p99" => {
                return Err(format!(
                    "`provider.preferred_min_throughput.{key}` is not supported: only \
                     measured p50 throughput exists to judge a floor by, and the \
                     router does not fabricate percentiles; use a number or \
                     {{\"p50\": tokens-per-second}}"
                ));
            }
            other => {
                return Err(format!(
                    "`provider.preferred_min_throughput.{other}` is not supported \
                     (supported: p50)"
                ));
            }
        }
    }
    Ok(floor)
}

fn parse_sort(value: &Value) -> Result<ProviderSort, String> {
    let parse_by = |raw: &str| -> Result<ProviderSortBy, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "price" => Ok(ProviderSortBy::Price),
            "latency" => Ok(ProviderSortBy::Latency),
            "throughput" => Ok(ProviderSortBy::Throughput),
            _ => Err(
                "`provider.sort` must be \"price\", \"latency\", or \"throughput\" (or \
                 an object {\"by\": \"price\"|\"latency\"|\"throughput\", \
                 \"partition\": \"model\"|\"none\"})"
                    .to_string(),
            ),
        }
    };
    if let Some(raw) = value.as_str() {
        return Ok(ProviderSort {
            by: parse_by(raw)?,
            partition: ProviderSortPartition::default(),
        });
    }
    let Some(obj) = value.as_object() else {
        return Err(
            "`provider.sort` must be \"price\", \"latency\", or \"throughput\" (or an \
             object {\"by\": \"price\"|\"latency\"|\"throughput\", \
             \"partition\": \"model\"|\"none\"})"
                .to_string(),
        );
    };
    let mut by = None;
    let mut partition = ProviderSortPartition::default();
    for (key, entry) in obj {
        match key.as_str() {
            "by" => {
                let raw = entry.as_str().ok_or_else(|| {
                    "`provider.sort.by` must be \"price\", \"latency\", or \"throughput\""
                        .to_string()
                })?;
                by = Some(parse_by(raw)?);
            }
            "partition" if entry.is_null() => {}
            "partition" => {
                let raw = entry.as_str().ok_or_else(|| {
                    "`provider.sort.partition` must be \"model\" or \"none\"".to_string()
                })?;
                partition = match raw.trim().to_ascii_lowercase().as_str() {
                    "none" => ProviderSortPartition::None,
                    "model" => ProviderSortPartition::Model,
                    _ => {
                        return Err(
                            "`provider.sort.partition` must be \"model\" or \"none\"".to_string()
                        )
                    }
                };
            }
            other => {
                return Err(format!(
                    "`provider.sort.{other}` is not supported (supported: by, partition)"
                ));
            }
        }
    }
    let by = by.ok_or_else(|| "`provider.sort.by` is required in the object form".to_string())?;
    Ok(ProviderSort { by, partition })
}

/// `provider.quantizations` (wave 49 batch B): `null` / `[]`
/// spell unset; malformed shapes are loud; a non-empty list
/// is a loud refusal — no stated quantization data exists in
/// the registry/catalog/config vocabulary to filter by (the
/// stated-data precedent), and the router neither
/// guesses a quantization from a model id nor silently
/// serves any quantization under a filter it cannot judge.
fn parse_quantizations(value: &Value) -> Result<(), String> {
    if value.is_null() {
        return Ok(());
    }
    let Some(array) = value.as_array() else {
        return Err("`provider.quantizations` must be an array of strings".to_string());
    };
    if array.len() > MAX_PREFERENCE_SLUGS {
        return Err(format!(
            "`provider.quantizations` lists more than {MAX_PREFERENCE_SLUGS} entries"
        ));
    }
    for entry in array {
        let Some(raw) = entry.as_str() else {
            return Err("`provider.quantizations` entries must be strings".to_string());
        };
        if raw.trim().is_empty() || raw.len() > MAX_PREFERENCE_SLUG_BYTES {
            return Err(format!(
                "`provider.quantizations` entry `{raw}` is not a quantization name"
            ));
        }
    }
    if array.is_empty() {
        return Ok(());
    }
    Err(
        "`provider.quantizations` is not supported: no stated quantization data \
         exists in the registry/catalog to filter by, and the router does not \
         guess one from a model id; drop `quantizations` (null/[] spell unset)"
            .to_string(),
    )
}

fn parse_slugs(field: &str, value: &Value) -> Result<Vec<String>, String> {
    if value.is_null() {
        // Null spells "unset", like the boolean/sort fields
        // (wave 49 audit).
        return Ok(Vec::new());
    }
    let Some(array) = value.as_array() else {
        return Err(format!("`{field}` must be an array of provider slugs"));
    };
    if array.len() > MAX_PREFERENCE_SLUGS {
        return Err(format!(
            "`{field}` lists more than {MAX_PREFERENCE_SLUGS} providers"
        ));
    }
    let mut slugs: Vec<String> = Vec::new();
    for entry in array {
        let Some(raw) = entry.as_str() else {
            return Err(format!("`{field}` entries must be strings"));
        };
        let slug = raw.trim();
        if slug.is_empty()
            || slug.len() > MAX_PREFERENCE_SLUG_BYTES
            || slug
                .chars()
                .any(|c| c.is_whitespace() || c.is_control() || c == '/')
        {
            return Err(format!(
                "`{field}` entry `{}` is not a provider slug",
                capped_echo(raw)
            ));
        }
        if !slugs.iter().any(|s| s == slug) {
            slugs.push(slug.to_string());
        }
    }
    Ok(slugs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PriceMicros;
    use serde_json::json;

    fn pref(body: Value) -> ProviderPreference {
        ProviderPreference::parse_body_field(&body)
            .unwrap()
            .unwrap()
    }

    #[test]
    fn model_sort_suffix_parse_and_merge() {
        // Wave 66 batch B: `:nitro` / `:floor` are exactly
        // the spelled-out sorts, whole-segment partition.
        assert_eq!(
            ModelSortSuffix::parse("qwen-3-32b:nitro"),
            Some(("qwen-3-32b", ModelSortSuffix::Nitro))
        );
        assert_eq!(
            ModelSortSuffix::parse("auto/fast:floor"),
            Some(("auto/fast", ModelSortSuffix::Floor))
        );
        assert_eq!(
            ModelSortSuffix::parse("combo:NITRO"),
            Some(("combo", ModelSortSuffix::Nitro)),
            "token case-insensitive, base verbatim"
        );
        assert_eq!(
            ModelSortSuffix::parse("prov/vendor/model:nitro"),
            Some(("prov/vendor/model", ModelSortSuffix::Nitro))
        );
        // Not sort suffixes: other deal tokens, version pins,
        // an empty base, no colon at all.
        for plain in ["x:free", "x:0", "x:thinking", ":nitro", "nitro", "x:"] {
            assert_eq!(ModelSortSuffix::parse(plain), None, "{plain}");
        }
        assert_eq!(ModelSortSuffix::Nitro.sort().by, ProviderSortBy::Throughput);
        assert_eq!(ModelSortSuffix::Floor.sort().by, ProviderSortBy::Price);
        assert_eq!(
            ModelSortSuffix::Nitro.sort().partition,
            ProviderSortPartition::None
        );

        // Merge into no preference / a sortless preference:
        // the canonical marker is the spelled-out sort's, so
        // cache identity matches `provider.sort` exactly.
        let merged =
            ProviderPreference::with_model_sort_suffix(None, ModelSortSuffix::Nitro, "combo:nitro")
                .unwrap();
        assert_eq!(
            merged.canonical(),
            pref(json!({"provider": {"sort": "throughput"}})).canonical()
        );
        let merged = ProviderPreference::with_model_sort_suffix(
            Some(pref(json!({"provider": {"only": ["a"]}}))),
            ModelSortSuffix::Floor,
            "combo:floor",
        )
        .unwrap();
        assert_eq!(merged.only, ["a"], "narrowing fields survive the merge");
        assert_eq!(merged.sort, Some(ModelSortSuffix::Floor.sort()));

        // The identical spelled-out sort is redundant, not a
        // conflict; a different key or a model partition is
        // a loud conflict naming both spellings.
        let same = ProviderPreference::with_model_sort_suffix(
            Some(pref(json!({"provider": {"sort": "throughput"}}))),
            ModelSortSuffix::Nitro,
            "combo:nitro",
        )
        .unwrap();
        assert_eq!(same.sort, Some(ModelSortSuffix::Nitro.sort()));
        for (body, suffix, model) in [
            (
                json!({"provider": {"sort": "price"}}),
                ModelSortSuffix::Nitro,
                "combo:nitro",
            ),
            (
                json!({"provider": {"sort": "latency"}}),
                ModelSortSuffix::Floor,
                "combo:floor",
            ),
            (
                json!({"provider": {"sort": {"by": "throughput", "partition": "model"}}}),
                ModelSortSuffix::Nitro,
                "combo:nitro",
            ),
        ] {
            let err = ProviderPreference::with_model_sort_suffix(Some(pref(body)), suffix, model)
                .unwrap_err();
            assert!(err.contains("conflicts"), "{err}");
            assert!(err.contains(model), "{err}");
        }
    }

    #[test]
    fn parse_subset_and_reject_unsupported() {
        let p = pref(
            json!({"provider": {"order": ["b", "a"], "allow_fallbacks": false,
            "max_price": {"prompt": 1}}}),
        );
        assert_eq!(p.order, ["b", "a"]);
        assert_eq!(p.allow_fallbacks, Some(false));
        assert!(ProviderPreference::parse_body_field(&json!({}))
            .unwrap()
            .is_none());
        assert!(ProviderPreference::parse_body_field(
            &json!({"provider": {"max_price": {"prompt": 1}}})
        )
        .unwrap()
        .is_none());
        for bad in [
            json!({"provider": {"quantizations": ["fp8"]}}),
            json!({"provider": {"order": "a"}}),
            json!({"provider": {"only": ["a"], "ignore": ["a"]}}),
            json!({"provider": {"allow_fallbacks": false}}),
            json!({"provider": {"only": ["a/b"]}}),
            json!({"provider": "a"}),
        ] {
            assert!(ProviderPreference::parse_body_field(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn parse_sort_forms_including_measured_throughput() {
        let p = pref(json!({"provider": {"sort": "price"}}));
        assert_eq!(
            p.sort,
            Some(ProviderSort {
                by: ProviderSortBy::Price,
                partition: ProviderSortPartition::None,
            })
        );
        let p = pref(json!({"provider": {"sort": {"by": "latency", "partition": "model"}}}));
        assert_eq!(
            p.sort,
            Some(ProviderSort {
                by: ProviderSortBy::Latency,
                partition: ProviderSortPartition::Model,
            })
        );
        // Object without partition defaults like the string form.
        let p = pref(json!({"provider": {"sort": {"by": "price"}}}));
        assert_eq!(p.sort.unwrap().partition, ProviderSortPartition::None);
        // Throughput sorts by measured decode throughput
        // (wave 63 batch B): both spellings parse.
        let p = pref(json!({"provider": {"sort": "throughput"}}));
        assert_eq!(p.sort.unwrap().by, ProviderSortBy::Throughput);
        let p = pref(json!({"provider": {"sort": {"by": "Throughput", "partition": "model"}}}));
        assert_eq!(p.sort.unwrap().by, ProviderSortBy::Throughput);
        assert_eq!(p.sort.unwrap().partition, ProviderSortPartition::Model);
        for bad in [
            json!({"provider": {"sort": "quality"}}),
            json!({"provider": {"sort": {"partition": "model"}}}),
            json!({"provider": {"sort": {"by": "price", "partition": "provider"}}}),
            json!({"provider": {"sort": {"by": "price", "extra": 1}}}),
            json!({"provider": {"sort": 3}}),
            json!({"provider": {"require_parameters": "yes"}}),
        ] {
            assert!(ProviderPreference::parse_body_field(&bad).is_err(), "{bad}");
        }
        let err = ProviderPreference::parse_body_field(&json!({"provider": {"sort": "quality"}}))
            .unwrap_err();
        assert!(err.contains("throughput"), "{err}");
        let p = pref(json!({"provider": {"require_parameters": true}}));
        assert_eq!(p.require_parameters, Some(true));
        assert!(!p.is_empty());
    }

    #[test]
    fn parse_data_collection_zdr_quantizations() {
        // Wave 49 batch B: deny/zdr:true state the data-policy
        // tightening; allow/zdr:false state none (and never
        // loosen); null spells unset for all three fields.
        let p = pref(json!({"provider": {"data_collection": "deny", "zdr": true}}));
        assert_eq!(p.data_collection, Some(ProviderDataCollection::Deny));
        assert_eq!(p.zdr, Some(true));
        let req = p.data_policy_requirement();
        assert!(req.require_no_training);
        assert_eq!(req.max_retention, Some(Retention::Zero));

        let p = pref(json!({"provider": {"data_collection": " Allow ", "zdr": false}}));
        assert_eq!(p.data_collection, Some(ProviderDataCollection::Allow));
        assert!(p.data_policy_requirement().is_empty());
        assert!(!p.is_empty(), "stated allow/false still ride the marker");

        // deny alone caps no retention; zdr alone states no
        // training rule.
        let deny = pref(json!({"provider": {"data_collection": "deny"}}));
        assert_eq!(deny.data_policy_requirement().max_retention, None);
        let zdr = pref(json!({"provider": {"zdr": true}}));
        assert!(!zdr.data_policy_requirement().require_no_training);

        for body in [
            json!({"provider": {"data_collection": null, "zdr": null,
                                "quantizations": null}}),
            json!({"provider": {"quantizations": []}}),
        ] {
            assert!(
                ProviderPreference::parse_body_field(&body)
                    .unwrap()
                    .is_none(),
                "{body} spells unset"
            );
        }
        for bad in [
            json!({"provider": {"data_collection": "never"}}),
            json!({"provider": {"data_collection": true}}),
            json!({"provider": {"data_collection": ""}}),
            json!({"provider": {"zdr": "yes"}}),
            json!({"provider": {"zdr": 1}}),
            json!({"provider": {"quantizations": "fp8"}}),
            json!({"provider": {"quantizations": [8]}}),
            json!({"provider": {"quantizations": [""]}}),
            json!({"provider": {"quantizations": ["fp8"]}}),
        ] {
            assert!(ProviderPreference::parse_body_field(&bad).is_err(), "{bad}");
        }
        // Non-empty quantizations: loud refusal naming the
        // missing stated data, not
        // a silent any-quantization serve.
        let err = ProviderPreference::parse_body_field(
            &json!({"provider": {"quantizations": ["fp8", "int4"]}}),
        )
        .unwrap_err();
        assert!(err.contains("provider.quantizations"), "{err}");
        assert!(err.contains("no stated quantization data"), "{err}");

        // Canonical marker: deny/zdr ride it, spellings share
        // one identity, different values never do, round-trip.
        let deny = pref(json!({"provider": {"data_collection": "DENY", "zdr": true}}));
        let same = pref(json!({"provider": {"data_collection": "deny", "zdr": true}}));
        assert_eq!(deny.canonical(), same.canonical());
        assert_eq!(
            ProviderPreference::parse_canonical(&deny.canonical()),
            Some(deny.clone())
        );
        let allow = pref(json!({"provider": {"data_collection": "allow", "zdr": true}}));
        assert_ne!(deny.canonical(), allow.canonical());
        let no_zdr = pref(json!({"provider": {"data_collection": "deny", "zdr": false}}));
        assert_ne!(deny.canonical(), no_zdr.canonical());
    }

    #[test]
    fn null_provider_and_null_lists_are_absent() {
        // Wave 49 audit: generated clients spell "unset" as
        // null (the allow_fallbacks/sort/require_parameters
        // discipline, and models:null in wave 48), but
        // `provider: null` and null order/only/ignore lists
        // were loud 400s.
        for body in [
            json!({"provider": null}),
            json!({"provider": {"order": null, "only": null, "ignore": null}}),
            json!({"provider": {"order": null, "sort": "price"}}),
        ] {
            let parsed = ProviderPreference::parse_body_field(&body).unwrap();
            if body["provider"].get("sort").is_some() {
                assert!(parsed.is_some(), "{body}");
            } else {
                assert!(parsed.is_none(), "{body}");
            }
        }
    }

    #[test]
    fn canonical_round_trip() {
        let p = pref(json!({"provider": {"only": ["a"], "ignore": ["x"]}}));
        assert_eq!(ProviderPreference::parse_canonical(&p.canonical()), Some(p));
        // Sort/require_parameters ride the canonical marker (the
        // cache key), and the string/object spellings of one
        // sort share an identity while different sorts do not.
        let string_form = pref(json!({"provider": {"sort": "price"}}));
        let object_form = pref(json!({"provider": {"sort": {"by": "price"}}}));
        assert_eq!(string_form.canonical(), object_form.canonical());
        assert_eq!(
            ProviderPreference::parse_canonical(&string_form.canonical()),
            Some(string_form.clone())
        );
        let latency = pref(json!({"provider": {"sort": "latency"}}));
        assert_ne!(string_form.canonical(), latency.canonical());
        let require = pref(json!({"provider": {"sort": "price", "require_parameters": true}}));
        assert_ne!(string_form.canonical(), require.canonical());
        assert_eq!(
            ProviderPreference::parse_canonical(&require.canonical()),
            Some(require)
        );
    }

    fn priced(model: &str, prompt: u64, completion: u64) -> Candidate {
        Candidate::direct(model).with_price(Some(PriceMicros { prompt, completion }), false)
    }

    fn models(cands: &[Candidate]) -> Vec<&str> {
        cands.iter().map(|c| c.model.as_str()).collect()
    }

    #[test]
    fn sort_price_stated_only_unknown_last() {
        let sort = ProviderSort {
            by: ProviderSortBy::Price,
            partition: ProviderSortPartition::None,
        };
        let cands = vec![
            Candidate::direct("unknown/m"),
            priced("dear/m", 3_000_000, 9_000_000),
            priced("cheap/m", 1_000_000, 2_000_000),
            Candidate::direct("free/m").with_stated_metadata(None, None, Some(true)),
            Candidate::direct("sub/m").with_price(None, true),
            Candidate::direct("unknown2/m"),
        ];
        let sorted = sort_candidates(sort, cands, |_| None);
        // Known-free/subscription state zero marginal price and
        // lead (stable between themselves); stated prices
        // ascend; unknown price is last, never first/free.
        assert_eq!(
            models(&sorted),
            [
                "free/m",
                "sub/m",
                "cheap/m",
                "dear/m",
                "unknown/m",
                "unknown2/m"
            ]
        );
    }

    #[test]
    fn sort_latency_stated_only_unknown_last_and_partition_model() {
        let sort = ProviderSort {
            by: ProviderSortBy::Latency,
            partition: ProviderSortPartition::None,
        };
        let cands = vec![
            Candidate::direct("slow/m").with_stated_latency_p50_ms(Some(900)),
            Candidate::direct("unknown/m"),
            Candidate::direct("fast/m").with_stated_latency_p50_ms(Some(100)),
        ];
        assert_eq!(
            models(&sort_candidates(sort, cands, |_| None)),
            ["fast/m", "slow/m", "unknown/m"]
        );

        // partition=model: sort providers within each upstream
        // model only; model group order (first appearance) is
        // preserved even when another model is cheaper.
        let sort = ProviderSort {
            by: ProviderSortBy::Price,
            partition: ProviderSortPartition::Model,
        };
        let cands = vec![
            priced("a/big", 5_000_000, 5_000_000),
            priced("a/small", 100, 100),
            priced("b/big", 1_000_000, 1_000_000),
        ];
        assert_eq!(
            models(&sort_candidates(sort, cands, |_| None)),
            ["b/big", "a/big", "a/small"]
        );
    }

    #[test]
    fn apply_order_only_ignore_and_no_fallbacks() {
        let items: Vec<String> = ["a/m", "b/m", "c/m", "b/n"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        #[allow(clippy::ptr_arg)]
        fn slug(s: &String) -> &str {
            s.split('/').next().unwrap()
        }
        let p = pref(json!({"provider": {"order": ["c", "b"]}}));
        let (kept, skipped) = p.apply(items.clone(), slug).unwrap();
        assert_eq!(kept, ["c/m", "b/m", "b/n", "a/m"].map(String::from));
        assert!(skipped.is_empty());

        let p = pref(json!({"provider": {"only": ["b"], "ignore": ["zz"]}}));
        let (kept, skipped) = p.apply(items.clone(), slug).unwrap();
        assert_eq!(kept, ["b/m", "b/n"].map(String::from));
        assert_eq!(skipped, ["a/m", "c/m"].map(String::from));

        let p = pref(json!({"provider": {"order": ["c"], "allow_fallbacks": false}}));
        let (kept, _) = p.apply(items.clone(), slug).unwrap();
        assert_eq!(kept, ["c/m"].map(String::from));

        let p = pref(json!({"provider": {"only": ["nope"]}}));
        assert!(p.apply(items.clone(), slug).unwrap_err().contains("nope"));
        let p = pref(json!({"provider": {"ignore": ["a", "b", "c"]}}));
        assert!(p.apply(items, slug).is_err());

        // Already-empty input (an earlier gate emptied the
        // chain) is not the preference excluding everyone:
        // Ok(empty) so count_tokens can estimate locally.
        // An only/order slug still matches nothing and errors.
        let p = pref(json!({"provider": {"data_collection": "deny"}}));
        let (kept, skipped) = p.apply(Vec::<String>::new(), slug).unwrap();
        assert!(kept.is_empty() && skipped.is_empty());
        let p = pref(json!({"provider": {"only": ["a"]}}));
        assert!(p.apply(Vec::<String>::new(), slug).is_err());
    }

    #[test]
    fn parse_preferred_max_latency_and_reject_unjudgeable() {
        // Number = p50 ceiling in seconds; object p50 same.
        let p = pref(json!({"provider": {"preferred_max_latency": 1.5}}));
        assert_eq!(p.preferred_max_latency_p50_ms, Some(1500));
        let q = pref(json!({"provider": {"preferred_max_latency": {"p50": 0.25}}}));
        assert_eq!(q.preferred_max_latency_p50_ms, Some(250));
        // Zero is a stated ceiling (only a stated 0ms meets).
        let z = pref(json!({"provider": {"preferred_max_latency": 0}}));
        assert_eq!(z.preferred_max_latency_p50_ms, Some(0));
        // Null / {} / p50:null spell unset, both fields.
        for body in [
            json!({"provider": {"preferred_max_latency": null}}),
            json!({"provider": {"preferred_max_latency": {}}}),
            json!({"provider": {"preferred_max_latency": {"p50": null}}}),
            // Wave 62 audit: a `null` p75/p90/p99 states no
            // cutoff (the throughput spelling), beside a
            // stated p50 or alone — only a stated percentile
            // beyond p50 refuses.
            json!({"provider": {"preferred_max_latency": {"p75": null}}}),
            json!({"provider": {"preferred_max_latency": {"p90": null}}}),
            json!({"provider": {"preferred_max_latency": {"p99": null}}}),
            json!({"provider": {"preferred_min_throughput": null}}),
            json!({"provider": {"preferred_min_throughput": {}}}),
            json!({"provider": {"preferred_min_throughput": {"p90": null}}}),
        ] {
            assert!(
                ProviderPreference::parse_body_field(&body)
                    .unwrap()
                    .is_none(),
                "{body} spells unset"
            );
        }
        for bad in [
            json!({"provider": {"preferred_max_latency": -1}}),
            json!({"provider": {"preferred_max_latency": "fast"}}),
            json!({"provider": {"preferred_max_latency": true}}),
            json!({"provider": {"preferred_max_latency": 1000001}}),
            json!({"provider": {"preferred_max_latency": {"p50": -0.5}}}),
            json!({"provider": {"preferred_max_latency": {"p50": "1"}}}),
            json!({"provider": {"preferred_max_latency": {"p95": 1}}}),
            json!({"provider": {"preferred_min_throughput": "fast"}}),
            json!({"provider": {"preferred_min_throughput": {"p95": 10}}}),
            json!({"provider": {"preferred_min_throughput": -5}}),
        ] {
            assert!(ProviderPreference::parse_body_field(&bad).is_err(), "{bad}");
        }
        // Stated p75/p90/p99 cutoffs on either field: loud
        // refusals naming the missing percentile data, never
        // silently ignored (quantizations precedent).
        // A null percentile beside a stated p50 leaves the
        // p50 ceiling standing.
        let p = pref(json!({"provider": {"preferred_max_latency":
            {"p50": 0.5, "p75": null, "p90": null, "p99": null}}}));
        assert_eq!(p.preferred_max_latency_p50_ms, Some(500));
        for body in [
            json!({"provider": {"preferred_max_latency": {"p75": 2}}}),
            json!({"provider": {"preferred_max_latency": {"p90": 3}}}),
            json!({"provider": {"preferred_max_latency": {"p50": 1, "p99": 2}}}),
        ] {
            let err = ProviderPreference::parse_body_field(&body).unwrap_err();
            assert!(err.contains("only"), "{err}");
            assert!(err.contains("p50"), "{err}");
        }
        for body in [
            json!({"provider": {"preferred_min_throughput": {"p75": 50}}}),
            json!({"provider": {"preferred_min_throughput": {"p50": 100, "p90": 50}}}),
            json!({"provider": {"preferred_min_throughput": {"p99": 10}}}),
        ] {
            let err = ProviderPreference::parse_body_field(&body).unwrap_err();
            assert!(err.contains("only"), "{err}");
            assert!(err.contains("throughput"), "{err}");
        }
        // Throughput floor: number/object p50 spellings parse
        // to milli-tokens/sec and share one canonical identity;
        // a different floor never does; round-trip exact.
        let number = pref(json!({"provider": {"preferred_min_throughput": 42.5}}));
        let object = pref(json!({"provider": {"preferred_min_throughput": {"p50": 42.5}}}));
        assert_eq!(number.preferred_min_throughput_p50_tps_milli, Some(42_500));
        assert_eq!(number.canonical(), object.canonical());
        assert_eq!(
            ProviderPreference::parse_canonical(&number.canonical()),
            Some(number.clone())
        );
        let other = pref(json!({"provider": {"preferred_min_throughput": 42.501}}));
        assert_ne!(number.canonical(), other.canonical());
        let zero = pref(json!({"provider": {"preferred_min_throughput": 0}}));
        assert_eq!(zero.preferred_min_throughput_p50_tps_milli, Some(0));
        // Canonical marker: number/object spellings share one
        // identity, different ceilings never do, round-trip
        // exact at millisecond precision (incl. values whose
        // seconds form is not binary-exact).
        let number = pref(json!({"provider": {"preferred_max_latency": 2.007}}));
        let object = pref(json!({"provider": {"preferred_max_latency": {"p50": 2.007}}}));
        assert_eq!(number.preferred_max_latency_p50_ms, Some(2007));
        assert_eq!(number.canonical(), object.canonical());
        assert_eq!(
            ProviderPreference::parse_canonical(&number.canonical()),
            Some(number.clone())
        );
        let other = pref(json!({"provider": {"preferred_max_latency": 2.008}}));
        assert_ne!(number.canonical(), other.canonical());
    }

    #[test]
    fn preferred_max_latency_tiers_meets_unknown_misses() {
        let cands = vec![
            Candidate::direct("miss/m").with_stated_latency_p50_ms(Some(900)),
            Candidate::direct("unknown/m"),
            Candidate::direct("meet/m").with_stated_latency_p50_ms(Some(500)),
            Candidate::direct("edge/m").with_stated_latency_p50_ms(Some(501)),
            Candidate::direct("meet2/m").with_stated_latency_p50_ms(Some(100)),
            Candidate::direct("unknown2/m"),
        ];
        // Ceiling inclusive; unknown between meets and misses
        // (neither claimed); stable within tiers; nobody
        // excluded.
        let ordered = apply_preferred_max_latency(500, cands);
        assert_eq!(
            models(&ordered),
            [
                "meet/m",
                "meet2/m",
                "unknown/m",
                "unknown2/m",
                "miss/m",
                "edge/m"
            ]
        );
        // All-unknown and empty chains keep their order.
        let cands = vec![Candidate::direct("a/m"), Candidate::direct("b/m")];
        assert_eq!(
            models(&apply_preferred_max_latency(1, cands)),
            ["a/m", "b/m"]
        );
        assert!(apply_preferred_max_latency(1, Vec::new()).is_empty());
    }

    fn measured_stats(
        success_rate: f64,
        samples: u64,
        throughput_milli: Option<u64>,
        throughput_samples: u64,
    ) -> MeasuredStats {
        MeasuredStats {
            success_rate,
            latency_p50_ms: None,
            samples,
            success_samples: samples,
            ttft_p50_ms: None,
            ttft_samples: 0,
            throughput_p50_tps_milli: throughput_milli,
            throughput_samples,
        }
    }

    #[test]
    fn sort_throughput_measured_descending_unknown_last_known_bad_demoted() {
        let stats = |model: &str| match model {
            "slow/m" => Some(measured_stats(1.0, 10, Some(20_000), 10)),
            "fast/m" => Some(measured_stats(1.0, 10, Some(80_000), 10)),
            // Below the 5-sample floor: anecdote, ranks unknown
            // however fast the one sample was.
            "anecdote/m" => Some(measured_stats(1.0, 4, Some(500_000), 4)),
            // Known-bad: fastest figure, demoted behind unknown.
            "flaky/m" => Some(measured_stats(0.2, 10, Some(900_000), 10)),
            _ => None,
        };
        let sort = ProviderSort {
            by: ProviderSortBy::Throughput,
            partition: ProviderSortPartition::None,
        };
        let cands = vec![
            Candidate::direct("unknown/m"),
            Candidate::direct("slow/m"),
            Candidate::direct("flaky/m"),
            Candidate::direct("anecdote/m"),
            Candidate::direct("fast/m"),
            Candidate::direct("unknown2/m"),
        ];
        assert_eq!(
            models(&sort_candidates(sort, cands, stats)),
            [
                "fast/m",
                "slow/m",
                "unknown/m",
                "anecdote/m",
                "unknown2/m",
                "flaky/m"
            ]
        );
        // No measurements at all: inert, chain order stands.
        let cands = vec![Candidate::direct("a/m"), Candidate::direct("b/m")];
        assert_eq!(
            models(&sort_candidates(sort, cands, |_| None)),
            ["a/m", "b/m"]
        );
    }

    #[test]
    fn preferred_min_throughput_tiers_meets_unknown_misses_known_bad() {
        let stats = |model: &str| match model {
            "meet/m" => Some(measured_stats(1.0, 10, Some(50_000), 10)),
            "edge/m" => Some(measured_stats(1.0, 10, Some(49_999), 10)),
            "meet2/m" => Some(measured_stats(1.0, 10, Some(120_000), 10)),
            "anecdote/m" => Some(measured_stats(1.0, 10, Some(500_000), 3)),
            "flaky/m" => Some(measured_stats(0.1, 10, Some(900_000), 10)),
            _ => None,
        };
        let cands = vec![
            Candidate::direct("edge/m"),
            Candidate::direct("unknown/m"),
            Candidate::direct("meet/m"),
            Candidate::direct("flaky/m"),
            Candidate::direct("anecdote/m"),
            Candidate::direct("meet2/m"),
        ];
        // Floor inclusive; unknown/below-floor between meets
        // and misses; known-bad last; nobody excluded; stable
        // within tiers (meet before meet2: tiering, not sort).
        let ordered = apply_preferred_min_throughput(50_000, cands, stats);
        assert_eq!(
            models(&ordered),
            [
                "meet/m",
                "meet2/m",
                "unknown/m",
                "anecdote/m",
                "edge/m",
                "flaky/m"
            ]
        );
        assert!(apply_preferred_min_throughput(1, Vec::new(), stats).is_empty());
    }

    #[test]
    fn unknown_key_and_slug_entry_echoes_are_capped() {
        // Wave 77 batch B: an unknown `provider.<key>` and
        // a malformed slug entry were echoed whole into
        // the error, so a giant client string minted a
        // giant error body.
        let long_key = "k".repeat(500);
        let mut body = json!({"provider": {}});
        body["provider"][&long_key] = json!(1);
        let err = ProviderPreference::parse_body_field(&body).unwrap_err();
        assert!(err.contains("provider."), "{err}");
        assert!(err.contains('…'), "ellipsis marker: {err}");
        assert!(
            err.chars().count() < 400,
            "bounded: {} chars",
            err.chars().count()
        );

        let long_slug = "s".repeat(500);
        let err = ProviderPreference::parse_body_field(&json!({"provider": {"only": [long_slug]}}))
            .unwrap_err();
        assert!(err.contains("provider.only"), "{err}");
        assert!(err.contains('…'), "ellipsis marker: {err}");
        assert!(
            err.chars().count() < 300,
            "bounded: {} chars",
            err.chars().count()
        );
    }
}
