//! The unit the routing core operates on.

use std::sync::Arc;

use crate::{Capability, ComboStrategy, DataPolicy, PersistedRate, PriceMicros, StatedOffer};

/// One place a request could be sent, with enough context to fail over.
///
/// The candidate list is materialised *before* execution: failover is then a
/// plain loop over an already-decided list, so the hot path carries no policy
/// lookups.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// `provider/model` — fully qualified, after alias resolution.
    pub model: String,
    /// The combo this candidate came from, if any. Used for round-robin state
    /// and for logging which chain produced a response.
    pub combo: Option<String>,
    /// Position in the originating list (0-based). Lets a response say
    /// "served on attempt 3 of 5" without re-deriving the chain.
    pub index: usize,
    pub strategy: ComboStrategy,
    /// Stated tool support of the concrete model, copied from its
    /// declaration at resolve time. `None` = unknown; the capability
    /// filter skips only `Some(false)`, never an unknown.
    pub supports_tools: Option<bool>,
    /// Stated vision (image input) support; same tri-state discipline
    /// as [`Self::supports_tools`].
    pub supports_vision: Option<bool>,
    /// Stated free/paid state of the concrete model (effective value:
    /// a known price wins over a free flag). `Some(true)` is the only
    /// value the daily-budget gate treats as free; unknown is not free.
    pub free: Option<bool>,
    /// Stated capabilities of the concrete model, copied from
    /// its declaration at resolve time. Positive evidence only:
    /// a side endpoint may land only on a candidate carrying
    /// the matching variant; absence is unknown and never
    /// treated as capable there (the inverse of the tools
    /// filter, where absence must not block chat).
    pub capabilities: Vec<Capability>,
    /// Operator-declared data policy of the serving provider,
    /// copied from the provider declaration at resolve time
    /// (not from the model spec: the endpoint's policy is what
    /// governs, and a passthrough model carries its provider's
    /// declaration). `None` = unknown — never inferred — and
    /// ineligible under any data-policy requirement.
    pub data_policy: Option<Arc<DataPolicy>>,
    /// Stated per-million-token price of the concrete model,
    /// copied from its declaration at resolve time. `None` =
    /// price unknown, never "free": under a price ceiling an
    /// unknown-price candidate is ineligible unless it is
    /// known-free or subscription (see [`crate::PriceCeiling`]).
    pub price_micros: Option<PriceMicros>,
    /// The explicitly persisted operator rate for this
    /// concrete model, copied at resolve time from the
    /// registry's persisted-rate snapshot (the server pushes
    /// the storage owner's rates there; frontier estimates
    /// never enter it). The price-ceiling gate judges
    /// [`crate::judged_price`] of declared + persisted, so a
    /// persisted-only price is known and a nonzero persisted
    /// rate judges even a known-free/subscription candidate.
    /// `None` = no persisted rate. Boxed: the rate carries
    /// token, cache, and unit sides, and candidates are
    /// materialised per request in chains.
    pub persisted_rate: Option<Box<PersistedRate>>,
    /// The serving provider is operator-declared
    /// `billing = "subscription"` (flat, already paid), copied
    /// at resolve time. Its marginal per-request cost is
    /// zero, so it passes any price ceiling whatever its
    /// stated list price says. Never inferred.
    pub subscription: bool,
    /// Stated context window in tokens of the concrete model,
    /// copied from its declaration at resolve time. `None` =
    /// unknown, never inferred from the id: the context filter
    /// demotes only a stated window too small for the estimated
    /// request, never an unknown.
    pub context_length: Option<u32>,
    /// Catalog-stated median latency in milliseconds, copied
    /// from the declaration at resolve time. `None` = not
    /// stated, never inferred and never merged with measured
    /// aggregates: `provider.sort: "latency"` orders stated
    /// figures only and places an unstated candidate last.
    pub stated_latency_p50_ms: Option<u64>,
    /// Stated reasoning-effort levels the concrete model
    /// accepts (see [`crate::ModelSpec::effort_levels`]),
    /// copied at resolve time. `None` = unknown (effort passes
    /// through untouched); `Some(vec![])` = accepts none.
    /// `provider.require_parameters` excludes a candidate
    /// whose stated subset does not contain the requested
    /// effort instead of coercing/stripping it.
    pub effort_levels: Option<Vec<String>>,
    /// The serving provider is single-account: no key pool
    /// (catalog/keyless or otherwise credential-less) or a
    /// one-key pool, copied at resolve time (wave 89 batch
    /// B; one-key pools joined in wave 90 batch A).
    /// Provider-scope quota/402 cooling is gated to these
    /// candidates: a multi-key pooled provider rotates
    /// keys/accounts inside one attempt, so one key's quota
    /// verdict must not cool the whole provider, while a
    /// single-account provider has exactly one account
    /// state and its siblings share a dead allowance.
    /// `false` is the safe default for candidates built
    /// without resolve knowledge (unknown = pooled =
    /// model scope only).
    pub provider_pool_less: bool,
    /// The serving provider's live key pool is empty
    /// (keyless or static-auth single attempt), copied at
    /// resolve time (wave 92 batch A). Distinct from
    /// [`Self::provider_pool_less`] (which also covers a
    /// one-key pool): a generic 401/403 from an empty pool
    /// has no key to retire, so the driver cools the model
    /// instead of re-burning an attempt every request. A
    /// one-key pool retires its key in the transport and
    /// needs no model cooldown. `false` is the safe
    /// default for candidates built without resolve
    /// knowledge (unknown = pooled).
    pub provider_pool_empty: bool,
    /// This candidate came from a generated free-only
    /// chain (`server.auto_free_only` auto chains, or the
    /// catalog `daily-free` chain under free-only), copied
    /// at resolve time (wave 92 batch A). Execution
    /// re-validates the current provider generation is
    /// still unmetered (known-free or subscription, no
    /// nonzero persisted rate) before contact, exactly as
    /// the daily-budget gate's `require_free` does for
    /// over-budget requests: a provider generation swap
    /// between resolution and execution must not bill a
    /// chain the operator restricted to free members.
    /// Operator combos and direct models never carry it.
    pub require_unmetered: bool,
    /// Stated offer of the concrete model (wave 94 batch
    /// E), copied at resolve time. A one-time credit
    /// candidate is never known-free / unmetered /
    /// budget-exempt, whatever free flag or zero price
    /// sits beside the grant; normal direct/combo/auto
    /// routing with the operator's key is untouched.
    /// Boxed like `persisted_rate`: candidates are
    /// materialised per request in chains.
    pub stated_offer: Option<Box<StatedOffer>>,
    /// Canonical health provider id when this provider is
    /// an exact twin of another registration (wave 97
    /// batch A): same endpoint, presentation, and keys
    /// (or the same keyless endpoint) under a second id
    /// is the same upstream account, so health cooling,
    /// circuit, and provider-scope verdicts key on the
    /// canonical (smallest) twin id instead of the raw
    /// id a twin could evade them through. `None` = the
    /// candidate's own provider id is its health
    /// identity (the common case, and every candidate
    /// built without resolve knowledge). Identity is
    /// exact/stated only, never guessed from names.
    pub health_provider: Option<String>,
}

impl Candidate {
    pub fn direct(model: &str) -> Self {
        Self {
            model: model.to_string(),
            combo: None,
            index: 0,
            strategy: ComboStrategy::Fallback,
            supports_tools: None,
            supports_vision: None,
            free: None,
            capabilities: Vec::new(),
            data_policy: None,
            price_micros: None,
            persisted_rate: None,
            subscription: false,
            context_length: None,
            stated_latency_p50_ms: None,
            effort_levels: None,
            provider_pool_less: false,
            provider_pool_empty: false,
            require_unmetered: false,
            stated_offer: None,
            health_provider: None,
        }
    }

    pub fn combo(name: &str, model: &str) -> Self {
        Self {
            model: model.to_string(),
            combo: Some(name.to_string()),
            index: 0,
            strategy: ComboStrategy::Fallback,
            supports_tools: None,
            supports_vision: None,
            free: None,
            capabilities: Vec::new(),
            data_policy: None,
            price_micros: None,
            persisted_rate: None,
            subscription: false,
            context_length: None,
            stated_latency_p50_ms: None,
            effort_levels: None,
            provider_pool_less: false,
            provider_pool_empty: false,
            require_unmetered: false,
            stated_offer: None,
            health_provider: None,
        }
    }

    /// Attach the concrete model's stated metadata, as declared.
    /// Resolve-time population is what lets the routing core filter on
    /// capability and budget without naming a provider or a catalog.
    pub fn with_stated_metadata(
        mut self,
        supports_tools: Option<bool>,
        supports_vision: Option<bool>,
        free: Option<bool>,
    ) -> Self {
        self.supports_tools = supports_tools;
        self.supports_vision = supports_vision;
        // A nonzero persisted operator rate meter-bills even
        // a stated-free model (wave 42 audit): it is not free
        // for the budget gate / free-only chains.
        self.free = if free == Some(true)
            && self
                .persisted_rate
                .as_deref()
                .is_some_and(|rate| rate.is_nonzero())
        {
            Some(false)
        } else {
            free
        };
        self
    }

    /// Attach the concrete model's stated capabilities.
    pub fn with_capabilities(mut self, capabilities: Vec<Capability>) -> Self {
        self.capabilities = capabilities;
        self
    }

    /// Attach the serving provider's declared data policy.
    pub fn with_data_policy(mut self, data_policy: Option<Arc<DataPolicy>>) -> Self {
        self.data_policy = data_policy;
        self
    }

    /// Attach the concrete model's stated price and the
    /// serving provider's subscription declaration, for the
    /// price-ceiling gate.
    pub fn with_price(mut self, price_micros: Option<PriceMicros>, subscription: bool) -> Self {
        self.price_micros = price_micros;
        self.subscription = subscription;
        self
    }

    /// Attach the concrete model's persisted operator rate,
    /// for the price-ceiling gate (see
    /// [`Candidate::persisted_rate`]).
    pub fn with_persisted_rate(mut self, persisted_rate: Option<PersistedRate>) -> Self {
        if self.free == Some(true) && persisted_rate.is_some_and(|rate| rate.is_nonzero()) {
            self.free = Some(false);
        }
        self.persisted_rate = persisted_rate.map(Box::new);
        self
    }

    /// The persisted operator rate by value, when stated
    /// (the field is boxed; see its doc).
    pub fn persisted_rate(&self) -> Option<PersistedRate> {
        self.persisted_rate.as_deref().copied()
    }

    /// Attach the concrete model's stated context window, for
    /// the context-eligibility demotion.
    pub fn with_context_length(mut self, context_length: Option<u32>) -> Self {
        self.context_length = context_length;
        self
    }

    /// Attach the concrete model's catalog-stated median
    /// latency, for `provider.sort: "latency"`.
    pub fn with_stated_latency_p50_ms(mut self, stated_latency_p50_ms: Option<u64>) -> Self {
        self.stated_latency_p50_ms = stated_latency_p50_ms;
        self
    }

    /// Attach the concrete model's stated reasoning-effort
    /// levels, for `provider.require_parameters`.
    pub fn with_effort_levels(mut self, effort_levels: Option<Vec<String>>) -> Self {
        self.effort_levels = effort_levels;
        self
    }

    /// Attach whether the serving provider is
    /// single-account (see [`Candidate::provider_pool_less`]).
    pub fn with_provider_pool_less(mut self, pool_less: bool) -> Self {
        self.provider_pool_less = pool_less;
        self
    }

    /// Attach whether the serving provider's live key
    /// pool is empty (see [`Candidate::provider_pool_empty`]).
    pub fn with_provider_pool_empty(mut self, pool_empty: bool) -> Self {
        self.provider_pool_empty = pool_empty;
        self
    }

    /// Attach the generated free-only chain requirement
    /// (see [`Candidate::require_unmetered`]).
    pub fn with_require_unmetered(mut self, require_unmetered: bool) -> Self {
        self.require_unmetered = require_unmetered;
        self
    }

    /// Attach the concrete model's stated offer. A
    /// one-time credit offer demotes `free` to known-paid
    /// here as well as in `ModelSpec::effective_free`, so
    /// a candidate built from raw parts cannot read
    /// budget-exempt beside a finite grant. An
    /// unrecognized offer (wave 95 batch C) demotes a
    /// known-free claim to unknown, never known-free.
    pub fn with_stated_offer(mut self, stated_offer: Option<StatedOffer>) -> Self {
        match stated_offer.as_ref().map(|offer| offer.kind) {
            Some(crate::StatedOfferKind::OneTimeCredit) => self.free = Some(false),
            Some(crate::StatedOfferKind::Unknown) if self.free == Some(true) => {
                self.free = None;
            }
            _ => {}
        }
        self.stated_offer = stated_offer.map(Box::new);
        self
    }

    /// True when this candidate rides a finite one-time
    /// credit grant.
    pub fn is_one_time_credit(&self) -> bool {
        self.stated_offer
            .as_deref()
            .is_some_and(StatedOffer::is_one_time_credit)
    }

    /// True when the stated offer blocks every known-free
    /// / unmetered reading (one-time credit or
    /// unrecognized vocabulary).
    pub fn offer_blocks_known_free(&self) -> bool {
        self.stated_offer
            .as_deref()
            .is_some_and(StatedOffer::blocks_known_free)
    }

    /// The persisted rate ceiling/budget judges may use:
    /// an all-zero persisted rate beside a one-time credit
    /// grant (or unrecognized offer vocabulary) states
    /// the grant window, not recurring free, so it reads
    /// as no stated rate. A nonzero rate (the post-grant
    /// price) judges normally.
    pub fn persisted_rate_for_ceiling(&self) -> Option<PersistedRate> {
        self.persisted_rate()
            .filter(|rate| !(self.offer_blocks_known_free() && !rate.is_nonzero()))
    }

    /// Attach the canonical health provider id for an
    /// exact-twin registration (see
    /// [`Candidate::health_provider`]).
    pub fn with_health_provider(mut self, health_provider: Option<String>) -> Self {
        self.health_provider = health_provider;
        self
    }

    /// The health-tracker key for this candidate:
    /// `model` itself, or the canonical twin provider
    /// id over the same model suffix for an exact twin.
    pub fn health_key(&self) -> std::borrow::Cow<'_, str> {
        match &self.health_provider {
            Some(provider) => {
                let suffix = self
                    .model
                    .split_once('/')
                    .map_or(self.model.as_str(), |(_, rest)| rest);
                std::borrow::Cow::Owned(format!("{provider}/{suffix}"))
            }
            None => std::borrow::Cow::Borrowed(&self.model),
        }
    }

    /// The provider id health verdicts key on: the
    /// canonical twin id when stated, else the model's
    /// own provider segment.
    pub fn health_provider_id(&self) -> &str {
        self.health_provider.as_deref().unwrap_or_else(|| {
            self.model
                .split_once('/')
                .map_or(self.model.as_str(), |(provider, _)| provider)
        })
    }

    pub fn with_index(mut self, index: usize) -> Self {
        self.index = index;
        self
    }

    /// Attach the originating combo's selection strategy
    /// (fallback for direct candidates and generated chains).
    pub fn with_strategy(mut self, strategy: ComboStrategy) -> Self {
        self.strategy = strategy;
        self
    }

    /// True when this candidate is not the first in its chain.
    pub fn is_fallback(&self) -> bool {
        self.index > 0
    }
}

impl std::fmt::Display for Candidate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.combo {
            Some(name) => write!(f, "{} ({}#{})", self.model, name, self.index),
            None => write!(f, "{}", self.model),
        }
    }
}

/// The outcome of resolving a model string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution {
    /// A single model, addressed directly.
    Single(Candidate),
    /// A combo expanded into an ordered candidate list.
    Chain(Vec<Candidate>),
}

impl Resolution {
    pub fn into_candidates(self) -> Vec<Candidate> {
        match self {
            Resolution::Single(c) => vec![c],
            Resolution::Chain(mut cs) => {
                for (i, c) in cs.iter_mut().enumerate() {
                    c.index = i;
                }
                cs
            }
        }
    }

    pub fn len(&self) -> usize {
        match self {
            Resolution::Single(_) => 1,
            Resolution::Chain(c) => c.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        matches!(self, Resolution::Chain(c) if c.is_empty())
    }
}
