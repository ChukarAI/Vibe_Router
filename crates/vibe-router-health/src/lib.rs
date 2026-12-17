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

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use vibe_router_core::{Candidate, Outcome};

mod observed;
mod ratelimit;

pub use observed::{ObservedLimit, MAX_OBSERVED_COOLDOWN_MS};
pub use ratelimit::{FixedWindowRpm, RateLimiter, Usability};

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
    /// How long a probe claim may live before it is stealable:
    /// `max(recovery_cooldown, 60s)` — long enough that a healthy
    /// canary (bounded by the request budget) is never pre-empted in
    /// normal operation, short enough that a stranded claim heals.
    pub probe_lease: Duration,
}

impl CircuitBreaker {
    pub fn new(failure_threshold: u32, recovery_cooldown: Duration) -> Self {
        Self {
            consecutive_failures: 0,
            failure_threshold: failure_threshold.max(1),
            state: CircuitState::Closed,
            tripped_until: None,
            recovery_cooldown,
            last_latency_ms: None,
            half_open_probe: false,
            half_open_probe_since: None,
            probe_lease: recovery_cooldown.max(Duration::from_secs(60)),
        }
    }

    /// Claim the single canary slot, stamping the lease start.
    fn claim_probe(&mut self) {
        self.half_open_probe = true;
        self.half_open_probe_since = Some(Instant::now());
    }

    /// Release the canary claim without a verdict.
    fn release_probe_claim(&mut self) {
        self.half_open_probe = false;
        self.half_open_probe_since = None;
    }

    /// Instant at which the current claim becomes stealable, if any.
    fn probe_lease_expiry(&self) -> Option<Instant> {
        if self.half_open_probe {
            self.half_open_probe_since
                .map(|since| since + self.probe_lease)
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

    pub fn record_success(&mut self, latency_ms: Option<u64>) {
        self.consecutive_failures = 0;
        self.state = CircuitState::Closed;
        self.tripped_until = None;
        self.release_probe_claim();
        if let Some(lat) = latency_ms {
            self.last_latency_ms = Some(lat);
        }
    }

    pub fn record_failure(&mut self, is_5xx_or_timeout: bool) {
        self.release_probe_claim();
        if is_5xx_or_timeout {
            self.consecutive_failures = self.consecutive_failures.saturating_add(1);
            if self.consecutive_failures >= self.failure_threshold {
                self.state = CircuitState::Open;
                self.tripped_until = Some(Instant::now() + self.recovery_cooldown);
            }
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
#[derive(Debug, Clone, Default)]
struct Entry {
    cooldown_until: Option<Instant>,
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
    rpm: FixedWindowRpm,
    observed_limit: Option<ObservedLimit>,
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

#[derive(Clone)]
pub struct HealthState {
    inner: Arc<RwLock<HashMap<String, Entry>>>,
    circuits: Arc<RwLock<HashMap<String, CircuitBreaker>>>,
    circuit_threshold: u32,
    circuit_cooldown: Duration,
    transient: Duration,
    max_cooldown: Duration,
}

impl Default for HealthState {
    fn default() -> Self {
        Self {
            inner: Arc::new(RwLock::new(HashMap::new())),
            circuits: Arc::new(RwLock::new(HashMap::new())),
            circuit_threshold: 3,
            circuit_cooldown: Duration::from_secs(30),
            transient: Duration::from_secs(30),
            max_cooldown: Duration::from_secs(30 * 60),
        }
    }
}

fn provider_of(model: &str) -> &str {
    model.split_once('/').map(|(p, _)| p).unwrap_or(model)
}

impl HealthState {
    /// Build with tunables (plain durations, so this crate does not depend on `vibe-router-config`).
    pub fn new(transient: Duration, max_cooldown: Duration) -> Self {
        Self {
            inner: Arc::new(RwLock::new(HashMap::new())),
            circuits: Arc::new(RwLock::new(HashMap::new())),
            circuit_threshold: 3,
            circuit_cooldown: Duration::from_secs(30),
            transient,
            max_cooldown: max_cooldown.max(Duration::from_millis(1)),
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
            inner: Arc::new(RwLock::new(HashMap::new())),
            circuits: Arc::new(RwLock::new(HashMap::new())),
            circuit_threshold: failure_threshold.max(1),
            circuit_cooldown: recovery_cooldown,
            transient,
            max_cooldown: max_cooldown.max(Duration::from_millis(1)),
        }
    }

    /// Apply a configured RPM limit to a model.
    pub fn set_rpm(&self, model: &str, limit: u32, safety_margin_pct: u32) {
        let mut g = self.inner.write();
        let e = g.entry(model.to_string()).or_default();
        e.rpm = FixedWindowRpm::with_margin(limit, safety_margin_pct);
    }

    /// Ask whether the model may serve a request now, and if so, consume one slot.
    /// Checks provider Circuit Breaker first; if OPEN, trips to Cooldown.
    pub fn reserve(&self, model: &str) -> Usability {
        let provider = provider_of(model);
        // The circuits lock is held across the whole reservation (check,
        // canary claim, RPM reserve). The claim used to happen in a second,
        // separate critical section after the RPM reserve, so two threads
        // whose checks landed in the window between them could both see
        // `half_open_probe == false` and both be admitted as "the" single
        // canary. Holding one lock across both steps closes that window;
        // the lock order (circuits before inner) matches every other
        // method, so no cycle is introduced. The claim is released again
        // below whenever no slot was actually consumed, so a failed
        // reservation never strands the probe.
        let mut cg = self.circuits.write();
        let cb = cg
            .entry(provider.to_string())
            .or_insert_with(|| CircuitBreaker::new(self.circuit_threshold, self.circuit_cooldown));
        match cb.current_state() {
            CircuitState::Open => {
                return Usability::Cooldown(cb.tripped_until.unwrap_or_else(Instant::now));
            }
            CircuitState::HalfOpen if cb.probe_active(Instant::now()) => {
                // A canary is already probing; step aside until it
                // records an outcome — or its lease expires, which is
                // the honest reopen instant to report (the old code
                // reported `now`, which the driver mislabelled as a
                // 429 with a fabricated 1s Retry-After).
                let expiry = cb.probe_lease_expiry().unwrap_or_else(Instant::now);
                return Usability::Cooldown(expiry);
            }
            _ => {}
        }
        let half_open = cb.state == CircuitState::HalfOpen;
        if half_open {
            // Fresh claim, or stealing an expired lease whose owner
            // never recorded (abandoned stream, cancelled route).
            // Single-canary semantics hold: the steal happens under
            // the same lock as the check above.
            cb.claim_probe();
        }

        let mut g = self.inner.write();
        let e = g.entry(model.to_string()).or_default();
        let now = Instant::now();
        if let Some(until) = e.active_cooldown(now) {
            if half_open {
                cb.release_probe_claim();
            }
            return Usability::Cooldown(until);
        }
        e.cooldown_until = e.cooldown_until.filter(|t| *t > now);
        e.observed_cooldown_until = e.observed_cooldown_until.filter(|t| *t > now);
        let usability = e.rpm.reserve();
        if half_open && !matches!(usability, Usability::Ready) {
            cb.release_probe_claim();
        }
        usability
    }

    /// Non-consuming usability read (for `Retry-After` reporting).
    pub fn peek(&self, model: &str) -> Usability {
        let provider = provider_of(model);
        {
            let mut cg = self.circuits.write();
            if let Some(cb) = cg.get_mut(provider) {
                if !cb.can_execute() {
                    // Open: reopen at tripped_until. HalfOpen with a
                    // live canary: reopen when its lease expires
                    // (tripped_until is in the past by then and used
                    // to fabricate a 1s Retry-After).
                    let until = match cb.state {
                        CircuitState::HalfOpen => cb.probe_lease_expiry(),
                        _ => cb.tripped_until,
                    };
                    if let Some(until) = until {
                        return Usability::Cooldown(until);
                    }
                }
            }
        }

        let g = self.inner.read();
        let now = Instant::now();
        let Some(e) = g.get(model) else {
            return Usability::Ready;
        };
        if let Some(until) = e.active_cooldown(now) {
            return Usability::Cooldown(until);
        }
        e.rpm.peek()
    }

    /// Record the outcome of an attempted candidate.
    pub fn record(&self, model: &str, outcome: Outcome) {
        let provider = provider_of(model);
        {
            let mut cg = self.circuits.write();
            let cb = cg.entry(provider.to_string()).or_insert_with(|| {
                CircuitBreaker::new(self.circuit_threshold, self.circuit_cooldown)
            });
            match &outcome {
                Outcome::Success => cb.record_success(None),
                Outcome::Fallback(f) if f.status >= 500 => cb.record_failure(true),
                Outcome::TimedOut => cb.record_failure(true),
                _ => cb.record_failure(false),
            }
        }

        let mut g = self.inner.write();
        let e = g.entry(model.to_string()).or_default();
        let now = Instant::now();
        match outcome {
            Outcome::Success => {
                e.cooldown_until = None;
                e.backoff_level = 0;
                e.last_error = None;
            }
            Outcome::Fallback(f) => {
                let cooldown = f.cooldown.unwrap_or(self.transient);
                e.cooldown_until = Some(now + capped(cooldown, self.max_cooldown));
                if let Some(level) = f.backoff_level {
                    e.backoff_level = level;
                }
                e.last_error = Some(LastError {
                    status: f.status,
                    at: now,
                });
            }
            Outcome::ClientError { status } => {
                e.last_error = Some(LastError { status, at: now });
            }
            Outcome::TimedOut => {
                e.cooldown_until = Some(now + capped(self.transient, self.max_cooldown));
                e.last_error = Some(LastError {
                    status: 504,
                    at: now,
                });
            }
        }
    }

    /// Neutral verdict for a half-open canary that will never record
    /// an outcome — its client disconnected mid-stream, so the
    /// attempt says nothing about provider health. Releases the
    /// probe claim so the next request becomes the canary, without
    /// closing the breaker (no success was observed) or re-opening
    /// it (no failure was observed either). No-op unless the
    /// provider is HalfOpen with a claim outstanding; the lease in
    /// `reserve` remains the backstop for paths that cannot call
    /// this (a cancelled `route()` future runs no cleanup).
    pub fn release_probe(&self, model: &str) {
        let provider = provider_of(model);
        let mut cg = self.circuits.write();
        if let Some(cb) = cg.get_mut(provider) {
            if cb.current_state() == CircuitState::HalfOpen {
                cb.release_probe_claim();
            }
        }
    }

    /// Record the latest provider-reported rate limit for a
    /// `provider/model`, replacing any previous observation. Surfaced in
    /// [`HealthState::snapshot`] (and therefore `GET /api/health`) until a
    /// newer observation replaces it.
    pub fn record_observed_limit(&self, model: &str, limit: ObservedLimit) {
        let mut g = self.inner.write();
        let e = g.entry(model.to_string()).or_default();
        e.observed_limit = Some(limit);
    }

    /// The latest observed limit for a model, if any was ever recorded.
    pub fn observed_limit(&self, model: &str) -> Option<ObservedLimit> {
        self.inner.read().get(model)?.observed_limit.clone()
    }

    /// Cool a model down until `now + duration` without touching its error
    /// or backoff state. Used for proactive pacing: the upstream said its
    /// window is exhausted and named the reset, so waiting is information,
    /// not failure. A shorter existing cooldown is extended, never shrunk.
    /// Recorded on the *observed* cooldown slot, so a later
    /// `Outcome::Success` — which clears failure cooldowns — does not
    /// erase the pacing window.
    pub fn apply_observed_cooldown(&self, model: &str, duration: Duration) {
        if duration.is_zero() {
            return;
        }
        let until = Instant::now() + duration;
        let mut g = self.inner.write();
        let e = g.entry(model.to_string()).or_default();
        if e.observed_cooldown_until.is_none_or(|t| t < until) {
            e.observed_cooldown_until = Some(until);
        }
    }

    /// Record provider latency in milliseconds.
    pub fn record_provider_latency(&self, provider: &str, latency_ms: u64) {
        let mut cg = self.circuits.write();
        let cb = cg
            .entry(provider.to_string())
            .or_insert_with(|| CircuitBreaker::new(self.circuit_threshold, self.circuit_cooldown));
        cb.last_latency_ms = Some(latency_ms);
    }

    /// Current circuit breaker state for a provider.
    pub fn circuit_state(&self, provider: &str) -> CircuitState {
        let mut cg = self.circuits.write();
        cg.entry(provider.to_string())
            .or_insert_with(|| CircuitBreaker::new(self.circuit_threshold, self.circuit_cooldown))
            .current_state()
    }

    /// Trip a provider's circuit breaker manually.
    pub fn trip_circuit(&self, provider: &str, duration: Option<Duration>) {
        let mut cg = self.circuits.write();
        let dur = duration.unwrap_or(self.circuit_cooldown);
        let cb = cg
            .entry(provider.to_string())
            .or_insert_with(|| CircuitBreaker::new(self.circuit_threshold, self.circuit_cooldown));
        cb.state = CircuitState::Open;
        cb.consecutive_failures = cb.failure_threshold;
        cb.tripped_until = Some(Instant::now() + dur);
    }

    /// Reset a provider's circuit breaker to CLOSED.
    pub fn reset_circuit(&self, provider: &str) {
        let mut cg = self.circuits.write();
        if let Some(cb) = cg.get_mut(provider) {
            cb.record_success(None);
        }
    }

    /// Collect circuit breaker snapshots across all tracked providers.
    pub fn circuit_snapshots(&self) -> Vec<CircuitSnapshot> {
        let now = Instant::now();
        let mut cg = self.circuits.write();
        cg.iter_mut()
            .map(|(p, cb)| {
                let state = cb.current_state().to_string();
                let tripped_until_ms = cb
                    .tripped_until
                    .and_then(|t| t.checked_duration_since(now).map(|d| d.as_millis() as u64));
                CircuitSnapshot {
                    provider: p.clone(),
                    state,
                    consecutive_failures: cb.consecutive_failures,
                    tripped_until_ms,
                    last_latency_ms: cb.last_latency_ms,
                }
            })
            .collect()
    }

    /// Clear a model's cooldowns (used by `providers test` and the UI).
    /// An explicit manual reset clears both the failure cooldown and the
    /// observed pacing window.
    pub fn clear(&self, model: &str) {
        let mut g = self.inner.write();
        if let Some(e) = g.get_mut(model) {
            e.cooldown_until = None;
            e.observed_cooldown_until = None;
            e.backoff_level = 0;
        }
    }

    /// Snapshot for the UI and `status`.
    pub fn snapshot(&self) -> Vec<ModelHealth> {
        let g = self.inner.read();
        let now = Instant::now();
        g.iter()
            .map(|(model, e)| ModelHealth {
                model: model.clone(),
                cooling_until: e.active_cooldown(now),
                backoff_level: e.backoff_level,
                rpm_used: e.rpm.used(),
                // The tracker's unbounded sentinel is not a stated
                // limit; snapshot reports 0 = "no configured limit".
                rpm_limit: match e.rpm.limit() {
                    u32::MAX => 0,
                    limit => limit,
                },
                last_error: e.last_error.clone(),
                observed_limit: e.observed_limit.clone(),
            })
            .collect()
    }

    /// Current stored backoff level for a model.
    pub fn backoff_level(&self, model: &str) -> u32 {
        self.inner
            .read()
            .get(model)
            .map(|e| e.backoff_level)
            .unwrap_or(0)
    }
}

fn capped(d: Duration, max: Duration) -> Duration {
    if d > max {
        max
    } else {
        d
    }
}

#[derive(Debug, Clone)]
pub struct LastError {
    pub status: u16,
    pub at: Instant,
}

#[derive(Debug, Clone)]
pub struct ModelHealth {
    pub model: String,
    pub cooling_until: Option<Instant>,
    pub backoff_level: u32,
    pub rpm_used: u32,
    pub rpm_limit: u32,
    pub last_error: Option<LastError>,
    /// Latest provider-reported rate limit for this model, when the
    /// upstream has ever sent rate-limit headers.
    pub observed_limit: Option<ObservedLimit>,
}

impl ModelHealth {
    pub fn is_cooling(&self) -> bool {
        self.cooling_until.is_some()
    }
}

pub trait HealthView: Send + Sync {
    fn reserve(&self, candidate: &Candidate) -> Usability;
    fn peek(&self, candidate: &Candidate) -> Usability;
    fn record(&self, candidate: &Candidate, outcome: Outcome);
    fn backoff_level(&self, model: &str) -> u32;
    /// Neutral release of a half-open canary claim that will never
    /// record an outcome (see [`HealthState::release_probe`]).
    /// Default no-op for views without a breaker.
    fn release_probe(&self, _candidate: &Candidate) {}
}

impl HealthView for HealthState {
    fn reserve(&self, candidate: &Candidate) -> Usability {
        self.reserve(&candidate.model)
    }
    fn peek(&self, candidate: &Candidate) -> Usability {
        self.peek(&candidate.model)
    }
    fn record(&self, candidate: &Candidate, outcome: Outcome) {
        self.record(&candidate.model, outcome)
    }
    fn backoff_level(&self, model: &str) -> u32 {
        self.backoff_level(model)
    }
    fn release_probe(&self, candidate: &Candidate) {
        self.release_probe(&candidate.model)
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
        assert!(h.reserve("beta/m").is_ready());

        // On success, transitions back to CLOSED!
        h.record("beta/m", Outcome::Success);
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
        assert!(h.reserve("p/m").is_ready());
        assert!(!h.reserve("p/m").is_ready(), "only one canary at a time");
        assert!(
            !h.reserve("p/other").is_ready(),
            "provider-wide single canary"
        );

        // The canary succeeds -> CLOSED, traffic flows again.
        h.record("p/m", Outcome::Success);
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
    fn observed_limit_recorded_and_surfaced_in_snapshot() {
        let h = HealthState::default();
        let limit = ObservedLimit::from_headers(
            vec![
                ("x-ratelimit-limit-requests", "100"),
                ("x-ratelimit-remaining-requests", "0"),
                ("x-ratelimit-reset-requests", "30s"),
            ],
            1_795_780_800_000,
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
        assert!(h.reserve("p/m").is_ready());
        assert!(!h.reserve("p/m").is_ready(), "single canary");
        // Neutral release (abandoned canary): next request may
        // probe, breaker neither closed nor re-opened.
        h.release_probe("p/m");
        assert_eq!(h.circuit_state("p"), CircuitState::HalfOpen);
        assert!(h.reserve("p/m").is_ready());
        assert!(!h.reserve("p/other").is_ready(), "still single canary");
        h.record("p/m", Outcome::Success);
        assert_eq!(h.circuit_state("p"), CircuitState::Closed);
        // Release with no claim outstanding is a no-op.
        h.release_probe("p/m");
        assert_eq!(h.circuit_state("p"), CircuitState::Closed);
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
        assert!(h.reserve("p/m").is_ready(), "expired lease stolen");
        assert!(!h.reserve("p/m").is_ready(), "new claim is exclusive");
        h.record("p/m", Outcome::Success);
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
    fn peek_does_not_consume_slots() {
        let h = HealthState::default();
        h.set_rpm("p/m", 2, 100);
        assert!(h.peek("p/m").is_ready());
        assert!(h.reserve("p/m").is_ready());
        assert!(h.reserve("p/m").is_ready());
        assert!(!h.reserve("p/m").is_ready());
        assert!(matches!(h.peek("p/m"), Usability::RateLimited(_)));
    }
}
