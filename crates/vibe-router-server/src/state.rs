//! Server state: the wired-up stack.
//!
//! This is the *only* place in the binary that names concrete implementations:
//! the registry from `vibe-router-providers`, the classifier from `vibe-router-config`,
//! the HTTP transport, the health state and the store all meet here and nowhere
//! else. Routing stays generic, which is what keeps the dependency arrows
//! pointing one way.
//!
//! Storage is a single owner: one [`SqliteStore`] serves both the synchronous
//! request-path `Store` view and the async `StorageBackend` view, so every
//! request is recorded exactly once against one schema.
//!
//! A config reload swaps an `Arc<AppRouter>` inside an `RwLock`. In-flight
//! requests hold their own clone of the Arc and finish on the old snapshot,
//! so a reload never interrupts one. Availability state (cooldowns, rate
//! windows) and the usage store survive reloads — they are facts about the
//! world, not about the config file.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use parking_lot::{Mutex, RwLock};
use vibe_router_config::connect::KeyRef;
use vibe_router_config::{
    presentable_server_key, AppConfig, CavemanConfig, CavemanLevel, ConfigClassifier,
    GuardrailsConfig, PerApiKeyConfig, ProviderBilling, RtkConfig,
};
use vibe_router_core::{HardwareProfile, ModelRegistry, RouterError, RuntimeProfile};
use vibe_router_health::{FixedWindowRpm, HealthState, RateLimiter, Usability};
use vibe_router_providers::{HttpUpstream, ProxyEntry, ProxyOrigin, ProxyTag, Registry};
use vibe_router_routing::{AffinityStore, BudgetGate, ComboRotationStore, Policy, Router};
use vibe_router_storage::{
    CostBreakdown, DailyUsage, ModelUsageAggregate, ProxyRecord, Rates, SqliteStore,
    StorageBackend, Store, Totals, UsageMetricsSummary, UsageRecord,
};

/// The monomorphized router for this binary.
pub type AppRouter = Router<Registry, HealthState, ConfigClassifier, HttpUpstream>;

pub struct AppState {
    /// Swapped atomically on reload; requests clone the Arc at entry.
    router: RwLock<Arc<AppRouter>>,
    /// The single shared registry: the router resolves against it and the
    /// HTTP transport reads transports from it, so an in-place `reload`
    /// updates both views at once.
    pub registry: Arc<Registry>,
    pub health: Arc<HealthState>,
    /// Synchronous request-path view of the one storage owner.
    pub store: Arc<dyn Store>,
    /// Async view of the *same* storage owner.
    pub backend: Arc<dyn StorageBackend>,
    /// The concrete single owner, for snapshot/flush and path access.
    pub sqlite: Arc<SqliteStore>,
    /// Inference and admin auth as one pair behind one lock,
    /// re-resolved together from a reloaded config. They were
    /// two locks swapped in sequence, so a request landing
    /// between the assignments paired the new inference keys
    /// with the previous config's admin keys — when the previous
    /// config had no admin keys, the fallback briefly granted
    /// `/api/*` admin access to a new inference-only key. Every
    /// reader goes through the `*_auth*` accessors, which take
    /// this one lock, so a verdict always comes from a single
    /// config's pair.
    auth_pair: Mutex<AuthPair>,
    /// Content fingerprint of the last auth-downgrade reload
    /// refused (and logged) on a non-loopback bind: the
    /// watcher retries a refused stamp every poll, and the
    /// ERROR must fire once per file content, not every 2s
    /// forever (wave 77 batch C). Cleared by any successful
    /// swap, so a later identical refusal logs again.
    refused_downgrade_logged: Mutex<Option<u64>>,
    /// Serializes [`AppState::refresh_declared_rates`] across
    /// list + build + set. Without it, concurrent refreshers
    /// (config reload, admin provider create/delete, catalog
    /// sync, discovery) could interleave so a refresh that
    /// listed before a provider was deleted set its stale map
    /// after the delete's own refresh, resurrecting the deleted
    /// provider's prices until the next refresh.
    declared_rates_refresh: Mutex<()>,
    /// `host:port` the server is (or will be) bound to, for display.
    pub bind_addr: String,
    /// Actual listener addresses recorded by `serve_many`
    /// (wave 78 batch E). The reload auth guard judges these
    /// when present: the configured host string alone cannot
    /// say where a hostname resolved, and a direct `serve`
    /// caller may bind somewhere other than the configured
    /// host. Empty until serving starts; the guard then falls
    /// back to `bind_addr`.
    bound_addrs: RwLock<Vec<std::net::SocketAddr>>,
    /// Client-facing endpoint URL (`http://host:port/v1`) derived
    /// from the built config, for `GET /api/status`. Stored beside
    /// `bind_addr` because the bare bind form is not a URL for
    /// IPv6 hosts (`::1:20128`); `AppConfig::endpoint_url`
    /// brackets colon hosts and maps wildcards to loopback.
    /// Restart-only like the bind itself.
    pub endpoint_url: String,
    /// Wildcard-bind warning for the endpoint above (wave
    /// 81 batch C): `Some` when the bind is unspecified
    /// and `endpoint_url` therefore names loopback, so
    /// `/api/status` and `/api/connect` can say the
    /// address is local-only. Restart-only like the bind.
    pub endpoint_warning: Option<String>,
    pub config_path: Option<String>,
    /// Configured role assignments, if specified in configuration.
    pub roles: RwLock<Option<vibe_router_config::RolesConfig>>,
    /// In-memory LRU prompt/response cache.
    pub cache: Arc<vibe_router_cache::PromptCache>,
    /// Cache-aware session-affinity pins
    /// (`[strategy.affinity]`), in-memory only and shared
    /// across router generations: a reload resizes the
    /// capacity live and keeps the pins (facts about recent
    /// traffic, like health), a restart forgets them.
    /// Aggregate counters only — entries are never listed.
    pub affinity: Arc<AffinityStore>,
    /// Round-robin combo rotation cursors, in-memory only
    /// and shared across router generations: a reload keeps
    /// rotation position (member identity, so a member
    /// reorder keeps the cursor and a removal clamps to the
    /// first member), a restart starts again at the first
    /// declared member.
    pub rotation: Arc<ComboRotationStore>,
    /// Whether the cache is consulted at all (`[cache] enabled = true`).
    /// Atomic: a config reload updates it in place, so toggling the
    /// cache in the TOML takes effect without a restart.
    cache_enabled: AtomicBool,
    /// Whether streaming responses may be cached (`[cache] stream_cache = true`).
    stream_cache_enabled: AtomicBool,
    /// Whether cache entries partition per presenting client
    /// key (`[cache] partition_by_client_key = true`, opt-in,
    /// default off). Atomic like the flags above: a reload
    /// updates it in place. Off = shared cache, byte-identical
    /// keys. The partition itself needs no purge for
    /// correctness (other-partition entries simply miss under
    /// their different keys); a successful reload still purges
    /// as it always has, so toggling starts cold either way.
    cache_partition_by_client_key: AtomicBool,
    /// Caveman mode (`[caveman]`), reload-updated. Enabled flag and
    /// level pack into one atomic (level code 0/1/2 = light/medium/
    /// full, plus bit 2 for enabled) so a request can never pair a
    /// reloaded enabled flag with the previous level.
    caveman_state: AtomicU8,
    /// Caveman directive override (`caveman.prompt`), reload-updated.
    caveman_prompt: RwLock<Option<String>>,
    /// RTK compression (`[rtk]`), reload-updated as one snapshot
    /// so a request never pairs a reloaded threshold with the
    /// previous head/tail bounds.
    rtk: RwLock<RtkConfig>,
    /// Cumulative exact tool-result bytes RTK removed since
    /// process start (canonical text; verbatim dual-write not
    /// double-counted). Bytes only — no token/dollar derivation.
    rtk_saved_total: AtomicU64,
    /// Guardrails (`[guardrails]`), reload-updated as one
    /// snapshot so a request never pairs a reloaded action
    /// with the previous scanner toggles.
    guardrails: RwLock<GuardrailsConfig>,
    /// CORS origin allowlist (`server.cors_allowed_origins`),
    /// reload-updated as one snapshot. Empty = CORS off.
    /// Entries are stored normalized by config load; the
    /// request check normalizes the presented `Origin` the
    /// same way and exact-matches.
    cors_allowed_origins: RwLock<Vec<String>>,
    /// Cumulative guardrails counters since process start:
    /// counts and kinds only — a matched value is never
    /// recorded anywhere.
    guardrails_counters: GuardrailsCounterAtomics,
    /// Response healing operator default
    /// (`[response_healing] enabled`), reload-updated. A
    /// per-request header / body plugin overrides it.
    response_healing_enabled: AtomicBool,
    /// Cumulative response-healing counters since process
    /// start (per eligible string; counts only — healed
    /// content is never recorded anywhere).
    response_healing_counters: HealingCounterAtomics,
    /// W3C trace-context propagation (`[trace_context]
    /// enabled`, default on), reload-updated. Read once at
    /// ingress per inference request, so a toggle applies
    /// to the next request.
    trace_context_enabled: AtomicBool,
    /// Cumulative trace-context counters since process
    /// start: inference requests that presented a valid
    /// `traceparent` (propagated) vs an invalid one
    /// (ignored). Counted only while enabled — while off,
    /// headers are stripped unread and neither counter
    /// moves. Counts only; a trace id is never a label.
    trace_context_counters: TraceCounterAtomics,
    /// Cumulative client-deadline counters since process
    /// start (`x-vibe-deadline-ms`, wave 72 batch B):
    /// accepted headers, headers clamped to the operator
    /// budget, and walks the client deadline terminally
    /// exhausted. Counts only — a deadline value is never
    /// a label. Survives config reloads like the trace
    /// counters; the allow switch itself rides the router
    /// snapshot's policy (`strategy.allow_client_deadline`).
    deadline_counters: DeadlineCounterAtomics,
    /// Client-stated request-tag recording
    /// (`usage.record_request_tags`, default on),
    /// reload-updated. Read once at ingress per inference
    /// request, so a toggle applies to the next request
    /// and one request never splits across the switch.
    record_request_tags: AtomicBool,
    /// Cumulative tagged-request counter since process
    /// start (wave 74 batch B): authenticated inference
    /// outcomes that carried valid recorded tags (the
    /// deadline/trace counter scope). Counts only: a tag
    /// value is never a Prometheus label.
    tagged_requests_total: AtomicU64,
    /// Opt-in pre-header stream early-commit grace
    /// (`strategy.stream_early_commit_ms`), reload-updated.
    /// `0` = disabled (config validation rejects an explicit 0,
    /// so 0 unambiguously means absent).
    stream_early_commit_ms: AtomicU64,
    /// Request-body collection deadline
    /// (`server.body_read_timeout_ms`), reload-updated. Config
    /// validation rejects an explicit 0 and the default is 60s,
    /// so there is no disabled state to encode.
    body_read_timeout_ms: AtomicU64,
    /// Global concurrent-inference-request gate: a count cap
    /// (`server.max_concurrent_requests`, absent = hardware
    /// profile default) plus a byte budget over summed declared
    /// request-body sizes (`server.max_concurrent_body_mb`,
    /// same deferral). Inference handlers acquire a permit
    /// after auth, before the body is read, and hold it until
    /// the response stream ends; excess requests are rejected
    /// `503` + `Retry-After: 1`, never queued. Resized in place
    /// on config reload; dashboard/models/admin never touch it.
    pub concurrency: Arc<ConcurrencyGate>,
    /// Accepted-connection gate (`server.max_connections`,
    /// absent = hardware profile default). The accept loop
    /// takes a permit per connection before spawning its task
    /// and holds it until the connection closes; excess
    /// connections are closed immediately, never queued. This
    /// bounds what the request gate cannot: pre-header
    /// connections sit pre-auth and pre-request, so only the
    /// 30s header-read timeout held them, with an unbounded
    /// count inside that window (~13 KiB RSS + 1 FD each;
    /// ~1,014 exhaust a 1024 soft FD limit and starve both
    /// legitimate clients and upstream connections). Resized
    /// in place on config reload, like `concurrency`.
    pub connections: Arc<ConcurrencyGate>,
    /// Cache TTL / capacity the live cache was built with. Both are
    /// baked into the LRU at construction, so a reload changing
    /// them is restart-only — `swap_config` warns instead of
    /// silently no-oping.
    cache_built_ttl_seconds: u64,
    cache_built_capacity_mb: usize,
    /// Config values baked in at build time that a hot reload cannot
    /// swap (bind address is `bind_addr` above; the rest live here).
    /// `swap_config` warns when a reload changes them instead of
    /// silently keeping the built values.
    restart_only: RestartOnlyConfig,
    /// Hardware profile and runtime mode (VPS, Portable, Workstation).
    pub hardware_profile: HardwareProfile,
    /// When false (default), runtime-authored providers/proxies may not target
    /// loopback, link-local, or private networks (SSRF guard).
    /// One shared atomic: the same `Arc` is wired into every
    /// router generation's transport, so a reload tightening or
    /// loosening the flag is observed by the admin validation
    /// here and the transport's per-request checks at the same
    /// instant — never one generation apart.
    pub allow_local_upstreams: Arc<AtomicBool>,
    /// Daily spend cap + cached recorded-spend total. Shared across
    /// router rebuilds so a config reload updates the cap in place
    /// and the spend cache survives.
    pub budget: Arc<DailyBudget>,
    /// Operator webhook alerts (`[alerts]`): config snapshot,
    /// bounded delivery queue, cooldowns, counters. Reload
    /// swaps the snapshot; queued jobs keep theirs.
    pub alerts: Arc<crate::alerts::AlertSink>,
    /// Whether the periodic measured-stats feed should run.
    /// Always on since wave 63 batch B: combo latency
    /// ordering and auto-combo ordering consume measured
    /// stats when enabled, and the per-request
    /// `provider.sort: "throughput"` /
    /// `preferred_min_throughput` surfaces judge measured
    /// throughput whenever a client states them — with the
    /// feed gated on the operator switches those surfaces
    /// would silently stay inert in a deployment where
    /// nobody lists `/v1/models`. The refresh is throttled
    /// (60s) over the TTL-cached aggregates. Kept as a flag
    /// so tests can still prove the disabled path.
    measured_stats_feed_enabled: AtomicBool,
    /// Bound on in-flight deferred usage records (cache-hit and
    /// error paths; see [`AppState::record_usage_deferred`]).
    deferred_records: Arc<tokio::sync::Semaphore>,
    /// Deferred records dropped because the bound above was full.
    deferred_records_dropped: AtomicU64,
    /// Authentication failures (401s) since process start, one
    /// atomic per surface — inference, Anthropic, readonly,
    /// admin — so `GET /api/metrics` can say which surface is
    /// being probed while `GET /api/status` keeps reporting the
    /// summed `auth.failed_total`. Without it, credential
    /// probing against any surface was completely silent: no
    /// counter, no log line. Counting only; no lockout or delay.
    failed_auth: FailedAuthAtomics,
    /// Serializes admin mutations (provider/combo/alias/proxy
    /// create/delete) across validate + persist + publish, so
    /// concurrent mutations cannot lose updates: an alias cycle
    /// formed by two racing creates, an `enabled` preservation
    /// read overtaken by a disable, or a delete publishing
    /// before the create it raced. Held across storage awaits,
    /// hence a tokio mutex. Read paths never take it. Config
    /// hot-reload takes it too (see
    /// [`AppState::swap_config_serialized`]): a swap is a
    /// mutation of the same registry/auth/flags the admin
    /// handlers validate against. Admin handlers queue
    /// on it for at most one admin bound, then answer
    /// retryable 503 (wave 156 batch B); hot reload
    /// waits six admin bounds, then defers to its next
    /// tick (wave 160 batch B).
    /// `Arc` so the hot-reload swap can hold an owned
    /// guard on its dedicated thread (wave 161 batch B).
    pub admin_mutations: Arc<tokio::sync::Mutex<()>>,
    /// Bound for one admin mutation's storage work
    /// (wave 154 batch B): a field so tests can shrink
    /// it, like the flight caps. Production is
    /// [`STORAGE_READ_TIMEOUT`]; the preservation read
    /// and the write behind it spend this one budget,
    /// not one each, DNS validation between them spends
    /// only what remains of it, and the queue wait for
    /// the mutation lock spends one such bound too
    /// (wave 156 batch B).
    pub(crate) admin_store_timeout: Duration,
    /// Bound for the hot-reload swap segment await
    /// (wave 164 batch B): a field so tests can shrink
    /// it without also shrinking the admin bound the
    /// guard wait derives from. Production is six
    /// admin bounds, the guard-wait bound beside it.
    pub(crate) swap_segment_timeout: Duration,
    /// Process start (unix seconds): the stable `created` value
    /// advertised on `GET /v1/models`. It used to be `now` on
    /// every call, so every model looked newly created on each
    /// listing.
    pub started_at_unix: u64,
    /// Shutdown drain has begun (Ctrl-C / SIGTERM received):
    /// set once by the serve loop's shutdown signal, never
    /// cleared. `GET /health/ready` reads it so an
    /// orchestrator probing during the drain sees
    /// `503 draining` instead of a ready verdict from a
    /// process that is leaving; liveness stays `200` while
    /// the process still serves.
    draining: AtomicBool,
    /// Brief readiness storage-verdict cache with
    /// single-flight (wave 92 batch B; see
    /// [`ReadinessCache`]).
    readiness_cache: ReadinessCache,
    /// TTL cache for the trailing-24h per-model usage aggregates
    /// behind `GET /v1/models`, `GET /v1/assignment`, and the
    /// measured-stats feed. The aggregate scan is O(rows in
    /// window) — measured ~128ms CPU per read at 100k rows/day —
    /// while its consumers (advertised latency/success, ordering)
    /// tolerate tens of seconds of staleness. Single-flight
    /// with a bounded waiter (wave 90 incident batch D; see
    /// [`FlightCache`]): concurrent readers share one scan,
    /// waiters degrade at a short bound instead of queueing
    /// serially behind a wedged store, and a failed flight
    /// arms an error backoff even with no snapshot. Not
    /// invalidated per usage record (that would defeat it under
    /// load); the TTL bounds staleness.
    aggregates_cache: FlightCache<Arc<HashMap<String, ModelUsageAggregate>>, ()>,
    /// TTL cache for the all-history proven-model key set
    /// behind assignment ranking/readiness (wave 92 batch
    /// B): the scan is O(retained rows), the set only grows
    /// (a key, once proven, stays proven), and consumers
    /// tolerate minutes of staleness — a just-proven route
    /// is already proven via health and the 24h aggregates.
    /// Same single-flight/stale-serving discipline.
    proven_cache: FlightCache<Arc<HashSet<String>>, ()>,
    /// TTL cache for `GET /api/costs` (breakdown + metrics):
    /// measured ~307ms CPU per poll at 100k rows, polled every
    /// 5s by the dashboard. Same single-flight/TTL discipline.
    costs_cache: FlightCache<(CostBreakdown, UsageMetricsSummary), ()>,
    /// TTL cache for usage totals (`GET /api/status`,
    /// `GET /api/usage/totals`), same poll cadence as costs.
    /// Wave 91 batch B: no per-record generation key — under
    /// traffic every dashboard poll rescanned, and the key
    /// defeated the error backoff and stale serving (a
    /// waiter whose generation had moved got a 500 over a
    /// usable snapshot). Totals now lag recorded rows by up
    /// to the TTL (cache hits included; they are requests,
    /// recorded as zero-cost `cached` rows and counted by
    /// the totals SQL once the snapshot expires), longer
    /// only while storage reads keep failing and the stale
    /// snapshot stands. The lag is stated in the README.
    totals_cache: FlightCache<Totals, ()>,
    /// TTL cache for the daily usage series
    /// (`GET /api/usage/daily`), keyed by `(days, today)`:
    /// the grouped scan was re-run (flush + scan, unbounded)
    /// on every poll. Same single-flight/TTL discipline and
    /// bounded lag as totals; a different day count or UTC
    /// day is a different series and never answers from
    /// another key's snapshot or backoff. One cache per
    /// key (bounded map): alternating day counts must not
    /// evict each other's snapshot and rescan every poll.
    daily_caches: Mutex<DailyCaches>,
    /// One-scan gate for the uncached usage reads
    /// (`GET /api/usage/recent`, `GET /api/usage/export`):
    /// their `spawn_blocking` scan cannot be cancelled, so
    /// a caller timeout must not let the next poll pile an
    /// obsolete duplicate behind the connection mutex. The
    /// permit rides inside the blocking task; a second
    /// caller fails fast degraded instead of queueing.
    usage_scan_gate: Arc<tokio::sync::Semaphore>,
    /// One-scan gate for the stored-provider list behind
    /// `GET /api/health` (wave 97 batch B): the rollup's
    /// `spawn_blocking` list queued unbounded behind the
    /// SQLite connection mutex, one parked blocking task
    /// per dashboard poll while a scan held it. One list
    /// runs at a time; a poll that cannot take the permit
    /// degrades to serving-only providers immediately
    /// (the existing storage-error degradation), and the
    /// permit rides inside the blocking task.
    provider_list_gate: Arc<tokio::sync::Semaphore>,
    /// One-scan gate across daily-series keys (wave 93
    /// batch B): each `(days, today)` key single-flights
    /// its own scan, but a herd polling distinct day
    /// counts minted one flight per key and piled every
    /// scan onto the connection mutex as parked blocking
    /// threads. Flights now queue on this permit inside
    /// the supervisor (async park, no thread) and scans
    /// run one at a time; caller bounds degrade as
    /// before while queued.
    daily_scan_gate: Arc<tokio::sync::Semaphore>,
    /// In-flight assignment payload computation (wave 93
    /// batch B; see [`AssignmentFlight`]): concurrent
    /// polls share one computation instead of each
    /// re-running the synchronous snapshot/ranking scan.
    assignment_flight: AssignmentFlight,
    /// In-flight unfiltered models-listing build (wave
    /// 96 batch B; see [`ModelsFlight`]): concurrent
    /// listing/retrieve polls share one build instead of
    /// each re-running augment screening, aggregation,
    /// and JSON assembly on a tokio worker.
    models_flight: ModelsFlight,
    /// In-flight admin payload builds, one flight per
    /// surface (wave 99 batch B; see [`AdminSurface`]):
    /// concurrent dashboard polls share one build
    /// instead of each spawning a dedicated thread or
    /// queueing a storage list. Zero TTL - sequential
    /// polls rebuild, so live counters never stale.
    admin_flights: [AdminFlight; AdminSurface::COUNT],
    /// Assignment-cache invalidation generation (wave 94
    /// batch B): bumped after aggregates are invalidated,
    /// a config swap publishes, an admin publish lands,
    /// or a catalog/discovery identity change lands
    /// (wave 95 batch B), joining the health and key-pool
    /// generations in the payload TTL token so a landed
    /// payload never answers past a change its inputs
    /// already know about. `Arc` so the flight's
    /// generation reader can own it.
    assignment_generation: Arc<AtomicU64>,
    /// Last persisted-evidence save (unix seconds, wave
    /// 97 batch B): the evidence pair re-persists at
    /// most once a minute so a restart can seed the
    /// aggregates/proven caches stale instead of paying
    /// the cold scan bound on the first poll.
    last_evidence_save_unix: AtomicU64,
    /// A remote-catalog snapshot replay is still pending
    /// (wave 97 batch B): set by the CLI when a catalog
    /// feed is configured, cleared when the first replay
    /// attempt completes. Assignment labels it
    /// (`catalog_replay_pending`) so a first poll after
    /// restart whose tier/quality are still null reads
    /// as catalog-pending, not as stated-unknown.
    /// Readiness gates on it inside a bound (wave 147
    /// batch B; see `catalog_replay_pending_since`).
    catalog_replay_pending: AtomicBool,
    /// When the current catalog-replay-pending window
    /// began (wave 147 batch B): readiness reports
    /// `catalog_replay_pending` only inside a bounded
    /// window from this stamp, so a wedged or repeatedly
    /// panicking replay cannot hold the probe red
    /// forever while configured providers could serve.
    /// Stamped on the false-to-true transition only (a
    /// repeated set never extends the window), cleared
    /// with the pending flag.
    catalog_replay_pending_since: Mutex<Option<Instant>>,
}

/// Hard cap on one inference/admin request body (the axum
/// `DefaultBodyLimit` in routes). Also the cap on a single
/// request's byte-gate charge: a declared length above it is
/// charged as exactly this, so one max-size request is always
/// admissible to an empty gate.
pub(crate) const MAX_REQUEST_BODY_BYTES: usize = 32 * 1024 * 1024;

/// Accounting unit of the byte-weighted gate. 64 KiB keeps the
/// arithmetic in small integers (a max-size body is 512 units)
/// while rounding any real prompt up by at most one unit; a
/// request at or under one unit is charged one unit, so small
/// requests stay count-bound exactly as before the byte gate.
pub(crate) const BODY_WEIGHT_UNIT_BYTES: usize = 64 * 1024;

/// Charge for a request with no usable `Content-Length`
/// (chunked transfer, or an unparsable header): the full
/// body limit. Wave 160 batch B: the assumed 4 MiB charge
/// let 16 concurrent chunked requests on the VPS byte
/// budget (64 MiB) each hold a max-size 32 MiB body —
/// 512 MiB held against a 64 MiB budget. With no declared
/// length the body may be max-size, so it is charged so;
/// the lone-request rule still admits one against any
/// budget, and declared-length traffic is unchanged.
/// Wave 161 batch B: that full charge held for the whole
/// request, so two small chunked bodies exhausted the
/// VPS byte budget and a third small chunked request
/// answered 503 beside an idle budget for its entire
/// upstream wait. The charge now settles to the actual
/// collected length once the body is read
/// ([`RequestPermit::settle_actual_body`]): collection
/// still runs under the full charge (the memory bound
/// wave 160 closed), and the settled charge is exactly
/// what the same body would have been charged had it
/// declared its length.
pub(crate) const UNKNOWN_BODY_WEIGHT_BYTES: usize = MAX_REQUEST_BODY_BYTES;

/// Byte-gate charge, in [`BODY_WEIGHT_UNIT_BYTES`] units, for a
/// request whose `Content-Length` header value is `declared`
/// (`None` when absent or not valid UTF-8). The declared
/// length is a trustworthy upper bound — hyper enforces it on
/// the wire — so charging it before the body is read bounds
/// the bytes the handler will ever hold for this request. It
/// is capped at [`MAX_REQUEST_BODY_BYTES`] (a larger declared
/// body is rejected `413` at collection, but must not be
/// charged more than a max-size one) and floored at one unit.
pub(crate) fn declared_body_weight_units(declared: Option<&str>) -> usize {
    let bytes = declared
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|n| {
            usize::try_from(n)
                .unwrap_or(usize::MAX)
                .min(MAX_REQUEST_BODY_BYTES)
        })
        .unwrap_or(UNKNOWN_BODY_WEIGHT_BYTES);
    bytes.div_ceil(BODY_WEIGHT_UNIT_BYTES).max(1)
}

/// Global cap on a concurrently held resource — served
/// inference requests (`AppState::concurrency`) and accepted
/// client connections (`AppState::connections`).
///
/// Two dimensions, one admission decision under one mutex:
/// a count cap (`limit` permits) and, for the inference gate,
/// a byte budget (`byte_limit_units`) over the summed
/// declared body sizes of held permits. The count cap alone
/// admitted `limit` x the 32 MiB body limit — 32 x 32 MiB =
/// 1 GiB of request bodies on the VPS profile, before
/// JSON-parse expansion; the byte budget bounds that side
/// while small requests (one unit each) stay count-bound
/// exactly as before. The connection gate carries no byte
/// budget (`None`): a connection has no declared body.
///
/// Reject, don't queue: [`Self::try_acquire_weighted`] never
/// waits, so a saturated router answers `503` +
/// `Retry-After: 1` immediately (and the accept loop closes
/// excess connections at once) instead of stacking handler
/// tasks, bodies, and upstream connections behind a queue —
/// the unbounded count is exactly the resource hole being
/// closed (measured ~84 KB RSS + 2 FDs per sleeping request,
/// ~5.9 MB per 1 MiB-body request, ~13 KiB RSS + 1 FD per
/// idle/pre-header connection).
///
/// Lone-request rule: when no byte charge is held, a request
/// is admitted on the byte dimension even if its charge
/// exceeds the whole budget (an explicit
/// `max_concurrent_body_mb` below 32, or a shrink below a
/// held charge). One max-size body can therefore never
/// starve against an empty gate; it only waits — rejected,
/// retryable — while other charges are held.
///
/// Resize (config reload) never revokes a held permit, on
/// either dimension: admission is the pure predicate
/// `in_flight < limit && (held == 0 || held + weight <=
/// byte_limit)`, so a shrink below the held count/bytes
/// simply admits nothing new until releases drain below the
/// new cap, and growing back cannot admit while held still
/// exceeds the grown cap. (This replaces the previous
/// semaphore + shrink-debt bookkeeping, which emulated
/// exactly this predicate; the gate is try-only, so no
/// waiter ever needs waking and the mutex accounting is the
/// whole mechanism.)
pub struct ConcurrencyGate {
    inner: Mutex<ConcurrencyInner>,
    /// Acquisitions rejected because the gate was saturated
    /// on either dimension, since process start (surfaced on
    /// `GET /api/status`).
    rejected: AtomicU64,
}

struct ConcurrencyInner {
    /// Effective count cap (explicit config, else profile
    /// default).
    limit: usize,
    /// Effective byte budget in
    /// [`BODY_WEIGHT_UNIT_BYTES`] units, or `None` for a
    /// count-only gate (connections).
    byte_limit_units: Option<usize>,
    /// Permits currently held (requests or connections).
    in_flight: usize,
    /// Summed byte charge of held permits, in units. May
    /// exceed `byte_limit_units` after a lone oversize
    /// admission or a shrink; admission then waits for drain.
    held_weight_units: usize,
}

/// One held slot. Dropping it releases the slot and its byte
/// charge — on completion, on error return, and on client
/// disconnect alike, since every one of those paths drops
/// the handler/stream task that owns it. For inference it is
/// moved into the stream relay/outcome task so the slot is
/// held until the response stream ends, not merely until
/// headers are sent; for connections it is moved into the
/// connection task and held until the connection closes.
pub struct ConcurrencyPermit {
    charge: Arc<PermitCharge>,
}

/// One permit's byte charge, shared between the permit
/// and its settle handle (wave 161 batch B): the body
/// extractor that learns the actual collected length is
/// not the extractor that took the permit, so the
/// refund travels through a handle cloned into the
/// request extensions. `released` flips under the gate
/// lock in `Drop`, so a settle racing or following the
/// release can never refund another permit's charge.
struct PermitCharge {
    gate: Arc<ConcurrencyGate>,
    weight_units: AtomicUsize,
    released: AtomicBool,
}

impl PermitCharge {
    /// Refund the charge down to `actual_bytes`' weight
    /// (never up: a declared length is the wire truth,
    /// and an unknown-length body was charged the cap).
    /// No-op once the permit has been released.
    fn settle_actual_body(&self, actual_bytes: usize) {
        let actual_units = actual_bytes.div_ceil(BODY_WEIGHT_UNIT_BYTES).max(1);
        let mut inner = self.gate.inner.lock();
        if self.released.load(Ordering::Relaxed) {
            return;
        }
        let held = self.weight_units.load(Ordering::Relaxed);
        if actual_units < held {
            inner.held_weight_units -= held - actual_units;
            self.weight_units.store(actual_units, Ordering::Relaxed);
        }
    }
}

/// Settle handle for one [`ConcurrencyPermit`] (wave 161
/// batch B, see [`PermitCharge`]).
#[derive(Clone)]
pub(crate) struct PermitSettleHandle(Arc<PermitCharge>);

impl PermitSettleHandle {
    pub(crate) fn settle_actual_body(&self, actual_bytes: usize) {
        self.0.settle_actual_body(actual_bytes);
    }
}

impl std::fmt::Debug for ConcurrencyPermit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConcurrencyPermit").finish_non_exhaustive()
    }
}

impl ConcurrencyPermit {
    fn settle_handle(&self) -> PermitSettleHandle {
        PermitSettleHandle(self.charge.clone())
    }

    fn settle_actual_body(&self, actual_bytes: usize) {
        self.charge.settle_actual_body(actual_bytes);
    }
}

impl Drop for ConcurrencyPermit {
    fn drop(&mut self) {
        let mut inner = self.charge.gate.inner.lock();
        self.charge.released.store(true, Ordering::Relaxed);
        inner.in_flight -= 1;
        inner.held_weight_units -= self.charge.weight_units.load(Ordering::Relaxed);
    }
}

/// One inference request's held slots: the global gate permit
/// plus the presenting key's per-key permit (`None` in open
/// mode). Held until the response finishes — moved into the
/// stream relay/outcome task for streaming, dropped at return
/// otherwise — releasing both dimensions together.
pub struct RequestPermit {
    global: ConcurrencyPermit,
    per_key: Option<ConcurrencyPermit>,
}

/// Settle handle for both of a [`RequestPermit`]'s
/// charges (wave 161 batch B): cloned into the request
/// extensions by the permit extractor so the body
/// extractor can refund the unknown-length charge to
/// the actual collected length.
#[derive(Clone)]
pub(crate) struct RequestPermitSettleHandle {
    global: PermitSettleHandle,
    per_key: Option<PermitSettleHandle>,
}

impl RequestPermitSettleHandle {
    pub(crate) fn settle_actual_body(&self, actual_bytes: usize) {
        self.global.settle_actual_body(actual_bytes);
        if let Some(per_key) = &self.per_key {
            per_key.settle_actual_body(actual_bytes);
        }
    }
}

impl RequestPermit {
    pub fn new(global: ConcurrencyPermit, per_key: Option<ConcurrencyPermit>) -> Self {
        Self { global, per_key }
    }

    pub(crate) fn settle_handle(&self) -> RequestPermitSettleHandle {
        RequestPermitSettleHandle {
            global: self.global.settle_handle(),
            per_key: self.per_key.as_ref().map(|p| p.settle_handle()),
        }
    }

    /// Refund both charges to the actual collected body
    /// length (wave 161 batch B; see
    /// [`UNKNOWN_BODY_WEIGHT_BYTES`]). Multipart ingress
    /// holds the permit itself, so it settles directly;
    /// JSON ingress settles through the extension handle.
    pub(crate) fn settle_actual_body(&self, actual_bytes: usize) {
        self.global.settle_actual_body(actual_bytes);
        if let Some(per_key) = &self.per_key {
            per_key.settle_actual_body(actual_bytes);
        }
    }
}

impl std::fmt::Debug for RequestPermit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RequestPermit").finish_non_exhaustive()
    }
}

impl ConcurrencyGate {
    /// Count-only gate (accepted connections).
    pub fn new(limit: usize) -> Arc<Self> {
        Self::with_byte_limit(limit, None)
    }

    /// Count + byte-budget gate (inference requests).
    /// `byte_limit_units` is in [`BODY_WEIGHT_UNIT_BYTES`]
    /// units.
    pub fn with_byte_limit(limit: usize, byte_limit_units: Option<usize>) -> Arc<Self> {
        // Config validation rejects 0 and profile defaults are
        // positive; clamp anyway so no caller can build a
        // reject-everything gate.
        Arc::new(Self {
            inner: Mutex::new(ConcurrencyInner {
                limit: limit.max(1),
                byte_limit_units: byte_limit_units.map(|b| b.max(1)),
                in_flight: 0,
                held_weight_units: 0,
            }),
            rejected: AtomicU64::new(0),
        })
    }

    /// Take a count-only slot without waiting (connections).
    pub fn try_acquire(self: &Arc<Self>) -> Result<ConcurrencyPermit, RouterError> {
        self.try_acquire_weighted(0)
    }

    /// Take a slot charged `weight_units` against the byte
    /// budget, without waiting. Saturation on either
    /// dimension is [`RouterError::Overloaded`] (the inference
    /// surface answers 503 + `Retry-After: 1`; the accept loop
    /// just closes the excess connection), counted for
    /// `GET /api/status`.
    pub fn try_acquire_weighted(
        self: &Arc<Self>,
        weight_units: usize,
    ) -> Result<ConcurrencyPermit, RouterError> {
        self.try_acquire_inner(weight_units, None)
    }

    /// [`Self::try_acquire_weighted`] for a per-client-key
    /// gate: saturation is [`RouterError::ClientConcurrencyLimit`]
    /// (this key is full; others still serve), carrying
    /// `error_limit` — the configured per-key count cap, or
    /// the byte budget in MiB when only that dimension is set.
    pub fn try_acquire_weighted_client(
        self: &Arc<Self>,
        weight_units: usize,
        error_limit: usize,
    ) -> Result<ConcurrencyPermit, RouterError> {
        self.try_acquire_inner(weight_units, Some(error_limit))
    }

    fn try_acquire_inner(
        self: &Arc<Self>,
        weight_units: usize,
        client_error_limit: Option<usize>,
    ) -> Result<ConcurrencyPermit, RouterError> {
        let mut inner = self.inner.lock();
        let count_ok = inner.in_flight < inner.limit;
        let byte_ok = match inner.byte_limit_units {
            None => true,
            // Lone-request rule: an empty byte gate always
            // admits, even a charge above the whole budget.
            Some(budget) => {
                inner.held_weight_units == 0
                    || inner.held_weight_units.saturating_add(weight_units) <= budget
            }
        };
        if count_ok && byte_ok {
            inner.in_flight += 1;
            inner.held_weight_units += weight_units;
            Ok(ConcurrencyPermit {
                charge: Arc::new(PermitCharge {
                    gate: self.clone(),
                    weight_units: AtomicUsize::new(weight_units),
                    released: AtomicBool::new(false),
                }),
            })
        } else {
            self.rejected.fetch_add(1, Ordering::Relaxed);
            Err(match client_error_limit {
                Some(limit) => RouterError::ClientConcurrencyLimit { limit },
                None => RouterError::Overloaded { limit: inner.limit },
            })
        }
    }

    /// Apply a reloaded count cap in place. Held permits are
    /// never revoked; see the type docs for convergence.
    pub fn resize(&self, limit: usize) {
        self.inner.lock().limit = limit.max(1);
    }

    /// Apply a reloaded byte budget (in
    /// [`BODY_WEIGHT_UNIT_BYTES`] units) in place. Held
    /// charges are never revoked; see the type docs.
    pub fn resize_byte_limit(&self, byte_limit_units: usize) {
        self.inner.lock().byte_limit_units = Some(byte_limit_units.max(1));
    }

    /// Apply a reloaded optional byte budget in place (`None`
    /// removes the byte dimension; the per-key gate's caps are
    /// each optional). Held charges are never revoked.
    pub fn set_byte_limit(&self, byte_limit_units: Option<usize>) {
        self.inner.lock().byte_limit_units = byte_limit_units.map(|b| b.max(1));
    }

    /// `(limit, in_flight, rejected_total)` for
    /// `GET /api/status`. The byte dimension is deliberately
    /// not on the wire; `rejected_total` counts rejections on
    /// either dimension.
    pub fn snapshot(&self) -> (usize, usize, u64) {
        let inner = self.inner.lock();
        (
            inner.limit,
            inner.in_flight,
            self.rejected.load(Ordering::Relaxed),
        )
    }

    /// `(byte_limit_units, held_weight_units)`, or `None` for
    /// a count-only gate. Surfaced on `GET /api/metrics`; the
    /// byte dimension is deliberately not part of the
    /// `GET /api/status` wire shape.
    pub(crate) fn byte_snapshot(&self) -> Option<(usize, usize)> {
        let inner = self.inner.lock();
        inner
            .byte_limit_units
            .map(|budget| (budget, inner.held_weight_units))
    }
}

/// Effective concurrent-request cap: an explicit
/// `server.max_concurrent_requests` always wins; absent defers
/// to the hardware profile (VPS 32, Portable 128, Workstation
/// 256), the same pattern as `cache.max_memory_mb`.
fn effective_max_concurrent_requests(cfg: &AppConfig, profile: &HardwareProfile) -> usize {
    cfg.server
        .max_concurrent_requests
        .unwrap_or(profile.max_concurrent_requests)
}

/// Effective concurrent request-body byte budget, in
/// [`BODY_WEIGHT_UNIT_BYTES`] units: an explicit
/// `server.max_concurrent_body_mb` always wins; absent defers
/// to the hardware profile (VPS 64, Portable 256, Workstation
/// 512 MiB). Saturating conversion: an absurd explicit value
/// must not wrap into a tiny budget.
fn effective_max_concurrent_body_units(cfg: &AppConfig, profile: &HardwareProfile) -> usize {
    let mb = cfg
        .server
        .max_concurrent_body_mb
        .unwrap_or(profile.max_concurrent_body_mb);
    mb.saturating_mul(1024 * 1024 / BODY_WEIGHT_UNIT_BYTES)
}

/// Effective accepted-connection cap: an explicit
/// `server.max_connections` always wins; absent defers to the
/// hardware profile (VPS 128, Portable 256, Workstation 512),
/// the same pattern as `cache.max_memory_mb`.
fn effective_max_connections(cfg: &AppConfig, profile: &HardwareProfile) -> usize {
    cfg.server
        .max_connections
        .unwrap_or(profile.max_connections)
}

/// Uniform per-client-key fairness gate (`limits.per_api_key`):
/// one slot per configured inference key, bounded by the key
/// count — never keyed by presented strings, so probing with
/// invented keys cannot mint state. Each slot is its own
/// [`ConcurrencyGate`] (count + byte dimensions, lone-request
/// rule included) plus an exact fixed-window RPM counter
/// (100% margin: the operator's fairness policy, not an
/// upstream quota). Slots exist even when no caps are
/// configured (count uncapped, no byte budget, no RPM), so a
/// hot reload that adds caps resizes the very gates in-flight
/// permits already hold instead of starting accounting from
/// zero; likewise a reload that changes caps preserves held
/// permits and the current RPM window (`set_limit`, never a
/// fresh window — tweaking a cap must not refund the minute).
///
/// The gate rides inside the auth pair (see
/// `AppState::auth_pair`): identity index and slot vector
/// always come from the same config generation, so a reload
/// can never pair a new key list with the previous slot count.
/// Rejections aggregate into one counter shared across reload
/// generations; per-key breakdowns are deliberately not
/// reported (`GET /api/status` shows caps + aggregate only —
/// a per-key counter would fingerprint which key is busy).
pub struct PerKeyGate {
    caps: Option<PerApiKeyConfig>,
    slots: Vec<Arc<PerKeySlot>>,
    rejected: Arc<AtomicU64>,
}

/// One key's exact RPM window at snapshot time, for the
/// gateway-own rate-limit response headers (wave 73 batch
/// B). See [`PerKeyGate::rpm_snapshot`] for when each
/// figure exists and when the whole snapshot is absent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientRateLimit {
    /// The configured `requests_per_minute`, exact (100%
    /// margin: the operator's fairness policy).
    pub limit: u32,
    /// Requests still admissible in the current fixed
    /// window at snapshot time (response-header time for
    /// the stamped headers, wave 74 audit).
    pub remaining: u32,
    /// Time until the window rolls over and `remaining`
    /// refills to `limit` in full (fixed window, not a
    /// sliding refill). `None` = no window running.
    pub reset_after: Option<Duration>,
}

struct PerKeySlot {
    gate: Arc<ConcurrencyGate>,
    rpm: Mutex<Option<FixedWindowRpm>>,
}

/// Byte budget in gate units for a per-key MiB cap.
fn per_key_byte_units(caps: Option<&PerApiKeyConfig>) -> Option<usize> {
    caps.and_then(|c| c.max_concurrent_body_mb)
        .map(|mb| mb.saturating_mul(1024 * 1024 / BODY_WEIGHT_UNIT_BYTES))
}

/// Count cap for a per-key slot: the configured cap, else
/// effectively unbounded (the global gate still bounds).
fn per_key_count_cap(caps: Option<&PerApiKeyConfig>) -> usize {
    caps.and_then(|c| c.max_concurrent_requests)
        .unwrap_or(usize::MAX)
}

impl PerKeyGate {
    /// Fresh gate for `key_count` configured keys.
    pub fn new(caps: Option<PerApiKeyConfig>, key_count: usize) -> Arc<Self> {
        Arc::new(Self {
            slots: (0..key_count)
                .map(|_| {
                    Arc::new(PerKeySlot {
                        gate: ConcurrencyGate::with_byte_limit(
                            per_key_count_cap(caps.as_ref()),
                            per_key_byte_units(caps.as_ref()),
                        ),
                        rpm: Mutex::new(
                            caps.and_then(|c| c.requests_per_minute)
                                .map(|limit| FixedWindowRpm::with_margin(limit, 100)),
                        ),
                    })
                })
                .collect(),
            caps,
            rejected: Arc::new(AtomicU64::new(0)),
        })
    }

    /// The next config generation's gate: slots for surviving
    /// indices are reused (held permits and RPM windows
    /// preserved, caps resized in place), new indices get
    /// fresh slots, removed indices drop (held permits keep
    /// their gate alive until they finish). The aggregate
    /// rejection counter carries over.
    pub fn resized(&self, caps: Option<PerApiKeyConfig>, key_count: usize) -> Arc<Self> {
        let slots = (0..key_count)
            .map(|idx| match self.slots.get(idx) {
                Some(slot) => {
                    slot.gate.resize(per_key_count_cap(caps.as_ref()));
                    slot.gate.set_byte_limit(per_key_byte_units(caps.as_ref()));
                    let mut rpm = slot.rpm.lock();
                    match (rpm.as_mut(), caps.and_then(|c| c.requests_per_minute)) {
                        // Preserve the window; only the limit moves.
                        (Some(window), Some(limit)) => window.set_limit(limit, 100),
                        (None, Some(limit)) => {
                            *rpm = Some(FixedWindowRpm::with_margin(limit, 100));
                        }
                        (Some(_), None) => *rpm = None,
                        (None, None) => {}
                    }
                    slot.clone()
                }
                None => Arc::new(PerKeySlot {
                    gate: ConcurrencyGate::with_byte_limit(
                        per_key_count_cap(caps.as_ref()),
                        per_key_byte_units(caps.as_ref()),
                    ),
                    rpm: Mutex::new(
                        caps.and_then(|c| c.requests_per_minute)
                            .map(|limit| FixedWindowRpm::with_margin(limit, 100)),
                    ),
                }),
            })
            .collect();
        Arc::new(Self {
            caps,
            slots,
            rejected: self.rejected.clone(),
        })
    }

    /// Take this key's concurrency slot (count + byte charge).
    /// `None` key = open mode, no slot. Acquisition order is
    /// the caller's contract: per-key concurrency, then the
    /// global gate, then per-key RPM — so a concurrency
    /// rejection (either gate) never burns RPM budget.
    pub fn try_acquire_concurrency(
        &self,
        key: Option<usize>,
        weight_units: usize,
    ) -> Result<Option<ConcurrencyPermit>, RouterError> {
        let Some(idx) = key else {
            return Ok(None);
        };
        let Some(slot) = self.slots.get(idx) else {
            // Identity and slots come from one auth-pair
            // snapshot, so this is unreachable; fail closed
            // rather than serve uncapped if it ever happens.
            debug_assert!(false, "per-key index {idx} beyond slot count");
            self.rejected.fetch_add(1, Ordering::Relaxed);
            return Err(RouterError::ClientConcurrencyLimit {
                limit: self.error_limit(),
            });
        };
        match slot
            .gate
            .try_acquire_weighted_client(weight_units, self.error_limit())
        {
            Ok(permit) => Ok(Some(permit)),
            Err(err) => {
                self.rejected.fetch_add(1, Ordering::Relaxed);
                Err(err)
            }
        }
    }

    /// Book one request against this key's RPM window, exact.
    /// Called only after both concurrency gates admitted, at
    /// the permit extractor — cache hits count (the cap bounds
    /// client request rate, not upstream spend).
    pub fn check_rpm(&self, key: Option<usize>) -> Result<(), RouterError> {
        let Some(idx) = key else {
            return Ok(());
        };
        let Some(slot) = self.slots.get(idx) else {
            debug_assert!(false, "per-key index {idx} beyond slot count");
            self.rejected.fetch_add(1, Ordering::Relaxed);
            return Err(RouterError::ClientRateLimited {
                limit: self.caps.and_then(|c| c.requests_per_minute).unwrap_or(0),
                retry_after_secs: Some(1),
            });
        };
        let mut rpm = slot.rpm.lock();
        let Some(window) = rpm.as_mut() else {
            return Ok(());
        };
        match window.reserve().0 {
            Usability::Ready => Ok(()),
            Usability::RateLimited(until) | Usability::Cooldown(until) => {
                self.rejected.fetch_add(1, Ordering::Relaxed);
                let secs = until
                    .checked_duration_since(Instant::now())
                    .map(|d| d.as_secs().saturating_add(1))
                    .unwrap_or(1);
                Err(RouterError::ClientRateLimited {
                    limit: window.limit(),
                    retry_after_secs: Some(u32::try_from(secs).unwrap_or(u32::MAX)),
                })
            }
        }
    }

    /// The presenting key's RPM window as the client may be
    /// told it (wave 73 batch B, gateway-own rate-limit
    /// headers): the exact configured limit, what remains
    /// of it right now, and how long until the fixed window
    /// rolls over. `None` when no per-key RPM cap applies
    /// (open mode, or the cap unconfigured) — the caller
    /// then sends no headers at all, because "unbounded"
    /// has no honest number and an absent header is the
    /// unknown, never a fabricated zero or infinity.
    /// `reset_after` is `None` while no window is running
    /// (nothing booked yet, or the window already elapsed):
    /// there is no phase to report. A reload that shrank
    /// the limit below the booked count reports
    /// `remaining` 0, not a wrapped or negative figure.
    pub fn rpm_snapshot(&self, key: Option<usize>) -> Option<ClientRateLimit> {
        let slot = self.slots.get(key?)?;
        let rpm = slot.rpm.lock();
        let window = rpm.as_ref()?;
        Some(ClientRateLimit {
            limit: window.limit(),
            remaining: window.limit().saturating_sub(window.used()),
            reset_after: window.reset_after(),
        })
    }

    /// The limit figure a concurrency rejection reports: the
    /// count cap when set, else the byte budget in MiB.
    fn error_limit(&self) -> usize {
        self.caps
            .and_then(|c| c.max_concurrent_requests.or(c.max_concurrent_body_mb))
            .unwrap_or(0)
    }

    /// `(caps, aggregate rejected_total)` for
    /// `GET /api/status`; `None` caps = feature off. Aggregate
    /// only — never a per-key breakdown.
    pub fn snapshot(&self) -> (Option<PerApiKeyConfig>, u64) {
        (self.caps, self.rejected.load(Ordering::Relaxed))
    }
}

/// Warn when the effective connection cap cannot hold the
/// effective request cap plus anything else: every in-flight
/// inference request occupies one connection, so a connection
/// cap at or below the request cap starves the dashboard,
/// models, and admin routes (exempt from the request gate,
/// not from the connection gate) whenever inference saturates.
/// The profile defaults never trigger this; only an explicit
/// value on either side can.
fn warn_if_connection_cap_starves(cfg: &AppConfig, profile: &HardwareProfile) {
    let connections = effective_max_connections(cfg, profile);
    let requests = effective_max_concurrent_requests(cfg, profile);
    if connections <= requests {
        tracing::warn!(
            max_connections = connections,
            max_concurrent_requests = requests,
            "server.max_connections is at or below the concurrent-request cap: \
             saturated inference leaves no connection for dashboard/models/admin \
             traffic — raise server.max_connections"
        );
    }
}

/// How long a waiter on an in-flight storage read waits
/// before degrading (stale snapshot when one stands, the
/// shared error otherwise) instead of queueing behind the
/// claimer's full bound (wave 90 incident batch D: the
/// cache mutex held across a 10s fetch queued every
/// reader serially, and cold-cache failures re-fetched
/// once per queued caller — assignment took 26s).
const STORAGE_WAITER_BOUND: Duration = Duration::from_secs(2);
/// Cap on one flight-owned storage scan itself (wave
/// 102 batch B): caller/waiter bounds only bound who
/// waits, never the scan, so a fetch that hangs
/// outright (wedged writer flush, a blocking-pool scan
/// parked behind a hung connection-mutex holder) held
/// its flight forever - every later poll degraded at
/// its bound against a flight that would never land,
/// stale evidence never refreshed, and the budget
/// gate stayed fail-closed, even after the store
/// recovered. Past this cap the supervisor abandons
/// the scan as a flight error: stale stands at its
/// landed stamp and the error backoff arms as for a failed scan,
/// and a later poll re-claims. The abandoned blocking
/// scan itself cannot be cancelled and may still hold
/// the connection mutex; the cap bounds flight
/// ownership, not that thread. Generous beside the
/// 10s caller bound so a merely slow scan under host
/// load still lands for the next poll.
const STORAGE_FLIGHT_CAP: Duration = Duration::from_secs(60);
/// Bound on cap-abandoned scans still running per
/// flight/budget (wave 103 batch B): the wave-102 cap
/// let a later poll re-claim beside an abandoned scan
/// (recovery when the store healed but that scan
/// stayed wedged), but nothing bounded the pile -
/// every TTL/backoff expiry queued another duplicate
/// behind the same connection mutex / writer flush,
/// exhausting the blocking pool under a wedged store
/// and serializing obsolete scans ahead of fresh
/// reads on recovery. One recovery re-claim beside
/// the first abandoned scan stays; at this bound no
/// new claim starts until an abandoned scan actually
/// completes (a watcher counts it down and wakes
/// waiters), so the pile is bounded per cache.
const MAX_ABANDONED_FLIGHT_SCANS: usize = 2;
/// Error backoff a failed flight arms with no
/// snapshot standing: callers inside it share the
/// failure instead of each re-entering a wedged store.
const STORAGE_ERROR_BACKOFF: Duration = Duration::from_secs(5);
/// Shared cold-evidence bound for request-path reads
/// (wave 93 batch B): how long an assignment/models
/// poll waits, in total, for cold aggregates + proven
/// history before degrading honestly
/// (`evidence_unavailable` / measured fields null)
/// while the flights keep scanning and land their
/// snapshots for the next poll. The pair is fetched in
/// parallel under this one bound — the same 2s a cold
/// waiter already waited — instead of sequentially
/// under the 10s claimer bound each, which stacked to
/// 20s+ on the first poll after a restart (live
/// 2026-12-23: 40s assignment under load). A standing
/// snapshot never waits at all (stale-while-revalidate);
/// only a cold cache pays this bound, once.
pub(crate) const COLD_EVIDENCE_BOUND: Duration = STORAGE_WAITER_BOUND;

/// Brief readiness storage-verdict cache with
/// single-flight (wave 92 batch B). Every probe used to
/// ping storage itself: a herd of orchestrator/dashboard
/// probes contended the ping connection, and a ping that
/// lost the try-lock race past its bounded retry flipped
/// readiness red while storage was healthy (false-red).
/// Now one claimer pings; concurrent probes share the
/// verdict, a verdict younger than
/// [`READINESS_VERDICT_TTL`] answers without a ping, and
/// a failed ping still answers ready while the last
/// success is inside [`READINESS_OK_GRACE`] — a brief,
/// stated grace so a transient busy store does not pull
/// a healthy gateway out of rotation, while a store
/// that stays down flips red once the grace expires.
/// Flight-owns-work (wave 105 batch B): the ping runs
/// in a detached supervisor owned by the flight, not
/// by the claimer. The claimer used to time the ping
/// out and clear the flight, but the ping's
/// blocking-pool task cannot be cancelled — queued
/// behind a saturated pool it runs whenever it runs —
/// so every probe past the verdict TTL claimed and
/// queued another ping task behind the same
/// saturation, an unbounded pile of stale pings ahead
/// of fresh storage scans on recovery. Now a claimer
/// timeout answers the standing verdict (recording the
/// timeout as a failing verdict for the TTL/standing
/// answers) but leaves the flight owning the ping; no
/// second ping starts until the first lands and
/// publishes its verdict.
/// Flight cap (wave 107 batch B): this was the last
/// uncapped flight (storage wave 102, payload wave
/// 105). A ping wedged outright (stat/query parked on
/// a hung filesystem) held the flight forever, so no
/// fresh ping ever started and readiness stayed red
/// after storage healed. Past [`STORAGE_FLIGHT_CAP`]
/// the supervisor abandons the ping as a failing
/// verdict, counted against the abandoned-pile bound
/// ([`MAX_ABANDONED_FLIGHT_SCANS`]); a later probe
/// re-pings, and the abandoned ping landing late
/// discards its verdict instead of overwriting the
/// recovery one.
struct ReadinessCache {
    inner: Arc<Mutex<ReadinessInner>>,
    done: Arc<tokio::sync::Notify>,
    /// Supervisor cap on the flight-owned ping; a
    /// field so tests can shrink it.
    flight_cap: Duration,
}

struct ReadinessInner {
    /// Last ping verdict and when it landed.
    verdict: Option<(Instant, bool)>,
    /// Last successful ping, for the false-red grace.
    last_ok: Option<Instant>,
    /// The flight that currently owns the ping, by id;
    /// cleared only by that flight's landing (or its
    /// supervisor dying), never by a claimer timeout.
    flight: Option<u64>,
    /// Cap-abandoned pings still running (wave 107
    /// batch B; see [`MAX_ABANDONED_FLIGHT_SCANS`]).
    abandoned: usize,
    next_flight: u64,
}

/// How long a readiness verdict answers without a new
/// ping. Probes arrive every few seconds; one second
/// collapses a herd without materially delaying a real
/// state change.
const READINESS_VERDICT_TTL: Duration = Duration::from_secs(1);
/// How long after the last successful ping a failing
/// ping still answers ready (false-red grace).
const READINESS_OK_GRACE: Duration = Duration::from_secs(10);
/// Age cap on a standing verdict answering a waiter
/// while a fresh ping is in flight (wave 94 batch B,
/// audit #6): after a quiet period the first probe's
/// concurrent twin used to read the pre-quiet verdict
/// however old it was. Past this age the waiter waits
/// (bounded by its own deadline) for the flight's
/// fresh verdict instead.
const READINESS_STANDING_MAX_AGE: Duration = READINESS_OK_GRACE;

impl ReadinessCache {
    fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(ReadinessInner {
                verdict: None,
                last_ok: None,
                flight: None,
                abandoned: 0,
                next_flight: 0,
            })),
            done: Arc::new(tokio::sync::Notify::new()),
            flight_cap: STORAGE_FLIGHT_CAP,
        }
    }

    /// The effective verdict from standing state: the
    /// last ping's answer, with a failing verdict
    /// forgiven while the last success is inside the
    /// grace. `None` = nothing judged yet.
    fn effective(inner: &ReadinessInner) -> Option<bool> {
        let (_, ok) = inner.verdict?;
        if ok {
            return Some(true);
        }
        Some(
            inner
                .last_ok
                .is_some_and(|at| at.elapsed() < READINESS_OK_GRACE),
        )
    }

    /// Storage-ready verdict, pinging at most once per
    /// TTL window however many probes arrive together.
    /// The flight owns the ping past any claimer bound
    /// (wave 105 batch B); the claimer waits `timeout`
    /// for the landing, waiters with a standing verdict
    /// answer it immediately, cold waiters wait for the
    /// flight (bounded by the same timeout plus slack).
    async fn storage_ok<Fut>(
        &self,
        timeout: Duration,
        ping: impl FnOnce() -> Fut + Send + 'static,
    ) -> bool
    where
        Fut: std::future::Future<Output = bool> + Send + 'static,
    {
        let waiter_deadline = Instant::now() + timeout + Duration::from_secs(1);
        let mut ping = Some(ping);
        let flight_id = loop {
            let notified = self.done.notified();
            tokio::pin!(notified);
            {
                let mut inner = self.inner.lock();
                if let Some((at, _)) = inner.verdict {
                    if at.elapsed() < READINESS_VERDICT_TTL {
                        return Self::effective(&inner).unwrap_or(false);
                    }
                }
                if inner.flight.is_some() || inner.abandoned >= MAX_ABANDONED_FLIGHT_SCANS {
                    // Standing verdict answers only inside
                    // its age cap (wave 94 batch B); an
                    // older one is history, and the waiter
                    // waits for the flight's fresh verdict.
                    let standing_fresh = inner
                        .verdict
                        .is_some_and(|(at, _)| at.elapsed() < READINESS_STANDING_MAX_AGE);
                    if standing_fresh {
                        if let Some(standing) = Self::effective(&inner) {
                            return standing;
                        }
                    }
                    if Instant::now() >= waiter_deadline {
                        return false;
                    }
                    notified.as_mut().enable();
                } else {
                    inner.next_flight = inner.next_flight.wrapping_add(1);
                    let flight_id = inner.next_flight;
                    inner.flight = Some(flight_id);
                    break flight_id;
                }
            }
            let remaining = waiter_deadline.saturating_duration_since(Instant::now());
            let _ = tokio::time::timeout(remaining, notified).await;
        };
        // Claimer: hand the ping to the flight's detached
        // supervisor and wait for its landing only up to
        // `timeout`. Timing out (or dropping this future)
        // leaves the flight owning the ping.
        let ping = ping.take().expect("claimer holds the ping");
        let inner = self.inner.clone();
        let done = self.done.clone();
        let flight_cap = self.flight_cap;
        tokio::spawn(async move {
            struct FlightGuard {
                inner: Arc<Mutex<ReadinessInner>>,
                done: Arc<tokio::sync::Notify>,
                flight_id: u64,
                armed: bool,
            }
            impl Drop for FlightGuard {
                fn drop(&mut self) {
                    if self.armed {
                        let mut inner = self.inner.lock();
                        if inner.flight == Some(self.flight_id) {
                            inner.flight = None;
                        }
                        drop(inner);
                        self.done.notify_waiters();
                    }
                }
            }
            let mut guard = FlightGuard {
                inner: inner.clone(),
                done: done.clone(),
                flight_id,
                armed: true,
            };
            // The ping itself spawns too, so a panicking
            // ping publishes a failing verdict instead of
            // wedging the flight. Wave 107 batch B: the
            // supervisor also caps the ping itself; past
            // the cap it is abandoned as a failing
            // verdict (counted before publishing, watcher
            // counts down on actual completion and
            // discards the late verdict).
            let mut handle = tokio::spawn(ping());
            let ok = match tokio::time::timeout(flight_cap, &mut handle).await {
                Ok(result) => matches!(result, Ok(true)),
                Err(_) => {
                    tracing::warn!(
                        "readiness ping exceeded {flight_cap:?}; abandoning wedged ping"
                    );
                    inner.lock().abandoned += 1;
                    let watcher_inner = inner.clone();
                    let watcher_done = done.clone();
                    tokio::spawn(async move {
                        let _ = handle.await;
                        let mut inner = watcher_inner.lock();
                        inner.abandoned = inner.abandoned.saturating_sub(1);
                        drop(inner);
                        watcher_done.notify_waiters();
                    });
                    false
                }
            };
            {
                let mut inner = inner.lock();
                if inner.flight == Some(flight_id) {
                    inner.flight = None;
                }
                inner.verdict = Some((Instant::now(), ok));
                if ok {
                    inner.last_ok = Some(Instant::now());
                }
            }
            guard.armed = false;
            done.notify_waiters();
        });
        let notified = self.done.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.inner.lock().flight != Some(flight_id) {
            // The ping landed before the wait registered.
            return Self::effective(&self.inner.lock()).unwrap_or(false);
        }
        match tokio::time::timeout(timeout, notified).await {
            Ok(()) => Self::effective(&self.inner.lock()).unwrap_or(false),
            Err(_) => {
                // Claimer bound passed with the ping still
                // owned by the flight: record the timeout
                // as the standing failing verdict (the
                // grace still forgives it exactly as
                // before) so TTL/standing answers stay
                // fast, but do not clear the flight — no
                // second ping queues behind this one. Its
                // landing overwrites the verdict.
                let effective = {
                    let mut inner = self.inner.lock();
                    if inner.flight == Some(flight_id) {
                        inner.verdict = Some((Instant::now(), false));
                    }
                    Self::effective(&inner).unwrap_or(false)
                };
                self.done.notify_waiters();
                effective
            }
        }
    }
}

/// Writer flush inside a flight fetch's deadline
/// (wave 115 batch B): the flush spends only the
/// budget remaining to the fetch deadline, so a
/// flush landing at the flight cap no longer starts
/// the obsolete scan behind it — and a fetch already
/// past its deadline (queued on the daily gate past
/// the cap) errors with nothing queued instead of
/// flushing and scanning for a flight the supervisor
/// abandoned. An abandoned flush message leaves any
/// dropped-row report pending for the first live
/// flush, as on the plain flush.
async fn flush_by_deadline(
    sqlite: &SqliteStore,
    deadline: Instant,
    what: &'static str,
) -> Result<(), String> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(format!(
            "{what} flush timed out waiting for the storage lock; nothing queued"
        ));
    }
    sqlite
        .flush_bounded(remaining)
        .await
        .map_err(|e| e.to_string())
}

/// Per-`(days, today)` daily-series caches (see
/// `AppState::daily_caches`), each with a last-used
/// sequence for idle LRU eviction (wave 92 batch B).
type DailyCacheEntry = (FlightCache<Vec<DailyUsage>, ()>, u64);

struct DailyCaches {
    entries: HashMap<(u32, i64), DailyCacheEntry>,
    next_seq: u64,
}

/// Bound on per-key daily-series caches. Past it, idle
/// entries evict least-recently-used first; entries with
/// an active flight are never evicted (see
/// `FlightCache::has_active_flight`), so the map may
/// exceed the bound only by flights actually running —
/// each of which a caller is waiting on, and which
/// becomes evictable the moment it lands.
const MAX_DAILY_CACHES: usize = 32;

impl DailyCaches {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            next_seq: 0,
        }
    }

    /// The cache for `(days, today)`, minting and
    /// evicting as needed. Yesterday's series can never
    /// answer again, so other-day entries are dropped —
    /// unless a flight is active on one, which is kept
    /// until it lands (its waiters still hold it, and
    /// dropping it would let a same-key caller duplicate
    /// the scan).
    fn cache_for(&mut self, days: u32, today_start_ts: i64) -> FlightCache<Vec<DailyUsage>, ()> {
        self.entries
            .retain(|(_, today), (cache, _)| *today == today_start_ts || cache.has_active_flight());
        self.next_seq = self.next_seq.wrapping_add(1);
        let seq = self.next_seq;
        if let Some((cache, last_used)) = self.entries.get_mut(&(days, today_start_ts)) {
            *last_used = seq;
            return cache.clone();
        }
        while self.entries.len() >= MAX_DAILY_CACHES {
            let victim = self
                .entries
                .iter()
                .filter(|(_, (cache, _))| !cache.has_active_flight())
                .min_by_key(|(_, (_, last_used))| *last_used)
                .map(|(key, _)| *key);
            match victim {
                Some(key) => {
                    self.entries.remove(&key);
                }
                // Every entry is mid-flight: exceed the
                // bound rather than break a single-flight.
                None => break,
            }
        }
        let cache = FlightCache::with_max_stale_age(Duration::from_secs(600));
        self.entries
            .insert((days, today_start_ts), (cache.clone(), seq));
        cache
    }
}

/// Why a bounded storage read answered no snapshot
/// (wave 121 batch B): a real storage failure, or a
/// scan still computing past the caller's bound (cold
/// claimer at the cold bound, herd waiter at the waiter
/// bound, daily scan gate busy). The distinction is
/// the verdict: still-computing is retryable 503 +
/// Retry-After on the poll surfaces, exactly as the
/// wave-119/120 cold payload verdict, while a storage
/// failure stays the 500 persistence envelope. Before
/// this, both flattened to a string and the totals/
/// costs/daily polls answered terminal 500
/// `persistence_failed` for a scan merely still
/// running behind a wedged lock.
#[derive(Debug, Clone)]
pub enum StorageReadError {
    Failed(String),
    StillComputing(String),
}

impl StorageReadError {
    pub fn message(&self) -> &str {
        match self {
            Self::Failed(message) | Self::StillComputing(message) => message,
        }
    }
}

impl std::fmt::Display for StorageReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

/// Classify one storage-read error message into the
/// verdict (wave 123 batch B): a lock-wait or writer
/// flush deadline expiring behind a wedged holder is
/// still-computing (retryable), exactly as the caller
/// timeout ahead of it answers; every other message
/// is a real storage failure. The producers state
/// the deadline in the same words across the sync
/// store, the async backend `*_by` scans, and the
/// flush paths (the wave-122 provider-list shape).
/// Before this, a fetch landing its own deadline
/// error inside the flight armed the error backoff
/// with a terminal Failed verdict, so polls inside
/// the backoff answered 500 `persistence_failed`
/// for the wedged store the in-flight polls had
/// just answered retryable 503 for. Wave 125 batch
/// B: the caller-bound producers (the async backend
/// CRUD bound and the admin store-call bound) state
/// the same wedge as "timed out after … behind a
/// wedged storage lock or saturated blocking pool",
/// which matched neither arm - a saturated pool
/// answered terminal wherever this classifier (or
/// the admin persistence envelope) judged it. Wave
/// 126 batch B: the wedged-writer enqueue drop,
/// reported exactly once by the first flush after
/// it as the pending dropped-row error, states the
/// wedge as "timed out after … behind a wedged
/// writer" - the flush-timeout shape already judged
/// retryable - and matched no arm, so the same
/// wedged writer answered terminal 500 once it
/// recovered enough to report the drop (and the
/// flight backoff it armed kept answering 500),
/// while the retry the 503 invites is the next
/// poll, whose flush succeeds. A dead writer
/// ("usage writer stopped") and a real insert
/// failure stay terminal. Wave 138 batch B:
/// SQLite's own lock verdict matched no arm - a
/// lock held outside the process (a second
/// instance, an operator sqlite3 session, a backup
/// holding BEGIN EXCLUSIVE) surfaces only after
/// the busy timeout as rusqlite's "database is
/// locked" / "database table is locked" under the
/// query/backend prefixes, and answered terminal
/// 500 for the same wedged lock the internal
/// deadline shapes answer retryable 503 for (the
/// flight backoff it armed kept answering 500
/// after the holder released). A malformed image
/// and a missing table stay terminal.
pub(crate) fn storage_read_error_from_message(message: String) -> StorageReadError {
    if message.contains("timed out waiting for the storage lock")
        || message.contains("behind a wedged storage lock")
        || message.contains("behind a wedged writer")
        || message.contains("flush timed out")
        || message.contains("database is locked")
        || message.contains("database table is locked")
    {
        StorageReadError::StillComputing(message)
    } else {
        StorageReadError::Failed(message)
    }
}

/// TTL cache with true single-flight and a bounded
/// waiter (wave 90 incident batch D), shared by the
/// aggregates/costs/totals/daily reads. One claimer
/// fetches; concurrent callers wait on the flight for at
/// most [`STORAGE_WAITER_BOUND`] and then degrade — and
/// the claimer itself caps at the same bound when a
/// stale snapshot stands (wave 99 batch B), so no poll
/// in the herd waits longer than its twins for a scan
/// it can degrade from — stale
/// snapshot when one stands under the same key, else a
/// named in-flight error — never an unbounded queue and
/// never a serial re-fetch. A completed flight wakes
/// every waiter to the same verdict: fresh snapshot,
/// stale inside its age cap on error, or the shared failure
/// under [`STORAGE_ERROR_BACKOFF`] when no snapshot
/// stands. `K` keys the snapshot/error (`()` for
/// aggregates/costs/totals, `(days, today)` for the daily
/// series): a key change is a miss and neither stale nor
/// backoff answers for the new key. The state lock is
/// never held across the fetch.
///
/// Flight-owns-work (wave 91 batch B): the fetch runs in
/// a detached supervisor task owned by the flight, not
/// by the claimer. A claimer timeout (or a dropped
/// claimer future) answers that caller — stale when one
/// stands, else the timeout error — but does not clear
/// the flight: the underlying `spawn_blocking` scan
/// cannot be cancelled, and clearing the flight let the
/// next caller pile an obsolete duplicate scan behind
/// the connection mutex. No second fetch starts until
/// the owned work actually completes; its completion
/// stores the snapshot / keeps stale at its stamp / arms the
/// error backoff and wakes waiters. The trade, stated
/// plainly: a fetch that never completes holds the
/// flight forever, and callers keep degrading to stale
/// (or the in-flight error) at the waiter bound instead
/// of retrying — one wedged scan, never a pile of them.
/// `invalidate` bumps the epoch: a flight claimed before
/// the bump still completes and answers its claimer, but
/// does not store over the invalidation, and waiters
/// re-claim after it lands.
struct FlightCache<T, K> {
    shared: Arc<FlightShared<T, K>>,
    /// Supervisor cap on the flight-owned fetch (see
    /// [`STORAGE_FLIGHT_CAP`]); a field so tests can
    /// shrink it without waiting out the production cap.
    flight_cap: Duration,
    /// Age cap on the stale answer (wave 160 batch B):
    /// a failed refresh used to re-stamp the snapshot,
    /// resetting its age every TTL, so evidence from
    /// arbitrarily long ago served as current while
    /// storage stayed wedged. The stamp is the landed
    /// (or seed-saved) time and never moves on error;
    /// past this age the snapshot stops answering and
    /// the storage verdict surfaces. Per cache: the
    /// aggregates/proven caps match their seed age caps,
    /// costs/totals/daily are dashboard figures.
    max_stale_age: Duration,
}

struct FlightShared<T, K> {
    inner: Mutex<FlightInner<T, K>>,
    done: tokio::sync::Notify,
}

struct FlightInner<T, K> {
    /// Standing snapshot: landed-at, key, value, and
    /// whether it is a persisted seed (wave 97 batch B)
    /// rather than a landed fetch. A seed serves stale
    /// immediately (never as fresh, whatever its
    /// timestamp) while the refresh flight runs, and is
    /// never re-persisted as fresh evidence.
    snapshot: Option<(Instant, K, T, bool)>,
    /// Armed error verdict: landed-at, key, verdict, and
    /// how long it answers before a re-claim (the TTL
    /// when a stale snapshot stands, so a wedged store
    /// is retried at most once per TTL as the re-stamp
    /// used to ensure; [`STORAGE_ERROR_BACKOFF`] cold).
    error: Option<(Instant, K, StorageReadError, Duration)>,
    /// The flight that currently owns the fetch work, by
    /// id; cleared only by that flight's completion (or
    /// its supervisor dying), never by a caller timeout.
    flight: Option<u64>,
    /// Cap-abandoned scans still running (wave 103
    /// batch B; see [`MAX_ABANDONED_FLIGHT_SCANS`]).
    abandoned: usize,
    next_flight: u64,
    /// Bumped by `invalidate`: a flight claimed before
    /// the bump does not store its result over it.
    epoch: u64,
}

impl<T, K> Clone for FlightCache<T, K> {
    fn clone(&self) -> Self {
        Self {
            shared: self.shared.clone(),
            flight_cap: self.flight_cap,
            max_stale_age: self.max_stale_age,
        }
    }
}

impl<T, K> FlightCache<T, K> {
    fn new() -> Self {
        Self {
            shared: Arc::new(FlightShared {
                inner: Mutex::new(FlightInner {
                    snapshot: None,
                    error: None,
                    flight: None,
                    abandoned: 0,
                    next_flight: 0,
                    epoch: 0,
                }),
                done: tokio::sync::Notify::new(),
            }),
            flight_cap: STORAGE_FLIGHT_CAP,
            max_stale_age: Duration::from_secs(3600),
        }
    }

    fn with_max_stale_age(max_stale_age: Duration) -> Self {
        Self {
            max_stale_age,
            ..Self::new()
        }
    }

    fn invalidate(&self) {
        let mut inner = self.shared.inner.lock();
        inner.snapshot = None;
        inner.error = None;
        inner.epoch = inner.epoch.wrapping_add(1);
    }

    /// Whether a flight currently owns a fetch. Eviction
    /// must never drop a cache in this state (wave 92
    /// batch B): the flight's waiters hold clones, but a
    /// later caller for the same key would mint a fresh
    /// cache and start a duplicate scan, breaking the
    /// single-flight the cache exists for.
    fn has_active_flight(&self) -> bool {
        let inner = self.shared.inner.lock();
        // An abandoned scan still owns work a duplicate
        // would pile behind (wave 103 batch B).
        inner.flight.is_some() || inner.abandoned > 0
    }

    /// Standing-snapshot state for phase logging (wave
    /// 93 batch B): `fresh` inside the TTL, `stale` past
    /// it (served immediately under
    /// stale-while-revalidate), `cold` with no snapshot
    /// (the caller waits the cold bound). Keyless caches
    /// only; keyed callers do not log this.
    fn state_label(&self, ttl: Duration) -> &'static str {
        match &self.shared.inner.lock().snapshot {
            Some((at, _, _, seeded)) if !seeded && at.elapsed() < ttl => "fresh",
            Some(_) => "stale",
            None => "cold",
        }
    }

    /// Seed a persisted snapshot as standing stale
    /// evidence (wave 97 batch B): the first poll after
    /// a restart serves it immediately under
    /// stale-while-revalidate while the refresh flight
    /// scans, instead of paying the cold bound or
    /// flipping to `evidence_unavailable`. Only seeds an
    /// empty cache; a landed fetch always wins.
    fn seed_stale(&self, key: K, value: T, age: Duration) {
        let mut inner = self.shared.inner.lock();
        if inner.snapshot.is_none() {
            // Stamp the seed at its saved time (wave 160
            // batch B), so the stale age cap measures
            // from when the evidence was true, not from
            // this restart.
            let at = Instant::now().checked_sub(age).unwrap_or_else(Instant::now);
            inner.snapshot = Some((at, key, value, true));
        }
    }

    /// Whether the standing snapshot is a persisted
    /// seed that no landed fetch has replaced yet.
    fn snapshot_seeded(&self) -> bool {
        matches!(&self.shared.inner.lock().snapshot, Some((_, _, _, true)))
    }
}

impl<T, K> FlightCache<T, K>
where
    T: Clone + Send + 'static,
    K: Clone + PartialEq + Send + 'static,
{
    async fn get_or_fetch<Fut>(
        &self,
        key: K,
        ttl: Duration,
        timeout: Duration,
        timeout_error: String,
        stale_while_revalidate: bool,
        fetch: impl FnOnce() -> Fut + Send + 'static,
    ) -> Result<T, StorageReadError>
    where
        Fut: std::future::Future<Output = Result<T, StorageReadError>> + Send + 'static,
    {
        // Waiters share the flight result when it lands
        // inside the bound. Wave 93 batch B: the waiter
        // bound never exceeds the caller's own bound —
        // the shared cold-evidence bound is a total for
        // claimer and herd alike, not claimer plus slack.
        let waiter_bound = STORAGE_WAITER_BOUND.min(timeout);
        let waiter_deadline = Instant::now() + waiter_bound;
        let mut fetch = Some(fetch);
        let mut waited = false;
        let (stale, epoch, flight_id) = loop {
            let notified = self.shared.done.notified();
            tokio::pin!(notified);
            {
                let mut inner = self.shared.inner.lock();
                if let Some((at, snapshot_key, value, seeded)) = &inner.snapshot {
                    if *snapshot_key == key && !seeded && at.elapsed() < ttl {
                        return Ok(value.clone());
                    }
                }
                // Stale-while-revalidate (aggregates, wave
                // 91 live note): a snapshot under this key,
                // however old, answers immediately; the
                // flight below (or one already running)
                // refreshes it off the caller's path. Only
                // a cold cache waits the bound.
                let stale_snapshot = match &inner.snapshot {
                    Some((at, snapshot_key, value, _))
                        if *snapshot_key == key && at.elapsed() <= self.max_stale_age =>
                    {
                        Some(value.clone())
                    }
                    _ => None,
                };
                if let Some((at, error_key, error, backoff)) = &inner.error {
                    if *error_key == key && at.elapsed() < *backoff {
                        // Stale inside its age cap answers
                        // through the backoff on every
                        // surface (the re-stamp used to
                        // serve it as fresh for one TTL);
                        // past the cap the verdict stands.
                        if let Some(stale) = stale_snapshot {
                            return Ok(stale);
                        }
                        return Err(error.clone());
                    }
                }
                if waited && Instant::now() >= waiter_deadline {
                    // Bounded waiter: degrade rather than
                    // queue (or claim a fresh flight past
                    // the bound). Stale stands when one
                    // exists under this key — a waiter
                    // never 500s over a usable snapshot.
                    if let Some((at, snapshot_key, value, _)) = &inner.snapshot {
                        if *snapshot_key == key && at.elapsed() <= self.max_stale_age {
                            return Ok(value.clone());
                        }
                    }
                    return Err(StorageReadError::StillComputing(format!(
                        "storage read still in flight after {waiter_bound:?}; \
                         serving degraded"
                    )));
                }
                // Claim only below the abandoned-pile
                // bound (wave 103 batch B): at the bound
                // this caller waits/degrades exactly as
                // behind a live flight, and the watcher
                // wakeup re-evaluates it.
                if inner.flight.is_none() && inner.abandoned < MAX_ABANDONED_FLIGHT_SCANS {
                    inner.next_flight = inner.next_flight.wrapping_add(1);
                    let flight_id = inner.next_flight;
                    inner.flight = Some(flight_id);
                    let stale = match &inner.snapshot {
                        Some((at, snapshot_key, value, _))
                            if *snapshot_key == key && at.elapsed() <= self.max_stale_age =>
                        {
                            Some(value.clone())
                        }
                        _ => None,
                    };
                    break (stale, inner.epoch, flight_id);
                }
                if stale_while_revalidate {
                    if let Some(stale) = stale_snapshot {
                        return Ok(stale);
                    }
                }
                // Register the wakeup while the lock is
                // held: the flight must take it to clear,
                // so completion cannot slip between the
                // check and the registration.
                notified.as_mut().enable();
            }
            waited = true;
            let remaining = waiter_deadline.saturating_duration_since(Instant::now());
            let _ = tokio::time::timeout(remaining, notified).await;
        };
        // Claimer: hand the fetch to the flight's detached
        // supervisor and wait for its verdict only up to
        // the caller's bound. Timing out (or dropping this
        // future) leaves the flight owning the work.
        let fetch = fetch.take().expect("claimer holds the fetch");
        let (result_tx, result_rx) = tokio::sync::oneshot::channel();
        let shared = self.shared.clone();
        let supervisor_stale = stale.clone();
        let flight_cap = self.flight_cap;
        tokio::spawn(async move {
            let mut guard = FlightGuard {
                shared: shared.clone(),
                flight_id,
                armed: true,
            };
            // The fetch itself spawns too, so a panicking
            // fetch is a named flight error (backoff armed)
            // instead of a supervisor death that only the
            // guard would clean up. Wave 102 batch B: the
            // supervisor also caps the fetch itself
            // ([`STORAGE_FLIGHT_CAP`]) - caller bounds
            // never bounded the scan, so one hung fetch
            // held the flight (and every later poll's
            // degrade) forever. Past the cap the scan is
            // abandoned as a flight error; its blocking
            // thread may still run detached, but flight
            // ownership ends and the backoff/stale
            // discipline below decides the next claim.
            let mut handle = tokio::spawn(fetch());
            let fetched = tokio::time::timeout(flight_cap, &mut handle).await;
            let result = match fetched {
                Ok(Ok(result)) => result,
                Ok(Err(e)) => Err(StorageReadError::Failed(format!(
                    "storage read task failed: {e}"
                ))),
                Err(_) => {
                    // Count the abandoned scan before
                    // publishing the flight error, so no
                    // re-claim slips past the pile bound
                    // (wave 103 batch B). The watcher
                    // owns the handle until the scan
                    // actually completes, then counts it
                    // down and wakes waiters.
                    shared.inner.lock().abandoned += 1;
                    let watcher_shared = shared.clone();
                    tokio::spawn(async move {
                        let _ = handle.await;
                        let mut inner = watcher_shared.inner.lock();
                        inner.abandoned = inner.abandoned.saturating_sub(1);
                        drop(inner);
                        watcher_shared.done.notify_waiters();
                    });
                    // Cap abandonment is still-computing
                    // (wave 123 batch B): the claimer
                    // still waiting when the cap lands
                    // it, and polls inside the backoff
                    // it arms, answer the same retryable
                    // verdict as the poll that timed
                    // out ahead of the landing, not a
                    // terminal persistence failure.
                    Err(StorageReadError::StillComputing(format!(
                        "storage read flight exceeded {flight_cap:?}; abandoning wedged scan"
                    )))
                }
            };
            let served = {
                let mut inner = shared.inner.lock();
                if inner.flight == Some(flight_id) {
                    inner.flight = None;
                }
                if inner.epoch == epoch {
                    match &result {
                        Ok(value) => {
                            inner.snapshot =
                                Some((Instant::now(), key.clone(), value.clone(), false));
                            inner.error = None;
                        }
                        Err(e) => {
                            // Stale stands at its landed
                            // stamp (wave 160 batch B: the
                            // re-stamp reset its age every
                            // TTL, serving ancient evidence
                            // as current while storage stayed
                            // wedged). The error backoff arms
                            // beside it for one TTL — the
                            // retry cadence the re-stamp used
                            // to give, seeded snapshots
                            // included (wave 100 batch B) —
                            // and stale answers through it
                            // inside its age cap. Cold, the
                            // shared backoff stands (wave 90
                            // batch D).
                            if supervisor_stale.is_some() {
                                tracing::warn!(
                                    "bounded storage read failed, serving stale snapshot: {e}"
                                );
                            }
                            let backoff = if supervisor_stale.is_some() {
                                ttl
                            } else {
                                STORAGE_ERROR_BACKOFF
                            };
                            inner.error = Some((Instant::now(), key.clone(), e.clone(), backoff));
                        }
                    }
                }
                match (result, supervisor_stale) {
                    (Ok(value), _) => Ok(value),
                    (Err(_), Some(stale)) => Ok(stale),
                    (Err(e), None) => Err(e),
                }
            };
            guard.armed = false;
            shared.done.notify_waiters();
            // The claimer may have timed out or dropped;
            // its answer was already stale/timeout and the
            // stored verdict above is what later callers see.
            let _ = result_tx.send(served);
        });
        // Stale-while-revalidate claimer: the flight owns
        // the refresh now; answer stale without waiting
        // the bound (assignment under load, wave 91).
        if stale_while_revalidate {
            if let Some(stale) = stale {
                return Ok(stale);
            }
        }
        // Claimer bound (wave 99 batch B): with a stale
        // snapshot standing, the claimer caps at the
        // waiter bound like every waiter behind it -
        // the arbitrary first poll past the TTL used to
        // wait its full caller bound (10s for
        // costs/totals/daily) for a scan its twins
        // degraded from in 2s, hanging that dashboard
        // load while a usable snapshot stood. The flight
        // keeps owning the scan and lands fresh for the
        // next poll. Cold (no stale) keeps the caller
        // bound: no honest degrade exists.
        let claimer_bound = if stale.is_some() {
            timeout.min(waiter_bound)
        } else {
            timeout
        };
        match tokio::time::timeout(claimer_bound, result_rx).await {
            Ok(Ok(served)) => served,
            // Supervisor died without a verdict (runtime
            // shutdown): stale if it stands, else named.
            Ok(Err(_)) => match stale {
                Some(stale) => Ok(stale),
                None => Err(StorageReadError::Failed(
                    "storage read flight ended without a verdict".to_string(),
                )),
            },
            // Caller bound: the flight keeps owning the
            // work; this caller degrades now.
            Err(_) => match stale {
                Some(stale) => Ok(stale),
                None => Err(StorageReadError::StillComputing(timeout_error)),
            },
        }
    }
}

/// Clears a [`FlightCache`] flight if its supervisor task
/// dies before completing (runtime shutdown), waking
/// waiters so one can claim inside its bound instead of
/// wedging on a flight nobody owns. A claimer timeout or
/// drop never touches this guard: the supervisor owns it.
struct FlightGuard<T, K> {
    shared: Arc<FlightShared<T, K>>,
    flight_id: u64,
    armed: bool,
}

impl<T, K> Drop for FlightGuard<T, K> {
    fn drop(&mut self) {
        if self.armed {
            let mut inner = self.shared.inner.lock();
            if inner.flight == Some(self.flight_id) {
                inner.flight = None;
            }
            drop(inner);
            self.shared.done.notify_waiters();
        }
    }
}

/// How long the last assignment payload serves without
/// recomputing (wave 94 batch B): sequential polls used
/// to each re-run the whole snapshot/ranking computation
/// (only concurrent polls shared the flight), so a tight
/// poll loop multiplied the CPU it was polling about.
/// 400ms stated staleness, single-flight preserved, and
/// a readiness-generation change (health outcome,
/// key-pool cooldown, aggregates invalidation, config
/// swap) invalidates inside the TTL so a cooldown
/// recorded after the payload landed never reads
/// `ready` from cache. A catalog/discovery landing
/// that changes routing identity and every admin
/// publish bump the state generation too (wave 95
/// batch B), so they invalidate inside the TTL as
/// well; only changes with no generation signal at
/// all are bounded by the stated staleness.
pub(crate) const ASSIGNMENT_PAYLOAD_TTL: Duration = Duration::from_millis(400);

/// How long an admin payload-flight waiter waits for
/// the in-flight computation before answering the
/// last landed payload stale (wave 96 batch B): the
/// same 2s as the cold-evidence bound, so a slow
/// compute under host load (live 2026-12-24 03:02
/// Tehran: assignment 17.989s, models 11.418s) cannot
/// hold every poll for its whole run while a usable
/// payload stands. The stale payload's own
/// timestamps state its age; the flight lands for
/// the next poll. With no landed payload (cold
/// start) there is no honest stale answer, so the
/// waiter waits for the flight, whose segments are
/// individually bounded.
pub(crate) const PAYLOAD_FLIGHT_WAIT_BOUND: Duration = COLD_EVIDENCE_BOUND;

/// Assignment/models waiter bound (wave 115 batch B,
/// live 2026-12-26 06:15 Tehran: keepalive assignment
/// 000 at its 5s timeout under load ~17, payload
/// computes 2.5-11s): the 2s bound above still let
/// every sequential poll pay 2s of scheduling-delayed
/// waiting under saturation — and, with the landed
/// payload discarded whenever the generation moved
/// mid-compute (see the supervisor landing below),
/// usually there was no stale payload at all and the
/// poll paid the whole compute. A healthy compute
/// lands in tens of milliseconds (fresh evidence,
/// warm credential verdicts, one sync segment), so
/// 500ms still answers fresh in normal operation;
/// past it the pre-serialized stale payload answers
/// and the flight lands for the next poll. Admin
/// surfaces keep the 2s bound above.
pub(crate) const ASSIGNMENT_FLIGHT_WAIT_BOUND: Duration = Duration::from_millis(500);

/// Cold assignment/models poll bound (wave 119 batch
/// B, live 2026-12-26 16:30 Tehran: keepalive
/// assignment 000 at its 5s timeout after a watchdog
/// recovery restart, payload computes 2.7-3.5s under
/// load ~9.8): the stale answer bounds a warm poll at
/// [`ASSIGNMENT_FLIGHT_WAIT_BOUND`], but a cold poll
/// — no landed payload yet, exactly the window after
/// every restart — waited for the flight unbounded
/// short of the 60s compute cap, so under saturation
/// it hung past the client's own timeout and read as
/// a dead router (000) instead of an honest retryable
/// answer, and the watchdog counted the recovery
/// window as sustained unresponsiveness. A healthy
/// cold compute lands inside the 2s cold-evidence
/// bound plus its sync segment; past this bound the
/// handler answers retryable 503 + Retry-After while
/// the flight keeps owning the compute and lands it
/// for the next poll (flight-owns-work: dropping the
/// handler future cancels nothing). Warm polls never
/// reach it — the stale answer fires at 500ms.
///
/// Value judged wave 147 batch B (owner queue item 2,
/// cold-cap decision) against the measured shapes and
/// kept at 4s as engineering, not policy: a healthy
/// compute lands in tens of milliseconds, a healthy
/// cold compute inside the 2s cold-evidence bound plus
/// its sync segment, and the live saturated cold
/// computes measured 2.7-3.5s under load ~9.8 against
/// a 5s client keepalive timeout. A 2s cap would
/// answer retryable 503 to those legitimate cold
/// computes and force a second poll for a payload
/// about to land; a 10s cap would hang past the 5s
/// client timeout and read as a dead router (000),
/// the exact failure wave 119 closed, with the
/// watchdog counting the recovery window as sustained
/// unresponsiveness. 4s answers after the measured
/// cold computes and before the client gives up, on
/// every cold surface alike (assignment, models,
/// admin payloads, metrics, storage-flight polls), all
/// retryable 503 + `Retry-After: 1`, never a terminal
/// 500, with the stale payload answering warm polls at
/// 500ms. Pinned by
/// `cold_wait_bound_value_pinned_wave147`.
pub(crate) const PAYLOAD_COLD_WAIT_BOUND: Duration = Duration::from_secs(4);

/// Cap on one flight-owned payload compute itself (wave
/// 105 batch B): the waiter bound only bounds who waits,
/// never the compute, so a compute that hangs outright
/// (its dedicated thread parked on a wedged lock, a
/// segment awaiting a task queued behind a saturated
/// blocking pool) held its flight forever — cold polls
/// waited unbounded (no stale payload to answer), and
/// warm polls answered the same stale payload at the
/// wait bound forever, even after the cause healed,
/// because no later poll could ever re-claim. The
/// storage flights got this cap in wave 102 batch B
/// ([`STORAGE_FLIGHT_CAP`]); the payload flights were
/// the remaining uncapped flight. Past the cap the
/// supervisor abandons the compute exactly like a
/// panic (shared verdict, flight cleared, one re-claim)
/// and counts it against the abandoned-pile bound, so
/// wedged computes cannot pile one dedicated thread per
/// cap window either. Generous beside every segment
/// bound inside a compute (evidence 2s, credential
/// deadline 2s, provider-list permit+list 10s+10s), so
/// a merely slow compute under host load still lands.
const PAYLOAD_FLIGHT_CAP: Duration = STORAGE_FLIGHT_CAP;
/// Bound on cap-abandoned payload computes still
/// running per flight (wave 105 batch B, mirroring
/// [`MAX_ABANDONED_FLIGHT_SCANS`]): one recovery
/// re-claim beside the first abandoned compute stays;
/// at this bound no new claim starts until an abandoned
/// compute actually completes.
const MAX_ABANDONED_PAYLOAD_COMPUTES: usize = 2;
/// Age cap on the bounded stale answer (wave 160 batch
/// B): the landed payload answered stale past the wait
/// bound whatever its age, so a wedged/panicking compute
/// served an assignment/models/admin payload from
/// arbitrarily long ago forever. Two flight caps: one
/// wedged compute abandoned at the cap plus one
/// re-claim beside it; past that the poll is cold and
/// the caller's cold bound answers retryable 503.
const PAYLOAD_STALE_MAX_AGE: Duration = Duration::from_secs(120);

/// Single-flight payload computation (assignment wave
/// 93 batch B, TTL wave 94 batch B; models listing and
/// flight-owns-work wave 96 batch B). Assignment and
/// models polls arrive in herds (orchestrator +
/// dashboard + keepalive), and each one used to re-run
/// the whole synchronous segment — credential verdicts,
/// per-member health evidence, augment screening,
/// snapshot-all ranking / listing build — multiplying
/// CPU exactly when the box was already loaded.
/// Concurrent polls share one computation; the landed
/// payload then serves sequential polls for the TTL
/// unless a readiness generation moved since it was
/// claimed.
///
/// Flight-owns-work (wave 96 batch B, like
/// [`FlightCache`]): the computation runs in a detached
/// supervisor task owned by the flight, not by the
/// claimer. A claimer disconnect (client timeout under
/// load) used to clear the flight and the next poll
/// re-claimed and recomputed the whole payload. Now a
/// dropped claimer changes nothing; waiters share the
/// one computation, bounded by
/// [`PAYLOAD_FLIGHT_WAIT_BOUND`] when a landed payload
/// stands to answer stale. A computation that panics
/// clears the flight and one waiter re-claims; the
/// last payload is untouched.
/// Readiness generations a payload was claimed under:
/// (health, key-pool, state, over-budget) — wave 94
/// batch B TTL invalidation token, budget leg wave 95
/// batch B (crossing the daily cap re-ranks to
/// free-only picks, so a payload claimed under the cap
/// must not answer past it).
type AssignmentGeneration = (u64, u64, u64, bool);

/// One landed assignment payload with its wire body
/// pre-serialized (wave 97 batch B): every poll used to
/// deep-clone the payload `Value` and re-serialize it on
/// a tokio worker, so a poll herd under CPU saturation
/// multiplied exactly the CPU it was polling about
/// (live 2026-12-24 05:25 Tehran assignment timeout
/// under load ~10). The body serializes once, on the
/// compute's dedicated thread; a poll answers a
/// refcounted `Bytes` clone.
#[derive(Debug)]
pub(crate) struct AssignmentPayload {
    pub value: serde_json::Value,
    pub body: axum::body::Bytes,
}

impl AssignmentPayload {
    pub(crate) fn new(value: serde_json::Value) -> Self {
        let body = serde_json::to_vec(&value).unwrap_or_else(|_| b"{}".to_vec());
        Self {
            value,
            body: axum::body::Bytes::from(body),
        }
    }
}

/// The advertised fields a `/v1/models` filter judges,
/// snapshotted beside each landed entry (wave 98
/// batch B): a filtered poll selects from the shared
/// unfiltered build by these keys instead of re-running
/// the whole build per distinct filter value, which
/// bypassed the single-flight entirely. Captured from
/// the final advertised `ModelInfo` (persisted rates,
/// combo aggregation, alias targets folded in), so the
/// selection judges exactly what the build advertised.
#[derive(Debug, Clone, Default)]
pub(crate) struct ModelFilterKey {
    pub capabilities: Vec<vibe_router_core::Capability>,
    pub context_length: Option<u32>,
    pub price_micros: Option<vibe_router_core::PriceMicros>,
    pub unit_price_nonzero: bool,
    pub free: Option<bool>,
    pub supports_tools: Option<bool>,
    pub supports_vision: Option<bool>,
}

/// One landed unfiltered models listing with its wire
/// body pre-serialized (wave 97 batch B, same herd
/// reasoning as [`AssignmentPayload`]: the listing is
/// tens of KiB and every poll deep-cloned the entry
/// vector and re-serialized it on a worker). `entries`
/// stays for retrieve/pagination, which read without
/// cloning the whole list. `filter_keys` aligns with
/// `entries` (wave 98 batch B, see [`ModelFilterKey`]).
#[derive(Debug)]
pub(crate) struct ModelsListing {
    // Entries and keys are individually reference-counted
    // (wave 157 batch B) so a filtered selection shares
    // the landed build's entries instead of deep-cloning
    // every match on a tokio worker per poll.
    pub entries: Arc<Vec<Arc<serde_json::Value>>>,
    pub filter_keys: Arc<Vec<Arc<ModelFilterKey>>>,
    pub body: axum::body::Bytes,
}

impl ModelsListing {
    #[cfg(test)]
    pub(crate) fn new(entries: Vec<serde_json::Value>) -> Self {
        let keys = vec![ModelFilterKey::default(); entries.len()];
        Self::with_filter_keys(entries, keys)
    }

    pub(crate) fn with_filter_keys(
        entries: Vec<serde_json::Value>,
        filter_keys: Vec<ModelFilterKey>,
    ) -> Self {
        debug_assert_eq!(entries.len(), filter_keys.len());
        let body = serde_json::to_vec(&serde_json::json!({
            "object": "list",
            "data": entries,
        }))
        .unwrap_or_else(|_| b"{\"object\":\"list\",\"data\":[]}".to_vec());
        Self {
            entries: Arc::new(entries.into_iter().map(Arc::new).collect()),
            filter_keys: Arc::new(filter_keys.into_iter().map(Arc::new).collect()),
            body: axum::body::Bytes::from(body),
        }
    }

    /// A filtered view of a landed listing (wave 98
    /// batch B): matching entries shared by reference
    /// count (wave 157 batch B; the selection used to
    /// deep-clone every match on the async worker),
    /// no wire body serialized — the filtered handler
    /// answers from `entries` (pagination windows
    /// them), so a body here would be pure waste on
    /// the async worker.
    pub(crate) fn filtered(
        entries: Vec<Arc<serde_json::Value>>,
        filter_keys: Vec<Arc<ModelFilterKey>>,
    ) -> Self {
        debug_assert_eq!(entries.len(), filter_keys.len());
        Self {
            entries: Arc::new(entries),
            filter_keys: Arc::new(filter_keys),
            body: axum::body::Bytes::new(),
        }
    }
}

impl std::ops::Deref for AssignmentPayload {
    type Target = serde_json::Value;
    fn deref(&self) -> &Self::Target {
        &self.value
    }
}

impl std::ops::Deref for ModelsListing {
    type Target = [Arc<serde_json::Value>];
    fn deref(&self) -> &Self::Target {
        &self.entries
    }
}

/// The assignment payload flight. The error arm is
/// the dedicated-thread build verdict (wave 129
/// batch B): a spawn failure under load is the
/// retryable transient the models listing (wave 127)
/// and admin surfaces (wave 128) already answer,
/// while a panicking segment keeps the terminal
/// build verdict - the compute used to `expect` the
/// thread result, conflating both into a flight
/// panic and a cold 500 `internal_error`.
type AssignmentFlight = PayloadFlight<Result<Arc<AssignmentPayload>, AdminPayloadError>>;
/// The unfiltered models-listing flight (wave 96
/// batch B): the listing build (augment screening,
/// combo/alias aggregation, JSON assembly) used to
/// re-run per poll on a tokio worker with no
/// single-flight at all. The error arm is the rates
/// persistence failure message, cached and
/// stale-served under the same discipline as a
/// listing (it is an in-memory snapshot read; a real
/// failure re-surfaces on the next compute).
type ModelsFlight = PayloadFlight<Result<Arc<ModelsListing>, String>>;

/// One landed admin payload with its wire body
/// pre-serialized (wave 99 batch B, admin herd
/// residual): the dashboard payloads carry live
/// counters and cooling countdowns, so they get no
/// TTL - sequential polls rebuild - but concurrent
/// polls share one build through a payload flight
/// instead of each spawning a dedicated thread (or
/// queueing a blocking-pool storage list) and
/// re-serializing tens of KiB on a worker. Only the
/// body is retained: no admin consumer reads the
/// `Value` back, so keeping it beside the body (as
/// [`AssignmentPayload`] does) would double the
/// retained bytes per surface for nothing. The last
/// landed payload still answers stale past the
/// flight wait bound, like assignment/models.
#[derive(Debug)]
pub(crate) struct SerializedPayload {
    pub body: axum::body::Bytes,
}

impl SerializedPayload {
    pub(crate) fn new(value: serde_json::Value) -> Self {
        let body = serde_json::to_vec(&value).unwrap_or_else(|_| b"{}".to_vec());
        Self {
            body: axum::body::Bytes::from(body),
        }
    }

    /// Wrap an already-rendered non-JSON body (the
    /// Prometheus exposition) for the same flight.
    pub(crate) fn from_body(body: axum::body::Bytes) -> Self {
        Self { body }
    }
}

/// Why an admin payload build failed, in the shapes
/// the handlers answer: a storage read failure (the
/// persistence envelope), a build failure (the admin
/// internal-error envelope), a transient build failure
/// (wave 128 batch B: the dedicated build thread could
/// not spawn under load — retryable 503 + Retry-After,
/// exactly as the models listing answers the same
/// spawn failure since wave 127, never a terminal
/// internal error), or a cold poll past the cold bound
/// (wave 120 batch B: the retryable 503 + Retry-After
/// assignment/models already answer, while the flight
/// keeps owning the build). The flight carries the
/// distinction so sharing a build never changes a
/// surface's error shape.
#[derive(Debug, Clone)]
pub(crate) enum AdminPayloadError {
    Persistence(String),
    Build(String),
    Transient(String),
    ColdComputing,
}

impl AdminPayloadError {
    /// Classify one dedicated-thread build failure for
    /// `surface`: a spawn failure is transient thread
    /// exhaustion (retryable), a panicking segment is
    /// the terminal build failure. The detail stays in
    /// the caller's log line either way; the wire
    /// message names only the surface.
    pub(crate) fn build_failed(surface: &str, detail: &str) -> Self {
        if detail.contains("thread spawn failed") {
            Self::Transient(format!(
                "{surface} build could not start under load; retry shortly"
            ))
        } else {
            Self::Build(format!("{surface} build failed"))
        }
    }
}

/// The admin surfaces whose payload builds
/// single-flight (wave 99 batch B): the 5s dashboard
/// polls (status, health) plus the page-load lists
/// (free-tiers, providers, combos, rates, connect)
/// and the metrics scrape, each of which rebuilt the
/// whole registry/health payload per request. One
/// flight per surface; surfaces never answer from
/// each other's payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AdminSurface {
    Status,
    Health,
    FreeTiers,
    Providers,
    Combos,
    Rates,
    Connect,
    Metrics,
}

impl AdminSurface {
    const COUNT: usize = 8;

    fn index(self) -> usize {
        self as usize
    }
}

/// One admin surface's payload flight: concurrent-only
/// sharing (zero TTL, see [`SerializedPayload`]).
type AdminFlight = PayloadFlight<Result<Arc<SerializedPayload>, AdminPayloadError>>;

/// Whether a landed payload may answer stale past
/// the flight wait bound (wave 100 batch B): a landed
/// error is not a payload, and answering it hid a
/// slow successful rebuild behind the old failure.
trait StaleUsable {
    fn stale_usable(&self) -> bool;
}
impl<T> StaleUsable for Arc<T> {
    fn stale_usable(&self) -> bool {
        true
    }
}
impl<T, E> StaleUsable for Result<T, E> {
    fn stale_usable(&self) -> bool {
        self.is_ok()
    }
}

struct PayloadFlight<T> {
    shared: Arc<PayloadFlightShared<T>>,
    ttl: Duration,
    wait_bound: Duration,
    /// Supervisor cap on the flight-owned compute (wave
    /// 105 batch B; see [`PAYLOAD_FLIGHT_CAP`]); a field
    /// so tests can shrink it without waiting out the
    /// production cap.
    flight_cap: Duration,
}

struct PayloadFlightShared<T> {
    inner: Mutex<PayloadFlightInner<T>>,
    /// Wakes cold callers blocked at the abandoned-pile
    /// bound when an abandoned compute actually
    /// completes (wave 105 batch B), and waiters
    /// parked on a landed flight's slot clearing
    /// (wave 114 batch B).
    abandoned_done: tokio::sync::Notify,
}

struct PayloadFlightInner<T> {
    /// In-flight computation: id, the generation it was
    /// claimed under (wave 95 batch B — a waiter under a
    /// newer generation must not accept its payload),
    /// and the landing channel.
    flight: Option<(
        u64,
        AssignmentGeneration,
        tokio::sync::watch::Receiver<Option<T>>,
    )>,
    next_id: u64,
    /// Last landed payload, when it landed, the
    /// generation it was claimed under, and whether
    /// that generation still stood at landing (wave 94
    /// batch B TTL serving; wave 96 batch B bounded
    /// stale answer past the wait bound; wave 115
    /// batch B always retains for the stale answer,
    /// but a generation that moved mid-compute never
    /// serves fresh again, even if the token flips
    /// back to the claimed value, wave 95 batch B).
    last: Option<(Instant, AssignmentGeneration, bool, T)>,
    /// Recent consecutive compute panics (wave 100
    /// batch B): deterministic panic made every waiter
    /// re-claim serially. Generation-independent since
    /// wave 104 batch B: health records bump the
    /// generation constantly under traffic, so keying
    /// the verdict to it reset the count on every
    /// re-claim and the herd recomputed serially anyway.
    /// The 5s window still lets a later poll retry once
    /// the cause (e.g. a config swap) has landed.
    panic_verdict: Option<(Instant, u32)>,
    /// Cap-abandoned computes still running (wave 105
    /// batch B; see [`MAX_ABANDONED_PAYLOAD_COMPUTES`]).
    abandoned: usize,
}

impl<T> PayloadFlight<T> {
    fn new() -> Self {
        Self::with_ttl_wait_bound(ASSIGNMENT_PAYLOAD_TTL, ASSIGNMENT_FLIGHT_WAIT_BOUND)
    }

    fn with_ttl_wait_bound(ttl: Duration, wait_bound: Duration) -> Self {
        Self::with_ttl_wait_bound_cap(ttl, wait_bound, PAYLOAD_FLIGHT_CAP)
    }

    fn with_ttl_wait_bound_cap(ttl: Duration, wait_bound: Duration, flight_cap: Duration) -> Self {
        Self {
            shared: Arc::new(PayloadFlightShared {
                inner: Mutex::new(PayloadFlightInner {
                    flight: None,
                    next_id: 0,
                    last: None,
                    panic_verdict: None,
                    abandoned: 0,
                }),
                abandoned_done: tokio::sync::Notify::new(),
            }),
            ttl,
            wait_bound,
            flight_cap,
        }
    }

    #[cfg(test)]
    async fn get_or_compute<Fut>(&self, compute: impl FnOnce() -> Fut + Send + 'static) -> T
    where
        T: Clone + Send + Sync + StaleUsable + 'static,
        Fut: std::future::Future<Output = T> + Send + 'static,
    {
        self.get_or_compute_with_generation(|| (0, 0, 0, false), compute)
            .await
    }

    /// [`Self::get_or_compute`] keyed on the readiness
    /// generations (health, key-pool, state, over-budget;
    /// wave 94 batch B, hardened wave 95 batch B): the
    /// last payload serves inside
    /// [`ASSIGNMENT_PAYLOAD_TTL`] only while every
    /// generation stands where it was when that payload
    /// was claimed. `generation` is a reader, re-read on
    /// every loop pass and again at landing:
    ///
    /// * a waiter whose generation at arrival is newer
    ///   than the flight's claimed generation waits for
    ///   the landing, then loops and recomputes instead
    ///   of accepting a payload computed from before the
    ///   change it already knows about;
    /// * a claimer whose generation moved mid-compute
    ///   still answers its own poll (and same-generation
    ///   waiters); the landed payload is retained under
    ///   its claimed generation (wave 115 batch B), so
    ///   fresh TTL serving never answers it past the
    ///   change and the next poll recomputes, while it
    ///   still stands as the bounded stale answer.
    ///
    /// A waiter accepts a landed payload whose flight
    /// was claimed after its arrival (flight ids are
    /// monotonic), so accepting it is at least as
    /// fresh as arrival, and continuous generation
    /// churn (success records, key marks under
    /// traffic) cannot multiply herd computations
    /// without bound. Re-waiting the SAME flight it
    /// arrived behind never counts as that loop
    /// (wave 114 batch B): the supervisor used to
    /// publish the payload before clearing the slot,
    /// so a waiter could spin both passes against the
    /// landed-but-not-cleared flight while the
    /// supervisor sat descheduled under load, and
    /// accept the pre-change payload it had already
    /// judged stale. Each pass parks on the flight's
    /// landing channel, never a busy spin.
    async fn get_or_compute_with_generation<Fut>(
        &self,
        generation: impl Fn() -> AssignmentGeneration + Send + Sync + 'static,
        compute: impl FnOnce() -> Fut + Send + 'static,
    ) -> T
    where
        T: Clone + Send + Sync + StaleUsable + 'static,
        Fut: std::future::Future<Output = T> + Send + 'static,
    {
        let generation: Arc<dyn Fn() -> AssignmentGeneration + Send + Sync> = Arc::new(generation);
        let mut compute = Some(compute);
        // The flight this poll first waited behind, if
        // any (wave 114 batch B): only a flight claimed
        // after it (a higher id) is at least as fresh
        // as this poll's arrival.
        let mut first_waited_flight: Option<u64> = None;
        // One wait bound per poll across loop passes
        // (wave 96 batch B): a generation loop must not
        // stack a second bound behind the first while a
        // landed payload stands to answer stale.
        let wait_deadline = Instant::now() + self.wait_bound;
        loop {
            let generation_now = generation();
            enum Role<T> {
                Cached(T),
                Claimer(
                    u64,
                    tokio::sync::watch::Sender<Option<T>>,
                    tokio::sync::watch::Receiver<Option<T>>,
                    Option<T>,
                ),
                Waiter(
                    u64,
                    AssignmentGeneration,
                    tokio::sync::watch::Receiver<Option<T>>,
                    Option<T>,
                ),
                /// No flight, but cap-abandoned computes
                /// still run at the pile bound (wave 105
                /// batch B): claiming would spawn another
                /// compute behind the same wedge.
                Blocked(Option<T>),
            }
            let role = {
                let mut inner = self.shared.inner.lock();
                let cached = match &inner.last {
                    Some((landed, claimed_generation, fresh_ok, payload))
                        if *fresh_ok
                            && *claimed_generation == generation_now
                            && landed.elapsed() < self.ttl =>
                    {
                        Some(payload.clone())
                    }
                    _ => None,
                };
                // The landed payload, whatever its
                // generation but inside the stale age cap
                // (wave 160 batch B): the bounded stale
                // answer past the wait bound (wave 96
                // batch B).
                let stale = inner
                    .last
                    .as_ref()
                    .filter(|(landed, _, _, payload)| {
                        payload.stale_usable() && landed.elapsed() <= PAYLOAD_STALE_MAX_AGE
                    })
                    .map(|(_, _, _, payload)| payload.clone());
                match cached {
                    Some(payload) => Role::Cached(payload),
                    None => match &inner.flight {
                        Some((flight_id, claimed_generation, receiver)) => {
                            Role::Waiter(*flight_id, *claimed_generation, receiver.clone(), stale)
                        }
                        None if inner.abandoned >= MAX_ABANDONED_PAYLOAD_COMPUTES => {
                            Role::Blocked(stale)
                        }
                        None => {
                            inner.next_id = inner.next_id.wrapping_add(1);
                            let id = inner.next_id;
                            let (sender, receiver) = tokio::sync::watch::channel(None);
                            inner.flight = Some((id, generation_now, receiver.clone()));
                            Role::Claimer(id, sender, receiver, stale)
                        }
                    },
                }
            };
            let (flight_id, claimed_generation, mut receiver, stale, claimed_this_pass) = match role
            {
                Role::Cached(payload) => return payload,
                Role::Blocked(stale) => {
                    // At the abandoned bound no flight will
                    // land for this poll: a standing payload
                    // answers stale at once instead of
                    // waiting out the bound for nothing.
                    // Cold, there is no honest payload: wait
                    // one cap window for an abandoned
                    // compute to complete and free a claim,
                    // then share the wedged verdict (the
                    // panic shape a panicking compute
                    // already answers) instead of hanging
                    // behind computes that may never land.
                    if let Some(stale_payload) = stale {
                        return stale_payload;
                    }
                    let notified = self.shared.abandoned_done.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    if self.shared.inner.lock().abandoned < MAX_ABANDONED_PAYLOAD_COMPUTES {
                        continue;
                    }
                    match tokio::time::timeout(self.flight_cap, notified).await {
                        Ok(()) => continue,
                        Err(_) => panic!("payload compute wedged"),
                    }
                }
                Role::Waiter(flight_id, claimed_generation, receiver, stale) => {
                    if first_waited_flight.is_none() {
                        first_waited_flight = Some(flight_id);
                    }
                    (flight_id, claimed_generation, receiver, stale, false)
                }
                Role::Claimer(id, sender, receiver, stale) => {
                    // Flight-owns-work (wave 96 batch B):
                    // the supervisor owns the compute, so
                    // this claimer disconnecting cannot
                    // clear the flight or duplicate the
                    // work. The claimer then waits like
                    // any waiter, bounded stale answer
                    // included.
                    let compute = compute.take().expect("claimer holds the compute");
                    let shared = self.shared.clone();
                    let generation = generation.clone();
                    let flight_cap = self.flight_cap;
                    tokio::spawn(async move {
                        struct FlightGuard<T> {
                            shared: Arc<PayloadFlightShared<T>>,
                            id: u64,
                            armed: bool,
                        }
                        impl<T> Drop for FlightGuard<T> {
                            fn drop(&mut self) {
                                if self.armed {
                                    let mut inner = self.shared.inner.lock();
                                    if matches!(&inner.flight, Some((id, _, _)) if *id == self.id) {
                                        inner.flight = None;
                                    }
                                    drop(inner);
                                    // Wake same-flight
                                    // re-waiters (wave 114
                                    // batch B).
                                    self.shared.abandoned_done.notify_waiters();
                                }
                            }
                        }
                        let mut guard = FlightGuard {
                            shared: shared.clone(),
                            id,
                            armed: true,
                        };
                        // The compute itself spawns too, so
                        // a panicking compute clears the
                        // flight (waiters re-claim) instead
                        // of wedging it. Wave 105 batch B:
                        // the supervisor also caps the
                        // compute itself
                        // ([`PAYLOAD_FLIGHT_CAP`]) — waiter
                        // bounds never bounded the compute,
                        // so one hung compute held the
                        // flight (and every cold poll, and
                        // every warm poll's stale answer)
                        // forever. Past the cap the compute
                        // is abandoned exactly like a panic
                        // below; its dedicated thread may
                        // still run detached, counted
                        // against the abandoned-pile bound.
                        let mut handle = tokio::spawn(compute());
                        match tokio::time::timeout(flight_cap, &mut handle).await {
                            Ok(Ok(payload)) => {
                                // Clear before publishing
                                // (wave 114 batch B):
                                // publishing first left a
                                // landed-but-not-cleared
                                // slot a newer-generation
                                // waiter could re-wait and
                                // accept as its generation
                                // loop. Waiters hold
                                // receiver clones and read
                                // the payload after the
                                // slot clears exactly as
                                // before; a poll arriving in
                                // between hits the TTL cache
                                // set below or claims the
                                // next flight.
                                let mut inner = shared.inner.lock();
                                if matches!(&inner.flight, Some((flight_id, _, _)) if *flight_id == id)
                                {
                                    inner.flight = None;
                                }
                                // A landed compute breaks the
                                // panic streak (wave 104
                                // batch B): the verdict counts
                                // consecutive panics, so a
                                // success must not leave a
                                // stale count that makes the
                                // next single panic a shared
                                // herd verdict.
                                inner.panic_verdict = None;
                                // Always retain the landed
                                // payload as the stale answer
                                // (wave 115 batch B, live
                                // 2026-12-26 06:15 Tehran
                                // assignment 000 under load
                                // ~17): it used to be stored
                                // only when the generation
                                // stood where it was claimed,
                                // but a multi-second compute
                                // under saturation virtually
                                // always spans a health /
                                // key-pool generation bump, so
                                // `last` stayed empty forever,
                                // no poll had a stale payload
                                // to answer at the wait bound,
                                // and every poll paid the
                                // whole compute (2.5-11s in
                                // the log) — the longer the
                                // compute, the surer the
                                // discard. Fresh TTL serving
                                // still requires the claimed
                                // generation to have stood at
                                // landing (`fresh_ok`, wave 95
                                // flip-back included), so a
                                // payload claimed before a
                                // change never serves as
                                // fresh past it; it only
                                // answers stale past the wait
                                // bound, exactly as a landed
                                // payload always could.
                                let fresh_ok = generation() == generation_now;
                                // A landed error never evicts
                                // the last good payload (wave
                                // 124 batch B): storing it
                                // unconditionally turned a
                                // warm surface cold after one
                                // transient build/storage
                                // error — the stale selection
                                // filters non-stale-usable
                                // payloads (wave 100), so
                                // every later poll paid the
                                // whole compute or the cold
                                // bound instead of answering
                                // stale at the wait bound,
                                // and a run of fast-landing
                                // errors kept it cold
                                // indefinitely. The panic and
                                // cap-abandonment paths below
                                // already leave `last`
                                // untouched, and the storage
                                // flight re-stamps its stale
                                // snapshot on error; this is
                                // the same discipline. The
                                // landed error still answers
                                // this flight's waiters via
                                // the channel below, and a
                                // cold surface (no good
                                // payload standing) still
                                // retains the error exactly
                                // as before, TTL error
                                // caching included.
                                let keep_last_good = !payload.stale_usable()
                                    && inner
                                        .last
                                        .as_ref()
                                        .is_some_and(|(_, _, _, last)| last.stale_usable());
                                if !keep_last_good {
                                    inner.last = Some((
                                        Instant::now(),
                                        generation_now,
                                        fresh_ok,
                                        payload.clone(),
                                    ));
                                }
                                drop(inner);
                                let _ = sender.send(Some(payload));
                                shared.abandoned_done.notify_waiters();
                            }
                            outcome => {
                                if outcome.is_err() {
                                    // Cap abandonment (wave
                                    // 105 batch B): count the
                                    // abandoned compute
                                    // before publishing the
                                    // verdict, so no re-claim
                                    // slips past the pile
                                    // bound. The watcher owns
                                    // the handle until the
                                    // compute actually
                                    // completes, then counts
                                    // it down and wakes
                                    // blocked cold callers;
                                    // its payload is discarded
                                    // (it predates whatever
                                    // healed the wedge).
                                    tracing::warn!(
                                        "payload compute exceeded {flight_cap:?}; \
                                         abandoning wedged compute"
                                    );
                                    shared.inner.lock().abandoned += 1;
                                    let watcher_shared = shared.clone();
                                    tokio::spawn(async move {
                                        let _ = handle.await;
                                        let mut inner = watcher_shared.inner.lock();
                                        inner.abandoned = inner.abandoned.saturating_sub(1);
                                        drop(inner);
                                        watcher_shared.abandoned_done.notify_waiters();
                                    });
                                }
                                // Wave 100 batch B: record
                                // the panic verdict so a herd
                                // shares it after one re-claim
                                // instead of N serial computes.
                                {
                                    let mut inner = shared.inner.lock();
                                    let count = match inner.panic_verdict {
                                        Some((at, count))
                                            if at.elapsed() < Duration::from_secs(5) =>
                                        {
                                            count + 1
                                        }
                                        _ => 1,
                                    };
                                    inner.panic_verdict = Some((Instant::now(), count));
                                }
                                // Panic: clear the flight
                                // slot BEFORE the sender
                                // drops below, or a waiter
                                // looping on the closed
                                // channel finds the dead
                                // flight still occupying the
                                // slot and spins on it
                                // instead of re-claiming.
                                let mut inner = shared.inner.lock();
                                if matches!(&inner.flight, Some((flight_id, _, _)) if *flight_id == id)
                                {
                                    inner.flight = None;
                                }
                                drop(inner);
                                shared.abandoned_done.notify_waiters();
                            }
                        }
                        // On panic the sender drops with
                        // the supervisor: waiters see the
                        // closed channel and re-claim.
                        guard.armed = false;
                    });
                    (id, generation_now, receiver, stale, true)
                }
            };
            // Wait for the landing, bounded when a landed
            // payload stands to answer stale (wave 96
            // batch B). Cold (no stale) waits for the
            // flight: there is no honest payload to
            // answer instead.
            let landed = {
                let wait = receiver.wait_for(|value| value.is_some());
                match &stale {
                    Some(stale_payload) => {
                        let remaining = wait_deadline.saturating_duration_since(Instant::now());
                        match tokio::time::timeout(remaining, wait).await {
                            Ok(result) => result,
                            Err(_) => return stale_payload.clone(),
                        }
                    }
                    None => wait.await,
                }
            };
            // Clone out of the watch ref before the
            // match: the ref is not Send across the
            // slot-clear park below (wave 114 batch B).
            let landed = landed.map(|value| value.as_ref().expect("wait_for matched Some").clone());
            match landed {
                Ok(payload) => {
                    // Compare against the generation at
                    // this waiter's arrival, not a landing
                    // re-read: a change that lands while
                    // waiting postdates arrival (the
                    // claimer answers under the same
                    // staleness, and fresh TTL serving
                    // judges the claimed generation), while churn during a
                    // long cold compute must not send the
                    // whole herd through a second cold
                    // wait. A flight claimed after this
                    // poll first waited (higher id, wave
                    // 114 batch B) stands regardless: it
                    // computed from state at or after
                    // arrival. The flight it arrived
                    // behind never stands on a re-wait.
                    if claimed_generation == generation_now
                        || first_waited_flight.is_some_and(|first| flight_id > first)
                    {
                        return payload;
                    }
                    // The flight was claimed before a
                    // change this waiter already knows
                    // about: loop, re-read the generation,
                    // and claim/wait under the new one —
                    // unless the wait bound already
                    // passed and a landed payload stands,
                    // which answers stale instead of
                    // stacking a second wait (wave 96
                    // batch B load trade, stated).
                    if let Some(stale_payload) = &stale {
                        if Instant::now() >= wait_deadline {
                            return stale_payload.clone();
                        }
                    }
                    // Landed but the slot has not cleared
                    // yet (wave 114 batch B): park until
                    // the supervisor clears it instead of
                    // spinning passes against the same
                    // flight. The clear notifies; the
                    // re-check under the lock covers a
                    // clear that raced the registration.
                    let notified = self.shared.abandoned_done.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    let slot_still_ours = matches!(
                        &self.shared.inner.lock().flight,
                        Some((id, _, _)) if *id == flight_id
                    );
                    if slot_still_ours {
                        match &stale {
                            Some(stale_payload) => {
                                let remaining =
                                    wait_deadline.saturating_duration_since(Instant::now());
                                if tokio::time::timeout(remaining, notified).await.is_err() {
                                    return stale_payload.clone();
                                }
                            }
                            None => notified.await,
                        }
                    }
                    continue;
                }
                // Compute died without a payload (panic):
                // a waiter loops and re-claims with its
                // own compute, unless the bound passed
                // over a standing stale payload. The
                // claimer whose compute panicked has no
                // compute left to re-claim with: it
                // answers the standing stale payload, or
                // re-panics exactly as the pre-flight-
                // owns-work claimer did, while waiters
                // re-claim behind it.
                Err(_) => {
                    if claimed_this_pass {
                        if let Some(stale_payload) = &stale {
                            return stale_payload.clone();
                        }
                        panic!("payload compute panicked");
                    }
                    if let Some(stale_payload) = &stale {
                        if Instant::now() >= wait_deadline {
                            return stale_payload.clone();
                        }
                    }
                    // One waiter re-claims (transient
                    // panic recovery, wave 96); a second
                    // panic inside the window is the
                    // shared verdict for the herd,
                    // whatever generation churned between
                    // the claims (wave 104 batch B). The
                    // verdict stops serial recomputation;
                    // it never withholds the bounded stale
                    // answer (wave 116 batch B): with a
                    // landed payload standing, the herd
                    // answers it exactly as both claimers
                    // did, instead of panicking into a 500
                    // while its wait bound stands unspent.
                    // Only a cold herd re-panics.
                    let panic_count = match self.shared.inner.lock().panic_verdict {
                        Some((at, count)) if at.elapsed() < Duration::from_secs(5) => count,
                        _ => 0,
                    };
                    if panic_count >= 2 {
                        if let Some(stale_payload) = &stale {
                            return stale_payload.clone();
                        }
                        panic!("payload compute panicked");
                    }
                    continue;
                }
            }
        }
    }
}

/// Run one synchronous segment on a dedicated thread
/// (wave 96 batch B), answering through a oneshot.
/// The thread spawns on first poll of this future, so
/// a caller wanting the segment beside another wait
/// must poll it concurrently (join/timeout), not
/// merely construct it.
///
/// The assignment/models payload segments used to run
/// on the shared blocking pool
/// (`max_blocking_threads=64` in production), whose
/// threads park behind the single SQLite connection
/// mutex on storage scans: a saturated pool queued the
/// segment unbounded, so the credential deadline (which
/// only starts once its task starts) and the payload
/// answer both waited pool queue time — live
/// 2026-12-24 03:02 Tehran, assignment 17.989s and
/// models 11.418s under host load. The payload flights
/// single-flight their computations, so a dedicated
/// thread per segment is bounded by construction (one
/// assignment compute, one models build, plus the
/// filtered-listing builds a client explicitly asked
/// for) and can never queue behind storage scans. A
/// thread-spawn failure or a panicking segment answers
/// `Err` naming the segment, never a wedged oneshot;
/// callers degrade or re-claim on it.
pub(crate) async fn run_on_dedicated_thread<T, F>(name: &'static str, body: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let (tx, rx) = tokio::sync::oneshot::channel();
    let spawned = std::thread::Builder::new()
        .name(name.to_string())
        .spawn(move || {
            let _ = tx.send(body());
        });
    match spawned {
        Ok(_) => rx.await.map_err(|_| format!("{name} thread panicked")),
        Err(e) => {
            // The body was consumed by the failed spawn;
            // there is nothing left to run inline.
            Err(format!("{name} thread spawn failed: {e}"))
        }
    }
}

/// The assignment/models evidence pair (see
/// [`AppState::model_evidence_cached`]): trailing-24h
/// aggregates plus all-history proven keys, each side
/// independently degraded on its storage error, with
/// the pre-fetch snapshot state for phase logging.
pub(crate) struct ModelEvidence {
    pub aggregates: Result<Arc<HashMap<String, ModelUsageAggregate>>, String>,
    pub proven: Result<Arc<HashSet<String>>, String>,
    pub aggregates_state: &'static str,
    pub proven_state: &'static str,
}

/// Seed age cap for persisted aggregates (wave 97
/// batch B): the aggregates describe the trailing 24h
/// at save time, so a seed older than an hour would
/// present a shifted window as current measured data.
const EVIDENCE_SEED_AGGREGATES_MAX_AGE_SECS: i64 = 3600;
/// Seed age cap for persisted proven keys: all-history
/// monotone, bounded at a day so retention pruning
/// cannot leave a seeded key proven forever.
const EVIDENCE_SEED_PROVEN_MAX_AGE_SECS: i64 = 86_400;
/// Minimum seconds between persisted-evidence saves.
const EVIDENCE_SAVE_THROTTLE_SECS: u64 = 60;
/// Entry caps for one persisted evidence snapshot.
const EVIDENCE_SEED_MAX_AGGREGATES: usize = 4096;
const EVIDENCE_SEED_MAX_PROVEN: usize = 8192;

/// Decode one persisted evidence payload (wave 97 batch
/// B): versioned JSON, entry caps enforced, aggregate
/// success rates must be finite probabilities. Any
/// deviation returns `None` — the seed is an
/// optimization, never a reason to fail startup or
/// serve invented evidence.
fn decode_evidence_snapshot(
    payload: &str,
) -> Option<(HashMap<String, ModelUsageAggregate>, HashSet<String>)> {
    let value: serde_json::Value = serde_json::from_str(payload).ok()?;
    if value.get("v").and_then(serde_json::Value::as_u64) != Some(1) {
        return None;
    }
    let aggregates: HashMap<String, ModelUsageAggregate> =
        serde_json::from_value(value.get("aggregates")?.clone()).ok()?;
    if aggregates.len() > EVIDENCE_SEED_MAX_AGGREGATES
        || aggregates
            .values()
            .any(|a| !a.success_rate.is_finite() || !(0.0..=1.0).contains(&a.success_rate))
    {
        return None;
    }
    let proven: Vec<String> = serde_json::from_value(value.get("proven")?.clone()).ok()?;
    if proven.len() > EVIDENCE_SEED_MAX_PROVEN {
        return None;
    }
    Some((aggregates, proven.into_iter().collect()))
}

/// How long the 24h aggregates may be served from cache.
pub(crate) const AGGREGATES_CACHE_TTL: Duration = Duration::from_secs(45);
/// How long the proven-history key set may be served from
/// cache. Longer than the aggregates: the set is monotone
/// and the scan covers all retained history.
pub(crate) const PROVEN_CACHE_TTL: Duration = Duration::from_secs(300);
/// How long costs/totals may be served from cache.
pub(crate) const COSTS_CACHE_TTL: Duration = Duration::from_secs(10);

/// The restart-only slice of the built config: the listener bind,
/// the storage owner, and the background loops the CLI spawns once
/// at startup (proxy/local discovery, remote catalog) are all
/// constructed from these values and a hot reload cannot rewire
/// them. Cooldown bounds are *not* here: the classifier swaps with
/// the rebuilt router and the health tracker's transient/max
/// bounds swap via `HealthState::set_cooldown_bounds`.
struct RestartOnlyConfig {
    sqlite_path: String,
    auto_discover_proxies: bool,
    auto_discover_local: bool,
    remote_catalog_url: Option<String>,
    remote_catalog_interval_secs: u64,
}

impl RestartOnlyConfig {
    fn from_config(cfg: &AppConfig) -> Self {
        Self {
            sqlite_path: cfg.storage.sqlite_path.clone(),
            auto_discover_proxies: cfg.server.auto_discover_proxies,
            auto_discover_local: cfg.server.auto_discover_local,
            remote_catalog_url: cfg.server.remote_catalog_url.clone(),
            remote_catalog_interval_secs: cfg.server.remote_catalog_interval_secs,
        }
    }

    /// Warn once, naming every restart-only field a reload changed.
    /// Compared against the *built* values, so a reload that keeps
    /// the changed value warns again — it is still not applied.
    fn warn_if_changed(&self, cfg: &AppConfig, built_bind_addr: &str) {
        let mut changed: Vec<&str> = Vec::new();
        if cfg.bind_addr() != built_bind_addr {
            changed.push("server.host/port");
        }
        if cfg.storage.sqlite_path != self.sqlite_path {
            changed.push("storage.sqlite_path");
        }
        if cfg.server.auto_discover_proxies != self.auto_discover_proxies {
            changed.push("server.auto_discover_proxies");
        }
        if cfg.server.auto_discover_local != self.auto_discover_local {
            changed.push("server.auto_discover_local");
        }
        if cfg.server.remote_catalog_url != self.remote_catalog_url {
            changed.push("server.remote_catalog_url");
        }
        if cfg.server.remote_catalog_interval_secs != self.remote_catalog_interval_secs {
            changed.push("server.remote_catalog_interval_secs");
        }
        if !changed.is_empty() {
            tracing::warn!(
                changed = %changed.join(", "),
                "config reload changed restart-only field(s): keeping built values until restart"
            );
        }
    }
}

/// Trailing window for the measured aggregates advertised on
/// `GET /v1/models` and fed to the registry for ordering
/// (`latency_p50_ms`, `success_rate`, `samples`). 24h is long
/// enough to smooth a handful of calls and short enough that a
/// model which degraded today stops looking healthy tomorrow.
pub(crate) const MODEL_AGGREGATE_WINDOW: Duration = Duration::from_secs(24 * 60 * 60);

/// Maximum deferred usage records in flight at once. The cache-hit
/// and error paths spawn their record instead of awaiting storage
/// (their cost header is hardcoded 0 / absent, so nothing on the
/// response needs the write); without a bound, a wedged store
/// would accumulate one parked task per request forever. At the
/// bound, further deferred records are dropped with a (throttled)
/// warning — losing a zero-cost cache row or an error row under
/// storage failure beats unbounded task growth. Completed spawns
/// record exactly once; the shutdown writer-queue flush covers
/// rows that reached storage.
const MAX_DEFERRED_RECORDS: usize = 256;

/// The daily-budget gate: operator cap plus a cached spend total.
///
/// The driver asks synchronously on every request, so the answer
/// comes from this cache; [`DailyBudget::refresh`] re-reads recorded
/// spend from storage at most every 30 seconds (and immediately on
/// UTC day rollover), keeping the DB off the per-request path.
/// Between refreshes, [`DailyBudget::note_spend`] folds each priced
/// record into the cached total so the gate trips on the request
/// after the cap is crossed, not up to 30 seconds later.
pub struct DailyBudget {
    shared: Arc<BudgetShared>,
    /// Supervisor cap on the flight-owned spend scan
    /// (see [`STORAGE_FLIGHT_CAP`]); a field so tests
    /// can shrink it without waiting out the cap.
    flight_cap: Duration,
}

struct BudgetShared {
    cap_micros: Mutex<Option<u64>>,
    inner: Mutex<BudgetInner>,
    /// Wakes refresh waiters when the single-flight refresh
    /// completes (or its supervisor dies).
    refresh_done: tokio::sync::Notify,
}

#[derive(Default)]
struct BudgetInner {
    cached: Option<CachedSpend>,
    /// Single-flight claim, by flight id: exactly one
    /// refresher queries storage; concurrent callers await
    /// that flight (bounded) instead of queueing their own
    /// flush+SUM behind it. The flight owns the scan past
    /// any caller timeout (wave 91 batch B): cleared only
    /// when the scan actually completes, so an abandoned
    /// blocking scan is never duplicated.
    refreshing: Option<u64>,
    /// Cap-abandoned spend scans still running (wave
    /// 103 batch B; see [`MAX_ABANDONED_FLIGHT_SCANS`]).
    abandoned: usize,
    next_flight: u64,
    /// Set when the cap transitions disabled → enabled: spend may
    /// have accrued while the gate was off, so the next refresh must
    /// not trust a still-fresh cached total.
    force_refresh: bool,
    /// Bumped on every disabled → enabled transition, before the
    /// new cap is published. A refresh captures it at claim time
    /// and clears `force_refresh` on completion only if it is
    /// unchanged: a cap toggled off/on while a refresh is in
    /// flight sets the force flag for a query that started
    /// before the toggle, and that flight's completion must not
    /// clear it and reopen the gate on a pre-toggle total.
    force_generation: u64,
    /// Consecutive storage errors, for refresh backoff.
    consecutive_failures: u32,
    /// Earliest next refresh attempt after a storage error.
    next_retry_at: Option<Instant>,
    /// UTC day start the current backoff was armed on. A backoff
    /// armed yesterday must not delay today's first refresh (the
    /// cached total is yesterday's and the gate fails closed),
    /// while one armed today is respected even though the cache
    /// is still yesterday's — clearing on the cached day alone
    /// would re-clear after every failed refresh today and hammer
    /// a broken store per request.
    next_retry_day_start: i64,
    /// Force generation whose forced refresh already bypassed a
    /// storage-error backoff once. A cap re-enable during backoff
    /// must refresh immediately (the gate is fail-closed until
    /// the force lands), but if that refresh errors, the new
    /// backoff is respected — the still-pending force must not
    /// clear it on every request.
    backoff_bypassed_force_generation: Option<u64>,
    /// Bumped by every `note_spend` that folds into the cached
    /// total. A refresh captures it at claim time: unchanged at
    /// install means no note landed mid-query, so the query total
    /// (which flushed the writer queue) is authoritative and
    /// installs exactly — reconciling away a phantom a
    /// writer-dropped row credited to the cache. Changed means a
    /// note may or may not be inside the query total, so the
    /// monotonic max stands for that install.
    note_generation: u64,
    /// Rows recorded today whose cost is unknown (unpriced, or
    /// storage failed): the cached spend total is a floor while
    /// this is nonzero, and the snapshot says so instead of
    /// presenting the floor as the total (wave 33 audit M2).
    /// Process-local and day-scoped: rows from before a restart
    /// are in storage's unpriced count, not here.
    unknown_spend_day_start: i64,
    unknown_spend_rows: u64,
}

#[derive(Clone, Copy)]
struct CachedSpend {
    /// UTC day start (unix seconds) the total belongs to.
    day_start: i64,
    refreshed_at: Instant,
    spend_micros: u64,
}

/// How long a cached spend total may answer before a refresh.
const BUDGET_REFRESH_INTERVAL: Duration = Duration::from_secs(30);
/// First storage-error backoff; doubles per consecutive failure.
const BUDGET_ERROR_BACKOFF_BASE: Duration = Duration::from_secs(2);
/// Storage-error backoff ceiling: a broken store is retried at most
/// once a minute, never per request.
const BUDGET_ERROR_BACKOFF_MAX: Duration = Duration::from_secs(60);
/// Bound on one refresh caller's wait for the storage
/// query. The claimer awaits the writer-queue flush
/// inside `get_spend_micros_since`; a wedged writer
/// wedged the claimer — and, through the single-flight
/// notify, every waiter behind it — forever. On expiry
/// the caller returns and the gate answers from cache
/// (fail-closed with no same-day total or a pending
/// force, fail-open on a same-day total), while the
/// flight keeps owning the scan (wave 91 batch B): its
/// eventual completion installs the total or arms the
/// error backoff, and no duplicate scan starts meanwhile.
/// Waiters are bounded the same way (the shorter waiter
/// bound); releasing them cannot reopen a paid bypass
/// because `over_budget` fails closed exactly when no
/// same-day total stands.
const BUDGET_REFRESH_TIMEOUT: Duration = Duration::from_secs(10);
/// Caller bound on one aggregates/costs/totals/daily
/// storage read (wave 88 batch C, flight-owned since wave
/// 91 batch B): a wedged store must not wedge the caller.
/// On expiry the caller degrades — stale snapshot when one
/// stands, a named timeout error otherwise — while the
/// flight keeps owning the scan; its completion stores
/// the fresh snapshot, keeps stale on error, or arms
/// the error backoff.
pub(crate) const STORAGE_READ_TIMEOUT: Duration = BUDGET_REFRESH_TIMEOUT;

fn budget_error_backoff(consecutive_failures: u32) -> Duration {
    let shift = consecutive_failures.saturating_sub(1).min(5);
    (BUDGET_ERROR_BACKOFF_BASE * (1u32 << shift)).min(BUDGET_ERROR_BACKOFF_MAX)
}

/// Clears the single-flight claim if the flight's
/// supervisor task dies before completing (runtime
/// shutdown), so one dead flight cannot wedge the gate
/// forever. A claimer timeout/drop never touches this
/// guard: the supervisor owns it (wave 91 batch B).
struct RefreshGuard {
    shared: Arc<BudgetShared>,
    flight_id: u64,
    armed: bool,
}

impl Drop for RefreshGuard {
    fn drop(&mut self) {
        if self.armed {
            let mut inner = self.shared.inner.lock();
            if inner.refreshing == Some(self.flight_id) {
                inner.refreshing = None;
            }
            drop(inner);
            // Wake waiters so one of them can claim the retry
            // instead of waiting on a dead flight forever.
            self.shared.refresh_done.notify_waiters();
        }
    }
}

/// Read-only daily-budget view for `GET /api/status` (see
/// [`DailyBudget::snapshot`]). Spend fields are `None` when no
/// same-day total is cached: unknown, never a fabricated zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DailyBudgetSnapshot {
    pub cap_micros: u64,
    /// UTC day start (unix seconds) the spend total belongs
    /// to — the cached total's own day when one is reported,
    /// else the current day. Carried in the snapshot so a
    /// consumer evaluating it across UTC midnight scopes its
    /// verdict to the spend's day, not the evaluation's
    /// (wave 55 audit A3: `check_budget_alerts` recomputed
    /// "today" after taking the snapshot, so yesterday's
    /// total evaluated a second after midnight fired today's
    /// once-per-day alert and consumed today's cooldown).
    pub day_start: i64,
    pub spent_today_micros: Option<u64>,
    pub remaining_micros: Option<u64>,
    /// Milliseconds until the UTC day rolls over and the cap
    /// resets. Always in `(0, 86_400_000]`.
    pub reset_in_ms: u64,
    /// Age of the cached spend total, when one is reported.
    pub spend_as_of_age_ms: Option<u64>,
    /// Rows recorded today (this process) whose cost is
    /// unknown: spend/remaining are a floor/ceiling pair while
    /// nonzero, never exact.
    pub unknown_spend_rows_today: u64,
}

impl DailyBudget {
    pub fn new(cap_micros: Option<u64>) -> Self {
        Self {
            shared: Arc::new(BudgetShared {
                cap_micros: Mutex::new(cap_micros),
                inner: Mutex::new(BudgetInner::default()),
                refresh_done: tokio::sync::Notify::new(),
            }),
            flight_cap: STORAGE_FLIGHT_CAP,
        }
    }

    /// Update the cap from a reloaded config. Enabling the gate
    /// forces a refresh on the next request; changing or lowering
    /// an enabled cap applies immediately against the cached total.
    pub fn set_cap(&self, cap_micros: Option<u64>) {
        let mut cap = self.shared.cap_micros.lock();
        if cap.is_none() && cap_micros.is_some() {
            // Force + generation BEFORE publishing the cap: a
            // refresh that observes the new cap must either
            // claim after this bump (its query post-dates the
            // enable, so clearing the force is sound) or have
            // claimed before it (generation mismatch, so its
            // completion leaves the force pending). Publishing
            // the cap first would let a refresh claim in
            // between and capture the pre-enable generation for
            // a post-enable query.
            let mut inner = self.shared.inner.lock();
            inner.force_generation = inner.force_generation.wrapping_add(1);
            inner.force_refresh = true;
            drop(inner);
        }
        *cap = cap_micros;
    }

    /// Fold one priced record into the cached total. Only an
    /// existing same-day cache is incremented: with no cache (never
    /// refreshed, storage error, day just rolled over) the next
    /// refresh fills the authoritative total rather than this
    /// partial sum suppressing it. A record landing while a refresh
    /// query is in flight can be counted by both the query and this
    /// increment; that overcount is bounded by in-flight records
    /// during one refresh and errs toward tripping the gate early,
    /// never late. Crediting bumps `note_generation`, which is how
    /// the in-flight refresh knows to keep the max instead of
    /// installing its query total exactly.
    pub fn note_spend(&self, cost_micros: u64) {
        if cost_micros == 0 || self.shared.cap_micros.lock().is_none() {
            return;
        }
        let day_start = utc_day_start(now_unix_secs());
        let mut inner = self.shared.inner.lock();
        let credited = match inner.cached.as_mut() {
            Some(cached) if cached.day_start == day_start => {
                cached.spend_micros = cached.spend_micros.saturating_add(cost_micros);
                true
            }
            _ => false,
        };
        if credited {
            inner.note_generation = inner.note_generation.wrapping_add(1);
        }
    }

    /// Count one recorded row whose cost is unknown (unpriced
    /// or storage failure) against today, so the snapshot can
    /// label the cached spend a floor. No cap, no count: the
    /// gauge only exists under a cap.
    pub fn note_unknown_spend(&self) {
        if self.shared.cap_micros.lock().is_none() {
            return;
        }
        let day_start = utc_day_start(now_unix_secs());
        let mut inner = self.shared.inner.lock();
        if inner.unknown_spend_day_start != day_start {
            inner.unknown_spend_day_start = day_start;
            inner.unknown_spend_rows = 0;
        }
        inner.unknown_spend_rows = inner.unknown_spend_rows.saturating_add(1);
    }

    /// Read-only snapshot for dashboards: never refreshes, so a
    /// 5s status poll cannot turn into a storage query (the
    /// request path owns refresh; between requests the cached
    /// total plus `note_spend` folds are what the gate itself
    /// would answer from). `None` when no cap is configured.
    /// With a cap but no same-day cached total — startup, day
    /// rollover, a pending forced refresh after re-enabling —
    /// spend and remaining are `None` (unknown), not zero: the
    /// gate fails closed in exactly that state, and a dashboard
    /// claiming "$0 spent, full cap remaining" would contradict
    /// it.
    pub fn snapshot(&self) -> Option<DailyBudgetSnapshot> {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        self.snapshot_at(now_ms, Instant::now())
    }

    /// [`DailyBudget::snapshot`] with the clock explicit (tests
    /// pin the UTC-midnight reset range deterministically).
    fn snapshot_at(&self, now_ms: u64, now: Instant) -> Option<DailyBudgetSnapshot> {
        // Cap lock before inner, matching `set_cap`, so the pair
        // (cap, cached total) is one generation.
        let cap = (*self.shared.cap_micros.lock())?;
        let day_start = utc_day_start((now_ms / 1000) as i64);
        // Next UTC midnight in epoch ms; `now_ms` inside the day
        // keeps the result in (0, 86_400_000].
        let reset_in_ms = ((day_start + 86_400) as u64)
            .saturating_mul(1000)
            .saturating_sub(now_ms);
        let inner = self.shared.inner.lock();
        // A pending forced refresh means the cached total
        // predates the cap being enabled and may miss spend
        // accrued while it was off: unknown until it lands.
        let cached = match inner.cached {
            Some(c) if c.day_start == day_start && !inner.force_refresh => Some(c),
            _ => None,
        };
        Some(DailyBudgetSnapshot {
            cap_micros: cap,
            day_start: cached.map_or(day_start, |c| c.day_start),
            spent_today_micros: cached.map(|c| c.spend_micros),
            remaining_micros: cached.map(|c| cap.saturating_sub(c.spend_micros)),
            reset_in_ms,
            spend_as_of_age_ms: cached.map(|c| {
                now.checked_duration_since(c.refreshed_at)
                    .map_or(0, |d| d.as_millis() as u64)
            }),
            unknown_spend_rows_today: if inner.unknown_spend_day_start == day_start {
                inner.unknown_spend_rows
            } else {
                0
            },
        })
    }

    /// Re-read today's recorded spend when the cache is stale
    /// (older than the refresh interval, from a previous UTC day,
    /// never filled, or forced by enabling the cap). No-op while
    /// the cap is disabled.
    ///
    /// Single-flight: the caller that claims the refresh awaits the
    /// storage query (bounded; the flight owns the scan past
    /// that bound, wave 91 batch B); concurrent callers await
    /// that same flight (bounded) and then re-evaluate,
    /// instead of routing on whatever total happens to be
    /// cached. Routing on the last known total was
    /// a paid bypass whenever no same-day total existed yet
    /// (startup, UTC day rollover, cap just enabled): the waiter
    /// saw "not over budget" and spent against an unknown total.
    /// Within a UTC day the cached total reconciles to the query
    /// total when no `note_spend` landed mid-query (the query
    /// flushed the writer queue, so it is authoritative — this is
    /// what clears a phantom a writer-dropped row credited to the
    /// cache); a mid-query note keeps the monotonic max for that
    /// install, since the note may not be inside the query total.
    /// Day rollover resets the total. A
    /// storage error keeps the last known total, logs, and backs
    /// off exponentially — with a same-day cached total the gate
    /// fails open on a storage hiccup rather than bricking
    /// routing; with no same-day total it fails closed (see
    /// `over_budget`) until a refresh succeeds, without hammering
    /// a broken store on every request.
    pub async fn refresh(&self, backend: &Arc<dyn StorageBackend>) {
        self.refresh_bounded(backend, BUDGET_REFRESH_TIMEOUT).await
    }

    /// [`DailyBudget::refresh`] with the caller bound explicit
    /// (tests shrink it; production always passes
    /// [`BUDGET_REFRESH_TIMEOUT`]).
    async fn refresh_bounded(&self, backend: &Arc<dyn StorageBackend>, timeout: Duration) {
        // Force generation captured at claim time (below): this
        // flight may clear `force_refresh` only if no cap
        // re-enable landed while its query was in flight. Note
        // generation likewise: unchanged at install means the
        // query total installs exactly (see `note_generation`).
        let force_generation;
        let note_generation;
        let flight_id;
        // Waiters are bounded too (wave 91 batch B): a
        // wedged flight must not park every request behind
        // it. Returning early cannot reopen a paid bypass —
        // `over_budget` fails closed exactly when no
        // same-day total stands or a force is pending.
        let waiter_bound = STORAGE_WAITER_BOUND.min(timeout + Duration::from_secs(1));
        let waiter_deadline = Instant::now() + waiter_bound;
        let mut waited = false;
        loop {
            if self.shared.cap_micros.lock().is_none() {
                return;
            }
            let day_start = utc_day_start(now_unix_secs());
            // Register as a waiter before checking the claim, so
            // a completion landing between the check and the
            // await cannot be missed.
            let notified = self.shared.refresh_done.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut inner = self.shared.inner.lock();
                if inner.refreshing.is_some() {
                    if waited && Instant::now() >= waiter_deadline {
                        return;
                    }
                    // Await the flight below, then re-evaluate:
                    // the total it lands (or the backoff it sets)
                    // decides, not the pre-flight cache.
                } else if inner.abandoned >= MAX_ABANDONED_FLIGHT_SCANS {
                    // Abandoned-pile bound (wave 103
                    // batch B): two cap-abandoned spend
                    // scans still run behind the same
                    // flush/mutex; queueing a third only
                    // piles obsolete work. Answer from
                    // cache (fail-closed with no same-day
                    // total) until one actually
                    // completes; a force/backoff bypass
                    // must not bypass this bound.
                    return;
                } else if inner
                    .next_retry_at
                    .is_some_and(|next| Instant::now() < next)
                    && !backoff_bypassed(&mut inner, day_start)
                {
                    return;
                } else {
                    let fresh = !inner.force_refresh
                        && matches!(
                            inner.cached,
                            Some(c) if c.day_start == day_start
                                && c.refreshed_at.elapsed() < BUDGET_REFRESH_INTERVAL
                        );
                    if fresh {
                        return;
                    }
                    inner.next_flight = inner.next_flight.wrapping_add(1);
                    flight_id = inner.next_flight;
                    inner.refreshing = Some(flight_id);
                    force_generation = inner.force_generation;
                    note_generation = inner.note_generation;
                    // Claiming under a pending force spends that
                    // generation's one backoff bypass whether or
                    // not a backoff was active: if this flight
                    // errors, the backoff it arms is respected
                    // instead of the still-pending force clearing
                    // it on the next request.
                    if inner.force_refresh {
                        inner.backoff_bypassed_force_generation = Some(inner.force_generation);
                    }
                    break;
                }
            }
            waited = true;
            let remaining = waiter_deadline.saturating_duration_since(Instant::now());
            let _ = tokio::time::timeout(remaining, notified).await;
        }
        // Flight-owns-work (wave 91 batch B): the spend scan
        // runs on the blocking pool and cannot be cancelled,
        // so the flight's detached supervisor owns it past
        // this caller's bound. A timeout/drop here answers
        // from cache; the supervisor's completion installs
        // the total or arms the backoff, and no duplicate
        // scan can start meanwhile.
        let day_start = utc_day_start(now_unix_secs());
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        let shared = self.shared.clone();
        let backend = backend.clone();
        let flight_cap = self.flight_cap;
        tokio::spawn(async move {
            let mut guard = RefreshGuard {
                shared: shared.clone(),
                flight_id,
                armed: true,
            };
            // Wave 102 batch B: cap the scan itself
            // ([`STORAGE_FLIGHT_CAP`]), like the storage
            // flights. The caller bound never bounded
            // the query, so one hung spend scan held
            // `refreshing` forever: no retry ever
            // claimed, and with no same-day total the
            // gate stayed fail-closed past the store's
            // recovery. Past the cap the scan is
            // abandoned as a refresh error (backoff
            // arms below); its blocking thread may
            // still run detached.
            // Fetch-start deadline (wave 112 batch B):
            // a spend scan queued past the flight cap
            // skips instead of running obsolete beside
            // the recovery re-claim.
            let deadline = Instant::now() + flight_cap;
            let mut handle = tokio::spawn(async move {
                backend.get_spend_micros_since_by(day_start, deadline).await
            });
            let spend_result = match tokio::time::timeout(flight_cap, &mut handle).await {
                Ok(Ok(result)) => result.map_err(|e| e.to_string()),
                Ok(Err(e)) => Err(format!("spend query task failed: {e}")),
                Err(_) => {
                    // Count before publishing the error,
                    // watcher counts down on actual
                    // completion (wave 103 batch B; see
                    // [`MAX_ABANDONED_FLIGHT_SCANS`]).
                    shared.inner.lock().abandoned += 1;
                    let watcher_shared = shared.clone();
                    tokio::spawn(async move {
                        let _ = handle.await;
                        let mut inner = watcher_shared.inner.lock();
                        inner.abandoned = inner.abandoned.saturating_sub(1);
                        drop(inner);
                        watcher_shared.refresh_done.notify_waiters();
                    });
                    Err(format!(
                        "spend query flight exceeded {flight_cap:?}; abandoning wedged scan"
                    ))
                }
            };
            match spend_result {
                Ok(spend_micros) => {
                    let mut inner = shared.inner.lock();
                    // The query flushed the writer queue, so its total
                    // is authoritative for everything noted before the
                    // claim: install it exactly, reconciling away a
                    // phantom a writer-dropped row credited to the
                    // cache (the old unconditional max kept that
                    // phantom — and a tripped gate — all day). Only a
                    // note that landed mid-query (generation moved)
                    // keeps the max, since it may not be inside the
                    // query total. A previous day's total never
                    // carries over.
                    let spend_micros = match inner.cached {
                        Some(c)
                            if c.day_start == day_start
                                && inner.note_generation != note_generation =>
                        {
                            c.spend_micros.max(spend_micros)
                        }
                        _ => spend_micros,
                    };
                    inner.cached = Some(CachedSpend {
                        day_start,
                        refreshed_at: Instant::now(),
                        spend_micros,
                    });
                    inner.consecutive_failures = 0;
                    inner.next_retry_at = None;
                    // Clear the force only if this flight's query
                    // post-dates the enable that set it. A mid-flight
                    // cap toggle bumped the generation: the force
                    // stays pending, the gate stays closed on this
                    // pre-toggle total, and the next refresh (a
                    // waiter re-claiming, or the next request)
                    // re-reads spend before the gate can reopen.
                    if inner.force_generation == force_generation {
                        inner.force_refresh = false;
                    }
                    if inner.refreshing == Some(flight_id) {
                        inner.refreshing = None;
                    }
                    drop(inner);
                    shared.refresh_done.notify_waiters();
                }
                Err(e) => {
                    tracing::warn!(
                        "daily-budget spend refresh failed, keeping last known total: {e}"
                    );
                    let mut inner = shared.inner.lock();
                    inner.consecutive_failures = inner.consecutive_failures.saturating_add(1);
                    inner.next_retry_at =
                        Some(Instant::now() + budget_error_backoff(inner.consecutive_failures));
                    inner.next_retry_day_start = day_start;
                    if inner.refreshing == Some(flight_id) {
                        inner.refreshing = None;
                    }
                    drop(inner);
                    shared.refresh_done.notify_waiters();
                }
            }
            guard.armed = false;
            let _ = done_tx.send(());
        });
        // Caller bound only: on expiry the flight keeps
        // owning the scan and the gate answers from cache.
        let _ = tokio::time::timeout(timeout, done_rx).await;
    }
}

/// Whether a storage-error backoff may be bypassed for this
/// refresh, clearing it if so. Two one-shot bypasses, each
/// consumed by the claim that follows (see the `BudgetInner`
/// fields): the backoff was armed on a previous UTC day (today's
/// first refresh must not wait it out behind a fail-closed gate),
/// or a cap re-enable forced a refresh that has not yet had its
/// bypass. Anything else respects the backoff.
fn backoff_bypassed(inner: &mut BudgetInner, day_start: i64) -> bool {
    let stale_day = inner.next_retry_day_start != day_start;
    let forced = inner.force_refresh
        && inner.backoff_bypassed_force_generation != Some(inner.force_generation);
    if stale_day || forced {
        inner.next_retry_at = None;
        true
    } else {
        false
    }
}

impl BudgetGate for DailyBudget {
    fn over_budget(&self) -> bool {
        let Some(cap) = *self.shared.cap_micros.lock() else {
            return false;
        };
        let inner = self.shared.inner.lock();
        // A forced refresh is pending (cap just enabled): the
        // cached total predates the cap and spend may have
        // accrued while it was off, so it cannot answer yet.
        if inner.force_refresh {
            return true;
        }
        match inner.cached {
            Some(c) if c.day_start == utc_day_start(now_unix_secs()) => c.spend_micros >= cap,
            // No same-day total (startup, day rollover, storage
            // error before any successful refresh): fail closed.
            // Answering open here let paid traffic spend against
            // an unknown total; known-free candidates still serve.
            // The documented fail-open applies only with a
            // same-day cached total in hand (above).
            _ => true,
        }
    }
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Start of the UTC day containing `unix_secs`.
fn utc_day_start(unix_secs: i64) -> i64 {
    unix_secs - unix_secs.rem_euclid(86_400)
}

/// The inference/admin auth pair from one config, swapped as a
/// unit on reload (see `AppState::auth_pair`).
struct AuthPair {
    /// Inference key set (`server.api_keys` / `server.api_key_env`).
    inference: Auth,
    /// Admin key set for `/api/*` (`server.admin_keys` /
    /// `server.admin_key_env`). `None` means no admin keys are
    /// configured and admin routes fall back to the inference
    /// keys (with a startup warning), preserving the single-key
    /// dashboard setup.
    admin: Option<Auth>,
    /// First valid `server.api_key_env` name, for connection
    /// snippets (`GET /api/connect`): snippets reference `$NAME`,
    /// never the resolved value. Rides in the auth pair so a
    /// reload cannot pair new keys with the previous config's
    /// variable name. The admin key names are deliberately absent:
    /// snippets authenticate inference only.
    connect_key_env: Option<String>,
    /// Per-client-key fairness gate for this config
    /// generation, sized to the inference key count and
    /// swapped atomically with the keys it indexes.
    per_key: Arc<PerKeyGate>,
    /// `server.allow_open_non_loopback` for this config
    /// generation (wave 78 batch E): rides in the pair so a
    /// reload can never pair new keys with the previous
    /// config's opt-in, or vice versa.
    allow_open_non_loopback: bool,
}

/// First valid `server.api_key_env` name (the snippet reference).
fn connect_key_env_name(cfg: &AppConfig) -> Option<String> {
    cfg.server
        .api_key_env
        .iter()
        .find(|name| vibe_router_config::connect::valid_env_name(name))
        .cloned()
}

/// One authenticated inference client's identity: the slot
/// index of the first matching configured key (per-key caps
/// key off it; duplicate configured keys share one slot),
/// plus the session-affinity salt — a truncated hash of the
/// presented key material, so affinity pins survive a
/// key-list reorder and a slot's next occupant inherits
/// nothing. Both `None` in open mode (no client identity;
/// affinity then shares one namespace by design). The raw
/// key never travels; `Debug` omits the salt bytes.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct InferenceIdentity {
    pub slot: Option<usize>,
    pub affinity_salt: Option<[u8; 16]>,
}

impl std::fmt::Debug for InferenceIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InferenceIdentity")
            .field("slot", &self.slot)
            .field("affinity_salt", &self.affinity_salt.map(|_| "<redacted>"))
            .finish()
    }
}

/// Client-facing API key checking.
///
/// `Debug` is manual: `Keys` holds SHA-256 digests of the
/// *resolved* key values (wave 159 batch B: the raw values
/// were compared per key with a fold over the longer
/// input, so a header-sized presented key multiplied its
/// length by the key count inside the auth-pair lock
/// every surface queues behind; digests reduce the
/// presented value once and compare fixed-width), and
/// formats as a redacted count, never the keys.
#[derive(Clone)]
pub enum Auth {
    /// No keys configured: open service, intended for loopback use.
    Open,
    Keys(Vec<[u8; 32]>),
}

impl std::fmt::Debug for Auth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Auth::Open => f.write_str("Open"),
            Auth::Keys(keys) => f
                .debug_tuple("Keys")
                .field(&format_args!("<redacted: {}>", keys.len()))
                .finish(),
        }
    }
}

impl Auth {
    /// Digest a resolved key set into the active form.
    /// Order and duplicates are preserved: the first
    /// match wins the identity slot.
    fn from_keys(keys: Vec<String>) -> Self {
        use sha2::{Digest, Sha256};
        Auth::Keys(
            keys.iter()
                .map(|key| Sha256::digest(key.as_bytes()).into())
                .collect(),
        )
    }

    /// Resolve configured keys plus any `api_key_env` names into the active
    /// set. A named-but-missing env var is a startup error rather than a
    /// silent hole in the auth check. Only explicitly configured sources are
    /// accepted — no implicit environment variables, no token-file fallback.
    pub fn from_config(cfg: &AppConfig) -> Result<Self, String> {
        let keys = Self::resolve_key_set(
            "server.api_keys",
            &cfg.server.api_keys,
            "server.api_key_env",
            &cfg.server.api_key_env,
        )?;
        Ok(if keys.is_empty() {
            Auth::Open
        } else {
            Auth::from_keys(keys)
        })
    }

    /// Resolve the admin key set (`server.admin_keys` /
    /// `server.admin_key_env`). Returns `None` when no admin keys are
    /// configured: admin routes then fall back to the inference keys (with
    /// a startup warning), preserving the single-key dashboard setup.
    pub fn from_admin_config(cfg: &AppConfig) -> Result<Option<Self>, String> {
        let keys = Self::resolve_key_set(
            "server.admin_keys",
            &cfg.server.admin_keys,
            "server.admin_key_env",
            &cfg.server.admin_key_env,
        )?;
        Ok(if keys.is_empty() {
            None
        } else {
            Some(Auth::from_keys(keys))
        })
    }

    /// One key set from its literal list plus its env-name
    /// list, shared by the inference and admin builds so
    /// the two cannot drift. A key that can never be
    /// presented in a header (non-visible-ASCII, controls,
    /// inner spaces) fails naming the field/variable, never
    /// the value: config validation catches the file
    /// spelling, this catches env resolution and code-built
    /// configs (wave 77 batch C). An env name that cannot
    /// exist (`A=B`) fails naming the field without echoing
    /// the name and is never looked up (wave 88 batch A).
    fn resolve_key_set(
        literal_field: &str,
        literals: &[String],
        env_field: &str,
        env_names: &[String],
    ) -> Result<Vec<String>, String> {
        let mut keys: Vec<String> = literals
            .iter()
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty())
            .collect();
        if keys.iter().any(|k| !presentable_server_key(k)) {
            return Err(format!(
                "`{literal_field}` contains a key that cannot be presented in an \
                 HTTP header (visible ASCII only, no spaces or control characters)"
            ));
        }
        for name in env_names {
            if !vibe_router_core::valid_env_name(name) {
                return Err(format!(
                    "`{env_field}` contains a name that is not a valid environment \
                     variable name (a letter or `_`, then letters, digits, and `_`)"
                ));
            }
            match vibe_router_core::lookup_env_var(name) {
                Some(v) if !v.trim().is_empty() && !presentable_server_key(&v) => {
                    return Err(format!(
                        "`{env_field}` names `{name}`, whose value cannot be \
                         presented in an HTTP header (visible ASCII only, no spaces \
                         or control characters)"
                    ))
                }
                // Trimmed, matching the CLI's admin-key
                // resolution: a key with surrounding whitespace
                // in config/env must authenticate the same way
                // on both surfaces.
                Some(v) if !v.trim().is_empty() => keys.push(v.trim().to_string()),
                Some(_) => return Err(format!("`{name}` is set but empty")),
                None => return Err(format!("`{env_field}` names `{name}`, which is not set")),
            }
        }
        Ok(keys)
    }

    pub fn enabled(&self) -> bool {
        matches!(self, Auth::Keys(_))
    }

    /// Number of configured keys (the per-key gate's bound).
    pub fn key_count(&self) -> usize {
        match self {
            Auth::Open => 0,
            Auth::Keys(keys) => keys.len(),
        }
    }

    /// Identify the presenting key: `Some(Some(idx))` for the
    /// first configured key that matches, `Some(None)` in open
    /// mode (authenticated, no key identity), `None` for a
    /// missing/invalid key. Constant-time discipline: the
    /// presented value is digested once (wave 159 batch B:
    /// its length is attacker-chosen up to the header cap,
    /// and identify runs under the auth-pair lock), every
    /// configured digest is compared with `ct_eq`, and
    /// there is no early exit on a match — the first match
    /// wins (duplicate configured keys share one
    /// identity/slot), but timing does not reveal which
    /// position matched.
    pub fn identify(&self, presented: Option<&str>) -> Option<Option<usize>> {
        self.identify_digest(digest_presented_key(presented))
    }

    /// [`Self::identify`] on a pre-computed presented-key
    /// digest (wave 160 batch B): callers holding the
    /// auth-pair lock digest before taking it, so a
    /// header-sized presented key hashes on the caller's
    /// own task instead of serializing every auth check
    /// (and the reload swap) behind it under the lock.
    pub fn identify_digest(&self, presented: Option<[u8; 32]>) -> Option<Option<usize>> {
        let Auth::Keys(keys) = self else {
            return Some(None); // open mode
        };
        let presented = presented?;
        let mut matched: Option<usize> = None;
        for (idx, key) in keys.iter().enumerate() {
            if ct_eq(key, &presented) && matched.is_none() {
                matched = Some(idx);
            }
        }
        matched.map(Some)
    }

    /// Constant-time check against configured keys.
    pub fn verify(&self, presented: Option<&str>) -> bool {
        self.identify(presented).is_some()
    }
}

/// True when the built bind address (`host:port` as stored at
/// startup) is loopback-only: `localhost`, a loopback IP, or a
/// bracketed loopback IPv6. Anything else — `0.0.0.0`, `::`, a LAN
/// address, or a hostname that could resolve anywhere — counts as
/// network-exposed for the auth-downgrade guard.
///
/// Mirrors the request-side `host_is_loopback` spellings
/// (wave 63 audit): a trailing dot (`localhost.`,
/// `127.0.0.1.`) and the IPv4-mapped IPv6 form
/// (`::ffff:127.0.0.1`, bracketed or bare with the port
/// appended) are loopback here too — missing them turned
/// the DNS-rebinding host guard fully off on a
/// loopback-only bind spelled either way.
pub(crate) fn bind_is_loopback(bind_addr: &str) -> bool {
    let bind_addr = bind_addr.trim();
    // Bracketed IPv6 keeps its brackets through the port
    // split; anything else splits at the last colon, which
    // also recovers a bare IPv6 host with the port appended
    // (`::ffff:127.0.0.1:20128`).
    let host = if let Some(rest) = bind_addr.strip_prefix('[') {
        rest.split_once(']').map_or(rest, |(inside, _)| inside)
    } else {
        bind_addr.rsplit_once(':').map_or(bind_addr, |(h, _port)| h)
    };
    // A trailing dot is insignificant in DNS.
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if host == "localhost" || host.ends_with(".localhost") {
        return true;
    }
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(v4)) => v4.is_loopback(),
        Ok(std::net::IpAddr::V6(v6)) => {
            v6.is_loopback()
                || v6
                    .to_ipv4_mapped()
                    .or_else(|| v6.to_ipv4())
                    .is_some_and(|v4| v4.is_loopback())
        }
        Err(_) => false,
    }
}

/// Digest a presented key once, outside any lock (wave
/// 160 batch B; see [`Auth::identify_digest`]).
fn digest_presented_key(presented: Option<&str>) -> Option<[u8; 32]> {
    use sha2::{Digest, Sha256};
    presented.map(|p| Sha256::digest(p.as_bytes()).into())
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    // No early return on length mismatch: fold over the longer input with
    // zero padding and combine the length difference into the accumulator,
    // so the comparison work does not short-circuit on length alone. The
    // accumulator is usize-wide so a length delta can never alias to zero.
    let mut diff = a.len() ^ b.len();
    for i in 0..a.len().max(b.len()) {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= usize::from(x ^ y);
    }
    diff == 0
}

/// Authentication-failure counters, one atomic per surface.
/// The surface names are the fixed vocabulary every caller
/// passes to [`AppState::note_failed_auth`]; an unknown name is
/// a programming error (counted nowhere, debug-asserted) rather
/// than a fifth bucket a typo could silently mint.
#[derive(Default)]
struct FailedAuthAtomics {
    inference: AtomicU64,
    anthropic: AtomicU64,
    readonly: AtomicU64,
    admin: AtomicU64,
}

impl FailedAuthAtomics {
    /// Count one failure on `surface`; returns the new
    /// all-surface total for the throttled warning.
    fn record(&self, surface: &str) -> u64 {
        let counter = match surface {
            "inference" => &self.inference,
            "anthropic" => &self.anthropic,
            "readonly" => &self.readonly,
            "admin" => &self.admin,
            other => {
                debug_assert!(false, "unknown failed-auth surface: {other}");
                return self.total();
            }
        };
        counter.fetch_add(1, Ordering::Relaxed);
        self.total()
    }

    fn total(&self) -> u64 {
        self.surface_counts()
            .iter()
            .fold(0u64, |acc, (_, count)| acc.saturating_add(*count))
    }

    fn surface_counts(&self) -> [(&'static str, u64); 4] {
        let load = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        [
            ("inference", load(&self.inference)),
            ("anthropic", load(&self.anthropic)),
            ("readonly", load(&self.readonly)),
            ("admin", load(&self.admin)),
        ]
    }
}

/// Cumulative guardrails counters since process start, as
/// reported on `GET /api/status`. Counts and kinds only.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GuardrailsCounters {
    /// Requests guardrails actually scanned.
    pub requests_scanned: u64,
    /// Scanned requests with at least one match.
    pub requests_with_matches: u64,
    /// Requests refused locally by a block action.
    pub blocked_requests: u64,
    /// PII matches replaced under the redact action.
    pub redacted_total: u64,
    pub email: u64,
    pub phone: u64,
    pub credit_card: u64,
    pub api_key: u64,
    pub iban: u64,
    pub injection: u64,
    /// Base64 `text/*` documents that could not be
    /// bounded-decoded for scanning (wave 83 batch A).
    pub unscannable_text_total: u64,
}

#[derive(Default)]
struct GuardrailsCounterAtomics {
    requests_scanned: AtomicU64,
    requests_with_matches: AtomicU64,
    blocked_requests: AtomicU64,
    redacted_total: AtomicU64,
    email: AtomicU64,
    phone: AtomicU64,
    credit_card: AtomicU64,
    api_key: AtomicU64,
    iban: AtomicU64,
    injection: AtomicU64,
    unscannable_text_total: AtomicU64,
}

impl GuardrailsCounterAtomics {
    fn record(&self, stats: &vibe_router_translate::GuardrailsStats) {
        let add = |counter: &AtomicU64, value: usize| {
            if value > 0 {
                counter.fetch_add(value as u64, Ordering::Relaxed);
            }
        };
        self.requests_scanned.fetch_add(1, Ordering::Relaxed);
        if stats.total() > 0 {
            self.requests_with_matches.fetch_add(1, Ordering::Relaxed);
        }
        if stats.blocked {
            self.blocked_requests.fetch_add(1, Ordering::Relaxed);
        }
        add(&self.redacted_total, stats.redacted);
        add(&self.email, stats.email);
        add(&self.phone, stats.phone);
        add(&self.credit_card, stats.credit_card);
        add(&self.api_key, stats.api_key);
        add(&self.iban, stats.iban);
        add(&self.injection, stats.injection);
        add(&self.unscannable_text_total, stats.unscannable_text);
    }

    fn snapshot(&self) -> GuardrailsCounters {
        let load = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        GuardrailsCounters {
            requests_scanned: load(&self.requests_scanned),
            requests_with_matches: load(&self.requests_with_matches),
            blocked_requests: load(&self.blocked_requests),
            redacted_total: load(&self.redacted_total),
            email: load(&self.email),
            phone: load(&self.phone),
            credit_card: load(&self.credit_card),
            api_key: load(&self.api_key),
            iban: load(&self.iban),
            injection: load(&self.injection),
            unscannable_text_total: load(&self.unscannable_text_total),
        }
    }
}

/// Cumulative response-healing counters since process
/// start, as reported on `GET /api/status`. Per eligible
/// string: `attempted == healed + unrepairable` (valid
/// strings are never attempted). Counts only.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HealingCounters {
    pub attempted: u64,
    pub healed: u64,
    pub unrepairable: u64,
}

#[derive(Default)]
struct HealingCounterAtomics {
    attempted: AtomicU64,
    healed: AtomicU64,
    unrepairable: AtomicU64,
}

impl HealingCounterAtomics {
    fn record(&self, stats: &vibe_router_translate::HealingStats) {
        self.attempted
            .fetch_add(stats.attempted as u64, Ordering::Relaxed);
        self.healed
            .fetch_add(stats.healed as u64, Ordering::Relaxed);
        self.unrepairable
            .fetch_add(stats.unrepairable as u64, Ordering::Relaxed);
    }

    fn snapshot(&self) -> HealingCounters {
        HealingCounters {
            attempted: self.attempted.load(Ordering::Relaxed),
            healed: self.healed.load(Ordering::Relaxed),
            unrepairable: self.unrepairable.load(Ordering::Relaxed),
        }
    }
}

/// Cumulative trace-context counters since process start,
/// as reported on `GET /api/status`. `valid` counts
/// inference requests whose inbound `traceparent`
/// validated and propagated; `invalid` counts presented
/// but malformed headers (ignored, never a 400). Absent
/// headers count neither. Counts only — no trace id ever
/// becomes a metric label.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TraceCounters {
    pub valid: u64,
    pub invalid: u64,
}

#[derive(Default)]
struct TraceCounterAtomics {
    valid: AtomicU64,
    invalid: AtomicU64,
}

impl TraceCounterAtomics {
    fn snapshot(&self) -> TraceCounters {
        TraceCounters {
            valid: self.valid.load(Ordering::Relaxed),
            invalid: self.invalid.load(Ordering::Relaxed),
        }
    }
}

/// Cumulative client-deadline counters since process start
/// (wave 72 batch B). `client_set_total` counts accepted
/// `x-vibe-deadline-ms` headers (valid syntax, operator
/// allows them) at ingress; `client_clamped_total` the
/// subset clamped to the operator budget;
/// `client_deadline_exhausted_total` walks that ended
/// terminally because the client bound ran out. Rejected
/// headers (malformed, or the operator switch off) count
/// none of them — they were never accepted deadlines.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DeadlineCounters {
    pub client_set_total: u64,
    pub client_clamped_total: u64,
    pub client_deadline_exhausted_total: u64,
}

#[derive(Default)]
struct DeadlineCounterAtomics {
    client_set_total: AtomicU64,
    client_clamped_total: AtomicU64,
    client_deadline_exhausted_total: AtomicU64,
}

impl DeadlineCounterAtomics {
    fn snapshot(&self) -> DeadlineCounters {
        DeadlineCounters {
            client_set_total: self.client_set_total.load(Ordering::Relaxed),
            client_clamped_total: self.client_clamped_total.load(Ordering::Relaxed),
            client_deadline_exhausted_total: self
                .client_deadline_exhausted_total
                .load(Ordering::Relaxed),
        }
    }
}

/// Publish a routing-identity change bracketed by cache
/// purges: purge, publish, purge (wave 40 audit A2).
///
/// Publish-then-purge alone (the wave 39 L7 order) left a
/// stale-hit window: a request starting after publication
/// but before the purge snapshotted the NEW identity and
/// could still hit an answer cached under the OLD one.
/// Purge-first alone leaves the mirror window L7 fixed: a
/// request capturing the post-purge generation and then the
/// old identity puts an old-identity answer into the
/// post-purge cache. Bracketing closes both as far as
/// ordering can: the first purge (generation bump first)
/// empties the cache before the new identity is visible, so
/// no post-publication request can hit a pre-change entry;
/// the second purge discards any put captured mid-publish
/// under the old identity. The cost is one extra purge of
/// an already-empty cache. Factored over closures so the
/// ordering itself is unit-testable.
pub(crate) fn purge_around_publish(mut purge: impl FnMut(), publish: impl FnOnce()) {
    purge();
    publish();
    purge();
}

/// Content fingerprint of a refused auth-downgrade config:
/// hash of the serialized router config (in memory only,
/// never stored or logged), so the refusal ERROR fires once
/// per file content — the watcher retries the same stamp
/// every poll — and again when the operator edits the file.
fn refused_downgrade_fingerprint(cfg: &AppConfig) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    match serde_json::to_string(&(&cfg.router, &cfg.server)) {
        Ok(text) => text.hash(&mut hasher),
        Err(_) => {
            cfg.server.api_keys.len().hash(&mut hasher);
            cfg.server.admin_keys.len().hash(&mut hasher);
        }
    }
    hasher.finish()
}

/// The admin-keys-removed reload warning, distinguishing
/// fallback onto still-keyed inference from a fully open
/// admin surface (wave 77 batch C: the old wording claimed
/// fallback even when no inference keys remained).
fn admin_keys_removed_warning(inference_keyed: bool) -> &'static str {
    if inference_keyed {
        "config reload removed all admin keys: /api/* admin routes now \
         fall back to the inference keys"
    } else {
        "config reload removed all admin keys and no inference keys \
         remain: /api/* admin routes are now OPEN"
    }
}

impl AppState {
    /// Build the whole stack from a loaded config, honoring an optional runtime
    /// profile override (the CLI `--profile` flag). Storage is constructed here
    /// as a single owner so the sync and async views never diverge.
    pub async fn build(
        cfg: &AppConfig,
        profile_override: Option<RuntimeProfile>,
    ) -> Result<Self, String> {
        let auth = Auth::from_config(cfg)?;
        let admin_auth = Auth::from_admin_config(cfg)?;
        if admin_auth.is_none() && auth.enabled() {
            tracing::warn!(
                "no server.admin_keys configured: /api/* admin routes accept the inference keys — set admin_keys to separate them"
            );
        }
        let hardware_profile = HardwareProfile::detect(profile_override);
        let health = Arc::new(HealthState::new(
            Duration::from_millis(cfg.limits.cooldown.transient_ms),
            Duration::from_millis(cfg.limits.cooldown.max_ms),
        ));
        let registry = Arc::new(Registry::from_config(cfg));
        apply_rate_limits(&health, &registry, cfg);

        // One storage owner. Portable mode hydrates into RAM once; everything
        // else is disk-backed (or in-memory when no path is configured).
        let path = cfg.storage.sqlite_path.trim();
        let sqlite = if path.is_empty() {
            Arc::new(SqliteStore::open_sync(":memory:").map_err(|e| e.to_string())?)
        } else if hardware_profile.memory_first_storage {
            Arc::new(SqliteStore::open_portable(path).map_err(|e| e.to_string())?)
        } else {
            Arc::new(SqliteStore::open_sync(path).map_err(|e| e.to_string())?)
        };
        // Raw-usage retention from config (absent = the storage
        // default of 90 days; 0 = keep forever). Applied
        // synchronously right after open, before any traffic: the
        // writer's first prune check is shortly after open (60s),
        // so it never races this.
        sqlite.set_usage_retention_days(Some(
            cfg.storage
                .usage_retention_days
                .unwrap_or(vibe_router_storage::DEFAULT_USAGE_RETENTION_DAYS),
        ));
        let store: Arc<dyn Store> = sqlite.clone();
        let backend: Arc<dyn StorageBackend> = sqlite.clone();

        // Restore runtime-authored state so the dashboard survives
        // restarts. A storage failure here fails startup loudly:
        // coming up healthy with every runtime provider/combo/alias/
        // proxy silently vanished is strictly worse than not coming
        // up — the operator would debug routing, not storage.
        restore_runtime_state(&registry, &store, &backend).await?;
        if cfg.server.auto_discover_proxies {
            registry.proxies().auto_discover_local_proxies();
        }
        let budget = Arc::new(DailyBudget::new(cfg.limits.daily_budget_micros));
        let allow_local_upstreams = Arc::new(AtomicBool::new(cfg.server.allow_local_upstreams));
        let affinity = Arc::new(AffinityStore::new(cfg.strategy.affinity.max_entries));
        let rotation = Arc::new(ComboRotationStore::new());
        // Created before the router: the transport reports
        // provider transitions (key retired, pool exhausted)
        // into this sink, and the same Arc serves budget
        // alerts and the admin test ping.
        let alerts = crate::alerts::AlertSink::new(cfg.alerts.clone());
        let router = Arc::new(build_router(
            cfg,
            registry.clone(),
            health.clone(),
            budget.clone(),
            allow_local_upstreams.clone(),
            affinity.clone(),
            rotation.clone(),
            alerts.clone(),
        ));

        // An explicit `cache.max_memory_mb` always wins; `None` defers to
        // the hardware profile (e.g. 4 MB on VPS, 256 MB on workstation).
        let cache_mb = cfg
            .cache
            .max_memory_mb
            .unwrap_or(hardware_profile.cache_capacity_mb);
        let concurrency = ConcurrencyGate::with_byte_limit(
            effective_max_concurrent_requests(cfg, &hardware_profile),
            Some(effective_max_concurrent_body_units(cfg, &hardware_profile)),
        );
        let connections = ConcurrencyGate::new(effective_max_connections(cfg, &hardware_profile));
        warn_if_connection_cap_starves(cfg, &hardware_profile);
        let cache = Arc::new(vibe_router_cache::PromptCache::new(
            // Saturate: an absurd max_memory_mb must not wrap
            // into a tiny cache (or panic in debug builds).
            cache_mb.saturating_mul(1024 * 1024),
            Duration::from_secs(cfg.cache.ttl_seconds),
        ));

        let per_key = PerKeyGate::new(cfg.limits.per_api_key, auth.key_count());
        let state = Self {
            router: RwLock::new(router),
            registry,
            health,
            store,
            backend,
            sqlite,
            auth_pair: Mutex::new(AuthPair {
                inference: auth,
                admin: admin_auth,
                connect_key_env: connect_key_env_name(cfg),
                per_key,
                allow_open_non_loopback: cfg.server.allow_open_non_loopback,
            }),
            declared_rates_refresh: Mutex::new(()),
            refused_downgrade_logged: Mutex::new(None),
            bind_addr: cfg.bind_addr(),
            bound_addrs: RwLock::new(Vec::new()),
            endpoint_url: cfg.endpoint_url(),
            endpoint_warning: cfg.endpoint_warning(),
            config_path: None,
            roles: RwLock::new(cfg.roles.clone()),
            cache,
            affinity,
            rotation,
            cache_enabled: AtomicBool::new(cfg.cache.enabled),
            stream_cache_enabled: AtomicBool::new(cfg.cache.stream_cache),
            cache_partition_by_client_key: AtomicBool::new(cfg.cache.partition_by_client_key),
            caveman_state: AtomicU8::new(pack_caveman(&cfg.caveman)),
            caveman_prompt: RwLock::new(cfg.caveman.prompt.clone()),
            rtk: RwLock::new(cfg.rtk.clone()),
            rtk_saved_total: AtomicU64::new(0),
            guardrails: RwLock::new(cfg.guardrails.clone()),
            cors_allowed_origins: RwLock::new(cfg.server.cors_allowed_origins.clone()),
            guardrails_counters: GuardrailsCounterAtomics::default(),
            response_healing_enabled: AtomicBool::new(cfg.response_healing.enabled),
            response_healing_counters: HealingCounterAtomics::default(),
            trace_context_enabled: AtomicBool::new(cfg.trace_context.enabled),
            trace_context_counters: TraceCounterAtomics::default(),
            deadline_counters: DeadlineCounterAtomics::default(),
            record_request_tags: AtomicBool::new(cfg.usage.record_request_tags),
            tagged_requests_total: AtomicU64::new(0),
            stream_early_commit_ms: AtomicU64::new(
                cfg.strategy.stream_early_commit_ms.unwrap_or(0),
            ),
            body_read_timeout_ms: AtomicU64::new(cfg.server.body_read_timeout_ms),
            concurrency,
            connections,
            cache_built_ttl_seconds: cfg.cache.ttl_seconds,
            cache_built_capacity_mb: cache_mb,
            restart_only: RestartOnlyConfig::from_config(cfg),
            hardware_profile,
            allow_local_upstreams,
            budget,
            alerts,
            measured_stats_feed_enabled: AtomicBool::new(true),
            deferred_records: Arc::new(tokio::sync::Semaphore::new(MAX_DEFERRED_RECORDS)),
            deferred_records_dropped: AtomicU64::new(0),
            failed_auth: FailedAuthAtomics::default(),
            admin_mutations: Arc::new(tokio::sync::Mutex::new(())),
            admin_store_timeout: STORAGE_READ_TIMEOUT,
            swap_segment_timeout: STORAGE_READ_TIMEOUT.saturating_mul(6),
            started_at_unix: now_unix_secs().max(0) as u64,
            draining: AtomicBool::new(false),
            readiness_cache: ReadinessCache::new(),
            aggregates_cache: FlightCache::with_max_stale_age(Duration::from_secs(
                EVIDENCE_SEED_AGGREGATES_MAX_AGE_SECS as u64,
            )),
            proven_cache: FlightCache::with_max_stale_age(Duration::from_secs(
                EVIDENCE_SEED_PROVEN_MAX_AGE_SECS as u64,
            )),
            costs_cache: FlightCache::with_max_stale_age(Duration::from_secs(600)),
            totals_cache: FlightCache::with_max_stale_age(Duration::from_secs(600)),
            daily_caches: Mutex::new(DailyCaches::new()),
            usage_scan_gate: Arc::new(tokio::sync::Semaphore::new(1)),
            provider_list_gate: Arc::new(tokio::sync::Semaphore::new(1)),
            daily_scan_gate: Arc::new(tokio::sync::Semaphore::new(1)),
            assignment_flight: AssignmentFlight::new(),
            models_flight: ModelsFlight::new(),
            admin_flights: std::array::from_fn(|_| {
                AdminFlight::with_ttl_wait_bound(Duration::ZERO, PAYLOAD_FLIGHT_WAIT_BOUND)
            }),
            assignment_generation: Arc::new(AtomicU64::new(0)),
            last_evidence_save_unix: AtomicU64::new(0),
            catalog_replay_pending: AtomicBool::new(false),
            catalog_replay_pending_since: Mutex::new(None),
        };
        // Stated prices must price usage from the first request:
        // config and restored runtime declarations are already in
        // the registry at this point.
        state.refresh_declared_rates();
        // Persisted operator rates judge beside declared
        // prices under a price ceiling from the first
        // request, exactly as they price usage.
        state.refresh_persisted_rates();
        // Seed the evidence caches from the persisted
        // snapshot (wave 97 batch B): the first
        // assignment/models poll after a restart serves
        // the seeded aggregates/proven stale immediately
        // while the boot warm refreshes them, instead of
        // paying the cold bound or flipping readiness to
        // `evidence_unavailable`. Non-fatal: a missing,
        // corrupt, or too-old snapshot cold-scans exactly
        // as before.
        match state.backend.get_evidence_snapshot().await {
            Ok(Some(snapshot)) => {
                state.seed_evidence_snapshot(&snapshot);
            }
            Ok(None) => {}
            Err(e) => {
                tracing::warn!("evidence snapshot load failed, cold evidence: {e}");
            }
        }
        Ok(state)
    }
}

/// Restore runtime-authored combos, providers, aliases, and proxies
/// from storage into the registry. Every read propagates its error:
/// an empty restore caused by a storage failure must never look like
/// "nothing was stored". Batched: one registry rebuild for the whole
/// restore instead of one per combo/provider/alias.
async fn restore_runtime_state(
    registry: &Registry,
    store: &Arc<dyn Store>,
    backend: &Arc<dyn StorageBackend>,
) -> Result<(), String> {
    let restore_batch = registry.batch();
    for rc in store
        .list_combos()
        .map_err(|e| format!("restoring runtime combos: {e}"))?
    {
        // A stored strategy that no longer parses (hand-edited
        // store) warns loudly and routes fallback; it must
        // not fail startup and take every other combo down.
        let strategy =
            match vibe_router_core::ComboStrategy::parse(rc.strategy.as_deref(), rc.sticky_limit) {
                Ok(strategy) => strategy,
                Err(detail) => {
                    tracing::warn!(
                        combo = %rc.name,
                        "stored combo strategy is invalid ({detail}); routing fallback"
                    );
                    Default::default()
                }
            };
        registry.set_runtime_combo(vibe_router_core::Combo {
            name: rc.name,
            description: rc.description,
            models: rc.models,
            strategy,
        });
    }
    for rp in store
        .list_providers()
        .map_err(|e| format!("restoring runtime providers: {e}"))?
    {
        // Disabled providers stay stored but unregistered:
        // restoring them would resurrect routing the operator
        // explicitly turned off.
        if rp.enabled == Some(false) {
            tracing::info!(provider = %rp.id, "runtime provider disabled; not restored");
            // Remember the disable, not just the absence: a
            // later catalog sync / discovery pass must not
            // re-register this id anonymously.
            registry.set_provider_disabled(&rp.id, true);
            continue;
        }
        let p_cfg = provider_from_runtime(&rp);
        registry.set_runtime_provider(vibe_router_providers::build_provider(&p_cfg));
    }
    for (alias, target) in backend
        .get_aliases()
        .await
        .map_err(|e| format!("restoring aliases: {e}"))?
    {
        registry.set_alias(alias, target);
    }
    drop(restore_batch);
    for pr in backend
        .get_proxies()
        .await
        .map_err(|e| format!("restoring proxies: {e}"))?
    {
        registry.proxies().add(proxy_entry_from_record(&pr));
    }
    Ok(())
}

/// Pack `[caveman]` enabled+level into one byte (see
/// `AppState::caveman_state`).
fn pack_caveman(cfg: &CavemanConfig) -> u8 {
    let level = match cfg.level {
        CavemanLevel::Light => 0,
        CavemanLevel::Medium => 1,
        CavemanLevel::Full => 2,
    };
    level | if cfg.enabled { 0b100 } else { 0 }
}

impl AppState {
    pub fn with_config_path(mut self, path: Option<String>) -> Self {
        self.config_path = path;
        self
    }

    pub fn router(&self) -> Arc<AppRouter> {
        self.router.read().clone()
    }

    /// Mark shutdown drain as begun. Called by the serve
    /// loop the moment Ctrl-C / SIGTERM resolves, before
    /// connections drain; one-way, idempotent.
    pub fn begin_drain(&self) {
        self.draining.store(true, Ordering::Relaxed);
    }

    /// Whether shutdown drain has begun (readiness probe).
    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::Relaxed)
    }

    /// Storage-ready verdict for `GET /health/ready`,
    /// through the brief single-flight verdict cache
    /// (wave 92 batch B; see [`ReadinessCache`]).
    pub async fn storage_ready(&self, timeout: Duration) -> bool {
        let backend = self.backend.clone();
        self.readiness_cache
            .storage_ok(timeout, move || async move {
                // Ping deadline from claim (wave 112
                // batch B): a ping queued behind a
                // saturated pool past the flight cap
                // skips its stat/query; the watcher
                // would discard the verdict anyway.
                let deadline = Instant::now() + STORAGE_FLIGHT_CAP;
                backend.ping_by(deadline).await.is_ok()
            })
            .await
    }

    /// Whether inference keys are configured. Read from the same
    /// auth-pair snapshot every other auth verdict uses, so a
    /// reload can never pair one config's inference keys with
    /// another config's admin keys.
    pub fn inference_auth_enabled(&self) -> bool {
        self.auth_pair.lock().inference.enabled()
    }

    /// Whether this config generation opted in to serving
    /// open on a non-loopback bind
    /// (`server.allow_open_non_loopback`).
    pub fn allow_open_non_loopback(&self) -> bool {
        self.auth_pair.lock().allow_open_non_loopback
    }

    /// Record the actual listener addresses `serve_many`
    /// bound, for the reload auth guard (see `bound_addrs`).
    pub(crate) fn record_bound_addrs(&self, addrs: &[std::net::SocketAddr]) {
        *self.bound_addrs.write() = addrs.to_vec();
    }

    /// True when serving is (or, before `serve_many` records
    /// the listeners, would be) reachable beyond loopback:
    /// any recorded listener is non-loopback, else the
    /// configured bind host is judged. Shared by the reload
    /// auth guard and the DNS-rebinding host guard (wave 81
    /// batch B: a hostname resolving only to loopback must
    /// not disable the host guard by its spelling).
    pub(crate) fn bound_beyond_loopback(&self) -> bool {
        let addrs = self.bound_addrs.read();
        if addrs.is_empty() {
            !bind_is_loopback(&self.bind_addr)
        } else {
            addrs.iter().any(|addr| !addr.ip().is_loopback())
        }
    }

    /// `(inference keys configured, admin keys configured)` from
    /// one auth-pair snapshot.
    pub fn auth_flags(&self) -> (bool, bool) {
        let pair = self.auth_pair.lock();
        (pair.inference.enabled(), pair.admin.is_some())
    }

    /// Inference-surface verdict for a presented key.
    pub fn verify_inference_auth(&self, presented: Option<&str>) -> bool {
        let digest = digest_presented_key(presented);
        self.auth_pair
            .lock()
            .inference
            .identify_digest(digest)
            .is_some()
    }

    /// Inference identity for a presented key, with the
    /// per-key gate of the same config generation: `None` =
    /// unauthenticated; `Some((identity, gate))` with
    /// `identity.slot` the first matching key's slot in
    /// `gate` (`None` = open mode) and
    /// `identity.affinity_salt` the truncated hash of the
    /// presented material (`None` in open mode). One lock,
    /// so index and slots can never come from different
    /// generations across a reload. The salt is derived
    /// only after a match — an unmatched presented value is
    /// never hashed into any state.
    pub fn identify_inference(
        &self,
        presented: Option<&str>,
    ) -> Option<(InferenceIdentity, Arc<PerKeyGate>)> {
        // Digest (and, after a match, the affinity salt
        // hash) outside the pair lock (wave 160 batch B).
        let digest = digest_presented_key(presented);
        let (slot, per_key) = {
            let pair = self.auth_pair.lock();
            let slot = pair.inference.identify_digest(digest)?;
            (slot, pair.per_key.clone())
        };
        let affinity_salt = match (slot, presented) {
            (Some(_), Some(key)) => Some(vibe_router_cache::affinity_client_salt(key)),
            _ => None,
        };
        Some((
            InferenceIdentity {
                slot,
                affinity_salt,
            },
            per_key,
        ))
    }

    /// `(caps, aggregate rejected_total)` for
    /// `limits.per_api_key`, for `GET /api/status`. Caps are
    /// `None` when the table is absent. Aggregate only.
    pub fn per_api_key_snapshot(&self) -> (Option<PerApiKeyConfig>, u64) {
        self.auth_pair.lock().per_key.snapshot()
    }

    /// Admin-surface verdict: the admin keys when configured,
    /// otherwise the inference keys (the single-key dashboard
    /// fallback). Both halves come from one auth-pair snapshot —
    /// pairing a new inference key set with the previous
    /// config's absent admin keys would briefly grant admin
    /// access to an inference-only key.
    pub fn verify_admin_auth(&self, presented: Option<&str>) -> bool {
        let digest = digest_presented_key(presented);
        let pair = self.auth_pair.lock();
        match &pair.admin {
            Some(admin) => admin.identify_digest(digest).is_some(),
            None => pair.inference.identify_digest(digest).is_some(),
        }
    }

    /// Read-only-surface verdict: either key set, from one
    /// auth-pair snapshot.
    pub fn verify_readonly_auth(&self, presented: Option<&str>) -> bool {
        // One digest for both key sets, computed before
        // the lock (wave 160 batch B: it hashed twice
        // under the lock).
        let digest = digest_presented_key(presented);
        let pair = self.auth_pair.lock();
        pair.inference.identify_digest(digest).is_some()
            || pair
                .admin
                .as_ref()
                .is_some_and(|admin| admin.identify_digest(digest).is_some())
    }

    pub fn allow_local_upstreams(&self) -> bool {
        self.allow_local_upstreams.load(Ordering::Relaxed)
    }

    /// Whether the prompt cache is consulted (`[cache] enabled`,
    /// reload-updated).
    pub fn cache_enabled(&self) -> bool {
        self.cache_enabled.load(Ordering::Relaxed)
    }

    /// Whether streaming responses may be cached
    /// (`[cache] stream_cache`, reload-updated).
    pub fn stream_cache_enabled(&self) -> bool {
        self.stream_cache_enabled.load(Ordering::Relaxed)
    }

    /// Whether cache entries partition per presenting client
    /// key (`[cache] partition_by_client_key`, reload-updated).
    pub fn cache_partition_by_client_key(&self) -> bool {
        self.cache_partition_by_client_key.load(Ordering::Relaxed)
    }

    /// `(enabled, level)` from `[caveman]`, one atomic load so the
    /// pair always comes from a single config generation.
    pub fn caveman_snapshot(&self) -> (bool, CavemanLevel) {
        let packed = self.caveman_state.load(Ordering::Relaxed);
        let level = match packed & 0b011 {
            0 => CavemanLevel::Light,
            2 => CavemanLevel::Full,
            _ => CavemanLevel::Medium,
        };
        (packed & 0b100 != 0, level)
    }

    /// The directive text for `level`: the reloaded
    /// `caveman.prompt` override when set, else the built-in.
    pub fn caveman_directive(&self, level: CavemanLevel) -> String {
        CavemanConfig {
            enabled: true,
            level,
            prompt: self.caveman_prompt.read().clone(),
        }
        .directive(level)
    }

    /// The `[rtk]` config as one snapshot (reload-updated).
    pub fn rtk_snapshot(&self) -> RtkConfig {
        self.rtk.read().clone()
    }

    /// Book one request's exact RTK saving into the cumulative
    /// since-start total reported on `GET /api/status`.
    pub fn record_rtk_saved(&self, saved_bytes: u64) {
        if saved_bytes > 0 {
            self.rtk_saved_total
                .fetch_add(saved_bytes, Ordering::Relaxed);
        }
    }

    /// Cumulative RTK saved bytes since process start.
    pub fn rtk_saved_total(&self) -> u64 {
        self.rtk_saved_total.load(Ordering::Relaxed)
    }

    /// The `[guardrails]` config as one snapshot
    /// (reload-updated).
    pub fn guardrails_snapshot(&self) -> GuardrailsConfig {
        self.guardrails.read().clone()
    }

    /// The normalized CORS origin allowlist snapshot
    /// (`server.cors_allowed_origins`); empty means CORS off.
    pub fn cors_allowed_origins(&self) -> Vec<String> {
        self.cors_allowed_origins.read().clone()
    }

    /// Book one scanned request into the cumulative guardrails
    /// counters reported on `GET /api/status`. Called once per
    /// request guardrails actually applied to (cache hits and
    /// blocked requests included — the scan ran before the
    /// cache key either way). Counts and kinds only.
    pub fn record_guardrails(&self, stats: &vibe_router_translate::GuardrailsStats) {
        self.guardrails_counters.record(stats);
    }

    /// Cumulative guardrails counters since process start.
    pub fn guardrails_counters(&self) -> GuardrailsCounters {
        self.guardrails_counters.snapshot()
    }

    /// The `[response_healing] enabled` operator default
    /// (reload-updated); a per-request header / body plugin
    /// overrides it either way.
    pub fn response_healing_enabled(&self) -> bool {
        self.response_healing_enabled.load(Ordering::Relaxed)
    }

    /// Book one healed answer's stats into the cumulative
    /// counters reported on `GET /api/status`. Called once
    /// per opted-in non-streaming answer. Counts only —
    /// healed content is never recorded.
    pub fn record_response_healing(&self, stats: &vibe_router_translate::HealingStats) {
        self.response_healing_counters.record(stats);
    }

    /// Cumulative response-healing counters since process
    /// start.
    pub fn response_healing_counters(&self) -> HealingCounters {
        self.response_healing_counters.snapshot()
    }

    /// Whether W3C trace-context propagation is on
    /// (`[trace_context] enabled`, reload-updated).
    pub fn trace_context_enabled(&self) -> bool {
        self.trace_context_enabled.load(Ordering::Relaxed)
    }

    /// Book one presented `traceparent` verdict into the
    /// cumulative counters reported on `GET /api/status`.
    /// Called once per inference request that presented
    /// the header while propagation is enabled.
    pub fn record_trace_context(&self, valid: bool) {
        let counter = if valid {
            &self.trace_context_counters.valid
        } else {
            &self.trace_context_counters.invalid
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }

    /// Cumulative trace-context counters since process
    /// start.
    pub fn trace_context_counters(&self) -> TraceCounters {
        self.trace_context_counters.snapshot()
    }

    /// Book one accepted `x-vibe-deadline-ms` header at
    /// ingress (valid syntax, operator allows client
    /// deadlines), noting whether it clamped to the
    /// operator budget. Called once per inference request
    /// that presented an accepted header.
    pub fn record_client_deadline(&self, clamped: bool) {
        self.deadline_counters
            .client_set_total
            .fetch_add(1, Ordering::Relaxed);
        if clamped {
            self.deadline_counters
                .client_clamped_total
                .fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Book one walk the client deadline terminally
    /// exhausted (the route explanation's
    /// `deadline_exhausted` on a terminal error). Called
    /// once per such request, by the handler that owns
    /// the terminal booking (the early-commit route task
    /// books its own).
    pub fn record_client_deadline_exhausted(&self) {
        self.deadline_counters
            .client_deadline_exhausted_total
            .fetch_add(1, Ordering::Relaxed);
    }

    /// Cumulative client-deadline counters since process
    /// start.
    pub fn deadline_counters(&self) -> DeadlineCounters {
        self.deadline_counters.snapshot()
    }

    /// Whether client-stated request tags are recorded
    /// (`usage.record_request_tags`, reload-updated).
    pub fn record_request_tags(&self) -> bool {
        self.record_request_tags.load(Ordering::Relaxed)
    }

    /// Book one authenticated inference outcome that
    /// carried valid recorded request tags. Called once
    /// per such request by the ingress middleware (the
    /// deadline/trace counter scope: unauthenticated,
    /// wrong-method, and preflight presentations never
    /// move it).
    pub fn record_tagged_request(&self) {
        self.tagged_requests_total.fetch_add(1, Ordering::Relaxed);
    }

    /// Cumulative tagged-request count since process
    /// start.
    pub fn tagged_requests_total(&self) -> u64 {
        self.tagged_requests_total.load(Ordering::Relaxed)
    }

    /// How connection snippets refer to the inference key: the
    /// configured `api_key_env` reference when one exists, a
    /// placeholder when literal keys are configured, open mode
    /// otherwise. Never a literal secret, never the admin key.
    pub fn connect_key_ref(&self) -> KeyRef {
        let pair = self.auth_pair.lock();
        match &pair.connect_key_env {
            Some(name) => KeyRef::Env(name.clone()),
            None if pair.inference.enabled() => KeyRef::Placeholder,
            None => KeyRef::Open,
        }
    }

    /// Pre-header stream early-commit grace, when opted in
    /// (`strategy.stream_early_commit_ms`); `None` = headers wait
    /// for routing to resolve (exact status codes).
    pub fn stream_early_commit(&self) -> Option<Duration> {
        match self.stream_early_commit_ms.load(Ordering::Relaxed) {
            0 => None,
            ms => Some(Duration::from_millis(ms)),
        }
    }

    /// Deadline for collecting one request body
    /// (`server.body_read_timeout_ms`, reload-updated). Bounds
    /// body collection only; response streaming is never timed
    /// by it.
    pub fn body_read_timeout(&self) -> Duration {
        Duration::from_millis(self.body_read_timeout_ms.load(Ordering::Relaxed))
    }

    /// Purge the prompt cache iff the registry's routing identity
    /// changed since `before` (a fingerprint taken before a catalog
    /// sync / discovery pass). Identity-preserving syncs — the
    /// common case, and every measured-stats refeed — keep the
    /// cache warm; an identity change (provider endpoint/format,
    /// combo members, alias target) invalidates answers produced
    /// under the old routing.
    ///
    /// The assignment generation bumps on every applied
    /// pass, identity change or not (wave 148 batch B):
    /// advertised metadata the fingerprint deliberately
    /// excludes (tier, quality score/source, display
    /// name, stated limits) is exactly what assignment
    /// ranks and models states, so a feed dropping a
    /// model's tier while the model stays left the TTL
    /// payload answering the stale tier claim inside
    /// the TTL, and stale-serving under saturation
    /// could extend it well past. The bump costs one
    /// recompute per applied pass; the prompt cache
    /// still purges only on identity change.
    pub fn purge_cache_on_identity_change(&self, before: &str) {
        if self.registry.identity_fingerprint() != before {
            self.cache.purge();
            tracing::info!("routing identity changed; prompt cache purged");
        }
        // After the mutation, like every generation
        // bump (wave 95 batch B).
        self.bump_assignment_generation();
    }

    /// Refresh the cached daily-spend total if stale. Called before
    /// routing so the budget gate answers from current recorded
    /// spend; throttled inside to one storage read per interval.
    pub async fn refresh_budget(&self) {
        self.budget.refresh(&self.backend).await;
        self.check_budget_alerts();
    }

    /// Evaluate the daily-budget alert events against the
    /// cached spend snapshot. Cheap and non-blocking (the
    /// sink queues off the request path); called after a
    /// budget refresh and after priced spend is noted, the
    /// two moments the cached total can cross a line.
    pub fn check_budget_alerts(&self) {
        if let Some(snap) = self.budget.snapshot() {
            if let Some(spent) = snap.spent_today_micros {
                // The snapshot's own day, never a recomputed
                // "today": across UTC midnight the spend and
                // the alert scope must stay the same day
                // (wave 55 audit A3).
                self.alerts
                    .check_budget(snap.cap_micros, spent, snap.day_start);
            }
        }
    }

    /// Push the registry's stated `price_micros` (concrete models
    /// only — combos and aliases price through their members) into
    /// the storage owner's declared-rates map, so a price the
    /// operator stated in config, the catalog, or a runtime provider
    /// actually prices recorded usage and feeds the daily budget.
    /// Called on build, on config reload, after a catalog sync or
    /// discovery reconcile, and after runtime provider edits.
    pub fn refresh_declared_rates(&self) {
        // List + build + set under one lock (see the field
        // docs): the last refresher to run lists a registry at
        // least as new as every completed refresh's mutation,
        // so no stale map can land after a fresher one.
        let _serialized = self.declared_rates_refresh.lock();
        let mut declared: HashMap<String, Rates> = HashMap::new();
        for info in self.registry.list() {
            if info.owned_by == "combo" || info.owned_by == "alias" {
                continue;
            }
            if let Some(price) = info.price_micros {
                // First declaration wins on a duplicate id, matching
                // declared-spec resolution. `price_micros` carries
                // no cache split (its wire shape is unchanged), so
                // cache rates stay unstated and pricing applies
                // the documented 0.1x / 1.25x prompt-rate
                // multipliers to cache-read / cache-creation tokens.
                declared.entry(info.id).or_insert(Rates {
                    prompt_micros: price.prompt,
                    completion_micros: price.completion,
                    ..Default::default()
                });
            }
        }
        self.sqlite.set_declared_rates(declared);
    }

    /// Push the storage owner's explicitly persisted
    /// operator rates into the registry, so the
    /// price-ceiling gate judges declared + persisted
    /// (wave 41 audit: it judged declared alone, and a
    /// persisted rate could price a candidate over the
    /// ceiling — or price a free/subscription/unknown one
    /// at all — and still serve). Called on build and
    /// after every rate set/delete. Frontier estimates are
    /// not in the persisted snapshot and stay unjudged.
    pub fn refresh_persisted_rates(&self) {
        let rates = self
            .sqlite
            .persisted_rates_snapshot()
            .iter()
            .map(|(model, rate)| {
                (
                    model.clone(),
                    vibe_router_core::PersistedRate {
                        prompt_micros: rate.prompt_micros,
                        completion_micros: rate.completion_micros,
                        cache_read_micros: rate.cache_read_micros,
                        cache_creation_micros: rate.cache_creation_micros,
                        image_micros: rate.image_micros,
                        speech_char_micros: rate.speech_char_micros,
                        transcription_second_micros: rate.transcription_second_micros,
                        search_unit_micros: rate.search_unit_micros,
                    },
                )
            })
            .collect();
        self.registry.set_persisted_rates(rates);
    }

    /// Record one request exactly once, priced by the storage owner. Returns
    /// the stored cost in micro-dollars for telemetry headers, or
    /// `None` when the cost is unknown — unpriced (tokens consumed,
    /// no rate) or storage failed — never a fabricated $0, which
    /// would also undercount the daily budget (wave 33 audit M2).
    /// A cache hit's true zero stays `Some(0)`. The priced cost is
    /// folded into the daily-budget cache so the gate sees this
    /// spend on the next request, not at the next refresh; an
    /// unknown cost counts against the budget gauge's honesty
    /// label instead.
    pub async fn record_usage(&self, rec: UsageRecord) -> Option<u64> {
        match self.backend.record_usage(&rec).await {
            Ok(cost) => {
                match cost {
                    Some(cost) => {
                        self.budget.note_spend(cost);
                        self.check_budget_alerts();
                    }
                    None => self.budget.note_unknown_spend(),
                }
                // Totals/daily serve their TTL snapshots and
                // lag this row by up to the TTL (wave 91
                // batch B, stated in the README): no
                // per-record invalidation, which rescanned
                // on every poll under traffic.
                cost
            }
            Err(e) => {
                self.budget.note_unknown_spend();
                tracing::error!(
                    error = %e,
                    model = %rec.served_model,
                    "usage record failed; cost unknown, daily-budget cache not credited"
                );
                None
            }
        }
    }

    /// Record a usage row off the response path, bounded.
    ///
    /// For records whose response carries no priced cost — cache
    /// hits (cost header hardcoded 0), routed errors (no cost
    /// header), and client-disconnect 499s (zero-cost, booked
    /// from drop guards that cannot await) — awaiting storage
    /// only adds store latency (or a
    /// wedged store's hang) to a response that is already fully
    /// determined. The record spawns instead; at most
    /// [`MAX_DEFERRED_RECORDS`] may be in flight, beyond which
    /// the record is dropped with a throttled warning rather
    /// than queueing tasks without bound under storage failure.
    /// A spawned record runs exactly once, priced and folded
    /// into the budget cache exactly like an awaited one.
    /// Non-streaming success keeps the awaited
    /// [`AppState::record_usage`]: its cost header needs the
    /// priced figure. Must be called from within the tokio
    /// runtime (it spawns); both call sites are request handlers.
    pub fn record_usage_deferred(self: &Arc<Self>, rec: UsageRecord) {
        let permit = match self.deferred_records.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                let dropped = self
                    .deferred_records_dropped
                    .fetch_add(1, Ordering::Relaxed)
                    + 1;
                if dropped == 1 || dropped % 100 == 0 {
                    tracing::warn!(
                        dropped,
                        bound = MAX_DEFERRED_RECORDS,
                        "deferred usage records at bound (storage slow or wedged?); dropping deferred rows"
                    );
                }
                return;
            }
        };
        let state = self.clone();
        tokio::spawn(async move {
            let _permit = permit;
            state.record_usage(rec).await;
        });
    }

    /// Shutdown barrier for deferred usage records: wait until
    /// every spawned cache-hit/error/disconnect record has landed.
    ///
    /// Acquiring all [`MAX_DEFERRED_RECORDS`] permits succeeds
    /// only when none are held by an in-flight record, so the
    /// semaphore itself is the drain counter — no separate
    /// bookkeeping to drift. Callers must stop producers first
    /// (the CLI calls this after the connection drain, before
    /// the snapshot sync / writer flush): a record spawned
    /// after the barrier returns is not covered, and one
    /// spawned while it waits can delay it to the timeout.
    /// The permits are released on return. `Err` describes the
    /// failure for the caller's shutdown-failures list; the
    /// in-flight records are not aborted.
    pub async fn drain_deferred_records(&self, timeout: Duration) -> Result<(), String> {
        match tokio::time::timeout(
            timeout,
            self.deferred_records
                .clone()
                .acquire_many_owned(MAX_DEFERRED_RECORDS as u32),
        )
        .await
        {
            Ok(Ok(_permits)) => Ok(()),
            Ok(Err(_)) => Err("deferred usage record semaphore closed before drain".to_string()),
            Err(_) => Err(format!(
                "deferred usage records did not drain within {timeout:?}; \
                 deferred rows may be lost"
            )),
        }
    }

    /// Test observability for the deferred-record bound: the
    /// semaphore itself (so a test can saturate it) and the
    /// dropped-at-bound count.
    #[cfg(test)]
    pub(crate) fn deferred_records_semaphore(&self) -> Arc<tokio::sync::Semaphore> {
        self.deferred_records.clone()
    }

    /// Deferred usage records dropped at the bound since
    /// process start, for `GET /api/metrics`.
    pub(crate) fn deferred_records_dropped_total(&self) -> u64 {
        self.deferred_records_dropped.load(Ordering::Relaxed)
    }

    /// Count one authentication failure on `surface`
    /// (`"inference"`, `"anthropic"`, `"readonly"`, `"admin"`),
    /// with a throttled warning — the first failure and every
    /// 100th — so credential probing is visible in logs without
    /// a log flood under attack. The presented key is never
    /// received here, let alone logged. Visibility only: no
    /// lockout, no delay.
    pub fn note_failed_auth(&self, surface: &'static str) {
        let total = self.failed_auth.record(surface);
        if total == 1 || total % 100 == 0 {
            tracing::warn!(
                surface,
                failed_total = total,
                "authentication failed (missing or invalid API key); \
                 counted on /api/status as auth.failed_total"
            );
        }
    }

    /// Authentication failures since process start across every
    /// surface, for `GET /api/status` (`auth.failed_total`).
    /// Derived as the sum of the per-surface atomics, so the
    /// total and the `GET /api/metrics` surface split can never
    /// disagree.
    pub fn failed_auth_total(&self) -> u64 {
        self.failed_auth.total()
    }

    /// Authentication failures since process start per surface,
    /// in fixed order, for `GET /api/metrics`.
    pub(crate) fn failed_auth_surface_counts(&self) -> [(&'static str, u64); 4] {
        self.failed_auth.surface_counts()
    }

    /// Offer measured aggregates to the registry for auto-combo
    /// member ordering and combo latency ordering. One conversion
    /// shared by every feed (`GET /v1/models`,
    /// `GET /v1/assignment`, the periodic background refresh) so
    /// the surfaces cannot drift. Throttled inside the registry.
    pub fn feed_measured_stats(&self, aggregates: &HashMap<String, ModelUsageAggregate>) {
        // Claim the feed slot before converting (wave 92
        // batch B): polls inside the registry's 60s window
        // used to clone/convert the whole aggregates map
        // only for the refresh to discard it, and the
        // advisory check let a concurrent herd all convert
        // before any feed stamped the throttle.
        let Some(claim) = self.registry.try_claim_measured_stats_feed() else {
            return;
        };
        self.feed_measured_stats_claimed(aggregates, claim);
    }

    /// Convert + feed for a slot already claimed with
    /// `try_claim_measured_stats_feed` (the deferred path
    /// claims before spawning; the claim stamp lets a
    /// superseded queued feed skip, wave 112 batch B).
    fn feed_measured_stats_claimed(
        &self,
        aggregates: &HashMap<String, ModelUsageAggregate>,
        claim: Instant,
    ) {
        self.registry.refresh_measured_stats_claimed(
            aggregates
                .iter()
                .map(|(id, a)| {
                    (
                        id.clone(),
                        vibe_router_core::MeasuredStats {
                            success_rate: a.success_rate,
                            latency_p50_ms: a.latency_p50_ms,
                            samples: a.samples,
                            success_samples: a.success_samples,
                            ttft_p50_ms: a.ttft_p50_ms,
                            ttft_samples: a.ttft_samples,
                            throughput_p50_tps_milli: a.throughput_p50_tps_milli,
                            throughput_samples: a.throughput_samples,
                        },
                    )
                })
                .collect(),
            claim,
        );
    }

    /// Request-path variant: the registry remerge behind an
    /// accepted feed is O(models) CPU that used to run inline in
    /// `GET /v1/models` / `GET /v1/assignment`. Spawn it so the
    /// response does not wait for ordering bookkeeping. The
    /// feed slot is claimed atomically before spawning (wave
    /// 92 batch B), so a poll inside the registry's 60s
    /// window spawns nothing and converts nothing, and a
    /// concurrent herd spawns exactly one feed instead of
    /// one conversion per poll. Must be called from within
    /// the tokio runtime.
    pub fn feed_measured_stats_deferred(
        self: &Arc<Self>,
        aggregates: Arc<HashMap<String, ModelUsageAggregate>>,
    ) {
        let Some(claim) = self.registry.try_claim_measured_stats_feed() else {
            return;
        };
        let state = self.clone();
        // Blocking pool, not a tokio worker (wave 96
        // batch B): the conversion + registry remerge
        // (auto-combo regeneration) is synchronous CPU
        // that used to run on whichever worker the
        // spawned task landed on, competing with
        // assignment/models/health under load. A task
        // queued past the feed interval is superseded
        // by the newer claim and skips (wave 112 batch
        // B) instead of landing older aggregates over
        // the fresh feed.
        tokio::task::spawn_blocking(move || {
            state.feed_measured_stats_claimed(&aggregates, claim);
        });
    }

    /// Trailing-24h aggregates, TTL-cached and single-flight
    /// (see `aggregates_cache`). The claimer's fetch is
    /// bounded ([`STORAGE_READ_TIMEOUT`], wave 88 batch C);
    /// waiters degrade at the short waiter bound and a
    /// failed flight arms an error backoff even with no
    /// snapshot (wave 90 incident batch D, [`FlightCache`]):
    /// on a storage error or timeout a stale snapshot
    /// stands at its landed stamp inside its age cap
    /// (error backoff one TTL, so a wedged store is
    /// retried at most once per TTL); with no
    /// stale snapshot the shared error surfaces.
    /// Stale-while-revalidate (wave 91 live note): with a
    /// snapshot present, however old, it answers
    /// immediately and the flight refreshes it off the
    /// caller's path, so the assignment read never waits
    /// the 10s bound under load; only a cold cache waits.
    pub async fn model_aggregates_cached(
        &self,
    ) -> Result<Arc<HashMap<String, ModelUsageAggregate>>, String> {
        self.model_aggregates_cached_bounded(STORAGE_READ_TIMEOUT)
            .await
    }

    pub(crate) async fn model_aggregates_cached_bounded(
        &self,
        timeout: Duration,
    ) -> Result<Arc<HashMap<String, ModelUsageAggregate>>, String> {
        let backend = self.backend.clone();
        self.aggregates_cache
            .get_or_fetch(
                (),
                AGGREGATES_CACHE_TTL,
                timeout,
                format!("model aggregates query timed out after {timeout:?}"),
                true,
                move || async move {
                    // Deadline from fetch start (wave 112
                    // batch B), as totals/daily (wave
                    // 111): a scan queued behind a
                    // saturated pool past the flight cap
                    // is obsolete (the supervisor
                    // abandoned it); it must not run late
                    // holding the connection mutex beside
                    // the fresh re-claim scan.
                    let deadline = Instant::now() + STORAGE_FLIGHT_CAP;
                    backend
                        .get_model_usage_aggregates_by(MODEL_AGGREGATE_WINDOW, deadline)
                        .await
                        .map(Arc::new)
                        .map_err(|e| storage_read_error_from_message(e.to_string()))
                },
            )
            .await
            .map_err(|e| e.message().to_string())
    }

    /// Drop the cached aggregates so the next read rescans.
    /// Not called per usage record (that would defeat the TTL
    /// under load); exists for tests and operator tooling that
    /// need the measured block immediately.
    pub async fn invalidate_aggregates_cache(&self) {
        self.aggregates_cache.invalidate();
        // The assignment payload judged readiness against
        // those aggregates; its TTL cache must not answer
        // past the invalidation (wave 94 batch B).
        self.bump_assignment_generation();
    }

    /// All-history proven-model keys, TTL-cached and
    /// single-flight like the aggregates (stale-while-
    /// revalidate: a snapshot answers immediately, only a
    /// cold cache waits, bounded by
    /// [`STORAGE_READ_TIMEOUT`]). Assignment ranking and
    /// readiness read this beside the trailing-24h
    /// aggregates so proven evidence does not evaporate
    /// when the last success ages past the measured window
    /// or a restart clears health (wave 92 batch B). On a
    /// cold-cache storage error the error surfaces and the
    /// caller reads evidence as unavailable, never as
    /// never-observed.
    pub async fn proven_model_keys_cached(&self) -> Result<Arc<HashSet<String>>, String> {
        self.proven_model_keys_cached_bounded(STORAGE_READ_TIMEOUT)
            .await
    }

    async fn proven_model_keys_cached_bounded(
        &self,
        timeout: Duration,
    ) -> Result<Arc<HashSet<String>>, String> {
        let backend = self.backend.clone();
        self.proven_cache
            .get_or_fetch(
                (),
                PROVEN_CACHE_TTL,
                timeout,
                format!("proven model keys query timed out after {timeout:?}"),
                true,
                move || async move {
                    // Fetch-start deadline, as aggregates
                    // (wave 112 batch B).
                    let deadline = Instant::now() + STORAGE_FLIGHT_CAP;
                    backend
                        .get_proven_model_keys_by(deadline)
                        .await
                        .map(Arc::new)
                        .map_err(|e| storage_read_error_from_message(e.to_string()))
                },
            )
            .await
            .map_err(|e| e.message().to_string())
    }

    /// The assignment/models evidence pair under one
    /// shared cold bound (wave 93 batch B): aggregates
    /// and proven history fetch in parallel, each
    /// single-flight + stale-while-revalidate as before,
    /// so a cold poll waits at most
    /// [`COLD_EVIDENCE_BOUND`] in total — never the two
    /// 10s claimer bounds stacked sequentially. Past the
    /// bound the missing side degrades as its error
    /// (callers read evidence unavailable, never
    /// never-observed) while its flight keeps scanning
    /// and lands the snapshot for the next poll. The
    /// state labels name what stood before the fetch
    /// (`fresh` / `stale` / `cold`, or `degraded` when
    /// the fetch answered its error) for phase logging.
    pub(crate) async fn model_evidence_cached(&self) -> ModelEvidence {
        self.model_evidence_cached_bounded(COLD_EVIDENCE_BOUND)
            .await
    }

    async fn model_evidence_cached_bounded(&self, bound: Duration) -> ModelEvidence {
        let aggregates_state = self.aggregates_cache.state_label(AGGREGATES_CACHE_TTL);
        let proven_state = self.proven_cache.state_label(PROVEN_CACHE_TTL);
        let (aggregates, proven) = tokio::join!(
            self.model_aggregates_cached_bounded(bound),
            self.proven_model_keys_cached_bounded(bound)
        );
        // Persist the landed pair for the next restart's
        // seed (wave 97 batch B), throttled, only when
        // both sides stand on a landed fetch — a seeded
        // snapshot re-persisted would refresh its
        // saved-at stamp and defeat the seed age caps.
        if let (Ok(aggregates), Ok(proven)) = (&aggregates, &proven) {
            if !self.aggregates_cache.snapshot_seeded() && !self.proven_cache.snapshot_seeded() {
                self.maybe_save_evidence_snapshot(aggregates.clone(), proven.clone());
            }
        }
        ModelEvidence {
            aggregates_state: if aggregates.is_err() {
                "degraded"
            } else {
                aggregates_state
            },
            proven_state: if proven.is_err() {
                "degraded"
            } else {
                proven_state
            },
            aggregates,
            proven,
        }
    }

    /// Seed the evidence caches from a persisted
    /// snapshot (wave 97 batch B; see
    /// [`FlightCache::seed_stale`]). Age caps keep the
    /// seed honest: aggregates are a trailing-24h window
    /// at save time, so they seed only within an hour of
    /// saving; proven keys are all-history monotone, so
    /// they seed within a day. A corrupt, oversized, or
    /// future-stamped payload seeds nothing and the
    /// first poll cold-scans exactly as before.
    fn seed_evidence_snapshot(&self, snapshot: &vibe_router_storage::EvidenceSnapshot) {
        let now = now_unix_secs();
        let age = now.saturating_sub(snapshot.saved_at);
        if age < -300 {
            tracing::warn!("evidence snapshot saved in the future, ignoring it");
            return;
        }
        let Some((aggregates, proven)) = decode_evidence_snapshot(&snapshot.payload) else {
            tracing::warn!("evidence snapshot payload unreadable, ignoring it");
            return;
        };
        let mut seeded = Vec::new();
        if age <= EVIDENCE_SEED_AGGREGATES_MAX_AGE_SECS {
            self.aggregates_cache.seed_stale(
                (),
                Arc::new(aggregates),
                Duration::from_secs(age.max(0) as u64),
            );
            seeded.push("aggregates");
        }
        if age <= EVIDENCE_SEED_PROVEN_MAX_AGE_SECS {
            self.proven_cache.seed_stale(
                (),
                Arc::new(proven),
                Duration::from_secs(age.max(0) as u64),
            );
            seeded.push("proven");
        }
        if !seeded.is_empty() {
            tracing::debug!(
                age_secs = age,
                seeded = seeded.join("+"),
                "evidence caches seeded from persisted snapshot"
            );
        }
    }

    /// Persist the landed evidence pair (wave 97 batch
    /// B), at most once per
    /// [`EVIDENCE_SAVE_THROTTLE_SECS`], off the caller's
    /// path: serialization and the storage write run in
    /// a spawned task, and a failure only logs — the
    /// next restart cold-scans, exactly as before this
    /// seed existed. Entry caps keep the payload bounded
    /// (a catalog-sized evidence set skips the save
    /// rather than truncating evidence silently).
    fn maybe_save_evidence_snapshot(
        &self,
        aggregates: Arc<HashMap<String, ModelUsageAggregate>>,
        proven: Arc<HashSet<String>>,
    ) {
        let now = now_unix_secs().max(0) as u64;
        let last = self.last_evidence_save_unix.load(Ordering::Relaxed);
        if now.saturating_sub(last) < EVIDENCE_SAVE_THROTTLE_SECS {
            return;
        }
        if self
            .last_evidence_save_unix
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
        {
            return;
        }
        if aggregates.len() > EVIDENCE_SEED_MAX_AGGREGATES
            || proven.len() > EVIDENCE_SEED_MAX_PROVEN
        {
            tracing::debug!(
                aggregates = aggregates.len(),
                proven = proven.len(),
                "evidence snapshot skipped: entry caps exceeded"
            );
            return;
        }
        let backend = self.backend.clone();
        tokio::spawn(async move {
            // Serialization off the tokio worker (wave 107
            // batch B, live 10:15 Tehran payload seconds
            // under saturation): a catalog-sized evidence
            // pair stringified inline stole a worker from
            // the assignment/models polls it was spawned
            // beside. Dedicated thread, once per throttle
            // window.
            let payload = match run_on_dedicated_thread("evidence-snapshot-serialize", move || {
                let mut proven_sorted: Vec<&String> = proven.iter().collect();
                proven_sorted.sort();
                serde_json::json!({
                    "v": 1,
                    "aggregates": &*aggregates,
                    "proven": proven_sorted,
                })
                .to_string()
            })
            .await
            {
                Ok(payload) => payload,
                Err(e) => {
                    tracing::warn!("evidence snapshot save skipped: {e}");
                    return;
                }
            };
            if payload.len() > vibe_router_storage::MAX_EVIDENCE_SNAPSHOT_PAYLOAD_BYTES {
                tracing::debug!(
                    bytes = payload.len(),
                    "evidence snapshot skipped: payload over cap"
                );
                return;
            }
            let snapshot = vibe_router_storage::EvidenceSnapshot {
                saved_at: now as i64,
                payload,
            };
            if let Err(e) = backend.save_evidence_snapshot(&snapshot).await {
                tracing::warn!("evidence snapshot save failed: {e}");
            }
        });
    }

    /// Startup evidence warm (wave 93 batch B): spawn
    /// the aggregates + proven flights at serve start so
    /// the scans run from boot instead of starting on
    /// the first poll after a restart, which then paid
    /// the cold bound (or, pre-fix, 10s+10s) with no
    /// snapshot to serve stale. Fire-and-forget: the
    /// flights own the scans past any caller bound, a
    /// failure arms the usual error backoff, and the
    /// measured-stats feed rides the aggregates when it
    /// lands. Must be called from within the tokio
    /// runtime (`serve_many` does).
    pub fn warm_model_evidence(self: &Arc<Self>) {
        let state = self.clone();
        tokio::spawn(async move {
            state.warm_model_evidence_inner().await;
        });
    }

    async fn warm_model_evidence_inner(self: &Arc<Self>) {
        let state = self.clone();
        {
            let evidence = state
                .model_evidence_cached_bounded(STORAGE_READ_TIMEOUT)
                .await;
            match &evidence.aggregates {
                Ok(aggregates) => {
                    if state.measured_stats_feed_enabled.load(Ordering::Relaxed) {
                        state.feed_measured_stats_deferred(aggregates.clone());
                    }
                }
                Err(e) => {
                    tracing::warn!("startup evidence warm: aggregates unavailable: {e}");
                }
            }
            if let Err(e) = &evidence.proven {
                tracing::warn!("startup evidence warm: proven history unavailable: {e}");
            }
            tracing::debug!(
                aggregates_state = evidence.aggregates_state,
                proven_state = evidence.proven_state,
                "startup evidence warm complete"
            );
        }
    }

    /// Startup warm sequence (wave 100 batch B):
    /// evidence first, dashboard after. Warming all
    /// four flights beside each other let totals/costs
    /// take the single SQLite connection first and
    /// cold assignment evidence degraded behind
    /// dashboard scans.
    pub fn warm_startup_caches(self: &Arc<Self>) {
        let state = self.clone();
        tokio::spawn(async move {
            state.warm_model_evidence_inner().await;
            state.warm_dashboard_caches_inner().await;
        });
    }

    /// Startup dashboard-cache warm (wave 99 batch B):
    /// spawn the totals + costs flights at serve start
    /// beside the evidence warm, so the first dashboard
    /// load after a restart joins the owned scans (or
    /// reads their landed snapshots) instead of
    /// claiming them cold - status waits totals, and
    /// the totals/costs twins degraded to a persistence
    /// error at the waiter bound while the claimer
    /// waited up to the storage bound on a large store.
    /// Fire-and-forget like the evidence warm: failures
    /// arm the usual error backoff and the first poll
    /// reads exactly what a cold failure always gave.
    /// The scans serialize behind the single SQLite
    /// connection with the evidence pair; that is the
    /// stated trade for a warm first load. Must be
    /// called from within the tokio runtime
    /// (`serve_many` does).
    pub fn warm_dashboard_caches(self: &Arc<Self>) {
        let state = self.clone();
        tokio::spawn(async move {
            state.warm_dashboard_caches_inner().await;
        });
    }

    async fn warm_dashboard_caches_inner(self: &Arc<Self>) {
        let state = self.clone();
        {
            let (totals, costs) = tokio::join!(state.totals_cached(), state.costs_cached());
            if let Err(e) = totals {
                tracing::warn!("startup dashboard warm: totals unavailable: {e}");
            }
            if let Err(e) = costs {
                tracing::warn!("startup dashboard warm: costs unavailable: {e}");
            }
            tracing::debug!("startup dashboard warm complete");
        }
    }

    /// Bump the assignment TTL generation after a change
    /// the payload inputs already know about (admin
    /// publish, catalog/discovery identity change,
    /// config swap, aggregates invalidation). Callers
    /// bump AFTER the mutation lands (wave 95 batch B):
    /// a bump first let a payload claimed in between
    /// compute the old state and cache it under the new
    /// generation.
    /// Whether the first remote-catalog snapshot replay
    /// is still pending (wave 97 batch B).
    pub fn catalog_replay_pending(&self) -> bool {
        self.catalog_replay_pending.load(Ordering::Relaxed)
    }

    /// Set/clear the catalog-replay-pending label. A
    /// change bumps the assignment generation so a
    /// TTL-cached payload never keeps the stale label.
    pub fn set_catalog_replay_pending(&self, pending: bool) {
        // The registry judges unknown-model resolutions
        // against the same flag (wave 115 batch B):
        // retryable 503 while pending, terminal 404
        // only once the replay has landed.
        self.registry.set_catalog_replay_pending(pending);
        if self.catalog_replay_pending.swap(pending, Ordering::Relaxed) != pending {
            // Stamp/clear the readiness window with the
            // transition (wave 147 batch B): a repeated
            // set while already pending never reaches
            // here, so it cannot extend the bound.
            *self.catalog_replay_pending_since.lock() = pending.then(Instant::now);
            self.bump_assignment_generation();
        }
    }

    /// Age of the current catalog-replay-pending window
    /// (wave 147 batch B), `None` when no replay is
    /// pending. Readiness judges this against its cap;
    /// the assignment label and the registry keep
    /// judging the plain pending flag, so a replay still
    /// pending past the readiness cap keeps answering
    /// unknown catalog models retryable.
    pub fn catalog_replay_pending_age(&self) -> Option<Duration> {
        if !self.catalog_replay_pending() {
            return None;
        }
        self.catalog_replay_pending_since
            .lock()
            .map(|since| since.elapsed())
    }

    pub(crate) fn bump_assignment_generation(&self) {
        self.assignment_generation.fetch_add(1, Ordering::Relaxed);
    }

    /// Assignment payload through the single-flight
    /// (wave 93 batch B; see [`AssignmentFlight`]):
    /// concurrent polls share one computation, the
    /// landed payload serves sequential polls for
    /// [`ASSIGNMENT_PAYLOAD_TTL`] unless a readiness
    /// generation moved since it was claimed (wave 94
    /// batch B). The token reader re-reads health,
    /// key-pool, state, and the daily-budget verdict
    /// (wave 95 batch B) on every flight pass.
    pub(crate) async fn assignment_payload<Fut>(
        &self,
        compute: impl FnOnce() -> Fut + Send + 'static,
    ) -> Result<Arc<AssignmentPayload>, AdminPayloadError>
    where
        Fut: std::future::Future<Output = Result<Arc<AssignmentPayload>, AdminPayloadError>>
            + Send
            + 'static,
    {
        self.assignment_flight
            .get_or_compute_with_generation(self.payload_generation_reader(), compute)
            .await
    }

    /// [`Self::assignment_payload`] under the cold poll
    /// bound (wave 119 batch B; see
    /// [`PAYLOAD_COLD_WAIT_BOUND`]): `None` past the
    /// bound, which only a cold poll (no landed payload
    /// to answer stale at the 500ms wait bound) can
    /// reach. The flight keeps owning the compute; the
    /// handler answers retryable and the next poll
    /// reads the landed payload.
    pub(crate) async fn assignment_payload_bounded<Fut>(
        &self,
        compute: impl FnOnce() -> Fut + Send + 'static,
        bound: Duration,
    ) -> Option<Result<Arc<AssignmentPayload>, AdminPayloadError>>
    where
        Fut: std::future::Future<Output = Result<Arc<AssignmentPayload>, AdminPayloadError>>
            + Send
            + 'static,
    {
        tokio::time::timeout(bound, self.assignment_payload(compute))
            .await
            .ok()
    }

    /// Unfiltered models listing through the
    /// single-flight (wave 96 batch B; see
    /// [`ModelsFlight`]): concurrent listing/retrieve
    /// polls share one build, the landed listing serves
    /// sequential polls for the payload TTL unless a
    /// readiness generation moved, and a slow build
    /// past the wait bound answers the last listing
    /// stale instead of holding every poll. Filtered
    /// polls select from this shared build by its
    /// filter keys (wave 98 batch B).
    pub(crate) async fn models_listing<Fut>(
        &self,
        compute: impl FnOnce() -> Fut + Send + 'static,
    ) -> Result<Arc<ModelsListing>, String>
    where
        Fut: std::future::Future<Output = Result<Arc<ModelsListing>, String>> + Send + 'static,
    {
        self.models_flight
            .get_or_compute_with_generation(self.payload_generation_reader(), compute)
            .await
    }

    /// [`Self::models_listing`] under the cold poll
    /// bound (wave 119 batch B; see
    /// [`PAYLOAD_COLD_WAIT_BOUND`]): the listing twin
    /// of [`Self::assignment_payload_bounded`] — a cold
    /// listing/retrieve poll past the bound answers
    /// retryable instead of hanging past the client's
    /// timeout while the flight lands the build.
    pub(crate) async fn models_listing_bounded<Fut>(
        &self,
        compute: impl FnOnce() -> Fut + Send + 'static,
        bound: Duration,
    ) -> Option<Result<Arc<ModelsListing>, String>>
    where
        Fut: std::future::Future<Output = Result<Arc<ModelsListing>, String>> + Send + 'static,
    {
        tokio::time::timeout(bound, self.models_listing(compute))
            .await
            .ok()
    }

    /// One admin surface's payload through its
    /// single-flight (wave 99 batch B; see
    /// [`AdminSurface`]): concurrent polls share one
    /// build, sequential polls rebuild (zero TTL), a
    /// slow build past the wait bound answers the last
    /// landed payload stale, and a waiter that arrived
    /// after a readiness/admin generation move loops
    /// and recomputes instead of accepting a payload
    /// claimed before the change it already knows
    /// about. Auth and query validation stay per
    /// request in the handlers, before the flight: a
    /// shared payload never answers an unauthenticated
    /// or malformed poll.
    ///
    /// Cold bound (wave 120 batch B, the wave-119
    /// deferred admin twin of
    /// [`Self::assignment_payload_bounded`]): a warm poll
    /// answers stale at the 2s wait bound, but a cold
    /// poll — no landed payload, exactly the first
    /// dashboard/status/metrics poll after a restart —
    /// waited for the flight unbounded short of the 60s
    /// compute cap and then panicked into a 500, reading
    /// as a dead router under saturation. Past
    /// [`PAYLOAD_COLD_WAIT_BOUND`] it answers
    /// [`AdminPayloadError::ColdComputing`] (the
    /// handlers' retryable 503 + Retry-After) while the
    /// flight keeps owning the build and lands it for
    /// the next poll. Warm polls never reach it.
    pub(crate) async fn admin_payload<Fut>(
        &self,
        surface: AdminSurface,
        compute: impl FnOnce() -> Fut + Send + 'static,
    ) -> Result<Arc<SerializedPayload>, AdminPayloadError>
    where
        Fut: std::future::Future<Output = Result<Arc<SerializedPayload>, AdminPayloadError>>
            + Send
            + 'static,
    {
        let flight = self.admin_flights[surface.index()]
            .get_or_compute_with_generation(self.payload_generation_reader(), compute);
        match tokio::time::timeout(PAYLOAD_COLD_WAIT_BOUND, flight).await {
            Ok(result) => result,
            Err(_) => Err(AdminPayloadError::ColdComputing),
        }
    }

    /// The readiness-generation token reader shared by
    /// the assignment and models payload flights:
    /// health, key-pool, state, and the daily-budget
    /// verdict, re-read on every flight pass and at
    /// landing.
    fn payload_generation_reader(
        &self,
    ) -> impl Fn() -> AssignmentGeneration + Send + Sync + 'static {
        let health = self.health.clone();
        let budget = self.budget.clone();
        let assignment_generation = self.assignment_generation.clone();
        move || {
            (
                health.generation(),
                vibe_router_providers::key_pool_generation(),
                assignment_generation.load(Ordering::Relaxed),
                budget.over_budget(),
            )
        }
    }

    /// Cost breakdown + usage metrics, TTL-cached and
    /// single-flight (see `costs_cache`), bounded like
    /// [`Self::model_aggregates_cached`]: the pair fetches
    /// under one timeout, a stale pair stands on error.
    pub async fn costs_cached(
        &self,
    ) -> Result<(CostBreakdown, UsageMetricsSummary), StorageReadError> {
        // Cold-poll bound (wave 121 batch B): the settled
        // 4s cold bound, not the 10s storage bound — the
        // flight keeps owning the scan past it.
        self.costs_cached_bounded(PAYLOAD_COLD_WAIT_BOUND).await
    }

    async fn costs_cached_bounded(
        &self,
        timeout: Duration,
    ) -> Result<(CostBreakdown, UsageMetricsSummary), StorageReadError> {
        let backend = self.backend.clone();
        self.costs_cache
            .get_or_fetch(
                (),
                COSTS_CACHE_TTL,
                timeout,
                format!("costs query timed out after {timeout:?}"),
                false,
                move || async move {
                    // One fetch-start deadline for the
                    // pair (wave 112 batch B): the second
                    // scan spends only the budget the
                    // first left, so a breakdown landing
                    // at the flight cap no longer starts
                    // an obsolete metrics scan behind it.
                    let deadline = Instant::now() + STORAGE_FLIGHT_CAP;
                    let breakdown = backend
                        .get_cost_breakdown_by(deadline)
                        .await
                        .map_err(|e| storage_read_error_from_message(e.to_string()))?;
                    let metrics = backend
                        .get_usage_metrics_by(deadline)
                        .await
                        .map_err(|e| storage_read_error_from_message(e.to_string()))?;
                    Ok((breakdown, metrics))
                },
            )
            .await
    }

    /// Usage totals, TTL-cached and single-flight (see
    /// `totals_cache`). The writer queue is flushed only on a
    /// cache miss, so a fresh-enough answer costs no storage
    /// round trip at all. Recorded rows do not invalidate
    /// the snapshot (wave 91 batch B): totals lag by up to
    /// the TTL under traffic, stated in the README, instead
    /// of rescanning on every poll. Flush + scan are
    /// bounded together for the claimer
    /// ([`STORAGE_READ_TIMEOUT`], wave 88 batch C); the
    /// flight owns the scan past that bound, waiters get
    /// the stale total rather than a 500, and a failed
    /// flight arms the shared error backoff (key-independent
    /// now that no generation keys it).
    pub async fn totals_cached(&self) -> Result<Totals, StorageReadError> {
        // Cold-poll bound (wave 121 batch B), as costs.
        self.totals_cached_bounded(PAYLOAD_COLD_WAIT_BOUND).await
    }

    async fn totals_cached_bounded(&self, timeout: Duration) -> Result<Totals, StorageReadError> {
        let sqlite = self.sqlite.clone();
        let store = self.store.clone();
        self.totals_cache
            .get_or_fetch(
                (),
                COSTS_CACHE_TTL,
                timeout,
                format!("usage totals query timed out after {timeout:?}"),
                false,
                move || async move {
                    // The totals scan holds the connection
                    // mutex like the other dashboard scans:
                    // run it on the blocking pool so a
                    // dashboard poll never stalls a tokio
                    // worker. The flight owns this work past
                    // any caller timeout (see FlightCache),
                    // so the scan is never duplicated.
                    // Deadline from fetch start (wave 111
                    // batch B): a scan queued behind a
                    // saturated pool past the flight cap
                    // is obsolete (the supervisor
                    // abandoned it); it must not run late
                    // holding the connection mutex beside
                    // fresh scans.
                    let deadline = Instant::now() + STORAGE_FLIGHT_CAP;
                    // Flush inside the same deadline
                    // (wave 115 batch B, as daily): the
                    // plain flush spent its own full 60s
                    // bound past the fetch deadline, so
                    // the abandoned fetch queued its
                    // obsolete scan spawn behind a flush
                    // the flight had already given up on.
                    flush_by_deadline(&sqlite, deadline, "usage totals")
                        .await
                        .map_err(storage_read_error_from_message)?;
                    tokio::task::spawn_blocking(move || store.totals_by(deadline))
                        .await
                        .map_err(|e| {
                            StorageReadError::Failed(format!("usage totals scan task failed: {e}"))
                        })?
                        .map_err(|e| storage_read_error_from_message(e.to_string()))
                },
            )
            .await
    }

    /// Daily usage series rows, TTL-cached and
    /// single-flight keyed by `(days, today_start_ts)` (see
    /// `daily_caches`, wave 91 batch B). The flush + grouped
    /// scan run only on a miss, bounded for the claimer
    /// like totals; the series lags recorded rows by up to
    /// the TTL, and a stale series stands on storage error
    /// for the same key.
    pub async fn daily_usage_cached(
        &self,
        days: u32,
        today_start_ts: i64,
    ) -> Result<Vec<DailyUsage>, StorageReadError> {
        // Cold-poll bound (wave 121 batch B), as costs.
        self.daily_usage_cached_bounded(days, today_start_ts, PAYLOAD_COLD_WAIT_BOUND)
            .await
    }

    async fn daily_usage_cached_bounded(
        &self,
        days: u32,
        today_start_ts: i64,
        timeout: Duration,
    ) -> Result<Vec<DailyUsage>, StorageReadError> {
        let sqlite = self.sqlite.clone();
        let store = self.store.clone();
        let from = today_start_ts - (i64::from(days) - 1) * 86_400;
        // Idle-LRU bounded, never evicting a cache with
        // an active flight (wave 92 batch B): the old
        // clear-all at the bound dropped in-flight caches,
        // so the next same-key caller minted a fresh one
        // and duplicated the scan the flight was running.
        let cache = self.daily_caches.lock().cache_for(days, today_start_ts);
        let gate = self.daily_scan_gate.clone();
        // The scan deadline is the flight's own cap
        // (wave 115 batch B): the supervisor abandons
        // the fetch at `flight_cap`, so a deadline taken
        // from the const could outlive the flight that
        // owns the scan.
        let flight_cap = cache.flight_cap;
        cache
            .get_or_fetch(
                (),
                COSTS_CACHE_TTL,
                timeout,
                format!("usage daily query timed out after {timeout:?}"),
                false,
                move || async move {
                    // Deadline from fetch start (wave 115
                    // batch B), as totals (wave 111): it
                    // used to start only after the gate
                    // acquire below, and the flush then
                    // spent its own full 60s bound, so one
                    // fetch could hold the gate permit for
                    // ~2x the flight cap — the supervisor
                    // abandoned it at the cap, but the
                    // abandoned fetch kept the permit (and
                    // then ran its obsolete scan beside
                    // the fresh re-claim) long after the
                    // flight gave up, degrading every
                    // distinct-day poll at the gate.
                    // Gate queue and flush now spend the
                    // same budget the scan deadline sees.
                    let deadline = Instant::now() + flight_cap;
                    // One daily scan at a time across keys
                    // (wave 93 batch B): distinct-day
                    // flights queue here on an async
                    // permit instead of piling parked
                    // blocking threads on the connection
                    // mutex. The permit rides the scan.
                    // Wave 100 batch B: distinct-day
                    // flights queued unbounded on the gate,
                    // then each ran its obsolete scan
                    // serially. Queue only the waiter bound;
                    // past it the flight drops instead of
                    // scanning stale work.
                    let _permit = tokio::time::timeout(STORAGE_WAITER_BOUND, gate.acquire_owned())
                        .await
                        .map_err(|_| {
                            StorageReadError::StillComputing(
                                "usage daily scan gate busy; serving degraded".to_string(),
                            )
                        })?
                        .map_err(|_| {
                            StorageReadError::Failed("usage daily scan gate closed".to_string())
                        })?;
                    flush_by_deadline(&sqlite, deadline, "usage daily")
                        .await
                        .map_err(storage_read_error_from_message)?;
                    tokio::task::spawn_blocking(move || {
                        store.daily_usage_by(from, today_start_ts + 86_400, deadline)
                    })
                    .await
                    .map_err(|e| {
                        StorageReadError::Failed(format!("usage daily scan task failed: {e}"))
                    })?
                    .map_err(|e| storage_read_error_from_message(e.to_string()))
                },
            )
            .await
    }

    /// Writer-queue flush bounded by
    /// [`STORAGE_READ_TIMEOUT`] (wave 91 batch B): the
    /// uncached recent/export reads awaited it unbounded,
    /// so a wedged writer wedged those handlers forever.
    /// An abandoned flush is safe: the writer's
    /// `is_closed` guard leaves any dropped-row error
    /// pending for the first live flush.
    pub(crate) async fn flush_sqlite_bounded(&self) -> Result<(), StorageReadError> {
        match tokio::time::timeout(STORAGE_READ_TIMEOUT, self.sqlite.flush()).await {
            Ok(result) => result.map_err(|e| storage_read_error_from_message(e.to_string())),
            // A wedged writer is still-computing (wave
            // 123 batch B), like the scan timeout
            // behind it: retryable, not a terminal
            // persistence failure.
            Err(_) => Err(StorageReadError::StillComputing(format!(
                "usage writer flush timed out after {STORAGE_READ_TIMEOUT:?}"
            ))),
        }
    }

    /// Take the one-scan permit for an uncached usage read
    /// (see `usage_scan_gate`), or fail fast degraded: a
    /// second scan queued behind an abandoned one is
    /// obsolete work piling on the connection mutex.
    /// Take the one-scan permit for the stored-provider
    /// list behind `GET /api/health` (see
    /// `provider_list_gate`), or `None` to degrade to
    /// serving-only providers for this poll.
    pub(crate) fn try_provider_list_permit(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        self.provider_list_gate.clone().try_acquire_owned().ok()
    }

    /// Bounded wait for the stored-provider list permit
    /// (wave 102 batch C): the explicit
    /// `GET /api/providers` page is single-flight
    /// coalesced, so waiting briefly for a transient
    /// holder (the health rollup behind the Status poll)
    /// queues no extra scans — it only stops a dashboard
    /// tab opened during that poll from sitting on a
    /// stale `already in flight` 500 until reopened. A
    /// wedged holder still fails the wait at the bound.
    /// The wait is by the caller's deadline (wave 154
    /// batch B): the
    /// providers poll waited a full storage bound for
    /// the permit and then spent a second full bound
    /// on the list behind it, so a permit freeing
    /// just inside its wait stacked a wedged list for
    /// twice the stated bound inside the flight. The
    /// wait now spends only the budget remaining to
    /// the deadline the list itself inherits.
    pub(crate) async fn provider_list_permit_by(
        &self,
        deadline: Instant,
    ) -> Option<tokio::sync::OwnedSemaphorePermit> {
        tokio::time::timeout(
            deadline.saturating_duration_since(Instant::now()),
            self.provider_list_gate.clone().acquire_owned(),
        )
        .await
        .ok()
        .and_then(Result::ok)
    }

    pub(crate) fn try_usage_scan_permit(
        &self,
    ) -> Result<tokio::sync::OwnedSemaphorePermit, String> {
        self.usage_scan_gate
            .clone()
            .try_acquire_owned()
            .map_err(|_| "usage scan already in flight; serving degraded".to_string())
    }

    /// Periodic measured-stats refresh for the serve loop.
    /// Without it, enabling `combo_latency_ordering` (or relying
    /// on auto-combo member ordering, or a client stating
    /// `provider.sort: "throughput"`) in a deployment where
    /// nobody lists `/v1/models` or reads `/v1/assignment` was a
    /// permanent no-op: the stats were only ever fed as a side
    /// effect of those reads. Always on (wave 63 batch B); a
    /// storage error is non-fatal (logged, previous stats
    /// stand until they expire).
    pub async fn refresh_measured_stats(&self) {
        if !self.measured_stats_feed_enabled.load(Ordering::Relaxed) {
            return;
        }
        match self.model_aggregates_cached().await {
            Ok(aggregates) => self.feed_measured_stats(&aggregates),
            Err(e) => {
                tracing::warn!("measured-stats refresh failed, keeping previous stats: {e}")
            }
        }
    }

    /// [`AppState::swap_config`] serialized against admin
    /// mutations: the hot-reload path must use this, never the
    /// bare swap. An admin create validates against live state
    /// (file-provider ownership, `allow_local_upstreams`) and
    /// then awaits — DNS SSRF validation for up to seconds,
    /// storage saves — before persist+publish; a reload
    /// swapping mid-await made those verdicts stale (a local
    /// upstream persisted after the reload forbade it, a
    /// runtime provider shadowing a just-declared file
    /// provider). Taking `admin_mutations` here makes
    /// validate+persist+publish and the swap mutually atomic.
    /// Lock ordering is the same one admin handlers already
    /// use — `admin_mutations` first, then the std locks
    /// inside the swap/handlers — and no holder of those std
    /// locks ever waits on `admin_mutations`, so this cannot
    /// deadlock; the cost is a reload delayed by an in-flight
    /// admin mutation (bounded by its DNS/storage awaits).
    pub async fn swap_config_serialized(self: &Arc<Self>, cfg: &AppConfig) -> Result<(), String> {
        // Bounded wait (wave 160 batch B): holders are
        // bounded (shared deadline plus grace) and queued
        // admin waiters time out and drop, so a healthy
        // queue drains far inside six admin bounds; past
        // it the holder is wedged and an unbounded wait
        // parked the watcher (no later reload, no
        // secret-mode poll) forever. Answer an error; the
        // watcher retries next tick and re-queues.
        let bound = self.admin_store_timeout.saturating_mul(6);
        let mutation =
            tokio::time::timeout(bound, self.admin_mutations.clone().lock_owned())
                .await
            .map_err(|_| {
                format!(
                    "config reload deferred: an admin mutation still holds                      the lock after {bound:?}; retrying next poll"
                )
            })?;
        // Synchronous segment off the worker (wave 161
        // batch B, the wave-160 residual): the swap
        // segment (auth re-resolution, router build,
        // registry reload, cache purge, affinity eviction)
        // ran on the watcher's tokio worker, so a swap
        // parked on a contended lock or chewing a
        // catalog-sized reload stalled every task on that
        // worker. It now runs on a dedicated thread like
        // the payload segments, holding the mutation
        // guard for exactly the swap; a spawn failure
        // answers an error before any mutation and the
        // watcher retries next tick.
        let state = self.clone();
        let cfg = cfg.clone();
        // Bounded segment await (wave 164 batch B, the
        // wave-161 residual): the segment runs off the
        // worker, but awaiting it unbounded parked the
        // watcher forever when the segment wedged on a
        // contended lock - no later reload, no
        // secret-mode poll, exactly the wave-160 guard
        // wait one layer in. The await shares the
        // guard-wait bound (six admin bounds, generous
        // beside a healthy catalog-sized swap); past it
        // the swap answers deferred and the watcher
        // retries next tick. The abandoned thread keeps
        // the mutation guard until the segment lands,
        // so the retry queues behind it under the same
        // bound and applies the same config after it -
        // order preserved, nothing double-applies out
        // of turn.
        let segment_bound = self.swap_segment_timeout;
        match tokio::time::timeout(
            segment_bound,
            run_on_dedicated_thread("config-swap", move || {
                let _mutation = mutation;
                state.swap_config(&cfg)
            }),
        )
        .await
        {
            Ok(Ok(result)) => result,
            Ok(Err(e)) => Err(format!("config reload deferred: {e}; retrying next poll")),
            Err(_) => Err(format!(
                "config reload deferred: the swap segment still runs after {segment_bound:?}; \
                 retrying next poll"
            )),
        }
    }

    /// Rebuild from fresh config: auth re-resolved, rate limits re-applied,
    /// registry reloaded in place (the transport and router both point at
    /// that one Arc), then the router swapped so classifier rules and policy
    /// budgets take effect. Health and storage are deliberately untouched.
    ///
    /// Atomic with respect to rejection: every fallible resolution
    /// (inference auth, admin auth — an `*_key_env` name whose
    /// variable is unset fails here, config validation cannot see
    /// the environment) and the router build happen into locals
    /// *before* any shared state mutates. A rejected swap therefore
    /// changes nothing — the old code applied the inference keys
    /// first, so a reload rejected on the admin keys was logged as
    /// rejected while the new inference keys were already live.
    /// The cache purge likewise happens only on a successful swap.
    pub fn swap_config(&self, cfg: &AppConfig) -> Result<(), String> {
        let auth = Auth::from_config(cfg)?;
        let admin_auth = Auth::from_admin_config(cfg)?;
        // Auth-downgrade guard (wave 78 batch E): the guard
        // judges the *resulting* state, not just the
        // transition. A reload that would leave inference open
        // on a non-loopback bind without the explicit
        // `server.allow_open_non_loopback` opt-in in the same
        // file is refused outright and the old config keeps
        // serving — whether it removed the keys, removed the
        // opt-in while open, or both. With the opt-in the
        // deliberate decision applies with a loud warning, as
        // do lesser downgrades (loopback open, admin fallback
        // onto still-keyed inference). Admin keys alone never
        // count as inference auth.
        {
            let (old_auth_enabled, old_admin_keyed) = self.auth_flags();
            let inference_opens = old_auth_enabled && !auth.enabled();
            let admin_falls_back = old_admin_keyed && admin_auth.is_none();
            let beyond_loopback = self.bound_beyond_loopback();
            if !auth.enabled() && !cfg.server.allow_open_non_loopback && beyond_loopback {
                // Once per file content: the watcher retries
                // this stamp every poll, and an ERROR every 2s
                // forever buries every other log line.
                let fingerprint = refused_downgrade_fingerprint(cfg);
                let mut logged = self.refused_downgrade_logged.lock();
                if *logged != Some(fingerprint) {
                    *logged = Some(fingerprint);
                    tracing::error!(
                        bind = %self.bind_addr,
                        "config reload refused: it would leave the server open \
                         (no inference keys) on a non-loopback bind without \
                         server.allow_open_non_loopback = true; keeping the \
                         previous config (set server.api_keys, or opt in \
                         explicitly with server.allow_open_non_loopback = true)"
                    );
                }
                drop(logged);
                return Err("config reload refused: it would leave the server open \
                     (no inference keys) on a non-loopback bind without \
                     server.allow_open_non_loopback = true; previous config \
                     kept (set server.api_keys, or opt in explicitly)"
                    .to_string());
            }
            if inference_opens {
                if beyond_loopback {
                    tracing::warn!(
                        bind = %self.bind_addr,
                        "config reload removed all inference keys: server is now \
                         OPEN on a non-loopback bind (server.allow_open_non_loopback \
                         opt-in); anyone who can reach the port can use it"
                    );
                } else {
                    tracing::warn!(
                        bind = %self.bind_addr,
                        "config reload removed all inference keys: server is now OPEN \
                         (loopback bind only)"
                    );
                }
            }
            if admin_falls_back {
                tracing::warn!("{}", admin_keys_removed_warning(auth.enabled()));
            }
        }
        let router = Arc::new(build_router(
            cfg,
            self.registry.clone(),
            self.health.clone(),
            self.budget.clone(),
            self.allow_local_upstreams.clone(),
            self.affinity.clone(),
            self.rotation.clone(),
            self.alerts.clone(),
        ));

        // Restart-only fields a reload cannot rewire: warn, naming
        // them, instead of silently keeping the built values.
        self.restart_only.warn_if_changed(cfg, &self.bind_addr);

        // Everything below is infallible.
        // One lock, one assignment: no request can observe the
        // new inference keys paired with the old admin keys.
        {
            // Resize under the same lock that swaps the pair:
            // identity indices and per-key slots change
            // generation atomically, while surviving slots keep
            // their held permits and RPM windows.
            let mut pair = self.auth_pair.lock();
            let per_key = pair
                .per_key
                .resized(cfg.limits.per_api_key, auth.key_count());
            *pair = AuthPair {
                inference: auth,
                admin: admin_auth,
                connect_key_env: connect_key_env_name(cfg),
                per_key,
                allow_open_non_loopback: cfg.server.allow_open_non_loopback,
            };
        }
        // Cooldown bounds apply live, both halves: the classifier
        // swapped with the rebuilt router above, and the health
        // tracker's transient/max bounds swap here (they used to
        // stay at the built values until restart while the reload
        // warning claimed the whole setting was restart-only).
        self.health.set_cooldown_bounds(
            Duration::from_millis(cfg.limits.cooldown.transient_ms),
            Duration::from_millis(cfg.limits.cooldown.max_ms),
        );
        *self.roles.write() = cfg.roles.clone();
        self.allow_local_upstreams
            .store(cfg.server.allow_local_upstreams, Ordering::Relaxed);
        // Always on (wave 63 batch B): per-request measured
        // throughput surfaces need the feed regardless of the
        // operator ordering switches.
        self.measured_stats_feed_enabled
            .store(true, Ordering::Relaxed);
        self.budget.set_cap(cfg.limits.daily_budget_micros);
        // Webhook alerts apply live: the next emitted event
        // uses the reloaded target/secret/threshold.
        self.alerts.set_config(cfg.alerts.clone());
        // Retention applies live: the writer reads it at each prune
        // check, so a reload can shorten, lengthen, or disable
        // (0 = keep forever) folding without a restart.
        self.sqlite.set_usage_retention_days(Some(
            cfg.storage
                .usage_retention_days
                .unwrap_or(vibe_router_storage::DEFAULT_USAGE_RETENTION_DAYS),
        ));
        // Cache flags apply on reload; TTL/capacity are baked into
        // the LRU at construction, so a reload changing them warns
        // (restart-only) instead of silently no-oping.
        self.cache_enabled
            .store(cfg.cache.enabled, Ordering::Relaxed);
        self.stream_cache_enabled
            .store(cfg.cache.stream_cache, Ordering::Relaxed);
        self.cache_partition_by_client_key
            .store(cfg.cache.partition_by_client_key, Ordering::Relaxed);
        // Caveman applies on reload like the cache flags: toggling
        // `[caveman]` in the TOML takes effect without a restart.
        // Prompt first, then the packed enabled+level, so a request
        // that sees the new state also sees the new directive.
        *self.caveman_prompt.write() = cfg.caveman.prompt.clone();
        self.caveman_state
            .store(pack_caveman(&cfg.caveman), Ordering::Relaxed);
        // RTK applies on reload the same way: one snapshot swap.
        *self.rtk.write() = cfg.rtk.clone();
        // Guardrails likewise; the cumulative counters are
        // facts about traffic since start and survive reloads.
        *self.guardrails.write() = cfg.guardrails.clone();
        // Response healing likewise; the cumulative counters
        // survive reloads like the guardrails counters.
        self.response_healing_enabled
            .store(cfg.response_healing.enabled, Ordering::Relaxed);
        // Trace context likewise; the cumulative counters
        // survive reloads like the healing counters.
        self.trace_context_enabled
            .store(cfg.trace_context.enabled, Ordering::Relaxed);
        // Request-tag recording likewise; the tagged
        // counter survives reloads like the others.
        self.record_request_tags
            .store(cfg.usage.record_request_tags, Ordering::Relaxed);
        *self.cors_allowed_origins.write() = cfg.server.cors_allowed_origins.clone();
        self.stream_early_commit_ms.store(
            cfg.strategy.stream_early_commit_ms.unwrap_or(0),
            Ordering::Relaxed,
        );
        // Affinity capacity and TTL apply live: shrinking
        // capacity evicts least-recently-touched pins, and a
        // shrunk TTL re-clamps live pins' expiry (wave 39
        // audit M2 — it used to apply only to new pins, and
        // the first refresh under the new TTL killed old pins
        // instantly). Enabled rides the rebuilt router's
        // policy, so it swaps with the same generation.
        self.affinity
            .set_capacity(cfg.strategy.affinity.max_entries, Instant::now());
        self.affinity.set_ttl(
            Duration::from_secs(cfg.strategy.affinity.ttl_seconds),
            Instant::now(),
        );
        self.body_read_timeout_ms
            .store(cfg.server.body_read_timeout_ms, Ordering::Relaxed);
        // The concurrency cap applies live, like the body-read
        // deadline: resizing never revokes held permits (a
        // shrink converges as in-flight requests finish).
        self.concurrency.resize(effective_max_concurrent_requests(
            cfg,
            &self.hardware_profile,
        ));
        // The byte budget applies live the same way: held
        // charges are never revoked, a shrink converges as
        // in-flight requests finish.
        self.concurrency
            .resize_byte_limit(effective_max_concurrent_body_units(
                cfg,
                &self.hardware_profile,
            ));
        // The connection cap applies live the same way: the
        // accept loop reads the gate per connection, and
        // shrinking never revokes a held connection.
        self.connections
            .resize(effective_max_connections(cfg, &self.hardware_profile));
        warn_if_connection_cap_starves(cfg, &self.hardware_profile);
        let capacity_mb = cfg
            .cache
            .max_memory_mb
            .unwrap_or(self.hardware_profile.cache_capacity_mb);
        if cfg.cache.ttl_seconds != self.cache_built_ttl_seconds
            || capacity_mb != self.cache_built_capacity_mb
        {
            tracing::warn!(
                built_ttl_seconds = self.cache_built_ttl_seconds,
                reload_ttl_seconds = cfg.cache.ttl_seconds,
                built_capacity_mb = self.cache_built_capacity_mb,
                reload_capacity_mb = capacity_mb,
                "cache ttl_seconds/max_memory_mb changed on reload: restart-only, keeping built values"
            );
        }
        // Routing may have changed under every cached answer
        // (provider endpoints, combo members, credentials): a
        // successful reload always invalidates the cache. (A
        // rejected one returned above, before any mutation, and
        // must not purge.) Purge brackets publication (wave 40
        // audit A2, see purge_around_publish): registry reload
        // and router swap publish together between the purges.
        purge_around_publish(
            || self.cache.purge(),
            || {
                self.registry.reload(cfg);
                self.refresh_declared_rates();
                *self.router.write() = router;
            },
        );
        // After the registry publish: configured RPM keys
        // canonicalize through the new twin map (wave 97
        // batch D), so a limit named on either exact twin
        // lands on the health entry reservations book.
        apply_rate_limits(&self.health, &self.registry, cfg);
        // Roles/registry/policy moved under the swap; the
        // assignment TTL cache must not answer past it
        // (wave 94 batch B). Bumped after the publish
        // lands (wave 95 batch B), and only on success: a
        // refused swap changed nothing and needs no
        // recompute.
        self.bump_assignment_generation();
        *self.refused_downgrade_logged.lock() = None;
        // Key hygiene on the applied config (wave 78 batch
        // C): a reload introducing a short / duplicate /
        // admin-identical key used to apply silently; only
        // `config validate` warned. Successful swaps only —
        // a rejected reload keeps the old keys.
        for warning in
            vibe_router_config::key_hygiene_warnings(cfg, vibe_router_core::lookup_env_var)
        {
            tracing::warn!("config reload: {warning}");
        }
        Ok(())
    }
}

/// Convert a persisted proxy record into a live pool entry.
pub fn proxy_entry_from_record(pr: &ProxyRecord) -> ProxyEntry {
    ProxyEntry {
        id: pr.id.clone(),
        url: pr.url.clone(),
        tag: pr.tag.parse::<ProxyTag>().unwrap_or(ProxyTag::Direct),
        enabled: pr.enabled,
        weight: pr.weight.max(1),
        origin: ProxyOrigin::Stored,
    }
}

/// Convert a live pool entry into a persistable record.
pub fn proxy_record_from_entry(p: &ProxyEntry) -> ProxyRecord {
    ProxyRecord {
        id: p.id.clone(),
        url: p.url.clone(),
        tag: p.tag.to_string(),
        enabled: p.enabled,
        weight: p.weight.max(1),
    }
}

/// v0.1 supports one rate-limit scope: fixed-window RPM per `provider/model`.
/// Matching on the enum is exhaustive *on purpose*: when RPD/TPM/concurrency
/// join `RateLimitScope`, this is the line that fails to compile and forces
/// the accounting decision, instead of new scopes silently doing nothing.
fn apply_rate_limits(health: &HealthState, registry: &Registry, cfg: &AppConfig) {
    use vibe_router_config::RateLimitScope;
    // Replace semantics: unchanged limits keep their windows
    // across a reload, and a limit deleted from config stops
    // being enforced (the old add-only apply refunded windows
    // on every TOML touch and never cleared removals).
    // Keys canonicalize through the exact-twin map (wave 97
    // batch D): reservations book the canonical health key,
    // so a limit configured on the non-canonical twin must
    // land on that same entry or it silently never binds.
    // Limits named on both twins collide on one entry; the
    // most constrained (smallest effective allowance) wins.
    let mut desired: HashMap<String, (u32, u32)> = HashMap::new();
    for (model, limit) in &cfg.limits.rate_limits {
        match limit.scope {
            RateLimitScope::RequestsPerMinute => {
                let key = registry.health_model_id(model);
                let candidate = (limit.limit, limit.safety_margin_pct);
                match desired.get(&key) {
                    Some(&(l, m))
                        if u64::from(l) * u64::from(m)
                            <= u64::from(candidate.0) * u64::from(candidate.1) => {}
                    _ => {
                        desired.insert(key, candidate);
                    }
                }
            }
        }
    }
    health.replace_rate_limits(&desired);
}

// Eight distinct shared Arcs, each wired into a different
// part of the router; bundling them would only rename the
// parameter list.
#[allow(clippy::too_many_arguments)]
fn build_router(
    cfg: &AppConfig,
    registry: Arc<Registry>,
    health: Arc<HealthState>,
    budget: Arc<DailyBudget>,
    allow_local_upstreams: Arc<AtomicBool>,
    affinity: Arc<AffinityStore>,
    rotation: Arc<ComboRotationStore>,
    alerts: Arc<crate::alerts::AlertSink>,
) -> AppRouter {
    let classifier = Arc::new(ConfigClassifier::new(
        &cfg.limits,
        &cfg.strategy,
        cfg.router.error_rules.clone(),
    ));
    // The transport records upstream rate-limit observations into the same
    // health tracker the router consults, and paces single-key providers
    // through it.
    let upstream = Arc::new(
        HttpUpstream::new(registry.clone())
            // The same classifier the driver books pre-stream
            // verdicts with, so a typed error after first
            // content books the identical verdict in the pump.
            .with_classifier(classifier.clone())
            .with_health(health.clone())
            .with_provider_event_sink(alerts)
            .with_allow_local_upstreams_shared(allow_local_upstreams),
    );
    Router::new(
        registry,
        health,
        classifier,
        upstream,
        policy_from_config(cfg),
    )
    .with_budget_gate(budget)
    .with_affinity_store(affinity)
    .with_rotation_store(rotation)
}

fn policy_from_config(cfg: &AppConfig) -> Policy {
    Policy {
        request_budget: Duration::from_millis(cfg.strategy.request_budget_ms),
        max_attempts: cfg.strategy.max_attempts,
        // Config 0 is the explicit disable (wave 96
        // batch A); absent already defaults to 30s in
        // the schema.
        max_member_elapsed: cfg
            .strategy
            .max_member_elapsed_ms
            .filter(|ms| *ms > 0)
            .map(Duration::from_millis),
        max_member_attempts: cfg.strategy.max_member_attempts,
        connect_timeout: Duration::from_millis(cfg.strategy.connect_timeout_ms),
        first_chunk_timeout: Duration::from_millis(cfg.strategy.first_chunk_timeout_ms),
        chunk_stall_timeout: Duration::from_millis(cfg.strategy.stall_timeout_ms),
        default_retry_delay: DEFAULT_RETRY_DELAY,
        combo_latency_ordering: cfg.server.combo_latency_ordering,
        stream_total_timeout: cfg
            .strategy
            .stream_total_timeout_ms
            .map(Duration::from_millis),
        max_blocked_wait: Duration::from_millis(cfg.strategy.max_blocked_wait_ms),
        affinity_enabled: cfg.strategy.affinity.enabled,
        affinity_allow_header_override: cfg.strategy.affinity.allow_header_override,
        affinity_ttl: Duration::from_secs(cfg.strategy.affinity.ttl_seconds),
        data_policy_requirement: cfg.strategy.data_policy.clone().unwrap_or_default(),
        price_ceiling: cfg.strategy.price_ceiling(),
        allow_client_model_lists: cfg.strategy.allow_client_model_lists,
        allow_client_deadline: cfg.strategy.allow_client_deadline,
    }
}

/// Floor between same-candidate retries when the retry table gives no delay.
const DEFAULT_RETRY_DELAY: Duration = Duration::from_millis(500);

pub fn provider_from_runtime(
    rp: &vibe_router_storage::RuntimeProvider,
) -> vibe_router_config::ProviderConfig {
    vibe_router_config::ProviderConfig {
        id: rp.id.clone(),
        display_name: rp.display_name.clone(),
        base_url: rp.base_url.clone(),
        format: vibe_router_config::WireFormatSerde(
            rp.format.clone().unwrap_or_else(|| "openai".into()),
        ),
        auth: vibe_router_config::AuthConfig {
            // Trim + case-insensitive bearer: a stored `BEARER` /
            // ` Bearer ` (persisted before normalization at the
            // admin boundary) must still serve as Bearer, not as
            // a custom header sending the secret raw.
            scheme: match rp.auth_scheme.as_deref().unwrap_or("Bearer").trim() {
                scheme if scheme.eq_ignore_ascii_case("bearer") => {
                    vibe_router_config::AuthScheme::Bearer
                }
                custom => vibe_router_config::AuthScheme::Custom {
                    header_name: custom.into(),
                },
            },
            secret: rp.auth_secret.clone().unwrap_or_default(),
            secrets: Vec::new(),
            api_keys: rp.api_keys.clone(),
            strategy: rp.key_strategy.clone(),
            auth_cooldown_ms: None,
        },
        api_keys: rp.api_keys.clone(),
        key_strategy: rp.key_strategy.clone(),
        headers: rp.headers.clone(),
        models: rp
            .models
            .iter()
            .map(|m| vibe_router_config::ModelConfig {
                id: m.id.clone(),
                name: m.name.clone(),
                context: m.context,
                max_output: m.max_output,
                // Carry the persisted declaration through: dropping the
                // ladder here is what made catalog/runtime models lose
                // their advertised effort levels after a restart.
                effort_levels: m.effort_levels.clone(),
                supports_tools: m.supports_tools,
                supports_vision: m.supports_vision,
                free: m.free,
                price_micros: m.price_micros.map(|p| vibe_router_core::PriceMicros {
                    prompt: p.prompt,
                    completion: p.completion,
                }),
                tier: m.tier.clone(),
                quality_score: m.quality_score,
                quality_source: m.quality_source.clone(),
                capabilities: m.capabilities.clone(),
            })
            .collect(),
        passthrough: rp.passthrough,
        // Stored billing was validated at the write boundary;
        // anything but the one known spelling reads as
        // undeclared rather than inventing a ranking.
        billing: match rp.billing.as_deref() {
            Some("subscription") => Some(ProviderBilling::Subscription),
            _ => None,
        },
        // Stored data policy was validated at the write
        // boundary; a payload that no longer parses (hand-edited
        // store) reads as unknown — ineligible under a
        // requirement, never invented.
        data_policy: rp.data_policy.as_ref().and_then(|value| {
            let mut policy: vibe_router_core::DataPolicy =
                serde_json::from_value(value.clone()).ok()?;
            policy.normalize();
            policy.validate().ok()?;
            Some(policy)
        }),
        // File-config opt-in only: a runtime-registered
        // provider never lets clients shape Ollama resources.
        allow_ollama_client_options: false,
    }
}

pub fn runtime_from_provider_config(
    p: &vibe_router_config::ProviderConfig,
) -> vibe_router_storage::RuntimeProvider {
    vibe_router_storage::RuntimeProvider {
        id: p.id.clone(),
        display_name: p.display_name.clone(),
        base_url: p.base_url.clone(),
        format: Some(p.format.0.clone()),
        auth_scheme: Some(match &p.auth.scheme {
            vibe_router_config::AuthScheme::Bearer => "Bearer".into(),
            vibe_router_config::AuthScheme::Custom { header_name } => header_name.clone(),
        }),
        auth_secret: Some(p.auth.secret.clone()),
        api_keys: if !p.api_keys.is_empty() {
            p.api_keys.clone()
        } else if !p.auth.api_keys.is_empty() {
            p.auth.api_keys.clone()
        } else {
            p.auth.secrets.clone()
        },
        key_strategy: p.key_strategy.clone(),
        headers: p.headers.clone(),
        models: p
            .models
            .iter()
            .map(|m| vibe_router_storage::RuntimeModel {
                id: m.id.clone(),
                name: m.name.clone(),
                context: m.context,
                max_output: m.max_output,
                effort_levels: m.effort_levels.clone(),
                supports_tools: m.supports_tools,
                supports_vision: m.supports_vision,
                free: m.free,
                price_micros: m.price_micros.map(|p| vibe_router_storage::PriceMicros {
                    prompt: p.prompt,
                    completion: p.completion,
                }),
                tier: m.tier.clone(),
                quality_score: m.quality_score,
                quality_source: m.quality_source.clone(),
                capabilities: m.capabilities.clone(),
            })
            .collect(),
        passthrough: p.passthrough,
        billing: p.billing.map(|b| b.as_str().to_string()),
        data_policy: p
            .data_policy
            .as_ref()
            .and_then(|policy| serde_json::to_value(policy).ok()),
        enabled: None,
        last_health_check: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_never_prints_resolved_auth_keys() {
        let auth = Auth::from_keys(vec!["SENTINEL_RESOLVED_KEY".into()]);
        let dbg = format!("{auth:?}");
        assert!(!dbg.contains("SENTINEL_RESOLVED_KEY"), "{dbg}");
        assert_eq!(format!("{:?}", Auth::Open), "Open");
    }

    fn cfg() -> AppConfig {
        AppConfig::minimal()
    }

    #[test]
    fn publish_is_bracketed_by_cache_purges() {
        // Wave 40 audit A2: publish-then-purge let a request
        // starting after publication hit a pre-change cached
        // answer under the new identity; purge-then-publish
        // (the pre-L7 order) let a mid-publish capture put an
        // old-identity answer past the purge. Bracketed: at
        // publish time the stale entry is already gone, and a
        // generation captured mid-publish cannot put after.
        let cache = vibe_router_cache::PromptCache::new(1 << 20, Duration::from_secs(60));
        let body = serde_json::json!({
            "id": "c1",
            "choices": [{"message": {"role": "assistant", "content": "old identity"}}]
        });
        assert!(cache.put("k".into(), body.clone(), None));
        let order = std::cell::RefCell::new(Vec::new());
        let captured_mid_publish = std::cell::Cell::new(0u64);
        purge_around_publish(
            || {
                order.borrow_mut().push("purge");
                cache.purge();
            },
            || {
                order.borrow_mut().push("publish");
                // A request starting the instant the new
                // identity is visible must not hit the
                // pre-change entry.
                assert!(cache.get("k").is_none(), "stale hit after publication");
                captured_mid_publish.set(cache.generation());
            },
        );
        assert_eq!(*order.borrow(), vec!["purge", "publish", "purge"]);
        assert!(
            !cache.put_if_generation(
                captured_mid_publish.get(),
                "k".into(),
                body.clone(),
                None,
                false,
                Vec::new(),
                Vec::new(),
                None,
                false
            ),
            "mid-publish capture must not put past the second purge"
        );
        assert!(
            cache.put_if_generation(
                cache.generation(),
                "k".into(),
                body,
                None,
                false,
                Vec::new(),
                Vec::new(),
                None,
                false
            ),
            "post-publish capture puts normally"
        );
    }

    /// Startup restore must surface a storage failure, not come up
    /// healthy with runtime state silently vanished.
    #[tokio::test]
    async fn restore_surfaces_storage_error() {
        use vibe_router_storage::{
            BackendError, ComboStore, ProviderStore, StorageError, UsageStore,
        };

        struct FailingStore;
        impl UsageStore for FailingStore {
            fn append(&self, _r: UsageRecord) {}
            fn recent(
                &self,
                _l: u32,
            ) -> vibe_router_storage::StorageResult<Vec<vibe_router_storage::StoredUsage>>
            {
                Err(StorageError::Backend("down".into()))
            }
            fn recent_by_request_id(
                &self,
                _id: &str,
                _l: u32,
            ) -> vibe_router_storage::StorageResult<Vec<vibe_router_storage::StoredUsage>>
            {
                Err(StorageError::Backend("down".into()))
            }
            fn recent_by_trace_id(
                &self,
                _id: &str,
                _l: u32,
            ) -> vibe_router_storage::StorageResult<Vec<vibe_router_storage::StoredUsage>>
            {
                Err(StorageError::Backend("down".into()))
            }
            fn recent_by_tags(
                &self,
                _tags: &[String],
                _l: u32,
            ) -> vibe_router_storage::StorageResult<Vec<vibe_router_storage::StoredUsage>>
            {
                Err(StorageError::Backend("down".into()))
            }
            fn export_range(
                &self,
                _f: Option<i64>,
                _t: Option<i64>,
                _l: u32,
            ) -> vibe_router_storage::StorageResult<Vec<vibe_router_storage::StoredUsage>>
            {
                Err(StorageError::Backend("down".into()))
            }
            fn totals(&self) -> vibe_router_storage::StorageResult<vibe_router_storage::Totals> {
                Err(StorageError::Backend("down".into()))
            }
            fn daily_usage(
                &self,
                _f: i64,
                _t: i64,
            ) -> vibe_router_storage::StorageResult<Vec<vibe_router_storage::DailyUsage>>
            {
                Err(StorageError::Backend("down".into()))
            }
        }
        impl ProviderStore for FailingStore {
            fn list_providers(
                &self,
            ) -> vibe_router_storage::StorageResult<Vec<vibe_router_storage::RuntimeProvider>>
            {
                Err(StorageError::Backend("down".into()))
            }
            fn upsert_provider(
                &self,
                _p: &vibe_router_storage::RuntimeProvider,
            ) -> vibe_router_storage::StorageResult<()> {
                Err(StorageError::Backend("down".into()))
            }
            fn delete_provider(&self, _id: &str) -> vibe_router_storage::StorageResult<bool> {
                Err(StorageError::Backend("down".into()))
            }
        }
        impl ComboStore for FailingStore {
            fn list_combos(
                &self,
            ) -> vibe_router_storage::StorageResult<Vec<vibe_router_storage::RuntimeCombo>>
            {
                Err(StorageError::Backend("down".into()))
            }
            fn upsert_combo(
                &self,
                _c: &vibe_router_storage::RuntimeCombo,
            ) -> vibe_router_storage::StorageResult<()> {
                Err(StorageError::Backend("down".into()))
            }
            fn delete_combo(&self, _n: &str) -> vibe_router_storage::StorageResult<bool> {
                Err(StorageError::Backend("down".into()))
            }
        }

        struct FailingBackend;
        #[async_trait::async_trait]
        impl StorageBackend for FailingBackend {
            async fn get_providers(
                &self,
            ) -> vibe_router_storage::BackendResult<Vec<vibe_router_storage::Provider>>
            {
                Err(BackendError::Unavailable("down".into()))
            }
            async fn save_provider(
                &self,
                _p: &vibe_router_storage::Provider,
            ) -> vibe_router_storage::BackendResult<()> {
                Err(BackendError::Unavailable("down".into()))
            }
            async fn delete_provider(&self, _id: &str) -> vibe_router_storage::BackendResult<()> {
                Err(BackendError::Unavailable("down".into()))
            }
            async fn get_combos(
                &self,
            ) -> vibe_router_storage::BackendResult<Vec<vibe_router_storage::Combo>> {
                Err(BackendError::Unavailable("down".into()))
            }
            async fn save_combo(
                &self,
                _c: &vibe_router_storage::Combo,
            ) -> vibe_router_storage::BackendResult<()> {
                Err(BackendError::Unavailable("down".into()))
            }
            async fn delete_combo(&self, _id: &str) -> vibe_router_storage::BackendResult<()> {
                Err(BackendError::Unavailable("down".into()))
            }
            async fn get_aliases(
                &self,
            ) -> vibe_router_storage::BackendResult<HashMap<String, String>> {
                Err(BackendError::Unavailable("down".into()))
            }
            async fn save_alias(
                &self,
                _a: &str,
                _t: &str,
            ) -> vibe_router_storage::BackendResult<()> {
                Err(BackendError::Unavailable("down".into()))
            }
            async fn delete_alias(&self, _a: &str) -> vibe_router_storage::BackendResult<bool> {
                Err(BackendError::Unavailable("down".into()))
            }
            async fn get_proxies(&self) -> vibe_router_storage::BackendResult<Vec<ProxyRecord>> {
                Err(BackendError::Unavailable("down".into()))
            }
            async fn save_proxy(&self, _p: &ProxyRecord) -> vibe_router_storage::BackendResult<()> {
                Err(BackendError::Unavailable("down".into()))
            }
            async fn delete_proxy(&self, _id: &str) -> vibe_router_storage::BackendResult<bool> {
                Err(BackendError::Unavailable("down".into()))
            }
            async fn record_usage(
                &self,
                _s: &UsageRecord,
            ) -> vibe_router_storage::BackendResult<Option<u64>> {
                Err(BackendError::Unavailable("down".into()))
            }
            async fn get_usage_metrics(
                &self,
            ) -> vibe_router_storage::BackendResult<vibe_router_storage::UsageMetricsSummary>
            {
                Err(BackendError::Unavailable("down".into()))
            }
            async fn get_model_usage_aggregates(
                &self,
                _w: Duration,
            ) -> vibe_router_storage::BackendResult<HashMap<String, ModelUsageAggregate>>
            {
                Err(BackendError::Unavailable("down".into()))
            }
            async fn get_spend_micros_since(
                &self,
                _s: i64,
            ) -> vibe_router_storage::BackendResult<u64> {
                Err(BackendError::Unavailable("down".into()))
            }
            async fn get_cost_breakdown(
                &self,
            ) -> vibe_router_storage::BackendResult<vibe_router_storage::CostBreakdown>
            {
                Err(BackendError::Unavailable("down".into()))
            }
            async fn set_rate(
                &self,
                _m: &str,
                _r: Rates,
            ) -> vibe_router_storage::BackendResult<()> {
                Err(BackendError::Unavailable("down".into()))
            }
            async fn delete_rate(&self, _m: &str) -> vibe_router_storage::BackendResult<bool> {
                Err(BackendError::Unavailable("down".into()))
            }
            async fn get_rates(
                &self,
            ) -> vibe_router_storage::BackendResult<HashMap<String, Rates>> {
                Err(BackendError::Unavailable("down".into()))
            }
        }

        let registry = Registry::from_config(&cfg());
        let store: Arc<dyn Store> = Arc::new(FailingStore);
        let backend: Arc<dyn StorageBackend> = Arc::new(FailingBackend);
        let err = restore_runtime_state(&registry, &store, &backend)
            .await
            .unwrap_err();
        assert!(err.contains("restoring"), "{err}");
    }

    #[test]
    fn auth_identify_first_match_open_and_invalid() {
        let auth = Auth::from_keys(vec!["sk-a".into(), "sk-b".into(), "sk-a".into()]);
        assert_eq!(
            auth.identify(Some("sk-a")),
            Some(Some(0)),
            "first match wins"
        );
        assert_eq!(auth.identify(Some("sk-b")), Some(Some(1)));
        assert_eq!(auth.identify(Some("sk-nope")), None);
        assert_eq!(auth.identify(None), None);
        assert_eq!(auth.key_count(), 3);
        assert_eq!(Auth::Open.identify(None), Some(None), "open: no identity");
        assert_eq!(Auth::Open.identify(Some("anything")), Some(None));
        assert_eq!(Auth::Open.key_count(), 0);
    }

    #[test]
    fn auth_identify_long_presented_key_not_per_key_work_wave159() {
        // Wave 159 batch B: identify runs under the
        // auth-pair lock on every surface, and the
        // constant-time compare folded over the longer
        // input per configured key, so one
        // unauthenticated herd member presenting a
        // header-sized key multiplied its length by
        // the key count inside the lock every other
        // auth check (and reload) queues behind. The
        // presented value must be reduced once, not
        // re-folded per key.
        let auth = Auth::from_keys((0..128).map(|i| format!("sk-{i}")).collect());
        let presented = "x".repeat(1_000_000);
        let started = Instant::now();
        assert_eq!(auth.identify(Some(&presented)), None);
        assert!(
            started.elapsed() < Duration::from_millis(250),
            "identify took {:?} for a 1MB presented key over 128 keys",
            started.elapsed()
        );
        // The real keys still identify, first match wins.
        assert_eq!(auth.identify(Some("sk-127")), Some(Some(127)));
    }

    fn per_key_caps(
        count: Option<usize>,
        body_mb: Option<usize>,
        rpm: Option<u32>,
    ) -> Option<PerApiKeyConfig> {
        Some(PerApiKeyConfig {
            max_concurrent_requests: count,
            max_concurrent_body_mb: body_mb,
            requests_per_minute: rpm,
        })
    }

    #[test]
    fn per_key_gate_isolates_keys_and_counts_rejections() {
        let gate = PerKeyGate::new(per_key_caps(Some(1), None, None), 2);
        let _held = gate.try_acquire_concurrency(Some(0), 1).unwrap();
        // Same key saturated: client error, not global overload.
        let err = gate.try_acquire_concurrency(Some(0), 1).unwrap_err();
        assert_eq!(err, RouterError::ClientConcurrencyLimit { limit: 1 });
        assert_eq!(err.status(), 503);
        assert_eq!(err.code(), "client_concurrency_limit");
        // Other key unaffected; open mode has no slot.
        let _other = gate.try_acquire_concurrency(Some(1), 1).unwrap();
        assert!(gate.try_acquire_concurrency(None, 1).unwrap().is_none());
        let (caps, rejected) = gate.snapshot();
        assert_eq!(caps, per_key_caps(Some(1), None, None));
        assert_eq!(rejected, 1, "aggregate rejection count");
    }

    #[test]
    fn per_key_byte_gate_keeps_lone_request_rule() {
        // 1 MiB budget = 16 units; a lone oversize charge is
        // admitted, a second while it is held is not.
        let gate = PerKeyGate::new(per_key_caps(None, Some(1), None), 1);
        let _held = gate.try_acquire_concurrency(Some(0), 512).unwrap();
        let err = gate.try_acquire_concurrency(Some(0), 1).unwrap_err();
        assert_eq!(
            err,
            RouterError::ClientConcurrencyLimit { limit: 1 },
            "byte-only caps report the MiB budget"
        );
    }

    #[test]
    fn per_key_rpm_is_exact_and_isolated() {
        let gate = PerKeyGate::new(per_key_caps(None, None, Some(2)), 2);
        gate.check_rpm(Some(0)).unwrap();
        gate.check_rpm(Some(0)).unwrap();
        let err = gate.check_rpm(Some(0)).unwrap_err();
        assert_eq!(err.status(), 429);
        assert_eq!(err.code(), "client_rate_limit_exceeded");
        assert!(err
            .retry_after_secs()
            .is_some_and(|s| (1..=60).contains(&s)));
        // Other key's window is untouched; open mode uncapped.
        gate.check_rpm(Some(1)).unwrap();
        gate.check_rpm(None).unwrap();
        assert_eq!(gate.snapshot().1, 1);
    }

    #[test]
    fn per_key_rpm_snapshot_is_exact_or_absent() {
        // No RPM cap configured: no snapshot, whatever the
        // key — absence is the signal, never a number.
        let gate = PerKeyGate::new(per_key_caps(Some(1), None, None), 1);
        assert_eq!(gate.rpm_snapshot(Some(0)), None);
        assert_eq!(gate.rpm_snapshot(None), None, "open mode");
        let gate = PerKeyGate::new(None, 0);
        assert_eq!(gate.rpm_snapshot(Some(0)), None, "no slots");

        let gate = PerKeyGate::new(per_key_caps(None, None, Some(3)), 2);
        // Idle window: full remaining, no reset phase.
        let snap = gate.rpm_snapshot(Some(0)).expect("cap configured");
        assert_eq!((snap.limit, snap.remaining), (3, 3));
        assert_eq!(snap.reset_after, None, "nothing booked yet");
        gate.check_rpm(Some(0)).unwrap();
        let snap = gate.rpm_snapshot(Some(0)).unwrap();
        assert_eq!((snap.limit, snap.remaining), (3, 2), "booking counted");
        assert!(
            snap.reset_after
                .is_some_and(|d| d <= Duration::from_secs(60) && d > Duration::from_secs(59)),
            "window anchored on the booking: {:?}",
            snap.reset_after
        );
        // Other key untouched; exhausting reports 0, and a
        // shrink below the booked count stays 0.
        assert_eq!(gate.rpm_snapshot(Some(1)).unwrap().remaining, 3);
        gate.check_rpm(Some(0)).unwrap();
        gate.check_rpm(Some(0)).unwrap();
        assert_eq!(gate.rpm_snapshot(Some(0)).unwrap().remaining, 0);
        let shrunk = gate.resized(per_key_caps(None, None, Some(1)), 2);
        let snap = shrunk.rpm_snapshot(Some(0)).unwrap();
        assert_eq!((snap.limit, snap.remaining), (1, 0), "never negative");
        // Removing the cap removes the snapshot.
        let uncapped = gate.resized(per_key_caps(Some(1), None, None), 2);
        assert_eq!(uncapped.rpm_snapshot(Some(0)), None);
    }

    #[test]
    fn per_key_resize_preserves_permits_window_and_counter() {
        let gate = PerKeyGate::new(per_key_caps(Some(1), None, Some(1)), 1);
        let held = gate.try_acquire_concurrency(Some(0), 1).unwrap();
        gate.check_rpm(Some(0)).unwrap();
        assert!(gate.check_rpm(Some(0)).is_err(), "window full");
        // Reload: same caps, plus a second key. The held
        // permit still occupies the slot and the RPM window
        // is not refunded by the resize.
        let gate2 = gate.resized(per_key_caps(Some(1), None, Some(1)), 2);
        assert!(gate2.try_acquire_concurrency(Some(0), 1).is_err());
        assert!(gate2.check_rpm(Some(0)).is_err(), "window preserved");
        gate2.check_rpm(Some(1)).unwrap();
        assert_eq!(gate2.snapshot().1, 3, "rejections carry across generations");
        drop(held);
        let _again = gate2.try_acquire_concurrency(Some(0), 1).unwrap();
        // Raising the RPM limit in place admits against the
        // same window (count preserved, limit moved).
        let gate3 = gate2.resized(per_key_caps(Some(1), None, Some(3)), 2);
        gate3.check_rpm(Some(0)).unwrap();
        gate3.check_rpm(Some(0)).unwrap();
        assert!(gate3.check_rpm(Some(0)).is_err(), "exact at the new limit");
    }

    #[test]
    fn ct_eq_matches_equal_keys() {
        assert!(ct_eq(b"sk-live-secret", b"sk-live-secret"));
        assert!(ct_eq(b"x", b"x"));
    }

    #[test]
    fn ct_eq_rejects_same_length_mismatch() {
        assert!(!ct_eq(b"sk-live-secret", b"sk-live-secreu"));
        assert!(!ct_eq(b"aaaa", b"baaa"));
    }

    #[test]
    fn ct_eq_rejects_prefix_and_different_length() {
        // A presented key that is a prefix of the real one (or vice versa)
        // must not match, and must be rejected by the full fold, not by an
        // early length return.
        assert!(!ct_eq(b"sk-live", b"sk-live-secret"));
        assert!(!ct_eq(b"sk-live-secret", b"sk-live"));
        assert!(!ct_eq(b"", b"x"));
        assert!(!ct_eq(b"x", b""));
    }

    #[test]
    fn ct_eq_empty_slices() {
        assert!(ct_eq(b"", b""));
        assert!(ct_eq(&[], &[]));
    }

    #[tokio::test]
    async fn endpoint_url_is_a_valid_url_for_ipv6_bind() {
        let mut c = cfg();
        c.storage.sqlite_path = String::new();
        c.router.storage.sqlite_path = String::new();
        c.server.auto_discover_proxies = false;
        c.server.auto_discover_local = false;
        c.server.host = "::1".into();
        c.server.port = 20128;
        let state = AppState::build(&c, Some(RuntimeProfile::Vps))
            .await
            .unwrap();
        assert_eq!(state.endpoint_url, "http://[::1]:20128/v1");
        let parsed = url::Url::parse(&state.endpoint_url).expect("valid URL");
        assert_eq!(parsed.host_str(), Some("[::1]"));
        assert_eq!(parsed.port(), Some(20128));
    }

    #[tokio::test]
    async fn swap_config_serialized_waits_for_admin_mutation() {
        // Regression: hot-reload swapped config without taking
        // `admin_mutations`, so a reload could land between an
        // admin create's validation (file ownership,
        // allow_local_upstreams) and its persist+publish,
        // making the verdicts stale. The serialized swap must
        // not apply while an admin mutation holds the lock,
        // and must apply once it releases.
        let mut c = cfg();
        c.storage.sqlite_path = String::new();
        c.router.storage.sqlite_path = String::new();
        c.server.auto_discover_proxies = false;
        c.server.auto_discover_local = false;
        c.server.allow_local_upstreams = true;
        c.router.server.allow_local_upstreams = true;
        let state = Arc::new(
            AppState::build(&c, Some(RuntimeProfile::Vps))
                .await
                .unwrap(),
        );
        assert!(state.allow_local_upstreams());

        let mut tightened = c.clone();
        tightened.server.allow_local_upstreams = false;
        tightened.router.server.allow_local_upstreams = false;

        // An admin mutation in flight (its DNS/storage await).
        let mutation = state.admin_mutations.lock().await;
        let swap = {
            let state = state.clone();
            tokio::spawn(async move { state.swap_config_serialized(&tightened).await })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!swap.is_finished(), "swap waits for the admin mutation");
        assert!(
            state.allow_local_upstreams(),
            "no partial swap while the mutation holds the lock"
        );

        drop(mutation);
        swap.await
            .expect("swap task ok")
            .expect("swap applies after release");
        assert!(
            !state.allow_local_upstreams(),
            "tightened flag live after the serialized swap"
        );
    }

    #[tokio::test]
    async fn swap_config_applies_cooldown_bounds_live() {
        fn cooling_remaining(state: &AppState, model: &str) -> Duration {
            let snap = state.health.snapshot();
            let entry = snap.iter().find(|s| s.model == model).unwrap();
            entry
                .cooling_until
                .expect("cooling")
                .duration_since(std::time::Instant::now())
        }
        let mut c = cfg();
        c.storage.sqlite_path = String::new();
        c.router.storage.sqlite_path = String::new();
        c.server.auto_discover_proxies = false;
        c.server.auto_discover_local = false;
        c.limits.cooldown.transient_ms = 30_000;
        c.limits.cooldown.max_ms = 60_000;
        c.router.limits = c.limits.clone();
        let state = AppState::build(&c, Some(RuntimeProfile::Vps))
            .await
            .unwrap();

        // Shrink on reload: TimedOut cools for the new transient,
        // a long Fallback caps at the new max.
        let mut c2 = c.clone();
        c2.limits.cooldown.transient_ms = 5_000;
        c2.limits.cooldown.max_ms = 10_000;
        c2.router.limits = c2.limits.clone();
        state.swap_config(&c2).unwrap();
        state
            .health
            .record("p/timed-out", vibe_router_core::Outcome::TimedOut);
        let remaining = cooling_remaining(&state, "p/timed-out");
        assert!(
            remaining <= Duration::from_secs(5) && remaining > Duration::from_secs(4),
            "shrunk transient applies: {remaining:?}"
        );
        state.health.record(
            "p/fallback",
            vibe_router_core::Outcome::Fallback(
                vibe_router_core::Fallback::new(429).with_cooldown(Duration::from_secs(300)),
            ),
        );
        let remaining = cooling_remaining(&state, "p/fallback");
        assert!(
            remaining <= Duration::from_secs(10) && remaining > Duration::from_secs(9),
            "shrunk max caps: {remaining:?}"
        );

        // Raise max on reload: the same Fallback cools in full,
        // past the built 60s cap.
        let mut c3 = c.clone();
        c3.limits.cooldown.transient_ms = 5_000;
        c3.limits.cooldown.max_ms = 600_000;
        c3.router.limits = c3.limits.clone();
        state.swap_config(&c3).unwrap();
        state.health.record(
            "p/raised",
            vibe_router_core::Outcome::Fallback(
                vibe_router_core::Fallback::new(429).with_cooldown(Duration::from_secs(300)),
            ),
        );
        let remaining = cooling_remaining(&state, "p/raised");
        assert!(
            remaining <= Duration::from_secs(300) && remaining > Duration::from_secs(60),
            "raised max applies: {remaining:?}"
        );
    }

    #[test]
    fn cache_max_memory_mb_toml_parsing() {
        // Existing TOML files keep working: an explicit value parses as Some.
        let explicit = AppConfig::parse_str("[cache]\nmax_memory_mb = 32\n").unwrap();
        assert_eq!(explicit.cache.max_memory_mb, Some(32));
        let explicit = AppConfig::parse_str("[cache]\nmax_memory_mb = 256\n").unwrap();
        assert_eq!(explicit.cache.max_memory_mb, Some(256));
        // Absent key parses as None (defer to the hardware profile).
        let absent = AppConfig::parse_str("[cache]\n").unwrap();
        assert_eq!(absent.cache.max_memory_mb, None);
    }

    #[tokio::test]
    async fn explicit_cache_capacity_wins_over_vps_profile() {
        // VPS profile default is 4 MB; an explicit max_memory_mb must be
        // honored even when it equals another profile's default (256).
        let mut c = cfg();
        c.storage.sqlite_path = String::new();
        c.server.auto_discover_proxies = false;
        c.cache.max_memory_mb = Some(256);
        c.router.cache = c.cache.clone();
        let state = AppState::build(&c, Some(RuntimeProfile::Vps))
            .await
            .unwrap();
        assert_eq!(state.hardware_profile.cache_capacity_mb, 4);
        assert_eq!(
            state.cache.stats().max_memory_bytes,
            256 * 1024 * 1024,
            "explicit max_memory_mb = 256 must not be replaced by the VPS profile"
        );

        // And an explicit 64 must be honored too (the old heuristic's other
        // special case).
        let mut c = cfg();
        c.storage.sqlite_path = String::new();
        c.server.auto_discover_proxies = false;
        c.cache.max_memory_mb = Some(64);
        c.router.cache = c.cache.clone();
        let state = AppState::build(&c, Some(RuntimeProfile::Vps))
            .await
            .unwrap();
        assert_eq!(state.cache.stats().max_memory_bytes, 64 * 1024 * 1024);
    }

    #[tokio::test]
    async fn huge_cache_capacity_saturates_instead_of_overflowing() {
        // max_memory_mb * 1024 * 1024 overflowed for absurd
        // TOML values: panic in debug, wrapped tiny cache in
        // release. It must saturate, never wrap.
        let mut c = cfg();
        c.storage.sqlite_path = String::new();
        c.server.auto_discover_proxies = false;
        c.cache.max_memory_mb = Some(usize::MAX / 2);
        c.router.cache = c.cache.clone();
        let state = AppState::build(&c, Some(RuntimeProfile::Vps))
            .await
            .unwrap();
        assert_eq!(state.cache.stats().max_memory_bytes, usize::MAX);
    }

    #[tokio::test]
    async fn absent_cache_capacity_defers_to_profile() {
        let mut c = cfg();
        c.storage.sqlite_path = String::new();
        c.server.auto_discover_proxies = false;
        c.cache.max_memory_mb = None;
        c.router.cache = c.cache.clone();
        let state = AppState::build(&c, Some(RuntimeProfile::Vps))
            .await
            .unwrap();
        assert_eq!(
            state.cache.stats().max_memory_bytes,
            4 * 1024 * 1024,
            "None must defer to the VPS profile's 4 MB cache capacity"
        );
    }

    #[tokio::test]
    async fn usage_retention_applies_at_build_and_on_reload() {
        let mut c = cfg();
        c.storage.sqlite_path = String::new();
        c.router.storage.sqlite_path = String::new();
        c.server.auto_discover_proxies = false;
        c.server.auto_discover_local = false;
        c.storage.usage_retention_days = Some(30);
        c.router.storage.usage_retention_days = Some(30);
        let state = AppState::build(&c, Some(RuntimeProfile::Vps))
            .await
            .unwrap();
        assert_eq!(state.sqlite.usage_retention_days(), Some(30));

        // Reload to keep-forever (0), then back to absent (the
        // 90-day default): both apply live, no restart.
        let mut c2 = c.clone();
        c2.storage.usage_retention_days = Some(0);
        c2.router.storage.usage_retention_days = Some(0);
        state.swap_config(&c2).unwrap();
        assert_eq!(state.sqlite.usage_retention_days(), None);
        let mut c3 = c.clone();
        c3.storage.usage_retention_days = None;
        c3.router.storage.usage_retention_days = None;
        state.swap_config(&c3).unwrap();
        assert_eq!(
            state.sqlite.usage_retention_days(),
            Some(vibe_router_storage::DEFAULT_USAGE_RETENTION_DAYS)
        );
    }

    /// H-2: a config swap rebuilds only the file half; runtime
    /// providers (restored from sqlite, catalog-registered,
    /// discovered Vibe Local nodes — all the registry's runtime
    /// layer) and the catalog's daily-free combo must survive it
    /// with membership intact, not vanish until the next
    /// catalog/discovery refresh tick.
    #[tokio::test]
    async fn response_healing_reload_and_counters() {
        let mut c = cfg();
        c.storage.sqlite_path = String::new();
        c.router.storage.sqlite_path = String::new();
        c.server.auto_discover_proxies = false;
        c.server.auto_discover_local = false;
        let state = AppState::build(&c, Some(RuntimeProfile::Vps))
            .await
            .unwrap();
        assert!(!state.response_healing_enabled(), "off by default");
        assert_eq!(
            state.response_healing_counters(),
            HealingCounters::default()
        );
        let mut body = serde_json::json!({
            "choices": [{
                "message": {"role": "assistant",
                            "content": "{\"a\":1,}",
                            "tool_calls": [
                                {"id": "c1", "type": "function",
                                 "function": {"name": "f",
                                              "arguments": "{\"x\":1,}"}},
                                {"id": "c2", "type": "function",
                                 "function": {"name": "g",
                                              "arguments": "[1]"}}
                            ]},
                "finish_reason": "tool_calls"
            }]
        });
        let stats = vibe_router_translate::heal_canonical_response(
            &mut body,
            Some(vibe_router_translate::HealingContentMode::JsonObject),
        );
        state.record_response_healing(&stats);
        // Hot reload toggles the operator default live; the
        // cumulative counters are traffic facts and survive.
        let mut c2 = c.clone();
        c2.response_healing.enabled = true;
        c2.router.response_healing.enabled = true;
        state.swap_config(&c2).unwrap();
        assert!(state.response_healing_enabled());
        assert_eq!(
            state.response_healing_counters(),
            HealingCounters {
                attempted: 3,
                healed: 2,
                unrepairable: 1
            }
        );
        state.swap_config(&c).unwrap();
        assert!(!state.response_healing_enabled());
    }

    #[tokio::test]
    async fn trace_context_reload_and_counters() {
        let mut c = cfg();
        c.storage.sqlite_path = String::new();
        c.router.storage.sqlite_path = String::new();
        c.server.auto_discover_proxies = false;
        c.server.auto_discover_local = false;
        let state = AppState::build(&c, Some(RuntimeProfile::Vps))
            .await
            .unwrap();
        assert!(state.trace_context_enabled(), "on by default");
        assert_eq!(state.trace_context_counters(), TraceCounters::default());
        state.record_trace_context(true);
        state.record_trace_context(false);
        state.record_trace_context(true);
        // Hot reload toggles propagation live; the
        // cumulative counters are traffic facts and survive.
        let mut c2 = c.clone();
        c2.trace_context.enabled = false;
        c2.router.trace_context.enabled = false;
        state.swap_config(&c2).unwrap();
        assert!(!state.trace_context_enabled());
        assert_eq!(
            state.trace_context_counters(),
            TraceCounters {
                valid: 2,
                invalid: 1
            }
        );
        state.swap_config(&c).unwrap();
        assert!(state.trace_context_enabled(), "toggle back on live");
    }

    #[tokio::test]
    async fn request_tags_reload_and_counter() {
        let mut c = cfg();
        c.storage.sqlite_path = String::new();
        c.router.storage.sqlite_path = String::new();
        c.server.auto_discover_proxies = false;
        c.server.auto_discover_local = false;
        let state = AppState::build(&c, Some(RuntimeProfile::Vps))
            .await
            .unwrap();
        assert!(state.record_request_tags(), "on by default");
        assert_eq!(state.tagged_requests_total(), 0);
        state.record_tagged_request();
        state.record_tagged_request();
        // Hot reload toggles recording live; the
        // cumulative counter is a traffic fact and
        // survives.
        let mut c2 = c.clone();
        c2.usage.record_request_tags = false;
        c2.router.usage.record_request_tags = false;
        state.swap_config(&c2).unwrap();
        assert!(!state.record_request_tags());
        assert_eq!(state.tagged_requests_total(), 2);
        state.swap_config(&c).unwrap();
        assert!(state.record_request_tags(), "toggle back on live");
    }

    #[tokio::test]
    async fn swap_config_preserves_runtime_and_discovered_providers() {
        let mut c = cfg();
        c.storage.sqlite_path = String::new();
        c.server.auto_discover_proxies = false;
        c.server.auto_discover_local = false;
        let state = AppState::build(&c, Some(RuntimeProfile::Vps))
            .await
            .unwrap();

        // A sqlite-restored runtime provider and a discovered
        // local node, registered exactly as startup restore and
        // discovery register them.
        let runtime_cfg = provider_from_runtime(&vibe_router_storage::RuntimeProvider {
            id: "stored".into(),
            display_name: None,
            base_url: "https://93.184.216.40/v1/chat/completions".into(),
            format: None,
            auth_scheme: None,
            auth_secret: Some("operator-key".into()),
            api_keys: Vec::new(),
            key_strategy: None,
            headers: Vec::new(),
            models: vec![vibe_router_storage::RuntimeModel {
                id: "m1".into(),
                name: None,
                context: None,
                max_output: None,
                effort_levels: None,
                supports_tools: None,
                supports_vision: None,
                free: Some(true),
                price_micros: None,
                tier: None,
                quality_score: None,
                quality_source: None,
                capabilities: Vec::new(),
            }],
            passthrough: false,
            billing: None,
            data_policy: None,
            enabled: Some(true),
            last_health_check: None,
        });
        state
            .registry
            .set_runtime_provider(vibe_router_providers::build_provider(&runtime_cfg));
        let mut discovered_cfg = runtime_cfg.clone();
        discovered_cfg.id = "vibe-local".into();
        discovered_cfg.base_url = "http://127.0.0.1:11434/v1/chat/completions".into();
        let mut discovered = vibe_router_providers::build_provider(&discovered_cfg);
        discovered.discovery_claim_base = Some(discovered_cfg.base_url.clone());
        state.registry.set_runtime_provider(discovered);
        // The catalog's daily-free chain over both runtime layers.
        state.registry.set_runtime_combo(vibe_router_core::Combo {
            name: "daily-free".into(),
            description: Some("Auto-generated from the remote catalog".into()),
            models: vec!["stored/m1".into(), "vibe-local/m1".into()],
            strategy: Default::default(),
        });
        assert!(state.registry.resolve("daily-free").is_ok());

        // Hot-reload a config whose file half is unrelated.
        let mut c2 = c.clone();
        c2.providers = Vec::new();
        c2.router.providers = Vec::new();
        state.swap_config(&c2).unwrap();

        assert!(
            state.registry.provider("stored").is_some(),
            "sqlite runtime provider survives the swap"
        );
        assert!(
            state.registry.provider("vibe-local").is_some(),
            "discovered node survives the swap"
        );
        let chain = state
            .registry
            .combo("daily-free")
            .expect("daily-free survives the swap");
        assert_eq!(
            chain.models,
            vec!["stored/m1".to_string(), "vibe-local/m1".to_string()],
            "daily-free membership is not recomputed without runtime providers"
        );
        assert!(state.registry.resolve("daily-free").is_ok());
        assert!(state.registry.resolve("stored/m1").is_ok());
        assert!(state.registry.resolve("vibe-local/m1").is_ok());
    }

    #[test]
    fn concurrency_gate_rejects_when_saturated_and_releases_on_drop() {
        let gate = ConcurrencyGate::new(2);
        let _a = gate.try_acquire().expect("first slot");
        let b = gate.try_acquire().expect("second slot");
        let err = gate.try_acquire().expect_err("saturated gate rejects");
        assert_eq!(err, RouterError::Overloaded { limit: 2 });
        assert_eq!(err.status(), 503);
        assert_eq!(err.retry_after_secs(), Some(1));
        assert_eq!(gate.snapshot(), (2, 2, 1));
        drop(b);
        let _c = gate.try_acquire().expect("released slot is reusable");
        assert_eq!(gate.snapshot(), (2, 2, 1));
    }

    #[test]
    fn concurrency_gate_shrink_never_revokes_and_converges() {
        let gate = ConcurrencyGate::new(3);
        let a = gate.try_acquire().unwrap();
        let b = gate.try_acquire().unwrap();
        let c = gate.try_acquire().unwrap();
        // Shrink below the held count: held permits keep
        // serving; no new request is admitted until in-flight
        // drains below the new limit.
        gate.resize(1);
        assert_eq!(gate.snapshot(), (1, 3, 0));
        assert!(gate.try_acquire().is_err());
        drop(a); // drains toward the cap, does not free a slot
        assert!(gate.try_acquire().is_err(), "2 held > limit 1");
        drop(b); // drains to the cap
        assert!(gate.try_acquire().is_err(), "1 held == limit 1");
        drop(c); // drains below the cap
        let _d = gate.try_acquire().expect("converged to limit 1");
        assert!(gate.try_acquire().is_err());
        assert_eq!(gate.snapshot().0, 1);
    }

    #[test]
    fn concurrency_gate_grow_waits_for_drain_before_admitting() {
        let gate = ConcurrencyGate::new(3);
        let a = gate.try_acquire().unwrap();
        let b = gate.try_acquire().unwrap();
        let c = gate.try_acquire().unwrap();
        gate.resize(1); // 3 held against a cap of 1
                        // Growing back to 2 must not admit a 4th request while
                        // 3 are in flight.
        gate.resize(2);
        assert!(gate.try_acquire().is_err(), "3 held > limit 2");
        drop(a); // still at the grown cap
        assert!(gate.try_acquire().is_err(), "2 held == limit 2");
        drop(b); // below the cap: one slot free
        let _d = gate.try_acquire().expect("drained below limit 2");
        assert!(gate.try_acquire().is_err());
        drop(c);
        // Growing past the held count adds real permits.
        gate.resize(4);
        let _e = gate.try_acquire().unwrap();
        let _f = gate.try_acquire().unwrap();
        let _g = gate.try_acquire().unwrap();
        assert!(gate.try_acquire().is_err(), "limit 4 saturated");
        assert_eq!(gate.snapshot().0, 4);
    }

    #[test]
    fn declared_body_weight_caps_rounds_and_defaults() {
        // No usable Content-Length (chunked / unparsable):
        // charged the full 32 MiB body limit = 512 units
        // (wave 160 batch B).
        assert_eq!(declared_body_weight_units(None), 512);
        assert_eq!(declared_body_weight_units(Some("chunked")), 512);
        assert_eq!(declared_body_weight_units(Some("-5")), 512);
        // Floor of one unit; exact units do not round up, one
        // byte over does.
        assert_eq!(declared_body_weight_units(Some("0")), 1);
        assert_eq!(declared_body_weight_units(Some("1")), 1);
        assert_eq!(declared_body_weight_units(Some("65536")), 1);
        assert_eq!(declared_body_weight_units(Some("65537")), 2);
        assert_eq!(declared_body_weight_units(Some(" 1048576 ")), 16);
        // Capped at the 32 MiB body limit (512 units), however
        // large the declared length: a lone max-size request
        // is never charged more than the limit it must fit.
        assert_eq!(declared_body_weight_units(Some("33554432")), 512);
        assert_eq!(declared_body_weight_units(Some("1073741824")), 512);
        assert_eq!(
            declared_body_weight_units(Some("18446744073709551615")),
            512
        );
    }

    #[test]
    fn chunked_unknown_body_charged_at_body_limit_wave160() {
        // Wave 160 batch B: a chunked body was charged an
        // assumed 4 MiB, so 16 concurrent chunked requests
        // on the VPS byte budget (64 MiB) could each hold
        // the full 32 MiB body limit — 512 MiB held against
        // a 64 MiB budget, 8x the stated bound. No usable
        // Content-Length means the body may be max-size;
        // charge it so (the lone-request rule still admits
        // one against any budget).
        assert_eq!(declared_body_weight_units(None), 512);
        assert_eq!(declared_body_weight_units(Some("chunked")), 512);
        let gate = ConcurrencyGate::with_byte_limit(32, Some(1024));
        let weight = declared_body_weight_units(None);
        let _a = gate.try_acquire_weighted(weight).expect("first chunked");
        let _b = gate.try_acquire_weighted(weight).expect("second chunked");
        assert!(
            gate.try_acquire_weighted(weight).is_err(),
            "third max-size chunked body exceeds the 64 MiB budget"
        );
    }

    #[test]
    fn chunked_charge_settles_to_actual_body_wave161() {
        // Wave 161 batch B (wave-160 residual): the full
        // unknown-length charge held for the whole
        // request, so two small chunked bodies exhausted
        // the VPS byte budget and a third small chunked
        // request answered 503 beside an idle budget for
        // its entire upstream wait. Collection still runs
        // under the full charge; once collected, the
        // charge settles to the actual length — exactly
        // what the same body would have been charged had
        // it declared its length.
        let gate = ConcurrencyGate::with_byte_limit(32, Some(1024));
        let weight = declared_body_weight_units(None);
        let a = gate.try_acquire_weighted(weight).expect("first chunked");
        let b = gate.try_acquire_weighted(weight).expect("second chunked");
        assert!(
            gate.try_acquire_weighted(weight).is_err(),
            "third chunked collection exceeds the budget while both collect"
        );
        // Both bodies turn out small (1 KiB): settle
        // refunds each charge to one unit.
        a.settle_actual_body(1024);
        b.settle_actual_body(1024);
        assert_eq!(gate.byte_snapshot(), Some((1024, 2)));
        let c = gate
            .try_acquire_weighted(weight)
            .expect("third chunked admitted once the small bodies settled");
        // Settling never raises a charge, and a settle
        // after release never refunds another permit.
        c.settle_actual_body(64 * 1024 * 1024);
        assert_eq!(gate.byte_snapshot(), Some((1024, 514)));
        let handle = c.settle_handle();
        drop(c);
        handle.settle_actual_body(1);
        assert_eq!(gate.byte_snapshot(), Some((1024, 2)));
        // A declared-length charge settles to itself.
        let d = gate
            .try_acquire_weighted(declared_body_weight_units(Some("1048576")))
            .expect("declared 1 MiB");
        d.settle_actual_body(1024 * 1024);
        assert_eq!(gate.byte_snapshot(), Some((1024, 18)));
    }

    #[tokio::test]
    async fn payload_flight_stale_age_capped_wave160() {
        // Wave 160 batch B: the landed payload answered
        // stale past the wait bound whatever its age, so
        // a wedged/panicking compute served an assignment
        // from arbitrarily long ago (dead providers,
        // revoked keys, swapped config) forever instead
        // of degrading to the cold retryable verdict.
        let flight = Arc::new(
            PayloadFlight::<Arc<serde_json::Value>>::with_ttl_wait_bound_cap(
                Duration::ZERO,
                Duration::from_millis(50),
                Duration::from_secs(60),
            ),
        );
        let first = flight
            .get_or_compute(|| async { Arc::new(serde_json::json!({ "n": 1 })) })
            .await;
        assert_eq!(first["n"], 1);
        // Age the landed payload past the stale cap.
        flight.shared.inner.lock().last.as_mut().expect("landed").0 =
            Instant::now() - Duration::from_secs(121);
        let released = Arc::new(AtomicBool::new(false));
        let poller = {
            let flight = flight.clone();
            let released = released.clone();
            tokio::spawn(async move {
                flight
                    .get_or_compute(move || {
                        let released = released.clone();
                        async move {
                            while !released.load(Ordering::Relaxed) {
                                tokio::time::sleep(Duration::from_millis(5)).await;
                            }
                            Arc::new(serde_json::json!({ "n": 2 }))
                        }
                    })
                    .await
            })
        };
        // The ancient payload must not answer at the wait
        // bound; the poll stays cold behind the flight
        // (the caller's cold bound answers retryable).
        let early = tokio::time::timeout(Duration::from_millis(400), async {
            loop {
                if poller.is_finished() {
                    break poller.await.expect("poll task");
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        released.store(true, Ordering::Relaxed);
        assert!(
            early.is_err(),
            "stale payload past the age cap answered instead of cold-waiting: {:?}",
            early.map(|p| p["n"].clone())
        );
    }

    #[tokio::test]
    async fn flight_cache_stale_age_capped_and_not_restamped_wave160() {
        // Wave 160 batch B: a failed refresh re-stamped
        // the stale snapshot, resetting its age every
        // TTL, so aggregates/proven evidence from
        // arbitrarily long ago served as current while
        // storage stayed wedged. The stamp is the landed
        // time and never moves on error; past the age
        // cap the snapshot stops answering and the
        // storage verdict surfaces honestly.
        let cache = Arc::new(FlightCache::<u64, ()>::new());
        let ancient = Instant::now() - Duration::from_secs(7200);
        cache.shared.inner.lock().snapshot = Some((ancient, (), 7, false));
        let err = cache
            .get_or_fetch(
                (),
                Duration::from_secs(10),
                Duration::from_secs(2),
                "timed out".to_string(),
                true,
                || async { Err(StorageReadError::Failed("store down".to_string())) },
            )
            .await
            .expect_err("ancient snapshot must not answer stale");
        assert!(matches!(err, StorageReadError::Failed(_)), "{err:?}");

        // Inside the cap stale still stands on error, and
        // its landed stamp does not move.
        let cache = Arc::new(FlightCache::<u64, ()>::new());
        let landed = Instant::now() - Duration::from_secs(60);
        cache.shared.inner.lock().snapshot = Some((landed, (), 7, false));
        let value = cache
            .get_or_fetch(
                (),
                Duration::from_millis(10),
                Duration::from_secs(2),
                "timed out".to_string(),
                false,
                || async { Err(StorageReadError::Failed("store down".to_string())) },
            )
            .await
            .expect("stale inside the cap stands");
        assert_eq!(value, 7);
        // The supervisor lands the error verdict async.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let stamp = cache
            .shared
            .inner
            .lock()
            .snapshot
            .as_ref()
            .expect("snapshot stands")
            .0;
        assert_eq!(stamp, landed, "error must not re-stamp the snapshot age");
    }

    #[tokio::test]
    async fn auth_digest_outside_pair_lock_wave160() {
        // Wave 160 batch B: identify digested the
        // presented key under the auth-pair lock (twice
        // on the read-only surface: inference + admin),
        // so one herd member presenting a header-sized
        // key serialized every other auth check and the
        // reload swap behind its hashing. The digest is
        // computed before the lock; the lock only
        // compares fixed-width digests.
        let mut c = cfg();
        c.storage.sqlite_path = String::new();
        c.server.auto_discover_proxies = false;
        c.server.auto_discover_local = false;
        c.server.api_keys = vec!["sk-infer".to_string()];
        c.server.admin_keys = vec!["sk-admin".to_string()];
        let state = Arc::new(
            AppState::build(&c, Some(RuntimeProfile::Vps))
                .await
                .unwrap(),
        );
        assert!(state.verify_readonly_auth(Some("sk-admin")));
        assert!(state.verify_readonly_auth(Some("sk-infer")));
        assert!(!state.verify_readonly_auth(Some("sk-nope")));
        let presented = "x".repeat(32 * 1024 * 1024);
        let verifier = {
            let state = state.clone();
            std::thread::spawn(move || state.verify_readonly_auth(Some(&presented)))
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        let started = Instant::now();
        let _ = state.auth_flags();
        let waited = started.elapsed();
        assert!(!verifier.join().expect("verifier thread"));
        assert!(
            waited < Duration::from_millis(100),
            "auth_flags queued {waited:?} behind presented-key hashing under the pair lock"
        );
    }

    #[tokio::test]
    async fn swap_config_serialized_wait_bounded_wave160() {
        // Wave 160 batch B: the hot-reload swap waited
        // on `admin_mutations` unbounded, so one wedged
        // admin holder parked the watcher forever (no
        // later reload, no secret-mode poll). The wait
        // is bounded; past it the swap answers an error
        // and the watcher retries next tick.
        let mut c = cfg();
        c.storage.sqlite_path = String::new();
        c.server.auto_discover_proxies = false;
        c.server.auto_discover_local = false;
        c.server.allow_local_upstreams = true;
        let mut state = AppState::build(&c, Some(RuntimeProfile::Vps))
            .await
            .unwrap();
        state.admin_store_timeout = Duration::from_millis(20);
        let state = Arc::new(state);
        let mut tightened = c.clone();
        tightened.server.allow_local_upstreams = false;
        let mutation = state.admin_mutations.lock().await;
        let swap = {
            let state = state.clone();
            let tightened = tightened.clone();
            tokio::spawn(async move { state.swap_config_serialized(&tightened).await })
        };
        let verdict = tokio::time::timeout(Duration::from_secs(2), swap)
            .await
            .expect("swap wait must be bounded, not parked on a wedged holder")
            .expect("swap task");
        assert!(
            verdict.is_err(),
            "bounded swap wait answers an error for the watcher to retry"
        );
        assert!(
            state.allow_local_upstreams(),
            "no partial swap on the bounded-out wait"
        );
        drop(mutation);
        state
            .swap_config_serialized(&tightened)
            .await
            .expect("swap applies once the holder releases");
        assert!(!state.allow_local_upstreams());
    }

    // The roles guard is held across awaits on purpose: it is
    // the wedge the swap segment must park on off-worker.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "current_thread")]
    async fn swap_sync_segment_off_worker_wave161() {
        // Wave 161 batch B (wave-160 residual): the swap's
        // synchronous segment ran on the watcher's tokio
        // worker, so a swap parked on a contended lock (or
        // a catalog-sized registry reload / cache purge)
        // stalled every task on that worker. Hold the roles
        // lock the swap segment takes: the swap must park
        // on its own thread while this worker keeps
        // running other tasks, then land once released.
        let mut c = cfg();
        c.storage.sqlite_path = String::new();
        c.server.auto_discover_proxies = false;
        c.server.auto_discover_local = false;
        c.server.allow_local_upstreams = true;
        let state = Arc::new(
            AppState::build(&c, Some(RuntimeProfile::Vps))
                .await
                .unwrap(),
        );
        let mut tightened = c.clone();
        tightened.server.allow_local_upstreams = false;
        let roles_guard = state.roles.write();
        let swap = {
            let state = state.clone();
            tokio::spawn(async move { state.swap_config_serialized(&tightened).await })
        };
        // Give the swap task its chance to reach the
        // contended lock, then prove the worker still
        // runs: pre-fix the swap blocked this only worker
        // and neither the yield nor the timeout could fire.
        tokio::task::yield_now().await;
        let ticked = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::task::yield_now().await;
            42
        })
        .await
        .expect("worker must keep running while the swap segment parks");
        assert_eq!(ticked, 42);
        assert!(!swap.is_finished(), "swap still parked on the roles lock");
        drop(roles_guard);
        swap.await
            .expect("swap task ok")
            .expect("swap applies once the lock releases");
        assert!(!state.allow_local_upstreams());
    }

    // The roles guard is held across awaits on purpose: it is
    // the wedge the swap segment parks on.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn swap_segment_wedge_bounded_wave164() {
        // Wave 164 batch B (wave-161 residual): the swap
        // segment moved off the worker, but the watcher
        // still awaited it unbounded, so a segment wedged
        // on a contended lock parked the watcher forever
        // (no later reload, no secret-mode poll) exactly
        // as the unbounded guard wait did before wave
        // 160. The segment await shares the guard-wait
        // bound; past it the swap answers deferred and
        // the watcher retries next tick (the retry queues
        // on the mutation guard the wedged thread still
        // holds, bounded the same way, and lands the
        // same config once the wedge clears).
        let mut c = cfg();
        c.storage.sqlite_path = String::new();
        c.server.auto_discover_proxies = false;
        c.server.auto_discover_local = false;
        c.server.allow_local_upstreams = true;
        let mut state = AppState::build(&c, Some(RuntimeProfile::Vps))
            .await
            .unwrap();
        state.swap_segment_timeout = Duration::from_millis(120);
        let state = Arc::new(state);
        let mut tightened = c.clone();
        tightened.server.allow_local_upstreams = false;
        let roles_guard = state.roles.write();
        let verdict = tokio::time::timeout(
            Duration::from_secs(2),
            state.swap_config_serialized(&tightened),
        )
        .await
        .expect("swap segment await must be bounded, not parked on a wedged lock");
        assert!(
            verdict.is_err(),
            "wedged swap segment answers deferred for the watcher to retry"
        );
        drop(roles_guard);
        // The abandoned segment lands the swap once the
        // lock releases; a retry then applies cleanly.
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if state.swap_config_serialized(&tightened).await.is_ok() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("swap lands once the wedge clears");
        assert!(!state.allow_local_upstreams());
    }

    #[test]
    fn byte_gate_bounds_many_large_bodies_below_count_cap() {
        // VPS shape: count 32, byte budget 64 MiB = 1024
        // units. The count gate alone admitted 32 x 32 MiB;
        // the byte gate admits exactly two max-size bodies.
        let gate = ConcurrencyGate::with_byte_limit(32, Some(1024));
        let max = declared_body_weight_units(Some("33554432"));
        let a = gate.try_acquire_weighted(max).expect("first max body");
        let _b = gate.try_acquire_weighted(max).expect("second max body");
        assert_eq!(gate.byte_snapshot(), Some((1024, 1024)));
        assert!(
            gate.try_acquire_weighted(max).is_err(),
            "third max body exceeds the byte budget at count 2 of 32"
        );
        assert!(
            gate.try_acquire_weighted(1).is_err(),
            "budget fully held: even a small body waits for drain"
        );
        assert_eq!(gate.snapshot(), (32, 2, 2), "byte rejections counted");
        // Release frees exactly the held charge.
        drop(a);
        assert_eq!(gate.byte_snapshot(), Some((1024, 512)));
        let _c = gate
            .try_acquire_weighted(max)
            .expect("released charge is reusable");
    }

    #[test]
    fn byte_gate_leaves_small_requests_count_bound() {
        // VPS shape again: 32 one-unit requests fill the count
        // cap while using 32 of 1024 byte units — identical
        // admission to the count-only gate.
        let gate = ConcurrencyGate::with_byte_limit(32, Some(1024));
        let mut held = Vec::new();
        for _ in 0..32 {
            held.push(gate.try_acquire_weighted(1).expect("small request"));
        }
        assert_eq!(gate.byte_snapshot(), Some((1024, 32)));
        assert!(gate.try_acquire_weighted(1).is_err(), "count cap binds");
        drop(held.pop());
        let _again = gate.try_acquire_weighted(1).expect("count slot freed");
    }

    #[test]
    fn lone_oversize_request_admitted_to_empty_byte_gate() {
        // Budget 1 MiB (16 units), charge a max-size body
        // (512 units): admitted when the gate is empty, so a
        // single large request can never starve — including
        // under an explicit budget below the body limit.
        let gate = ConcurrencyGate::with_byte_limit(32, Some(16));
        let lone = gate
            .try_acquire_weighted(512)
            .expect("lone max-size request admitted");
        assert_eq!(gate.byte_snapshot(), Some((16, 512)));
        assert!(
            gate.try_acquire_weighted(1).is_err(),
            "nothing else joins an over-budget lone request"
        );
        drop(lone);
        let _again = gate
            .try_acquire_weighted(512)
            .expect("empty gate admits the next lone request");
    }

    #[test]
    fn byte_gate_resize_shrink_converges_and_grow_waits_for_drain() {
        let gate = ConcurrencyGate::with_byte_limit(32, Some(1024));
        let a = gate.try_acquire_weighted(512).unwrap();
        let b = gate.try_acquire_weighted(512).unwrap();
        // Shrink below the held charge: held permits keep
        // serving; nothing new until held drains under 512.
        gate.resize_byte_limit(512);
        assert!(gate.try_acquire_weighted(1).is_err());
        drop(a);
        assert!(
            gate.try_acquire_weighted(1).is_err(),
            "512 held == budget 512"
        );
        // Growing back to 768 admits only what fits beside
        // the still-held 512, not a fresh 768.
        gate.resize_byte_limit(768);
        let c = gate.try_acquire_weighted(256).expect("512 + 256 fits");
        assert!(gate.try_acquire_weighted(1).is_err(), "768 held == budget");
        drop(b);
        drop(c);
        let _d = gate.try_acquire_weighted(768).expect("drained gate");
    }

    #[test]
    fn byte_charge_released_on_unwind() {
        // The error/panic path: a permit dropped by unwinding
        // (handler panic, cancelled future) releases its byte
        // charge exactly like a normal return.
        let gate = ConcurrencyGate::with_byte_limit(32, Some(16));
        let gate2 = gate.clone();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _permit = gate2.try_acquire_weighted(512).unwrap();
            panic!("simulated handler panic");
        }));
        assert!(result.is_err());
        assert_eq!(gate.snapshot(), (32, 0, 0));
        assert_eq!(gate.byte_snapshot(), Some((16, 0)));
        let _next = gate
            .try_acquire_weighted(512)
            .expect("charge released by unwind");
    }

    #[tokio::test]
    async fn max_concurrent_body_mb_explicit_wins_absent_defers_and_reloads() {
        // Absent on the VPS profile defers to its default
        // (64 MiB = 1024 units of 64 KiB).
        let mut c = cfg();
        c.storage.sqlite_path = String::new();
        c.server.auto_discover_proxies = false;
        c.server.auto_discover_local = false;
        let state = AppState::build(&c, Some(RuntimeProfile::Vps))
            .await
            .unwrap();
        assert_eq!(state.concurrency.byte_snapshot(), Some((1024, 0)));
        assert_eq!(
            state.connections.byte_snapshot(),
            None,
            "connections stay count-only"
        );

        // Reload with an explicit budget resizes in place;
        // reload back to absent restores the profile default.
        let mut c2 = c.clone();
        c2.server.max_concurrent_body_mb = Some(1);
        c2.router.server.max_concurrent_body_mb = Some(1);
        state.swap_config(&c2).unwrap();
        assert_eq!(state.concurrency.byte_snapshot(), Some((16, 0)));
        state.swap_config(&c).unwrap();
        assert_eq!(state.concurrency.byte_snapshot(), Some((1024, 0)));

        // Explicit at build wins over the profile default
        // (Workstation would otherwise allow 512 MiB).
        let state = AppState::build(&c2, Some(RuntimeProfile::Workstation))
            .await
            .unwrap();
        assert_eq!(state.concurrency.byte_snapshot(), Some((16, 0)));
    }

    #[tokio::test]
    async fn max_concurrent_requests_explicit_wins_absent_defers_and_reloads() {
        // Absent on the VPS profile defers to its default (32).
        let mut c = cfg();
        c.storage.sqlite_path = String::new();
        c.server.auto_discover_proxies = false;
        c.server.auto_discover_local = false;
        let state = AppState::build(&c, Some(RuntimeProfile::Vps))
            .await
            .unwrap();
        assert_eq!(state.concurrency.snapshot().0, 32);

        // Reload with an explicit cap resizes in place; reload
        // back to absent restores the profile default.
        let mut c2 = c.clone();
        c2.server.max_concurrent_requests = Some(1);
        c2.router.server.max_concurrent_requests = Some(1);
        state.swap_config(&c2).unwrap();
        assert_eq!(state.concurrency.snapshot().0, 1);
        state.swap_config(&c).unwrap();
        assert_eq!(state.concurrency.snapshot().0, 32);

        // Explicit at build wins over the profile default.
        let state = AppState::build(&c2, Some(RuntimeProfile::Workstation))
            .await
            .unwrap();
        assert_eq!(state.concurrency.snapshot().0, 1);
    }

    #[tokio::test]
    async fn max_connections_explicit_wins_absent_defers_and_reloads() {
        // Absent on the VPS profile defers to its default (128,
        // 4x its request cap: dashboard/pooled-idle headroom).
        let mut c = cfg();
        c.storage.sqlite_path = String::new();
        c.server.auto_discover_proxies = false;
        c.server.auto_discover_local = false;
        let state = AppState::build(&c, Some(RuntimeProfile::Vps))
            .await
            .unwrap();
        assert_eq!(state.connections.snapshot().0, 128);

        // Reload with an explicit cap resizes in place; reload
        // back to absent restores the profile default.
        let mut c2 = c.clone();
        c2.server.max_connections = Some(3);
        c2.router.server.max_connections = Some(3);
        state.swap_config(&c2).unwrap();
        assert_eq!(state.connections.snapshot().0, 3);
        state.swap_config(&c).unwrap();
        assert_eq!(state.connections.snapshot().0, 128);

        // Explicit at build wins over the profile default
        // (Workstation would otherwise allow 512).
        let state = AppState::build(&c2, Some(RuntimeProfile::Workstation))
            .await
            .unwrap();
        assert_eq!(state.connections.snapshot().0, 3);
    }

    #[test]
    fn open_mode_accepts_anything() {
        let auth = Auth::from_config(&cfg()).unwrap();
        assert!(!auth.enabled());
        assert!(auth.verify(None));
        assert!(auth.verify(Some("garbage")));
    }

    #[test]
    fn configured_key_is_required() {
        let mut c = cfg();
        c.server.api_keys = vec!["sk-good".into()];
        let auth = Auth::from_config(&c).unwrap();
        assert!(auth.enabled());
        assert!(!auth.verify(None));
        assert!(!auth.verify(Some("sk-bad")));
        assert!(auth.verify(Some("sk-good")));
    }

    #[test]
    fn env_named_but_unset_is_a_startup_error() {
        std::env::remove_var("VIBE_ROUTER_TEST_NO_SUCH_KEY");
        let mut c = cfg();
        c.server.api_key_env = vec!["VIBE_ROUTER_TEST_NO_SUCH_KEY".into()];
        let err = Auth::from_config(&c).unwrap_err();
        assert!(err.contains("VIBE_ROUTER_TEST_NO_SUCH_KEY"), "{err}");
    }

    #[test]
    fn unpresentable_server_keys_fail_the_build() {
        // Wave 77 batch C: literal and env-resolved keys that
        // can never be presented in a header fail naming the
        // field/variable, never the value.
        let mut c = cfg();
        c.server.api_keys = vec!["sk-é".into()];
        let err = Auth::from_config(&c).unwrap_err();
        assert!(err.contains("server.api_keys"), "{err}");
        assert!(!err.contains("sk-"), "value must not echo: {err}");

        std::env::set_var("VIBE_ROUTER_TEST_UNPRESENTABLE_KEY", "sk two");
        let mut c = cfg();
        c.server.admin_key_env = vec!["VIBE_ROUTER_TEST_UNPRESENTABLE_KEY".into()];
        let err = Auth::from_admin_config(&c).unwrap_err();
        std::env::remove_var("VIBE_ROUTER_TEST_UNPRESENTABLE_KEY");
        assert!(err.contains("server.admin_key_env"), "{err}");
        assert!(err.contains("VIBE_ROUTER_TEST_UNPRESENTABLE_KEY"), "{err}");
        assert!(!err.contains("sk two"), "value must not echo: {err}");
    }

    #[test]
    fn empty_configured_keys_fall_through_to_open() {
        let mut c = cfg();
        c.server.api_keys = vec!["".into(), "   ".into()];
        let auth = Auth::from_config(&c).unwrap();
        assert!(!auth.enabled());
    }

    #[test]
    fn admin_keys_are_separate_from_inference_keys() {
        let mut c = cfg();
        c.server.api_keys = vec!["sk-infer".into()];
        c.server.admin_keys = vec!["sk-admin".into()];
        let admin = Auth::from_admin_config(&c).unwrap().expect("admin keys");
        assert!(admin.verify(Some("sk-admin")));
        assert!(!admin.verify(Some("sk-infer")));
        let infer = Auth::from_config(&c).unwrap();
        assert!(infer.verify(Some("sk-infer")));
        assert!(!infer.verify(Some("sk-admin")));
    }

    #[test]
    fn no_admin_keys_means_no_admin_auth() {
        let mut c = cfg();
        c.server.api_keys = vec!["sk-infer".into()];
        assert!(Auth::from_admin_config(&c).unwrap().is_none());
    }

    #[test]
    fn admin_key_env_named_but_unset_is_a_startup_error() {
        std::env::remove_var("VIBE_ROUTER_TEST_NO_SUCH_ADMIN_KEY");
        let mut c = cfg();
        c.server.admin_key_env = vec!["VIBE_ROUTER_TEST_NO_SUCH_ADMIN_KEY".into()];
        let err = Auth::from_admin_config(&c).unwrap_err();
        assert!(err.contains("VIBE_ROUTER_TEST_NO_SUCH_ADMIN_KEY"), "{err}");
    }

    #[test]
    fn invalid_env_names_fail_auth_build_not_panic_wave88() {
        // Wave 88 batch A: a code-built config naming `A=B`
        // reached `std::env::var` during the auth build with
        // a rejected name instead of failing startup naming
        // the field.
        for (field, admin) in [
            ("server.api_key_env", false),
            ("server.admin_key_env", true),
        ] {
            let mut c = cfg();
            if admin {
                c.server.admin_key_env = vec!["A=B".into()];
            } else {
                c.server.api_key_env = vec!["A=B".into()];
            }
            let err = if admin {
                Auth::from_admin_config(&c).unwrap_err()
            } else {
                Auth::from_config(&c).unwrap_err()
            };
            assert!(err.contains(field), "{err}");
            assert!(
                err.contains("not a valid environment variable name"),
                "{err}"
            );
            assert!(!err.contains("A=B"), "name echoed: {err}");
        }
    }

    #[test]
    fn implicit_env_token_is_not_accepted() {
        // A stray VIBE_ROUTER_TOKEN in the environment must NOT grant access
        // unless explicitly referenced via api_key_env.
        std::env::set_var("VIBE_ROUTER_TOKEN", "stray-token");
        let auth = Auth::from_config(&cfg()).unwrap();
        assert!(!auth.enabled());
        std::env::remove_var("VIBE_ROUTER_TOKEN");
    }

    #[test]
    fn runtime_model_metadata_survives_storage_conversions() {
        let rp = vibe_router_storage::RuntimeProvider {
            id: "custom".into(),
            display_name: None,
            base_url: "https://custom.example/v1".into(),
            format: Some("openai".into()),
            auth_scheme: Some("Bearer".into()),
            auth_secret: None,
            api_keys: vec![],
            key_strategy: None,
            headers: vec![],
            models: vec![vibe_router_storage::RuntimeModel {
                id: "m".into(),
                name: None,
                context: Some(64_000),
                max_output: Some(4_096),
                effort_levels: Some(vec!["low".into(), "high".into()]),
                supports_tools: Some(true),
                supports_vision: None,
                free: Some(true),
                price_micros: Some(vibe_router_storage::PriceMicros {
                    prompt: 0,
                    completion: 0,
                }),
                tier: Some("strong".into()),
                quality_score: Some(0.9),
                quality_source: Some("benchmark:test".into()),
                capabilities: vec!["embeddings".into()],
            }],
            passthrough: false,
            billing: None,
            data_policy: None,
            enabled: Some(false),
            last_health_check: Some(123),
        };
        let cfg = provider_from_runtime(&rp);
        let built = vibe_router_providers::build_provider(&cfg);
        assert_eq!(
            built.models[0].effort_levels,
            Some(vec!["low".to_string(), "high".to_string()])
        );
        assert_eq!(built.models[0].effective_supports_tools(), Some(true));
        assert_eq!(built.models[0].effective_free(), Some(true));
        let quality = built.models[0].quality.as_ref().expect("stated quality");
        assert_eq!(quality.tier, Some(vibe_router_core::QualityTier::Strong));
        assert_eq!(quality.score_milli, Some(900));
        assert_eq!(quality.source.as_deref(), Some("benchmark:test"));

        let back = runtime_from_provider_config(&cfg);
        assert_eq!(back.models[0].effort_levels, rp.models[0].effort_levels);
        assert_eq!(back.models[0].supports_tools, Some(true));
        assert_eq!(back.models[0].price_micros, rp.models[0].price_micros);
        assert_eq!(back.models[0].tier, rp.models[0].tier);
        assert_eq!(back.models[0].quality_score, rp.models[0].quality_score);
        assert_eq!(back.models[0].quality_source, rp.models[0].quality_source);
    }

    #[tokio::test]
    async fn build_restores_persisted_runtime_combos() {
        // Seed a combo through the unified store, then build state on the same
        // in-memory owner shape (a fresh path) and confirm restoration works
        // via a disk round-trip.
        let dir = std::env::temp_dir().join(format!("vr-state-restore-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.db");
        {
            use vibe_router_storage::ComboStore;
            let seed = SqliteStore::open_sync(&path).unwrap();
            seed.upsert_combo(&vibe_router_storage::RuntimeCombo {
                name: "restored".into(),
                description: None,
                models: vec!["a/x".into()],
                created_at: None,
                updated_at: None,
                ..Default::default()
            })
            .unwrap();
        }
        let mut c = cfg();
        c.storage.sqlite_path = path.to_string_lossy().into_owned();
        c.providers = vec![vibe_router_config::schema::ProviderConfig {
            id: "a".into(),
            display_name: None,
            base_url: "http://127.0.0.1:1/v1/chat/completions".into(),
            format: Default::default(),
            auth: Default::default(),
            api_keys: vec![],
            key_strategy: None,
            headers: vec![],
            models: vec![vibe_router_config::schema::ModelConfig {
                id: "x".into(),
                name: None,
                context: None,
                max_output: None,
                effort_levels: None,
                supports_tools: None,
                supports_vision: None,
                free: None,
                price_micros: None,
                tier: None,
                quality_score: None,
                quality_source: None,
                capabilities: Vec::new(),
            }],
            passthrough: false,
            billing: None,
            data_policy: None,
            allow_ollama_client_options: false,
        }];
        c.router.providers = c.providers.clone();
        let state = AppState::build(&c, None).await.unwrap();
        assert!(state.registry.combo("restored").is_some());
        use vibe_router_core::ModelRegistry;
        assert!(state.registry.resolve("restored").is_ok());
        std::fs::remove_dir_all(dir).ok();
    }

    // -- DailyBudget: single-flight, monotonic, backoff -------------

    use std::collections::VecDeque;
    use std::sync::atomic::AtomicUsize;

    use vibe_router_storage::{BackendError, BackendResult};

    /// Stub backend: queued spend results, call count, delay, a
    /// gateable usage recorder, and canned aggregates.
    struct StubBackend {
        queue: Mutex<VecDeque<Result<u64, ()>>>,
        calls: AtomicUsize,
        delay: Mutex<Duration>,
        entered: AtomicBool,
        /// Usage records that completed `record_usage`.
        recorded: Mutex<Vec<UsageRecord>>,
        /// While false, `record_usage` blocks (a wedged store).
        record_released: AtomicBool,
        record_entered: AtomicBool,
        aggregates: Mutex<HashMap<String, ModelUsageAggregate>>,
        /// While true, the aggregates/costs reads never
        /// resolve (a wedged store, wave 88 batch C).
        hang_aggregates: AtomicBool,
        hang_costs: AtomicBool,
        aggregates_calls: AtomicUsize,
        /// Evidence-pair controls (wave 93 batch B):
        /// proven keys + call count, per-side delay,
        /// release barriers (false parks the read), and
        /// failure switches.
        proven: Mutex<HashSet<String>>,
        proven_calls: AtomicUsize,
        aggregates_delay: Mutex<Duration>,
        proven_delay: Mutex<Duration>,
        aggregates_released: AtomicBool,
        proven_released: AtomicBool,
        fail_aggregates: AtomicBool,
        fail_proven: AtomicBool,
    }

    impl StubBackend {
        fn new(results: Vec<Result<u64, ()>>) -> Arc<Self> {
            Arc::new(Self {
                queue: Mutex::new(results.into()),
                calls: AtomicUsize::new(0),
                delay: Mutex::new(Duration::ZERO),
                entered: AtomicBool::new(false),
                recorded: Mutex::new(Vec::new()),
                record_released: AtomicBool::new(true),
                record_entered: AtomicBool::new(false),
                aggregates: Mutex::new(HashMap::new()),
                hang_aggregates: AtomicBool::new(false),
                hang_costs: AtomicBool::new(false),
                aggregates_calls: AtomicUsize::new(0),
                proven: Mutex::new(HashSet::new()),
                proven_calls: AtomicUsize::new(0),
                aggregates_delay: Mutex::new(Duration::ZERO),
                proven_delay: Mutex::new(Duration::ZERO),
                aggregates_released: AtomicBool::new(true),
                proven_released: AtomicBool::new(true),
                fail_aggregates: AtomicBool::new(false),
                fail_proven: AtomicBool::new(false),
            })
        }

        fn as_backend(self: &Arc<Self>) -> Arc<dyn StorageBackend> {
            self.clone()
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::Relaxed)
        }
    }

    #[async_trait::async_trait]
    impl StorageBackend for StubBackend {
        async fn get_spend_micros_since(&self, _since: i64) -> BackendResult<u64> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            self.entered.store(true, Ordering::Relaxed);
            let delay = *self.delay.lock();
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            match self.queue.lock().pop_front() {
                Some(Ok(spend)) => Ok(spend),
                Some(Err(())) => Err(BackendError::Unavailable("stub storage error".into())),
                None => Ok(0),
            }
        }

        async fn get_providers(&self) -> BackendResult<Vec<vibe_router_storage::Provider>> {
            unimplemented!()
        }
        async fn save_provider(
            &self,
            _provider: &vibe_router_storage::Provider,
        ) -> BackendResult<()> {
            unimplemented!()
        }
        async fn delete_provider(&self, _id: &str) -> BackendResult<()> {
            unimplemented!()
        }
        async fn get_combos(&self) -> BackendResult<Vec<vibe_router_storage::Combo>> {
            unimplemented!()
        }
        async fn save_combo(&self, _combo: &vibe_router_storage::Combo) -> BackendResult<()> {
            unimplemented!()
        }
        async fn delete_combo(&self, _id: &str) -> BackendResult<()> {
            unimplemented!()
        }
        async fn get_aliases(&self) -> BackendResult<HashMap<String, String>> {
            unimplemented!()
        }
        async fn save_alias(&self, _alias: &str, _target: &str) -> BackendResult<()> {
            unimplemented!()
        }
        async fn delete_alias(&self, _alias: &str) -> BackendResult<bool> {
            unimplemented!()
        }
        async fn get_proxies(&self) -> BackendResult<Vec<ProxyRecord>> {
            unimplemented!()
        }
        async fn save_proxy(&self, _proxy: &ProxyRecord) -> BackendResult<()> {
            unimplemented!()
        }
        async fn delete_proxy(&self, _id: &str) -> BackendResult<bool> {
            unimplemented!()
        }
        async fn record_usage(&self, stat: &UsageRecord) -> BackendResult<Option<u64>> {
            self.record_entered.store(true, Ordering::Relaxed);
            while !self.record_released.load(Ordering::Relaxed) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            self.recorded.lock().push(stat.clone());
            Ok(Some(0))
        }
        async fn get_usage_metrics(
            &self,
        ) -> BackendResult<vibe_router_storage::UsageMetricsSummary> {
            if self.hang_costs.load(Ordering::Relaxed) {
                std::future::pending::<()>().await
            }
            unimplemented!()
        }
        async fn get_model_usage_aggregates(
            &self,
            _window: Duration,
        ) -> BackendResult<HashMap<String, vibe_router_storage::ModelUsageAggregate>> {
            self.aggregates_calls.fetch_add(1, Ordering::Relaxed);
            if self.hang_aggregates.load(Ordering::Relaxed) {
                std::future::pending::<()>().await
            }
            while !self.aggregates_released.load(Ordering::Relaxed) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let delay = *self.aggregates_delay.lock();
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            if self.fail_aggregates.load(Ordering::Relaxed) {
                return Err(BackendError::Unavailable("stub aggregates down".into()));
            }
            Ok(self.aggregates.lock().clone())
        }
        async fn get_proven_model_keys(&self) -> BackendResult<HashSet<String>> {
            self.proven_calls.fetch_add(1, Ordering::Relaxed);
            while !self.proven_released.load(Ordering::Relaxed) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let delay = *self.proven_delay.lock();
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            if self.fail_proven.load(Ordering::Relaxed) {
                return Err(BackendError::Unavailable("stub proven down".into()));
            }
            Ok(self.proven.lock().clone())
        }
        async fn get_cost_breakdown(&self) -> BackendResult<vibe_router_storage::CostBreakdown> {
            if self.hang_costs.load(Ordering::Relaxed) {
                std::future::pending::<()>().await
            }
            unimplemented!()
        }
        async fn set_rate(&self, _model: &str, _rates: Rates) -> BackendResult<()> {
            unimplemented!()
        }
        async fn delete_rate(&self, _model: &str) -> BackendResult<bool> {
            unimplemented!()
        }
        async fn get_rates(&self) -> BackendResult<HashMap<String, Rates>> {
            unimplemented!()
        }
    }

    fn cached_spend(budget: &DailyBudget) -> Option<u64> {
        budget.shared.inner.lock().cached.map(|c| c.spend_micros)
    }

    #[test]
    fn budget_snapshot_null_unknown_remaining_and_reset_range() {
        // No cap: no snapshot at all (the status field is null,
        // not a zero cap).
        assert_eq!(DailyBudget::new(None).snapshot(), None);

        // Cap set, nothing cached: spend/remaining unknown, not
        // 0 / full-cap — the gate fails closed in this state.
        let budget = DailyBudget::new(Some(1_000));
        let snap = budget.snapshot().expect("cap set");
        assert_eq!(snap.cap_micros, 1_000);
        assert_eq!(snap.spent_today_micros, None);
        assert_eq!(snap.remaining_micros, None);
        assert_eq!(snap.spend_as_of_age_ms, None);
        assert!(
            snap.reset_in_ms > 0 && snap.reset_in_ms <= 86_400_000,
            "reset in (0, 24h]: {}",
            snap.reset_in_ms
        );

        // Same-day cache: spend, remaining (saturating at the
        // cap), and the cache age are reported.
        let today = utc_day_start(now_unix_secs());
        budget.shared.inner.lock().cached = Some(CachedSpend {
            day_start: today,
            refreshed_at: Instant::now(),
            spend_micros: 250,
        });
        let snap = budget.snapshot().unwrap();
        assert_eq!(snap.spent_today_micros, Some(250));
        assert_eq!(snap.remaining_micros, Some(750));
        assert!(snap.spend_as_of_age_ms.is_some());
        budget
            .shared
            .inner
            .lock()
            .cached
            .as_mut()
            .unwrap()
            .spend_micros = 1_500;
        assert_eq!(
            budget.snapshot().unwrap().remaining_micros,
            Some(0),
            "overspend saturates remaining at zero"
        );

        // Yesterday's total and a pending forced refresh both
        // read unknown again.
        budget
            .shared
            .inner
            .lock()
            .cached
            .as_mut()
            .unwrap()
            .day_start = today - 86_400;
        assert_eq!(budget.snapshot().unwrap().spent_today_micros, None);
        budget
            .shared
            .inner
            .lock()
            .cached
            .as_mut()
            .unwrap()
            .day_start = today;
        budget.shared.inner.lock().force_refresh = true;
        assert_eq!(
            budget.snapshot().unwrap().spent_today_micros,
            None,
            "pre-enable total cannot answer for today"
        );

        // Reset range pinned at the day boundary: 1ms before UTC
        // midnight resets in 1ms; exactly at midnight a full day
        // remains (the new day has just started).
        let budget = DailyBudget::new(Some(10));
        let midnight_ms = (today as u64) * 1000;
        assert_eq!(
            budget
                .snapshot_at(midnight_ms - 1, Instant::now())
                .unwrap()
                .reset_in_ms,
            1
        );
        assert_eq!(
            budget
                .snapshot_at(midnight_ms, Instant::now())
                .unwrap()
                .reset_in_ms,
            86_400_000
        );

        // Wave 55 audit A3: the snapshot carries the spend's
        // own day. A snapshot taken 1ms before midnight
        // reports that day (so an alert evaluated after
        // midnight still scopes to it); at midnight the
        // cached total is yesterday's, reads unknown, and
        // the snapshot day is the new day.
        let budget = DailyBudget::new(Some(1_000));
        budget.shared.inner.lock().cached = Some(CachedSpend {
            day_start: today - 86_400,
            refreshed_at: Instant::now(),
            spend_micros: 900,
        });
        let snap = budget.snapshot_at(midnight_ms - 1, Instant::now()).unwrap();
        assert_eq!(snap.spent_today_micros, Some(900));
        assert_eq!(snap.day_start, today - 86_400);
        let snap = budget.snapshot_at(midnight_ms, Instant::now()).unwrap();
        assert_eq!(snap.spent_today_micros, None);
        assert_eq!(snap.day_start, today);
    }

    #[tokio::test]
    async fn budget_refresh_is_single_flight_and_followers_wait_for_the_flight() {
        let stub = StubBackend::new(vec![Ok(50)]);
        *stub.delay.lock() = Duration::from_millis(500);
        let backend = stub.as_backend();
        let budget = Arc::new(DailyBudget::new(Some(100)));

        let leader = {
            let budget = budget.clone();
            let backend = backend.clone();
            tokio::spawn(async move { budget.refresh(&backend).await })
        };
        // Wait until the leader is inside the storage query.
        for _ in 0..200 {
            if stub.entered.load(Ordering::Relaxed) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(stub.entered.load(Ordering::Relaxed), "leader entered query");

        // No same-day total exists yet: a follower must await the
        // flight, not route paid traffic on a missing total.
        assert!(
            budget.over_budget(),
            "no same-day total yet: gate fails closed"
        );
        let follower = {
            let budget = budget.clone();
            let backend = backend.clone();
            tokio::spawn(async move { budget.refresh(&backend).await })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            !follower.is_finished(),
            "follower must wait for the in-flight refresh"
        );
        assert_eq!(stub.calls(), 1, "exactly one storage query");

        leader.await.unwrap();
        follower.await.unwrap();
        assert_eq!(stub.calls(), 1, "follower must not re-query");
        assert_eq!(cached_spend(&budget), Some(50));
        assert!(!budget.over_budget());
    }

    #[tokio::test]
    async fn budget_cached_total_reconciles_to_query_without_midflight_notes() {
        // The cached 150 includes a phantom: a writer-dropped row
        // note_spend credited before the refresh claimed. The query
        // flushes the writer queue, so its 100 is authoritative, and
        // with no note landing mid-query the exact total installs —
        // the phantom must not keep the gate tripped all day.
        let stub = StubBackend::new(vec![Ok(150), Ok(100)]);
        let backend = stub.as_backend();
        let budget = DailyBudget::new(Some(120));

        budget.refresh(&backend).await;
        assert!(budget.over_budget());
        budget.shared.inner.lock().force_refresh = true;
        budget.refresh(&backend).await;
        assert_eq!(
            cached_spend(&budget),
            Some(100),
            "no mid-flight note: query total installs exactly"
        );
        assert!(!budget.over_budget(), "phantom no longer trips the gate");
    }

    #[tokio::test]
    async fn budget_cached_total_keeps_max_when_note_lands_mid_refresh() {
        // A note landing while the query is in flight may or may not
        // be inside the query total, so the monotonic max stands for
        // this install; the next quiet refresh reconciles exactly.
        let stub = StubBackend::new(vec![Ok(150), Ok(100)]);
        let backend = stub.as_backend();
        let budget = Arc::new(DailyBudget::new(Some(120)));

        budget.refresh(&backend).await;
        assert!(budget.over_budget());
        *stub.delay.lock() = Duration::from_millis(400);
        stub.entered.store(false, Ordering::Relaxed);
        budget.shared.inner.lock().force_refresh = true;
        let leader = {
            let budget = budget.clone();
            let backend = backend.clone();
            tokio::spawn(async move { budget.refresh(&backend).await })
        };
        for _ in 0..200 {
            if stub.entered.load(Ordering::Relaxed) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(stub.entered.load(Ordering::Relaxed), "refresh in flight");
        budget.note_spend(10);
        leader.await.unwrap();
        assert_eq!(
            cached_spend(&budget),
            Some(160),
            "mid-flight note: max(cached, query) stands"
        );
        assert!(budget.over_budget(), "gate stays tripped");
    }

    #[tokio::test]
    async fn budget_backoff_from_yesterday_does_not_block_today() {
        // A storage-error backoff straddling UTC midnight: the cached
        // total is yesterday's and the gate fails closed, so the
        // backoff must not delay today's first refresh. But a fresh
        // error today re-arms the backoff — clearing on every
        // request while the cache stays yesterday's would hammer a
        // broken store.
        let stub = StubBackend::new(vec![Err(()), Ok(10)]);
        let backend = stub.as_backend();
        let budget = DailyBudget::new(Some(100));
        let today = utc_day_start(now_unix_secs());
        {
            let mut inner = budget.shared.inner.lock();
            inner.cached = Some(CachedSpend {
                day_start: today - 86_400,
                refreshed_at: Instant::now(),
                spend_micros: 999,
            });
            inner.next_retry_at = Some(Instant::now() + Duration::from_secs(60));
        }

        budget.refresh(&backend).await;
        assert_eq!(stub.calls(), 1, "yesterday's backoff cleared at rollover");
        // The error today re-arms backoff: no per-request hammering
        // even though the cache is still yesterday's.
        budget.refresh(&backend).await;
        assert_eq!(stub.calls(), 1, "today's backoff is respected");
        budget.shared.inner.lock().next_retry_at = None;
        budget.refresh(&backend).await;
        assert_eq!(stub.calls(), 2);
        assert_eq!(cached_spend(&budget), Some(10));
        assert!(!budget.over_budget());
    }

    #[tokio::test]
    async fn budget_backoff_does_not_block_forced_refresh_after_reenable() {
        // Cap toggled off/on during a storage-error backoff: the
        // forced refresh the re-enable demands must run now, not
        // after the backoff — the gate is fail-closed meanwhile.
        let stub = StubBackend::new(vec![Err(()), Ok(10)]);
        let backend = stub.as_backend();
        let budget = DailyBudget::new(Some(100));

        budget.refresh(&backend).await;
        assert_eq!(stub.calls(), 1);
        assert!(budget.shared.inner.lock().next_retry_at.is_some());
        budget.set_cap(None);
        budget.set_cap(Some(100));
        budget.refresh(&backend).await;
        assert_eq!(stub.calls(), 2, "forced refresh bypasses the backoff");
        assert_eq!(cached_spend(&budget), Some(10));
        assert!(!budget.over_budget());
    }

    #[tokio::test]
    async fn budget_day_rollover_resets_cached_total() {
        let stub = StubBackend::new(vec![Ok(5)]);
        let backend = stub.as_backend();
        let budget = DailyBudget::new(Some(100));
        let today = utc_day_start(now_unix_secs());
        budget.shared.inner.lock().cached = Some(CachedSpend {
            day_start: today - 86_400,
            refreshed_at: Instant::now(),
            spend_micros: 999,
        });

        budget.refresh(&backend).await;
        assert_eq!(
            cached_spend(&budget),
            Some(5),
            "yesterday never carries over"
        );
        assert!(!budget.over_budget());
    }

    #[tokio::test]
    async fn budget_storage_error_backs_off_and_recovers() {
        let stub = StubBackend::new(vec![Err(()), Err(()), Ok(10)]);
        let backend = stub.as_backend();
        let budget = DailyBudget::new(Some(100));

        budget.refresh(&backend).await;
        assert_eq!(stub.calls(), 1);
        assert_eq!(cached_spend(&budget), None, "no total invented");
        assert!(
            budget.over_budget(),
            "storage error with no same-day total fails closed"
        );

        // Immediate retries are suppressed by backoff, not per-request.
        budget.refresh(&backend).await;
        assert_eq!(stub.calls(), 1, "broken store is not hammered");

        budget.shared.inner.lock().next_retry_at = None;
        budget.refresh(&backend).await;
        assert_eq!(stub.calls(), 2);
        assert_eq!(budget.shared.inner.lock().consecutive_failures, 2);
        assert!(budget.shared.inner.lock().next_retry_at.is_some());

        budget.shared.inner.lock().next_retry_at = None;
        budget.refresh(&backend).await;
        assert_eq!(stub.calls(), 3);
        assert_eq!(cached_spend(&budget), Some(10));
        assert_eq!(
            budget.shared.inner.lock().consecutive_failures,
            0,
            "success resets backoff"
        );
        assert!(budget.shared.inner.lock().next_retry_at.is_none());
    }

    #[tokio::test]
    async fn budget_storage_error_with_cached_total_fails_open() {
        // Documented fail-open: a same-day cached total in hand
        // keeps answering through a storage hiccup instead of
        // bricking paid routing.
        let stub = StubBackend::new(vec![Ok(10), Err(())]);
        let backend = stub.as_backend();
        let budget = DailyBudget::new(Some(100));
        budget.refresh(&backend).await;
        assert!(!budget.over_budget());
        budget.shared.inner.lock().force_refresh = true;
        budget.refresh(&backend).await;
        assert_eq!(cached_spend(&budget), Some(10), "last known total kept");
        // force_refresh is still pending, so the gate stays
        // closed until a refresh actually re-reads spend...
        assert!(budget.over_budget());
        // ...but once the forced flag is not in play, the cached
        // total answers (fail-open).
        budget.shared.inner.lock().force_refresh = false;
        assert!(!budget.over_budget(), "cached total fails open");
    }

    #[test]
    fn budget_error_backoff_doubles_to_a_ceiling() {
        assert_eq!(budget_error_backoff(1), Duration::from_secs(2));
        assert_eq!(budget_error_backoff(2), Duration::from_secs(4));
        assert_eq!(budget_error_backoff(3), Duration::from_secs(8));
        assert_eq!(budget_error_backoff(10), BUDGET_ERROR_BACKOFF_MAX);
    }

    #[tokio::test]
    async fn budget_note_spend_trips_gate_on_next_request() {
        let stub = StubBackend::new(vec![Ok(10)]);
        let backend = stub.as_backend();
        let budget = DailyBudget::new(Some(15));

        // No cache yet: a partial local sum must not suppress the
        // authoritative first fill, and the gate fails closed
        // until that fill lands.
        budget.note_spend(100);
        assert_eq!(cached_spend(&budget), None);
        assert!(budget.over_budget(), "no same-day total: fail closed");

        budget.refresh(&backend).await;
        assert!(!budget.over_budget());
        budget.note_spend(5);
        assert_eq!(cached_spend(&budget), Some(15));
        assert!(budget.over_budget(), "crossing spend trips immediately");
    }

    #[tokio::test]
    async fn budget_enabling_cap_forces_refresh() {
        let stub = StubBackend::new(vec![Ok(50), Ok(60)]);
        let backend = stub.as_backend();
        let budget = DailyBudget::new(None);

        budget.refresh(&backend).await;
        assert_eq!(stub.calls(), 0, "disabled gate never queries");

        budget.set_cap(Some(100));
        assert!(
            budget.over_budget(),
            "cap just enabled: gate fails closed until the forced refresh lands"
        );
        budget.refresh(&backend).await;
        assert_eq!(stub.calls(), 1);
        assert_eq!(cached_spend(&budget), Some(50));
        assert!(!budget.over_budget());

        // Disable + re-enable within the fresh window: spend may
        // have accrued while off, so the cached total is not trusted.
        budget.set_cap(None);
        budget.set_cap(Some(100));
        budget.refresh(&backend).await;
        assert_eq!(stub.calls(), 2);
        assert_eq!(cached_spend(&budget), Some(60));
    }

    #[tokio::test]
    async fn budget_cap_toggle_during_refresh_keeps_force_pending() {
        // Race: a refresh is in flight when the operator toggles
        // the cap off and back on. The re-enable sets
        // force_refresh (spend may have accrued while off), but
        // the in-flight query started before the toggle, so its
        // completion must not clear the forced flag — otherwise
        // the gate reopens on a total that predates the
        // re-enable and no refresh is scheduled until the cache
        // goes stale.
        let stub = StubBackend::new(vec![Ok(50), Ok(60)]);
        *stub.delay.lock() = Duration::from_millis(400);
        let backend = stub.as_backend();
        let budget = Arc::new(DailyBudget::new(Some(100)));

        let leader = {
            let budget = budget.clone();
            let backend = backend.clone();
            tokio::spawn(async move { budget.refresh(&backend).await })
        };
        for _ in 0..200 {
            if stub.entered.load(Ordering::Relaxed) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(stub.entered.load(Ordering::Relaxed), "refresh in flight");

        // Toggle during the flight: re-enable forces a refresh.
        budget.set_cap(None);
        budget.set_cap(Some(100));
        leader.await.unwrap();

        assert_eq!(cached_spend(&budget), Some(50), "flight landed its total");
        assert!(
            budget.over_budget(),
            "forced refresh from the mid-flight re-enable is still pending: \
             gate stays closed on the pre-toggle total"
        );

        // The next refresh re-reads and only then clears the force.
        *stub.delay.lock() = Duration::ZERO;
        budget.refresh(&backend).await;
        assert_eq!(stub.calls(), 2, "forced refresh actually re-queried");
        assert_eq!(cached_spend(&budget), Some(60));
        assert!(!budget.over_budget());
    }

    #[tokio::test]
    async fn budget_cancelled_claimer_flight_still_owns_scan_wave91() {
        let stub = StubBackend::new(vec![Ok(50)]);
        *stub.delay.lock() = Duration::from_millis(500);
        let backend = stub.as_backend();
        let budget = Arc::new(DailyBudget::new(Some(100)));

        let leader = {
            let budget = budget.clone();
            let backend = backend.clone();
            tokio::spawn(async move { budget.refresh(&backend).await })
        };
        for _ in 0..200 {
            if stub.entered.load(Ordering::Relaxed) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(stub.entered.load(Ordering::Relaxed));
        leader.abort();
        let _ = leader.await;

        // Wave 91 batch B: aborting the claimer does not
        // release or duplicate the scan — the flight owns
        // it, a later refresh waits for that same flight,
        // and its total lands exactly once.
        budget.refresh(&backend).await;
        assert_eq!(stub.calls(), 1);
        assert_eq!(cached_spend(&budget), Some(50));
    }

    #[tokio::test]
    async fn budget_refresh_wedged_query_times_out_and_wakes_waiters() {
        // The claimer awaited the writer-flush inside the spend
        // query unbounded, and every single-flight waiter behind
        // it wedged with it. Both are bounded now; wave 91
        // batch B: expiry does not clear the flight or arm
        // backoff early — the flight owns the wedged scan,
        // no duplicate starts, and with no same-day total
        // the gate stays fail-closed.
        let stub = StubBackend::new(vec![Ok(50)]);
        *stub.delay.lock() = Duration::from_secs(60);
        let backend = stub.as_backend();
        let budget = Arc::new(DailyBudget::new(Some(100)));

        let leader = {
            let budget = budget.clone();
            let backend = backend.clone();
            tokio::spawn(async move {
                budget
                    .refresh_bounded(&backend, Duration::from_millis(100))
                    .await
            })
        };
        for _ in 0..200 {
            if stub.entered.load(Ordering::Relaxed) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(stub.entered.load(Ordering::Relaxed), "leader entered query");
        let follower = {
            let budget = budget.clone();
            let backend = backend.clone();
            tokio::spawn(async move {
                budget
                    .refresh_bounded(&backend, Duration::from_millis(100))
                    .await
            })
        };
        // Both must finish well inside this bound (pre-fix the
        // leader sat in the minute-long query and this expired).
        tokio::time::timeout(Duration::from_secs(5), async {
            leader.await.unwrap();
            follower.await.unwrap();
        })
        .await
        .expect("claimer and waiter both bounded");
        assert_eq!(stub.calls(), 1, "waiter bounded, no re-query");
        assert_eq!(
            budget.shared.inner.lock().consecutive_failures,
            0,
            "backoff arms only when the owned scan actually fails"
        );
        assert_eq!(cached_spend(&budget), None, "no total invented");
        assert!(budget.over_budget(), "no same-day total: fail closed");
        // The owned flight still blocks duplicates.
        budget
            .refresh_bounded(&backend, Duration::from_millis(100))
            .await;
        assert_eq!(stub.calls(), 1, "owned flight admits no duplicate");
    }

    #[tokio::test]
    async fn budget_flight_owns_spend_scan_after_timeout_wave91() {
        // Wave 91 batch B: the spend scan runs on the
        // blocking pool now, so a claimer timeout cannot
        // cancel it. Clearing the flight (and the backoff
        // expiring / being bypassed) let the next refresh
        // pile an obsolete spend scan behind it. The flight
        // owns the scan until it actually completes.
        let stub = StubBackend::new(vec![Ok(50), Ok(60)]);
        *stub.delay.lock() = Duration::from_secs(3);
        let backend = stub.as_backend();
        let budget = Arc::new(DailyBudget::new(Some(100)));
        budget
            .refresh_bounded(&backend, Duration::from_millis(100))
            .await;
        assert_eq!(stub.calls(), 1);
        assert!(budget.over_budget(), "no total yet: fail closed");
        // Even with any error backoff cleared, the owned
        // flight must not admit a second scan.
        budget.shared.inner.lock().next_retry_at = None;
        budget
            .refresh_bounded(&backend, Duration::from_millis(100))
            .await;
        assert_eq!(
            stub.calls(),
            1,
            "timeout-abandoned spend scan is not duplicated"
        );
    }

    #[tokio::test]
    async fn budget_flight_cap_abandons_wedged_scan_wave102() {
        // Wave 102 batch B: the caller bound never
        // bounded the flight-owned spend query, so one
        // hung scan held `refreshing` forever - no
        // retry ever claimed and, with no same-day
        // total, the gate stayed fail-closed past the
        // store's recovery. Past the flight cap the
        // supervisor abandons the scan as a refresh
        // error: backoff arms, the flight clears, and
        // a later refresh (backoff cleared here, as a
        // day rollover / cap re-enable would) lands
        // the recovered total.
        let stub = StubBackend::new(vec![Ok(50), Ok(50)]);
        *stub.delay.lock() = Duration::from_secs(60);
        let backend = stub.as_backend();
        let mut budget = DailyBudget::new(Some(100));
        budget.flight_cap = Duration::from_millis(300);
        let budget = Arc::new(budget);
        budget
            .refresh_bounded(&backend, Duration::from_millis(100))
            .await;
        assert_eq!(stub.calls(), 1);
        assert!(budget.over_budget(), "no total yet: fail closed");
        // Past the cap the flight clears and the error
        // backoff arms (pre-fix: refreshing held
        // forever, failures stayed 0).
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let (refreshing, failures) = {
                let inner = budget.shared.inner.lock();
                (inner.refreshing.is_some(), inner.consecutive_failures)
            };
            if !refreshing && failures == 1 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "wedged budget flight never abandoned (refreshing={refreshing}, failures={failures})"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(cached_spend(&budget), None, "no total invented");
        // Store recovered: the next refresh past the
        // backoff lands the total and reopens the gate.
        *stub.delay.lock() = Duration::ZERO;
        budget.shared.inner.lock().next_retry_at = None;
        budget
            .refresh_bounded(&backend, Duration::from_secs(2))
            .await;
        assert_eq!(stub.calls(), 2, "recovery re-queries once");
        assert_eq!(cached_spend(&budget), Some(50));
        assert!(
            !budget.over_budget(),
            "recovered total under cap: gate open"
        );
    }

    #[tokio::test]
    async fn budget_flight_cap_abandoned_pile_bounded_wave103() {
        // Wave 103 batch B: same abandoned-pile bound
        // for the budget spend scan. One recovery
        // re-claim beside the first cap-abandoned scan
        // stays (wave 102); while two abandoned scans
        // still run, a refresh past the backoff must
        // not queue a third duplicate behind the same
        // flush/mutex, and the gate stays fail-closed.
        let stub = StubBackend::new(vec![Ok(50), Ok(50), Ok(50)]);
        *stub.delay.lock() = Duration::from_secs(2);
        let backend = stub.as_backend();
        let mut budget = DailyBudget::new(Some(100));
        budget.flight_cap = Duration::from_millis(200);
        let budget = Arc::new(budget);
        for expected_failures in 1..=2 {
            budget
                .refresh_bounded(&backend, Duration::from_millis(50))
                .await;
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let (refreshing, failures) = {
                    let inner = budget.shared.inner.lock();
                    (inner.refreshing.is_some(), inner.consecutive_failures)
                };
                if !refreshing && failures == expected_failures {
                    break;
                }
                assert!(Instant::now() < deadline, "flight cap abandons");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            budget.shared.inner.lock().next_retry_at = None;
        }
        assert_eq!(stub.calls(), 2);
        budget
            .refresh_bounded(&backend, Duration::from_millis(50))
            .await;
        assert_eq!(
            stub.calls(),
            2,
            "abandoned spend scans pile no further duplicates"
        );
        assert!(budget.over_budget(), "no total yet: fail closed");
        // Abandoned scans complete; recovery re-queries.
        *stub.delay.lock() = Duration::ZERO;
        tokio::time::sleep(Duration::from_secs(2)).await;
        budget.shared.inner.lock().next_retry_at = None;
        budget
            .refresh_bounded(&backend, Duration::from_secs(2))
            .await;
        assert_eq!(stub.calls(), 3, "recovery re-queries once");
        assert_eq!(cached_spend(&budget), Some(50));
    }

    /// AppState over a stub backend (in-memory storage path,
    /// no discovery), for deferred-record and stats-feed tests.
    async fn state_with_stub(stub: &Arc<StubBackend>) -> Arc<AppState> {
        let mut cfg = AppConfig::minimal();
        cfg.storage.sqlite_path = String::new();
        cfg.server.auto_discover_proxies = false;
        let mut state = AppState::build(&cfg, None).await.expect("state builds");
        state.backend = stub.as_backend();
        Arc::new(state)
    }

    #[tokio::test]
    async fn bounded_cached_reads_never_wedge_wave88() {
        // Wave 88 batch C: aggregates/costs held their cache
        // mutex across an unbounded storage fetch, so a
        // wedged store wedged every reader behind it. The
        // fetch is now bounded like the daily-budget
        // refresh: a stale snapshot stands for claimer and
        // waiter alike (wave 91: the flight owns the wedged
        // fetch, so the second call degrades to stale at
        // the waiter bound instead of re-fetching), and
        // with no stale snapshot a named timeout/in-flight
        // error surfaces, itself bounded on retry.
        let stub = StubBackend::new(vec![]);
        let state = state_with_stub(&stub).await;

        // Seed a stale aggregates snapshot, then wedge the store.
        let stale_at = Instant::now()
            .checked_sub(AGGREGATES_CACHE_TTL + Duration::from_secs(1))
            .expect("monotonic clock past TTL");
        state.aggregates_cache.shared.inner.lock().snapshot =
            Some((stale_at, (), Arc::new(HashMap::new()), false));
        stub.hang_aggregates.store(true, Ordering::Relaxed);
        let bound = Duration::from_millis(100);
        let first = tokio::time::timeout(
            Duration::from_secs(5),
            state.model_aggregates_cached_bounded(bound),
        )
        .await
        .expect("first read bounded")
        .expect("stale snapshot stands");
        assert!(first.is_empty());
        // Stale-while-revalidate returns before the flight
        // task is scheduled; wait for it to enter the store.
        for _ in 0..200 {
            if stub.aggregates_calls.load(Ordering::Relaxed) == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(stub.aggregates_calls.load(Ordering::Relaxed), 1);
        // Second call: stale stands immediately,
        // no second wedged fetch.
        let second = tokio::time::timeout(
            Duration::from_secs(5),
            state.model_aggregates_cached_bounded(bound),
        )
        .await
        .expect("second read not stuck")
        .expect("stale snapshot stands");
        assert!(second.is_empty());
        assert_eq!(
            stub.aggregates_calls.load(Ordering::Relaxed),
            1,
            "flight-owned: no re-fetch while the scan is wedged"
        );

        // Costs with no stale snapshot: named timeout, and
        // the retry is bounded too (not stuck behind the
        // first call's mutex).
        stub.hang_costs.store(true, Ordering::Relaxed);
        for _ in 0..2 {
            let err =
                tokio::time::timeout(Duration::from_secs(5), state.costs_cached_bounded(bound))
                    .await
                    .expect("costs read bounded")
                    .expect_err("no stale snapshot: timeout surfaces");
            assert!(
                err.message().contains("timed out") || err.message().contains("still in flight"),
                "{err}"
            );
        }

        // Totals flush+scan under the same bound answers
        // normally on a healthy store.
        let totals = tokio::time::timeout(
            Duration::from_secs(5),
            state.totals_cached_bounded(Duration::from_secs(5)),
        )
        .await
        .expect("totals read bounded")
        .expect("totals on healthy store");
        assert_eq!(totals.requests, 0);
    }

    #[tokio::test]
    async fn aggregates_stale_while_revalidate_wave91() {
        // Live note 2026-12-23: under load the assignment
        // path waited the full bounded aggregates read
        // (10s) even though a stale snapshot stood, and the
        // keepalive's 5s assignment timeout fired. With a
        // snapshot present the read must serve stale
        // immediately and revalidate in the flight; only a
        // cold cache waits the bound.
        let stub = StubBackend::new(vec![]);
        let state = state_with_stub(&stub).await;
        let stale_at = Instant::now()
            .checked_sub(AGGREGATES_CACHE_TTL + Duration::from_secs(1))
            .expect("monotonic clock past TTL");
        state.aggregates_cache.shared.inner.lock().snapshot =
            Some((stale_at, (), Arc::new(HashMap::new()), false));
        stub.hang_aggregates.store(true, Ordering::Relaxed);
        let started = Instant::now();
        let first = state
            .model_aggregates_cached_bounded(Duration::from_secs(5))
            .await
            .expect("stale snapshot stands");
        assert!(first.is_empty());
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "stale served immediately, not after the bound: {:?}",
            started.elapsed()
        );
        // The revalidation flight is running; a second read
        // also serves stale at once and starts no duplicate.
        let started = Instant::now();
        let second = state
            .model_aggregates_cached_bounded(Duration::from_secs(5))
            .await
            .expect("stale snapshot stands");
        assert!(second.is_empty());
        assert!(started.elapsed() < Duration::from_secs(1));
        for _ in 0..200 {
            if stub.aggregates_calls.load(Ordering::Relaxed) == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            stub.aggregates_calls.load(Ordering::Relaxed),
            1,
            "one revalidation flight, no duplicate scan"
        );
    }

    #[tokio::test]
    async fn aggregates_cold_cache_concurrent_callers_share_one_flight_wave90() {
        // Wave 90 incident batch D: the aggregates cache
        // mutex was held across the bounded fetch, so N
        // cold-cache callers queued serially and each
        // re-fetched after the previous failure — N x the
        // bound, backend called N times. One flight now:
        // concurrent callers share the claimer's result
        // (or degrade at a short waiter bound); wave 91
        // the flight owns the wedged fetch past every
        // caller bound, so the next caller degrades
        // instead of re-fetching.
        let stub = StubBackend::new(vec![]);
        stub.hang_aggregates.store(true, Ordering::Relaxed);
        let state = state_with_stub(&stub).await;
        let bound = Duration::from_millis(300);
        let started = Instant::now();
        let mut handles = Vec::new();
        for _ in 0..8 {
            let state = state.clone();
            handles.push(tokio::spawn(async move {
                state.model_aggregates_cached_bounded(bound).await
            }));
        }
        let mut errors = Vec::new();
        for handle in handles {
            errors.push(
                handle
                    .await
                    .expect("caller task")
                    .expect_err("cold cache + wedged store degrades"),
            );
        }
        let wall = started.elapsed();
        assert_eq!(
            stub.aggregates_calls.load(Ordering::Relaxed),
            1,
            "backend called once for 8 concurrent cold callers"
        );
        assert!(
            wall < Duration::from_millis(2000),
            "wall {wall:?} must be far under 8 x bound"
        );
        assert!(
            errors
                .iter()
                .all(|e| e.contains("timed out") || e.contains("still in flight")),
            "every caller degrades named, none wedges: {errors:?}"
        );
        // Flight-owned: an immediate retry degrades at the
        // waiter bound, no second fetch.
        let retry = state
            .model_aggregates_cached_bounded(bound)
            .await
            .expect_err("owned flight degrades the retry");
        assert!(retry.contains("still in flight"), "{retry}");
        assert_eq!(stub.aggregates_calls.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn evidence_pair_fetches_in_parallel_wave93() {
        // Wave 93 batch B: aggregates and proven were
        // awaited sequentially, so cold latency was the
        // sum of both scans (and of both 10s claimer
        // bounds when wedged). The pair now joins in
        // parallel: wall is ~max, not sum.
        let stub = StubBackend::new(vec![]);
        *stub.aggregates_delay.lock() = Duration::from_millis(300);
        *stub.proven_delay.lock() = Duration::from_millis(300);
        stub.proven.lock().insert("p/m".to_string());
        let state = state_with_stub(&stub).await;
        let started = Instant::now();
        let evidence = state
            .model_evidence_cached_bounded(Duration::from_secs(5))
            .await;
        let wall = started.elapsed();
        assert!(evidence.aggregates.is_ok());
        assert!(evidence.proven.expect("proven").contains("p/m"));
        assert_eq!(evidence.aggregates_state, "cold");
        assert_eq!(evidence.proven_state, "cold");
        assert!(
            wall < Duration::from_millis(500),
            "parallel pair wall {wall:?} must be ~max(300ms), not sum(600ms)"
        );
    }

    #[tokio::test]
    async fn evidence_cold_herd_one_flight_bounded_then_lands_wave93() {
        // Wave 93 batch B restart herd: barrier-hung
        // scans, fresh state, concurrent polls all
        // degrade inside the one shared cold bound with
        // exactly one flight per side; after release the
        // snapshots land and the next read is proven.
        let stub = StubBackend::new(vec![]);
        stub.aggregates_released.store(false, Ordering::Relaxed);
        stub.proven_released.store(false, Ordering::Relaxed);
        stub.proven.lock().insert("p/m".to_string());
        let state = state_with_stub(&stub).await;
        let bound = Duration::from_millis(200);
        let started = Instant::now();
        let mut handles = Vec::new();
        for _ in 0..8 {
            let state = state.clone();
            handles.push(tokio::spawn(async move {
                state.model_evidence_cached_bounded(bound).await
            }));
        }
        for handle in handles {
            let evidence = handle.await.expect("poll task");
            assert!(evidence.aggregates.is_err(), "cold degraded");
            assert!(evidence.proven.is_err(), "cold degraded");
            assert_eq!(evidence.aggregates_state, "degraded");
            assert_eq!(evidence.proven_state, "degraded");
        }
        let wall = started.elapsed();
        assert!(
            wall < Duration::from_secs(1),
            "herd wall {wall:?} inside one cold bound, not stacked bounds"
        );
        assert_eq!(stub.aggregates_calls.load(Ordering::Relaxed), 1);
        assert_eq!(stub.proven_calls.load(Ordering::Relaxed), 1);
        stub.aggregates_released.store(true, Ordering::Relaxed);
        stub.proven_released.store(true, Ordering::Relaxed);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let evidence = state.model_evidence_cached_bounded(bound).await;
            if let Ok(proven) = &evidence.proven {
                if proven.contains("p/m") && evidence.aggregates.is_ok() {
                    break;
                }
            }
            assert!(Instant::now() < deadline, "snapshots land after release");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(
            stub.aggregates_calls.load(Ordering::Relaxed),
            1,
            "landing reuses the owned flight, no duplicate scan"
        );
        assert_eq!(stub.proven_calls.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn evidence_stale_preserved_on_flight_error_wave93() {
        // Stale snapshots stand through a failing
        // revalidation flight and its error backoff:
        // the pair answers stale immediately, never the
        // storage error, while the flight fails behind it.
        let stub = StubBackend::new(vec![]);
        stub.fail_aggregates.store(true, Ordering::Relaxed);
        stub.fail_proven.store(true, Ordering::Relaxed);
        let state = state_with_stub(&stub).await;
        let stale_agg = Instant::now()
            .checked_sub(AGGREGATES_CACHE_TTL + Duration::from_secs(1))
            .expect("monotonic clock past TTL");
        state.aggregates_cache.shared.inner.lock().snapshot =
            Some((stale_agg, (), Arc::new(HashMap::new()), false));
        let stale_proven = Instant::now()
            .checked_sub(PROVEN_CACHE_TTL + Duration::from_secs(1))
            .expect("monotonic clock past TTL");
        let mut proven = HashSet::new();
        proven.insert("p/m".to_string());
        state.proven_cache.shared.inner.lock().snapshot =
            Some((stale_proven, (), Arc::new(proven), false));
        for round in 0..3 {
            let started = Instant::now();
            let evidence = state
                .model_evidence_cached_bounded(Duration::from_secs(5))
                .await;
            assert!(evidence.aggregates.is_ok(), "stale aggregates stand");
            assert!(
                evidence
                    .proven
                    .expect("stale proven stands")
                    .contains("p/m"),
                "stale proven stands"
            );
            // First round serves the stale snapshot; the
            // failing flight then re-stamps it as the
            // error backoff, so later rounds may label
            // the standing snapshot fresh. Either way it
            // serves immediately, never the error.
            if round == 0 {
                assert_eq!(evidence.aggregates_state, "stale");
                assert_eq!(evidence.proven_state, "stale");
            }
            assert!(
                started.elapsed() < Duration::from_secs(1),
                "stale served immediately"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    #[tokio::test]
    async fn startup_warm_starts_evidence_flights_wave93() {
        // Serve start warms both evidence flights so the
        // scans run from boot; the first poll then joins
        // the owned flights instead of starting them cold.
        let stub = StubBackend::new(vec![]);
        stub.aggregates_released.store(false, Ordering::Relaxed);
        stub.proven_released.store(false, Ordering::Relaxed);
        stub.proven.lock().insert("p/m".to_string());
        let state = state_with_stub(&stub).await;
        state.warm_model_evidence();
        for _ in 0..200 {
            if stub.aggregates_calls.load(Ordering::Relaxed) == 1
                && stub.proven_calls.load(Ordering::Relaxed) == 1
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(stub.aggregates_calls.load(Ordering::Relaxed), 1);
        assert_eq!(stub.proven_calls.load(Ordering::Relaxed), 1);
        stub.aggregates_released.store(true, Ordering::Relaxed);
        stub.proven_released.store(true, Ordering::Relaxed);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let evidence = state
                .model_evidence_cached_bounded(Duration::from_millis(200))
                .await;
            if evidence.aggregates.is_ok()
                && evidence
                    .proven
                    .as_ref()
                    .is_ok_and(|proven| proven.contains("p/m"))
            {
                break;
            }
            assert!(Instant::now() < deadline, "warmed snapshots land");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(stub.aggregates_calls.load(Ordering::Relaxed), 1);
        assert_eq!(stub.proven_calls.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn startup_warm_starts_dashboard_caches_wave99() {
        // Wave 99 batch B (cold start): evidence warmed
        // at boot, but totals/costs stayed cold - the
        // first dashboard load after a restart claimed
        // both scans itself (status waits totals; the
        // totals/costs twins degraded to a persistence
        // error at the waiter bound while the claimer
        // waited up to 10s on a large store). Serve
        // start now warms both flights beside evidence,
        // so the first poll joins or reads the landed
        // snapshot instead of starting cold.
        let mut cfg = AppConfig::minimal();
        cfg.storage.sqlite_path = String::new();
        cfg.server.auto_discover_proxies = false;
        let state = Arc::new(AppState::build(&cfg, None).await.expect("state builds"));
        assert!(state.totals_cache.shared.inner.lock().snapshot.is_none());
        assert!(state.costs_cache.shared.inner.lock().snapshot.is_none());
        state.warm_dashboard_caches();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if state.totals_cache.shared.inner.lock().snapshot.is_some()
                && state.costs_cache.shared.inner.lock().snapshot.is_some()
            {
                break;
            }
            assert!(Instant::now() < deadline, "warmed snapshots land");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(state.totals_cached().await.unwrap().requests, 0);
        assert!(state.costs_cached().await.is_ok());
    }

    #[tokio::test]
    async fn evidence_seed_survives_restart_wave97() {
        // Wave 97 batch B (deferred persisted evidence
        // seed): after a restart the first evidence read
        // used to cold-scan under the 2s bound and flip
        // readiness to `evidence_unavailable` past it.
        // The persisted pair now seeds both caches stale:
        // the first read answers the seed immediately
        // (stale-while-revalidate refreshes behind it),
        // and a too-old aggregates side does not seed
        // while the proven side still does.
        let dir = std::env::temp_dir().join(format!("vr-evidence-seed-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("router.db");
        let cfg = AppConfig::parse_str(&format!(
            "[storage]\nsqlite_path = \"{}\"\n[server]\n\
             auto_discover_proxies = false\nauto_discover_local = false\n",
            db.display()
        ))
        .expect("fixture");
        let payload = serde_json::json!({
            "v": 1,
            "aggregates": {
                "p/m": {
                    "model": "p/m",
                    "latency_p50_ms": 123,
                    "success_rate": 0.9,
                    "samples": 10,
                    "success_samples": 9
                }
            },
            "proven": ["p/m"]
        })
        .to_string();
        {
            let state = AppState::build(&cfg, None).await.unwrap();
            state
                .backend
                .save_evidence_snapshot(&vibe_router_storage::EvidenceSnapshot {
                    saved_at: now_unix_secs(),
                    payload: payload.clone(),
                })
                .await
                .unwrap();
        }
        // Restart: seeded, answers without a cold scan
        // (the usage table is empty, so only the seed can
        // produce this evidence).
        let state = AppState::build(&cfg, None).await.unwrap();
        assert!(state.aggregates_cache.snapshot_seeded());
        assert!(state.proven_cache.snapshot_seeded());
        let evidence = state
            .model_evidence_cached_bounded(Duration::from_millis(200))
            .await;
        let aggregates = evidence.aggregates.expect("seeded aggregates answer");
        assert_eq!(aggregates["p/m"].samples, 10);
        assert_eq!(aggregates["p/m"].latency_p50_ms, Some(123));
        assert!(evidence
            .proven
            .expect("seeded proven answers")
            .contains("p/m"));
        assert_eq!(evidence.aggregates_state, "stale");
        drop(state);
        // Two hours old: aggregates (1h cap) no longer
        // seed, proven (24h cap) still does. The aged
        // row is simulated in a fresh store (wave 113
        // batch B): an older save no longer overwrites
        // a fresher standing row, so backdating over
        // the row above would keep the fresh seed.
        let cfg_old = AppConfig::parse_str(&format!(
            "[storage]\nsqlite_path = \"{}\"\n[server]\n\
             auto_discover_proxies = false\nauto_discover_local = false\n",
            dir.join("router-old.db").display()
        ))
        .expect("fixture");
        {
            let state = AppState::build(&cfg_old, None).await.unwrap();
            state
                .backend
                .save_evidence_snapshot(&vibe_router_storage::EvidenceSnapshot {
                    saved_at: now_unix_secs() - 7200,
                    payload,
                })
                .await
                .unwrap();
        }
        let state = AppState::build(&cfg_old, None).await.unwrap();
        assert!(!state.aggregates_cache.snapshot_seeded());
        assert!(state.proven_cache.snapshot_seeded());
        drop(state);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn assignment_flight_shares_one_computation_wave93() {
        // Concurrent warm polls share one payload
        // computation; sequential polls inside the TTL
        // serve the landed payload, past it recompute
        // (wave 94 batch B).
        let flight = Arc::new(PayloadFlight::<Arc<serde_json::Value>>::new());
        let computes = Arc::new(AtomicUsize::new(0));
        let released = Arc::new(AtomicBool::new(false));
        let mut handles = Vec::new();
        for _ in 0..16 {
            let flight = flight.clone();
            let computes = computes.clone();
            let released = released.clone();
            handles.push(tokio::spawn(async move {
                flight
                    .get_or_compute(|| async move {
                        computes.fetch_add(1, Ordering::Relaxed);
                        while !released.load(Ordering::Relaxed) {
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                        Arc::new(serde_json::json!({"n": 1}))
                    })
                    .await
            }));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        released.store(true, Ordering::Relaxed);
        let mut payloads = Vec::new();
        for handle in handles {
            payloads.push(handle.await.expect("poll task"));
        }
        assert_eq!(computes.load(Ordering::Relaxed), 1, "one computation");
        assert!(
            payloads.iter().all(|p| Arc::ptr_eq(p, &payloads[0])),
            "herd answers the same payload"
        );
        let again = flight
            .get_or_compute({
                let computes = computes.clone();
                move || async move {
                    computes.fetch_add(1, Ordering::Relaxed);
                    Arc::new(serde_json::json!({"n": 2}))
                }
            })
            .await;
        assert_eq!(again["n"], 1, "inside the TTL the landed payload serves");
        assert_eq!(computes.load(Ordering::Relaxed), 1);
        tokio::time::sleep(ASSIGNMENT_PAYLOAD_TTL + Duration::from_millis(50)).await;
        let recomputed = flight
            .get_or_compute({
                let computes = computes.clone();
                move || async move {
                    computes.fetch_add(1, Ordering::Relaxed);
                    Arc::new(serde_json::json!({"n": 2}))
                }
            })
            .await;
        assert_eq!(recomputed["n"], 2);
        assert_eq!(computes.load(Ordering::Relaxed), 2, "past-TTL recompute");
    }

    #[tokio::test]
    async fn assignment_flight_slow_compute_answers_stale_bounded_wave96() {
        // Wave 96 batch B (live 2026-12-24 03:02 Tehran:
        // assignment 17.989s): the flight waiter (and the
        // claimer) waited on the computation unbounded, so
        // one slow compute under host load held every poll
        // for its whole run even though a landed payload
        // stood. Past the wait bound a poll now answers
        // the last payload (its refreshed_at states its
        // age) while the flight lands for the next poll;
        // no duplicate computation starts.
        let flight = Arc::new(PayloadFlight::<Arc<serde_json::Value>>::new());
        let computes = Arc::new(AtomicUsize::new(0));
        let compute = |computes: Arc<AtomicUsize>| {
            move || {
                let computes = computes.clone();
                async move {
                    let n = computes.fetch_add(1, Ordering::Relaxed) + 1;
                    Arc::new(serde_json::json!({ "n": n }))
                }
            }
        };
        let first = flight.get_or_compute(compute(computes.clone())).await;
        assert_eq!(first["n"], 1);
        // Past the TTL the next poll recomputes; make that
        // computation hang until released.
        tokio::time::sleep(ASSIGNMENT_PAYLOAD_TTL + Duration::from_millis(50)).await;
        let released = Arc::new(AtomicBool::new(false));
        let poller = {
            let flight = flight.clone();
            let computes = computes.clone();
            let released = released.clone();
            tokio::spawn(async move {
                flight
                    .get_or_compute(move || {
                        let computes = computes.clone();
                        let released = released.clone();
                        async move {
                            let n = computes.fetch_add(1, Ordering::Relaxed) + 1;
                            while !released.load(Ordering::Relaxed) {
                                tokio::time::sleep(Duration::from_millis(5)).await;
                            }
                            Arc::new(serde_json::json!({ "n": n }))
                        }
                    })
                    .await
            })
        };
        let started = Instant::now();
        let answered = tokio::time::timeout(Duration::from_secs(6), poller).await;
        let wall = started.elapsed();
        // Release before asserting so a failure cannot
        // wedge the flight for the rest of the suite.
        released.store(true, Ordering::Relaxed);
        let answered = answered
            .expect("slow compute must not hold the poll unbounded")
            .expect("poll task");
        assert_eq!(answered["n"], 1, "past the bound the last payload answers");
        assert!(
            wall < Duration::from_secs(4),
            "bounded stale answer, not the compute's whole run: {wall:?}"
        );
        // The flight lands; the next poll reads the fresh
        // payload without a second computation.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let next = flight.get_or_compute(compute(computes.clone())).await;
        assert_eq!(next["n"], 2, "landed flight serves the next poll");
        assert_eq!(computes.load(Ordering::Relaxed), 2, "no duplicate compute");
    }

    #[tokio::test]
    async fn assignment_flight_generation_churn_keeps_stale_bounded_wave115() {
        // Wave 115 batch B (live 2026-12-26 06:15
        // Tehran: keepalive assignment 000 at its 5s
        // timeout under load ~17, computes 2.5-11s):
        // a landed payload was retained only when the
        // generation stood where it was claimed, but a
        // multi-second compute under saturation
        // virtually always spans a health/key-pool
        // generation bump, so `last` stayed empty, no
        // poll had a stale payload to answer at the
        // wait bound, and every poll paid the whole
        // compute. The landed payload now always
        // stands as the stale answer (fresh TTL
        // serving still judges the claimed
        // generation), and the assignment/models wait
        // bound is 500ms: a herd behind a wedged
        // compute answers the pre-serialized stale
        // payload bounded, never the compute's run.
        let flight = Arc::new(PayloadFlight::<Arc<serde_json::Value>>::new());
        let generation = Arc::new(AtomicU64::new(1));
        let computes = Arc::new(AtomicUsize::new(0));
        // First compute: generation moves mid-compute,
        // as health records do under traffic.
        let first = flight
            .get_or_compute_with_generation(
                {
                    let generation = generation.clone();
                    move || (generation.load(Ordering::Relaxed), 0, 0, false)
                },
                {
                    let generation = generation.clone();
                    let computes = computes.clone();
                    move || async move {
                        computes.fetch_add(1, Ordering::Relaxed);
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        generation.store(2, Ordering::Relaxed);
                        Arc::new(serde_json::json!({ "n": 1 }))
                    }
                },
            )
            .await;
        assert_eq!(first["n"], 1);
        // Herd behind a wedged second compute: every
        // poll answers the landed payload stale inside
        // the bound instead of waiting out the wedge.
        let released = Arc::new(AtomicBool::new(false));
        let started = Instant::now();
        let mut handles = Vec::new();
        for _ in 0..8 {
            let flight = flight.clone();
            let generation = generation.clone();
            let computes = computes.clone();
            let released = released.clone();
            handles.push(tokio::spawn(async move {
                flight
                    .get_or_compute_with_generation(
                        move || (generation.load(Ordering::Relaxed), 0, 0, false),
                        move || async move {
                            computes.fetch_add(1, Ordering::Relaxed);
                            while !released.load(Ordering::Relaxed) {
                                tokio::time::sleep(Duration::from_millis(5)).await;
                            }
                            Arc::new(serde_json::json!({ "n": 2 }))
                        },
                    )
                    .await
            }));
        }
        let herd = tokio::time::timeout(Duration::from_secs(4), async {
            let mut out = Vec::new();
            for handle in handles {
                out.push(handle.await.expect("poll task"));
            }
            out
        })
        .await;
        let wall = started.elapsed();
        released.store(true, Ordering::Relaxed);
        let herd = herd.expect("herd answers stale bounded behind a wedged compute");
        assert!(
            herd.iter().all(|p| p["n"] == 1),
            "stale payload answers the herd: {herd:?}"
        );
        assert!(
            wall < Duration::from_secs(2),
            "bounded stale answer under saturation, not seconds: {wall:?}"
        );
        // The wedged compute lands; its payload (claimed
        // under the standing generation) serves fresh
        // inside the TTL with no duplicate compute.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let next = flight
            .get_or_compute_with_generation(
                {
                    let generation = generation.clone();
                    move || (generation.load(Ordering::Relaxed), 0, 0, false)
                },
                {
                    let computes = computes.clone();
                    move || async move {
                        computes.fetch_add(1, Ordering::Relaxed);
                        Arc::new(serde_json::json!({ "n": 3 }))
                    }
                },
            )
            .await;
        assert_eq!(next["n"], 2, "landed compute serves the next poll");
        assert_eq!(computes.load(Ordering::Relaxed), 2, "no duplicate compute");
    }

    #[tokio::test]
    async fn assignment_flight_claimer_disconnect_owns_work_wave96() {
        // Wave 96 batch B: the claimer owned the compute,
        // so a claimer disconnect (client timeout under
        // load) cleared the flight and the next poll
        // re-claimed and recomputed the whole payload —
        // herd recomputation exactly when the box is
        // loaded. The flight now owns the work in a
        // detached supervisor, like FlightCache: a dropped
        // claimer changes nothing, waiters share the one
        // computation.
        let flight = Arc::new(PayloadFlight::<Arc<serde_json::Value>>::new());
        let computes = Arc::new(AtomicUsize::new(0));
        let released = Arc::new(AtomicBool::new(false));
        let slow_compute = |computes: Arc<AtomicUsize>, released: Arc<AtomicBool>| {
            move || {
                let computes = computes.clone();
                let released = released.clone();
                async move {
                    let n = computes.fetch_add(1, Ordering::Relaxed) + 1;
                    while !released.load(Ordering::Relaxed) {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    Arc::new(serde_json::json!({ "n": n }))
                }
            }
        };
        let claimer = {
            let flight = flight.clone();
            let compute = slow_compute(computes.clone(), released.clone());
            tokio::spawn(async move { flight.get_or_compute(compute).await })
        };
        // Let the claimer claim and enter the compute,
        // then drop it (client disconnect).
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(computes.load(Ordering::Relaxed), 1);
        claimer.abort();
        let _ = claimer.await;
        let waiter = {
            let flight = flight.clone();
            let compute = slow_compute(computes.clone(), released.clone());
            tokio::spawn(async move { flight.get_or_compute(compute).await })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        released.store(true, Ordering::Relaxed);
        let waited = tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("waiter completes")
            .expect("waiter task");
        assert_eq!(waited["n"], 1, "waiter shares the flight-owned compute");
        assert_eq!(
            computes.load(Ordering::Relaxed),
            1,
            "claimer disconnect must not duplicate the computation"
        );
    }

    #[tokio::test]
    async fn assignment_flight_compute_panic_waiter_reclaims_wave96() {
        // Wave 96 batch B flight-owns-work: a panicking
        // compute must clear the flight (never wedge it),
        // the claimer whose compute panicked re-panics
        // (its FnOnce compute is consumed; looping would
        // re-claim with no compute), and a waiter
        // re-claims with its own compute and answers.
        let flight = Arc::new(PayloadFlight::<Arc<serde_json::Value>>::new());
        let entered = Arc::new(AtomicBool::new(false));
        let claimer = {
            let flight = flight.clone();
            let entered = entered.clone();
            tokio::spawn(async move {
                flight
                    .get_or_compute(move || {
                        let entered = entered.clone();
                        async move {
                            entered.store(true, Ordering::Relaxed);
                            tokio::time::sleep(Duration::from_millis(50)).await;
                            panic!("compute boom");
                        }
                    })
                    .await
            })
        };
        // Wait until the claimer owns the flight and is
        // inside the compute, so the waiter cannot claim
        // first under load.
        for _ in 0..400 {
            if entered.load(Ordering::Relaxed) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(entered.load(Ordering::Relaxed), "claimer entered compute");
        let waiter = {
            let flight = flight.clone();
            tokio::spawn(async move {
                flight
                    .get_or_compute(|| async { Arc::new(serde_json::json!({ "n": 2 })) })
                    .await
            })
        };
        let claimed = tokio::time::timeout(Duration::from_secs(5), claimer)
            .await
            .expect("claimer finishes");
        assert!(claimed.is_err(), "panicking claimer re-panics");
        let waited = tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("waiter finishes")
            .expect("waiter task");
        assert_eq!(waited["n"], 2, "waiter re-claims after the panic");
    }

    #[tokio::test]
    async fn payload_flight_panic_verdict_answers_stale_wave116() {
        // Wave 116 batch B: the shared panic verdict
        // (wave 100 batch B) panicked every waiter past
        // the second compute panic, even while a landed
        // payload stood to answer stale — the claimers
        // answered that stale payload, their herd twins
        // got a 500 for the same compute. The verdict
        // exists to stop serial recomputation, not to
        // withhold the bounded stale answer; only a
        // cold herd (nothing landed) re-panics.
        let flight = Arc::new(PayloadFlight::<Arc<serde_json::Value>>::new());
        let landed = flight
            .get_or_compute(|| async { Arc::new(serde_json::json!({ "n": 1 })) })
            .await;
        assert_eq!(landed["n"], 1);
        // Past the TTL the landed payload is the stale
        // answer, not the fresh cache.
        tokio::time::sleep(ASSIGNMENT_PAYLOAD_TTL + Duration::from_millis(50)).await;
        let computes = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(AtomicBool::new(false));
        let released = Arc::new(AtomicBool::new(false));
        let panicking =
            |computes: Arc<AtomicUsize>, entered: Arc<AtomicBool>, released: Arc<AtomicBool>| {
                move || {
                    let computes = computes.clone();
                    let entered = entered.clone();
                    let released = released.clone();
                    async move {
                        computes.fetch_add(1, Ordering::Relaxed);
                        entered.store(true, Ordering::Relaxed);
                        while !released.load(Ordering::Relaxed) {
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                        panic!("compute boom");
                    }
                }
            };
        let mut handles = Vec::new();
        {
            let flight = flight.clone();
            let compute = panicking(computes.clone(), entered.clone(), released.clone());
            handles.push(tokio::spawn(
                async move { flight.get_or_compute(compute).await },
            ));
        }
        for _ in 0..400 {
            if entered.load(Ordering::Relaxed) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(entered.load(Ordering::Relaxed), "claimer entered compute");
        for _ in 0..5 {
            let flight = flight.clone();
            let compute = panicking(computes.clone(), entered.clone(), released.clone());
            handles.push(tokio::spawn(
                async move { flight.get_or_compute(compute).await },
            ));
        }
        // Let the herd assemble behind the flight, well
        // inside its wait bound, then panic the compute:
        // one waiter re-claims and panics again, the
        // rest meet the shared verdict with the stale
        // payload standing and their bound unspent.
        tokio::time::sleep(Duration::from_millis(50)).await;
        released.store(true, Ordering::Relaxed);
        for handle in handles {
            let payload = tokio::time::timeout(Duration::from_secs(5), handle)
                .await
                .expect("poll finishes")
                .expect("stale payload answers, never a herd panic");
            assert_eq!(payload["n"], 1, "landed payload answers stale");
        }
        assert_eq!(
            computes.load(Ordering::Relaxed),
            2,
            "one re-claim, then the shared verdict"
        );
    }

    #[tokio::test]
    async fn models_listing_herd_shares_one_build_wave96() {
        // Wave 96 batch B: the unfiltered models listing
        // had no single-flight at all — every poll (bare
        // listing, pagination-only, retrieve) re-ran the
        // whole build on a tokio worker, multiplying CPU
        // under load (live models 11.418s). Concurrent
        // polls now share one build through the payload
        // flight, sequential polls inside the TTL serve
        // the landed listing, and a readiness-generation
        // change invalidates inside the TTL.
        let stub = StubBackend::new(vec![]);
        let state = state_with_stub(&stub).await;
        let builds = Arc::new(AtomicUsize::new(0));
        let released = Arc::new(AtomicBool::new(false));
        let mut handles = Vec::new();
        for _ in 0..16 {
            let state = state.clone();
            let builds = builds.clone();
            let released = released.clone();
            handles.push(tokio::spawn(async move {
                state
                    .models_listing(move || {
                        let builds = builds.clone();
                        let released = released.clone();
                        async move {
                            let n = builds.fetch_add(1, Ordering::Relaxed) + 1;
                            while !released.load(Ordering::Relaxed) {
                                tokio::time::sleep(Duration::from_millis(5)).await;
                            }
                            Ok(Arc::new(ModelsListing::new(vec![
                                serde_json::json!({ "n": n }),
                            ])))
                        }
                    })
                    .await
            }));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        released.store(true, Ordering::Relaxed);
        for handle in handles {
            let data = handle.await.expect("poll task").expect("listing builds");
            assert_eq!(data.entries[0]["n"], 1);
        }
        assert_eq!(builds.load(Ordering::Relaxed), 1, "one build for the herd");
        // Sequential poll inside the TTL: landed listing.
        let builds2 = builds.clone();
        let again = state
            .models_listing(move || {
                let builds = builds2.clone();
                async move {
                    let n = builds.fetch_add(1, Ordering::Relaxed) + 1;
                    Ok(Arc::new(ModelsListing::new(vec![
                        serde_json::json!({ "n": n }),
                    ])))
                }
            })
            .await
            .expect("listing builds");
        assert_eq!(
            again.entries[0]["n"], 1,
            "inside the TTL the landed listing serves"
        );
        assert_eq!(builds.load(Ordering::Relaxed), 1);
        // Generation move invalidates inside the TTL.
        state.bump_assignment_generation();
        let builds3 = builds.clone();
        let fresh = state
            .models_listing(move || {
                let builds = builds3.clone();
                async move {
                    let n = builds.fetch_add(1, Ordering::Relaxed) + 1;
                    Ok(Arc::new(ModelsListing::new(vec![
                        serde_json::json!({ "n": n }),
                    ])))
                }
            })
            .await
            .expect("listing builds");
        assert_eq!(fresh.entries[0]["n"], 2, "generation change rebuilds");
        assert_eq!(builds.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn admin_payload_herd_shares_one_build_per_surface_wave99() {
        // Wave 99 batch B (admin herd residual): the
        // dashboard payloads (status/health/free-tiers
        // and the page-load lists) each rebuilt per poll
        // - status/health/free-tiers spawning a dedicated
        // thread per request, providers queueing one
        // blocking-pool list per poll - so a herd of tabs
        // multiplied exactly the CPU it was polling
        // about. Concurrent polls of one surface now
        // share one build; sequential polls still rebuild
        // (no TTL: live counters and cooling countdowns
        // stay fresh), and surfaces never share each
        // other's payload.
        let stub = StubBackend::new(vec![]);
        let state = state_with_stub(&stub).await;
        let builds = Arc::new(AtomicUsize::new(0));
        let released = Arc::new(AtomicBool::new(false));
        let mut handles = Vec::new();
        for _ in 0..16 {
            let state = state.clone();
            let builds = builds.clone();
            let released = released.clone();
            handles.push(tokio::spawn(async move {
                state
                    .admin_payload(AdminSurface::Status, move || {
                        let builds = builds.clone();
                        let released = released.clone();
                        async move {
                            let n = builds.fetch_add(1, Ordering::Relaxed) + 1;
                            while !released.load(Ordering::Relaxed) {
                                tokio::time::sleep(Duration::from_millis(5)).await;
                            }
                            Ok(Arc::new(SerializedPayload::new(
                                serde_json::json!({ "n": n }),
                            )))
                        }
                    })
                    .await
            }));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        released.store(true, Ordering::Relaxed);
        for handle in handles {
            let payload = handle.await.expect("poll task").expect("payload builds");
            assert_eq!(payload.body.as_ref(), br#"{"n":1}"#);
        }
        assert_eq!(builds.load(Ordering::Relaxed), 1, "one build for the herd");
        // Sequential poll rebuilds: no TTL staleness for
        // live counters.
        let builds2 = builds.clone();
        let again = state
            .admin_payload(AdminSurface::Status, move || {
                let builds = builds2.clone();
                async move {
                    let n = builds.fetch_add(1, Ordering::Relaxed) + 1;
                    Ok(Arc::new(SerializedPayload::new(
                        serde_json::json!({ "n": n }),
                    )))
                }
            })
            .await
            .expect("payload builds");
        assert_eq!(
            again.body.as_ref(),
            br#"{"n":2}"#,
            "sequential poll rebuilds"
        );
        // A different surface has its own flight.
        let builds3 = builds.clone();
        let health = state
            .admin_payload(AdminSurface::Health, move || {
                let builds = builds3.clone();
                async move {
                    let n = builds.fetch_add(1, Ordering::Relaxed) + 1;
                    Ok(Arc::new(SerializedPayload::new(
                        serde_json::json!({ "n": n }),
                    )))
                }
            })
            .await
            .expect("payload builds");
        assert_eq!(health.body.as_ref(), br#"{"n":3}"#, "surfaces do not share");
    }

    #[tokio::test]
    async fn assignment_payload_ttl_serves_last_then_recomputes_wave94() {
        // Wave 94 batch B: sequential polls each re-ran
        // the whole payload computation (only concurrent
        // polls shared the flight), so a tight poll loop
        // multiplied the snapshot/ranking CPU it was
        // polling about. The last payload now serves for
        // a short stated TTL (400ms) under the same
        // single-flight; past it the next poll recomputes.
        let flight = Arc::new(PayloadFlight::<Arc<serde_json::Value>>::new());
        let computes = Arc::new(AtomicUsize::new(0));
        let health_gen = Arc::new(AtomicU64::new(7));
        let generation =
            |health_gen: Arc<AtomicU64>| move || (health_gen.load(Ordering::Relaxed), 0, 0, false);
        let compute = |computes: Arc<AtomicUsize>| {
            move || {
                let computes = computes.clone();
                async move {
                    let n = computes.fetch_add(1, Ordering::Relaxed) + 1;
                    Arc::new(serde_json::json!({ "n": n }))
                }
            }
        };
        let first = flight
            .get_or_compute_with_generation(
                generation(health_gen.clone()),
                compute(computes.clone()),
            )
            .await;
        assert_eq!(first["n"], 1);
        let second = flight
            .get_or_compute_with_generation(
                generation(health_gen.clone()),
                compute(computes.clone()),
            )
            .await;
        assert_eq!(second["n"], 1, "inside the TTL the last payload serves");
        assert_eq!(computes.load(Ordering::Relaxed), 1);
        // Health moved (a cooldown/outcome landed): the
        // cached payload must not answer even inside TTL.
        health_gen.store(8, Ordering::Relaxed);
        let third = flight
            .get_or_compute_with_generation(
                generation(health_gen.clone()),
                compute(computes.clone()),
            )
            .await;
        assert_eq!(third["n"], 2, "health change invalidates the TTL cache");
        // Past the TTL the next poll recomputes.
        tokio::time::sleep(ASSIGNMENT_PAYLOAD_TTL + Duration::from_millis(50)).await;
        let fourth = flight
            .get_or_compute_with_generation(
                generation(health_gen.clone()),
                compute(computes.clone()),
            )
            .await;
        assert_eq!(fourth["n"], 3, "past the TTL the payload recomputes");
        assert_eq!(computes.load(Ordering::Relaxed), 3);
    }

    #[tokio::test]
    async fn assignment_flight_waiter_newer_generation_recomputes_wave95() {
        // Wave 95 batch B: the flight did not record the
        // generation it was claimed under, so a waiter
        // arriving after a readiness change accepted the
        // in-flight payload computed from before it. The
        // waiter must loop and recompute under its own
        // generation; the claimer keeps its payload.
        let flight = Arc::new(PayloadFlight::<Arc<serde_json::Value>>::new());
        let computes = Arc::new(AtomicUsize::new(0));
        let released = Arc::new(AtomicBool::new(false));
        let claimer = {
            let flight = flight.clone();
            let computes = computes.clone();
            let released = released.clone();
            tokio::spawn(async move {
                flight
                    .get_or_compute_with_generation(
                        || (7, 0, 0, false),
                        move || {
                            let computes = computes.clone();
                            let released = released.clone();
                            async move {
                                let n = computes.fetch_add(1, Ordering::Relaxed) + 1;
                                while !released.load(Ordering::Relaxed) {
                                    tokio::time::sleep(Duration::from_millis(5)).await;
                                }
                                Arc::new(serde_json::json!({ "n": n }))
                            }
                        },
                    )
                    .await
            })
        };
        // Let the claimer claim, then a waiter arrives
        // under a newer generation (health moved).
        tokio::time::sleep(Duration::from_millis(50)).await;
        let waiter = {
            let flight = flight.clone();
            let computes = computes.clone();
            tokio::spawn(async move {
                flight
                    .get_or_compute_with_generation(
                        || (8, 0, 0, false),
                        move || {
                            let computes = computes.clone();
                            async move {
                                let n = computes.fetch_add(1, Ordering::Relaxed) + 1;
                                Arc::new(serde_json::json!({ "n": n }))
                            }
                        },
                    )
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        released.store(true, Ordering::Relaxed);
        let claimed = tokio::time::timeout(Duration::from_secs(5), claimer)
            .await
            .expect("claimer completes")
            .expect("claimer task");
        assert_eq!(claimed["n"], 1);
        let waited = tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("waiter completes")
            .expect("waiter task");
        assert_eq!(
            waited["n"], 2,
            "waiter under a newer generation recomputes, never accepts stale"
        );
        assert_eq!(computes.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn payload_flight_waiter_same_flight_rewait_never_accepts_stale_wave114() {
        // Wave 114 batch B: the supervisor published the
        // landed payload on the flight channel before
        // clearing the flight slot, so a waiter under a
        // newer generation could wake, loop, find the
        // SAME flight still occupying the slot, and
        // count that re-wait as its one generation loop
        // — accepting the pre-change payload it had
        // already judged stale. Under CPU saturation
        // the supervisor task can sit descheduled
        // between publish and clear while the waiter
        // spins both passes on another worker. The
        // landed-but-not-cleared slot is staged
        // directly here; the waiter must wait for the
        // slot to clear and recompute, never accept.
        let flight = Arc::new(PayloadFlight::<Arc<serde_json::Value>>::new());
        let (sender, receiver) = tokio::sync::watch::channel(None);
        sender
            .send(Some(Arc::new(serde_json::json!({ "n": 1 }))))
            .expect("stage landed payload");
        flight.shared.inner.lock().flight = Some((41, (7, 0, 0, false), receiver));
        let waiter = {
            let flight = flight.clone();
            tokio::spawn(async move {
                flight
                    .get_or_compute_with_generation(
                        || (8, 0, 0, false),
                        move || async move { Arc::new(serde_json::json!({ "n": 2 })) },
                    )
                    .await
            })
        };
        // Give the waiter its passes against the staged
        // slot, then simulate the supervisor finally
        // clearing it.
        tokio::time::sleep(Duration::from_millis(50)).await;
        flight.shared.inner.lock().flight = None;
        flight.shared.abandoned_done.notify_waiters();
        drop(sender);
        let waited = tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("waiter completes")
            .expect("waiter task");
        assert_eq!(
            waited["n"], 2,
            "re-waiting the same landed flight never counts as the generation loop"
        );
    }

    #[tokio::test]
    async fn assignment_bump_mid_compute_not_ttl_cached_wave95() {
        // Wave 95 batch B: a generation bump landing
        // mid-compute means the payload may predate the
        // change; it answers its own poll but must not
        // TTL-cache, even if the token later returns to
        // the claimed value (the over-budget leg can
        // flip back). The next poll recomputes; that
        // landing, generation steady, caches normally.
        let flight = Arc::new(PayloadFlight::<Arc<serde_json::Value>>::new());
        let computes = Arc::new(AtomicUsize::new(0));
        let over_budget = Arc::new(AtomicBool::new(false));
        let generation =
            |over_budget: Arc<AtomicBool>| move || (0, 0, 0, over_budget.load(Ordering::Relaxed));
        let compute = |computes: Arc<AtomicUsize>, flip: Option<Arc<AtomicBool>>| {
            move || {
                let computes = computes.clone();
                async move {
                    let n = computes.fetch_add(1, Ordering::Relaxed) + 1;
                    if let Some(flip) = flip {
                        // Budget crossed (and the compute
                        // may already have read the old
                        // verdict) before landing.
                        flip.store(true, Ordering::Relaxed);
                    }
                    Arc::new(serde_json::json!({ "n": n }))
                }
            }
        };
        let first = flight
            .get_or_compute_with_generation(
                generation(over_budget.clone()),
                compute(computes.clone(), Some(over_budget.clone())),
            )
            .await;
        assert_eq!(first["n"], 1);
        // Token returns to the claimed value inside the
        // TTL: the mid-compute payload still must not
        // serve from cache.
        over_budget.store(false, Ordering::Relaxed);
        let second = flight
            .get_or_compute_with_generation(
                generation(over_budget.clone()),
                compute(computes.clone(), None),
            )
            .await;
        assert_eq!(
            second["n"], 2,
            "bump mid-compute: payload was not TTL-cached"
        );
        let third = flight
            .get_or_compute_with_generation(
                generation(over_budget.clone()),
                compute(computes.clone(), None),
            )
            .await;
        assert_eq!(third["n"], 2, "steady generation caches inside TTL");
        assert_eq!(computes.load(Ordering::Relaxed), 2);
    }

    /// Wave 147 batch B: the cold cap value is pinned
    /// against its measured neighbours so a drive-by
    /// retune cannot silently move it into either
    /// failure shape: at or under the 2s cold-evidence
    /// bound it would 503 legitimate saturated cold
    /// computes (measured 2.7-3.5s), and at or past the
    /// 5s client keepalive timeout a cold poll reads
    /// as a dead router instead of an honest retryable
    /// answer. Warm stale answering (500ms) stays far
    /// inside it.
    #[test]
    fn cold_wait_bound_value_pinned_wave147() {
        assert_eq!(PAYLOAD_COLD_WAIT_BOUND, Duration::from_secs(4));
        assert!(PAYLOAD_COLD_WAIT_BOUND > COLD_EVIDENCE_BOUND);
        assert!(PAYLOAD_COLD_WAIT_BOUND < Duration::from_secs(5));
        assert!(ASSIGNMENT_FLIGHT_WAIT_BOUND < PAYLOAD_COLD_WAIT_BOUND);
    }

    /// Wave 119 batch B (live 2026-12-26 16:30 Tehran:
    /// keepalive assignment 000 at its 5s timeout after
    /// a watchdog recovery restart, computes 2.7-3.5s
    /// under load ~9.8): a cold poll — no landed
    /// payload to answer stale at the 500ms wait bound —
    /// waited for the flight unbounded short of the 60s
    /// compute cap, so a wedged/saturated cold compute
    /// hung past the client's timeout and read as a
    /// dead router. The bounded cold poll answers
    /// `None` (the handler's retryable 503) at its
    /// bound while the flight keeps owning the compute;
    /// a warm poll still answers the landed payload
    /// stale inside the bound, never the cold verdict.
    #[tokio::test]
    async fn cold_assignment_poll_bounded_wave119() {
        let stub = StubBackend::new(vec![]);
        let state = state_with_stub(&stub).await;
        let started = Instant::now();
        let cold = state
            .assignment_payload_bounded(
                || async {
                    std::future::pending::<Result<Arc<AssignmentPayload>, AdminPayloadError>>()
                        .await
                },
                Duration::from_millis(100),
            )
            .await;
        assert!(cold.is_none(), "cold wedged compute answers at the bound");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "cold bound fires, not the 60s compute cap: {:?}",
            started.elapsed()
        );
        // Warm: a landed payload answers stale inside
        // the bound even when the recompute wedges.
        let stub = StubBackend::new(vec![]);
        let state = state_with_stub(&stub).await;
        let landed = state
            .assignment_payload(|| async {
                Ok(Arc::new(AssignmentPayload::new(
                    serde_json::json!({ "n": 1 }),
                )))
            })
            .await
            .expect("assignment payload lands");
        assert_eq!(landed.value["n"], 1);
        state.bump_assignment_generation();
        let started = Instant::now();
        let warm = state
            .assignment_payload_bounded(
                || async {
                    std::future::pending::<Result<Arc<AssignmentPayload>, AdminPayloadError>>()
                        .await
                },
                Duration::from_secs(2),
            )
            .await
            .expect("warm poll answers stale, never the cold verdict")
            .expect("warm stale payload is the landed success");
        assert_eq!(warm.value["n"], 1);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "stale answer inside the cold bound: {:?}",
            started.elapsed()
        );
    }

    /// Wave 148 batch B: the models listing twin of
    /// the wave-119 cold assignment bound had no pin
    /// of its own. A cold listing poll behind a
    /// wedged build answers `None` at the bound (the
    /// handler's retryable 503 + Retry-After, never a
    /// terminal 500 or a hang to the 60s compute
    /// cap); a warm poll answers the landed listing
    /// stale inside the bound.
    #[tokio::test]
    async fn cold_models_poll_bounded_wave148() {
        let stub = StubBackend::new(vec![]);
        let state = state_with_stub(&stub).await;
        let started = Instant::now();
        let cold = state
            .models_listing_bounded(
                || async { std::future::pending::<Result<Arc<ModelsListing>, String>>().await },
                Duration::from_millis(100),
            )
            .await;
        assert!(cold.is_none(), "cold wedged listing answers at the bound");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "cold bound fires, not the 60s compute cap: {:?}",
            started.elapsed()
        );
        let stub = StubBackend::new(vec![]);
        let state = state_with_stub(&stub).await;
        let landed = state
            .models_listing(|| async {
                Ok(Arc::new(ModelsListing::new(vec![
                    serde_json::json!({ "id": "p/m" }),
                ])))
            })
            .await
            .expect("models listing lands");
        assert_eq!(landed.entries.len(), 1);
        state.bump_assignment_generation();
        let started = Instant::now();
        let warm = state
            .models_listing_bounded(
                || async { std::future::pending::<Result<Arc<ModelsListing>, String>>().await },
                Duration::from_secs(2),
            )
            .await
            .expect("warm poll answers stale, never the cold verdict")
            .expect("warm stale listing is the landed success");
        assert_eq!(warm.entries.len(), 1);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "stale answer inside the cold bound: {:?}",
            started.elapsed()
        );
    }

    /// Wave 120 batch B (the wave-119 deferred admin
    /// twin): admin payload polls had the warm stale
    /// answer at the 2s wait bound but no cold bound, so
    /// a first dashboard/status/metrics poll after a
    /// restart — no landed payload to answer stale —
    /// hung for the whole flight compute short of the
    /// 60s cap (then panicked into a 500), exactly the
    /// assignment/models shape wave 119 bounded. A cold
    /// admin poll now answers the retryable cold verdict
    /// at the same cold bound while the flight keeps
    /// owning the compute; a warm poll still answers the
    /// landed payload stale, never the cold verdict.
    #[tokio::test]
    async fn cold_admin_poll_bounded_wave120() {
        let stub = StubBackend::new(vec![]);
        let state = state_with_stub(&stub).await;
        let started = Instant::now();
        let cold = tokio::time::timeout(
            Duration::from_secs(6),
            state.admin_payload(AdminSurface::Combos, || async {
                std::future::pending::<Result<Arc<SerializedPayload>, AdminPayloadError>>().await
            }),
        )
        .await
        .expect("cold admin poll answers at the cold bound, not the 60s compute cap");
        assert!(
            matches!(cold, Err(AdminPayloadError::ColdComputing)),
            "cold wedged admin compute answers the retryable cold verdict: {cold:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(6),
            "cold bound fires: {:?}",
            started.elapsed()
        );
        // Warm: a landed payload answers stale inside
        // the bound even when the recompute wedges.
        let landed = state
            .admin_payload(AdminSurface::Status, || async {
                Ok(Arc::new(SerializedPayload::new(
                    serde_json::json!({ "n": 1 }),
                )))
            })
            .await
            .expect("admin payload lands");
        assert!(landed.body.starts_with(b"{"));
        let started = Instant::now();
        let warm = tokio::time::timeout(
            Duration::from_secs(6),
            state.admin_payload(AdminSurface::Status, || async {
                std::future::pending::<Result<Arc<SerializedPayload>, AdminPayloadError>>().await
            }),
        )
        .await
        .expect("warm admin poll answers stale inside the bound")
        .expect("warm poll answers stale, never the cold verdict");
        assert_eq!(warm.body, landed.body);
        assert!(
            started.elapsed() < Duration::from_secs(6),
            "stale answer inside the cold bound: {:?}",
            started.elapsed()
        );
    }

    /// Wave 121 batch B (the wave-119/120 cold-poll
    /// twin on the storage-flight polls): totals/costs/
    /// daily are dashboard polls outside the admin
    /// payload flights, and their cold claimer kept the
    /// 10s storage bound, then answered a terminal 500
    /// `persistence_failed` for a scan that was merely
    /// still computing behind a wedged lock, while herd
    /// waiters degraded at 2s into the same 500. The
    /// cold claimer now answers at the settled 4s cold
    /// bound with the still-computing verdict the
    /// handlers map to retryable 503 + Retry-After; the
    /// flight keeps owning the scan.
    #[tokio::test]
    async fn cold_costs_poll_bounded_wave121() {
        let stub = StubBackend::new(vec![]);
        stub.hang_costs.store(true, Ordering::Relaxed);
        let state = state_with_stub(&stub).await;
        let started = Instant::now();
        let err = tokio::time::timeout(Duration::from_secs(6), state.costs_cached())
            .await
            .expect("cold costs poll answers at the cold bound, not the 10s storage bound")
            .expect_err("wedged cold scan answers the still-computing verdict");
        assert!(
            format!("{err}").contains("timed out"),
            "still-computing verdict names the bound: {err}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(6),
            "cold bound fires: {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn catalog_identity_change_invalidates_assignment_ttl_wave95() {
        // Wave 95 batch B: a catalog/discovery landing
        // that changed routing identity purged the prompt
        // cache but left the assignment TTL payload
        // answering from before the landing. The identity
        // hook now bumps the assignment generation, so
        // the next poll recomputes inside the TTL
        // (since wave 148 batch B every applied pass
        // bumps; see the tier-only twin below).
        let stub = StubBackend::new(vec![]);
        let state = state_with_stub(&stub).await;
        let computes = Arc::new(AtomicUsize::new(0));
        let compute = |computes: Arc<AtomicUsize>| {
            move || {
                let computes = computes.clone();
                async move {
                    let n = computes.fetch_add(1, Ordering::Relaxed) + 1;
                    Ok(Arc::new(AssignmentPayload::new(
                        serde_json::json!({ "n": n }),
                    )))
                }
            }
        };
        let first = state
            .assignment_payload(compute(computes.clone()))
            .await
            .expect("assignment payload lands");
        assert_eq!(first.value["n"], 1);
        // Pre-serialized body is the same payload (wave 97
        // batch B): polls answer these bytes verbatim.
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&first.body).unwrap(),
            first.value
        );
        // Identity-preserving pass: since wave 148
        // batch B every applied pass bumps the
        // generation (advertised metadata the
        // fingerprint excludes still changed what
        // assignment states), so the payload
        // recomputes; only the prompt-cache purge
        // stays identity-gated.
        let before = state.registry.identity_fingerprint();
        state.purge_cache_on_identity_change(&before);
        let second = state
            .assignment_payload(compute(computes.clone()))
            .await
            .expect("assignment payload lands");
        assert_eq!(second.value["n"], 2, "applied pass invalidates the TTL");
        // Catalog landing registers a provider: identity
        // moves, the landed payload must not answer.
        let before = state.registry.identity_fingerprint();
        let rp = vibe_router_storage::RuntimeProvider {
            id: "cat95".into(),
            display_name: None,
            base_url: "https://93.184.216.50/v1".into(),
            format: None,
            auth_scheme: None,
            auth_secret: None,
            api_keys: Vec::new(),
            key_strategy: None,
            headers: Vec::new(),
            models: vec![vibe_router_storage::RuntimeModel {
                id: "m1".into(),
                name: None,
                context: None,
                max_output: None,
                effort_levels: None,
                supports_tools: None,
                supports_vision: None,
                free: None,
                price_micros: None,
                tier: None,
                quality_score: None,
                quality_source: None,
                capabilities: Vec::new(),
            }],
            passthrough: false,
            billing: None,
            data_policy: None,
            enabled: Some(true),
            last_health_check: None,
        };
        state
            .registry
            .set_runtime_provider(vibe_router_providers::build_provider(
                &provider_from_runtime(&rp),
            ));
        state.purge_cache_on_identity_change(&before);
        let third = state
            .assignment_payload(compute(computes.clone()))
            .await
            .expect("assignment payload lands");
        assert_eq!(
            third.value["n"], 3,
            "catalog identity change invalidates the assignment TTL cache"
        );
        assert_eq!(computes.load(Ordering::Relaxed), 3);
    }

    #[tokio::test]
    async fn catalog_tier_only_change_invalidates_assignment_ttl_wave148() {
        // Wave 148 batch B (upstream instability): the
        // feed dropping a model's stated tier (tier
        // coverage 22 -> fewer while the model stays)
        // does not move the routing-identity
        // fingerprint - tier/score are excluded
        // auto-ordering inputs - so the sync hook kept
        // the assignment/models TTL payload answering
        // the stale tier claim inside the TTL, and
        // stale-serving under saturation could extend
        // it well past. An applied catalog/discovery
        // pass now always bumps the assignment
        // generation (the prompt cache still purges
        // only on identity change), so the next poll
        // recomputes from the feed as applied.
        let stub = StubBackend::new(vec![]);
        let state = state_with_stub(&stub).await;
        let provider_with_tier = |tier: Option<&str>| {
            let rp = vibe_router_storage::RuntimeProvider {
                id: "cat148".into(),
                display_name: None,
                base_url: "https://93.184.216.50/v1".into(),
                format: None,
                auth_scheme: None,
                auth_secret: None,
                api_keys: Vec::new(),
                key_strategy: None,
                headers: Vec::new(),
                models: vec![vibe_router_storage::RuntimeModel {
                    id: "m1".into(),
                    name: None,
                    context: None,
                    max_output: None,
                    effort_levels: None,
                    supports_tools: None,
                    supports_vision: None,
                    free: None,
                    price_micros: None,
                    tier: tier.map(str::to_string),
                    quality_score: tier.map(|_| 0.9),
                    quality_source: tier.map(|_| "radar".to_string()),
                    capabilities: Vec::new(),
                }],
                passthrough: false,
                billing: None,
                data_policy: None,
                enabled: Some(true),
                last_health_check: None,
            };
            vibe_router_providers::build_provider(&provider_from_runtime(&rp))
        };
        state
            .registry
            .set_runtime_provider(provider_with_tier(Some("strong")));
        let computes = Arc::new(AtomicUsize::new(0));
        let compute = |computes: Arc<AtomicUsize>| {
            move || {
                let computes = computes.clone();
                async move {
                    let n = computes.fetch_add(1, Ordering::Relaxed) + 1;
                    Ok(Arc::new(AssignmentPayload::new(
                        serde_json::json!({ "n": n }),
                    )))
                }
            }
        };
        let first = state
            .assignment_payload(compute(computes.clone()))
            .await
            .expect("assignment payload lands");
        assert_eq!(first.value["n"], 1);
        // The feed stops stating the tier: identity
        // fingerprint unchanged, advertised metadata
        // changed.
        let before = state.registry.identity_fingerprint();
        state
            .registry
            .set_runtime_provider(provider_with_tier(None));
        assert_eq!(
            before,
            state.registry.identity_fingerprint(),
            "tier-only change is not a routing-identity change"
        );
        state.purge_cache_on_identity_change(&before);
        let second = state
            .assignment_payload(compute(computes.clone()))
            .await
            .expect("assignment payload lands");
        assert_eq!(
            second.value["n"], 2,
            "tier-only catalog change must not serve the stale TTL payload"
        );
    }

    #[tokio::test]
    async fn daily_scan_gate_serializes_distinct_keys_wave93() {
        // Distinct-day flights queue on the one-scan
        // gate instead of piling scans on the connection
        // mutex: with the permit held, a daily read
        // degrades at its caller bound; released, it
        // answers.
        let stub = StubBackend::new(vec![]);
        let state = state_with_stub(&stub).await;
        let permit = state
            .daily_scan_gate
            .clone()
            .acquire_owned()
            .await
            .expect("gate permit");
        let today = utc_day_start(now_unix_secs());
        let degraded = state
            .daily_usage_cached_bounded(7, today, Duration::from_millis(200))
            .await;
        assert!(degraded.is_err(), "queued scan degrades at the bound");
        drop(permit);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if state
                .daily_usage_cached_bounded(7, today, Duration::from_secs(5))
                .await
                .is_ok()
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "daily answers after gate release"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    #[tokio::test]
    async fn daily_scan_queued_past_flight_cap_runs_nothing_wave115() {
        // Wave 115 batch B: the daily fetch took its
        // scan deadline only after acquiring the
        // one-scan gate, then flushed on the flush's
        // own 60s bound, so a fetch queued on the gate
        // past the flight cap still flushed and ran
        // its obsolete scan when the gate freed —
        // holding the permit beside the fresh
        // re-claim for a flight the supervisor had
        // abandoned. The deadline now starts at fetch
        // start and the flush spends only what
        // remains: past it, nothing queues.
        use vibe_router_storage::{
            ComboStore, ProviderStore, RuntimeCombo, RuntimeProvider, StorageResult, StoredUsage,
            UsageStore,
        };
        struct RecordingStore {
            daily_calls: Arc<AtomicUsize>,
        }
        fn unused<T>() -> StorageResult<T> {
            Err(vibe_router_storage::StorageError::Backend("unused".into()))
        }
        impl UsageStore for RecordingStore {
            fn append(&self, _r: UsageRecord) {}
            fn recent(&self, _l: u32) -> StorageResult<Vec<StoredUsage>> {
                unused()
            }
            fn recent_by_request_id(&self, _id: &str, _l: u32) -> StorageResult<Vec<StoredUsage>> {
                unused()
            }
            fn recent_by_trace_id(&self, _id: &str, _l: u32) -> StorageResult<Vec<StoredUsage>> {
                unused()
            }
            fn recent_by_tags(&self, _t: &[String], _l: u32) -> StorageResult<Vec<StoredUsage>> {
                unused()
            }
            fn export_range(
                &self,
                _f: Option<i64>,
                _t: Option<i64>,
                _l: u32,
            ) -> StorageResult<Vec<StoredUsage>> {
                unused()
            }
            fn totals(&self) -> StorageResult<Totals> {
                unused()
            }
            fn daily_usage(&self, _f: i64, _t: i64) -> StorageResult<Vec<DailyUsage>> {
                self.daily_calls.fetch_add(1, Ordering::Relaxed);
                Ok(Vec::new())
            }
        }
        impl ProviderStore for RecordingStore {
            fn list_providers(&self) -> StorageResult<Vec<RuntimeProvider>> {
                unused()
            }
            fn upsert_provider(&self, _p: &RuntimeProvider) -> StorageResult<()> {
                unused()
            }
            fn delete_provider(&self, _id: &str) -> StorageResult<bool> {
                unused()
            }
        }
        impl ComboStore for RecordingStore {
            fn list_combos(&self) -> StorageResult<Vec<RuntimeCombo>> {
                unused()
            }
            fn upsert_combo(&self, _c: &RuntimeCombo) -> StorageResult<()> {
                unused()
            }
            fn delete_combo(&self, _n: &str) -> StorageResult<bool> {
                unused()
            }
        }
        let daily_calls = Arc::new(AtomicUsize::new(0));
        let stub = StubBackend::new(vec![]);
        let mut state = AppState::build(
            &{
                let mut cfg = AppConfig::minimal();
                cfg.storage.sqlite_path = String::new();
                cfg.server.auto_discover_proxies = false;
                cfg
            },
            None,
        )
        .await
        .expect("state builds");
        state.backend = stub.as_backend();
        state.store = Arc::new(RecordingStore {
            daily_calls: daily_calls.clone(),
        });
        let today = utc_day_start(now_unix_secs());
        // Shrink this key's flight cap so the gate
        // queue outlives it inside the test.
        {
            let mut caches = state.daily_caches.lock();
            caches.cache_for(7, today);
            caches
                .entries
                .get_mut(&(7, today))
                .expect("daily cache minted")
                .0
                .flight_cap = Duration::from_millis(300);
        }
        let state = Arc::new(state);
        let permit = state
            .daily_scan_gate
            .clone()
            .acquire_owned()
            .await
            .expect("gate permit");
        let read_state = state.clone();
        let read = tokio::spawn(async move {
            read_state
                .daily_usage_cached_bounded(7, today, Duration::from_secs(5))
                .await
        });
        // Past the flight cap: the supervisor abandons
        // the queued fetch and the claimer answers the
        // cap error while the gate is still held.
        let answered = tokio::time::timeout(Duration::from_secs(5), read)
            .await
            .expect("claimer answers at the flight cap")
            .expect("read task");
        assert!(answered.is_err(), "abandoned flight errors: {answered:?}");
        // Free the gate: the abandoned fetch wakes,
        // sees its deadline already past, and must
        // neither flush-scan nor hold the permit.
        drop(permit);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            daily_calls.load(Ordering::Relaxed),
            0,
            "scan queued past the flight cap ran no obsolete work"
        );
        assert!(
            state.daily_scan_gate.clone().try_acquire_owned().is_ok(),
            "gate permit returned by the abandoned fetch"
        );
    }

    #[tokio::test]
    async fn readiness_cache_single_flight_and_false_red_grace_wave92() {
        // Wave 92 batch B: every probe pinged storage
        // itself, so a herd contended the ping connection
        // and a busy-store ping false-red readiness. One
        // claimer pings per TTL window; a failing ping
        // inside the grace after a success still answers
        // ready, and red once the grace expires.
        let cache = Arc::new(ReadinessCache::new());
        let pings = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..16 {
            let cache = cache.clone();
            let pings = pings.clone();
            handles.push(tokio::spawn(async move {
                cache
                    .storage_ok(Duration::from_secs(2), move || {
                        let pings = pings.clone();
                        async move {
                            pings.fetch_add(1, Ordering::Relaxed);
                            tokio::time::sleep(Duration::from_millis(50)).await;
                            true
                        }
                    })
                    .await
            }));
        }
        for handle in handles {
            assert!(handle.await.unwrap(), "herd shares the ok verdict");
        }
        assert_eq!(pings.load(Ordering::Relaxed), 1, "one ping for the herd");
        // Expire the verdict TTL but stay inside the
        // grace: a failing ping still answers ready.
        cache.inner.lock().verdict = Some((Instant::now() - Duration::from_secs(2), true));
        let ok = cache
            .storage_ok(Duration::from_secs(2), || async { false })
            .await;
        assert!(ok, "false-red grace after a recent success");
        // Grace expired: the failing verdict stands.
        {
            let mut inner = cache.inner.lock();
            inner.verdict = Some((Instant::now() - Duration::from_secs(2), false));
            inner.last_ok = Some(Instant::now() - READINESS_OK_GRACE - Duration::from_secs(1));
        }
        let ok = cache
            .storage_ok(Duration::from_secs(2), || async { false })
            .await;
        assert!(!ok, "sustained storage failure flips red");
    }

    #[tokio::test]
    async fn readiness_standing_verdict_age_capped_wave94() {
        // Wave 94 batch B (audit #6): a waiter joining a
        // readiness flight answered the standing verdict
        // however old it was — after a quiet period the
        // first probe's concurrent twin read a verdict
        // from before the quiet period (ready, from when
        // storage was last seen healthy) while the fresh
        // ping was still running. A standing verdict past
        // the age cap no longer answers; the waiter waits
        // (bounded) for the flight's fresh verdict.
        let cache = Arc::new(ReadinessCache::new());
        {
            let mut inner = cache.inner.lock();
            inner.verdict = Some((Instant::now() - Duration::from_secs(3600), true));
            inner.last_ok = Some(Instant::now() - Duration::from_secs(3600));
        }
        let claimer = {
            let cache = cache.clone();
            tokio::spawn(async move {
                cache
                    .storage_ok(Duration::from_secs(2), || async {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        false
                    })
                    .await
            })
        };
        // Let the claimer take the flight, then join as a
        // waiter: the hour-old standing verdict must not
        // answer ready.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let waiter = cache
            .storage_ok(Duration::from_secs(2), || async { true })
            .await;
        assert!(!waiter, "waiter reads the fresh verdict, not the stale one");
        assert!(!claimer.await.unwrap());
    }

    #[tokio::test]
    async fn readiness_hung_ping_flight_owns_work_no_pile_wave105() {
        // Wave 105 batch B: the readiness claimer timed
        // out its ping and cleared the flight, but the
        // ping's blocking-pool task cannot be cancelled
        // (queued behind a saturated pool / wedged
        // connection mutex it runs whenever it runs).
        // Every probe past the 1s verdict TTL claimed
        // and queued another ping task behind the same
        // saturation — an unbounded pile of stale pings
        // that then occupied the pool ahead of fresh
        // storage scans on recovery. The flight owns the
        // ping past the claimer bound now: probes answer
        // the standing verdict (or bounded false) and no
        // second ping starts until the first lands.
        let cache = Arc::new(ReadinessCache::new());
        let pings = Arc::new(AtomicUsize::new(0));
        let released = Arc::new(AtomicBool::new(false));
        let ping = {
            let pings = pings.clone();
            let released = released.clone();
            move || {
                let pings = pings.clone();
                let released = released.clone();
                async move {
                    pings.fetch_add(1, Ordering::Relaxed);
                    while !released.load(Ordering::Relaxed) {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    true
                }
            }
        };
        // Claimer: ping hangs, probe answers bounded.
        let ok = tokio::time::timeout(
            Duration::from_secs(5),
            cache.storage_ok(Duration::from_millis(50), ping.clone()),
        )
        .await
        .expect("claimer answers bounded");
        assert!(!ok, "hung ping answers not-ready");
        assert_eq!(pings.load(Ordering::Relaxed), 1);
        // Expire the verdict TTL: the next probe must
        // not queue a second ping behind the hung one.
        cache.inner.lock().verdict = Some((Instant::now() - Duration::from_secs(2), false));
        let ok = tokio::time::timeout(
            Duration::from_secs(5),
            cache.storage_ok(Duration::from_millis(50), ping.clone()),
        )
        .await
        .expect("second probe answers bounded");
        assert!(!ok);
        assert_eq!(
            pings.load(Ordering::Relaxed),
            1,
            "hung ping piles no duplicate behind it"
        );
        // The ping lands: its verdict publishes and the
        // next probe reads it without a new ping.
        released.store(true, Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(100)).await;
        let ok = cache.storage_ok(Duration::from_millis(50), ping).await;
        assert!(ok, "landed ping verdict answers");
        assert_eq!(pings.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn readiness_wedged_ping_flight_cap_recovers_wave107() {
        // Wave 107 batch B: the readiness flight was the
        // last uncapped flight (storage wave 102, payload
        // wave 105). A ping wedged outright (stat/query
        // parked on a hung filesystem, blocking task
        // queued behind a saturated pool that never
        // drains) held the flight forever: every later
        // probe answered the standing/bounded false and
        // no fresh ping ever started, so readiness stayed
        // red even after storage healed. Past the flight
        // cap the supervisor abandons the ping as a
        // failing verdict (counted against the abandoned
        // pile bound) and a later probe re-pings.
        let mut cache = ReadinessCache::new();
        cache.flight_cap = Duration::from_millis(100);
        let cache = Arc::new(cache);
        let pings = Arc::new(AtomicUsize::new(0));
        let released = Arc::new(AtomicBool::new(false));
        let wedged = {
            let pings = pings.clone();
            let released = released.clone();
            move || {
                let pings = pings.clone();
                let released = released.clone();
                async move {
                    pings.fetch_add(1, Ordering::Relaxed);
                    while !released.load(Ordering::Relaxed) {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    // The abandoned ping eventually lands
                    // false; it must not overwrite the
                    // recovery verdict below.
                    false
                }
            }
        };
        let ok = cache.storage_ok(Duration::from_millis(50), wedged).await;
        assert!(!ok, "wedged ping answers not-ready bounded");
        // Let the flight cap abandon the wedged ping,
        // then expire the verdict TTL.
        tokio::time::sleep(Duration::from_millis(250)).await;
        cache.inner.lock().verdict = Some((Instant::now() - Duration::from_secs(2), false));
        let healthy = {
            let pings = pings.clone();
            move || {
                let pings = pings.clone();
                async move {
                    pings.fetch_add(1, Ordering::Relaxed);
                    true
                }
            }
        };
        let ok = tokio::time::timeout(
            Duration::from_secs(5),
            cache.storage_ok(Duration::from_secs(2), healthy),
        )
        .await
        .expect("recovery probe answers bounded");
        assert!(ok, "probe after cap abandonment re-pings and recovers");
        assert_eq!(pings.load(Ordering::Relaxed), 2, "one recovery ping");
        // The abandoned ping landing late must not
        // overwrite the recovery verdict.
        released.store(true, Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            matches!(cache.inner.lock().verdict, Some((_, true))),
            "late abandoned verdict discarded, recovery verdict stands"
        );
    }

    #[tokio::test]
    async fn daily_cache_eviction_never_drops_active_flight_wave92() {
        // Wave 92 batch B: at 32 keys the daily-cache map
        // cleared wholesale, including caches with an
        // active flight — the next same-key caller minted
        // a fresh cache and duplicated the running scan.
        // Eviction is idle-LRU now and never drops a
        // mid-flight cache.
        let today = 1_800_000_000i64;
        let mut caches = DailyCaches::new();
        let active = caches.cache_for(7, today);
        for days in 1..=MAX_DAILY_CACHES as u32 {
            if days != 7 {
                caches.cache_for(days, today);
            }
        }
        assert_eq!(caches.entries.len(), MAX_DAILY_CACHES);
        // Start a flight on the day-7 cache and hold it.
        let released = Arc::new(AtomicBool::new(false));
        let flight_cache = active.clone();
        let flight_released = released.clone();
        let flight = tokio::spawn(async move {
            flight_cache
                .get_or_fetch(
                    (),
                    Duration::from_secs(10),
                    Duration::from_secs(30),
                    "timed out".to_string(),
                    false,
                    move || {
                        let released = flight_released.clone();
                        async move {
                            while !released.load(Ordering::Relaxed) {
                                tokio::time::sleep(Duration::from_millis(5)).await;
                            }
                            Ok(Vec::new())
                        }
                    },
                )
                .await
        });
        while !active.has_active_flight() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // A new key at the bound evicts an idle LRU entry,
        // not the active flight; the same key still
        // resolves to the very same cache.
        caches.cache_for(366, today);
        assert_eq!(caches.entries.len(), MAX_DAILY_CACHES);
        let again = caches.cache_for(7, today);
        assert!(
            Arc::ptr_eq(&active.shared, &again.shared),
            "active-flight cache survived eviction"
        );
        // A new UTC day drops idle yesterday entries but
        // keeps the active flight until it lands.
        caches.cache_for(7, today + 86_400);
        assert!(
            caches.entries.contains_key(&(7, today)),
            "yesterday's active flight kept"
        );
        released.store(true, Ordering::Relaxed);
        flight.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn flight_owns_work_after_claimer_timeout_wave91() {
        // Wave 91 batch B: a claimer timeout abandoned the
        // fetch future, but its spawn_blocking scan kept
        // running detached; clearing the flight let the next
        // caller pile a second, obsolete scan behind the
        // connection mutex. The flight owns the work now:
        // until the barrier releases, no second fetch starts,
        // waiters get the stale snapshot (not a 500), and the
        // detached completion lands the fresh snapshot.
        let cache = Arc::new(FlightCache::<u64, ()>::new());
        let stale_at = Instant::now()
            .checked_sub(Duration::from_secs(60))
            .expect("monotonic clock");
        cache.shared.inner.lock().snapshot = Some((stale_at, (), 7, false));
        let calls = Arc::new(AtomicUsize::new(0));
        let released = Arc::new(AtomicBool::new(false));
        let fetch = {
            let calls = calls.clone();
            let released = released.clone();
            move || {
                let calls = calls.clone();
                let released = released.clone();
                async move {
                    calls.fetch_add(1, Ordering::Relaxed);
                    while !released.load(Ordering::Relaxed) {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    Ok(9)
                }
            }
        };
        let claimer = cache
            .get_or_fetch(
                (),
                Duration::from_secs(10),
                Duration::from_millis(100),
                "timed out".to_string(),
                false,
                fetch.clone(),
            )
            .await
            .expect("claimer timeout serves stale");
        assert_eq!(claimer, 7);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        // The waiter's own bound covers the release
        // below (wave 93 batch B: waiter bound is the
        // caller's bound, no slack past it).
        let waiter = {
            let cache = cache.clone();
            tokio::spawn(async move {
                cache
                    .get_or_fetch(
                        (),
                        Duration::from_secs(10),
                        Duration::from_secs(2),
                        "timed out".to_string(),
                        false,
                        fetch,
                    )
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert_eq!(
            calls.load(Ordering::Relaxed),
            1,
            "no obsolete second scan while the flight owns the work"
        );
        released.store(true, Ordering::Relaxed);
        assert_eq!(
            waiter.await.unwrap().expect("waiter gets a snapshot"),
            9,
            "detached completion lands fresh for the waiter"
        );
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn flight_claimer_serves_stale_at_waiter_bound_wave99() {
        // Wave 99 batch B: with a stale snapshot standing
        // (costs/totals/daily past their TTL), waiters
        // degraded to stale at the 2s waiter bound but
        // the claimer - an arbitrary first dashboard
        // poll - waited its full 10s caller bound for
        // the same scan, hanging that poll (and the
        // status load riding it) while every twin behind
        // it answered stale in 2s. The claimer now caps
        // at the waiter bound when stale stands; the
        // flight still owns the scan and lands fresh for
        // the next poll. Cold (no stale) keeps the
        // caller bound: there is no honest answer to
        // degrade to.
        let cache = Arc::new(FlightCache::<u64, ()>::new());
        let stale_at = Instant::now()
            .checked_sub(Duration::from_secs(60))
            .expect("monotonic clock");
        cache.shared.inner.lock().snapshot = Some((stale_at, (), 7, false));
        let calls = Arc::new(AtomicUsize::new(0));
        let released = Arc::new(AtomicBool::new(false));
        let fetch = {
            let calls = calls.clone();
            let released = released.clone();
            move || {
                let calls = calls.clone();
                let released = released.clone();
                async move {
                    calls.fetch_add(1, Ordering::Relaxed);
                    while !released.load(Ordering::Relaxed) {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    Ok(9)
                }
            }
        };
        let claimer = tokio::time::timeout(
            Duration::from_secs(5),
            cache.get_or_fetch(
                (),
                Duration::from_secs(10),
                Duration::from_secs(30),
                "timed out".to_string(),
                false,
                fetch.clone(),
            ),
        )
        .await
        .expect("claimer answers at the waiter bound, not its 30s caller bound")
        .expect("claimer serves stale");
        assert_eq!(claimer, 7);
        assert_eq!(calls.load(Ordering::Relaxed), 1, "one scan for the flight");
        released.store(true, Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(100)).await;
        let fresh = cache
            .get_or_fetch(
                (),
                Duration::from_secs(10),
                Duration::from_secs(30),
                "timed out".to_string(),
                false,
                fetch,
            )
            .await
            .expect("landed snapshot serves");
        assert_eq!(fresh, 9, "detached completion landed fresh");
        assert_eq!(calls.load(Ordering::Relaxed), 1, "no duplicate scan");
    }

    #[tokio::test]
    async fn seeded_snapshot_error_backoff_wave100() {
        // Wave 100 batch B: a seeded snapshot re-stamped
        // on refresh failure kept seeded=true and cleared
        // the error, so every sequential poll claimed a
        // fresh scan of a failing store with no backoff.
        let cache = Arc::new(FlightCache::<u64, ()>::new());
        cache.seed_stale((), 7, Duration::ZERO);
        let calls = Arc::new(AtomicUsize::new(0));
        for _ in 0..3 {
            let calls = calls.clone();
            let value = cache
                .get_or_fetch(
                    (),
                    Duration::from_secs(10),
                    Duration::from_secs(2),
                    "timed out".to_string(),
                    true,
                    move || {
                        let calls = calls.clone();
                        async move {
                            calls.fetch_add(1, Ordering::Relaxed);
                            Err(StorageReadError::Failed("store down".to_string()))
                        }
                    },
                )
                .await
                .expect("seed serves stale");
            assert_eq!(value, 7);
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        assert_eq!(calls.load(Ordering::Relaxed), 1, "one scan inside backoff");
    }

    #[tokio::test]
    async fn flight_cap_abandons_wedged_fetch_wave102() {
        // Wave 102 batch B: caller/waiter bounds never
        // bounded the flight-owned fetch itself, so one
        // hung scan held the flight forever - every
        // later poll degraded at its bound, stale never
        // refreshed, even after the store recovered.
        // The supervisor now abandons a fetch past the
        // flight cap as a flight error (stale re-stamps
        // here), and the next poll past the TTL
        // re-claims and lands fresh.
        let mut cache = FlightCache::<u64, ()>::new();
        cache.flight_cap = Duration::from_millis(300);
        let cache = Arc::new(cache);
        let stale_at = Instant::now()
            .checked_sub(Duration::from_secs(60))
            .expect("monotonic clock");
        cache.shared.inner.lock().snapshot = Some((stale_at, (), 7, false));
        let calls = Arc::new(AtomicUsize::new(0));
        let fetch = {
            let calls = calls.clone();
            move || {
                let calls = calls.clone();
                async move {
                    if calls.fetch_add(1, Ordering::Relaxed) == 0 {
                        // First scan wedges outright.
                        std::future::pending::<()>().await;
                        unreachable!()
                    } else {
                        Ok(9)
                    }
                }
            }
        };
        let claimer = cache
            .get_or_fetch(
                (),
                Duration::from_millis(10),
                Duration::from_millis(100),
                "timed out".to_string(),
                false,
                fetch.clone(),
            )
            .await
            .expect("claimer timeout serves stale");
        assert_eq!(claimer, 7);
        // Past the cap the flight must clear (pre-fix it
        // held forever), re-stamping the stale snapshot.
        let deadline = Instant::now() + Duration::from_secs(5);
        while cache.shared.inner.lock().flight.is_some() {
            assert!(Instant::now() < deadline, "wedged flight never abandoned");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // Past the re-stamp TTL the next poll re-claims
        // and the recovered store lands fresh.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let fresh = tokio::time::timeout(
            Duration::from_secs(5),
            cache.get_or_fetch(
                (),
                Duration::from_millis(10),
                Duration::from_secs(2),
                "timed out".to_string(),
                false,
                fetch,
            ),
        )
        .await
        .expect("re-claim answers inside its bound")
        .expect("recovered store lands fresh");
        assert_eq!(fresh, 9);
        assert_eq!(
            calls.load(Ordering::Relaxed),
            2,
            "one wedged scan, one recovery"
        );
    }

    #[tokio::test]
    async fn flight_cap_abandonment_retryable_wave123() {
        // Wave 123 batch B: a cold flight abandoned at
        // the cap (wedged scan, wave 102) landed as a
        // Failed verdict, so the claimer still waiting
        // when it landed — and every poll inside the
        // error backoff it armed — answered terminal
        // 500 `persistence_failed`, while the poll that
        // timed out ahead of the landing answered the
        // retryable still-computing 503 for the same
        // wedged store (the wave-121/122 verdict class
        // inside the flight itself). Cap abandonment
        // is still-computing; the backoff still arms.
        let mut cache = FlightCache::<u64, ()>::new();
        cache.flight_cap = Duration::from_millis(200);
        let cache = Arc::new(cache);
        let fetch = || async {
            std::future::pending::<()>().await;
            unreachable!()
        };
        let err = tokio::time::timeout(
            Duration::from_secs(5),
            cache.get_or_fetch(
                (),
                Duration::from_secs(10),
                Duration::from_secs(5),
                "timed out".to_string(),
                false,
                fetch,
            ),
        )
        .await
        .expect("claimer answers when the cap abandons the flight")
        .expect_err("wedged cold scan answers an error verdict");
        assert!(
            matches!(err, StorageReadError::StillComputing(_)),
            "cap abandonment is retryable, not a storage failure: {err:?}"
        );
        // Inside the armed backoff the standing verdict
        // is the same retryable one, with no re-fetch.
        let err = cache
            .get_or_fetch(
                (),
                Duration::from_secs(10),
                Duration::from_secs(5),
                "timed out".to_string(),
                false,
                || async { Ok(9) },
            )
            .await
            .expect_err("backoff verdict stands");
        assert!(
            matches!(err, StorageReadError::StillComputing(_)),
            "backoff verdict is retryable: {err:?}"
        );
    }

    #[tokio::test]
    async fn flight_cap_abandoned_pile_bounded_wave103() {
        // Wave 103 batch B: the wave-102 flight cap
        // abandons a wedged scan as an error and a later
        // poll re-claims, but nothing bounded how many
        // abandoned scans could pile up behind the same
        // connection mutex / writer flush: every TTL /
        // backoff expiry queued another duplicate scan,
        // exhausting the blocking pool under a wedged
        // store and serializing obsolete scans ahead of
        // fresh reads on recovery. One recovery re-claim
        // beside the first abandoned scan stays (wave
        // 102); a third claim waits until an abandoned
        // scan actually completes.
        let mut cache = FlightCache::<u64, ()>::new();
        cache.flight_cap = Duration::from_millis(200);
        let cache = Arc::new(cache);
        let stale_at = Instant::now()
            .checked_sub(Duration::from_secs(60))
            .expect("monotonic clock");
        cache.shared.inner.lock().snapshot = Some((stale_at, (), 7, false));
        let calls = Arc::new(AtomicUsize::new(0));
        let released = Arc::new(AtomicBool::new(false));
        let fetch = {
            let calls = calls.clone();
            let released = released.clone();
            move || {
                let calls = calls.clone();
                let released = released.clone();
                async move {
                    if calls.fetch_add(1, Ordering::Relaxed) < 2 {
                        while !released.load(Ordering::Relaxed) {
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                        Ok(8)
                    } else {
                        Ok(9)
                    }
                }
            }
        };
        // Two wedged scans, each cap-abandoned in turn.
        for expected_calls in 1..=2 {
            let value = cache
                .get_or_fetch(
                    (),
                    Duration::from_millis(10),
                    Duration::from_millis(50),
                    "timed out".to_string(),
                    false,
                    fetch.clone(),
                )
                .await
                .expect("stale stands");
            assert_eq!(value, 7);
            let deadline = Instant::now() + Duration::from_secs(5);
            while cache.shared.inner.lock().flight.is_some() {
                assert!(Instant::now() < deadline, "flight cap abandons");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(calls.load(Ordering::Relaxed), expected_calls);
            // Past the re-stamp TTL, as a later poll sees it.
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // Third poll: both abandoned scans still run, so
        // no third duplicate may claim; stale answers.
        let value = tokio::time::timeout(
            Duration::from_secs(5),
            cache.get_or_fetch(
                (),
                Duration::from_millis(10),
                Duration::from_millis(50),
                "timed out".to_string(),
                false,
                fetch.clone(),
            ),
        )
        .await
        .expect("bounded degrade")
        .expect("stale stands");
        assert_eq!(value, 7);
        assert_eq!(
            calls.load(Ordering::Relaxed),
            2,
            "abandoned scans pile no further duplicates"
        );
        // The wedged scans complete (store recovered):
        // the next poll may claim again and lands fresh.
        released.store(true, Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(100)).await;
        let fresh = tokio::time::timeout(
            Duration::from_secs(5),
            cache.get_or_fetch(
                (),
                Duration::from_millis(10),
                Duration::from_secs(2),
                "timed out".to_string(),
                false,
                fetch,
            ),
        )
        .await
        .expect("re-claim answers")
        .expect("fresh lands");
        assert_eq!(fresh, 9);
        assert_eq!(calls.load(Ordering::Relaxed), 3);
    }

    #[tokio::test]
    async fn payload_flight_panic_herd_bounded_wave100() {
        // Wave 100 batch B: deterministic compute panic
        // made every waiter re-claim serially (N computes
        // for N polls). One waiter re-claim is allowed;
        // the rest share the panic verdict.
        let flight = Arc::new(PayloadFlight::<Arc<serde_json::Value>>::new());
        let computes = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..16 {
            let flight = flight.clone();
            let computes = computes.clone();
            handles.push(tokio::spawn(async move {
                flight
                    .get_or_compute(move || {
                        let computes = computes.clone();
                        async move {
                            computes.fetch_add(1, Ordering::Relaxed);
                            tokio::time::sleep(Duration::from_millis(30)).await;
                            panic!("compute boom");
                        }
                    })
                    .await
            }));
        }
        for handle in handles {
            assert!(handle.await.is_err(), "panic verdict shared");
        }
        assert!(
            computes.load(Ordering::Relaxed) <= 2,
            "bounded computes: {}",
            computes.load(Ordering::Relaxed)
        );
    }

    #[tokio::test]
    async fn payload_flight_panic_herd_bounded_under_generation_churn_wave104() {
        // Wave 104 batch B: the wave-100 panic verdict was
        // keyed to the claimed generation, but health
        // records bump that generation constantly under
        // traffic, so every re-claim landed under a fresh
        // generation, reset the count, and the herd still
        // recomputed the panicking payload serially.
        let flight = Arc::new(PayloadFlight::<Arc<serde_json::Value>>::new());
        let computes = Arc::new(AtomicUsize::new(0));
        let generation = Arc::new(AtomicU64::new(0));
        let mut handles = Vec::new();
        for _ in 0..16 {
            let flight = flight.clone();
            let computes = computes.clone();
            let generation = generation.clone();
            handles.push(tokio::spawn(async move {
                flight
                    .get_or_compute_with_generation(
                        move || (generation.fetch_add(1, Ordering::Relaxed), 0, 0, false),
                        move || {
                            let computes = computes.clone();
                            async move {
                                computes.fetch_add(1, Ordering::Relaxed);
                                tokio::time::sleep(Duration::from_millis(30)).await;
                                panic!("compute boom");
                            }
                        },
                    )
                    .await
            }));
        }
        for handle in handles {
            assert!(handle.await.is_err(), "panic verdict shared");
        }
        assert!(
            computes.load(Ordering::Relaxed) <= 2,
            "bounded computes under generation churn: {}",
            computes.load(Ordering::Relaxed)
        );
    }

    #[tokio::test]
    async fn payload_flight_hung_compute_capped_and_pile_bounded_wave105() {
        // Wave 105 batch B: the payload flight had no
        // supervisor cap (the storage flights got one in
        // wave 102), so a compute that hangs outright
        // held the flight forever: cold polls waited
        // unbounded, warm polls answered the same stale
        // payload forever, and no poll could re-claim
        // after the cause healed. Past the cap the
        // compute is abandoned like a panic; abandoned
        // computes pile at most
        // MAX_ABANDONED_PAYLOAD_COMPUTES deep before new
        // claims stop until one actually completes.
        let flight = Arc::new(
            PayloadFlight::<Arc<serde_json::Value>>::with_ttl_wait_bound_cap(
                Duration::ZERO,
                Duration::from_millis(20),
                Duration::from_millis(100),
            ),
        );
        let computes = Arc::new(AtomicUsize::new(0));
        let released = Arc::new(AtomicBool::new(false));
        let hanging = {
            let computes = computes.clone();
            let released = released.clone();
            move || {
                let computes = computes.clone();
                let released = released.clone();
                async move {
                    computes.fetch_add(1, Ordering::Relaxed);
                    while !released.load(Ordering::Relaxed) {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    Arc::new(serde_json::json!(1))
                }
            }
        };
        // Two cold claimers in sequence: each compute
        // hangs, each caller is released by the cap
        // (shared panic verdict), never wedged.
        for round in 1..=2 {
            let caller = {
                let flight = flight.clone();
                let hanging = hanging.clone();
                tokio::spawn(async move { flight.get_or_compute(hanging).await })
            };
            let joined = tokio::time::timeout(Duration::from_secs(5), caller)
                .await
                .unwrap_or_else(|_| panic!("cold caller {round} wedged behind hung compute"));
            assert!(joined.is_err(), "cap abandonment answers like a panic");
            assert_eq!(computes.load(Ordering::Relaxed), round);
        }
        // At the abandoned bound a third caller starts
        // no new compute, even one that would land
        // instantly, and still answers bounded.
        let third = {
            let flight = flight.clone();
            let computes = computes.clone();
            tokio::spawn(async move {
                flight
                    .get_or_compute(move || {
                        let computes = computes.clone();
                        async move {
                            computes.fetch_add(1, Ordering::Relaxed);
                            Arc::new(serde_json::json!(7))
                        }
                    })
                    .await
            })
        };
        let joined = tokio::time::timeout(Duration::from_secs(5), third)
            .await
            .expect("blocked cold caller answers bounded");
        assert!(joined.is_err(), "no honest payload while computes wedge");
        assert_eq!(
            computes.load(Ordering::Relaxed),
            2,
            "abandoned computes pile no further duplicates"
        );
        // The wedged computes complete (cause healed):
        // the next poll may claim again and lands fresh.
        released.store(true, Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(100)).await;
        let fresh = tokio::time::timeout(
            Duration::from_secs(5),
            flight.get_or_compute(|| async { Arc::new(serde_json::json!(9)) }),
        )
        .await
        .expect("re-claim answers");
        assert_eq!(*fresh, serde_json::json!(9));
    }

    #[tokio::test]
    async fn payload_flight_hung_compute_stale_answers_and_recovers_wave105() {
        // Wave 105 batch B, warm side: with a landed
        // payload standing, polls answer it stale at the
        // wait bound while a compute hangs — but the
        // flight must still abandon at the cap so a
        // later poll re-claims, and at the abandoned
        // bound polls answer stale without spawning
        // another wedged compute.
        let flight = Arc::new(
            PayloadFlight::<Arc<serde_json::Value>>::with_ttl_wait_bound_cap(
                Duration::ZERO,
                Duration::from_millis(20),
                Duration::from_millis(100),
            ),
        );
        let landed = flight
            .get_or_compute(|| async { Arc::new(serde_json::json!(1)) })
            .await;
        assert_eq!(*landed, serde_json::json!(1));
        let computes = Arc::new(AtomicUsize::new(0));
        let released = Arc::new(AtomicBool::new(false));
        let hanging = {
            let computes = computes.clone();
            let released = released.clone();
            move || {
                let computes = computes.clone();
                let released = released.clone();
                async move {
                    computes.fetch_add(1, Ordering::Relaxed);
                    while !released.load(Ordering::Relaxed) {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    Arc::new(serde_json::json!(2))
                }
            }
        };
        for round in 1..=2 {
            let stale = tokio::time::timeout(
                Duration::from_secs(5),
                flight.get_or_compute(hanging.clone()),
            )
            .await
            .expect("warm poll answers bounded");
            assert_eq!(*stale, serde_json::json!(1), "stale payload answers");
            // Let the cap abandon this compute.
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert_eq!(computes.load(Ordering::Relaxed), round);
        }
        // Abandoned bound reached: stale answers with no
        // new compute started.
        let stale = tokio::time::timeout(
            Duration::from_secs(5),
            flight.get_or_compute(hanging.clone()),
        )
        .await
        .expect("warm poll answers bounded at the abandoned bound");
        assert_eq!(*stale, serde_json::json!(1));
        assert_eq!(
            computes.load(Ordering::Relaxed),
            2,
            "no third wedged compute spawns"
        );
        released.store(true, Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(100)).await;
        let fresh = tokio::time::timeout(
            Duration::from_secs(5),
            flight.get_or_compute(|| async { Arc::new(serde_json::json!(3)) }),
        )
        .await
        .expect("re-claim answers after abandoned computes land");
        assert_eq!(*fresh, serde_json::json!(3));
    }

    #[tokio::test]
    async fn admin_flight_stale_error_does_not_answer_wave100() {
        // Wave 100 batch B: last landed admin payload
        // could be an error; a slow successful rebuild
        // past the wait bound answered that old error
        // instead of waiting for recovery.
        let flight = Arc::new(AdminFlight::with_ttl_wait_bound(
            Duration::ZERO,
            Duration::from_millis(100),
        ));
        let first = flight
            .get_or_compute(|| async { Err(AdminPayloadError::Persistence("down".to_string())) })
            .await;
        assert!(first.is_err());
        let second = tokio::time::timeout(
            Duration::from_secs(2),
            flight.get_or_compute(|| async {
                tokio::time::sleep(Duration::from_millis(300)).await;
                Ok(Arc::new(SerializedPayload::new(
                    serde_json::json!({"ok": true}),
                )))
            }),
        )
        .await
        .expect("rebuild completes");
        assert!(second.is_ok(), "recovered build answers, not stale error");
    }

    #[tokio::test]
    async fn admin_flight_landed_error_keeps_last_good_stale_wave124() {
        // Wave 124 batch B: a landed error payload
        // overwrote the last good payload in `last`, so
        // one transient build/storage error turned a
        // warm surface cold: every later poll paid the
        // whole compute (or the 4s cold bound) instead
        // of answering the stale good payload at the
        // wait bound, and a run of fast-landing errors
        // kept it cold indefinitely. The panic and
        // cap-abandonment paths already leave `last`
        // untouched; a landed error must too. The
        // error still answers its own flight's waiters
        // inside the wait bound.
        let flight = Arc::new(AdminFlight::with_ttl_wait_bound(
            Duration::ZERO,
            Duration::from_millis(100),
        ));
        let first = flight
            .get_or_compute(|| async {
                Ok(Arc::new(SerializedPayload::new(
                    serde_json::json!({"n": 1}),
                )))
            })
            .await
            .expect("first build lands");
        assert_eq!(first.body.as_ref(), br#"{"n":1}"#);
        let second = flight
            .get_or_compute(|| async { Err(AdminPayloadError::Persistence("down".to_string())) })
            .await;
        assert!(second.is_err(), "landed error answers its own poll");
        // The next compute is slow: the poll must answer
        // the stale good payload at the wait bound, not
        // wait out the rebuild.
        let started = Instant::now();
        let third = tokio::time::timeout(
            Duration::from_secs(2),
            flight.get_or_compute(|| async {
                tokio::time::sleep(Duration::from_millis(600)).await;
                Ok(Arc::new(SerializedPayload::new(
                    serde_json::json!({"n": 3}),
                )))
            }),
        )
        .await
        .expect("slow rebuild poll answers")
        .expect("stale good payload answers, not an error");
        assert_eq!(third.body.as_ref(), br#"{"n":1}"#);
        assert!(
            started.elapsed() < Duration::from_millis(400),
            "stale answers at the wait bound, took {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn deferred_record_does_not_wait_on_blocked_store_and_lands_once() {
        // Cache-hit/error records spawn instead of awaiting
        // storage: the call returns while the store is wedged,
        // and the record still lands exactly once when it frees.
        let stub = StubBackend::new(vec![]);
        stub.record_released.store(false, Ordering::Relaxed);
        let state = state_with_stub(&stub).await;
        let rec = UsageRecord {
            requested_model: "good/m".into(),
            served_model: "cache".into(),
            provider: "cache".into(),
            cached: true,
            ..Default::default()
        };
        // Synchronous spawn: returns despite the blocked store.
        state.record_usage_deferred(rec);
        for _ in 0..100 {
            if stub.record_entered.load(Ordering::Relaxed) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(stub.record_entered.load(Ordering::Relaxed));
        assert!(stub.recorded.lock().is_empty(), "still blocked in store");
        stub.record_released.store(true, Ordering::Relaxed);
        for _ in 0..100 {
            if !stub.recorded.lock().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        let recorded = stub.recorded.lock();
        assert_eq!(recorded.len(), 1, "exactly once");
        assert!(recorded[0].cached);
    }

    #[tokio::test]
    async fn deferred_record_drops_at_bound_instead_of_queueing() {
        // At the in-flight bound, further deferred records drop
        // (counted) rather than accumulating parked tasks behind
        // a wedged store.
        let stub = StubBackend::new(vec![]);
        let state = state_with_stub(&stub).await;
        let _permits = state
            .deferred_records
            .clone()
            .acquire_many_owned(MAX_DEFERRED_RECORDS as u32)
            .await
            .unwrap();
        state.record_usage_deferred(UsageRecord::default());
        assert_eq!(state.deferred_records_dropped.load(Ordering::Relaxed), 1);
        assert!(
            !stub.record_entered.load(Ordering::Relaxed),
            "dropped record never reaches storage"
        );
    }

    #[tokio::test]
    async fn drain_deferred_records_waits_for_in_flight_and_times_out() {
        // Shutdown barrier: with a deferred record blocked in
        // storage, the drain must not return (the snapshot/flush
        // behind it would lose the row); a short timeout reports
        // Err instead of hanging shutdown; once the store frees,
        // the drain completes and the row has landed.
        let stub = StubBackend::new(vec![]);
        stub.record_released.store(false, Ordering::Relaxed);
        let state = state_with_stub(&stub).await;
        state.record_usage_deferred(UsageRecord::default());
        for _ in 0..100 {
            if stub.record_entered.load(Ordering::Relaxed) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(stub.record_entered.load(Ordering::Relaxed));

        // Timeout while blocked: Err, and the record is not aborted.
        let err = state
            .drain_deferred_records(Duration::from_millis(50))
            .await
            .expect_err("blocked record must time the drain out");
        assert!(err.contains("did not drain"), "{err}");

        // A patient drain waits for the in-flight record.
        let drain = {
            let state = state.clone();
            tokio::spawn(async move { state.drain_deferred_records(Duration::from_secs(5)).await })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!drain.is_finished(), "drain waits for the blocked record");
        stub.record_released.store(true, Ordering::Relaxed);
        drain
            .await
            .expect("drain task ok")
            .expect("drain completes once the record lands");
        assert_eq!(
            stub.recorded.lock().len(),
            1,
            "row landed before drain returned"
        );

        // Idle drain returns immediately.
        state
            .drain_deferred_records(Duration::from_millis(50))
            .await
            .expect("idle drain is a no-op");
    }

    #[tokio::test]
    async fn totals_count_cache_hits_after_ttl_lag_wave91() {
        // Cache hits are requests in the totals SQL (zero-cost
        // cached rows). Wave 91 batch B trades the old
        // per-record invalidation for a bounded TTL lag (see
        // below): under traffic the generation key rescanned
        // on every dashboard poll.
        let mut cfg = AppConfig::minimal();
        cfg.storage.sqlite_path = String::new();
        cfg.server.auto_discover_proxies = false;
        let state = AppState::build(&cfg, None).await.expect("state builds");
        assert_eq!(state.totals_cached().await.unwrap().requests, 0);

        let hit = UsageRecord {
            requested_model: "good/m".into(),
            served_model: "cache".into(),
            provider: "cache".into(),
            status: 200,
            cached: true,
            ..Default::default()
        };
        assert_eq!(state.record_usage(hit).await, Some(0), "zero-cost hit");
        // Wave 91 batch B: totals serve the TTL snapshot
        // despite recorded rows (the generation key made
        // every poll under traffic rescan and defeated the
        // error backoff). The lag is bounded by the TTL and
        // stated in the docs; the hit is counted once the
        // snapshot expires.
        let totals = state.totals_cached().await.unwrap();
        assert_eq!(totals.requests, 0, "TTL snapshot lags within its window");
        let expired = Instant::now()
            .checked_sub(COSTS_CACHE_TTL + Duration::from_secs(1))
            .expect("monotonic clock past TTL");
        state
            .totals_cache
            .shared
            .inner
            .lock()
            .snapshot
            .as_mut()
            .unwrap()
            .0 = expired;
        let totals = state.totals_cached().await.unwrap();
        assert_eq!(totals.requests, 1, "cache hit is a request after TTL");
        assert_eq!(totals.succeeded, 1);
    }

    #[tokio::test]
    async fn totals_error_backoff_survives_recorded_rows_wave91() {
        // Wave 91 batch B: the totals error backoff was
        // keyed by the record generation, so the next
        // recorded row defeated it and re-entered a wedged
        // store. Key-independent now: a recorded row inside
        // the backoff still shares the failure.
        let mut cfg = AppConfig::minimal();
        cfg.storage.sqlite_path = String::new();
        cfg.server.auto_discover_proxies = false;
        let state = AppState::build(&cfg, None).await.expect("state builds");
        state.totals_cache.shared.inner.lock().error = Some((
            Instant::now(),
            (),
            StorageReadError::Failed("wedged totals".to_string()),
            STORAGE_ERROR_BACKOFF,
        ));
        let hit = UsageRecord {
            requested_model: "good/m".into(),
            served_model: "cache".into(),
            provider: "cache".into(),
            status: 200,
            cached: true,
            ..Default::default()
        };
        assert_eq!(state.record_usage(hit).await, Some(0));
        let err = state
            .totals_cached()
            .await
            .expect_err("backoff shares the failure despite the record");
        assert_eq!(err.message(), "wedged totals");
    }

    #[tokio::test]
    async fn refresh_measured_stats_feeds_only_when_enabled() {
        use vibe_router_core::ModelRegistry as _;
        let stub = StubBackend::new(vec![]);
        stub.aggregates.lock().insert(
            "good/m".to_string(),
            ModelUsageAggregate {
                model: "good/m".into(),
                latency_p50_ms: Some(90),
                success_rate: 0.8,
                samples: 10,
                success_samples: 8,
                ttft_p50_ms: None,
                ttft_samples: 0,
                throughput_p50_tps_milli: None,
                throughput_samples: 0,
            },
        );
        let state = state_with_stub(&stub).await;
        // The feed is always on (wave 63 batch B: per-request
        // measured throughput surfaces), so the periodic refresh
        // populates the registry with no /v1/models or
        // /v1/assignment read involved.
        state.refresh_measured_stats().await;
        let stats = state
            .registry
            .measured_stats("good/m")
            .expect("background refresh fed the registry");
        assert_eq!(stats.success_samples, 8);
        assert_eq!(stats.latency_p50_ms, Some(90));

        // Feed flag off (test-only path): the refresh is a
        // no-op and does not clear or replace existing stats.
        let stub2 = StubBackend::new(vec![]);
        let state2 = state_with_stub(&stub2).await;
        state2
            .measured_stats_feed_enabled
            .store(false, Ordering::Relaxed);
        stub2.aggregates.lock().insert(
            "good/m".to_string(),
            ModelUsageAggregate {
                model: "good/m".into(),
                latency_p50_ms: Some(90),
                success_rate: 1.0,
                samples: 5,
                success_samples: 5,
                ttft_p50_ms: None,
                ttft_samples: 0,
                throughput_p50_tps_milli: None,
                throughput_samples: 0,
            },
        );
        state2.refresh_measured_stats().await;
        assert!(
            state2.registry.measured_stats("good/m").is_none(),
            "disabled feed must not populate stats"
        );
    }

    fn keyed_cfg(host: &str) -> AppConfig {
        let mut c = cfg();
        c.storage.sqlite_path = String::new();
        c.router.storage.sqlite_path = String::new();
        c.server.host = host.to_string();
        c.router.server.host = host.to_string();
        c.server.auto_discover_proxies = false;
        c.server.auto_discover_local = false;
        c
    }

    #[tokio::test]
    async fn hot_reload_refuses_keyed_to_open_on_non_loopback() {
        // Deleting api_keys from the TOML must not silently turn a
        // network-exposed keyed server into an open one: the reload
        // is refused and the old keys stay live.
        let mut c = keyed_cfg("0.0.0.0");
        c.server.api_keys = vec!["sk-live".into()];
        let state = AppState::build(&c, Some(RuntimeProfile::Vps))
            .await
            .unwrap();
        let open = keyed_cfg("0.0.0.0");
        let err = state.swap_config(&open).expect_err("downgrade refused");
        assert!(err.contains("open"), "{err}");
        assert!(state.inference_auth_enabled(), "old keys still live");
        assert!(state.verify_inference_auth(Some("sk-live")));
    }

    #[tokio::test]
    async fn refused_downgrade_logs_once_per_file_content() {
        // Wave 77 batch C: the watcher retries a refused
        // stamp every 2s; the ERROR must fire once per file
        // content, not forever. The logged fingerprint is
        // the observable: first refusal records it, an
        // identical retry keeps it, an edited file changes
        // it, and a successful swap clears it.
        let mut c = keyed_cfg("0.0.0.0");
        c.server.api_keys = vec!["sk-live".into()];
        let state = AppState::build(&c, Some(RuntimeProfile::Vps))
            .await
            .unwrap();
        let open = keyed_cfg("0.0.0.0");
        assert!(state.swap_config(&open).is_err());
        let first = *state.refused_downgrade_logged.lock();
        assert!(first.is_some(), "first refusal logs");
        assert!(state.swap_config(&open).is_err());
        assert_eq!(
            *state.refused_downgrade_logged.lock(),
            first,
            "identical retry does not re-log"
        );
        let mut edited = keyed_cfg("0.0.0.0");
        edited.server.port = 20129;
        edited.router.server.port = 20129;
        assert!(state.swap_config(&edited).is_err());
        assert_ne!(
            *state.refused_downgrade_logged.lock(),
            first,
            "edited file logs again"
        );
        state.swap_config(&c).expect("keyed config applies");
        assert_eq!(*state.refused_downgrade_logged.lock(), None);
        // Wording distinguishes fallback from fully open.
        assert!(admin_keys_removed_warning(true).contains("fall back"));
        assert!(admin_keys_removed_warning(false).contains("OPEN"));
        assert!(!admin_keys_removed_warning(false).contains("fall back"));
    }

    #[tokio::test]
    async fn hot_reload_open_non_loopback_needs_opt_in() {
        // Wave 78 batch E: the reload guard judges the
        // *resulting* state, not just the transition. Removing
        // inference keys on a non-loopback bind applies only
        // with the explicit opt-in in the same file; removing
        // the opt-in while open is refused like removing keys.
        let parse = |extra: &str| {
            AppConfig::parse_str(&format!(
                "[storage]\nsqlite_path = \"\"\n[server]\nhost = \"0.0.0.0\"\n\
                 auto_discover_proxies = false\nauto_discover_local = false\n{extra}"
            ))
            .expect("fixture")
        };
        let state = AppState::build(&parse("api_keys = [\"sk-live\"]\n"), None)
            .await
            .unwrap();
        // Keys removed, no opt-in: refused (existing guard).
        let err = state
            .swap_config(&parse(""))
            .expect_err("open non-loopback without opt-in refused");
        assert!(err.contains("allow_open_non_loopback"), "{err}");
        assert!(state.inference_auth_enabled(), "old keys still live");
        // Keys removed with opt-in in the same reload: the
        // deliberate decision applies.
        state
            .swap_config(&parse("allow_open_non_loopback = true\n"))
            .expect("opt-in open reload applies");
        assert!(!state.inference_auth_enabled());
        // Opt-in removed while still open: refused, previous
        // (opt-in) config keeps serving.
        let err = state
            .swap_config(&parse(""))
            .expect_err("dropping the opt-in while open refused");
        assert!(err.contains("allow_open_non_loopback"), "{err}");
        assert!(!state.inference_auth_enabled(), "still open under opt-in");
        // Re-keying always applies, opt-in or not.
        state
            .swap_config(&parse("api_keys = [\"sk-live\"]\n"))
            .expect("re-keyed reload applies");
        assert!(state.inference_auth_enabled());
    }

    #[tokio::test]
    async fn hot_reload_keyed_to_open_allowed_on_loopback() {
        let mut c = keyed_cfg("127.0.0.1");
        c.server.api_keys = vec!["sk-live".into()];
        let state = AppState::build(&c, Some(RuntimeProfile::Vps))
            .await
            .unwrap();
        state
            .swap_config(&keyed_cfg("127.0.0.1"))
            .expect("loopback downgrade allowed (warned)");
        assert!(!state.inference_auth_enabled());
    }

    #[tokio::test]
    async fn hot_reload_admin_keys_to_fallback_applies_but_admin_to_open_refused() {
        // Admin keys deleted while inference keys remain: fallback
        // applies (warned). Admin keys deleted while inference is
        // open on a non-loopback bind: admin would become open —
        // refused like the inference downgrade.
        let mut c = keyed_cfg("0.0.0.0");
        c.server.api_keys = vec!["sk-infer".into()];
        c.server.admin_keys = vec!["sk-admin".into()];
        let state = AppState::build(&c, Some(RuntimeProfile::Vps))
            .await
            .unwrap();
        let mut fallback = keyed_cfg("0.0.0.0");
        fallback.server.api_keys = vec!["sk-infer".into()];
        state.swap_config(&fallback).expect("fallback allowed");
        assert!(!state.auth_flags().1, "admin keys fell back");

        let mut c = keyed_cfg("0.0.0.0");
        c.server.admin_keys = vec!["sk-admin".into()];
        let state = AppState::build(&c, Some(RuntimeProfile::Vps))
            .await
            .unwrap();
        let err = state
            .swap_config(&keyed_cfg("0.0.0.0"))
            .expect_err("admin-to-open refused");
        assert!(err.contains("open"), "{err}");
        assert!(state.auth_flags().1, "old admin keys live");
    }

    #[tokio::test]
    async fn auth_pair_swaps_atomically_under_concurrent_reload() {
        // Config A separates the surfaces (infer-a / admin-a);
        // config B has only infer-b, so admin falls back to it.
        // `infer-a` is admin-authorized in NEITHER steady state.
        // If a reload ever pairs A's inference keys with B's
        // absent admin keys, infer-a briefly gains admin access
        // through the fallback — hammer the admin verdict while
        // toggling the reload and require it never does.
        let mut a = keyed_cfg("127.0.0.1");
        a.server.api_keys = vec!["infer-a".into()];
        a.server.admin_keys = vec!["admin-a".into()];
        let mut b = keyed_cfg("127.0.0.1");
        b.server.api_keys = vec!["infer-b".into()];
        let state = Arc::new(
            AppState::build(&b, Some(RuntimeProfile::Vps))
                .await
                .unwrap(),
        );
        assert!(!state.verify_admin_auth(Some("infer-a")));
        assert!(state.verify_admin_auth(Some("infer-b")), "fallback");
        state.swap_config(&a).unwrap();
        assert!(!state.verify_admin_auth(Some("infer-a")));
        assert!(state.verify_admin_auth(Some("admin-a")));
        assert!(state.verify_inference_auth(Some("infer-a")));
        state.swap_config(&b).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let violated = Arc::new(AtomicBool::new(false));
        let readers: Vec<_> = (0..4)
            .map(|_| {
                let state = state.clone();
                let stop = stop.clone();
                let violated = violated.clone();
                std::thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        if state.verify_admin_auth(Some("infer-a")) {
                            violated.store(true, Ordering::Relaxed);
                            break;
                        }
                    }
                })
            })
            .collect();
        for _ in 0..200 {
            state.swap_config(&a).unwrap();
            state.swap_config(&b).unwrap();
        }
        stop.store(true, Ordering::Relaxed);
        for reader in readers {
            reader.join().unwrap();
        }
        assert!(
            !violated.load(Ordering::Relaxed),
            "inference-only key was admin-authorized during a reload"
        );
    }

    #[tokio::test]
    async fn concurrent_declared_rates_refresh_cannot_resurrect_deleted_providers() {
        // A refresh lists the registry, builds the rates map, then
        // sets it. Racing a delete-everything + refresh, a refresh
        // that listed before the deletion must not set its stale
        // map afterwards and resurrect the deleted providers'
        // prices. Many priced models widen the list+build window
        // so the race is actually exercised; the final map must
        // be empty whichever refresh runs first.
        const PROVIDERS: usize = 64;
        const MODELS: usize = 1_000;
        let mut c = cfg();
        c.storage.sqlite_path = String::new();
        c.router.storage.sqlite_path = String::new();
        c.server.auto_discover_proxies = false;
        c.server.auto_discover_local = false;
        let state = Arc::new(
            AppState::build(&c, Some(RuntimeProfile::Vps))
                .await
                .unwrap(),
        );
        {
            let _batch = state.registry.batch();
            for p in 0..PROVIDERS {
                let rp = vibe_router_storage::RuntimeProvider {
                    id: format!("priced-{p}"),
                    display_name: None,
                    base_url: "https://93.184.216.40/v1/chat/completions".into(),
                    format: None,
                    auth_scheme: None,
                    auth_secret: None,
                    api_keys: Vec::new(),
                    key_strategy: None,
                    headers: Vec::new(),
                    models: (0..MODELS)
                        .map(|m| vibe_router_storage::RuntimeModel {
                            id: format!("m{p}-{m}"),
                            name: None,
                            context: None,
                            max_output: None,
                            effort_levels: None,
                            supports_tools: None,
                            supports_vision: None,
                            free: None,
                            price_micros: Some(vibe_router_storage::PriceMicros {
                                prompt: 100,
                                completion: 200,
                            }),
                            tier: None,
                            quality_score: None,
                            quality_source: None,
                            capabilities: Vec::new(),
                        })
                        .collect(),
                    passthrough: false,
                    billing: None,
                    data_policy: None,
                    enabled: Some(true),
                    last_health_check: None,
                };
                state
                    .registry
                    .set_runtime_provider(vibe_router_providers::build_provider(
                        &provider_from_runtime(&rp),
                    ));
            }
        }
        state.refresh_declared_rates();
        assert_eq!(
            state.sqlite.declared_rates_snapshot().len(),
            PROVIDERS * MODELS
        );

        let refresher_state = state.clone();
        let refresher = std::thread::spawn(move || {
            refresher_state.refresh_declared_rates();
        });
        std::thread::sleep(Duration::from_millis(2));
        {
            let _batch = state.registry.batch();
            for p in 0..PROVIDERS {
                state
                    .registry
                    .remove_runtime_provider(&format!("priced-{p}"));
            }
        }
        state.refresh_declared_rates();
        refresher.join().unwrap();
        let snapshot = state.sqlite.declared_rates_snapshot();
        assert!(
            snapshot.is_empty(),
            "deleted providers' prices resurrected: {} entries",
            snapshot.len()
        );
    }
}
