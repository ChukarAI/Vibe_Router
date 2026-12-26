//! Resolution vocabulary: turning a client's `model` string into work.
//!
//! The registry is a trait so `vibe-router-routing` never imports `vibe-router-providers` or
//! config; the server wires concrete implementations in at startup.

use std::sync::Arc;

use crate::{
    Candidate, Capability, DataPolicy, PriceMicros, QualityTier, Resolution, RouterError,
    StatedOffer, UnitPriceMicros, WireFormat,
};

/// Measured serving quality for one `provider/model`, aggregated from
/// recorded usage over a trailing window. Fed to the registry by the
/// server so auto-combo member ordering can prefer members that have
/// actually been succeeding; absent entries mean "no samples", never
/// "bad".
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MeasuredStats {
    /// Fraction of sampled requests that succeeded, 0.0..=1.0.
    pub success_rate: f64,
    /// Median observed latency in milliseconds, when sampled.
    pub latency_p50_ms: Option<u64>,
    /// Number of sampled requests behind the figures above.
    pub samples: u64,
    /// Sampled requests that succeeded (2xx). The latency figure is
    /// computed over successes only, so latency evidence floors
    /// count this, not `samples`: four failures plus one fast
    /// success is one latency sample, not five.
    pub success_samples: u64,
    /// Median measured time to first content-bearing streamed
    /// chunk (wave 63 batch B), milliseconds from the serving
    /// attempt's dispatch. `None` = no TTFT samples in the
    /// window, never zero and never the total latency dressed
    /// as TTFT: non-streaming serves, cache hits, and attempts
    /// that never produced content contribute no sample.
    pub ttft_p50_ms: Option<u64>,
    /// Streamed rows behind `ttft_p50_ms` (a client disconnect
    /// after the first token still counts: the TTFT was real).
    pub ttft_samples: u64,
    /// Median measured decode throughput in milli-tokens per
    /// second (tokens/sec x 1000, exact integer), over streamed
    /// rows with *reported* completion tokens whose decode
    /// window (`latency - ttft`) and token count clear the
    /// honesty floors in storage. `None` = no qualifying
    /// sample, never zero.
    pub throughput_p50_tps_milli: Option<u64>,
    /// Rows behind `throughput_p50_tps_milli`.
    pub throughput_samples: u64,
}

/// One model as advertised by `GET /v1/models`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelInfo {
    /// The id a client should send (`provider/model`, or a combo name).
    pub id: String,
    /// Which provider serves it (for `owned_by`).
    pub owned_by: String,
    /// Human-readable display name when a source stated one
    /// (`ModelSpec::name`); `None` = unstated, never derived
    /// from the id. Combos/aliases carry none of their own
    /// (alias metadata is copied from the target at the HTTP
    /// layer).
    pub name: Option<String>,
    /// Reasoning-effort capability of a concrete model, when known
    /// (see [`crate::ModelSpec::effort_levels`]). `None` for combos,
    /// aliases, and models whose capability is unknown.
    pub effort_levels: Option<Vec<String>>,
    /// Ordered member ids when this entry is a combo; `None` otherwise.
    pub models: Option<Vec<String>>,
    /// Advertised context window in tokens. For a combo this is the
    /// minimum over members, present only when every member is known:
    /// failover may land on any member, so a larger member's window would
    /// overstate what the combo can guarantee.
    pub context_length: Option<u32>,
    /// Advertised maximum output tokens. Combo semantics mirror
    /// `context_length`: minimum over members, all members known.
    pub max_output: Option<u32>,
    /// Tool support when stated. For a combo: `Some(true)` only when all
    /// members support tools, `Some(false)` when any member is known not
    /// to (the combo cannot guarantee a tool-capable landing), otherwise
    /// `None`.
    pub supports_tools: Option<bool>,
    /// Vision (image input) support when stated. Combo semantics mirror
    /// `supports_tools`.
    pub supports_vision: Option<bool>,
    /// Free/paid state when stated or priced. For a combo: `Some(true)`
    /// only when every member is known-free, `Some(false)` when any
    /// member is known-paid, otherwise `None`.
    pub free: Option<bool>,
    /// Stated per-million-token price. For a combo this is present only
    /// when every member has the identical known price; differing member
    /// prices have no honest single value.
    pub price_micros: Option<PriceMicros>,
    /// Stated per-unit side-operation price (wave 86
    /// batch B), from a persisted operator rate only.
    /// For a combo present only when every member states
    /// the identical unit price, like `price_micros`; a
    /// combo with any unit-priced member but no single
    /// honest unit price advertises no token price
    /// either, so a token-price filter never judges it
    /// on the token sides alone.
    pub unit_price_micros: Option<UnitPriceMicros>,
    /// Stated quality tier. For a combo: the weakest member tier,
    /// present only when every member's tier is known — failover may
    /// land on any member, so the combo guarantees no more.
    pub tier: Option<QualityTier>,
    /// Stated quality score in thousandths (0..=1000). Combo semantics
    /// mirror `tier`: minimum over members, all members known.
    pub quality_score_milli: Option<u32>,
    /// Source that stated the tier/score. `None` for combos (members
    /// may cite different sources) and when unstated.
    pub quality_source: Option<String>,
    /// Catalog-stated median latency in milliseconds. Advertised on
    /// `GET /v1/models` only when the router has no measured samples
    /// for the entry; measured aggregates always win. For a combo:
    /// the slowest member, present only when every member is known
    /// — failover may land on any member, so the combo can only
    /// guarantee the worst member's latency.
    pub stated_latency_p50_ms: Option<u64>,
    /// Catalog-stated success fraction in thousandths (0..=1000).
    /// Combo semantics: minimum over members, all members known.
    pub stated_success_rate_milli: Option<u32>,
    /// Samples behind the stated figures. Combo semantics: minimum
    /// over members, all members known (the weakest evidence base
    /// is what the combo can claim).
    pub stated_samples: Option<u64>,
    /// Stated capabilities (positive evidence only; empty =
    /// none stated, never "none supported"). For a combo: the
    /// intersection over members — a capability every member
    /// states, since failover may land on any of them; a
    /// member with nothing stated empties the intersection.
    pub capabilities: Vec<Capability>,
    /// Operator-declared data policy of the serving provider
    /// (see [`DataPolicy`]: declared, not verified; `None` =
    /// unknown). For a combo: the guarantee aggregation over
    /// members ([`crate::combo_data_policy`]) — present only
    /// when every member's provider declares one.
    pub data_policy: Option<Arc<DataPolicy>>,
    /// The serving provider is operator-declared
    /// `billing = "subscription"` (flat, already paid; never
    /// inferred). For a combo: `true` only when every member
    /// is subscription — the guarantee aggregation the
    /// price-ceiling check needs (a combo passes a ceiling
    /// as unmetered only when every landing is unmetered).
    pub subscription: bool,
    /// Stated offer (wave 94 batch E): one-time credit /
    /// free tier / card-or-deposit / unknown vocabulary,
    /// when a catalog source stated one. For a combo:
    /// worst-case aggregation (wave 95 batch C) — any
    /// one-time member makes the combo one-time credit,
    /// and the grant/note survive only when identical on
    /// every member. A one-time credit entry never
    /// advertises `free: true`; an unknown-offer entry
    /// advertises unknown free state.
    pub stated_offer: Option<StatedOffer>,
}

impl ModelInfo {
    /// An entry with no advertised metadata beyond identity. Every
    /// optional field starts unknown (`None`) and is filled only from a
    /// stated source.
    pub fn unknown(id: impl Into<String>, owned_by: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            owned_by: owned_by.into(),
            name: None,
            effort_levels: None,
            models: None,
            context_length: None,
            max_output: None,
            supports_tools: None,
            supports_vision: None,
            free: None,
            price_micros: None,
            unit_price_micros: None,
            tier: None,
            quality_score_milli: None,
            quality_source: None,
            stated_latency_p50_ms: None,
            stated_success_rate_milli: None,
            stated_samples: None,
            capabilities: Vec::new(),
            data_policy: None,
            subscription: false,
            stated_offer: None,
        }
    }
}

/// Resolves client model strings to ordered candidate chains.
pub trait ModelRegistry: Send + Sync {
    /// Resolve `model` to a chain: combo names expand to their candidates,
    /// `provider/model` strings to a single candidate. Unknown ids return
    /// [`RouterError::ModelNotFound`].
    fn resolve(&self, model: &str) -> Result<Resolution, RouterError>;

    /// All addressable models (every concrete `provider/model` plus every
    /// combo name), for `GET /v1/models`.
    fn list(&self) -> Vec<ModelInfo>;

    /// Measured serving stats for one `provider/model`, when the
    /// registry has been fed any. `None` means "no samples", never
    /// "bad" — latency ordering treats it as unmeasured and leaves
    /// the candidate's relative position alone.
    fn measured_stats(&self, _model: &str) -> Option<MeasuredStats> {
        None
    }

    /// The provider id serving a candidate, parsed from `provider/model`.
    /// The wire format of the provider serving `candidate`,
    /// when the registry knows it. `None` = unknown (the
    /// count_tokens path then estimates locally rather than
    /// guessing a dialect to forward to).
    fn candidate_format(&self, _candidate: &Candidate) -> Option<WireFormat> {
        None
    }

    /// Whether the candidate's provider credential can
    /// serve right now (wave 90 batch B): a healthy
    /// resolvable key, or keyless auth with resolvable
    /// static headers. `false` = known-dead credential
    /// (whole pool cooling, secret unresolvable,
    /// credential-required empty pool) — the count_tokens
    /// walk skips such a candidate instead of forwarding
    /// to a route that cannot serve. Default `true`:
    /// registries without credential state state nothing.
    /// May read secret files; callers walking a chain
    /// cache per provider.
    fn credential_servable(&self, _candidate: &Candidate) -> bool {
        true
    }

    /// Non-parking [`Self::credential_servable`] (wave
    /// 101 batch B): never waits on secret-file IO. A
    /// cold file verdict answers `false` (not proven
    /// servable) while its background refresh lands.
    /// Per-request checks on async workers (member-cap
    /// alternative, count_tokens head) use this form so
    /// a cold secret filesystem cannot park workers;
    /// readiness surfaces keep the bounded-wait form.
    /// Default delegates: registries whose verdict is
    /// instant state the same answer either way.
    fn credential_servable_nonblocking(&self, candidate: &Candidate) -> bool {
        self.credential_servable(candidate)
    }

    fn provider_of(&self, candidate: &Candidate) -> Option<String> {
        let (provider, _) = candidate.model.split_once('/')?;
        Some(provider.to_string())
    }

    /// Whether the remote-catalog snapshot replay is
    /// still pending (wave 119 batch B): while it is,
    /// a verdict judging metadata only the catalog
    /// states (a side-endpoint capability, say) may
    /// flip the moment the replay lands, so the driver
    /// answers it retryable instead of terminal, the
    /// same honesty `resolve` already gives unknown
    /// names (wave 115 batch B). Default `false`:
    /// registries with no catalog replay state nothing.
    fn catalog_replay_pending(&self) -> bool {
        false
    }
}
