//! The single SQLite persistence owner.
//!
//! One connection, one schema, one background writer. This struct implements
//! *both* the synchronous request-path traits ([`UsageStore`], [`ComboStore`],
//! [`ProviderStore`]) and the async [`StorageBackend`] trait, so the whole
//! binary shares one owner of `providers`, `combos`, `aliases`, `proxies`,
//! `rates`, and `usage`. There is exactly one usage write per request: the
//! request path calls [`StorageBackend::record_usage`], which prices the row
//! from in-memory rate snapshots (persisted operator rates, then declared
//! `price_micros` pushed in via [`SqliteStore::set_declared_rates`], then
//! embedded frontier defaults) and enqueues it once.
//!
//! Disk-backed stores run in WAL mode with a 5s busy timeout. RAM-first
//! portable mode opens `:memory:`, hydrates once from disk, and snapshots back
//! atomically (temp file + rename) on a timer and at shutdown — zero flash wear
//! during traffic.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use parking_lot::{Mutex, RwLock};
use tokio::sync::{mpsc, oneshot};

use crate::backend::{BackendError, BackendResult, StorageBackend};
use crate::types::{
    Combo, CostBreakdown, CostLine, ModelUsageAggregate, Provider, ProxyRecord, Rates,
    UsageMetricsSummary, UsageRecord,
};
use crate::{
    ComboStore, ProviderStore, RuntimeCombo, RuntimeProvider, StorageError, StorageResult,
    StoredUsage, Totals, UsageStore,
};

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS providers (
    id        TEXT PRIMARY KEY,
    payload   TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS combos (
    name      TEXT PRIMARY KEY,
    payload   TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS aliases (
    alias     TEXT PRIMARY KEY,
    target    TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS proxies (
    id        TEXT PRIMARY KEY,
    payload   TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS rates (
    model             TEXT PRIMARY KEY,
    prompt_micros     INTEGER NOT NULL DEFAULT 0,
    completion_micros INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS usage (
    id                 INTEGER PRIMARY KEY AUTOINCREMENT,
    ts                 INTEGER NOT NULL,
    requested_model    TEXT    NOT NULL,
    served_model       TEXT    NOT NULL,
    provider           TEXT    NOT NULL,
    combo              TEXT,
    status             INTEGER NOT NULL,
    streamed           INTEGER NOT NULL,
    prompt_tokens      INTEGER NOT NULL,
    completion_tokens  INTEGER NOT NULL,
    usage_estimated    INTEGER NOT NULL,
    latency_ms         INTEGER NOT NULL,
    failovers          INTEGER NOT NULL,
    cost_micros        INTEGER NOT NULL DEFAULT 0,
    role               TEXT,
    cached             INTEGER NOT NULL DEFAULT 0,
    error_code         TEXT,
    unpriced           INTEGER NOT NULL DEFAULT 0
);
"#;

/// Indexes are applied only after [`migrate_schema`] has validated
/// (and, for the additive columns, repaired) the tables: creating
/// `idx_usage_role` against a usage table that lacks `role` would
/// otherwise fail with a bare "no such column" before the migration
/// could name the real problem.
const SCHEMA_INDEXES: &str = r#"
CREATE INDEX IF NOT EXISTS idx_usage_ts       ON usage (ts DESC);
CREATE INDEX IF NOT EXISTS idx_usage_provider ON usage (provider);
CREATE INDEX IF NOT EXISTS idx_usage_model    ON usage (served_model);
CREATE INDEX IF NOT EXISTS idx_usage_role     ON usage (role);
"#;

/// Schema version stamped into `PRAGMA user_version` once the
/// additive migration (columns + unpriced backfill) has completed.
/// Version 0 is every database written before stamping existed —
/// including ones where the columns were added but the backfill
/// failed or never ran, which is exactly what the stamp lets the
/// next open retry. Bump when a future migration must run once.
const SCHEMA_VERSION: i64 = 1;

/// Bounded writer queue. The sync `append` path uses `try_send` so a response
/// never blocks on disk; the async path applies backpressure via `send`.
const WRITER_CAPACITY: usize = 4096;

enum Message {
    Usage(Box<UsageRecord>),
    /// Reply once every write queued before this message is committed.
    Flush(oneshot::Sender<()>),
}

pub struct SqliteStore {
    conn: Arc<Mutex<rusqlite::Connection>>,
    tx: mpsc::Sender<Message>,
    /// Set on any mutation; cleared by a successful disk snapshot. Drives the
    /// portable-mode periodic flush so a clean store never touches the disk.
    dirty: Arc<AtomicBool>,
    /// Serializes disk snapshots. The periodic portable flush and the shutdown
    /// flush can otherwise race on the same `tmp.<pid>` path; holding this lock
    /// for the backup+rename keeps each snapshot atomic and intact.
    snapshot_lock: Arc<Mutex<()>>,
    /// Persisted operator rates, cached in memory (loaded at open,
    /// write-through on `set_rate`) so pricing a response never scans
    /// the rates table under the connection mutex. Another process
    /// editing the table directly is picked up only on restart — the
    /// store is single-owner, so that trade is deliberate.
    persisted_rates: RwLock<Arc<HashMap<String, Rates>>>,
    /// Declared `price_micros` per concrete `provider/model`, pushed
    /// in by the server from the live registry (config / catalog /
    /// runtime declarations). In-memory only: never seeded into the
    /// rates table, so a stale declaration can never overwrite an
    /// operator's persisted rate. Pricing precedence is persisted
    /// operator rate, then declared price, then the embedded
    /// frontier default.
    declared_rates: RwLock<Arc<HashMap<String, Rates>>>,
    path: String,
}

impl SqliteStore {
    /// Open (creating if needed) a disk-backed store, or `:memory:`.
    pub fn open_sync(path: impl AsRef<Path>) -> BackendResult<Self> {
        let path = path.as_ref();
        let path_str = path.to_string_lossy().into_owned();
        let is_memory = path_str == ":memory:";
        if !is_memory {
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| BackendError::Io(format!("{}: {e}", parent.display())))?;
                }
            }
        }
        let conn = rusqlite::Connection::open(path)
            .map_err(|e| BackendError::Io(format!("{}: {e}", path.display())))?;
        // A router shares its DB with CLI readers; wait rather than fail on a
        // brief lock contention.
        conn.busy_timeout(Duration::from_millis(5000))
            .map_err(|e| BackendError::Query(e.to_string()))?;
        if !is_memory {
            // WAL: the writer commits without blocking readers. NORMAL sync is
            // the standard WAL pairing; usage rows are analytics, not a ledger.
            conn.pragma_update(None, "journal_mode", "WAL")
                .map_err(|e| BackendError::Query(e.to_string()))?;
            conn.pragma_update(None, "synchronous", "NORMAL")
                .map_err(|e| BackendError::Query(e.to_string()))?;
        }
        apply_schema(&conn)?;

        let persisted_rates = load_persisted_rates(&conn)?;
        let conn = Arc::new(Mutex::new(conn));
        let (tx, rx) = mpsc::channel::<Message>(WRITER_CAPACITY);
        spawn_writer(conn.clone(), rx);

        Ok(Self {
            conn,
            tx,
            dirty: Arc::new(AtomicBool::new(false)),
            snapshot_lock: Arc::new(Mutex::new(())),
            persisted_rates: RwLock::new(Arc::new(persisted_rates)),
            declared_rates: RwLock::new(Arc::new(HashMap::new())),
            path: path_str,
        })
    }

    /// Open asynchronously, attaching to the current runtime.
    pub async fn open(path: impl AsRef<Path>) -> BackendResult<Self> {
        Self::open_sync(path)
    }

    /// An in-memory store: same behaviour, nothing on disk.
    pub async fn open_in_memory() -> BackendResult<Self> {
        Self::open_sync(":memory:")
    }

    /// RAM-first portable mode: hydrate existing state from `disk_path` into
    /// `:memory:` once. All subsequent traffic stays in RAM (zero flash wear).
    pub fn open_portable(disk_path: impl AsRef<Path>) -> BackendResult<Self> {
        let disk_path = disk_path.as_ref();
        let mem = Self::open_sync(":memory:")?;
        if disk_path.exists() {
            let disk_conn = rusqlite::Connection::open(disk_path)
                .map_err(|e| BackendError::Io(format!("{}: {e}", disk_path.display())))?;
            let mut mem_conn = mem.conn.lock();
            {
                let backup = rusqlite::backup::Backup::new(&disk_conn, &mut mem_conn)
                    .map_err(|e| BackendError::Query(format!("hydration backup init: {e}")))?;
                backup
                    .run_to_completion(100, Duration::from_millis(1), None)
                    .map_err(|e| BackendError::Query(format!("hydration failed: {e}")))?;
            }
            // Hydration replaced the whole image, schema included: an
            // older disk image may lack newer tables/columns, and the
            // rates cache was loaded from the empty pre-hydration
            // store. Re-apply the additive schema and reload the
            // cache from the hydrated rows.
            apply_schema(&mem_conn)?;
            let rates = load_persisted_rates(&mem_conn)?;
            *mem.persisted_rates.write() = Arc::new(rates);
        }
        Ok(mem)
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    /// True when a mutation has occurred since the last successful snapshot.
    pub fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Relaxed)
    }

    fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::Relaxed);
    }

    /// Wait until every record queued so far is committed. Tests and graceful
    /// shutdown only; the request path never blocks on it.
    pub async fn flush(&self) {
        let (tx, rx) = oneshot::channel();
        if self.tx.send(Message::Flush(tx)).await.is_ok() {
            let _ = rx.await;
        }
    }

    /// Snapshot the in-memory database to disk via atomic write-to-temp +
    /// rename. Checkpoints and closes the temp handle before replacing the
    /// target so Windows never hits a sharing violation and Unix never orphans
    /// `-wal` data next to the replaced file.
    pub fn flush_to_disk(&self, disk_path: impl AsRef<Path>) -> BackendResult<()> {
        // Serialize with any other in-flight snapshot (periodic + shutdown).
        let _snapshot_guard = self.snapshot_lock.lock();
        let disk_path = disk_path.as_ref();
        if let Some(parent) = disk_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| BackendError::Io(format!("{}: {e}", parent.display())))?;
            }
        }
        let tmp_path = disk_path.with_extension(format!("tmp.{}", std::process::id()));
        {
            let mut tmp_conn = rusqlite::Connection::open(&tmp_path)
                .map_err(|e| BackendError::Io(format!("{}: {e}", tmp_path.display())))?;
            {
                let mem_conn = self.conn.lock();
                let backup = rusqlite::backup::Backup::new(&mem_conn, &mut tmp_conn)
                    .map_err(|e| BackendError::Query(format!("flush backup init: {e}")))?;
                backup
                    .run_to_completion(100, Duration::from_millis(1), None)
                    .map_err(|e| BackendError::Query(format!("flush to disk failed: {e}")))?;
            }
            // Fold the temp WAL into the main file and release the handle
            // before the rename (the drop closes the connection).
            let _ = tmp_conn.pragma_update(None, "wal_checkpoint", "TRUNCATE");
        }
        // Remove any stale sidecar files belonging to the old target so the
        // renamed snapshot is the single source of truth.
        for ext in ["wal", "shm"] {
            let sidecar = disk_path.with_extension(format!("db-{ext}"));
            let _ = std::fs::remove_file(sidecar);
        }
        std::fs::rename(&tmp_path, disk_path)
            .map_err(|e| BackendError::Io(format!("atomic rename failed: {e}")))?;
        self.dirty.store(false, Ordering::Relaxed);
        Ok(())
    }

    /// Replace the declared-price map (stated `price_micros` per
    /// concrete `provider/model`, from config / catalog / runtime
    /// declarations). The server pushes a fresh map on build, on
    /// config reload, and after a catalog sync; pricing picks it up
    /// immediately. Declared prices are never persisted — a removed
    /// declaration simply stops pricing, instead of leaving a stale
    /// seed behind in the rates table.
    pub fn set_declared_rates(&self, rates: HashMap<String, Rates>) {
        *self.declared_rates.write() = Arc::new(rates);
    }

    /// Explicitly persisted rates only, from the in-memory cache.
    /// This is the advertising source: declared prices already ride
    /// the registry listing, and embedded defaults are
    /// cost-estimation fallbacks, not stated prices for whichever
    /// provider happens to serve a model.
    fn persisted_rates_snapshot(&self) -> Arc<HashMap<String, Rates>> {
        self.persisted_rates.read().clone()
    }

    /// Measured aggregates over the trailing window. Rows are final
    /// recorded outcomes; cache hits are excluded because they measure
    /// the cache, not the model, and daily-budget-exceeded rows are
    /// excluded because the request never contacted the model —
    /// neither is upstream evidence, and counting them demoted
    /// models in assignment ranking for the operator's own cap. Each row contributes to its served
    /// `provider/model` key and, when the client addressed something
    /// else (a combo or alias), to that requested id as well — the
    /// combo aggregate is then the measured outcome of combo-addressed
    /// requests, including failover latency.
    async fn model_usage_aggregates(
        &self,
        window: Duration,
    ) -> BackendResult<HashMap<String, ModelUsageAggregate>> {
        let cutoff = now_secs().saturating_sub(window.as_secs() as i64);
        let rows: Vec<(String, String, String, i64, i64)> = {
            let conn = self.conn.lock();
            let mut stmt = conn
                .prepare(
                    "SELECT requested_model, served_model, provider, status, latency_ms
                     FROM usage
                     WHERE ts >= ?1 AND cached = 0
                       AND (error_code IS NULL OR error_code != 'daily_budget_exceeded')",
                )
                .map_err(|e| BackendError::Query(e.to_string()))?;
            let mapped = stmt
                .query_map([cutoff], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, i64>(4)?,
                    ))
                })
                .map_err(|e| BackendError::Query(e.to_string()))?;
            let mut out = Vec::new();
            for row in mapped {
                out.push(row.map_err(|e| BackendError::Query(e.to_string()))?);
            }
            out
        };

        #[derive(Default)]
        struct Acc {
            samples: u64,
            successes: u64,
            success_latencies: Vec<u64>,
        }
        let mut accs: HashMap<String, Acc> = HashMap::new();
        for (requested, served, provider, status, latency_ms) in rows {
            let served_key = if provider.is_empty() || served.starts_with(&format!("{provider}/")) {
                served
            } else {
                format!("{provider}/{served}")
            };
            let mut keys = vec![served_key];
            if !requested.is_empty() && requested != keys[0] {
                keys.push(requested);
            }
            for key in keys {
                let acc = accs.entry(key).or_default();
                acc.samples += 1;
                if (200..300).contains(&status) {
                    acc.successes += 1;
                    acc.success_latencies.push(latency_ms.max(0) as u64);
                }
            }
        }

        Ok(accs
            .into_iter()
            .map(|(model, mut acc)| {
                acc.success_latencies.sort_unstable();
                let aggregate = ModelUsageAggregate {
                    model: model.clone(),
                    latency_p50_ms: (!acc.success_latencies.is_empty())
                        .then(|| percentile(&acc.success_latencies, 0.50)),
                    success_rate: acc.successes as f64 / acc.samples as f64,
                    samples: acc.samples,
                    success_samples: acc.successes,
                };
                (model, aggregate)
            })
            .collect())
    }

    /// Compute the cost of a record, marking it unpriced when no rate
    /// exists. An unknown price is never reported as zero-cost-by-
    /// statement: it stores 0 and counts as unpriced.
    ///
    /// Precedence is by source, most authoritative first: a persisted
    /// operator rate beats a declared `price_micros`, which beats the
    /// embedded frontier default. Within a source, keys are tried
    /// most-specific first (see [`price_keys`]).
    /// Returns `(cost_micros, unpriced)`. The flag is persisted on the
    /// row, so the unpriced count is recomputed from storage and
    /// survives restarts (it used to be an in-memory counter that
    /// reset to zero on every boot).
    fn price(
        record: &UsageRecord,
        persisted: &HashMap<String, Rates>,
        declared: &HashMap<String, Rates>,
    ) -> (u64, bool) {
        if record.cached {
            return (0, false);
        }
        let keys = price_keys(record);
        let rate = [persisted, declared, frontier_rates()]
            .into_iter()
            .find_map(|tier| keys.iter().find_map(|key| tier.get(key)));
        match rate {
            Some(r) => (
                r.cost_micros(record.prompt_tokens, record.completion_tokens),
                false,
            ),
            None => (0, true),
        }
    }

    async fn usage_metrics(&self) -> BackendResult<UsageMetricsSummary> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare(
                "SELECT COUNT(*),
                        COALESCE(SUM(status BETWEEN 200 AND 299), 0),
                        COALESCE(SUM(status >= 400), 0),
                        COALESCE(SUM(prompt_tokens), 0),
                        COALESCE(SUM(completion_tokens), 0),
                        COALESCE(SUM(cost_micros), 0),
                        COALESCE(SUM(usage_estimated), 0),
                        COALESCE(SUM(streamed), 0),
                        COALESCE(SUM(failovers), 0)
                 FROM usage",
            )
            .map_err(|e| BackendError::Query(e.to_string()))?;
        let mut summary = stmt
            .query_row([], |r| {
                Ok(UsageMetricsSummary {
                    requests: r.get::<_, i64>(0)? as u64,
                    succeeded: r.get::<_, i64>(1)? as u64,
                    failed: r.get::<_, i64>(2)? as u64,
                    prompt_tokens: r.get::<_, i64>(3)? as u64,
                    completion_tokens: r.get::<_, i64>(4)? as u64,
                    total_cost_micros: r.get::<_, i64>(5)? as u64,
                    estimated_rows: r.get::<_, i64>(6)? as u64,
                    streamed_requests: r.get::<_, i64>(7)? as u64,
                    failovers: r.get::<_, i64>(8)? as u64,
                    avg_latency_ms: 0,
                    p50_latency_ms: 0,
                    p95_latency_ms: 0,
                    p99_latency_ms: 0,
                })
            })
            .map_err(|e| BackendError::Query(e.to_string()))?;

        let mut latencies: Vec<u64> = {
            let mut stmt = conn
                .prepare("SELECT latency_ms FROM usage")
                .map_err(|e| BackendError::Query(e.to_string()))?;
            let rows = stmt
                .query_map([], |r| r.get::<_, i64>(0).map(|v| v as u64))
                .map_err(|e| BackendError::Query(e.to_string()))?;
            let mut v = Vec::new();
            for row in rows {
                v.push(row.map_err(|e| BackendError::Query(e.to_string()))?);
            }
            v
        };
        if !latencies.is_empty() {
            latencies.sort_unstable();
            summary.avg_latency_ms = latencies.iter().sum::<u64>() / latencies.len() as u64;
            summary.p50_latency_ms = percentile(&latencies, 0.50);
            summary.p95_latency_ms = percentile(&latencies, 0.95);
            summary.p99_latency_ms = percentile(&latencies, 0.99);
        }
        Ok(summary)
    }

    async fn cost_breakdown(&self) -> BackendResult<CostBreakdown> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare(
                "SELECT provider, served_model, COALESCE(combo, ''), COALESCE(role, ''), status,
                        prompt_tokens, completion_tokens, cost_micros, usage_estimated, unpriced
                 FROM usage",
            )
            .map_err(|e| BackendError::Query(e.to_string()))?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, i64>(5)? as u64,
                    r.get::<_, i64>(6)? as u64,
                    r.get::<_, i64>(7)? as u64,
                    r.get::<_, i64>(8)?,
                    r.get::<_, i64>(9)?,
                ))
            })
            .map_err(|e| BackendError::Query(e.to_string()))?;

        let mut by_provider: BTreeMap<String, CostLine> = BTreeMap::new();
        let mut by_model: BTreeMap<String, CostLine> = BTreeMap::new();
        let mut by_combo: BTreeMap<String, CostLine> = BTreeMap::new();
        let mut by_role: BTreeMap<String, CostLine> = BTreeMap::new();
        let mut total = 0u64;
        let mut unpriced_rows = 0u64;

        for row in rows {
            let (
                provider,
                model,
                combo,
                role,
                status,
                prompt,
                completion,
                cost,
                estimated,
                unpriced,
            ) = row.map_err(|e| BackendError::Query(e.to_string()))?;
            if unpriced != 0 {
                unpriced_rows += 1;
            }
            let counted = (200..300).contains(&status);
            let priced = cost > 0 || (prompt == 0 && completion == 0);
            accumulate(
                &mut by_provider,
                &provider,
                counted,
                prompt,
                completion,
                cost,
                estimated,
            );
            accumulate(
                &mut by_model,
                &model,
                counted,
                prompt,
                completion,
                cost,
                estimated,
            );
            if !combo.is_empty() {
                accumulate(
                    &mut by_combo,
                    &combo,
                    counted,
                    prompt,
                    completion,
                    cost,
                    estimated,
                );
            }
            if !role.is_empty() {
                accumulate(
                    &mut by_role,
                    &role,
                    counted,
                    prompt,
                    completion,
                    cost,
                    estimated,
                );
            }
            if priced {
                total += cost;
            }
        }

        Ok(CostBreakdown {
            total_micros: total,
            by_provider,
            by_model,
            by_combo,
            by_role,
            unpriced_rows,
        })
    }
}

/// Spawn the single background writer on the current runtime, or on a dedicated
/// thread when opened outside one (CLI inspection commands).
fn spawn_writer(conn: Arc<Mutex<rusqlite::Connection>>, mut rx: mpsc::Receiver<Message>) {
    let run = async move {
        while let Some(msg) = rx.recv().await {
            match msg {
                Message::Usage(record) => {
                    if let Err(e) = write_usage(&conn, &record) {
                        tracing::warn!("usage write failed: {e}");
                    }
                }
                Message::Flush(reply) => {
                    let _ = reply.send(());
                }
            }
        }
    };
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(run);
    } else {
        std::thread::spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    tracing::error!("failed to create runtime for sqlite writer: {e}");
                    return;
                }
            };
            rt.block_on(run);
        });
    }
}

// ---------------------------------------------------------------- sync traits

impl UsageStore for SqliteStore {
    fn append(&self, record: UsageRecord) {
        // Non-blocking: a full queue drops the row rather than stalling a
        // response. The request path uses `record_usage` (priced, async); this
        // exists for callers that already priced a row.
        self.mark_dirty();
        if self.tx.try_send(Message::Usage(Box::new(record))).is_err() {
            tracing::warn!("usage queue full; dropping row");
        }
    }

    fn recent(&self, limit: u32) -> StorageResult<Vec<StoredUsage>> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare_cached(
                "SELECT id, ts, requested_model, served_model, provider, combo,
                        status, streamed, prompt_tokens, completion_tokens,
                        usage_estimated, latency_ms, failovers, cost_micros, role, cached,
                        error_code, unpriced
                 FROM usage ORDER BY id DESC LIMIT ?1",
            )
            .map_err(sqlite_err)?;
        let rows = stmt.query_map([limit], row_to_stored).map_err(sqlite_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(sqlite_err)
    }

    fn totals(&self) -> StorageResult<Totals> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare_cached(
                "SELECT COUNT(*),
                        COALESCE(SUM(status BETWEEN 200 AND 299), 0),
                        COALESCE(SUM(status >= 400), 0),
                        COALESCE(SUM(prompt_tokens), 0),
                        COALESCE(SUM(completion_tokens), 0),
                        COALESCE(SUM(usage_estimated), 0)
                 FROM usage",
            )
            .map_err(sqlite_err)?;
        stmt.query_row([], |r| {
            Ok(Totals {
                requests: r.get::<_, i64>(0)? as u64,
                succeeded: r.get::<_, i64>(1)? as u64,
                failed: r.get::<_, i64>(2)? as u64,
                prompt_tokens: r.get::<_, i64>(3)? as u64,
                completion_tokens: r.get::<_, i64>(4)? as u64,
                estimated_usage_rows: r.get::<_, i64>(5)? as u64,
            })
        })
        .map_err(sqlite_err)
    }
}

impl ComboStore for SqliteStore {
    fn list_combos(&self) -> StorageResult<Vec<RuntimeCombo>> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare_cached("SELECT payload FROM combos ORDER BY name")
            .map_err(sqlite_err)?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(sqlite_err)?;
        let mut out = Vec::new();
        for row in rows {
            let payload = row.map_err(sqlite_err)?;
            let combo: Combo = serde_json::from_str(&payload)
                .map_err(|e| StorageError::Sqlite(format!("corrupt combo: {e}")))?;
            out.push(combo.into());
        }
        Ok(out)
    }

    fn upsert_combo(&self, combo: &RuntimeCombo) -> StorageResult<()> {
        let mut full: Combo = combo.clone().into();
        let now = now_secs();
        let conn = self.conn.lock();
        if full.created_at.is_none() {
            // An edit that does not carry created_at preserves the
            // stored one instead of resetting it to now.
            full.created_at = existing_combo(&conn, &full.name)
                .and_then(|c| c.created_at)
                .or(Some(now));
        }
        full.updated_at = Some(now);
        let payload = serde_json::to_string(&full)
            .map_err(|e| StorageError::Sqlite(format!("cannot encode combo: {e}")))?;
        conn.execute(
            "INSERT INTO combos (name, payload) VALUES (?1, ?2)
             ON CONFLICT(name) DO UPDATE SET payload = ?2",
            rusqlite::params![full.name, payload],
        )
        .map_err(sqlite_err)?;
        drop(conn);
        self.mark_dirty();
        Ok(())
    }

    fn delete_combo(&self, name: &str) -> StorageResult<bool> {
        let conn = self.conn.lock();
        let changed = conn
            .execute("DELETE FROM combos WHERE name = ?1", [name])
            .map_err(sqlite_err)?;
        drop(conn);
        self.mark_dirty();
        Ok(changed > 0)
    }
}

impl ProviderStore for SqliteStore {
    fn list_providers(&self) -> StorageResult<Vec<RuntimeProvider>> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare_cached("SELECT payload FROM providers ORDER BY id")
            .map_err(sqlite_err)?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(sqlite_err)?;
        let mut out = Vec::new();
        for row in rows {
            let payload = row.map_err(sqlite_err)?;
            let provider: Provider = serde_json::from_str(&payload)
                .map_err(|e| StorageError::Sqlite(format!("corrupt provider: {e}")))?;
            out.push(provider.into());
        }
        Ok(out)
    }

    fn upsert_provider(&self, provider: &RuntimeProvider) -> StorageResult<()> {
        let mut full: Provider = provider.clone().into();
        let conn = self.conn.lock();
        // Unspecified fields preserve the stored row: an upsert that
        // does not mention `enabled` must not resurrect a disabled
        // provider, and one without a health stamp must not wipe it.
        if provider.enabled.is_none() || provider.last_health_check.is_none() {
            if let Some(existing) = existing_provider(&conn, &full.id) {
                if provider.enabled.is_none() {
                    full.enabled = existing.enabled;
                }
                if provider.last_health_check.is_none() {
                    full.last_health_check = existing.last_health_check;
                }
            }
        }
        let payload = serde_json::to_string(&full)
            .map_err(|e| StorageError::Sqlite(format!("cannot encode provider: {e}")))?;
        conn.execute(
            "INSERT INTO providers (id, payload) VALUES (?1, ?2)
             ON CONFLICT(id) DO UPDATE SET payload = ?2",
            rusqlite::params![full.id, payload],
        )
        .map_err(sqlite_err)?;
        drop(conn);
        self.mark_dirty();
        Ok(())
    }

    fn delete_provider(&self, id: &str) -> StorageResult<bool> {
        let conn = self.conn.lock();
        let changed = conn
            .execute("DELETE FROM providers WHERE id = ?1", [id])
            .map_err(sqlite_err)?;
        drop(conn);
        self.mark_dirty();
        Ok(changed > 0)
    }
}

// ---------------------------------------------------------------- async trait

#[async_trait]
impl StorageBackend for SqliteStore {
    async fn get_providers(&self) -> BackendResult<Vec<Provider>> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare("SELECT payload FROM providers ORDER BY id")
            .map_err(|e| BackendError::Query(e.to_string()))?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| BackendError::Query(e.to_string()))?;
        let mut out = Vec::new();
        for row in rows {
            let payload = row.map_err(|e| BackendError::Query(e.to_string()))?;
            let provider: Provider = serde_json::from_str(&payload)
                .map_err(|e| BackendError::Invalid(format!("provider row: {e}")))?;
            out.push(provider);
        }
        Ok(out)
    }

    async fn save_provider(&self, provider: &Provider) -> BackendResult<()> {
        let payload = serde_json::to_string(provider)
            .map_err(|e| BackendError::Invalid(format!("encode provider: {e}")))?;
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO providers (id, payload) VALUES (?1, ?2)
             ON CONFLICT(id) DO UPDATE SET payload = ?2",
            rusqlite::params![provider.id, payload],
        )
        .map_err(|e| BackendError::Query(e.to_string()))?;
        drop(conn);
        self.mark_dirty();
        Ok(())
    }

    async fn delete_provider(&self, id: &str) -> BackendResult<()> {
        let conn = self.conn.lock();
        let changed = conn
            .execute("DELETE FROM providers WHERE id = ?1", [id])
            .map_err(|e| BackendError::Query(e.to_string()))?;
        drop(conn);
        self.mark_dirty();
        if changed == 0 {
            return Err(BackendError::NotFound {
                entity: "provider",
                id: id.to_string(),
            });
        }
        Ok(())
    }

    async fn get_combos(&self) -> BackendResult<Vec<Combo>> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare("SELECT payload FROM combos ORDER BY name")
            .map_err(|e| BackendError::Query(e.to_string()))?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| BackendError::Query(e.to_string()))?;
        let mut out = Vec::new();
        for row in rows {
            let payload = row.map_err(|e| BackendError::Query(e.to_string()))?;
            let combo: Combo = serde_json::from_str(&payload)
                .map_err(|e| BackendError::Invalid(format!("combo row: {e}")))?;
            out.push(combo);
        }
        Ok(out)
    }

    async fn save_combo(&self, combo: &Combo) -> BackendResult<()> {
        let mut combo = combo.clone();
        let now = now_secs();
        let conn = self.conn.lock();
        if combo.created_at.is_none() {
            combo.created_at = existing_combo(&conn, &combo.name)
                .and_then(|c| c.created_at)
                .or(Some(now));
        }
        combo.updated_at = Some(now);
        let payload = serde_json::to_string(&combo)
            .map_err(|e| BackendError::Invalid(format!("encode combo: {e}")))?;
        conn.execute(
            "INSERT INTO combos (name, payload) VALUES (?1, ?2)
             ON CONFLICT(name) DO UPDATE SET payload = ?2",
            rusqlite::params![combo.name, payload],
        )
        .map_err(|e| BackendError::Query(e.to_string()))?;
        drop(conn);
        self.mark_dirty();
        Ok(())
    }

    async fn delete_combo(&self, id: &str) -> BackendResult<()> {
        let conn = self.conn.lock();
        let changed = conn
            .execute("DELETE FROM combos WHERE name = ?1", [id])
            .map_err(|e| BackendError::Query(e.to_string()))?;
        drop(conn);
        self.mark_dirty();
        if changed == 0 {
            return Err(BackendError::NotFound {
                entity: "combo",
                id: id.to_string(),
            });
        }
        Ok(())
    }

    async fn get_aliases(&self) -> BackendResult<HashMap<String, String>> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare("SELECT alias, target FROM aliases")
            .map_err(|e| BackendError::Query(e.to_string()))?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(|e| BackendError::Query(e.to_string()))?;
        let mut out = HashMap::new();
        for row in rows {
            let (alias, target) = row.map_err(|e| BackendError::Query(e.to_string()))?;
            out.insert(alias, target);
        }
        Ok(out)
    }

    async fn save_alias(&self, alias: &str, target: &str) -> BackendResult<()> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO aliases (alias, target) VALUES (?1, ?2)
             ON CONFLICT(alias) DO UPDATE SET target = ?2",
            rusqlite::params![alias, target],
        )
        .map_err(|e| BackendError::Query(e.to_string()))?;
        drop(conn);
        self.mark_dirty();
        Ok(())
    }

    async fn delete_alias(&self, alias: &str) -> BackendResult<bool> {
        let conn = self.conn.lock();
        let changed = conn
            .execute("DELETE FROM aliases WHERE alias = ?1", [alias])
            .map_err(|e| BackendError::Query(e.to_string()))?;
        drop(conn);
        self.mark_dirty();
        Ok(changed > 0)
    }

    async fn get_proxies(&self) -> BackendResult<Vec<ProxyRecord>> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare("SELECT payload FROM proxies ORDER BY id")
            .map_err(|e| BackendError::Query(e.to_string()))?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| BackendError::Query(e.to_string()))?;
        let mut out = Vec::new();
        for row in rows {
            let payload = row.map_err(|e| BackendError::Query(e.to_string()))?;
            let proxy: ProxyRecord = serde_json::from_str(&payload)
                .map_err(|e| BackendError::Invalid(format!("proxy row: {e}")))?;
            out.push(proxy);
        }
        Ok(out)
    }

    async fn save_proxy(&self, proxy: &ProxyRecord) -> BackendResult<()> {
        let payload = serde_json::to_string(proxy)
            .map_err(|e| BackendError::Invalid(format!("encode proxy: {e}")))?;
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO proxies (id, payload) VALUES (?1, ?2)
             ON CONFLICT(id) DO UPDATE SET payload = ?2",
            rusqlite::params![proxy.id, payload],
        )
        .map_err(|e| BackendError::Query(e.to_string()))?;
        drop(conn);
        self.mark_dirty();
        Ok(())
    }

    async fn delete_proxy(&self, id: &str) -> BackendResult<bool> {
        let conn = self.conn.lock();
        let changed = conn
            .execute("DELETE FROM proxies WHERE id = ?1", [id])
            .map_err(|e| BackendError::Query(e.to_string()))?;
        drop(conn);
        self.mark_dirty();
        Ok(changed > 0)
    }

    async fn record_usage(&self, stat: &UsageRecord) -> BackendResult<u64> {
        // Price before enqueueing so the stored cost matches the rates at
        // the moment of the request, not whenever the writer gets to it.
        // Both rate maps are in-memory snapshots: pricing never takes
        // the connection mutex, so a dashboard scan or a writer insert
        // cannot stall a response behind it. The only wait left is
        // writer-queue backpressure, which is deliberate — blocking
        // briefly beats silently dropping a billing row.
        let persisted = self.persisted_rates_snapshot();
        let declared = self.declared_rates.read().clone();
        let (cost, unpriced) = Self::price(stat, &persisted, &declared);
        let mut record = stat.clone();
        record.cost_micros = cost;
        record.unpriced = unpriced;
        self.mark_dirty();
        self.tx
            .send(Message::Usage(Box::new(record)))
            .await
            .map_err(|_| BackendError::Unavailable("usage writer stopped".into()))?;
        Ok(cost)
    }

    async fn get_usage_metrics(&self) -> BackendResult<UsageMetricsSummary> {
        self.flush().await;
        self.usage_metrics().await
    }

    async fn get_model_usage_aggregates(
        &self,
        window: Duration,
    ) -> BackendResult<HashMap<String, ModelUsageAggregate>> {
        // Flush first so a just-served request is already measured when a
        // client immediately re-reads the model list.
        self.flush().await;
        self.model_usage_aggregates(window).await
    }

    async fn get_spend_micros_since(&self, since_unix_secs: i64) -> BackendResult<u64> {
        // Flush first: the budget gate must see spend that was just
        // recorded, not spend still sitting in the writer queue.
        self.flush().await;
        let conn = self.conn.lock();
        let total: i64 = conn
            .query_row(
                "SELECT COALESCE(SUM(cost_micros), 0) FROM usage WHERE ts >= ?1",
                [since_unix_secs],
                |r| r.get(0),
            )
            .map_err(|e| BackendError::Query(e.to_string()))?;
        Ok(total.max(0) as u64)
    }

    async fn get_cost_breakdown(&self) -> BackendResult<CostBreakdown> {
        self.flush().await;
        self.cost_breakdown().await
    }

    async fn set_rate(&self, model: &str, rates: Rates) -> BackendResult<()> {
        // Write-through: the cache lock is held across the DB write so
        // concurrent `set_rate` calls cannot leave the cache holding
        // the loser's value for a key. `set_rate` is an operator
        // action, not a hot path; pricing only clones the Arc.
        let mut cache = self.persisted_rates.write();
        {
            let conn = self.conn.lock();
            conn.execute(
                "INSERT INTO rates (model, prompt_micros, completion_micros) VALUES (?1, ?2, ?3)
                 ON CONFLICT(model) DO UPDATE SET
                    prompt_micros = ?2, completion_micros = ?3",
                rusqlite::params![
                    model,
                    rates.prompt_micros as i64,
                    rates.completion_micros as i64
                ],
            )
            .map_err(|e| BackendError::Query(e.to_string()))?;
        }
        let mut map = (**cache).clone();
        map.insert(model.to_string(), rates);
        *cache = Arc::new(map);
        drop(cache);
        self.mark_dirty();
        Ok(())
    }

    async fn get_rates(&self) -> BackendResult<HashMap<String, Rates>> {
        Ok((*self.persisted_rates_snapshot()).clone())
    }

    async fn sync_to_disk(&self, path: &str) -> BackendResult<()> {
        self.flush().await;
        self.flush_to_disk(path)
    }
}

// ---------------------------------------------------------------- helpers

/// Rate-table keys for a usage record, most specific first:
/// the exact qualified `provider/model` id, then `provider/<upstream
/// id>`, then the upstream id itself, then the bare last segment.
///
/// Real traffic records `served_model` already qualified (`paid/m`,
/// or `openrouter/vendor/model` when the upstream id contains a
/// slash) with `provider` as its first segment — the same guard
/// `model_usage_aggregates` applies. Prefixing the provider again
/// (`paid/paid/m`) was the bug that left persisted `paid/m` rates
/// unmatched and daily spend at zero. Bare served ids (older rows,
/// direct seeding) qualify through the provider instead.
fn price_keys(record: &UsageRecord) -> Vec<String> {
    let served = record.served_model.as_str();
    let provider = record.provider.as_str();
    // The upstream model id: served with its provider prefix stripped
    // when present, else with any leading segment stripped, else the
    // bare id itself.
    let upstream = if !provider.is_empty() {
        served
            .strip_prefix(provider)
            .and_then(|rest| rest.strip_prefix('/'))
            .unwrap_or_else(|| served.split_once('/').map_or(served, |(_, m)| m))
    } else {
        served.split_once('/').map_or(served, |(_, m)| m)
    };
    let bare = served.rsplit_once('/').map_or(served, |(_, m)| m);

    let mut keys: Vec<String> = Vec::with_capacity(4);
    let mut push = |key: String| {
        if !keys.contains(&key) {
            keys.push(key);
        }
    };
    // Exact qualified id as recorded (or qualified through the
    // provider when the served id is bare).
    if served.contains('/') {
        push(served.to_string());
    } else if !provider.is_empty() {
        push(format!("{provider}/{served}"));
    } else {
        push(served.to_string());
    }
    if !provider.is_empty() {
        push(format!("{provider}/{upstream}"));
    }
    push(upstream.to_string());
    push(bare.to_string());
    keys
}

/// Embedded frontier defaults, built once. Bare-name keys only; they
/// estimate cost when nothing was stated, and lose to any stated
/// price (persisted or declared).
fn frontier_rates() -> &'static HashMap<String, Rates> {
    static FRONTIER: std::sync::OnceLock<HashMap<String, Rates>> = std::sync::OnceLock::new();
    FRONTIER.get_or_init(|| Rates::default_frontier_rates().into_iter().collect())
}

/// Read the persisted rates table. Called at open (and after portable
/// hydration) to fill the in-memory cache; the response path never
/// scans the table.
fn load_persisted_rates(conn: &rusqlite::Connection) -> BackendResult<HashMap<String, Rates>> {
    let mut stmt = conn
        .prepare("SELECT model, prompt_micros, completion_micros FROM rates")
        .map_err(|e| BackendError::Query(e.to_string()))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)? as u64,
                r.get::<_, i64>(2)? as u64,
            ))
        })
        .map_err(|e| BackendError::Query(e.to_string()))?;
    let mut out = HashMap::new();
    for row in rows {
        let (model, p, c) = row.map_err(|e| BackendError::Query(e.to_string()))?;
        out.insert(
            model,
            Rates {
                prompt_micros: p,
                completion_micros: c,
            },
        );
    }
    Ok(out)
}

fn accumulate(
    map: &mut BTreeMap<String, CostLine>,
    key: &str,
    counted: bool,
    prompt: u64,
    completion: u64,
    cost: u64,
    estimated: i64,
) {
    let line = map.entry(key.to_string()).or_insert_with(|| CostLine {
        key: key.to_string(),
        ..Default::default()
    });
    if counted {
        line.requests += 1;
    }
    line.prompt_tokens += prompt;
    line.completion_tokens += completion;
    line.cost_micros += cost;
    if estimated != 0 {
        line.estimated_rows += 1;
    }
}

/// Create any missing tables, migrate/validate what is there, then
/// create indexes. Every step propagates its error: opening a store
/// whose schema cannot accept writes must fail at open, loudly,
/// instead of coming up healthy and silently losing every row.
fn apply_schema(conn: &rusqlite::Connection) -> BackendResult<()> {
    conn.execute_batch(SCHEMA)
        .map_err(|e| BackendError::Query(e.to_string()))?;
    migrate_schema(conn)?;
    conn.execute_batch(SCHEMA_INDEXES)
        .map_err(|e| BackendError::Query(e.to_string()))
}

/// One column of a table, as `PRAGMA table_info` reports it.
struct ColumnInfo {
    name: String,
    not_null: bool,
    has_default: bool,
    primary_key: bool,
}

fn table_columns(conn: &rusqlite::Connection, table: &str) -> BackendResult<Vec<ColumnInfo>> {
    // `table` is always one of this module's own literals.
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .map_err(|e| BackendError::Query(e.to_string()))?;
    let rows = stmt
        .query_map([], |r| {
            Ok(ColumnInfo {
                name: r.get(1)?,
                not_null: r.get::<_, i64>(3)? != 0,
                has_default: r.get::<_, Option<String>>(4)?.is_some(),
                primary_key: r.get::<_, i64>(5)? != 0,
            })
        })
        .map_err(|e| BackendError::Query(e.to_string()))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| BackendError::Query(e.to_string()))
}

/// Columns this build requires to already exist. `cached` /
/// `error_code` / `unpriced` are deliberately absent from the usage
/// list: they are the additive migration below, so an old table
/// lacking them is repaired, while a table missing a core column is
/// incompatible and refused.
const REQUIRED_COLUMNS: &[(&str, &[&str])] = &[
    ("providers", &["id", "payload"]),
    ("combos", &["name", "payload"]),
    ("aliases", &["alias", "target"]),
    ("proxies", &["id", "payload"]),
    ("rates", &["model", "prompt_micros", "completion_micros"]),
    (
        "usage",
        &[
            "id",
            "ts",
            "requested_model",
            "served_model",
            "provider",
            "combo",
            "status",
            "streamed",
            "prompt_tokens",
            "completion_tokens",
            "usage_estimated",
            "latency_ms",
            "failovers",
            "cost_micros",
            "role",
        ],
    ),
];

/// Additive usage columns for databases created before they existed,
/// with the exact DDL the current schema declares.
const ADDITIVE_USAGE_COLUMNS: &[(&str, &str)] = &[
    ("cached", "INTEGER NOT NULL DEFAULT 0"),
    ("error_code", "TEXT"),
    ("unpriced", "INTEGER NOT NULL DEFAULT 0"),
];

/// Validate the existing schema and run the one-time additive
/// migration, stamping `PRAGMA user_version` when it completes.
///
/// The old migration swallowed every ALTER error and backfilled
/// only when its `unpriced` ALTER had just succeeded, so a failed
/// backfill was never retried and an incompatible table opened fine
/// and lost writes. Now: core columns are checked against
/// `table_info` and a missing one refuses the open; only a
/// duplicate-column race (a concurrent opener added it first) is
/// ignored, every other ALTER error propagates; and the backfill
/// runs whenever the version stamp is absent — column already
/// present or not — so a crash or failure between ALTER and UPDATE
/// is retried on the next open, while a stamped database never
/// re-backfills rows that carry the exact flag from pricing time.
///
/// Backfill heuristic, unchanged: a non-cached row with tokens but
/// zero cost was almost certainly unpriced. A stated zero price is
/// indistinguishable in rows written before the stamp existed and
/// may be counted — that ambiguity is inherent to the old rows, and
/// the stamp bounds it to the one migration pass.
fn migrate_schema(conn: &rusqlite::Connection) -> BackendResult<()> {
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .map_err(|e| BackendError::Query(e.to_string()))?;
    if version > SCHEMA_VERSION {
        return Err(BackendError::Query(format!(
            "database schema user_version {version} is newer than this build \
             supports ({SCHEMA_VERSION}); refusing to open rather than mangle it"
        )));
    }

    for (table, required) in REQUIRED_COLUMNS {
        let columns = table_columns(conn, table)?;
        let missing: Vec<&str> = required
            .iter()
            .copied()
            .filter(|col| !columns.iter().any(|c| c.name == *col))
            .collect();
        if !missing.is_empty() {
            return Err(BackendError::Query(format!(
                "incompatible database schema: table `{table}` is missing \
                 column(s) {}; refusing to open rather than lose writes",
                missing.join(", ")
            )));
        }
        if *table == "usage" {
            // An unknown NOT NULL column with no default (e.g. from a
            // newer schema sharing this file) would reject every
            // insert this build makes; refuse instead of losing rows.
            let known = |name: &str| {
                required.contains(&name)
                    || ADDITIVE_USAGE_COLUMNS.iter().any(|(col, _)| *col == name)
            };
            for col in &columns {
                if !known(&col.name) && col.not_null && !col.has_default && !col.primary_key {
                    return Err(BackendError::Query(format!(
                        "incompatible database schema: table `usage` has unknown \
                         NOT NULL column `{}` with no default; refusing to open \
                         rather than lose writes",
                        col.name
                    )));
                }
            }
        }
    }

    let usage_columns = table_columns(conn, "usage")?;
    for (col, ddl) in ADDITIVE_USAGE_COLUMNS {
        if usage_columns.iter().any(|c| c.name == *col) {
            continue;
        }
        match conn.execute(&format!("ALTER TABLE usage ADD COLUMN {col} {ddl}"), []) {
            Ok(_) => {}
            // A concurrent opener added it between the check and the
            // ALTER: the column exists, which is all we need. Every
            // other failure is real and propagates.
            Err(e) if e.to_string().contains("duplicate column") => {}
            Err(e) => return Err(BackendError::Query(e.to_string())),
        }
    }

    if version < SCHEMA_VERSION {
        conn.execute(
            "UPDATE usage SET unpriced = 1
             WHERE cached = 0 AND cost_micros = 0
               AND (prompt_tokens + completion_tokens) > 0",
            [],
        )
        .map_err(|e| BackendError::Query(e.to_string()))?;
        conn.pragma_update(None, "user_version", SCHEMA_VERSION)
            .map_err(|e| BackendError::Query(e.to_string()))?;
    }
    Ok(())
}

fn existing_provider(conn: &rusqlite::Connection, id: &str) -> Option<Provider> {
    let payload: String = conn
        .query_row("SELECT payload FROM providers WHERE id = ?1", [id], |r| {
            r.get(0)
        })
        .ok()?;
    serde_json::from_str(&payload).ok()
}

fn existing_combo(conn: &rusqlite::Connection, name: &str) -> Option<Combo> {
    let payload: String = conn
        .query_row("SELECT payload FROM combos WHERE name = ?1", [name], |r| {
            r.get(0)
        })
        .ok()?;
    serde_json::from_str(&payload).ok()
}

fn write_usage(conn: &Arc<Mutex<rusqlite::Connection>>, record: &UsageRecord) -> BackendResult<()> {
    let c = conn.lock();
    c.execute(
        "INSERT INTO usage (ts, requested_model, served_model, provider, combo, status,
                            streamed, prompt_tokens, completion_tokens, usage_estimated,
                            latency_ms, failovers, cost_micros, role, cached, error_code, unpriced)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17)",
        rusqlite::params![
            record.ts,
            record.requested_model,
            record.served_model,
            record.provider,
            record.combo,
            record.status as i64,
            record.streamed as i64,
            record.prompt_tokens as i64,
            record.completion_tokens as i64,
            record.usage_estimated as i64,
            record.latency.as_millis() as i64,
            record.failovers as i64,
            record.cost_micros as i64,
            record.role,
            record.cached as i64,
            record.error_code,
            record.unpriced as i64,
        ],
    )
    .map_err(|e| BackendError::Query(e.to_string()))?;
    Ok(())
}

fn row_to_stored(r: &rusqlite::Row<'_>) -> rusqlite::Result<StoredUsage> {
    let ts_secs: i64 = r.get(1)?;
    let record = UsageRecord {
        requested_model: r.get(2)?,
        served_model: r.get(3)?,
        provider: r.get(4)?,
        combo: r.get(5)?,
        status: r.get::<_, i64>(6)? as u16,
        streamed: r.get::<_, i64>(7)? != 0,
        prompt_tokens: r.get::<_, i64>(8)? as u32,
        completion_tokens: r.get::<_, i64>(9)? as u32,
        usage_estimated: r.get::<_, i64>(10)? != 0,
        latency: Duration::from_millis(r.get::<_, i64>(11)? as u64),
        failovers: r.get::<_, i64>(12)? as u32,
        cost_micros: r.get::<_, i64>(13)? as u64,
        ts: ts_secs,
        role: r.get(14).ok(),
        cached: r.get::<_, i64>(15).unwrap_or(0) != 0,
        error_code: r.get(16).ok().flatten(),
        unpriced: r.get::<_, i64>(17).unwrap_or(0) != 0,
    };
    Ok(StoredUsage {
        id: r.get(0)?,
        ts_ms: ts_secs.saturating_mul(1000),
        record,
    })
}

/// Nearest-rank percentile over a sorted slice.
fn percentile(sorted: &[u64], p: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let rank = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[rank.min(sorted.len() - 1)]
}

fn sqlite_err(e: rusqlite::Error) -> StorageError {
    StorageError::Sqlite(e.to_string())
}

pub(crate) fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs() as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ModelRecord;

    fn temp_db(name: &str) -> (String, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "vibe-router-storage-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        (dir.join("usage.db").to_string_lossy().into_owned(), dir)
    }

    fn record(model: &str) -> UsageRecord {
        UsageRecord {
            requested_model: model.into(),
            served_model: "p/m1".into(),
            provider: "p".into(),
            combo: Some("chain".into()),
            status: 200,
            streamed: false,
            prompt_tokens: 10,
            completion_tokens: 5,
            usage_estimated: false,
            latency: Duration::from_millis(42),
            failovers: 0,
            ..UsageRecord::default()
        }
    }

    #[tokio::test]
    async fn round_trip_preserves_every_field() {
        let (path, dir) = temp_db("roundtrip");
        let store = SqliteStore::open(&path).await.unwrap();
        store.append(record("chain"));
        store.flush().await;
        let rows = store.recent(10).unwrap();
        assert_eq!(rows.len(), 1);
        let r = &rows[0].record;
        assert_eq!(r.requested_model, "chain");
        assert_eq!(r.served_model, "p/m1");
        assert_eq!(r.provider, "p");
        assert_eq!(r.combo.as_deref(), Some("chain"));
        assert_eq!(r.status, 200);
        assert!(!r.streamed);
        assert_eq!((r.prompt_tokens, r.completion_tokens), (10, 5));
        assert!(!r.usage_estimated);
        assert_eq!(r.latency, Duration::from_millis(42));
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn single_usage_write_per_record_usage() {
        let (path, dir) = temp_db("single-write");
        let store = SqliteStore::open(&path).await.unwrap();
        store.record_usage(&record("chain")).await.unwrap();
        store.flush().await;
        assert_eq!(store.recent(10).unwrap().len(), 1);
        assert_eq!(store.totals().unwrap().requests, 1);
        assert_eq!(store.get_usage_metrics().await.unwrap().requests, 1);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn concurrent_snapshots_keep_the_disk_image_intact() {
        // The periodic portable flush and the shutdown flush can overlap; both
        // write the same `tmp.<pid>` path, so the snapshot must be serialized.
        let dir = std::env::temp_dir().join(format!("vr-snap-conc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("p.db");
        let path_str = path.to_string_lossy().into_owned();
        let store = Arc::new(SqliteStore::open_portable(&path).unwrap());
        store.append(record("m"));

        let mut handles = Vec::new();
        for _ in 0..2 {
            let store = store.clone();
            let path = path_str.clone();
            handles.push(std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                rt.block_on(async move { store.sync_to_disk(&path).await })
            }));
        }
        for h in handles {
            h.join().unwrap().expect("snapshot succeeded");
        }

        let conn = rusqlite::Connection::open(&path).unwrap();
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM usage", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1, "concurrent snapshots must not corrupt the image");
        drop(conn);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn estimated_flag_survives_the_database() {
        let (path, dir) = temp_db("estimated");
        let store = SqliteStore::open(&path).await.unwrap();
        let mut est = record("m");
        est.usage_estimated = true;
        store.append(est);
        store.append(record("m"));
        store.flush().await;
        let rows = store.recent(10).unwrap();
        let estimated = rows.iter().filter(|x| x.record.usage_estimated).count();
        let reported = rows.iter().filter(|x| !x.record.usage_estimated).count();
        assert_eq!((estimated, reported), (1, 1));
        assert_eq!(store.totals().unwrap().estimated_usage_rows, 1);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn totals_aggregate_correctly() {
        let (path, dir) = temp_db("totals");
        let store = SqliteStore::open(&path).await.unwrap();
        for i in 0..3 {
            let mut r = record("m");
            r.status = if i == 2 { 500 } else { 200 };
            r.prompt_tokens = 100;
            r.completion_tokens = 10;
            store.append(r);
        }
        store.flush().await;
        let t = store.totals().unwrap();
        assert_eq!(t.requests, 3);
        assert_eq!(t.succeeded, 2);
        assert_eq!(t.failed, 1);
        assert_eq!(t.prompt_tokens, 300);
        assert_eq!(t.completion_tokens, 30);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn recent_orders_newest_first_and_respects_limit() {
        let (path, dir) = temp_db("order");
        let store = SqliteStore::open(&path).await.unwrap();
        for i in 0..5 {
            store.append(record(&format!("m{i}")));
        }
        store.flush().await;
        let rows = store.recent(2).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].record.requested_model, "m4");
        assert_eq!(rows[1].record.requested_model, "m3");
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn reopen_keeps_history() {
        let (path, dir) = temp_db("reopen");
        {
            let store = SqliteStore::open(&path).await.unwrap();
            store.append(record("m"));
            store.flush().await;
        }
        let store = SqliteStore::open(&path).await.unwrap();
        assert_eq!(store.recent(10).unwrap().len(), 1);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn runtime_combos_round_trip_through_sqlite() {
        let (path, dir) = temp_db("combos");
        let store = SqliteStore::open(&path).await.unwrap();
        store
            .upsert_combo(&RuntimeCombo {
                name: "cheap".into(),
                description: Some("subscription then free".into()),
                models: vec!["a/x".into(), "b/y".into()],
                created_at: None,
                updated_at: None,
            })
            .unwrap();
        let listed = store.list_combos().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].models, vec!["a/x", "b/y"]);
        assert_eq!(
            listed[0].description.as_deref(),
            Some("subscription then free")
        );

        store
            .upsert_combo(&RuntimeCombo {
                name: "cheap".into(),
                description: None,
                models: vec!["c/z".into()],
                created_at: None,
                updated_at: None,
            })
            .unwrap();
        let listed = store.list_combos().unwrap();
        assert_eq!(listed.len(), 1, "upsert replaces, never appends");
        assert_eq!(listed[0].models, vec!["c/z"]);
        assert_eq!(listed[0].description, None);

        store.flush().await;
        drop(store);
        let reopened = SqliteStore::open(&path).await.unwrap();
        assert_eq!(reopened.list_combos().unwrap()[0].models, vec!["c/z"]);
        assert!(ComboStore::delete_combo(&reopened, "cheap").unwrap());
        assert!(!ComboStore::delete_combo(&reopened, "cheap").unwrap());
        assert!(reopened.list_combos().unwrap().is_empty());
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn runtime_providers_round_trip_through_sqlite() {
        let (path, dir) = temp_db("providers");
        let store = SqliteStore::open(&path).await.unwrap();
        let provider = RuntimeProvider {
            id: "custom-llm".into(),
            display_name: Some("Custom LLM".into()),
            base_url: "http://localhost:8080/v1".into(),
            format: Some("openai".into()),
            auth_scheme: Some("Bearer".into()),
            auth_secret: Some("env:CUSTOM_KEY".into()),
            api_keys: vec!["sk-key-1".into(), "sk-key-2".into()],
            key_strategy: Some("least-loaded".into()),
            headers: vec![("x-api".into(), "1".into())],
            models: vec![crate::RuntimeModel {
                id: "model-1".into(),
                name: Some("Model 1".into()),
                context: Some(32768),
                max_output: Some(4096),
                effort_levels: Some(vec!["low".into(), "high".into()]),
                supports_tools: Some(true),
                supports_vision: None,
                free: Some(false),
                price_micros: Some(crate::PriceMicros {
                    prompt: 100,
                    completion: 200,
                }),
                tier: Some("strong".into()),
                quality_score: Some(0.9),
                quality_source: Some("benchmark:test".into()),
            }],
            passthrough: true,
            enabled: Some(false),
            last_health_check: Some(456),
        };
        store.upsert_provider(&provider).unwrap();
        let listed = store.list_providers().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, "custom-llm");
        assert_eq!(listed[0].models.len(), 1);
        assert_eq!(listed[0].models[0].id, "model-1");
        assert_eq!(
            listed[0].models[0].effort_levels,
            Some(vec!["low".to_string(), "high".to_string()]),
            "effort ladder must survive the storage round-trip"
        );
        assert_eq!(listed[0].models[0].supports_tools, Some(true));
        assert_eq!(listed[0].models[0].free, Some(false));
        assert_eq!(listed[0].models[0].tier.as_deref(), Some("strong"));
        assert_eq!(listed[0].models[0].quality_score, Some(0.9));
        assert_eq!(
            listed[0].models[0].quality_source.as_deref(),
            Some("benchmark:test")
        );
        assert_eq!(
            listed[0].models[0].price_micros,
            Some(crate::PriceMicros {
                prompt: 100,
                completion: 200
            })
        );
        assert_eq!(listed[0].api_keys, vec!["sk-key-1", "sk-key-2"]);
        assert_eq!(listed[0].key_strategy.as_deref(), Some("least-loaded"));

        store.flush().await;
        drop(store);
        let reopened = SqliteStore::open(&path).await.unwrap();
        assert_eq!(reopened.list_providers().unwrap().len(), 1);
        assert!(ProviderStore::delete_provider(&reopened, "custom-llm").unwrap());
        assert!(!ProviderStore::delete_provider(&reopened, "custom-llm").unwrap());
        assert!(reopened.list_providers().unwrap().is_empty());
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn unified_schema_serves_both_trait_surfaces() {
        // The sync ComboStore and async StorageBackend must see the same rows:
        // one owner, one schema.
        let store = SqliteStore::open_in_memory().await.unwrap();
        store
            .upsert_combo(&RuntimeCombo {
                name: "shared".into(),
                description: None,
                models: vec!["a/x".into()],
                created_at: None,
                updated_at: None,
            })
            .unwrap();
        let async_view = store.get_combos().await.unwrap();
        assert_eq!(async_view.len(), 1);
        assert_eq!(async_view[0].name, "shared");

        store
            .save_provider(&Provider {
                models: vec![ModelRecord::new("m")],
                ..Provider::new("a", "https://a.test/v1")
            })
            .await
            .unwrap();
        assert_eq!(store.list_providers().unwrap().len(), 1);
    }

    // -- pricing: key shapes, declared prices, rates cache -------------

    fn priced_record(provider: &str, served: &str) -> UsageRecord {
        UsageRecord {
            requested_model: served.into(),
            served_model: served.into(),
            provider: provider.into(),
            status: 200,
            prompt_tokens: 1_000_000,
            completion_tokens: 0,
            ..UsageRecord::default()
        }
    }

    fn rate(prompt_micros: u64) -> Rates {
        Rates {
            prompt_micros,
            completion_micros: 0,
        }
    }

    #[test]
    fn price_keys_cover_every_served_shape_most_specific_first() {
        // Real traffic: served already qualified, provider is its
        // first segment. The old lookup prefixed again (`paid/paid/m`)
        // and never matched a persisted `paid/m` rate.
        assert_eq!(
            price_keys(&priced_record("paid", "paid/m")),
            vec!["paid/m", "m"]
        );
        // Bare served id qualifies through the provider.
        assert_eq!(price_keys(&priced_record("paid", "m")), vec!["paid/m", "m"]);
        // Upstream id containing a slash: exact, provider/upstream,
        // upstream, bare last segment.
        assert_eq!(
            price_keys(&priced_record("openrouter", "openrouter/vendor/model")),
            vec!["openrouter/vendor/model", "vendor/model", "model"]
        );
        // Provider prefix mismatch: exact recorded id first, then the
        // serving provider's qualified form, then bare.
        assert_eq!(
            price_keys(&priced_record("paid", "other/m")),
            vec!["other/m", "paid/m", "m"]
        );
        // No provider (error rows): qualified id, upstream, bare.
        assert_eq!(
            price_keys(&priced_record("", "paid/m")),
            vec!["paid/m", "m"]
        );
    }

    #[tokio::test]
    async fn qualified_served_model_matches_persisted_rate() {
        // Regression: spend stayed 0 (and the daily budget never
        // tripped) because pricing looked up `paid/paid/m`.
        let store = SqliteStore::open_in_memory().await.unwrap();
        store.set_rate("paid/m", rate(1_000_000)).await.unwrap();
        let cost = store
            .record_usage(&priced_record("paid", "paid/m"))
            .await
            .unwrap();
        assert_eq!(cost, 1_000_000);
        store.flush().await;
        assert_eq!(
            store.get_spend_micros_since(0).await.unwrap(),
            1_000_000,
            "recorded spend must accrue for the budget gate"
        );
    }

    #[tokio::test]
    async fn price_lookup_order_exact_then_provider_then_bare() {
        let store = SqliteStore::open_in_memory().await.unwrap();
        store.set_rate("m", rate(3_000_000)).await.unwrap();
        store.set_rate("paid/m", rate(1_000_000)).await.unwrap();
        // Exact qualified beats the bare-name rate.
        assert_eq!(
            store
                .record_usage(&priced_record("paid", "paid/m"))
                .await
                .unwrap(),
            1_000_000
        );
        // Bare served id resolves provider/bare before bare.
        assert_eq!(
            store
                .record_usage(&priced_record("paid", "m"))
                .await
                .unwrap(),
            1_000_000
        );
        // A different provider falls back to the bare-name rate.
        assert_eq!(
            store
                .record_usage(&priced_record("other", "other/m"))
                .await
                .unwrap(),
            3_000_000
        );
    }

    #[tokio::test]
    async fn declared_price_micros_prices_usage_without_persisting() {
        let store = SqliteStore::open_in_memory().await.unwrap();
        store.set_declared_rates(HashMap::from([("paid/m".to_string(), rate(2_000_000))]));
        assert_eq!(
            store
                .record_usage(&priced_record("paid", "paid/m"))
                .await
                .unwrap(),
            2_000_000,
            "a stated price must price usage even with no persisted rate"
        );
        // Declared prices are not seeded into the rates table and are
        // not advertised as persisted operator rates.
        assert!(store.get_rates().await.unwrap().is_empty());
        // Replacing the declared map removes the price again.
        store.set_declared_rates(HashMap::new());
        assert_eq!(
            store
                .record_usage(&priced_record("paid", "paid/m"))
                .await
                .unwrap(),
            0
        );
        assert_eq!(store.get_cost_breakdown().await.unwrap().unpriced_rows, 1);
    }

    #[tokio::test]
    async fn pricing_precedence_persisted_then_declared_then_frontier() {
        let store = SqliteStore::open_in_memory().await.unwrap();
        // Declared price for a frontier-named model beats the
        // embedded default (gpt-4o frontier prompt is 2_500_000).
        store.set_declared_rates(HashMap::from([(
            "openai/gpt-4o".to_string(),
            rate(100_000),
        )]));
        assert_eq!(
            store
                .record_usage(&priced_record("openai", "openai/gpt-4o"))
                .await
                .unwrap(),
            100_000
        );
        // A persisted operator rate beats the declared price.
        store
            .set_rate("openai/gpt-4o", rate(200_000))
            .await
            .unwrap();
        assert_eq!(
            store
                .record_usage(&priced_record("openai", "openai/gpt-4o"))
                .await
                .unwrap(),
            200_000
        );
        // With neither stated, the frontier default still estimates.
        let fresh = SqliteStore::open_in_memory().await.unwrap();
        assert_eq!(
            fresh
                .record_usage(&priced_record("openai", "openai/gpt-4o"))
                .await
                .unwrap(),
            2_500_000
        );
    }

    #[tokio::test]
    async fn declared_zero_price_is_priced_free_not_unpriced() {
        let store = SqliteStore::open_in_memory().await.unwrap();
        store.set_declared_rates(HashMap::from([("freeprov/m".to_string(), rate(0))]));
        assert_eq!(
            store
                .record_usage(&priced_record("freeprov", "freeprov/m"))
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            store.get_cost_breakdown().await.unwrap().unpriced_rows,
            0,
            "a stated zero price is known-free, not unknown"
        );
    }

    #[tokio::test]
    async fn set_rate_write_through_and_cache_loads_at_open() {
        let (path, dir) = temp_db("rates-cache");
        {
            let store = SqliteStore::open(&path).await.unwrap();
            store.set_rate("paid/m", rate(1_000_000)).await.unwrap();
            // Write-through: the very next record prices at the new
            // rate without a restart.
            assert_eq!(
                store
                    .record_usage(&priced_record("paid", "paid/m"))
                    .await
                    .unwrap(),
                1_000_000
            );
            store.set_rate("paid/m", rate(4_000_000)).await.unwrap();
            assert_eq!(
                store
                    .record_usage(&priced_record("paid", "paid/m"))
                    .await
                    .unwrap(),
                4_000_000
            );
            store.flush().await;
        }
        // Reopen: the cache loads persisted rates at open.
        let reopened = SqliteStore::open(&path).await.unwrap();
        assert_eq!(
            reopened
                .record_usage(&priced_record("paid", "paid/m"))
                .await
                .unwrap(),
            4_000_000
        );
        assert_eq!(
            reopened.get_rates().await.unwrap()["paid/m"],
            rate(4_000_000)
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn portable_hydration_reloads_rates_cache() {
        let (path, dir) = temp_db("rates-portable");
        {
            let store = SqliteStore::open(&path).await.unwrap();
            store.set_rate("paid/m", rate(1_000_000)).await.unwrap();
            store.flush().await;
        }
        // Hydration replaces the in-memory image; pricing must see
        // the hydrated rates, not the empty pre-hydration cache.
        let portable = SqliteStore::open_portable(&path).unwrap();
        assert_eq!(
            portable
                .record_usage(&priced_record("paid", "paid/m"))
                .await
                .unwrap(),
            1_000_000
        );
        std::fs::remove_dir_all(dir).ok();
    }
    #[tokio::test]
    async fn sync_upsert_preserves_disabled_provider_and_health_stamp() {
        let store = SqliteStore::open_in_memory().await.unwrap();
        let mut provider = RuntimeProvider {
            id: "p".into(),
            display_name: None,
            base_url: "https://p.test/v1".into(),
            format: Some("openai".into()),
            auth_scheme: None,
            auth_secret: None,
            api_keys: vec![],
            key_strategy: None,
            headers: vec![],
            models: vec![],
            passthrough: false,
            enabled: Some(false),
            last_health_check: Some(777),
        };
        store.upsert_provider(&provider).unwrap();
        // A later upsert that does not mention enabled/health (the
        // key-add / dashboard-edit shape) must preserve both.
        provider.enabled = None;
        provider.last_health_check = None;
        provider.base_url = "https://p2.test/v1".into();
        store.upsert_provider(&provider).unwrap();
        let listed = store.list_providers().unwrap();
        assert_eq!(listed[0].enabled, Some(false), "must not resurrect");
        assert_eq!(listed[0].last_health_check, Some(777), "must not wipe");
        assert_eq!(listed[0].base_url, "https://p2.test/v1");
        // Explicit re-enable still works.
        provider.enabled = Some(true);
        store.upsert_provider(&provider).unwrap();
        assert_eq!(store.list_providers().unwrap()[0].enabled, Some(true));
    }

    #[tokio::test]
    async fn combo_upsert_preserves_created_at() {
        let store = SqliteStore::open_in_memory().await.unwrap();
        let mut combo = RuntimeCombo {
            name: "cheap".into(),
            description: None,
            models: vec!["a/x".into()],
            created_at: Some(1000),
            updated_at: None,
        };
        store.upsert_combo(&combo).unwrap();
        assert_eq!(store.list_combos().unwrap()[0].created_at, Some(1000));
        // Edit without created_at: preserved, not reset to now.
        combo.created_at = None;
        combo.models = vec!["b/y".into()];
        store.upsert_combo(&combo).unwrap();
        let listed = store.list_combos().unwrap();
        assert_eq!(listed[0].created_at, Some(1000));
        assert!(listed[0].updated_at.unwrap() >= 1000);
        // Async surface agrees.
        let async_view = store.get_combos().await.unwrap();
        assert_eq!(async_view[0].created_at, Some(1000));
    }

    #[tokio::test]
    async fn unpriced_rows_survive_restart() {
        let (path, dir) = temp_db("unpriced-restart");
        {
            let store = SqliteStore::open(&path).await.unwrap();
            // No rate anywhere for p/m1: unpriced.
            store.record_usage(&record("p/m1")).await.unwrap();
            store.flush().await;
            assert_eq!(store.get_cost_breakdown().await.unwrap().unpriced_rows, 1);
            assert!(store.recent(1).unwrap()[0].record.unpriced);
        }
        let reopened = SqliteStore::open(&path).await.unwrap();
        assert_eq!(
            reopened.get_cost_breakdown().await.unwrap().unpriced_rows,
            1,
            "unpriced count is persisted, not an in-memory counter"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// Write a raw fixture database at `path`, replacing any leftover
    /// from a previous failed run (temp dirs are keyed by thread id,
    /// which repeats across processes).
    fn raw_fixture(path: &str, ddl_and_rows: &str) {
        for suffix in ["", "-wal", "-shm"] {
            std::fs::remove_file(format!("{path}{suffix}")).ok();
        }
        let conn = rusqlite::Connection::open(path).unwrap();
        conn.execute_batch(ddl_and_rows).unwrap();
    }

    #[tokio::test]
    async fn old_schema_usage_table_migrates_and_backfills() {
        // Golden old-schema fixture (batch 4a): a usage table from
        // before `cached` / `error_code` / `unpriced` existed, with a
        // priced row, an unpriced row (tokens, zero cost), and a
        // zero-token cache-hit row. Opening must add the columns,
        // backfill only the unpriced row, stamp user_version, and
        // keep every read/write surface working.
        let (path, dir) = temp_db("old-schema");
        raw_fixture(
            &path,
            "CREATE TABLE usage (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                ts INTEGER NOT NULL, requested_model TEXT NOT NULL,
                served_model TEXT NOT NULL, provider TEXT NOT NULL,
                combo TEXT, status INTEGER NOT NULL, streamed INTEGER NOT NULL,
                prompt_tokens INTEGER NOT NULL, completion_tokens INTEGER NOT NULL,
                usage_estimated INTEGER NOT NULL, latency_ms INTEGER NOT NULL,
                failovers INTEGER NOT NULL, cost_micros INTEGER NOT NULL DEFAULT 0,
                role TEXT
            );
            INSERT INTO usage (ts, requested_model, served_model, provider, status,
                streamed, prompt_tokens, completion_tokens, usage_estimated,
                latency_ms, failovers, cost_micros, role) VALUES
                (1700000001, 'p/m1', 'p/m1', 'p', 200, 0, 10, 5, 0, 42, 0, 500, 'chat'),
                (1700000002, 'p/m2', 'p/m2', 'p', 200, 0, 10, 5, 0, 42, 0, 0, NULL),
                (1700000003, 'p/m1', 'p/m1', 'p', 200, 0, 0, 0, 0, 1, 0, 0, NULL);",
        );
        let store = SqliteStore::open(&path).await.unwrap();
        let rows = store.recent(10).unwrap();
        assert_eq!(rows.len(), 3);
        let by_model = |m: &str| {
            rows.iter()
                .find(|r| r.record.served_model == m && r.record.prompt_tokens > 0)
                .unwrap()
        };
        assert!(!by_model("p/m1").record.unpriced, "priced row stays priced");
        assert_eq!(by_model("p/m1").record.cost_micros, 500);
        assert_eq!(by_model("p/m1").record.role.as_deref(), Some("chat"));
        assert!(
            by_model("p/m2").record.unpriced,
            "zero-cost tokens backfilled"
        );
        let zero_token = rows.iter().find(|r| r.record.prompt_tokens == 0).unwrap();
        assert!(
            !zero_token.record.unpriced,
            "zero-token row is not unpriced"
        );
        assert!(!zero_token.record.cached, "old rows read cached=false");
        assert_eq!(zero_token.record.error_code, None);
        let totals = store.totals().unwrap();
        assert_eq!(totals.requests, 3);
        assert_eq!((totals.prompt_tokens, totals.completion_tokens), (20, 10));
        let breakdown = store.get_cost_breakdown().await.unwrap();
        assert_eq!(breakdown.total_micros, 500);
        assert_eq!(breakdown.unpriced_rows, 1);

        // Columns exist and the schema version is stamped.
        let conn = rusqlite::Connection::open(&path).unwrap();
        let mut stmt = conn.prepare("PRAGMA table_info(usage)").unwrap();
        let cols: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(1))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        for col in ["cached", "error_code", "unpriced"] {
            assert!(cols.iter().any(|c| c == col), "missing {col}: {cols:?}");
        }
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert!(version >= 1, "user_version stamped, got {version}");
        drop(stmt);
        drop(conn);

        // New writes succeed on the migrated table, and a stated-free
        // row (exact unpriced=false) is not flipped by a later reopen:
        // the backfill runs once, gated by the version stamp.
        store.set_declared_rates(HashMap::from([(
            "p/m1".to_string(),
            Rates {
                prompt_micros: 0,
                completion_micros: 0,
            },
        )]));
        store.record_usage(&record("p/m1")).await.unwrap();
        store.flush().await;
        assert_eq!(store.recent(10).unwrap().len(), 4);
        assert!(!store.recent(1).unwrap()[0].record.unpriced);
        let reopened = SqliteStore::open(&path).await.unwrap();
        assert_eq!(
            reopened.get_cost_breakdown().await.unwrap().unpriced_rows,
            1,
            "reopen must not re-backfill exact rows"
        );
        assert!(!reopened.recent(1).unwrap()[0].record.unpriced);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn unpriced_backfill_retries_when_column_exists_but_unstamped() {
        // Regression (batch 4a): the old migration backfilled only
        // when its ALTER had just succeeded and swallowed every
        // error, so a backfill that failed (or a crash between ALTER
        // and UPDATE) was never retried — the column existed with
        // every row reading priced. With no version stamp, opening
        // must run the backfill.
        let (path, dir) = temp_db("backfill-retry");
        raw_fixture(
            &path,
            "CREATE TABLE usage (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                ts INTEGER NOT NULL, requested_model TEXT NOT NULL,
                served_model TEXT NOT NULL, provider TEXT NOT NULL,
                combo TEXT, status INTEGER NOT NULL, streamed INTEGER NOT NULL,
                prompt_tokens INTEGER NOT NULL, completion_tokens INTEGER NOT NULL,
                usage_estimated INTEGER NOT NULL, latency_ms INTEGER NOT NULL,
                failovers INTEGER NOT NULL, cost_micros INTEGER NOT NULL DEFAULT 0,
                role TEXT, cached INTEGER NOT NULL DEFAULT 0,
                error_code TEXT, unpriced INTEGER NOT NULL DEFAULT 0
            );
            INSERT INTO usage (ts, requested_model, served_model, provider, status,
                streamed, prompt_tokens, completion_tokens, usage_estimated,
                latency_ms, failovers, cost_micros) VALUES
                (1700000001, 'p/m1', 'p/m1', 'p', 200, 0, 10, 5, 0, 42, 0, 500),
                (1700000002, 'p/m2', 'p/m2', 'p', 200, 0, 10, 5, 0, 42, 0, 0);",
        );
        let store = SqliteStore::open(&path).await.unwrap();
        assert_eq!(store.get_cost_breakdown().await.unwrap().unpriced_rows, 1);
        let rows = store.recent(10).unwrap();
        let unpriced = rows
            .iter()
            .find(|r| r.record.served_model == "p/m2")
            .unwrap();
        assert!(unpriced.record.unpriced, "backfill retried on open");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn incompatible_usage_schema_fails_open_loudly() {
        // Regression (batch 4a): a usage table missing a core column
        // opened fine and then silently lost every write. Open must
        // refuse, naming the missing column.
        for (name, missing) in [("no-role", "role"), ("no-requested", "requested_model")] {
            let (path, dir) = temp_db(name);
            let columns = [
                "id INTEGER PRIMARY KEY AUTOINCREMENT",
                "ts INTEGER NOT NULL",
                "requested_model TEXT NOT NULL",
                "served_model TEXT NOT NULL",
                "provider TEXT NOT NULL",
                "combo TEXT",
                "status INTEGER NOT NULL",
                "streamed INTEGER NOT NULL",
                "prompt_tokens INTEGER NOT NULL",
                "completion_tokens INTEGER NOT NULL",
                "usage_estimated INTEGER NOT NULL",
                "latency_ms INTEGER NOT NULL",
                "failovers INTEGER NOT NULL",
                "cost_micros INTEGER NOT NULL DEFAULT 0",
                "role TEXT",
                "cached INTEGER NOT NULL DEFAULT 0",
                "error_code TEXT",
                "unpriced INTEGER NOT NULL DEFAULT 0",
            ]
            .into_iter()
            .filter(|c| !c.starts_with(missing))
            .collect::<Vec<_>>()
            .join(", ");
            raw_fixture(&path, &format!("CREATE TABLE usage ({columns});"));
            let err = SqliteStore::open_sync(&path)
                .err()
                .unwrap_or_else(|| panic!("open must reject usage missing {missing}"));
            assert!(
                err.to_string().contains(missing),
                "error names the missing column {missing}: {err}"
            );
            std::fs::remove_dir_all(dir).ok();
        }
    }

    #[test]
    fn future_user_version_fails_open_loudly() {
        // A database stamped by a newer schema must not be opened
        // (and mangled) by this build.
        let (path, dir) = temp_db("future-version");
        raw_fixture(&path, "PRAGMA user_version = 999;");
        let err = SqliteStore::open_sync(&path)
            .err()
            .expect("open must reject a future schema version");
        assert!(err.to_string().contains("999"), "{err}");
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn old_shape_provider_and_combo_payloads_round_trip() {
        // Payloads written before newer fields existed (no enabled /
        // format / auth_scheme / model metadata / combo timestamps)
        // must read back with honest defaults and survive a re-save.
        let (path, dir) = temp_db("old-payloads");
        raw_fixture(
            &path,
            "CREATE TABLE providers (id TEXT PRIMARY KEY, payload TEXT NOT NULL);
             CREATE TABLE combos (name TEXT PRIMARY KEY, payload TEXT NOT NULL);
             INSERT INTO providers VALUES
                ('oldp', '{\"id\":\"oldp\",\"base_url\":\"https://old.test/v1\",\"api_keys\":[\"k\"],\"models\":[{\"id\":\"m1\"}]}');
             INSERT INTO combos VALUES
                ('oldc', '{\"name\":\"oldc\",\"models\":[\"oldp/m1\"]}');",
        );
        let store = SqliteStore::open(&path).await.unwrap();
        let providers = store.get_providers().await.unwrap();
        assert_eq!(providers.len(), 1);
        let p = &providers[0];
        assert_eq!(p.id, "oldp");
        assert!(p.enabled, "absent enabled reads as enabled");
        assert_eq!(p.format, "openai");
        assert_eq!(p.auth_scheme, "Bearer");
        assert_eq!(p.models.len(), 1);
        assert_eq!(p.models[0].id, "m1");
        assert_eq!(p.models[0].price_micros, None, "absent price is unknown");
        assert_eq!(store.list_providers().unwrap().len(), 1);
        let combos = store.get_combos().await.unwrap();
        assert_eq!(combos.len(), 1);
        assert_eq!(combos[0].models, vec!["oldp/m1".to_string()]);
        assert_eq!(store.list_combos().unwrap().len(), 1);

        store.save_provider(p).await.unwrap();
        store.save_combo(&combos[0]).await.unwrap();
        assert_eq!(store.get_providers().await.unwrap()[0], *p);
        let combo = &store.get_combos().await.unwrap()[0];
        assert_eq!(combo.name, "oldc");
        assert_eq!(combo.models, vec!["oldp/m1".to_string()]);
        std::fs::remove_dir_all(dir).ok();
    }
}
