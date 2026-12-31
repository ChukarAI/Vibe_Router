//! Role assignment endpoint: GET /v1/assignment
//!
//! Tailored for orchestration tools (specifically Vibe Assembly). Returns live
//! role assignments (`boss`, `code`, `debug`, `chat`), their capability class,
//! context window, ticket size, and real-time availability/health status.
//!
//! Each role also carries an additive `readiness` evidence object:
//! what this router has actually observed about the assigned
//! route (last success / last error ages, retry-after), with
//! `basis` naming how the `status` is grounded. `never_observed`
//! means no successful outcome is on record at all — neither
//! in this process's health evidence nor in the persisted
//! usage aggregates (trailing 24h) — so the route is not known
//! to be down, but it is not proven either (a `last_error` may
//! still be reported). Persisted success alone (the restart
//! case: aggregates survive, health does not) grounds
//! `observed_success` with `last_success_age_secs: null` —
//! aggregates carry no timestamp, so the age stays unknown
//! rather than invented; a health-observed success keeps its
//! real age and wins over the aggregate. When a combo is
//! ready only through an untested member and the proven
//! member is cooling / rate-limited, the basis is
//! `observed_success_not_ready_member` with a null age: the
//! route that would serve now is not the proven one, so it
//! must not read as proven-ready (wave 86 batch C); a
//! multi-member combo's own-name aggregate success reads
//! the same way, since it may belong to any member (wave
//! 88 batch C). There is
//! no active probing behind it: evidence accrues from real
//! traffic only, and `status` / `offline_fallback_recommended`
//! semantics are unchanged by its presence. The operator
//! data-policy floor (`[strategy.data_policy]`) binds here
//! exactly as in the driver: only floor-eligible members
//! count toward status/readiness, unconfigured picks rank
//! eligible entries only, and a configured role with no
//! eligible member is `unavailable` with readiness basis
//! `data_policy_ineligible` — never `ready`. The operator
//! price-ceiling floor (`strategy.max_price_*_per_mtok`)
//! binds the same way, with basis
//! `price_ceiling_ineligible` when it is the excluding
//! floor. Member readiness is health AND
//! credential-servable (wave 90 batch B): a whole key
//! pool cooling reads `cooling` with the key reopen as
//! retry-after, and an unresolvable/empty credential
//! (including an unresolvable static header secret on a
//! keyless provider) reads `unavailable` status and
//! basis — the existing vocabulary, no new state —
//! never `ready` / `observed_success`. An aggregates
//! storage error grounds basis `evidence_unavailable`
//! (wave 90 incident batch D) when no health success is
//! on record: persisted success is unknown, not absent,
//! so it must not flip to `never_observed`; a genuine
//! zero-success read still reads `never_observed`.
//! Daily-budget exhaustion binds here exactly as in the
//! driver (wave 92 batch A): while over budget only
//! known-free members with no nonzero persisted rate
//! count toward status/readiness and unconfigured
//! picks, and a role with no such member is
//! `unavailable` with basis `daily_budget_exceeded` —
//! never plain `ready` on a paid route the driver would
//! refuse. Subscription alone does not pass the budget
//! gate, here or in the driver. An unconfigured pick
//! under `server.auto_free_only` that no free-eligible
//! route could fill likewise never reads plain `ready`:
//! status `unavailable`, basis `free_only_ineligible`
//! (configured roles are untouched; free-only is a
//! generation filter, not a driver gate).
//!
//! Each role also carries additive `tier` / `quality_score`
//! fields: the picked model's *stated* metadata (a combo's
//! advertised guarantee aggregation, an alias's target),
//! `null` when nothing stated them — never derived.
//! Unconfigured picks rank proven models (observed success:
//! health evidence or usage aggregates) ahead of every
//! never-observed candidate, whatever their stated tier;
//! configured roles are untouched. See `ranked_pick`.
//! The ranked list also carries bounded observed/role
//! augmentation (wave 82 batch C): undeclared passthrough
//! models with recorded aggregates, or named by a
//! configured role, join with unknown metadata under a
//! hard cap and the guardrail secret-shape screen, so a
//! proven passthrough route is rankable at all. See
//! `augment_advertised_models`.
//!
//! Cold-start discipline (wave 93 batch B): aggregates
//! and proven history fetch in parallel under one
//! shared 2s cold bound (a standing snapshot serves
//! stale immediately; past the bound the basis reads
//! `evidence_unavailable` while the flights land their
//! snapshots for the next poll, and serve start warms
//! both flights from boot). The registry re-lists after
//! the evidence waits, so catalog metadata landing
//! mid-wait is reflected in tier/quality. Concurrent
//! polls share one payload computation and the landed
//! payload serves sequential polls for a short stated
//! TTL (400ms, wave 94 batch B) unless readiness moved
//! since it was claimed, its synchronous segment runs
//! on a dedicated thread (wave 96 batch B: the shared
//! blocking pool queues behind storage scans), the
//! flight owns the computation and a slow compute
//! answers the last payload stale past a 2s wait bound,
//! credential verdicts judge in
//! parallel under one payload deadline (the
//! missing-provider second pass spends only the
//! remaining budget) with expired
//! verdicts stale-served behind a background refresh,
//! and health evidence batch-fetches under one lock
//! set. Each computation logs its phase durations and
//! cold/stale/fresh evidence state.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use serde_json::json;
use vibe_router_core::{
    DataPolicyRequirement, ModelInfo, ModelRegistry, PriceCeiling, QualityTier, Resolution,
};
use vibe_router_health::{ReadinessEvidence, Usability};
use vibe_router_providers::CredentialServability;
use vibe_router_routing::BudgetGate;
use vibe_router_storage::ModelUsageAggregate;

use crate::routes::{
    admin_error, check_auth_readonly_surface, offer_json, openai_error_code, reject_unknown_query,
    surface_of, Surface,
};
use crate::state::AppState;

/// Format a [`SystemTime`] as an ISO-8601 UTC string (e.g. `2026-10-05T12:00:00Z`)
/// with zero external dependencies.
pub fn format_iso8601(time: SystemTime) -> String {
    let duration = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    let total_secs = duration.as_secs();

    let sec = (total_secs % 60) as u32;
    let total_mins = total_secs / 60;
    let min = (total_mins % 60) as u32;
    let total_hours = total_mins / 60;
    let hour = (total_hours % 24) as u32;
    let mut days = (total_hours / 24) as i64;

    let mut year = 1970;
    loop {
        let leap = is_leap_year(year);
        let days_in_year = if leap { 366 } else { 365 };
        if days < days_in_year {
            break;
        }
        days -= days_in_year;
        year += 1;
    }
    let leap = is_leap_year(year);
    let days_in_months = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    let mut month = 1;
    for &dim in &days_in_months {
        if days < dim {
            break;
        }
        days -= dim;
        month += 1;
    }
    let day = days + 1;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}Z")
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

/// The base name assignment judges for a model string
/// (wave 140 batch B): a `:nitro` / `:floor` sort suffix
/// is a request modifier ingress strips before routing,
/// so a role carrying one on a declared model / combo /
/// alias must judge the base it sorts -
/// status, readiness, name, tier/quality, offer, and
/// context beside the bare spelling, not unavailable
/// with null metadata. Mirrors ingress exactly: a
/// literal declared suffixed name judges itself, and
/// a suffix on an unknown or chained base names
/// nothing ingress would serve, so it stands as
/// written and reads unavailable.
fn assignment_base_name(model_str: &str, state: &AppState) -> String {
    if state.registry.has_exact_model_name(model_str) {
        return model_str.to_string();
    }
    if let Some((base, _suffix)) = vibe_router_core::ModelSortSuffix::parse(model_str) {
        if state.registry.has_exact_model_name(base) {
            return base.to_string();
        }
    }
    model_str.to_string()
}

/// Resolvable concrete members behind a model string: an
/// alias resolves to its target first, a combo expands to
/// its concrete members, a concrete model is itself.
/// Empty = nothing resolvable.
///
/// Combo members mirror the driver's invalid-member rules
/// (wave 81 batch B): a stored member that is malformed
/// (no `provider/model` slash), names a combo or an
/// alias, or duplicates an earlier member is dropped,
/// exactly as `Registry::resolve` drops it when building
/// the candidate chain. Counting such a member here
/// reported a role ready through a route the driver
/// would never contact. A concrete member whose provider
/// is absent does not resolve and is likewise ignored.
fn resolvable_members(model_str: &str, state: &AppState) -> Vec<String> {
    let resolved = state
        .registry
        .resolve_alias(&assignment_base_name(model_str, state));
    if let Some(combo) = state.registry.combo(&resolved) {
        let mut seen: HashSet<&str> = HashSet::new();
        combo
            .models
            .iter()
            .filter(|m| {
                let malformed = match m.split_once('/') {
                    Some((provider, rest)) => provider.is_empty() || rest.is_empty(),
                    None => true,
                };
                !malformed
                    && state.registry.combo(m).is_none()
                    && state.registry.get_alias(m).is_none()
                    && seen.insert(m.as_str())
                    && matches!(state.registry.resolve(m), Ok(Resolution::Single(_)))
            })
            .cloned()
            .collect()
    } else if matches!(state.registry.resolve(&resolved), Ok(Resolution::Single(_))) {
        vec![resolved]
    } else {
        Vec::new()
    }
}

/// Split resolvable members into (all, floor-eligible) under
/// the operator data-policy floor (wave 40 audit A2: the
/// assignment endpoint ignored the floor, reporting roles
/// "ready" on providers the driver would never route to).
/// Eligibility is member-level, exactly like the driver's
/// candidate partition: a combo serves through its eligible
/// members, so one eligible member makes the role eligible
/// even when the combo's guarantee aggregation states
/// nothing. Policy is judged from the resolved candidate
/// (wave 81 batch B), like the price ceiling below: the
/// the registry list had no entry for a passthrough model
/// (operator-authored members are synthesized since wave
/// 82 batch C, observed ones augmented at the handler),
/// so a list-derived policy map read its provider's declared
/// policy as unknown and reported an eligible passthrough
/// role unavailable. A member resolving to a chain (or no
/// longer resolving) states no single policy or price:
/// ineligible under any non-empty floor or ceiling, the
/// same unknown-is-not-eligible rule.
fn floor_members(
    model_str: &str,
    state: &AppState,
    floor: &DataPolicyRequirement,
    ceiling: &PriceCeiling,
) -> (Vec<String>, Vec<String>, bool) {
    let members = resolvable_members(model_str, state);
    let mut policy_any = false;
    let eligible = members
        .iter()
        .filter(|m| match state.registry.resolve(m) {
            Ok(Resolution::Single(cand)) => {
                if floor.check(cand.data_policy.as_deref()).is_err() {
                    return false;
                }
                policy_any = true;
                ceiling
                    .check_judged(
                        cand.price_micros,
                        cand.persisted_rate_for_ceiling(),
                        cand.free,
                        cand.subscription && !cand.offer_blocks_known_free(),
                    )
                    .is_ok()
            }
            _ => {
                if floor.is_empty() {
                    policy_any = true;
                }
                floor.is_empty() && ceiling.is_empty()
            }
        })
        .cloned()
        .collect();
    (members, eligible, policy_any)
}

/// True when some resolvable member may serve under the
/// floor. An unresolvable model is not eligible.
fn floor_eligible_model(
    model_str: &str,
    state: &AppState,
    floor: &DataPolicyRequirement,
    ceiling: &PriceCeiling,
) -> bool {
    !floor_members(model_str, state, floor, ceiling).1.is_empty()
}

/// Known-free / subscription judgement for assignment
/// picks under `server.auto_free_only` (wave 89 batch B),
/// mirroring auto generation's unmetered rule: known-free
/// or operator-declared subscription, and no nonzero
/// persisted operator rate meter-billing it. Unknown price
/// is not free.
fn unmetered_info(
    state: &AppState,
    id: &str,
    free: Option<bool>,
    subscription: bool,
    offer_blocks_known_free: bool,
) -> bool {
    // Wave 94 batch E / wave 95 batch C: one-time credit
    // and unrecognized offer vocabulary are never
    // unmetered for free-only picks, regardless of
    // free/subscription claims beside them.
    !offer_blocks_known_free
        && (free == Some(true) || subscription)
        && !state
            .registry
            .persisted_rate(id.split_once('/').map_or("", |(p, _)| p), id)
            .is_some_and(|rate| rate.is_nonzero())
}

/// True when every resolvable member is unmetered (see
/// [`unmetered_info`]), judged from the resolved candidate
/// like the floors. A combo pick routes through any member,
/// so one paid/unknown member disqualifies the combo.
fn free_eligible_model(model_str: &str, state: &AppState) -> bool {
    let members = resolvable_members(model_str, state);
    !members.is_empty()
        && members.iter().all(|m| {
            matches!(state.registry.resolve(m), Ok(Resolution::Single(cand))
            if unmetered_info(
                state,
                m,
                cand.free,
                cand.subscription,
                cand.offer_blocks_known_free(),
            )
                && !cand.persisted_rate().is_some_and(|rate| rate.is_nonzero()))
        })
}

/// Known-free judgement for the daily-budget gate (wave
/// 92 batch A), mirroring the driver: only a known-free
/// member with no nonzero persisted operator rate may
/// serve while over budget. Subscription billing does
/// not pass the budget gate.
fn budget_eligible_member(state: &AppState, member: &str) -> bool {
    matches!(state.registry.resolve(member), Ok(Resolution::Single(cand))
        if cand.free == Some(true)
            && !cand.persisted_rate().is_some_and(|rate| rate.is_nonzero())
            && !state
                .registry
                .persisted_rate(member.split_once('/').map_or("", |(p, _)| p), member)
                .is_some_and(|rate| rate.is_nonzero()))
}

/// True when some resolvable member may serve while over
/// the daily budget. A combo serves through its
/// budget-eligible members exactly as the driver
/// partitions it, so one such member qualifies the
/// entry; its snapshot judges status from those members
/// alone.
fn budget_eligible_model(model_str: &str, state: &AppState) -> bool {
    resolvable_members(model_str, state)
        .iter()
        .any(|m| budget_eligible_member(state, m))
}

/// One consistent assignment snapshot for a model/combo
/// (wave 88 batch C): status, readiness, and the ranked-pick
/// proven verdict all derive from the same per-member health
/// evidence pass. They used to be three separate reads
/// (status peeks, readiness evidence, proven evidence), so a
/// member cooling or succeeding between them produced a torn
/// payload — status `ready` beside a cooling readiness, or a
/// ranked pick combining proven-from-one-member with
/// ready-from-another.
struct ModelSnapshot {
    /// Static status word: no clone on the ready check
    /// (wave 91 batch B).
    status: &'static str,
    readiness: serde_json::Value,
    /// Ranked-pick proven class. A combo ranks proven only
    /// when a *ready* eligible member is proven (health
    /// success or member aggregate), or a single-resolvable-
    /// member combo's own-name aggregate success stands
    /// behind its ready member: a split combo (proven member
    /// cooling, ready member untested) must not outrank a
    /// proven+ready single (wave 88 batch C). A single model
    /// keeps the historical rule — proven even while cooling,
    /// with the ready key ordering it inside the class.
    ranked_proven: bool,
}

/// Per-assignment-call credential verdict cache, keyed by
/// provider id (wave 90 batch B): judging a credential may
/// read secret files, and one assignment call snapshots
/// every advertised model — without the cache each model
/// of a provider re-read the same secrets. First verdict
/// per provider wins for the whole call, like the
/// snapshot cache beside it.
type CredentialCache = std::cell::RefCell<HashMap<String, CredentialServability>>;

/// Per-assignment-call health evidence cache, keyed by
/// member id (wave 93 batch B): members are judged in
/// one batched `evidence_many` pass (one circuits write
/// lock for the batch) instead of one `evidence` call
/// — one circuits write lock — per member per snapshot.
/// Prefetched for every member the payload may snapshot;
/// a member missed by the prefetch (catalog landed
/// mid-compute) batch-fetches with its snapshot's other
/// missing members on first use. First verdict per
/// member wins for the whole call, like the snapshot
/// cache beside it.
type EvidenceCache = std::cell::RefCell<HashMap<String, ReadinessEvidence>>;

/// Evidence for `members` through the per-call cache,
/// batch-fetching the missing ones in one lock set.
fn evidence_of(
    members: &[String],
    state: &AppState,
    cache: &EvidenceCache,
) -> Vec<ReadinessEvidence> {
    let missing: Vec<&str> = {
        let cache = cache.borrow();
        members
            .iter()
            .map(String::as_str)
            .filter(|m| !cache.contains_key(*m))
            .collect()
    };
    if !missing.is_empty() {
        // Exact-twin canonical health keys (wave 97
        // batch A): evidence recorded through one twin
        // judges the other, or assignment recommends a
        // cooling upstream under its second id.
        let health_keys: Vec<String> = missing
            .iter()
            .map(|member| state.registry.health_model_id(member))
            .collect();
        let health_refs: Vec<&str> = health_keys.iter().map(String::as_str).collect();
        let fetched = state.health.evidence_many(&health_refs);
        let mut cache = cache.borrow_mut();
        for (member, evidence) in missing.into_iter().zip(fetched) {
            cache.insert(member.to_string(), evidence);
        }
    }
    let cache = cache.borrow();
    members
        .iter()
        .map(|m| *cache.get(m).expect("evidence fetched above"))
        .collect()
}

fn credential_of(member: &str, state: &AppState, cache: &CredentialCache) -> CredentialServability {
    let provider_id = member.split('/').next().unwrap_or(member);
    if let Some(cached) = cache.borrow().get(provider_id) {
        return *cached;
    }
    // An absent provider states no credential verdict
    // (resolvable members have one; this is defensive).
    // Wave 158 batch B: this fallback judges a provider
    // the prefetch + missing-provider pass never
    // enumerated (a catalog landing mid-compute), so it
    // must not park the synchronous segment on the
    // pool's 2s cold wait, serially per such provider,
    // outside the payload credential deadline the
    // parallel passes share. Known verdicts judge
    // inline; a cold verdict reads Unavailable for
    // this payload, exactly the deadline-miss verdict,
    // while its claimed background refresh lands the
    // true verdict for the next payload.
    let verdict =
        state
            .registry
            .provider(provider_id)
            .map_or(CredentialServability::Servable, |provider| {
                provider
                    .credential_servability_known_nonblocking()
                    .unwrap_or(CredentialServability::Unavailable)
            });
    cache.borrow_mut().insert(provider_id.to_string(), verdict);
    verdict
}

/// Total deadline for one parallel credential-verdict
/// pass (wave 93 batch B): cold secret-file verdicts
/// park up to the pool's 2s cold wait each, and judging
/// providers sequentially in the snapshot scan stacked
/// that per provider. Verdicts now judge in parallel
/// under this one deadline; a provider whose verdict
/// has not landed by it reads `Unavailable` for this
/// payload (the same verdict a cold-wait expiry always
/// gave) while its background refresh lands for the
/// next poll. Expired verdicts never reach this wait:
/// the pool stale-serves them with a background
/// refresh.
const CREDENTIAL_JUDGE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(2);
/// Parallelism cap for one credential pass: catalogs
/// carry hundreds of providers, and a thread per
/// provider per poll is its own herd. Batches judge
/// under the shared deadline; providers past the
/// deadline read `Unavailable` for this payload.
/// Wave 104 batch B: 64 -> 16, and known verdicts no
/// longer reach this pass at all (see
/// [`prefetch_credentials`]) — under CPU saturation
/// (live 2026-12-24 22:55 Tehran, load ~17,
/// assignment compute 4.4s) spawning a judge thread
/// per provider per compute fed the saturation that
/// was starving the payload.
const CREDENTIAL_JUDGE_BATCH: usize = 16;
/// Judge threads currently running, across every
/// payload compute (wave 164 batch B): the batch cap
/// above bound one pass, but concurrent computes
/// (assignment + models + admin surfaces re-judging
/// the same cold providers while their refresh claim
/// stands wedged) each spawned a full batch parking
/// on the same cold wait - the wave-104 herd
/// multiplied by computes (plant: 4 concurrent passes
/// peaked at 64 judge threads). One batch globally;
/// a provider past the cap reads `Unavailable` for
/// this payload, exactly as a deadline miss does,
/// while the standing refresh lands for the next.
static CREDENTIAL_JUDGE_THREADS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// One claimed judge slot; dropping it (judge return,
/// panic, or spawn failure) frees the global cap.
struct CredentialJudgeSlot;

impl CredentialJudgeSlot {
    /// Claim a slot, waiting on this (already existing)
    /// compute thread for one to free until `deadline`:
    /// a concurrent compute's judges parking on a cold
    /// wait must not flip this payload's fast verdicts
    /// Unavailable on contact, and waiting mints no
    /// thread. Past the deadline the provider reads
    /// Unavailable, exactly as a deadline miss does.
    fn claim_by(deadline: std::time::Instant) -> Option<Self> {
        loop {
            if let Some(slot) = Self::claim() {
                return Some(slot);
            }
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return None;
            }
            std::thread::sleep(remaining.min(std::time::Duration::from_millis(2)));
        }
    }

    fn claim() -> Option<Self> {
        let mut running = CREDENTIAL_JUDGE_THREADS.load(std::sync::atomic::Ordering::Relaxed);
        loop {
            if running >= CREDENTIAL_JUDGE_BATCH {
                return None;
            }
            match CREDENTIAL_JUDGE_THREADS.compare_exchange_weak(
                running,
                running + 1,
                std::sync::atomic::Ordering::Relaxed,
                std::sync::atomic::Ordering::Relaxed,
            ) {
                Ok(_) => return Some(Self),
                Err(actual) => running = actual,
            }
        }
    }
}

impl Drop for CredentialJudgeSlot {
    fn drop(&mut self) {
        CREDENTIAL_JUDGE_THREADS.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Judge credential verdicts for `provider_ids` in
/// parallel under one total `deadline` (wave 93 batch
/// B), returning a verdict for every id. `judge` runs
/// on detached threads; a verdict that misses the
/// deadline is `Unavailable` here and lands in the
/// pool's verdict cache for the next poll. Only the
/// verdict enum crosses back — secret values are never
/// read, cached, or logged by this pass.
fn judge_credentials_parallel(
    provider_ids: Vec<String>,
    deadline: std::time::Duration,
    judge: impl Fn(&str) -> CredentialServability + Send + Sync + 'static,
) -> HashMap<String, CredentialServability> {
    let judge = Arc::new(judge);
    let mut verdicts: HashMap<String, CredentialServability> =
        HashMap::with_capacity(provider_ids.len());
    let started = std::time::Instant::now();
    for batch in provider_ids.chunks(CREDENTIAL_JUDGE_BATCH) {
        let remaining = deadline.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            for id in batch {
                verdicts.insert(id.clone(), CredentialServability::Unavailable);
            }
            continue;
        }
        let (tx, rx) = std::sync::mpsc::channel::<(String, CredentialServability)>();
        for id in batch {
            // Global judge cap (wave 164 batch B): past
            // it no thread spawns and the provider reads
            // Unavailable for this payload (see
            // `CREDENTIAL_JUDGE_THREADS`).
            let Some(slot) = CredentialJudgeSlot::claim_by(started + deadline) else {
                verdicts.insert(id.clone(), CredentialServability::Unavailable);
                continue;
            };
            let tx = tx.clone();
            let judge = judge.clone();
            let judge_id = id.clone();
            let spawned = std::thread::Builder::new()
                .name("credential-judge".to_string())
                .spawn(move || {
                    let _slot = slot;
                    let verdict = judge(&judge_id);
                    let _ = tx.send((judge_id, verdict));
                });
            if spawned.is_err() {
                verdicts.insert(id.clone(), CredentialServability::Unavailable);
            }
        }
        drop(tx);
        // The pass deadline itself, not now + remaining
        // (wave 165 batch B, the wave-164 residual):
        // claiming a global slot can spend most of the
        // remaining budget waiting for a concurrent
        // compute's judges, and recomputing the recv
        // bound after that wait stacked a second full
        // budget behind it - the payload rode a judge
        // spawned just inside its credential deadline
        // for another whole deadline (plant: a 600ms
        // pass returned at 1.001s). A verdict landing
        // past the pass deadline reads Unavailable,
        // exactly as a deadline miss always did.
        let batch_deadline = started + deadline;
        let target = verdicts.len()
            + batch
                .iter()
                .filter(|id| !verdicts.contains_key(*id))
                .count();
        while verdicts.len() < target {
            let wait = batch_deadline.saturating_duration_since(std::time::Instant::now());
            if wait.is_zero() {
                break;
            }
            match rx.recv_timeout(wait) {
                Ok((id, verdict)) => {
                    verdicts.insert(id, verdict);
                }
                Err(_) => break,
            }
        }
        for id in batch {
            verdicts
                .entry(id.clone())
                .or_insert(CredentialServability::Unavailable);
        }
    }
    verdicts
}

/// Provider ids whose credential verdicts a payload
/// over `model_ids` may snapshot: every resolvable
/// member's provider, deduplicated, role members first
/// is the caller's ordering concern — here list order
/// stands.
fn credential_provider_ids(model_ids: &[String], state: &AppState) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut providers = Vec::new();
    for model in model_ids {
        for member in resolvable_members(model, state) {
            let provider = member.split('/').next().unwrap_or(&member).to_string();
            if seen.insert(provider.clone()) {
                providers.push(provider);
            }
        }
    }
    providers
}

/// Credential judging order for one payload (wave 96
/// batch B): configured role models first, then the
/// listed models in list order, deduplicated. Judging
/// runs in batches under one deadline and providers
/// past it read `Unavailable` for the payload, so list
/// order alone let a large catalog's tail push the
/// role routes' own providers past the deadline under
/// load — the roles flipped unavailable while their
/// routes served. Role verdicts now judge in the first
/// batch; the deadline expiry lands on catalog tail
/// providers, whose snapshots degrade for one payload.
fn prioritized_credential_model_ids(role_names: &[String], listed_ids: Vec<String>) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut ordered = Vec::with_capacity(role_names.len() + listed_ids.len());
    for id in role_names.iter().cloned().chain(listed_ids) {
        if seen.insert(id.clone()) {
            ordered.push(id);
        }
    }
    ordered
}

/// Prefetch credential verdicts for `provider_ids` into
/// a fresh cache, judged in parallel under the payload
/// credential `deadline` (wave 93 batch B; one deadline
/// per payload, wave 94 batch B). Runs on the blocking
/// pool beside the evidence wait so a cold secret
/// filesystem overlaps the cold evidence bound instead
/// of stacking behind it. The missing-provider second
/// pass in the sync segment spends only the budget
/// remaining to the same deadline — a fresh
/// [`CREDENTIAL_JUDGE_DEADLINE`] there stacked a second
/// 2s behind the first, so the cold cap was not a
/// payload bound at all. Past the deadline every
/// missing provider reads `Unavailable` for this
/// payload (its background refresh lands for the next
/// poll), exactly like a cold-wait expiry.
/// Credential verdicts prefetched beside the evidence
/// wait plus the payload deadline they were judged
/// under (wave 94 batch B): the sync segment's
/// missing-provider pass spends only the remaining
/// budget to the same deadline.
struct CredentialPrefetch {
    verdicts: HashMap<String, CredentialServability>,
    deadline: std::time::Instant,
}

fn prefetch_credentials(
    state: &AppState,
    provider_ids: Vec<String>,
    deadline: std::time::Instant,
) -> HashMap<String, CredentialServability> {
    let registry = state.registry.clone();
    // Known verdicts judge inline on this dedicated
    // thread (wave 104 batch B): warm env/literal/
    // cached-file verdicts are lookups, and spawning a
    // judge thread per provider per compute (batch 64)
    // added a thread herd to the CPU saturation that
    // was already starving assignment (live
    // 2026-12-24 22:55 Tehran). Only cold file
    // verdicts — unknown, refresh claimed by the
    // known pass — spend judge threads, in the same
    // role-first order, under the same deadline.
    // Wave 115 batch B: an expired deadline still
    // judges the known verdicts inline (lookups, no
    // file IO, no judge threads) and reads only the
    // unknown remainder Unavailable. The old expired
    // arm returned Unavailable for every provider, so
    // a prefetch thread starved past its deadline
    // under saturation flipped every role unavailable
    // for the payload even though every verdict was
    // warm in cache.
    let mut verdicts: HashMap<String, CredentialServability> =
        HashMap::with_capacity(provider_ids.len());
    let mut unknown: Vec<String> = Vec::new();
    for id in provider_ids {
        match registry.provider(&id) {
            None => {
                verdicts.insert(id, CredentialServability::Servable);
            }
            Some(provider) => match provider.credential_servability_known_nonblocking() {
                Some(verdict) => {
                    verdicts.insert(id, verdict);
                }
                None => unknown.push(id),
            },
        }
    }
    if !unknown.is_empty() {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            // Past the deadline no cold wait starts
            // (wave 94 batch B): unknown verdicts read
            // Unavailable for this payload while their
            // background refresh lands for the next.
            verdicts.extend(
                unknown
                    .into_iter()
                    .map(|id| (id, CredentialServability::Unavailable)),
            );
            return verdicts;
        }
        verdicts.extend(judge_credentials_parallel(unknown, remaining, move |id| {
            registry
                .provider(id)
                .map_or(CredentialServability::Servable, |provider| {
                    provider.credential_servability()
                })
        }));
    }
    verdicts
}

/// One member's effective readiness state (wave 90 batch
/// B): health usability AND credential servability. A
/// member is ready only when both admit; a whole-pool
/// key cooldown is `Cooling` with its reopen (maxed with
/// any health reopen), an unresolvable/empty credential
/// is `Unavailable` (no expiry fixes it — the existing
/// `unavailable` status/basis vocabulary, so consumers
/// need no new state to tell "not ready"; the remedy is
/// fixing the secret, which the basis deliberately does
/// not spell out beyond unavailable).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MemberState {
    Ready,
    RateLimited(std::time::Duration),
    Cooling(std::time::Duration),
    Unavailable,
}

fn member_state(evidence: &ReadinessEvidence, credential: CredentialServability) -> MemberState {
    match credential {
        CredentialServability::Unavailable => MemberState::Unavailable,
        CredentialServability::Servable => match evidence.usability {
            Usability::Ready => MemberState::Ready,
            Usability::RateLimited(_) => {
                MemberState::RateLimited(evidence.cooldown_remaining.unwrap_or_default())
            }
            Usability::Cooldown(_) => {
                MemberState::Cooling(evidence.cooldown_remaining.unwrap_or_default())
            }
        },
        CredentialServability::Cooling(key_reopen) => {
            // The member reopens when both gates reopen.
            let reopen = evidence
                .cooldown_remaining
                .map_or(key_reopen, |health| health.max(key_reopen));
            match evidence.usability {
                Usability::RateLimited(_) => MemberState::RateLimited(reopen),
                Usability::Ready | Usability::Cooldown(_) => MemberState::Cooling(reopen),
            }
        }
    }
}

/// Operator gates one snapshot judges members against,
/// read once per assignment call: data-policy floor,
/// price ceiling, and daily-budget exhaustion (wave 92
/// batch A).
struct SnapshotGates<'a> {
    floor: &'a DataPolicyRequirement,
    ceiling: &'a PriceCeiling,
    over_budget: bool,
}

/// Persisted success evidence one snapshot judges against:
/// the trailing-24h aggregates (recent measured outcomes)
/// plus the all-history proven key set (wave 92 batch B).
/// Proven is the union — a route whose last success aged
/// past the measured window, or whose health evidence a
/// restart cleared, stays proven while usage history
/// exists. `available` is false when either fetch failed
/// cold: persisted success is then unknown, and the
/// readiness basis must read `evidence_unavailable`, never
/// `never_observed`.
struct SnapshotEvidence<'a> {
    aggregates: &'a HashMap<String, ModelUsageAggregate>,
    proven_history: &'a HashSet<String>,
    available: bool,
}

fn model_snapshot(
    model_str: &str,
    state: &AppState,
    gates: &SnapshotGates<'_>,
    persisted: &SnapshotEvidence<'_>,
    credential_cache: &CredentialCache,
    evidence_cache: &EvidenceCache,
) -> ModelSnapshot {
    // Judge the sort-suffix base (wave 140 batch B):
    // usage rows and health book the base ingress
    // routed, never the suffixed spelling.
    let base_name = assignment_base_name(model_str, state);
    let model_str = base_name.as_str();
    let aggregates = persisted.aggregates;
    let aggregates_available = persisted.available;
    let SnapshotGates {
        floor,
        ceiling,
        over_budget,
    } = *gates;
    let unavailable = |basis: &str| ModelSnapshot {
        status: "unavailable",
        readiness: readiness_json(basis, None, None, None),
        ranked_proven: false,
    };
    let (members, eligible, policy_any) = floor_members(model_str, state, floor, ceiling);
    if members.is_empty() {
        return unavailable("unavailable");
    }
    if eligible.is_empty() {
        // Resolvable but every member is excluded by an
        // operator floor: a distinct honest basis naming the
        // excluding floor, so an orchestrator can tell "fix
        // the declaration/floor/ceiling" from "provider
        // down". Evidence from ineligible members is not
        // reported — that route will never serve under the
        // floor. Data policy is judged first, like the
        // driver gates.
        return unavailable(if policy_any {
            "price_ceiling_ineligible"
        } else {
            "data_policy_ineligible"
        });
    }
    let resolvable_len = members.len();
    let members = if over_budget {
        // Daily-budget exhaustion (wave 92 batch A): only
        // known-free, non-nonzero-rate members may serve,
        // exactly the driver's partition. No such member
        // is unavailable with the budget basis, never
        // plain ready on a route the driver would refuse;
        // evidence from budget-ineligible members is not
        // reported, like the floors above.
        let budget_members: Vec<String> = eligible
            .into_iter()
            .filter(|m| budget_eligible_member(state, m))
            .collect();
        if budget_members.is_empty() {
            return unavailable("daily_budget_exceeded");
        }
        budget_members
    } else {
        eligible
    };
    let evidence: Vec<ReadinessEvidence> = evidence_of(&members, state, evidence_cache);
    // Member ready = health AND credential-servable (wave
    // 90 batch B): a dead key pool read ready /
    // observed_success on health alone.
    let states: Vec<MemberState> = members
        .iter()
        .zip(&evidence)
        .map(|(m, e)| member_state(e, credential_of(m, state, credential_cache)))
        .collect();
    let is_ready = |state: &MemberState| matches!(state, MemberState::Ready);
    let status = if states.iter().any(is_ready) {
        "ready"
    } else if states
        .iter()
        .any(|s| matches!(s, MemberState::RateLimited(_)))
    {
        "rate_limited"
    } else if states.iter().any(|s| matches!(s, MemberState::Cooling(_))) {
        "cooling"
    } else {
        "unavailable"
    };

    // Persisted success judges the exact-twin identity
    // (wave 132 batch B): usage rows book the raw served
    // id, so success under one twin must ground the
    // other twin's same model after a restart, exactly
    // as shared health does in-process (wave 97) -
    // otherwise one twin reads observed_success and
    // the other never_observed on the same account.
    // A combo/alias name is never twin-expanded: its
    // own-name success is its own.
    let aggregate_proven = |id: &str| {
        let proven = |candidate: &str| {
            aggregates
                .get(candidate)
                .is_some_and(|a| a.success_samples >= 1)
                || persisted.proven_history.contains(candidate)
        };
        if state.registry.combo(id).is_some() || state.registry.get_alias(id).is_some() {
            proven(id)
        } else {
            state.registry.any_exact_twin_model(id, proven)
        }
    };
    let persisted_own = aggregate_proven(model_str);
    // Own-name aggregate success proves a ready member only
    // when one resolvable member could have served it. A
    // multi-member combo's own-name success may belong to
    // any member, so after a restart it must not resurrect
    // proven-ready for an untested ready member (wave 88
    // batch C); it still counts as observed-somewhere for
    // the not-ready-member basis.
    let own_proves_ready = persisted_own && resolvable_len == 1;
    let member_proven =
        |m: &String, e: &ReadinessEvidence| aggregate_proven(m) || e.last_success_age.is_some();
    let ready_member_proven = members
        .iter()
        .zip(&evidence)
        .zip(&states)
        .any(|((m, e), s)| is_ready(s) && member_proven(m, e));
    let is_combo = state
        .registry
        .combo(&state.registry.resolve_alias(model_str))
        .is_some();
    let ranked_proven = if is_combo {
        ready_member_proven || (own_proves_ready && states.iter().any(is_ready))
    } else {
        persisted_own
            || members
                .iter()
                .zip(&evidence)
                .any(|(m, e)| member_proven(m, e))
    };
    // Wave 91 batch A (M4): a proven route whose every
    // eligible member is credential-unavailable must not
    // outrank a ready unproven route. Merely cooling
    // (health or key pool) keeps the historical proven
    // rank; unavailable has no expiry that fixes it.
    let ranked_proven = ranked_proven
        && !states
            .iter()
            .all(|state| matches!(state, MemberState::Unavailable));

    let ready: Vec<&ReadinessEvidence> = evidence
        .iter()
        .zip(&states)
        .filter(|(_, s)| is_ready(s))
        .map(|(e, _)| e)
        .collect();
    let freshest_success =
        |pool: &[&ReadinessEvidence]| pool.iter().filter_map(|e| e.last_success_age).min();
    let last_error = evidence
        .iter()
        .filter_map(|e| e.last_error)
        .min_by_key(|(_, age)| *age);
    let readiness = if !ready.is_empty() {
        // Ready now: no retry-after (a route can serve), and the
        // basis distinguishes a proven route from an untested one.
        let ready_success = freshest_success(&ready);
        let any_success = freshest_success(&evidence.iter().collect::<Vec<_>>());
        // Persisted success (wave 78 batch E): after a restart
        // health has observed nothing, but the usage aggregates
        // remember successes — basis must not read
        // never_observed for a route that demonstrably served.
        // Wave 86 batch C: the expansion is split by readiness
        // — an aggregate belonging only to a non-ready member
        // does not prove the ready route. Wave 88 batch C:
        // a multi-member combo's own-name aggregate does not
        // either (see `own_proves_ready`).
        let persisted_ready = own_proves_ready
            || members
                .iter()
                .zip(&states)
                .any(|(m, s)| is_ready(s) && aggregate_proven(m));
        let persisted_any = persisted_own || members.iter().any(|m| aggregate_proven(m));
        let (basis, age) = match ready_success {
            Some(age) => ("observed_success", Some(age)),
            // Aggregate-only success on a ready member (or a
            // single-member model's own name): observed, age
            // unknown. Judged before the not-ready-member
            // arms: a ready member proven by aggregate is
            // proven-ready even when a cooling member also
            // has health success on record.
            None if persisted_ready => ("observed_success", None),
            // No ready member has succeeded, but a non-ready
            // one has (health or aggregate, own-name
            // included): success was observed, just not on a
            // currently-ready route. Distinct basis, and the
            // age stays null — it is the ready members' age,
            // and they have none (wave 86 batch C).
            None if any_success.is_some() || persisted_any => {
                ("observed_success_not_ready_member", None)
            }
            // Aggregates unavailable (wave 90 incident
            // batch D): persisted success is unknown, not
            // absent — never_observed would flip a proven
            // route to untested on a storage error. A
            // genuine zero-success read still lands in
            // never_observed below.
            None if !aggregates_available => ("evidence_unavailable", None),
            None => ("never_observed", None),
        };
        readiness_json(basis, age, last_error, None)
    } else {
        // Nothing ready. Status precedence (rate_limited
        // before cooling) mirrors the status above; the
        // retry-after is the soonest reopening among members
        // in that state.
        let soonest = |want_rate_limited: bool| {
            states
                .iter()
                .filter_map(|s| match s {
                    MemberState::RateLimited(retry) if want_rate_limited => Some(*retry),
                    MemberState::Cooling(retry) if !want_rate_limited => Some(*retry),
                    _ => None,
                })
                .min()
        };
        let any_success = freshest_success(&evidence.iter().collect::<Vec<_>>());
        if let Some(retry) = soonest(true) {
            readiness_json("rate_limited", any_success, last_error, Some(retry))
        } else if let Some(retry) = soonest(false) {
            readiness_json("cooling", any_success, last_error, Some(retry))
        } else {
            // Credential-unavailable (or defensively, no
            // state at all): the existing unavailable basis;
            // observed evidence still rides along.
            readiness_json("unavailable", any_success, last_error, None)
        }
    };
    ModelSnapshot {
        status,
        readiness,
        ranked_proven,
    }
}

/// Query the live health status of a model (either a combo or a single model)
/// without consuming rate-limit tokens (uses `health.peek`).
///
/// Existence is checked before health: `health.peek` reports `Ready`
/// for a model it has never seen, so an unresolvable name (empty
/// registry placeholder, configured role pointing nowhere, combo
/// member whose provider is gone) would otherwise fabricate a
/// "ready" assignment. Combo members that do not resolve are
/// ignored; a combo with no resolvable member is unavailable.
/// The operator data-policy floor applies the same way: only
/// floor-eligible members count, and a model whose members
/// are all floor-ineligible is unavailable, never ready.
pub fn get_model_status(
    model_str: &str,
    state: &AppState,
    floor: &DataPolicyRequirement,
    ceiling: &PriceCeiling,
) -> String {
    model_snapshot(
        model_str,
        state,
        &SnapshotGates {
            floor,
            ceiling,
            over_budget: state.budget.over_budget(),
        },
        &SnapshotEvidence {
            aggregates: &HashMap::new(),
            proven_history: &HashSet::new(),
            available: true,
        },
        &CredentialCache::default(),
        &EvidenceCache::default(),
    )
    .status
    .to_string()
}

/// Readiness evidence for a model or combo (see module docs):
/// the additive `readiness` object each role carries. Combo
/// rules: the last-success age is the freshest among *ready*
/// members (the route that would actually serve); `never_observed`
/// requires at least one ready member and no observed success on
/// any eligible member — health evidence or persisted usage
/// aggregates (`success_samples >= 1`). Aggregate-only
/// success grounds `observed_success` with a null age — but
/// only when it belongs to a ready member (or a
/// single-resolvable-member model's own name): success proven
/// solely on a cooling / rate-limited member, or booked under
/// a multi-member combo's own name, while the ready member is
/// untested is `observed_success_not_ready_member` with a
/// null age, never proven-ready (wave 86 batch C, wave 88
/// batch C). A cooling / rate-limited combo reports
/// the soonest member reopening as `retry_after_secs`. The last
/// error is the freshest across resolvable members. Unknowns are
/// null, never zero. An unresolvable model/combo is
/// `unavailable` with every field null.
pub fn get_model_readiness(
    model_str: &str,
    state: &AppState,
    floor: &DataPolicyRequirement,
    ceiling: &PriceCeiling,
    aggregates: &HashMap<String, ModelUsageAggregate>,
    proven_history: &HashSet<String>,
) -> serde_json::Value {
    model_snapshot(
        model_str,
        state,
        &SnapshotGates {
            floor,
            ceiling,
            over_budget: state.budget.over_budget(),
        },
        &SnapshotEvidence {
            aggregates,
            proven_history,
            available: true,
        },
        &CredentialCache::default(),
        &EvidenceCache::default(),
    )
    .readiness
}

/// Assemble the `readiness` object. Ages floor to whole seconds
/// (the evidence is at least that old); retry-after ceils, so a
/// sub-second reopening never reads as "retry now" (0).
fn readiness_json(
    basis: &str,
    last_success_age: Option<std::time::Duration>,
    last_error: Option<(u16, std::time::Duration)>,
    retry_after: Option<std::time::Duration>,
) -> serde_json::Value {
    json!({
        "basis": basis,
        "last_success_age_secs": last_success_age.map(|d| d.as_secs()),
        "last_error_status": last_error.map(|(status, _)| status),
        "last_error_age_secs": last_error.map(|(_, age)| age.as_secs()),
        // Ceil on sub-second nanos, not millis (wave 130
        // batch B): as_millis().div_ceil(1000) floored a
        // sub-millisecond reopening (and the defensive
        // zero) to 0, reading as "retry now" while the
        // status still said cooling.
        "retry_after_secs": retry_after.map(|d| {
            d.as_secs()
                .saturating_add(u64::from(d.subsec_nanos() > 0))
                .max(1)
        }),
    })
}

/// Resolve context window for a model, combo, or alias. Aliases
/// resolve to their target first — exactly as status/readiness
/// do — so an alias role reports the target's stated window
/// instead of the boss/code default (or null). A combo's
/// context is the minimum over its *eligible* members with a
/// known context (min-known): failover may land on any member
/// that can actually serve, so the first member's window
/// overstates what the combo can guarantee — the old
/// first-known rule did exactly that. Members the driver
/// drops (malformed, alias/combo members, duplicates,
/// absent providers) and floor/ceiling-ineligible members
/// never serve, so they must not lower the figure either
/// (wave 88 batch C: recursion through an alias member's
/// small window understated the combo). Members with unknown
/// context do not lower the figure (unknown is not zero), so
/// this is a lower bound over known eligible members, not a
/// guarantee over all of them; `None` when no eligible
/// member is known (or none is eligible).
pub fn resolve_context_window(model_str: &str, state: &AppState) -> Option<u32> {
    resolve_context_window_eligible(
        model_str,
        state,
        &DataPolicyRequirement::default(),
        &PriceCeiling::default(),
    )
}

fn resolve_context_window_eligible(
    model_str: &str,
    state: &AppState,
    floor: &DataPolicyRequirement,
    ceiling: &PriceCeiling,
) -> Option<u32> {
    let (_members, eligible, _policy_any) = floor_members(model_str, state, floor, ceiling);
    combo_context_min(eligible.iter().map(|m| resolve_model_context(m, state)))
}

/// Minimum of the known values, `None` when none are known.
fn combo_context_min(values: impl Iterator<Item = Option<u32>>) -> Option<u32> {
    values.flatten().min()
}

/// This concrete model plus its exact twins (same
/// endpoint, presentation, and keys, or the same
/// keyless endpoint - wave 97 identity), itself first
/// and the twins sorted so a metadata fill below is
/// deterministic however the registry map iterates.
/// A combo/alias name has no twins and stands alone.
fn exact_twin_ids(state: &AppState, model_str: &str) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    state.registry.any_exact_twin_model(model_str, |candidate| {
        ids.push(candidate.to_string());
        false
    });
    if ids.len() > 1 {
        ids[1..].sort();
    }
    ids
}

fn resolve_model_context(model_str: &str, state: &AppState) -> Option<u32> {
    // Twin fill (wave 144 batch B): the context window
    // is the model's, and exact twins are the same
    // account serving it, so a window stated under one
    // twin fills the other's unknown - the bare twin
    // read the boss/code default beside its twin's
    // stated window. Its own stated window still wins.
    exact_twin_ids(state, model_str).iter().find_map(|id| {
        let (provider_id, model_id) = id.split_once('/')?;
        let provider = state.registry.provider(provider_id)?;
        provider
            .models
            .iter()
            .find(|m| m.id == model_id)
            .and_then(|spec| spec.context)
    })
}

/// Hard cap on handler-augmented model entries (wave 82
/// batch C): configured role names plus observed aggregate
/// keys that resolve Single but are not already listed
/// (undeclared passthrough models chat serves). Client-
/// minted names are never republished wholesale: at most
/// this many augmented entries join the advertised list,
/// role names first (operator-authored), then observed
/// names by success samples, samples, id — so the proven
/// routes a ranked pick needs survive the cap.
pub(crate) const AUGMENTED_MODEL_CAP: usize = 64;

/// Hard cap on observed candidates *examined* for
/// augmentation (wave 92 batch B): the aggregates map is
/// keyed by client-minted model names, so its size is
/// client-controlled, and screening (guardrail PII scan
/// plus registry resolve) ran per candidate until 64 were
/// added — a map of mostly-unresolvable names made
/// every assignment/models poll screen all of them.
/// Only the top this many observed names by success
/// samples are examined (selected without a full sort);
/// a resolvable name ranked below the bound while the
/// examined names fail screening/resolution is omitted
/// — stated trade, the proven routes rank first by
/// construction. Configured role names (operator-
/// authored, at most four) are always examined and do
/// not count against the bound. The aggregates query
/// itself is not truncated: listed models' measured
/// figures need their rows wherever they rank.
pub(crate) const AUGMENT_EXAMINED_CAP: usize = 512;

/// Configured role model names in role order, for
/// augmentation (see [`augment_advertised_models`]).
pub(crate) fn configured_role_model_names(
    roles: &Option<vibe_router_config::RolesConfig>,
) -> Vec<String> {
    let Some(roles) = roles else {
        return Vec::new();
    };
    [
        roles.boss.as_ref(),
        roles.code.as_ref(),
        roles.debug.as_ref(),
        roles.chat.as_ref(),
    ]
    .into_iter()
    .flatten()
    .map(|role| role.model.clone())
    .collect()
}

/// Augment an advertised model list with bounded
/// observed/role names (wave 82 batch C), shared by
/// assignment ranking and `/v1/models` (+ retrieve, which
/// reads the same build) so the surfaces cannot drift:
/// a passthrough model chat demonstrably served was
/// invisible to all three while a never-observed declared
/// model outranked it.
///
/// Sources are configured role names and usage-aggregate
/// keys only — never health alone (a health entry is
/// client-mintable with no recorded outcome behind it).
/// A name joins only when it resolves Single as itself
/// (an alias/combo key is already listed under its own
/// name; a sort-suffixed spelling is a request modifier,
/// not a catalog entry), passes the guardrail secret-shape
/// screen (the same PII scan the model id gets at
/// ingress; a secret-shaped minted name is never
/// republished, and screening runs before the cap so it
/// never consumes a slot), and the hard cap
/// ([`AUGMENTED_MODEL_CAP`]) has room. Metadata is
/// unknown except the serving provider's declared data
/// policy and subscription, copied from the resolved
/// candidate exactly as resolution carries them.
pub(crate) fn augment_advertised_models(
    list: &mut Vec<ModelInfo>,
    state: &AppState,
    aggregates: &HashMap<String, ModelUsageAggregate>,
    proven_history: &HashSet<String>,
    role_names: &[String],
) {
    let mut seen: HashSet<String> = list.iter().map(|m| m.id.clone()).collect();
    // Observed candidates: trailing-24h aggregate keys plus
    // all-history proven keys (wave 92 batch B), so a
    // passthrough route proven only by older usage stays
    // advertised/rankable instead of evaporating with the
    // measured window. A history-only name ranks as one
    // success sample — its true count is not stated here,
    // and inventing more would outrank measured routes on
    // fabricated evidence.
    let mut observed: Vec<(&str, u64, u64)> = aggregates
        .values()
        .map(|a| (a.model.as_str(), a.success_samples, a.samples))
        .chain(
            proven_history
                .iter()
                .filter(|name| !aggregates.contains_key(name.as_str()))
                .map(|name| (name.as_str(), 1, 1)),
        )
        .collect();
    // Top-K selection without sorting the whole
    // client-sized map (wave 92 batch B): partition at
    // the examined bound, sort only the examined head.
    let rank = |a: &(&str, u64, u64), b: &(&str, u64, u64)| {
        b.1.cmp(&a.1)
            .then_with(|| b.2.cmp(&a.2))
            .then_with(|| a.0.cmp(b.0))
    };
    if observed.len() > AUGMENT_EXAMINED_CAP {
        observed.select_nth_unstable_by(AUGMENT_EXAMINED_CAP - 1, rank);
        observed.truncate(AUGMENT_EXAMINED_CAP);
    }
    observed.sort_by(rank);
    let candidates = role_names
        .iter()
        .map(String::as_str)
        .chain(observed.iter().map(|(name, _, _)| *name));
    let mut added = 0usize;
    for name in candidates {
        if added >= AUGMENTED_MODEL_CAP {
            break;
        }
        if seen.contains(name) {
            continue;
        }
        // A sort-suffixed spelling is a request modifier,
        // not a catalog entry (its base is listed / observed
        // under its own name); never republish the variant.
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(":nitro") || lower.ends_with(":floor") {
            continue;
        }
        // Guardrail secret-shape screen, PII-only like the
        // model-id ingress scan, warn action (count only;
        // the name is dropped, never rewritten or logged).
        let mut screened = name.to_string();
        let stats = vibe_router_translate::apply_guardrails_text(
            &mut screened,
            &vibe_router_translate::GuardrailsConfig {
                scan_pii: true,
                pii_action: vibe_router_translate::PiiAction::Warn,
                scan_injection: false,
                injection_action: vibe_router_translate::InjectionAction::Warn,
            },
        );
        if stats.pii_total() > 0 {
            continue;
        }
        let Ok(Resolution::Single(candidate)) = state.registry.resolve(name) else {
            continue;
        };
        if candidate.model != name {
            continue;
        }
        let Some((provider_id, _)) = name.split_once('/') else {
            continue;
        };
        let mut info = ModelInfo::unknown(name.to_string(), provider_id.to_string());
        info.data_policy = candidate.data_policy;
        info.subscription = candidate.subscription;
        seen.insert(name.to_string());
        list.push(info);
        added += 1;
    }
    if added > 0 {
        list.sort_by(|a, b| a.id.cmp(&b.id));
    }
}

/// `GET /v1/assignment` handler
pub async fn get_assignment(
    State(state): State<Arc<AppState>>,
    axum::extract::OriginalUri(uri): axum::extract::OriginalUri,
    headers: axum::http::HeaderMap,
) -> Response {
    // Read-only: an admin key may read assignments (dashboard), an
    // inference key may too (orchestrators). See
    // check_auth_readonly_surface. The failure envelope follows
    // the surface: /api/assignment is admin, /v1/assignment is
    // OpenAI — the OpenAI envelope used to leak onto /api.
    // Auth and query validation run per request, before
    // the single-flight: a shared payload never answers
    // an unauthenticated or malformed poll.
    let admin_surface = surface_of(uri.path()) == Surface::Admin;
    if let Some(err) = check_auth_readonly_surface(&state, &headers, admin_surface) {
        return err;
    }
    if let Some(err) = reject_unknown_query(&uri, admin_surface) {
        return err;
    }
    // Concurrent polls share one payload computation
    // (wave 93 batch B): the synchronous snapshot /
    // ranking segment used to re-run per poll on a tokio
    // worker, so a herd under load multiplied the very
    // CPU that made assignment slow. The landed payload
    // serves sequential polls for a short stated TTL
    // (400ms) unless health moved since it was claimed
    // (wave 94 batch B; see `AssignmentFlight`).
    // Cold poll bound (wave 119 batch B): with no
    // landed payload to answer stale at the 500ms wait
    // bound — the window after every restart — the
    // poll used to hang for the whole compute (60s cap)
    // and read as a dead router at the client's 5s
    // timeout under saturation. Past the cold bound it
    // answers retryable 503 + Retry-After in the
    // surface envelope while the flight lands the
    // payload for the next poll.
    let payload = match state
        .assignment_payload_bounded(
            {
                let state = state.clone();
                move || async move { compute_assignment_payload(state).await }
            },
            crate::state::PAYLOAD_COLD_WAIT_BOUND,
        )
        .await
    {
        Some(Ok(payload)) => payload,
        Some(Err(e)) => return assignment_build_error_response(admin_surface, &e),
        None => {
            return assignment_build_error_response(
                admin_surface,
                &crate::state::AdminPayloadError::ColdComputing,
            );
        }
    };
    // Pre-serialized body (wave 97 batch B): a poll herd
    // answers refcounted bytes instead of deep-cloning
    // and re-serializing the payload on a tokio worker
    // per poll under CPU saturation.
    let mut resp = Response::new(axum::body::Body::from(payload.body.clone()));
    *resp.status_mut() = StatusCode::OK;
    resp.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/json"),
    );
    resp
}

/// Answer one assignment build verdict in the
/// surface envelope (wave 129 batch B): a
/// dedicated-thread spawn failure under load and
/// the cold-computing bound are retryable 503 +
/// Retry-After, exactly as the models listing
/// (wave 127) and admin surfaces (wave 128) answer
/// the same transient; a panicking build segment
/// keeps the terminal 500 `internal_error`. The
/// compute used to `expect` the thread result, so
/// a spawn failure panicked the flight and a cold
/// poll answered the panic 500 with no retry hint,
/// while a warm poll answered stale either way.
/// Detail stays in the log; neither envelope
/// carries it.
fn assignment_build_error_response(
    admin_surface: bool,
    error: &crate::state::AdminPayloadError,
) -> Response {
    use crate::state::AdminPayloadError;
    let (status, message, code, retry) = match error {
        AdminPayloadError::Transient(message) => (
            StatusCode::SERVICE_UNAVAILABLE,
            message.as_str(),
            "service_unavailable",
            true,
        ),
        AdminPayloadError::ColdComputing => (
            StatusCode::SERVICE_UNAVAILABLE,
            "assignment payload is still computing after a cold start; retry shortly",
            "service_unavailable",
            true,
        ),
        AdminPayloadError::Build(message) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            message.as_str(),
            "internal_error",
            false,
        ),
        // Unreachable by construction (the assignment
        // compute has no storage-error arm); answered
        // generically rather than leaking the detail
        // onto the inference surface.
        AdminPayloadError::Persistence(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "assignment build failed",
            "internal_error",
            false,
        ),
    };
    let mut resp = if admin_surface {
        admin_error(status, message, "server_error", code)
    } else {
        openai_error_code(status, message, code)
    };
    if retry {
        resp.headers_mut().insert(
            axum::http::header::RETRY_AFTER,
            axum::http::HeaderValue::from_static("1"),
        );
    }
    resp
}

/// One assignment payload computation (the flight's
/// work, wave 93 batch B; flight-owns-work wave 96
/// batch B): evidence pair and credential verdicts
/// fetch in parallel under their shared bounds, the
/// registry re-lists after the waits so catalog
/// metadata landing mid-wait is reflected, and the
/// synchronous segment runs on a dedicated thread with
/// owned inputs so it never parks a tokio worker and
/// never queues behind storage scans on the shared
/// blocking pool (timers, health, and inference keep
/// moving).
/// Grace the credential prefetch gets after the
/// evidence pair lands (wave 115 batch B, live
/// 2026-12-26 06:15 Tehran assignment 000 under load
/// ~17): the join used to wait the prefetch's whole
/// 2s deadline even when evidence was fresh and
/// instant, so a prefetch thread starved by host
/// saturation pushed every payload compute to
/// seconds (evidence_ms 2-3s in the log beside
/// aggregates_state="fresh", credential deadline
/// misses) — and the longer the compute, the surer
/// a generation bump discarded its landed payload.
/// Warm verdicts land in milliseconds; cold secret
/// verdicts still overlap the cold evidence wait
/// itself, which is the window they were designed
/// for. Past evidence + this grace the compute
/// proceeds: the sync segment's missing pass judges
/// known verdicts inline and reads only unknown
/// ones Unavailable, exactly as a deadline miss
/// always read.
const CREDENTIAL_PREFETCH_GRACE: std::time::Duration = std::time::Duration::from_millis(250);

/// Join the evidence pair and the credential
/// prefetch (wave 115 batch B, see
/// [`CREDENTIAL_PREFETCH_GRACE`]): whichever lands
/// first, the other gets only its remaining budget —
/// evidence keeps its own cold bound inside its
/// future, credentials get until the earlier of
/// their deadline and evidence-landing + `grace`.
/// Returns the evidence, the verdicts (empty on a
/// prefetch miss/failure), and the effective
/// credential deadline for the sync segment's
/// missing pass: the original deadline when the
/// prefetch landed, already-expired when it missed,
/// so the missing pass never stacks a second wait
/// behind the miss.
async fn join_evidence_and_credentials<E, FutE, FutC>(
    evidence: FutE,
    credential: FutC,
    credential_deadline: std::time::Instant,
    grace: std::time::Duration,
) -> (
    E,
    HashMap<String, CredentialServability>,
    std::time::Instant,
)
where
    FutE: std::future::Future<Output = E>,
    FutC: std::future::Future<Output = Result<HashMap<String, CredentialServability>, String>>,
{
    tokio::pin!(evidence);
    tokio::pin!(credential);
    tokio::select! {
        landed = &mut credential => {
            let verdicts = match landed {
                Ok(verdicts) => verdicts,
                Err(e) => {
                    tracing::warn!("assignment credential prefetch failed: {e}");
                    HashMap::new()
                }
            };
            (evidence.await, verdicts, credential_deadline)
        }
        evidence = &mut evidence => {
            let wait_until = credential_deadline.min(std::time::Instant::now() + grace);
            let wait = wait_until.saturating_duration_since(std::time::Instant::now());
            match tokio::time::timeout(wait, &mut credential).await {
                Ok(Ok(verdicts)) => (evidence, verdicts, credential_deadline),
                Ok(Err(e)) => {
                    tracing::warn!("assignment credential prefetch failed: {e}");
                    (evidence, HashMap::new(), credential_deadline)
                }
                Err(_) => {
                    tracing::warn!(
                        "assignment credential prefetch missed its deadline; \
                         missing providers read unavailable for this payload"
                    );
                    (evidence, HashMap::new(), std::time::Instant::now())
                }
            }
        }
    }
}

async fn compute_assignment_payload(
    state: Arc<AppState>,
) -> Result<Arc<crate::state::AssignmentPayload>, crate::state::AdminPayloadError> {
    let started = std::time::Instant::now();
    // Credential providers from the standing registry /
    // roles, judged on a dedicated thread beside the
    // evidence wait (wave 96 batch B: the shared
    // blocking pool queues behind storage scans, and
    // the deadline only starts once the task starts):
    // a cold secret filesystem overlaps the cold
    // evidence bound instead of stacking behind it.
    // Providers a catalog landing adds mid-wait are
    // judged in a second bounded pass in the sync
    // segment (missing-only). Role models judge first
    // (see `prioritized_credential_model_ids`).
    // One credential deadline for the whole payload
    // (wave 94 batch B): the first pass and the
    // missing-provider second pass share it, and the
    // await below is bounded by it (wave 96 batch B) —
    // a verdict pass that has not landed by the
    // deadline reads missing, and the sync segment's
    // missing pass spends the zero remaining budget
    // reading those providers Unavailable for this
    // payload, instead of the join waiting unbounded.
    let credential_deadline = started + CREDENTIAL_JUDGE_DEADLINE;
    let roles_initial = state.roles.read().clone();
    let credential_state = state.clone();
    let credential_task =
        crate::state::run_on_dedicated_thread("assignment-credentials", move || {
            let role_names = configured_role_model_names(&roles_initial);
            let model_ids = if all_roles_configured(&roles_initial) {
                role_names
            } else {
                prioritized_credential_model_ids(
                    &role_names,
                    credential_state
                        .registry
                        .list()
                        .into_iter()
                        .map(|m| m.id)
                        .collect(),
                )
            };
            let providers = credential_provider_ids(&model_ids, &credential_state);
            prefetch_credentials(&credential_state, providers, credential_deadline)
        });
    // Measured aggregates feed the ranked picks AND the
    // readiness basis (wave 78 batch E): a configured
    // role whose route succeeded before a restart must
    // not read never_observed just because in-process
    // health is fresh, so evidence is fetched even when
    // every role is configured. All-history proven keys
    // ride beside the 24h aggregates (wave 92 batch B)
    // so proven evidence does not evaporate past the
    // measured window. Wave 93 batch B: the pair fetches
    // in parallel under one shared cold bound
    // (`COLD_EVIDENCE_BOUND`, 2s) — sequentially under
    // the 10s claimer bound each, the first poll after a
    // restart stacked 20s+ and degraded anyway. Past
    // the bound the missing side reads
    // evidence_unavailable (never never-observed) while
    // its flight lands the snapshot for the next poll;
    // a standing snapshot serves stale immediately.
    let evidence_started = std::time::Instant::now();
    let (evidence, credential_verdicts, credential_deadline) = join_evidence_and_credentials(
        state.model_evidence_cached(),
        credential_task,
        credential_deadline,
        CREDENTIAL_PREFETCH_GRACE,
    )
    .await;
    let evidence_ms = evidence_started.elapsed().as_millis() as u64;
    let crate::state::ModelEvidence {
        aggregates,
        proven,
        aggregates_state,
        proven_state,
    } = evidence;
    // Borrow the cached aggregates through their Arc:
    // ranking and readiness only read them, so cloning
    // the whole map per poll was pure waste. An
    // error-shaped empty map is never fed to the
    // registry below: it would wipe measured stats.
    let (aggregates, aggregates_available) = match aggregates {
        Ok(aggregates) => {
            // The aggregates are also the registry's
            // measured-stats feed (auto-combo member
            // ordering + combo latency ordering): an
            // assignment read must not leave ordering
            // starved until someone lists /v1/models.
            // Throttled inside the registry, deferred off
            // the request path.
            state.feed_measured_stats_deferred(aggregates.clone());
            (aggregates, true)
        }
        Err(e) => {
            tracing::warn!(
                "assignment aggregates unavailable, using heuristic picks \
                 and health-only readiness: {e}"
            );
            (Arc::new(HashMap::new()), false)
        }
    };
    let (proven_history, proven_available) = match proven {
        Ok(keys) => (keys, true),
        Err(e) => {
            tracing::warn!("assignment proven history unavailable: {e}");
            (Arc::new(HashSet::new()), false)
        }
    };
    let evidence_available = aggregates_available && proven_available;
    // Re-list after the evidence waits (wave 93 batch
    // B): the list used to be captured before them, so
    // a catalog replay landing during a slow cold scan
    // left tier/quality null in that payload even though
    // the metadata had arrived by answer time. Roles
    // re-read with it, one generation for the payload.
    // The list itself builds inside the dedicated
    // thread (wave 96 batch B): registry list clones
    // and combo-aggregates every entry, synchronous CPU
    // that used to run on the async worker before the
    // blocking-pool hop.
    let roles_cfg = state.roles.read().clone();
    let all_configured = all_roles_configured(&roles_cfg);
    let compute_started = std::time::Instant::now();
    let sync_state = state.clone();
    let (payload, model_count) =
        crate::state::run_on_dedicated_thread("assignment-compute", move || {
            let models_list = sync_state.registry.list();
            let model_count = models_list.len();
            let payload = crate::state::AssignmentPayload::new(assignment_payload_sync(
                &sync_state,
                roles_cfg,
                models_list,
                aggregates,
                proven_history,
                evidence_available,
                CredentialPrefetch {
                    verdicts: credential_verdicts,
                    deadline: credential_deadline,
                },
            ));
            (payload, model_count)
        })
        .await
        .map_err(|e| {
            tracing::warn!("assignment build failed: {e}");
            crate::state::AdminPayloadError::build_failed("assignment", &e)
        })?;
    let compute_ms = compute_started.elapsed().as_millis() as u64;
    let total_ms = started.elapsed().as_millis() as u64;
    // Phase timing (wave 93 batch B): one bounded line
    // per computation (the herd shares it), so the next
    // slow-assignment incident decomposes into evidence
    // wait vs sync compute and cold/stale/fresh state
    // instead of one opaque duration. Counts and states
    // only — no model names, no secrets. Debug always;
    // info when the computation crossed the cold bound
    // or degraded, the incident shape.
    if total_ms >= 2_000 || !evidence_available {
        tracing::info!(
            evidence_ms,
            compute_ms,
            total_ms,
            aggregates_state,
            proven_state,
            models = model_count,
            all_configured,
            "assignment payload computed"
        );
    } else {
        tracing::debug!(
            evidence_ms,
            compute_ms,
            total_ms,
            aggregates_state,
            proven_state,
            models = model_count,
            all_configured,
            "assignment payload computed"
        );
    }
    Ok(Arc::new(payload))
}

/// Whether every role is operator-configured: ranked
/// picks, augmentation, and the eligible/all-ids scans
/// exist only for unconfigured roles, so a fully
/// configured payload skips them (wave 93 batch B).
fn all_roles_configured(roles: &Option<vibe_router_config::RolesConfig>) -> bool {
    roles.as_ref().is_some_and(|roles| {
        roles.boss.is_some()
            && roles.code.is_some()
            && roles.debug.is_some()
            && roles.chat.is_some()
    })
}

/// The synchronous assignment segment, run on the
/// blocking pool with owned inputs (wave 93 batch B):
/// augmentation, eligibility, snapshot-all ranking, and
/// payload assembly. `credential_verdicts` carries the
/// parallel prefetch; providers it missed (catalog
/// landed mid-wait) judge in one more bounded parallel
/// pass here, never sequentially in the snapshot scan.
fn assignment_payload_sync(
    state: &AppState,
    roles_cfg: Option<vibe_router_config::RolesConfig>,
    mut models_list: Vec<ModelInfo>,
    aggregates: Arc<HashMap<String, ModelUsageAggregate>>,
    proven_history: Arc<HashSet<String>>,
    evidence_available: bool,
    credential_prefetch: CredentialPrefetch,
) -> serde_json::Value {
    let CredentialPrefetch {
        verdicts: credential_verdicts,
        deadline: credential_deadline,
    } = credential_prefetch;
    let all_configured = all_roles_configured(&roles_cfg);
    // Operator data-policy floor snapshot (wave 40 audit A2):
    // statuses, readiness, and unconfigured picks all judge
    // against the same floor the driver partitions candidates
    // on, read from the live router generation.
    let floor = state.router().policy().data_policy_requirement.clone();
    // Operator price-ceiling floor snapshot, same discipline.
    let ceiling = state.router().policy().price_ceiling;
    // Bounded observed/role augmentation (wave 82 batch
    // C): an undeclared passthrough model with recorded
    // successes (or named by a configured role) joins the
    // ranked list with unknown metadata, so proven beats
    // never-observed instead of being invisible. On an
    // aggregates storage error the map is empty and only
    // role names augment — ranking still never invents a
    // route from health alone. Skipped when every role
    // is configured (wave 93 batch B): augmentation
    // exists for ranked picks, and an augmented entry's
    // unknown metadata cannot change a configured
    // role's tier/name/status, so screening up to 512
    // observed names per poll was pure cost there.
    if !all_configured {
        augment_advertised_models(
            &mut models_list,
            state,
            &aggregates,
            &proven_history,
            &configured_role_model_names(&roles_cfg),
        );
        // Exact-twin metadata fill (wave 145 batch B):
        // augmented passthrough twins rank on the same
        // filled metadata the listing states; declared
        // entries arrived filled from the registry
        // list. Idempotent.
        state.registry.fill_exact_twin_metadata(&mut models_list);
    }
    // Ranked picks rank only floor-eligible entries (a combo
    // entry's advertised policy is its guarantee aggregation,
    // so a combo whose guarantee states nothing is not
    // ranked — its eligible members rank as themselves).
    // No floor: rank the list as-is, no clone.
    // server.auto_free_only binds unconfigured picks too
    // (wave 89 batch B): ranked picks must not land on a
    // stated-paid or unknown-price tail member while a
    // known-free/subscription candidate exists. Configured
    // roles are untouched (auto_free_only is a generation
    // filter, not a driver gate).
    let free_only = state.registry.auto_free_only();
    // Daily-budget exhaustion (wave 92 batch A) binds
    // unconfigured picks and every snapshot below, judged
    // once for the whole call like the floors.
    let over_budget = state.budget.over_budget();
    // Eligible-filter and all-ids scans exist only for
    // unconfigured picks; fully configured payloads skip
    // both (wave 93 batch B).
    let eligible_infos: Vec<ModelInfo> = if all_configured
        || (floor.is_empty() && ceiling.is_empty() && !free_only && !over_budget)
    {
        Vec::new()
    } else {
        models_list
            .iter()
            .filter(|m| {
                floor.check(m.data_policy.as_deref()).is_ok()
                    && ceiling
                        .check_judged(
                            m.price_micros,
                            // Ranked picks judge the persisted
                            // rate too (combo entries match no
                            // persisted key and judge declared
                            // aggregation, as before; their
                            // members rank as themselves). An
                            // all-zero rate beside a one-time
                            // grant states the grant window.
                            state
                                .registry
                                .persisted_rate(m.id.split_once('/').map_or("", |(p, _)| p), &m.id)
                                .filter(|rate| {
                                    !(m.stated_offer.as_ref().is_some_and(|offer| {
                                        offer.blocks_known_free()
                                    }) && !rate.is_nonzero())
                                }),
                            m.free,
                            m.subscription
                                && !m
                                    .stated_offer
                                    .as_ref()
                                    .is_some_and(|offer| offer.blocks_known_free()),
                        )
                        .is_ok()
                    // Wave 91 batch A (M5): judge every
                    // resolvable member, not the entry id:
                    // a combo entry matches no persisted
                    // rate key, so a rate-paid member leaked
                    // a ranked combo under free-only.
                    && (!free_only || free_eligible_model(&m.id, state))
                    && (!over_budget || budget_eligible_model(&m.id, state))
            })
            .cloned()
            .collect()
    };
    let ranked_infos: &[ModelInfo] = if all_configured
        || (floor.is_empty() && ceiling.is_empty() && !free_only && !over_budget)
    {
        &models_list
    } else {
        &eligible_infos
    };
    // Lowercased once per assignment call (wave 91 batch
    // B): the name heuristics used to lowercase every id
    // again for every pattern of every role.
    let all_ids: Vec<(&str, String)> = if all_configured {
        Vec::new()
    } else {
        models_list
            .iter()
            .map(|m| (m.id.as_str(), m.id.to_ascii_lowercase()))
            .collect()
    };

    // Members this payload may snapshot: role models
    // always, plus every listed model when a ranked
    // pick may scan them (wave 93 batch B). Health
    // evidence batch-fetches under one lock set and
    // credential verdicts the parallel prefetch missed
    // (catalog landed mid-wait) judge in one bounded
    // parallel pass — neither multiplies per member or
    // per provider inside the snapshot scan.
    // Role models first (wave 96 batch B): the
    // missing-provider credential pass below judges in
    // this order under the remaining deadline budget,
    // so role verdicts land before catalog tail ones.
    let snapshot_model_ids: Vec<String> = if all_configured {
        configured_role_model_names(&roles_cfg)
    } else {
        prioritized_credential_model_ids(
            &configured_role_model_names(&roles_cfg),
            models_list.iter().map(|m| m.id.clone()).collect(),
        )
    };
    let mut credential_verdicts = credential_verdicts;
    let missing_providers: Vec<String> = credential_provider_ids(&snapshot_model_ids, state)
        .into_iter()
        .filter(|id| !credential_verdicts.contains_key(id))
        .collect();
    if !missing_providers.is_empty() {
        credential_verdicts.extend(prefetch_credentials(
            state,
            missing_providers,
            credential_deadline,
        ));
    }
    let evidence_cache = EvidenceCache::default();
    {
        let mut members: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for model in &snapshot_model_ids {
            for member in resolvable_members(model, state) {
                if seen.insert(member.clone()) {
                    members.push(member);
                }
            }
        }
        let health_keys: Vec<String> = members
            .iter()
            .map(|member| state.registry.health_model_id(member))
            .collect();
        let health_refs: Vec<&str> = health_keys.iter().map(String::as_str).collect();
        let fetched = state.health.evidence_many(&health_refs);
        let mut cache = evidence_cache.borrow_mut();
        for (member, evidence) in members.into_iter().zip(fetched) {
            cache.insert(member, evidence);
        }
    }

    // Snapshot each model once per assignment call (wave 88
    // batch C): status, readiness, and the ranked-pick
    // proven verdict derive from one per-member evidence
    // pass (`model_snapshot`), cached per id, so a member
    // cooling or succeeding mid-scan cannot tear the payload
    // (status ready beside a cooling readiness) or make the
    // pick depend on comparison order. First read per id
    // wins for the whole call, role statuses included.
    let snapshot_cache: std::cell::RefCell<HashMap<String, std::rc::Rc<ModelSnapshot>>> =
        std::cell::RefCell::new(HashMap::new());
    // Credential verdicts cached per provider for the
    // whole call (wave 90 batch B), prefilled by the
    // parallel prefetch (wave 93 batch B): secret-file
    // reads are paid once per provider, however many of
    // its models the ranked scan snapshots.
    let credential_cache = CredentialCache::new(credential_verdicts);
    let snapshot_of = |id: &str| -> std::rc::Rc<ModelSnapshot> {
        if let Some(cached) = snapshot_cache.borrow().get(id) {
            return cached.clone();
        }
        let snapshot = std::rc::Rc::new(model_snapshot(
            id,
            state,
            &SnapshotGates {
                floor: &floor,
                ceiling: &ceiling,
                over_budget,
            },
            &SnapshotEvidence {
                aggregates: &aggregates,
                proven_history: &proven_history,
                available: evidence_available,
            },
            &credential_cache,
            &evidence_cache,
        ));
        snapshot_cache
            .borrow_mut()
            .insert(id.to_string(), snapshot.clone());
        snapshot
    };
    let status_of = |id: &str| -> &'static str { snapshot_of(id).status };
    let ready = |id: &str| status_of(id) == "ready";
    // Ranked-pick proven class from the same snapshot: a
    // combo only when a ready member is proven (see
    // `ModelSnapshot::ranked_proven`).
    let proven = |id: &str| -> bool { snapshot_of(id).ranked_proven };
    let readiness_of = |present: &Option<String>, model: &str| -> serde_json::Value {
        if present.is_none() {
            return readiness_json("unavailable", None, None, None);
        }
        snapshot_of(model).readiness.clone()
    };
    // Free-only fallback honesty (wave 92 batch A): an
    // unconfigured pick no free-eligible route could fill
    // stands by name, but must not read plain `ready`
    // under `server.auto_free_only`. Configured roles are
    // untouched (generation filter, not a driver gate),
    // and a snapshot already honest (cooling, budget
    // unavailable) keeps its own basis.
    let free_only_fallback = |configured: bool, model: &str| -> bool {
        free_only
            && !configured
            && status_of(model) == "ready"
            && !free_eligible_model(model, state)
    };
    let role_status = |configured: bool, model: &str| -> &'static str {
        if free_only_fallback(configured, model) {
            "unavailable"
        } else {
            status_of(model)
        }
    };
    let role_readiness =
        |configured: bool, present: &Option<String>, model: &str| -> serde_json::Value {
            if present.is_some() && free_only_fallback(configured, model) {
                readiness_json("free_only_ineligible", None, None, None)
            } else {
                readiness_of(present, model)
            }
        };
    // Unconfigured pick: ranked over floor-eligible entries;
    // the name heuristic only when it is itself floor-eligible
    // (a heuristic combo with an eligible member qualifies);
    // else the first eligible concrete entry. When nothing is
    // eligible the heuristic name stands and its status says
    // unavailable / data_policy_ineligible — never a silent
    // ready on a provider the floor excludes.
    let pick_unconfigured = |role: Role, heuristic: String| -> String {
        // Wave 91 batch A (M4): while any ranked entry is
        // ready, an unavailable entry (proven but
        // credential-unavailable included) must not
        // outrank it on tier/score. Wave 148 batch B:
        // the same discipline binds while any ranked
        // candidate is merely cooling or rate-limited -
        // it reopens, an unavailable route has no expiry
        // that fixes it, and with nothing ready the
        // credential-dead proven strong model beat the
        // cooling proven weak one through ranked_pick's
        // aggregate arm. It also binds the heuristic
        // fallback below, which stood unchecked when
        // ranking was unusable (no metadata, no proven
        // candidate) and recommended a flagship-named
        // credential-dead model over a plain ready one.
        // With every candidate unavailable the entries
        // still rank, status honest. Wave 152 batch B:
        // the fallback discipline binds the cooling /
        // rate-limited verdict too while a ready ranked
        // candidate exists - the heuristic is a name
        // pattern, not quality evidence, so a cooling
        // flagship-named model yields to a plain ready
        // one exactly as its credential-dead twin does,
        // and the first-entry fallback likewise prefers
        // a ready entry over an earlier cooling one.
        // The ranked orders are untouched: a proven
        // cooling route still outranks an unproven
        // ready one, and within the unproven class
        // stated tier still precedes readiness.
        let rankable =
            |m: &ModelInfo| m.owned_by != "alias" && !vibe_router_core::is_auto_model(&m.id);
        let any_servable = ranked_infos
            .iter()
            .any(|m| rankable(m) && status_of(&m.id) != "unavailable");
        let any_ready = ranked_infos
            .iter()
            .any(|m| rankable(m) && status_of(&m.id) == "ready");
        let servable_infos: Vec<ModelInfo>;
        let ranked_infos = if any_servable
            && ranked_infos
                .iter()
                .any(|m| rankable(m) && status_of(&m.id) == "unavailable")
        {
            servable_infos = ranked_infos
                .iter()
                .filter(|m| status_of(&m.id) != "unavailable")
                .cloned()
                .collect();
            &servable_infos
        } else {
            ranked_infos
        };
        ranked_pick(role, ranked_infos, &aggregates, &ready, &proven, &heuristic)
            .or_else(|| {
                (floor_eligible_model(&heuristic, state, &floor, &ceiling)
                    && (!free_only || free_eligible_model(&heuristic, state))
                    && (!over_budget || budget_eligible_model(&heuristic, state))
                    && (!any_servable || status_of(&heuristic) != "unavailable")
                    && (!any_ready || status_of(&heuristic) == "ready"))
                    .then(|| heuristic.clone())
            })
            .or_else(|| {
                ranked_infos
                    .iter()
                    .find(|m| rankable(m) && (!any_ready || status_of(&m.id) == "ready"))
                    .map(|m| m.id.clone())
            })
            .unwrap_or(heuristic)
    };

    // 1. Boss role (flagship)
    let boss_cfg = roles_cfg.as_ref().and_then(|r| r.boss.clone());
    let boss_model = boss_cfg
        .as_ref()
        .map(|c| c.model.clone())
        .unwrap_or_else(|| pick_unconfigured(Role::Boss, pick_boss_model(&all_ids, state)));
    let boss_class = boss_cfg
        .as_ref()
        .and_then(|c| c.class.clone())
        .unwrap_or_else(|| "flagship".to_string());
    // `context_window` is numeric in the assignment contract
    // (Assembly sizes tickets from it), so an unknown context
    // falls back to a documented default rather than null:
    // 131072 for boss, 65536 for code. These are defaults, not
    // measurements — a stated context always wins.
    let boss_context_known = boss_cfg
        .as_ref()
        .and_then(|c| c.context_window)
        .or_else(|| resolve_context_window_eligible(&boss_model, state, &floor, &ceiling));
    let boss_context = boss_context_known.unwrap_or(131072);
    let boss_status = role_status(boss_cfg.is_some(), &boss_model);

    // 2. Code role (coder)
    let code_cfg = roles_cfg.as_ref().and_then(|r| r.code.clone());
    let code_model = code_cfg
        .as_ref()
        .map(|c| c.model.clone())
        .unwrap_or_else(|| {
            pick_unconfigured(Role::Code, pick_code_model(&all_ids, &boss_model, state))
        });
    let code_class = code_cfg
        .as_ref()
        .and_then(|c| c.class.clone())
        .unwrap_or_else(|| "coder".to_string());
    let code_context_known = code_cfg
        .as_ref()
        .and_then(|c| c.context_window)
        .or_else(|| resolve_context_window_eligible(&code_model, state, &floor, &ceiling));
    let code_context = code_context_known.unwrap_or(65536);
    let code_ticket = code_cfg
        .as_ref()
        .and_then(|c| c.recommended_ticket_size.clone())
        .unwrap_or_else(|| if code_context >= 128000 { "M" } else { "S" }.to_string());
    let code_status = role_status(code_cfg.is_some(), &code_model);

    // 3. Debug role (reasoner)
    let debug_cfg = roles_cfg.as_ref().and_then(|r| r.debug.clone());
    let debug_model = debug_cfg
        .as_ref()
        .map(|c| c.model.clone())
        .unwrap_or_else(|| {
            pick_unconfigured(Role::Debug, pick_debug_model(&all_ids, &boss_model, state))
        });
    let debug_class = debug_cfg
        .as_ref()
        .and_then(|c| c.class.clone())
        .unwrap_or_else(|| "reasoner".to_string());
    let debug_status = role_status(debug_cfg.is_some(), &debug_model);

    // 4. Chat role (fast)
    let chat_cfg = roles_cfg.as_ref().and_then(|r| r.chat.clone());
    let chat_model = chat_cfg
        .as_ref()
        .map(|c| c.model.clone())
        .unwrap_or_else(|| {
            pick_unconfigured(Role::Chat, pick_chat_model(&all_ids, &boss_model, state))
        });
    let chat_class = chat_cfg
        .as_ref()
        .and_then(|c| c.class.clone())
        .unwrap_or_else(|| "fast".to_string());
    let chat_status = role_status(chat_cfg.is_some(), &chat_model);

    // Offline fallback recommended if both core roles (boss and code) are down,
    // or if every single role is non-ready.
    let offline_fallback = (boss_status != "ready" && code_status != "ready")
        || (boss_status != "ready"
            && code_status != "ready"
            && debug_status != "ready"
            && chat_status != "ready");

    // Empty registry + unconfigured role: there is no model to
    // assign. The heuristic used to invent the literal name
    // "default" for every role — a model that does not exist,
    // presented as an assignment. Report null + unavailable
    // instead. A *configured* role keeps its configured name
    // (operator-authored, status says unavailable).
    let registry_empty = models_list.is_empty();
    let present = |configured: bool, model: &str| -> Option<String> {
        if registry_empty && !configured {
            None
        } else {
            Some(model.to_string())
        }
    };
    let boss_present = present(boss_cfg.is_some(), &boss_model);
    let code_present = present(code_cfg.is_some(), &code_model);
    let debug_present = present(debug_cfg.is_some(), &debug_model);
    let chat_present = present(chat_cfg.is_some(), &chat_model);
    // Stated display name for a role's model, when known.
    // The alias target's entry judges first, like
    // tier/quality and offer below (wave 139 batch B):
    // the registry list is sorted and the alias entry
    // itself is identity-only (name null), so matching
    // model-or-target in list order reported name null
    // whenever the alias sorted before its target, and
    // the target's stated name when it sorted after -
    // the same route stating different metadata by
    // spelling. The models listing copies the target
    // name onto the alias entry; state the same here.
    // Entries a role's stated metadata may fill from,
    // in judging order: the alias target, the role
    // spelling itself, then each one's exact twins
    // (wave 144 batch B: the bare twin read name /
    // tier / offer null beside the same account's
    // other twin stating all of it, while health and
    // persisted success already judge the twin
    // identity). A field fills only where the earlier
    // entries state nothing, so the role's own stated
    // metadata still wins; a different endpoint is a
    // different account and never fills.
    let metadata_entries = |model: &str| -> Vec<&ModelInfo> {
        let target = state
            .registry
            .resolve_alias(&assignment_base_name(model, state));
        let mut ids: Vec<String> = Vec::new();
        for id in exact_twin_ids(state, &target)
            .into_iter()
            .chain(exact_twin_ids(state, model))
        {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        ids.iter()
            .filter_map(|id| models_list.iter().find(|m| &m.id == id))
            .collect()
    };
    let display_name = |model: &Option<String>| -> Option<String> {
        let model = model.as_ref()?;
        metadata_entries(model)
            .into_iter()
            .find_map(|m| m.name.clone())
    };

    // Stated tier / quality score for a role's model, when a
    // source stated them. An alias reports its target's
    // metadata (the alias entry itself states nothing); a
    // combo reports its advertised guarantee aggregation
    // (weakest member tier / minimum score, all members
    // known), which is what the registry list entry already
    // carries. Unknown stays null, never derived.
    let tier_quality = |model: &Option<String>| -> (Option<&'static str>, Option<f64>) {
        let Some(model) = model.as_ref() else {
            return (None, None);
        };
        // Tier and score fill as one stated pair from
        // the first entry stating either (wave 144
        // batch B twin fill, see `metadata_entries`).
        let entry = metadata_entries(model)
            .into_iter()
            .find(|m| m.tier.is_some() || m.quality_score_milli.is_some());
        match entry {
            Some(m) => (
                m.tier.map(|t| t.as_str()),
                m.quality_score_milli.map(|s| f64::from(s) / 1000.0),
            ),
            None => (None, None),
        }
    };
    let (boss_tier, boss_quality) = tier_quality(&boss_present);
    let (code_tier, code_quality) = tier_quality(&code_present);
    let (debug_tier, debug_quality) = tier_quality(&debug_present);
    let (chat_tier, chat_quality) = tier_quality(&chat_present);
    // Additive stated offer per role (wave 94 batch E),
    // same alias/combo entry resolution as tier/quality:
    // a one-time credit role is labelled as such, never
    // recurring free. Null when nothing stated one.
    let offer_of = |model: &Option<String>| -> serde_json::Value {
        let Some(model) = model.as_ref() else {
            return serde_json::Value::Null;
        };
        let offer = metadata_entries(model)
            .into_iter()
            .find_map(|m| m.stated_offer.as_ref());
        offer_json(offer)
    };

    let refreshed_at = format_iso8601(SystemTime::now());

    // `context_window_defaulted` marks the boss/code fallback
    // figures as defaults, not stated facts: a consumer sizing
    // tickets must be able to tell 131072-the-default from
    // 131072-the-model's-actual-window.
    let boss_obj = json!({
        "model": boss_present,
        "name": display_name(&boss_present),
        "class": boss_class,
        "tier": boss_tier,
        "quality_score": boss_quality,
        "offer": offer_of(&boss_present),
        "context_window": boss_present.as_ref().map(|_| boss_context),
        "context_window_defaulted": boss_present.is_some() && boss_context_known.is_none(),
        "status": if boss_present.is_some() { boss_status } else { "unavailable" },
        "readiness": role_readiness(boss_cfg.is_some(), &boss_present, &boss_model)
    });
    let code_obj = json!({
        "model": code_present,
        "name": display_name(&code_present),
        "class": code_class,
        "tier": code_tier,
        "quality_score": code_quality,
        "offer": offer_of(&code_present),
        "context_window": code_present.as_ref().map(|_| code_context),
        "context_window_defaulted": code_present.is_some() && code_context_known.is_none(),
        "recommended_ticket_size": code_present.as_ref().map(|_| code_ticket.as_str()),
        "status": if code_present.is_some() { code_status } else { "unavailable" },
        "readiness": role_readiness(code_cfg.is_some(), &code_present, &code_model)
    });
    let debug_configured = debug_cfg.is_some();
    let debug_context = debug_cfg
        .and_then(|c| c.context_window)
        .or_else(|| resolve_context_window_eligible(&debug_model, state, &floor, &ceiling));
    let debug_obj = json!({
        "model": debug_present,
        "name": display_name(&debug_present),
        "class": debug_class,
        "tier": debug_tier,
        "quality_score": debug_quality,
        "offer": offer_of(&debug_present),
        "context_window": debug_present.as_ref().and(debug_context),
        "context_window_defaulted": false,
        "status": if debug_present.is_some() { debug_status } else { "unavailable" },
        "readiness": role_readiness(debug_configured, &debug_present, &debug_model)
    });
    let chat_configured = chat_cfg.is_some();
    let chat_context = chat_cfg
        .and_then(|c| c.context_window)
        .or_else(|| resolve_context_window_eligible(&chat_model, state, &floor, &ceiling));
    let chat_obj = json!({
        "model": chat_present,
        "name": display_name(&chat_present),
        "class": chat_class,
        "tier": chat_tier,
        "quality_score": chat_quality,
        "offer": offer_of(&chat_present),
        "context_window": chat_present.as_ref().and(chat_context),
        "context_window_defaulted": false,
        "status": if chat_present.is_some() { chat_status } else { "unavailable" },
        "readiness": role_readiness(chat_configured, &chat_present, &chat_model)
    });

    let payload = json!({
        "roles": {
            "boss": boss_obj,
            "code": code_obj,
            "debug": debug_obj,
            "chat": chat_obj
        },
        "refreshed_at": refreshed_at,
        "offline_fallback_recommended": offline_fallback,
        // Honest degraded labelling (wave 97 batch B):
        // true only while the first remote-catalog
        // snapshot replay after startup is still
        // pending, when tier/quality may read null
        // because catalog metadata has not landed yet —
        // not because nothing stated them. Additive;
        // status/readiness semantics unchanged.
        "catalog_replay_pending": state.catalog_replay_pending()
    });

    payload
}

/// The four assignment roles, for ranked picking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    Boss,
    Code,
    Debug,
    Chat,
}

/// Rank candidates for an unconfigured role from stated metadata and
/// measured aggregates, instead of name heuristics.
///
/// Evidence discipline mirrors the rest of the router: tier/score are
/// stated only, unknown ranks after every known value, and nothing
/// is derived from the model id. The name heuristic survives only as
/// the final tiebreak, and when a role has no usable metadata and
/// no proven candidate at all this returns `None` so the caller
/// keeps the heuristic pick — metadata-free, never-observed setups
/// behave exactly as before.
///
/// Proven first (wave 78 batch D): a candidate with observed
/// success evidence ranks ahead of every never-observed candidate
/// for all four roles, regardless of tier/quality — a catalog-
/// strong model this router has never seen succeed (no key, dead
/// route, wrong dialect) must not beat a standard model that
/// demonstrably serves. Proven means the `proven` predicate
/// (health-evidence last success, combo-expanded over eligible
/// members by the caller) or usage aggregates with
/// `success_samples >= 1`. There is no sample floor on the proven
/// class itself: one observed success proves the route serves.
/// The existence of a proven candidate also makes ranking usable
/// on its own, so a metadata-free setup with one proven model
/// picks it over the name heuristic.
///
/// Ranking within each class (best first). The unproven class
/// keeps the historical key order exactly; within the proven
/// class `ready` moves ahead of the tier key (a proven route
/// that can serve now beats a proven stronger route that is
/// cooling), Code's tool-support class included (wave 148
/// batch B: it ranked ahead of ready, so a cooling proven
/// tools-stated model beat a ready proven one):
/// * Boss/Debug: proven, ready, tier, quality score, measured
///   success rate, measured latency p50 (unproven: tier, ready,
///   then as proven).
/// * Code: proven, ready, tool support class (stated-true,
///   unknown, stated-false), tier, quality score, measured
///   success rate, measured latency p50 (unproven: tools, tier,
///   ready, then as proven). Latency is a tiebreak only —
///   after success rate, ascending, unknown last, and only
///   with the success-sample floor (wave 78 batch E); Chat's
///   speed ordering is unchanged.
/// * Chat: proven, ready, standard tier first (then weak,
///   strong, unknown), decent measured success, then measured
///   speed by class (the wave-63 `auto/fast` tiering): TTFT p50
///   first, total-duration p50 behind every TTFT-measured
///   candidate, unknown last (unproven: tier preference, ready,
///   then as proven).
///
/// Measured rate/latency evidence still needs a sample floor
/// ([`MIN_EVIDENCE_SAMPLES`], the same 5 the latency ordering
/// uses): below it an aggregate's success *rate* and latency are
/// anecdote, treated as unknown — one lucky success makes a
/// model proven, but its 1/1 rate must not outrank a measured
/// 999/1000 within the proven class, and one failure must not
/// activate ranking on its own. Success-rate evidence counts
/// total samples; *latency* evidence counts success samples
/// (the p50 is computed over successes only), so four failures
/// plus one fast success is not a fast model.
///
/// Roles are ranked independently with no exclusion, so boss and
/// debug (identical keys) normally pick the same model, and code
/// or chat can collide with them too. That is known and
/// currently intended-or-parked as a product decision: a shared
/// strong model is a defensible assignment, and de-duplicating
/// would force a weaker pick for one role. Do not "fix" the
/// collision without that decision.
/// Minimum aggregate samples before success rate counts as
/// evidence in ranking, and minimum *success* samples before
/// latency does (matches the driver's latency-ordering floor).
const MIN_EVIDENCE_SAMPLES: u64 = 5;

fn ranked_pick(
    role: Role,
    infos: &[ModelInfo],
    aggregates: &HashMap<String, ModelUsageAggregate>,
    ready: &dyn Fn(&str) -> bool,
    proven: &dyn Fn(&str) -> bool,
    heuristic: &str,
) -> Option<String> {
    // Aliases carry no metadata of their own in the registry list;
    // ranking them would be ranking a name. Combos stay: their
    // advertised metadata is the members' guarantee. The five
    // generated auto models are excluded: their advertised
    // metadata is the guarantee over *every* declared model
    // (weakest tier, no tools guarantee), so ranking them would
    // either never pick them or pick a chain whose head the
    // ranking never evaluated — and a role the operator pointed
    // at `auto/coding` explicitly is honored before ranking ever
    // runs, so exclusion loses nothing.
    let candidates: Vec<&ModelInfo> = infos
        .iter()
        .filter(|m| m.owned_by != "alias" && !vibe_router_core::is_auto_model(&m.id))
        .collect();
    if candidates.is_empty() {
        return None;
    }

    let evidence = |m: &ModelInfo| {
        aggregates
            .get(&m.id)
            .filter(|a| a.samples >= MIN_EVIDENCE_SAMPLES)
    };
    // Latency evidence is stricter: the p50 rests on successes
    // only, so it needs the floor in success samples. An
    // aggregate can be success-rate evidence (≥5 total) without
    // being latency evidence (e.g. 4 failures + 1 fast success).
    let latency_evidence = |m: &ModelInfo| {
        aggregates
            .get(&m.id)
            .filter(|a| a.success_samples >= MIN_EVIDENCE_SAMPLES)
            .and_then(|a| a.latency_p50_ms)
    };
    // TTFT evidence counts TTFT samples (streams that
    // produced a first token, deliberately including
    // streams that then failed or disconnected after that
    // token, since the first-token timing was still
    // measured; see `UsageRecord::ttft_sample_ms`), the
    // same floor the wave-63 combo / `auto/fast` ordering
    // applies.
    let ttft_evidence = |m: &ModelInfo| {
        aggregates
            .get(&m.id)
            .filter(|a| a.ttft_samples >= MIN_EVIDENCE_SAMPLES)
            .and_then(|a| a.ttft_p50_ms)
    };
    // Proven class, decided once per candidate before any
    // comparison (the caller's predicate is snapshotted per
    // assignment call; deciding here too keeps one ranked pick
    // internally consistent). The predicate carries health
    // evidence (combo-expanded by the caller); aggregates are
    // judged here so a single recorded success counts even
    // when this process has observed nothing itself.
    let candidates: Vec<(&ModelInfo, bool)> = candidates
        .into_iter()
        .map(|m| {
            // A combo's own-name aggregate never proves it
            // here (wave 88 batch C): the predicate decides
            // combos from ready-member evidence, and the
            // own-name success may belong to a cooling
            // member. Single models keep the aggregate proof.
            let proven = proven(&m.id)
                || (m.owned_by != "combo"
                    && aggregates
                        .get(&m.id)
                        .is_some_and(|a| a.success_samples >= 1));
            (m, proven)
        })
        .collect();
    let any_proven = candidates.iter().any(|(_, proven)| *proven);
    let has_quality_evidence = candidates
        .iter()
        .any(|(m, _)| m.tier.is_some() || m.quality_score_milli.is_some() || evidence(m).is_some());
    // A proven candidate makes ranking usable by itself: with
    // no metadata at all the pick must still prefer the model
    // that demonstrably serves over the name heuristic.
    let usable = any_proven
        || match role {
            Role::Boss | Role::Debug => has_quality_evidence,
            Role::Code => {
                has_quality_evidence
                    || candidates
                        .iter()
                        .any(|(m, _)| m.supports_tools == Some(true))
            }
            Role::Chat => candidates.iter().any(|(m, _)| {
                m.tier.is_some() || latency_evidence(m).is_some() || ttft_evidence(m).is_some()
            }),
        };
    if !usable {
        return None;
    }

    // Wave 91 batch B: each candidate's key is computed
    // exactly once (ready predicate, aggregate lookups)
    // into a fixed array — it used to be recomputed, with
    // a Vec allocation, for both sides of every min_by
    // comparison. Semantics unchanged (the code role's
    // extra tools class makes the key 8 wide; other roles
    // pad a trailing zero, compared only within a role).
    let key = |(m, proven): &(&ModelInfo, bool)| -> [i64; 8] {
        let m = *m;
        let proven_key = i64::from(!proven);
        // Below the sample floor the aggregate is unknown, not
        // evidence: success/latency keys fall back to unknown.
        let agg = evidence(m);
        // Higher tier first; unknown after every known tier.
        let tier_desc = match m.tier {
            Some(t) => -(i64::from(t.rank())),
            None => 1,
        };
        let ready_key = i64::from(!ready(&m.id));
        let score_desc = match m.quality_score_milli {
            Some(s) => -(i64::from(s)),
            None => 1,
        };
        let success_desc = match agg {
            Some(a) => -((a.success_rate.clamp(0.0, 1.0) * 1000.0).round() as i64),
            None => 1,
        };
        // Measured latency tiebreak (boss/code/debug, after
        // success rate): p50 ascending, unknown last. The
        // success-sample floor applies via `latency_evidence`.
        let latency_key = match latency_evidence(m) {
            Some(p50) => p50 as i64,
            None => i64::MAX / 2,
        };
        let heuristic_key = i64::from(m.id != heuristic);
        // Proven class first. Within it, ready moves ahead of
        // tier; within the unproven class the historical
        // tier-before-ready order is unchanged (the leading
        // proven key means the two orders never compare
        // against each other).
        match role {
            Role::Boss | Role::Debug => {
                if *proven {
                    [
                        proven_key,
                        ready_key,
                        tier_desc,
                        score_desc,
                        success_desc,
                        latency_key,
                        heuristic_key,
                        0,
                    ]
                } else {
                    [
                        proven_key,
                        tier_desc,
                        ready_key,
                        score_desc,
                        success_desc,
                        latency_key,
                        heuristic_key,
                        0,
                    ]
                }
            }
            Role::Code => {
                let tools_class = match m.supports_tools {
                    Some(true) => 0,
                    None => 1,
                    Some(false) => 2,
                };
                if *proven {
                    // Ready ahead of the tools class too
                    // (wave 148 batch B): a cooling proven
                    // tools-stated model beat a ready
                    // proven model with unstated tool
                    // support, so the code pick read
                    // cooling while a proven route could
                    // serve now. Tools still decide among
                    // equally-ready proven candidates.
                    [
                        proven_key,
                        ready_key,
                        tools_class,
                        tier_desc,
                        score_desc,
                        success_desc,
                        latency_key,
                        heuristic_key,
                    ]
                } else {
                    [
                        proven_key,
                        tools_class,
                        tier_desc,
                        ready_key,
                        score_desc,
                        success_desc,
                        latency_key,
                        heuristic_key,
                    ]
                }
            }
            Role::Chat => {
                let tier_pref = match m.tier {
                    Some(QualityTier::Standard) => 0,
                    Some(QualityTier::Weak) => 1,
                    Some(QualityTier::Strong) => 2,
                    None => 3,
                };
                // Known-bad success demotes; unknown is not bad.
                let success_ok = match agg {
                    Some(a) if a.success_rate < 0.5 => 1,
                    _ => 0,
                };
                // Speed class (wave 63 tiering, as in
                // `auto/fast`): a proven TTFT p50 orders
                // ahead of every total-duration p50 — chat
                // feels first-token latency, and a model
                // that thinks long after a fast first token
                // is still the fast chat pick. Below either
                // sample floor the figure is anecdote and
                // the candidate falls to the next class.
                let (speed_class, speed_p50) = match ttft_evidence(m) {
                    Some(p50) => (0, p50 as i64),
                    None => match latency_evidence(m) {
                        Some(p50) => (1, p50 as i64),
                        None => (2, i64::MAX / 2),
                    },
                };
                if *proven {
                    [
                        proven_key,
                        ready_key,
                        tier_pref,
                        success_ok,
                        speed_class,
                        speed_p50,
                        heuristic_key,
                        0,
                    ]
                } else {
                    [
                        proven_key,
                        tier_pref,
                        ready_key,
                        success_ok,
                        speed_class,
                        speed_p50,
                        heuristic_key,
                        0,
                    ]
                }
            }
        }
    };

    candidates
        .into_iter()
        .map(|candidate| {
            let key = key(&candidate);
            (candidate.0, key)
        })
        .min_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.id.cmp(&b.0.id)))
        .map(|(m, _)| m.id.clone())
}

/// First id whose pre-lowercased form contains a pattern,
/// pattern priority first (the historical heuristic order):
/// each pattern scans the ids in list order before the
/// next pattern is tried.
fn find_pattern_id(all_ids: &[(&str, String)], patterns: &[&str]) -> Option<String> {
    for pat in patterns {
        if let Some((id, _)) = all_ids.iter().find(|(_, lower)| lower.contains(pat)) {
            return Some((*id).to_string());
        }
    }
    None
}

fn pick_boss_model(all_ids: &[(&str, String)], state: &AppState) -> String {
    // 1. Dedicated combo
    for &candidate in &["boss", "flagship", "main", "primary"] {
        if state.registry.combo(candidate).is_some() {
            return candidate.to_string();
        }
    }
    // 2. High capability flagship models
    let patterns = [
        "claude-3.5-sonnet",
        "claude-sonnet",
        "claude-opus",
        "gpt-5",
        "gpt-6",
        "gpt-4o",
        "llama-3.3-70b",
        "glm-4",
        "glm-5",
    ];
    if let Some(m) = find_pattern_id(all_ids, &patterns) {
        return m;
    }
    // 3. Fallback to any combo or first available model. The
    // generated auto models are excluded here for the same reason
    // ranked_pick excludes them: `auto` is a free-first chain, not
    // a flagship, and it sorts ahead of operator combos — without
    // the exclusion every metadata-less registry would assign the
    // boss role to it. (An operator-configured boss role pointing
    // at an auto model is honored before this heuristic runs.)
    if let Some(first_combo) = state
        .registry
        .list()
        .into_iter()
        .find(|m| m.owned_by == "combo" && !vibe_router_core::is_auto_model(&m.id))
    {
        return first_combo.id;
    }
    all_ids
        .iter()
        .map(|(id, _)| *id)
        .find(|id| !vibe_router_core::is_auto_model(id))
        .unwrap_or("default")
        .to_string()
}

fn pick_code_model(all_ids: &[(&str, String)], boss_model: &str, state: &AppState) -> String {
    for &candidate in &["coder", "code", "dev", "coding"] {
        if state.registry.combo(candidate).is_some() {
            return candidate.to_string();
        }
    }
    let patterns = [
        "coder",
        "code",
        "deepseek-chat",
        "qwen2.5-coder",
        "qwen3-coder",
        "claude-3.5-sonnet",
        "claude-sonnet",
    ];
    if let Some(m) = find_pattern_id(all_ids, &patterns) {
        return m;
    }
    boss_model.to_string()
}

fn pick_debug_model(all_ids: &[(&str, String)], boss_model: &str, state: &AppState) -> String {
    for &candidate in &["debug", "reasoner", "reasoning", "r1", "think"] {
        if state.registry.combo(candidate).is_some() {
            return candidate.to_string();
        }
    }
    let patterns = ["reasoner", "r1", "reasoning", "think", "deepseek-r"];
    if let Some(m) = find_pattern_id(all_ids, &patterns) {
        return m;
    }
    boss_model.to_string()
}

fn pick_chat_model(all_ids: &[(&str, String)], fallback: &str, state: &AppState) -> String {
    for &candidate in &["chat", "fast-cheap", "fast", "cheap", "quick"] {
        if state.registry.combo(candidate).is_some() {
            return candidate.to_string();
        }
    }
    let patterns = [
        "flash", "mini", "nano", "haiku", "turbo", "fast", "llama3.2", "mixtral",
    ];
    if let Some(m) = find_pattern_id(all_ids, &patterns) {
        return m;
    }
    fallback.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso8601_formatting() {
        // Unix epoch: 1970-01-01T00:00:00Z
        assert_eq!(format_iso8601(UNIX_EPOCH), "1970-01-01T00:00:00Z");

        // Specific timestamp: 2026-10-05T12:34:56Z
        // 2026 is not a leap year.
        let now = SystemTime::now();
        let formatted = format_iso8601(now);
        assert!(formatted.ends_with('Z'));
        assert_eq!(formatted.len(), 20); // YYYY-MM-DDTHH:MM:SSZ
        assert_eq!(&formatted[10..11], "T");
    }

    /// Wave 129 batch B: the assignment compute
    /// `expect`ed its dedicated-thread result, so a
    /// thread-spawn failure under load panicked the
    /// payload flight and a cold poll answered
    /// terminal 500 `internal_error` with no
    /// Retry-After, while the models listing (wave
    /// 127) and every admin surface (wave 128)
    /// answer the same transient retryable 503.
    /// Assignment was the remaining dedicated-thread
    /// surface conflating spawn failure with a
    /// panicking segment; both surfaces (admin and
    /// OpenAI envelopes) now split them, and the
    /// spawn detail stays in the log.
    #[tokio::test]
    async fn assignment_build_spawn_failure_retryable_wave129() {
        for admin_surface in [true, false] {
            let resp = assignment_build_error_response(
                admin_surface,
                &crate::state::AdminPayloadError::build_failed(
                    "assignment",
                    "assignment-compute thread spawn failed: Resource temporarily \
                     unavailable (os error 11)",
                ),
            );
            assert_eq!(
                resp.status(),
                StatusCode::SERVICE_UNAVAILABLE,
                "spawn failure is retryable (admin={admin_surface})"
            );
            assert_eq!(
                resp.headers().get(axum::http::header::RETRY_AFTER).unwrap(),
                "1"
            );
            let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            let body = String::from_utf8(body.to_vec()).unwrap();
            assert!(body.contains("service_unavailable"), "{body}");
            assert!(!body.contains("os error"), "detail leaked: {body}");
            let resp = assignment_build_error_response(
                admin_surface,
                &crate::state::AdminPayloadError::build_failed(
                    "assignment",
                    "assignment-compute thread panicked",
                ),
            );
            assert_eq!(
                resp.status(),
                StatusCode::INTERNAL_SERVER_ERROR,
                "panic stays terminal (admin={admin_surface})"
            );
            assert!(resp
                .headers()
                .get(axum::http::header::RETRY_AFTER)
                .is_none());
            let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            let body = String::from_utf8(body.to_vec()).unwrap();
            assert!(body.contains("internal_error"), "{body}");
        }
    }

    /// Wave 147 batch B: the cold-computing verdict
    /// itself (past the 4s cold cap with no landed
    /// payload) answers retryable 503 + `Retry-After: 1`
    /// in both surface envelopes, never a terminal 500;
    /// the wave-129 test pinned the spawn-failure twin,
    /// this pins the cold arm it shares the response
    /// builder with.
    #[tokio::test]
    async fn assignment_cold_computing_retryable_wave147() {
        for admin_surface in [true, false] {
            let resp = assignment_build_error_response(
                admin_surface,
                &crate::state::AdminPayloadError::ColdComputing,
            );
            assert_eq!(
                resp.status(),
                StatusCode::SERVICE_UNAVAILABLE,
                "cold computing is retryable (admin={admin_surface})"
            );
            assert_eq!(
                resp.headers().get(axum::http::header::RETRY_AFTER).unwrap(),
                "1"
            );
            let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            let body = String::from_utf8(body.to_vec()).unwrap();
            assert!(body.contains("service_unavailable"), "{body}");
            assert!(body.contains("still computing"), "{body}");
        }
    }

    fn info(id: &str) -> ModelInfo {
        ModelInfo::unknown(id, "provider")
    }

    fn agg(p50: Option<u64>, success_rate: f64) -> ModelUsageAggregate {
        ModelUsageAggregate {
            model: String::new(),
            latency_p50_ms: p50,
            success_rate,
            samples: 10,
            success_samples: 10,
            ttft_p50_ms: None,
            ttft_samples: 0,
            throughput_p50_tps_milli: None,
            throughput_samples: 0,
        }
    }

    #[test]
    fn ranked_boss_prefers_stated_tier_over_name_heuristic() {
        // The heuristic would pick the flagship-named model; the
        // stated strong tier on the plainly-named one must win.
        let mut flagship = info("openai/gpt-4o");
        flagship.tier = Some(QualityTier::Standard);
        let mut plain = info("vendor/plain-model");
        plain.tier = Some(QualityTier::Strong);
        plain.quality_score_milli = Some(900);
        let infos = vec![flagship, plain];
        let pick = ranked_pick(
            Role::Boss,
            &infos,
            &HashMap::new(),
            &|_| true,
            &|_| false,
            "openai/gpt-4o",
        );
        assert_eq!(pick.as_deref(), Some("vendor/plain-model"));
    }

    #[test]
    fn ranked_pick_never_picks_generated_auto_models() {
        // The auto models carry guarantee metadata over every
        // declared model; even dressed as the strongest, most
        // tool-capable entry they must not be ranked picks (an
        // operator-configured role pointing at one is honored
        // before ranking, separately).
        let mut infos: Vec<ModelInfo> = vibe_router_core::AUTO_MODELS
            .iter()
            .map(|id| {
                let mut m = ModelInfo::unknown(*id, "combo");
                m.tier = Some(QualityTier::Strong);
                m.quality_score_milli = Some(1000);
                m.supports_tools = Some(true);
                m
            })
            .collect();
        let mut plain = info("vendor/plain");
        plain.tier = Some(QualityTier::Weak);
        infos.push(plain);
        for role in [Role::Boss, Role::Code, Role::Debug, Role::Chat] {
            assert_eq!(
                ranked_pick(
                    role,
                    &infos,
                    &HashMap::new(),
                    &|_| true,
                    &|_| false,
                    "vendor/plain"
                )
                .as_deref(),
                Some("vendor/plain"),
                "{role:?} must not rank-pick an auto model"
            );
        }
        // Auto models alone: no ranked pick at all (heuristic
        // fallback decides), their metadata must not even
        // activate ranking.
        let only_auto = &infos[..4];
        for role in [Role::Boss, Role::Code, Role::Debug, Role::Chat] {
            assert_eq!(
                ranked_pick(
                    role,
                    only_auto,
                    &HashMap::new(),
                    &|_| true,
                    &|_| false,
                    "auto"
                ),
                None,
                "{role:?} with only auto models must not rank"
            );
        }
    }

    #[test]
    fn ranked_pick_computes_candidate_key_once_wave91() {
        // Wave 91 batch B: the ranking key (ready predicate,
        // aggregate lookups, Vec allocation) was recomputed
        // for both sides of every min_by comparison. Each
        // candidate's key is computed once now, so the ready
        // predicate runs exactly once per candidate.
        let infos: Vec<ModelInfo> = (0..32)
            .map(|i| {
                let mut m = info(&format!("vendor/m{i:02}"));
                m.tier = Some(QualityTier::Strong);
                m
            })
            .collect();
        let ready_calls = std::cell::Cell::new(0usize);
        let pick = ranked_pick(
            Role::Boss,
            &infos,
            &HashMap::new(),
            &|_| {
                ready_calls.set(ready_calls.get() + 1);
                true
            },
            &|_| false,
            "vendor/m00",
        );
        assert_eq!(pick.as_deref(), Some("vendor/m00"));
        assert_eq!(
            ready_calls.get(),
            infos.len(),
            "ready judged once per candidate, not per comparison"
        );
    }

    #[test]
    fn ranked_pick_without_metadata_falls_back_to_heuristic() {
        let infos = vec![info("a/x"), info("b/y")];
        for role in [Role::Boss, Role::Code, Role::Debug, Role::Chat] {
            assert_eq!(
                ranked_pick(role, &infos, &HashMap::new(), &|_| true, &|_| false, "a/x"),
                None,
                "{role:?} with no metadata must not rank"
            );
        }
    }

    #[test]
    fn ranked_code_prefers_stated_tool_support() {
        let mut strong_no_tools = info("vendor/strong");
        strong_no_tools.tier = Some(QualityTier::Strong);
        strong_no_tools.supports_tools = Some(false);
        let mut standard_tools = info("vendor/coder");
        standard_tools.tier = Some(QualityTier::Standard);
        standard_tools.supports_tools = Some(true);
        let infos = vec![strong_no_tools, standard_tools];
        let pick = ranked_pick(
            Role::Code,
            &infos,
            &HashMap::new(),
            &|_| true,
            &|_| false,
            "vendor/strong",
        );
        assert_eq!(pick.as_deref(), Some("vendor/coder"));
    }

    #[test]
    fn ranked_pick_prefers_ready_within_the_same_tier() {
        let mut cooling = info("vendor/cooling");
        cooling.tier = Some(QualityTier::Strong);
        cooling.quality_score_milli = Some(950);
        let mut ready_model = info("vendor/ready");
        ready_model.tier = Some(QualityTier::Strong);
        ready_model.quality_score_milli = Some(800);
        let infos = vec![cooling, ready_model];
        let pick = ranked_pick(
            Role::Boss,
            &infos,
            &HashMap::new(),
            &|id| id == "vendor/ready",
            &|_| false,
            "vendor/cooling",
        );
        assert_eq!(
            pick.as_deref(),
            Some("vendor/ready"),
            "ready beats a higher score inside the same tier class"
        );
    }

    #[test]
    fn ranked_chat_prefers_standard_tier_then_lowest_latency() {
        let mut strong_fast = info("vendor/strong-fast");
        strong_fast.tier = Some(QualityTier::Strong);
        let mut standard_slow = info("vendor/standard-slow");
        standard_slow.tier = Some(QualityTier::Standard);
        let mut standard_fast = info("vendor/standard-fast");
        standard_fast.tier = Some(QualityTier::Standard);
        let infos = vec![strong_fast, standard_slow, standard_fast];
        let mut aggregates = HashMap::new();
        aggregates.insert("vendor/strong-fast".to_string(), agg(Some(50), 1.0));
        aggregates.insert("vendor/standard-slow".to_string(), agg(Some(900), 1.0));
        aggregates.insert("vendor/standard-fast".to_string(), agg(Some(200), 1.0));
        let pick = ranked_pick(
            Role::Chat,
            &infos,
            &aggregates,
            &|_| true,
            &|_| false,
            "vendor/strong-fast",
        );
        assert_eq!(pick.as_deref(), Some("vendor/standard-fast"));
    }

    #[test]
    fn proven_standard_beats_unproven_strong_for_every_role() {
        // Wave 78 batch D: catalog-strong, tool-capable, high
        // score, never observed serving vs standard, stated
        // no-tools, proven. Proven wins every role regardless
        // of tier/quality/tools; the heuristic names the strong
        // model and still loses.
        let mut strong = info("vendor/strong");
        strong.tier = Some(QualityTier::Strong);
        strong.quality_score_milli = Some(950);
        strong.supports_tools = Some(true);
        let mut standard = info("vendor/standard");
        standard.tier = Some(QualityTier::Standard);
        standard.quality_score_milli = Some(400);
        standard.supports_tools = Some(false);
        let infos = vec![strong, standard];
        for role in [Role::Boss, Role::Code, Role::Debug, Role::Chat] {
            assert_eq!(
                ranked_pick(
                    role,
                    &infos,
                    &HashMap::new(),
                    &|_| true,
                    &|id| id == "vendor/standard",
                    "vendor/strong"
                )
                .as_deref(),
                Some("vendor/standard"),
                "{role:?}: proven standard must beat unproven strong"
            );
        }
        // Chat tier preference (standard before strong) also
        // yields to proven: a proven strong model beats an
        // unproven standard one.
        assert_eq!(
            ranked_pick(
                Role::Chat,
                &infos,
                &HashMap::new(),
                &|_| true,
                &|id| id == "vendor/strong",
                "vendor/standard"
            )
            .as_deref(),
            Some("vendor/strong"),
            "chat: proven strong must beat unproven standard"
        );
    }

    #[test]
    fn proven_combo_candidate_beats_unproven_strong() {
        // The caller expands combo membership into the proven
        // predicate (any eligible member proven); a combo so
        // proven ranks ahead of a never-observed strong model
        // even though its guarantee tier is weak.
        let mut strong = info("vendor/strong");
        strong.tier = Some(QualityTier::Strong);
        strong.quality_score_milli = Some(950);
        let mut chain = ModelInfo::unknown("chain", "combo");
        chain.tier = Some(QualityTier::Weak);
        let infos = vec![strong, chain];
        for role in [Role::Boss, Role::Code, Role::Debug, Role::Chat] {
            assert_eq!(
                ranked_pick(
                    role,
                    &infos,
                    &HashMap::new(),
                    &|_| true,
                    &|id| id == "chain",
                    "vendor/strong"
                )
                .as_deref(),
                Some("chain"),
                "{role:?}: proven combo must beat unproven strong"
            );
        }
    }

    #[test]
    fn ready_before_tier_within_proven_unproven_order_unchanged() {
        let mut strong = info("vendor/strong");
        strong.tier = Some(QualityTier::Strong);
        let mut weak = info("vendor/weak");
        weak.tier = Some(QualityTier::Weak);
        let infos = vec![strong, weak];
        // Both proven: ready weak beats cooling strong — ready
        // comes before tier within the proven class.
        assert_eq!(
            ranked_pick(
                Role::Boss,
                &infos,
                &HashMap::new(),
                &|id| id == "vendor/weak",
                &|_| true,
                "vendor/strong"
            )
            .as_deref(),
            Some("vendor/weak"),
            "proven: ready before tier"
        );
        // Neither proven: the historical order is unchanged —
        // cooling strong still beats ready weak (tier first).
        assert_eq!(
            ranked_pick(
                Role::Boss,
                &infos,
                &HashMap::new(),
                &|id| id == "vendor/weak",
                &|_| false,
                "vendor/weak"
            )
            .as_deref(),
            Some("vendor/strong"),
            "unproven-only ranking unchanged: tier before ready"
        );
        // Unproven-only, both ready: strong beats weak as before.
        assert_eq!(
            ranked_pick(
                Role::Boss,
                &infos,
                &HashMap::new(),
                &|_| true,
                &|_| false,
                "vendor/weak"
            )
            .as_deref(),
            Some("vendor/strong"),
            "unproven-only ranking unchanged: tier decides"
        );
    }

    #[test]
    fn ranked_code_cooling_proven_yields_to_ready_proven_wave148() {
        // Wave 148 batch B (upstream instability): within
        // the proven class every role ranks ready ahead
        // of tier, but Code ranked its tool-support
        // class ahead of ready, so a proven cooling
        // tools-stated model beat a proven ready model
        // whose tool support was merely unstated and
        // every unconfigured code pick read cooling
        // while a proven route could serve now. A
        // cooling proven model yields to the next
        // proven one; tool support still decides among
        // equally-ready proven candidates.
        let mut cooling = info("vendor/cooling-tools");
        cooling.tier = Some(QualityTier::Strong);
        cooling.supports_tools = Some(true);
        let mut ready_model = info("vendor/ready-unknown-tools");
        ready_model.tier = Some(QualityTier::Weak);
        let infos = vec![cooling, ready_model];
        assert_eq!(
            ranked_pick(
                Role::Code,
                &infos,
                &HashMap::new(),
                &|id| id == "vendor/ready-unknown-tools",
                &|_| true,
                "vendor/cooling-tools"
            )
            .as_deref(),
            Some("vendor/ready-unknown-tools"),
            "code: ready proven beats cooling proven whatever the tools class"
        );
        // Both ready: the tools class still decides
        // ahead of tier within the proven class.
        assert_eq!(
            ranked_pick(
                Role::Code,
                &infos,
                &HashMap::new(),
                &|_| true,
                &|_| true,
                "vendor/ready-unknown-tools"
            )
            .as_deref(),
            Some("vendor/cooling-tools"),
            "code: tools class still decides among ready proven"
        );
    }

    #[test]
    fn one_success_sample_is_proven_but_not_rate_evidence() {
        // Wave 78 batch D: a single observed success (1/1) makes
        // a model proven — the route demonstrably serves — so it
        // activates ranking on its own (no metadata anywhere) and
        // beats the never-observed heuristic flagship for every
        // role. What 1/1 still is not: success-*rate* evidence.
        // Within the proven class its rate ranks as unknown until
        // the sample floor, so it cannot outrank another proven
        // model on rate alone.
        let infos = vec![info("openai/gpt-4o"), info("vendor/lucky")];
        let mut aggregates = HashMap::new();
        aggregates.insert(
            "vendor/lucky".to_string(),
            ModelUsageAggregate {
                model: "vendor/lucky".into(),
                latency_p50_ms: Some(10),
                success_rate: 1.0,
                samples: 1,
                success_samples: 1,
                ttft_p50_ms: None,
                ttft_samples: 0,
                throughput_p50_tps_milli: None,
                throughput_samples: 0,
            },
        );
        for role in [Role::Boss, Role::Code, Role::Debug, Role::Chat] {
            assert_eq!(
                ranked_pick(
                    role,
                    &infos,
                    &aggregates,
                    &|_| true,
                    &|_| false,
                    "openai/gpt-4o"
                )
                .as_deref(),
                Some("vendor/lucky"),
                "{role:?}: 1 success sample is proven and beats the heuristic"
            );
        }
        // Both proven at equal tier: the flagship is proven via
        // the predicate (health evidence), lucky only via its
        // 1-sample aggregate. Lucky's rate is below the evidence
        // floor, so it ranks as unknown and the heuristic
        // tiebreak keeps the flagship.
        let mut flagship = info("openai/gpt-4o");
        flagship.tier = Some(QualityTier::Strong);
        let mut lucky = info("vendor/lucky");
        lucky.tier = Some(QualityTier::Strong);
        let infos = vec![flagship, lucky];
        assert_eq!(
            ranked_pick(
                Role::Boss,
                &infos,
                &aggregates,
                &|_| true,
                &|id| id == "openai/gpt-4o",
                "openai/gpt-4o"
            )
            .as_deref(),
            Some("openai/gpt-4o"),
            "1/1 rate is anecdote within the proven class"
        );
        // At the floor, the same success rate is evidence and wins.
        aggregates.get_mut("vendor/lucky").unwrap().samples = MIN_EVIDENCE_SAMPLES;
        aggregates.get_mut("vendor/lucky").unwrap().success_samples = MIN_EVIDENCE_SAMPLES;
        assert_eq!(
            ranked_pick(
                Role::Boss,
                &infos,
                &aggregates,
                &|_| true,
                &|id| id == "openai/gpt-4o",
                "openai/gpt-4o"
            )
            .as_deref(),
            Some("vendor/lucky")
        );
        // A failure-only aggregate is not proven and does not
        // activate ranking on its own.
        let infos = vec![info("openai/gpt-4o"), info("vendor/unlucky")];
        let mut aggregates = HashMap::new();
        aggregates.insert(
            "vendor/unlucky".to_string(),
            ModelUsageAggregate {
                model: "vendor/unlucky".into(),
                latency_p50_ms: None,
                success_rate: 0.0,
                samples: 1,
                success_samples: 0,
                ttft_p50_ms: None,
                ttft_samples: 0,
                throughput_p50_tps_milli: None,
                throughput_samples: 0,
            },
        );
        for role in [Role::Boss, Role::Code, Role::Debug, Role::Chat] {
            assert_eq!(
                ranked_pick(
                    role,
                    &infos,
                    &aggregates,
                    &|_| true,
                    &|_| false,
                    "openai/gpt-4o"
                ),
                None,
                "{role:?}: one failure must not activate ranking"
            );
        }
    }

    #[test]
    fn chat_latency_evidence_counts_success_samples_not_total() {
        // vendor/lucky-fast: 5 samples, 1 success at 10ms. The
        // p50 rests on that single success, so Chat must not rank
        // it as the fast model ahead of a candidate whose p50
        // rests on 5 successes — the old total-samples floor did.
        let infos = vec![info("vendor/steady"), info("vendor/lucky-fast")];
        let mut aggregates = HashMap::new();
        aggregates.insert("vendor/steady".to_string(), agg(Some(200), 1.0));
        aggregates.insert(
            "vendor/lucky-fast".to_string(),
            ModelUsageAggregate {
                model: "vendor/lucky-fast".into(),
                latency_p50_ms: Some(10),
                success_rate: 0.2,
                samples: 5,
                success_samples: 1,
                ttft_p50_ms: None,
                ttft_samples: 0,
                throughput_p50_tps_milli: None,
                throughput_samples: 0,
            },
        );
        // Tier evidence activates ranking for both equally; only
        // latency separates them. (success_rate 0.2 also demotes
        // lucky-fast via success_ok — set it aside by checking
        // the pure-latency case below too.)
        let pick = ranked_pick(
            Role::Chat,
            &infos,
            &aggregates,
            &|_| true,
            &|_| false,
            "vendor/steady",
        );
        assert_eq!(pick.as_deref(), Some("vendor/steady"));

        // Pure latency: success rate decent (3/5) but only 3
        // success samples behind a 10ms p50 — still not latency
        // evidence, so steady (5 successes, 200ms) wins.
        aggregates
            .get_mut("vendor/lucky-fast")
            .unwrap()
            .success_rate = 0.6;
        aggregates
            .get_mut("vendor/lucky-fast")
            .unwrap()
            .success_samples = 3;
        let pick = ranked_pick(
            Role::Chat,
            &infos,
            &aggregates,
            &|_| true,
            &|_| false,
            "vendor/lucky-fast",
        );
        assert_eq!(
            pick.as_deref(),
            Some("vendor/steady"),
            "3 success samples is not latency evidence"
        );

        // At 5 success samples the fast p50 is evidence and wins.
        aggregates.get_mut("vendor/lucky-fast").unwrap().samples = 5;
        aggregates
            .get_mut("vendor/lucky-fast")
            .unwrap()
            .success_samples = 5;
        aggregates
            .get_mut("vendor/lucky-fast")
            .unwrap()
            .success_rate = 1.0;
        let pick = ranked_pick(
            Role::Chat,
            &infos,
            &aggregates,
            &|_| true,
            &|_| false,
            "vendor/steady",
        );
        assert_eq!(pick.as_deref(), Some("vendor/lucky-fast"));
    }

    #[test]
    fn ranked_chat_ttft_class_beats_measured_total() {
        // Mirrors auto_fast_ttft_class_beats_measured_total
        // (wave 63): b thinks long (total p50 5000) but its
        // TTFT p50 50 on 5 samples is the chat pick ahead of
        // a's proven total p50 100. c's TTFT 10 on 4 samples
        // is below the floor, so c ranks on total p50.
        // d is known-bad with a fast proven TTFT and stays
        // demoted ahead of any latency class.
        let infos = vec![
            info("vendor/a"),
            info("vendor/b"),
            info("vendor/c"),
            info("vendor/d"),
        ];
        let with_ttft = |total: u64, ttft: u64, ttft_samples: u64| {
            let mut a = agg(Some(total), 1.0);
            a.ttft_p50_ms = Some(ttft);
            a.ttft_samples = ttft_samples;
            a
        };
        let mut bad = with_ttft(5000, 10, 8);
        bad.success_rate = 0.2;
        bad.success_samples = 2;
        let mut aggregates = HashMap::new();
        aggregates.insert("vendor/a".to_string(), agg(Some(100), 1.0));
        aggregates.insert("vendor/b".to_string(), with_ttft(5000, 50, 5));
        aggregates.insert("vendor/c".to_string(), with_ttft(60, 10, 4));
        aggregates.insert("vendor/d".to_string(), bad);
        let pick = ranked_pick(
            Role::Chat,
            &infos,
            &aggregates,
            &|_| true,
            &|_| false,
            "vendor/a",
        );
        assert_eq!(
            pick.as_deref(),
            Some("vendor/b"),
            "TTFT class beats a faster measured total"
        );

        // Without b, c's 4-sample TTFT is anecdote: c falls
        // back to the total class and wins there (60 < 100),
        // it does not win on the unproven TTFT 10.
        let pick = ranked_pick(
            Role::Chat,
            &infos[..1]
                .iter()
                .chain(&infos[2..3])
                .cloned()
                .collect::<Vec<_>>(),
            &aggregates,
            &|_| true,
            &|_| false,
            "vendor/a",
        );
        assert_eq!(pick.as_deref(), Some("vendor/c"));

        // Known-bad demotes ahead of latency: d's proven
        // TTFT class does not rescue it against a.
        let pick = ranked_pick(
            Role::Chat,
            &[info("vendor/a"), info("vendor/d")],
            &aggregates,
            &|_| true,
            &|_| false,
            "vendor/d",
        );
        assert_eq!(pick.as_deref(), Some("vendor/a"));

        // TTFT evidence alone activates Chat ranking: no
        // tier, no total-latency evidence (2 success
        // samples), only a proven TTFT p50.
        let mut ttft_only = with_ttft(5000, 50, 5);
        ttft_only.latency_p50_ms = None;
        ttft_only.success_samples = 2;
        let mut aggregates = HashMap::new();
        aggregates.insert("vendor/b".to_string(), ttft_only);
        let pick = ranked_pick(
            Role::Chat,
            &[info("vendor/a"), info("vendor/b")],
            &aggregates,
            &|_| true,
            &|_| false,
            "vendor/a",
        );
        assert_eq!(
            pick.as_deref(),
            Some("vendor/b"),
            "proven TTFT activates ranking and beats unknown"
        );
    }

    #[test]
    fn combo_context_is_min_over_known_members() {
        assert_eq!(
            combo_context_min([Some(200_000), Some(64_000), Some(128_000)].into_iter()),
            Some(64_000),
            "min, not first member"
        );
        assert_eq!(
            combo_context_min([None, Some(64_000)].into_iter()),
            Some(64_000),
            "unknown members do not zero the figure"
        );
        assert_eq!(combo_context_min([None, None].into_iter()), None);
        assert_eq!(combo_context_min([].into_iter()), None);
    }

    #[test]
    fn leap_year_calculation() {
        assert!(is_leap_year(2000));
        assert!(is_leap_year(2024));
        assert!(!is_leap_year(1900));
        assert!(!is_leap_year(2025));
        assert!(!is_leap_year(2026));
    }

    // -- readiness evidence ----------------------------------------------

    const READINESS_TOML: &str = "[storage]\nsqlite_path = \"\"\n\
        [[providers]]\nid = \"p\"\nbase_url = \"https://93.184.216.34/v1\"\n\
        [[providers.models]]\nid = \"m\"\n\
        [[providers]]\nid = \"q\"\nbase_url = \"https://93.184.216.35/v1\"\n\
        [[providers.models]]\nid = \"m\"\n\
        [[combos]]\nname = \"chain\"\nmodels = [\"p/m\", \"q/m\"]\n\
        [roles.boss]\nmodel = \"p/m\"\n\
        [roles.code]\nmodel = \"q/m\"\n\
        [roles.debug]\nmodel = \"chain\"\n\
        [roles.chat]\nmodel = \"p/m\"\n";

    async fn readiness_state() -> Arc<AppState> {
        let cfg = vibe_router_config::AppConfig::parse_str(READINESS_TOML).expect("fixture");
        Arc::new(AppState::build(&cfg, None).await.expect("state builds"))
    }

    async fn assignment_json(state: &Arc<AppState>) -> serde_json::Value {
        let resp = get_assignment(
            State(state.clone()),
            axum::extract::OriginalUri("/v1/assignment".parse().unwrap()),
            axum::http::HeaderMap::new(),
        )
        .await;
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("body");
        serde_json::from_slice(&bytes).expect("json body")
    }

    #[tokio::test]
    async fn alias_role_context_window_resolves_like_status() {
        // Status/readiness resolve aliases to their target; the
        // context window must too — an alias role used to report
        // the boss/code default (marked defaulted) or null for
        // debug/chat despite a stated target context.
        let cfg = vibe_router_config::AppConfig::parse_str(
            "[storage]\nsqlite_path = \"\"\n\
             [[providers]]\nid = \"p\"\nbase_url = \"https://93.184.216.34/v1\"\n\
             [[providers.models]]\nid = \"m\"\ncontext = 424242\n\
             [[providers]]\nid = \"q\"\nbase_url = \"https://93.184.216.35/v1\"\n\
             [[providers.models]]\nid = \"m\"\ncontext = 111111\n\
             [[combos]]\nname = \"chain\"\nmodels = [\"p/m\", \"q/m\"]\n\
             [roles.boss]\nmodel = \"p/m\"\n\
             [roles.code]\nmodel = \"p/m\"\n\
             [roles.debug]\nmodel = \"p/m\"\n\
             [roles.chat]\nmodel = \"p/m\"\n",
        )
        .expect("fixture");
        let state = Arc::new(AppState::build(&cfg, None).await.expect("state builds"));
        state.registry.set_alias("boss-alias", "p/m");
        state.registry.set_alias("chain-alias", "chain");
        assert_eq!(resolve_context_window("boss-alias", &state), Some(424242));
        // Alias onto a combo: min over the combo's members.
        assert_eq!(resolve_context_window("chain-alias", &state), Some(111111));

        // End to end: a role configured with the alias reports
        // the target's stated window, not the default.
        {
            let mut roles = state.roles.write();
            let roles = roles.as_mut().expect("roles configured");
            roles.boss.as_mut().expect("boss").model = "boss-alias".to_string();
            roles.debug.as_mut().expect("debug").model = "chain-alias".to_string();
        }
        let v = assignment_json(&state).await;
        assert_eq!(v["roles"]["boss"]["model"], "boss-alias");
        assert_eq!(v["roles"]["boss"]["context_window"], 424242, "{v}");
        assert_eq!(v["roles"]["boss"]["context_window_defaulted"], false);
        assert_eq!(v["roles"]["debug"]["context_window"], 111111, "{v}");
    }

    /// Wave 139 batch B: an alias role's stated display
    /// name resolved order-dependently. The registry list
    /// is sorted and the alias entry itself is
    /// identity-only (name null), so the display-name
    /// find matching `id == model || id == target` hit
    /// the alias entry first whenever the alias sorted
    /// before its target and reported name null, while
    /// an alias sorting after the same target reported
    /// the target's stated name - beside tier/quality
    /// and offer, which already judge the target entry
    /// first. The models listing copies the target name
    /// onto the alias entry; assignment must state the
    /// same name either way.
    #[tokio::test]
    async fn alias_role_display_name_target_first_wave139() {
        let cfg = vibe_router_config::AppConfig::parse_str(
            "[storage]\nsqlite_path = \"\"\n\
             [[providers]]\nid = \"p\"\nbase_url = \"https://93.184.216.34/v1\"\n\
             [[providers.models]]\nid = \"m\"\nname = \"P Model\"\n\
             [roles.boss]\nmodel = \"p/m\"\n\
             [roles.code]\nmodel = \"p/m\"\n\
             [roles.debug]\nmodel = \"p/m\"\n\
             [roles.chat]\nmodel = \"p/m\"\n",
        )
        .expect("fixture");
        let state = Arc::new(AppState::build(&cfg, None).await.expect("state builds"));
        // One alias sorting before the target, one after.
        state.registry.set_alias("aaa-alias", "p/m");
        state.registry.set_alias("zzz-alias", "p/m");
        {
            let mut roles = state.roles.write();
            let roles = roles.as_mut().expect("roles configured");
            roles.boss.as_mut().expect("boss").model = "aaa-alias".to_string();
            roles.chat.as_mut().expect("chat").model = "zzz-alias".to_string();
        }
        let v = assignment_json(&state).await;
        assert_eq!(v["roles"]["boss"]["model"], "aaa-alias");
        assert_eq!(v["roles"]["boss"]["name"], "P Model", "{v}");
        assert_eq!(v["roles"]["chat"]["model"], "zzz-alias");
        assert_eq!(v["roles"]["chat"]["name"], "P Model", "{v}");
        // A concrete role keeps its own stated name.
        assert_eq!(v["roles"]["code"]["name"], "P Model", "{v}");
    }

    /// Wave 140 batch B: a configured role carrying a
    /// `:nitro` / `:floor` sort suffix is a valid request
    /// spelling (ingress strips it and sorts the base's
    /// chain), but assignment judged the suffixed string
    /// as a literal name: a declared concrete model, a
    /// combo, and an alias under the suffix all read
    /// unavailable with name/tier/offer null and the
    /// boss/code context defaulted, beside the same
    /// routes bare reading ready with stated metadata.
    /// The suffix is a request modifier, not a model:
    /// assignment must judge the base it sorts, exactly
    /// as ingress does (a literal declared suffixed id
    /// still judges itself).
    #[tokio::test]
    async fn sort_suffixed_role_judges_base_wave140() {
        let cfg = vibe_router_config::AppConfig::parse_str(
            "[storage]\nsqlite_path = \"\"\n\
             [[providers]]\nid = \"p\"\nbase_url = \"https://93.184.216.34/v1\"\n\
             [[providers.models]]\nid = \"m\"\nname = \"P Model\"\ncontext = 424242\n\
             [[providers]]\nid = \"q\"\nbase_url = \"https://93.184.216.35/v1\"\n\
             [[providers.models]]\nid = \"m\"\nname = \"Q Model\"\ncontext = 111111\n\
             [[combos]]\nname = \"chain\"\nmodels = [\"p/m\", \"q/m\"]\n\
             [roles.boss]\nmodel = \"p/m:nitro\"\n\
             [roles.code]\nmodel = \"chain:floor\"\n\
             [roles.debug]\nmodel = \"p/m\"\n\
             [roles.chat]\nmodel = \"p/m\"\n",
        )
        .expect("fixture");
        let state = Arc::new(AppState::build(&cfg, None).await.expect("state builds"));
        state.registry.set_alias("boss-alias", "p/m");
        {
            // An alias role is a runtime spelling (the
            // file config cannot name a runtime alias);
            // its suffixed form judges the target too.
            let mut roles = state.roles.write();
            let roles = roles.as_mut().expect("roles configured");
            roles.debug.as_mut().expect("debug").model = "boss-alias:nitro".to_string();
        }
        state
            .health
            .record("p/m", vibe_router_core::Outcome::Success);
        let v = assignment_json(&state).await;
        // Concrete suffixed role: same verdict/metadata
        // as the bare chat control on the same route.
        assert_eq!(v["roles"]["boss"]["model"], "p/m:nitro");
        assert_eq!(v["roles"]["boss"]["status"], "ready", "{v}");
        assert_eq!(
            v["roles"]["boss"]["readiness"]["basis"], "observed_success",
            "{v}"
        );
        assert_eq!(v["roles"]["boss"]["name"], "P Model", "{v}");
        assert_eq!(v["roles"]["boss"]["context_window"], 424242, "{v}");
        assert_eq!(v["roles"]["boss"]["context_window_defaulted"], false);
        assert_eq!(v["roles"]["chat"]["status"], "ready", "{v}");
        // Combo suffixed role: min member context, ready
        // through the proven member.
        assert_eq!(v["roles"]["code"]["status"], "ready", "{v}");
        assert_eq!(v["roles"]["code"]["context_window"], 111111, "{v}");
        assert_eq!(v["roles"]["code"]["context_window_defaulted"], false);
        // Alias suffixed role: the alias target judges.
        assert_eq!(v["roles"]["debug"]["status"], "ready", "{v}");
        assert_eq!(v["roles"]["debug"]["name"], "P Model", "{v}");
        assert_eq!(v["roles"]["debug"]["context_window"], 424242, "{v}");
        // A chained suffix names nothing ingress would
        // serve; it stays unavailable, never judged as
        // its inner base.
        {
            let mut roles = state.roles.write();
            let roles = roles.as_mut().expect("roles configured");
            roles.boss.as_mut().expect("boss").model = "p/m:nitro:floor".to_string();
        }
        // Past the payload TTL, or the cached payload
        // above answers this poll.
        tokio::time::sleep(std::time::Duration::from_millis(450)).await;
        let v = assignment_json(&state).await;
        assert_eq!(v["roles"]["boss"]["status"], "unavailable", "{v}");
    }

    /// Wave 144 batch B: exact twins (same endpoint,
    /// presentation, and keys, or the same keyless
    /// endpoint) share health (wave 97), credential
    /// verdicts, quota-dead sibling skipping, and
    /// persisted success (wave 132), but assignment
    /// metadata judged the raw spelling: a role on the
    /// bare twin read name/tier/quality/offer null and
    /// the boss context defaulted, beside the same
    /// account's other twin stating all of it - the
    /// alias (wave 139) and sort-suffix (wave 140)
    /// spelling class, twin form. Stated metadata fills
    /// unknown fields from the twin; the role's own
    /// stated fields still win, and a different
    /// endpoint is a different account and states
    /// nothing for it.
    #[tokio::test]
    async fn twin_role_metadata_fills_unknown_wave144() {
        let cfg = vibe_router_config::AppConfig::parse_str(
            "[storage]\nsqlite_path = \"\"\n\
             [[providers]]\nid = \"a\"\nbase_url = \"https://93.184.216.34/v1\"\n\
             [[providers.models]]\nid = \"m\"\nname = \"Twin Model\"\ncontext = 424242\n\
             tier = \"strong\"\nquality_score = 0.9\n\
             [[providers]]\nid = \"b\"\nbase_url = \"https://93.184.216.34/v1\"\n\
             [[providers.models]]\nid = \"m\"\nname = \"B Own Name\"\n\
             [[providers]]\nid = \"c\"\nbase_url = \"https://93.184.216.35/v1\"\n\
             [[providers.models]]\nid = \"m\"\n\
             [roles.boss]\nmodel = \"b/m\"\n\
             [roles.code]\nmodel = \"a/m\"\n\
             [roles.debug]\nmodel = \"c/m\"\n\
             [roles.chat]\nmodel = \"b/m\"\n",
        )
        .expect("fixture");
        let state = Arc::new(AppState::build(&cfg, None).await.expect("state builds"));
        // One-time-credit offer stated under twin a only.
        state.registry.set_catalog_models(
            "a",
            vec![vibe_router_core::ModelSpec {
                id: "m".into(),
                name: None,
                context: None,
                max_output: None,
                capabilities: Vec::new(),
                effort_levels: None,
                supports_tools: None,
                supports_vision: None,
                free: Some(true),
                price_micros: None,
                quality: None,
                stated_latency: None,
                stated_limits: None,
                stated_offer: vibe_router_core::StatedOffer::derive(
                    Some("credits_only"),
                    Some("free_credits"),
                    Some(true),
                    Some(5_000_000),
                    None,
                    None,
                    None,
                    None,
                ),
            }],
        );
        let v = assignment_json(&state).await;
        // Bare twin: own stated name wins, the rest
        // fills from the twin's stated metadata.
        assert_eq!(v["roles"]["boss"]["model"], "b/m");
        assert_eq!(v["roles"]["boss"]["name"], "B Own Name", "{v}");
        assert_eq!(v["roles"]["boss"]["tier"], "strong", "{v}");
        assert_eq!(v["roles"]["boss"]["quality_score"], 0.9, "{v}");
        assert_eq!(v["roles"]["boss"]["context_window"], 424242, "{v}");
        assert_eq!(v["roles"]["boss"]["context_window_defaulted"], false);
        assert_eq!(
            v["roles"]["boss"]["offer"]["type"], "one_time_credit",
            "{v}"
        );
        assert_eq!(v["roles"]["chat"]["tier"], "strong", "{v}");
        assert_eq!(v["roles"]["chat"]["context_window"], 424242, "{v}");
        // Stated twin control unchanged.
        assert_eq!(v["roles"]["code"]["name"], "Twin Model", "{v}");
        assert_eq!(v["roles"]["code"]["tier"], "strong", "{v}");
        // Different endpoint: a different account, its
        // metadata stays honestly unknown.
        assert!(v["roles"]["debug"]["name"].is_null(), "{v}");
        assert!(v["roles"]["debug"]["tier"].is_null(), "{v}");
        assert!(v["roles"]["debug"]["context_window"].is_null(), "{v}");
        assert!(v["roles"]["debug"]["offer"].is_null(), "{v}");
    }

    #[tokio::test]
    async fn catalog_replay_pending_labelled_wave97() {
        // Wave 97 batch B (deferred catalog readiness
        // gate, labelling form): while the first catalog
        // replay is pending the payload says so, so null
        // tier/quality in that window does not read as
        // stated-unknown; clearing it flips the label on
        // the next poll (generation bump beats the TTL).
        let state = readiness_state().await;
        let v = assignment_json(&state).await;
        assert_eq!(v["catalog_replay_pending"], false, "{v}");
        state.set_catalog_replay_pending(true);
        let v = assignment_json(&state).await;
        assert_eq!(v["catalog_replay_pending"], true, "{v}");
        state.set_catalog_replay_pending(false);
        let v = assignment_json(&state).await;
        assert_eq!(v["catalog_replay_pending"], false, "{v}");
    }

    #[tokio::test]
    async fn readiness_fresh_roles_are_ready_but_never_observed() {
        let state = readiness_state().await;
        let v = assignment_json(&state).await;
        for role in ["boss", "code", "debug", "chat"] {
            assert_eq!(v["roles"][role]["status"], "ready", "{role}");
            let r = &v["roles"][role]["readiness"];
            assert_eq!(r["basis"], "never_observed", "{role}: {r}");
            assert!(r["last_success_age_secs"].is_null(), "{role}");
            assert!(r["last_error_status"].is_null(), "{role}");
            assert!(r["last_error_age_secs"].is_null(), "{role}");
            assert!(r["retry_after_secs"].is_null(), "{role}");
        }
        assert_eq!(v["offline_fallback_recommended"], false);
    }

    #[tokio::test]
    async fn readiness_after_success_is_observed_success() {
        let state = readiness_state().await;
        state
            .health
            .record("p/m", vibe_router_core::Outcome::Success);
        let v = assignment_json(&state).await;
        // Configured-role path carries readiness too.
        assert_eq!(v["roles"]["boss"]["model"], "p/m");
        let r = &v["roles"]["boss"]["readiness"];
        assert_eq!(r["basis"], "observed_success", "{r}");
        assert_eq!(r["last_success_age_secs"], 0);
        assert!(r["last_error_status"].is_null());
        // The combo's ready members include the proven p/m.
        assert_eq!(
            v["roles"]["debug"]["readiness"]["basis"],
            "observed_success"
        );
        // q/m alone is still untested.
        assert_eq!(v["roles"]["code"]["readiness"]["basis"], "never_observed");
    }

    #[tokio::test]
    async fn readiness_failure_is_cooling_with_error_and_retry_after() {
        let state = readiness_state().await;
        state
            .health
            .record("p/m", vibe_router_core::Outcome::fallback(503));
        let v = assignment_json(&state).await;
        assert_eq!(v["roles"]["boss"]["status"], "cooling");
        let r = &v["roles"]["boss"]["readiness"];
        assert_eq!(r["basis"], "cooling", "{r}");
        assert_eq!(r["last_error_status"], 503);
        assert_eq!(r["last_error_age_secs"], 0);
        assert!(r["last_success_age_secs"].is_null());
        assert!(
            r["retry_after_secs"].as_u64().is_some_and(|s| s >= 1),
            "retry-after present while cooling: {r}"
        );
        // Combo still ready via q/m; offline semantics unchanged
        // (code role ready, so no fallback recommendation).
        assert_eq!(v["roles"]["debug"]["status"], "ready");
        assert_eq!(v["offline_fallback_recommended"], false);
    }

    #[test]
    fn readiness_retry_after_never_zero_wave130() {
        // A reopening inside the final millisecond (or the
        // defensive zero from a missing cooldown_remaining)
        // must ceil to 1, never read as "retry now" (0)
        // while the status still says cooling: the old
        // as_millis().div_ceil(1000) floored sub-ms to 0.
        for retry_after in [
            std::time::Duration::ZERO,
            std::time::Duration::from_micros(500),
            std::time::Duration::from_millis(1),
        ] {
            let r = readiness_json("cooling", None, None, Some(retry_after));
            assert_eq!(r["retry_after_secs"], 1, "{retry_after:?}: {r}");
        }
        let r = readiness_json(
            "cooling",
            None,
            None,
            Some(std::time::Duration::from_millis(1500)),
        );
        assert_eq!(r["retry_after_secs"], 2, "{r}");
    }

    #[tokio::test]
    async fn readiness_cooldown_expiry_shows_last_error_no_success() {
        let state = readiness_state().await;
        state.health.record(
            "p/m",
            vibe_router_core::Outcome::Fallback(
                vibe_router_core::Fallback::new(502)
                    .with_cooldown(std::time::Duration::from_millis(1)),
            ),
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        let v = assignment_json(&state).await;
        assert_eq!(v["roles"]["boss"]["status"], "ready");
        let r = &v["roles"]["boss"]["readiness"];
        // No success observed by this process, but the failure is
        // on record and must not be hidden behind the basis.
        assert_eq!(r["basis"], "never_observed", "{r}");
        assert!(r["last_success_age_secs"].is_null());
        assert_eq!(r["last_error_status"], 502);
        assert!(r["retry_after_secs"].is_null());
    }

    #[tokio::test]
    async fn assignment_provider_scope_cools_sibling_roles() {
        // Wave 89 batch B: a provider-scope quota verdict on
        // p/m cools sibling p/n in assignment status/readiness
        // through health evidence; a combo with a distinct
        // provider member stays ready.
        let cfg = vibe_router_config::AppConfig::parse_str(
            "[storage]\nsqlite_path = \"\"\n\
             [[providers]]\nid = \"p\"\nbase_url = \"https://93.184.216.34/v1\"\n\
             [[providers.models]]\nid = \"m\"\n\
             [[providers.models]]\nid = \"n\"\n\
             [[providers]]\nid = \"q\"\nbase_url = \"https://93.184.216.35/v1\"\n\
             [[providers.models]]\nid = \"m\"\n\
             [[combos]]\nname = \"chain\"\nmodels = [\"p/n\", \"q/m\"]\n\
             [roles.boss]\nmodel = \"p/n\"\n\
             [roles.code]\nmodel = \"q/m\"\n\
             [roles.debug]\nmodel = \"chain\"\n\
             [roles.chat]\nmodel = \"p/m\"\n",
        )
        .expect("fixture");
        let state = Arc::new(AppState::build(&cfg, None).await.expect("state builds"));
        state.health.record(
            "p/m",
            vibe_router_core::Outcome::Fallback(
                vibe_router_core::Fallback::new(429)
                    .with_scope(vibe_router_core::CooldownScope::Provider)
                    .with_cooldown(std::time::Duration::from_secs(600)),
            ),
        );
        let v = assignment_json(&state).await;
        assert_eq!(v["roles"]["boss"]["status"], "cooling", "{v}");
        assert_eq!(v["roles"]["boss"]["readiness"]["basis"], "cooling");
        assert!(
            v["roles"]["boss"]["readiness"]["retry_after_secs"]
                .as_u64()
                .is_some_and(|s| s >= 1),
            "{v}"
        );
        assert_eq!(v["roles"]["chat"]["status"], "cooling");
        assert_eq!(v["roles"]["code"]["status"], "ready");
        assert_eq!(v["roles"]["debug"]["status"], "ready", "combo via q/m");
    }

    #[tokio::test]
    async fn readiness_rate_limited_basis() {
        let state = readiness_state().await;
        state.health.set_rpm("p/m", 1, 0);
        assert!(state.health.reserve("p/m").is_ready());
        let v = assignment_json(&state).await;
        assert_eq!(v["roles"]["boss"]["status"], "rate_limited");
        let r = &v["roles"]["boss"]["readiness"];
        assert_eq!(r["basis"], "rate_limited", "{r}");
        assert!(r["retry_after_secs"].as_u64().is_some_and(|s| s >= 1));
    }

    #[tokio::test]
    async fn readiness_combo_mixed_members() {
        let state = readiness_state().await;
        // p/m cooling after a failure, q/m ready but untested:
        // combo is ready, never_observed (no member has succeeded),
        // freshest error shown, no retry-after (a route can serve).
        state
            .health
            .record("p/m", vibe_router_core::Outcome::fallback(503));
        let v = assignment_json(&state).await;
        let r = &v["roles"]["debug"]["readiness"];
        assert_eq!(v["roles"]["debug"]["status"], "ready");
        assert_eq!(r["basis"], "never_observed", "{r}");
        assert_eq!(r["last_error_status"], 503);
        assert!(r["retry_after_secs"].is_null());

        // q/m succeeds: freshest ready-member success grounds it.
        state
            .health
            .record("q/m", vibe_router_core::Outcome::Success);
        let v = assignment_json(&state).await;
        let r = &v["roles"]["debug"]["readiness"];
        assert_eq!(r["basis"], "observed_success", "{r}");
        assert_eq!(r["last_success_age_secs"], 0);

        // Both cooling: soonest reopening wins.
        state.health.record(
            "q/m",
            vibe_router_core::Outcome::Fallback(
                vibe_router_core::Fallback::new(500)
                    .with_cooldown(std::time::Duration::from_secs(5)),
            ),
        );
        let v = assignment_json(&state).await;
        assert_eq!(v["roles"]["debug"]["status"], "cooling");
        let r = &v["roles"]["debug"]["readiness"];
        assert_eq!(r["basis"], "cooling", "{r}");
        let retry = r["retry_after_secs"].as_u64().expect("retry-after");
        assert!((1..=5).contains(&retry), "soonest member reopening: {r}");
    }

    #[tokio::test]
    async fn readiness_proven_member_cooling_ready_member_untested_wave86() {
        // Wave 86 batch C: p/m proved itself, then cooled;
        // q/m is ready but untested. The combo used to read
        // proven-ready `observed_success` with p/m's age even
        // though the route that would serve (q/m) never has.
        let state = readiness_state().await;
        state
            .health
            .record("p/m", vibe_router_core::Outcome::Success);
        state
            .health
            .record("p/m", vibe_router_core::Outcome::fallback(503));
        let v = assignment_json(&state).await;
        assert_eq!(v["roles"]["debug"]["status"], "ready");
        let r = &v["roles"]["debug"]["readiness"];
        assert_eq!(r["basis"], "observed_success_not_ready_member", "{r}");
        assert!(
            r["last_success_age_secs"].is_null(),
            "age is the ready members' (none), not the cooling member's: {r}"
        );
        assert!(r["retry_after_secs"].is_null(), "{r}");

        // Persisted-only variant: aggregate success belongs
        // solely to the cooling member.
        let state = readiness_state().await;
        state
            .record_usage(vibe_router_storage::UsageRecord {
                requested_model: "p/m".to_string(),
                served_model: "p/m".to_string(),
                provider: "p".to_string(),
                status: 200,
                ..Default::default()
            })
            .await;
        state
            .health
            .record("p/m", vibe_router_core::Outcome::fallback(503));
        let v = assignment_json(&state).await;
        let r = &v["roles"]["debug"]["readiness"];
        assert_eq!(r["basis"], "observed_success_not_ready_member", "{r}");
        assert!(r["last_success_age_secs"].is_null(), "{r}");
    }

    #[tokio::test]
    async fn split_combo_does_not_outrank_proven_ready_single_wave88() {
        // Wave 88 batch C: the combo's proven member is
        // cooling and its ready member is untested, but the
        // ranked pick combined proven-from-one with
        // ready-from-another and beat a proven+ready single.
        // A combo ranks proven only when a ready member is
        // proven.
        let cfg = vibe_router_config::AppConfig::parse_str(
            "[storage]\nsqlite_path = \"\"\n\
             [[providers]]\nid = \"p\"\nbase_url = \"https://93.184.216.34/v1\"\n\
             [[providers.models]]\nid = \"m\"\ntier = \"strong\"\nquality_score = 0.9\nsupports_tools = true\n\
             [[providers]]\nid = \"q\"\nbase_url = \"https://93.184.216.35/v1\"\n\
             [[providers.models]]\nid = \"m\"\ntier = \"strong\"\nquality_score = 0.9\nsupports_tools = true\n\
             [[providers]]\nid = \"r\"\nbase_url = \"https://93.184.216.36/v1\"\n\
             [[providers.models]]\nid = \"m\"\ntier = \"standard\"\nquality_score = 0.4\nsupports_tools = true\n\
             [[combos]]\nname = \"chain\"\nmodels = [\"p/m\", \"q/m\"]\n",
        )
        .expect("fixture");
        let state = Arc::new(AppState::build(&cfg, None).await.expect("state builds"));
        state
            .health
            .record("p/m", vibe_router_core::Outcome::Success);
        state
            .health
            .record("p/m", vibe_router_core::Outcome::fallback(503));
        state
            .health
            .record("r/m", vibe_router_core::Outcome::Success);
        let v = assignment_json(&state).await;
        for role in ["boss", "code", "debug", "chat"] {
            assert_eq!(v["roles"][role]["model"], "r/m", "{role}: {v}");
        }
    }

    #[tokio::test]
    async fn combo_own_name_aggregate_does_not_prove_ready_member_wave88() {
        // Wave 88 batch C: after a restart, a multi-member
        // combo's own-name aggregate success resurfaced as
        // proven-ready although no ready member is proven
        // (the success may belong to any member). A
        // single-member combo keeps the proof: its only
        // member must have served.
        let cfg = vibe_router_config::AppConfig::parse_str(&format!(
            "{READINESS_TOML}\
             [[combos]]\nname = \"solo\"\nmodels = [\"p/m\"]\n"
        ))
        .expect("fixture");
        let state = Arc::new(AppState::build(&cfg, None).await.expect("state builds"));
        let floor = DataPolicyRequirement::default();
        let ceiling = PriceCeiling::default();
        let mut aggregates = HashMap::new();
        for id in ["chain", "solo"] {
            aggregates.insert(
                id.to_string(),
                ModelUsageAggregate {
                    model: id.into(),
                    latency_p50_ms: None,
                    success_rate: 1.0,
                    samples: 1,
                    success_samples: 1,
                    ttft_p50_ms: None,
                    ttft_samples: 0,
                    throughput_p50_tps_milli: None,
                    throughput_samples: 0,
                },
            );
        }
        let chain = get_model_readiness(
            "chain",
            &state,
            &floor,
            &ceiling,
            &aggregates,
            &HashSet::new(),
        );
        assert_eq!(
            chain["basis"], "observed_success_not_ready_member",
            "{chain}"
        );
        assert!(chain["last_success_age_secs"].is_null(), "{chain}");
        let solo = get_model_readiness(
            "solo",
            &state,
            &floor,
            &ceiling,
            &aggregates,
            &HashSet::new(),
        );
        assert_eq!(solo["basis"], "observed_success", "{solo}");
    }

    #[tokio::test]
    async fn combo_context_ignores_ineligible_members_wave88() {
        // Wave 88 batch C: a combo member the driver drops
        // (here an alias member, and a nested combo member)
        // still lowered the reported context window through
        // recursion, although it can never serve.
        let cfg = vibe_router_config::AppConfig::parse_str(
            "[storage]\nsqlite_path = \"\"\n\
             [[providers]]\nid = \"p\"\nbase_url = \"https://93.184.216.34/v1\"\n\
             [[providers.models]]\nid = \"big\"\ncontext = 200000\n\
             [[providers.models]]\nid = \"small\"\ncontext = 8000\n\
             [[combos]]\nname = \"inner\"\nmodels = [\"p/small\"]\n",
        )
        .expect("fixture");
        let state = Arc::new(AppState::build(&cfg, None).await.expect("state builds"));
        state.registry.set_alias("small-alias", "p/small");
        // Stored combo bypassing write-time validation, as a
        // hand-edited store can carry.
        state
            .registry
            .set_runtime_combo(vibe_router_core::Combo::new(
                "chain",
                vec![
                    "p/big".to_string(),
                    "small-alias".to_string(),
                    "inner".to_string(),
                ],
            ));
        assert_eq!(resolve_context_window("chain", &state), Some(200000));
    }

    const FLOOR_TOML: &str = "[storage]\nsqlite_path = \"\"\n\
        [strategy.data_policy]\nrequire_no_training = true\n\
        [[providers]]\nid = \"p\"\nbase_url = \"https://93.184.216.34/v1\"\n\
        [[providers.models]]\nid = \"m\"\ntier = \"strong\"\n\
        [[providers]]\nid = \"q\"\nbase_url = \"https://93.184.216.35/v1\"\n\
        [providers.data_policy]\ntraining = false\n\
        [[providers.models]]\nid = \"m\"\ntier = \"weak\"\n\
        [[combos]]\nname = \"chain\"\nmodels = [\"p/m\", \"q/m\"]\n";

    #[tokio::test]
    async fn assignment_respects_operator_data_policy_floor() {
        // Wave 40 audit A2: /v1/assignment ignored the operator
        // data-policy floor — a configured role on an ineligible
        // provider reported "ready" though the driver would
        // never route to it under the floor, and ranked picks
        // could choose ineligible models. Configured ineligible
        // roles are unavailable with a distinct honest basis; a
        // combo with an eligible member still serves through it.
        let cfg = vibe_router_config::AppConfig::parse_str(&format!(
            "{FLOOR_TOML}\
             [roles.boss]\nmodel = \"p/m\"\n\
             [roles.code]\nmodel = \"q/m\"\n\
             [roles.debug]\nmodel = \"chain\"\n\
             [roles.chat]\nmodel = \"p/m\"\n"
        ))
        .expect("fixture");
        let state = Arc::new(AppState::build(&cfg, None).await.expect("state builds"));
        let v = assignment_json(&state).await;
        assert_eq!(v["roles"]["boss"]["model"], "p/m", "configured name kept");
        assert_eq!(v["roles"]["boss"]["status"], "unavailable", "{v}");
        let r = &v["roles"]["boss"]["readiness"];
        assert_eq!(r["basis"], "data_policy_ineligible", "{r}");
        assert!(r["last_success_age_secs"].is_null(), "{r}");
        assert!(r["retry_after_secs"].is_null(), "{r}");
        assert_eq!(v["roles"]["chat"]["status"], "unavailable", "{v}");
        assert_eq!(
            v["roles"]["chat"]["readiness"]["basis"], "data_policy_ineligible",
            "{v}"
        );
        // Eligible configured role and mixed combo (eligible
        // member q/m) are ready as before.
        assert_eq!(v["roles"]["code"]["status"], "ready", "{v}");
        assert_eq!(v["roles"]["debug"]["status"], "ready", "{v}");
        assert_eq!(v["offline_fallback_recommended"], false, "{v}");
    }

    #[tokio::test]
    async fn assignment_floor_judges_passthrough_and_drops_stored_invalid_members() {
        // Wave 81 batch B: the policy map came only from
        // registry.list(), which has no entry for a
        // passthrough model, so an eligible passthrough
        // role (and a mixed combo serving through it)
        // reported unavailable under the floor. The other
        // direction: a stored combo member naming an alias
        // or an inner combo counted as a ready member,
        // though the driver drops such members and the
        // remaining concrete member is floor-ineligible.
        let cfg = vibe_router_config::AppConfig::parse_str(
            "[storage]\nsqlite_path = \"\"\n\
             [strategy.data_policy]\nrequire_no_training = true\n\
             [[providers]]\nid = \"p\"\nbase_url = \"https://93.184.216.34/v1\"\n\
             [[providers.models]]\nid = \"m\"\n\
             [[providers]]\nid = \"q\"\nbase_url = \"https://93.184.216.35/v1\"\n\
             passthrough = true\n\
             [providers.data_policy]\ntraining = false\n\
             [[providers]]\nid = \"r\"\nbase_url = \"https://93.184.216.36/v1\"\n\
             [providers.data_policy]\ntraining = false\n\
             [[providers.models]]\nid = \"m\"\n\
             [[combos]]\nname = \"mixed\"\nmodels = [\"p/m\", \"q/anything\"]\n\
             [[combos]]\nname = \"inner\"\nmodels = [\"r/m\"]\n\
             [roles.boss]\nmodel = \"p/m\"\n\
             [roles.code]\nmodel = \"p/m\"\n\
             [roles.debug]\nmodel = \"p/m\"\n\
             [roles.chat]\nmodel = \"p/m\"\n",
        )
        .expect("fixture");
        let state = Arc::new(AppState::build(&cfg, None).await.expect("state builds"));
        state.registry.set_alias("alias-to-r", "r/m");
        state.registry.set_alias("pass-alias", "q/anything");
        // Stored combos bypassing write-time validation,
        // as a hand-edited store can carry.
        state
            .registry
            .set_runtime_combo(vibe_router_core::Combo::new(
                "stored-alias",
                vec!["alias-to-r".to_string(), "p/m".to_string()],
            ));
        state
            .registry
            .set_runtime_combo(vibe_router_core::Combo::new(
                "stored-inner",
                vec!["inner".to_string(), "p/m".to_string()],
            ));
        state
            .registry
            .set_runtime_combo(vibe_router_core::Combo::new(
                "stored-junk",
                vec![
                    "malformed".to_string(),
                    "p/m".to_string(),
                    "p/m".to_string(),
                ],
            ));
        {
            let mut roles = state.roles.write();
            let roles = roles.as_mut().expect("roles configured");
            roles.boss.as_mut().expect("boss").model = "q/anything".to_string();
            roles.code.as_mut().expect("code").model = "mixed".to_string();
            roles.debug.as_mut().expect("debug").model = "stored-alias".to_string();
            roles.chat.as_mut().expect("chat").model = "stored-inner".to_string();
        }
        let v = assignment_json(&state).await;
        assert_eq!(v["roles"]["boss"]["status"], "ready", "passthrough: {v}");
        assert_eq!(v["roles"]["code"]["status"], "ready", "mixed combo: {v}");
        for role in ["debug", "chat"] {
            assert_eq!(v["roles"][role]["status"], "unavailable", "{role}: {v}");
            assert_eq!(
                v["roles"][role]["readiness"]["basis"], "data_policy_ineligible",
                "{role}: {v}"
            );
        }
        // Alias onto the passthrough model, and the
        // malformed/duplicate stored combo.
        {
            let mut roles = state.roles.write();
            let roles = roles.as_mut().expect("roles configured");
            roles.boss.as_mut().expect("boss").model = "pass-alias".to_string();
            roles.debug.as_mut().expect("debug").model = "stored-junk".to_string();
        }
        let v = assignment_json(&state).await;
        assert_eq!(
            v["roles"]["boss"]["status"], "ready",
            "alias passthrough: {v}"
        );
        assert_eq!(v["roles"]["debug"]["status"], "unavailable", "{v}");
        assert_eq!(
            v["roles"]["debug"]["readiness"]["basis"], "data_policy_ineligible",
            "{v}"
        );
    }

    #[tokio::test]
    async fn augment_examines_bounded_observed_candidates_wave92() {
        // Wave 92 batch B: augmentation screened every
        // aggregate key (client-minted cardinality) until
        // 64 were added. Only the top AUGMENT_EXAMINED_CAP
        // observed names by success samples are examined
        // now; a resolvable name ranked below a wall of
        // unresolvable ones is omitted, while one ranked
        // inside the bound still augments.
        let cfg = vibe_router_config::AppConfig::parse_str(
            "[storage]\nsqlite_path = \"\"\n\
             [[providers]]\nid = \"q\"\nbase_url = \"https://93.184.216.35/v1\"\n\
             passthrough = true\n",
        )
        .expect("fixture");
        let state = AppState::build(&cfg, None).await.expect("state builds");
        let aggregate = |model: &str, success_samples: u64| ModelUsageAggregate {
            model: model.to_string(),
            latency_p50_ms: Some(10),
            success_rate: 1.0,
            samples: success_samples,
            success_samples,
            ttft_p50_ms: None,
            ttft_samples: 0,
            throughput_p50_tps_milli: None,
            throughput_samples: 0,
        };
        let mut aggregates: HashMap<String, ModelUsageAggregate> = (0..AUGMENT_EXAMINED_CAP + 100)
            .map(|i| {
                let name = format!("nope/m{i}");
                (name.clone(), aggregate(&name, 1_000))
            })
            .collect();
        aggregates.insert("q/proven".to_string(), aggregate("q/proven", 1));
        let mut list = state.registry.list();
        augment_advertised_models(&mut list, &state, &aggregates, &HashSet::new(), &[]);
        assert!(
            !list.iter().any(|m| m.id == "q/proven"),
            "below the examined bound: omitted, not screened to"
        );
        // Ranked inside the bound, the same name augments.
        aggregates.insert("q/proven".to_string(), aggregate("q/proven", 2_000));
        let mut list = state.registry.list();
        augment_advertised_models(&mut list, &state, &aggregates, &HashSet::new(), &[]);
        assert!(
            list.iter().any(|m| m.id == "q/proven"),
            "inside the examined bound: augmented"
        );
        // History-only proven name (aged out of the 24h
        // aggregates) still augments.
        let history: HashSet<String> = ["q/proven".to_string()].into_iter().collect();
        let mut list = state.registry.list();
        augment_advertised_models(&mut list, &state, &HashMap::new(), &history, &[]);
        assert!(
            list.iter().any(|m| m.id == "q/proven"),
            "proven history augments without a fresh aggregate"
        );
    }

    #[tokio::test]
    async fn assignment_respects_operator_price_ceiling() {
        // Wave 40 batch B: the operator price ceiling binds
        // assignment like the data-policy floor — a configured
        // role on an over-ceiling model is unavailable with
        // basis `price_ceiling_ineligible`, never ready; a
        // combo with an eligible member serves through it.
        let cfg = vibe_router_config::AppConfig::parse_str(
            "[storage]\nsqlite_path = \"\"\n\
             [strategy]\nmax_price_input_per_mtok = 1.5\n\
             [[providers]]\nid = \"p\"\nbase_url = \"https://93.184.216.34/v1\"\n\
             [[providers.models]]\nid = \"m\"\ntier = \"strong\"\n\
             price_micros = { prompt = 50000000, completion = 50000000 }\n\
             [[providers]]\nid = \"q\"\nbase_url = \"https://93.184.216.35/v1\"\n\
             [[providers.models]]\nid = \"m\"\ntier = \"weak\"\n\
             price_micros = { prompt = 1000000, completion = 2000000 }\n\
             [[combos]]\nname = \"chain\"\nmodels = [\"p/m\", \"q/m\"]\n\
             [roles.boss]\nmodel = \"p/m\"\n\
             [roles.code]\nmodel = \"q/m\"\n\
             [roles.debug]\nmodel = \"chain\"\n\
             [roles.chat]\nmodel = \"p/m\"\n",
        )
        .expect("fixture");
        let state = Arc::new(AppState::build(&cfg, None).await.expect("state builds"));
        let v = assignment_json(&state).await;
        assert_eq!(v["roles"]["boss"]["model"], "p/m", "configured name kept");
        assert_eq!(v["roles"]["boss"]["status"], "unavailable", "{v}");
        let r = &v["roles"]["boss"]["readiness"];
        assert_eq!(r["basis"], "price_ceiling_ineligible", "{r}");
        assert_eq!(v["roles"]["code"]["status"], "ready", "{v}");
        assert_eq!(v["roles"]["debug"]["status"], "ready", "{v}");
    }

    #[tokio::test]
    async fn assignment_free_only_pick_never_chooses_paid_or_unknown() {
        // Wave 89 batch B: server.auto_free_only binds the
        // unconfigured assignment picks too — a stated-strong
        // paid model and a stated-strong unknown-price model
        // must not outrank the known-free weak one.
        let cfg = vibe_router_config::AppConfig::parse_str(
            "[storage]\nsqlite_path = \"\"\n\
             [server]\nauto_free_only = true\nauto_combos = false\n\
             [[providers]]\nid = \"paid\"\nbase_url = \"https://93.184.216.34/v1\"\n\
             [[providers.models]]\nid = \"m\"\ntier = \"strong\"\nquality_score = 0.95\nfree = false\n\
             [[providers]]\nid = \"unknown\"\nbase_url = \"https://93.184.216.35/v1\"\n\
             [[providers.models]]\nid = \"m\"\ntier = \"strong\"\nquality_score = 0.9\n\
             [[providers]]\nid = \"free\"\nbase_url = \"https://93.184.216.36/v1\"\n\
             [[providers.models]]\nid = \"m\"\ntier = \"weak\"\nquality_score = 0.3\nfree = true\n",
        )
        .expect("fixture");
        let state = Arc::new(AppState::build(&cfg, None).await.expect("state builds"));
        let v = assignment_json(&state).await;
        for role in ["boss", "code", "debug", "chat"] {
            assert_eq!(
                v["roles"][role]["model"], "free/m",
                "{role} free-only pick: {v}"
            );
            assert_eq!(v["roles"][role]["status"], "ready", "{role}: {v}");
        }
    }

    #[tokio::test]
    async fn assignment_over_budget_picks_known_free_configured_paid_not_ready_wave92() {
        // Wave 92 batch A: assignment ignored daily-budget
        // exhaustion. Over budget the driver serves only
        // known-free candidates, so unconfigured picks must
        // land on the known-free ready route (never the
        // stated-strong paid/unknown ones), and a configured
        // paid role must not read plain ready.
        let cfg = vibe_router_config::AppConfig::parse_str(
            "[storage]\nsqlite_path = \"\"\n\
             [server]\nauto_combos = false\n\
             [limits]\ndaily_budget_micros = 1\n\
             [[providers]]\nid = \"paid\"\nbase_url = \"https://93.184.216.34/v1\"\n\
             [[providers.models]]\nid = \"m\"\ntier = \"strong\"\nquality_score = 0.95\nfree = false\n\
             [[providers]]\nid = \"unknown\"\nbase_url = \"https://93.184.216.35/v1\"\n\
             [[providers.models]]\nid = \"m\"\ntier = \"strong\"\nquality_score = 0.9\n\
             [[providers]]\nid = \"free\"\nbase_url = \"https://93.184.216.36/v1\"\n\
             [[providers.models]]\nid = \"m\"\ntier = \"weak\"\nquality_score = 0.3\nfree = true\n\
             [roles.boss]\nmodel = \"paid/m\"\n",
        )
        .expect("fixture");
        let state = Arc::new(AppState::build(&cfg, None).await.expect("state builds"));
        // No same-day spend total cached: the gate fails
        // closed, exactly as the driver sees it.
        let v = assignment_json(&state).await;
        assert_eq!(
            v["roles"]["boss"]["model"], "paid/m",
            "configured name kept: {v}"
        );
        assert_eq!(v["roles"]["boss"]["status"], "unavailable", "{v}");
        assert_eq!(
            v["roles"]["boss"]["readiness"]["basis"], "daily_budget_exceeded",
            "{v}"
        );
        for role in ["code", "debug", "chat"] {
            assert_eq!(
                v["roles"][role]["model"], "free/m",
                "{role} over-budget pick: {v}"
            );
            assert_eq!(v["roles"][role]["status"], "ready", "{role}: {v}");
        }
        // The known-free route cooling: no unconfigured
        // role may read ready through a paid/unknown route.
        state.health.record(
            "free/m",
            vibe_router_core::Outcome::Fallback(
                vibe_router_core::Fallback::new(503)
                    .with_cooldown(std::time::Duration::from_secs(600)),
            ),
        );
        let v = assignment_json(&state).await;
        for role in ["code", "debug", "chat"] {
            assert_ne!(
                v["roles"][role]["status"], "ready",
                "{role} must not read ready over budget: {v}"
            );
        }
    }

    #[tokio::test]
    async fn assignment_free_only_no_free_fallback_status_honest_wave92() {
        // Wave 92 batch A: under auto_free_only with no
        // free route at all, the heuristic fallback name
        // stood with a plain ready status on a paid model.
        let cfg = vibe_router_config::AppConfig::parse_str(
            "[storage]\nsqlite_path = \"\"\n\
             [server]\nauto_free_only = true\nauto_combos = false\n\
             [[providers]]\nid = \"paid\"\nbase_url = \"https://93.184.216.34/v1\"\n\
             [[providers.models]]\nid = \"m\"\ntier = \"strong\"\nquality_score = 0.95\nfree = false\n",
        )
        .expect("fixture");
        let state = Arc::new(AppState::build(&cfg, None).await.expect("state builds"));
        let v = assignment_json(&state).await;
        for role in ["boss", "code", "debug", "chat"] {
            assert_eq!(
                v["roles"][role]["status"], "unavailable",
                "{role} free-only fallback must not read ready: {v}"
            );
            assert_eq!(
                v["roles"][role]["readiness"]["basis"], "free_only_ineligible",
                "{role}: {v}"
            );
        }
    }

    #[tokio::test]
    async fn assignment_proven_credential_unavailable_not_ranked_first_wave91() {
        // Wave 91 batch A (M4): a proven single whose
        // credential is unavailable (unresolvable secret,
        // no expiry fixes it) ranked in the proven class
        // ahead of a ready unproven route, so unconfigured
        // picks landed on a route that can never serve.
        // A proven route merely cooling (credential or
        // health) keeps the historical proven-first rank.
        let cfg = vibe_router_config::AppConfig::parse_str(
            "[storage]\nsqlite_path = \"\"\n\
             [server]\nauto_combos = false\n\
             [[providers]]\nid = \"p\"\nbase_url = \"https://93.184.216.34/v1\"\n\
             auth = { scheme = \"Bearer\", secret = \"env:VIBE_ROUTER_TEST_UNSET_WAVE91\" }\n\
             [[providers.models]]\nid = \"m\"\ntier = \"strong\"\nquality_score = 0.95\n\
             [[providers]]\nid = \"q\"\nbase_url = \"https://93.184.216.35/v1\"\n\
             [[providers.models]]\nid = \"m\"\ntier = \"weak\"\nquality_score = 0.3\n",
        )
        .expect("fixture");
        let state = Arc::new(AppState::build(&cfg, None).await.expect("state builds"));
        state
            .health
            .record("p/m", vibe_router_core::Outcome::Success);
        let v = assignment_json(&state).await;
        for role in ["boss", "code", "debug", "chat"] {
            assert_eq!(
                v["roles"][role]["model"], "q/m",
                "{role} ready unproven beats proven credential-unavailable: {v}"
            );
            assert_eq!(v["roles"][role]["status"], "ready", "{role}: {v}");
        }
    }

    #[tokio::test]
    async fn assignment_dead_proven_yields_to_cooling_proven_wave148() {
        // Wave 148 batch B: the wave-91 unavailable
        // filter only fired while some ranked entry was
        // ready. With nothing ready, a credential-dead
        // proven strong model (aggregate success on
        // record) re-entered the proven class through
        // ranked_pick's aggregate arm, undoing the
        // snapshot's all-unavailable demotion, and beat
        // a cooling proven weak model on tier: every
        // role recommended a route with no expiry that
        // fixes it over one that reopens. Unavailable
        // entries yield whenever any ranked candidate
        // is not unavailable, ready or merely cooling.
        let cfg = vibe_router_config::AppConfig::parse_str(
            "[storage]\nsqlite_path = \"\"\n\
             [server]\nauto_combos = false\n\
             [[providers]]\nid = \"p\"\nbase_url = \"https://93.184.216.34/v1\"\n\
             auth = { scheme = \"Bearer\", secret = \"env:VIBE_ROUTER_TEST_UNSET_WAVE148\" }\n\
             [[providers.models]]\nid = \"m\"\ntier = \"strong\"\nquality_score = 0.95\n\
             [[providers]]\nid = \"q\"\nbase_url = \"https://93.184.216.35/v1\"\n\
             [[providers.models]]\nid = \"m\"\ntier = \"weak\"\nquality_score = 0.3\n",
        )
        .expect("fixture");
        let state = Arc::new(AppState::build(&cfg, None).await.expect("state builds"));
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_secs() as i64;
        state
            .record_usage(vibe_router_storage::UsageRecord {
                requested_model: "p/m".to_string(),
                served_model: "p/m".to_string(),
                provider: "p".to_string(),
                status: 200,
                ts: now,
                ..Default::default()
            })
            .await;
        state
            .health
            .record("q/m", vibe_router_core::Outcome::Success);
        state.health.record(
            "q/m",
            vibe_router_core::Outcome::Fallback(
                vibe_router_core::Fallback::new(503)
                    .with_cooldown(std::time::Duration::from_secs(600)),
            ),
        );
        let v = assignment_json(&state).await;
        for role in ["boss", "code", "debug", "chat"] {
            assert_eq!(
                v["roles"][role]["model"], "q/m",
                "{role} cooling proven beats credential-dead proven: {v}"
            );
            assert_eq!(v["roles"][role]["status"], "cooling", "{role}: {v}");
        }
    }

    #[tokio::test]
    async fn assignment_dead_heuristic_yields_to_ready_wave148() {
        // Wave 148 batch B: with no tier metadata and
        // no proven candidate ranking is unusable and
        // the name heuristic stood unchecked, so a
        // flagship-named credential-dead model was
        // recommended for every role while a plain
        // ready model could serve. The wave-91
        // unavailable discipline binds the heuristic
        // and first-entry fallbacks too, not only the
        // ranked list.
        let cfg = vibe_router_config::AppConfig::parse_str(
            "[storage]\nsqlite_path = \"\"\n\
             [server]\nauto_combos = false\n\
             [[providers]]\nid = \"p\"\nbase_url = \"https://93.184.216.34/v1\"\n\
             auth = { scheme = \"Bearer\", secret = \"env:VIBE_ROUTER_TEST_UNSET_WAVE148\" }\n\
             [[providers.models]]\nid = \"gpt-4o\"\n\
             [[providers]]\nid = \"q\"\nbase_url = \"https://93.184.216.35/v1\"\n\
             [[providers.models]]\nid = \"plain\"\n",
        )
        .expect("fixture");
        let state = Arc::new(AppState::build(&cfg, None).await.expect("state builds"));
        let v = assignment_json(&state).await;
        for role in ["boss", "code", "debug", "chat"] {
            assert_eq!(
                v["roles"][role]["model"], "q/plain",
                "{role} ready plain beats credential-dead heuristic: {v}"
            );
            assert_eq!(v["roles"][role]["status"], "ready", "{role}: {v}");
        }
    }

    #[tokio::test]
    async fn assignment_cooling_heuristic_yields_to_ready_wave152() {
        // Wave 152 batch B: wave 148 bound the name
        // heuristic fallback only against the
        // unavailable verdict. With no tier metadata
        // and no proven candidate ranking is unusable,
        // so a flagship-named model cooling for ten
        // minutes was still recommended for every role
        // while a plain ready model could serve now -
        // the heuristic is a name pattern, not quality
        // evidence, so it yields to any ready ranked
        // candidate exactly as the credential-dead
        // twin does. (A proven cooling route still
        // outranks an unproven ready one through the
        // ranked proven class; that order is stated.)
        let cfg = vibe_router_config::AppConfig::parse_str(
            "[storage]\nsqlite_path = \"\"\n\
             [server]\nauto_combos = false\n\
             [[providers]]\nid = \"p\"\nbase_url = \"https://93.184.216.34/v1\"\n\
             [[providers.models]]\nid = \"gpt-4o\"\n\
             [[providers]]\nid = \"q\"\nbase_url = \"https://93.184.216.35/v1\"\n\
             [[providers.models]]\nid = \"plain\"\n",
        )
        .expect("fixture");
        let state = Arc::new(AppState::build(&cfg, None).await.expect("state builds"));
        state.health.record(
            "p/gpt-4o",
            vibe_router_core::Outcome::Fallback(
                vibe_router_core::Fallback::new(503)
                    .with_cooldown(std::time::Duration::from_secs(600)),
            ),
        );
        let v = assignment_json(&state).await;
        for role in ["boss", "code", "debug", "chat"] {
            assert_eq!(
                v["roles"][role]["model"], "q/plain",
                "{role} ready plain beats cooling heuristic: {v}"
            );
            assert_eq!(v["roles"][role]["status"], "ready", "{role}: {v}");
        }
    }

    #[tokio::test]
    async fn assignment_free_only_ranked_combo_persisted_rate_member_wave91() {
        // Wave 91 batch A (M5): the ranked free-only
        // filter judged a combo entry by its aggregated
        // free flag and a persisted rate keyed by the
        // combo name (never present), so a combo whose
        // ready member carries a nonzero persisted rate
        // ranked as free and routed to the paid member.
        let cfg = vibe_router_config::AppConfig::parse_str(
            "[storage]\nsqlite_path = \"\"\n\
             [server]\nauto_free_only = true\nauto_combos = false\n\
             [[providers]]\nid = \"a\"\nbase_url = \"https://93.184.216.34/v1\"\n\
             [[providers.models]]\nid = \"m\"\ntier = \"strong\"\nquality_score = 0.9\nfree = true\n\
             [[providers]]\nid = \"b\"\nbase_url = \"https://93.184.216.35/v1\"\n\
             [[providers.models]]\nid = \"m\"\ntier = \"strong\"\nquality_score = 0.95\nfree = true\n\
             [[providers]]\nid = \"c\"\nbase_url = \"https://93.184.216.36/v1\"\n\
             [[providers.models]]\nid = \"m\"\ntier = \"strong\"\nquality_score = 0.8\nfree = true\n\
             [[combos]]\nname = \"chain\"\nmodels = [\"a/m\", \"b/m\"]\n",
        )
        .expect("fixture");
        let state = Arc::new(AppState::build(&cfg, None).await.expect("state builds"));
        // a/m cooling: the combo is ready only through
        // b/m, which a nonzero persisted rate meter-bills.
        state.health.record(
            "a/m",
            vibe_router_core::Outcome::Fallback(
                vibe_router_core::Fallback::new(503)
                    .with_cooldown(std::time::Duration::from_secs(600)),
            ),
        );
        state.registry.set_persisted_rates(HashMap::from([(
            "b/m".to_string(),
            vibe_router_core::PersistedRate {
                prompt_micros: 1_000_000,
                completion_micros: 1_000_000,
                ..Default::default()
            },
        )]));
        let v = assignment_json(&state).await;
        for role in ["boss", "code", "debug", "chat"] {
            assert_eq!(
                v["roles"][role]["model"], "c/m",
                "{role} free-only pick must not land on the rate-paid combo: {v}"
            );
        }
    }

    #[tokio::test]
    async fn assignment_ranked_pick_never_chooses_floor_ineligible() {
        // Unconfigured roles: p/m is stated-strong but has no
        // declaration (unknown = ineligible under the floor);
        // the ranked boss pick must land on eligible q/m, and
        // no role may report an ineligible model as ready.
        let cfg = vibe_router_config::AppConfig::parse_str(FLOOR_TOML).expect("fixture");
        let state = Arc::new(AppState::build(&cfg, None).await.expect("state builds"));
        let v = assignment_json(&state).await;
        assert_eq!(v["roles"]["boss"]["model"], "q/m", "{v}");
        for role in ["boss", "code", "debug", "chat"] {
            assert_ne!(v["roles"][role]["model"], "p/m", "{role}: {v}");
            assert_eq!(v["roles"][role]["status"], "ready", "{role}: {v}");
        }
    }

    const PROVEN_TOML: &str = "[storage]\nsqlite_path = \"\"\n\
        [[providers]]\nid = \"p\"\nbase_url = \"https://93.184.216.34/v1\"\n\
        [[providers.models]]\nid = \"m\"\ntier = \"strong\"\nquality_score = 0.9\n\
        [[providers]]\nid = \"q\"\nbase_url = \"https://93.184.216.35/v1\"\n\
        [[providers.models]]\nid = \"m\"\ntier = \"standard\"\nquality_score = 0.4\n";

    #[tokio::test]
    async fn assignment_proven_standard_beats_unproven_strong() {
        // Wave 78 batch D (owner-key proof gap): the catalog-strong
        // model had never served, the standard one had a recorded
        // success, yet boss/code/debug picked the unproven strong
        // model because tier ranked ahead of observed success.
        // Proven must rank ahead of never-observed for every role,
        // and each role object must state the picked model's tier
        // and quality score.
        let cfg = vibe_router_config::AppConfig::parse_str(PROVEN_TOML).expect("fixture");
        let state = Arc::new(AppState::build(&cfg, None).await.expect("state builds"));
        state
            .health
            .record("q/m", vibe_router_core::Outcome::Success);
        let v = assignment_json(&state).await;
        for role in ["boss", "code", "debug", "chat"] {
            assert_eq!(v["roles"][role]["model"], "q/m", "{role}: {v}");
            assert_eq!(v["roles"][role]["tier"], "standard", "{role}: {v}");
            assert_eq!(v["roles"][role]["quality_score"], 0.4, "{role}: {v}");
            assert_eq!(
                v["roles"][role]["readiness"]["basis"], "observed_success",
                "{role}: {v}"
            );
        }
    }

    #[tokio::test]
    async fn assignment_proven_history_survives_aggregate_window_wave92() {
        // Wave 92 batch B live flip: the incumbent's successes
        // aged past the trailing-24h aggregate window (and a
        // restart cleared health), so it read never-observed
        // and every role flipped to a higher-quality
        // never-observed route. All-history proven keys must
        // keep the incumbent proven: it wins every role and
        // its basis stays observed_success. No health record
        // here — persisted history alone carries it.
        let cfg = vibe_router_config::AppConfig::parse_str(PROVEN_TOML).expect("fixture");
        let state = Arc::new(AppState::build(&cfg, None).await.expect("state builds"));
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_secs() as i64;
        state
            .record_usage(vibe_router_storage::UsageRecord {
                requested_model: "q/m".to_string(),
                served_model: "q/m".to_string(),
                provider: "q".to_string(),
                status: 200,
                ts: now - 30 * 86_400,
                ..Default::default()
            })
            .await;
        let v = assignment_json(&state).await;
        for role in ["boss", "code", "debug", "chat"] {
            assert_eq!(v["roles"][role]["model"], "q/m", "{role}: {v}");
            assert_eq!(v["roles"][role]["status"], "ready", "{role}: {v}");
            assert_eq!(
                v["roles"][role]["readiness"]["basis"], "observed_success",
                "{role}: {v}"
            );
        }
    }

    #[tokio::test]
    async fn assignment_configured_role_untouched_by_proven_ranking() {
        // Proven-first ranking is for unconfigured picks only:
        // an operator-configured role keeps its model even when
        // another model is proven and it is not. The role object
        // still states the configured model's tier/score.
        let cfg = vibe_router_config::AppConfig::parse_str(&format!(
            "{PROVEN_TOML}\
             [roles.boss]\nmodel = \"p/m\"\n\
             [roles.code]\nmodel = \"p/m\"\n\
             [roles.debug]\nmodel = \"p/m\"\n\
             [roles.chat]\nmodel = \"p/m\"\n"
        ))
        .expect("fixture");
        let state = Arc::new(AppState::build(&cfg, None).await.expect("state builds"));
        state
            .health
            .record("q/m", vibe_router_core::Outcome::Success);
        let v = assignment_json(&state).await;
        for role in ["boss", "code", "debug", "chat"] {
            assert_eq!(v["roles"][role]["model"], "p/m", "{role}: {v}");
            assert_eq!(v["roles"][role]["tier"], "strong", "{role}: {v}");
            assert_eq!(v["roles"][role]["quality_score"], 0.9, "{role}: {v}");
            assert_eq!(
                v["roles"][role]["readiness"]["basis"], "never_observed",
                "{role}: {v}"
            );
        }
    }

    #[tokio::test]
    async fn assignment_tier_quality_alias_combo_and_unknown() {
        // tier/quality_score are stated metadata only: an alias
        // reports its target's, a combo its guarantee
        // aggregation (weakest tier, minimum score), and a
        // model with nothing stated reports nulls.
        let cfg = vibe_router_config::AppConfig::parse_str(
            "[storage]\nsqlite_path = \"\"\n\
             [[providers]]\nid = \"p\"\nbase_url = \"https://93.184.216.34/v1\"\n\
             [[providers.models]]\nid = \"m\"\ntier = \"strong\"\nquality_score = 0.9\n\
             [[providers]]\nid = \"q\"\nbase_url = \"https://93.184.216.35/v1\"\n\
             [[providers.models]]\nid = \"m\"\ntier = \"standard\"\nquality_score = 0.4\n\
             [[providers]]\nid = \"r\"\nbase_url = \"https://93.184.216.36/v1\"\n\
             [[providers.models]]\nid = \"m\"\n\
             [[combos]]\nname = \"chain\"\nmodels = [\"p/m\", \"q/m\"]\n\
             [roles.boss]\nmodel = \"p/m\"\n\
             [roles.code]\nmodel = \"chain\"\n\
             [roles.debug]\nmodel = \"r/m\"\n\
             [roles.chat]\nmodel = \"q/m\"\n",
        )
        .expect("fixture");
        let state = Arc::new(AppState::build(&cfg, None).await.expect("state builds"));
        state.registry.set_alias("boss-alias", "p/m");
        {
            let mut roles = state.roles.write();
            let roles = roles.as_mut().expect("roles configured");
            roles.boss.as_mut().expect("boss").model = "boss-alias".to_string();
        }
        let v = assignment_json(&state).await;
        assert_eq!(v["roles"]["boss"]["model"], "boss-alias", "{v}");
        assert_eq!(v["roles"]["boss"]["tier"], "strong", "alias target: {v}");
        assert_eq!(v["roles"]["boss"]["quality_score"], 0.9, "{v}");
        assert_eq!(
            v["roles"]["code"]["tier"], "standard",
            "combo guarantee: {v}"
        );
        assert_eq!(v["roles"]["code"]["quality_score"], 0.4, "{v}");
        assert!(v["roles"]["debug"]["tier"].is_null(), "unknown: {v}");
        assert!(v["roles"]["debug"]["quality_score"].is_null(), "{v}");
        assert_eq!(v["roles"]["chat"]["tier"], "standard", "{v}");
        assert_eq!(v["roles"]["chat"]["quality_score"], 0.4, "{v}");
    }

    #[tokio::test]
    async fn proven_combo_through_any_eligible_member() {
        // Ranked-proven expansion: a combo is proven when a
        // ready resolvable member has observed success
        // (health evidence or aggregates), and not before.
        let cfg = vibe_router_config::AppConfig::parse_str(&format!(
            "{PROVEN_TOML}\
             [[combos]]\nname = \"chain\"\nmodels = [\"p/m\", \"q/m\"]\n"
        ))
        .expect("fixture");
        let state = Arc::new(AppState::build(&cfg, None).await.expect("state builds"));
        let floor = DataPolicyRequirement::default();
        let ceiling = PriceCeiling::default();
        let aggregates: HashMap<String, ModelUsageAggregate> = HashMap::new();
        let proven = |id: &str, aggregates: &HashMap<String, ModelUsageAggregate>| {
            model_snapshot(
                id,
                &state,
                &SnapshotGates {
                    floor: &floor,
                    ceiling: &ceiling,
                    over_budget: false,
                },
                &SnapshotEvidence {
                    aggregates,
                    proven_history: &HashSet::new(),
                    available: true,
                },
                &CredentialCache::default(),
                &EvidenceCache::default(),
            )
            .ranked_proven
        };
        assert!(!proven("chain", &aggregates), "no success observed yet");
        assert!(!proven("q/m", &aggregates));
        assert!(!proven("ghost/nope", &aggregates), "unresolvable");
        // Aggregates-only member success proves the combo.
        let mut aggregates = HashMap::new();
        aggregates.insert(
            "q/m".to_string(),
            ModelUsageAggregate {
                model: "q/m".into(),
                latency_p50_ms: None,
                success_rate: 1.0,
                samples: 1,
                success_samples: 1,
                ttft_p50_ms: None,
                ttft_samples: 0,
                throughput_p50_tps_milli: None,
                throughput_samples: 0,
            },
        );
        assert!(proven("q/m", &aggregates), "1 success sample");
        assert!(proven("chain", &aggregates), "combo via member aggregate");
        assert!(!proven("p/m", &aggregates), "strong member still unproven");
        // Health evidence alone proves it too.
        let aggregates: HashMap<String, ModelUsageAggregate> = HashMap::new();
        state
            .health
            .record("q/m", vibe_router_core::Outcome::Success);
        assert!(proven("chain", &aggregates), "combo via member health");
    }

    #[test]
    fn ranked_boss_code_debug_latency_tiebreak_after_success_rate() {
        // Wave 78 batch E: within the proven class at equal
        // tier/score/success-rate, boss/code/debug must prefer
        // the measured-faster model (latency p50, >=5 success
        // samples); unknown latency ranks last, and a p50
        // resting on <5 successes is anecdote, not evidence.
        let mut slow = info("vendor/slow");
        slow.tier = Some(QualityTier::Strong);
        slow.supports_tools = Some(true);
        let mut fast = info("vendor/fast");
        fast.tier = Some(QualityTier::Strong);
        fast.supports_tools = Some(true);
        let mut unknown = info("vendor/unknown");
        unknown.tier = Some(QualityTier::Strong);
        unknown.supports_tools = Some(true);
        let infos = vec![slow, fast, unknown];
        let mut aggregates = HashMap::new();
        aggregates.insert("vendor/slow".to_string(), agg(Some(900), 1.0));
        aggregates.insert("vendor/fast".to_string(), agg(Some(100), 1.0));
        // Unknown-latency candidate is proven via the predicate
        // only; the other two via aggregates.
        for role in [Role::Boss, Role::Code, Role::Debug] {
            assert_eq!(
                ranked_pick(
                    role,
                    &infos,
                    &aggregates,
                    &|_| true,
                    &|id| id == "vendor/unknown",
                    "vendor/slow"
                )
                .as_deref(),
                Some("vendor/fast"),
                "{role:?}: measured latency breaks the tie"
            );
        }
        // Success rate still outranks latency: a slower model
        // with a measured perfect rate beats a faster model
        // whose measured rate is worse.
        aggregates.insert("vendor/fast".to_string(), agg(Some(100), 0.5));
        assert_eq!(
            ranked_pick(
                Role::Boss,
                &infos,
                &aggregates,
                &|_| true,
                &|id| id == "vendor/unknown",
                "vendor/fast"
            )
            .as_deref(),
            Some("vendor/slow"),
            "success rate before latency"
        );
        // Below the success-sample floor the p50 is ignored:
        // fast's 10ms on 4 successes must not beat slow's
        // measured 900ms at equal rate.
        let mut anecdote = agg(Some(10), 1.0);
        anecdote.samples = 4;
        anecdote.success_samples = 4;
        aggregates.insert("vendor/fast".to_string(), anecdote);
        // Rate evidence also drops below its floor, so give
        // slow an unknown rate too via the predicate-only path:
        // remove slow's aggregate and prove it by predicate.
        aggregates.remove("vendor/slow");
        assert_eq!(
            ranked_pick(
                Role::Boss,
                &infos,
                &aggregates,
                &|_| true,
                &|id| id != "vendor/fast",
                "vendor/slow"
            )
            .as_deref(),
            Some("vendor/slow"),
            "sub-floor latency is unknown, heuristic decides"
        );
    }

    #[tokio::test]
    async fn readiness_persisted_success_is_observed_success_with_null_age() {
        // Wave 78 batch E (external-server proof): after a
        // restart, in-process health has observed nothing but
        // persisted usage aggregates show successes. Configured
        // roles must not read never_observed; the basis is
        // observed_success with a null age (aggregates carry
        // no timestamp — unknown stays null, never invented).
        // A combo is grounded through any eligible member, and
        // through aggregates booked under the combo's own name.
        let state = readiness_state().await;
        let record = |requested: &str, served: &str, provider: &str| {
            let state = state.clone();
            let (requested, served, provider) = (
                requested.to_string(),
                served.to_string(),
                provider.to_string(),
            );
            async move {
                state
                    .record_usage(vibe_router_storage::UsageRecord {
                        requested_model: requested,
                        served_model: served,
                        provider,
                        status: 200,
                        ..Default::default()
                    })
                    .await;
            }
        };
        record("p/m", "p/m", "p").await;
        let v = assignment_json(&state).await;
        for role in ["boss", "chat"] {
            let r = &v["roles"][role]["readiness"];
            assert_eq!(r["basis"], "observed_success", "{role}: {r}");
            assert!(r["last_success_age_secs"].is_null(), "{role}: {r}");
        }
        // Combo debug grounded through member p/m's aggregate.
        let r = &v["roles"]["debug"]["readiness"];
        assert_eq!(r["basis"], "observed_success", "combo member: {r}");
        assert!(r["last_success_age_secs"].is_null(), "{r}");
        // q/m has no evidence yet.
        assert_eq!(v["roles"]["code"]["readiness"]["basis"], "never_observed");

        // Success booked under the combo's own name (served by
        // q/m) grounds q/m and the combo alike.
        record("chain", "q/m", "q").await;
        state.invalidate_aggregates_cache().await;
        let v = assignment_json(&state).await;
        let r = &v["roles"]["code"]["readiness"];
        assert_eq!(r["basis"], "observed_success", "q/m: {r}");
        assert!(r["last_success_age_secs"].is_null(), "{r}");

        // Health-observed success keeps its real age: it wins
        // over the aggregate's unknown age.
        state
            .health
            .record("q/m", vibe_router_core::Outcome::Success);
        let v = assignment_json(&state).await;
        let r = &v["roles"]["code"]["readiness"];
        assert_eq!(r["basis"], "observed_success", "{r}");
        assert_eq!(r["last_success_age_secs"], 0, "{r}");
    }

    #[tokio::test]
    async fn readiness_exact_twin_persisted_success_wave132() {
        // Wave 132 batch B: exact twins (same endpoint,
        // presentation, and keys, or the same keyless
        // endpoint) share health and credential verdicts
        // since wave 97, but persisted success judged the
        // raw provider id: after a restart, success booked
        // under one twin left the other twin's same model
        // `never_observed` (and unproven in ranked picks)
        // beside its proven twin, on the same account.
        // A different endpoint is a different account and
        // keeps its own evidence.
        let cfg = vibe_router_config::AppConfig::parse_str(
            "[storage]\nsqlite_path = \"\"\n\
             [[providers]]\nid = \"a\"\nbase_url = \"https://93.184.216.34/v1\"\n\
             [[providers.models]]\nid = \"m\"\n\
             [[providers]]\nid = \"b\"\nbase_url = \"https://93.184.216.34/v1\"\n\
             [[providers.models]]\nid = \"m\"\n\
             [[providers]]\nid = \"c\"\nbase_url = \"https://93.184.216.35/v1\"\n\
             [[providers.models]]\nid = \"m\"\n",
        )
        .expect("fixture");
        let state = AppState::build(&cfg, None).await.expect("state builds");
        let aggregate = |model: &str| ModelUsageAggregate {
            model: model.to_string(),
            latency_p50_ms: Some(10),
            success_rate: 1.0,
            samples: 1,
            success_samples: 1,
            ttft_p50_ms: None,
            ttft_samples: 0,
            throughput_p50_tps_milli: None,
            throughput_samples: 0,
        };
        let readiness = |model: &str,
                         aggregates: &HashMap<String, ModelUsageAggregate>,
                         proven: &HashSet<String>| {
            get_model_readiness(
                model,
                &state,
                &DataPolicyRequirement::default(),
                &PriceCeiling::default(),
                aggregates,
                proven,
            )
        };
        // Success booked under the non-canonical twin
        // grounds the canonical twin, and vice versa.
        for booked in ["a/m", "b/m"] {
            let aggregates = HashMap::from([(booked.to_string(), aggregate(booked))]);
            for model in ["a/m", "b/m"] {
                let r = readiness(model, &aggregates, &HashSet::new());
                assert_eq!(
                    r["basis"], "observed_success",
                    "booked {booked} grounds twin {model}: {r}"
                );
                assert!(r["last_success_age_secs"].is_null(), "{r}");
            }
            let r = readiness("c/m", &aggregates, &HashSet::new());
            assert_eq!(r["basis"], "never_observed", "different account: {r}");
        }
        // All-history proven keys judge the twin identity
        // the same way.
        let proven: HashSet<String> = ["b/m".to_string()].into_iter().collect();
        let r = readiness("a/m", &HashMap::new(), &proven);
        assert_eq!(r["basis"], "observed_success", "proven twin: {r}");
    }

    #[tokio::test]
    async fn readiness_unavailable_role_has_null_evidence() {
        // Programmatic config: TOML validation rightly rejects a
        // role naming an unknown model, but a provider can also
        // vanish after config load (runtime deregistration), so
        // the endpoint must still answer honestly.
        let mut cfg = vibe_router_config::AppConfig::parse_str(READINESS_TOML).expect("fixture");
        if let Some(roles) = cfg.roles.as_mut() {
            if let Some(boss) = roles.boss.as_mut() {
                boss.model = "ghost/nope".to_string();
            }
        }
        cfg.router.roles = cfg.roles.clone();
        let state = Arc::new(AppState::build(&cfg, None).await.expect("state builds"));
        let v = assignment_json(&state).await;
        assert_eq!(v["roles"]["boss"]["status"], "unavailable");
        let r = &v["roles"]["boss"]["readiness"];
        assert_eq!(r["basis"], "unavailable", "{r}");
        assert!(r["last_success_age_secs"].is_null());
        assert!(r["last_error_status"].is_null());
        assert!(r["retry_after_secs"].is_null());
    }

    #[tokio::test]
    async fn readiness_dead_key_pool_is_not_ready_wave90() {
        // Wave 90 batch B (F2): readiness judged health
        // alone, so a role whose whole key pool was cooling
        // (or whose secret could not resolve) still read
        // ready / observed_success. Member ready is now
        // health AND credential-servable: key-cooled reads
        // cooling with retry-after, unresolvable reads
        // unavailable, a healthy second key stays ready, a
        // keyless provider stays ready, and a combo is
        // ready only through a servable member.
        let cfg = vibe_router_config::AppConfig::parse_str(
            "[storage]\nsqlite_path = \"\"\n\
             [[providers]]\nid = \"p\"\nbase_url = \"https://93.184.216.34/v1\"\n\
             auth = { scheme = \"Bearer\", secret = \"sk-p-one\", secrets = [\"sk-p-two\"] }\n\
             [[providers.models]]\nid = \"m\"\n\
             [[providers]]\nid = \"q\"\nbase_url = \"https://93.184.216.35/v1\"\n\
             auth = { scheme = \"Bearer\", secret = \"env:VIBE_ROUTER_TEST_UNSET_WAVE90\" }\n\
             [[providers.models]]\nid = \"m\"\n\
             [[providers]]\nid = \"r\"\nbase_url = \"https://93.184.216.36/v1\"\n\
             [[providers.models]]\nid = \"m\"\n\
             [[combos]]\nname = \"chain\"\nmodels = [\"p/m\", \"r/m\"]\n\
             [roles.boss]\nmodel = \"p/m\"\n\
             [roles.code]\nmodel = \"q/m\"\n\
             [roles.debug]\nmodel = \"chain\"\n\
             [roles.chat]\nmodel = \"r/m\"\n",
        )
        .expect("fixture");
        let state = Arc::new(AppState::build(&cfg, None).await.expect("state builds"));
        // Proven success on p/m, then one of two keys cools:
        // still ready through the healthy key.
        state
            .health
            .record("p/m", vibe_router_core::Outcome::Success);
        let pool = state.registry.provider("p").expect("p").key_pool.clone();
        assert_eq!(pool.total_keys(), 2);
        pool.mark_cooldown(0, Some(std::time::Duration::from_secs(600)));
        let v = assignment_json(&state).await;
        assert_eq!(v["roles"]["boss"]["status"], "ready", "{v}");
        assert_eq!(
            v["roles"]["boss"]["readiness"]["basis"], "observed_success",
            "{v}"
        );
        // Keyless r/m stays ready; unresolvable q/m does not.
        assert_eq!(v["roles"]["chat"]["status"], "ready", "{v}");
        assert_eq!(v["roles"]["code"]["status"], "unavailable", "{v}");
        assert_eq!(
            v["roles"]["code"]["readiness"]["basis"], "unavailable",
            "{v}"
        );
        assert!(v["roles"]["code"]["readiness"]["retry_after_secs"].is_null());

        // Whole pool cooling: boss reads cooling (not
        // ready, not observed_success) with a retry-after;
        // the combo stays ready through keyless r/m, and
        // its basis is not proven-ready (the proven member
        // is the key-cooled one).
        pool.mark_cooldown(1, Some(std::time::Duration::from_secs(600)));
        let v = assignment_json(&state).await;
        assert_eq!(v["roles"]["boss"]["status"], "cooling", "{v}");
        let r = &v["roles"]["boss"]["readiness"];
        assert_eq!(r["basis"], "cooling", "{r}");
        assert!(
            r["retry_after_secs"].as_u64().is_some_and(|s| s >= 1),
            "{r}"
        );
        assert_eq!(v["roles"]["debug"]["status"], "ready", "{v}");
        assert_eq!(
            v["roles"]["debug"]["readiness"]["basis"], "observed_success_not_ready_member",
            "{v}"
        );
    }

    #[tokio::test]
    async fn readiness_unresolvable_static_header_is_not_ready_wave90() {
        // Wave 90 batch B (F3): an Auth::None provider whose
        // static header carries an unresolvable secret
        // reference fails every attempt locally
        // (NoCredential in build_request) yet read ready.
        let cfg = vibe_router_config::AppConfig::parse_str(
            "[storage]\nsqlite_path = \"\"\n\
             [[providers]]\nid = \"p\"\nbase_url = \"https://93.184.216.34/v1\"\n\
             headers = [[\"x-api-key\", \"env:VIBE_ROUTER_TEST_UNSET_WAVE90_HDR\"]]\n\
             [[providers.models]]\nid = \"m\"\n\
             [[providers]]\nid = \"q\"\nbase_url = \"https://93.184.216.35/v1\"\n\
             [[providers.models]]\nid = \"m\"\n\
             [roles.boss]\nmodel = \"p/m\"\n\
             [roles.code]\nmodel = \"q/m\"\n\
             [roles.debug]\nmodel = \"q/m\"\n\
             [roles.chat]\nmodel = \"q/m\"\n",
        )
        .expect("fixture");
        let state = Arc::new(AppState::build(&cfg, None).await.expect("state builds"));
        let v = assignment_json(&state).await;
        assert_eq!(v["roles"]["boss"]["status"], "unavailable", "{v}");
        assert_eq!(
            v["roles"]["boss"]["readiness"]["basis"], "unavailable",
            "{v}"
        );
        assert_eq!(v["roles"]["code"]["status"], "ready", "{v}");
    }

    /// Backend whose aggregates read always fails (wave 90
    /// incident batch D); every other method is unused by
    /// the assignment handler.
    struct AggregatesFailingBackend;

    #[async_trait::async_trait]
    impl vibe_router_storage::StorageBackend for AggregatesFailingBackend {
        async fn get_providers(
            &self,
        ) -> vibe_router_storage::BackendResult<Vec<vibe_router_storage::Provider>> {
            unimplemented!()
        }
        async fn save_provider(
            &self,
            _p: &vibe_router_storage::Provider,
        ) -> vibe_router_storage::BackendResult<()> {
            unimplemented!()
        }
        async fn delete_provider(&self, _id: &str) -> vibe_router_storage::BackendResult<()> {
            unimplemented!()
        }
        async fn get_combos(
            &self,
        ) -> vibe_router_storage::BackendResult<Vec<vibe_router_storage::Combo>> {
            unimplemented!()
        }
        async fn save_combo(
            &self,
            _c: &vibe_router_storage::Combo,
        ) -> vibe_router_storage::BackendResult<()> {
            unimplemented!()
        }
        async fn delete_combo(&self, _id: &str) -> vibe_router_storage::BackendResult<()> {
            unimplemented!()
        }
        async fn get_aliases(&self) -> vibe_router_storage::BackendResult<HashMap<String, String>> {
            unimplemented!()
        }
        async fn save_alias(&self, _a: &str, _t: &str) -> vibe_router_storage::BackendResult<()> {
            unimplemented!()
        }
        async fn delete_alias(&self, _a: &str) -> vibe_router_storage::BackendResult<bool> {
            unimplemented!()
        }
        async fn get_proxies(
            &self,
        ) -> vibe_router_storage::BackendResult<Vec<vibe_router_storage::ProxyRecord>> {
            unimplemented!()
        }
        async fn save_proxy(
            &self,
            _p: &vibe_router_storage::ProxyRecord,
        ) -> vibe_router_storage::BackendResult<()> {
            unimplemented!()
        }
        async fn delete_proxy(&self, _id: &str) -> vibe_router_storage::BackendResult<bool> {
            unimplemented!()
        }
        async fn record_usage(
            &self,
            _s: &vibe_router_storage::UsageRecord,
        ) -> vibe_router_storage::BackendResult<Option<u64>> {
            unimplemented!()
        }
        async fn get_usage_metrics(
            &self,
        ) -> vibe_router_storage::BackendResult<vibe_router_storage::UsageMetricsSummary> {
            unimplemented!()
        }
        async fn get_model_usage_aggregates(
            &self,
            _w: std::time::Duration,
        ) -> vibe_router_storage::BackendResult<
            HashMap<String, vibe_router_storage::ModelUsageAggregate>,
        > {
            Err(vibe_router_storage::BackendError::Unavailable(
                "stub aggregates down".into(),
            ))
        }
        async fn get_spend_micros_since(&self, _s: i64) -> vibe_router_storage::BackendResult<u64> {
            unimplemented!()
        }
        async fn get_cost_breakdown(
            &self,
        ) -> vibe_router_storage::BackendResult<vibe_router_storage::CostBreakdown> {
            unimplemented!()
        }
        async fn set_rate(
            &self,
            _m: &str,
            _r: vibe_router_storage::Rates,
        ) -> vibe_router_storage::BackendResult<()> {
            unimplemented!()
        }
        async fn delete_rate(&self, _m: &str) -> vibe_router_storage::BackendResult<bool> {
            unimplemented!()
        }
        async fn get_rates(
            &self,
        ) -> vibe_router_storage::BackendResult<HashMap<String, vibe_router_storage::Rates>>
        {
            Ok(HashMap::new())
        }
    }

    #[tokio::test]
    async fn readiness_aggregates_error_is_evidence_unavailable_wave90() {
        // Wave 90 incident batch D: an aggregates storage
        // error fed an empty map, so a route with persisted
        // successes flipped to never_observed. With the
        // evidence unavailable and no health success, the
        // honest basis is evidence_unavailable; a health
        // success still grounds observed_success, and a
        // genuine zero-success read stays never_observed
        // (readiness_fresh_roles_are_ready_but_never_observed).
        let cfg = vibe_router_config::AppConfig::parse_str(READINESS_TOML).expect("fixture");
        let mut state = AppState::build(&cfg, None).await.expect("state builds");
        state.backend = Arc::new(AggregatesFailingBackend);
        let state = Arc::new(state);
        let v = assignment_json(&state).await;
        for role in ["boss", "code", "debug", "chat"] {
            assert_eq!(v["roles"][role]["status"], "ready", "{role}: {v}");
            assert_eq!(
                v["roles"][role]["readiness"]["basis"], "evidence_unavailable",
                "{role}: {v}"
            );
        }
        state
            .health
            .record("p/m", vibe_router_core::Outcome::Success);
        let v = assignment_json(&state).await;
        assert_eq!(
            v["roles"]["boss"]["readiness"]["basis"], "observed_success",
            "health success grounds it without aggregates: {v}"
        );
        assert_eq!(
            v["roles"]["code"]["readiness"]["basis"], "evidence_unavailable",
            "{v}"
        );
    }

    /// Barrier-hung evidence backend (wave 93 batch B):
    /// aggregates and proven reads park until released,
    /// simulating a restart whose first evidence scans
    /// crawl under load. Once released both answer with
    /// p/m proven by recorded success.
    struct BarrierEvidenceBackend {
        released: std::sync::atomic::AtomicBool,
        aggregates_calls: std::sync::atomic::AtomicUsize,
        proven_calls: std::sync::atomic::AtomicUsize,
    }

    impl BarrierEvidenceBackend {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                released: std::sync::atomic::AtomicBool::new(false),
                aggregates_calls: std::sync::atomic::AtomicUsize::new(0),
                proven_calls: std::sync::atomic::AtomicUsize::new(0),
            })
        }

        async fn wait_released(&self) {
            while !self.released.load(std::sync::atomic::Ordering::Relaxed) {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        }
    }

    #[async_trait::async_trait]
    impl vibe_router_storage::StorageBackend for BarrierEvidenceBackend {
        async fn get_providers(
            &self,
        ) -> vibe_router_storage::BackendResult<Vec<vibe_router_storage::Provider>> {
            unimplemented!()
        }
        async fn save_provider(
            &self,
            _p: &vibe_router_storage::Provider,
        ) -> vibe_router_storage::BackendResult<()> {
            unimplemented!()
        }
        async fn delete_provider(&self, _id: &str) -> vibe_router_storage::BackendResult<()> {
            unimplemented!()
        }
        async fn get_combos(
            &self,
        ) -> vibe_router_storage::BackendResult<Vec<vibe_router_storage::Combo>> {
            unimplemented!()
        }
        async fn save_combo(
            &self,
            _c: &vibe_router_storage::Combo,
        ) -> vibe_router_storage::BackendResult<()> {
            unimplemented!()
        }
        async fn delete_combo(&self, _id: &str) -> vibe_router_storage::BackendResult<()> {
            unimplemented!()
        }
        async fn get_aliases(&self) -> vibe_router_storage::BackendResult<HashMap<String, String>> {
            unimplemented!()
        }
        async fn save_alias(&self, _a: &str, _t: &str) -> vibe_router_storage::BackendResult<()> {
            unimplemented!()
        }
        async fn delete_alias(&self, _a: &str) -> vibe_router_storage::BackendResult<bool> {
            unimplemented!()
        }
        async fn get_proxies(
            &self,
        ) -> vibe_router_storage::BackendResult<Vec<vibe_router_storage::ProxyRecord>> {
            unimplemented!()
        }
        async fn save_proxy(
            &self,
            _p: &vibe_router_storage::ProxyRecord,
        ) -> vibe_router_storage::BackendResult<()> {
            unimplemented!()
        }
        async fn delete_proxy(&self, _id: &str) -> vibe_router_storage::BackendResult<bool> {
            unimplemented!()
        }
        async fn record_usage(
            &self,
            _s: &vibe_router_storage::UsageRecord,
        ) -> vibe_router_storage::BackendResult<Option<u64>> {
            unimplemented!()
        }
        async fn get_usage_metrics(
            &self,
        ) -> vibe_router_storage::BackendResult<vibe_router_storage::UsageMetricsSummary> {
            unimplemented!()
        }
        async fn get_model_usage_aggregates(
            &self,
            _w: std::time::Duration,
        ) -> vibe_router_storage::BackendResult<
            HashMap<String, vibe_router_storage::ModelUsageAggregate>,
        > {
            self.aggregates_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.wait_released().await;
            let mut map = HashMap::new();
            map.insert(
                "p/m".to_string(),
                vibe_router_storage::ModelUsageAggregate {
                    model: "p/m".into(),
                    latency_p50_ms: Some(100),
                    success_rate: 1.0,
                    samples: 10,
                    success_samples: 10,
                    ttft_p50_ms: None,
                    ttft_samples: 0,
                    throughput_p50_tps_milli: None,
                    throughput_samples: 0,
                },
            );
            Ok(map)
        }
        async fn get_proven_model_keys(
            &self,
        ) -> vibe_router_storage::BackendResult<HashSet<String>> {
            self.proven_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.wait_released().await;
            Ok(HashSet::from(["p/m".to_string()]))
        }
        async fn get_spend_micros_since(&self, _s: i64) -> vibe_router_storage::BackendResult<u64> {
            unimplemented!()
        }
        async fn get_cost_breakdown(
            &self,
        ) -> vibe_router_storage::BackendResult<vibe_router_storage::CostBreakdown> {
            unimplemented!()
        }
        async fn set_rate(
            &self,
            _m: &str,
            _r: vibe_router_storage::Rates,
        ) -> vibe_router_storage::BackendResult<()> {
            unimplemented!()
        }
        async fn delete_rate(&self, _m: &str) -> vibe_router_storage::BackendResult<bool> {
            unimplemented!()
        }
        async fn get_rates(
            &self,
        ) -> vibe_router_storage::BackendResult<HashMap<String, vibe_router_storage::Rates>>
        {
            Ok(HashMap::new())
        }
    }

    #[test]
    fn credential_judging_parallel_one_total_deadline_wave93() {
        // Wave 93 batch B: slow secret files judged
        // sequentially stacked the cold-verdict park per
        // provider. Parallel judging under one total
        // deadline answers every provider inside ~the
        // deadline, missing verdicts reading Unavailable
        // for this payload.
        let providers: Vec<String> = (0..32).map(|i| format!("p{i}")).collect();
        let started = std::time::Instant::now();
        let verdicts = judge_credentials_parallel(
            providers.clone(),
            std::time::Duration::from_millis(150),
            |_| {
                std::thread::sleep(std::time::Duration::from_millis(500));
                CredentialServability::Servable
            },
        );
        let wall = started.elapsed();
        assert_eq!(verdicts.len(), providers.len());
        assert!(
            verdicts
                .values()
                .all(|v| *v == CredentialServability::Unavailable),
            "every slow verdict misses the one deadline honestly"
        );
        assert!(
            wall < std::time::Duration::from_millis(400),
            "total deadline, not 32 x park: {wall:?}"
        );
        // Fast verdicts land inside the deadline.
        let verdicts =
            judge_credentials_parallel(providers, std::time::Duration::from_secs(2), |id| {
                if id == "p7" {
                    CredentialServability::Unavailable
                } else {
                    CredentialServability::Servable
                }
            });
        assert_eq!(verdicts["p7"], CredentialServability::Unavailable);
        assert_eq!(verdicts["p0"], CredentialServability::Servable);
    }

    #[test]
    fn credential_judging_thread_herd_bounded_wave104() {
        // Wave 104 batch B (live 2026-12-24 22:55
        // Tehran: assignment 000 under load ~17, payload
        // compute 4.4s, credential prefetch deadline
        // missed): one judge thread per provider (batch
        // 64) spawned per payload compute added a thread
        // herd to exactly the CPU saturation that made
        // assignment slow, although warm verdicts are
        // cache lookups. The parallel pass now bounds
        // its judge threads; known verdicts judge inline
        // in the prefetch and never reach this pass.
        let providers: Vec<String> = (0..64).map(|i| format!("p{i}")).collect();
        let concurrent = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let peak = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let judge_concurrent = concurrent.clone();
        let judge_peak = peak.clone();
        let verdicts = judge_credentials_parallel(
            providers.clone(),
            std::time::Duration::from_secs(5),
            move |_| {
                let now = judge_concurrent.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                judge_peak.fetch_max(now, std::sync::atomic::Ordering::Relaxed);
                std::thread::sleep(std::time::Duration::from_millis(20));
                judge_concurrent.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                CredentialServability::Servable
            },
        );
        assert_eq!(verdicts.len(), providers.len());
        let peak = peak.load(std::sync::atomic::Ordering::Relaxed);
        assert!(
            peak <= 16,
            "judge thread herd bounded: peak {peak} concurrent for 64 providers"
        );
    }

    #[test]
    fn credential_judging_global_herd_bounded_wave164() {
        // Wave 164 batch B (wave-104 residual): the judge
        // batch bound was per call, so concurrent payload
        // computes (assignment + models + admin surfaces,
        // each re-judging the same cold providers while
        // their refresh claim stands wedged) each spawned
        // a full batch of judge threads parking on the
        // same cold wait - the thread herd wave 104
        // bounded per compute, multiplied by computes.
        // Judge threads are capped globally at one batch;
        // providers past the cap read Unavailable for
        // this payload, exactly as a deadline miss does,
        // while the standing refresh lands for the next.
        let concurrent = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let peak = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut calls = Vec::new();
        for call in 0..4 {
            let concurrent = concurrent.clone();
            let peak = peak.clone();
            calls.push(std::thread::spawn(move || {
                let providers: Vec<String> = (0..16).map(|i| format!("c{call}p{i}")).collect();
                judge_credentials_parallel(
                    providers,
                    std::time::Duration::from_secs(5),
                    move |_| {
                        let now = concurrent.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                        peak.fetch_max(now, std::sync::atomic::Ordering::Relaxed);
                        std::thread::sleep(std::time::Duration::from_millis(300));
                        concurrent.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                        CredentialServability::Servable
                    },
                )
            }));
        }
        let mut total = 0usize;
        for call in calls {
            total += call.join().expect("judge call").len();
        }
        assert_eq!(total, 64, "every provider answers a verdict");
        let peak = peak.load(std::sync::atomic::Ordering::Relaxed);
        assert!(
            peak <= 16,
            "judge threads capped globally across computes: peak {peak}"
        );
    }

    #[test]
    fn credential_judging_deadline_not_stacked_by_claim_wait_wave165() {
        // Wave 165 batch B (wave-164 residual): the
        // global judge cap made a compute wait for a
        // slot inside its deadline, but the batch recv
        // bound was recomputed as now + remaining after
        // that wait, so the claim wait and a full
        // remaining recv stacked past the one payload
        // credential deadline (wave 94): a slot freeing
        // just inside the deadline spawned a judge whose
        // cold wait the payload then rode for a second
        // full budget. The recv bound is the pass
        // deadline itself; a verdict landing past it
        // reads Unavailable, exactly as a deadline miss.
        let started = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let holder_started = started.clone();
        let holder = std::thread::spawn(move || {
            let providers: Vec<String> = (0..16).map(|i| format!("hold{i}")).collect();
            judge_credentials_parallel(providers, std::time::Duration::from_secs(5), move |_| {
                holder_started.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                std::thread::sleep(std::time::Duration::from_millis(400));
                CredentialServability::Servable
            })
        });
        // Every global slot is held before the measured
        // pass starts, so its claim must wait ~400ms.
        let wait_started = std::time::Instant::now();
        while started.load(std::sync::atomic::Ordering::Relaxed) < 16 {
            assert!(
                wait_started.elapsed() < std::time::Duration::from_secs(5),
                "holder judges never started"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let pass_started = std::time::Instant::now();
        let verdicts = judge_credentials_parallel(
            vec!["late".to_string()],
            std::time::Duration::from_millis(600),
            |_| {
                std::thread::sleep(std::time::Duration::from_millis(600));
                CredentialServability::Servable
            },
        );
        let elapsed = pass_started.elapsed();
        assert_eq!(verdicts.len(), 1, "every provider answers a verdict");
        assert!(
            elapsed < std::time::Duration::from_millis(850),
            "claim wait + recv must spend the one 600ms deadline, \
             not stack a second budget behind it: {elapsed:?}"
        );
        let _ = holder.join();
    }

    #[test]
    fn credential_judging_role_models_first_wave96() {
        // Wave 96 batch B: credential verdicts judge in
        // batches under one deadline and providers past
        // it read Unavailable for the payload. List order
        // alone let a large catalog push the role
        // routes' providers past the deadline under
        // load, flipping roles unavailable while their
        // routes served. Role models judge first,
        // deduplicated, list order preserved behind them.
        let roles = vec!["groq/chat".to_string(), "gemini/boss".to_string()];
        let listed: Vec<String> = (0..80)
            .map(|i| format!("tail{i}/m"))
            .chain(["gemini/boss".to_string(), "groq/chat".to_string()])
            .collect();
        let ordered = prioritized_credential_model_ids(&roles, listed);
        assert_eq!(ordered[0], "groq/chat");
        assert_eq!(ordered[1], "gemini/boss");
        assert_eq!(ordered[2], "tail0/m");
        assert_eq!(ordered.len(), 82, "duplicates collapse");
        assert_eq!(ordered.iter().filter(|id| *id == "gemini/boss").count(), 1);
    }

    #[tokio::test]
    async fn credential_second_pass_spends_remaining_budget_wave94() {
        // Wave 94 batch B: the missing-provider second
        // prefetch took a fresh 2s deadline behind the
        // first pass's 2s, so the cold cap was not a
        // payload bound. Both passes now share one
        // payload deadline: past it, no new cold wait
        // starts. Wave 115 batch B: known verdicts
        // still judge inline past the deadline (warm
        // lookups only) instead of every provider
        // reading Unavailable because the prefetch
        // thread starved; only unknown verdicts read
        // Unavailable.
        let state = readiness_state().await;
        let past = std::time::Instant::now() - std::time::Duration::from_secs(1);
        let started = std::time::Instant::now();
        let verdicts = prefetch_credentials(&state, vec!["p".to_string()], past);
        assert_eq!(
            verdicts["p"],
            CredentialServability::Servable,
            "known verdict judges inline past the deadline"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_millis(500),
            "expired payload deadline starts no new cold wait"
        );
        let future = std::time::Instant::now() + CREDENTIAL_JUDGE_DEADLINE;
        let verdicts = prefetch_credentials(&state, vec!["p".to_string()], future);
        assert_eq!(verdicts["p"], CredentialServability::Servable);
    }

    #[tokio::test]
    async fn credential_of_cold_verdict_never_parks_sync_segment_wave158() {
        // Wave 158 batch B: `credential_of` is the
        // snapshot scan's fallback for a provider the
        // prefetch + missing-provider pass never
        // enumerated (a catalog landing mid-compute).
        // It judged with the parking form, so each such
        // provider with a cold file-secret verdict
        // parked the synchronous segment up to the
        // pool's 2s cold wait, serially per provider,
        // outside the payload credential deadline the
        // parallel passes share. The fallback now
        // judges known verdicts inline and reads a
        // cold verdict Unavailable for this payload -
        // exactly the deadline-miss verdict - while
        // the claimed background refresh lands the
        // true verdict for the next payload.
        let state = readiness_state().await;
        let dir = std::env::temp_dir().join(format!(
            "vr-assignment-cold-credential-wave158-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let key_path = dir.join("cold.key");
        std::fs::write(&key_path, "sk-cold-wave158\n").expect("key file");
        let cfg = vibe_router_config::AppConfig::parse_str(&format!(
            "[storage]\nsqlite_path = \"\"\n\
             [[providers]]\nid = \"cold\"\nbase_url = \"https://93.184.216.36/v1\"\n\
             api_keys = [\"file:{}\"]\n\
             [[providers.models]]\nid = \"m\"\n",
            key_path.display()
        ))
        .expect("fixture");
        state
            .registry
            .set_runtime_provider(vibe_router_providers::build_provider(&cfg.providers[0]));
        let cache = CredentialCache::default();
        let started = std::time::Instant::now();
        let verdict = credential_of("cold/m", &state, &cache);
        assert_eq!(
            verdict,
            CredentialServability::Unavailable,
            "cold verdict reads unavailable for this payload, never parks for it"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_millis(500),
            "cold fallback never parks the sync segment: {:?}",
            started.elapsed()
        );
        // The claimed refresh lands the true verdict;
        // the next payload's fallback judges it inline.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let fresh = CredentialCache::default();
            if credential_of("cold/m", &state, &fresh) == CredentialServability::Servable {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "background refresh lands the true verdict"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn credential_prefetch_never_pushes_compute_to_seconds_wave115() {
        // Wave 115 batch B (live 2026-12-26 06:15
        // Tehran assignment 000 under load ~17): the
        // evidence/credential join waited the
        // prefetch's whole 2s deadline even when
        // evidence was fresh and instant, so a
        // starved prefetch thread pushed every compute
        // to seconds. The prefetch now gets only a
        // short grace after evidence lands; a miss
        // proceeds with an expired effective deadline
        // so the sync missing pass stacks no second
        // wait. Cold evidence still overlaps the cold
        // credential wait it was designed for.
        let deadline = std::time::Instant::now() + CREDENTIAL_JUDGE_DEADLINE;
        // Fresh evidence, wedged prefetch: bounded by
        // the grace, not the 2s deadline.
        let started = std::time::Instant::now();
        let (evidence, verdicts, effective) = join_evidence_and_credentials(
            async { "fresh" },
            async {
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                Ok(HashMap::new())
            },
            deadline,
            CREDENTIAL_PREFETCH_GRACE,
        )
        .await;
        assert_eq!(evidence, "fresh");
        assert!(verdicts.is_empty(), "missed prefetch yields no verdicts");
        assert!(
            effective <= std::time::Instant::now(),
            "miss expires the effective deadline for the missing pass"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "wedged prefetch bounded by grace, not seconds: {:?}",
            started.elapsed()
        );
        // Cold evidence, credential lands inside the
        // overlap: verdicts used, deadline unchanged.
        let started = std::time::Instant::now();
        let (evidence, verdicts, effective) = join_evidence_and_credentials(
            async {
                tokio::time::sleep(std::time::Duration::from_millis(400)).await;
                "cold"
            },
            async {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                Ok(HashMap::from([(
                    "p".to_string(),
                    CredentialServability::Servable,
                )]))
            },
            deadline,
            CREDENTIAL_PREFETCH_GRACE,
        )
        .await;
        assert_eq!(evidence, "cold");
        assert_eq!(verdicts["p"], CredentialServability::Servable);
        assert_eq!(effective, deadline, "landed prefetch keeps its deadline");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "overlap waits the slower side only: {:?}",
            started.elapsed()
        );
    }

    async fn barrier_state() -> (Arc<AppState>, Arc<BarrierEvidenceBackend>) {
        let cfg = vibe_router_config::AppConfig::parse_str(READINESS_TOML).expect("fixture");
        let mut state = AppState::build(&cfg, None).await.expect("state builds");
        let backend = BarrierEvidenceBackend::new();
        state.backend = backend.clone();
        (Arc::new(state), backend)
    }

    #[tokio::test]
    async fn cold_assignment_herd_bounded_degraded_then_proven_wave93() {
        // Wave 93 batch B (live 2026-12-23): after a
        // restart the first assignment poll stacked the
        // aggregates claimer bound (10s) and then the
        // proven claimer bound (10s) sequentially, and a
        // herd of polls each paid it — 40s assignment,
        // tier/quality null, evidence_unavailable. Cold
        // evidence now waits ONE shared bound in
        // parallel, concurrent polls share one payload
        // computation and one flight per scan, degrade
        // honestly, and the snapshot lands when the scan
        // completes so the next poll is proven.
        let (state, backend) = barrier_state().await;
        let started = std::time::Instant::now();
        let mut handles = Vec::new();
        for _ in 0..8 {
            let state = state.clone();
            handles.push(tokio::spawn(async move { assignment_json(&state).await }));
        }
        let payloads = tokio::time::timeout(std::time::Duration::from_secs(6), async {
            let mut out = Vec::new();
            for handle in handles {
                out.push(handle.await.expect("poll task"));
            }
            out
        })
        .await
        .expect("cold herd completes inside the shared cold bound, not 10s+10s");
        let wall = started.elapsed();
        assert!(
            wall < std::time::Duration::from_secs(4),
            "cold herd wall {wall:?} must sit inside one cold bound plus compute"
        );
        for v in &payloads {
            assert_eq!(
                v["roles"]["boss"]["readiness"]["basis"], "evidence_unavailable",
                "cold degraded honestly: {v}"
            );
        }
        assert_eq!(
            backend
                .aggregates_calls
                .load(std::sync::atomic::Ordering::Relaxed),
            1,
            "one aggregates flight for the herd"
        );
        assert_eq!(
            backend
                .proven_calls
                .load(std::sync::atomic::Ordering::Relaxed),
            1,
            "one proven flight for the herd"
        );
        // Release the scans: the flights land their
        // snapshots and a later poll reads proven.
        backend
            .released
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let v = assignment_json(&state).await;
            if v["roles"]["boss"]["readiness"]["basis"] == "observed_success" {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "proven evidence lands after release: {v}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    }

    #[test]
    fn assignment_answers_with_blocking_pool_saturated_wave96() {
        // Wave 96 batch B (live 2026-12-24 03:02 Tehran:
        // assignment 17.989s, models 11.418s): the
        // credential prefetch and the synchronous payload
        // segment ran on the shared blocking pool
        // (max_blocking_threads=64 in production), whose
        // threads park behind the single SQLite connection
        // mutex on storage scans. A saturated pool queued
        // both segments unbounded — the 2s credential
        // deadline only starts once the task starts, and
        // the join! awaited it without a bound. The
        // single-flight compute now runs its segments on
        // dedicated threads (at most one compute at a
        // time), so a wedged pool degrades evidence at
        // the cold bound and the payload still answers.
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .expect("runtime");
        rt.block_on(async {
            let state = readiness_state().await;
            // Park the pool's only blocking thread.
            let barrier = Arc::new(std::sync::Barrier::new(2));
            let parked = barrier.clone();
            let _park = tokio::task::spawn_blocking(move || {
                parked.wait();
            });
            // Let the parked task claim the thread before
            // the poll queues its own blocking work.
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            let started = std::time::Instant::now();
            let answered =
                tokio::time::timeout(std::time::Duration::from_secs(6), assignment_json(&state))
                    .await;
            let wall = started.elapsed();
            // Release before asserting so the runtime can
            // shut down either way.
            barrier.wait();
            let v = answered.expect("assignment answers despite a saturated blocking pool");
            assert!(
                wall < std::time::Duration::from_secs(4),
                "cold bound plus compute, not pool queue time: {wall:?}"
            );
            assert_eq!(v["roles"]["boss"]["model"], "p/m", "{v}");
        });
    }

    #[tokio::test]
    async fn catalog_landing_mid_evidence_wait_reflected_in_tier_wave93() {
        // Wave 93 batch B: the registry list was captured
        // before the evidence waits, so a catalog replay
        // landing during a slow cold scan left tier /
        // quality null in that payload even though the
        // metadata had arrived by answer time. The list
        // is re-read after the evidence waits.
        let (state, backend) = barrier_state().await;
        let poll = {
            let state = state.clone();
            tokio::spawn(async move { assignment_json(&state).await })
        };
        // Wait until the evidence flight is parked, then
        // land catalog metadata for p/m mid-wait.
        for _ in 0..200 {
            if backend
                .aggregates_calls
                .load(std::sync::atomic::Ordering::Relaxed)
                >= 1
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        state.registry.set_catalog_models(
            "p",
            vec![vibe_router_core::ModelSpec {
                id: "m".into(),
                name: None,
                context: None,
                max_output: None,
                capabilities: Vec::new(),
                effort_levels: None,
                supports_tools: None,
                supports_vision: None,
                free: None,
                price_micros: None,
                quality: Some(vibe_router_core::QualitySignal {
                    tier: Some(QualityTier::Strong),
                    score_milli: Some(900),
                    source: Some("catalog".into()),
                }),
                stated_latency: None,
                stated_limits: None,
                stated_offer: None,
            }],
        );
        backend
            .released
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let v = tokio::time::timeout(std::time::Duration::from_secs(6), poll)
            .await
            .expect("poll completes")
            .expect("poll task");
        assert_eq!(v["roles"]["boss"]["tier"], "strong", "{v}");
        assert_eq!(v["roles"]["boss"]["quality_score"], 0.9, "{v}");
        assert_eq!(
            v["roles"]["boss"]["readiness"]["basis"], "observed_success",
            "{v}"
        );
    }
    #[tokio::test]
    async fn assignment_one_time_credit_role_labelled_and_free_only_pick_excludes_it() {
        // Wave 94 batch E: configured one-time role carries
        // offer; unconfigured free-only picks choose genuine
        // free, never the grant route.
        let cfg = vibe_router_config::AppConfig::parse_str(
            "[storage]\nsqlite_path = \"\"\n\
             [server]\nauto_free_only = true\nauto_combos = false\n\
             [[providers]]\nid = \"apmix\"\nbase_url = \"https://93.184.216.34/v1\"\n\
             [[providers.models]]\nid = \"hy4-flash-free\"\ntier = \"strong\"\nquality_score = 0.95\nfree = true\n\
             [[providers]]\nid = \"free\"\nbase_url = \"https://93.184.216.36/v1\"\n\
             [[providers.models]]\nid = \"m\"\ntier = \"weak\"\nquality_score = 0.3\nfree = true\n\
             [roles.boss]\nmodel = \"apmix/hy4-flash-free\"\n",
        ).expect("fixture");
        let state = Arc::new(AppState::build(&cfg, None).await.expect("state builds"));
        state.registry.set_catalog_models(
            "apmix",
            vec![vibe_router_core::ModelSpec {
                id: "hy4-flash-free".into(),
                name: None,
                context: None,
                max_output: None,
                capabilities: Vec::new(),
                effort_levels: None,
                supports_tools: None,
                supports_vision: None,
                free: Some(true),
                price_micros: None,
                quality: None,
                stated_latency: None,
                stated_limits: None,
                stated_offer: vibe_router_core::StatedOffer::derive(
                    Some("credits_only"),
                    Some("free_credits"),
                    Some(true),
                    Some(5_000_000),
                    Some("weighted tokens".into()),
                    None,
                    None,
                    None,
                ),
            }],
        );
        let v = assignment_json(&state).await;
        assert_eq!(v["roles"]["boss"]["model"], "apmix/hy4-flash-free", "{v}");
        assert_eq!(
            v["roles"]["boss"]["offer"]["type"], "one_time_credit",
            "{v}"
        );
        assert_eq!(
            v["roles"]["boss"]["offer"]["grant_tokens_total"], 5_000_000,
            "{v}"
        );
        assert_eq!(
            v["roles"]["boss"]["offer"]["note"], "weighted tokens",
            "{v}"
        );
        for role in ["code", "debug", "chat"] {
            assert_eq!(v["roles"][role]["model"], "free/m", "{role}: {v}");
            assert!(v["roles"][role]["offer"].is_null(), "{role}: {v}");
        }
    }
}
