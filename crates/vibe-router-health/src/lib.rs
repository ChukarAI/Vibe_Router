//! Availability state: cooldowns, rate-limit windows, backoff levels, circuit breakers.
//!
//! Answers two questions on the request path — "is this candidate usable
//! right now?" and, if so, "book the slot" — and records outcomes afterwards.
//! Owns no execution and no policy: the *duration* of a cooldown is decided
//! by the classifier (config) and merely stored here.
//!
//! Includes a per-provider Circuit Breaker:
//!   * Tripped to OPEN after N consecutive 5xx errors or timeouts.
//!   * Automatically transitions to HALF_OPEN after recovery cooldown (e.g. 30s).
//!   * Recovers to CLOSED on success.
//!   * Reroutes traffic to healthy fallbacks when OPEN.
//!
//! Depends on: vibe-router-core.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashMap};
use std::ops::Bound;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use vibe_router_core::{Candidate, CooldownScope, Outcome};

mod observed;
mod ratelimit;

pub use observed::{
    parse_retry_after_ms, parse_retry_after_ms_value, ObservedLimit, MAX_OBSERVED_COOLDOWN_MS,
};
pub use ratelimit::{FixedWindowRpm, RateLimiter, Usability};

/// Hard ceiling for any duration health turns into an `Instant`
/// (cooldown, recovery, pacing): 7 days, matching the config
/// validation bound. Config is validated, but health does not
/// trust its callers with `Instant + Duration` arithmetic — an
/// absurd duration (extra zeros in a config that bypassed
/// validation, a direct caller) must saturate, never panic on
/// the request path.
const MAX_HEALTH_DURATION: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Hard cap on tracked per-model entries. Passthrough model
/// names are client-minted, so prune-age reaping alone leaves
/// the map size client-controlled inside the prune window
/// (a flood of distinct names within an hour grows it without
/// bound). At the cap, minting a new entry first evicts an
/// idle one from a bounded rotating slice; if none in the
/// slice is evictable the new model is served *ephemerally*
/// (no entry: reserve answers from the circuit alone, records
/// and observations for the model are dropped) rather than
/// growing the map. Configured RPM entries are pinned and may
/// exceed the cap (config-sized, operator-owned); the excess
/// is exposed in [`HealthCounters`].
pub const MAX_HEALTH_ENTRIES: usize = 65_536;
/// Hard cap on tracked per-provider circuits, same shape as
/// [`MAX_HEALTH_ENTRIES`]: a closed, zero-failure, probe-free
/// circuit in the rotating slice is evicted to mint a new
/// one; otherwise the provider is ephemeral (treated as
/// closed, its verdicts dropped) instead of growing the map.
/// Smaller than the entry cap because providers are far
/// fewer than models in every real registry, and a circuit
/// is the wider struct.
pub const MAX_HEALTH_CIRCUITS: usize = 8_192;
/// Longest key (model or provider name, bytes) health will
/// mint state for. A longer client-minted name is ephemeral
/// from the first request: one 2 KiB+ key per entry would
/// otherwise let a flood pin megabytes of key bytes alone.
/// Configured RPM names are exempt (operator-owned, pinned).
pub const MAX_HEALTH_KEY_BYTES: usize = 2_048;
/// Keys examined per cap-eviction scan. Bounded work per mint
/// however large the map grew; the rotating cursor guarantees
/// every key is eventually examined, so a head of protected
/// entries cannot starve eviction forever — but a single
/// mint only ever looks at one slice, and refuses (ephemeral)
/// when that slice holds nothing evictable.
const CAP_EVICT_SLICE: usize = 256;

/// Aggregate health-map occupancy and cap activity. Counts
/// only — never a model or provider name — so it is safe to
/// export in metrics/status verbatim.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HealthCounters {
    /// Tracked per-model entries right now.
    pub entries: usize,
    /// [`MAX_HEALTH_ENTRIES`].
    pub entry_cap: usize,
    /// Entries pinned by a configured RPM limit. Pinned
    /// entries are never cap-evicted and may push `entries`
    /// past `entry_cap`; that excess is exactly this count
    /// minus whatever idle entries a reload could not evict.
    pub pinned_entries: usize,
    /// Tracked per-provider circuits right now.
    pub circuits: usize,
    /// [`MAX_HEALTH_CIRCUITS`].
    pub circuit_cap: usize,
    /// Idle entries evicted to mint a new entry at the cap
    /// (including reload-time idle eviction), since start.
    pub entry_cap_evictions: u64,
    /// Idle circuits evicted to mint a new circuit at the
    /// cap, since start.
    pub circuit_cap_evictions: u64,
    /// Entry mints refused (cap full of protected entries, or
    /// an over-long key): the model was served ephemerally.
    pub entry_ephemeral_refusals: u64,
    /// Circuit mints refused, same shape.
    pub circuit_ephemeral_refusals: u64,
    /// Tracked provider-scope quota cooldowns right now
    /// (wave 89 batch B; bounded by `circuit_cap`).
    pub provider_cooldowns: usize,
}

/// The cap counters as atomics: minting happens under the map
/// locks from `&self` methods, and a counter bump must not
/// need another lock on the request path.
#[derive(Default)]
struct CapCounters {
    entry_evictions: AtomicU64,
    circuit_evictions: AtomicU64,
    entry_refusals: AtomicU64,
    circuit_refusals: AtomicU64,
}

fn bounded_duration(d: Duration) -> Duration {
    d.min(MAX_HEALTH_DURATION)
}

/// `now + d` with `d` bounded to [`MAX_HEALTH_DURATION`] and
/// checked arithmetic: the only way health builds future
/// instants.
fn instant_plus(now: Instant, d: Duration) -> Instant {
    now.checked_add(bounded_duration(d)).unwrap_or(now)
}

/// Tokens issued with a successful reservation, carried by the
/// caller for the attempt's lifetime.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Reservation {
    /// Half-open canary claim token, when this reservation is
    /// the provider's single probe (see
    /// [`HealthState::reserve_claim`]).
    pub claim: Option<u64>,
    /// RPM window-generation token for the booked slot, when a
    /// slot was booked. A refund must present it: only a refund
    /// whose generation is still current may decrement the
    /// window (see [`RateLimiter::refund`]).
    pub rpm_generation: Option<u64>,
    /// True when this reservation incremented the entry's
    /// `in_flight` count and therefore owns exactly one
    /// decrement (record / neutral release / refund). An
    /// ephemeral reservation (hard cap / over-long key)
    /// incremented nothing: carrying `false` into the
    /// record/release is what stops it decrementing an
    /// entry minted later by a sibling attempt (wave 83
    /// batch B). Blocked reservations own nothing.
    pub in_flight_owned: bool,
}

/// State of a provider's circuit breaker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CircuitState {
    Closed,
    Open,
    HalfOpen,
}

impl std::fmt::Display for CircuitState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CircuitState::Closed => write!(f, "closed"),
            CircuitState::Open => write!(f, "open"),
            CircuitState::HalfOpen => write!(f, "half-open"),
        }
    }
}

/// Circuit Breaker tracking consecutive upstream 5xx/timeout failures.
#[derive(Debug, Clone)]
pub struct CircuitBreaker {
    pub consecutive_failures: u32,
    pub failure_threshold: u32,
    pub state: CircuitState,
    pub tripped_until: Option<Instant>,
    /// When the breaker last transitioned into Open. Outcome
    /// recording compares an attempt's start against this so a
    /// stale in-flight attempt (started before the trip) cannot
    /// close the breaker with its late success/liveness, nor
    /// extend the trip with its late failure.
    pub tripped_at: Option<Instant>,
    pub recovery_cooldown: Duration,
    pub last_latency_ms: Option<u64>,
    /// True while a single HALF_OPEN canary probe is in flight. Only one probe
    /// is allowed at a time so a recovering provider is not flooded.
    pub half_open_probe: bool,
    /// When the current probe was claimed. The claim is a lease, not
    /// a lock: it is normally cleared by the probe recording an
    /// outcome (or a neutral release), but several exit paths record
    /// nothing — an abandoned canary stream, a cancelled `route()`,
    /// a canary that keepalives forever — and a claim with no expiry
    /// stranded the provider in HalfOpen until restart. After
    /// `probe_lease` the claim is stealable by the next reserve.
    pub half_open_probe_since: Option<Instant>,
    /// Ownership token of the outstanding probe claim, issued by
    /// `reserve_claim`. Only this token's owner may free the
    /// claim (neutral release); verdicts are governed by the
    /// outage episode the token carries (see `probe_episode`),
    /// so a stale pre-trip attempt recording late still cannot
    /// move the breaker, but a stolen canary's verdict counts.
    pub probe_claim: Option<u64>,
    /// Outage episode counter, bumped when the breaker trips
    /// from Closed (a new outage), is tripped manually, or
    /// closes (the outage is over: sibling canaries of the
    /// closed episode stop being verdicts) — not when a canary
    /// failure re-opens it (same outage). Claim
    /// tokens carry the episode in their high bits, so a canary
    /// whose lease was stolen still presents a verdict for
    /// *this* outage: its success closes the breaker even
    /// though another probe now holds the claim. Without this,
    /// a canary stream longer than the 60s lease (the request
    /// budget is 180s) always had its success discarded, and
    /// under steady traffic the breaker never closed.
    pub probe_episode: u64,
    /// How long a probe claim may live before it is stealable:
    /// `max(recovery_cooldown, 60s)`. A healthy canary stream
    /// can outlive it (the request budget is longer), so the
    /// lease being stolen is normal, not just stranded-claim
    /// healing — episode-carrying tokens keep the stolen
    /// canary's verdict valid (see `probe_episode`).
    pub probe_lease: Duration,
    /// Last time the request path used this breaker (an outcome
    /// recorded, or a half-open probe claimed). Read-only peeks do
    /// not touch it. Lets pruning evict breakers for providers
    /// nothing has used recently (client-minted passthrough
    /// provider names mint these too).
    pub last_touched: Instant,
}

impl CircuitBreaker {
    pub fn new(failure_threshold: u32, recovery_cooldown: Duration) -> Self {
        Self {
            consecutive_failures: 0,
            failure_threshold: failure_threshold.max(1),
            state: CircuitState::Closed,
            tripped_until: None,
            tripped_at: None,
            recovery_cooldown: bounded_duration(recovery_cooldown),
            last_latency_ms: None,
            half_open_probe: false,
            half_open_probe_since: None,
            probe_claim: None,
            probe_episode: 0,
            probe_lease: bounded_duration(recovery_cooldown).max(Duration::from_secs(60)),
            last_touched: Instant::now(),
        }
    }

    /// Claim the single canary slot, stamping the lease start
    /// and the ownership token the claim's verdict must carry.
    fn claim_probe(&mut self, token: u64) {
        self.half_open_probe = true;
        self.half_open_probe_since = Some(Instant::now());
        self.probe_claim = Some(token);
        self.last_touched = Instant::now();
    }

    /// Release the canary claim without a verdict.
    fn release_probe_claim(&mut self) {
        self.half_open_probe = false;
        self.half_open_probe_since = None;
        self.probe_claim = None;
    }

    /// True when `claim` owns the outstanding probe.
    fn owns_probe(&self, claim: Option<u64>) -> bool {
        claim.is_some() && self.probe_claim == claim
    }

    /// True when `claim` was issued to a canary of the current
    /// outage episode — the live probe owner, or an earlier
    /// canary whose lease was stolen. Such a claim's verdict is
    /// about this outage however late it lands; a claim from a
    /// previous outage (or no claim) is not.
    fn claim_is_episode(&self, claim: Option<u64>) -> bool {
        claim.is_some_and(|c| {
            self.probe_episode != 0 && (c >> 32) == (self.probe_episode & 0xffff_ffff)
        })
    }

    /// Instant at which the current claim becomes stealable, if any.
    fn probe_lease_expiry(&self) -> Option<Instant> {
        if self.half_open_probe {
            self.half_open_probe_since
                .map(|since| instant_plus(since, self.probe_lease))
        } else {
            None
        }
    }

    /// True when a probe is claimed and its lease has not expired.
    fn probe_active(&self, now: Instant) -> bool {
        self.probe_lease_expiry().is_some_and(|expiry| now < expiry)
    }

    pub fn current_state(&mut self) -> CircuitState {
        if self.state == CircuitState::Open {
            if let Some(until) = self.tripped_until {
                if Instant::now() >= until {
                    self.state = CircuitState::HalfOpen;
                }
            }
        }
        self.state
    }

    pub fn can_execute(&mut self) -> bool {
        match self.current_state() {
            CircuitState::Closed => true,
            // A single canary at a time: once a probe is in flight, further
            // requests step aside until it records an outcome.
            CircuitState::HalfOpen => !self.probe_active(Instant::now()),
            CircuitState::Open => false,
        }
    }

    /// Close the breaker outright: zero the failure count, clear
    /// the trip, free any probe claim, and end the outage
    /// episode — a sibling canary still in flight (its lease was
    /// stolen, or it simply finishes second) must not present a
    /// verdict against the now-Closed breaker: its late liveness
    /// would zero failures recorded after the close, and its
    /// late failure would count toward a fresh trip.
    fn close(&mut self) {
        self.last_touched = Instant::now();
        self.consecutive_failures = 0;
        self.state = CircuitState::Closed;
        self.tripped_until = None;
        self.tripped_at = None;
        self.release_probe_claim();
        self.probe_episode = self.probe_episode.wrapping_add(1);
    }

    pub fn record_success(&mut self, latency_ms: Option<u64>) {
        self.close();
        if let Some(lat) = latency_ms {
            self.last_latency_ms = Some(lat);
        }
    }

    /// A non-5xx outcome that proves the provider is alive: a
    /// client error (400 — the request was bad, the provider
    /// answered), a 429 (rate-limited, not down; the model
    /// cooldown paces it), or an auth fault (401/403 — the
    /// provider answered and rejected the credential; the key
    /// pool retires the key). Each breaks a run of *consecutive*
    /// 5xx/timeouts — `503, 503, 400, 503` is not three
    /// consecutive failures — and a half-open canary that gets
    /// one has its verdict: the provider is up, so the breaker
    /// closes instead of serialising the provider one probe at a
    /// time until a success or 5xx happens by.
    pub fn record_liveness(&mut self) {
        self.last_touched = Instant::now();
        match self.state {
            // The canary verdict: provider is up, breaker closes.
            CircuitState::HalfOpen => self.close(),
            CircuitState::Closed => {
                self.consecutive_failures = 0;
                self.release_probe_claim();
            }
            // While Open, liveness neither closes the breaker
            // (that is the canary's verdict to give, via the
            // episode-claim path in `record_since_claim`) nor
            // zeroes the failure count: zeroing it here meant
            // the next canary's failure counted 1 and did not
            // re-open, admitting probe after probe against a
            // provider that had just failed its canary.
            CircuitState::Open => {}
        }
    }

    pub fn record_failure(&mut self, is_5xx_or_timeout: bool) {
        self.last_touched = Instant::now();
        if !is_5xx_or_timeout {
            self.record_liveness();
            return;
        }
        self.release_probe_claim();
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        if self.consecutive_failures >= self.failure_threshold {
            if self.state != CircuitState::Open {
                self.tripped_at = Some(Instant::now());
                if self.state == CircuitState::Closed {
                    // A new outage: canary claims from any
                    // previous outage stop being verdicts. A
                    // HalfOpen re-open is the same outage, so
                    // its canaries' claims stay valid.
                    self.probe_episode = self.probe_episode.wrapping_add(1);
                }
            }
            self.state = CircuitState::Open;
            self.tripped_until = Some(instant_plus(Instant::now(), self.recovery_cooldown));
        }
    }
}

/// Snapshot of circuit breaker state for monitoring and UI.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CircuitSnapshot {
    pub provider: String,
    pub state: String,
    pub consecutive_failures: u32,
    pub tripped_until_ms: Option<u64>,
    pub last_latency_ms: Option<u64>,
}

/// Per-`provider/model` availability state.
#[derive(Debug, Clone)]
struct Entry {
    cooldown_until: Option<Instant>,
    /// When `cooldown_until` was recorded. A success only clears a
    /// cooldown recorded *before* its attempt started: a slow
    /// request that succeeds after a concurrent 429/401 cooled
    /// the model must not erase that newer verdict.
    cooldown_recorded_at: Option<Instant>,
    /// Pacing window from an upstream rate-limit observation
    /// (`remaining == 0` + reset hint). Kept separate from
    /// `cooldown_until` on purpose: a failure-driven cooldown is
    /// *cleared* by a later success, but an observed pacing window is
    /// information about the provider's window, not a failure — a
    /// success must not erase it, or single-key providers would never
    /// actually be paced (the driver records Success right after the
    /// transport applies the pacing).
    observed_cooldown_until: Option<Instant>,
    backoff_level: u32,
    last_error: Option<LastError>,
    /// When this process last observed a successful outcome for
    /// the model. `None` = never observed succeeding *by this
    /// process* — the assignment readiness evidence reports that
    /// honestly instead of implying a ready-but-untested route
    /// is proven. A later failure does not clear it: it is the
    /// last success, not a claim about the present.
    last_success_at: Option<Instant>,
    rpm: FixedWindowRpm,
    /// The configured `(limit, safety_margin_pct)` currently
    /// applied to `rpm`, if any. Tracked so a config reload can
    /// tell an unchanged limit (preserve the window) from a
    /// changed one (adjust in place) and from a removed one
    /// (stop enforcing) — previously reloads refunded the window
    /// and deletions never took effect until restart.
    rpm_config: Option<(u32, u32)>,
    observed_limit: Option<ObservedLimit>,
    /// Attempts admitted by `reserve_claim` that have not yet
    /// recorded an outcome or been refunded. Pruning must not
    /// evict an entry mid-attempt (a stream can run past the
    /// prune age); the count is only a prune guard, bounded by
    /// a cap in the predicate so a leaked count (an abandoned
    /// stream records nothing) cannot pin the entry forever.
    in_flight: u32,
    /// Last time this entry was used by the request path
    /// (reserve / record / observed-limit or pacing record).
    /// Read-only peeks do not touch it. Pruning evicts entries
    /// for client-minted passthrough model names that nothing
    /// has used recently (see [`HealthState::prune`]).
    last_touched: Instant,
}

impl Default for Entry {
    fn default() -> Self {
        Self {
            cooldown_until: None,
            cooldown_recorded_at: None,
            observed_cooldown_until: None,
            backoff_level: 0,
            last_error: None,
            last_success_at: None,
            rpm: FixedWindowRpm::default(),
            rpm_config: None,
            observed_limit: None,
            in_flight: 0,
            last_touched: Instant::now(),
        }
    }
}

impl Entry {
    /// The later of the two active cooldowns, if either is still in
    /// effect. Expired entries are cleared lazily by the caller.
    fn active_cooldown(&self, now: Instant) -> Option<Instant> {
        [self.cooldown_until, self.observed_cooldown_until]
            .into_iter()
            .flatten()
            .filter(|t| *t > now)
            .max()
    }
}

/// A provider-scope quota cooldown (wave 89 batch B): the
/// account/provider allowance is dead until `until`, so every
/// sibling model on the provider blocks, not just the model
/// that recorded the verdict. Written only from a
/// provider-scope fallback (the driver/stream gate that to
/// pool-less candidates); a success never erases it — one
/// sibling serving (or a stale in-flight success) does not
/// revive an exhausted allowance, and only expiry (or a
/// manual circuit reset) reopens the provider.
#[derive(Debug, Clone, Copy)]
struct ProviderCooldown {
    until: Instant,
    last_touched: Instant,
}

impl ProviderCooldown {
    fn active_until(&self, now: Instant) -> Option<Instant> {
        (self.until > now).then_some(self.until)
    }
}

/// The provider-scope blocking reopen instant, when active.
fn provider_cooldown_blocker(
    map: &BTreeMap<String, ProviderCooldown>,
    provider: &str,
    now: Instant,
) -> Option<Instant> {
    map.get(provider).and_then(|c| c.active_until(now))
}

/// The circuit's blocking reopen instant, when it blocks:
/// an Open breaker reopens at its trip expiry, a HalfOpen
/// breaker with a live canary at the canary lease expiry
/// (the old code reported `now` there, which the driver
/// mislabelled as a 429 with a fabricated 1s Retry-After).
/// `None` = the circuit admits (Closed, or HalfOpen with
/// no live probe — the caller may claim the canary).
fn circuit_blocker(cb: &mut CircuitBreaker) -> Option<Instant> {
    match cb.current_state() {
        CircuitState::Open => Some(cb.tripped_until.unwrap_or_else(Instant::now)),
        CircuitState::HalfOpen if cb.probe_active(Instant::now()) => {
            Some(cb.probe_lease_expiry().unwrap_or_else(Instant::now))
        }
        CircuitState::HalfOpen | CircuitState::Closed => None,
    }
}

/// The per-model blockers: `(cooldown reopen, RPM reopen)`,
/// each `None` when that gate admits. RPM is read with
/// `peek`, never consumed, so a blocked verdict books
/// nothing. `include_rpm` is false when no RPM charge is
/// due (`charge_retry` with the reserve's slot covering
/// the send): the window is then not a blocker at all.
fn entry_blockers(
    e: &Entry,
    now: Instant,
    include_rpm: bool,
) -> (Option<Instant>, Option<Instant>) {
    let rpm = if include_rpm {
        match e.rpm.peek() {
            Usability::RateLimited(t) => Some(t),
            Usability::Ready | Usability::Cooldown(_) => None,
        }
    } else {
        None
    };
    (e.active_cooldown(now), rpm)
}

/// Combine the three blockers into one verdict (wave 81
/// batch B): the reopen is the *maximum* instant, not
/// the first blocker found — a 5s cooldown must not mask
/// a 60s RPM window in `Retry-After`, nor a short circuit
/// trip a long cooldown. `RateLimited` when the RPM
/// window is that maximum (ties included: the window is
/// a real rate limit), else `Cooldown`. `None` = admits.
fn blocked_usability(
    circuit: Option<Instant>,
    cooldown: Option<Instant>,
    rpm: Option<Instant>,
) -> Option<Usability> {
    let reopen = [circuit, cooldown, rpm].into_iter().flatten().max()?;
    Some(if rpm == Some(reopen) {
        Usability::RateLimited(reopen)
    } else {
        Usability::Cooldown(reopen)
    })
}

#[derive(Clone)]
pub struct HealthState {
    // BTreeMaps, not HashMaps: the amortized prune sweep walks a
    // bounded slice per call from a rotating key cursor
    // (`range(cursor..)`), which a hash map cannot do without a
    // full scan. Snapshot order becomes sorted-by-model as a
    // side effect — deterministic, and no consumer depended on
    // hash order.
    inner: Arc<RwLock<BTreeMap<String, Entry>>>,
    circuits: Arc<RwLock<BTreeMap<String, CircuitBreaker>>>,
    /// Provider-scope quota cooldowns beside the circuits
    /// (wave 89 batch B), bounded by the circuit cap and
    /// pruned on expiry. Lock order everywhere: circuits,
    /// then provider cooldowns, then inner.
    provider_cooldowns: Arc<RwLock<BTreeMap<String, ProviderCooldown>>>,
    circuit_threshold: u32,
    circuit_cooldown: Duration,
    /// Transient/max cooldown bounds, shared across clones and
    /// hot-swappable on config reload (see
    /// [`HealthState::set_cooldown_bounds`]). Atomics, not plain
    /// durations: a clone taken before a reload (the router holds
    /// one) must observe the new bounds, and the record path reads
    /// them without taking another lock.
    cooldown_bounds: Arc<CooldownBounds>,
    /// Rotating prune-sweep cursors (last examined key per map).
    prune_cursors: Arc<Mutex<PruneCursors>>,
    /// Monotonic canary claim tokens (see `CircuitBreaker::probe_claim`).
    next_probe_claim: Arc<AtomicU64>,
    /// Entry/circuit hard caps (see [`MAX_HEALTH_ENTRIES`]).
    /// Plain values copied across clones; only the test
    /// constructor shrinks them.
    max_entries: usize,
    max_circuits: usize,
    /// Rotating cap-eviction cursors, one per map. Lock order
    /// is always map(s) before this mutex (the amortized
    /// prune sweep takes its cursors the same way), so no
    /// cycle exists.
    cap_cursors: Arc<Mutex<PruneCursors>>,
    cap_counters: Arc<CapCounters>,
    /// Readiness generation (wave 94 batch B): bumped on
    /// every readiness-changing verdict — failures,
    /// extending observed cooldowns, manual trip, reset,
    /// or clear, and successes that transition (first
    /// success, clearing cooldown/error, closing the
    /// breaker; wave 98 batch B: a routine success on an
    /// already-ready member does not bump, or ordinary
    /// traffic defeats the payload TTL entirely) — so a
    /// cached
    /// assignment payload can tell health moved since it
    /// landed and refuse to serve a stale `ready` past a
    /// cooldown that started inside its TTL. Shared
    /// across clones like the maps it describes.
    generation: Arc<AtomicU64>,
}

/// The two cooldown bounds as atomic milliseconds. Values are
/// stored pre-bounded ([`bounded_duration`], max at least 1ms), so
/// reads convert straight back to `Duration`.
struct CooldownBounds {
    transient_ms: AtomicU64,
    max_ms: AtomicU64,
}

impl CooldownBounds {
    fn new(transient: Duration, max_cooldown: Duration) -> Self {
        let bounds = Self {
            transient_ms: AtomicU64::new(0),
            max_ms: AtomicU64::new(1),
        };
        bounds.set(transient, max_cooldown);
        bounds
    }

    fn set(&self, transient: Duration, max_cooldown: Duration) {
        self.transient_ms.store(
            bounded_duration(transient).as_millis() as u64,
            Ordering::Relaxed,
        );
        self.max_ms.store(
            bounded_duration(max_cooldown)
                .max(Duration::from_millis(1))
                .as_millis() as u64,
            Ordering::Relaxed,
        );
    }

    fn get(&self) -> (Duration, Duration) {
        (
            Duration::from_millis(self.transient_ms.load(Ordering::Relaxed)),
            Duration::from_millis(self.max_ms.load(Ordering::Relaxed)),
        )
    }
}

/// Sweep position for the amortized prune: the last key examined
/// in each map, so consecutive sweeps walk the whole map in
/// bounded slices instead of rescanning the head.
#[derive(Default)]
struct PruneCursors {
    entries: Option<String>,
    circuits: Option<String>,
    provider_cooldowns: Option<String>,
}

/// Map size above which reserve/record run an amortized prune
/// sweep. Below it the maps are small enough that stale entries
/// cost nothing worth a request-path scan; above it, growth is
/// presumably client-minted names and must be reaped.
const PRUNE_MAP_THRESHOLD: usize = 4096;
/// Entries (and circuits) examined per amortized sweep. Bounded
/// work per request: at most this many predicate checks per map,
/// however large the map grew.
const PRUNE_SLICE: usize = 256;
/// Floor for the prune age: an entry untouched for less than
/// this is never pruned, however small the configured cooldowns.
const PRUNE_MIN_AGE: Duration = Duration::from_secs(60 * 60);
/// Cap on in-flight prune protection: an entry with an attempt
/// in flight, or a circuit with a claimed probe, is protected
/// past the prune age only until it has been untouched (entry)
/// or claimed (circuit) for this long. Attempts are bounded by
/// the request budget in normal operation, so a day is
/// generous; the cap exists so an abandoned attempt/claim —
/// which records nothing and would otherwise pin the state
/// forever — still prunes eventually.
const PRUNE_IN_FLIGHT_CAP: Duration = Duration::from_secs(24 * 60 * 60);

impl Default for HealthState {
    fn default() -> Self {
        Self {
            inner: Arc::new(RwLock::new(BTreeMap::new())),
            circuits: Arc::new(RwLock::new(BTreeMap::new())),
            provider_cooldowns: Arc::new(RwLock::new(BTreeMap::new())),
            circuit_threshold: 3,
            circuit_cooldown: Duration::from_secs(30),
            cooldown_bounds: Arc::new(CooldownBounds::new(
                Duration::from_secs(30),
                Duration::from_secs(30 * 60),
            )),
            prune_cursors: Arc::new(Mutex::new(PruneCursors::default())),
            next_probe_claim: Arc::new(AtomicU64::new(1)),
            max_entries: MAX_HEALTH_ENTRIES,
            max_circuits: MAX_HEALTH_CIRCUITS,
            cap_cursors: Arc::new(Mutex::new(PruneCursors::default())),
            cap_counters: Arc::new(CapCounters::default()),
            generation: Arc::new(AtomicU64::new(0)),
        }
    }
}

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn provider_of(model: &str) -> &str {
    model.split_once('/').map(|(p, _)| p).unwrap_or(model)
}

impl HealthState {
    /// Build with tunables (plain durations, so this crate does not depend on `vibe-router-config`).
    pub fn new(transient: Duration, max_cooldown: Duration) -> Self {
        Self {
            inner: Arc::new(RwLock::new(BTreeMap::new())),
            circuits: Arc::new(RwLock::new(BTreeMap::new())),
            provider_cooldowns: Arc::new(RwLock::new(BTreeMap::new())),
            circuit_threshold: 3,
            circuit_cooldown: Duration::from_secs(30),
            cooldown_bounds: Arc::new(CooldownBounds::new(transient, max_cooldown)),
            prune_cursors: Arc::new(Mutex::new(PruneCursors::default())),
            next_probe_claim: Arc::new(AtomicU64::new(1)),
            max_entries: MAX_HEALTH_ENTRIES,
            max_circuits: MAX_HEALTH_CIRCUITS,
            cap_cursors: Arc::new(Mutex::new(PruneCursors::default())),
            cap_counters: Arc::new(CapCounters::default()),
            generation: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Build with custom circuit breaker thresholds.
    pub fn with_circuit_breaker(
        transient: Duration,
        max_cooldown: Duration,
        failure_threshold: u32,
        recovery_cooldown: Duration,
    ) -> Self {
        Self {
            inner: Arc::new(RwLock::new(BTreeMap::new())),
            circuits: Arc::new(RwLock::new(BTreeMap::new())),
            provider_cooldowns: Arc::new(RwLock::new(BTreeMap::new())),
            circuit_threshold: failure_threshold.max(1),
            circuit_cooldown: bounded_duration(recovery_cooldown),
            cooldown_bounds: Arc::new(CooldownBounds::new(transient, max_cooldown)),
            prune_cursors: Arc::new(Mutex::new(PruneCursors::default())),
            next_probe_claim: Arc::new(AtomicU64::new(1)),
            max_entries: MAX_HEALTH_ENTRIES,
            max_circuits: MAX_HEALTH_CIRCUITS,
            cap_cursors: Arc::new(Mutex::new(PruneCursors::default())),
            cap_counters: Arc::new(CapCounters::default()),
            generation: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Replace the transient/max cooldown bounds in place, for a
    /// config reload. The classifier half of
    /// `limits.cooldown.transient_ms`/`max_ms` already swaps with
    /// the rebuilt router; without this the health half stayed at
    /// the built values until restart, so raising `max_ms` (or
    /// lowering `transient_ms`) silently did not apply to
    /// TimedOut/Fallback cooling or the prune age. Existing
    /// cooldowns are not recomputed — the new bounds govern
    /// outcomes recorded from now on. Shared across clones.
    pub fn set_cooldown_bounds(&self, transient: Duration, max_cooldown: Duration) {
        self.cooldown_bounds.set(transient, max_cooldown);
    }

    /// Current `(transient, max_cooldown)` bounds.
    pub fn cooldown_bounds(&self) -> (Duration, Duration) {
        self.cooldown_bounds.get()
    }

    /// Readiness generation (wave 94 batch B): moves on
    /// every health verdict that could change a member's
    /// ready/cooling state. Consumers caching a readiness
    /// verdict compare generations instead of trusting a
    /// TTL alone. Bumps land AFTER the mutation they
    /// announce (wave 95 batch B): a bump first let a
    /// payload claimed in between compute the old state
    /// and cache it under the new generation.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }

    fn bump_generation(&self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
    }

    /// Shrink the hard caps so cap behaviour is testable
    /// without flooding 65k entries per scenario. The flood
    /// test still exercises the real caps once.
    #[cfg(test)]
    fn with_test_caps(mut self, max_entries: usize, max_circuits: usize) -> Self {
        self.max_entries = max_entries;
        self.max_circuits = max_circuits;
        self
    }

    /// Aggregate map occupancy and cap activity (see
    /// [`HealthCounters`]). The pinned count is a scan of the
    /// entry map — bounded by the cap plus pinned excess, and
    /// only paid by whoever scrapes metrics/status.
    pub fn counters(&self) -> HealthCounters {
        // Lock order circuits, provider cooldowns, inner.
        let cg = self.circuits.read();
        let pg = self.provider_cooldowns.read();
        let g = self.inner.read();
        HealthCounters {
            entries: g.len(),
            entry_cap: self.max_entries,
            pinned_entries: g.values().filter(|e| e.rpm_config.is_some()).count(),
            circuits: cg.len(),
            circuit_cap: self.max_circuits,
            entry_cap_evictions: self.cap_counters.entry_evictions.load(Ordering::Relaxed),
            circuit_cap_evictions: self.cap_counters.circuit_evictions.load(Ordering::Relaxed),
            entry_ephemeral_refusals: self.cap_counters.entry_refusals.load(Ordering::Relaxed),
            circuit_ephemeral_refusals: self.cap_counters.circuit_refusals.load(Ordering::Relaxed),
            provider_cooldowns: pg.len(),
        }
    }

    /// Attempts currently in flight for `model`, without
    /// minting an entry (or a circuit) for an unseen model:
    /// an untracked model reads 0. The prefix-affinity spill
    /// check reads this on the request path, where minting
    /// state for a merely-considered candidate would defeat
    /// the hard cap's point.
    pub fn in_flight(&self, model: &str) -> u32 {
        self.inner.read().get(model).map_or(0, |e| e.in_flight)
    }

    /// The single entry-minting gate. Every site that can
    /// create a per-model entry (reserve, charge, record,
    /// observed limit/pacing) goes through here; configured
    /// RPM goes through [`Self::ensure_entry_pinned`].
    ///
    /// * An existing entry is returned as-is, however long
    ///   its key (a pinned RPM entry may exceed the key cap).
    /// * A new key over [`MAX_HEALTH_KEY_BYTES`] is refused.
    /// * At [`MAX_HEALTH_ENTRIES`], one idle entry from the
    ///   next rotating slice ([`CAP_EVICT_SLICE`] keys) is
    ///   evicted to make room; if the slice holds nothing
    ///   evictable the mint is refused.
    ///
    /// `None` is the ephemeral verdict: the caller serves
    /// without per-model state (see each call site).
    fn ensure_entry<'a>(
        &self,
        g: &'a mut BTreeMap<String, Entry>,
        model: &str,
    ) -> Option<&'a mut Entry> {
        if g.contains_key(model) {
            return g.get_mut(model);
        }
        if model.len() > MAX_HEALTH_KEY_BYTES {
            self.cap_counters
                .entry_refusals
                .fetch_add(1, Ordering::Relaxed);
            return None;
        }
        if g.len() >= self.max_entries && !self.evict_one_entry(g) {
            self.cap_counters
                .entry_refusals
                .fetch_add(1, Ordering::Relaxed);
            return None;
        }
        Some(g.entry(model.to_string()).or_default())
    }

    /// Mint (or fetch) an entry for a configured RPM limit:
    /// pinned, so neither the entry cap nor the key-byte cap
    /// applies — the pinned set is operator config, not
    /// client-minted, and refusing it would silently drop a
    /// configured limit. Excess over the cap is exposed in
    /// [`HealthCounters::pinned_entries`], and a reload
    /// evicts idle entries back down to the cap where it can
    /// (see [`Self::replace_rate_limits`]).
    fn ensure_entry_pinned<'a>(
        &self,
        g: &'a mut BTreeMap<String, Entry>,
        model: &str,
    ) -> &'a mut Entry {
        g.entry(model.to_string()).or_default()
    }

    /// The single circuit-minting gate, mirroring
    /// [`Self::ensure_entry`]: existing circuit as-is,
    /// over-long provider key refused, at
    /// [`MAX_HEALTH_CIRCUITS`] one idle circuit from the next
    /// rotating slice is evicted or the mint is refused
    /// (ephemeral: the provider reads as closed and its
    /// verdicts are dropped).
    fn ensure_circuit<'a>(
        &self,
        cg: &'a mut BTreeMap<String, CircuitBreaker>,
        provider: &str,
    ) -> Option<&'a mut CircuitBreaker> {
        if cg.contains_key(provider) {
            return cg.get_mut(provider);
        }
        if provider.len() > MAX_HEALTH_KEY_BYTES {
            self.cap_counters
                .circuit_refusals
                .fetch_add(1, Ordering::Relaxed);
            return None;
        }
        if cg.len() >= self.max_circuits && !self.evict_one_circuit(cg) {
            self.cap_counters
                .circuit_refusals
                .fetch_add(1, Ordering::Relaxed);
            return None;
        }
        Some(
            cg.entry(provider.to_string()).or_insert_with(|| {
                CircuitBreaker::new(self.circuit_threshold, self.circuit_cooldown)
            }),
        )
    }

    /// Evict the first cap-evictable entry in the next
    /// rotating slice; true when one was evicted. Caller
    /// holds the entry map lock; the cursor lock is taken
    /// inside (map-before-cursor order, as everywhere).
    fn evict_one_entry(&self, g: &mut BTreeMap<String, Entry>) -> bool {
        let now = Instant::now();
        let mut cursors = self.cap_cursors.lock();
        let keys = cap_scan_keys(g, &mut cursors.entries);
        for key in keys {
            if g.get(&key).is_some_and(|e| entry_cap_evictable(e, now)) {
                g.remove(&key);
                self.cap_counters
                    .entry_evictions
                    .fetch_add(1, Ordering::Relaxed);
                return true;
            }
        }
        false
    }

    /// Circuit twin of [`Self::evict_one_entry`].
    fn evict_one_circuit(&self, cg: &mut BTreeMap<String, CircuitBreaker>) -> bool {
        let mut cursors = self.cap_cursors.lock();
        let keys = cap_scan_keys(cg, &mut cursors.circuits);
        for key in keys {
            if cg.get(&key).is_some_and(circuit_cap_evictable) {
                cg.remove(&key);
                self.cap_counters
                    .circuit_evictions
                    .fetch_add(1, Ordering::Relaxed);
                return true;
            }
        }
        false
    }

    /// Evict idle (cap-evictable) entries until the map is
    /// back at the entry cap or nothing idle remains. The
    /// reload path only: a config reload is not request-path
    /// work, so a full scan in key order is acceptable, and
    /// it is what lets a map pushed over the cap by pinned
    /// RPM entries return to the cap once limits are removed
    /// (the unpinned entries become idle). Pinned excess
    /// itself is left standing and exposed, never evicted.
    fn evict_idle_to_cap(&self, g: &mut BTreeMap<String, Entry>) {
        if g.len() <= self.max_entries {
            return;
        }
        let now = Instant::now();
        let excess = g.len() - self.max_entries;
        let victims: Vec<String> = g
            .iter()
            .filter(|(_, e)| entry_cap_evictable(e, now))
            .take(excess)
            .map(|(k, _)| k.clone())
            .collect();
        for key in victims {
            if g.remove(&key).is_some() {
                self.cap_counters
                    .entry_evictions
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Apply a configured RPM limit to a model. Re-applying the
    /// same limit (every config reload does) preserves the
    /// current window — touching the TOML must not refund the
    /// minute's budget. Changing the limit adjusts it in place,
    /// also preserving the count. A model that had no configured
    /// limit starts a fresh window: its tracker counted
    /// unbounded reserves, which must not become retroactive
    /// usage against the new limit.
    pub fn set_rpm(&self, model: &str, limit: u32, safety_margin_pct: u32) {
        let mut g = self.inner.write();
        self.apply_rpm(&mut g, model, limit, safety_margin_pct);
        // A pinned mint may push the map over the hard cap;
        // idle entries give way before pinned excess stands.
        self.evict_idle_to_cap(&mut g);
    }

    /// Replace the whole configured RPM set with `desired`
    /// (`model -> (limit, safety_margin_pct)`): limits present
    /// keep their windows (see [`Self::set_rpm`]), limits removed
    /// from config stop being enforced immediately instead of
    /// lingering until restart.
    pub fn replace_rate_limits(&self, desired: &HashMap<String, (u32, u32)>) {
        let mut g = self.inner.write();
        for (model, e) in g.iter_mut() {
            if e.rpm_config.is_some() && !desired.contains_key(model) {
                e.rpm.reset_unbounded();
                e.rpm_config = None;
            }
        }
        for (model, &(limit, margin)) in desired {
            self.apply_rpm(&mut g, model, limit, margin);
        }
        // Reload evicts idle: entries whose limit was just
        // removed (and any other idle entries) are evicted
        // back down to the hard cap. If pinned entries alone
        // exceed it, the excess stands and is exposed via
        // `counters().pinned_entries` — config is never
        // silently dropped to satisfy the cap.
        self.evict_idle_to_cap(&mut g);
    }

    /// When the entry for `model` was last used by the request
    /// path (reserve/record/observed), if an entry exists.
    /// Peeks do not count. This is the age pruning measures.
    pub fn last_touched(&self, model: &str) -> Option<Instant> {
        self.inner.read().get(model).map(|e| e.last_touched)
    }

    /// Ask whether the model may serve a request now, and if so, consume one slot.
    /// Checks provider Circuit Breaker first; if OPEN, trips to Cooldown.
    pub fn reserve(&self, model: &str) -> Usability {
        self.reserve_claim(model).0
    }

    /// [`Self::reserve`], also returning the reservation tokens:
    /// the half-open canary claim when this reservation is the
    /// provider's single probe (the caller must carry it into
    /// its outcome record or neutral release — verdicts belong
    /// to canaries of the current outage episode, so a stale
    /// pre-trip attempt recording late cannot steal the
    /// verdict), and the RPM
    /// window generation of the booked slot for refund identity.
    /// Both are `None` for blocked reservations.
    pub fn reserve_claim(&self, model: &str) -> (Usability, Reservation) {
        self.maybe_prune();
        let provider = provider_of(model);
        // The circuits lock is held across the whole reservation (check,
        // canary claim, RPM reserve). The claim used to happen in a second,
        // separate critical section after the RPM reserve, so two threads
        // whose checks landed in the window between them could both see
        // `half_open_probe == false` and both be admitted as "the" single
        // canary. Holding one lock across both steps closes that window;
        // the lock order (circuits before inner) matches every other
        // method, so no cycle is introduced. The canary is claimed only
        // once every blocker is known to admit (wave 81 batch B), so a
        // blocked reservation claims and books nothing.
        let mut cg = self.circuits.write();
        // Hard-cap gate: an ephemeral circuit (cap full of
        // protected breakers, or an over-long provider key)
        // reads as closed — the model is served without
        // breaker state rather than growing the map.
        let mut cb = self.ensure_circuit(&mut cg, provider);
        let circuit = cb.as_deref_mut().and_then(circuit_blocker);
        let half_open = matches!(&cb, Some(cb) if cb.state == CircuitState::HalfOpen);
        // Provider-scope quota cooldown (wave 89 batch B):
        // a sibling's dead allowance blocks this candidate
        // before any entry mint or RPM booking, exactly like
        // an open circuit.
        let pg = self.provider_cooldowns.read();
        let provider_block = provider_cooldown_blocker(&pg, provider, Instant::now());
        drop(pg);
        let provider_gate = [circuit, provider_block].into_iter().flatten().max();
        let mut g = self.inner.write();
        if provider_gate.is_some() {
            // Blocked by the circuit/provider cooldown: still
            // report the max reopen across cooldown/RPM, but
            // mint no entry for a model already refused.
            let (cooldown, rpm) = g
                .get(model)
                .map_or((None, None), |e| entry_blockers(e, Instant::now(), true));
            let usability =
                blocked_usability(provider_gate, cooldown, rpm).expect("provider gate blocks");
            return (usability, Reservation::default());
        }
        let Some(e) = self.ensure_entry(&mut g, model) else {
            // Ephemeral entry (hard cap / over-long key):
            // Ready subject to the circuit check above — no
            // cooldown, RPM, or in-flight state exists for
            // this model, and none is minted. A half-open
            // canary claim still stands: the verdict lands
            // on the circuit via `record`, which drops only
            // the per-model half. No RPM slot was booked, so
            // no generation is issued and a refund is a no-op.
            let claim = half_open.then(|| {
                let cb = cb.as_mut().expect("half_open implies a circuit");
                let seq = self.next_probe_claim.fetch_add(1, Ordering::SeqCst);
                let token = ((cb.probe_episode & 0xffff_ffff) << 32) | (seq & 0xffff_ffff);
                cb.claim_probe(token);
                token
            });
            if claim.is_some() {
                // Canary claimed: siblings just closed
                // (wave 95 batch B transition bump, after
                // the claim landed).
                self.bump_generation();
            }
            return (
                Usability::Ready,
                Reservation {
                    claim,
                    rpm_generation: None,
                    in_flight_owned: false,
                },
            );
        };
        let now = Instant::now();
        e.last_touched = now;
        let (cooldown, rpm) = entry_blockers(e, now, true);
        if let Some(usability) = blocked_usability(None, cooldown, rpm) {
            return (usability, Reservation::default());
        }
        e.cooldown_until = e.cooldown_until.filter(|t| *t > now);
        e.observed_cooldown_until = e.observed_cooldown_until.filter(|t| *t > now);
        // Every gate admits: claim the canary (fresh claim,
        // or stealing an expired lease whose owner never
        // recorded — single-canary semantics hold under the
        // same lock as the check above, and the token
        // carries the outage episode, so the stolen owner's
        // verdict still counts for this outage), then book
        // the RPM slot. The peek above proved the window
        // admits under this lock, so the reserve is Ready.
        let mut claim = None;
        if half_open {
            let cb = cb.as_mut().expect("half_open implies a circuit");
            let seq = self.next_probe_claim.fetch_add(1, Ordering::SeqCst);
            let token = ((cb.probe_episode & 0xffff_ffff) << 32) | (seq & 0xffff_ffff);
            cb.claim_probe(token);
            claim = Some(token);
        }
        let (usability, rpm_generation) = e.rpm.reserve();
        // Transition bump (wave 95 batch B): this booking
        // filled the RPM window (the peek above proved it
        // open) and/or claimed the canary — readiness for
        // the next poll just changed, so a TTL-cached
        // assignment payload must not keep answering
        // ready. Ordinary bookings inside an open window
        // do not bump.
        let filled = matches!(usability, Usability::Ready)
            && matches!(e.rpm.peek(), Usability::RateLimited(_));
        if matches!(usability, Usability::Ready) {
            e.in_flight = e.in_flight.saturating_add(1);
            if filled || claim.is_some() {
                self.bump_generation();
            }
        } else if half_open {
            // Defensive: the window filled between peek and
            // reserve cannot happen under the lock, but a
            // refused reservation must never strand the probe.
            if let Some(cb) = &mut cb {
                cb.release_probe_claim();
            }
            claim = None;
        }
        (
            usability,
            Reservation {
                claim,
                rpm_generation,
                in_flight_owned: matches!(usability, Usability::Ready),
            },
        )
    }

    /// Non-consuming usability read (for `Retry-After` reporting).
    pub fn peek(&self, model: &str) -> Usability {
        let provider = provider_of(model);
        // Lock order circuits before inner, as everywhere;
        // holding both gives one consistent max-of-blockers
        // verdict instead of three first-blocker reads.
        let mut cg = self.circuits.write();
        let circuit = cg.get_mut(provider).and_then(circuit_blocker);
        let pg = self.provider_cooldowns.read();
        let provider_block = provider_cooldown_blocker(&pg, provider, Instant::now());
        drop(pg);
        let provider_gate = [circuit, provider_block].into_iter().flatten().max();
        let g = self.inner.read();
        let (cooldown, rpm) = g
            .get(model)
            .map_or((None, None), |e| entry_blockers(e, Instant::now(), true));
        blocked_usability(provider_gate, cooldown, rpm).unwrap_or(Usability::Ready)
    }

    /// Cooldown-only non-consuming read (wave 90 batch B):
    /// circuit / provider-scope / model cooldown blockers,
    /// with the RPM window deliberately excluded. The
    /// count_tokens walk skips a candidate health knows is
    /// dead, but an RPM-full window alone does not skip
    /// (owner call: a count books no RPM slot, and the
    /// window is pacing, not a dead route) — `peek` cannot
    /// separate the two when the RPM reopen is the maximum
    /// blocker, so this read never consults it. Returns
    /// the reopen instant when cooldown-blocked.
    pub fn peek_cooldown(&self, model: &str) -> Option<Instant> {
        let provider = provider_of(model);
        let mut cg = self.circuits.write();
        let circuit = cg.get_mut(provider).and_then(circuit_blocker);
        let pg = self.provider_cooldowns.read();
        let provider_block = provider_cooldown_blocker(&pg, provider, Instant::now());
        drop(pg);
        let provider_gate = [circuit, provider_block].into_iter().flatten().max();
        let g = self.inner.read();
        let (cooldown, _rpm) = g
            .get(model)
            .map_or((None, None), |e| entry_blockers(e, Instant::now(), false));
        [provider_gate, cooldown].into_iter().flatten().max()
    }

    /// Readiness evidence for one model, without consuming a
    /// slot and without minting an entry for a model this process
    /// has never seen: current usability, how long ago a success
    /// was last observed (if ever, by this process), the last
    /// error with its age, and how long until a cooling /
    /// rate-limited model reopens. This is observation only — it
    /// never probes the upstream, so a `Ready` usability with no
    /// last success means "not known to be down", not "proven".
    pub fn evidence(&self, model: &str) -> ReadinessEvidence {
        self.evidence_many(&[model])
            .into_iter()
            .next()
            .expect("one model, one evidence")
    }

    /// Batched [`Self::evidence`] (wave 93 batch B): one
    /// circuits write lock, one provider-cooldown read,
    /// and one inner read judge every model, with each
    /// provider's gate computed once. Assignment
    /// snapshots every advertised model per poll; the
    /// per-member `evidence` call took the circuits
    /// *write* lock once per member, serializing the
    /// whole snapshot scan against every health writer
    /// and multiplying lock traffic by the catalog size.
    /// Same verdicts, same lock order (circuits before
    /// inner, as in `peek`), one consistent `now` for
    /// the batch — a verdict recorded mid-batch cannot
    /// tear one member's evidence from its sibling's.
    /// Duplicate ids answer per occurrence.
    pub fn evidence_many(&self, models: &[&str]) -> Vec<ReadinessEvidence> {
        // One lock set for the whole batch (wave 88 batch
        // C discipline, extended): usability and
        // last-success/last-error come from the same
        // locked instant, never two reads a recorded
        // verdict could tear apart.
        let mut cg = self.circuits.write();
        let now = Instant::now();
        // Provider-scope cooldown is readiness evidence too
        // (wave 89 batch B): assignment must report a sibling
        // cooling, not ready, while the allowance is dead.
        let pg = self.provider_cooldowns.read();
        let g = self.inner.read();
        let mut provider_gates: HashMap<&str, Option<Instant>> = HashMap::new();
        models
            .iter()
            .map(|model| {
                let provider = provider_of(model);
                let provider_gate = *provider_gates.entry(provider).or_insert_with(|| {
                    let circuit = cg.get_mut(provider).and_then(circuit_blocker);
                    let provider_block = provider_cooldown_blocker(&pg, provider, now);
                    [circuit, provider_block].into_iter().flatten().max()
                });
                let entry = g.get(*model);
                let (cooldown, rpm) = entry.map_or((None, None), |e| entry_blockers(e, now, true));
                let usability =
                    blocked_usability(provider_gate, cooldown, rpm).unwrap_or(Usability::Ready);
                let cooldown_remaining = match usability {
                    Usability::Ready => None,
                    Usability::Cooldown(until) | Usability::RateLimited(until) => {
                        Some(until.saturating_duration_since(now))
                    }
                };
                ReadinessEvidence {
                    usability,
                    last_success_age: entry
                        .and_then(|e| e.last_success_at)
                        .map(|at| now.saturating_duration_since(at)),
                    last_error: entry
                        .and_then(|e| e.last_error.as_ref())
                        .map(|err| (err.status, now.saturating_duration_since(err.at))),
                    cooldown_remaining,
                }
            })
            .collect()
    }

    /// Give back the RPM slot booked under `generation` by
    /// `reserve_claim` for an attempt that never reached an
    /// upstream (local refusal, deadline/budget stop before
    /// contact, cancellation before dispatch), and release the
    /// attempt's `in_flight` count. The generation must still be
    /// the current window's — a stale refund after rollover does
    /// not decrement the new window's RPM count. No
    /// cooldown/breaker state moves: the attempt produced no
    /// upstream evidence. Unknown models are a no-op — a refund
    /// must not mint a health entry. Extra sends booked by
    /// `charge_additional` refund via
    /// [`Self::refund_additional`], NOT here.
    pub fn refund_reservation(&self, model: &str, generation: u64) {
        self.refund_reservation_owned(model, generation, true);
    }

    /// [`Self::refund_reservation`] carrying the
    /// reservation's in-flight ownership: an ephemeral
    /// reservation refunds its (unbooked) slot without
    /// decrementing an entry it never incremented.
    pub fn refund_reservation_owned(&self, model: &str, generation: u64, in_flight_owned: bool) {
        let mut g = self.inner.write();
        let mut reopened = false;
        if let Some(e) = g.get_mut(model) {
            let was_full = matches!(e.rpm.peek(), Usability::RateLimited(_));
            e.rpm.refund(generation);
            reopened = was_full && matches!(e.rpm.peek(), Usability::Ready);
            if in_flight_owned {
                e.in_flight = e.in_flight.saturating_sub(1);
            }
        }
        drop(g);
        if reopened {
            // Window reopened (wave 95 batch B).
            self.bump_generation();
        }
    }

    /// Give back only the RPM slot booked under `generation` by
    /// `charge_additional`, for an extra send inside an admitted
    /// attempt that never dispatched. `charge_additional` does
    /// not increment `in_flight` (the attempt is already
    /// counted), so this refund must not decrement it — refunding
    /// through `refund_reservation` stripped the still-running
    /// attempt of its prune protection. Unknown models are a
    /// no-op, as with `refund_reservation`.
    pub fn refund_additional(&self, model: &str, generation: u64) {
        let mut g = self.inner.write();
        let mut reopened = false;
        if let Some(e) = g.get_mut(model) {
            let was_full = matches!(e.rpm.peek(), Usability::RateLimited(_));
            e.rpm.refund(generation);
            reopened = was_full && matches!(e.rpm.peek(), Usability::Ready);
        }
        drop(g);
        if reopened {
            self.bump_generation();
        }
    }

    /// Book one *additional* RPM slot for an extra upstream send
    /// inside an already-admitted attempt (same-candidate retry,
    /// multi-key rotation): every actual send is charged, not
    /// just the first. Cooldown/breaker are not re-checked — the
    /// attempt was admitted and its verdict is not yet recorded.
    /// `Ok(generation)` = charged (carry the generation into
    /// [`Self::refund_additional`] if the send never
    /// dispatches); `Err(reopen)` =
    /// window full, the extra send must not happen.
    pub fn charge_additional(&self, model: &str) -> Result<u64, Instant> {
        self.maybe_prune();
        let mut g = self.inner.write();
        let Some(e) = self.ensure_entry(&mut g, model) else {
            // Ephemeral entry: no RPM config can exist for
            // this model (a configured limit pins an entry),
            // so the extra send is unbounded. Generation 0
            // is never a live window's token with a nonzero
            // count (the first booking re-anchors and bumps
            // it), so refunding it is a no-op even if an
            // entry is minted later.
            return Ok(0);
        };
        e.last_touched = Instant::now();
        match e.rpm.reserve() {
            (Usability::Ready, Some(generation)) => {
                if matches!(e.rpm.peek(), Usability::RateLimited(_)) {
                    // This charge filled the window
                    // (wave 95 batch B transition bump).
                    self.bump_generation();
                }
                Ok(generation)
            }
            (Usability::RateLimited(t), _) | (Usability::Cooldown(t), _) => Err(t),
            // Ready without a generation cannot happen (reserve
            // always tokens a booking); refuse rather than book
            // an unrefundable, unidentifiable slot.
            (Usability::Ready, None) => Err(Instant::now()),
        }
    }

    /// Re-admit an extra send inside an already-admitted
    /// attempt (same-candidate retry, multi-key rotation) and
    /// book its RPM slot, atomically with the half-open canary
    /// gate. The old path peeked (non-claiming) and then
    /// charged, so when the breaker half-opened during a retry
    /// delay the extra send went out as an unclaimed second
    /// probe racing the real canary — and key rotation did not
    /// re-check the gate at all.
    ///
    /// * `claim` is the attempt's existing canary token:
    ///   only the *live owner* (the token still holds the
    ///   probe) is exempt from the gate (the probe must be
    ///   allowed to finish judging the provider); only the
    ///   RPM slot is booked for it. A stolen same-episode
    ///   token is refused while a fresher probe is live or
    ///   after a re-open, and a stale-episode token counts
    ///   as no claim at all (wave 83 batch B: any token used
    ///   to skip every gate, so a superseded canary retried
    ///   straight past the fresher probe / re-opened
    ///   breaker). A refused send books no RPM slot.
    /// * Without a live claim, an Open breaker, a HalfOpen breaker
    ///   with a live probe, a model cooldown, or a full RPM
    ///   window refuses the send: `Err(reopen)` and nothing is
    ///   booked or claimed. HalfOpen with no live probe claims
    ///   the canary for this attempt — the returned token must
    ///   be carried into the send and its verdict (or released
    ///   neutrally if the send never dispatches / the verdict
    ///   is recorded tokenless by another layer).
    ///
    /// `charge_rpm` books the extra send's RPM slot; it is
    /// false when no send has contacted yet (rotation past an
    /// unusable secret), where the reserve's slot already covers
    /// the first contacted send but the gate must still be
    /// honoured. `Ok((claim_to_carry, generation))`: carry the
    /// claim, and refund the generation (when booked) via
    /// [`Self::refund_additional`] if the send never dispatches.
    /// Lock order (circuits before inner) matches
    /// `reserve_claim`, and at most one RPM slot is booked, so
    /// there is no double-charge.
    pub fn charge_retry(
        &self,
        model: &str,
        claim: Option<u64>,
        charge_rpm: bool,
    ) -> Result<(Option<u64>, Option<u64>), Instant> {
        self.maybe_prune();
        let provider = provider_of(model);
        let mut cg = self.circuits.write();
        // Ephemeral circuit reads as closed (see
        // `reserve_claim`): no gate, no canary to claim.
        let mut cb = self.ensure_circuit(&mut cg, provider);
        // Only the live probe owner is exempt from the
        // circuit/cooldown gate (wave 83 batch B). A stolen
        // same-episode token, a stale-episode token, and a
        // token no circuit here issued all re-enter the
        // gate as no claim: refused while a fresher probe
        // is live or the breaker re-opened, re-claiming the
        // canary when HalfOpen stands unclaimed, ordinary
        // when Closed. The returned claim is then the live
        // token, the fresh token, or `None` — never the
        // superseded one.
        let live_owner = cb.as_deref_mut().is_some_and(|cb| {
            cb.current_state();
            cb.owns_probe(claim)
        });
        let circuit = if live_owner {
            None
        } else {
            cb.as_deref_mut().and_then(circuit_blocker)
        };
        let half_open =
            !live_owner && matches!(&cb, Some(cb) if cb.state == CircuitState::HalfOpen);
        // Provider-scope quota cooldown refuses the extra
        // send too (wave 89 batch B), live canary owner
        // included: the allowance is dead whoever probes it,
        // and the previous contacted verdict stands. (The
        // model cooldown stays exempt for the live owner.)
        let pg = self.provider_cooldowns.read();
        let provider_block = provider_cooldown_blocker(&pg, provider, Instant::now());
        drop(pg);
        let provider_gate = [circuit, provider_block].into_iter().flatten().max();
        let mut g = self.inner.write();
        if provider_gate.is_some() {
            // Report the max reopen; mint no entry and claim
            // nothing for a send the gate already refuses.
            let (cooldown, rpm) = g.get(model).map_or((None, None), |e| {
                entry_blockers(e, Instant::now(), charge_rpm)
            });
            let cooldown = if live_owner { None } else { cooldown };
            let reopen = match blocked_usability(provider_gate, cooldown, rpm) {
                Some(Usability::Cooldown(t) | Usability::RateLimited(t)) => t,
                _ => Instant::now(),
            };
            return Err(reopen);
        }
        // Ephemeral entry: no cooldown to honour and no RPM
        // config to charge (a configured limit pins an
        // entry), so the send proceeds; generation 0 keeps
        // the refund shape and refunds as a no-op (see
        // `charge_additional`).
        let mut e = self.ensure_entry(&mut g, model);
        if let Some(e) = &mut e {
            e.last_touched = Instant::now();
            let (cooldown, rpm) = entry_blockers(e, Instant::now(), charge_rpm);
            let cooldown = if live_owner { None } else { cooldown };
            if let Some(Usability::Cooldown(t) | Usability::RateLimited(t)) =
                blocked_usability(None, cooldown, rpm)
            {
                return Err(t);
            }
        }
        let mut filled = false;
        let generation = if charge_rpm {
            match e.map(|e| {
                let booked = e.rpm.reserve();
                filled = matches!(booked.0, Usability::Ready)
                    && matches!(e.rpm.peek(), Usability::RateLimited(_));
                booked
            }) {
                None => Some(0),
                Some((Usability::Ready, Some(generation))) => Some(generation),
                Some((Usability::RateLimited(t), _)) | Some((Usability::Cooldown(t), _)) => {
                    return Err(t)
                }
                // Ready without a generation cannot happen; refuse
                // rather than book an unrefundable slot (as in
                // `charge_additional`).
                Some((Usability::Ready, None)) => return Err(Instant::now()),
            }
        } else {
            // No charge due: the reserve's slot already covers
            // this send and is counted in the window, so the
            // window is not re-checked — only the gate/cooldown
            // checks above apply.
            None
        };
        // Booked: only now claim the canary, so a refused send
        // never strands the probe.
        let claimed_canary = half_open;
        let claim = if half_open {
            let cb = cb.as_mut().expect("half_open implies a circuit");
            let seq = self.next_probe_claim.fetch_add(1, Ordering::SeqCst);
            let token = ((cb.probe_episode & 0xffff_ffff) << 32) | (seq & 0xffff_ffff);
            cb.claim_probe(token);
            Some(token)
        } else if live_owner {
            claim
        } else {
            None
        };
        if filled || claimed_canary {
            // Window filled and/or canary claimed
            // (wave 95 batch B transition bump, after
            // both mutations landed).
            self.bump_generation();
        }
        Ok((claim, generation))
    }

    /// Release one attempt's `in_flight` count without booking
    /// a verdict: the attempt ended neutrally (client
    /// disconnected mid-stream, route cancelled after dispatch)
    /// so no outcome record will decrement it. Without this the
    /// count leaked and the entry kept prune protection
    /// forever. Unknown models are a no-op — a release must not
    /// mint a health entry. Callers must call this exactly once
    /// per admitted attempt that records no outcome; outcome
    /// records and `refund_reservation` already decrement.
    pub fn release_in_flight(&self, model: &str) {
        self.release_in_flight_owned(model, true);
    }

    /// [`Self::release_in_flight`] carrying the
    /// reservation's in-flight ownership (wave 83 batch
    /// B): `false` (ephemeral reservation) releases
    /// nothing, however the entry looks now.
    pub fn release_in_flight_owned(&self, model: &str, in_flight_owned: bool) {
        if !in_flight_owned {
            return;
        }
        let mut g = self.inner.write();
        if let Some(e) = g.get_mut(model) {
            e.in_flight = e.in_flight.saturating_sub(1);
        }
    }

    /// Record the outcome of an attempted candidate.
    pub fn record(&self, model: &str, outcome: Outcome) {
        self.record_since(model, outcome, None);
    }

    /// Record an outcome for an attempt that started at `started`
    /// (its reservation instant). Concurrent attempts record
    /// last-writer-wins against state that may be newer than the
    /// attempt itself, so with a start stamp:
    ///
    /// * a success clears only a cooldown/error recorded before
    ///   the attempt started — a concurrent 429/401 verdict
    ///   recorded mid-flight stands;
    /// * a success/liveness does not close a breaker that tripped
    ///   after the attempt started;
    /// * a 5xx/timeout from an attempt that started before the
    ///   breaker tripped does not extend the trip.
    ///
    /// Tokenless records never move a HalfOpen breaker (see
    /// [`Self::record_since_claim`]).
    ///
    /// Cooldown writes are additionally max(existing, new) with or
    /// without a stamp, so a short transient never shrinks a
    /// longer quota/auth cooldown. `None` keeps the unconditional
    /// behaviour for callers with no attempt start (tests, manual
    /// records).
    pub fn record_since(&self, model: &str, outcome: Outcome, started: Option<Instant>) {
        self.record_since_claim(model, outcome, started, None);
    }

    /// [`Self::record_since`] carrying the canary claim token
    /// from `reserve_claim`. While the breaker is HalfOpen, only
    /// a canary of the current outage episode moves it: the live
    /// claim owner, or an earlier canary whose lease was stolen
    /// (its stream outlived the lease — a success is a success,
    /// and discarding it capped throughput at one probe per
    /// lease for the whole outage). Success/liveness from any
    /// episode canary closes the breaker, even if a sibling
    /// canary's failure re-opened it meanwhile: the verdict that
    /// *completes* last is the fresher evidence. A failure from
    /// a stolen owner is deferred while a fresher probe is live
    /// (that probe's verdict decides — no double-count, no
    /// claim theft), re-opens when no live probe remains, and
    /// never extends an already re-opened trip. Once a canary
    /// verdict closes the breaker the episode ends (`close`
    /// bumps it): a sibling canary finishing afterwards carries
    /// a stale claim and must not move the Closed breaker in
    /// either direction. Any other record — a stale pre-trip
    /// attempt, a tokenless manual record — leaves the HalfOpen
    /// breaker and the claim exactly as they are. The per-model
    /// cooldown/error entry
    /// is still updated: that verdict is about the model,
    /// whoever recorded it.
    pub fn record_since_claim(
        &self,
        model: &str,
        outcome: Outcome,
        started: Option<Instant>,
        claim: Option<u64>,
    ) {
        self.record_since_claim_owned(model, outcome, started, claim, true);
    }

    /// [`Self::record_since_claim`] carrying the
    /// reservation's in-flight ownership (wave 83 batch
    /// B): the verdict (cooldown, breaker, error) lands
    /// either way, but the `in_flight` decrement happens
    /// only when this attempt incremented the entry. An
    /// ephemeral attempt recording after a sibling minted
    /// the entry must not eat the sibling's count.
    pub fn record_since_claim_owned(
        &self,
        model: &str,
        outcome: Outcome,
        started: Option<Instant>,
        claim: Option<u64>,
        in_flight_owned: bool,
    ) {
        self.maybe_prune();
        let provider = provider_of(model);
        // Wave 98 batch B: a routine success on an
        // already-ready member must not bump the readiness
        // generation (ordinary traffic defeated the
        // assignment/models payload TTL). Only a success
        // that transitions readiness bumps: closing /
        // clearing the breaker here, or first success /
        // clearing cooldown/error on the entry below.
        // Every non-success outcome still bumps.
        let mut circuit_transition = false;
        {
            let mut cg = self.circuits.write();
            // Ephemeral circuit (hard cap / over-long key):
            // the breaker verdict is dropped with the mint.
            // The per-model half below still applies when an
            // entry exists or can be minted.
            if let Some(cb) = self.ensure_circuit(&mut cg, provider) {
                // True when this attempt predates the current trip:
                // its verdict is about the provider as it was, and
                // must not move the breaker either way.
                let stale_vs_trip = match (started, cb.tripped_at) {
                    (Some(s), Some(t)) => s < t,
                    _ => false,
                };
                let owns_probe = cb.owns_probe(claim);
                let episode_claim = cb.claim_is_episode(claim);
                // A claim token from an episode that already ended
                // (a sibling canary closed the breaker, or a manual
                // trip/reset superseded it): this attempt was admitted
                // as a probe of an outage that is over, so its verdict
                // must not move the breaker at all — falling through
                // to the ordinary paths would let its late success
                // zero post-close failures or its late failure count
                // toward a fresh trip. Ordinary attempts carry no
                // claim and are unaffected.
                let stale_claim = claim.is_some() && !episode_claim;
                let failure = matches!(&outcome, Outcome::TimedOut)
                    || matches!(&outcome, Outcome::Fallback(f) if f.status >= 500);
                if matches!(&outcome, Outcome::Success) {
                    // Will this success actually move the
                    // breaker (mirrors the branch ladder
                    // below, raw state included), and is
                    // there anything to move?
                    let pre_state = cb.state;
                    let applies = !stale_claim
                        && (episode_claim
                            || (pre_state != CircuitState::HalfOpen
                                && !(stale_vs_trip && pre_state == CircuitState::Open)));
                    circuit_transition = applies
                        && (pre_state != CircuitState::Closed
                            || cb.consecutive_failures > 0
                            || cb.half_open_probe
                            || cb.tripped_until.is_some());
                }
                if stale_claim {
                    cb.last_touched = Instant::now();
                } else if failure {
                    if owns_probe {
                        // The live canary's verdict: re-open.
                        cb.record_failure(true);
                    } else if episode_claim {
                        // A stolen canary's failure. While a fresher
                        // probe is live its verdict decides, so this
                        // one defers; once re-opened it must not
                        // extend the trip or double-count. With no
                        // live probe (stealer released neutrally, or
                        // its lease also expired) this failure is
                        // the only verdict there is: re-open. If a
                        // sibling success already closed the breaker,
                        // it counts as an ordinary failure.
                        match cb.state {
                            CircuitState::HalfOpen if !cb.probe_active(Instant::now()) => {
                                cb.record_failure(true);
                            }
                            CircuitState::Closed => cb.record_failure(true),
                            _ => cb.last_touched = Instant::now(),
                        }
                    } else if cb.state == CircuitState::HalfOpen {
                        // Non-canary record: no verdict on the probe.
                    } else if stale_vs_trip && cb.state == CircuitState::Open {
                        // Stale pre-trip failure: must not extend the trip.
                    } else {
                        cb.record_failure(true);
                    }
                } else if episode_claim {
                    // Success, or liveness (429/401/403/client error —
                    // the provider answered), from any canary of this
                    // outage, stolen or not, HalfOpen or re-opened by
                    // a sibling: the provider just served/answered a
                    // request that completed now. Close.
                    if matches!(&outcome, Outcome::Success) {
                        cb.record_success(None);
                    } else {
                        cb.close();
                    }
                } else if cb.state == CircuitState::HalfOpen {
                    // Non-canary record: must not close the breaker
                    // or release the canary's claim.
                } else if stale_vs_trip && cb.state == CircuitState::Open {
                    // Stale pre-trip success/liveness must not close
                    // a breaker tripped after the attempt started.
                } else if matches!(&outcome, Outcome::Success) {
                    cb.record_success(None);
                } else {
                    // Liveness while Open does not zero the count
                    // (see `record_liveness`); while Closed it
                    // breaks a run of consecutive failures.
                    cb.record_liveness();
                }
            }
        }

        // Provider-scope quota verdict (wave 89 batch B):
        // cool the whole provider account beside the
        // circuits, max(existing, now + capped cooldown) —
        // a shorter later verdict never shrinks a longer
        // dead-allowance window, and a success (handled
        // below, model entry only) never erases it. Bounded
        // by the circuit cap: at the cap, expired entries
        // give way first; a still-full map refuses the new
        // provider (the driver's same-walk quota-dead set
        // still skips its siblings this request).
        if let Outcome::Fallback(f) = &outcome {
            if f.scope == CooldownScope::Provider {
                let (transient, max_cooldown) = self.cooldown_bounds.get();
                let cooldown = capped(f.cooldown.unwrap_or(transient), max_cooldown);
                let now = Instant::now();
                let until = instant_plus(now, cooldown);
                let mut pg = self.provider_cooldowns.write();
                if let Some(existing) = pg.get_mut(provider) {
                    if existing.until < until {
                        existing.until = until;
                    }
                    existing.last_touched = now;
                } else if provider.len() <= MAX_HEALTH_KEY_BYTES {
                    if pg.len() >= self.max_circuits {
                        pg.retain(|_, c| c.until > now);
                    }
                    if pg.len() < self.max_circuits {
                        pg.insert(
                            provider.to_string(),
                            ProviderCooldown {
                                until,
                                last_touched: now,
                            },
                        );
                    }
                }
            }
        }

        let mut g = self.inner.write();
        let Some(e) = self.ensure_entry(&mut g, model) else {
            // Ephemeral entry: the per-model verdict
            // (cooldown, backoff, error, in-flight release)
            // is dropped, but the circuit verdict above
            // already landed — a flooded model name cannot
            // shield its provider from the breaker. A
            // routine success that moved neither still
            // does not bump (wave 98 batch B).
            if !matches!(&outcome, Outcome::Success) || circuit_transition {
                self.bump_generation();
            }
            return;
        };
        let now = Instant::now();
        e.last_touched = now;
        if in_flight_owned {
            e.in_flight = e.in_flight.saturating_sub(1);
        }
        // True when a fresher error was recorded after this
        // attempt started: this record's error/backoff verdict
        // is stale against it and must neither overwrite the
        // error nor lower the backoff level below the fresher
        // one (the success path already guarded its clearing
        // this way; the fallback path overwrote both
        // unconditionally).
        let fresher_error = match (started, e.last_error.as_ref()) {
            (Some(s), Some(err)) => err.at > s,
            _ => false,
        };
        let mut entry_transition = false;
        let is_success = matches!(&outcome, Outcome::Success);
        match outcome {
            Outcome::Success => {
                let cooldown_predates = match (started, e.cooldown_recorded_at) {
                    (Some(s), Some(at)) => at <= s,
                    _ => true,
                };
                let error_predates = match (started, e.last_error.as_ref()) {
                    (Some(s), Some(err)) => err.at <= s,
                    _ => true,
                };
                // First success (basis never_observed ->
                // observed_success), actually clearing a
                // cooldown, or clearing error/backoff. A
                // success that clears nothing because a
                // fresher verdict stands (predates = false)
                // is not a transition either. Refreshing
                // `last_success_at` alone is not: the
                // payload TTL bounds the age's staleness.
                entry_transition = e.last_success_at.is_none()
                    || (cooldown_predates && e.cooldown_until.is_some())
                    || (error_predates && (e.last_error.is_some() || e.backoff_level > 0));
                e.last_success_at = Some(now);
                if cooldown_predates {
                    e.cooldown_until = None;
                    e.cooldown_recorded_at = None;
                }
                if error_predates {
                    e.backoff_level = 0;
                    e.last_error = None;
                }
            }
            Outcome::Fallback(f) => {
                let (transient, max_cooldown) = self.cooldown_bounds.get();
                let cooldown = f.cooldown.unwrap_or(transient);
                extend_cooldown(e, instant_plus(now, capped(cooldown, max_cooldown)), now);
                if let Some(level) = f.backoff_level {
                    e.backoff_level = if fresher_error {
                        e.backoff_level.max(level)
                    } else {
                        level
                    };
                }
                if !fresher_error {
                    e.last_error = Some(LastError {
                        status: f.status,
                        at: now,
                        provider_fault: true,
                    });
                }
            }
            // Client error and context overflow alike: the
            // provider is not at fault (the request was bad, or
            // too big for this candidate's window), so no
            // cooldown and no backoff change — the candidate
            // stays in rotation for requests it can serve.
            Outcome::ClientError { status } | Outcome::ContextOverflow { status } => {
                if !fresher_error {
                    e.last_error = Some(LastError {
                        status,
                        at: now,
                        provider_fault: false,
                    });
                }
            }
            // Fail over without cooling: record the error for
            // observability, leave cooldown and backoff untouched
            // so the candidate's healthy keys stay in rotation.
            Outcome::FailoverNoCooldown { status } => {
                if !fresher_error {
                    e.last_error = Some(LastError {
                        status,
                        at: now,
                        provider_fault: true,
                    });
                }
            }
            Outcome::TimedOut => {
                let (transient, max_cooldown) = self.cooldown_bounds.get();
                // Wave 96 batch A (live daily-free hang):
                // the cooldown floors at how long the
                // attempt actually hung. A 60s connect
                // timeout cooling only the 30s transient
                // reopened before the discovering walk
                // finished, so the next request re-hung on
                // the same head. Capped by the operator
                // max like every cooldown.
                let hung = started.map_or(Duration::ZERO, |s| now.saturating_duration_since(s));
                let cooldown = capped(transient.max(hung), max_cooldown);
                extend_cooldown(e, instant_plus(now, cooldown), now);
                if !fresher_error {
                    e.last_error = Some(LastError {
                        status: 504,
                        at: now,
                        provider_fault: true,
                    });
                }
            }
        }
        drop(g);
        if !is_success || circuit_transition || entry_transition {
            self.bump_generation();
        }
    }

    /// Neutral verdict for a half-open canary that will never record
    /// an outcome — its client disconnected mid-stream, so the
    /// attempt says nothing about provider health. Releases the
    /// probe claim so the next request becomes the canary, without
    /// closing the breaker (no success was observed) or re-opening
    /// it (no failure was observed either). Only the claim's
    /// owner (the token from `reserve_claim`) can release it: a
    /// non-canary attempt abandoning late must not free another
    /// request's probe. The lease in `reserve_claim` remains the
    /// backstop for paths that cannot call this (a cancelled
    /// `route()` future runs no cleanup).
    pub fn release_probe_claim(&self, model: &str, claim: Option<u64>) {
        let provider = provider_of(model);
        let mut cg = self.circuits.write();
        let mut released = false;
        if let Some(cb) = cg.get_mut(provider) {
            if cb.current_state() == CircuitState::HalfOpen && cb.owns_probe(claim) {
                cb.release_probe_claim();
                released = true;
            }
        }
        drop(cg);
        if released {
            // The canary slot reopened for every sibling
            // (wave 95 batch B transition bump).
            self.bump_generation();
        }
    }

    /// Tokenless release: without the claim token ownership
    /// cannot be proven, so this is a no-op kept for callers
    /// that never held a claim. Owners use
    /// [`Self::release_probe_claim`].
    pub fn release_probe(&self, _model: &str) {}

    /// Record the latest provider-reported rate limit for a
    /// `provider/model`, replacing any previous observation. Surfaced in
    /// [`HealthState::snapshot`] (and therefore `GET /api/health`) until a
    /// newer observation replaces it.
    pub fn record_observed_limit(&self, model: &str, limit: ObservedLimit) {
        self.maybe_prune();
        let mut g = self.inner.write();
        // Ephemeral entry: the observation is dropped
        // rather than minting past the hard cap.
        if let Some(e) = self.ensure_entry(&mut g, model) {
            e.last_touched = Instant::now();
            e.observed_limit = Some(limit);
        }
    }

    /// The latest observed limit for a model, unless its stated
    /// window has already reset (see
    /// [`ObservedLimit::is_expired`]): an expired observation is
    /// history, not current state.
    pub fn observed_limit(&self, model: &str) -> Option<ObservedLimit> {
        self.inner
            .read()
            .get(model)?
            .observed_limit
            .clone()
            .filter(|o| !o.is_expired(now_unix_ms()))
    }

    /// Cool a model down until `now + duration` without touching its error
    /// or backoff state. Used for proactive pacing: the upstream said its
    /// window is exhausted and named the reset, so waiting is information,
    /// not failure. A shorter existing cooldown is extended, never shrunk.
    /// Recorded on the *observed* cooldown slot, so a later
    /// `Outcome::Success` — which clears failure cooldowns — does not
    /// erase the pacing window.
    pub fn apply_observed_cooldown(&self, model: &str, duration: Duration) {
        // The operator max (`limits.cooldown.max_ms`,
        // "never longer") bounds observed pacing too
        // (wave 80 audit): the fixed observed ceiling
        // alone let a hint exceed a smaller operator max.
        let (_, max_cooldown) = self.cooldown_bounds.get();
        let duration = capped(duration, max_cooldown);
        if duration.is_zero() {
            return;
        }
        self.maybe_prune();
        let until = instant_plus(Instant::now(), duration);
        let mut g = self.inner.write();
        // Ephemeral entry: pacing is dropped (the model
        // simply is not paced) rather than minting past
        // the hard cap.
        let mut extended = false;
        if let Some(e) = self.ensure_entry(&mut g, model) {
            e.last_touched = Instant::now();
            if e.observed_cooldown_until.is_none_or(|t| t < until) {
                e.observed_cooldown_until = Some(until);
                extended = true;
            }
        }
        drop(g);
        // Transition-only bump (wave 98 batch B): a
        // re-applied pacing window that extends nothing
        // must not invalidate the payload TTL.
        if extended {
            self.bump_generation();
        }
    }

    /// Record provider latency in milliseconds.
    pub fn record_provider_latency(&self, provider: &str, latency_ms: u64) {
        self.maybe_prune();
        let mut cg = self.circuits.write();
        // Ephemeral circuit: the sample is dropped.
        if let Some(cb) = self.ensure_circuit(&mut cg, provider) {
            cb.last_latency_ms = Some(latency_ms);
            cb.last_touched = Instant::now();
        }
    }

    /// Current circuit breaker state for a provider.
    pub fn circuit_state(&self, provider: &str) -> CircuitState {
        // This read mints a circuit for an unseen provider, so it
        // is an insert path for pruning purposes.
        self.maybe_prune();
        let mut cg = self.circuits.write();
        // Ephemeral circuit reads as closed.
        match self.ensure_circuit(&mut cg, provider) {
            Some(cb) => cb.current_state(),
            None => CircuitState::Closed,
        }
    }

    /// Trip a provider's circuit breaker manually.
    pub fn trip_circuit(&self, provider: &str, duration: Option<Duration>) {
        self.maybe_prune();
        let mut cg = self.circuits.write();
        let dur = duration.unwrap_or(self.circuit_cooldown);
        // Ephemeral circuit: the manual trip is dropped
        // (and counted) rather than minting past the hard
        // cap — at the cap the slice held no idle circuit
        // to evict, so every tracked breaker is carrying
        // failures or a probe.
        let Some(cb) = self.ensure_circuit(&mut cg, provider) else {
            return;
        };
        cb.state = CircuitState::Open;
        cb.release_probe_claim();
        // A manual trip is a new outage verdict: outstanding
        // canary claims stop being verdicts against it.
        cb.probe_episode = cb.probe_episode.wrapping_add(1);
        cb.consecutive_failures = cb.failure_threshold;
        cb.tripped_at = Some(Instant::now());
        cb.tripped_until = Some(instant_plus(Instant::now(), dur));
        cb.last_touched = Instant::now();
        drop(cg);
        self.bump_generation();
    }

    /// Reset a provider's circuit breaker to CLOSED. A
    /// manual reset also clears the provider-scope quota
    /// cooldown (wave 89 batch B): the operator is stating
    /// the provider may serve again. An observed success
    /// never does this — only expiry or this reset reopens
    /// a dead allowance.
    pub fn reset_circuit(&self, provider: &str) {
        let mut cg = self.circuits.write();
        if let Some(cb) = cg.get_mut(provider) {
            cb.record_success(None);
        }
        drop(cg);
        self.provider_cooldowns.write().remove(provider);
        self.bump_generation();
    }

    /// Advance every breaker's lazy state machine
    /// (expired OPEN -> HALF_OPEN) without cloning
    /// snapshots (wave 92 batch B): the maintenance tick
    /// called `circuit_snapshots()` and discarded the
    /// result, cloning every tracked circuit every 15s
    /// for the side effect alone.
    pub fn advance_circuits(&self) {
        let mut cg = self.circuits.write();
        for cb in cg.values_mut() {
            let _ = cb.current_state();
        }
    }

    /// Collect circuit breaker snapshots across all tracked providers.
    pub fn circuit_snapshots(&self) -> Vec<CircuitSnapshot> {
        let now = Instant::now();
        let mut cg = self.circuits.write();
        cg.iter_mut()
            .map(|(p, cb)| circuit_snapshot(p, cb, now))
            .collect()
    }

    /// Circuit snapshots for exactly `providers` that have a
    /// tracked breaker, in input order. The metrics scrape
    /// intersects with the registry this way instead of
    /// cloning every client-minted provider circuit per
    /// scrape (the tracked set is only prune-age bounded).
    pub fn circuit_snapshots_for(&self, providers: &[&str]) -> Vec<CircuitSnapshot> {
        let now = Instant::now();
        let mut cg = self.circuits.write();
        providers
            .iter()
            .filter_map(|p| cg.get_mut(*p).map(|cb| circuit_snapshot(p, cb, now)))
            .collect()
    }

    /// Clear a model's cooldowns (used by `providers test` and the UI).
    /// An explicit manual reset clears both the failure cooldown and the
    /// observed pacing window.
    pub fn clear(&self, model: &str) {
        let mut g = self.inner.write();
        if let Some(e) = g.get_mut(model) {
            e.cooldown_until = None;
            e.cooldown_recorded_at = None;
            e.observed_cooldown_until = None;
            e.backoff_level = 0;
        }
        drop(g);
        self.bump_generation();
    }

    /// Snapshot for the UI and `status`.
    pub fn snapshot(&self) -> Vec<ModelHealth> {
        // Lock order provider cooldowns before inner.
        let pg = self.provider_cooldowns.read();
        let g = self.inner.read();
        let now = Instant::now();
        g.iter()
            .map(|(model, e)| {
                model_health(
                    model,
                    e,
                    now,
                    provider_cooldown_blocker(&pg, provider_of(model), now),
                )
            })
            .collect()
    }

    /// Snapshot for exactly `models` that have a tracked
    /// entry, in input order. The metrics scrape intersects
    /// with the registry this way instead of cloning every
    /// client-minted passthrough entry per scrape (the
    /// tracked set is only prune-age bounded, so its size is
    /// client-controlled within that window).
    pub fn snapshot_for(&self, models: &[&str]) -> Vec<ModelHealth> {
        let pg = self.provider_cooldowns.read();
        let g = self.inner.read();
        let now = Instant::now();
        models
            .iter()
            .filter_map(|m| {
                g.get(*m).map(|e| {
                    model_health(
                        m,
                        e,
                        now,
                        provider_cooldown_blocker(&pg, provider_of(m), now),
                    )
                })
            })
            .collect()
    }

    /// Capped snapshot for admin surfaces (wave 92 batch
    /// B): at most `limit` rows cloned, selected inside
    /// the lock — in-flight / cooling / degraded entries
    /// first (name order), then the rest (name order) —
    /// plus the exact tracked total. The dashboard poll
    /// used to clone every tracked entry (client-minted
    /// passthrough names, up to [`MAX_HEALTH_ENTRIES`])
    /// and cap afterwards. Selected rows are name-sorted,
    /// matching the order the capped admin payload has
    /// always emitted.
    pub fn snapshot_capped(&self, limit: usize) -> (Vec<ModelHealth>, usize) {
        let pg = self.provider_cooldowns.read();
        let g = self.inner.read();
        let now = Instant::now();
        let total = g.len();
        let mut selected: Vec<ModelHealth> = Vec::with_capacity(limit.min(total));
        for active_pass in [true, false] {
            if selected.len() >= limit {
                break;
            }
            for (model, e) in g.iter() {
                if selected.len() >= limit {
                    break;
                }
                let provider_cooling = provider_cooldown_blocker(&pg, provider_of(model), now);
                if entry_active(e, provider_cooling, now) != active_pass {
                    continue;
                }
                selected.push(model_health(model, e, now, provider_cooling));
            }
        }
        selected.sort_by(|a, b| a.model.cmp(&b.model));
        (selected, total)
    }

    /// Capped circuit snapshots, same discipline as
    /// [`Self::snapshot_capped`]: non-closed breakers
    /// first (name order), then closed, at most `limit`
    /// cloned inside the lock, exact total beside them.
    pub fn circuit_snapshots_capped(&self, limit: usize) -> (Vec<CircuitSnapshot>, usize) {
        let now = Instant::now();
        let mut cg = self.circuits.write();
        let total = cg.len();
        let mut selected: Vec<CircuitSnapshot> = Vec::with_capacity(limit.min(total));
        for active_pass in [true, false] {
            if selected.len() >= limit {
                break;
            }
            for (provider, cb) in cg.iter_mut() {
                if selected.len() >= limit {
                    break;
                }
                let active = cb.current_state() != CircuitState::Closed;
                if active != active_pass {
                    continue;
                }
                selected.push(circuit_snapshot(provider, cb, now));
            }
        }
        selected.sort_by(|a, b| a.provider.cmp(&b.provider));
        (selected, total)
    }

    /// Per-provider health summary over tracked entries
    /// for exactly `providers`, computed inside the lock
    /// (wave 92 batch B): health-word counts, how many
    /// tracked models report a remaining quota, and the
    /// lowest such report (ties break by model name, the
    /// BTree walk order). The admin health rollup used to
    /// clone every tracked entry to compute these; the
    /// scan still walks the map but clones only the
    /// winning observed limit per requested provider.
    pub fn provider_summaries(&self, providers: &[&str]) -> HashMap<String, ProviderHealthSummary> {
        let wanted: std::collections::HashSet<&str> = providers.iter().copied().collect();
        let pg = self.provider_cooldowns.read();
        let g = self.inner.read();
        let now = Instant::now();
        let now_ms = now_unix_ms();
        let mut out: HashMap<String, ProviderHealthSummary> = HashMap::new();
        for (model, e) in g.iter() {
            let provider = provider_of(model);
            if !wanted.contains(provider) {
                continue;
            }
            let summary = out.entry(provider.to_string()).or_default();
            match entry_health_word(e, provider_cooldown_blocker(&pg, provider, now), now) {
                "cooling" => summary.cooling += 1,
                "degraded" => summary.degraded += 1,
                "healthy" => summary.healthy += 1,
                _ => summary.unknown += 1,
            }
            if let Some(observed) = e.observed_limit.as_ref().filter(|o| !o.is_expired(now_ms)) {
                if let Some(remaining) = observed.remaining_requests {
                    summary.models_reporting += 1;
                    let wins = summary.lowest_quota.as_ref().is_none_or(|(_, current)| {
                        remaining < current.remaining_requests.unwrap_or(u64::MAX)
                    });
                    if wins {
                        summary.lowest_quota = Some((model.clone(), observed.clone()));
                    }
                }
            }
        }
        out
    }

    /// Pool caller-scored samples over tracked models of
    /// exactly `providers`, inside the lock (wave 92
    /// batch B): `samples(model)` returns
    /// `(samples, success_samples)` or `None`. Lets the
    /// admin health rollup pool measured aggregates over
    /// declared ∪ tracked models without cloning every
    /// tracked name out of the map. Providers with no
    /// scored tracked model are absent.
    pub fn pool_tracked_samples(
        &self,
        providers: &[&str],
        samples: impl Fn(&str) -> Option<(u64, u64)>,
    ) -> HashMap<String, (u64, u64)> {
        let wanted: std::collections::HashSet<&str> = providers.iter().copied().collect();
        let g = self.inner.read();
        let mut out: HashMap<String, (u64, u64)> = HashMap::new();
        for model in g.keys() {
            let provider = provider_of(model);
            if !wanted.contains(provider) {
                continue;
            }
            if let Some((count, successes)) = samples(model) {
                let entry = out.entry(provider.to_string()).or_insert((0, 0));
                entry.0 = entry.0.saturating_add(count);
                entry.1 = entry.1.saturating_add(successes);
            }
        }
        out
    }

    /// Current stored backoff level for a model.
    pub fn backoff_level(&self, model: &str) -> u32 {
        self.inner
            .read()
            .get(model)
            .map(|e| e.backoff_level)
            .unwrap_or(0)
    }

    /// Age after which an untouched entry/circuit may be pruned:
    /// `max(2 * max_cooldown, 1h)`. Twice the longest cooldown
    /// means anything a cooldown could still be protecting has
    /// long expired; the 1h floor keeps small-cooldown configs
    /// from churning entries that are merely between requests.
    fn prune_age(&self) -> Duration {
        self.cooldown_bounds
            .get()
            .1
            .checked_mul(2)
            .unwrap_or(Duration::MAX)
            .max(PRUNE_MIN_AGE)
    }

    /// Evict stale, stateless entries and circuits; returns how
    /// many were removed across both maps.
    ///
    /// Passthrough model names are client-minted: every distinct
    /// `provider/anything` a client sends creates a health entry
    /// (and every distinct provider a circuit), and without
    /// pruning both maps grow for the life of the process.
    ///
    /// An entry is prunable when *all* of these hold: untouched
    /// for [`Self::prune_age`], no active cooldown on either
    /// slot, and no configured RPM limit (pinned — pruning must
    /// never delete config; `replace_rate_limits` re-applies
    /// limits by iterating entries, so a pruned pinned entry
    /// would silently lose its limit; the pinned set is
    /// config-sized, so pinning it is bounded). A nonzero
    /// `backoff_level` no longer pins an entry forever: once the
    /// cooldown has expired and the name has been unseen for the
    /// whole prune age (at least twice the longest cooldown),
    /// the remembered escalation level is worth less than the
    /// unbounded memory a client minting backed-off names could
    /// pin. The tradeoff: a model returning after that long
    /// restarts backoff from zero instead of resuming its level.
    /// A stale observed limit goes with its entry: it is that
    /// old, it is not information anymore.
    ///
    /// An entry with an attempt in flight, and a circuit with a
    /// claimed half-open probe, are additionally protected past
    /// the prune age — a stream can outlive it, and eviction
    /// mid-attempt loses the verdict's context (a canary failure
    /// recreating a Closed breaker instead of re-opening) —
    /// bounded by a day so abandoned attempts/claims still
    /// prune eventually.
    ///
    /// A circuit is prunable under the same age rule whatever
    /// its state, provided no trip is still in effect
    /// (`tripped_until` in the future) and no half-open probe
    /// lease is live. Closed-with-failures and HalfOpen circuits
    /// used to pin forever — one or two 5xx against a
    /// client-minted provider name was enough. Recreating a
    /// pruned circuit is harmless (threshold/cooldown come from
    /// this state, not the entry); the tradeoff mirrors backoff:
    /// a provider unseen for the prune age restarts with a zero
    /// consecutive-failure count. An actively tripped breaker
    /// (future `tripped_until`) or a live canary lease is never
    /// pruned, however stale `last_touched` looks.
    ///
    /// This is the full-scan form, called periodically by the
    /// serve loop's health maintenance tick so reaping does not
    /// depend on request traffic arriving. The request path
    /// additionally runs the amortized sweep
    /// ([`Self::maybe_prune`]) from every insert path. Snapshot
    /// and health-API shapes are unchanged — pruned models
    /// simply stop appearing, exactly like never-seen ones.
    pub fn prune(&self) -> usize {
        let now = Instant::now();
        let age = self.prune_age();
        // Lock order circuits, provider cooldowns, inner.
        let mut cg = self.circuits.write();
        let circuits_before = cg.len();
        cg.retain(|_, cb| !circuit_prunable(cb, now, age));
        // Expired provider cooldowns are history, not state.
        let mut pg = self.provider_cooldowns.write();
        let provider_before = pg.len();
        pg.retain(|_, c| c.until > now);
        let provider_removed = provider_before - pg.len();
        drop(pg);
        let mut g = self.inner.write();
        let entries_before = g.len();
        g.retain(|_, e| !entry_prunable(e, now, age));
        (circuits_before - cg.len()) + provider_removed + (entries_before - g.len())
    }

    /// Amortized prune for the request path: when either map
    /// exceeds [`PRUNE_MAP_THRESHOLD`], examine a bounded slice
    /// ([`PRUNE_SLICE`] keys per map) starting after the last
    /// sweep's cursor and remove the prunable ones. Work per
    /// reserve/record is bounded however large the maps grew —
    /// no full scan per request — and the rotating cursor
    /// guarantees every key is eventually examined, including
    /// past a head of pinned/fresh entries. Below the threshold
    /// this is two length reads and nothing else.
    fn maybe_prune(&self) {
        if self.inner.read().len() <= PRUNE_MAP_THRESHOLD
            && self.circuits.read().len() <= PRUNE_MAP_THRESHOLD
            && self.provider_cooldowns.read().len() <= PRUNE_MAP_THRESHOLD
        {
            return;
        }
        let now = Instant::now();
        let age = self.prune_age();
        // Lock order circuits-before-inner, and map locks
        // before cursor locks — the cap-eviction gates take
        // their cursors under a held map lock, so the prune
        // sweep must too or the two could deadlock. The
        // cursor lock is released between maps; concurrent
        // sweeps may examine overlapping slices, which only
        // costs a duplicate predicate check.
        let mut cg = self.circuits.write();
        {
            let mut cursors = self.prune_cursors.lock();
            prune_slice(&mut cg, &mut cursors.circuits, |cb| {
                circuit_prunable(cb, now, age)
            });
        }
        drop(cg);
        {
            let mut pg = self.provider_cooldowns.write();
            let mut cursors = self.prune_cursors.lock();
            prune_slice(&mut pg, &mut cursors.provider_cooldowns, |c| c.until <= now);
        }
        let mut g = self.inner.write();
        let mut cursors = self.prune_cursors.lock();
        prune_slice(&mut g, &mut cursors.entries, |e| {
            entry_prunable(e, now, age)
        });
    }
}

/// The health word for one entry without cloning it into
/// a [`ModelHealth`]: the same verdict
/// [`ModelHealth::health_word`] gives the snapshot row
/// built from this entry (cooling includes the
/// provider-scope blocker, as `model_health` folds it in).
fn entry_health_word(
    e: &Entry,
    provider_cooling_until: Option<Instant>,
    now: Instant,
) -> &'static str {
    if e.active_cooldown(now).is_some() || provider_cooling_until.is_some() {
        return "cooling";
    }
    if let Some(err) = &e.last_error {
        let fresher_than_success = match e.last_success_at {
            Some(at) => err.at > at,
            None => true,
        };
        if err.provider_fault && fresher_than_success {
            return "degraded";
        }
    }
    if e.last_success_at.is_some() {
        "healthy"
    } else {
        "unknown"
    }
}

/// Whether an entry is "active" for capped-snapshot
/// selection: an attempt in flight, or a cooling /
/// degraded verdict an operator poll must not lose to
/// the cap.
fn entry_active(e: &Entry, provider_cooling_until: Option<Instant>, now: Instant) -> bool {
    e.in_flight > 0
        || matches!(
            entry_health_word(e, provider_cooling_until, now),
            "cooling" | "degraded"
        )
}

/// Per-provider tracked-entry summary for the admin
/// health rollup (see [`HealthState::provider_summaries`]).
/// Counts cover tracked entries only; declared-but-
/// untracked models are the caller's `unknown` addition.
#[derive(Debug, Clone, Default)]
pub struct ProviderHealthSummary {
    pub healthy: usize,
    pub cooling: usize,
    pub degraded: usize,
    pub unknown: usize,
    /// Tracked models reporting a remaining quota.
    pub models_reporting: usize,
    /// Lowest remaining-quota report: `(model, observed)`.
    pub lowest_quota: Option<(String, ObservedLimit)>,
}

fn model_health(
    model: &str,
    e: &Entry,
    now: Instant,
    provider_cooling_until: Option<Instant>,
) -> ModelHealth {
    ModelHealth {
        model: model.to_string(),
        // A provider-scope quota cooldown cools every
        // sibling in the snapshot too (wave 89 batch B).
        cooling_until: [e.active_cooldown(now), provider_cooling_until]
            .into_iter()
            .flatten()
            .max(),
        backoff_level: e.backoff_level,
        in_flight: e.in_flight,
        rpm_used: e.rpm.used(),
        // The tracker's unbounded sentinel is not a stated
        // limit; snapshot reports 0 = "no configured limit".
        rpm_limit: match e.rpm.limit() {
            u32::MAX => 0,
            limit => limit,
        },
        rpm_reset_after_ms: e.rpm.reset_after().map(|d| d.as_millis() as u64),
        last_error: e.last_error.clone(),
        last_success_at: e.last_success_at,
        observed_limit: e
            .observed_limit
            .clone()
            .filter(|o| !o.is_expired(now_unix_ms())),
    }
}

/// One tracked breaker as a [`CircuitSnapshot`] row. Takes
/// `&mut` because reading the state lazily advances an
/// expired open breaker to half-open.
fn circuit_snapshot(provider: &str, cb: &mut CircuitBreaker, now: Instant) -> CircuitSnapshot {
    CircuitSnapshot {
        provider: provider.to_string(),
        state: cb.current_state().to_string(),
        consecutive_failures: cb.consecutive_failures,
        tripped_until_ms: cb
            .tripped_until
            .and_then(|t| t.checked_duration_since(now).map(|d| d.as_millis() as u64)),
        last_latency_ms: cb.last_latency_ms,
    }
}

/// Cap-eviction predicate for entries: idle state only. No
/// configured RPM limit (pinned config is never evicted), no
/// active cooldown on either slot (a cooling model's verdict
/// must survive a flood — evicting it would re-admit a
/// provider that just told us to back off), and no attempt
/// in flight (its verdict/release must land on this entry).
/// Learned state protects too (wave 39 audit L4): a nonzero
/// backoff level or an unexpired observed limit is state a
/// flood must not reset to fresh — the next failure would
/// restart the backoff ladder, and pacing would forget the
/// provider's stated window. An expired observation is
/// history and does not protect; last error/success never
/// did. (Age-based pruning still reaps learned state once
/// stale — that is the bounded-memory backstop.)
fn entry_cap_evictable(e: &Entry, now: Instant) -> bool {
    e.rpm_config.is_none()
        && e.in_flight == 0
        && e.active_cooldown(now).is_none()
        && e.backoff_level == 0
        && e.observed_limit
            .as_ref()
            .is_none_or(|o| o.is_expired(now_unix_ms()))
}

/// Cap-eviction predicate for circuits: closed, zero
/// consecutive failures, no probe claimed. An open/half-open
/// breaker, or one carrying failures toward a trip, survives
/// a flood — evicting it would reset a provider that is
/// actively failing back to fully trusted.
fn circuit_cap_evictable(cb: &CircuitBreaker) -> bool {
    cb.state == CircuitState::Closed
        && cb.consecutive_failures == 0
        && !cb.half_open_probe
        && cb.probe_claim.is_none()
}

/// The next rotating cap-eviction slice: at most
/// [`CAP_EVICT_SLICE`] keys starting after `cursor`,
/// wrapping to the head when the tail is short, and
/// advancing the cursor past the examined slice. When the
/// slice covered the whole map the cursor resets, so a
/// small map scans deterministically from the head. Keys
/// are cloned (bounded by the slice) so the caller can
/// mutate the map while walking them.
fn cap_scan_keys<V>(map: &BTreeMap<String, V>, cursor: &mut Option<String>) -> Vec<String> {
    let mut keys: Vec<String> = match cursor {
        Some(after) => map
            .range::<str, _>((Bound::Excluded(after.as_str()), Bound::Unbounded))
            .take(CAP_EVICT_SLICE)
            .map(|(k, _)| k.clone())
            .collect(),
        None => map.keys().take(CAP_EVICT_SLICE).cloned().collect(),
    };
    if keys.len() < CAP_EVICT_SLICE {
        if let Some(after) = cursor.as_deref() {
            let remaining = CAP_EVICT_SLICE - keys.len();
            keys.extend(
                map.range::<str, _>((Bound::Unbounded, Bound::Included(after)))
                    .take(remaining)
                    .map(|(k, _)| k.clone()),
            );
        }
    }
    *cursor = if keys.len() >= map.len() {
        None
    } else {
        keys.last().cloned()
    };
    keys
}

/// Entry prune predicate (see [`HealthState::prune`]). An entry
/// with an attempt in flight is protected past the prune age
/// (a stream can run longer than it), bounded by
/// [`PRUNE_IN_FLIGHT_CAP`] so a leaked in-flight count from an
/// abandoned stream cannot pin it forever.
fn entry_prunable(e: &Entry, now: Instant, age: Duration) -> bool {
    if e.rpm_config.is_some() || e.active_cooldown(now).is_some() {
        return false;
    }
    let Some(idle) = now.checked_duration_since(e.last_touched) else {
        return false;
    };
    if e.in_flight > 0 {
        idle >= age.max(PRUNE_IN_FLIGHT_CAP)
    } else {
        idle >= age
    }
}

/// Circuit prune predicate (see [`HealthState::prune`]). A
/// circuit with a claimed probe is protected past the prune
/// age even after the probe lease expires: the canary may
/// still be running (its stream outlived both), and evicting
/// the circuit would make its failure recreate a Closed
/// breaker at failures=1 instead of re-opening. Bounded by
/// [`PRUNE_IN_FLIGHT_CAP`] from the claim instant, so an
/// abandoned claim still prunes eventually.
fn circuit_prunable(cb: &CircuitBreaker, now: Instant, age: Duration) -> bool {
    if cb.probe_active(now) || cb.tripped_until.is_some_and(|t| t > now) {
        return false;
    }
    let Some(idle) = now.checked_duration_since(cb.last_touched) else {
        return false;
    };
    if idle < age {
        return false;
    }
    if cb.half_open_probe {
        let claim_age = cb
            .half_open_probe_since
            .and_then(|since| now.checked_duration_since(since));
        if claim_age.is_none_or(|d| d < age.max(PRUNE_IN_FLIGHT_CAP)) {
            return false;
        }
    }
    true
}

/// Examine at most [`PRUNE_SLICE`] keys after `cursor`, remove
/// the prunable ones, and advance the cursor past the examined
/// slice (wrapping to the start when the slice reached the end
/// of the map). Returns how many were removed.
fn prune_slice<V>(
    map: &mut BTreeMap<String, V>,
    cursor: &mut Option<String>,
    prunable: impl Fn(&V) -> bool,
) -> usize {
    let examined: Vec<(String, bool)> = match cursor {
        Some(after) => map
            .range::<str, _>((Bound::Excluded(after.as_str()), Bound::Unbounded))
            .take(PRUNE_SLICE)
            .map(|(k, v)| (k.clone(), prunable(v)))
            .collect(),
        None => map
            .iter()
            .take(PRUNE_SLICE)
            .map(|(k, v)| (k.clone(), prunable(v)))
            .collect(),
    };
    *cursor = if examined.len() == PRUNE_SLICE {
        examined.last().map(|(k, _)| k.clone())
    } else {
        // Reached the end of the map: next sweep starts over.
        None
    };
    let mut removed = 0;
    for (key, is_prunable) in examined {
        if is_prunable && map.remove(&key).is_some() {
            removed += 1;
        }
    }
    removed
}

/// Set `cooldown_until` to the later of existing and `until`:
/// a cooldown write never shrinks a longer existing cooldown
/// (a 30s transient must not overwrite a 10-minute quota
/// lockout recorded by a concurrent attempt).
fn extend_cooldown(e: &mut Entry, until: Instant, now: Instant) {
    if e.cooldown_until.is_none_or(|t| t < until) {
        e.cooldown_until = Some(until);
        e.cooldown_recorded_at = Some(now);
    }
}

impl HealthState {
    /// Shared body of `set_rpm` / `replace_rate_limits`
    /// under one lock. Mints through the pinned gate: a
    /// configured limit is never refused by the hard cap.
    fn apply_rpm(
        &self,
        g: &mut BTreeMap<String, Entry>,
        model: &str,
        limit: u32,
        safety_margin_pct: u32,
    ) {
        let e = self.ensure_entry_pinned(g, model);
        match e.rpm_config {
            Some((l, m)) if l == limit && m == safety_margin_pct => {
                // Unchanged limit re-applied by a reload: the window
                // (count and anchor) stands.
            }
            Some(_) => {
                // Changed limit: adjust in place, keep the count.
                e.rpm.set_limit(limit, safety_margin_pct);
                e.rpm_config = Some((limit, safety_margin_pct));
            }
            None => {
                e.rpm.restart_with_limit(limit, safety_margin_pct);
                e.rpm_config = Some((limit, safety_margin_pct));
            }
        }
    }
}

fn capped(d: Duration, max: Duration) -> Duration {
    if d > max {
        max
    } else {
        d
    }
}

/// Snapshot of what this process has actually observed about a
/// model's readiness (see [`HealthState::evidence`]). Ages are
/// durations before the read; `None` means never observed, never
/// a fabricated zero.
#[derive(Debug, Clone, Copy)]
pub struct ReadinessEvidence {
    pub usability: Usability,
    /// Age of the last observed success, if any.
    pub last_success_age: Option<Duration>,
    /// `(status, age)` of the last observed error, if any. An
    /// error recorded before a succeeding attempt started is
    /// cleared by that success; one recorded mid-flight stands,
    /// so both fields can be present with either the fresher.
    pub last_error: Option<(u16, Duration)>,
    /// Time until a cooling / rate-limited model reopens;
    /// `None` while ready.
    pub cooldown_remaining: Option<Duration>,
}

#[derive(Debug, Clone)]
pub struct LastError {
    pub status: u16,
    pub at: Instant,
    /// The classifier verdict was a provider/account/candidate
    /// fault (fallback, failover-no-cooldown, timeout), not a
    /// client error. Status alone cannot say this: a 400 can be
    /// either a bad request or a gone model/alias, and only the
    /// verdict knows which.
    pub provider_fault: bool,
}

#[derive(Debug, Clone)]
pub struct ModelHealth {
    pub model: String,
    pub cooling_until: Option<Instant>,
    pub backoff_level: u32,
    /// Attempts admitted by `reserve_claim` that have not yet
    /// recorded an outcome or been neutrally released.
    pub in_flight: u32,
    pub rpm_used: u32,
    pub rpm_limit: u32,
    /// Milliseconds until the RPM window resets, when a finite
    /// limit is configured and the window is running.
    pub rpm_reset_after_ms: Option<u64>,
    pub last_error: Option<LastError>,
    /// When a success was last observed for this model by this
    /// process, if ever. `None` means never observed succeeding —
    /// not "healthy by default".
    pub last_success_at: Option<Instant>,
    /// Latest provider-reported rate limit for this model, when the
    /// upstream has ever sent rate-limit headers.
    pub observed_limit: Option<ObservedLimit>,
}

impl ModelHealth {
    pub fn is_cooling(&self) -> bool {
        self.cooling_until.is_some()
    }

    /// The honest one-word health for dashboards and
    /// `GET /api/providers`:
    ///
    /// * `cooling` — a cooldown/pacing window is active now;
    /// * `degraded` — not cooling, but the freshest verdict on
    ///   record is a provider/account/candidate fault (the
    ///   classifier's fallback/failover verdict: 5xx/timeout,
    ///   429, auth-dead 401/403, model-gone 404 or invalid-model
    ///   400) with no success after it. A provider that just
    ///   503'd — or whose model vanished — must not read
    ///   `healthy` merely because its cooldown lapsed and its
    ///   circuit never tripped;
    /// * `healthy` — a success has been observed and no fresher
    ///   provider fault stands (a later client error — the
    ///   provider answered, the request was bad — does not erase
    ///   an observed success);
    /// * `unknown` — an entry exists (reserve/RPM bookkeeping)
    ///   but no success and no provider fault has been observed.
    pub fn health_word(&self) -> &'static str {
        if self.is_cooling() {
            return "cooling";
        }
        if let Some(err) = &self.last_error {
            let provider_fault = err.provider_fault;
            let fresher_than_success = match self.last_success_at {
                Some(at) => err.at > at,
                None => true,
            };
            if provider_fault && fresher_than_success {
                return "degraded";
            }
        }
        if self.last_success_at.is_some() {
            "healthy"
        } else {
            "unknown"
        }
    }
}

pub trait HealthView: Send + Sync {
    fn reserve(&self, candidate: &Candidate) -> Usability;
    /// Reserve, also returning the reservation tokens (canary
    /// claim + RPM window generation; see
    /// [`HealthState::reserve_claim`]). Default: no tokens.
    fn reserve_claim(&self, candidate: &Candidate) -> (Usability, Reservation) {
        let usability = self.reserve(candidate);
        let in_flight_owned = usability.is_ready();
        (
            usability,
            Reservation {
                in_flight_owned,
                ..Reservation::default()
            },
        )
    }
    fn peek(&self, candidate: &Candidate) -> Usability;
    /// Cooldown-only blocker read (see
    /// [`HealthState::peek_cooldown`]): `Some(reopen)` when
    /// a circuit / provider / model cooldown blocks, RPM
    /// excluded. The default derives it from `peek`, which
    /// cannot separate a shorter cooldown behind a longer
    /// RPM window; views with the separated state override.
    fn peek_cooldown(&self, candidate: &Candidate) -> Option<Instant> {
        match self.peek(candidate) {
            Usability::Cooldown(until) => Some(until),
            Usability::Ready | Usability::RateLimited(_) => None,
        }
    }
    fn record(&self, candidate: &Candidate, outcome: Outcome);
    /// Record with the attempt's start instant, so stale
    /// concurrent verdicts cannot overwrite newer state (see
    /// [`HealthState::record_since`]). Default: ignore the stamp.
    fn record_since(&self, candidate: &Candidate, outcome: Outcome, _started: Instant) {
        self.record(candidate, outcome);
    }
    /// Record with the attempt's start instant and canary claim
    /// token (see [`HealthState::record_since_claim`]). Default:
    /// ignore the token.
    fn record_since_claim(
        &self,
        candidate: &Candidate,
        outcome: Outcome,
        started: Instant,
        _claim: Option<u64>,
    ) {
        self.record_since(candidate, outcome, started);
    }
    /// [`Self::record_since_claim`] carrying in-flight
    /// ownership (see
    /// [`HealthState::record_since_claim_owned`]). Default:
    /// ignore the flag.
    fn record_since_claim_owned(
        &self,
        candidate: &Candidate,
        outcome: Outcome,
        started: Instant,
        claim: Option<u64>,
        _in_flight_owned: bool,
    ) {
        self.record_since_claim(candidate, outcome, started, claim);
    }
    fn backoff_level(&self, model: &str) -> u32;
    /// Neutral release of a half-open canary claim that will never
    /// record an outcome (see [`HealthState::release_probe_claim`]).
    /// Default no-op for views without a breaker.
    fn release_probe(&self, _candidate: &Candidate) {}
    /// Token-carrying neutral release: only the claim owner may
    /// free the probe. Default: tokenless release.
    fn release_probe_claim(&self, candidate: &Candidate, _claim: Option<u64>) {
        self.release_probe(candidate);
    }
    /// Give back the RPM slot booked under `generation` for an
    /// attempt that never contacted an upstream (see
    /// [`HealthState::refund_reservation`]). Default no-op for
    /// views without accounting.
    fn refund_reservation(&self, _candidate: &Candidate, _generation: u64) {}
    /// [`Self::refund_reservation`] carrying in-flight
    /// ownership. Default: ignore the flag.
    fn refund_reservation_owned(
        &self,
        candidate: &Candidate,
        generation: u64,
        _in_flight_owned: bool,
    ) {
        self.refund_reservation(candidate, generation);
    }
    /// Book one additional RPM slot for an extra send inside an
    /// admitted attempt (see [`HealthState::charge_additional`]).
    /// `Ok(generation)` = charged (or no accounting);
    /// `Err(reopen)` = window full, do not send.
    fn charge_additional(&self, _candidate: &Candidate) -> Result<u64, Instant> {
        Ok(0)
    }
    /// Give back only the RPM slot an extra send booked via
    /// `charge_additional` (see
    /// [`HealthState::refund_additional`]): unlike
    /// `refund_reservation` it must not release the attempt's
    /// in-flight count. Default no-op for views without
    /// accounting.
    fn refund_additional(&self, _candidate: &Candidate, _generation: u64) {}
    /// Re-admit an extra send and book its RPM slot, claiming
    /// the half-open canary when the breaker half-opened since
    /// admission (see [`HealthState::charge_retry`]).
    /// `Ok((claim_to_carry, generation))`, or `Err(reopen)` =
    /// do not send. Default: no gate, just the RPM charge.
    fn charge_retry(
        &self,
        candidate: &Candidate,
        claim: Option<u64>,
        charge_rpm: bool,
    ) -> Result<(Option<u64>, Option<u64>), Instant> {
        if charge_rpm {
            self.charge_additional(candidate)
                .map(|generation| (claim, Some(generation)))
        } else {
            Ok((claim, None))
        }
    }
    /// Release one attempt's in-flight count without a verdict
    /// (see [`HealthState::release_in_flight`]). Default no-op
    /// for views without accounting.
    fn release_in_flight(&self, _candidate: &Candidate) {}
    /// [`Self::release_in_flight`] carrying in-flight
    /// ownership: `false` releases nothing. Default:
    /// honour the flag over the plain release.
    fn release_in_flight_owned(&self, candidate: &Candidate, in_flight_owned: bool) {
        if in_flight_owned {
            self.release_in_flight(candidate);
        }
    }
    /// Attempts currently in flight for this candidate,
    /// without minting any state for an unseen model (see
    /// [`HealthState::in_flight`]). Default 0 for views
    /// without accounting. The prefix-affinity spill check
    /// is the consumer: it must be able to read load without
    /// creating the very entries the hard cap bounds.
    fn in_flight(&self, _candidate: &Candidate) -> u32 {
        0
    }
}

impl HealthView for HealthState {
    fn reserve(&self, candidate: &Candidate) -> Usability {
        self.reserve(&candidate.health_key())
    }
    fn reserve_claim(&self, candidate: &Candidate) -> (Usability, Reservation) {
        self.reserve_claim(&candidate.health_key())
    }
    fn peek(&self, candidate: &Candidate) -> Usability {
        self.peek(&candidate.health_key())
    }
    fn peek_cooldown(&self, candidate: &Candidate) -> Option<Instant> {
        self.peek_cooldown(&candidate.health_key())
    }
    fn record(&self, candidate: &Candidate, outcome: Outcome) {
        self.record(&candidate.health_key(), outcome)
    }
    fn record_since(&self, candidate: &Candidate, outcome: Outcome, started: Instant) {
        self.record_since(&candidate.health_key(), outcome, Some(started))
    }
    fn record_since_claim(
        &self,
        candidate: &Candidate,
        outcome: Outcome,
        started: Instant,
        claim: Option<u64>,
    ) {
        self.record_since_claim(&candidate.health_key(), outcome, Some(started), claim)
    }
    fn record_since_claim_owned(
        &self,
        candidate: &Candidate,
        outcome: Outcome,
        started: Instant,
        claim: Option<u64>,
        in_flight_owned: bool,
    ) {
        self.record_since_claim_owned(
            &candidate.health_key(),
            outcome,
            Some(started),
            claim,
            in_flight_owned,
        )
    }
    fn backoff_level(&self, model: &str) -> u32 {
        self.backoff_level(model)
    }
    fn release_probe(&self, candidate: &Candidate) {
        self.release_probe(&candidate.health_key())
    }
    fn release_probe_claim(&self, candidate: &Candidate, claim: Option<u64>) {
        self.release_probe_claim(&candidate.health_key(), claim)
    }
    fn refund_reservation(&self, candidate: &Candidate, generation: u64) {
        self.refund_reservation(&candidate.health_key(), generation)
    }
    fn refund_reservation_owned(
        &self,
        candidate: &Candidate,
        generation: u64,
        in_flight_owned: bool,
    ) {
        self.refund_reservation_owned(&candidate.health_key(), generation, in_flight_owned)
    }
    fn charge_additional(&self, candidate: &Candidate) -> Result<u64, Instant> {
        self.charge_additional(&candidate.health_key())
    }
    fn refund_additional(&self, candidate: &Candidate, generation: u64) {
        self.refund_additional(&candidate.health_key(), generation)
    }
    fn charge_retry(
        &self,
        candidate: &Candidate,
        claim: Option<u64>,
        charge_rpm: bool,
    ) -> Result<(Option<u64>, Option<u64>), Instant> {
        self.charge_retry(&candidate.health_key(), claim, charge_rpm)
    }
    fn release_in_flight(&self, candidate: &Candidate) {
        self.release_in_flight(&candidate.health_key())
    }
    fn release_in_flight_owned(&self, candidate: &Candidate, in_flight_owned: bool) {
        self.release_in_flight_owned(&candidate.health_key(), in_flight_owned)
    }
    fn in_flight(&self, candidate: &Candidate) -> u32 {
        self.in_flight(&candidate.health_key())
    }
}

#[derive(Debug, Clone, Default)]
pub struct NoopHealth;

impl HealthView for NoopHealth {
    fn reserve(&self, _candidate: &Candidate) -> Usability {
        Usability::Ready
    }
    fn peek(&self, _candidate: &Candidate) -> Usability {
        Usability::Ready
    }
    fn record(&self, _candidate: &Candidate, _outcome: Outcome) {}
    fn backoff_level(&self, _model: &str) -> u32 {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vibe_router_core::Fallback;

    #[test]
    fn provider_scope_cooldown_blocks_siblings_success_does_not_erase() {
        // Wave 89 batch B: a provider-scope quota verdict
        // cools every sibling model on the provider in
        // reserve/peek/evidence/charge-retry, a success does
        // not erase the dead allowance, and a model-scope
        // verdict leaves siblings ready.
        use vibe_router_core::Fallback;
        let h = HealthState::new(Duration::from_secs(30), Duration::from_secs(30 * 60));
        let provider_fallback = |secs: u64| {
            Outcome::Fallback(
                Fallback::new(429)
                    .with_scope(CooldownScope::Provider)
                    .with_cooldown(Duration::from_secs(secs)),
            )
        };
        h.record("alpha/m1", provider_fallback(600));
        assert!(
            matches!(h.peek("alpha/m2"), Usability::Cooldown(_)),
            "peek sibling"
        );
        assert!(
            matches!(h.reserve("alpha/m2"), Usability::Cooldown(_)),
            "reserve sibling"
        );
        let evidence = h.evidence("alpha/m3");
        assert!(
            matches!(evidence.usability, Usability::Cooldown(_)),
            "evidence sibling"
        );
        assert!(
            evidence
                .cooldown_remaining
                .is_some_and(|d| d > Duration::from_secs(500)),
            "evidence reopen: {:?}",
            evidence.cooldown_remaining
        );
        assert!(
            h.charge_retry("alpha/m2", None, true).is_err(),
            "charge-retry sibling refused"
        );
        assert!(h.peek("beta/m1").is_ready(), "other provider unaffected");
        // Snapshot shows the sibling cooling.
        h.record("alpha/m2", Outcome::ClientError { status: 400 });
        let row = h
            .snapshot()
            .into_iter()
            .find(|m| m.model == "alpha/m2")
            .expect("sibling row");
        assert!(row.is_cooling(), "snapshot sibling cooling");
        // A success on a sibling does not erase it.
        h.record("alpha/m2", Outcome::Success);
        assert!(
            matches!(h.peek("alpha/m3"), Usability::Cooldown(_)),
            "success must not erase provider cooldown"
        );
        // A shorter provider verdict never shrinks it.
        let before = match h.peek("alpha/m3") {
            Usability::Cooldown(t) => t,
            other => panic!("cooling, got {other:?}"),
        };
        h.record("alpha/m1", provider_fallback(5));
        let after = match h.peek("alpha/m3") {
            Usability::Cooldown(t) => t,
            other => panic!("cooling, got {other:?}"),
        };
        assert!(after >= before, "max(existing, new)");
        // Manual reset reopens; model scope leaves siblings.
        h.reset_circuit("alpha");
        assert!(h.peek("alpha/m3").is_ready(), "manual reset reopens");
        h.record(
            "alpha/m1",
            Outcome::Fallback(Fallback::new(429).with_cooldown(Duration::from_secs(600))),
        );
        assert!(matches!(h.peek("alpha/m1"), Usability::Cooldown(_)));
        assert!(h.peek("alpha/m2").is_ready(), "model scope sibling ready");
        // Expired provider cooldowns prune away.
        let h = HealthState::new(Duration::from_millis(1), Duration::from_millis(1));
        h.record(
            "gamma/m1",
            Outcome::Fallback(
                Fallback::new(429)
                    .with_scope(CooldownScope::Provider)
                    .with_cooldown(Duration::from_millis(1)),
            ),
        );
        std::thread::sleep(Duration::from_millis(5));
        assert!(h.peek("gamma/m2").is_ready(), "expired admits");
        h.prune();
        assert_eq!(h.counters().provider_cooldowns, 0, "pruned");
    }

    #[test]
    fn circuit_breaker_trips_to_open_after_threshold_5xx() {
        let h = HealthState::with_circuit_breaker(
            Duration::from_secs(5),
            Duration::from_secs(60),
            3,
            Duration::from_millis(50),
        );

        assert_eq!(h.circuit_state("alpha"), CircuitState::Closed);
        assert!(h.reserve("alpha/m1").is_ready());

        // 1st 503 error
        h.record("alpha/m1", Outcome::fallback(503));
        assert_eq!(h.circuit_state("alpha"), CircuitState::Closed);

        // 2nd 503 error
        h.record("alpha/m1", Outcome::fallback(502));
        assert_eq!(h.circuit_state("alpha"), CircuitState::Closed);

        // 3rd failure: TimedOut -> trips to OPEN!
        h.record("alpha/m1", Outcome::TimedOut);
        assert_eq!(h.circuit_state("alpha"), CircuitState::Open);

        // While OPEN, reserve returns Cooldown (rerouting traffic!)
        assert!(!h.reserve("alpha/m1").is_ready());
        assert!(!h.reserve("alpha/m2").is_ready());

        // A different provider is unaffected
        assert!(h.reserve("beta/m1").is_ready());
    }

    #[test]
    fn circuit_breaker_half_open_and_recovery() {
        let h = HealthState::with_circuit_breaker(
            Duration::from_millis(20),
            Duration::from_secs(60),
            2,
            Duration::from_millis(40),
        );

        // Trip provider beta to OPEN
        h.record("beta/m", Outcome::fallback(500));
        h.record("beta/m", Outcome::fallback(500));
        assert_eq!(h.circuit_state("beta"), CircuitState::Open);

        // Wait past recovery cooldown
        std::thread::sleep(Duration::from_millis(60));

        // Transitions to HALF_OPEN and allows probe request
        assert_eq!(h.circuit_state("beta"), CircuitState::HalfOpen);
        let (usability, reservation) = h.reserve_claim("beta/m");
        assert!(usability.is_ready());

        // On success, transitions back to CLOSED!
        h.record_since_claim("beta/m", Outcome::Success, None, reservation.claim);
        assert_eq!(h.circuit_state("beta"), CircuitState::Closed);
    }

    #[test]
    fn half_open_admits_only_one_canary() {
        let h = HealthState::with_circuit_breaker(
            Duration::from_millis(20),
            Duration::from_secs(60),
            2,
            Duration::from_millis(40),
        );
        h.record("p/m", Outcome::fallback(500));
        h.record("p/m", Outcome::fallback(500));
        assert_eq!(h.circuit_state("p"), CircuitState::Open);
        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(h.circuit_state("p"), CircuitState::HalfOpen);

        // First reserve admits the canary; a concurrent second is blocked.
        let (usability, reservation) = h.reserve_claim("p/m");
        assert!(usability.is_ready());
        assert!(!h.reserve("p/m").is_ready(), "only one canary at a time");
        assert!(
            !h.reserve("p/other").is_ready(),
            "provider-wide single canary"
        );

        // The canary succeeds -> CLOSED, traffic flows again.
        h.record_since_claim("p/m", Outcome::Success, None, reservation.claim);
        assert_eq!(h.circuit_state("p"), CircuitState::Closed);
        assert!(h.reserve("p/m").is_ready());
    }

    #[test]
    fn half_open_canary_survives_concurrent_reserves() {
        // The canary claim used to be split across two lock releases, so
        // two threads reserving at once could both be admitted. Hammer it
        // from a barrier: exactly one Ready per trial.
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        for _ in 0..50 {
            let h = Arc::new(HealthState::with_circuit_breaker(
                Duration::from_millis(20),
                Duration::from_secs(60),
                2,
                Duration::from_millis(40),
            ));
            h.record("p/m", Outcome::fallback(500));
            h.record("p/m", Outcome::fallback(500));
            std::thread::sleep(Duration::from_millis(60));
            assert_eq!(h.circuit_state("p"), CircuitState::HalfOpen);

            let barrier = Arc::new(std::sync::Barrier::new(16));
            let admitted = Arc::new(AtomicUsize::new(0));
            let mut handles = Vec::new();
            for _ in 0..16 {
                let h = Arc::clone(&h);
                let barrier = Arc::clone(&barrier);
                let admitted = Arc::clone(&admitted);
                handles.push(std::thread::spawn(move || {
                    barrier.wait();
                    if h.reserve("p/m").is_ready() {
                        admitted.fetch_add(1, Ordering::SeqCst);
                    }
                }));
            }
            for handle in handles {
                handle.join().unwrap();
            }
            assert_eq!(
                admitted.load(Ordering::SeqCst),
                1,
                "exactly one canary may be admitted"
            );
            // Release the probe so the next trial starts clean.
            h.record("p/m", Outcome::Success);
        }
    }

    #[test]
    fn fallback_with_cooldown_locks_model_out() {
        let h = HealthState::new(Duration::from_secs(1), Duration::from_secs(10));
        h.record(
            "p/m",
            Outcome::Fallback(
                vibe_router_core::Fallback::new(429).with_cooldown(Duration::from_secs(5)),
            ),
        );
        assert!(matches!(h.reserve("p/m"), Usability::Cooldown(_)));
        assert!(matches!(h.reserve("p/other"), Usability::Ready));
    }

    #[test]
    fn cooldown_expiry_restores_usability() {
        let h = HealthState::new(Duration::from_millis(30), Duration::from_secs(1));
        h.record("p/m", Outcome::fallback(503));
        assert!(!h.reserve("p/m").is_ready());
        std::thread::sleep(Duration::from_millis(60));
        assert!(h.reserve("p/m").is_ready());
    }

    #[test]
    fn success_clears_state() {
        let h = HealthState::new(Duration::from_secs(10), Duration::from_secs(60));
        h.record("p/m", Outcome::fallback(500));
        h.record("p/m", Outcome::Success);
        assert!(h.reserve("p/m").is_ready());
        assert_eq!(h.backoff_level("p/m"), 0);
    }

    #[test]
    fn client_error_does_not_cool_down() {
        let h = HealthState::new(Duration::from_secs(10), Duration::from_secs(60));
        h.record("p/m", Outcome::ClientError { status: 400 });
        assert!(h.reserve("p/m").is_ready());
    }

    #[test]
    fn max_cooldown_caps_long_lockouts() {
        let h = HealthState::new(Duration::from_secs(1), Duration::from_millis(40));
        h.record(
            "p/m",
            Outcome::Fallback(
                vibe_router_core::Fallback::new(429).with_cooldown(Duration::from_secs(3600)),
            ),
        );
        std::thread::sleep(Duration::from_millis(80));
        assert!(h.reserve("p/m").is_ready());
    }

    #[test]
    fn timed_out_cooldown_floors_at_hang_duration_wave96() {
        // Wave 96 batch A (live daily-free hang): a
        // candidate that hung the full 60s connect
        // timeout cooled only the 30s transient, so it
        // reopened before the walk that discovered it
        // even finished and the next request re-hung on
        // the same head. The timeout cooldown floors at
        // how long the attempt actually hung, capped by
        // the operator max.
        let h = HealthState::new(Duration::from_secs(30), Duration::from_secs(600));
        let Some(started) = Instant::now().checked_sub(Duration::from_secs(90)) else {
            return;
        };
        h.record_since("p/hung", Outcome::TimedOut, Some(started));
        let snap = h.snapshot();
        let entry = snap.iter().find(|s| s.model == "p/hung").unwrap();
        let remaining = entry
            .cooling_until
            .expect("cooling")
            .duration_since(Instant::now());
        assert!(
            remaining > Duration::from_secs(60) && remaining <= Duration::from_secs(91),
            "hang-duration floor applies: {remaining:?}"
        );
        // A fast timeout keeps the plain transient.
        h.record_since("p/fast", Outcome::TimedOut, Some(Instant::now()));
        let snap = h.snapshot();
        let entry = snap.iter().find(|s| s.model == "p/fast").unwrap();
        let remaining = entry
            .cooling_until
            .expect("cooling")
            .duration_since(Instant::now());
        assert!(
            remaining <= Duration::from_secs(30) && remaining > Duration::from_secs(29),
            "transient stands for a fast timeout: {remaining:?}"
        );
    }

    #[test]
    fn cooldown_bounds_swap_live_both_ways() {
        fn cooling_remaining(h: &HealthState, model: &str) -> Duration {
            let snap = h.snapshot();
            let entry = snap.iter().find(|s| s.model == model).unwrap();
            entry
                .cooling_until
                .expect("cooling")
                .duration_since(Instant::now())
        }
        // Built at transient=30s/max=60s.
        let h = HealthState::new(Duration::from_secs(30), Duration::from_secs(60));
        let clone = h.clone();
        // Reload shrinks both bounds: TimedOut cools for the new
        // transient (5s, not the built 30s) and a 300s Fallback
        // caps at the new max (10s, not the built 60s). Recorded
        // through a pre-reload clone: bounds are shared.
        h.set_cooldown_bounds(Duration::from_secs(5), Duration::from_secs(10));
        assert_eq!(
            h.cooldown_bounds(),
            (Duration::from_secs(5), Duration::from_secs(10))
        );
        clone.record("p/timed-out", Outcome::TimedOut);
        let remaining = cooling_remaining(&h, "p/timed-out");
        assert!(
            remaining <= Duration::from_secs(5) && remaining > Duration::from_secs(4),
            "shrunk transient applies: {remaining:?}"
        );
        clone.record(
            "p/fallback",
            Outcome::Fallback(Fallback::new(429).with_cooldown(Duration::from_secs(300))),
        );
        let remaining = cooling_remaining(&h, "p/fallback");
        assert!(
            remaining <= Duration::from_secs(10) && remaining > Duration::from_secs(9),
            "shrunk max caps: {remaining:?}"
        );
        // Reload raises max to 600s: the same 300s Fallback now
        // cools in full instead of capping at the built 60s.
        h.set_cooldown_bounds(Duration::from_secs(5), Duration::from_secs(600));
        clone.record(
            "p/raised",
            Outcome::Fallback(Fallback::new(429).with_cooldown(Duration::from_secs(300))),
        );
        let remaining = cooling_remaining(&h, "p/raised");
        assert!(
            remaining <= Duration::from_secs(300) && remaining > Duration::from_secs(60),
            "raised max applies: {remaining:?}"
        );
    }

    #[test]
    fn observed_limit_recorded_and_surfaced_in_snapshot() {
        let h = HealthState::default();
        let limit = ObservedLimit::from_headers(
            vec![
                ("x-ratelimit-limit-requests", "100"),
                ("x-ratelimit-remaining-requests", "0"),
                ("x-ratelimit-reset-requests", "30s"),
            ],
            now_unix_ms(),
        )
        .unwrap();
        h.record_observed_limit("p/m", limit.clone());
        assert_eq!(h.observed_limit("p/m"), Some(limit));
        assert_eq!(h.observed_limit("p/never-seen"), None);

        let snap = h.snapshot();
        let entry = snap.iter().find(|s| s.model == "p/m").unwrap();
        assert_eq!(
            entry.observed_limit.as_ref().unwrap().remaining_requests,
            Some(0)
        );
        assert_eq!(
            entry.observed_limit.as_ref().unwrap().reset_after_ms,
            Some(30_000)
        );
        // A model with no observation reports None (API omits the field).
        h.record("p/other", Outcome::Success);
        let other = h
            .snapshot()
            .into_iter()
            .find(|s| s.model == "p/other")
            .unwrap();
        assert!(other.observed_limit.is_none());
        // No configured RPM limit reports the 0 sentinel, never the
        // tracker's internal unbounded value.
        assert_eq!(other.rpm_limit, 0);
    }

    #[test]
    fn expired_observed_limit_is_not_advertised() {
        // Observed an hour ago with a 30s reset: the window has
        // long reset, so remaining=0 must not be advertised as
        // current state forever.
        let h = HealthState::default();
        let stale = ObservedLimit::from_headers(
            vec![
                ("x-ratelimit-remaining-requests", "0"),
                ("x-ratelimit-reset-requests", "30s"),
            ],
            now_unix_ms().saturating_sub(3_600_000),
        )
        .unwrap();
        h.record_observed_limit("p/m", stale);
        assert_eq!(h.observed_limit("p/m"), None);
        let entry = h.snapshot().into_iter().find(|s| s.model == "p/m").unwrap();
        assert!(entry.observed_limit.is_none());
    }

    #[test]
    fn refund_and_charge_additional_account_per_send() {
        let h = HealthState::default();
        h.set_rpm("p/m", 2, 100);
        let (usability, reservation) = h.reserve_claim("p/m");
        assert!(usability.is_ready());
        let generation = reservation.rpm_generation.expect("slot token");
        // Extra send inside the admitted attempt charges again.
        assert!(h.charge_additional("p/m").is_ok());
        // Window full: a third send must not happen.
        assert!(h.charge_additional("p/m").is_err());
        // A refund carrying a foreign generation frees nothing.
        h.refund_reservation("p/m", generation.wrapping_add(999));
        assert!(
            h.charge_additional("p/m").is_err(),
            "stale refund is a no-op"
        );
        // Refund (a send that never contacted) frees a slot.
        h.refund_reservation("p/m", generation);
        assert!(h.charge_additional("p/m").is_ok());
        let entry = h.snapshot().into_iter().find(|s| s.model == "p/m").unwrap();
        assert_eq!(entry.rpm_used, 2);
        assert_eq!(entry.rpm_limit, 2);
        let reset = entry.rpm_reset_after_ms.expect("window phase knowable");
        assert!(reset > 0 && reset <= 60_000, "reset {reset}");
        // Refunding an unknown model mints no entry.
        h.refund_reservation("p/never-seen", 1);
        assert!(h.snapshot().iter().all(|s| s.model != "p/never-seen"));
    }

    #[test]
    fn rpm_full_reopen_and_canary_transitions_bump_generation_wave95() {
        // Wave 95 batch B: the readiness generation moved
        // on outcome records but not when an RPM window
        // filled/reopened or a half-open canary was
        // claimed/released, so a TTL-cached assignment
        // payload kept answering `ready` for a model the
        // window/breaker had just closed (or `cooling`
        // after a refund reopened it). Only the
        // transitions bump: ordinary bookings inside an
        // open window and blocked reserves do not.
        let h = HealthState::default();
        h.set_rpm("p/m", 2, 100);
        let gen = h.generation();
        let (usability, reservation) = h.reserve_claim("p/m");
        assert!(usability.is_ready());
        assert_eq!(h.generation(), gen, "booking inside an open window");
        let (usability, _) = h.reserve_claim("p/m");
        assert!(usability.is_ready());
        assert!(h.generation() > gen, "window filled: generation moves");
        let gen = h.generation();
        assert!(matches!(h.reserve("p/m"), Usability::RateLimited(_)));
        assert_eq!(h.generation(), gen, "blocked reserve books nothing");
        h.refund_reservation("p/m", reservation.rpm_generation.expect("slot token"));
        assert!(h.generation() > gen, "refund reopened the window");
        let gen = h.generation();
        let extra = h.charge_additional("p/m").expect("extra slot fills window");
        assert!(h.generation() > gen, "charge_additional filled the window");
        let gen = h.generation();
        h.refund_additional("p/m", extra);
        assert!(h.generation() > gen, "refund_additional reopened it");

        // Canary claim/release are readiness transitions
        // for every sibling on the provider.
        let h = half_open_health();
        let gen = h.generation();
        let (usability, reservation) = h.reserve_claim("p/m");
        assert!(usability.is_ready());
        assert!(reservation.claim.is_some(), "canary claimed");
        assert!(h.generation() > gen, "canary claim moves generation");
        let gen = h.generation();
        h.release_probe_claim("p/m", reservation.claim);
        assert!(h.generation() > gen, "canary release moves generation");
    }

    #[test]
    fn routine_success_does_not_bump_generation_wave98() {
        // Wave 98 batch B: every recorded success bumped
        // the readiness generation, so under ordinary chat
        // traffic the assignment/models payload TTL never
        // served — every poll herd recomputed the whole
        // payload (credential judging included) because a
        // routine success on an already-ready member had
        // "moved" readiness. The key pool already bumps
        // transition-only for exactly this reason (wave
        // 95). Only a success that changes readiness
        // bumps: first success, clearing a cooldown/error,
        // or a circuit transition. Failures always bump.
        let h = HealthState::default();
        let gen = h.generation();
        h.record("p/m", Outcome::Success);
        assert!(h.generation() > gen, "first success is a transition");
        let gen = h.generation();
        h.record("p/m", Outcome::Success);
        assert_eq!(
            h.generation(),
            gen,
            "routine success on a ready member must not churn the generation"
        );
        h.record("p/m", Outcome::fallback(503));
        assert!(h.generation() > gen, "failure/cooldown always bumps");
        let gen = h.generation();
        h.record("p/m", Outcome::Success);
        assert!(
            h.generation() > gen,
            "success clearing a cooldown/error is a transition"
        );
        let gen = h.generation();
        h.record("p/m", Outcome::Success);
        assert_eq!(h.generation(), gen, "ready again: routine success is quiet");

        // A canary success closing a half-open breaker is
        // a transition even when the model entry itself is
        // already proven and error-free: clear the entry
        // with a non-canary success first (breaker stays
        // half-open), then the claimed canary's success
        // must still move the generation.
        let h = half_open_health();
        h.record("p/m", Outcome::Success);
        assert_eq!(h.circuit_state("p"), CircuitState::HalfOpen);
        let (usability, reservation) = h.reserve_claim("p/m");
        assert!(usability.is_ready());
        let gen = h.generation();
        h.record_since_claim("p/m", Outcome::Success, None, reservation.claim);
        assert_eq!(h.circuit_state("p"), CircuitState::Closed);
        assert!(
            h.generation() > gen,
            "canary success closing the breaker is a transition"
        );
        let gen = h.generation();
        h.record("p/m", Outcome::Success);
        assert_eq!(h.generation(), gen, "closed and proven: quiet again");
    }

    #[test]
    fn observed_cooldown_bumps_only_when_it_extends_wave98() {
        // Same churn class: proactive pacing re-applied
        // with a shorter/equal window changed nothing but
        // still bumped, invalidating the payload TTL.
        let h = HealthState::default();
        let gen = h.generation();
        h.apply_observed_cooldown("p/m", Duration::from_secs(60));
        assert!(h.generation() > gen, "new pacing window bumps");
        let gen = h.generation();
        h.apply_observed_cooldown("p/m", Duration::from_secs(30));
        assert_eq!(
            h.generation(),
            gen,
            "non-extending pacing must not churn the generation"
        );
        h.apply_observed_cooldown("p/m", Duration::from_secs(90));
        assert!(h.generation() > gen, "extending pacing bumps");
    }

    #[test]
    fn refund_additional_returns_rpm_slot_without_touching_in_flight() {
        // Batch C audit: charge_additional books an RPM slot but
        // does not increment in_flight (the admitted attempt
        // already counted), yet extra-send guards refunded via
        // refund_reservation, which decrements in_flight — the
        // still-running attempt lost its prune protection.
        let h = HealthState::default();
        h.set_rpm("p/m", 2, 100);
        let (usability, _reservation) = h.reserve_claim("p/m");
        assert!(usability.is_ready());
        assert_eq!(h.inner.read()["p/m"].in_flight, 1);
        let extra = h.charge_additional("p/m").expect("extra slot charged");
        assert_eq!(h.inner.read()["p/m"].in_flight, 1);
        // The extra send never dispatched: refunding it frees
        // the RPM slot and leaves the attempt counted.
        h.refund_additional("p/m", extra);
        assert_eq!(
            h.inner.read()["p/m"].in_flight,
            1,
            "extra-send refund must not decrement in_flight"
        );
        assert!(
            h.charge_additional("p/m").is_ok(),
            "refunded RPM slot is reusable"
        );
        // Refunding an unknown model mints no entry.
        h.refund_additional("p/never-seen", 1);
        assert!(h.snapshot().iter().all(|s| s.model != "p/never-seen"));
    }

    #[test]
    fn observed_cooldown_paces_without_error_state() {
        let h = HealthState::new(Duration::from_secs(10), Duration::from_secs(60));
        h.apply_observed_cooldown("p/m", Duration::from_millis(40));
        assert!(matches!(h.reserve("p/m"), Usability::Cooldown(_)));
        let snap = h.snapshot();
        let entry = snap.iter().find(|s| s.model == "p/m").unwrap();
        assert!(entry.is_cooling());
        assert!(
            entry.last_error.is_none(),
            "proactive pacing is not a failure"
        );
        assert_eq!(entry.backoff_level, 0);
        std::thread::sleep(Duration::from_millis(60));
        assert!(h.reserve("p/m").is_ready());
        // Zero duration is a no-op.
        h.apply_observed_cooldown("p/m", Duration::ZERO);
        assert!(h.reserve("p/m").is_ready());
    }

    #[test]
    fn observed_cooldown_never_exceeds_operator_max() {
        // Wave 80 audit: `limits.cooldown.max_ms` states
        // "never longer", but an observed pacing hint was
        // clamped only to the fixed 10-minute ceiling, so
        // a small operator max was exceeded.
        let h = HealthState::new(Duration::from_secs(1), Duration::from_secs(2));
        h.apply_observed_cooldown("p/m", Duration::from_secs(600));
        match h.peek("p/m") {
            Usability::Cooldown(until) => {
                let remaining = until.saturating_duration_since(Instant::now());
                assert!(
                    remaining <= Duration::from_secs(2),
                    "observed cooldown {remaining:?} exceeds operator max 2s"
                );
                assert!(remaining > Duration::from_secs(1), "{remaining:?}");
            }
            other => panic!("expected Cooldown, got {other:?}"),
        }
    }

    #[test]
    fn observed_cooldown_survives_success_record() {
        // Regression: an observed pacing window (upstream said the window
        // is exhausted until its reset) was applied via
        // apply_observed_cooldown, then immediately erased by the
        // driver's Outcome::Success record — so single-key providers were
        // never actually paced. Pacing is information, not failure, and
        // must survive a success.
        let h = HealthState::new(Duration::from_secs(10), Duration::from_secs(60));
        h.apply_observed_cooldown("p/m", Duration::from_secs(30));
        assert!(matches!(h.reserve("p/m"), Usability::Cooldown(_)));
        h.record("p/m", Outcome::Success);
        assert!(
            matches!(h.reserve("p/m"), Usability::Cooldown(_)),
            "observed pacing must survive a Success record"
        );
        assert!(h
            .snapshot()
            .iter()
            .any(|s| s.model == "p/m" && s.is_cooling()));
    }

    #[test]
    fn rpm_reserves_slots_and_blocks_at_margin() {
        let h = HealthState::default();
        h.set_rpm("p/m", 10, 100);
        for _ in 0..10 {
            assert!(h.reserve("p/m").is_ready());
        }
        assert!(matches!(h.reserve("p/m"), Usability::RateLimited(_)));
        assert!(h.reserve("p/other").is_ready());
    }

    fn half_open_health() -> HealthState {
        let h = HealthState::with_circuit_breaker(
            Duration::from_millis(20),
            Duration::from_secs(60),
            2,
            Duration::from_millis(40),
        );
        h.record("p/m", Outcome::fallback(500));
        h.record("p/m", Outcome::fallback(500));
        std::thread::sleep(Duration::from_millis(70));
        assert_eq!(h.circuit_state("p"), CircuitState::HalfOpen);
        h
    }

    #[test]
    fn release_probe_frees_canary_without_a_verdict() {
        let h = half_open_health();
        let (usability, reservation) = h.reserve_claim("p/m");
        assert!(usability.is_ready());
        assert!(!h.reserve("p/m").is_ready(), "single canary");
        // A tokenless (non-owner) release must not free the claim.
        h.release_probe("p/m");
        assert!(!h.reserve("p/m").is_ready(), "non-owner release is a no-op");
        // Neutral release by the owner (abandoned canary): next
        // request may probe, breaker neither closed nor re-opened.
        h.release_probe_claim("p/m", reservation.claim);
        assert_eq!(h.circuit_state("p"), CircuitState::HalfOpen);
        let (usability, reservation) = h.reserve_claim("p/m");
        assert!(usability.is_ready());
        assert!(!h.reserve("p/other").is_ready(), "still single canary");
        h.record_since_claim("p/m", Outcome::Success, None, reservation.claim);
        assert_eq!(h.circuit_state("p"), CircuitState::Closed);
        // Release with no claim outstanding is a no-op.
        h.release_probe_claim("p/m", reservation.claim);
        assert_eq!(h.circuit_state("p"), CircuitState::Closed);
    }

    #[test]
    fn stale_pre_trip_record_does_not_move_half_open_breaker_or_steal_claim() {
        // Attempt A started before the trip; the breaker then
        // tripped, half-opened, and canary B claimed the probe.
        // A's late verdict (success or 5xx) is about the provider
        // as it was: it must neither close/re-open the breaker
        // nor release B's claim.
        for outcome in [Outcome::Success, Outcome::fallback(500)] {
            let h = HealthState::with_circuit_breaker(
                Duration::from_millis(20),
                Duration::from_secs(60),
                2,
                Duration::from_millis(40),
            );
            let a_started = Instant::now();
            std::thread::sleep(Duration::from_millis(2));
            h.record("p/m", Outcome::fallback(500));
            h.record("p/m", Outcome::fallback(500));
            std::thread::sleep(Duration::from_millis(70));
            assert_eq!(h.circuit_state("p"), CircuitState::HalfOpen);
            assert!(h.reserve("p/m").is_ready(), "canary B admitted");
            h.record_since("p/m", outcome, Some(a_started));
            assert_eq!(
                h.circuit_state("p"),
                CircuitState::HalfOpen,
                "stale pre-trip record must not move the half-open breaker"
            );
            assert!(
                !h.reserve("p/other").is_ready(),
                "canary B's claim must survive A's late record"
            );
        }
    }

    #[test]
    fn expired_probe_lease_is_stealable() {
        let h = half_open_health();
        // Shrink the lease for the test (production floor is 60s).
        h.circuits.write().get_mut("p").unwrap().probe_lease = Duration::from_millis(50);
        assert!(h.reserve("p/m").is_ready());
        assert!(!h.reserve("p/m").is_ready(), "lease still live");
        // The canary never records (cancelled route): after the
        // lease, the claim is stealable instead of stranding the
        // provider in HalfOpen forever.
        std::thread::sleep(Duration::from_millis(80));
        let (usability, reservation) = h.reserve_claim("p/m");
        assert!(usability.is_ready(), "expired lease stolen");
        assert!(!h.reserve("p/m").is_ready(), "new claim is exclusive");
        h.record_since_claim("p/m", Outcome::Success, None, reservation.claim);
        assert_eq!(h.circuit_state("p"), CircuitState::Closed);
    }

    #[test]
    fn busy_canary_reports_lease_expiry_not_now() {
        let h = half_open_health();
        assert!(h.reserve("p/m").is_ready());
        match h.reserve("p/m") {
            Usability::Cooldown(until) => {
                assert!(
                    until > Instant::now() + Duration::from_secs(10),
                    "reopen must be the lease expiry, not ~now: {until:?}"
                );
            }
            other => panic!("expected Cooldown, got {other:?}"),
        }
        match h.peek("p/m") {
            Usability::Cooldown(until) => {
                assert!(until > Instant::now() + Duration::from_secs(10));
            }
            other => panic!("expected Cooldown, got {other:?}"),
        }
    }

    #[test]
    fn fallback_cooldown_never_shrinks_a_longer_existing_one() {
        // A 10-minute quota cooldown recorded by one attempt must
        // not be overwritten by a concurrent attempt's 30s
        // transient: cooldown writes are max(existing, new).
        let h = HealthState::new(Duration::from_secs(30), Duration::from_secs(3600));
        h.record(
            "p/m",
            Outcome::Fallback(
                vibe_router_core::Fallback::new(429).with_cooldown(Duration::from_secs(600)),
            ),
        );
        h.record("p/m", Outcome::fallback(503));
        match h.peek("p/m") {
            Usability::Cooldown(until) => assert!(
                until > Instant::now() + Duration::from_secs(500),
                "long cooldown shrunk: {until:?}"
            ),
            other => panic!("expected Cooldown, got {other:?}"),
        }
        // And a longer new cooldown still extends a shorter one.
        let h2 = HealthState::new(Duration::from_secs(30), Duration::from_secs(3600));
        h2.record("p/m", Outcome::fallback(503));
        h2.record(
            "p/m",
            Outcome::Fallback(
                vibe_router_core::Fallback::new(429).with_cooldown(Duration::from_secs(600)),
            ),
        );
        match h2.peek("p/m") {
            Usability::Cooldown(until) => {
                assert!(until > Instant::now() + Duration::from_secs(500))
            }
            other => panic!("expected Cooldown, got {other:?}"),
        }
    }

    #[test]
    fn non_5xx_outcomes_reset_consecutive_failure_count() {
        // 503, 503, 400, 503 must not trip a "3 consecutive"
        // breaker: the 400 proves the provider answered.
        let h = HealthState::with_circuit_breaker(
            Duration::from_millis(1),
            Duration::from_secs(60),
            3,
            Duration::from_secs(30),
        );
        h.record("p/m", Outcome::fallback(503));
        h.record("p/m", Outcome::fallback(503));
        h.record("p/m", Outcome::ClientError { status: 400 });
        h.record("p/m", Outcome::fallback(503));
        assert_eq!(h.circuit_state("p"), CircuitState::Closed);
        // 429 likewise: rate-limited is not down.
        h.record("p/m", Outcome::fallback(503));
        h.record("p/m", Outcome::fallback(429));
        h.record("p/m", Outcome::fallback(503));
        h.record("p/m", Outcome::fallback(503));
        assert_eq!(h.circuit_state("p"), CircuitState::Closed);
        // Three genuinely consecutive 5xx still trip it.
        h.record("p/m", Outcome::fallback(503));
        assert_eq!(h.circuit_state("p"), CircuitState::Open);
    }

    #[test]
    fn half_open_canary_429_or_400_closes_the_breaker() {
        // The canary verdict "provider answered" (429 or 400)
        // closes the breaker instead of leaving it HalfOpen,
        // serialising the provider one probe at a time.
        for outcome in [Outcome::fallback(429), Outcome::ClientError { status: 400 }] {
            let h = half_open_health();
            let (usability, reservation) = h.reserve_claim("p/m");
            assert!(usability.is_ready(), "canary admitted");
            h.record_since_claim("p/m", outcome, None, reservation.claim);
            assert_eq!(
                h.circuit_state("p"),
                CircuitState::Closed,
                "liveness verdict closes the breaker"
            );
        }
    }

    #[test]
    fn stale_success_does_not_clear_newer_cooldown_or_breaker() {
        // Attempt A starts, attempt B records a 429 cooldown,
        // then A succeeds late: B's verdict stands.
        let h = HealthState::new(Duration::from_secs(30), Duration::from_secs(3600));
        let a_started = Instant::now();
        std::thread::sleep(Duration::from_millis(2));
        h.record(
            "p/m",
            Outcome::Fallback(
                vibe_router_core::Fallback::new(429).with_cooldown(Duration::from_secs(600)),
            ),
        );
        h.record_since("p/m", Outcome::Success, Some(a_started));
        assert!(
            matches!(h.peek("p/m"), Usability::Cooldown(_)),
            "newer cooldown must survive a stale success"
        );
        // A success whose attempt started after the cooldown
        // still clears it.
        let later = Instant::now();
        h.record_since("p/m", Outcome::Success, Some(later));
        assert!(h.peek("p/m").is_ready());

        // Breaker: trip after A started; A's late success and
        // late 5xx neither close nor extend the trip.
        let h = HealthState::with_circuit_breaker(
            Duration::from_millis(1),
            Duration::from_secs(60),
            2,
            Duration::from_secs(30),
        );
        let a_started = Instant::now();
        std::thread::sleep(Duration::from_millis(2));
        h.record("p/m", Outcome::fallback(500));
        h.record("p/m", Outcome::fallback(500));
        assert_eq!(h.circuit_state("p"), CircuitState::Open);
        let tripped_until = match h.peek("p/other") {
            Usability::Cooldown(t) => t,
            other => panic!("expected Cooldown, got {other:?}"),
        };
        h.record_since("p/m", Outcome::Success, Some(a_started));
        assert_eq!(
            h.circuit_state("p"),
            CircuitState::Open,
            "stale success must not close a breaker tripped after it started"
        );
        h.record_since("p/m", Outcome::fallback(500), Some(a_started));
        match h.peek("p/other") {
            Usability::Cooldown(t) => {
                assert_eq!(t, tripped_until, "stale failure must not extend the trip")
            }
            other => panic!("expected Cooldown, got {other:?}"),
        }
    }

    #[test]
    fn rpm_reload_preserves_window_and_removal_stops_enforcing() {
        let h = HealthState::default();
        h.set_rpm("p/m", 2, 100);
        assert!(h.reserve("p/m").is_ready());
        assert!(h.reserve("p/m").is_ready());
        assert!(!h.reserve("p/m").is_ready(), "window full");
        // Reload re-applies the identical limit: no refund.
        h.set_rpm("p/m", 2, 100);
        assert!(
            !h.reserve("p/m").is_ready(),
            "identical reload must not refund the RPM window"
        );
        // Raising the limit keeps the count: one more slot, then full.
        h.set_rpm("p/m", 3, 100);
        assert!(h.reserve("p/m").is_ready());
        assert!(!h.reserve("p/m").is_ready());
        // Removing the limit from config stops enforcement.
        h.replace_rate_limits(&HashMap::new());
        assert!(
            h.reserve("p/m").is_ready(),
            "removed limit must not enforce"
        );
        assert!(h.reserve("p/m").is_ready());
        // replace_rate_limits with the same set preserves counts.
        let mut desired = HashMap::new();
        desired.insert("p/n".to_string(), (1, 100));
        h.replace_rate_limits(&desired);
        assert!(h.reserve("p/n").is_ready());
        assert!(!h.reserve("p/n").is_ready());
        h.replace_rate_limits(&desired);
        assert!(
            !h.reserve("p/n").is_ready(),
            "unchanged limit keeps its window count across reload"
        );
    }

    #[test]
    fn peek_does_not_touch_last_touched() {
        let h = HealthState::default();
        assert_eq!(h.last_touched("p/m"), None, "no entry yet");
        assert!(h.peek("p/m").is_ready());
        assert_eq!(h.last_touched("p/m"), None, "peek creates no entry");
        h.record("p/m", Outcome::Success);
        let touched = h.last_touched("p/m").expect("record touches");
        std::thread::sleep(Duration::from_millis(5));
        assert!(h.peek("p/m").is_ready());
        let _ = h.snapshot();
        let _ = h.backoff_level("p/m");
        assert_eq!(
            h.last_touched("p/m"),
            Some(touched),
            "read-only peeks must not touch"
        );
        assert!(h.reserve("p/m").is_ready());
        assert!(h.last_touched("p/m").unwrap() > touched, "reserve touches");
    }

    #[test]
    fn peek_does_not_consume_slots() {
        let h = HealthState::default();
        h.set_rpm("p/m", 2, 100);
        assert!(h.peek("p/m").is_ready());
        assert!(h.reserve("p/m").is_ready());
        assert!(h.reserve("p/m").is_ready());
        assert!(!h.reserve("p/m").is_ready());
        assert!(matches!(h.peek("p/m"), Usability::RateLimited(_)));
    }

    #[test]
    fn reopen_is_max_of_blockers_not_first_blocker() {
        // Wave 81 batch B: peek/reserve/charge_retry
        // returned the first blocker (circuit, then
        // cooldown, then RPM), so a 5s cooldown masked a
        // 60s RPM window and Retry-After promised a
        // reopen that was still rate-limited. The reopen
        // is the max instant; RateLimited when RPM is
        // that max.
        let remaining = |u: Usability| match u {
            Usability::Cooldown(t) | Usability::RateLimited(t) => {
                t.saturating_duration_since(Instant::now())
            }
            Usability::Ready => Duration::ZERO,
        };
        // RPM window ~60s over a 5s cooldown.
        let h = HealthState::new(Duration::from_secs(30), Duration::from_secs(120));
        h.set_rpm("p/m", 1, 100);
        assert!(h.reserve("p/m").is_ready());
        h.record(
            "p/m",
            Outcome::Fallback(Fallback::new(429).with_cooldown(Duration::from_secs(5))),
        );
        let peeked = h.peek("p/m");
        assert!(
            matches!(peeked, Usability::RateLimited(_)),
            "RPM is the max blocker: {peeked:?}"
        );
        assert!(remaining(peeked) > Duration::from_secs(50), "{peeked:?}");
        let (usability, reservation) = h.reserve_claim("p/m");
        assert!(
            matches!(usability, Usability::RateLimited(_)),
            "{usability:?}"
        );
        assert!(remaining(usability) > Duration::from_secs(50));
        assert_eq!(reservation.claim, None);
        let reopen = h.charge_retry("p/m", None, true).expect_err("blocked");
        assert!(
            reopen.saturating_duration_since(Instant::now()) > Duration::from_secs(50),
            "charge_retry reports the RPM reopen"
        );

        // Short circuit trip over a long cooldown.
        let h = HealthState::with_circuit_breaker(
            Duration::from_secs(30),
            Duration::from_secs(120),
            1,
            Duration::from_secs(5),
        );
        h.record(
            "p/m",
            Outcome::Fallback(Fallback::new(500).with_cooldown(Duration::from_secs(60))),
        );
        assert_eq!(h.circuit_state("p"), CircuitState::Open);
        let peeked = h.peek("p/m");
        assert!(matches!(peeked, Usability::Cooldown(_)), "{peeked:?}");
        assert!(
            remaining(peeked) > Duration::from_secs(50),
            "cooldown outlasts the circuit: {peeked:?}"
        );
        let (usability, _) = h.reserve_claim("p/m");
        assert!(
            remaining(usability) > Duration::from_secs(50),
            "{usability:?}"
        );
        let reopen = h.charge_retry("p/m", None, true).expect_err("blocked");
        assert!(reopen.saturating_duration_since(Instant::now()) > Duration::from_secs(50));
    }

    #[test]
    fn half_open_blocked_reserve_consumes_no_canary() {
        // A half-open breaker whose model is also
        // cooldown/RPM blocked: the blocked reserve and
        // charge_retry claim nothing, report the max
        // reopen, and the canary is still there once the
        // model blockers clear.
        let h = HealthState::with_circuit_breaker(
            Duration::from_millis(20),
            Duration::from_secs(120),
            1,
            Duration::from_millis(40),
        );
        h.record("p/m", Outcome::fallback(500));
        assert_eq!(h.circuit_state("p"), CircuitState::Open);
        std::thread::sleep(Duration::from_millis(70));
        assert_eq!(h.circuit_state("p"), CircuitState::HalfOpen);
        // Fill the RPM window without claiming the canary,
        // and add a shorter model cooldown.
        h.set_rpm("p/m", 1, 100);
        assert!(h.charge_additional("p/m").is_ok());
        h.inner.write().get_mut("p/m").unwrap().cooldown_until =
            Some(Instant::now() + Duration::from_secs(5));
        let peeked = h.peek("p/m");
        assert!(
            matches!(peeked, Usability::RateLimited(_)),
            "max blocker wins in half-open too: {peeked:?}"
        );
        let (usability, reservation) = h.reserve_claim("p/m");
        assert!(
            matches!(usability, Usability::RateLimited(_)),
            "{usability:?}"
        );
        assert_eq!(reservation.claim, None, "blocked reserve claims nothing");
        assert!(h.charge_retry("p/m", None, true).is_err());
        // Clear the model blockers: the canary is intact.
        h.inner.write().get_mut("p/m").unwrap().cooldown_until = None;
        h.replace_rate_limits(&HashMap::new());
        let (usability, reservation) = h.reserve_claim("p/m");
        assert!(usability.is_ready(), "{usability:?}");
        assert!(reservation.claim.is_some(), "canary still claimable");
    }

    // -- pruning ---------------------------------------------------

    /// Health with a 1h prune age (2*60s max cooldown, floored).
    fn prune_health() -> HealthState {
        HealthState::new(Duration::from_secs(30), Duration::from_secs(60))
    }

    fn backdate_entry(h: &HealthState, model: &str, idle: Duration) {
        h.inner.write().get_mut(model).unwrap().last_touched = Instant::now() - idle;
    }

    fn backdate_circuit(h: &HealthState, provider: &str, idle: Duration) {
        h.circuits.write().get_mut(provider).unwrap().last_touched = Instant::now() - idle;
    }

    #[test]
    fn prune_removes_stale_idle_entry_and_keeps_fresh() {
        let h = prune_health();
        h.record("old/m", Outcome::Success);
        h.record("fresh/m", Outcome::Success);
        backdate_entry(&h, "old/m", Duration::from_secs(2 * 60 * 60));
        assert_eq!(h.prune(), 1, "only the stale entry goes");
        assert!(h.last_touched("old/m").is_none());
        assert!(h.last_touched("fresh/m").is_some(), "fresh entry kept");
        // A pruned model is simply never-seen again: reservable.
        assert!(h.reserve("old/m").is_ready());
    }

    #[test]
    fn prune_keeps_active_cooldown_and_rpm_pinned_entries() {
        let h = prune_health();
        // Active cooldown (either slot protects): failure cooldown
        // capped at max_cooldown=60s, still active at prune time.
        h.record(
            "cooling/m",
            Outcome::Fallback(Fallback::new(503).with_cooldown(Duration::from_secs(60))),
        );
        // Observed pacing cooldown slot.
        h.apply_observed_cooldown("paced/m", Duration::from_secs(60));
        // Configured RPM limit: pinned, pruning must not delete config.
        h.set_rpm("pinned/m", 100, 90);
        h.record("pinned/m", Outcome::Success);
        for m in ["cooling/m", "paced/m", "pinned/m"] {
            backdate_entry(&h, m, Duration::from_secs(2 * 60 * 60));
        }
        assert_eq!(h.prune(), 0, "protected entries all survive");
        for m in ["cooling/m", "paced/m", "pinned/m"] {
            assert!(h.last_touched(m).is_some(), "{m} kept");
        }
        // The pinned limit still enforces after the prune pass.
        let snap = h.snapshot();
        let pinned = snap.iter().find(|e| e.model == "pinned/m").unwrap();
        assert_eq!(pinned.rpm_limit, 90, "90% of configured 100");
    }

    #[test]
    fn prune_circuit_rules() {
        let h = prune_health();
        // Closed, zero failures, stale: pruned.
        h.record("gone/m", Outcome::Success);
        // Closed but carrying consecutive failures (below the
        // trip threshold), stale: pruned — 1-2 failures against a
        // client-minted provider must not pin the circuit forever.
        h.record("failing/m", Outcome::fallback(503));
        // Open with the trip still in effect: kept however stale
        // last_touched looks.
        h.trip_circuit("open", Some(Duration::from_secs(3600)));
        // Open but the trip expired long ago and nothing returned
        // for the canary: pruned.
        h.trip_circuit("expired", Some(Duration::from_secs(1)));
        // HalfOpen with a live probe lease: kept.
        h.record("probing/m", Outcome::Success);
        {
            let mut cg = h.circuits.write();
            let cb = cg.get_mut("probing").unwrap();
            cb.state = CircuitState::HalfOpen;
            cb.claim_probe(999);
        }
        // HalfOpen with no probe claimed, stale: pruned.
        h.record("halfopen/m", Outcome::Success);
        h.circuits.write().get_mut("halfopen").unwrap().state = CircuitState::HalfOpen;
        // Fresh closed circuit: kept.
        h.record("fresh/m", Outcome::Success);
        for provider in ["gone", "failing", "open", "expired", "probing", "halfopen"] {
            backdate_circuit(&h, provider, Duration::from_secs(2 * 60 * 60));
        }
        // The expired trip really is in the past.
        h.circuits.write().get_mut("expired").unwrap().tripped_until =
            Some(Instant::now() - Duration::from_secs(3600));
        h.prune();
        let providers: Vec<String> = h
            .circuit_snapshots()
            .into_iter()
            .map(|c| c.provider)
            .collect();
        for pruned in ["gone", "failing", "expired", "halfopen"] {
            assert!(
                !providers.contains(&pruned.to_string()),
                "stale {pruned} circuit pruned: {providers:?}"
            );
        }
        for kept in ["open", "probing", "fresh"] {
            assert!(
                providers.contains(&kept.to_string()),
                "{kept} kept: {providers:?}"
            );
        }
    }

    #[test]
    fn snapshot_capped_selects_active_first_inside_lock_wave92() {
        // Wave 92 batch B: admin polls cloned every tracked
        // entry and capped afterwards. The capped snapshot
        // selects cooling/degraded/in-flight first inside
        // the lock and reports the exact total.
        let h = HealthState::default();
        for m in ["a/quiet1", "a/quiet2", "a/quiet3"] {
            h.record(m, Outcome::Success);
        }
        h.record("y/cooling", Outcome::fallback(503));
        h.record("z/degraded", Outcome::fallback(503));
        h.inner
            .write()
            .get_mut("z/degraded")
            .unwrap()
            .cooldown_until = None;
        let (selected, total) = h.snapshot_capped(2);
        assert_eq!(total, 5);
        let names: Vec<&str> = selected.iter().map(|m| m.model.as_str()).collect();
        assert_eq!(names, ["y/cooling", "z/degraded"], "active kept over quiet");
        // Provider summary agrees with the snapshot words.
        let summaries = h.provider_summaries(&["a", "y", "z", "absent"]);
        assert_eq!(summaries["a"].healthy, 3);
        assert_eq!(summaries["y"].cooling, 1);
        assert_eq!(summaries["z"].degraded, 1);
        assert!(!summaries.contains_key("absent"));
        // Circuits: non-closed first under the cap.
        h.trip_circuit("zzz", Some(Duration::from_secs(3600)));
        let (circuits, circuit_total) = h.circuit_snapshots_capped(1);
        assert!(circuit_total >= 2);
        assert_eq!(circuits.len(), 1);
        assert_eq!(circuits[0].provider, "zzz");
        assert_ne!(circuits[0].state, "closed");
    }

    #[test]
    fn prune_reaps_backed_off_entry_once_cooldown_expired_and_stale() {
        // Regression: backoff_level != 0 used to pin an entry
        // forever, so a client minting distinct model names and
        // drawing one 429 each grew the map without bound.
        let h = prune_health();
        h.record(
            "backoff/m",
            Outcome::Fallback(Fallback::new(429).with_backoff(3)),
        );
        // Cooldown still active: kept even when backdated.
        backdate_entry(&h, "backoff/m", Duration::from_secs(2 * 60 * 60));
        assert_eq!(h.prune(), 0, "active cooldown protects the entry");
        assert_eq!(h.backoff_level("backoff/m"), 3);
        // Cooldown expired + untouched past the prune age: reaped,
        // and the level is forgotten (documented tradeoff).
        h.inner.write().get_mut("backoff/m").unwrap().cooldown_until =
            Some(Instant::now() - Duration::from_secs(3600));
        assert_eq!(h.prune(), 1, "stale backed-off entry reaped");
        assert!(h.last_touched("backoff/m").is_none());
        assert_eq!(h.backoff_level("backoff/m"), 0);
        // A recently touched backed-off entry is not reaped: the
        // level resumes for a model still in use.
        h.record(
            "active/m",
            Outcome::Fallback(Fallback::new(429).with_backoff(2)),
        );
        h.inner.write().get_mut("active/m").unwrap().cooldown_until = None;
        assert_eq!(h.prune(), 0, "fresh backed-off entry kept");
        assert_eq!(h.backoff_level("active/m"), 2);
    }

    #[test]
    fn insert_paths_trigger_amortized_sweep() {
        // Regression: several insert paths (charge_additional,
        // observed-limit/cooldown records, provider latency,
        // circuit_state/trip) never ran maybe_prune, so growth
        // through them alone was never reaped on the request path.
        let h = prune_health();
        {
            let mut g = h.inner.write();
            for i in 0..(PRUNE_MAP_THRESHOLD + 10) {
                g.insert(
                    format!("minted/m{i:05}"),
                    Entry {
                        last_touched: Instant::now() - Duration::from_secs(2 * 60 * 60),
                        ..Entry::default()
                    },
                );
            }
        }
        let before = h.inner.read().len();
        // charge_additional is an insert path that used to skip
        // the sweep entirely.
        assert!(h.charge_additional("trigger/m").is_ok());
        assert!(
            h.inner.read().len() < before,
            "charge_additional swept stale entries"
        );
    }

    #[test]
    fn amortized_sweep_only_over_threshold_and_bounded() {
        let h = prune_health();
        // Below the threshold, stale entries are left alone by the
        // request path (no scan per request for a small map).
        h.record("stale/m", Outcome::Success);
        backdate_entry(&h, "stale/m", Duration::from_secs(2 * 60 * 60));
        assert!(h.reserve("other/m").is_ready());
        assert!(
            h.last_touched("stale/m").is_some(),
            "no sweep below the threshold"
        );

        // Grow past the threshold with stale entries (minted
        // directly, as passthrough names would), then one reserve
        // sweeps a bounded slice — some pruned, not all: the work
        // per request is capped at PRUNE_SLICE examinations.
        {
            let mut g = h.inner.write();
            for i in 0..(PRUNE_MAP_THRESHOLD + 100) {
                let e = Entry {
                    last_touched: Instant::now() - Duration::from_secs(2 * 60 * 60),
                    ..Entry::default()
                };
                g.insert(format!("minted/m{i:05}"), e);
            }
        }
        let before = h.inner.read().len();
        assert!(h.reserve("trigger/m").is_ready());
        let after = h.inner.read().len();
        let removed = before + 1 - after; // +1: trigger/m itself
        assert!(removed > 0, "sweep pruned stale entries over threshold");
        assert!(
            removed <= PRUNE_SLICE,
            "sweep is bounded: removed {removed} > slice {PRUNE_SLICE}"
        );
        // Repeated request-path calls keep walking the map via the
        // cursor until the stale bulk is gone.
        for _ in 0..64 {
            if h.inner.read().len() <= PRUNE_MAP_THRESHOLD {
                break;
            }
            h.record("trigger/m", Outcome::Success);
        }
        assert!(
            h.inner.read().len() <= PRUNE_MAP_THRESHOLD,
            "cursor sweeps eventually reap the stale bulk"
        );
    }

    #[test]
    fn evidence_never_observed_then_success_then_failure() {
        let h = HealthState::default();
        // Never seen: ready usability, no evidence, and the read
        // mints no entry.
        let e = h.evidence("p/m");
        assert!(matches!(e.usability, Usability::Ready));
        assert_eq!(e.last_success_age, None);
        assert_eq!(e.last_error, None);
        assert_eq!(e.cooldown_remaining, None);
        assert!(h.last_touched("p/m").is_none(), "evidence must not mint");

        h.record("p/m", Outcome::Success);
        let e = h.evidence("p/m");
        assert!(e.last_success_age.is_some(), "success observed");
        assert_eq!(e.last_error, None);

        // Failure after success: cooling, error shown, last
        // success retained (it is history, not a present claim).
        h.record("p/m", Outcome::fallback(503));
        let e = h.evidence("p/m");
        assert!(matches!(e.usability, Usability::Cooldown(_)));
        assert!(e.cooldown_remaining.is_some_and(|d| !d.is_zero()));
        assert_eq!(e.last_error.map(|(status, _)| status), Some(503));
        assert!(e.last_success_age.is_some());
    }

    #[test]
    fn evidence_many_matches_evidence_per_model_wave93() {
        // Wave 93 batch B: assignment snapshots judge the
        // whole catalog under one lock set; the batched
        // verdicts must equal the per-model reads across
        // ready / cooling / never-observed members,
        // duplicates included, and mint nothing.
        let h = HealthState::default();
        h.record("p/ok", Outcome::Success);
        h.record("p/down", Outcome::fallback(503));
        h.record("q/ok", Outcome::Success);
        let models = ["p/ok", "p/down", "p/never", "q/ok", "p/ok"];
        let batch = h.evidence_many(&models);
        assert_eq!(batch.len(), models.len());
        for (model, batched) in models.iter().zip(&batch) {
            let single = h.evidence(model);
            assert_eq!(
                std::mem::discriminant(&batched.usability),
                std::mem::discriminant(&single.usability),
                "{model} usability"
            );
            assert_eq!(
                batched.last_success_age.is_some(),
                single.last_success_age.is_some(),
                "{model} success evidence"
            );
            assert_eq!(
                batched.last_error.map(|(status, _)| status),
                single.last_error.map(|(status, _)| status),
                "{model} error evidence"
            );
            assert_eq!(
                batched.cooldown_remaining.is_some(),
                single.cooldown_remaining.is_some(),
                "{model} cooldown evidence"
            );
        }
        assert!(h.last_touched("p/never").is_none(), "batch must not mint");
        assert!(h.evidence_many(&[]).is_empty());
    }

    #[test]
    fn evidence_after_cooldown_expiry_shows_error_without_success() {
        // Tiny transient so the cooldown lapses within the test.
        let h = HealthState::new(Duration::from_millis(1), Duration::from_secs(60));
        h.record("p/m", Outcome::fallback(502));
        std::thread::sleep(Duration::from_millis(10));
        let e = h.evidence("p/m");
        assert!(matches!(e.usability, Usability::Ready), "cooldown expired");
        assert_eq!(e.cooldown_remaining, None);
        assert_eq!(e.last_success_age, None, "never observed succeeding");
        assert_eq!(
            e.last_error.map(|(status, _)| status),
            Some(502),
            "the failure is still the evidence on record"
        );
    }

    #[test]
    fn health_word_never_calls_a_just_failed_provider_healthy() {
        // Tiny transient so the 503 cooldown lapses within the
        // test: the rehearsal case — one 503, circuit still
        // closed (below threshold), cooldown expired — used to
        // read "healthy" because an entry merely existed.
        let h = HealthState::new(Duration::from_millis(1), Duration::from_secs(60));
        h.record("bad/m", Outcome::fallback(503));
        std::thread::sleep(Duration::from_millis(10));
        let snap = h.snapshot();
        let bad = snap.iter().find(|s| s.model == "bad/m").unwrap();
        assert!(!bad.is_cooling(), "cooldown lapsed");
        assert_eq!(bad.health_word(), "degraded");
        assert_eq!(
            h.circuit_snapshots()
                .iter()
                .find(|c| c.provider == "bad")
                .map(|c| c.consecutive_failures),
            Some(1),
            "one failure, circuit closed — still not healthy"
        );

        // A success after the failure is what earns "healthy".
        h.record("bad/m", Outcome::Success);
        let snap = h.snapshot();
        assert_eq!(
            snap.iter()
                .find(|s| s.model == "bad/m")
                .unwrap()
                .health_word(),
            "healthy"
        );

        // Bookkeeping alone (a reserve) observes nothing.
        let h = HealthState::default();
        assert!(h.reserve("never/m").is_ready());
        let snap = h.snapshot();
        assert_eq!(
            snap.iter()
                .find(|s| s.model == "never/m")
                .unwrap()
                .health_word(),
            "unknown"
        );

        // A client error alone is not a provider fault, and not
        // a success either.
        h.record("never/m", Outcome::ClientError { status: 400 });
        let snap = h.snapshot();
        assert_eq!(
            snap.iter()
                .find(|s| s.model == "never/m")
                .unwrap()
                .health_word(),
            "unknown"
        );
    }

    #[test]
    fn health_word_model_gone_and_auth_dead_stay_degraded() {
        // Wave-32 honesty: terminal candidate faults (model-gone
        // 404, invalid-model 400 fallback, auth-dead 401
        // failover-no-cooldown) must read not-healthy with the
        // status as reason, even after cooldown lapses and even
        // with an older success on record. A generic client 400
        // must not degrade a proven-healthy model.
        let h = HealthState::new(Duration::from_millis(1), Duration::from_secs(60));
        for (model, outcome) in [
            ("gone/m", Outcome::fallback(404)),
            ("alias/m", Outcome::fallback(400)),
            ("dead/m", Outcome::FailoverNoCooldown { status: 401 }),
        ] {
            h.record(model, Outcome::Success);
            h.record(model, outcome);
        }
        std::thread::sleep(Duration::from_millis(10));
        let snap = h.snapshot();
        for model in ["gone/m", "alias/m", "dead/m"] {
            let entry = snap.iter().find(|s| s.model == model).unwrap();
            assert!(!entry.is_cooling(), "{model} cooldown lapsed");
            assert_eq!(entry.health_word(), "degraded", "{model}");
            assert!(
                entry.last_error.as_ref().is_some_and(|e| e.provider_fault),
                "{model} reason is a provider fault"
            );
        }
        // Generic client 400 after a success: still healthy.
        h.record("ok/m", Outcome::Success);
        h.record("ok/m", Outcome::ClientError { status: 400 });
        let snap = h.snapshot();
        let ok = snap.iter().find(|s| s.model == "ok/m").unwrap();
        assert_eq!(ok.health_word(), "healthy");
        assert_eq!(ok.last_error.as_ref().map(|e| e.status), Some(400));
    }

    #[test]
    fn stolen_canary_success_still_closes_the_breaker() {
        // The probe lease (60s in production) is shorter than a
        // normal canary stream (request budget 180s): the lease
        // expires mid-generation, a second request steals the
        // claim, and the original canary's eventual success used
        // to be discarded for not owning the claim — under steady
        // traffic with >lease generations the breaker never
        // closed and throughput stayed capped at one probe per
        // lease. A success is a success, whoever's claim is live.
        let h = half_open_health();
        h.circuits.write().get_mut("p").unwrap().probe_lease = Duration::from_millis(50);
        let a_started = Instant::now();
        let (usability, a) = h.reserve_claim("p/m");
        assert!(usability.is_ready(), "canary A admitted");
        std::thread::sleep(Duration::from_millis(80));
        let (usability, b) = h.reserve_claim("p/m");
        assert!(usability.is_ready(), "lease expired: B steals the claim");
        assert_ne!(a.claim, b.claim);
        // A finishes successfully after the steal: breaker closes.
        h.record_since_claim("p/m", Outcome::Success, Some(a_started), a.claim);
        assert_eq!(
            h.circuit_state("p"),
            CircuitState::Closed,
            "stolen canary's success must close the breaker"
        );

        // Same, but B's failure re-opens first: A's later success
        // (attempt started before that re-trip) still closes —
        // it completed after the failure, so it is the fresher
        // evidence about the provider.
        let h = half_open_health();
        h.circuits.write().get_mut("p").unwrap().probe_lease = Duration::from_millis(50);
        let a_started = Instant::now();
        let (_, a) = h.reserve_claim("p/m");
        std::thread::sleep(Duration::from_millis(80));
        let (_, b) = h.reserve_claim("p/m");
        h.record_since_claim("p/m", Outcome::fallback(500), None, b.claim);
        assert_eq!(h.circuit_state("p"), CircuitState::Open, "B re-opened");
        h.record_since_claim("p/m", Outcome::Success, Some(a_started), a.claim);
        assert_eq!(
            h.circuit_state("p"),
            CircuitState::Closed,
            "A's success completing after B's failure closes the breaker"
        );
    }

    #[test]
    fn stolen_canary_failure_defers_to_live_probe_but_reopens_without_one() {
        // Failure verdict from a stolen owner: while a fresher
        // probe is live, the stale failure defers to it (the
        // probe's verdict decides; no double-count, no stealing
        // the claim back). With no live probe — the stealer
        // released neutrally — the failure is the only verdict
        // there is and must re-open.
        let h = half_open_health();
        h.circuits.write().get_mut("p").unwrap().probe_lease = Duration::from_millis(50);
        let (_, a) = h.reserve_claim("p/m");
        std::thread::sleep(Duration::from_millis(80));
        let (_, b) = h.reserve_claim("p/m");
        h.record_since_claim("p/m", Outcome::fallback(500), None, a.claim);
        assert_eq!(
            h.circuit_state("p"),
            CircuitState::HalfOpen,
            "stale failure defers to the live probe"
        );
        assert!(
            !h.reserve("p/other").is_ready(),
            "B's claim survives A's stale failure"
        );
        h.record_since_claim("p/m", Outcome::fallback(500), None, b.claim);
        assert_eq!(
            h.circuit_state("p"),
            CircuitState::Open,
            "B's failure re-opens"
        );

        let h = half_open_health();
        h.circuits.write().get_mut("p").unwrap().probe_lease = Duration::from_millis(50);
        let (_, a) = h.reserve_claim("p/m");
        std::thread::sleep(Duration::from_millis(80));
        let (_, b) = h.reserve_claim("p/m");
        // B abandons neutrally (client disconnect): no live probe.
        h.release_probe_claim("p/m", b.claim);
        h.record_since_claim("p/m", Outcome::fallback(500), None, a.claim);
        assert_eq!(
            h.circuit_state("p"),
            CircuitState::Open,
            "with no live probe, the stolen canary's failure re-opens"
        );
    }

    #[test]
    fn prune_keeps_circuit_with_claimed_probe_past_its_lease() {
        // A canary attempt can run far longer than the prune age
        // (a >1h stream): its lease expired long ago and
        // last_touched is the claim instant, so pruning evicted
        // the circuit mid-flight and the canary's failure then
        // recreated a Closed breaker at failures=1 instead of
        // re-opening. A claimed probe protects the circuit for a
        // bounded window; a truly abandoned claim still prunes.
        let h = half_open_health();
        let (_, reservation) = h.reserve_claim("p/m");
        {
            let mut cg = h.circuits.write();
            let cb = cg.get_mut("p").unwrap();
            cb.last_touched = Instant::now() - Duration::from_secs(2 * 60 * 60);
            cb.half_open_probe_since = Some(Instant::now() - Duration::from_secs(2 * 60 * 60));
        }
        h.prune();
        assert_eq!(
            h.circuit_state("p"),
            CircuitState::HalfOpen,
            "claimed-probe circuit must survive pruning past the lease"
        );
        h.record_since_claim("p/m", Outcome::fallback(500), None, reservation.claim);
        assert_eq!(
            h.circuit_state("p"),
            CircuitState::Open,
            "the long canary's failure re-opens instead of recreating Closed"
        );

        // Abandoned claim (no verdict for over a day): prunable.
        let h = half_open_health();
        let _ = h.reserve_claim("p/m");
        {
            let mut cg = h.circuits.write();
            let cb = cg.get_mut("p").unwrap();
            cb.last_touched = Instant::now() - Duration::from_secs(25 * 60 * 60);
            cb.half_open_probe_since = Some(Instant::now() - Duration::from_secs(25 * 60 * 60));
        }
        h.prune();
        assert!(
            h.circuit_snapshots().iter().all(|c| c.provider != "p"),
            "abandoned claim eventually prunes"
        );
    }

    #[test]
    fn prune_keeps_entry_with_an_attempt_in_flight() {
        // Same eviction, entry side: a reserve whose attempt is
        // still running past the prune age must not lose its
        // entry (backoff/cooldown bookkeeping) mid-flight.
        let h = prune_health();
        assert!(h.reserve("p/m").is_ready());
        backdate_entry(&h, "p/m", Duration::from_secs(2 * 60 * 60));
        h.prune();
        assert!(
            h.last_touched("p/m").is_some(),
            "entry with an attempt in flight survives pruning"
        );
        // Once the outcome records, the attempt is done and the
        // entry prunes normally once stale again.
        h.record("p/m", Outcome::Success);
        backdate_entry(&h, "p/m", Duration::from_secs(2 * 60 * 60));
        h.prune();
        assert!(h.last_touched("p/m").is_none(), "finished entry prunes");
    }

    #[test]
    fn stale_fallback_does_not_downgrade_backoff_or_last_error() {
        // Attempt A starts; attempt B records a fresher 429 at
        // backoff level 3; A's stale fallback then used to
        // overwrite both unconditionally (level 1, error 503).
        let h = HealthState::new(Duration::from_millis(1), Duration::from_secs(60));
        let a_started = Instant::now();
        std::thread::sleep(Duration::from_millis(2));
        h.record("p/m", Outcome::Fallback(Fallback::new(429).with_backoff(3)));
        h.record_since(
            "p/m",
            Outcome::Fallback(Fallback::new(503).with_backoff(1)),
            Some(a_started),
        );
        assert_eq!(h.backoff_level("p/m"), 3, "stale record lowered the level");
        assert_eq!(
            h.evidence("p/m").last_error.map(|(status, _)| status),
            Some(429),
            "stale record overwrote the fresher last_error"
        );
        // A stale client error likewise must not overwrite it.
        h.record_since("p/m", Outcome::ClientError { status: 400 }, Some(a_started));
        assert_eq!(
            h.evidence("p/m").last_error.map(|(status, _)| status),
            Some(429),
            "stale client error overwrote the fresher last_error"
        );
        // A record from an attempt that started after the error
        // still applies normally.
        h.record_since(
            "p/m",
            Outcome::Fallback(Fallback::new(503).with_backoff(4)),
            Some(Instant::now()),
        );
        assert_eq!(h.backoff_level("p/m"), 4);
        assert_eq!(
            h.evidence("p/m").last_error.map(|(status, _)| status),
            Some(503)
        );
    }

    #[test]
    fn absurd_cooldown_durations_do_not_panic() {
        // A hostile/absurd duration reaching health (config typo
        // past validation, a direct caller) used to panic on
        // `Instant + Duration` on the request path. Durations are
        // bounded and the arithmetic saturates instead.
        let h = HealthState::new(Duration::MAX, Duration::MAX);
        h.record(
            "p/m",
            Outcome::Fallback(Fallback::new(503).with_cooldown(Duration::MAX)),
        );
        match h.peek("p/m") {
            Usability::Cooldown(until) => assert!(
                until <= Instant::now() + Duration::from_secs(8 * 24 * 60 * 60),
                "cooldown bounded, got {until:?}"
            ),
            other => panic!("expected Cooldown, got {other:?}"),
        }
        h.apply_observed_cooldown("q/m", Duration::MAX);
        assert!(matches!(h.peek("q/m"), Usability::Cooldown(_)));

        let h = HealthState::with_circuit_breaker(Duration::MAX, Duration::MAX, 1, Duration::MAX);
        h.record("p/m", Outcome::fallback(500));
        assert_eq!(h.circuit_state("p"), CircuitState::Open);
        h.trip_circuit("q", Some(Duration::MAX));
        assert_eq!(h.circuit_state("q"), CircuitState::Open);
    }

    #[test]
    fn liveness_while_open_does_not_zero_the_failure_count() {
        // A liveness record landing while Open used to zero
        // consecutive_failures without closing: the next canary's
        // failure then counted 1 (< threshold) and did not
        // re-open, admitting probe after probe against a provider
        // that just failed its canary.
        let h = HealthState::with_circuit_breaker(
            Duration::from_millis(20),
            Duration::from_secs(60),
            2,
            Duration::from_millis(40),
        );
        h.record("p/m", Outcome::fallback(500));
        h.record("p/m", Outcome::fallback(500));
        assert_eq!(h.circuit_state("p"), CircuitState::Open);
        // Tokenless liveness while Open (a manual/late record):
        // must not reset the count the canary verdict relies on.
        h.record("p/m", Outcome::ClientError { status: 400 });
        std::thread::sleep(Duration::from_millis(70));
        assert_eq!(h.circuit_state("p"), CircuitState::HalfOpen);
        let (usability, reservation) = h.reserve_claim("p/m");
        assert!(usability.is_ready(), "canary admitted");
        h.record_since_claim("p/m", Outcome::fallback(500), None, reservation.claim);
        assert_eq!(
            h.circuit_state("p"),
            CircuitState::Open,
            "canary failure re-opens: the count was not zeroed while Open"
        );
    }

    #[test]
    fn sibling_canary_verdicts_after_close_do_not_move_the_breaker() {
        // Wave-26 audit: close() did not bump the probe episode,
        // so a stolen canary whose sibling had already closed
        // the breaker still presented an episode verdict: its
        // late liveness zeroed failures recorded after the
        // close, and its late failure counted toward a fresh
        // trip. The first completing canary verdict ends the
        // episode; sibling verdicts after the close are stale.
        // Liveness variant: B closes, an ordinary failure lands,
        // then A's late 400 must not zero the count — one more
        // ordinary failure reaches the threshold (2) and trips.
        let h = half_open_health();
        h.circuits.write().get_mut("p").unwrap().probe_lease = Duration::from_millis(50);
        let (_, a) = h.reserve_claim("p/m");
        std::thread::sleep(Duration::from_millis(80));
        let (_, b) = h.reserve_claim("p/m");
        h.record_since_claim("p/m", Outcome::Success, None, b.claim);
        assert_eq!(h.circuit_state("p"), CircuitState::Closed, "B closes");
        h.record("p/m", Outcome::fallback(500));
        h.record_since_claim("p/m", Outcome::ClientError { status: 400 }, None, a.claim);
        h.record("p/m", Outcome::fallback(500));
        assert_eq!(
            h.circuit_state("p"),
            CircuitState::Open,
            "A's post-close liveness must not zero post-close failures"
        );

        // Failure variant: B closes, then A's late 5xx must not
        // count toward a fresh trip — one ordinary failure after
        // it is only 1 of 2.
        let h = half_open_health();
        h.circuits.write().get_mut("p").unwrap().probe_lease = Duration::from_millis(50);
        let (_, a) = h.reserve_claim("p/m");
        std::thread::sleep(Duration::from_millis(80));
        let (_, b) = h.reserve_claim("p/m");
        h.record_since_claim("p/m", Outcome::Success, None, b.claim);
        assert_eq!(h.circuit_state("p"), CircuitState::Closed, "B closes");
        h.record_since_claim("p/m", Outcome::fallback(500), None, a.claim);
        h.record("p/m", Outcome::fallback(500));
        assert_eq!(
            h.circuit_state("p"),
            CircuitState::Closed,
            "A's post-close failure must not count toward a fresh trip"
        );
    }
    #[test]
    fn charge_retry_exempts_only_the_live_claim_owner() {
        // Wave 83 batch B: any claim token used to skip the
        // circuit/cooldown gate in charge_retry. Only the
        // live owner is exempt; a stolen same-episode token
        // is refused while a fresher probe is live and
        // after a re-open; a stale-episode token is no
        // claim. Refusals book no RPM slot.
        let rpm_used = |h: &HealthState| {
            h.snapshot()
                .into_iter()
                .find(|e| e.model == "p/m")
                .map_or(0, |e| e.rpm_used)
        };
        // Live owner: exempt from a model cooldown, RPM
        // still booked, same token returned.
        let h = half_open_health();
        h.set_rpm("p/m", 100, 100);
        let (_, a) = h.reserve_claim("p/m");
        h.inner.write().get_mut("p/m").unwrap().cooldown_until =
            Some(Instant::now() + Duration::from_secs(60));
        let before = rpm_used(&h);
        let (claim, generation) = h
            .charge_retry("p/m", a.claim, true)
            .expect("live owner exempt");
        assert_eq!(claim, a.claim);
        assert!(generation.is_some());
        assert_eq!(rpm_used(&h), before + 1, "owner retry books RPM");

        // Stolen same-episode token while the fresher
        // probe is live: refused, no RPM booked.
        let h = half_open_health();
        h.set_rpm("p/m", 100, 100);
        h.circuits.write().get_mut("p").unwrap().probe_lease = Duration::from_millis(50);
        let (_, a) = h.reserve_claim("p/m");
        std::thread::sleep(Duration::from_millis(80));
        let (_, b) = h.reserve_claim("p/m");
        assert!(b.claim.is_some() && b.claim != a.claim, "lease stolen");
        let before = rpm_used(&h);
        assert!(
            h.charge_retry("p/m", a.claim, true).is_err(),
            "stolen token refused while fresher probe live"
        );
        assert_eq!(rpm_used(&h), before, "refusal books no RPM");
        // The fresher owner itself is exempt.
        assert!(h.charge_retry("p/m", b.claim, true).is_ok());

        // Stolen token after the fresher probe re-opened
        // the breaker: refused, no RPM booked.
        h.record_since_claim("p/m", Outcome::fallback(500), None, b.claim);
        assert_eq!(h.circuit_state("p"), CircuitState::Open);
        let before = rpm_used(&h);
        assert!(
            h.charge_retry("p/m", a.claim, true).is_err(),
            "stolen token refused after re-open"
        );
        assert_eq!(rpm_used(&h), before, "refusal books no RPM");

        // Stale-episode token (sibling closed the breaker):
        // no claim — ordinary admission, token dropped, a
        // cooldown refuses it like any unclaimed retry.
        let h = half_open_health();
        let (_, a) = h.reserve_claim("p/m");
        h.record_since_claim("p/m", Outcome::Success, None, a.claim);
        assert_eq!(h.circuit_state("p"), CircuitState::Closed);
        let (claim, _) = h
            .charge_retry("p/m", a.claim, true)
            .expect("closed breaker admits ordinary retry");
        assert_eq!(claim, None, "stale token dropped, not carried");
        h.inner.write().get_mut("p/m").unwrap().cooldown_until =
            Some(Instant::now() + Duration::from_secs(60));
        assert!(
            h.charge_retry("p/m", a.claim, true).is_err(),
            "stale token gets no cooldown exemption"
        );
    }

    #[test]
    fn ephemeral_reservation_never_decrements_a_sibling_entry() {
        // Wave 83 batch B: an ephemeral reservation
        // incremented nothing, but its record / neutral
        // release decremented whatever entry existed by
        // then — a sibling's in-flight count. Ownership
        // rides the reservation now.
        let h = cap_health(1, 100);
        h.set_rpm("pinned/m", 100, 100);
        let (usability, ephemeral) = h.reserve_claim("new/m");
        assert!(usability.is_ready());
        assert!(!ephemeral.in_flight_owned, "ephemeral owns no count");
        assert!(h.last_touched("new/m").is_none());
        // A sibling mints the entry (pinned) and reserves:
        // in_flight 1, owned by the sibling.
        h.set_rpm("new/m", 100, 100);
        let (usability, sibling) = h.reserve_claim("new/m");
        assert!(usability.is_ready());
        assert!(sibling.in_flight_owned);
        assert_eq!(h.in_flight("new/m"), 1);
        // The ephemeral attempt's neutral release and
        // record both leave the sibling's count standing;
        // the verdict itself still lands.
        h.release_in_flight_owned("new/m", ephemeral.in_flight_owned);
        assert_eq!(h.in_flight("new/m"), 1, "neutral release ate sibling");
        h.record_since_claim_owned(
            "new/m",
            Outcome::Success,
            None,
            ephemeral.claim,
            ephemeral.in_flight_owned,
        );
        assert_eq!(h.in_flight("new/m"), 1, "record ate sibling");
        // The sibling's own record decrements exactly once.
        h.record_since_claim_owned(
            "new/m",
            Outcome::Success,
            None,
            sibling.claim,
            sibling.in_flight_owned,
        );
        assert_eq!(h.in_flight("new/m"), 0);
    }

    // -- hard caps ---------------------------------------------------

    fn cap_health(max_entries: usize, max_circuits: usize) -> HealthState {
        HealthState::new(Duration::from_secs(30), Duration::from_secs(60))
            .with_test_caps(max_entries, max_circuits)
    }

    #[test]
    fn entry_flood_holds_the_real_cap_and_legit_model_still_mints() {
        // Bulk-insert the flood directly: routing 65k records
        // through the request path would make this test pay
        // the amortized prune slice per record and dominate
        // the suite. The cap gate itself is exercised through
        // the public mint paths for the overflow and the
        // legitimate model below.
        let h = HealthState::default();
        {
            let mut g = h.inner.write();
            for i in 0..MAX_HEALTH_ENTRIES {
                g.insert(format!("flood/m{i}"), Entry::default());
            }
        }
        assert_eq!(h.counters().entries, MAX_HEALTH_ENTRIES);
        assert_eq!(h.counters().entry_cap, MAX_HEALTH_ENTRIES);
        // Overflow mints evict idle flood entries one-for-one:
        // the map never grows past the cap.
        for i in 0..512 {
            h.record(&format!("overflow/m{i}"), Outcome::Success);
            assert!(h.counters().entries <= MAX_HEALTH_ENTRIES);
        }
        let counters = h.counters();
        assert_eq!(counters.entries, MAX_HEALTH_ENTRIES);
        assert_eq!(counters.entry_cap_evictions, 512);
        assert_eq!(counters.entry_ephemeral_refusals, 0);
        // A legitimate new model after the flood mints and
        // reserves normally, evicting one more idle entry.
        assert!(h.reserve("legit/model").is_ready());
        assert!(h.last_touched("legit/model").is_some());
        assert_eq!(h.counters().entries, MAX_HEALTH_ENTRIES);
        assert_eq!(h.in_flight("legit/model"), 1);
        assert_eq!(h.in_flight("never/seen"), 0, "in_flight never mints");
        assert!(h.last_touched("never/seen").is_none());
    }

    #[test]
    fn circuit_flood_holds_the_real_cap() {
        let h = HealthState::default();
        {
            let mut cg = h.circuits.write();
            for i in 0..MAX_HEALTH_CIRCUITS {
                cg.insert(
                    format!("flood{i}"),
                    CircuitBreaker::new(3, Duration::from_secs(30)),
                );
            }
        }
        assert_eq!(h.counters().circuits, MAX_HEALTH_CIRCUITS);
        assert_eq!(h.counters().circuit_cap, MAX_HEALTH_CIRCUITS);
        for i in 0..128 {
            h.record(&format!("overflow{i}/m"), Outcome::Success);
            assert!(h.counters().circuits <= MAX_HEALTH_CIRCUITS);
        }
        let counters = h.counters();
        assert_eq!(counters.circuits, MAX_HEALTH_CIRCUITS);
        assert_eq!(counters.circuit_cap_evictions, 128);
        assert_eq!(counters.circuit_ephemeral_refusals, 0);
        assert_eq!(h.circuit_state("legit"), CircuitState::Closed);
        assert_eq!(h.counters().circuits, MAX_HEALTH_CIRCUITS);
    }

    #[test]
    fn rpm_pinned_entry_survives_cap_eviction() {
        let h = cap_health(4, 100);
        h.set_rpm("pinned/m", 100, 90);
        for m in ["a/x", "b/x", "c/x"] {
            h.record(m, Outcome::Success);
        }
        assert_eq!(h.counters().entries, 4);
        // Repeated mints at the cap evict idle entries only.
        for m in ["d/x", "e/x", "f/x", "g/x"] {
            h.record(m, Outcome::Success);
            assert_eq!(h.counters().entries, 4);
            assert!(h.last_touched("pinned/m").is_some(), "pinned survives");
            assert!(h.last_touched(m).is_some(), "{m} minted");
        }
        let snap = h.snapshot();
        let pinned = snap.iter().find(|e| e.model == "pinned/m").unwrap();
        assert_eq!(pinned.rpm_limit, 90, "configured limit intact");
        assert_eq!(h.counters().pinned_entries, 1);
    }

    #[test]
    fn cooling_and_in_flight_survive_and_new_model_is_ephemeral() {
        let h = cap_health(3, 100);
        h.record(
            "cooling/m",
            Outcome::Fallback(Fallback::new(503).with_cooldown(Duration::from_secs(60))),
        );
        assert!(h.reserve("busy/m").is_ready(), "in flight");
        h.set_rpm("pinned/m", 100, 100);
        assert_eq!(h.counters().entries, 3);

        // Every entry is protected: the new model is served
        // ephemerally — Ready, but nothing is minted.
        assert!(h.reserve("new/m").is_ready());
        assert!(h.last_touched("new/m").is_none(), "no entry minted");
        assert_eq!(h.counters().entries, 3);
        assert!(h.counters().entry_ephemeral_refusals >= 1);
        // Its record drops the per-model half but the circuit
        // verdict still lands.
        h.record("new/m", Outcome::fallback(503));
        assert!(h.last_touched("new/m").is_none());
        let circuit = h
            .circuit_snapshots()
            .into_iter()
            .find(|c| c.provider == "new")
            .expect("circuit recorded for ephemeral model");
        assert_eq!(circuit.consecutive_failures, 1);
        // Observed state is dropped; release is a no-op.
        h.record_observed_limit(
            "new/m",
            ObservedLimit {
                limit_requests: Some(10),
                remaining_requests: Some(0),
                limit_tokens: None,
                remaining_tokens: None,
                reset_after_ms: Some(60_000),
                reset_tokens_after_ms: None,
                retry_after_ms: None,
                reset_clamped: false,
                reset_tokens_clamped: false,
                observed_at_ms: now_unix_ms(),
            },
        );
        h.apply_observed_cooldown("new/m", Duration::from_secs(60));
        h.release_in_flight("new/m");
        assert!(h.last_touched("new/m").is_none());
        assert!(h.peek("new/m").is_ready(), "no pacing was minted");
        // Extra-send charges on an ephemeral entry proceed
        // unbounded with the no-op generation.
        assert_eq!(h.charge_additional("new/m"), Ok(0));
        assert_eq!(h.charge_retry("new/m", None, true), Ok((None, Some(0))));
        assert!(h.last_touched("new/m").is_none());

        // The protected entries all survived the flood.
        assert!(matches!(h.peek("cooling/m"), Usability::Cooldown(_)));
        assert_eq!(h.in_flight("busy/m"), 1);
        assert!(h.last_touched("pinned/m").is_some());

        // Once the busy attempt releases, a legitimate new
        // model mints by evicting it; cooling/pinned stay.
        h.release_in_flight("busy/m");
        assert!(h.reserve("legit/m").is_ready());
        assert!(h.last_touched("legit/m").is_some());
        assert!(h.last_touched("busy/m").is_none(), "idle entry evicted");
        assert!(matches!(h.peek("cooling/m"), Usability::Cooldown(_)));
        assert!(h.last_touched("pinned/m").is_some());
        assert_eq!(h.counters().entries, 3);
    }

    #[test]
    fn learned_state_survives_cap_eviction() {
        // Wave 39 audit L4: cap eviction used to drop entries
        // carrying learned state — a nonzero backoff level or
        // an unexpired observed limit — resetting that state
        // to fresh under a flood. Only truly idle entries
        // (backoff 0, no live observation) are victims now.
        let observed = |reset_after_ms: u64, observed_at_ms: u64| ObservedLimit {
            limit_requests: Some(10),
            remaining_requests: Some(0),
            limit_tokens: None,
            remaining_tokens: None,
            reset_after_ms: Some(reset_after_ms),
            reset_tokens_after_ms: None,
            retry_after_ms: None,
            reset_clamped: false,
            reset_tokens_clamped: false,
            observed_at_ms,
        };
        let h = cap_health(3, 100);
        // Learned backoff, cooldown already expired so only
        // the level protects it.
        h.record(
            "backoff/m",
            Outcome::Fallback(Fallback::new(429).with_backoff(3)),
        );
        h.inner.write().get_mut("backoff/m").unwrap().cooldown_until = None;
        // Live observed limit, no cooldown/backoff.
        h.record_observed_limit("observed/m", observed(60_000, now_unix_ms()));
        h.record("idle/m", Outcome::Success);
        assert_eq!(h.counters().entries, 3);

        // The idle entry is the only victim.
        h.record("new/m", Outcome::Success);
        assert!(h.last_touched("idle/m").is_none(), "idle entry evicted");
        assert_eq!(h.backoff_level("backoff/m"), 3, "backoff level kept");
        assert!(
            h.observed_limit("observed/m").is_some(),
            "observed limit kept"
        );
        assert!(h.last_touched("new/m").is_some());

        // With only learned/pinned state at the cap, a new
        // model is ephemeral rather than resetting it.
        let h = cap_health(2, 100);
        h.record(
            "backoff/m",
            Outcome::Fallback(Fallback::new(429).with_backoff(2)),
        );
        h.inner.write().get_mut("backoff/m").unwrap().cooldown_until = None;
        h.record_observed_limit("observed/m", observed(60_000, now_unix_ms()));
        assert!(h.reserve("new/m").is_ready());
        assert!(h.last_touched("new/m").is_none(), "no entry minted");
        assert_eq!(h.backoff_level("backoff/m"), 2);
        assert!(h.observed_limit("observed/m").is_some());

        // An expired observation is history, not learned
        // state: it does not protect the entry.
        let h = cap_health(2, 100);
        h.record(
            "backoff/m",
            Outcome::Fallback(Fallback::new(429).with_backoff(2)),
        );
        h.inner.write().get_mut("backoff/m").unwrap().cooldown_until = None;
        h.record_observed_limit(
            "stale/m",
            observed(1_000, now_unix_ms().saturating_sub(60_000)),
        );
        h.record("new/m", Outcome::Success);
        assert!(
            h.last_touched("stale/m").is_none(),
            "expired observation evicted"
        );
        assert_eq!(h.backoff_level("backoff/m"), 2);
        assert!(h.last_touched("new/m").is_some());
    }

    #[test]
    fn ephemeral_reserve_is_still_subject_to_the_circuit() {
        let h = cap_health(1, 100);
        h.set_rpm("pinned/m", 100, 100);
        h.trip_circuit("down", Some(Duration::from_secs(60)));
        // Entry mint would be refused, but the open circuit
        // still blocks: ephemeral is not a breaker bypass.
        assert!(matches!(h.reserve("down/m"), Usability::Cooldown(_)));
        assert!(h.last_touched("down/m").is_none());
    }

    #[test]
    fn open_failing_and_probing_circuits_survive_cap_eviction() {
        let h = cap_health(100, 3);
        h.trip_circuit("open", Some(Duration::from_secs(3600)));
        h.record("failing/m", Outcome::fallback(503));
        h.record("probing/m", Outcome::Success);
        {
            let mut cg = h.circuits.write();
            let cb = cg.get_mut("probing").unwrap();
            cb.state = CircuitState::HalfOpen;
            cb.consecutive_failures = 2;
            cb.claim_probe(999);
        }
        assert_eq!(h.counters().circuits, 3);
        // A new provider is ephemeral: served, verdict
        // dropped, no circuit minted, protected ones intact.
        assert!(h.reserve("newp/m").is_ready());
        h.record("newp/m", Outcome::fallback(503));
        let providers: Vec<String> = h
            .circuit_snapshots()
            .into_iter()
            .map(|c| c.provider)
            .collect();
        assert_eq!(providers.len(), 3);
        for kept in ["open", "failing", "probing"] {
            assert!(providers.contains(&kept.to_string()), "{kept} kept");
        }
        assert!(!providers.contains(&"newp".to_string()));
        assert!(h.counters().circuit_ephemeral_refusals >= 1);
        assert_eq!(h.circuit_state("open"), CircuitState::Open);
        // Latency for an ephemeral provider is dropped too.
        h.record_provider_latency("newp", 42);
        assert_eq!(h.counters().circuits, 3);
    }

    #[test]
    fn idle_circuit_evicted_for_legit_provider() {
        let h = cap_health(100, 3);
        for m in ["a/m", "b/m", "c/m"] {
            h.record(m, Outcome::Success);
        }
        h.record("legit/m", Outcome::Success);
        let providers: Vec<String> = h
            .circuit_snapshots()
            .into_iter()
            .map(|c| c.provider)
            .collect();
        assert_eq!(providers.len(), 3);
        assert!(providers.contains(&"legit".to_string()));
        assert_eq!(h.counters().circuit_cap_evictions, 1);
    }

    #[test]
    fn over_long_keys_are_ephemeral_from_the_first_request() {
        let h = HealthState::default();
        // Exactly at the byte cap: minted.
        let at_cap = format!("p/{}", "m".repeat(MAX_HEALTH_KEY_BYTES - 2));
        assert_eq!(at_cap.len(), MAX_HEALTH_KEY_BYTES);
        assert!(h.reserve(&at_cap).is_ready());
        assert!(h.last_touched(&at_cap).is_some());
        // One byte over: ephemeral, however empty the map is.
        let over_cap = format!("p/{}", "m".repeat(MAX_HEALTH_KEY_BYTES - 1));
        assert!(h.reserve(&over_cap).is_ready());
        assert!(h.last_touched(&over_cap).is_none());
        h.record(&over_cap, Outcome::fallback(503));
        assert!(h.last_touched(&over_cap).is_none());
        // Over-long provider: no circuit minted either.
        let long_provider = format!("{}/m", "p".repeat(MAX_HEALTH_KEY_BYTES + 1));
        assert!(h.reserve(&long_provider).is_ready());
        assert!(h.last_touched(&long_provider).is_none());
        assert!(
            h.circuit_snapshots()
                .iter()
                .all(|c| c.provider.len() <= MAX_HEALTH_KEY_BYTES),
            "no over-long circuit key stored"
        );
        assert!(h.counters().entry_ephemeral_refusals >= 2);
        assert!(h.counters().circuit_ephemeral_refusals >= 1);
        // A configured RPM name is operator-owned: pinned
        // even over the key cap, and then fully tracked.
        h.set_rpm(&over_cap, 10, 100);
        assert!(h.last_touched(&over_cap).is_some());
        assert_eq!(h.counters().pinned_entries, 1);
    }

    #[test]
    fn pinned_excess_stands_and_reload_evicts_idle_to_cap() {
        let h = cap_health(3, 100);
        // Five configured limits against a cap of three:
        // pinned excess is allowed and exposed, never
        // silently dropped.
        for m in ["a/m", "b/m", "c/m", "d/m", "e/m"] {
            h.set_rpm(m, 10, 100);
        }
        let counters = h.counters();
        assert_eq!(counters.entries, 5);
        assert_eq!(counters.pinned_entries, 5);
        assert_eq!(counters.entry_cap, 3);
        // Reload keeping one limit: the four unpinned idle
        // entries are evicted back down to the cap.
        let mut desired = HashMap::new();
        desired.insert("a/m".to_string(), (10, 100));
        h.replace_rate_limits(&desired);
        let counters = h.counters();
        assert_eq!(counters.entries, 3, "idle evicted to the cap");
        assert_eq!(counters.pinned_entries, 1);
        assert!(h.last_touched("a/m").is_some(), "kept limit stays");
    }

    #[test]
    fn reload_idle_eviction_spares_cooling_entries() {
        let h = cap_health(3, 100);
        h.record(
            "cooling/m",
            Outcome::Fallback(Fallback::new(503).with_cooldown(Duration::from_secs(60))),
        );
        for m in ["a/m", "b/m", "c/m", "d/m"] {
            h.set_rpm(m, 10, 100);
        }
        assert_eq!(h.counters().entries, 5);
        let mut desired = HashMap::new();
        desired.insert("a/m".to_string(), (10, 100));
        h.replace_rate_limits(&desired);
        // Excess was 2: two idle unpinned entries evicted,
        // the cooling entry is not idle and survives.
        assert_eq!(h.counters().entries, 3);
        assert!(matches!(h.peek("cooling/m"), Usability::Cooldown(_)));
        assert!(h.last_touched("a/m").is_some());
    }
}
