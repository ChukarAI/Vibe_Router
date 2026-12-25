//! Operator webhook alerts (wave 54 batch B): minimal v1.
//!
//! Events shipped: `budget.threshold_crossed` and
//! `budget.exhausted` (the existing daily spend cap),
//! `provider.auth_failed` and `provider.exhausted` (wave 56
//! batch B: key-pool transitions the transport observes
//! where the mark happens, reported through core's
//! `ProviderEventSink` trait — this sink is the
//! implementation), `provider.secret_unresolvable`
//! (wave 59: a configured secret that cannot be resolved
//! for one attempt, pooled or pool-less; no mark, paced like auth
//! failures), plus `test.ping` (`POST /api/alerts/test`).
//! Provider events are transitions, never per-request: a
//! key retired on a 401/403 auth fault, a pool mark that
//! leaves zero healthy keys (429 cooldown marks included),
//! and an unresolvable-secret attempt (pool-less
//! configured header secrets included, wave 60; other
//! pool-less attempts record no mark and emit nothing).
//!
//! Semantics, stated plainly: delivery is at-least-once
//! *within this process*. Events go through a bounded
//! in-memory queue (64) to one worker task; a full queue
//! drops and counts, retries are bounded (4 attempts), and
//! queued alerts are lost on restart. Receivers must dedupe
//! on the event `id` (also the `X-Webhook-Id` header) — a
//! retry after a receiver-side timeout can deliver twice.
//!
//! Payloads are operator facts only (event, severity, budget
//! figures, provider id, upstream status, pool counts,
//! reopen). Never prompts, never keys or key indices, never
//! models, never upstream bodies. Signing is HMAC-SHA256 over
//! `"{timestamp}.{raw_body}"` with the attempt's unix
//! timestamp in `X-Webhook-Timestamp` and
//! `X-Webhook-Signature: sha256=<hex>`.
//!
//! SSRF posture: the target is operator config only, validated
//! at config load (`vibe_router_config::validate_alert_webhook_url`)
//! and again here at delivery. Hostnames are resolved at
//! delivery, every answer is checked, and the validated
//! answers are pinned into the HTTP client
//! (`resolve_to_addrs`), so the address that was checked is
//! the address that is dialed — DNS rebinding between check
//! and connect has no window. Redirects are never followed,
//! proxies from the environment are never used, the response
//! body is never read (the status alone classifies the
//! attempt; the client is fresh per attempt, so there is no
//! connection to reuse — wave 57 audit), and logs carry
//! host + status only, never the full URL or the secret.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use parking_lot::{Mutex, RwLock};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use vibe_router_config::{alert_ip_always_blocked, alert_ip_non_public_resolved, AlertsConfig};
use vibe_router_core::{ProviderEvent, ProviderEventKind, ProviderEventSink};

/// Bounded queue depth. Alerts are rare operator events; 64
/// queued while a receiver is down (each taking up to ~4
/// attempts of backoff) is already generous. Beyond it:
/// drop + count, never block a request path.
const QUEUE_CAPACITY: usize = 64;
/// Minimum spacing between queued `test.ping` events
/// (wave 55 audit A4): the test endpoint bypasses cooldowns
/// by design, so without its own limit a scripted admin
/// client could fill the bounded queue with pings and starve
/// real budget alerts. One ping per 5s is plenty to verify a
/// receiver.
const TEST_PING_MIN_INTERVAL: Duration = Duration::from_secs(5);
/// Negative cooldown after a budget alert drops at enqueue
/// (wave 56 audit): the day cooldown rolls back on a drop
/// (wave 55 A1) so the event is not lost for the day, but
/// without a floor every later budget check re-attempted the
/// enqueue — one warn log and one `dropped_total` increment
/// per request while the cause persisted. Sixty seconds
/// bounds the retry/log/count rate; the day cooldown itself
/// stays unconsumed, and a config change (the operator
/// fixing the secret) clears the window at once.
const DROP_NEGATIVE_COOLDOWN: Duration = Duration::from_secs(60);
/// Credential-fault pacing (`provider.auth_failed` and
/// `provider.secret_unresolvable`): at most one queued
/// alert per (event, provider) per 30 minutes (the default
/// auth-retirement window). A pool of dead keys retiring —
/// or failing to resolve — one by one is one operator
/// fact, not one alert per key; repeats inside the window
/// are suppressed and counted.
const CREDENTIAL_FAULT_COOLDOWN: Duration = Duration::from_secs(30 * 60);
/// `provider.exhausted` pacing bounds: the cooldown runs
/// until the pool's earliest reopen (the next exhaustion
/// after a key returns is a new transition and fires),
/// clamped to [60s, 24h] — the floor stops a sub-minute
/// pacing window from re-alerting on every mark, the
/// ceiling stops an absurd configured auth cooldown (up to
/// 7 days) from suppressing a genuinely new episode for
/// most of a week.
const EXHAUSTED_COOLDOWN_MIN: Duration = Duration::from_secs(60);
const EXHAUSTED_COOLDOWN_MAX: Duration = Duration::from_secs(24 * 3600);
/// Total delivery attempts per event (1 initial + 3 retries).
const MAX_ATTEMPTS: u32 = 4;
/// Per-attempt wall-clock bound (connect + send; the
/// response body is never read).
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Ceiling on a receiver's `Retry-After` hint (wave 57
/// audit): the hint floors the retry delay on 429/503, but
/// one receiver must not stall the sequential delivery
/// queue (and every alert behind it) for an unbounded
/// stated window. A longer stated wait retries at the
/// ceiling; attempts stay bounded either way.
const RETRY_AFTER_MAX: Duration = Duration::from_secs(60);

/// One alert event, serialized once at enqueue: retries send
/// byte-identical bodies (only the signing timestamp moves),
/// so receiver dedupe on `id` is sound.
#[derive(Debug, Clone)]
pub struct AlertEvent {
    pub id: String,
    pub event: &'static str,
    /// Unix seconds at emission.
    pub timestamp: i64,
    pub severity: &'static str,
    pub message: String,
    pub data: Value,
}

impl AlertEvent {
    fn body(&self) -> String {
        json!({
            "id": self.id,
            "event": self.event,
            "timestamp": self.timestamp,
            "severity": self.severity,
            "message": self.message,
            "data": self.data,
        })
        .to_string()
    }
}

/// A queued delivery: the event plus the config snapshot it
/// was emitted under, so a hot reload mid-queue cannot
/// reroute an already-emitted alert to a new endpoint (or
/// sign it with a new secret).
struct Job {
    event: AlertEvent,
    url: String,
    secret: Option<String>,
    allow_private: bool,
}

/// Counters for `GET /api/status`. Counts only — no URL, no
/// host, no secret ever leaves through here.
#[derive(Debug, Clone, Copy, Default)]
pub struct AlertCounters {
    pub queued_total: u64,
    pub delivered_total: u64,
    pub failed_total: u64,
    pub dropped_total: u64,
    pub suppressed_total: u64,
}

/// Outcome of one `POST /api/alerts/test` attempt, so the
/// route can answer 200 / 429 / 503 honestly instead of
/// folding the rate limit into "queue unavailable".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TestPingOutcome {
    Queued(String),
    RateLimited { retry_after_secs: u64 },
    Unavailable,
}

/// The alert sink owned by `AppState`: current config
/// snapshot, bounded queue, cooldown table, counters. The
/// worker task spawns lazily on the first enqueue (config
/// reload can enable alerts on a server that started without
/// them, and a server with alerts off never spawns anything).
pub struct AlertSink {
    /// Weak self-reference so the `ProviderEventSink`
    /// implementation (called with `&self` inline on the
    /// request path) can reach the worker-spawning enqueue
    /// path, which needs an `Arc` for the worker task.
    self_weak: Weak<AlertSink>,
    /// Config snapshot paired with its webhook secret,
    /// resolved once at construction / reload (wave 58
    /// audit): the provider-event path runs inline on a
    /// request, so it must never synchronously read a
    /// `file:` secret (or the environment) to enqueue.
    /// Rotating the secret file/env value takes effect on
    /// the next config reload — `set_config` re-resolves
    /// even when the stated config is unchanged — and the
    /// pairing is atomic, so an enqueue never signs with a
    /// previous config's secret under a new config's URL.
    /// The `Err` arm carries the resolution failure reason
    /// (names the variable/path, never a value); enqueue
    /// drops fail-closed on it, exactly as a live
    /// resolution failure did.
    config: RwLock<(AlertsConfig, Result<Option<String>, String>)>,
    sender: tokio::sync::mpsc::Sender<Job>,
    receiver: Mutex<Option<tokio::sync::mpsc::Receiver<Job>>>,
    worker_started: Mutex<bool>,
    /// (event, scope) -> cooldown expiry instant, stored at
    /// reserve as `now + cooldown` (wave 57 audit: comparing
    /// elapsed time against the *next* event's cooldown
    /// missed a new exhaustion after a short reopen and
    /// duplicated one inside a long reopen). Budget scopes
    /// carry the UTC day start, so each budget event fires
    /// at most once per UTC day (the 24h cooldown and the
    /// day reset coincide); stale entries are pruned on
    /// insert.
    cooldowns: Mutex<HashMap<(String, String), Instant>>,
    /// (event, scope) -> last enqueue drop, for the negative
    /// cooldown (see `DROP_NEGATIVE_COOLDOWN`). Distinct from
    /// the day cooldowns above: a drop never consumes the
    /// day, it only paces the retry.
    drop_cooldowns: Mutex<HashMap<(String, String), Instant>>,
    /// Last successfully queued `test.ping` (rate limit,
    /// see `TEST_PING_MIN_INTERVAL`). Recorded only on a
    /// successful queue, like the budget cooldowns.
    last_test_ping: Mutex<Option<Instant>>,
    next_id: AtomicU64,
    queued_total: AtomicU64,
    delivered_total: AtomicU64,
    failed_total: AtomicU64,
    dropped_total: AtomicU64,
    suppressed_total: AtomicU64,
}

impl AlertSink {
    pub fn new(config: AlertsConfig) -> Arc<Self> {
        let resolved_secret = resolve_config_secret(&config);
        let (sender, receiver) = tokio::sync::mpsc::channel(QUEUE_CAPACITY);
        Arc::new_cyclic(|self_weak| Self {
            self_weak: self_weak.clone(),
            config: RwLock::new((config, resolved_secret)),
            sender,
            receiver: Mutex::new(Some(receiver)),
            worker_started: Mutex::new(false),
            cooldowns: Mutex::new(HashMap::new()),
            drop_cooldowns: Mutex::new(HashMap::new()),
            last_test_ping: Mutex::new(None),
            next_id: AtomicU64::new(1),
            queued_total: AtomicU64::new(0),
            delivered_total: AtomicU64::new(0),
            failed_total: AtomicU64::new(0),
            dropped_total: AtomicU64::new(0),
            suppressed_total: AtomicU64::new(0),
        })
    }

    /// Hot-reload: swap the config snapshot. Already-queued
    /// jobs keep the snapshot they were emitted under. A
    /// changed config clears the drop negative cooldowns:
    /// the operator fixing the secret/target is exactly the
    /// cause clearing, and the event should fire on the next
    /// check, not up to a minute later. An unchanged reload
    /// (same values re-applied) keeps the pacing.
    pub fn set_config(&self, config: AlertsConfig) {
        // Resolve before the swap (reload is not a request
        // path), and re-resolve even for an unchanged stated
        // config: a rotated secret file/env value is picked
        // up here, never on the provider-event path.
        let resolved_secret = resolve_config_secret(&config);
        let changed = {
            let current = self.config.read();
            let (current, current_secret) = &*current;
            current.webhook_url != config.webhook_url
                || current.webhook_secret != config.webhook_secret
                || current.allow_private_targets != config.allow_private_targets
                || current.budget_threshold_pct != config.budget_threshold_pct
                || current.budget_events != config.budget_events
                || current.provider_events != config.provider_events
                // The stated reference is the same but what it
                // resolves to changed (rotation, or a file
                // that now reads): the drop cause cleared
                // exactly as a stated-config change clears it.
                || *current_secret != resolved_secret
        };
        *self.config.write() = (config, resolved_secret);
        if changed {
            self.drop_cooldowns.lock().clear();
        }
    }

    pub fn config_snapshot(&self) -> AlertsConfig {
        self.config.read().0.clone()
    }

    pub fn counters(&self) -> AlertCounters {
        AlertCounters {
            queued_total: self.queued_total.load(Ordering::Relaxed),
            delivered_total: self.delivered_total.load(Ordering::Relaxed),
            failed_total: self.failed_total.load(Ordering::Relaxed),
            dropped_total: self.dropped_total.load(Ordering::Relaxed),
            suppressed_total: self.suppressed_total.load(Ordering::Relaxed),
        }
    }

    fn mint_id(&self) -> String {
        let n = self.next_id.fetch_add(1, Ordering::Relaxed);
        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        format!("evt_{ms}_{n}")
    }

    /// Cooldown gate: reserves `(event, scope)` until
    /// `now + cooldown` and returns that expiry instant
    /// when no stored expiry is still in the future;
    /// `None` (counted as suppressed) when one is. The
    /// stored expiry decides, never the new event's
    /// cooldown length (wave 57 audit). The reservation is what keeps concurrent checks
    /// from double-firing, but it is only *kept* when the
    /// alert actually queues: the caller rolls it back via
    /// [`Self::cooldown_rollback`] when enqueue drops the
    /// alert (wave 55 audit A1 — recording first and dropping
    /// second lost the event for the whole UTC day).
    fn cooldown_reserve(&self, event: &str, scope: &str, cooldown: Duration) -> Option<Instant> {
        self.cooldown_reserve_at(event, scope, cooldown, Instant::now())
    }

    fn cooldown_reserve_at(
        &self,
        event: &str,
        scope: &str,
        cooldown: Duration,
        now: Instant,
    ) -> Option<Instant> {
        let mut table = self.cooldowns.lock();
        // Prune stale entries so the table cannot grow with
        // day-scoped keys forever.
        table.retain(|_, expiry| {
            *expiry > now || now.duration_since(*expiry) < Duration::from_secs(48 * 3600)
        });
        let key = (event.to_string(), scope.to_string());
        if let Some(expiry) = table.get(&key) {
            if *expiry > now {
                self.suppressed_total.fetch_add(1, Ordering::Relaxed);
                return None;
            }
        }
        let expiry = now + cooldown;
        table.insert(key, expiry);
        Some(expiry)
    }

    /// Undo a [`Self::cooldown_reserve`] whose alert never
    /// queued, so the next check can fire once the drop
    /// cause (unresolvable secret, full queue) clears. Only
    /// the exact reservation is removed: a newer entry for
    /// the same key (a later successful queue) stands.
    fn cooldown_rollback(&self, event: &str, scope: &str, reserved_expiry: Instant) {
        let mut table = self.cooldowns.lock();
        let key = (event.to_string(), scope.to_string());
        if table.get(&key) == Some(&reserved_expiry) {
            table.remove(&key);
        }
    }

    /// True (counted as suppressed) when this event dropped
    /// at enqueue within the negative-cooldown window: the
    /// check does not re-attempt, log, or count another drop.
    fn drop_cooldown_active(&self, event: &str, scope: &str) -> bool {
        let now = Instant::now();
        let mut table = self.drop_cooldowns.lock();
        table.retain(|_, at| now.duration_since(*at) < DROP_NEGATIVE_COOLDOWN);
        if table.contains_key(&(event.to_string(), scope.to_string())) {
            self.suppressed_total.fetch_add(1, Ordering::Relaxed);
            return true;
        }
        false
    }

    /// Reserve-then-enqueue for one cooled event (budget or
    /// provider): the cooldown is consumed only by an alert
    /// that queued. A drop rolls the reservation back and
    /// starts the negative cooldown instead (recorded before
    /// the rollback, so no instant has neither gate held),
    /// so the event can refire once the cause clears, paced
    /// by the negative window.
    fn enqueue_cooled_event(
        &self,
        event: &'static str,
        severity: &'static str,
        message: String,
        data: Value,
        scope: &str,
        cooldown: Duration,
    ) {
        if self.drop_cooldown_active(event, scope) {
            return;
        }
        let Some(reserved_expiry) = self.cooldown_reserve(event, scope, cooldown) else {
            return;
        };
        if self.enqueue(event, severity, message, data).is_none() {
            self.drop_cooldowns
                .lock()
                .insert((event.to_string(), scope.to_string()), Instant::now());
            self.cooldown_rollback(event, scope, reserved_expiry);
        }
    }

    /// Enqueue one event under the current config. Returns
    /// the event id when queued, `None` when alerts are off,
    /// the secret cannot resolve (fail closed: never send
    /// unsigned when a secret is configured), or the queue is
    /// full (drop + count). Never blocks, never awaits, and
    /// never touches the filesystem or environment: the
    /// secret was resolved at construction/reload (wave 58
    /// audit), so the provider-event path that calls this
    /// inline on a request does no synchronous secret-file
    /// read. Queue capacity is checked before the cached
    /// secret is even consulted, so a full queue drops
    /// without secret work of any kind; `try_send` below
    /// stays the authoritative gate under races.
    fn enqueue(
        &self,
        event: &'static str,
        severity: &'static str,
        message: String,
        data: Value,
    ) -> Option<String> {
        let (cfg, resolved_secret) = self.config.read().clone();
        let url = cfg.webhook_url.as_deref()?.trim().to_string();
        if url.is_empty() {
            return None;
        }
        if self.sender.capacity() == 0 {
            self.dropped_total.fetch_add(1, Ordering::Relaxed);
            tracing::warn!(event, "alert dropped: delivery queue full");
            return None;
        }
        let secret = match resolved_secret {
            Ok(secret) => secret,
            Err(reason) => {
                // Reason names the env var / file path,
                // never a value.
                tracing::warn!(
                    event,
                    "alert dropped: webhook secret cannot resolve ({reason})"
                );
                self.dropped_total.fetch_add(1, Ordering::Relaxed);
                return None;
            }
        };
        let alert = AlertEvent {
            id: self.mint_id(),
            event,
            timestamp: now_unix_secs(),
            severity,
            message,
            data,
        };
        let id = alert.id.clone();
        let job = Job {
            event: alert,
            url,
            secret,
            allow_private: cfg.allow_private_targets,
        };
        self.ensure_worker();
        match self.sender.try_send(job) {
            Ok(()) => {
                self.queued_total.fetch_add(1, Ordering::Relaxed);
                Some(id)
            }
            Err(_) => {
                self.dropped_total.fetch_add(1, Ordering::Relaxed);
                tracing::warn!(event, "alert dropped: delivery queue full");
                None
            }
        }
    }

    /// `test.ping` for `POST /api/alerts/test`: bypasses the
    /// budget cooldowns (the operator asked explicitly) but
    /// carries its own rate limit (wave 55 audit A4), and is
    /// still bounded by the queue. The limit is consumed
    /// only by a ping that actually queues, so a dropped
    /// ping (full queue, unresolvable secret) does not lock
    /// the operator out of retrying.
    pub fn enqueue_test_ping(&self) -> TestPingOutcome {
        // Held across the enqueue so concurrent test calls
        // cannot both pass the spacing check; enqueue never
        // blocks or re-enters this lock.
        let mut last = self.last_test_ping.lock();
        if let Some(at) = *last {
            let elapsed = at.elapsed();
            if elapsed < TEST_PING_MIN_INTERVAL {
                let remaining = TEST_PING_MIN_INTERVAL - elapsed;
                return TestPingOutcome::RateLimited {
                    retry_after_secs: retry_after_secs(remaining),
                };
            }
        }
        match self.enqueue(
            "test.ping",
            "info",
            "Vibe Router webhook test ping".to_string(),
            json!({}),
        ) {
            Some(id) => {
                *last = Some(Instant::now());
                TestPingOutcome::Queued(id)
            }
            None => TestPingOutcome::Unavailable,
        }
    }

    /// Daily-budget evaluation, called after spend is noted
    /// and after a budget refresh. `spent`/`cap` are
    /// micro-dollars; `day_start` scopes the once-per-day
    /// cooldown. At/over the cap: `budget.exhausted` only
    /// (a jump straight past the threshold does not also
    /// fire the warning). Below the cap but at/past the
    /// threshold percent: `budget.threshold_crossed`.
    pub fn check_budget(&self, cap_micros: u64, spent_micros: u64, day_start: i64) {
        let cfg = self.config_snapshot();
        if !cfg.enabled() || !cfg.budget_events || cap_micros == 0 {
            return;
        }
        let data = json!({
            "cap_micros": cap_micros,
            "spent_today_micros": spent_micros,
            "remaining_micros": cap_micros.saturating_sub(spent_micros),
            "threshold_pct": cfg.budget_threshold_pct,
            "day_start_unix": day_start,
        });
        // Cooldown scopes carry the cap (and, for the
        // threshold event, the threshold percent) beside
        // the day (wave 58 audit): raising the cap mid-day
        // is a new budget, so crossing/exhausting the new
        // cap must alert even though the old cap already
        // did today, and a changed threshold percent is a
        // new crossing line. The exhausted scope omits the
        // percent — the cap is the whole fact there.
        if spent_micros >= cap_micros {
            let scope = format!("budget:{day_start}:cap:{cap_micros}");
            self.enqueue_cooled_event(
                "budget.exhausted",
                "critical",
                "Daily budget exhausted: routing is restricted to known-free models".to_string(),
                data,
                &scope,
                Duration::from_secs(24 * 3600),
            );
            return;
        }
        // spent >= pct% of cap, in u128 so a huge cap cannot
        // overflow the comparison.
        let crossed = (spent_micros as u128) * 100
            >= (cap_micros as u128) * (cfg.budget_threshold_pct as u128);
        if crossed {
            let scope = format!(
                "budget:{day_start}:cap:{cap_micros}:pct:{}",
                cfg.budget_threshold_pct
            );
            self.enqueue_cooled_event(
                "budget.threshold_crossed",
                "warning",
                format!(
                    "Daily budget threshold crossed: {}% of the cap spent",
                    cfg.budget_threshold_pct
                ),
                data,
                &scope,
                Duration::from_secs(24 * 3600),
            );
        }
    }

    /// One provider transition from the transport (wave 56
    /// batch B). Gated on the webhook being configured and
    /// `alerts.provider_events` — both read from the live
    /// config snapshot, so a hot-reload toggle applies to
    /// the next transition and an off period consumes no
    /// cooldown. Cooldown per (event, provider): auth
    /// failures pace at 30 minutes, exhaustion until the
    /// earliest reopen clamped to [60s, 24h] (see the
    /// constants). The payload is operator facts only:
    /// provider id, upstream status, pool counts, reopen
    /// seconds — never a key index/identity/secret, model,
    /// or prompt (the core event type cannot carry them).
    fn handle_provider_event(&self, event: ProviderEvent) {
        let cfg = self.config_snapshot();
        if !cfg.enabled() || !cfg.provider_events {
            return;
        }
        let (severity, message, cooldown) = match event.kind {
            ProviderEventKind::AuthFailed => (
                "warning",
                match event.upstream_status {
                    Some(status) => format!(
                        "Provider `{}` key authentication failed (upstream {status}): key retired",
                        event.provider_id
                    ),
                    None => format!(
                        "Provider `{}` key authentication failed: key retired",
                        event.provider_id
                    ),
                },
                CREDENTIAL_FAULT_COOLDOWN,
            ),
            ProviderEventKind::SecretUnresolvable => (
                "warning",
                format!(
                    "Provider `{}` has a configured secret that cannot be resolved",
                    event.provider_id
                ),
                CREDENTIAL_FAULT_COOLDOWN,
            ),
            ProviderEventKind::Exhausted => (
                "critical",
                format!(
                    "Provider `{}` exhausted: no healthy keys remain",
                    event.provider_id
                ),
                exhausted_cooldown(event.reopen_after),
            ),
        };
        let data = json!({
            "provider": event.provider_id,
            "upstream_status": event.upstream_status,
            "healthy_keys": event.healthy_keys,
            "total_keys": event.total_keys,
            "reopen_after_secs": event.reopen_after.map(ceil_secs),
        });
        let scope = format!("provider:{}", event.provider_id);
        self.enqueue_cooled_event(event.kind.name(), severity, message, data, &scope, cooldown);
    }

    fn ensure_worker(&self) {
        let mut started = self.worker_started.lock();
        if *started {
            return;
        }
        let Some(mut receiver) = self.receiver.lock().take() else {
            return;
        };
        // Enqueue is called from request/admin paths, always
        // inside the runtime; if that ever stops being true,
        // leave the receiver in place for a later call rather
        // than panicking on spawn.
        if tokio::runtime::Handle::try_current().is_err() {
            *self.receiver.lock() = Some(receiver);
            return;
        }
        let Some(sink) = self.self_weak.upgrade() else {
            // The sink is being dropped; nothing can queue
            // behind this call. Leave the receiver in place
            // rather than spawning a worker for a dead sink.
            *self.receiver.lock() = Some(receiver);
            return;
        };
        *started = true;
        tokio::spawn(async move {
            while let Some(job) = receiver.recv().await {
                sink.deliver(job).await;
            }
        });
    }

    /// Deliver one job with bounded retries. Sequential by
    /// design: one worker, alerts are rare, and ordering per
    /// receiver stays emission order.
    async fn deliver(&self, job: Job) {
        let host = url::Url::parse(&job.url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_string))
            .unwrap_or_else(|| "<invalid>".to_string());
        let body = job.event.body();
        for attempt in 1..=MAX_ATTEMPTS {
            match self.attempt(&job, &body).await {
                AttemptOutcome::Delivered(status) => {
                    self.delivered_total.fetch_add(1, Ordering::Relaxed);
                    tracing::info!(
                        event = job.event.event,
                        host = %host,
                        status,
                        attempt,
                        "alert webhook delivered"
                    );
                    return;
                }
                AttemptOutcome::Retryable(reason, retry_after) => {
                    if attempt == MAX_ATTEMPTS {
                        self.failed_total.fetch_add(1, Ordering::Relaxed);
                        tracing::warn!(
                            event = job.event.event,
                            host = %host,
                            attempts = MAX_ATTEMPTS,
                            reason = %reason,
                            "alert webhook delivery failed after retries"
                        );
                        return;
                    }
                    tokio::time::sleep(retry_delay(attempt, &job.event.id, retry_after)).await;
                }
                AttemptOutcome::Permanent(reason) => {
                    self.failed_total.fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(
                        event = job.event.event,
                        host = %host,
                        attempt,
                        reason = %reason,
                        "alert webhook delivery failed (not retryable)"
                    );
                    return;
                }
            }
        }
    }

    async fn attempt(&self, job: &Job, body: &str) -> AttemptOutcome {
        // Re-validate at delivery: config could have been
        // hand-edited between load and now only via reload
        // (which validates), but the check is cheap and the
        // invariant "what we dial passed the policy" should
        // not depend on that reasoning.
        if let Err(e) = vibe_router_config::validate_alert_webhook_url(&job.url, job.allow_private)
        {
            return AttemptOutcome::Permanent(format!("target rejected: {e}"));
        }
        let parsed = match url::Url::parse(&job.url) {
            Ok(u) => u,
            Err(_) => return AttemptOutcome::Permanent("target is not a valid URL".into()),
        };
        let client = match build_pinned_client(&parsed, job.allow_private).await {
            Ok(client) => client,
            Err(outcome) => return outcome,
        };
        let timestamp = now_unix_secs();
        let mut request = client
            .post(parsed)
            .header("content-type", "application/json")
            .header("x-webhook-id", &job.event.id)
            .header("x-webhook-event", job.event.event)
            .header("x-webhook-timestamp", timestamp.to_string())
            .body(body.to_string());
        if let Some(secret) = &job.secret {
            let signature = sign(secret.as_bytes(), timestamp, body.as_bytes());
            request = request.header("x-webhook-signature", format!("sha256={signature}"));
        }
        let response = match request.send().await {
            Ok(response) => response,
            // Transport errors (DNS, connect, TLS, timeout)
            // are transient by default. The error's Display
            // can carry the full URL, so only its kind-ish
            // classification is logged, never the error text.
            Err(e) => {
                return AttemptOutcome::Retryable(transport_reason(&e).to_string(), None);
            }
        };
        // Classify from the status alone, without waiting
        // for the body (wave 57 audit): the client is built
        // fresh per attempt, so draining for keep-alive
        // reuse bought nothing and a receiver stalling its
        // body held the sequential worker until the attempt
        // timeout. Dropping the response closes the
        // connection; the body is never materialised. The
        // `Retry-After` hint is read from the headers here,
        // before the drop.
        let status = response.status().as_u16();
        let retry_after = retry_after_hint(response.headers(), now_unix_ms());
        classify_status(status, retry_after)
    }
}

/// The transport's provider-transition hook. Called inline
/// on the request path: everything here is a config read, a
/// cooldown-table lock, and a bounded `try_send` — never
/// blocking, never failing the request.
impl ProviderEventSink for AlertSink {
    fn provider_event(&self, event: ProviderEvent) {
        self.handle_provider_event(event);
    }
}

/// `provider.exhausted` cooldown for one transition: until
/// the earliest reopen, clamped to the stated bounds; an
/// unknown reopen (a race emptied the snapshot) paces at
/// the floor.
fn exhausted_cooldown(reopen_after: Option<Duration>) -> Duration {
    reopen_after
        .unwrap_or(EXHAUSTED_COOLDOWN_MIN)
        .clamp(EXHAUSTED_COOLDOWN_MIN, EXHAUSTED_COOLDOWN_MAX)
}

/// Whole seconds, ceiling: a reopen 59.9s out stated as 59
/// would tell the operator to retry inside the window.
fn ceil_secs(duration: Duration) -> u64 {
    duration.as_secs() + u64::from(duration.subsec_nanos() > 0)
}

enum AttemptOutcome {
    Delivered(u16),
    /// Reason, plus the receiver's `Retry-After` hint when
    /// it stated one on a 429/503 (floors the retry delay,
    /// clamped to `RETRY_AFTER_MAX`).
    Retryable(String, Option<Duration>),
    Permanent(String),
}

/// Retry classification: 2xx delivered; 408/425/429/5xx and
/// transport errors retry; every other status (including
/// 3xx — redirects are never followed, so a redirect is a
/// misconfigured receiver, not a hop to chase) is permanent.
/// A `Retry-After` hint is honoured only on 425/429/503, the
/// statuses that state a wait (wave 57 audit).
fn classify_status(status: u16, retry_after: Option<Duration>) -> AttemptOutcome {
    match status {
        200..=299 => AttemptOutcome::Delivered(status),
        408 | 425 | 429 | 500..=599 => AttemptOutcome::Retryable(
            format!("receiver answered {status}"),
            retry_after.filter(|_| matches!(status, 425 | 429 | 503)),
        ),
        _ => AttemptOutcome::Permanent(format!("receiver answered {status}")),
    }
}

/// The receiver's `Retry-After` hint, clamped to
/// `RETRY_AFTER_MAX`: delta-seconds or HTTP-date, parsed by
/// the health crate's existing parser (the same one the
/// upstream cooldown path uses). The first header value
/// that parses wins; garbage states nothing.
fn retry_after_hint(headers: &reqwest::header::HeaderMap, now_ms: u64) -> Option<Duration> {
    headers
        .get_all(reqwest::header::RETRY_AFTER)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .find_map(|value| vibe_router_health::parse_retry_after_ms(value, now_ms))
        .map(|ms| Duration::from_millis(ms).min(RETRY_AFTER_MAX))
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// `Retry-After` seconds for a remaining rate-limit window:
/// the ceiling, never the truncation (wave 56 audit — 4.9s
/// remaining answered `4`, so a client honouring the header
/// retried inside the window and was refused again), and
/// never zero.
fn retry_after_secs(remaining: Duration) -> u64 {
    (remaining.as_secs() + u64::from(remaining.subsec_nanos() > 0)).max(1)
}

fn transport_reason(e: &reqwest::Error) -> &'static str {
    if e.is_timeout() {
        "attempt timed out"
    } else if e.is_connect() {
        "connect failed"
    } else if e.is_request() {
        "request failed"
    } else {
        "transport failed"
    }
}

/// Backoff before retry `attempt + 1`: 1s, 2s, 4s plus a
/// deterministic per-event jitter (0..250ms from the id hash)
/// so a fleet of routers alerting one receiver does not
/// retry in lockstep. No rand dependency for 250ms of jitter.
fn retry_backoff(attempt: u32, event_id: &str) -> Duration {
    let base_ms = 1000u64 << (attempt - 1).min(3);
    let hash = event_id
        .bytes()
        .fold(0u64, |acc, b| acc.wrapping_mul(31).wrapping_add(b as u64));
    Duration::from_millis(base_ms + hash % 250)
}

/// Delay before the next attempt: the backoff, floored by
/// the receiver's `Retry-After` hint when it stated one
/// (wave 57 audit — the hint was ignored and the retry
/// landed inside the stated window), the hint clamped to
/// `RETRY_AFTER_MAX` so one receiver cannot stall the
/// queue unboundedly.
fn retry_delay(attempt: u32, event_id: &str, retry_after: Option<Duration>) -> Duration {
    let backoff = retry_backoff(attempt, event_id);
    match retry_after {
        Some(hint) => backoff.max(hint.min(RETRY_AFTER_MAX)),
        None => backoff,
    }
}

/// Why resolving the webhook hostname produced no usable
/// answers. Every variant is transient (wave 56 audit): a
/// resolution timeout, a lookup failure (NXDOMAIN, SERVFAIL,
/// a resolver hiccup), or an empty answer says nothing about
/// the next attempt a second later, so the delivery retries
/// instead of failing the alert permanently on first sight.
/// What stays permanent is an answer that *did* arrive and
/// is refused by policy (see `check_resolved_addrs`): a
/// retry must never eventually succeed through a different
/// answer to a name that resolves private/metadata.
enum ResolutionFailure {
    Timeout,
    Lookup,
    Empty,
}

impl ResolutionFailure {
    fn outcome(self) -> AttemptOutcome {
        let reason = match self {
            ResolutionFailure::Timeout => "webhook host resolution timed out",
            ResolutionFailure::Lookup => "webhook host could not be resolved",
            ResolutionFailure::Empty => "webhook host resolved to no addresses",
        };
        AttemptOutcome::Retryable(reason.to_string(), None)
    }
}

/// Policy check over one resolution's answers: any
/// always-blocked address, or (without `allow_private`) any
/// non-public one, refuses the attempt permanently — the
/// name answered, and the answer is the problem, not the
/// moment.
fn check_resolved_addrs(addrs: &[SocketAddr], allow_private: bool) -> Result<(), AttemptOutcome> {
    for addr in addrs {
        if alert_ip_always_blocked(addr.ip()) {
            return Err(AttemptOutcome::Permanent(
                "webhook host resolves to a link-local/metadata address".to_string(),
            ));
        }
        // DNS answers, not literals: fake-IP placeholder
        // ranges are exempt exactly as in the upstream guard
        // (wave 55 audit A2); the always-blocked check above
        // still refuses metadata/link-local answers.
        if !allow_private && alert_ip_non_public_resolved(addr.ip()) {
            return Err(AttemptOutcome::Permanent(
                "webhook host resolves to a loopback/private address".to_string(),
            ));
        }
    }
    Ok(())
}

/// Build the per-attempt HTTP client: no redirects, no
/// environment proxies, bounded timeouts, and — for hostname
/// targets — DNS answers validated then pinned, so the
/// checked address is the dialed address. Literal-IP targets
/// need no pinning (the literal was validated). Errors carry
/// their retry classification (see `ResolutionFailure` /
/// `check_resolved_addrs`); a hostless URL and a client that
/// cannot build are permanent misconfiguration.
async fn build_pinned_client(
    url: &url::Url,
    allow_private: bool,
) -> Result<reqwest::Client, AttemptOutcome> {
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(ATTEMPT_TIMEOUT);
    match url.host() {
        Some(url::Host::Ipv4(_)) | Some(url::Host::Ipv6(_)) => {}
        Some(url::Host::Domain(host)) => {
            let port = url.port_or_known_default().unwrap_or(443);
            // Gated resolution (wave 108 batch B): bare
            // `lookup_host` abandoned one blocking
            // getaddrinfo per retry against a wedged
            // resolver, piling queued lookups beside
            // storage scans — the wave-106 herd class.
            // Same 3s budget and verdicts.
            let addrs: Vec<SocketAddr> = vibe_router_providers::resolve_host_bounded_detailed(
                host,
                port,
                Duration::from_secs(3),
            )
            .await
            .map_err(|e| {
                use vibe_router_providers::DnsResolveError;
                match e {
                    DnsResolveError::Timeout => ResolutionFailure::Timeout,
                    DnsResolveError::Lookup => ResolutionFailure::Lookup,
                    DnsResolveError::Empty => ResolutionFailure::Empty,
                }
                .outcome()
            })?;
            check_resolved_addrs(&addrs, allow_private)?;
            builder = builder.resolve_to_addrs(host, &addrs);
        }
        None => {
            return Err(AttemptOutcome::Permanent(
                "webhook URL has no host".to_string(),
            ))
        }
    }
    builder.build().map_err(|_| {
        AttemptOutcome::Permanent("webhook HTTP client could not be built".to_string())
    })
}

/// Resolve a config's webhook secret once, at sink
/// construction / reload (wave 58 audit): `None` stated is
/// `Ok(None)` (unsigned deliveries), a stated secret is
/// its resolved value or the failure reason enqueue drops
/// on. This is the only resolution site — enqueue reads
/// the cached outcome, so no request path reads a secret
/// file synchronously.
fn resolve_config_secret(config: &AlertsConfig) -> Result<Option<String>, String> {
    match config.webhook_secret.as_deref() {
        None => Ok(None),
        Some(raw) => resolve_webhook_secret(raw).map(Some),
    }
}

/// Resolve `alerts.webhook_secret`: literal, `env:NAME`, or
/// `file:/path`, mirroring provider-secret semantics. Error
/// strings name the variable/path, never a value.
fn resolve_webhook_secret(raw: &str) -> Result<String, String> {
    use vibe_router_core::SecretRef;
    let secret = match SecretRef::parse(raw) {
        SecretRef::Env(name) => {
            // A name that cannot exist (`env:A=B`) is a
            // named failure, never a lookup (wave 88 batch
            // A): config load rejects it, this covers
            // code-built configs. The name never echoes.
            if !vibe_router_core::valid_env_name(&name) {
                return Err(
                    "alerts.webhook_secret names a variable that is not a valid \
                     environment variable name"
                        .to_string(),
                );
            }
            vibe_router_core::lookup_env_var(&name)
                .ok_or_else(|| format!("environment variable `{name}` is not set"))?
        }
        SecretRef::File(path) => {
            // Shared core reader: regular files only, so a
            // FIFO/device is refused before open (wave 80
            // batch C) instead of blocking sink
            // construction/reload forever; 64 KiB cap.
            vibe_router_core::read_secret_file(&path)
                .map(|text| text.trim().to_string())
                .map_err(|e| e.to_string())?
        }
        SecretRef::Literal(value) => value,
        SecretRef::Empty => return Err("webhook secret is empty".to_string()),
    };
    if secret.trim().is_empty() {
        return Err("webhook secret resolves to an empty value".to_string());
    }
    Ok(secret)
}

/// HMAC-SHA256 (RFC 2104) over `"{timestamp}.{body}"`, hex.
/// Hand-rolled over the workspace's existing `sha2` — the
/// `hmac` crate is not in the tree and this wave adds no new
/// crates. Pinned by an RFC 4231 test vector below.
pub fn sign(secret: &[u8], timestamp: i64, body: &[u8]) -> String {
    let mut message = timestamp.to_string().into_bytes();
    message.push(b'.');
    message.extend_from_slice(body);
    hex(&hmac_sha256(secret, &message))
}

fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut key_block = [0u8; BLOCK];
    if key.len() > BLOCK {
        let digest = Sha256::digest(key);
        key_block[..32].copy_from_slice(&digest);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(key_block.map(|b| b ^ 0x36));
    inner.update(message);
    let inner_digest = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(key_block.map(|b| b ^ 0x5c));
    outer.update(inner_digest);
    outer.finalize().into()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_matches_rfc4231_and_signing_shape() {
        // RFC 4231 test case 2.
        let mac = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(
            hex(&mac),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        // RFC 4231 test case 6: key longer than the block.
        let mac = hmac_sha256(
            &[0xaa; 131],
            b"Test Using Larger Than Block-Size Key - Hash Key First",
        );
        assert_eq!(
            hex(&mac),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
        // Signing covers timestamp + "." + raw body exactly.
        let expected = hex(&hmac_sha256(b"s3cret", b"1700000000.{\"a\":1}"));
        assert_eq!(sign(b"s3cret", 1_700_000_000, b"{\"a\":1}"), expected);
        assert_ne!(sign(b"s3cret", 1_700_000_001, b"{\"a\":1}"), expected);
        assert_ne!(sign(b"other", 1_700_000_000, b"{\"a\":1}"), expected);
    }

    #[cfg(unix)]
    #[test]
    fn fifo_webhook_secret_is_refused_not_hung_on() {
        // Wave 80 batch C: a FIFO webhook secret blocked
        // sink construction/reload forever on open.
        let dir =
            std::env::temp_dir().join(format!("vibe-router-alert-fifo-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fifo = dir.join("webhook.fifo");
        let _ = std::fs::remove_file(&fifo);
        assert!(std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success());
        let err = resolve_webhook_secret(&format!("file:{}", fifo.display()))
            .expect_err("FIFO secret refused");
        assert!(err.contains("regular file"), "{err}");
        assert!(err.contains("webhook.fifo"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_webhook_env_name_is_error_not_panic_wave88() {
        // Wave 88 batch A: `env:A=B` validated exit-0, then
        // failed resolving at sink construction.
        let err = resolve_webhook_secret("env:A=B").expect_err("invalid name refused");
        assert!(err.contains("alerts.webhook_secret"), "{err}");
        assert!(
            err.contains("not a valid environment variable name"),
            "{err}"
        );
        assert!(!err.contains("A=B"), "name echoed: {err}");
    }

    #[test]
    fn retry_classification() {
        assert!(matches!(
            classify_status(200, None),
            AttemptOutcome::Delivered(200)
        ));
        assert!(matches!(
            classify_status(204, None),
            AttemptOutcome::Delivered(204)
        ));
        for status in [408, 429, 500, 502, 503] {
            assert!(
                matches!(classify_status(status, None), AttemptOutcome::Retryable(..)),
                "{status} must retry"
            );
        }
        for status in [301, 302, 400, 401, 403, 404, 422] {
            assert!(
                matches!(classify_status(status, None), AttemptOutcome::Permanent(_)),
                "{status} must not retry"
            );
        }
    }

    #[test]
    fn retry_after_hint_floors_delay_and_is_clamped() {
        // Wave 57 audit: 429/503 `Retry-After` (delta-seconds
        // and HTTP-date) floors the retry delay, clamped so
        // one receiver cannot stall the sequential queue;
        // other statuses do not carry the hint.
        let hint = Some(Duration::from_secs(30));
        assert!(matches!(
            classify_status(429, hint),
            AttemptOutcome::Retryable(_, Some(d)) if d == Duration::from_secs(30)
        ));
        assert!(matches!(
            classify_status(503, hint),
            AttemptOutcome::Retryable(_, Some(_))
        ));
        assert!(matches!(
            classify_status(500, hint),
            AttemptOutcome::Retryable(_, None)
        ));
        assert!(matches!(
            classify_status(408, hint),
            AttemptOutcome::Retryable(_, None)
        ));
        // Floor, not replacement: a short hint never shortens
        // the backoff, a long one raises it to the ceiling.
        let backoff = retry_backoff(1, "evt_x");
        assert_eq!(retry_delay(1, "evt_x", None), backoff);
        assert_eq!(
            retry_delay(1, "evt_x", Some(Duration::from_millis(10))),
            backoff
        );
        assert_eq!(
            retry_delay(1, "evt_x", Some(Duration::from_secs(30))),
            Duration::from_secs(30)
        );
        assert_eq!(
            retry_delay(1, "evt_x", Some(Duration::from_secs(86_400))),
            RETRY_AFTER_MAX
        );
        // Header parsing: delta-seconds, HTTP-date, garbage,
        // and the ceiling applied at parse time.
        let headers = |value: &str| {
            let mut map = reqwest::header::HeaderMap::new();
            map.insert(
                reqwest::header::RETRY_AFTER,
                reqwest::header::HeaderValue::from_str(value).expect("header value"),
            );
            map
        };
        assert_eq!(
            retry_after_hint(&headers("45"), 0),
            Some(Duration::from_secs(45))
        );
        assert_eq!(
            retry_after_hint(&headers("86400"), 0),
            Some(RETRY_AFTER_MAX)
        );
        assert_eq!(retry_after_hint(&headers("soon"), 0), None);
        assert_eq!(
            retry_after_hint(&reqwest::header::HeaderMap::new(), 0),
            None
        );
        // IMF-fixdate 30s ahead of `now_ms`
        // (Wed, 21 Oct 2015 07:28:00 GMT = 1445412480s).
        let now_ms = (1_445_412_480u64 - 30) * 1000;
        assert_eq!(
            retry_after_hint(&headers("Wed, 21 Oct 2015 07:28:00 GMT"), now_ms),
            Some(Duration::from_secs(30))
        );
        // A date in the past states "retry now": zero, which
        // never shortens the backoff.
        assert_eq!(
            retry_after_hint(&headers("Wed, 21 Oct 2015 07:28:00 GMT"), 1_445_412_480_000),
            Some(Duration::ZERO)
        );
    }

    #[test]
    fn cooldown_suppresses_repeat_within_window() {
        let sink = AlertSink::new(AlertsConfig::default());
        assert!(sink
            .cooldown_reserve("budget.exhausted", "budget:1", Duration::from_secs(3600))
            .is_some());
        assert!(sink
            .cooldown_reserve("budget.exhausted", "budget:1", Duration::from_secs(3600))
            .is_none());
        // A different scope (next UTC day) fires again.
        assert!(sink
            .cooldown_reserve("budget.exhausted", "budget:2", Duration::from_secs(3600))
            .is_some());
        // A different event in the same scope is independent.
        assert!(sink
            .cooldown_reserve(
                "budget.threshold_crossed",
                "budget:1",
                Duration::from_secs(3600)
            )
            .is_some());
        assert_eq!(sink.counters().suppressed_total, 1);
    }

    #[test]
    fn exhausted_cooldown_compares_against_stored_expiry_not_new_reopen() {
        // Wave 57 audit: the gate compared elapsed time
        // against the *new* event's cooldown, so a short
        // first reopen followed by a long one suppressed a
        // genuinely new exhaustion (missed alert), and a
        // long first reopen followed by a short remaining
        // reopen re-fired inside the same episode
        // (duplicate). The stored expiry decides.
        let t0 = Instant::now();
        // Missed-alert case: reopen=60 fires; at +120s a new
        // exhaustion with reopen=3600 must fire.
        let sink = AlertSink::new(AlertsConfig::default());
        assert!(sink
            .cooldown_reserve_at(
                "provider.exhausted",
                "provider:p",
                Duration::from_secs(60),
                t0
            )
            .is_some());
        assert!(sink
            .cooldown_reserve_at(
                "provider.exhausted",
                "provider:p",
                Duration::from_secs(3600),
                t0 + Duration::from_secs(120)
            )
            .is_some());
        // Duplicate case: reopen=3600 fires; a repeat at
        // +1801s stating the remaining reopen=1799 must not
        // fire, and at the stored expiry it may.
        let sink = AlertSink::new(AlertsConfig::default());
        assert!(sink
            .cooldown_reserve_at(
                "provider.exhausted",
                "provider:p",
                Duration::from_secs(3600),
                t0
            )
            .is_some());
        assert!(sink
            .cooldown_reserve_at(
                "provider.exhausted",
                "provider:p",
                Duration::from_secs(1799),
                t0 + Duration::from_secs(1801)
            )
            .is_none());
        assert!(sink
            .cooldown_reserve_at(
                "provider.exhausted",
                "provider:p",
                Duration::from_secs(60),
                t0 + Duration::from_secs(3600)
            )
            .is_some());
        // Constant-cooldown semantics (auth_failed 30m,
        // budget day) are unchanged by expiry storage.
        let sink = AlertSink::new(AlertsConfig::default());
        assert!(sink
            .cooldown_reserve_at(
                "provider.auth_failed",
                "provider:p",
                CREDENTIAL_FAULT_COOLDOWN,
                t0
            )
            .is_some());
        assert!(sink
            .cooldown_reserve_at(
                "provider.auth_failed",
                "provider:p",
                CREDENTIAL_FAULT_COOLDOWN,
                t0 + Duration::from_secs(1799)
            )
            .is_none());
        assert!(sink
            .cooldown_reserve_at(
                "provider.auth_failed",
                "provider:p",
                CREDENTIAL_FAULT_COOLDOWN,
                t0 + CREDENTIAL_FAULT_COOLDOWN
            )
            .is_some());
        // Rollback removes exactly the reservation made, so
        // a dropped alert can refire at once.
        let sink = AlertSink::new(AlertsConfig::default());
        let reserved = sink
            .cooldown_reserve_at(
                "provider.exhausted",
                "provider:p",
                Duration::from_secs(3600),
                t0,
            )
            .expect("first reserve");
        sink.cooldown_rollback("provider.exhausted", "provider:p", reserved);
        assert!(sink
            .cooldown_reserve_at(
                "provider.exhausted",
                "provider:p",
                Duration::from_secs(3600),
                t0
            )
            .is_some());
    }

    #[test]
    fn dns_resolution_failures_retry_policy_answers_do_not() {
        // Wave 56 audit: every build_pinned_client error was
        // permanent, so a transient DNS timeout/NXDOMAIN
        // killed the alert on the first attempt. Resolution
        // failures retry; answers refused by policy (private
        // or metadata, embedded forms included) stay
        // permanent even when allow_private is set.
        for failure in [
            ResolutionFailure::Timeout,
            ResolutionFailure::Lookup,
            ResolutionFailure::Empty,
        ] {
            assert!(
                matches!(failure.outcome(), AttemptOutcome::Retryable(..)),
                "resolution failure must retry"
            );
        }
        let addr = |s: &str| s.parse::<SocketAddr>().expect("socket addr");
        for (addrs, allow_private) in [
            (vec![addr("169.254.169.254:443")], true),
            (vec![addr("[64:ff9b::a9fe:a9fe]:443")], true),
            (vec![addr("[2002:a9fe:a9fe::1]:443")], true),
            (vec![addr("127.0.0.1:443")], false),
            (vec![addr("192.168.1.10:443")], false),
            // One bad answer among good ones still refuses.
            (vec![addr("8.8.8.8:443"), addr("10.0.0.1:443")], false),
        ] {
            assert!(
                matches!(
                    check_resolved_addrs(&addrs, allow_private),
                    Err(AttemptOutcome::Permanent(_))
                ),
                "{addrs:?} allow_private={allow_private} must be permanent"
            );
        }
        // Public answers pass; loopback passes only opted in;
        // a fake-IP placeholder answer passes resolved.
        assert!(check_resolved_addrs(&[addr("8.8.8.8:443")], false).is_ok());
        assert!(check_resolved_addrs(&[addr("127.0.0.1:443")], true).is_ok());
        assert!(check_resolved_addrs(&[addr("198.18.0.1:443")], false).is_ok());
    }

    #[test]
    fn retry_after_is_the_ceiling_never_zero() {
        // Wave 56 audit: truncation told a client to retry
        // inside the window.
        assert_eq!(retry_after_secs(Duration::from_millis(4_900)), 5);
        assert_eq!(retry_after_secs(Duration::from_millis(4_100)), 5);
        assert_eq!(retry_after_secs(Duration::from_secs(4)), 4);
        assert_eq!(retry_after_secs(Duration::from_millis(100)), 1);
        assert_eq!(retry_after_secs(Duration::ZERO), 1);
    }

    fn alerts_cfg(url: String) -> AlertsConfig {
        AlertsConfig {
            webhook_url: Some(url),
            webhook_secret: Some("test-secret".to_string()),
            allow_private_targets: true,
            budget_threshold_pct: 80,
            budget_events: true,
            provider_events: true,
        }
    }

    /// One-shot loopback HTTP receiver: captures the raw
    /// request head+body, answers `status`. Async (tokio)
    /// because a blocking join on the test's current-thread
    /// runtime starves the delivery worker it is waiting for.
    async fn mock_receiver(status: u16) -> (String, tokio::task::JoinHandle<String>) {
        let (url, handle) = mock_receiver_n(status, 1).await;
        let handle = tokio::spawn(async move {
            handle
                .await
                .expect("receiver task")
                .into_iter()
                .next()
                .expect("one request")
        });
        (url, handle)
    }

    /// Like `mock_receiver`, capturing `count` sequential
    /// deliveries (the worker delivers one at a time, each
    /// attempt on its own connection).
    async fn mock_receiver_n(
        status: u16,
        count: usize,
    ) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock");
        let addr = listener.local_addr().expect("mock addr");
        let handle = tokio::spawn(async move {
            let mut captured = Vec::new();
            for _ in 0..count {
                let (mut stream, _) = listener.accept().await.expect("accept");
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                loop {
                    let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buf))
                        .await
                        .expect("read timeout")
                        .expect("read request");
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&raw).to_string();
                    if let Some(split) = text.find("\r\n\r\n") {
                        let head = &text[..split];
                        let len: usize = head
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().parse().unwrap_or(0))
                            })
                            .unwrap_or(0);
                        if text.len() >= split + 4 + len {
                            break;
                        }
                    }
                }
                let response = format!(
                    "HTTP/1.1 {status} X\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok"
                );
                stream
                    .write_all(response.as_bytes())
                    .await
                    .expect("respond");
                captured.push(String::from_utf8_lossy(&raw).to_string());
            }
            captured
        });
        (format!("http://{addr}/hook"), handle)
    }

    /// Sequential receiver answering each connection with
    /// the next `(status, extra_headers)` pair.
    async fn mock_receiver_responses(
        responses: Vec<(u16, &'static str)>,
    ) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock");
        let addr = listener.local_addr().expect("mock addr");
        let handle = tokio::spawn(async move {
            let mut captured = Vec::new();
            for (status, extra) in responses {
                let (mut stream, _) = listener.accept().await.expect("accept");
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                loop {
                    let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buf))
                        .await
                        .expect("read timeout")
                        .expect("read request");
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&raw).to_string();
                    if let Some(split) = text.find("\r\n\r\n") {
                        let len: usize = text[..split]
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().parse().unwrap_or(0))
                            })
                            .unwrap_or(0);
                        if text.len() >= split + 4 + len {
                            break;
                        }
                    }
                }
                let response = format!(
                    "HTTP/1.1 {status} X\r\ncontent-length: 2\r\n{extra}connection: close\r\n\r\nok"
                );
                stream
                    .write_all(response.as_bytes())
                    .await
                    .expect("respond");
                captured.push(String::from_utf8_lossy(&raw).to_string());
            }
            captured
        });
        (format!("http://{addr}/hook"), handle)
    }

    async fn wait_for(mut check: impl FnMut() -> bool) {
        for _ in 0..100 {
            if check() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("condition not met within 5s");
    }

    #[tokio::test]
    async fn test_ping_delivers_signed_payload_without_secrets() {
        let (url, receiver) = mock_receiver(200).await;
        let sink = AlertSink::new(alerts_cfg(url));
        let TestPingOutcome::Queued(id) = sink.enqueue_test_ping() else {
            panic!("queued")
        };
        let raw = receiver.await.expect("receiver task");
        wait_for(|| sink.counters().delivered_total == 1).await;
        let (head, body) = raw.split_once("\r\n\r\n").expect("head/body split");
        let head_lc = head.to_ascii_lowercase();
        assert!(head_lc.contains(&format!("x-webhook-id: {id}")), "{head}");
        assert!(head_lc.contains("x-webhook-event: test.ping"), "{head}");
        let timestamp: i64 = head_lc
            .lines()
            .find_map(|l| l.strip_prefix("x-webhook-timestamp:"))
            .map(|v| v.trim().parse().expect("timestamp"))
            .expect("timestamp header");
        let expected = format!(
            "sha256={}",
            sign(b"test-secret", timestamp, body.as_bytes())
        );
        assert!(
            head_lc.contains(&format!("x-webhook-signature: {expected}")),
            "signature header must verify over the raw body: {head}"
        );
        let payload: Value = serde_json::from_str(body).expect("json body");
        assert_eq!(payload["id"], id);
        assert_eq!(payload["event"], "test.ping");
        assert_eq!(payload["severity"], "info");
        assert!(payload["timestamp"].is_i64());
        assert!(
            !raw.contains("test-secret"),
            "secret must never be sent: {raw}"
        );
    }

    #[tokio::test]
    async fn budget_events_fire_once_per_day_and_exhausted_wins() {
        let (url, receiver) = mock_receiver(200).await;
        let sink = AlertSink::new(alerts_cfg(url));
        // Below threshold: nothing.
        sink.check_budget(1_000_000, 500_000, 86_400);
        assert_eq!(sink.counters().queued_total, 0);
        // At 80%: threshold crossed, once.
        sink.check_budget(1_000_000, 800_000, 86_400);
        sink.check_budget(1_000_000, 810_000, 86_400);
        assert_eq!(sink.counters().queued_total, 1);
        let raw = receiver.await.expect("receiver task");
        assert!(raw.contains("budget.threshold_crossed"), "{raw}");
        assert!(raw.contains("\"cap_micros\":1000000"), "{raw}");
        assert!(!raw.contains("test-secret"), "{raw}");
        wait_for(|| sink.counters().delivered_total == 1).await;
        // Same day at cap: exhausted fires (its own cooldown),
        // repeat suppressed.
        let (url2, receiver2) = mock_receiver(200).await;
        sink.set_config(alerts_cfg(url2));
        sink.check_budget(1_000_000, 1_000_000, 86_400);
        sink.check_budget(1_000_000, 1_200_000, 86_400);
        let raw2 = receiver2.await.expect("receiver task");
        assert!(raw2.contains("budget.exhausted"), "{raw2}");
        assert_eq!(sink.counters().queued_total, 2);
        assert!(sink.counters().suppressed_total >= 2);
    }

    #[tokio::test]
    async fn stalling_response_body_does_not_delay_classification() {
        // Wave 57 audit: the attempt drained a capped body
        // slice before classifying, so a receiver that sent
        // headers then stalled held the (sequential) worker
        // until the attempt timeout even though the status
        // already decided the outcome. The client is fresh
        // per attempt, so there is no connection to reuse:
        // classify from the status and drop the response.
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock");
        let addr = listener.local_addr().expect("mock addr");
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).await;
            stream
                .write_all(b"HTTP/1.1 200 X\r\ncontent-length: 100\r\nconnection: close\r\n\r\nok")
                .await
                .expect("respond headers");
            // Stall the remaining 98 bytes well past the
            // test's delivery window.
            tokio::time::sleep(Duration::from_secs(30)).await;
        });
        let sink = AlertSink::new(alerts_cfg(format!("http://{addr}/hook")));
        assert!(matches!(
            sink.enqueue_test_ping(),
            TestPingOutcome::Queued(_)
        ));
        wait_for(|| sink.counters().delivered_total == 1).await;
    }

    #[tokio::test]
    async fn retry_after_on_429_floors_the_retry_delay() {
        // Wave 57 audit: a 429/503 `Retry-After` was
        // ignored, so the retry landed inside the receiver's
        // stated window (backoff is ~1s here).
        let (url, receiver) =
            mock_receiver_responses(vec![(429, "retry-after: 2\r\n"), (200, "")]).await;
        let sink = AlertSink::new(alerts_cfg(url));
        let started = Instant::now();
        assert!(matches!(
            sink.enqueue_test_ping(),
            TestPingOutcome::Queued(_)
        ));
        let raws = receiver.await.expect("receiver task");
        assert_eq!(raws.len(), 2);
        wait_for(|| sink.counters().delivered_total == 1).await;
        assert!(
            started.elapsed() >= Duration::from_millis(1900),
            "retry honoured Retry-After: 2, elapsed {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn permanent_status_is_not_retried() {
        let (url, receiver) = mock_receiver(404).await;
        let sink = AlertSink::new(alerts_cfg(url));
        assert!(matches!(
            sink.enqueue_test_ping(),
            TestPingOutcome::Queued(_)
        ));
        let _ = receiver.await.expect("receiver task");
        wait_for(|| sink.counters().failed_total == 1).await;
        assert_eq!(sink.counters().delivered_total, 0);
    }

    #[tokio::test]
    async fn unresolvable_secret_drops_instead_of_sending_unsigned() {
        let mut cfg = alerts_cfg("https://hooks.example.com/x".to_string());
        cfg.webhook_secret = Some("env:VIBE_ROUTER_TEST_UNSET_WEBHOOK_SECRET".to_string());
        cfg.allow_private_targets = false;
        let sink = AlertSink::new(cfg);
        assert_eq!(sink.enqueue_test_ping(), TestPingOutcome::Unavailable);
        assert_eq!(sink.counters().dropped_total, 1);
        assert_eq!(sink.counters().queued_total, 0);
    }

    #[tokio::test]
    async fn dropped_budget_alert_does_not_consume_the_day_cooldown() {
        // Wave 55 audit A1: the cooldown was recorded before
        // enqueue, so a dropped alert (unresolvable secret,
        // full queue) suppressed the event for the whole UTC
        // day even after the cause was fixed.
        let (url, receiver) = mock_receiver(200).await;
        let mut cfg = alerts_cfg(url.clone());
        cfg.webhook_secret = Some("env:VIBE_ROUTER_TEST_UNSET_WEBHOOK_SECRET".to_string());
        let sink = AlertSink::new(cfg);
        sink.check_budget(1_000_000, 1_000_000, 86_400);
        assert_eq!(sink.counters().dropped_total, 1);
        assert_eq!(sink.counters().queued_total, 0);
        // Operator fixes the secret; the same day's exhausted
        // event must still fire.
        sink.set_config(alerts_cfg(url));
        sink.check_budget(1_000_000, 1_000_000, 86_400);
        assert_eq!(sink.counters().queued_total, 1);
        let raw = receiver.await.expect("receiver task");
        assert!(raw.contains("budget.exhausted"), "{raw}");
        // And once queued, the day cooldown holds as before.
        sink.check_budget(1_000_000, 1_000_000, 86_400);
        assert_eq!(sink.counters().queued_total, 1);
    }

    #[tokio::test]
    async fn dropped_budget_alert_retries_are_negative_cooled_down() {
        // Wave 56 audit: rolling the day cooldown back on a
        // drop (wave 55 A1) made every later budget check
        // re-attempt the enqueue — a warn log and a
        // dropped_total increment per request while the cause
        // (unresolvable secret) persisted. A short negative
        // cooldown bounds that to one counted drop per
        // window; dropped_total counts alerts, not attempts.
        let mut cfg = alerts_cfg("https://hooks.example.com/x".to_string());
        cfg.webhook_secret = Some("env:VIBE_ROUTER_TEST_UNSET_SECRET_56".to_string());
        cfg.allow_private_targets = false;
        let sink = AlertSink::new(cfg);
        for _ in 0..100 {
            sink.check_budget(1_000_000, 1_000_000, 86_400);
        }
        assert_eq!(sink.counters().dropped_total, 1);
        assert_eq!(sink.counters().queued_total, 0);
        // The day cooldown is still not consumed: fixing the
        // secret (a config change) lets the event fire at
        // once, inside the negative window.
        let (url, receiver) = mock_receiver(200).await;
        sink.set_config(alerts_cfg(url));
        sink.check_budget(1_000_000, 1_000_000, 86_400);
        assert_eq!(sink.counters().queued_total, 1);
        let raw = receiver.await.expect("receiver task");
        assert!(raw.contains("budget.exhausted"), "{raw}");
    }

    #[tokio::test]
    async fn test_ping_is_rate_limited_so_it_cannot_starve_real_alerts() {
        // Wave 55 audit A4: test pings bypassed every limit
        // but the queue itself, so a scripted caller could
        // fill all 64 slots and drop real budget alerts.
        let (url, receiver) = mock_receiver(200).await;
        let sink = AlertSink::new(alerts_cfg(url));
        assert!(matches!(
            sink.enqueue_test_ping(),
            TestPingOutcome::Queued(_)
        ));
        match sink.enqueue_test_ping() {
            TestPingOutcome::RateLimited { retry_after_secs } => {
                assert!((1..=5).contains(&retry_after_secs), "{retry_after_secs}");
            }
            other => panic!("second ping inside 5s must rate-limit, got {other:?}"),
        }
        assert_eq!(sink.counters().queued_total, 1);
        let _ = receiver.await.expect("receiver task");
        // A dropped ping does not consume the limit: with an
        // unresolvable secret the answer is Unavailable, and
        // fixing the secret lets the operator retry at once.
        let mut bad = alerts_cfg("https://hooks.example.com/x".to_string());
        bad.webhook_secret = Some("env:VIBE_ROUTER_TEST_UNSET_WEBHOOK_SECRET".to_string());
        bad.allow_private_targets = false;
        let sink = AlertSink::new(bad);
        assert_eq!(sink.enqueue_test_ping(), TestPingOutcome::Unavailable);
        let (url, receiver) = mock_receiver(200).await;
        sink.set_config(alerts_cfg(url));
        assert!(matches!(
            sink.enqueue_test_ping(),
            TestPingOutcome::Queued(_)
        ));
        let _ = receiver.await.expect("receiver task");
    }

    fn provider_event(
        kind: ProviderEventKind,
        upstream_status: Option<u16>,
        healthy_keys: usize,
        reopen_after: Option<Duration>,
    ) -> ProviderEvent {
        ProviderEvent {
            kind,
            provider_id: "mockp".to_string(),
            upstream_status,
            healthy_keys,
            total_keys: 2,
            reopen_after,
        }
    }

    #[test]
    fn exhausted_cooldown_is_reopen_clamped_to_stated_bounds() {
        // Wave 56 batch B: until the earliest reopen,
        // clamped to [60s, 24h]; unknown paces at the floor.
        assert_eq!(exhausted_cooldown(None), Duration::from_secs(60));
        assert_eq!(
            exhausted_cooldown(Some(Duration::from_millis(100))),
            Duration::from_secs(60)
        );
        assert_eq!(
            exhausted_cooldown(Some(Duration::from_secs(300))),
            Duration::from_secs(300)
        );
        assert_eq!(
            exhausted_cooldown(Some(Duration::from_secs(7 * 24 * 3600))),
            Duration::from_secs(24 * 3600)
        );
        assert_eq!(ceil_secs(Duration::from_millis(59_900)), 60);
        assert_eq!(ceil_secs(Duration::from_secs(60)), 60);
    }

    /// Wave 56 batch B e2e at the sink: an all-keys-401
    /// transition sequence (auth, auth, exhausted from the
    /// transport) delivers exactly one `provider.auth_failed`
    /// and one `provider.exhausted` webhook — the repeat
    /// inside the cooldown is suppressed and counted — each
    /// HMAC-signed, payloads carrying operator facts only.
    #[tokio::test]
    async fn provider_events_deliver_once_each_signed_without_secrets() {
        let (url, receiver) = mock_receiver_n(200, 2).await;
        let sink = AlertSink::new(alerts_cfg(url));
        let reopen = Some(Duration::from_secs(1800));
        sink.provider_event(provider_event(
            ProviderEventKind::AuthFailed,
            Some(401),
            1,
            reopen,
        ));
        sink.provider_event(provider_event(
            ProviderEventKind::AuthFailed,
            Some(401),
            0,
            reopen,
        ));
        sink.provider_event(provider_event(
            ProviderEventKind::Exhausted,
            Some(401),
            0,
            reopen,
        ));
        // Repeats of both inside their cooldowns: suppressed.
        sink.provider_event(provider_event(
            ProviderEventKind::AuthFailed,
            Some(403),
            0,
            reopen,
        ));
        sink.provider_event(provider_event(
            ProviderEventKind::Exhausted,
            Some(429),
            0,
            reopen,
        ));
        assert_eq!(sink.counters().queued_total, 2);
        assert_eq!(sink.counters().suppressed_total, 3);

        let raws = receiver.await.expect("receiver task");
        wait_for(|| sink.counters().delivered_total == 2).await;
        let mut seen = Vec::new();
        for raw in &raws {
            let (head, body) = raw.split_once("\r\n\r\n").expect("head/body split");
            let head_lc = head.to_ascii_lowercase();
            let timestamp: i64 = head_lc
                .lines()
                .find_map(|l| l.strip_prefix("x-webhook-timestamp:"))
                .map(|v| v.trim().parse().expect("timestamp"))
                .expect("timestamp header");
            let expected = format!(
                "sha256={}",
                sign(b"test-secret", timestamp, body.as_bytes())
            );
            assert!(
                head_lc.contains(&format!("x-webhook-signature: {expected}")),
                "signature must verify over the raw body: {head}"
            );
            let payload: Value = serde_json::from_str(body).expect("json body");
            assert!(payload["timestamp"].is_i64());
            assert_eq!(payload["data"]["provider"], "mockp");
            assert_eq!(payload["data"]["upstream_status"], 401);
            assert_eq!(payload["data"]["total_keys"], 2);
            assert_eq!(payload["data"]["reopen_after_secs"], 1800);
            assert!(
                head_lc.contains(&format!(
                    "x-webhook-event: {}",
                    payload["event"].as_str().expect("event name")
                )),
                "{head}"
            );
            seen.push((
                payload["event"].as_str().expect("event").to_string(),
                payload["severity"].as_str().expect("severity").to_string(),
                payload["data"]["healthy_keys"].as_u64().expect("healthy"),
            ));
            // Operator facts only: no secret, no key
            // identity/index, no model, no prompt.
            for forbidden in [
                "test-secret",
                "key_index",
                "sk-",
                "\"model\"",
                "prompt",
                "messages",
            ] {
                assert!(!raw.contains(forbidden), "{forbidden} leaked: {raw}");
            }
        }
        assert_eq!(
            seen,
            vec![
                ("provider.auth_failed".to_string(), "warning".to_string(), 1),
                ("provider.exhausted".to_string(), "critical".to_string(), 0),
            ]
        );
    }

    /// Wave 56 batch B: `provider_events = false` and no
    /// webhook URL emit nothing (and consume no cooldown),
    /// and the hot-reload toggle applies to the next
    /// transition in both directions.
    #[tokio::test]
    async fn provider_events_toggle_and_no_url_emit_nothing() {
        let reopen = Some(Duration::from_secs(1800));
        // No URL: nothing queued, dropped, or suppressed.
        let sink = AlertSink::new(AlertsConfig::default());
        sink.provider_event(provider_event(
            ProviderEventKind::AuthFailed,
            Some(401),
            1,
            reopen,
        ));
        assert_eq!(sink.counters().queued_total, 0);
        assert_eq!(sink.counters().dropped_total, 0);
        assert_eq!(sink.counters().suppressed_total, 0);

        // Configured but toggled off: nothing, and the off
        // period consumes no cooldown.
        let (url, receiver) = mock_receiver(200).await;
        let mut cfg = alerts_cfg(url.clone());
        cfg.provider_events = false;
        let sink = AlertSink::new(cfg);
        sink.provider_event(provider_event(
            ProviderEventKind::AuthFailed,
            Some(401),
            1,
            reopen,
        ));
        assert_eq!(sink.counters().queued_total, 0);
        assert_eq!(sink.counters().suppressed_total, 0);

        // Hot-reload on: the same transition now delivers.
        sink.set_config(alerts_cfg(url.clone()));
        sink.provider_event(provider_event(
            ProviderEventKind::AuthFailed,
            Some(401),
            1,
            reopen,
        ));
        assert_eq!(sink.counters().queued_total, 1);
        let raw = receiver.await.expect("receiver task");
        assert!(raw.contains("provider.auth_failed"), "{raw}");

        // Hot-reload off again: exhaustion emits nothing.
        let mut cfg = alerts_cfg(url);
        cfg.provider_events = false;
        sink.set_config(cfg);
        sink.provider_event(provider_event(
            ProviderEventKind::Exhausted,
            Some(401),
            0,
            reopen,
        ));
        assert_eq!(sink.counters().queued_total, 1);
    }

    /// Wave 59: `provider.secret_unresolvable` delivers
    /// once at warning severity, repeats inside the
    /// credential-fault cooldown are suppressed, and the
    /// payload names no env var, file path, or secret.
    #[tokio::test]
    async fn secret_unresolvable_delivers_once_without_credential_identity() {
        let (url, receiver) = mock_receiver(200).await;
        let sink = AlertSink::new(alerts_cfg(url));
        for _ in 0..3 {
            sink.provider_event(provider_event(
                ProviderEventKind::SecretUnresolvable,
                None,
                2,
                None,
            ));
        }
        assert_eq!(sink.counters().queued_total, 1);
        assert_eq!(sink.counters().suppressed_total, 2);
        let raw = receiver.await.expect("receiver task");
        assert!(raw.contains("provider.secret_unresolvable"), "{raw}");
        assert!(raw.contains("\"severity\":\"warning\""), "{raw}");
        assert!(raw.contains("\"upstream_status\":null"), "{raw}");
        for forbidden in ["env:", "file:/", "test-secret", "key_index"] {
            assert!(!raw.contains(forbidden), "{forbidden} leaked: {raw}");
        }
    }

    /// Wave 56 batch B: a provider alert dropped at enqueue
    /// (unresolvable secret) rolls its cooldown back and is
    /// paced by the negative cooldown — one counted drop,
    /// not one per transition — and refires once the
    /// operator fixes the config.
    #[tokio::test]
    async fn dropped_provider_alert_rolls_back_and_negative_cools_down() {
        let mut cfg = alerts_cfg("https://hooks.example.com/x".to_string());
        cfg.webhook_secret = Some("env:VIBE_ROUTER_TEST_UNSET_PROVIDER_SECRET".to_string());
        cfg.allow_private_targets = false;
        let sink = AlertSink::new(cfg);
        for _ in 0..100 {
            sink.provider_event(provider_event(
                ProviderEventKind::AuthFailed,
                Some(401),
                1,
                Some(Duration::from_secs(1800)),
            ));
        }
        assert_eq!(sink.counters().dropped_total, 1);
        assert_eq!(sink.counters().queued_total, 0);

        let (url, receiver) = mock_receiver(200).await;
        sink.set_config(alerts_cfg(url));
        sink.provider_event(provider_event(
            ProviderEventKind::AuthFailed,
            Some(401),
            1,
            Some(Duration::from_secs(1800)),
        ));
        assert_eq!(sink.counters().queued_total, 1);
        let raw = receiver.await.expect("receiver task");
        assert!(raw.contains("provider.auth_failed"), "{raw}");
    }

    /// Wave 58 audit: the provider-event path resolved the
    /// webhook secret inline, synchronously reading a
    /// `file:` secret on the request path (and before the
    /// queue-capacity check, so even a doomed enqueue paid
    /// the read). The secret now resolves at construction /
    /// reload and enqueue uses the cached outcome: deleting
    /// the file after construction cannot drop the alert,
    /// and rotating it plus a same-config reload re-resolves.
    #[tokio::test]
    async fn webhook_secret_resolves_at_construction_and_reload_not_enqueue() {
        let dir = std::env::temp_dir().join(format!(
            "vr-alert-secret-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let secret_file = dir.join("webhook.secret");
        std::fs::write(&secret_file, "first-secret\n").expect("write secret");
        let (url, receiver) = mock_receiver_n(200, 2).await;
        let mut cfg = alerts_cfg(url);
        cfg.webhook_secret = Some(format!("file:{}", secret_file.display()));
        let sink = AlertSink::new(cfg.clone());
        // Gone after construction: enqueue must not re-read.
        std::fs::remove_file(&secret_file).expect("remove secret");
        sink.provider_event(provider_event(
            ProviderEventKind::AuthFailed,
            Some(401),
            1,
            Some(Duration::from_secs(1800)),
        ));
        assert_eq!(sink.counters().queued_total, 1);
        assert_eq!(sink.counters().dropped_total, 0);
        // Rotation lands on reload, even with the stated
        // config unchanged.
        std::fs::write(&secret_file, "second-secret\n").expect("rotate secret");
        sink.set_config(cfg);
        sink.provider_event(provider_event(
            ProviderEventKind::Exhausted,
            Some(401),
            0,
            Some(Duration::from_secs(1800)),
        ));
        assert_eq!(sink.counters().queued_total, 2);
        let raws = receiver.await.expect("receiver task");
        wait_for(|| sink.counters().delivered_total == 2).await;
        for (raw, secret) in raws.iter().zip(["first-secret", "second-secret"]) {
            let (head, body) = raw.split_once("\r\n\r\n").expect("head/body split");
            let head_lc = head.to_ascii_lowercase();
            let timestamp: i64 = head_lc
                .lines()
                .find_map(|l| l.strip_prefix("x-webhook-timestamp:"))
                .map(|v| v.trim().parse().expect("timestamp"))
                .expect("timestamp header");
            let expected = format!(
                "sha256={}",
                sign(secret.as_bytes(), timestamp, body.as_bytes())
            );
            assert!(
                head_lc.contains(&format!("x-webhook-signature: {expected}")),
                "signed with the cached/rotated secret: {head}"
            );
            assert!(!raw.contains(secret), "secret never sent: {raw}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Wave 58 audit: budget cooldowns were scoped by day
    /// alone, so raising the cap (or changing the threshold
    /// percent) mid-day never alerted for the new line —
    /// the old cap's alert had consumed the day. Scopes now
    /// carry cap, and cap+percent for the threshold event;
    /// repeats of the same line still suppress.
    #[tokio::test]
    async fn budget_cooldown_scope_includes_cap_and_threshold() {
        let (url, receiver) = mock_receiver_n(200, 5).await;
        let sink = AlertSink::new(alerts_cfg(url.clone()));
        // 80% of 1M: fires once, repeat suppresses.
        sink.check_budget(1_000_000, 800_000, 86_400);
        sink.check_budget(1_000_000, 810_000, 86_400);
        // Cap raised to 2M, 80% of the new cap: fires again.
        sink.check_budget(2_000_000, 1_600_000, 86_400);
        sink.check_budget(2_000_000, 1_610_000, 86_400);
        // Threshold lowered to 50% (reload): crossing the
        // new line on the same cap fires again.
        let mut cfg = alerts_cfg(url);
        cfg.budget_threshold_pct = 50;
        sink.set_config(cfg);
        sink.check_budget(2_000_000, 1_000_000, 86_400);
        // Exhausting 2M fires; repeat suppresses; exhausting
        // a further-raised 3M cap fires again.
        sink.check_budget(2_000_000, 2_000_000, 86_400);
        sink.check_budget(2_000_000, 2_100_000, 86_400);
        sink.check_budget(3_000_000, 3_000_000, 86_400);
        assert_eq!(sink.counters().queued_total, 5);
        let raws = receiver.await.expect("receiver task");
        let events: Vec<String> = raws
            .iter()
            .map(|raw| {
                let (_, body) = raw.split_once("\r\n\r\n").expect("head/body split");
                let payload: Value = serde_json::from_str(body).expect("json body");
                format!(
                    "{}:{}:{}",
                    payload["event"].as_str().expect("event"),
                    payload["data"]["cap_micros"].as_u64().expect("cap"),
                    payload["data"]["threshold_pct"].as_u64().expect("pct")
                )
            })
            .collect();
        assert_eq!(
            events,
            [
                "budget.threshold_crossed:1000000:80",
                "budget.threshold_crossed:2000000:80",
                "budget.threshold_crossed:2000000:50",
                "budget.exhausted:2000000:50",
                "budget.exhausted:3000000:50",
            ]
        );
    }

    #[tokio::test]
    async fn alerts_off_enqueues_nothing() {
        let sink = AlertSink::new(AlertsConfig::default());
        assert_eq!(sink.enqueue_test_ping(), TestPingOutcome::Unavailable);
        sink.check_budget(100, 100, 0);
        assert_eq!(sink.counters().queued_total, 0);
    }
}
