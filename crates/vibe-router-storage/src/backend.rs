//! The storage backend trait and its error type.
//!
//! One async trait over both local SQLite and remote PostgreSQL. The
//! implementations differ in *where* rows live, never in what a row means, so
//! adding a backend is a new module rather than a change to any caller.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use async_trait::async_trait;

use crate::types::{
    CatalogSnapshot, Combo, CostBreakdown, EvidenceSnapshot, ModelUsageAggregate, Provider,
    ProxyRecord, Rates, UsageMetricsSummary, UsageRecord,
};

/// Storage failures, surfaced to callers with enough context to act on.
#[derive(Debug, thiserror::Error)]
pub enum BackendError {
    #[error("storage backend unavailable: {0}")]
    Unavailable(String),

    #[error("not found: {entity} `{id}`")]
    NotFound { entity: &'static str, id: String },

    #[error("invalid data: {0}")]
    Invalid(String),

    #[error("storage io error: {0}")]
    Io(String),

    #[error("query failed: {0}")]
    Query(String),
}

impl From<BackendError> for crate::StorageError {
    fn from(e: BackendError) -> Self {
        crate::StorageError::Backend(e.to_string())
    }
}

pub type BackendResult<T> = Result<T, BackendError>;

/// A persistence backend.
///
/// Every method is `async` so a remote (PostgreSQL) implementation is a
/// drop-in replacement for the local one: same calls, same semantics, no
/// caller learns which it is holding.
#[async_trait]
pub trait StorageBackend: Send + Sync {
    /// Cheap bounded liveness ping for readiness probes
    /// (`GET /health/ready`): `Ok` only when the store can
    /// answer now. The default delegates to
    /// [`Self::get_rates`], a small read every backend
    /// implements; the SQLite backend overrides it with a
    /// writer-liveness check, a database-file identity
    /// check (deleted/replaced file is not ready), and a
    /// `sqlite_master` read through a dedicated read-only
    /// connection on disk stores, so a long scan holding
    /// the main connection mutex does not false-red
    /// readiness. Never a scan, never a write. Green here
    /// means storage answers only — never that inference
    /// can serve (zero providers, a catalog replay still
    /// pending, or dead upstreams are routing facts the
    /// probe deliberately does not judge).
    async fn ping(&self) -> BackendResult<()> {
        self.get_rates().await.map(|_| ())
    }

    // -- providers ---------------------------------------------------------
    async fn get_providers(&self) -> BackendResult<Vec<Provider>>;
    async fn save_provider(&self, provider: &Provider) -> BackendResult<()>;
    async fn delete_provider(&self, id: &str) -> BackendResult<()>;

    // -- combos ------------------------------------------------------------
    async fn get_combos(&self) -> BackendResult<Vec<Combo>>;
    async fn save_combo(&self, combo: &Combo) -> BackendResult<()>;
    async fn delete_combo(&self, id: &str) -> BackendResult<()>;

    // -- aliases -----------------------------------------------------------
    /// `alias -> target model id`, for `/v1/models`-level short names.
    async fn get_aliases(&self) -> BackendResult<HashMap<String, String>>;
    async fn save_alias(&self, alias: &str, target: &str) -> BackendResult<()>;
    async fn delete_alias(&self, alias: &str) -> BackendResult<bool>;

    // -- proxies -----------------------------------------------------------
    async fn get_proxies(&self) -> BackendResult<Vec<ProxyRecord>>;
    async fn save_proxy(&self, proxy: &ProxyRecord) -> BackendResult<()>;
    async fn delete_proxy(&self, id: &str) -> BackendResult<bool>;

    // -- usage -------------------------------------------------------------
    /// Record one request exactly once, priced against the persisted rate
    /// table (and, where the backend supports it, declared
    /// `price_micros` pushed in by the server, then embedded defaults).
    /// Returns the cost in micro-dollars priced for the row, so the
    /// caller can echo the same figure in telemetry headers.
    ///
    /// `Ok` means the row was *accepted* by the backend, not
    /// necessarily committed yet (the SQLite backend queues it
    /// for its writer thread). An accepted row must never be
    /// lost silently: if it ultimately cannot be committed, the
    /// failure surfaces as an error from the next read that
    /// flushes the queue ([`Self::get_spend_micros_since`],
    /// [`Self::get_usage_metrics`], [`Self::get_cost_breakdown`],
    /// [`Self::get_model_usage_aggregates`]) and is counted/logged
    /// by the backend. A zero-token row costs 0 — except an
    /// estimated zero on a success, which is absent usage:
    /// consumption unknown, so the row is unpriced (wave 39
    /// audit M1). Returns the priced
    /// cost, or `None` when the row is unpriced (tokens
    /// consumed, no rate anywhere): unknown cost is never
    /// reported as a fabricated $0 (wave 33 audit M2), while a
    /// cache hit's true zero stays `Some(0)`.
    async fn record_usage(&self, stat: &UsageRecord) -> BackendResult<Option<u64>>;

    /// Aggregate metrics over all recorded history. Sums
    /// saturate at `i64::MAX` on absurd/corrupt rows instead of
    /// erroring or wrapping (exact below 2^53). Counts, token
    /// sums, costs, and mean latency are exact even after raw rows
    /// past the retention window have been folded into the rollup;
    /// latency percentiles are exact while no folded row
    /// contributes (and the raw table is small), and otherwise
    /// report the histogram bucket bound containing the rank.
    async fn get_usage_metrics(&self) -> BackendResult<UsageMetricsSummary>;

    /// Per-model measured aggregates over the trailing `window` of
    /// recorded chat usage, keyed by addressable id (wave 93
    /// batch A: side-operation rows are not chat evidence, and a
    /// concrete requested id a fallback served earns no credit).
    /// Only models with at least one non-cached recorded outcome
    /// in the window appear.
    /// Reads raw rows only: retention never folds rows younger than
    /// 48 hours, so the trailing-24h window this serves is always
    /// complete; a window reaching past the retention cutoff would
    /// silently cover only the raw remainder.
    async fn get_model_usage_aggregates(
        &self,
        window: Duration,
    ) -> BackendResult<HashMap<String, ModelUsageAggregate>>;

    /// Addressable ids with at least one recorded chat success
    /// in all retained history (raw rows plus retention rollup;
    /// the rollup has no operation column, stated in the SQLite
    /// backend), keyed exactly like the aggregates: served
    /// `provider/model`, plus the requested id only when it is
    /// non-concrete (combo/alias/auto) — never a concrete model
    /// a fallback served instead (wave 93 batch A). This is the
    /// proven-history
    /// evidence assignment ranking reads: the trailing-24h
    /// aggregates answer "how is it doing lately", and a route
    /// that demonstrably served must not evaporate into
    /// never-observed (and lose to a higher-quality untested
    /// route) merely because its last success aged past 24h
    /// or the process restarted and health forgot it
    /// (wave 92 batch B). Cache hits and non-upstream error
    /// rows are not success evidence, same predicate as the
    /// aggregates. Default: no history stated — a backend
    /// without retained usage simply proves nothing, and
    /// callers must not read the empty set as evidence of
    /// absence beyond that backend's own record.
    async fn get_proven_model_keys(&self) -> BackendResult<HashSet<String>> {
        Ok(HashSet::new())
    }

    /// Recorded spend in micro-dollars since `since_unix_secs`
    /// (inclusive) up to now — future-dated rows are excluded
    /// until their time arrives — summed over stored raw usage
    /// rows, saturating instead of overflowing. Retention
    /// never folds rows younger than 48 hours, so the UTC-day
    /// budget window this serves is always complete; a `since`
    /// older than the retention cutoff covers only the raw
    /// remainder (all-history cost lives in
    /// [`Self::get_cost_breakdown`]). This is priced
    /// spend only: rows with no matching rate stored cost 0 and are
    /// genuinely unpriced, not free — the daily-budget gate reads
    /// exactly this figure and nothing is fabricated to fill the gap.
    async fn get_spend_micros_since(&self, since_unix_secs: i64) -> BackendResult<u64>;

    // -- cost --------------------------------------------------------------
    /// Cost breakdown over all recorded history, exact after
    /// retention folding (rollup sums + raw sums), saturating
    /// at `i64::MAX` instead of overflowing on absurd rows.
    async fn get_cost_breakdown(&self) -> BackendResult<CostBreakdown>;

    /// Per-million-token rates, keyed by `provider/model` or a bare model id.
    ///
    /// Contract note: a backend may cache rates per store
    /// instance (the SQLite backend does); a rate written
    /// through a *different* store/process on the same database
    /// is picked up only when this store reopens. The store is
    /// single-owner — write rates through the owning instance.
    ///
    /// Pricing is part of the backend, not of the router: a cost breakdown is
    /// only meaningful if the rate that produced it is persisted next to the
    /// rows, so historical spend stays reproducible after a price edit.
    async fn set_rate(&self, model: &str, rates: Rates) -> BackendResult<()>;

    /// Remove a persisted rate by its stored key. Returns whether
    /// a row existed; after deletion pricing falls back to the
    /// declared price, then the embedded frontier estimate.
    async fn delete_rate(&self, model: &str) -> BackendResult<bool>;

    /// Explicitly persisted rates only, keyed as stored
    /// (`provider/model` or a bare upstream model id). Embedded default
    /// rates used for cost estimation are deliberately excluded: a
    /// default is not a stated price for the provider actually serving
    /// a model, so it must not be advertised as one.
    async fn get_rates(&self) -> BackendResult<HashMap<String, Rates>>;

    // -- catalog snapshot --------------------------------------------------
    /// The persisted remote-catalog snapshot, if one was saved.
    /// Default: none — a backend without snapshot storage simply
    /// starts each process with an empty catalog until the first
    /// feed sync, which is the pre-persistence behaviour.
    async fn get_catalog_snapshot(&self) -> BackendResult<Option<CatalogSnapshot>> {
        Ok(None)
    }

    /// Persist (replace) the remote-catalog snapshot. Default:
    /// no-op, matching [`Self::get_catalog_snapshot`].
    async fn save_catalog_snapshot(&self, _snapshot: &CatalogSnapshot) -> BackendResult<()> {
        Ok(())
    }

    /// Delete the persisted remote-catalog snapshot, if any.
    /// Idempotent: deleting when no snapshot is saved succeeds.
    /// Called when the live snapshot grows over its payload cap
    /// and cannot be saved — leaving the previous row in place
    /// would let a restart replay it and resurrect providers
    /// the live catalog has since delisted. Default: no-op,
    /// matching [`Self::get_catalog_snapshot`].
    async fn delete_catalog_snapshot(&self) -> BackendResult<()> {
        Ok(())
    }

    // -- evidence snapshot -------------------------------------------------
    /// The persisted assignment/models evidence snapshot,
    /// if one was saved (wave 97 batch B). Default: none —
    /// a backend without snapshot storage cold-scans on
    /// the first poll after a restart, the
    /// pre-persistence behaviour.
    async fn get_evidence_snapshot(&self) -> BackendResult<Option<EvidenceSnapshot>> {
        Ok(None)
    }

    /// Persist (replace) the evidence snapshot. Default:
    /// no-op, matching [`Self::get_evidence_snapshot`].
    async fn save_evidence_snapshot(&self, _snapshot: &EvidenceSnapshot) -> BackendResult<()> {
        Ok(())
    }

    // -- deadline forms ----------------------------------------------------
    /// Deadline forms of the flight-owned scans above
    /// (wave 112 batch B), as on the synchronous store's
    /// `*_by` forms (wave 111 batch B): aggregates,
    /// proven keys, spend, costs/metrics, and the
    /// readiness ping run in detached flight supervisors
    /// that abandon them at the flight cap, but the
    /// scans themselves took the connection mutex (and
    /// the writer flush before it) unbounded — a scan
    /// queued behind a saturated blocking pool or a
    /// wedged lock holder past the cap still ran
    /// obsolete when the pool drained, holding the
    /// connection mutex beside the fresh re-claim scan
    /// that replaced it. The deadline is taken at fetch
    /// start (flight cap), so queue time counts against
    /// it: past the deadline the call errors with
    /// nothing queued instead of scanning for a flight
    /// that already gave up. The defaults judge the
    /// deadline at entry and delegate; a backend whose
    /// scan queues (SQLite) overrides to bound its
    /// flush and lock wait at the same deadline, and
    /// its plain forms delegate here at the flight-cap
    /// bound, so no caller queues unbounded either.
    async fn ping_by(&self, deadline: Instant) -> BackendResult<()> {
        check_scan_deadline(deadline, "readiness ping")?;
        self.ping().await
    }

    /// [`Self::get_usage_metrics`] by `deadline` (see
    /// [`Self::ping_by`]).
    async fn get_usage_metrics_by(&self, deadline: Instant) -> BackendResult<UsageMetricsSummary> {
        check_scan_deadline(deadline, "usage metrics scan")?;
        self.get_usage_metrics().await
    }

    /// [`Self::get_model_usage_aggregates`] by
    /// `deadline` (see [`Self::ping_by`]).
    async fn get_model_usage_aggregates_by(
        &self,
        window: Duration,
        deadline: Instant,
    ) -> BackendResult<HashMap<String, ModelUsageAggregate>> {
        check_scan_deadline(deadline, "model usage aggregates scan")?;
        self.get_model_usage_aggregates(window).await
    }

    /// [`Self::get_proven_model_keys`] by `deadline`
    /// (see [`Self::ping_by`]).
    async fn get_proven_model_keys_by(&self, deadline: Instant) -> BackendResult<HashSet<String>> {
        check_scan_deadline(deadline, "proven model keys scan")?;
        self.get_proven_model_keys().await
    }

    /// [`Self::get_spend_micros_since`] by `deadline`
    /// (see [`Self::ping_by`]).
    async fn get_spend_micros_since_by(
        &self,
        since_unix_secs: i64,
        deadline: Instant,
    ) -> BackendResult<u64> {
        check_scan_deadline(deadline, "spend scan")?;
        self.get_spend_micros_since(since_unix_secs).await
    }

    /// [`Self::get_cost_breakdown`] by `deadline` (see
    /// [`Self::ping_by`]).
    async fn get_cost_breakdown_by(&self, deadline: Instant) -> BackendResult<CostBreakdown> {
        check_scan_deadline(deadline, "cost breakdown scan")?;
        self.get_cost_breakdown().await
    }

    /// Deadline forms of the proxy preservation read
    /// and write (wave 154 batch B): proxy create
    /// reads the stored record, then saves, and each
    /// call took a fresh CRUD bound, so a read landing
    /// just inside its bound stacked a wedged write
    /// behind it for twice the stated bound holding
    /// the admin-mutation lock - the wave-153 usage
    /// flush+scan shape. Both calls now spend the
    /// one deadline the mutation took under its lock.
    /// The defaults judge the deadline at entry and
    /// delegate; SQLite overrides to bound its lock
    /// wait and external busy wait at the same
    /// deadline, and its plain forms delegate here at
    /// the CRUD bound.
    async fn get_proxies_by(&self, deadline: Instant) -> BackendResult<Vec<ProxyRecord>> {
        check_scan_deadline(deadline, "proxies load")?;
        self.get_proxies().await
    }

    /// [`Self::save_proxy`] by `deadline` (see
    /// [`Self::get_proxies_by`]).
    async fn save_proxy_by(&self, proxy: &ProxyRecord, deadline: Instant) -> BackendResult<()> {
        check_scan_deadline(deadline, "proxy save")?;
        self.save_proxy(proxy).await
    }

    /// Sync in-memory state to disk (for RAM-first zero-wear portable mode).
    /// Errors if queued usage rows could not be committed, so a
    /// snapshot never silently certifies completeness. The
    /// periodic caller: implementations may run the snapshot on
    /// a blocking thread, so dropping the future does not
    /// guarantee the snapshot stopped.
    async fn sync_to_disk(&self, _path: &str) -> BackendResult<()> {
        Ok(())
    }

    /// [`Self::sync_to_disk`] for the final shutdown snapshot:
    /// when this returns (or its caller times out), no snapshot
    /// work may still be running detached behind it — the
    /// process is about to exit and would cut it off. The
    /// default delegates to `sync_to_disk`; the SQLite backend
    /// overrides it to run the snapshot inline.
    async fn sync_to_disk_final(&self, path: &str) -> BackendResult<()> {
        self.sync_to_disk(path).await
    }
}

/// Entry deadline check for the `*_by` scan defaults
/// (wave 112 batch B): a fetch that starts past its
/// flight deadline errors with nothing queued, in the
/// same words the SQLite lock bound uses.
fn check_scan_deadline(deadline: Instant, what: &'static str) -> BackendResult<()> {
    if Instant::now() >= deadline {
        return Err(BackendError::Unavailable(format!(
            "{what} timed out waiting for the storage lock; nothing queued"
        )));
    }
    Ok(())
}
