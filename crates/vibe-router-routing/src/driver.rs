//! The failover engine.
//!
//! One pass: reserve candidates through health, attempt them in order,
//! interpret failures through the classifier, and either return a response,
//! hand back a client error, or fail over. Rate limiting participates in the
//! same walk: a full window makes a candidate unreservable, and if *only*
//! blocked models remain we wait for the earliest reopen rather than
//! returning 429 — waiting beats provoking — but only up to
//! `strategy.max_blocked_wait_ms` (default 2s): beyond the cap the request
//! fails fast with the terminal 429/503 + `Retry-After` instead of
//! sleeping inside the request for a whole cooldown.
//!
//! Note on model ids: a candidate's `model` is `provider/upstream-model`, and
//! the upstream part may itself contain slashes (`openrouter/anthropic/claude-
//! sonnet-4`). Everything here splits on the **first** slash only.

use std::sync::Arc;
use std::time::Instant;

use tokio::time::sleep;
use vibe_router_core::{
    Candidate, ContactSignal, ErrorClassifier, ModelRegistry, Outcome, Resolution, RouterError,
    RouterResult, TransportErrorKind, UpstreamClient, UpstreamRequest, UpstreamResponse, Usage,
};
use vibe_router_health::{HealthView, Usability};

use crate::budget::{BudgetGate, NoBudget};
use crate::policy::Policy;

/// A completed route: what to send to the client, and what we learned.
#[derive(Debug)]
pub struct Routed {
    /// The winning candidate (for logging/usage attribution).
    pub candidate: Candidate,
    /// The provider id that served it.
    pub provider: String,
    pub response: UpstreamResponse,
    /// Usage, when the response was non-streaming. Streaming usage is
    /// extracted by the server after the stream drains.
    pub usage: Option<Usage>,
    /// How many candidates were tried before the one that succeeded
    /// (0 = the first candidate served it).
    pub fell_back_past: usize,
}

/// A failed candidate attempt: the client-facing error plus the *upstream*
/// status that produced it, so the chain can surface an accurate terminal code
/// (429/401/403) rather than the router's 502/503 wrapper.
struct AttemptFailure {
    status: u16,
    err: RouterError,
    /// An upstream was actually contacted during this attempt.
    /// Local refusals (vanished provider, SSRF block, all keys
    /// cooling, missing secret) and pre-contact deadline/budget
    /// stops are not contact: they must not suppress the
    /// wait-and-retry pass for genuinely blocked members.
    contacted: bool,
    /// Known reopen instant for a no-contact block (all keys
    /// cooling, or an extra send refused by a full RPM window).
    /// Feeds the wait pass and `Retry-After` like a health
    /// cooldown.
    blocked_until: Option<Instant>,
    /// The daily-budget gate blocked this attempt before contact
    /// (paid candidate, cap reached mid-chain). Terminal
    /// selection surfaces it as `BudgetExceeded`, not a generic
    /// 429, when it is the best failure.
    budget: bool,
}

/// Per-attempt gate state resolved at route time: the canary
/// claim token from health reserve, and the request's stated
/// capability needs for execution-time re-validation.
#[derive(Clone, Copy)]
struct AttemptGate {
    claim: Option<u64>,
    /// RPM window generation of the slot booked by the reserve;
    /// the guard presents it on refund so a stale refund cannot
    /// decrement a later window.
    rpm_generation: Option<u64>,
    needs_tools: bool,
    has_image: bool,
}

/// One failed attempt, reduced to what terminal-status selection
/// needs. `malformed` marks a stored combo member that is not a
/// concrete `provider/model` id (never contacted an upstream).
struct TerminalFailure {
    status: u16,
    detail: String,
    malformed: bool,
    /// Budget-blocked before contact (see `AttemptFailure`).
    budget: bool,
}

/// How informative a terminal status is, most first: 429 (the
/// client can act: wait `Retry-After`), then 401/403 (the
/// operator can act: fix the credential), then 504 (the upstream
/// never answered), then everything else (502/503-class, where
/// the last failure wins as before). A malformed member ranks
/// below every real attempt — it only surfaces when *every*
/// attempt was malformed, as a 404. Single-candidate chains are
/// unaffected: the only failure is trivially the best.
fn terminal_rank(f: &TerminalFailure) -> i32 {
    if f.malformed {
        return -1;
    }
    if f.budget {
        // Above malformed, below every real upstream verdict: a
        // free candidate's actual failure is more informative
        // than a paid candidate the gate never let run.
        return 0;
    }
    match f.status {
        429 => 4,
        401 | 403 => 3,
        504 => 2,
        _ => 0,
    }
}

/// Fold one failure into the running terminal selection.
fn record_failure(
    best: &mut Option<TerminalFailure>,
    failures: &mut usize,
    all_malformed: &mut bool,
    f: TerminalFailure,
) {
    *failures += 1;
    *all_malformed = *all_malformed && f.malformed;
    let replace = match best {
        None => true,
        Some(b) => {
            let (new, old) = (terminal_rank(&f), terminal_rank(b));
            // Strictly more informative wins; among equally
            // uninformative (rank 0) failures the last one wins,
            // preserving the previous detail choice there — except
            // a budget block never replaces a real rank-0 failure.
            new > old || (new == 0 && old == 0 && !f.budget)
        }
    };
    if replace {
        *best = Some(f);
    }
}

/// Whole seconds until `t`, rounded *up*, at least 1: flooring
/// 59.9s to 59 invites a retry 0.9s before the block lifts, and
/// a `Retry-After: 0` invites an immediate retry into it.
fn secs_until(t: Instant) -> u32 {
    let d = t.saturating_duration_since(Instant::now());
    let ceil = d.as_secs() + u64::from(d.subsec_nanos() > 0);
    ceil.max(1) as u32
}

/// RAII owner of one attempt's RPM booking(s) and canary claim.
///
/// The initial reserve books one slot before the attempt runs.
/// That slot is *refundable* until a send is actually
/// dispatched to an upstream; each extra send (same-candidate
/// retry) books another refundable slot the same way. The
/// transport marks the pending send's [`ContactSignal`] at
/// dispatch time, so dropping the guard — local refusal,
/// deadline/budget stop before contact, or the whole `route()`
/// future being cancelled mid-await — refunds only a slot
/// whose send never dispatched, and neutrally releases a canary
/// claim no verdict was recorded for, instead of leaking the
/// slot (and stranding the probe until its lease) for a request
/// that never reached the provider. A disconnect *after*
/// dispatch never refunds: the upstream may already be
/// processing (and billing) that send, and refunding it would
/// bypass the per-model RPM limit. The refund also carries the
/// slot's window generation, so it cannot decrement a later
/// window's count. A recorded verdict (or a stream handed to
/// the pump, which owns the claim from there) clears the claim
/// release.
struct ReservationGuard<H: HealthView> {
    health: Arc<H>,
    candidate: Candidate,
    /// Window generation of the pending send's booked slot,
    /// while it is still refundable.
    refundable: Option<u64>,
    /// Dispatch signal of the pending send, set just before
    /// `execute` and marked by the transport at dispatch.
    contact: Option<ContactSignal>,
    claim: Option<u64>,
    release_claim: bool,
}

impl<H: HealthView> ReservationGuard<H> {
    /// The pending send contacted an upstream: its slot is spent.
    fn contacted(&mut self) {
        self.refundable = None;
    }
}

impl<H: HealthView> Drop for ReservationGuard<H> {
    fn drop(&mut self) {
        if let Some(generation) = self.refundable {
            let dispatched = self
                .contact
                .as_ref()
                .is_some_and(|signal| signal.is_contacted());
            if !dispatched {
                self.health.refund_reservation(&self.candidate, generation);
            }
        }
        if self.release_claim {
            self.health.release_probe_claim(&self.candidate, self.claim);
        }
    }
}

/// The router. Generic over the concrete implementations the server wires in.
pub struct Router<R, H, C, U>
where
    R: ModelRegistry,
    H: HealthView,
    C: ErrorClassifier,
    U: UpstreamClient,
{
    registry: Arc<R>,
    health: Arc<H>,
    classifier: Arc<C>,
    upstream: Arc<U>,
    policy: Policy,
    budget: Arc<dyn BudgetGate>,
}

impl<R, H, C, U> Router<R, H, C, U>
where
    R: ModelRegistry,
    H: HealthView,
    C: ErrorClassifier,
    U: UpstreamClient,
{
    pub fn new(
        registry: Arc<R>,
        health: Arc<H>,
        classifier: Arc<C>,
        upstream: Arc<U>,
        policy: Policy,
    ) -> Self {
        Self {
            registry,
            health,
            classifier,
            upstream,
            policy,
            budget: Arc::new(NoBudget),
        }
    }

    /// Wire the daily-budget gate (server-owned spend cache). Without
    /// one, routing is unrestricted — the pre-budget behaviour.
    pub fn with_budget_gate(mut self, budget: Arc<dyn BudgetGate>) -> Self {
        self.budget = budget;
        self
    }

    pub fn health(&self) -> &Arc<H> {
        &self.health
    }

    pub fn policy(&self) -> &Policy {
        &self.policy
    }

    /// Route `body` (a client request already validated) to a provider.
    pub async fn route(&self, body: serde_json::Value) -> RouterResult<Routed> {
        let requested = body
            .get("model")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        if requested.is_empty() {
            return Err(RouterError::BadRequest("missing `model` field".to_string()));
        }
        let stream = body
            .get("stream")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let (mut candidates, is_chain) = match self.registry.resolve(&requested)? {
            Resolution::Single(c) => (vec![c], false),
            Resolution::Chain(cs) if cs.is_empty() => {
                return Err(RouterError::ModelNotFound {
                    requested,
                    detail: "combo is empty".into(),
                })
            }
            Resolution::Chain(cs) => (cs, true),
        };

        // Capability filter: a request that carries tools (or image
        // content) must not burn an attempt on a candidate *stated*
        // incapable of serving it. Only `Some(false)` is skipped —
        // unknown metadata is never treated as incapable. Safety
        // valve: if filtering would empty the list, the original
        // list stands; stated metadata alone never makes routing
        // stricter than it was before the filter existed.
        let needs_tools = request_needs_tools(&body);
        let has_image = request_has_image(&body);
        if needs_tools || has_image {
            let filtered: Vec<Candidate> = candidates
                .iter()
                .filter(|c| {
                    !(needs_tools && c.supports_tools == Some(false))
                        && !(has_image && c.supports_vision == Some(false))
                })
                .cloned()
                .collect();
            if filtered.is_empty() {
                tracing::warn!(
                    model = %requested,
                    needs_tools,
                    has_image,
                    "capability filter would empty the candidate list; keeping the original list"
                );
            } else {
                if filtered.len() < candidates.len() {
                    tracing::info!(
                        model = %requested,
                        skipped = candidates.len() - filtered.len(),
                        "capability filter skipped stated-incapable candidates"
                    );
                }
                candidates = filtered;
            }
        }

        // Daily-budget gate: at or over the cap, only known-free
        // candidates may serve (stated free — unknown is not free).
        // No known-free candidate is a clear budget error, never a
        // silent spend. Unlike the capability filter there is no
        // safety valve here: the operator set a hard cap.
        if self.budget.over_budget() {
            let free: Vec<Candidate> = candidates
                .into_iter()
                .filter(|c| c.free == Some(true))
                .collect();
            if free.is_empty() {
                return Err(RouterError::BudgetExceeded {
                    requested,
                    detail: "daily spend cap reached and no known-free candidate can serve \
                             this request; the budget resets at UTC midnight"
                        .into(),
                });
            }
            tracing::info!(
                model = %requested,
                free_candidates = free.len(),
                "daily budget reached; restricting to known-free candidates"
            );
            candidates = free;
        }

        // Latency ordering (opt-in): combo chains only, measured
        // candidates (≥5 success samples with a p50) first by ascending p50,
        // unmeasured candidates keep their relative order after them.
        // Ordering never drops a candidate.
        if self.policy.combo_latency_ordering && is_chain && candidates.len() > 1 {
            candidates =
                order_by_measured_latency(candidates, |model| self.registry.measured_stats(model));
        }

        // Vibe-Link Judge Retry: rotate candidates so retry attempts the next fallback candidate
        if body
            .get("_vibe_retry")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
            && candidates.len() > 1
        {
            candidates.rotate_left(1);
        }

        let deadline = Instant::now() + self.policy.request_budget;
        // Terminal-status honesty. Two different ways a chain can
        // end without an attempt succeeding, and they must not be
        // conflated:
        // * attempts were made and failed — surface the most
        //   informative upstream status (see `terminal_rank`),
        //   not blindly the last candidate's;
        // * no attempt could be made — 429 only when a candidate
        //   was actually rate-limited (full RPM window); a chain
        //   blocked purely by failure cooldown / open circuit /
        //   busy canary is 503, with the earliest reopen as
        //   Retry-After where known. The old code returned 429
        //   with a fabricated Retry-After for a provider that was
        //   simply down.
        let mut best_failure: Option<TerminalFailure> = None;
        let mut failures = 0usize;
        let mut all_malformed = true;
        // Earliest reopen per blocking kind, final pass.
        let mut blocked_rate_limited: Option<Instant> = None;
        let mut blocked_cooldown: Option<Instant> = None;
        let mut attempted: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut fell_back_past = 0usize;
        // Any contacted attempt across both passes: a budget
        // that runs out while *waiting* for blocked candidates
        // (nothing ever contacted) must surface as the blocked
        // 429/503 + Retry-After, never as an upstream 504 — no
        // upstream was ever asked anything.
        let mut contacted_ever = false;

        for pass in 0..2u32 {
            // The previous pass's blocked state, kept so a budget
            // that expires before this pass re-derives it (the
            // wait pass slept right up to the deadline) still
            // reports the block instead of a fabricated timeout.
            let prev_blocked = (blocked_rate_limited, blocked_cooldown);
            blocked_rate_limited = None;
            blocked_cooldown = None;
            // Only a *contacted* attempt suppresses the wait pass:
            // a malformed member or a local no-contact refusal
            // says nothing about the rate-limited members behind
            // it, and waiting for their reopen is still right.
            let mut contacted_any = false;

            for cand in &candidates {
                if Instant::now() >= deadline {
                    let blocked_known = blocked_rate_limited.is_some()
                        || blocked_cooldown.is_some()
                        || prev_blocked.0.is_some()
                        || prev_blocked.1.is_some();
                    if contacted_ever || !blocked_known {
                        record_failure(
                            &mut best_failure,
                            &mut failures,
                            &mut all_malformed,
                            TerminalFailure {
                                status: 504,
                                detail: "request budget exhausted".to_string(),
                                malformed: false,
                                budget: false,
                            },
                        );
                    } else {
                        // Budget spent waiting for blocked
                        // candidates: restore the block so the
                        // terminal report is the honest
                        // 429/503 + Retry-After.
                        if blocked_rate_limited.is_none() {
                            blocked_rate_limited = prev_blocked.0;
                        }
                        if blocked_cooldown.is_none() {
                            blocked_cooldown = prev_blocked.1;
                        }
                    }
                    break;
                }
                // Skip candidates already attempted in this request
                // — on every pass, so a duplicate stored combo
                // member is never charged (or contacted) twice in
                // one pass either. Blocked candidates are not in
                // `attempted`, so the wait pass still retries them.
                if attempted.contains(&cand.model) {
                    continue;
                }
                // A malformed candidate (stored combo member that
                // is a combo/alias name, no `provider/model` slash)
                // is rejected before reserving: no RPM slot charged,
                // no half-open canary claimed for a provider that
                // will never be contacted.
                if split_model(&cand.model).is_none() {
                    attempted.insert(cand.model.clone());
                    fell_back_past += 1;
                    record_failure(
                        &mut best_failure,
                        &mut failures,
                        &mut all_malformed,
                        TerminalFailure {
                            status: 404,
                            detail: format!(
                                "combo member `{}` is not a concrete `provider/model` id",
                                cand.model
                            ),
                            malformed: true,
                            budget: false,
                        },
                    );
                    continue;
                }
                // Lazy reservation: a slot is consumed only when we are about
                // to execute this candidate, never upfront for the whole chain.
                let attempt_started = Instant::now();
                let (usability, reservation) = self.health.reserve_claim(cand);
                match usability {
                    Usability::Ready => {}
                    Usability::Cooldown(t) => {
                        blocked_cooldown = Some(blocked_cooldown.map_or(t, |x| x.min(t)));
                        continue;
                    }
                    Usability::RateLimited(t) => {
                        blocked_rate_limited = Some(blocked_rate_limited.map_or(t, |x| x.min(t)));
                        continue;
                    }
                }

                attempted.insert(cand.model.clone());
                match self
                    .attempt(
                        cand,
                        &body,
                        stream,
                        deadline,
                        attempt_started,
                        AttemptGate {
                            claim: reservation.claim,
                            rpm_generation: reservation.rpm_generation,
                            needs_tools,
                            has_image,
                        },
                    )
                    .await
                {
                    Ok(mut routed) => {
                        routed.fell_back_past = fell_back_past;
                        return Ok(routed);
                    }
                    // A client error stops the chain: the next provider would
                    // see the same bad request, so do not punish them for it.
                    Err(f) if matches!(f.err, RouterError::Upstream { .. }) => return Err(f.err),
                    Err(f) => {
                        contacted_any = contacted_any || f.contacted;
                        contacted_ever = contacted_ever || f.contacted;
                        if let Some(until) = f.blocked_until {
                            blocked_cooldown =
                                Some(blocked_cooldown.map_or(until, |x| x.min(until)));
                            if !f.contacted {
                                // Blocked, not attempted (all keys
                                // cooling): the wait pass may retry
                                // this candidate once it reopens,
                                // exactly like a health cooldown.
                                attempted.remove(&cand.model);
                            }
                        }
                        fell_back_past += 1;
                        tracing::warn!(candidate = %cand, "falling over: {}", f.err);
                        // A pre-contact budget exhaustion (the
                        // wait pass slept to the deadline, then
                        // this candidate's attempt found no budget
                        // left) is not an upstream timeout: when
                        // a block is known and nothing was ever
                        // contacted, the blocked 429/503 +
                        // Retry-After below is the honest report.
                        let budget_spent_waiting = !f.contacted
                            && f.status == 504
                            && !contacted_ever
                            && (blocked_rate_limited.is_some()
                                || blocked_cooldown.is_some()
                                || prev_blocked.0.is_some()
                                || prev_blocked.1.is_some());
                        if budget_spent_waiting {
                            if blocked_rate_limited.is_none() {
                                blocked_rate_limited = prev_blocked.0;
                            }
                            if blocked_cooldown.is_none() {
                                blocked_cooldown = prev_blocked.1;
                            }
                        } else {
                            record_failure(
                                &mut best_failure,
                                &mut failures,
                                &mut all_malformed,
                                TerminalFailure {
                                    status: f.status,
                                    detail: f.err.message(),
                                    malformed: matches!(f.err, RouterError::ModelNotFound { .. }),
                                    budget: f.budget,
                                },
                            );
                        }
                    }
                }
            }

            // Nothing succeeded. Only wait-and-retry when *no*
            // candidate could be attempted (all blocked), the
            // earliest reopen is inside the remaining budget, and
            // the wait is within `max_blocked_wait` — "wait
            // instead of provoking", but capped: sleeping inside
            // the request for a whole 30s cooldown (the old
            // behaviour, bounded only by the 180s budget) queued
            // every request behind the block and collapsed
            // throughput under load. Beyond the cap, fail fast:
            // the terminal reporting below answers the honest
            // 429/503 + Retry-After and the client decides.
            if pass == 0 && !contacted_any {
                let reopen = [blocked_rate_limited, blocked_cooldown]
                    .into_iter()
                    .flatten()
                    .min();
                if let Some(until) = reopen {
                    let now = Instant::now();
                    let wait = until.saturating_duration_since(now);
                    let remaining = deadline.saturating_duration_since(now);
                    if !wait.is_zero() && wait <= self.policy.max_blocked_wait && wait < remaining {
                        tracing::info!("all candidates blocked; waiting {wait:?}");
                        sleep(wait).await;
                        continue;
                    }
                    if !wait.is_zero() {
                        tracing::info!(
                            "all candidates blocked; reopen in {wait:?} exceeds                              max_blocked_wait {:?} or the remaining budget;                              failing fast",
                            self.policy.max_blocked_wait
                        );
                    }
                }
            }
            break;
        }

        if let Some(best) = best_failure {
            // Malformed members plus genuinely blocked members:
            // the block (429/cooldown with Retry-After) is the
            // actionable verdict, not the config error — fall
            // through to the blocked reporting below.
            if !(all_malformed && (blocked_rate_limited.is_some() || blocked_cooldown.is_some())) {
                // Every attempt was a malformed stored member: that is
                // a configuration/not-found error (404), not an
                // availability failure (503).
                if all_malformed {
                    return Err(RouterError::ModelNotFound {
                        requested,
                        detail: best.detail,
                    });
                }
                if best.budget {
                    return Err(RouterError::BudgetExceeded {
                        requested,
                        detail: best.detail,
                    });
                }
                return Err(match best.status {
                    429 => RouterError::RateLimited {
                        requested,
                        retry_after_secs: self
                            .retry_after(&candidates)
                            .or_else(|| blocked_rate_limited.map(secs_until)),
                        detail: best.detail,
                    },
                    // Preserve account-scoped terminal statuses
                    // instead of masking them behind a later 503.
                    401 | 403 => RouterError::Upstream {
                        status: best.status,
                        message: best.detail,
                    },
                    // Propagate a chain-wide timeout as 504 — masking
                    // it as 503 would hide "the upstream never
                    // answered" behind "try another provider".
                    504 => RouterError::Timeout {
                        requested,
                        detail: best.detail,
                    },
                    _ => RouterError::AllUnavailable {
                        requested,
                        detail: best.detail,
                        retry_after_secs: [blocked_rate_limited, blocked_cooldown]
                            .into_iter()
                            .flatten()
                            .min()
                            .map(secs_until),
                    },
                });
            }
        }
        // No attempt was made: report why the chain was blocked.
        if let Some(until) = blocked_rate_limited {
            return Err(RouterError::RateLimited {
                requested,
                retry_after_secs: Some(secs_until(until)),
                detail: "all candidates are rate-limited".to_string(),
            });
        }
        if let Some(until) = blocked_cooldown {
            let secs = secs_until(until);
            return Err(RouterError::AllUnavailable {
                requested,
                detail: format!(
                    "all candidates are cooling down or behind an open circuit; \
                     earliest reopen in ~{secs}s"
                ),
                retry_after_secs: Some(secs),
            });
        }
        Err(RouterError::AllUnavailable {
            requested,
            detail: "no candidate was available".to_string(),
            retry_after_secs: None,
        })
    }

    /// Attempt one candidate: same-candidate retries per the classifier's
    /// table, then classify the final failure and record it into health.
    async fn attempt(
        &self,
        cand: &Candidate,
        body: &serde_json::Value,
        stream: bool,
        deadline: Instant,
        attempt_started: Instant,
        gate: AttemptGate,
    ) -> Result<Routed, AttemptFailure> {
        // Owns the reserve's RPM slot (refundable until contact)
        // and the canary claim until a verdict is recorded. Every
        // early return below — and cancellation of the whole
        // route future — drops it, refunding/releasing instead
        // of leaking.
        let mut guard = ReservationGuard {
            health: self.health.clone(),
            candidate: cand.clone(),
            refundable: gate.rpm_generation,
            contact: None,
            claim: gate.claim,
            release_claim: true,
        };
        let (provider, upstream_model) = match split_model(&cand.model) {
            Some(parts) => parts,
            None => {
                // Unreachable via `route` (it pre-checks before
                // reserving), kept as defense for other callers.
                // The guard refunds the slot and releases any
                // canary claim neutrally — the provider was never
                // contacted, so no outcome is recorded against it.
                return Err(AttemptFailure {
                    status: 404,
                    err: RouterError::ModelNotFound {
                        requested: cand.model.clone(),
                        detail: "malformed `provider/model` id".into(),
                    },
                    budget: false,
                    contacted: false,
                    blocked_until: None,
                });
            }
        };

        // Rewrite the model id for the upstream; the server layer restores the
        // client's own string in the response body. Strip the internal
        // judge-retry marker so it never leaks to the provider.
        let mut upstream_body = body.clone();
        upstream_body["model"] = serde_json::Value::String(upstream_model.to_string());
        // The client's `anthropic-beta` header rides the canonical
        // body as an internal marker (set only by the Anthropic
        // route from the actual header); extract it into the
        // request so the transport can forward it as a header to
        // Anthropic-shaped upstreams, and strip it from the body.
        let anthropic_beta = upstream_body
            .get("_vibe_anthropic_beta")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        if let Some(obj) = upstream_body.as_object_mut() {
            obj.remove("_vibe_retry");
            obj.remove("_vibe_anthropic_beta");
        }

        // The request carries the absolute deadline; the transport
        // caps each phase (key rotation, headers+body, headers+
        // first chunk) at what remains. Per-attempt timeouts are
        // recomputed inside the retry loop below — freezing them
        // here gave every same-candidate retry a fresh full timeout
        // starting after the previous failure, overrunning the
        // budget by retries × timeout.
        let mut req = UpstreamRequest {
            provider_id: provider.to_string(),
            model: upstream_model.to_string(),
            body: upstream_body,
            stream,
            connect_timeout: self.policy.connect_timeout,
            first_chunk_timeout: self.policy.first_chunk_timeout,
            chunk_stall_timeout: self.policy.chunk_stall_timeout,
            deadline: Some(deadline),
            stream_total_timeout: self.policy.stream_total_timeout,
            probe_claim: gate.claim,
            // Re-validated against the provider generation that
            // actually executes (see UpstreamRequest): candidates
            // were resolved against an earlier generation whose
            // free/capability statements may no longer hold.
            // `require_free` is refreshed per execute below, as
            // the gate can trip mid-chain.
            require_free: false,
            require_tools: gate.needs_tools && cand.supports_tools != Some(false),
            require_vision: gate.has_image && cand.supports_vision != Some(false),
            anthropic_beta,
            // Replaced with a fresh signal per send below; the
            // guard holds the same signal to decide refunds.
            contact: ContactSignal::new(),
        };

        let mut failures = 0u32;
        // Assigned on every contacted-failure path through the
        // loop before the read below it; the defaults only cover
        // the local/budget break paths, which return or record
        // the previous contacted verdict.
        let mut status = 503u16;
        let mut detail = String::new();
        let mut timed_out = false;
        // Whether the last failure produced no upstream HTTP status at
        // all (connect/DNS/read error): the Fallback detail must not then
        // fabricate an "(upstream N)" for a response that never existed.
        let mut transport_failure = false;
        // The budget gate tripped after a contacted failure, so
        // the retry is blocked: record the contacted verdict,
        // then surface the budget error.
        let mut budget_blocked = false;
        // Known reopen when a no-contact block ended the attempt
        // after a contacted failure, or a full RPM window refused
        // an extra send: surfaced for `Retry-After`.
        let mut blocked_until: Option<Instant> = None;

        loop {
            if Instant::now() >= deadline {
                if failures == 0 {
                    // Never contacted this candidate: no health
                    // verdict; the guard refunds the RPM slot and
                    // releases a canary claim neutrally.
                    return Err(AttemptFailure {
                        status: 504,
                        err: RouterError::Timeout {
                            requested: cand.model.clone(),
                            detail: "request budget exhausted".into(),
                        },
                        budget: false,
                        contacted: false,
                        blocked_until: None,
                    });
                }
                timed_out = true;
                status = 504;
                detail = "request budget exhausted".to_string();
                break;
            }
            // Budget re-check per execute, not just at route
            // start: spend can cross the cap while earlier
            // candidates fail over, and a paid candidate later in
            // the chain must not then execute. Known-free
            // candidates carry `require_free` into execution-time
            // re-validation instead.
            if self.budget.over_budget() {
                if cand.free != Some(true) {
                    if failures == 0 {
                        // Guard refunds/releases: never contacted.
                        return Err(AttemptFailure {
                            status: 429,
                            err: RouterError::BudgetExceeded {
                                requested: cand.model.clone(),
                                detail: "daily spend cap reached and this candidate is not                                          known-free; the budget resets at UTC midnight"
                                    .into(),
                            },
                            budget: true,
                            contacted: false,
                            blocked_until: None,
                        });
                    }
                    budget_blocked = true;
                    break;
                }
                req.require_free = true;
            }

            // Per-send RPM accounting: the reserve booked the
            // first send; every same-candidate retry is another
            // upstream send and books another slot, refundable
            // until it contacts. A full window refuses the extra
            // send — the last contacted verdict stands instead of
            // an uncharged retry provoking the very 429 the limit
            // exists to avoid. (Multi-key rotation inside one
            // execute charges the same way in the transport.)
            if failures > 0 {
                match self.health.charge_additional(cand) {
                    Ok(generation) => guard.refundable = Some(generation),
                    Err(reopen) => {
                        blocked_until = Some(reopen);
                        break;
                    }
                }
            }

            let remaining = deadline.saturating_duration_since(Instant::now());
            req.connect_timeout = self.policy.connect_timeout.min(remaining);
            req.first_chunk_timeout = self.policy.first_chunk_timeout.min(remaining);
            // Fresh dispatch signal for this send: the transport
            // marks it at dispatch, the guard consults it on
            // drop. A cancellation after dispatch therefore
            // never refunds this send's slot; before dispatch it
            // still does.
            let contact = ContactSignal::new();
            req.contact = contact.clone();
            guard.contact = Some(contact);
            let response = self.upstream.execute(req.clone()).await;
            match classify_response(&response) {
                ResponseClass::Ok => {
                    guard.contacted();
                    // Verdict recorded below (JSON) or owned by
                    // the stream pump from here (Stream): the
                    // guard must not release the claim.
                    guard.release_claim = false;
                    let usage = match &response {
                        UpstreamResponse::Json { usage, .. } => *usage,
                        _ => None,
                    };
                    // Streams are judged by the pump when they end, not
                    // at open: recording Success here would mark the
                    // provider healthy before a single byte arrived (and
                    // erase a single-key ObservedLimit pacing cooldown
                    // applied at open). JSON responses are complete, so
                    // they still book immediately.
                    if !matches!(response, UpstreamResponse::Stream { .. }) {
                        self.health.record_since_claim(
                            cand,
                            Outcome::Success,
                            attempt_started,
                            gate.claim,
                        );
                    }
                    return Ok(Routed {
                        candidate: cand.clone(),
                        provider: provider.to_string(),
                        response,
                        usage,
                        fell_back_past: 0,
                    });
                }
                ResponseClass::Fail { status: s, body: m } => {
                    guard.contacted();
                    status = s;
                    detail = m;
                    timed_out = false;
                    transport_failure = false;
                }
                ResponseClass::Transport { timeout, message } => {
                    // Connect/DNS/timeout: the send happened (or
                    // was attempted against the network) — its
                    // slot is spent, unlike a local refusal.
                    guard.contacted();
                    status = if timeout { 504 } else { 502 };
                    detail = message;
                    timed_out = timeout;
                    transport_failure = true;
                }
                ResponseClass::Local {
                    message,
                    retry_after,
                } => {
                    // No upstream was contacted (vanished
                    // provider, SSRF block, all keys cooling,
                    // missing secret, re-validation refusal):
                    // fail over without booking a health verdict
                    // — this is not provider 5xx evidence and
                    // must not cool the candidate or trip the
                    // breaker. After a contacted failure, keep
                    // that verdict instead.
                    // The guard refunds this send's slot (and
                    // releases the claim when nothing was ever
                    // contacted): a request never sent is never
                    // charged.
                    if failures == 0 {
                        return Err(AttemptFailure {
                            status: 503,
                            err: RouterError::AllUnavailable {
                                requested: cand.model.clone(),
                                detail: format!("{}: {}", cand.model, truncate(&message)),
                                retry_after_secs: retry_after
                                    .map(|d| secs_until(Instant::now() + d)),
                            },
                            budget: false,
                            contacted: false,
                            blocked_until: retry_after.map(|d| Instant::now() + d),
                        });
                    }
                    blocked_until = retry_after.map(|d| Instant::now() + d);
                    break;
                }
            }

            failures += 1;
            // Retry the *same* candidate only while the retry table says to.
            if let Some(hint) = self.classifier.retry_for(status) {
                if failures <= hint.attempts {
                    let delay = hint.delay;
                    if Instant::now() + delay >= deadline {
                        // The retry would overrun the budget, so stop
                        // retrying — but this is not a timeout of the last
                        // attempt: the 503 (say) that triggered the retry
                        // stays a 503 instead of being misreported as 504.
                        break;
                    }
                    tracing::debug!(
                        candidate = %cand,
                        "retry {} of {} in {delay:?} (status {status})",
                        failures,
                        hint.attempts
                    );
                    sleep(delay).await;
                    continue;
                }
            }
            break;
        }

        // Out of retries (or none configured): classify, record, report.
        let outcome = if timed_out {
            Outcome::TimedOut
        } else {
            let prev_level = self.health.backoff_level(&cand.model);
            self.classifier.classify(status, &detail, prev_level)
        };
        self.health
            .record_since_claim(cand, outcome.clone(), attempt_started, gate.claim);
        // The verdict moved (or deliberately did not move) the
        // breaker; the guard's neutral release no longer applies.
        // A still-refundable extra slot (local refusal after a
        // contacted failure) is refunded on drop.
        guard.release_claim = false;
        if budget_blocked {
            return Err(AttemptFailure {
                status: 429,
                err: RouterError::BudgetExceeded {
                    requested: cand.model.clone(),
                    detail: "daily spend cap reached during failover and this candidate is                              not known-free; the budget resets at UTC midnight"
                        .into(),
                },
                budget: true,
                contacted: true,
                blocked_until,
            });
        }

        match outcome {
            Outcome::ClientError { status } => Err(AttemptFailure {
                status,
                err: RouterError::Upstream {
                    status,
                    message: truncate(&detail),
                },
                budget: false,
                contacted: true,
                blocked_until,
            }),
            Outcome::TimedOut => Err(AttemptFailure {
                status: 504,
                err: RouterError::Timeout {
                    requested: cand.model.clone(),
                    detail: truncate(&detail),
                },
                budget: false,
                contacted: true,
                blocked_until,
            }),
            Outcome::Fallback(f) => Err(AttemptFailure {
                status: f.status,
                err: RouterError::BadGateway {
                    provider: provider.to_string(),
                    detail: if transport_failure {
                        format!("{}: {}", cand.model, truncate(&detail))
                    } else {
                        format!(
                            "{} (upstream {}): {}",
                            cand.model,
                            f.status,
                            truncate(&detail)
                        )
                    },
                },
                budget: false,
                contacted: true,
                blocked_until,
            }),
            Outcome::Success => unreachable!("a success returns before classification"),
        }
    }

    /// The soonest any candidate reopens, reported honestly to the client.
    fn retry_after(&self, candidates: &[Candidate]) -> Option<u32> {
        let mut earliest: Option<Instant> = None;
        for cand in candidates {
            match self.health.peek(cand) {
                Usability::Cooldown(t) | Usability::RateLimited(t) => {
                    earliest = Some(match earliest {
                        Some(x) => x.min(t),
                        None => t,
                    });
                }
                Usability::Ready => {}
            }
        }
        earliest.map(secs_until)
    }
}

/// True when the request actually wants tool calling: a
/// non-empty `tools` array, or the legacy `functions` array
/// (pre-tools OpenAI shape, still sent by older clients) —
/// unless the client explicitly disabled calling with
/// `tool_choice: "none"` (or legacy `function_call: "none"`;
/// the Anthropic surface's `{type: "none"}` converts to the
/// string form, and the object form is accepted here too).
/// Filtering a `"none"` request would skip stated-incapable
/// candidates for a capability the request forbids using.
fn request_needs_tools(body: &serde_json::Value) -> bool {
    let choice_none = |v: Option<&serde_json::Value>| match v {
        Some(serde_json::Value::String(s)) => s == "none",
        Some(obj) => obj.get("type").and_then(|t| t.as_str()) == Some("none"),
        None => false,
    };
    if choice_none(body.get("tool_choice")) || choice_none(body.get("function_call")) {
        return false;
    }
    let non_empty = |key: &str| {
        body.get(key)
            .and_then(|v| v.as_array())
            .is_some_and(|items| !items.is_empty())
    };
    non_empty("tools") || non_empty("functions")
}

/// True when any message carries image content (OpenAI shape:
/// `messages[].content[]` parts typed `image_url` or `input_image`).
/// The Anthropic surface converts to this shape before routing, so
/// one detector covers both.
fn request_has_image(body: &serde_json::Value) -> bool {
    let Some(messages) = body.get("messages").and_then(|v| v.as_array()) else {
        return false;
    };
    messages.iter().any(|message| {
        message
            .get("content")
            .and_then(|v| v.as_array())
            .is_some_and(|parts| {
                parts.iter().any(|part| {
                    matches!(
                        part.get("type").and_then(|v| v.as_str()),
                        Some("image_url") | Some("input_image")
                    )
                })
            })
    })
}

/// Minimum measured *success* samples before a candidate's p50
/// may move it. The p50 is computed over successes only, so the
/// floor counts successes: four failures plus one fast success is
/// one latency sample, not five, and must not order first. Below
/// this the figure is anecdote, not evidence.
const LATENCY_ORDER_MIN_SUCCESS_SAMPLES: u64 = 5;

/// Stable latency ordering: healthy measured candidates (enough
/// success samples and a p50) first by ascending p50 — equal
/// p50s keep declared order — then every unmeasured candidate in
/// its original relative order, then measured-but-unhealthy
/// candidates by ascending p50. Unhealthy mirrors the
/// assignment chat ranking: a success rate below 0.5 on at
/// least [`LATENCY_ORDER_MIN_SUCCESS_SAMPLES`] total samples is
/// known-bad, and known-bad ranks below unknown — a fast p50
/// must not promote a candidate that usually fails. Below the
/// sample floor the rate is anecdote and does not demote.
fn order_by_measured_latency(
    candidates: Vec<Candidate>,
    stats: impl Fn(&str) -> Option<vibe_router_core::MeasuredStats>,
) -> Vec<Candidate> {
    let mut measured: Vec<(u64, Candidate)> = Vec::new();
    let mut unmeasured: Vec<Candidate> = Vec::new();
    let mut unhealthy: Vec<(u64, Candidate)> = Vec::new();
    for cand in candidates {
        match stats(&cand.model) {
            Some(s) if s.success_samples >= LATENCY_ORDER_MIN_SUCCESS_SAMPLES => {
                match s.latency_p50_ms {
                    Some(p50)
                        if s.samples >= LATENCY_ORDER_MIN_SUCCESS_SAMPLES
                            && s.success_rate < 0.5 =>
                    {
                        unhealthy.push((p50, cand))
                    }
                    Some(p50) => measured.push((p50, cand)),
                    None => unmeasured.push(cand),
                }
            }
            _ => unmeasured.push(cand),
        }
    }
    // `sort_by_key` is stable: equal latencies keep declared order.
    measured.sort_by_key(|(p50, _)| *p50);
    unhealthy.sort_by_key(|(p50, _)| *p50);
    measured
        .into_iter()
        .map(|(_, cand)| cand)
        .chain(unmeasured)
        .chain(unhealthy.into_iter().map(|(_, cand)| cand))
        .collect()
}

/// `provider/upstream-model` split on the **first** slash.
fn split_model(model: &str) -> Option<(&str, &str)> {
    let (provider, rest) = model.split_once('/')?;
    if provider.is_empty() || rest.is_empty() {
        return None;
    }
    Some((provider, rest))
}

/// How an upstream response maps onto the attempt loop's control flow.
enum ResponseClass {
    /// 2xx — deliver it.
    Ok,
    /// An HTTP error: status + the message extracted from the body.
    Fail { status: u16, body: String },
    /// Never got a parseable HTTP response.
    Transport { timeout: bool, message: String },
    /// Never contacted an upstream for a local reason; no
    /// health verdict may be booked for it. `retry_after` is
    /// the known reopen (all keys cooling), when stated.
    Local {
        message: String,
        retry_after: Option<std::time::Duration>,
    },
}

fn classify_response(resp: &UpstreamResponse) -> ResponseClass {
    match resp {
        UpstreamResponse::Json { status, body, .. } => {
            if (200..300).contains(status) {
                ResponseClass::Ok
            } else {
                ResponseClass::Fail {
                    status: *status,
                    body: extract_error_message(body, *status),
                }
            }
        }
        UpstreamResponse::Stream { .. } => ResponseClass::Ok,
        UpstreamResponse::Transport(e)
            if matches!(
                e.kind,
                TransportErrorKind::NotContacted | TransportErrorKind::NoCredential
            ) =>
        {
            ResponseClass::Local {
                message: e.message.clone(),
                retry_after: e.retry_after,
            }
        }
        UpstreamResponse::Transport(e) => ResponseClass::Transport {
            timeout: matches!(e.kind, TransportErrorKind::Timeout),
            message: format!("{}: {}", transport_kind(e.kind), e.message),
        },
    }
}

fn transport_kind(kind: TransportErrorKind) -> &'static str {
    match kind {
        TransportErrorKind::Connect => "connect",
        TransportErrorKind::Timeout => "timeout",
        TransportErrorKind::NoCredential => "no-credential",
        TransportErrorKind::NotContacted => "not-contacted",
    }
}

/// Pull `error.message` out of an OpenAI-shaped error body, falling back to a
/// compact rendering so the classifier's text rules still see the provider's
/// own wording ("overloaded", "quota exceeded", …).
///
/// HTML error pages (auth walls, CDN blocks, captive portals) are replaced
/// with a clean sentence: raw markup in the client-facing error message is
/// useless to callers and leaks upstream page internals. Plain-text errors
/// pass through, capped.
fn extract_error_message(body: &serde_json::Value, status: u16) -> String {
    let clean = |s: &str| -> String {
        if s.trim_start().starts_with('<') {
            format!("upstream returned a non-JSON error response (HTTP {status})")
        } else {
            truncate(s)
        }
    };
    if let Some(m) = body.pointer("/error/message").and_then(|m| m.as_str()) {
        return clean(m);
    }
    if let Some(s) = body.as_str() {
        return clean(s);
    }
    truncate(&body.to_string())
}

fn truncate(s: &str) -> String {
    const MAX: usize = 300;
    if s.chars().count() <= MAX {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(MAX).collect();
        out.push('…');
        out
    }
}

#[cfg(test)]
mod tests;
