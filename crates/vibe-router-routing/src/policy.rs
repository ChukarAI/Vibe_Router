//! Routing tunables, sourced from config.

use std::time::Duration;

use vibe_router_core::{DataPolicyRequirement, PriceCeiling};

/// Per-request and per-attempt budgets. Plain durations so `vibe-router-routing` does
/// not depend on `vibe-router-config`.
#[derive(Debug, Clone)]
pub struct Policy {
    /// Total wall-clock a single client request may spend across all
    /// candidates, including any wait for a rate-limit window.
    pub request_budget: Duration,
    /// Cap on contacted upstream sends for one client request
    /// across the whole chain, same-candidate retries included
    /// (`strategy.max_attempts`, default 16). Blocked/malformed
    /// candidates that are never contacted do not count. The
    /// wall-clock bound is `request_budget`; whichever hits
    /// first ends failover with the best failure so far.
    pub max_attempts: u32,
    /// Per-candidate wall-clock cap
    /// (`strategy.max_member_elapsed_ms`, default 30s
    /// since wave 96 batch A; config `0` disables).
    /// `None` = disabled. When set, one candidate's attempt
    /// (sends + same-candidate retry sleeps) is bounded by
    /// `min(request deadline, attempt start + cap)` — but
    /// only while an untried candidate remains behind it:
    /// the sole/last member is never capped, so the cap can
    /// only hasten failover to a real alternative, never
    /// turn a would-be serve into a terminal timeout. A
    /// capped member also reserves one contacted send for
    /// that alternative (wave 82 batch B): its retries /
    /// key rotation cannot spend the last send and strand
    /// the failover — at the cost of its final retry.
    pub max_member_elapsed: Option<Duration>,
    /// Opt-in per-candidate contacted-send cap
    /// (`strategy.max_member_attempts`): total sends to one
    /// candidate, first send included, same-candidate
    /// retries counting against it. `None` = disabled,
    /// today's behaviour (the retry table and the global
    /// `max_attempts` alone bound retries). Validated
    /// `1..=max_attempts` in config.
    pub max_member_attempts: Option<u32>,
    /// Abort an attempt if upstream response headers do not arrive in time.
    pub connect_timeout: Duration,
    /// Abort a stream if the first chunk does not arrive in time.
    pub first_chunk_timeout: Duration,
    /// Abort a stream if chunks stall mid-flight for longer than this.
    pub chunk_stall_timeout: Duration,
    /// How long to sleep between same-candidate retries when the classifier
    /// gives no delay. Not used in v0.1's default table (retry delays come
    /// from config), kept as the floor for a zero-config retry.
    pub default_retry_delay: Duration,
    /// Order combo candidates by measured latency (opt-in, default
    /// off). Only candidates with enough measured samples move, and
    /// only within the combo chain — a direct request is never
    /// reordered and no candidate is ever dropped by ordering.
    pub combo_latency_ordering: bool,
    /// Opt-in cap on one stream's total lifetime from open
    /// (`strategy.stream_total_timeout_ms`). `None` = disabled:
    /// opened streams are bounded only by the stall timeout.
    /// Separate from `request_budget`, which never kills an
    /// opened stream.
    pub stream_total_timeout: Option<Duration>,
    /// Cap on the all-candidates-blocked wait
    /// (`strategy.max_blocked_wait_ms`, default 2s): when every
    /// candidate is cooling down / rate-limited and the earliest
    /// reopen is further away than this, fail fast with the
    /// terminal 429/503 + `Retry-After` instead of sleeping
    /// inside the request. Sleeping up to the full request
    /// budget (the old behaviour) collapsed throughput under
    /// load: every request queued behind a 30s cooldown.
    /// `Duration::ZERO` = never wait. A reopen inside the cap
    /// (and inside the request budget) still waits and retries.
    pub max_blocked_wait: Duration,
    /// Cache-aware session affinity (`strategy.affinity.enabled`,
    /// default off): pin a session to the concrete model that
    /// last served it and promote that model to the front of
    /// its capability tier on the session's next request, so
    /// the provider-side prompt cache stays warm. The server
    /// reads this to decide whether to fingerprint a request
    /// at all (a per-request `x-vibe-affinity: off` header
    /// always opts out; `on` opts in only when this or
    /// `affinity_allow_header_override` permits); the driver
    /// itself keys off the internal marker the server
    /// injects. The cost ladders `auto/cheap` / `auto/tiered`
    /// are exempt, like latency ordering: affinity must not
    /// spend past a cheaper tier.
    pub affinity_enabled: bool,
    /// Let `x-vibe-affinity: on` opt one request in while
    /// `affinity_enabled` is off
    /// (`strategy.affinity.allow_header_override`, default
    /// off).
    pub affinity_allow_header_override: bool,
    /// How long a session pin lives from the last record
    /// (`strategy.affinity.ttl_seconds`, default 600),
    /// total age capped at 4× this from first record.
    pub affinity_ttl: Duration,
    /// Operator data-policy floor (`[strategy.data_policy]`,
    /// default empty = no restriction). The driver partitions
    /// candidates on it first — before capability demotion,
    /// the budget gate, latency ordering, and affinity — and
    /// a per-request `x-vibe-data-policy` header (carried in
    /// the internal marker) can only tighten it.
    pub data_policy_requirement: DataPolicyRequirement,
    /// Operator price-ceiling floor
    /// (`strategy.max_price_input_per_mtok` /
    /// `strategy.max_price_output_per_mtok`, default empty =
    /// no restriction). The driver partitions candidates on
    /// it beside the data-policy gate — before capability
    /// demotion, the budget gate, latency ordering, and
    /// affinity — so no failover hop can silently escalate
    /// cost past it. A per-request ceiling (body
    /// `provider.max_price` or the `x-vibe-max-price` header,
    /// carried in the internal marker) can only tighten it.
    pub price_ceiling: PriceCeiling,
    /// Honour a client-sent `models[]` fallback list
    /// (`strategy.allow_client_model_lists`, default off —
    /// the design doc's conservative default pending the
    /// owner's call). The server checks it before the prompt
    /// cache and the driver checks it again against the
    /// snapshot it routes through: while off, a list is a
    /// loud 400 naming the switch. While on, each entry
    /// resolves like a direct `model` request, chains
    /// concatenate deduplicated by concrete candidate, and
    /// every gate applies per candidate exactly as for a
    /// combo; list order is a segment boundary operator
    /// heuristics (latency ordering, affinity promotion,
    /// spill, provider sort) must not cross.
    pub allow_client_model_lists: bool,
    /// Honour a per-request `x-vibe-deadline-ms` header
    /// (`strategy.allow_client_deadline`, default on): the
    /// server resolves the header against
    /// `request_budget` at ingress
    /// (`min(request_budget, header)`, tighten-only) and
    /// threads the typed bound to the driver; while off, a
    /// request carrying the header is a loud 400 naming
    /// the switch. The driver itself trusts the resolved
    /// bound it is handed (the ingress snapshot governs
    /// the whole request); this flag is what ingress and
    /// the status surface read.
    pub allow_client_deadline: bool,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            request_budget: Duration::from_secs(180),
            max_attempts: 16,
            max_member_elapsed: Some(Duration::from_secs(30)),
            max_member_attempts: None,
            connect_timeout: Duration::from_secs(60),
            first_chunk_timeout: Duration::from_secs(200),
            chunk_stall_timeout: Duration::from_secs(360),
            default_retry_delay: Duration::from_millis(500),
            combo_latency_ordering: false,
            stream_total_timeout: None,
            max_blocked_wait: Duration::from_millis(2_000),
            affinity_enabled: false,
            affinity_allow_header_override: false,
            affinity_ttl: Duration::from_secs(600),
            data_policy_requirement: DataPolicyRequirement::default(),
            price_ceiling: PriceCeiling::default(),
            allow_client_model_lists: false,
            allow_client_deadline: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_policy_caps_hung_member_wave96() {
        // Wave 96 batch A (live daily-free hang): with no
        // per-member cap a hung candidate ate the full
        // 60s connect timeout (200s first-chunk streaming,
        // budget-capped at 180s) before failover, so two
        // hung members outlived the client's 120s. The
        // default policy caps a member at 30s while an
        // alternative remains; the sole/last member stays
        // uncapped in the driver.
        assert_eq!(
            Policy::default().max_member_elapsed,
            Some(Duration::from_secs(30))
        );
    }
}
