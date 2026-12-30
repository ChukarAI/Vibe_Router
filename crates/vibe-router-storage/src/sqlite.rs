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
//! atomically (fsynced temp file + rename) on a timer and at shutdown — zero
//! flash wear during traffic. A portable store stamps the disk file at
//! hydration and after each of its own flushes; a flush that finds the file
//! changed since then (a second portable process, or a direct CLI write
//! while it runs) refuses to overwrite that state instead of clobbering it
//! last-flusher-wins. Run only one portable process per database file.
//!
//! # Usage retention and the rollup
//!
//! Raw `usage` rows are kept for a bounded window (default 90 days;
//! see [`SqliteStore::set_usage_retention_days`]). The writer thread
//! periodically folds expired rows into `usage_rollup` — one row per
//! UTC day × provider × served model × combo × role — and deletes the
//! raw rows in the same transaction, in bounded batches. Counts,
//! token sums, and costs in the rollup are exact, so `totals`,
//! `get_usage_metrics`, and `get_cost_breakdown` (rollup sums + raw
//! sums) never change when a prune runs. Latency percentiles are the
//! one approximation: the rollup stores a fixed-bucket histogram, so
//! once any pruned row contributes, p50/p95/p99 report the upper
//! bound of the bucket containing the rank instead of the exact
//! sample (the mean stays exact — the rollup keeps the latency sum).
//! With no rollup contribution and at most
//! `EXACT_LATENCY_MAX_ROWS` raw rows, percentiles are exact.
//!
//! Two guards bound every prune regardless of configuration: rows
//! younger than 48 hours are never folded (the UTC-day budget spend
//! and the trailing-24h model aggregates read raw rows), and the
//! newest 5,000 rows are always kept raw (so `recent` never empties
//! on a quiet router).
//!
//! The prune's "now" is itself guarded (`PruneClock`): the cutoff
//! derives from the wall clock, so a forward wall-clock jump (an
//! NTP correction, a VM resume) would otherwise mass-fold live raw
//! history irreversibly. The effective prune time never retreats
//! and advances at most monotonic elapsed time plus a small skew
//! allowance per check, seeded at open no later than the newest
//! stored row plus that allowance — a skewed clock can only make
//! retention lag (fold late), never fold early. The one bypass is
//! [`SqliteStore::prune_expired_usage_at`], whose caller asserts
//! the time explicitly.
//!
//! The rollup's role dimension is capped: at most
//! `MAX_ROLLUP_ROLES` distinct named roles are retained (role is
//! client-supplied via `x-vibe-role`, so an uncapped fold would keep
//! every label a client ever sent, forever); further roles fold
//! into the `__other__` bucket with counts and costs exact. Raw
//! rows keep their exact role until they fold. The served-model
//! dimension is capped the same way (`MAX_ROLLUP_MODELS`):
//! passthrough model names are client-minted, so an uncapped fold
//! would retain every distinct name forever; further models fold
//! into the `__other__` served-model bucket, totals exact.
//!
//! The provider and combo dimensions are deliberately uncapped:
//! neither is client-minted. A booked provider is a registry id
//! (resolution 404s an unconfigured provider before dispatch;
//! error/disconnect rows book `provider = ''`, cache hits book
//! `cache`), and a booked combo is a stored combo's name
//! (config/runtime/auto-generated; direct and error rows book no
//! combo). Distinct values therefore grow only with providers/
//! combos the operator or catalog actually registered and routed
//! traffic through — and a cap at the served-model bound would
//! actively merge legitimate breakdown lines, since one catalog
//! feed alone may carry up to 2,000 providers. Revisit only if
//! feed/discovery churn is ever observed minting names faster
//! than real traffic justifies.
//!
//! # File permissions
//!
//! Provider payloads hold plaintext API keys, so on Unix the
//! database file is always mode `0600`: a fresh file is created
//! `0600` whatever the umask, an existing file is re-restricted to
//! `0600` on open (a looser operator chmod is not preserved — this
//! is a secrets file), portable snapshot temp files are created
//! `0600` so the rename lands `0600`, and `-wal`/`-shm`/`-journal`
//! sidecars are restricted where they exist at open/snapshot time
//! (SQLite creates later sidecars with the database file's mode).
//! Restriction is best-effort with a warning on filesystems that
//! cannot represent it (e.g. FAT portable media); the read-only
//! store never chmods what it reads.
//!
//! # Cost totals
//!
//! Every cost total (budget spend, usage metrics, cost breakdown
//! total and lines, rollup `priced_cost_micros`) sums the same
//! priced case — `cost_micros` when positive, else 0 — so a
//! corrupt/legacy negative-cost row can never cancel real spend
//! or make the totals disagree.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use parking_lot::{Mutex, RwLock};
use tokio::sync::{mpsc, oneshot};

use crate::backend::{BackendError, BackendResult, StorageBackend};
use crate::types::{
    CatalogSnapshot, Combo, CostBreakdown, CostLine, EvidenceSnapshot, ModelUsageAggregate,
    Provider, ProxyRecord, Rates, TagCostBreakdown, TagCostLine, UsageMetricsSummary, UsageRecord,
    MAX_CATALOG_SNAPSHOT_PAYLOAD_BYTES, MAX_EVIDENCE_SNAPSHOT_PAYLOAD_BYTES, MAX_RATE_MICROS,
};
use crate::{
    ComboStore, DailyUsage, ProviderStore, RuntimeCombo, RuntimeProvider, StorageError,
    StorageResult, StoredUsage, Totals, UsageStore,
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
    model                 TEXT PRIMARY KEY,
    prompt_micros         INTEGER NOT NULL DEFAULT 0,
    completion_micros     INTEGER NOT NULL DEFAULT 0,
    cache_read_micros     INTEGER,
    cache_creation_micros INTEGER,
    image_micros          INTEGER,
    speech_char_micros    INTEGER,
    transcription_second_micros INTEGER,
    search_unit_micros    INTEGER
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
    cache_read_input_tokens     INTEGER NOT NULL DEFAULT 0,
    cache_creation_input_tokens INTEGER NOT NULL DEFAULT 0,
    usage_estimated    INTEGER NOT NULL,
    latency_ms         INTEGER NOT NULL,
    failovers          INTEGER NOT NULL,
    cost_micros        INTEGER NOT NULL DEFAULT 0,
    role               TEXT,
    cached             INTEGER NOT NULL DEFAULT 0,
    error_code         TEXT,
    unpriced           INTEGER NOT NULL DEFAULT 0,
    route_explanation  TEXT,
    operation          TEXT NOT NULL DEFAULT 'chat',
    images_returned    INTEGER,
    speech_input_chars INTEGER,
    transcription_millis INTEGER,
    search_units_micro INTEGER,
    request_id         TEXT,
    ttft_ms            INTEGER,
    trace_id           TEXT,
    tags               TEXT
);
CREATE TABLE IF NOT EXISTS usage_tag (
    usage_id INTEGER NOT NULL,
    tag      TEXT NOT NULL,
    PRIMARY KEY (usage_id, tag)
);
CREATE TABLE IF NOT EXISTS usage_rollup (
    day                INTEGER NOT NULL,
    provider           TEXT    NOT NULL,
    served_model       TEXT    NOT NULL,
    combo              TEXT    NOT NULL DEFAULT '',
    role               TEXT    NOT NULL DEFAULT '',
    requests           INTEGER NOT NULL DEFAULT 0,
    succeeded          INTEGER NOT NULL DEFAULT 0,
    failed             INTEGER NOT NULL DEFAULT 0,
    prompt_tokens      INTEGER NOT NULL DEFAULT 0,
    completion_tokens  INTEGER NOT NULL DEFAULT 0,
    cache_read_input_tokens     INTEGER NOT NULL DEFAULT 0,
    cache_creation_input_tokens INTEGER NOT NULL DEFAULT 0,
    cost_micros        INTEGER NOT NULL DEFAULT 0,
    priced_cost_micros INTEGER NOT NULL DEFAULT 0,
    estimated_sum      INTEGER NOT NULL DEFAULT 0,
    estimated_rows     INTEGER NOT NULL DEFAULT 0,
    unpriced_rows      INTEGER NOT NULL DEFAULT 0,
    streamed_sum       INTEGER NOT NULL DEFAULT 0,
    failovers          INTEGER NOT NULL DEFAULT 0,
    latency_sum_ms     INTEGER NOT NULL DEFAULT 0,
    ttft_sum_ms        INTEGER NOT NULL DEFAULT 0,
    ttft_count         INTEGER NOT NULL DEFAULT 0,
    throughput_milli_sum INTEGER NOT NULL DEFAULT 0,
    throughput_count   INTEGER NOT NULL DEFAULT 0,
    h0 INTEGER NOT NULL DEFAULT 0,
    h1 INTEGER NOT NULL DEFAULT 0,
    h2 INTEGER NOT NULL DEFAULT 0,
    h3 INTEGER NOT NULL DEFAULT 0,
    h4 INTEGER NOT NULL DEFAULT 0,
    h5 INTEGER NOT NULL DEFAULT 0,
    h6 INTEGER NOT NULL DEFAULT 0,
    h7 INTEGER NOT NULL DEFAULT 0,
    h8 INTEGER NOT NULL DEFAULT 0,
    h9 INTEGER NOT NULL DEFAULT 0,
    h10 INTEGER NOT NULL DEFAULT 0,
    h11 INTEGER NOT NULL DEFAULT 0,
    h12 INTEGER NOT NULL DEFAULT 0,
    h13 INTEGER NOT NULL DEFAULT 0,
    h14 INTEGER NOT NULL DEFAULT 0,
    h15 INTEGER NOT NULL DEFAULT 0,
    h16 INTEGER NOT NULL DEFAULT 0,
    h17 INTEGER NOT NULL DEFAULT 0,
    h18 INTEGER NOT NULL DEFAULT 0,
    h19 INTEGER NOT NULL DEFAULT 0,
    h20 INTEGER NOT NULL DEFAULT 0,
    h21 INTEGER NOT NULL DEFAULT 0,
    h22 INTEGER NOT NULL DEFAULT 0,
    h23 INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (day, provider, served_model, combo, role)
);
CREATE TABLE IF NOT EXISTS catalog_snapshot (
    id           INTEGER PRIMARY KEY CHECK (id = 1),
    url          TEXT NOT NULL,
    generated_at INTEGER,
    saved_at     INTEGER NOT NULL,
    payload      TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS evidence_snapshot (
    id           INTEGER PRIMARY KEY CHECK (id = 1),
    saved_at     INTEGER NOT NULL,
    payload      TEXT NOT NULL
);
"#;

/// Indexes are applied only after [`migrate_schema`] has validated
/// (and, for the additive columns, repaired) the tables, so a
/// migration problem is named by the migration instead of surfacing
/// as a bare index error.
///
/// The partial `request_id` index (schema v7) serves exactly
/// one query — the exact-match header-to-row lookup — and
/// stays small because pre-v7 rows (NULL) never enter it.
/// The partial `trace_id` index (schema v9) is the same
/// shape for the exact-match trace lookup. The
/// `usage_tag` index (schema v10) serves the exact-match
/// tag filter and the per-tag cost aggregate; the side
/// table's primary key already covers per-row deletes.
/// One index serves every raw-window query: `ts` for the budget
/// spend, trailing-window aggregates, and retention prune, with
/// `cost_micros` riding along so the spend sum is a covering-index
/// scan. The old per-dimension indexes (provider / served_model /
/// role) were used by no query — every aggregate groups the whole
/// table or the rollup — and cost ~37% of the footprint; schema
/// version 2 drops them.
const SCHEMA_INDEXES: &str = r#"
CREATE INDEX IF NOT EXISTS idx_usage_ts_cost ON usage (ts, cost_micros);
CREATE INDEX IF NOT EXISTS idx_usage_request_id ON usage (request_id)
    WHERE request_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_usage_trace_id ON usage (trace_id)
    WHERE trace_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_usage_tag_tag ON usage_tag (tag, usage_id);
"#;

/// Schema version stamped into `PRAGMA user_version` once the
/// migrations below have completed. Version 0 is every database
/// written before stamping existed — including ones where the
/// additive columns were added but the unpriced backfill failed or
/// never ran, which is exactly what the stamp lets the next open
/// retry. Version 1 added the columns + backfill; version 2 adds
/// the `usage_rollup` table and drops the unused per-dimension
/// usage indexes in favour of the covering `(ts, cost_micros)`
/// index. Version 3 adds the prompt-cache token columns
/// (`usage`/`usage_rollup` cache-read/creation sums, nullable
/// explicit cache rates on `rates`) via the additive migration
/// below — no backfill: pre-existing rows read as zero cache
/// tokens / unstated cache rates, which is exactly what they
/// recorded. Version 4 adds the nullable `usage.route_explanation`
/// column (additive, usage table only — the rollup never carries
/// per-request trails); pre-existing rows read as NULL, which is
/// exactly what they recorded. Version 5 adds
/// `usage.operation` (`TEXT NOT NULL DEFAULT 'chat'`, additive,
/// usage table only): pre-existing rows read as `chat`, which
/// is what they recorded — side-endpoint rows written before
/// it are indistinguishable and are not relabelled. Version 6
/// adds the nullable unit-rate columns on `rates`
/// (`image_micros`, `speech_char_micros`,
/// `transcription_second_micros`, `search_unit_micros`; NULL =
/// unstated, never free) and the nullable unit-quantity
/// columns on `usage` (`images_returned`, `speech_input_chars`,
/// `transcription_millis`, `search_units_micro`; NULL = absent/
/// unknown, never zero), all additive via the migration below.
/// Version 7 adds the nullable `usage.request_id` column
/// (additive, usage table only) plus its partial index:
/// pre-existing rows read as NULL, which is exactly what
/// they recorded — no correlation id was minted for them.
/// Version 8 adds the nullable `usage.ttft_ms` column
/// (measured time to first content-bearing streamed chunk;
/// NULL = unknown, never zero) and the rollup's
/// `ttft_sum_ms`/`ttft_count`/`throughput_milli_sum`/
/// `throughput_count` sums, all additive: pre-existing rows
/// read as no TTFT sample, which is exactly what they
/// recorded, and folded history keeps exact TTFT/throughput
/// means forever (percentiles stay a trailing-window,
/// raw-rows figure). Version 9 adds the nullable
/// `usage.trace_id`
/// column (additive, usage table only) plus its partial
/// index: pre-existing rows read as NULL, which is
/// exactly what they recorded. Version 10 adds the
/// nullable `usage.tags` column (canonical JSON array of
/// client-stated request tags; NULL = untagged or
/// pre-v10 row) plus the `usage_tag(usage_id, tag)` side
/// table and its tag index, all additive: the side table
/// is created empty by SCHEMA, no row is relabelled, and
/// retention folding deletes a folded row's side rows
/// with it (the rollup never carries client labels, so
/// per-tag figures cover retained raw rows only and say
/// so). Bump when
/// a future migration
/// must run once. (The
/// `catalog_snapshot` table is additive `CREATE TABLE IF NOT
/// EXISTS` in SCHEMA with no backfill, so it deliberately does
/// not bump the version: an older build opening a newer file
/// ignores the extra table, and this build creates it on any
/// database it opens. The `evidence_snapshot` table
/// (wave 97 batch B) is the same additive shape and likewise
/// does not bump the version.)
const SCHEMA_VERSION: i64 = 10;

/// Default raw-usage retention: rows older than this are folded
/// into the rollup by the writer thread.
pub const DEFAULT_USAGE_RETENTION_DAYS: u32 = 90;

/// Hard floor on the prune cutoff: rows younger than 48 hours are
/// never folded, whatever the configured retention (or a skewed
/// clock) says. The UTC-day budget spend (up to 24h back) and the
/// trailing-24h model aggregates read raw rows only.
const RETENTION_FLOOR_SECS: i64 = 48 * 60 * 60;

/// The newest this many raw rows are always kept, however old, so
/// `recent` never empties on a quiet router.
const KEEP_NEWEST_ROWS: i64 = 5_000;

/// Rows folded per prune transaction. Each batch holds the
/// connection mutex only for its own fold+delete, so a huge backlog
/// never stalls the dashboard behind one giant transaction.
const PRUNE_BATCH_ROWS: i64 = 5_000;

/// Batches per explicit prune call: a bound on one call's work.
const PRUNE_MAX_BATCHES: usize = 1_000;

/// Rows folded per writer-thread prune batch (wave 92
/// batch B). Smaller than the explicit prune's batch: the
/// writer yields to queued messages between batches, so
/// batch size is the head-of-line stall a flush or usage
/// row queued behind the prune can see.
const PRUNE_WRITER_BATCH_ROWS: i64 = 1_000;

/// Batches per writer-thread prune check (100k rows, as
/// before). A multi-million-row backlog must not fill the
/// usage queue behind one check — the check is also
/// time-boxed ([`PRUNE_WRITER_TIME_BOX`]) and a deferred
/// remainder retries soon ([`PRUNE_DEFERRED_RETRY`])
/// instead of waiting for the hourly cadence.
const PRUNE_WRITER_MAX_BATCHES: usize = 100;

/// Wall-clock box on one writer-thread prune check (wave
/// 92 batch B): past it the remainder defers, so a slow
/// disk cannot turn one check into an unbounded FIFO
/// stall even though each batch yields. One batch may
/// overrun the box (it is a single transaction); the box
/// is checked between batches.
const PRUNE_WRITER_TIME_BOX: Duration = Duration::from_secs(2);

/// Queued messages the writer drains between prune
/// batches before folding the next one. Bounded so a
/// continuous producer cannot starve the prune forever;
/// a flush queued behind more than this many rows still
/// waits for those rows (FIFO honesty), just not for
/// prune batches interleaved after them.
const PRUNE_YIELD_DRAIN_MAX: usize = 128;

/// Retry delay after a writer prune check deferred with
/// backlog remaining (batch cap or time box hit): soon
/// enough that a backlog drains in minutes, far enough
/// that the prune never monopolizes the writer.
const PRUNE_DEFERRED_RETRY: Duration = Duration::from_secs(60);

/// Writer-thread prune cadence: hourly, or every this many usage
/// inserts, whichever comes first.
const PRUNE_INTERVAL: Duration = Duration::from_secs(60 * 60);
const PRUNE_EVERY_INSERTS: u64 = 1_000;

/// Delay before the writer's *first* prune check after open. Short
/// — a router restarted more often than hourly (or serving fewer
/// than [`PRUNE_EVERY_INSERTS`] requests between restarts) must
/// still prune eventually — but not zero: the server applies the
/// configured retention synchronously right after opening, and a
/// prune must not race ahead of it with the default. Embedders
/// must likewise set retention promptly after open (the server
/// does, before any traffic).
const PRUNE_FIRST_DELAY: Duration = Duration::from_secs(60);

/// Clock-skew allowance for the prune clock (`PruneClock`), in
/// seconds: how far past monotonic elapsed time the effective
/// prune time may advance in one check, and how far past the
/// newest stored row it may be seeded at open. The same 300s the
/// catalog feed clamp allows a `generated_at` ahead of the wall
/// clock — generous for NTP slew and suspend/resume jitter, far
/// too small to fold history a skewed clock has not earned.
const PRUNE_CLOCK_SKEW_SECS: i64 = 300;

/// Distinct named roles retained in the rollup; further roles fold
/// into [`ROLLUP_OVERFLOW_ROLE`]. Role is client-supplied, so this
/// is the bound that keeps the rollup key space finite forever.
/// A legacy rollup already past the cap keeps its existing roles
/// (they cannot be un-folded) but admits no new named role.
const MAX_ROLLUP_ROLES: i64 = 64;

/// Rollup bucket for roles beyond [`MAX_ROLLUP_ROLES`]. Reserved:
/// a client literally sending this role merges into the bucket.
const ROLLUP_OVERFLOW_ROLE: &str = "__other__";

/// Distinct named served models retained in the rollup; further
/// models fold into [`ROLLUP_OVERFLOW_MODEL`]. Passthrough model
/// names are client-minted, so this is the bound that keeps the
/// rollup key space finite forever. Generous against real
/// catalogs (hundreds of models across providers); a legacy
/// rollup already past the cap keeps its existing models (they
/// cannot be un-folded) but admits no new named model.
const MAX_ROLLUP_MODELS: i64 = 512;

/// Rollup bucket for served models beyond [`MAX_ROLLUP_MODELS`].
/// Reserved: a model literally named this merges into the bucket.
const ROLLUP_OVERFLOW_MODEL: &str = "__other__";

/// At or below this many raw rows (and with no rollup contribution)
/// latency percentiles are computed exactly from the samples;
/// above it — or once the rollup contributes — they come from the
/// fixed-bucket histogram, so a dashboard poll never materializes
/// an unbounded latency vector.
const EXACT_LATENCY_MAX_ROWS: u64 = 10_000;

/// Latency histogram bucket upper bounds in milliseconds,
/// log-spaced. Bucket `i` counts samples in `(bound[i-1], bound[i]]`
/// (bucket 0 is `<= bound[0]`, including any corrupt negative); the
/// final bucket `h23` is the overflow above the last bound. A
/// histogram percentile reports the containing bucket's upper bound
/// — an overestimate by less than the bucket width — except in the
/// overflow bucket, where it reports the last bound (an
/// underestimate: the true sample was slower than 300s).
const LATENCY_BUCKET_BOUNDS_MS: [i64; 23] = [
    1, 2, 5, 10, 25, 50, 100, 150, 250, 400, 600, 1_000, 1_500, 2_500, 4_000, 6_000, 10_000,
    15_000, 25_000, 40_000, 60_000, 120_000, 300_000,
];

/// Decode-throughput histogram bucket upper bounds in
/// milli-tokens/sec (1k = 1 token/sec), log-spaced like the
/// latency bounds; the final bucket is the overflow above
/// 5,000 tokens/sec. Only the trailing-window aggregate's
/// beyond-exact-cap fallback reads it — percentiles are
/// exact from samples while the window fits the cap.
const THROUGHPUT_BUCKET_BOUNDS_MILLI: [i64; 15] = [
    1_000, 2_000, 5_000, 10_000, 20_000, 35_000, 50_000, 75_000, 100_000, 150_000, 250_000,
    500_000, 1_000_000, 2_500_000, 5_000_000,
];

/// SQL mirror of [`UsageRecord::ttft_sample_ms`]: streamed,
/// not cached, stamped, and no larger than the row's total
/// latency. The Rust predicate and this string must agree
/// or exact and grouped aggregates would count different
/// sample sets.
const TTFT_SAMPLE_COND: &str = "streamed != 0 AND cached = 0 AND ttft_ms IS NOT NULL \
     AND ttft_ms >= 0 AND ttft_ms <= latency_ms";

/// SQL mirror of [`UsageRecord::throughput_sample_tps_milli`]'s
/// qualifying predicate (floors from `crate::types`).
const THROUGHPUT_SAMPLE_COND: &str = "streamed != 0 AND cached = 0 AND ttft_ms IS NOT NULL \
     AND ttft_ms >= 0 AND ttft_ms <= latency_ms AND usage_estimated = 0 \
     AND completion_tokens BETWEEN 16 AND 1000000000 \
     AND latency_ms - ttft_ms >= 500 \
     AND (status BETWEEN 200 AND 299 \
          OR (status = 499 AND error_code = 'client_disconnected'))";

/// One qualifying row's throughput sample in milli-tokens/
/// sec, integer division exactly as the Rust predicate.
/// Only evaluated under [`THROUGHPUT_SAMPLE_COND`] (decode
/// window >= 500, completion bounded), so no overflow or
/// division by zero.
const THROUGHPUT_SAMPLE_MILLI_EXPR: &str = "(completion_tokens * 1000000) / (latency_ms - ttft_ms)";

/// Outcome of one retention prune.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UsagePruneReport {
    /// Raw rows folded into the rollup and deleted.
    pub pruned_rows: u64,
    /// The cutoff applied (`ts` strictly below this was eligible),
    /// or `None` when retention is keep-forever and nothing ran.
    pub cutoff_ts: Option<i64>,
}

/// Bounded writer queue. The sync `append` path uses `try_send` so a response
/// never blocks on disk; the async path applies bounded backpressure
/// (see [`RECORD_ENQUEUE_TIMEOUT`]).
const WRITER_CAPACITY: usize = 4096;

/// Caller bound for the `record_usage` enqueue (wave
/// 106 batch B): the send into the bounded writer
/// queue was awaited unbounded, so a wedged writer
/// (connection mutex held by an abandoned scan, an
/// external write lock past the insert retries) filled
/// the queue and every later non-streaming success
/// response hung forever after the upstream had
/// already answered, and deferred records piled to
/// their bound behind it. Past this bound the row
/// drops loudly (counted in [`WriterHealth`], surfaced
/// by the next flush, cost reported unknown) instead
/// of hanging the response. Five seconds of queue
/// backlog at insert rate is already a wedged writer,
/// not backpressure worth riding out on a response.
const RECORD_ENQUEUE_TIMEOUT: Duration = Duration::from_secs(5);

/// Layer bound for `flush()` (wave 107 batch B): both
/// the bounded-queue send and the writer reply were
/// awaited unbounded at the storage layer. Most
/// callers were flight/wrapper-bounded, but the
/// periodic portable snapshot awaited it bare, so one
/// wedged writer parked that task forever and no
/// snapshot ever retried. Past this bound the flush
/// errors honestly instead of certifying completeness;
/// an abandoned flush message leaves any dropped-row
/// report pending for the first live flush (the
/// writer's `is_closed` guard). Generous beside every
/// caller bound (shutdown 10s, storage flight cap
/// 60s) so a merely slow writer still lands.
const FLUSH_TIMEOUT: Duration = Duration::from_secs(60);

/// Deadline bound for the plain flight-owned backend
/// scans (wave 112 batch B; see
/// `StorageBackend::ping_by`): the `*_by` forms take
/// the flight's fetch-start deadline, and the plain
/// forms delegate at this bound so a direct caller
/// queues no longer than a flight would. Matches the
/// flush/flight-cap scale: a scan still queued behind
/// a wedged holder at this bound is obsolete work,
/// not backpressure worth riding out.
const SCAN_STORAGE_TIMEOUT: Duration = Duration::from_secs(60);

/// Caller bound for catalog/evidence snapshot
/// load/save/delete (wave 104 batch B). Every caller is
/// a background loop or a non-fatal startup seed (the
/// catalog sync loop's replay/save/delete, the
/// assignment evidence seed load/save), yet the awaits
/// were unbounded: one wedged connection-mutex holder
/// (an abandoned dashboard scan) stalled the catalog
/// loop before its first fetch — replay pending
/// forever, no sync — and held startup before health
/// could answer. Past the bound the caller degrades
/// exactly as on a storage error (replay skipped, save
/// retried next sync, cold evidence). Wave 108 batch
/// B: the catalog task's lock wait is bounded inside
/// the task at half this bound, so it errors before
/// the caller gives up and never lands late — a late
/// delete/save could erase or overwrite the newer
/// snapshot the next sync wrote once the timeout
/// broke the loop's sequence. Evidence skips a
/// contended lock outright (wave 107).
const SNAPSHOT_STORAGE_TIMEOUT: Duration = Duration::from_secs(10);

/// Lock-wait bound for admin CRUD load/save/delete
/// (wave 109 batch B): these calls queued unbounded on
/// the connection mutex behind a wedged/abandoned scan,
/// holding `admin_mutations` (and the hot-reload swap
/// queued behind it) forever; a client that gave up and
/// disconnected left the blocking task queued, and its
/// write landed late with no publish — a deleted
/// provider kept serving, a saved alias/proxy/rate
/// stayed unpublished until restart. The wait is now
/// bounded inside the task like the catalog snapshot
/// (wave 108): normal scan contention is waited out, a
/// wedged holder errors with nothing queued, and the
/// caller still receives the actual verdict (no caller
/// timeout that could abandon a write already landing).
/// Generous beside dashboard scans (hundreds of ms at
/// 100k rows) and the 10s storage-read bound.
const CRUD_STORAGE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a backup (portable hydration / disk snapshot) may
/// make no progress — consecutive `Busy`/`Locked` steps — before
/// giving up with an error. `run_to_completion` retries those
/// states forever, and both callers hold a connection mutex
/// while backing up, so a wedged peer would spin (and stall
/// every reader behind the mutex) without bound. Progress
/// (`More`) resets the clock: a large database may copy for as
/// long as it keeps advancing, only a stall is bounded.
const BACKUP_STALL_TIMEOUT: Duration = Duration::from_secs(30);

/// Busy timeout shared by every connection this module opens
/// (writable, read-only, hydration source, snapshot temp): a
/// peer may hold the write lock briefly; wait rather than fail.
const BUSY_TIMEOUT: Duration = Duration::from_millis(5000);

enum Message {
    Usage(Box<UsageRecord>),
    /// Reply once every write queued before this message is
    /// committed — or with the error for any accepted row the
    /// writer had to drop since the previous flush, so a flush
    /// (and every read path that flushes first) can never report
    /// stale success over a silently lost row.
    Flush(oneshot::Sender<BackendResult<()>>),
}

/// Bounded writer-insert retries. Each attempt already waits out
/// the 5s busy timeout inside SQLite, so three attempts ride out
/// an external write lock held for roughly 15 seconds; beyond
/// that the row is dropped *loudly* (see [`WriterHealth`])
/// rather than stalling the queue — and, once it fills, the
/// request path — without bound. The backoff sleeps happen
/// between attempts, outside the connection mutex, so readers
/// are not held behind the retry loop itself.
const WRITER_RETRY_DELAYS: [Duration; 2] = [Duration::from_millis(100), Duration::from_millis(500)];

/// Writer liveness and accepted-row loss accounting, shared
/// between the store and its writer thread.
///
/// `record_usage` returns once a row is *accepted* into the
/// bounded queue; if the writer ultimately cannot commit an
/// accepted row (insert failure past the bounded retries, or a
/// full/dead queue on the sync `append` path), the drop is
/// counted here, logged at error level, and surfaced as an
/// error by the next flush — which every spend/metrics/
/// breakdown/aggregates read performs first. The counter is
/// cumulative for the store's lifetime
/// ([`SqliteStore::dropped_usage_rows`]); the pending error is
/// reported exactly once, by the first flush after the drop, so
/// one loss does not wedge every later read while still never
/// passing silently.
struct WriterHealth {
    dropped: AtomicU64,
    pending_error: Mutex<Option<String>>,
    alive: AtomicBool,
}

impl WriterHealth {
    fn new() -> Self {
        Self {
            dropped: AtomicU64::new(0),
            pending_error: Mutex::new(None),
            alive: AtomicBool::new(true),
        }
    }

    /// Record one accepted row that will never be committed.
    fn record_drop(&self, reason: String) {
        let dropped = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
        tracing::error!(
            dropped_usage_rows = dropped,
            "usage writer dropped an accepted row: {reason}"
        );
        *self.pending_error.lock() = Some(format!(
            "usage writer dropped {dropped} accepted row(s) in total;              most recent: {reason}"
        ));
    }

    /// Take the not-yet-reported drop error, if any.
    fn take_pending_error(&self) -> Option<String> {
        self.pending_error.lock().take()
    }
}

/// Marks the writer dead when its loop exits for any reason
/// (queue closed at store drop, panic, runtime failure), so
/// flush/read paths error instead of serving stale success.
struct WriterAliveGuard(Arc<WriterHealth>);

impl Drop for WriterAliveGuard {
    fn drop(&mut self) {
        self.0.alive.store(false, Ordering::Relaxed);
    }
}

/// Run one synchronous writer body, converting a panic into an
/// `Err` naming `label` and the payload, logged at error level.
/// The writer thread has no supervisor: an unwinding panic used
/// to kill it, flip [`WriterAliveGuard`] to dead, and every later
/// row queued behind a writer nobody respawned. Containing per
/// message/prune keeps the loop (and the alive flag) running; the
/// caller records the drop for a lost row.
///
/// `AssertUnwindSafe` is justified because the connection mutex
/// is parking_lot (no poisoning), any in-flight transaction
/// guard drops during unwinding and rolls back, and the next
/// message starts from the same committed state as after an
/// ordinary insert error. Relies on the workspace not setting
/// `panic = "abort"`.
fn contain_writer_panic<T>(label: &str, body: impl FnOnce() -> T) -> Result<T, String> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(body)) {
        Ok(value) => Ok(value),
        Err(payload) => {
            let detail = payload
                .downcast_ref::<&str>()
                .map(|s| (*s).to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown panic payload".to_string());
            tracing::error!(
                task = label,
                panic = %detail,
                "{label} panicked; contained so the sqlite writer keeps draining its queue"
            );
            Err(detail)
        }
    }
}

/// Bounded-step clock for the destructive retention prune.
///
/// The prune cutoff is `effective_now - retention`, and folding
/// is irreversible, so the effective now must not trust the wall
/// clock: a forward jump (NTP correction, VM resume, a wrong
/// clock at startup) would mass-fold live raw history in one
/// writer check. Instead the effective now never retreats and
/// advances at most monotonic elapsed time plus
/// [`PRUNE_CLOCK_SKEW_SECS`] per check — a jump is absorbed as
/// lag, then caught up at realtime-plus-allowance per check,
/// while normal wall-clock advance passes through untouched
/// (elapsed monotonic time tracks it). A backward jump freezes
/// the effective now until the wall clock catches back up.
///
/// Shared between the store and its writer thread, like
/// `retention_days`, so the writer cadence and an explicit
/// [`SqliteStore::prune_expired_usage`] advance the same clock.
struct PruneClock {
    effective_now: i64,
    last_mono: Instant,
}

impl PruneClock {
    /// Seed at open. With stored rows present the seed is
    /// `min(wall_now, newest_ts + skew)`: if the wall clock is
    /// already skewed forward at startup, the newest row the
    /// previous run actually wrote is the best evidence of real
    /// time, and seeding from the wall would mass-fold on the
    /// first check. The cost is retention lagging — folding
    /// late, never early — while the effective now catches up
    /// (or until a restart with a corrected clock and recent
    /// rows reseeds near wall time); a quiet router whose newest
    /// row is old lags the same way, which is the safe direction
    /// for an irreversible fold. An empty table has no history
    /// to protect, so it seeds from the wall clock.
    fn seeded(wall_now: i64, newest_ts: Option<i64>, mono: Instant) -> Self {
        let effective_now = match newest_ts {
            Some(newest) => wall_now.min(newest.saturating_add(PRUNE_CLOCK_SKEW_SECS)),
            None => wall_now,
        };
        Self {
            effective_now,
            last_mono: mono,
        }
    }

    /// The effective prune time as of wall time `wall_now` and
    /// monotonic instant `mono`: the wall time clamped to
    /// `[effective_now, effective_now + monotonic_elapsed + skew]`.
    fn effective_now(&mut self, wall_now: i64, mono: Instant) -> i64 {
        let elapsed = i64::try_from(mono.saturating_duration_since(self.last_mono).as_secs())
            .unwrap_or(i64::MAX);
        let ceiling = self
            .effective_now
            .saturating_add(elapsed)
            .saturating_add(PRUNE_CLOCK_SKEW_SECS);
        if wall_now > ceiling {
            tracing::warn!(
                wall_now_secs = wall_now,
                prune_ceiling_secs = ceiling,
                skew_secs = wall_now.saturating_sub(ceiling),
                "wall clock is ahead of the prune clock ceiling; clamping \
                 the retention prune time (possible clock skew) so live \
                 usage history is not mass-folded"
            );
        }
        self.effective_now = wall_now.clamp(self.effective_now, ceiling);
        if mono > self.last_mono {
            self.last_mono = mono;
        }
        self.effective_now
    }
}

/// Seed a [`PruneClock`] from the rows already in `conn` (see
/// [`PruneClock::seeded`]). Non-numeric `ts` values (corrupt or
/// legacy rows the column affinity let through) are ignored:
/// they never satisfy the prune's `ts < cutoff` either, so they
/// are not history the seed needs to protect.
fn seed_prune_clock(conn: &rusqlite::Connection, wall_now: i64) -> BackendResult<PruneClock> {
    let newest_ts: Option<i64> = conn
        .query_row(
            "SELECT CAST(MAX(ts) AS INTEGER) FROM usage \
             WHERE typeof(ts) IN ('integer', 'real')",
            [],
            |r| r.get(0),
        )
        .map_err(|e| BackendError::Query(e.to_string()))?;
    Ok(PruneClock::seeded(wall_now, newest_ts, Instant::now()))
}

pub struct SqliteStore {
    conn: Arc<Mutex<rusqlite::Connection>>,
    tx: mpsc::Sender<Message>,
    /// Writer liveness + dropped-accepted-row accounting.
    writer_health: Arc<WriterHealth>,
    /// Set on any mutation; cleared by a successful disk snapshot. Drives the
    /// portable-mode periodic flush so a clean store never touches the disk.
    dirty: Arc<AtomicBool>,
    /// Serializes disk snapshots. The periodic portable flush and the shutdown
    /// flush can otherwise race the same target file; holding this lock
    /// for the backup+rename keeps each snapshot atomic and intact.
    snapshot_lock: Arc<Mutex<()>>,
    /// One periodic portable snapshot at a time (wave
    /// 108 batch B): claimed before the writer flush in
    /// `sync_to_disk`, so a tick behind a wedged
    /// in-flight snapshot skips instead of queueing a
    /// flush message and a blocking task per tick. The
    /// final shutdown snapshot does not claim; it
    /// serializes on `snapshot_lock` as before.
    snapshot_claimed: Arc<AtomicBool>,
    /// Persisted operator rates, cached in memory (loaded at open,
    /// write-through on `set_rate`) so pricing a response never scans
    /// the rates table under the connection mutex. Another process
    /// editing the table directly is picked up only on restart — the
    /// store is single-owner, so that trade is deliberate.
    persisted_rates: Arc<RwLock<Arc<HashMap<String, Rates>>>>,
    /// Serializes rate write-throughs (wave 94 batch B):
    /// held across the DB write + cache swap inside the
    /// blocking closure so concurrent set/delete cannot
    /// leave the cache holding the loser's value, while
    /// the cache lock itself is taken only for the swap
    /// and pricing snapshot reads never queue behind a
    /// connection-mutex wait.
    rates_write_lock: Arc<Mutex<()>>,
    /// Declared `price_micros` per concrete `provider/model`, pushed
    /// in by the server from the live registry (config / catalog /
    /// runtime declarations). In-memory only: never seeded into the
    /// rates table, so a stale declaration can never overwrite an
    /// operator's persisted rate. Pricing precedence is persisted
    /// operator rate, then declared price, then the embedded
    /// frontier default.
    declared_rates: RwLock<Arc<HashMap<String, Rates>>>,
    /// Raw-usage retention in days; 0 = keep forever. Shared with
    /// the writer thread, which prunes on its cadence; the server
    /// sets it from config at build and on reload.
    retention_days: Arc<AtomicI64>,
    /// Clock-skew guard for the retention prune's "now", shared
    /// with the writer thread (see [`PruneClock`]).
    prune_clock: Arc<Mutex<PruneClock>>,
    path: String,
    /// Portable-mode clobber guard: the disk stamp captured at
    /// hydration and after each successful own flush. Outer
    /// `None` = not portable-armed (disk-backed / in-memory
    /// store, flushes unguarded); inner `None` = the file was
    /// absent at hydration, so its later appearance is another
    /// process's state. Compared again immediately before the
    /// snapshot rename in [`SqliteStore::flush_to_disk`].
    portable_stamp: Arc<Mutex<Option<Option<DiskStamp>>>>,
    /// The path `portable_stamp` was captured from; the guard
    /// applies only to flushes back to that same file (a flush
    /// to a different path is an export copy, not a snapshot
    /// over the hydrated state).
    portable_path: Arc<Mutex<Option<PathBuf>>>,
    /// Disk-backed readiness identity (wave 87 batch C):
    /// the database path as opened and, on Unix, its
    /// `(dev, ino)` captured after the schema applied.
    /// `ping` re-stats the path and refuses green when the
    /// file was deleted or replaced under the open
    /// connection (which would keep answering on the old
    /// inode). `None` for `:memory:` and portable
    /// (RAM-first) stores, whose disk file may legitimately
    /// not exist yet.
    ping_path: Option<PathBuf>,
    #[cfg(unix)]
    ping_identity: Option<(u64, u64)>,
    /// Dedicated read-only connection for `ping` on disk
    /// stores (wave 87 batch C): a dashboard scan holding
    /// the main connection mutex flipped readiness red
    /// even though storage was healthy (false-red). The
    /// ping connection only ever reads `sqlite_master`.
    /// `None` for memory/portable stores (a second
    /// `:memory:` connection would be a different, empty
    /// database) and when the read-only open failed at
    /// startup; ping then uses the main connection with a
    /// bounded async retry.
    ping_conn: Option<Arc<Mutex<rusqlite::Connection>>>,
    /// Caller bound for catalog/evidence snapshot
    /// load/save/delete (wave 104 batch B); a field so
    /// tests can shrink it without waiting out the
    /// production bound.
    snapshot_storage_timeout: Duration,
    /// Lock-wait bound for admin CRUD (wave 109 batch
    /// B; see [`CRUD_STORAGE_TIMEOUT`]); a field so
    /// tests can shrink it.
    crud_storage_timeout: Duration,
}

/// Whether a `PRAGMA journal_mode` result reports WAL. SQLite
/// returns the mode name lower-case (`wal`, `delete`, `memory`,
/// …); compare case-insensitively so a future spelling change
/// cannot turn a healthy WAL database into a false warning.
fn journal_mode_is_wal(mode: &str) -> bool {
    mode.eq_ignore_ascii_case("wal")
}

/// Run `backup` to completion, bounding how long it may stall:
/// consecutive `Busy`/`Locked` steps past `stall_timeout` are an
/// error naming `what`, never an infinite retry (see
/// [`BACKUP_STALL_TIMEOUT`]). Split from the `Backup` handle so
/// the stall logic is testable without a genuinely wedged peer.
fn run_backup_bounded_with<F>(mut step: F, stall_timeout: Duration, what: &str) -> BackendResult<()>
where
    F: FnMut() -> rusqlite::Result<rusqlite::backup::StepResult>,
{
    use rusqlite::backup::StepResult;
    let mut stalled_since: Option<Instant> = None;
    loop {
        // `StepResult` is non-exhaustive: anything that is not
        // Done/More (Busy, Locked, or a future variant) counts
        // against the stall budget rather than spinning.
        match step().map_err(|e| BackendError::Query(format!("{what}: {e}")))? {
            StepResult::Done => return Ok(()),
            StepResult::More => {
                stalled_since = None;
                // Yield briefly so a live source can process
                // queries between page batches (the cadence
                // `run_to_completion` was called with).
                std::thread::sleep(Duration::from_millis(1));
            }
            _busy_or_locked => {
                let since = *stalled_since.get_or_insert_with(Instant::now);
                let stalled = since.elapsed();
                if stalled >= stall_timeout {
                    return Err(BackendError::Query(format!(
                        "{what}: database still busy/locked after {stalled:.1?} \
                         (limit {stall_timeout:.1?}); giving up instead of \
                         retrying forever"
                    )));
                }
                std::thread::sleep(
                    Duration::from_millis(25).min(stall_timeout.saturating_sub(stalled)),
                );
            }
        }
    }
}

/// [`run_backup_bounded_with`] over a real backup handle, 100
/// pages per step (the batch both callers used before).
fn run_backup_bounded(backup: &rusqlite::backup::Backup<'_, '_>, what: &str) -> BackendResult<()> {
    run_backup_bounded_with(|| backup.step(100), BACKUP_STALL_TIMEOUT, what)
}

/// Identity stamp of one SQLite sidecar file (`-wal` / `-journal`):
/// presence is the `Option` around it. `-shm` is deliberately not
/// stamped — mere readers rewrite its mtime on open/close, and it
/// holds no committed data the `-wal` does not. An *empty* sidecar
/// is normalized to absent at capture: SQLite itself creates an
/// empty `-wal` when a WAL-mode database is opened (even
/// read-only) and deletes it when the last connection closes, so
/// its presence alone is not peer data — any committed peer write
/// makes the sidecar non-empty and is caught.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SidecarStamp {
    len: u64,
    mtime: Option<SystemTime>,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

/// Identity stamp of a database file on disk, for the portable
/// clobber guard: length + mtime + the 100-byte SQLite header
/// (change counter, page count, schema cookie — a peer commit
/// that reaches the main file moves at least one) + `-wal` /
/// `-journal` sidecar stamps (a peer commit still sitting in the
/// WAL moves those) + device/inode where the platform exposes
/// them (a peer portable flush renames a new file over the path,
/// so the inode changes even if length and header happen to
/// match). Std-only; no lock file, no new dependency.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DiskStamp {
    len: u64,
    mtime: Option<SystemTime>,
    header: [u8; 100],
    header_len: usize,
    wal: Option<SidecarStamp>,
    journal: Option<SidecarStamp>,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

impl DiskStamp {
    /// Main-file identity only, sidecars aside: the hydration
    /// check, where closing our own read-only connection may
    /// legitimately shrink a sidecar (checkpointing the WAL) but
    /// must never find the main file itself replaced or rewritten
    /// by a peer mid-hydration.
    fn main_identity_eq(&self, other: &DiskStamp) -> bool {
        #[cfg(unix)]
        if self.dev != other.dev || self.ino != other.ino {
            return false;
        }
        self.len == other.len
            && self.mtime == other.mtime
            && self.header_len == other.header_len
            && self.header == other.header
    }
}

/// Capture the [`DiskStamp`] for `path`: `Ok(None)` when the file
/// does not exist, `Err` for any other failure (fail closed — an
/// unverifiable file is never treated as unchanged).
fn capture_disk_stamp(path: &Path) -> std::io::Result<Option<DiskStamp>> {
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut header = [0u8; 100];
    let mut header_len = 0usize;
    {
        let mut file = match std::fs::File::open(path) {
            Ok(file) => file,
            // Vanished between stat and open: absent, and the
            // caller's comparison decides whether that is a
            // change (it is, unless it was absent at hydration).
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        while header_len < header.len() {
            match file.read(&mut header[header_len..]) {
                Ok(0) => break,
                Ok(n) => header_len += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
    }
    let sidecar = |suffix: &str| -> std::io::Result<Option<SidecarStamp>> {
        match std::fs::metadata(sidecar_path(path, suffix)) {
            // Empty sidecar = no committed data at risk; see
            // `SidecarStamp` for why presence alone is not stamped.
            Ok(meta) if meta.len() == 0 => Ok(None),
            Ok(meta) => Ok(Some(SidecarStamp {
                len: meta.len(),
                mtime: meta.modified().ok(),
                #[cfg(unix)]
                dev: meta.dev(),
                #[cfg(unix)]
                ino: meta.ino(),
            })),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    };
    Ok(Some(DiskStamp {
        len: meta.len(),
        mtime: meta.modified().ok(),
        header,
        header_len,
        wal: sidecar("-wal")?,
        journal: sidecar("-journal")?,
        #[cfg(unix)]
        dev: meta.dev(),
        #[cfg(unix)]
        ino: meta.ino(),
    }))
}

/// Whether a sidecar's post-hydration stamp is acceptable as the
/// new baseline: unchanged, gone, or shrunk (our own read-only
/// close checkpointing the WAL). A sidecar that appeared, grew,
/// or was replaced at the same length is peer activity.
fn sidecar_shrank_or_same(before: &Option<SidecarStamp>, after: &Option<SidecarStamp>) -> bool {
    match (before, after) {
        (_, None) => true,
        (None, Some(_)) => false,
        (Some(b), Some(a)) => a == b || a.len < b.len,
    }
}

/// Whether hydration may arm its guard on `after`: the main file
/// must be exactly the one captured before hydration (a peer
/// rename/rewrite mid-hydration would otherwise bless clobbering
/// state this store never read), with only sidecar shrinkage
/// accepted (see [`sidecar_shrank_or_same`]).
fn hydration_stamp_acceptable(before: &Option<DiskStamp>, after: &Option<DiskStamp>) -> bool {
    match (before, after) {
        (None, None) => true,
        (Some(b), Some(a)) => {
            b.main_identity_eq(a)
                && sidecar_shrank_or_same(&b.wal, &a.wal)
                && sidecar_shrank_or_same(&b.journal, &a.journal)
        }
        _ => false,
    }
}

/// Lexically normalized absolute form, for comparing a hydrated
/// path with a flush path that may spell the same file
/// differently (`./x.db` vs `x.db`) when canonicalization is not
/// available (the file does not exist yet).
fn normalize_absolute(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    let mut out = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Whether two paths name the same file: exact spelling, else
/// canonical form when both exist, else normalized absolute form.
fn paths_match(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    if let (Ok(ca), Ok(cb)) = (a.canonicalize(), b.canonicalize()) {
        return ca == cb;
    }
    normalize_absolute(a) == normalize_absolute(b)
}

/// Unique temp path for one portable snapshot of `disk_path`:
/// the *full* file name plus pid plus a process-wide counter,
/// appended — never `with_extension`, which replaced the
/// extension and made `usage.db` and `usage.sqlite` in one
/// directory share `usage.tmp.<pid>` (concurrent flushes then
/// corrupted/refused each other), and never pid alone, which
/// two stores in one process flushing the same target would
/// share.
fn snapshot_tmp_path(disk_path: &Path) -> PathBuf {
    sidecar_path(disk_path, &format!(".tmp.{}", unique_suffix()))
}

/// Process-unique suffix for snapshot temp / sidecar-aside names:
/// pid alone would collide between two stores in one process.
fn unique_suffix() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{}.{n}", std::process::id())
}

/// Prefix an open/migrate error with the database path
/// unless it already names it (or the store is `:memory:` /
/// unnamed). Variant kind is preserved.
fn name_db_path_in_error(path: &Path, err: BackendError) -> BackendError {
    let shown = path.display().to_string();
    if shown.is_empty() || shown == ":memory:" || err.to_string().contains(&shown) {
        return err;
    }
    match err {
        BackendError::Unavailable(m) => BackendError::Unavailable(format!("{shown}: {m}")),
        BackendError::Invalid(m) => BackendError::Invalid(format!("{shown}: {m}")),
        BackendError::Io(m) => BackendError::Io(format!("{shown}: {m}")),
        BackendError::Query(m) => BackendError::Query(format!("{shown}: {m}")),
        other @ BackendError::NotFound { .. } => other,
    }
}

/// Create `path` as a new empty file, mode `0600` on Unix
/// whatever the umask (provider payloads hold plaintext API keys;
/// see the module docs). `create_new`: an existing file is an
/// error, never a truncation.
fn create_private_file(path: &Path) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path).map(|_| ())
}

/// Restrict an existing database/sidecar file to `0600` on Unix.
/// Best-effort with a warning: a filesystem that cannot represent
/// the mode (FAT portable media) must not refuse the open/flush,
/// but a silent failure on a normal filesystem would leave API
/// keys group/world-readable, so it is never silent. A missing
/// file is fine (sidecars come and go). Non-Unix: no-op — the
/// platform ACL is the operator's to set.
#[cfg(unix)]
fn restrict_to_owner(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::warn!(
            path = %path.display(),
            "could not restrict database file to 0600: {e};              it may hold plaintext API keys"
        ),
    }
}

#[cfg(not(unix))]
fn restrict_to_owner(_path: &Path) {}

/// [`restrict_to_owner`] for a database file and its sidecars.
fn restrict_database_files(path: &Path) {
    restrict_to_owner(path);
    for suffix in ["-wal", "-shm", "-journal"] {
        restrict_to_owner(&sidecar_path(path, suffix));
    }
}

/// Rename a finished snapshot temp file over `disk_path`,
/// preserving the target's sidecars until the rename succeeds:
/// `-wal`/`-shm`/`-journal` move aside first (deleting them
/// before the rename lost committed WAL data when the rename
/// then failed), the temp renames in, and only then are the
/// asides deleted. On rename failure the asides roll back to
/// their original names. The temp file is left for the caller
/// to clean up on error.
fn rename_snapshot_into_place(tmp_path: &Path, disk_path: &Path) -> std::io::Result<()> {
    let mut asides: Vec<(PathBuf, PathBuf)> = Vec::new();
    let rollback = |asides: &[(PathBuf, PathBuf)]| {
        for (original, aside) in asides {
            // A peer may have recreated the sidecar while it was
            // aside; renaming over it would lose that peer's WAL
            // instead. Leave the aside in place and warn.
            if original.exists() {
                tracing::warn!(
                    path = %original.display(),
                    aside = %aside.display(),
                    "snapshot sidecar was recreated during a failed rename; \
                     leaving the aside file in place rather than \
                     overwriting the new sidecar"
                );
                continue;
            }
            if let Err(e) = std::fs::rename(aside, original) {
                tracing::warn!(
                    path = %original.display(),
                    aside = %aside.display(),
                    "could not roll back snapshot sidecar after a failed                      rename: {e}; committed WAL data may be stranded                      in the aside file"
                );
            }
        }
    };
    for suffix in ["-wal", "-shm", "-journal"] {
        let original = sidecar_path(disk_path, suffix);
        let aside = sidecar_path(disk_path, &format!("{suffix}.aside.{}", unique_suffix()));
        match std::fs::rename(&original, &aside) {
            Ok(()) => asides.push((original, aside)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                // A sidecar we cannot move aside might hold
                // committed data the renamed snapshot would
                // orphan: abort before touching the target.
                rollback(&asides);
                return Err(e);
            }
        }
    }
    if let Err(e) = std::fs::rename(tmp_path, disk_path) {
        rollback(&asides);
        return Err(e);
    }
    for (_, aside) in &asides {
        if let Err(e) = std::fs::remove_file(aside) {
            tracing::warn!(
                path = %aside.display(),
                "could not delete superseded snapshot sidecar: {e}"
            );
        }
    }
    Ok(())
}

/// RAII release for the periodic-snapshot claim (wave
/// 108 batch B; see `SqliteStore::snapshot_claimed`):
/// frees the slot on every exit, panic included.
struct SnapshotClaim(Arc<AtomicBool>);

impl Drop for SnapshotClaim {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Relaxed);
    }
}

/// The cloneable pieces a portable snapshot needs, so the
/// backup+fsync body can run on a blocking thread
/// (`sync_to_disk`) without holding the whole store. The
/// snapshot lock and dirty flag are the store's own, shared —
/// a snapshot taken through these parts is indistinguishable
/// from one taken through [`SqliteStore::flush_to_disk`].
#[derive(Clone)]
struct SnapshotParts {
    conn: Arc<Mutex<rusqlite::Connection>>,
    dirty: Arc<AtomicBool>,
    snapshot_lock: Arc<Mutex<()>>,
    portable_stamp: Arc<Mutex<Option<Option<DiskStamp>>>>,
    portable_path: Arc<Mutex<Option<PathBuf>>>,
    /// Lock-wait deadline for the final shutdown
    /// snapshot (wave 113 batch B): `Some` bounds the
    /// snapshot-lock and connection-lock waits, so a
    /// wedged periodic snapshot or abandoned scan
    /// errors the inline final sync instead of
    /// parking the worker past every caller bound.
    /// `None` (periodic/direct) waits as before: the
    /// periodic claim already single-flights it.
    lock_deadline: Option<Instant>,
}

/// Run one synchronous storage scan/snapshot body on the
/// blocking pool: the dashboard aggregates/metrics/cost scans
/// and the portable snapshot each hold the single connection
/// mutex for their whole run (hundreds of ms at 100k usage
/// rows, longer for backup+fsync), and running them inline
/// stalled a tokio worker for that long on top of the mutex
/// wait every other storage caller already pays. The mutex
/// discipline and error values are unchanged; only the thread
/// moves. A panicked/cancelled blocking task surfaces as
/// `Unavailable` instead of unwinding through the caller.
async fn run_blocking_backend<T, F>(what: &'static str, body: F) -> BackendResult<T>
where
    F: FnOnce() -> BackendResult<T> + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(body)
        .await
        .map_err(|e| BackendError::Unavailable(format!("{what} task failed: {e}")))?
}

/// [`run_blocking_backend`] with a caller bound (wave
/// 104 batch B, see [`SNAPSHOT_STORAGE_TIMEOUT`]): the
/// blocking task cannot be cancelled, so only callers
/// whose operation is idempotent, safely late, or
/// deadline-guarded inside the task (admin CRUD, wave
/// 110 batch B: a still-queued task writes nothing
/// past its lock deadline) may use it.
async fn run_blocking_backend_bounded<T, F>(
    what: &'static str,
    timeout: Duration,
    body: F,
) -> BackendResult<T>
where
    F: FnOnce() -> BackendResult<T> + Send + 'static,
    T: Send + 'static,
{
    match tokio::time::timeout(timeout, run_blocking_backend(what, body)).await {
        Ok(result) => result,
        Err(_) => Err(BackendError::Unavailable(format!(
            "{what} timed out after {timeout:?} behind a wedged storage lock \
             or saturated blocking pool"
        ))),
    }
}

/// Lock `mutex`, waiting at most until `deadline`
/// (wave 108 batch B catalog snapshot, wave 109 batch
/// B admin CRUD). Past the deadline — wedged holder,
/// or the blocking task itself queued in the pool
/// past it — this errors instead of queueing: the
/// write must never land after the caller gave up
/// (catalog loop moved to a newer snapshot; admin
/// caller disconnected before publish).
fn lock_bounded<'a, T>(
    mutex: &'a Mutex<T>,
    deadline: Instant,
    what: &'static str,
) -> BackendResult<parking_lot::MutexGuard<'a, T>> {
    let wait = deadline.saturating_duration_since(Instant::now());
    if wait.is_zero() {
        return Err(BackendError::Unavailable(format!(
            "{what} timed out waiting for the storage lock; nothing queued"
        )));
    }
    mutex.try_lock_for(wait).ok_or_else(|| {
        BackendError::Unavailable(format!(
            "{what} timed out waiting for the storage lock behind a wedged holder; \
             nothing queued"
        ))
    })
}

/// [`lock_bounded`] for the connection mutex (catalog
/// snapshot wave 108, admin CRUD wave 109).
fn lock_conn_bounded<'a>(
    conn: &'a Mutex<rusqlite::Connection>,
    deadline: Instant,
    what: &'static str,
) -> BackendResult<parking_lot::MutexGuard<'a, rusqlite::Connection>> {
    lock_bounded(conn, deadline, what)
}

/// Reserve left between a busy-wait expiry and the
/// caller deadline (wave 151 batch B): the statement
/// still has to return, the dirty flag / cache swap /
/// channel verdict still have to run, and the caller
/// timeout races all of it. An external lock released
/// inside this reserve now errors the statement
/// instead of landing the write after the caller gave
/// up; the next sync / retry covers it exactly as a
/// busy error always did.
const BUSY_WAIT_RESERVE: Duration = Duration::from_millis(25);

/// Cap the shared connection's SQLite busy wait at the
/// budget remaining to `caller_deadline` (wave 151
/// batch B), restoring [`BUSY_TIMEOUT`] on drop. The
/// internal mutex waits were deadline-bounded (waves
/// 104/108/109/110), but once a task held the mutex
/// its execute busy-waited the fixed 5s against an
/// external write lock whatever the caller bound was:
/// the evidence seed's 2s caller bound timed out
/// while the upsert kept holding the connection mutex
/// beside the assignment scans, then landed late when
/// the external lock released inside the fixed wait;
/// catalog snapshot and CRUD had the same shape at
/// their caller boundary (lock wait plus fixed busy
/// wait plus overhead past the caller bound). Only
/// call this while holding the connection mutex —
/// every other user of the connection takes that
/// mutex first, so
/// no concurrent statement can observe the capped
/// timeout, and the guard restores the shared value
/// before the mutex drops (declare it after the
/// mutex guard). A statement that is not lock-blocked
/// is unaffected; a lock released inside the reserve
/// errors instead of landing late.
fn busy_timeout_until<'a>(
    conn: &'a rusqlite::Connection,
    caller_deadline: Instant,
) -> BackendResult<BusyTimeoutGuard<'a>> {
    recap_busy_timeout(conn, Some(caller_deadline))?;
    Ok(BusyTimeoutGuard { conn })
}

/// Re-cap the busy wait at the budget remaining to
/// `caller_deadline` (wave 152 batch B): the busy
/// timeout is a per-statement wait, so a multi-
/// statement scan capped once at entry could stack a
/// second capped wait behind the first when an
/// external lock re-arms between statements (the
/// schema-probe helpers even swallow the first busy
/// error as "column absent" and proceed to the main
/// statement). Re-capping before each later statement
/// keeps the whole scan inside its deadline. Only
/// call while holding the connection mutex under a
/// [`BusyTimeoutGuard`], which restores the shared
/// value on drop; `None` (the read-only store, which
/// carries no caller deadline) leaves the wait as-is.
fn recap_busy_timeout(
    conn: &rusqlite::Connection,
    caller_deadline: Option<Instant>,
) -> BackendResult<()> {
    let Some(caller_deadline) = caller_deadline else {
        return Ok(());
    };
    let remaining = caller_deadline.saturating_duration_since(Instant::now());
    let busy = BUSY_TIMEOUT.min(remaining.saturating_sub(BUSY_WAIT_RESERVE));
    conn.busy_timeout(busy)
        .map_err(|e| BackendError::Query(e.to_string()))
}

/// Restores the shared [`BUSY_TIMEOUT`] (see
/// [`busy_timeout_until`]). A restore failure leaves
/// the capped value in place for the next locker,
/// which re-caps or (writer/prune/snapshot) busy-waits
/// shorter and retries/errors loudly — never a silent
/// wrong result — so it only logs.
struct BusyTimeoutGuard<'a> {
    conn: &'a rusqlite::Connection,
}

impl Drop for BusyTimeoutGuard<'_> {
    fn drop(&mut self) {
        if let Err(e) = self.conn.busy_timeout(BUSY_TIMEOUT) {
            tracing::warn!("restoring storage busy timeout failed: {e}");
        }
    }
}

impl SqliteStore {
    /// Open (creating if needed) a disk-backed store, or `:memory:`.
    ///
    /// An empty (or whitespace-only) path is an error, never a
    /// silent ephemeral database: SQLite itself treats `""` as a
    /// private temporary file, so accepting it here would lose
    /// all state on close while looking like a successful open.
    /// Callers that mean "no persistence" say `:memory:`
    /// explicitly (the server already special-cases an empty
    /// configured path before reaching this).
    pub fn open_sync(path: impl AsRef<Path>) -> BackendResult<Self> {
        Self::open_sync_inner(path.as_ref(), PRUNE_FIRST_DELAY, now_secs())
    }

    /// [`Self::open_sync`] with an explicit first-prune delay and
    /// wall-clock reading, so tests can prove the writer prunes
    /// soon after open without waiting out [`PRUNE_FIRST_DELAY`],
    /// and that a skewed wall clock at open cannot mass-fold.
    fn open_sync_inner(
        path: &Path,
        first_prune_delay: Duration,
        wall_now: i64,
    ) -> BackendResult<Self> {
        // Every open/migrate failure names the database file
        // (wave 78 batch C): a corrupt DB used to error with
        // the raw rusqlite message and no path, so the
        // operator could not tell which file was broken.
        Self::open_sync_inner_impl(path, first_prune_delay, wall_now)
            .map_err(|e| name_db_path_in_error(path, e))
    }

    fn open_sync_inner_impl(
        path: &Path,
        first_prune_delay: Duration,
        wall_now: i64,
    ) -> BackendResult<Self> {
        if path.as_os_str().is_empty() || path.to_string_lossy().trim().is_empty() {
            return Err(BackendError::Invalid(
                "empty database path: pass a file path, or \":memory:\"                  for an explicit in-memory store"
                    .into(),
            ));
        }
        let path_str = path.to_string_lossy().into_owned();
        let is_memory = path_str == ":memory:";
        if !is_memory {
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    let parent_missing = !parent.exists();
                    std::fs::create_dir_all(parent)
                        .map_err(|e| BackendError::Io(format!("{}: {e}", parent.display())))?;
                    if parent_missing {
                        // A typo'd path silently fabricating
                        // directories + a fresh empty DB reads
                        // as vanished history; say what was
                        // created (wave 78 batch C).
                        tracing::warn!(
                            parent = %parent.display(),
                            database = %path.display(),
                            "created missing database parent directories"
                        );
                    }
                }
            }
            // A fresh database file is created 0600 before SQLite
            // opens it, whatever the umask: letting SQLite create
            // it would leave a window (and, pre-fix, a permanent
            // state) where the secrets file is group/world
            // readable. Errors are ignored here — an existing file
            // (race) is restricted after the schema applies, and a
            // genuinely uncreatable path errors properly at the
            // SQLite open below.
            if matches!(std::fs::metadata(path), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
            {
                tracing::warn!(
                    database = %path.display(),
                    "no database file there; creating a fresh empty database                      (check the path if existing history was expected)"
                );
                let _ = create_private_file(path);
            }
        }
        let conn = rusqlite::Connection::open(path)
            .map_err(|e| BackendError::Io(format!("{}: {e}", path.display())))?;
        // A router shares its DB with CLI readers; wait rather than fail on a
        // brief lock contention.
        conn.busy_timeout(BUSY_TIMEOUT)
            .map_err(|e| BackendError::Query(e.to_string()))?;
        // Refuse a newer-schema database before touching it at
        // all — no journal-mode switch, no CREATE TABLE — so a
        // refused open leaves the file exactly as it was found
        // for the newer build that owns it.
        check_schema_version(&conn)?;
        // Incremental auto-vacuum lets a prune hand freed pages back
        // to the OS a few at a time. It can only be chosen before
        // the first table exists — and before `journal_mode=WAL`
        // writes the header page — so check emptiness and set it
        // first, on a brand-new database only. An existing database
        // keeps its mode: the prune's `incremental_vacuum` is then
        // a no-op and freed pages are reused internally —
        // reclaiming the file needs a one-off manual `VACUUM` by
        // the operator, which we never force on startup (it
        // rewrites the whole file under the connection mutex).
        let page_count: i64 = conn
            .query_row("PRAGMA page_count", [], |r| r.get(0))
            .map_err(|e| BackendError::Query(e.to_string()))?;
        if page_count == 0 {
            conn.pragma_update(None, "auto_vacuum", "INCREMENTAL")
                .map_err(|e| BackendError::Query(e.to_string()))?;
        }
        if !is_memory {
            // WAL: the writer commits without blocking readers. NORMAL sync is
            // the standard WAL pairing; usage rows are analytics, not a ledger.
            // `PRAGMA journal_mode=WAL` does not error when it
            // cannot switch (a filesystem without shared-memory
            // support, a database another connection holds in a
            // rollback journal, …): it quietly returns the mode
            // still in effect. Verify the returned mode and warn
            // loudly instead of assuming WAL — readers would
            // otherwise block behind the writer with no hint why.
            // Not fatal: a rollback-journal database still works,
            // just with worse reader/writer concurrency.
            let mode: String = conn
                .pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get(0))
                .map_err(|e| BackendError::Query(e.to_string()))?;
            if !journal_mode_is_wal(&mode) {
                tracing::warn!(
                    path = %path.display(),
                    journal_mode = %mode,
                    "journal_mode=WAL did not take effect; database remains in \
                     `{mode}` mode — readers may block behind the writer"
                );
            }
            conn.pragma_update(None, "synchronous", "NORMAL")
                .map_err(|e| BackendError::Query(e.to_string()))?;
        }
        apply_schema(&conn)?;
        if !is_memory {
            // 0600 always (see module docs), enforced only after
            // the schema applied: a refused open (newer schema,
            // incompatible table) leaves the file exactly as found.
            restrict_database_files(path);
        }
        // Readiness identity + dedicated ping connection
        // (wave 87 batch C, see the field docs). The ping
        // connection is best-effort: a read-only open that
        // fails here (checkpointed WAL in an unwritable
        // directory) must not refuse a store the main
        // connection opened fine — ping falls back to the
        // main connection with a bounded async retry.
        let (ping_path, ping_conn) = if is_memory {
            (None, None)
        } else {
            let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
            let ping_conn = rusqlite::Connection::open_with_flags(path, flags)
                .and_then(|ping| {
                    ping.busy_timeout(Duration::from_millis(50))?;
                    ping.pragma_update(None, "query_only", "ON")?;
                    Ok(ping)
                })
                .map(|conn| Arc::new(Mutex::new(conn)))
                .map_err(|e| {
                    tracing::warn!(
                        path = %path.display(),
                        "readiness ping connection could not open read-only ({e}); \
                         ping will use the main connection"
                    );
                    e
                })
                .ok();
            // The ping connection may have created WAL
            // sidecars after the restrict above; restrict
            // again so they do not sit group/world-readable.
            restrict_database_files(path);
            (Some(path.to_path_buf()), ping_conn)
        };
        #[cfg(unix)]
        let ping_identity = ping_path
            .as_deref()
            .and_then(|p| std::fs::metadata(p).ok())
            .map(|m| (m.dev(), m.ino()));

        let persisted_rates = load_persisted_rates(&conn)?;
        // Seed the prune clock from the stored rows before the
        // writer can run its first check: a wall clock already
        // skewed forward at startup must not mass-fold history
        // (see `PruneClock::seeded`).
        let prune_clock = Arc::new(Mutex::new(seed_prune_clock(&conn, wall_now)?));
        let conn = Arc::new(Mutex::new(conn));
        let dirty = Arc::new(AtomicBool::new(false));
        let retention_days = Arc::new(AtomicI64::new(DEFAULT_USAGE_RETENTION_DAYS as i64));
        let (tx, rx) = mpsc::channel::<Message>(WRITER_CAPACITY);
        let writer_health = Arc::new(WriterHealth::new());
        spawn_writer(
            conn.clone(),
            rx,
            dirty.clone(),
            retention_days.clone(),
            prune_clock.clone(),
            writer_health.clone(),
            first_prune_delay,
        )?;

        Ok(Self {
            conn,
            tx,
            writer_health,
            dirty,
            retention_days,
            prune_clock,
            snapshot_lock: Arc::new(Mutex::new(())),
            snapshot_claimed: Arc::new(AtomicBool::new(false)),
            persisted_rates: Arc::new(RwLock::new(Arc::new(persisted_rates))),
            rates_write_lock: Arc::new(Mutex::new(())),
            declared_rates: RwLock::new(Arc::new(HashMap::new())),
            path: path_str,
            portable_stamp: Arc::new(Mutex::new(None)),
            portable_path: Arc::new(Mutex::new(None)),
            ping_path,
            #[cfg(unix)]
            ping_identity,
            ping_conn,
            snapshot_storage_timeout: SNAPSHOT_STORAGE_TIMEOUT,
            crud_storage_timeout: CRUD_STORAGE_TIMEOUT,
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
    ///
    /// The disk image is opened `READ_ONLY` (never `CREATE`):
    /// hydration must not fabricate a database file — an
    /// `exists()`-then-open race, or a path whose parent is
    /// missing, used to create an empty file that a later
    /// snapshot then treated as the real image. A missing file
    /// is a deliberate empty start (first portable run; the
    /// first [`Self::flush_to_disk`] creates the file), while
    /// any other open failure (permissions, a directory, a
    /// corrupt image) is an error rather than silently starting
    /// empty over state that exists.
    ///
    /// Hydration also arms the clobber guard: the file is stamped
    /// before and after the read, the main file must be identical
    /// across it (a peer rename mid-hydration is an error, never a
    /// baseline blessing a later overwrite of state this store
    /// never read), and the post-hydration stamp becomes the
    /// baseline [`Self::flush_to_disk`] re-checks before renaming
    /// a snapshot over the file.
    pub fn open_portable(disk_path: impl AsRef<Path>) -> BackendResult<Self> {
        let disk_path = disk_path.as_ref();
        Self::open_portable_impl(disk_path).map_err(|e| name_db_path_in_error(disk_path, e))
    }

    fn open_portable_impl(disk_path: &Path) -> BackendResult<Self> {
        if disk_path.as_os_str().is_empty() || disk_path.to_string_lossy().trim().is_empty() {
            return Err(BackendError::Invalid(
                "empty portable database path: pass the disk file to                  hydrate from and snapshot back to"
                    .into(),
            ));
        }
        let mem = Self::open_sync(":memory:")?;
        let before = capture_disk_stamp(disk_path)
            .map_err(|e| BackendError::Io(format!("{}: {e}", disk_path.display())))?;
        let flags =
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let disk_conn = match rusqlite::Connection::open_with_flags(disk_path, flags) {
            Ok(conn) => conn,
            Err(e) => {
                // Missing file (or missing parent directory):
                // deliberate empty start, nothing created. A
                // stat failure for any other reason (permission
                // denied on the parent, …) must not masquerade
                // as "no state yet" — the open error stands.
                match std::fs::metadata(disk_path) {
                    Err(stat) if stat.kind() == std::io::ErrorKind::NotFound => {
                        if before.is_some() {
                            // Existed at capture, gone at open: a
                            // peer is actively replacing the file.
                            return Err(BackendError::Io(format!(
                                "{}: database file changed during portable \
                                 hydration (another process is writing it); \
                                 refusing to start portable mode over state \
                                 that may already be stale — stop the other \
                                 process and retry",
                                disk_path.display()
                            )));
                        }
                        mem.arm_portable(disk_path, None);
                        return Ok(mem);
                    }
                    _ => return Err(BackendError::Io(format!("{}: {e}", disk_path.display()))),
                }
            }
        };
        // A peer (a still-running server, a CLI reader) may hold
        // the lock briefly; wait like every other connection
        // here instead of failing hydration outright.
        disk_conn
            .busy_timeout(BUSY_TIMEOUT)
            .map_err(|e| BackendError::Query(e.to_string()))?;
        let mut mem_conn = mem.conn.lock();
        {
            let backup = rusqlite::backup::Backup::new(&disk_conn, &mut mem_conn)
                .map_err(|e| BackendError::Query(format!("hydration backup init: {e}")))?;
            run_backup_bounded(&backup, "hydration failed")?;
        }
        // Hydration replaced the whole image, schema included: an
        // older disk image may lack newer tables/columns, and the
        // rates cache was loaded from the empty pre-hydration
        // store. Re-apply the additive schema and reload the
        // cache from the hydrated rows.
        apply_schema(&mem_conn)?;
        let rates = load_persisted_rates(&mem_conn)?;
        *mem.persisted_rates.write() = Arc::new(rates);
        // Hydration replaced the (empty) pre-hydration image the
        // prune clock was seeded from, so reseed it from the
        // hydrated rows: a wall clock skewed forward at startup
        // must not mass-fold portable history either (see
        // `PruneClock::seeded`).
        *mem.prune_clock.lock() = seed_prune_clock(&mem_conn, now_secs())?;
        drop(mem_conn);
        // Close the read-only connection before stamping the
        // baseline: its close may checkpoint/shrink the WAL, and
        // that sidecar-only shrinkage is our own doing, accepted
        // as the new baseline. A main file that changed identity
        // across hydration is a peer writing under us — error
        // rather than arm a stamp over state we never read.
        drop(disk_conn);
        let after = capture_disk_stamp(disk_path)
            .map_err(|e| BackendError::Io(format!("{}: {e}", disk_path.display())))?;
        if !hydration_stamp_acceptable(&before, &after) {
            return Err(BackendError::Io(format!(
                "{}: database file changed during portable hydration \
                 (another process is writing it); refusing to start \
                 portable mode over state that may already be stale — \
                 stop the other process and retry",
                disk_path.display()
            )));
        }
        mem.arm_portable(disk_path, after);
        Ok(mem)
    }

    /// Arm the portable clobber guard on `path` with the stamp
    /// captured at hydration (`None` = file absent then).
    fn arm_portable(&self, path: &Path, stamp: Option<DiskStamp>) {
        *self.portable_path.lock() = Some(path.to_path_buf());
        *self.portable_stamp.lock() = Some(stamp);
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

    /// Accepted usage rows the writer could not commit over this
    /// store's lifetime (insert failure past the bounded
    /// retries, or a full/dead queue on the sync `append` path).
    /// Each drop is also logged at error level and reported once
    /// by the next [`Self::flush`]; this counter is the
    /// cumulative record that survives that report.
    pub fn dropped_usage_rows(&self) -> u64 {
        self.writer_health.dropped.load(Ordering::Relaxed)
    }

    /// Error if the writer thread is gone: reads must not serve
    /// stale success over a queue nobody is draining.
    fn check_writer_alive(&self) -> BackendResult<()> {
        if self.writer_health.alive.load(Ordering::Relaxed) {
            Ok(())
        } else {
            Err(BackendError::Unavailable(
                "usage writer stopped; queued usage rows may not be committed".into(),
            ))
        }
    }

    /// Set the raw-usage retention window. `Some(days)` folds rows
    /// older than `days` into the rollup on the writer thread's
    /// prune cadence (first check shortly after open — see
    /// `PRUNE_FIRST_DELAY` — then hourly or every 1,000 inserts);
    /// `None` and `Some(0)` both mean keep raw rows forever. Whatever is set,
    /// rows younger than 48 hours and the newest 5,000 rows are
    /// never folded. Takes effect at the next prune check — the
    /// server calls this at build and on every config reload, so a
    /// retention change never needs a restart.
    pub fn set_usage_retention_days(&self, days: Option<u32>) {
        self.retention_days
            .store(days.unwrap_or(0) as i64, Ordering::Relaxed);
    }

    /// The configured retention: `None` = keep forever.
    pub fn usage_retention_days(&self) -> Option<u32> {
        match self.retention_days.load(Ordering::Relaxed) {
            days if days > 0 => Some(days as u32),
            _ => None,
        }
    }

    /// Run one retention prune now, as of `now_secs` (epoch
    /// seconds). This is an explicit time injection that
    /// **bypasses the clock-skew guard** (`PruneClock`): the
    /// caller asserts `now_secs` is real, and a far-future value
    /// folds everything past the 48h floor and keep-newest
    /// guards. It exists for tests and operators; the writer
    /// cadence and [`Self::prune_expired_usage`] go through the
    /// guard instead. Fold-then-delete per batch in one
    /// transaction, so a crash mid-prune can neither
    /// double-count nor lose a row: either the batch is fully in
    /// the rollup and gone from raw, or it is untouched.
    pub fn prune_expired_usage_at(&self, now_secs: i64) -> BackendResult<UsagePruneReport> {
        prune_expired_usage(
            &self.conn,
            &self.dirty,
            self.retention_days.load(Ordering::Relaxed),
            now_secs,
            PRUNE_MAX_BATCHES,
            PRUNE_BATCH_ROWS,
            true,
        )
    }

    /// One retention prune as of wall time `wall_now`, through
    /// the clock-skew guard: the effective prune time advances
    /// at most monotonic elapsed time plus the skew allowance,
    /// so a forward wall-clock jump cannot mass-fold live
    /// history. Split from [`Self::prune_expired_usage`] so tests
    /// can inject a skewed wall reading.
    fn prune_expired_usage_guarded(&self, wall_now: i64) -> BackendResult<UsagePruneReport> {
        let effective_now = self
            .prune_clock
            .lock()
            .effective_now(wall_now, Instant::now());
        self.prune_expired_usage_at(effective_now)
    }

    /// Bounded connection lock for the synchronous
    /// provider/combo store against the caller's
    /// deadline (wave 109 batch B lock bound, wave 110
    /// batch B caller deadline; see
    /// [`CRUD_STORAGE_TIMEOUT`]): the admin path runs
    /// these on the blocking pool, where an unbounded
    /// wait behind a wedged holder held the
    /// admin-mutation lock forever and landed a
    /// disconnected caller's write unpublished. Pool
    /// queue time before the task started counts
    /// against the wait, so a task that starts past
    /// the deadline errors with nothing queued.
    fn lock_conn_crud_by(
        &self,
        deadline: Instant,
        what: &'static str,
    ) -> StorageResult<parking_lot::MutexGuard<'_, rusqlite::Connection>> {
        lock_conn_bounded(&self.conn, deadline, what).map_err(StorageError::from)
    }

    /// Caller bound for async CRUD (wave 110 batch B):
    /// the lock deadline plus half of it as execution
    /// grace, mirroring the catalog snapshot's
    /// lock-at-half/caller-at-full shape. Wave 109
    /// bounded the lock wait inside the task, but the
    /// caller still awaited a pool-queued task
    /// unbounded behind a saturated blocking pool,
    /// holding the admin-mutation lock (and hot reload
    /// behind it) forever. Past this bound the caller
    /// errors; a task still queued then sees its lock
    /// deadline pass and writes nothing, and a task
    /// already executing had the grace to finish.
    fn crud_caller_timeout(&self) -> Duration {
        self.crud_storage_timeout + self.crud_storage_timeout / 2
    }

    /// Caller deadline for a synchronous `*_by` CRUD
    /// call (wave 155 batch B): the lock deadline plus
    /// half the budget *remaining to it at entry* as
    /// execution grace, the shape the proxy forms took
    /// in wave 154 and the server's caller bound
    /// (`remaining + remaining / 2`) already used. The
    /// plain forms delegate with a fresh CRUD deadline,
    /// so their grace is unchanged (half the CRUD
    /// bound); a shared mutation deadline nearly spent
    /// by its preservation read no longer grants the
    /// write a fresh fixed half-CRUD busy wait past
    /// the caller's 503, holding the connection mutex
    /// and landing unpublished. Computed at entry,
    /// before the lock wait, so a lock acquired late
    /// inside the deadline keeps the grace the caller
    /// is still waiting out.
    fn crud_caller_deadline(deadline: Instant) -> Instant {
        deadline + deadline.saturating_duration_since(Instant::now()) / 2
    }

    /// [`Self::prune_expired_usage_at`] as of the wall clock,
    /// through the clock-skew guard (see `PruneClock`): a
    /// forward wall-clock jump clamps to monotonic elapsed time
    /// plus the skew allowance instead of mass-folding history.
    pub fn prune_expired_usage(&self) -> BackendResult<UsagePruneReport> {
        self.prune_expired_usage_guarded(now_secs())
    }

    /// [`StorageBackend::record_usage`] with an explicit
    /// enqueue bound (see [`RECORD_ENQUEUE_TIMEOUT`]), so
    /// tests can prove the wedged-writer path without
    /// waiting out the production bound.
    async fn record_usage_bounded(
        &self,
        stat: &UsageRecord,
        bound: Duration,
    ) -> BackendResult<Option<u64>> {
        // Price before enqueueing so the stored cost matches the rates at
        // the moment of the request, not whenever the writer gets to it.
        // Both rate maps are in-memory snapshots: pricing never takes
        // the connection mutex, so a dashboard scan or a writer insert
        // cannot stall a response behind it. The only wait left is
        // writer-queue backpressure, bounded by `bound` (wave 106
        // batch B): blocking briefly beats dropping a billing
        // row, but a wedged writer must not hang a response the
        // upstream already answered. Returning Ok(cost) means
        // the row was *accepted* into that queue: the writer
        // retries a failing insert with bounded backoff and, if
        // it still cannot commit, counts the drop, logs it at
        // error level, and surfaces it on the next flush (which
        // every spend/metrics/breakdown read performs first) —
        // an accepted row is never lost silently. A row that
        // misses the enqueue bound drops through the same
        // accounting, so it is never lost silently either.
        let persisted = self.persisted_rates_snapshot();
        let declared = self.declared_rates.read().clone();
        let (cost, unpriced) = Self::price(stat, &persisted, &declared);
        let mut record = stat.clone();
        record.cost_micros = cost;
        record.unpriced = unpriced;
        self.mark_dirty();
        match tokio::time::timeout(bound, self.tx.send(Message::Usage(Box::new(record)))).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => {
                return Err(BackendError::Unavailable("usage writer stopped".into()));
            }
            Err(_) => {
                self.writer_health.record_drop(format!(
                    "usage record enqueue timed out after {bound:?} behind a wedged writer; dropping row"
                ));
                return Err(BackendError::Unavailable(format!(
                    "usage record enqueue timed out after {bound:?} behind a wedged writer"
                )));
            }
        }
        // Unpriced is unknown, not $0: the caller must not emit
        // a zero cost header or credit the budget with a
        // fabricated figure. The stored row keeps cost 0 +
        // unpriced flag, so aggregates stay a labelled floor.
        Ok((!unpriced).then_some(cost))
    }

    /// Wait until every record queued so far is committed.
    /// Tests, graceful shutdown, and the read paths that must
    /// see just-recorded rows; the request path never blocks on
    /// it.
    ///
    /// Errors when the writer is dead, or when any row accepted
    /// since the previous flush had to be dropped after the
    /// bounded insert retries — a flush must never certify
    /// completeness over a silently lost row. The drop error is
    /// reported by the first flush after the drop (see
    /// [`WriterHealth`]); [`Self::dropped_usage_rows`] keeps the
    /// cumulative count.
    pub async fn flush(&self) -> BackendResult<()> {
        self.flush_bounded(FLUSH_TIMEOUT).await
    }

    /// [`Self::flush`] with the bound explicit (wave
    /// 107 batch B), so the wedged-writer path is
    /// testable without waiting out the layer bound.
    /// The bound covers the queue send and the writer
    /// reply together.
    pub async fn flush_bounded(&self, bound: Duration) -> BackendResult<()> {
        let (tx, rx) = oneshot::channel();
        let send_and_wait = async {
            self.tx.send(Message::Flush(tx)).await.map_err(|_| {
                BackendError::Unavailable(
                    "usage writer stopped; queued usage rows may not be committed".into(),
                )
            })?;
            rx.await.map_err(|_| {
                BackendError::Unavailable(
                    "usage writer stopped; queued usage rows may not be committed".into(),
                )
            })?
        };
        match tokio::time::timeout(bound, send_and_wait).await {
            Ok(result) => result,
            Err(_) => Err(BackendError::Unavailable(format!(
                "usage writer flush timed out after {bound:?} behind a wedged writer; \
                 queued rows may not be committed"
            ))),
        }
    }

    /// Writer flush inside a scan's deadline (wave 112
    /// batch B): the flush before a flight-owned scan
    /// spends only the budget remaining to the fetch
    /// deadline, so a flush landing at the flight cap
    /// no longer starts the obsolete scan behind it —
    /// the scan's lock wait sees the same deadline and
    /// errors with nothing queued. An abandoned flush
    /// message leaves any dropped-row report pending
    /// for the first live flush, as on [`Self::flush`].
    async fn flush_by(&self, deadline: Instant) -> BackendResult<()> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(BackendError::Unavailable(
                "usage writer flush timed out waiting for the storage lock; \
                 nothing queued"
                    .into(),
            ));
        }
        self.flush_bounded(remaining.min(FLUSH_TIMEOUT)).await
    }

    /// Snapshot the in-memory database to disk via atomic write-to-temp +
    /// rename. Checkpoints and closes the temp handle before replacing the
    /// target so Windows never hits a sharing violation and Unix never orphans
    /// `-wal` data next to the replaced file. The temp file is fsynced
    /// before the rename (and the directory after it, on Unix), so a
    /// power loss leaves either the previous snapshot or this one,
    /// never a torn file.
    ///
    /// When this store was hydrated by [`Self::open_portable`] and
    /// `disk_path` is the hydrated file, the file is re-stamped
    /// immediately before the rename: if it changed since hydration
    /// (or this store's last flush) — another portable process
    /// flushed, or a direct CLI write landed while this store runs
    /// — the flush refuses with a named error, deletes its temp
    /// file, and keeps the dirty flag set, instead of silently
    /// overwriting another process's state. The periodic caller
    /// logs the failure; the operator stops the other process and
    /// restarts portable mode to re-hydrate.
    pub fn flush_to_disk(&self, disk_path: impl AsRef<Path>) -> BackendResult<()> {
        self.snapshot_parts().flush_to_disk(disk_path.as_ref())
    }

    /// The shared pieces a snapshot needs (see [`SnapshotParts`]).
    fn snapshot_parts(&self) -> SnapshotParts {
        SnapshotParts {
            conn: self.conn.clone(),
            dirty: self.dirty.clone(),
            snapshot_lock: self.snapshot_lock.clone(),
            portable_stamp: self.portable_stamp.clone(),
            portable_path: self.portable_path.clone(),
            lock_deadline: None,
        }
    }
}

impl SnapshotParts {
    fn flush_to_disk(&self, disk_path: &Path) -> BackendResult<()> {
        // Serialize with any other in-flight snapshot (periodic + shutdown).
        // The final shutdown snapshot bounds this wait
        // (wave 113 batch B, see `lock_deadline`): a
        // periodic snapshot wedged in backup/fsync
        // must error the final sync at its bound, not
        // park the inline worker forever.
        let _snapshot_guard = match self.lock_deadline {
            Some(deadline) => lock_bounded(&self.snapshot_lock, deadline, "final snapshot sync")?,
            None => self.snapshot_lock.lock(),
        };
        // Clear dirty BEFORE the backup, under the snapshot lock:
        // a mutation landing mid-flush re-sets it and survives for
        // the next flush, instead of being cleared by this flush's
        // completion after the snapshot was already taken. On
        // error the pre-flush dirty state is restored (a refused
        // flush keeps dirty set, so the periodic caller retries
        // and keeps logging the refusal).
        let was_dirty = self.dirty.swap(false, Ordering::Relaxed);
        let result = self.flush_to_disk_locked(disk_path);
        if result.is_err() && was_dirty {
            self.dirty.store(true, Ordering::Relaxed);
        }
        result
    }

    /// [`Self::flush_to_disk`] body, with the snapshot lock held
    /// and dirty already cleared by the caller.
    fn flush_to_disk_locked(&self, disk_path: &Path) -> BackendResult<()> {
        if disk_path.as_os_str().is_empty() || disk_path.to_string_lossy().trim().is_empty() {
            return Err(BackendError::Invalid(
                "empty snapshot path: pass the disk file to write".into(),
            ));
        }
        if let Some(parent) = disk_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| BackendError::Io(format!("{}: {e}", parent.display())))?;
            }
        }
        let tmp_path = snapshot_tmp_path(disk_path);
        let remove_tmp = |tmp_path: &Path| {
            let _ = std::fs::remove_file(tmp_path);
            for suffix in ["-wal", "-shm", "-journal"] {
                let _ = std::fs::remove_file(sidecar_path(tmp_path, suffix));
            }
        };
        // A stale temp file from a crashed earlier snapshot
        // (pid reuse can reissue the same name in a later
        // process) must not become the backup destination:
        // backing up into a larger stale image could leave
        // trailing pages from the old snapshot in the new one.
        remove_tmp(&tmp_path);
        // The temp snapshot is created 0600 so the rename lands a
        // 0600 target: letting SQLite create it at the umask mode
        // stripped an operator's chmod 600 on every flush.
        if let Err(e) = create_private_file(&tmp_path) {
            return Err(BackendError::Io(format!(
                "{}: could not create snapshot temp file: {e}",
                tmp_path.display()
            )));
        }
        let backup_result = (|| -> BackendResult<()> {
            let mut tmp_conn = rusqlite::Connection::open(&tmp_path)
                .map_err(|e| BackendError::Io(format!("{}: {e}", tmp_path.display())))?;
            // Same busy timeout as every other connection: a
            // stale temp file another process still holds must
            // not fail (or, via the backup retry, spin) the
            // snapshot without bound.
            tmp_conn
                .busy_timeout(BUSY_TIMEOUT)
                .map_err(|e| BackendError::Query(e.to_string()))?;
            {
                // Same final-sync bound on the
                // connection wait (wave 113 batch B):
                // an abandoned scan holding the mutex
                // errors the final snapshot at its
                // deadline instead of parking it.
                let mem_conn = match self.lock_deadline {
                    Some(deadline) => {
                        lock_conn_bounded(&self.conn, deadline, "final snapshot sync")?
                    }
                    None => self.conn.lock(),
                };
                let backup = rusqlite::backup::Backup::new(&mem_conn, &mut tmp_conn)
                    .map_err(|e| BackendError::Query(format!("flush backup init: {e}")))?;
                run_backup_bounded(&backup, "flush to disk failed")?;
            }
            // Fold the temp WAL into the main file and release the handle
            // before the rename (the drop closes the connection).
            let _ = tmp_conn.pragma_update(None, "wal_checkpoint", "TRUNCATE");
            Ok(())
        })();
        if let Err(e) = backup_result {
            remove_tmp(&tmp_path);
            return Err(e);
        }
        // Temp sidecars SQLite created during the backup get the
        // same restriction before anything becomes the database.
        restrict_database_files(&tmp_path);
        // Fsync the temp snapshot before it becomes the database:
        // the rename alone is atomic against process crashes, but
        // without this a power loss could rename a file whose
        // contents never reached the platter.
        let fsync_result = std::fs::OpenOptions::new()
            .write(true)
            .open(&tmp_path)
            .and_then(|file| file.sync_all());
        if let Err(e) = fsync_result {
            remove_tmp(&tmp_path);
            return Err(BackendError::Io(format!(
                "{}: fsync failed: {e}",
                tmp_path.display()
            )));
        }
        // Clobber guard: when portable-armed for this exact file,
        // re-stamp immediately before the rename (after the temp
        // backup, so the check-to-rename window is minimal). Any
        // difference — including the file now existing where none
        // did at hydration — is another process's state.
        let baseline = {
            let stamp = self.portable_stamp.lock();
            let hydrated = self.portable_path.lock();
            match (&*stamp, &*hydrated) {
                (Some(baseline), Some(hydrated)) if paths_match(hydrated, disk_path) => {
                    Some(baseline.clone())
                }
                _ => None,
            }
        };
        if let Some(baseline) = &baseline {
            match capture_disk_stamp(disk_path) {
                Ok(current) if current == *baseline => {}
                Ok(_) => {
                    remove_tmp(&tmp_path);
                    return Err(BackendError::Io(format!(
                        "portable snapshot refused: {} changed on disk since \
                         hydration/last flush (another process wrote it); \
                         refusing to overwrite another process's state — \
                         stop the other process and restart portable mode \
                         to re-hydrate its state",
                        disk_path.display()
                    )));
                }
                Err(e) => {
                    remove_tmp(&tmp_path);
                    return Err(BackendError::Io(format!(
                        "portable snapshot refused: cannot verify {} is \
                         unchanged before overwriting it ({e}); refusing \
                         to overwrite another process's state",
                        disk_path.display()
                    )));
                }
            }
        }
        // Rename the snapshot in, moving the old target's
        // sidecars aside first and deleting them only once the
        // rename has landed (see `rename_snapshot_into_place`):
        // deleting them first lost committed WAL data whenever
        // the rename then failed.
        if let Err(e) = rename_snapshot_into_place(&tmp_path, disk_path) {
            remove_tmp(&tmp_path);
            return Err(BackendError::Io(format!("atomic rename failed: {e}")));
        }
        // The snapshot landed: re-stamp from the new file so the
        // next flush compares against our own state. A capture
        // failure leaves the old baseline in place, so the next
        // flush fails closed with the refusal above rather than
        // blessing an unverified file.
        if baseline.is_some() {
            match capture_disk_stamp(disk_path) {
                Ok(stamp) => *self.portable_stamp.lock() = Some(stamp),
                Err(e) => tracing::warn!(
                    path = %disk_path.display(),
                    "portable snapshot landed but re-stamping it failed ({e}); \
                     the next flush will refuse until portable mode restarts"
                ),
            }
        }
        // Fsync the directory so the rename itself survives power
        // loss. Best-effort: the snapshot is already in place, so
        // a failure here is a durability warning, not a flush
        // failure. (Unix-only; Windows has no std directory fsync.)
        #[cfg(unix)]
        {
            let parent = disk_path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            if let Err(e) = std::fs::File::open(parent).and_then(|dir| dir.sync_all()) {
                tracing::warn!(
                    path = %disk_path.display(),
                    "portable snapshot landed but directory fsync failed: {e}"
                );
            }
        }
        Ok(())
    }
}

impl SqliteStore {
    /// Replace the declared-price map (stated `price_micros` per
    /// concrete `provider/model`, from config / catalog / runtime
    /// declarations). The server pushes a fresh map on build, on
    /// config reload, and after a catalog sync; pricing picks it up
    /// immediately. Declared prices are never persisted — a removed
    /// declaration simply stops pricing, instead of leaving a stale
    /// seed behind in the rates table.
    pub fn set_declared_rates(&self, rates: HashMap<String, Rates>) {
        // Declared prices arrive from config/catalog/runtime with
        // no rejection path back to their source, so an over-ceiling
        // value clamps to MAX_RATE_MICROS (with a warning) instead
        // of pricing at a figure that wraps the i64 cost column
        // negative and disables the daily-budget gate.
        let rates = rates
            .into_iter()
            .map(|(model, rate)| {
                if rate.validate().is_err() {
                    tracing::warn!(
                        model = %model,
                        prompt_micros = rate.prompt_micros,
                        completion_micros = rate.completion_micros,
                        cap = MAX_RATE_MICROS,
                        "declared rate exceeds ceiling; clamping"
                    );
                }
                (model, rate.clamped())
            })
            .collect();
        *self.declared_rates.write() = Arc::new(rates);
    }

    /// The declared-price map pricing currently sees, for the
    /// admin rates view: the same snapshot `price` reads, so the
    /// view cannot drift from what a request would be charged.
    pub fn declared_rates_snapshot(&self) -> HashMap<String, Rates> {
        (**self.declared_rates.read()).clone()
    }

    /// Explicitly persisted rates only, from the in-memory cache.
    /// This is the advertising source: declared prices already ride
    /// the registry listing, and embedded defaults are
    /// cost-estimation fallbacks, not stated prices for whichever
    /// provider happens to serve a model. Also the price-ceiling
    /// gate's source (wave 41 audit): the server pushes this
    /// snapshot into the registry so the judged price includes
    /// the persisted rate; frontier estimates never enter it.
    pub fn persisted_rates_snapshot(&self) -> Arc<HashMap<String, Rates>> {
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
    /// requests, including failover latency. Aggregation is grouped
    /// in SQL (see `model_aggregates_sql`): memory is O(distinct
    /// keys), with exact success latencies only under
    /// `EXACT_LATENCY_MAX_ROWS` total samples and the fixed-bucket
    /// histogram beyond — the same discipline as
    /// `usage_metrics_conn`, instead of loading every row in the
    /// window plus a latency vector per key.
    async fn model_usage_aggregates(
        &self,
        window: Duration,
        deadline: Instant,
    ) -> BackendResult<HashMap<String, ModelUsageAggregate>> {
        let conn = self.conn.clone();
        run_blocking_backend("model usage aggregates scan", move || {
            let conn = lock_conn_bounded(&conn, deadline, "model usage aggregates scan")?;
            let _busy_guard = busy_timeout_until(&conn, deadline)?;
            model_usage_aggregates_conn(&conn, window, Some(deadline))
        })
        .await
    }
}

/// [`SqliteStore::model_usage_aggregates`] body over a locked
/// connection (see that method for the semantics).
fn model_usage_aggregates_conn(
    conn: &rusqlite::Connection,
    window: Duration,
    deadline: Option<Instant>,
) -> BackendResult<HashMap<String, ModelUsageAggregate>> {
    let now = now_secs();
    let cutoff = now.saturating_sub(window.as_secs() as i64);
    // One lock across both queries (held by the caller): the
    // exact-sample pass is sized from the grouped pass, and a
    // writer slipping rows between them would break that bound.
    // Grouped in SQL: one row per distinct key crosses into
    // Rust, never every usage row in the window. Counts are
    // exact; success latencies, TTFTs, and throughputs ride
    // fixed-bucket histograms as the beyond-cap fallback.
    struct Group {
        model: String,
        samples: u64,
        successes: u64,
        hist: [u64; 24],
        ttft_samples: u64,
        throughput_samples: u64,
        ttft_hist: [u64; 24],
        throughput_hist: [u64; 16],
    }
    let sql = model_aggregates_sql();
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| BackendError::Query(e.to_string()))?;
    let mapped = stmt
        .query_map([cutoff, now], |r| {
            let mut hist = [0u64; 24];
            for (i, bucket) in hist.iter_mut().enumerate() {
                *bucket = saturating_u64(r.get::<_, f64>(3 + i)?);
            }
            let mut ttft_hist = [0u64; 24];
            for (i, bucket) in ttft_hist.iter_mut().enumerate() {
                *bucket = saturating_u64(r.get::<_, f64>(29 + i)?);
            }
            let mut throughput_hist = [0u64; 16];
            for (i, bucket) in throughput_hist.iter_mut().enumerate() {
                *bucket = saturating_u64(r.get::<_, f64>(53 + i)?);
            }
            Ok(Group {
                model: r.get::<_, String>(0)?,
                samples: saturating_u64(r.get::<_, f64>(1)?),
                successes: saturating_u64(r.get::<_, f64>(2)?),
                hist,
                ttft_samples: saturating_u64(r.get::<_, f64>(27)?),
                throughput_samples: saturating_u64(r.get::<_, f64>(28)?),
                ttft_hist,
                throughput_hist,
            })
        })
        .map_err(|e| BackendError::Query(e.to_string()))?;
    let mut groups: Vec<Group> = Vec::new();
    for row in mapped {
        groups.push(row.map_err(|e| BackendError::Query(e.to_string()))?);
    }
    drop(stmt);

    // Exact p50s while the window's success + TTFT samples
    // (counted per key, so combo-addressed rows count twice
    // — exactly the vectors the fold below builds;
    // throughput samples are a subset of TTFT samples) fit
    // the same cap `usage_metrics_conn` uses; beyond it the
    // histogram bucket bound stands, so a busy 24h window
    // never materializes per-key sample vectors without
    // bound.
    let total_exact_samples: u64 = groups.iter().fold(0u64, |acc, g| {
        acc.saturating_add(g.successes)
            .saturating_add(g.ttft_samples)
    });
    // Per key: (success latencies, TTFTs, throughputs).
    type ExactSamples = HashMap<String, (Vec<u64>, Vec<u64>, Vec<u64>)>;
    let mut exact: ExactSamples = HashMap::new();
    if total_exact_samples > 0 && total_exact_samples <= EXACT_LATENCY_MAX_ROWS {
        recap_busy_timeout(conn, deadline)?;
        let mut stmt = conn
            .prepare(&format!(
                "SELECT requested_model, served_model, provider, status, streamed,
                        usage_estimated, completion_tokens, latency_ms, ttft_ms,
                        error_code, combo
                     FROM usage
                     WHERE ts >= ?1 AND ts <= ?2 AND cached = 0
                       AND operation = 'chat'
                       AND (error_code IS NULL
                            OR error_code NOT IN ({NON_UPSTREAM_ERROR_CODES_NO_DISCONNECT}))
                       AND ((status BETWEEN 200 AND 299
                             AND (error_code IS NULL
                                  OR error_code != 'client_disconnected'))
                            OR ({TTFT_SAMPLE_COND}))"
            ))
            .map_err(|e| BackendError::Query(e.to_string()))?;
        let mapped = stmt
            .query_map([cutoff, now], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, i64>(6)?,
                    r.get::<_, i64>(7)?,
                    r.get::<_, Option<i64>>(8)?,
                    r.get::<_, Option<String>>(9)?,
                    r.get::<_, Option<String>>(10)?,
                ))
            })
            .map_err(|e| BackendError::Query(e.to_string()))?;
        // Streaming fold: rows are consumed one at a time and
        // only the (cap-bounded) samples are kept. The Rust
        // sample predicates judge each row, mirroring the
        // grouped SQL conditions.
        for row in mapped {
            let (
                requested,
                served,
                provider,
                status,
                streamed,
                estimated,
                completion,
                latency_ms,
                ttft_ms,
                error_code,
                combo,
            ) = row.map_err(|e| BackendError::Query(e.to_string()))?;
            let record = UsageRecord {
                status: status.clamp(0, u16::MAX as i64) as u16,
                streamed: streamed != 0,
                completion_tokens: completion.clamp(0, u32::MAX as i64) as u32,
                usage_estimated: estimated != 0,
                latency: Duration::from_millis(latency_ms.max(0) as u64),
                error_code,
                ttft_ms: ttft_ms.and_then(|v| u64::try_from(v).ok()),
                ..UsageRecord::default()
            };
            let counted_success = (200..300).contains(&record.status)
                && record.error_code.as_deref() != Some("client_disconnected");
            let latency = counted_success.then_some(latency_ms.max(0) as u64);
            let ttft = record.ttft_sample_ms();
            let throughput = record.throughput_sample_tps_milli();
            let served_key = served_aggregate_key(&provider, served);
            let mut push = |key: String| {
                let entry = exact.entry(key).or_default();
                if let Some(latency) = latency {
                    entry.0.push(latency);
                }
                if let Some(ttft) = ttft {
                    entry.1.push(ttft);
                }
                if let Some(throughput) = throughput {
                    entry.2.push(throughput);
                }
            };
            // Requested credit mirrors REQUESTED_CREDIT_SQL
            // (wave 93 batch A): a concrete requested id a
            // fallback served earns no exact samples either.
            if !requested.is_empty()
                && requested != served_key
                && (!requested.contains('/') || combo.as_deref() == Some(requested.as_str()))
            {
                push(requested);
            }
            push(served_key);
        }
    }

    Ok(groups
        .into_iter()
        .map(|group| {
            // Exact samples when the pass ran and holds this
            // kind for the key; the histogram bound otherwise.
            // No samples is `None`, never a fabricated zero.
            fn p50_of(
                samples: u64,
                values: Option<&mut Vec<u64>>,
                hist: &[u64],
                bounds: &[i64],
            ) -> Option<u64> {
                if samples == 0 {
                    return None;
                }
                match values {
                    Some(values) if !values.is_empty() => {
                        values.sort_unstable();
                        Some(percentile(values, 0.50))
                    }
                    _ => Some(hist_percentile_bounds(hist, bounds, samples, 0.50)),
                }
            }
            let (latencies, ttfts, throughputs) = match exact.get_mut(&group.model) {
                Some((a, b, c)) => (Some(a), Some(b), Some(c)),
                None => (None, None, None),
            };
            let latency_p50_ms = p50_of(
                group.successes,
                latencies,
                &group.hist,
                &LATENCY_BUCKET_BOUNDS_MS,
            );
            let ttft_p50_ms = p50_of(
                group.ttft_samples,
                ttfts,
                &group.ttft_hist,
                &LATENCY_BUCKET_BOUNDS_MS,
            );
            let throughput_p50_tps_milli = p50_of(
                group.throughput_samples,
                throughputs,
                &group.throughput_hist,
                &THROUGHPUT_BUCKET_BOUNDS_MILLI,
            );
            let aggregate = ModelUsageAggregate {
                model: group.model.clone(),
                latency_p50_ms,
                success_rate: group.successes as f64 / group.samples as f64,
                samples: group.samples,
                success_samples: group.successes,
                ttft_p50_ms,
                ttft_samples: group.ttft_samples,
                throughput_p50_tps_milli,
                throughput_samples: group.throughput_samples,
            };
            (group.model, aggregate)
        })
        .collect())
}

impl SqliteStore {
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
        // Wave 78 audit: a stated-but-unreadable token field
        // is a stated bill that cannot be priced from the
        // readable side — unpriced at any rate, the
        // non-streaming extractor's verdict on the same bill.
        if record.usage_unreadable {
            return (0, true);
        }
        let keys = price_keys(record);
        let rate = [persisted, declared, frontier_rates()]
            .into_iter()
            .find_map(|tier| keys.iter().find_map(|key| tier.get(key)));
        let tokens_present = record.prompt_tokens > 0
            || record.completion_tokens > 0
            || record.cache_read_input_tokens > 0
            || record.cache_creation_input_tokens > 0;
        // Unit-billed side operations (wave 58 batch B), on
        // success only: an error row consumed nothing the
        // router can state, exactly as before. A positive
        // stated quantity is a billed component: it prices
        // only beside a stated unit rate (explicit 0 states
        // free), summed with any stated token component, and
        // either component unrated makes the whole row
        // unpriced. An absent quantity beside a stated
        // nonzero unit rate is likewise unpriced — the
        // operator declared unit billing and this answer
        // stated no quantity to price it from, never a
        // fabricated $0 (wave 60 audit: an explicit-zero
        // unit rate states that side free, so an absent
        // quantity beside it prices the token component).
        // With no unit
        // rate stated and no quantity stated, the token bill
        // prices exactly as before (token-billed rerank /
        // transcription answers keep working); a stated zero
        // quantity is a known no-charge component and also
        // falls through to the token logic.
        if (200..300).contains(&record.status) {
            if let Some(quantity) = record.unit_quantity() {
                match quantity {
                    Some(quantity) if quantity.is_positive() => {
                        return match rate.and_then(|r| {
                            r.cost_micros_with_unit(
                                record.prompt_tokens,
                                record.completion_tokens,
                                record.cache_read_input_tokens,
                                record.cache_creation_input_tokens,
                                Some(quantity),
                            )
                        }) {
                            Some(cost) => (cost, false),
                            None => (0, true),
                        };
                    }
                    None if rate.is_some_and(|r| {
                        r.unit_rate_for_operation(&record.operation)
                            .flatten()
                            .is_some_and(|unit| unit > 0)
                    }) =>
                    {
                        return (0, true);
                    }
                    _ => {}
                }
            }
        }
        if !tokens_present {
            // Wave 39 audit M1: an estimated zero on a success
            // is absent usage (e.g. an Anthropic cache pre-warm
            // whose upstream reported none) — consumption is
            // unknown, so the cost is unknown too, at any rate.
            // Booking it as a true $0 contradicted the absent
            // usage the response itself reports. The row is
            // unpriced: no cost header, and the budget counts
            // unknown spend.
            if record.usage_estimated && (200..300).contains(&record.status) {
                return (0, true);
            }
            // Otherwise nothing was consumed (e.g. a 429
            // budget/rate-limit row that never reached a model,
            // or a reported zero): cost is genuinely zero, not
            // unknown. Marking it unpriced inflated the
            // unknown-cost count with rows that cost nothing.
            return (0, false);
        }
        match rate {
            Some(r) => (
                r.cost_micros_with_cache(
                    record.prompt_tokens,
                    record.completion_tokens,
                    record.cache_read_input_tokens,
                    record.cache_creation_input_tokens,
                ),
                false,
            ),
            None => (0, true),
        }
    }

    async fn usage_metrics(&self, deadline: Instant) -> BackendResult<UsageMetricsSummary> {
        let conn = self.conn.clone();
        run_blocking_backend("usage metrics scan", move || {
            let conn = lock_conn_bounded(&conn, deadline, "usage metrics scan")?;
            let _busy_guard = busy_timeout_until(&conn, deadline)?;
            usage_metrics_conn(&conn, Some(deadline))
        })
        .await
    }

    async fn cost_breakdown(&self, deadline: Instant) -> BackendResult<CostBreakdown> {
        let conn = self.conn.clone();
        run_blocking_backend("cost breakdown scan", move || {
            let conn = lock_conn_bounded(&conn, deadline, "cost breakdown scan")?;
            let _busy_guard = busy_timeout_until(&conn, deadline)?;
            cost_breakdown_conn(&conn, Some(deadline))
        })
        .await
    }
}

/// Shared read queries over a bare connection: the writable
/// store and the read-only store ([`ReadOnlyStore`]) run the
/// exact same SQL, so a dashboard reading a database file
/// directly can never drift from what the server reports.
/// Aggregate metrics over all recorded history: rollup sums +
/// raw sums in a single query, so a dashboard poll costs one
/// pass over the (retention-bounded) raw table plus the small
/// rollup — never a materialized latency vector. Counts, sums,
/// costs, and the mean latency are exact forever; percentiles
/// are exact only while no rollup row contributes and the raw
/// table is small (see the module docs), and otherwise report
/// the histogram bucket bound containing the rank.
fn usage_metrics_conn(
    conn: &rusqlite::Connection,
    deadline: Option<Instant>,
) -> BackendResult<UsageMetricsSummary> {
    let sql = usage_metrics_sql(
        has_cache_columns(conn, deadline),
        has_ttft_columns(conn, deadline),
    );
    recap_busy_timeout(conn, deadline)?;
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| BackendError::Query(e.to_string()))?;
    let (mut summary, raw_requests, rollup_requests, hist) = stmt
        .query_row([], |r| {
            let mut hist = [0u64; 24];
            for (i, bucket) in hist.iter_mut().enumerate() {
                *bucket = saturating_u64(r.get::<_, f64>(12 + i)?);
            }
            Ok((
                UsageMetricsSummary {
                    requests: saturating_u64(r.get::<_, f64>(0)?),
                    succeeded: saturating_u64(r.get::<_, f64>(1)?),
                    failed: saturating_u64(r.get::<_, f64>(2)?),
                    prompt_tokens: saturating_u64(r.get::<_, f64>(3)?),
                    completion_tokens: saturating_u64(r.get::<_, f64>(4)?),
                    // Cache sums ride after the histogram buckets
                    // (indices 36/37) so the established column
                    // order up to the histogram never shifts.
                    cache_read_input_tokens: saturating_u64(r.get::<_, f64>(36)?),
                    cache_creation_input_tokens: saturating_u64(r.get::<_, f64>(37)?),
                    total_cost_micros: saturating_u64(r.get::<_, f64>(5)?),
                    estimated_rows: saturating_u64(r.get::<_, f64>(6)?),
                    streamed_requests: saturating_u64(r.get::<_, f64>(7)?),
                    failovers: saturating_u64(r.get::<_, f64>(8)?),
                    avg_latency_ms: 0,
                    p50_latency_ms: 0,
                    p95_latency_ms: 0,
                    p99_latency_ms: 0,
                    // TTFT/throughput sums ride after the cache
                    // sums (indices 38..42), exact raw + rollup.
                    ttft_samples: saturating_u64(r.get::<_, f64>(39)?),
                    avg_ttft_ms: None,
                    throughput_samples: saturating_u64(r.get::<_, f64>(41)?),
                    avg_throughput_tps_milli: None,
                    // Exact sums behind the means, kept on the
                    // summary for Prometheus sum/count series:
                    // latency at index 9, TTFT/throughput sums
                    // at 38/40. All raw + rollup, so identical
                    // after retention folding.
                    latency_sum_ms: saturating_u64(r.get::<_, f64>(9)?),
                    ttft_sum_ms: saturating_u64(r.get::<_, f64>(38)?),
                    throughput_milli_sum: saturating_u64(r.get::<_, f64>(40)?),
                },
                saturating_u64(r.get::<_, f64>(10)?),
                saturating_u64(r.get::<_, f64>(11)?),
                hist,
            ))
        })
        .map_err(|e| BackendError::Query(e.to_string()))?;
    drop(stmt);
    summary.avg_latency_ms = summary
        .latency_sum_ms
        .checked_div(summary.requests)
        .unwrap_or(0);
    // Means over samples only; no sample is unknown, never 0.
    summary.avg_ttft_ms = summary.ttft_sum_ms.checked_div(summary.ttft_samples);
    summary.avg_throughput_tps_milli = summary
        .throughput_milli_sum
        .checked_div(summary.throughput_samples);
    if rollup_requests == 0 && raw_requests > 0 && raw_requests <= EXACT_LATENCY_MAX_ROWS {
        // Exact percentiles from the samples, bounded by
        // EXACT_LATENCY_MAX_ROWS so the vector stays small.
        recap_busy_timeout(conn, deadline)?;
        let mut stmt = conn
            .prepare("SELECT latency_ms FROM usage")
            .map_err(|e| BackendError::Query(e.to_string()))?;
        let rows = stmt
            .query_map([], |r| r.get::<_, i64>(0).map(|v| v.max(0) as u64))
            .map_err(|e| BackendError::Query(e.to_string()))?;
        let mut latencies = Vec::with_capacity(raw_requests as usize);
        for row in rows {
            latencies.push(row.map_err(|e| BackendError::Query(e.to_string()))?);
        }
        latencies.sort_unstable();
        summary.p50_latency_ms = percentile(&latencies, 0.50);
        summary.p95_latency_ms = percentile(&latencies, 0.95);
        summary.p99_latency_ms = percentile(&latencies, 0.99);
    } else if summary.requests > 0 {
        summary.p50_latency_ms = hist_percentile(&hist, summary.requests, 0.50);
        summary.p95_latency_ms = hist_percentile(&hist, summary.requests, 0.95);
        summary.p99_latency_ms = hist_percentile(&hist, summary.requests, 0.99);
    }
    Ok(summary)
}

/// Cost breakdown over all recorded history. The raw part is a
/// SQL `GROUP BY` (one grouped row per dimension combination
/// crosses into Rust, not every usage row); the rollup part is
/// the same grouping over the folded days. Merging the two
/// preserves the historical semantics exactly: lines count only
/// 2xx rows as `requests` but accumulate tokens, cost, and
/// estimated rows from every row, and empty combo/role produce
/// no line.
/// Per-tag recorded usage/cost over retained raw rows
/// (wave 74 batch B), plus the explicit untagged bucket
/// and the retention-truncated flag, in ONE statement so
/// a prune committing in another process cannot be
/// half-seen. This is not a partition: the join counts a
/// multi-tag row's full requests/tokens/cost under each
/// of its tags, so per-tag sums overlap and exceed the
/// recorded total by design. Folded history carries no
/// tags (the rollup never stores client labels; prune
/// deletes side rows with their rows), so when the
/// rollup holds folded rows `retention_truncated` is
/// true: the same folded-history detection the usage
/// export states, at whole-history scope. A pre-v10
/// database opened read-only has no tag storage: every
/// raw row it recorded is untagged, which is exactly
/// what it states. A foreign side row whose tag is not
/// well-formed is skipped, never surfaced as a label
/// this build would not have recorded.
fn tag_cost_breakdown_conn(
    conn: &rusqlite::Connection,
    deadline: Option<Instant>,
) -> BackendResult<TagCostBreakdown> {
    let has_tags_column =
        table_columns(conn, "usage").is_ok_and(|columns| columns.iter().any(|c| c.name == "tags"));
    // Re-cap between probes (wave 152 batch B, as
    // `has_cache_columns`): each probe swallows a
    // busy error, so waits must not stack.
    let _ = recap_busy_timeout(conn, deadline);
    let has_tag_storage = has_tags_column
        && conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master \
                 WHERE type = 'table' AND name = 'usage_tag')",
                [],
                |row| row.get::<_, bool>(0),
            )
            .unwrap_or(false);
    // Aggregate columns over one row set, `prefix` naming
    // the usage table in that branch (`u.` joined, bare
    // for the untagged scan). Priced cost only, like
    // every cost aggregate here: a corrupt negative-cost
    // row can never cancel real spend.
    let aggregates = |prefix: &str| {
        format!(
            "COUNT(*), \
             COALESCE(total({prefix}status BETWEEN 200 AND 299), 0), \
             COALESCE(total({prefix}status >= 400 AND {prefix}status != 499), 0), \
             COALESCE(total({prefix}prompt_tokens), 0), \
             COALESCE(total({prefix}completion_tokens), 0), \
             COALESCE(total(CASE WHEN {prefix}cost_micros > 0 \
                            THEN {prefix}cost_micros ELSE 0 END), 0), \
             COALESCE(total({prefix}unpriced != 0), 0)"
        )
    };
    let folded = "(SELECT EXISTS(SELECT 1 FROM usage_rollup WHERE requests > 0))";
    let sql = if has_tag_storage {
        format!(
            "SELECT t.tag, {joined}, {folded}              FROM usage_tag t JOIN usage u ON u.id = t.usage_id              GROUP BY t.tag              UNION ALL              SELECT NULL, {bare}, {folded} FROM usage WHERE tags IS NULL",
            joined = aggregates("u."),
            bare = aggregates(""),
        )
    } else {
        format!(
            "SELECT NULL, {bare}, {folded} FROM usage",
            bare = aggregates("")
        )
    };
    recap_busy_timeout(conn, deadline)?;
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| BackendError::Query(e.to_string()))?;
    let rows = stmt
        .query_map([], |r| {
            let prompt_tokens = saturating_u64(r.get::<_, f64>(4)?);
            let completion_tokens = saturating_u64(r.get::<_, f64>(5)?);
            let unpriced_rows = saturating_u64(r.get::<_, f64>(7)?);
            Ok((
                r.get::<_, Option<String>>(0)?,
                TagCostLine {
                    requests: saturating_u64(r.get::<_, i64>(1)? as f64),
                    succeeded: saturating_u64(r.get::<_, f64>(2)?),
                    failed: saturating_u64(r.get::<_, f64>(3)?),
                    prompt_tokens,
                    completion_tokens,
                    total_tokens: prompt_tokens.saturating_add(completion_tokens),
                    cost_micros: saturating_u64(r.get::<_, f64>(6)?),
                    unpriced_rows,
                    cost_is_floor: unpriced_rows > 0,
                },
                r.get::<_, bool>(8)?,
            ))
        })
        .map_err(|e| BackendError::Query(e.to_string()))?;
    let mut breakdown = TagCostBreakdown::default();
    for row in rows {
        let (tag, line, folded) = row.map_err(|e| BackendError::Query(e.to_string()))?;
        breakdown.retention_truncated = folded;
        match tag {
            Some(tag) if crate::types::is_valid_request_tag(&tag) => {
                breakdown.tags.insert(tag, line);
            }
            Some(_) => {}
            None => breakdown.untagged = line,
        }
    }
    Ok(breakdown)
}

fn cost_breakdown_conn(
    conn: &rusqlite::Connection,
    deadline: Option<Instant>,
) -> BackendResult<CostBreakdown> {
    // One statement, one snapshot: a prune committing in
    // another process (CLI reader vs server writer) can never
    // be half-seen as raw + rollup double-count.
    let groups: Vec<CostGroup> = {
        let cache = has_cache_columns(conn, deadline);
        let sql = format!(
            "{} UNION ALL {}",
            cost_groups_raw_sql(cache),
            cost_groups_rollup_sql(cache)
        );
        recap_busy_timeout(conn, deadline)?;
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|e| BackendError::Query(e.to_string()))?;
        let rows = stmt
            .query_map([], |r| {
                Ok(CostGroup {
                    provider: r.get(0)?,
                    served_model: r.get(1)?,
                    combo: r.get(2)?,
                    role: r.get(3)?,
                    counted_requests: saturating_u64(r.get::<_, f64>(4)?),
                    prompt_tokens: saturating_u64(r.get::<_, f64>(5)?),
                    completion_tokens: saturating_u64(r.get::<_, f64>(6)?),
                    estimated_rows: saturating_u64(r.get::<_, f64>(7)?),
                    unpriced_rows: saturating_u64(r.get::<_, f64>(8)?),
                    priced_cost_micros: saturating_u64(r.get::<_, f64>(9)?),
                    cache_read_input_tokens: saturating_u64(r.get::<_, f64>(10)?),
                    cache_creation_input_tokens: saturating_u64(r.get::<_, f64>(11)?),
                })
            })
            .map_err(|e| BackendError::Query(e.to_string()))?;
        let mut groups = Vec::new();
        for row in rows {
            groups.push(row.map_err(|e| BackendError::Query(e.to_string()))?);
        }
        groups
    };

    let mut breakdown = CostBreakdown::default();
    for group in &groups {
        breakdown.total_micros =
            saturating_add_capped(breakdown.total_micros, group.priced_cost_micros);
        breakdown.unpriced_rows =
            saturating_add_capped(breakdown.unpriced_rows, group.unpriced_rows);
        accumulate_group(&mut breakdown.by_provider, &group.provider, group);
        accumulate_group(&mut breakdown.by_model, &group.served_model, group);
        if !group.combo.is_empty() {
            accumulate_group(&mut breakdown.by_combo, &group.combo, group);
        }
        if !group.role.is_empty() {
            accumulate_group(&mut breakdown.by_role, &group.role, group);
        }
    }
    breakdown.by_tag = tag_cost_breakdown_conn(conn, deadline)?;
    Ok(breakdown)
}

fn aliases_conn(conn: &rusqlite::Connection) -> BackendResult<HashMap<String, String>> {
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

/// Whether both `usage` and `usage_rollup` carry the version-3
/// prompt-cache columns. The writable store migrates at open, so
/// this is only false for a pre-version-3 database opened
/// read-only; the shared aggregate queries then sum literal zeros
/// for the cache shares (that database recorded none) instead of
/// failing on a missing column.
/// Whether `usage` carries the version-8 `ttft_ms` column
/// and `usage_rollup` its TTFT/throughput sums. Same
/// read-only-old-database discipline as
/// [`has_cache_columns`]: a pre-v8 file opened read-only
/// sums literal zeros (no samples recorded) instead of
/// failing on missing columns.
fn has_ttft_columns(conn: &rusqlite::Connection, deadline: Option<Instant>) -> bool {
    // Re-cap before each probe (wave 152 batch B):
    // a busy error here reads as "column absent", so
    // without it each probe stacked its own capped
    // wait ahead of the main statement.
    let _ = recap_busy_timeout(conn, deadline);
    let usage_ok = table_columns(conn, "usage")
        .is_ok_and(|columns| columns.iter().any(|c| c.name == "ttft_ms"));
    let _ = recap_busy_timeout(conn, deadline);
    let rollup_ok = table_columns(conn, "usage_rollup").is_ok_and(|columns| {
        [
            "ttft_sum_ms",
            "ttft_count",
            "throughput_milli_sum",
            "throughput_count",
        ]
        .iter()
        .all(|col| columns.iter().any(|c| c.name == *col))
    });
    usage_ok && rollup_ok
}

fn has_cache_columns(conn: &rusqlite::Connection, deadline: Option<Instant>) -> bool {
    ["usage", "usage_rollup"].iter().all(|table| {
        let _ = recap_busy_timeout(conn, deadline);
        table_columns(conn, table).is_ok_and(|columns| {
            ["cache_read_input_tokens", "cache_creation_input_tokens"]
                .iter()
                .all(|col| columns.iter().any(|c| c.name == *col))
        })
    })
}

/// Aggregate counters (rollup sums + raw sums, so identical
/// before and after a retention prune). Status 499 (client
/// disconnected mid-stream) is excluded from `failed`
/// everywhere it is summed: the client hanging up is not a
/// provider failure.
fn totals_conn(conn: &rusqlite::Connection, deadline: Option<Instant>) -> BackendResult<Totals> {
    // Cache sums append after the established columns; a
    // pre-version-3 database opened read-only (never migrated)
    // sums literal zeros instead of failing on the missing
    // columns — it recorded no cache tokens.
    let (usage_read, usage_creation, rollup_read, rollup_creation) =
        if has_cache_columns(conn, deadline) {
            (
                "COALESCE(total(cache_read_input_tokens), 0)",
                "COALESCE(total(cache_creation_input_tokens), 0)",
                "COALESCE(total(cache_read_input_tokens), 0)",
                "COALESCE(total(cache_creation_input_tokens), 0)",
            )
        } else {
            ("0", "0", "0", "0")
        };
    recap_busy_timeout(conn, deadline)?;
    let mut stmt = conn
        .prepare_cached(&format!(
            "SELECT COALESCE(total(requests), 0),
                    COALESCE(total(succeeded), 0),
                    COALESCE(total(failed), 0),
                    COALESCE(total(prompt_tokens), 0),
                    COALESCE(total(completion_tokens), 0),
                    COALESCE(total(estimated_sum), 0),
                    COALESCE(total(cache_read_input_tokens), 0),
                    COALESCE(total(cache_creation_input_tokens), 0)
             FROM (
                SELECT COUNT(*) AS requests,
                       COALESCE(total(status BETWEEN 200 AND 299), 0) AS succeeded,
                       COALESCE(total(status >= 400 AND status != 499), 0) AS failed,
                       COALESCE(total(prompt_tokens), 0) AS prompt_tokens,
                       COALESCE(total(completion_tokens), 0) AS completion_tokens,
                       COALESCE(total(usage_estimated != 0), 0) AS estimated_sum,
                       {usage_read} AS cache_read_input_tokens,
                       {usage_creation} AS cache_creation_input_tokens
                FROM usage
                UNION ALL
                SELECT COALESCE(total(requests), 0),
                       COALESCE(total(succeeded), 0),
                       COALESCE(total(failed), 0),
                       COALESCE(total(prompt_tokens), 0),
                       COALESCE(total(completion_tokens), 0),
                       COALESCE(total(estimated_sum), 0),
                       {rollup_read},
                       {rollup_creation}
                FROM usage_rollup
             )"
        ))
        .map_err(|e| BackendError::Query(e.to_string()))?;
    stmt.query_row([], |r| {
        Ok(Totals {
            requests: saturating_u64(r.get::<_, f64>(0)?),
            succeeded: saturating_u64(r.get::<_, f64>(1)?),
            failed: saturating_u64(r.get::<_, f64>(2)?),
            prompt_tokens: saturating_u64(r.get::<_, f64>(3)?),
            completion_tokens: saturating_u64(r.get::<_, f64>(4)?),
            estimated_usage_rows: saturating_u64(r.get::<_, f64>(5)?),
            cache_read_input_tokens: saturating_u64(r.get::<_, f64>(6)?),
            cache_creation_input_tokens: saturating_u64(r.get::<_, f64>(7)?),
        })
    })
    .map_err(|e| BackendError::Query(e.to_string()))
}

/// Per-UTC-day recorded usage over
/// `[from_day_start_ts, to_day_start_ts_exclusive)`:
/// raw rows grouped by their UTC day UNION ALL the
/// retention rollup (already keyed by UTC day start),
/// re-aggregated per day. Every summed field exists in
/// both sources with the same meaning (the rollup fold
/// stores `succeeded`/`failed` under the `totals`
/// classification, token sums as recorded,
/// `priced_cost_micros` as the positive-cost sum, and
/// `unpriced_rows`/`estimated_rows` counts), so a day's
/// figures are identical before and after it folds.
/// Sparse: days with no recorded rows do not appear.
fn daily_usage_conn(
    conn: &rusqlite::Connection,
    from_day_start_ts: i64,
    to_day_start_ts_exclusive: i64,
) -> BackendResult<Vec<DailyUsage>> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT day,
                    COALESCE(total(requests), 0),
                    COALESCE(total(succeeded), 0),
                    COALESCE(total(failed), 0),
                    COALESCE(total(prompt_tokens), 0),
                    COALESCE(total(completion_tokens), 0),
                    COALESCE(total(estimated_rows), 0),
                    COALESCE(total(cost_micros), 0),
                    COALESCE(total(unpriced_rows), 0)
             FROM (
                SELECT ts - ((ts % 86400) + 86400) % 86400 AS day,
                       COUNT(*) AS requests,
                       COALESCE(total(status BETWEEN 200 AND 299), 0) AS succeeded,
                       COALESCE(total(status >= 400 AND status != 499), 0) AS failed,
                       COALESCE(total(prompt_tokens), 0) AS prompt_tokens,
                       COALESCE(total(completion_tokens), 0) AS completion_tokens,
                       COALESCE(total(usage_estimated != 0), 0) AS estimated_rows,
                       COALESCE(total(CASE WHEN cost_micros > 0 \
                                        THEN cost_micros ELSE 0 END), 0) AS cost_micros,
                       COALESCE(total(unpriced != 0), 0) AS unpriced_rows
                FROM usage
                WHERE ts >= ?1 AND ts < ?2
                GROUP BY day
                UNION ALL
                SELECT day,
                       COALESCE(total(requests), 0),
                       COALESCE(total(succeeded), 0),
                       COALESCE(total(failed), 0),
                       COALESCE(total(prompt_tokens), 0),
                       COALESCE(total(completion_tokens), 0),
                       COALESCE(total(estimated_rows), 0),
                       COALESCE(total(priced_cost_micros), 0),
                       COALESCE(total(unpriced_rows), 0)
                FROM usage_rollup
                WHERE day >= ?1 AND day < ?2
                GROUP BY day
             )
             GROUP BY day
             ORDER BY day",
        )
        .map_err(|e| BackendError::Query(e.to_string()))?;
    let rows = stmt
        .query_map(
            rusqlite::params![from_day_start_ts, to_day_start_ts_exclusive],
            |r| {
                Ok(DailyUsage {
                    day_start_ts: r.get(0)?,
                    requests: saturating_u64(r.get::<_, f64>(1)?),
                    succeeded: saturating_u64(r.get::<_, f64>(2)?),
                    failed: saturating_u64(r.get::<_, f64>(3)?),
                    prompt_tokens: saturating_u64(r.get::<_, f64>(4)?),
                    completion_tokens: saturating_u64(r.get::<_, f64>(5)?),
                    estimated_rows: saturating_u64(r.get::<_, f64>(6)?),
                    cost_micros: saturating_u64(r.get::<_, f64>(7)?),
                    unpriced_rows: saturating_u64(r.get::<_, f64>(8)?),
                })
            },
        )
        .map_err(|e| BackendError::Query(e.to_string()))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| BackendError::Query(e.to_string()))
}

/// Runtime providers in id order, in the synchronous
/// [`RuntimeProvider`] shape (the payload's own shape).
fn list_providers_conn(conn: &rusqlite::Connection) -> BackendResult<Vec<RuntimeProvider>> {
    let mut stmt = conn
        .prepare_cached("SELECT payload FROM providers ORDER BY id")
        .map_err(|e| BackendError::Query(e.to_string()))?;
    let rows = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(|e| BackendError::Query(e.to_string()))?;
    let mut out = Vec::new();
    for row in rows {
        let payload = row.map_err(|e| BackendError::Query(e.to_string()))?;
        let provider: Provider = serde_json::from_str(&payload)
            .map_err(|e| BackendError::Invalid(format!("corrupt provider: {e}")))?;
        out.push(provider.into());
    }
    Ok(out)
}

/// Registered proxies in id order.
fn proxies_conn(conn: &rusqlite::Connection) -> BackendResult<Vec<ProxyRecord>> {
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

/// A truly read-only view of an existing database file, for
/// inspection commands (status, costs, keys/proxy listing, the
/// TUI dashboard, MCP read tools) that must never mutate what
/// they read: no directory creation, no WAL/schema setup or
/// migration, no retention prune, no writer thread. The
/// connection is opened `READ_ONLY | NO_MUTEX` with
/// `query_only=ON`, so even a bug in a read query cannot write.
/// A missing file, a schema newer than this build, or a
/// database missing a table the read set needs is a named error —
/// never fabricated zeros that look like a fresh install.
///
/// The store remembers the path and the identity of the file it
/// opened, and re-stats the path before every query. Portable
/// mode replaces the database by atomic rename on every snapshot
/// flush; a connection held across that rename points at the
/// unlinked old inode and would keep answering from the frozen
/// snapshot forever (the TUI dashboard silently froze this way).
/// When the identity changes the store reopens — re-validating
/// the schema exactly as [`open_readonly`] does — and swaps the
/// connection. When the path cannot be stat'ed or the
/// replacement cannot be opened, the query errors instead of
/// serving the frozen snapshot; the old connection and identity
/// are kept, so the next query retries and a later valid file
/// recovers without restarting the reader.
pub struct ReadOnlyStore {
    path: PathBuf,
    inner: Mutex<ReadOnlyInner>,
}

/// The live connection plus the identity of the file it was
/// opened from, under one lock so a query and a reopen can
/// never interleave.
struct ReadOnlyInner {
    conn: rusqlite::Connection,
    identity: FileIdentity,
}

/// Identity of the database file at a moment. On Unix the
/// `(dev, ino)` pair is exact: a snapshot temp file is created
/// while the old database still exists, so the rename always
/// lands a different inode. Elsewhere there is no portable
/// inode, so length + mtime stand in — a replacement that
/// preserves both to the tick would be missed, which is still
/// strictly better than never checking.
#[cfg(unix)]
type FileIdentity = (u64, u64);
#[cfg(not(unix))]
type FileIdentity = (u64, Option<SystemTime>);

/// Stat `path` for its [`FileIdentity`]. A failure is a named
/// error, never a reason to keep serving the previous file.
fn readonly_file_identity(path: &Path) -> BackendResult<FileIdentity> {
    let metadata = std::fs::metadata(path).map_err(|e| {
        BackendError::Io(format!(
            "cannot open database read-only at {}: {e}",
            path.display()
        ))
    })?;
    #[cfg(unix)]
    {
        Ok((metadata.dev(), metadata.ino()))
    }
    #[cfg(not(unix))]
    {
        Ok((metadata.len(), metadata.modified().ok()))
    }
}

/// Tables the read-only read set (usage metrics, cost breakdown,
/// totals, aliases, providers, proxies) queries.
/// `catalog_snapshot` is deliberately not required: it is
/// additive and older databases legitimately lack it, and
/// nothing here reads it.
const READONLY_REQUIRED_TABLES: &[&str] =
    &["usage", "usage_rollup", "aliases", "providers", "proxies"];

/// Open `path` read-only (see [`ReadOnlyStore`]).
pub fn open_readonly(path: impl AsRef<Path>) -> BackendResult<ReadOnlyStore> {
    let path = path.as_ref();
    // Stat BEFORE opening: if a rename lands between the stat
    // and the open, the stored identity is the old file's, so
    // the next query sees the mismatch and reopens — the race
    // costs one extra reopen, never a frozen snapshot. (Stat'ing
    // after the open could pair the new file's identity with a
    // connection to the old inode and miss the replacement
    // forever.)
    let identity = readonly_file_identity(path)?;
    let conn = open_readonly_conn_with_fallback(path)?;
    Ok(ReadOnlyStore {
        path: path.to_path_buf(),
        inner: Mutex::new(ReadOnlyInner { conn, identity }),
    })
}

/// One read-only open of `path`, with the checkpointed-WAL
/// `immutable=1` fallback. Used for the initial open and for
/// every reopen after a replacement, so a swapped-in file gets
/// exactly the same treatment (and schema validation) as the
/// file the store started with. The fallback's `immutable=1`
/// assumption — the file never changes — is safe under the
/// identity check: a replacement reopens instead of being read
/// through the stale immutable connection.
fn open_readonly_conn_with_fallback(path: &Path) -> BackendResult<rusqlite::Connection> {
    match open_readonly_conn(path, false) {
        Ok(conn) => Ok(conn),
        Err(e) => {
            // A checkpointed WAL database with no -shm/-wal in a
            // directory this process cannot write cannot be opened
            // plain read-only: SQLite wants to create the -shm
            // index and fails with "attempt to write a readonly
            // database". With no WAL content outstanding (no -wal
            // file, or an empty one) every committed row is in the
            // main file, so an `immutable=1` open reads exactly
            // the same data without creating sidecar files. A
            // non-empty -wal is never bypassed this way — its rows
            // would be silently invisible — and neither is a
            // non-empty rollback -journal: it marks a hot journal
            // whose transaction must be rolled back before the
            // main file is consistent, which `immutable=1` would
            // silently skip. In both cases the original error
            // stands instead.
            let recoverable = matches!(&e, BackendError::Query(msg)
                if msg.contains("readonly") || msg.contains("unable to open"));
            if recoverable && immutable_fallback_blocker(path).is_none() {
                // The immutable URI is built from the path as text;
                // a non-UTF-8 path has no faithful text form, and
                // a lossy rendering could open a *different* file.
                // Refuse with a named error instead.
                if path.to_str().is_none() {
                    return Err(BackendError::Io(format!(
                        "cannot open database read-only at {}: plain read-only open \
                         failed ({e}) and the immutable fallback cannot address a \
                         non-UTF-8 path without risking a different file",
                        path.display()
                    )));
                }
                if let Ok(conn) = open_readonly_conn(path, true) {
                    return Ok(conn);
                }
            }
            Err(e)
        }
    }
}

/// The sidecar file (`-wal` / `-journal` / `-shm`) beside `path`,
/// built on the raw `OsStr` so a non-UTF-8 database path checks
/// its own sidecars, not a lossy rendering's.
fn sidecar_path(path: &Path, suffix: &str) -> std::path::PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    std::path::PathBuf::from(os)
}

/// Why the `immutable=1` fallback must not run for `path`, if it
/// must not: a non-empty `-wal` (committed rows not yet in the
/// main file) or a non-empty rollback `-journal` (a hot journal
/// awaiting rollback) would both be silently ignored by an
/// immutable open. A sidecar that cannot be stat'ed for a reason
/// other than absence also blocks — fail closed.
fn immutable_fallback_blocker(path: &Path) -> Option<&'static str> {
    for suffix in ["-wal", "-journal"] {
        match std::fs::metadata(sidecar_path(path, suffix)) {
            Ok(m) if m.len() > 0 => return Some(suffix),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Some(suffix),
        }
    }
    None
}

/// One read-only open attempt: flags, busy timeout, `query_only`,
/// and schema validation. `immutable` selects the URI form used
/// only as the checkpointed-WAL fallback in [`open_readonly`].
fn open_readonly_conn(path: &Path, immutable: bool) -> BackendResult<rusqlite::Connection> {
    let flags =
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = if immutable {
        // The URI form needs the path as text. A non-UTF-8 path
        // rendered lossily could name a different file, so refuse
        // rather than open whatever the replacement characters
        // happen to resolve to.
        let Some(path_str) = path.to_str() else {
            return Err(BackendError::Io(format!(
                "cannot open database read-only at {}: non-UTF-8 path cannot be \
                 addressed by the immutable fallback URI",
                path.display()
            )));
        };
        // Minimal URI escaping for the path characters that would
        // otherwise terminate or fragment the URI.
        let escaped = path_str
            .replace('%', "%25")
            .replace('?', "%3f")
            .replace('#', "%23");
        rusqlite::Connection::open_with_flags(
            format!("file:{escaped}?mode=ro&immutable=1"),
            flags | rusqlite::OpenFlags::SQLITE_OPEN_URI,
        )
    } else {
        rusqlite::Connection::open_with_flags(path, flags)
    }
    .map_err(|e| {
        BackendError::Io(format!(
            "cannot open database read-only at {}: {e}",
            path.display()
        ))
    })?;
    // A router may hold the write lock briefly; wait rather than
    // fail, exactly like the writable store.
    conn.busy_timeout(BUSY_TIMEOUT)
        .map_err(|e| BackendError::Query(e.to_string()))?;
    conn.pragma_update(None, "query_only", "ON")
        .map_err(|e| BackendError::Query(e.to_string()))?;
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .map_err(|e| BackendError::Query(e.to_string()))?;
    if version > SCHEMA_VERSION {
        return Err(BackendError::Query(format!(
            "database schema user_version {version} is newer than this build \
             supports ({SCHEMA_VERSION}); refusing to read it rather than \
             misreport its contents"
        )));
    }
    for table in READONLY_REQUIRED_TABLES {
        let exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master \
                 WHERE type = 'table' AND name = ?1)",
                [table],
                |r| r.get(0),
            )
            .map_err(|e| BackendError::Query(e.to_string()))?;
        if !exists {
            return Err(BackendError::Query(format!(
                "database at {} has no `{table}` table (schema user_version \
                 {version}); it predates this build's schema or is not a \
                 vibe-router database — refusing to report fabricated zeros",
                path.display()
            )));
        }
    }
    Ok(conn)
}

impl ReadOnlyStore {
    /// Open `path` read-only (see [`open_readonly`]).
    pub fn open(path: impl AsRef<Path>) -> BackendResult<Self> {
        open_readonly(path)
    }

    /// Run one read query, first reopening if the database file
    /// was replaced since the connection was opened (see the
    /// [`ReadOnlyStore`] docs). The fast path is one stat; the
    /// identity is taken before any reopen for the same reason
    /// [`open_readonly`] stats before opening.
    fn with_conn<T>(
        &self,
        query: impl FnOnce(&rusqlite::Connection) -> BackendResult<T>,
    ) -> BackendResult<T> {
        let mut inner = self.inner.lock();
        let identity = readonly_file_identity(&self.path)?;
        if identity != inner.identity {
            // On failure the old connection and identity stand,
            // so the next query retries the reopen instead of
            // this error (or the frozen snapshot) becoming
            // permanent.
            let conn = open_readonly_conn_with_fallback(&self.path)?;
            inner.conn = conn;
            inner.identity = identity;
        }
        query(&inner.conn)
    }

    /// Aggregate usage metrics (same query as the writable store).
    pub fn usage_metrics(&self) -> BackendResult<UsageMetricsSummary> {
        self.with_conn(|conn| usage_metrics_conn(conn, None))
    }

    /// Cost breakdown (same query as the writable store).
    pub fn cost_breakdown(&self) -> BackendResult<CostBreakdown> {
        self.with_conn(|conn| cost_breakdown_conn(conn, None))
    }

    /// `alias -> target` (same query as the writable store).
    pub fn aliases(&self) -> BackendResult<HashMap<String, String>> {
        self.with_conn(aliases_conn)
    }

    /// Aggregate counters (same query as the writable store's
    /// `totals`).
    pub fn totals(&self) -> BackendResult<Totals> {
        self.with_conn(|conn| totals_conn(conn, None))
    }

    /// Runtime providers (same query as the writable store's
    /// `list_providers`).
    pub fn list_providers(&self) -> BackendResult<Vec<RuntimeProvider>> {
        self.with_conn(list_providers_conn)
    }

    /// Registered proxies (same query as the writable store's
    /// `get_proxies`).
    pub fn proxies(&self) -> BackendResult<Vec<ProxyRecord>> {
        self.with_conn(proxies_conn)
    }
}

/// Spawn the single background writer on its own dedicated
/// thread, always — never on the caller's runtime. A writer
/// bound to the opening runtime died with it: accepted rows in
/// the queue were lost and later reads served stale success
/// over a queue nobody drained. The dedicated thread (with its
/// own current-thread runtime for the channel/timer) lives
/// until every sender is dropped, i.e. until the store itself
/// is gone, whatever runtime opened or later uses the store.
///
/// The writer also owns retention pruning: first shortly after
/// open ([`PRUNE_FIRST_DELAY`], so frequent restarts cannot starve
/// it), then hourly or every [`PRUNE_EVERY_INSERTS`] usage inserts
/// it folds expired raw rows into the rollup (see the module
/// docs). Pruning here — not on a dashboard read, not at open —
/// keeps it off every latency path; each batch holds the
/// connection mutex only for its own transaction, exactly like a
/// write.
///
/// Known trade (head-of-line blocking): one FIFO writer means a
/// slow insert (bounded retries against an external lock) or a
/// prune batch delays later rows and flushes behind it. That is
/// deliberate — a single writer is what makes flush ordering and
/// the portable dirty flag exact — and bounded by
/// [`WRITER_RETRY_DELAYS`]; the prune check itself yields to
/// queued messages between small batches and is time-boxed
/// (wave 92 batch B), so it adds at most one batch of stall.
///
/// Every synchronous body (insert attempt, flush, prune) runs
/// under [`contain_writer_panic`]: a panic drops at most that
/// row/prune instead of killing the thread and flipping the
/// alive guard dead with nobody to respawn it.
///
/// A failing insert is retried with bounded backoff
/// ([`WRITER_RETRY_DELAYS`]); a row that still cannot commit is
/// recorded in [`WriterHealth`] (counter + error log + error on
/// the next flush) instead of being silently discarded.
fn spawn_writer(
    conn: Arc<Mutex<rusqlite::Connection>>,
    mut rx: mpsc::Receiver<Message>,
    dirty: Arc<AtomicBool>,
    retention_days: Arc<AtomicI64>,
    prune_clock: Arc<Mutex<PruneClock>>,
    health: Arc<WriterHealth>,
    first_prune_delay: Duration,
) -> BackendResult<()> {
    std::thread::Builder::new()
        .name("vibe-router-sqlite-writer".into())
        .spawn(move || {
            let _alive = WriterAliveGuard(health.clone());
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    // No runtime, no writer: every queued row is
                    // a drop, and the alive guard marks the
                    // writer dead on the way out so flush/read
                    // paths error instead of serving stale Ok.
                    health.record_drop(format!("failed to create runtime for sqlite writer: {e}"));
                    return;
                }
            };
            rt.block_on(async move {
                let mut inserts_since_prune: u64 = 0;
                let mut next_prune = tokio::time::Instant::now() + first_prune_delay;
                'writer: loop {
                    let wait = next_prune.saturating_duration_since(tokio::time::Instant::now());
                    let msg = match tokio::time::timeout(wait, rx.recv()).await {
                        Ok(Some(msg)) => Some(msg),
                        Ok(None) => break,
                        Err(_elapsed) => None,
                    };
                    if let Some(msg) = msg {
                        inserts_since_prune +=
                            handle_writer_message(msg, &conn, &dirty, &health).await;
                        if inserts_since_prune < PRUNE_EVERY_INSERTS {
                            continue;
                        }
                    }
                    // Hourly tick, or the insert threshold was
                    // reached. Wave 92 batch B: the prune
                    // check yields to queued messages between
                    // small batches and is time-boxed, instead
                    // of folding up to 100k rows while the
                    // FIFO (flushes and usage rows) waits
                    // behind it. A deferred remainder retries
                    // in [`PRUNE_DEFERRED_RETRY`], not at the
                    // hourly cadence, so a backlog still
                    // drains. Record enqueue stays the
                    // bounded queue's blocking send: dropping
                    // a billing row to bound the wait would
                    // break accepted-row accounting, and the
                    // yield keeps the writer progressing.
                    inserts_since_prune = 0;
                    let effective_now =
                        prune_clock.lock().effective_now(now_secs(), Instant::now());
                    let retention = retention_days.load(Ordering::Relaxed);
                    let deadline = Instant::now() + PRUNE_WRITER_TIME_BOX;
                    let mut batches = 0usize;
                    let mut pruned_total = 0u64;
                    let mut deferred = false;
                    loop {
                        if batches >= PRUNE_WRITER_MAX_BATCHES || Instant::now() >= deadline {
                            deferred = true;
                            break;
                        }
                        // Contained like the message bodies: a
                        // panicking prune batch is logged (by
                        // the helper) and retried next check;
                        // it is not a dropped accepted row, so
                        // no record_drop.
                        let batch = contain_writer_panic("usage retention prune", || {
                            prune_expired_usage(
                                &conn,
                                &dirty,
                                retention,
                                effective_now,
                                1,
                                PRUNE_WRITER_BATCH_ROWS,
                                false,
                            )
                        });
                        batches += 1;
                        match batch {
                            Ok(Ok(report)) => {
                                pruned_total += report.pruned_rows;
                                if report.pruned_rows < PRUNE_WRITER_BATCH_ROWS as u64 {
                                    break;
                                }
                            }
                            Ok(Err(e)) => {
                                tracing::warn!("usage retention prune failed: {e}");
                                break;
                            }
                            Err(_) => break,
                        }
                        // Yield: drain queued messages (flush
                        // included, in FIFO order) before the
                        // next batch, bounded so a continuous
                        // producer cannot starve the prune.
                        for _ in 0..PRUNE_YIELD_DRAIN_MAX {
                            match rx.try_recv() {
                                Ok(queued) => {
                                    inserts_since_prune +=
                                        handle_writer_message(queued, &conn, &dirty, &health).await;
                                }
                                Err(mpsc::error::TryRecvError::Empty) => break,
                                Err(mpsc::error::TryRecvError::Disconnected) => {
                                    if pruned_total > 0 {
                                        prune_finish(&conn, &dirty);
                                    }
                                    break 'writer;
                                }
                            }
                        }
                    }
                    if pruned_total > 0 {
                        prune_finish(&conn, &dirty);
                        tracing::info!(
                            pruned_rows = pruned_total,
                            deferred,
                            "folded expired usage rows into the rollup"
                        );
                    }
                    // Inserts drained mid-prune may already
                    // re-reach the threshold: recheck at
                    // once instead of waiting for the next
                    // message or the hourly tick.
                    next_prune = tokio::time::Instant::now()
                        + if inserts_since_prune >= PRUNE_EVERY_INSERTS {
                            Duration::ZERO
                        } else if deferred {
                            PRUNE_DEFERRED_RETRY
                        } else {
                            PRUNE_INTERVAL
                        };
                }
            });
        })
        .map_err(|e| {
            BackendError::Unavailable(format!("failed to spawn sqlite writer thread: {e}"))
        })?;
    Ok(())
}

/// Handle one writer message; returns 1 for a usage row
/// (prune cadence counting), 0 for a flush. Extracted
/// (wave 92 batch B) so the prune check can drain queued
/// messages between batches through exactly the same
/// bodies the main loop runs — a flush handled mid-prune
/// certifies the rows queued before it, which the FIFO
/// drain has already committed, and nothing after it.
async fn handle_writer_message(
    msg: Message,
    conn: &Arc<Mutex<rusqlite::Connection>>,
    dirty: &AtomicBool,
    health: &WriterHealth,
) -> u64 {
    match msg {
        Message::Usage(record) => {
            // Bounded retry: each attempt already waits out
            // the busy timeout inside SQLite; the sleeps
            // between attempts hold no lock. Each attempt is
            // panic-contained: a panicking insert drops this
            // row (recorded below, never retried — a
            // deterministic panic would just repeat) instead
            // of killing the writer thread.
            let mut attempt =
                contain_writer_panic("usage insert", || write_usage(conn, dirty, &record));
            for delay in WRITER_RETRY_DELAYS {
                if !matches!(attempt, Ok(Err(_))) {
                    break;
                }
                tokio::time::sleep(delay).await;
                attempt =
                    contain_writer_panic("usage insert", || write_usage(conn, dirty, &record));
            }
            match attempt {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    health.record_drop(format!(
                        "usage insert failed after {} attempts: {e}",
                        WRITER_RETRY_DELAYS.len() + 1
                    ));
                }
                Err(detail) => {
                    health.record_drop(format!(
                        "usage insert panicked ({detail}); row dropped, writer continues"
                    ));
                }
            }
            1
        }
        Message::Flush(reply) => {
            // Report any drop since the previous flush
            // exactly once, here. Contained like every
            // writer body: on panic the reply sender drops,
            // which the flush caller already surfaces as
            // "writer stopped" for that flush, and the loop
            // keeps draining. Wave 91 batch B: an abandoned
            // flush (caller timed out / disconnected, reply
            // receiver dropped) must not consume the
            // one-shot dropped-row error — nobody would ever
            // see it, and the next live flush would certify
            // completeness over a lost row. Leave it pending
            // for the first live flush.
            if !reply.is_closed() {
                let _ = contain_writer_panic("writer flush", || {
                    let result = match health.take_pending_error() {
                        Some(reason) => Err(BackendError::Unavailable(reason)),
                        None => Ok(()),
                    };
                    if let Err(Err(BackendError::Unavailable(reason))) = reply.send(result) {
                        // Receiver dropped between the
                        // is_closed check and the send: restore
                        // the error unless a newer drop has
                        // already replaced it.
                        let mut pending = health.pending_error.lock();
                        if pending.is_none() {
                            *pending = Some(reason);
                        }
                    }
                });
            }
            0
        }
    }
}

// ---------------------------------------------------------------- sync traits

impl UsageStore for SqliteStore {
    fn append(&self, record: UsageRecord) {
        // Non-blocking: a full queue drops the row rather than stalling a
        // response. The request path uses `record_usage` (priced, async); this
        // exists for callers that already priced a row. The drop
        // is never silent: it is counted, logged at error level,
        // and surfaced by the next flush (see `WriterHealth`).
        self.mark_dirty();
        if let Err(e) = self.tx.try_send(Message::Usage(Box::new(record))) {
            let reason = match e {
                mpsc::error::TrySendError::Full(_) => {
                    "usage queue full on sync append; dropping row".to_string()
                }
                mpsc::error::TrySendError::Closed(_) => {
                    "usage writer stopped on sync append; dropping row".to_string()
                }
            };
            self.writer_health.record_drop(reason);
        }
    }

    fn recent(&self, limit: u32) -> StorageResult<Vec<StoredUsage>> {
        self.recent_by(limit, Instant::now() + self.crud_storage_timeout)
    }

    fn recent_by(&self, limit: u32, deadline: Instant) -> StorageResult<Vec<StoredUsage>> {
        // A dead writer means queued rows may be missing from
        // what this reads: error, never stale success. (Drops
        // are reported by `flush`, which callers run first.)
        self.check_writer_alive().map_err(StorageError::from)?;
        let conn = self.lock_conn_crud_by(deadline, "usage recent scan")?;
        // External-lock busy wait spends only the
        // budget remaining to the caller deadline
        // (wave 152 batch B; see the regression test).
        let _busy_guard = busy_timeout_until(&conn, deadline).map_err(StorageError::from)?;
        let mut stmt = conn
            .prepare_cached(
                "SELECT id, ts, requested_model, served_model, provider, combo,
                        status, streamed, prompt_tokens, completion_tokens,
                        usage_estimated, latency_ms, failovers, cost_micros, role, cached,
                        error_code, unpriced, cache_read_input_tokens,
                        cache_creation_input_tokens, route_explanation, operation,
                        images_returned, speech_input_chars,
                        transcription_millis, search_units_micro, request_id, ttft_ms, trace_id, tags
                 FROM usage ORDER BY id DESC LIMIT ?1",
            )
            .map_err(sqlite_err)?;
        let rows = stmt.query_map([limit], row_to_stored).map_err(sqlite_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(sqlite_err)
    }

    fn recent_by_request_id(
        &self,
        request_id: &str,
        limit: u32,
    ) -> StorageResult<Vec<StoredUsage>> {
        self.recent_by_request_id_by(
            request_id,
            limit,
            Instant::now() + self.crud_storage_timeout,
        )
    }

    fn recent_by_request_id_by(
        &self,
        request_id: &str,
        limit: u32,
        deadline: Instant,
    ) -> StorageResult<Vec<StoredUsage>> {
        self.check_writer_alive().map_err(StorageError::from)?;
        let conn = self.lock_conn_crud_by(deadline, "usage recent scan")?;
        // External-lock busy wait spends only the
        // budget remaining to the caller deadline
        // (wave 152 batch B; see the regression test).
        let _busy_guard = busy_timeout_until(&conn, deadline).map_err(StorageError::from)?;
        let mut stmt = conn
            .prepare_cached(
                "SELECT id, ts, requested_model, served_model, provider, combo,
                        status, streamed, prompt_tokens, completion_tokens,
                        usage_estimated, latency_ms, failovers, cost_micros, role, cached,
                        error_code, unpriced, cache_read_input_tokens,
                        cache_creation_input_tokens, route_explanation, operation,
                        images_returned, speech_input_chars,
                        transcription_millis, search_units_micro, request_id, ttft_ms, trace_id, tags
                 FROM usage WHERE request_id = ?1
                 ORDER BY id DESC LIMIT ?2",
            )
            .map_err(sqlite_err)?;
        let rows = stmt
            .query_map(rusqlite::params![request_id, limit], row_to_stored)
            .map_err(sqlite_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(sqlite_err)
    }

    fn recent_by_trace_id(&self, trace_id: &str, limit: u32) -> StorageResult<Vec<StoredUsage>> {
        self.recent_by_trace_id_by(trace_id, limit, Instant::now() + self.crud_storage_timeout)
    }

    fn recent_by_trace_id_by(
        &self,
        trace_id: &str,
        limit: u32,
        deadline: Instant,
    ) -> StorageResult<Vec<StoredUsage>> {
        self.check_writer_alive().map_err(StorageError::from)?;
        let conn = self.lock_conn_crud_by(deadline, "usage recent scan")?;
        // External-lock busy wait spends only the
        // budget remaining to the caller deadline
        // (wave 152 batch B; see the regression test).
        let _busy_guard = busy_timeout_until(&conn, deadline).map_err(StorageError::from)?;
        let mut stmt = conn
            .prepare_cached(
                "SELECT id, ts, requested_model, served_model, provider, combo,
                        status, streamed, prompt_tokens, completion_tokens,
                        usage_estimated, latency_ms, failovers, cost_micros, role, cached,
                        error_code, unpriced, cache_read_input_tokens,
                        cache_creation_input_tokens, route_explanation, operation,
                        images_returned, speech_input_chars,
                        transcription_millis, search_units_micro, request_id, ttft_ms, trace_id, tags
                 FROM usage WHERE trace_id = ?1
                 ORDER BY id DESC LIMIT ?2",
            )
            .map_err(sqlite_err)?;
        let rows = stmt
            .query_map(rusqlite::params![trace_id, limit], row_to_stored)
            .map_err(sqlite_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(sqlite_err)
    }

    fn recent_by_tags(&self, tags: &[String], limit: u32) -> StorageResult<Vec<StoredUsage>> {
        self.recent_by_tags_by(tags, limit, Instant::now() + self.crud_storage_timeout)
    }

    fn recent_by_tags_by(
        &self,
        tags: &[String],
        limit: u32,
        deadline: Instant,
    ) -> StorageResult<Vec<StoredUsage>> {
        self.check_writer_alive().map_err(StorageError::from)?;
        if tags.is_empty() {
            return Ok(Vec::new());
        }
        // AND semantics via the side table: a row matches
        // only when it carries every stated tag. The
        // caller validated each tag's format; a tag no row
        // carries matches nothing, never an error.
        let placeholders = vec!["?"; tags.len()].join(", ");
        let sql = format!(
            "SELECT id, ts, requested_model, served_model, provider, combo,
                    status, streamed, prompt_tokens, completion_tokens,
                    usage_estimated, latency_ms, failovers, cost_micros, role, cached,
                    error_code, unpriced, cache_read_input_tokens,
                    cache_creation_input_tokens, route_explanation, operation,
                    images_returned, speech_input_chars,
                    transcription_millis, search_units_micro, request_id, ttft_ms, trace_id, tags
             FROM usage
             WHERE id IN (SELECT usage_id FROM usage_tag
                          WHERE tag IN ({placeholders})
                          GROUP BY usage_id
                          HAVING COUNT(DISTINCT tag) = ?)
             ORDER BY id DESC LIMIT ?"
        );
        let conn = self.lock_conn_crud_by(deadline, "usage recent scan")?;
        // External-lock busy wait spends only the
        // budget remaining to the caller deadline
        // (wave 152 batch B; see the regression test).
        let _busy_guard = busy_timeout_until(&conn, deadline).map_err(StorageError::from)?;
        let mut stmt = conn.prepare(&sql).map_err(sqlite_err)?;
        let mut params: Vec<rusqlite::types::Value> = tags
            .iter()
            .map(|tag| rusqlite::types::Value::Text(tag.clone()))
            .collect();
        params.push(rusqlite::types::Value::Integer(tags.len() as i64));
        params.push(rusqlite::types::Value::Integer(i64::from(limit)));
        let rows = stmt
            .query_map(rusqlite::params_from_iter(params), row_to_stored)
            .map_err(sqlite_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(sqlite_err)
    }

    fn export_range(
        &self,
        from_ms: Option<i64>,
        to_ms: Option<i64>,
        limit: u32,
    ) -> StorageResult<Vec<StoredUsage>> {
        self.export_range_by(
            from_ms,
            to_ms,
            limit,
            Instant::now() + self.crud_storage_timeout,
        )
    }

    fn export_range_by(
        &self,
        from_ms: Option<i64>,
        to_ms: Option<i64>,
        limit: u32,
        deadline: Instant,
    ) -> StorageResult<Vec<StoredUsage>> {
        self.check_writer_alive().map_err(StorageError::from)?;
        // Stored `ts` is epoch seconds and `ts_ms` reads
        // back as `ts * 1000`, so the inclusive ms range
        // maps to whole seconds: from rounds up, to rounds
        // down (a row is in range iff its stated ts_ms is).
        let from_secs = from_ms.map(|ms| ms.div_euclid(1000) + i64::from(ms.rem_euclid(1000) > 0));
        let to_secs = to_ms.map(|ms| ms.div_euclid(1000));
        let conn = self.lock_conn_crud_by(deadline, "usage export scan")?;
        // External-lock busy wait spends only the
        // budget remaining to the caller deadline
        // (wave 152 batch B; see the regression test).
        let _busy_guard = busy_timeout_until(&conn, deadline).map_err(StorageError::from)?;
        let mut stmt = conn
            .prepare_cached(
                "SELECT id, ts, requested_model, served_model, provider, combo,
                        status, streamed, prompt_tokens, completion_tokens,
                        usage_estimated, latency_ms, failovers, cost_micros, role, cached,
                        error_code, unpriced, cache_read_input_tokens,
                        cache_creation_input_tokens, route_explanation, operation,
                        images_returned, speech_input_chars,
                        transcription_millis, search_units_micro, request_id, ttft_ms, trace_id, tags
                 FROM usage
                 WHERE (?1 IS NULL OR ts >= ?1) AND (?2 IS NULL OR ts <= ?2)
                 ORDER BY id ASC LIMIT ?3",
            )
            .map_err(sqlite_err)?;
        let rows = stmt
            .query_map(rusqlite::params![from_secs, to_secs, limit], row_to_stored)
            .map_err(sqlite_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(sqlite_err)
    }

    fn export_folded_in_range(
        &self,
        from_ms: Option<i64>,
        to_ms: Option<i64>,
    ) -> StorageResult<bool> {
        self.export_folded_in_range_by(from_ms, to_ms, Instant::now() + self.crud_storage_timeout)
    }

    fn export_folded_in_range_by(
        &self,
        from_ms: Option<i64>,
        to_ms: Option<i64>,
        deadline: Instant,
    ) -> StorageResult<bool> {
        self.check_writer_alive().map_err(StorageError::from)?;
        // Rollup `day` is the UTC day start in epoch
        // seconds; a folded day overlaps the inclusive ms
        // range when its [day, day+86400) interval touches
        // it. Day-granular on purpose (see the trait doc).
        let conn = self.lock_conn_crud_by(deadline, "usage export scan")?;
        // External-lock busy wait spends only the
        // budget remaining to the caller deadline
        // (wave 152 batch B; see the regression test).
        let _busy_guard = busy_timeout_until(&conn, deadline).map_err(StorageError::from)?;
        let folded: bool = conn
            .query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM usage_rollup
                     WHERE requests > 0
                       AND (?1 IS NULL OR (day + 86400) * 1000 - 1 >= ?1)
                       AND (?2 IS NULL OR day * 1000 <= ?2)
                 )",
                rusqlite::params![from_ms, to_ms],
                |row| row.get(0),
            )
            .map_err(sqlite_err)?;
        Ok(folded)
    }

    fn totals(&self) -> StorageResult<Totals> {
        self.totals_by(Instant::now() + self.crud_storage_timeout)
    }

    fn totals_by(&self, deadline: Instant) -> StorageResult<Totals> {
        self.check_writer_alive().map_err(StorageError::from)?;
        let conn = self.lock_conn_crud_by(deadline, "usage totals scan")?;
        // External-lock busy wait spends only the
        // budget remaining to the caller deadline
        // (wave 152 batch B; see the regression test).
        let _busy_guard = busy_timeout_until(&conn, deadline).map_err(StorageError::from)?;
        totals_conn(&conn, Some(deadline)).map_err(StorageError::from)
    }

    fn daily_usage(
        &self,
        from_day_start_ts: i64,
        to_day_start_ts_exclusive: i64,
    ) -> StorageResult<Vec<DailyUsage>> {
        self.daily_usage_by(
            from_day_start_ts,
            to_day_start_ts_exclusive,
            Instant::now() + self.crud_storage_timeout,
        )
    }

    fn daily_usage_by(
        &self,
        from_day_start_ts: i64,
        to_day_start_ts_exclusive: i64,
        deadline: Instant,
    ) -> StorageResult<Vec<DailyUsage>> {
        self.check_writer_alive().map_err(StorageError::from)?;
        let conn = self.lock_conn_crud_by(deadline, "usage daily scan")?;
        // External-lock busy wait spends only the
        // budget remaining to the caller deadline
        // (wave 152 batch B; see the regression test).
        let _busy_guard = busy_timeout_until(&conn, deadline).map_err(StorageError::from)?;
        daily_usage_conn(&conn, from_day_start_ts, to_day_start_ts_exclusive)
            .map_err(StorageError::from)
    }
}

impl ComboStore for SqliteStore {
    fn list_combos(&self) -> StorageResult<Vec<RuntimeCombo>> {
        self.list_combos_by(Instant::now() + self.crud_storage_timeout)
    }

    fn list_combos_by(&self, deadline: Instant) -> StorageResult<Vec<RuntimeCombo>> {
        let caller_deadline = Self::crud_caller_deadline(deadline);
        let conn = self.lock_conn_crud_by(deadline, "combos load")?;
        // Execution grace past the lock deadline is half
        // the budget remaining at entry (wave 110 caller
        // shape, wave 155 shared deadline); cap the
        // external-lock busy wait at it (wave 151).
        let _busy_guard = busy_timeout_until(&conn, caller_deadline).map_err(StorageError::from)?;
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
        self.upsert_combo_by(combo, Instant::now() + self.crud_storage_timeout)
    }

    fn upsert_combo_by(&self, combo: &RuntimeCombo, deadline: Instant) -> StorageResult<()> {
        let mut full: Combo = combo.clone().into();
        let now = now_secs();
        let caller_deadline = Self::crud_caller_deadline(deadline);
        let conn = self.lock_conn_crud_by(deadline, "combo save")?;
        // Execution grace past the lock deadline is half
        // the budget remaining at entry (wave 110 caller
        // shape, wave 155 shared deadline); cap the
        // external-lock busy wait at it (wave 151).
        let _busy_guard = busy_timeout_until(&conn, caller_deadline).map_err(StorageError::from)?;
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
        // The preserve-read above swallows a busy error
        // as "absent"; re-cap before the write so it
        // cannot stack a second busy wait past the
        // caller deadline (wave 152 batch B).
        recap_busy_timeout(&conn, Some(caller_deadline)).map_err(StorageError::from)?;
        conn.execute(
            "INSERT INTO combos (name, payload) VALUES (?1, ?2)
             ON CONFLICT(name) DO UPDATE SET payload = ?2",
            rusqlite::params![full.name, payload],
        )
        .map_err(sqlite_err)?;
        drop(_busy_guard);
        drop(conn);
        self.mark_dirty();
        Ok(())
    }

    fn delete_combo(&self, name: &str) -> StorageResult<bool> {
        self.delete_combo_by(name, Instant::now() + self.crud_storage_timeout)
    }

    fn delete_combo_by(&self, name: &str, deadline: Instant) -> StorageResult<bool> {
        let caller_deadline = Self::crud_caller_deadline(deadline);
        let conn = self.lock_conn_crud_by(deadline, "combo delete")?;
        // Execution grace past the lock deadline is half
        // the budget remaining at entry (wave 110 caller
        // shape, wave 155 shared deadline); cap the
        // external-lock busy wait at it (wave 151).
        let _busy_guard = busy_timeout_until(&conn, caller_deadline).map_err(StorageError::from)?;
        let changed = conn
            .execute("DELETE FROM combos WHERE name = ?1", [name])
            .map_err(sqlite_err)?;
        drop(_busy_guard);
        drop(conn);
        self.mark_dirty();
        Ok(changed > 0)
    }
}

impl ProviderStore for SqliteStore {
    fn list_providers(&self) -> StorageResult<Vec<RuntimeProvider>> {
        self.list_providers_by(Instant::now() + self.crud_storage_timeout)
    }

    fn list_providers_by(&self, deadline: Instant) -> StorageResult<Vec<RuntimeProvider>> {
        let caller_deadline = Self::crud_caller_deadline(deadline);
        let conn = self.lock_conn_crud_by(deadline, "providers load")?;
        // Execution grace past the lock deadline is half
        // the budget remaining at entry (wave 110 caller
        // shape, wave 155 shared deadline); cap the
        // external-lock busy wait at it (wave 151).
        let _busy_guard = busy_timeout_until(&conn, caller_deadline).map_err(StorageError::from)?;
        list_providers_conn(&conn).map_err(StorageError::from)
    }

    fn upsert_provider(&self, provider: &RuntimeProvider) -> StorageResult<()> {
        self.upsert_provider_by(provider, Instant::now() + self.crud_storage_timeout)
    }

    fn upsert_provider_by(
        &self,
        provider: &RuntimeProvider,
        deadline: Instant,
    ) -> StorageResult<()> {
        let mut full: Provider = provider.clone().into();
        let caller_deadline = Self::crud_caller_deadline(deadline);
        let conn = self.lock_conn_crud_by(deadline, "provider save")?;
        // Execution grace past the lock deadline is half
        // the budget remaining at entry (wave 110 caller
        // shape, wave 155 shared deadline); cap the
        // external-lock busy wait at it (wave 151).
        let _busy_guard = busy_timeout_until(&conn, caller_deadline).map_err(StorageError::from)?;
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
        recap_busy_timeout(&conn, Some(caller_deadline)).map_err(StorageError::from)?;
        conn.execute(
            "INSERT INTO providers (id, payload) VALUES (?1, ?2)
             ON CONFLICT(id) DO UPDATE SET payload = ?2",
            rusqlite::params![full.id, payload],
        )
        .map_err(sqlite_err)?;
        drop(_busy_guard);
        drop(conn);
        self.mark_dirty();
        Ok(())
    }

    fn delete_provider(&self, id: &str) -> StorageResult<bool> {
        self.delete_provider_by(id, Instant::now() + self.crud_storage_timeout)
    }

    fn delete_provider_by(&self, id: &str, deadline: Instant) -> StorageResult<bool> {
        let caller_deadline = Self::crud_caller_deadline(deadline);
        let conn = self.lock_conn_crud_by(deadline, "provider delete")?;
        // Execution grace past the lock deadline is half
        // the budget remaining at entry (wave 110 caller
        // shape, wave 155 shared deadline); cap the
        // external-lock busy wait at it (wave 151).
        let _busy_guard = busy_timeout_until(&conn, caller_deadline).map_err(StorageError::from)?;
        let changed = conn
            .execute("DELETE FROM providers WHERE id = ?1", [id])
            .map_err(sqlite_err)?;
        drop(_busy_guard);
        drop(conn);
        self.mark_dirty();
        Ok(changed > 0)
    }
}

// ---------------------------------------------------------------- async trait

#[async_trait]
impl StorageBackend for SqliteStore {
    /// Readiness ping (wave 87 batch C): the writer must
    /// be alive (a dead writer means accepted usage rows
    /// may not commit); on a disk store the database path
    /// must still exist and still be the file that was
    /// opened (same dev/ino on Unix — a deleted/replaced
    /// file kept pinging green on the old inode); and a
    /// connection must answer a `sqlite_master` read (not
    /// bare `SELECT 1`, which answers even with the schema
    /// dropped). Disk stores answer through a dedicated
    /// read-only connection, so a dashboard scan holding
    /// the main mutex no longer flips readiness red
    /// (false-red). Where the main connection is the only
    /// path (memory/portable, or the ping connection
    /// failed to open), the lock attempt retries for a
    /// bounded 500 ms. The body runs on the blocking
    /// pool (wave 95 batch B), so neither the retry nor
    /// the stat/query IO ever blocks a tokio worker (the
    /// wave 63 worker-exhaustion concern), and the route's
    /// 2 s timeout still bounds the probe.
    async fn ping(&self) -> BackendResult<()> {
        self.ping_by(Instant::now() + SCAN_STORAGE_TIMEOUT).await
    }

    async fn ping_by(&self, deadline: Instant) -> BackendResult<()> {
        // The whole body is synchronous IO (path stat +
        // `sqlite_master` query + bounded lock retry), so
        // it runs on the blocking pool (wave 95 batch B):
        // inline, a query waiting out its busy timeout or
        // a stat on a slow filesystem parked the async
        // worker running the readiness claimer. Only the
        // claimer pings (the readiness cache
        // single-flights it), so at most one blocking
        // thread queues here in service.
        let writer_health = self.writer_health.clone();
        let ping_path = self.ping_path.clone();
        #[cfg(unix)]
        let ping_identity = self.ping_identity;
        let ping_conn = self.ping_conn.clone();
        let conn = self.conn.clone();
        run_blocking_backend("readiness ping", move || {
            // Deadline at enqueue (wave 112 batch B): a
            // ping queued behind a saturated pool past
            // its flight deadline is obsolete — its
            // verdict would be discarded by the watcher
            // — so it skips the stat/query instead of
            // holding a blocking thread beside fresh
            // scans.
            if Instant::now() >= deadline {
                return Err(BackendError::Unavailable(
                    "readiness ping timed out waiting for the storage lock; \
                     nothing queued"
                        .into(),
                ));
            }
            if !writer_health.alive.load(Ordering::Relaxed) {
                return Err(BackendError::Unavailable(
                    "usage writer stopped; queued usage rows may not be committed".into(),
                ));
            }
            if let Some(path) = &ping_path {
                let metadata = std::fs::metadata(path).map_err(|e| {
                    BackendError::Unavailable(format!(
                        "database file {} is missing or unreadable: {e}",
                        path.display()
                    ))
                })?;
                if !metadata.is_file() {
                    return Err(BackendError::Unavailable(format!(
                        "database path {} is no longer a regular file",
                        path.display()
                    )));
                }
                #[cfg(unix)]
                {
                    match ping_identity {
                        Some((dev, ino)) if metadata.dev() == dev && metadata.ino() == ino => {}
                        Some(_) => {
                            return Err(BackendError::Unavailable(format!(
                                "database file {} was replaced since it was opened",
                                path.display()
                            )));
                        }
                        None => {
                            return Err(BackendError::Unavailable(format!(
                                "database file {} identity could not be captured at open",
                                path.display()
                            )));
                        }
                    }
                }
            }
            let query = |conn: &rusqlite::Connection| -> BackendResult<()> {
                let tables: i64 = conn
                    .query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get(0))
                    .map_err(|e| BackendError::Query(e.to_string()))?;
                if tables == 0 {
                    return Err(BackendError::Unavailable(
                        "database schema is missing (sqlite_master is empty)".into(),
                    ));
                }
                Ok(())
            };
            // One lock attempt per call; `None` = busy,
            // retry for a bounded 500 ms on this blocking
            // thread (the route's 2 s timeout still bounds
            // the probe).
            let mut attempt: Box<dyn FnMut() -> Option<BackendResult<()>> + Send> =
                if let Some(ping_conn) = &ping_conn {
                    let ping_conn = ping_conn.clone();
                    Box::new(move || {
                        let conn = ping_conn.try_lock()?;
                        Some(query(&conn))
                    })
                } else {
                    Box::new(move || {
                        let conn = conn.try_lock()?;
                        Some(query(&conn))
                    })
                };
            let deadline = (Instant::now() + Duration::from_millis(500)).min(deadline);
            loop {
                if let Some(verdict) = attempt() {
                    return verdict;
                }
                if Instant::now() >= deadline {
                    return Err(BackendError::Unavailable("storage connection busy".into()));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        })
        .await
    }

    // CRUD reads/writes run on the blocking pool (wave
    // 93 batch B): each takes the connection mutex, and
    // a long evidence/dashboard scan holding it parked
    // the async worker that happened to run an admin
    // CRUD call behind the whole scan. Owned inputs
    // cross to the blocking task; semantics (including
    // mark-dirty and NotFound) are unchanged. Admin
    // mutations serialize above this layer, so the hop
    // cannot reorder a validate+persist+publish chain.
    // Wave 109 batch B: the lock wait itself is bounded
    // ([`CRUD_STORAGE_TIMEOUT`], inside the task) — a
    // wedged holder errors with nothing queued instead
    // of holding the admin-mutation lock forever and
    // landing a disconnected caller's write unpublished.
    // Wave 110 batch B: the caller is bounded too
    // ([`SqliteStore::crud_caller_timeout`]) — wave 109
    // left it awaiting a pool-queued task unbounded
    // behind a saturated blocking pool. The lock
    // deadline inside the task still prevents a late
    // write; the grace past it lets a write already
    // landing report its verdict for publish.
    async fn get_providers(&self) -> BackendResult<Vec<Provider>> {
        let conn = self.conn.clone();
        let lock_deadline = Instant::now() + self.crud_storage_timeout;
        let caller_deadline = lock_deadline + self.crud_storage_timeout / 2;
        run_blocking_backend_bounded("providers load", self.crud_caller_timeout(), move || {
            let conn = lock_conn_bounded(&conn, lock_deadline, "providers load")?;
            let _busy_guard = busy_timeout_until(&conn, caller_deadline)?;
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
        })
        .await
    }

    async fn save_provider(&self, provider: &Provider) -> BackendResult<()> {
        let payload = serde_json::to_string(provider)
            .map_err(|e| BackendError::Invalid(format!("encode provider: {e}")))?;
        let id = provider.id.clone();
        let conn = self.conn.clone();
        let dirty = self.dirty.clone();
        let lock_deadline = Instant::now() + self.crud_storage_timeout;
        let caller_deadline = lock_deadline + self.crud_storage_timeout / 2;
        run_blocking_backend_bounded("provider save", self.crud_caller_timeout(), move || {
            let conn = lock_conn_bounded(&conn, lock_deadline, "provider save")?;
            let _busy_guard = busy_timeout_until(&conn, caller_deadline)?;
            conn.execute(
                "INSERT INTO providers (id, payload) VALUES (?1, ?2)
                 ON CONFLICT(id) DO UPDATE SET payload = ?2",
                rusqlite::params![id, payload],
            )
            .map_err(|e| BackendError::Query(e.to_string()))?;
            drop(_busy_guard);
            drop(conn);
            dirty.store(true, Ordering::Relaxed);
            Ok(())
        })
        .await
    }

    async fn delete_provider(&self, id: &str) -> BackendResult<()> {
        let id = id.to_string();
        let conn = self.conn.clone();
        let dirty = self.dirty.clone();
        let lock_deadline = Instant::now() + self.crud_storage_timeout;
        let caller_deadline = lock_deadline + self.crud_storage_timeout / 2;
        run_blocking_backend_bounded("provider delete", self.crud_caller_timeout(), move || {
            let conn = lock_conn_bounded(&conn, lock_deadline, "provider delete")?;
            let _busy_guard = busy_timeout_until(&conn, caller_deadline)?;
            let changed = conn
                .execute("DELETE FROM providers WHERE id = ?1", [&id])
                .map_err(|e| BackendError::Query(e.to_string()))?;
            drop(_busy_guard);
            drop(conn);
            dirty.store(true, Ordering::Relaxed);
            if changed == 0 {
                return Err(BackendError::NotFound {
                    entity: "provider",
                    id,
                });
            }
            Ok(())
        })
        .await
    }

    async fn get_combos(&self) -> BackendResult<Vec<Combo>> {
        let conn = self.conn.clone();
        let lock_deadline = Instant::now() + self.crud_storage_timeout;
        let caller_deadline = lock_deadline + self.crud_storage_timeout / 2;
        run_blocking_backend_bounded("combos load", self.crud_caller_timeout(), move || {
            let conn = lock_conn_bounded(&conn, lock_deadline, "combos load")?;
            let _busy_guard = busy_timeout_until(&conn, caller_deadline)?;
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
        })
        .await
    }

    async fn save_combo(&self, combo: &Combo) -> BackendResult<()> {
        let mut combo = combo.clone();
        let conn = self.conn.clone();
        let dirty = self.dirty.clone();
        let lock_deadline = Instant::now() + self.crud_storage_timeout;
        let caller_deadline = lock_deadline + self.crud_storage_timeout / 2;
        run_blocking_backend_bounded("combo save", self.crud_caller_timeout(), move || {
            let now = now_secs();
            let conn = lock_conn_bounded(&conn, lock_deadline, "combo save")?;
            let _busy_guard = busy_timeout_until(&conn, caller_deadline)?;
            if combo.created_at.is_none() {
                combo.created_at = existing_combo(&conn, &combo.name)
                    .and_then(|c| c.created_at)
                    .or(Some(now));
            }
            combo.updated_at = Some(now);
            let payload = serde_json::to_string(&combo)
                .map_err(|e| BackendError::Invalid(format!("encode combo: {e}")))?;
            recap_busy_timeout(&conn, Some(caller_deadline))?;
            conn.execute(
                "INSERT INTO combos (name, payload) VALUES (?1, ?2)
                 ON CONFLICT(name) DO UPDATE SET payload = ?2",
                rusqlite::params![combo.name, payload],
            )
            .map_err(|e| BackendError::Query(e.to_string()))?;
            drop(_busy_guard);
            drop(conn);
            dirty.store(true, Ordering::Relaxed);
            Ok(())
        })
        .await
    }

    async fn delete_combo(&self, id: &str) -> BackendResult<()> {
        let id = id.to_string();
        let conn = self.conn.clone();
        let dirty = self.dirty.clone();
        let lock_deadline = Instant::now() + self.crud_storage_timeout;
        let caller_deadline = lock_deadline + self.crud_storage_timeout / 2;
        run_blocking_backend_bounded("combo delete", self.crud_caller_timeout(), move || {
            let conn = lock_conn_bounded(&conn, lock_deadline, "combo delete")?;
            let _busy_guard = busy_timeout_until(&conn, caller_deadline)?;
            let changed = conn
                .execute("DELETE FROM combos WHERE name = ?1", [&id])
                .map_err(|e| BackendError::Query(e.to_string()))?;
            drop(_busy_guard);
            drop(conn);
            dirty.store(true, Ordering::Relaxed);
            if changed == 0 {
                return Err(BackendError::NotFound {
                    entity: "combo",
                    id,
                });
            }
            Ok(())
        })
        .await
    }

    async fn get_aliases(&self) -> BackendResult<HashMap<String, String>> {
        let conn = self.conn.clone();
        let lock_deadline = Instant::now() + self.crud_storage_timeout;
        let caller_deadline = lock_deadline + self.crud_storage_timeout / 2;
        run_blocking_backend_bounded("aliases load", self.crud_caller_timeout(), move || {
            let conn = lock_conn_bounded(&conn, lock_deadline, "aliases load")?;
            let _busy_guard = busy_timeout_until(&conn, caller_deadline)?;
            aliases_conn(&conn)
        })
        .await
    }

    async fn save_alias(&self, alias: &str, target: &str) -> BackendResult<()> {
        let alias = alias.to_string();
        let target = target.to_string();
        let conn = self.conn.clone();
        let dirty = self.dirty.clone();
        let lock_deadline = Instant::now() + self.crud_storage_timeout;
        let caller_deadline = lock_deadline + self.crud_storage_timeout / 2;
        run_blocking_backend_bounded("alias save", self.crud_caller_timeout(), move || {
            let conn = lock_conn_bounded(&conn, lock_deadline, "alias save")?;
            let _busy_guard = busy_timeout_until(&conn, caller_deadline)?;
            conn.execute(
                "INSERT INTO aliases (alias, target) VALUES (?1, ?2)
                 ON CONFLICT(alias) DO UPDATE SET target = ?2",
                rusqlite::params![alias, target],
            )
            .map_err(|e| BackendError::Query(e.to_string()))?;
            drop(_busy_guard);
            drop(conn);
            dirty.store(true, Ordering::Relaxed);
            Ok(())
        })
        .await
    }

    async fn delete_alias(&self, alias: &str) -> BackendResult<bool> {
        let alias = alias.to_string();
        let conn = self.conn.clone();
        let dirty = self.dirty.clone();
        let lock_deadline = Instant::now() + self.crud_storage_timeout;
        let caller_deadline = lock_deadline + self.crud_storage_timeout / 2;
        run_blocking_backend_bounded("alias delete", self.crud_caller_timeout(), move || {
            let conn = lock_conn_bounded(&conn, lock_deadline, "alias delete")?;
            let _busy_guard = busy_timeout_until(&conn, caller_deadline)?;
            let changed = conn
                .execute("DELETE FROM aliases WHERE alias = ?1", [&alias])
                .map_err(|e| BackendError::Query(e.to_string()))?;
            drop(_busy_guard);
            drop(conn);
            dirty.store(true, Ordering::Relaxed);
            Ok(changed > 0)
        })
        .await
    }

    async fn get_proxies(&self) -> BackendResult<Vec<ProxyRecord>> {
        self.get_proxies_by(Instant::now() + self.crud_storage_timeout)
            .await
    }

    async fn get_proxies_by(&self, deadline: Instant) -> BackendResult<Vec<ProxyRecord>> {
        let conn = self.conn.clone();
        // One deadline for the mutation's read and
        // write (wave 154 batch B): the lock wait ends
        // at it, the external busy wait and the caller
        // bound get the same half-remaining execution
        // grace the plain form's fresh bound gave.
        let remaining = deadline.saturating_duration_since(Instant::now());
        let caller_deadline = deadline + remaining / 2;
        run_blocking_backend_bounded("proxies load", remaining + remaining / 2, move || {
            let conn = lock_conn_bounded(&conn, deadline, "proxies load")?;
            let _busy_guard = busy_timeout_until(&conn, caller_deadline)?;
            proxies_conn(&conn)
        })
        .await
    }

    async fn save_proxy(&self, proxy: &ProxyRecord) -> BackendResult<()> {
        self.save_proxy_by(proxy, Instant::now() + self.crud_storage_timeout)
            .await
    }

    async fn save_proxy_by(&self, proxy: &ProxyRecord, deadline: Instant) -> BackendResult<()> {
        let payload = serde_json::to_string(proxy)
            .map_err(|e| BackendError::Invalid(format!("encode proxy: {e}")))?;
        let id = proxy.id.clone();
        let conn = self.conn.clone();
        let dirty = self.dirty.clone();
        // Shared mutation deadline, as `get_proxies_by`.
        let remaining = deadline.saturating_duration_since(Instant::now());
        let caller_deadline = deadline + remaining / 2;
        run_blocking_backend_bounded("proxy save", remaining + remaining / 2, move || {
            let conn = lock_conn_bounded(&conn, deadline, "proxy save")?;
            let _busy_guard = busy_timeout_until(&conn, caller_deadline)?;
            conn.execute(
                "INSERT INTO proxies (id, payload) VALUES (?1, ?2)
                 ON CONFLICT(id) DO UPDATE SET payload = ?2",
                rusqlite::params![id, payload],
            )
            .map_err(|e| BackendError::Query(e.to_string()))?;
            drop(_busy_guard);
            drop(conn);
            dirty.store(true, Ordering::Relaxed);
            Ok(())
        })
        .await
    }

    async fn delete_proxy(&self, id: &str) -> BackendResult<bool> {
        let id = id.to_string();
        let conn = self.conn.clone();
        let dirty = self.dirty.clone();
        let lock_deadline = Instant::now() + self.crud_storage_timeout;
        let caller_deadline = lock_deadline + self.crud_storage_timeout / 2;
        run_blocking_backend_bounded("proxy delete", self.crud_caller_timeout(), move || {
            let conn = lock_conn_bounded(&conn, lock_deadline, "proxy delete")?;
            let _busy_guard = busy_timeout_until(&conn, caller_deadline)?;
            let changed = conn
                .execute("DELETE FROM proxies WHERE id = ?1", [&id])
                .map_err(|e| BackendError::Query(e.to_string()))?;
            drop(_busy_guard);
            drop(conn);
            dirty.store(true, Ordering::Relaxed);
            Ok(changed > 0)
        })
        .await
    }

    async fn record_usage(&self, stat: &UsageRecord) -> BackendResult<Option<u64>> {
        self.record_usage_bounded(stat, RECORD_ENQUEUE_TIMEOUT)
            .await
    }

    async fn get_usage_metrics(&self) -> BackendResult<UsageMetricsSummary> {
        self.get_usage_metrics_by(Instant::now() + SCAN_STORAGE_TIMEOUT)
            .await
    }

    async fn get_usage_metrics_by(&self, deadline: Instant) -> BackendResult<UsageMetricsSummary> {
        self.flush_by(deadline).await?;
        self.usage_metrics(deadline).await
    }

    async fn get_model_usage_aggregates(
        &self,
        window: Duration,
    ) -> BackendResult<HashMap<String, ModelUsageAggregate>> {
        self.get_model_usage_aggregates_by(window, Instant::now() + SCAN_STORAGE_TIMEOUT)
            .await
    }

    async fn get_model_usage_aggregates_by(
        &self,
        window: Duration,
        deadline: Instant,
    ) -> BackendResult<HashMap<String, ModelUsageAggregate>> {
        // Flush first so a just-served request is already measured when a
        // client immediately re-reads the model list.
        self.flush_by(deadline).await?;
        self.model_usage_aggregates(window, deadline).await
    }

    async fn get_proven_model_keys(&self) -> BackendResult<HashSet<String>> {
        self.get_proven_model_keys_by(Instant::now() + SCAN_STORAGE_TIMEOUT)
            .await
    }

    async fn get_proven_model_keys_by(&self, deadline: Instant) -> BackendResult<HashSet<String>> {
        // Flush first, like the aggregates: a just-served
        // request is proven history immediately.
        self.flush_by(deadline).await?;
        let conn = self.conn.clone();
        run_blocking_backend("proven model keys scan", move || {
            let conn = lock_conn_bounded(&conn, deadline, "proven model keys scan")?;
            let _busy_guard = busy_timeout_until(&conn, deadline)?;
            proven_model_keys_conn(&conn)
        })
        .await
    }

    async fn get_spend_micros_since(&self, since_unix_secs: i64) -> BackendResult<u64> {
        self.get_spend_micros_since_by(since_unix_secs, Instant::now() + SCAN_STORAGE_TIMEOUT)
            .await
    }

    async fn get_spend_micros_since_by(
        &self,
        since_unix_secs: i64,
        deadline: Instant,
    ) -> BackendResult<u64> {
        // Flush first: the budget gate must see spend that was just
        // recorded, not spend still sitting in the writer queue —
        // and a dropped accepted row errors here instead of
        // under-reporting spend to the gate.
        self.flush_by(deadline).await?;
        // Wave 91 batch B: the scan holds the connection
        // mutex for its whole run like the dashboard scans;
        // run it on the blocking pool instead of stalling a
        // tokio worker (the budget refresh that awaits it is
        // single-flight and flight-owned, so a timeout there
        // cannot pile duplicate scans).
        let conn = self.conn.clone();
        run_blocking_backend("spend scan", move || {
            let conn = lock_conn_bounded(&conn, deadline, "spend scan")?;
            let _busy_guard = busy_timeout_until(&conn, deadline)?;
            // `total()` is SQLite's float sum: it saturates (via
            // `saturating_u64`) instead of erroring with integer
            // overflow on absurd/corrupt cost rows, and is exact
            // below 2^53 micros. The upper bound keeps future-dated
            // rows (clock skew, a peer's bad ts) out of today's
            // spend until their time actually arrives.
            // Priced-case sum, the same case every other cost total
            // uses (see module docs): a corrupt/legacy negative-cost
            // row must never cancel real spend and disarm the budget
            // gate. Still a covering-index scan — the case reads only
            // `cost_micros`, which rides in `idx_usage_ts_cost`.
            let total: f64 = conn
                .query_row(
                    "SELECT total(CASE WHEN cost_micros > 0 THEN cost_micros ELSE 0 END)
                     FROM usage
                     WHERE ts >= ?1 AND ts <= ?2",
                    rusqlite::params![since_unix_secs, now_secs()],
                    |r| r.get(0),
                )
                .map_err(|e| BackendError::Query(e.to_string()))?;
            Ok(saturating_u64(total))
        })
        .await
    }

    async fn get_cost_breakdown(&self) -> BackendResult<CostBreakdown> {
        self.get_cost_breakdown_by(Instant::now() + SCAN_STORAGE_TIMEOUT)
            .await
    }

    async fn get_cost_breakdown_by(&self, deadline: Instant) -> BackendResult<CostBreakdown> {
        self.flush_by(deadline).await?;
        self.cost_breakdown(deadline).await
    }

    async fn set_rate(&self, model: &str, rates: Rates) -> BackendResult<()> {
        // Storage-layer ceiling, independent of the API/CLI checks:
        // no caller may persist a rate whose cost can wrap the i64
        // column negative and silently disable the budget gate.
        rates.validate().map_err(BackendError::Invalid)?;
        // Wave 94 batch B: the connection lock + upsert run
        // on the blocking pool, not inline on the async
        // worker (a dashboard scan holding the connection
        // mutex parked the worker for the scan's whole
        // run). Write-through discipline is unchanged but
        // re-homed: `rates_write_lock` serializes the DB
        // write and the cache swap inside the closure, so
        // concurrent `set_rate` calls cannot leave the
        // cache holding the loser's value, while the cache
        // lock itself is held only for the swap — pricing
        // snapshot reads no longer queue behind the
        // connection wait. `set_rate` is an operator
        // action, not a hot path.
        let conn = self.conn.clone();
        let cache = self.persisted_rates.clone();
        let write_lock = self.rates_write_lock.clone();
        let dirty = self.dirty.clone();
        let model = model.to_string();
        let lock_deadline = Instant::now() + self.crud_storage_timeout;
        let caller_deadline = lock_deadline + self.crud_storage_timeout / 2;
        run_blocking_backend_bounded("rate save", self.crud_caller_timeout(), move || {
            let _serialized = lock_bounded(&write_lock, lock_deadline, "rate save")?;
            {
                let conn = lock_conn_bounded(&conn, lock_deadline, "rate save")?;
                let _busy_guard = busy_timeout_until(&conn, caller_deadline)?;
                conn.execute(
                    "INSERT INTO rates (model, prompt_micros, completion_micros,
                                        cache_read_micros, cache_creation_micros,
                                        image_micros, speech_char_micros,
                                        transcription_second_micros, search_unit_micros)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                     ON CONFLICT(model) DO UPDATE SET
                        prompt_micros = ?2, completion_micros = ?3,
                        cache_read_micros = ?4, cache_creation_micros = ?5,
                        image_micros = ?6, speech_char_micros = ?7,
                        transcription_second_micros = ?8,
                        search_unit_micros = ?9",
                    rusqlite::params![
                        model,
                        saturating_i64(rates.prompt_micros),
                        saturating_i64(rates.completion_micros),
                        // NULL = unstated (multiplier pricing); an
                        // explicit 0 persists as a stated free cache.
                        rates.cache_read_micros.map(saturating_i64),
                        rates.cache_creation_micros.map(saturating_i64),
                        // NULL = unstated unit rate (a stated unit
                        // quantity then books unpriced); explicit 0
                        // persists as a stated free unit side.
                        rates.image_micros.map(saturating_i64),
                        rates.speech_char_micros.map(saturating_i64),
                        rates.transcription_second_micros.map(saturating_i64),
                        rates.search_unit_micros.map(saturating_i64)
                    ],
                )
                .map_err(|e| BackendError::Query(e.to_string()))?;
            }
            let mut guard = cache.write();
            let mut map = (**guard).clone();
            map.insert(model, rates);
            *guard = Arc::new(map);
            drop(guard);
            dirty.store(true, Ordering::Relaxed);
            Ok(())
        })
        .await
    }

    async fn delete_rate(&self, model: &str) -> BackendResult<bool> {
        // Same write-through discipline as `set_rate`
        // (wave 94 batch B): blocking pool, write lock
        // serializing DB delete + cache swap, cache lock
        // only for the swap, so a concurrent set/delete
        // cannot leave the cache pricing a rate the table
        // dropped (or vice versa) and no async worker or
        // pricing read parks behind the connection mutex.
        let conn = self.conn.clone();
        let cache = self.persisted_rates.clone();
        let write_lock = self.rates_write_lock.clone();
        let dirty = self.dirty.clone();
        let model = model.to_string();
        let lock_deadline = Instant::now() + self.crud_storage_timeout;
        let caller_deadline = lock_deadline + self.crud_storage_timeout / 2;
        run_blocking_backend_bounded("rate delete", self.crud_caller_timeout(), move || {
            let _serialized = lock_bounded(&write_lock, lock_deadline, "rate delete")?;
            let changed = {
                let conn = lock_conn_bounded(&conn, lock_deadline, "rate delete")?;
                let _busy_guard = busy_timeout_until(&conn, caller_deadline)?;
                conn.execute(
                    "DELETE FROM rates WHERE model = ?1",
                    rusqlite::params![model],
                )
                .map_err(|e| BackendError::Query(e.to_string()))?
            };
            if changed > 0 {
                let mut guard = cache.write();
                let mut map = (**guard).clone();
                map.remove(&model);
                *guard = Arc::new(map);
                drop(guard);
                dirty.store(true, Ordering::Relaxed);
            }
            Ok(changed > 0)
        })
        .await
    }

    async fn get_rates(&self) -> BackendResult<HashMap<String, Rates>> {
        Ok((*self.persisted_rates_snapshot()).clone())
    }

    async fn get_catalog_snapshot(&self) -> BackendResult<Option<CatalogSnapshot>> {
        // Wave 91 batch B: payload up to the snapshot cap
        // materializes under the connection mutex; keep that
        // read off the tokio worker like the other scans.
        let conn = self.conn.clone();
        // Lock wait bounded inside the task at half the
        // caller bound (wave 108 batch B): normal scan
        // contention is waited out, a wedged holder
        // errors before the caller gives up, and no
        // queued reader lands late beside the scans.
        let lock_deadline = Instant::now() + self.snapshot_storage_timeout / 2;
        let caller_deadline = lock_deadline + self.snapshot_storage_timeout / 2;
        run_blocking_backend_bounded(
            "catalog snapshot load",
            self.snapshot_storage_timeout,
            move || {
                let conn = lock_conn_bounded(&conn, lock_deadline, "catalog snapshot load")?;
                let _busy_guard = busy_timeout_until(&conn, caller_deadline)?;
                // No row = no snapshot saved yet (a fresh database, or
                // one written before snapshot persistence existed).
                // Load-side payload cap: the byte length is checked in SQL
                // (CAST AS BLOB — length() on TEXT counts characters) and
                // an over-cap payload is never materialized into a Rust
                // String. The cap used to be save-side only, so a row
                // written by anything else was read and replayed whole.
                // Over-cap is an Invalid error; the caller warns and
                // starts empty, exactly like a corrupt payload.
                let cap = MAX_CATALOG_SNAPSHOT_PAYLOAD_BYTES as i64;
                let row = conn.query_row(
                    "SELECT url, generated_at, saved_at,
                        CASE WHEN length(CAST(payload AS BLOB)) <= ?1
                             THEN payload ELSE '' END,
                        length(CAST(payload AS BLOB))
                 FROM catalog_snapshot WHERE id = 1",
                    [cap],
                    |r| {
                        Ok((
                            CatalogSnapshot {
                                url: r.get(0)?,
                                generated_at: r.get(1)?,
                                saved_at: r.get(2)?,
                                payload: r.get(3)?,
                            },
                            r.get::<_, i64>(4)?,
                        ))
                    },
                );
                match row {
                    Ok((snapshot, payload_bytes)) => {
                        if payload_bytes > cap {
                            return Err(BackendError::Invalid(format!(
                                "catalog snapshot payload is {payload_bytes} bytes, over the \
                             {MAX_CATALOG_SNAPSHOT_PAYLOAD_BYTES}-byte cap; ignoring it"
                            )));
                        }
                        Ok(Some(snapshot))
                    }
                    Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                    Err(e) => Err(BackendError::Query(e.to_string())),
                }
            },
        )
        .await
    }

    async fn save_catalog_snapshot(&self, snapshot: &CatalogSnapshot) -> BackendResult<()> {
        // Save-side cap at the storage layer too (the providers
        // crate already skips over-cap payloads): nothing this
        // build writes may exceed what its own load path accepts.
        if snapshot.payload.len() > MAX_CATALOG_SNAPSHOT_PAYLOAD_BYTES {
            return Err(BackendError::Invalid(format!(
                "catalog snapshot payload is {} bytes, over the \
                 {MAX_CATALOG_SNAPSHOT_PAYLOAD_BYTES}-byte cap; not saving it",
                snapshot.payload.len()
            )));
        }
        // Wave 91 batch B: the upsert (payload up to the cap)
        // runs on the blocking pool, not a tokio worker.
        let conn = self.conn.clone();
        let dirty = self.dirty.clone();
        let snapshot = snapshot.clone();
        // Bounded lock wait, no late upsert (wave 108
        // batch B; see the load beside it).
        let lock_deadline = Instant::now() + self.snapshot_storage_timeout / 2;
        let caller_deadline = lock_deadline + self.snapshot_storage_timeout / 2;
        run_blocking_backend_bounded(
            "catalog snapshot save",
            self.snapshot_storage_timeout,
            move || {
                let conn = lock_conn_bounded(&conn, lock_deadline, "catalog snapshot save")?;
                let _busy_guard = busy_timeout_until(&conn, caller_deadline)?;
                // Supersede guard (wave 117 batch B,
                // the wave-113 evidence-seed shape):
                // the lock-wait bound stops a queued
                // task landing late, but a task that
                // acquired the connection and stalled
                // inside the execute (wedged disk)
                // still lands after the caller bound,
                // when a newer sync may already have
                // saved a fresher snapshot. An upsert
                // older than the standing row skips
                // whole; an equal stamp (a same-second
                // re-save) lands.
                let changed = conn
                    .execute(
                        "INSERT INTO catalog_snapshot (id, url, generated_at, saved_at, payload)
                 VALUES (1, ?1, ?2, ?3, ?4)
                 ON CONFLICT(id) DO UPDATE SET
                    url = ?1, generated_at = ?2, saved_at = ?3, payload = ?4
                 WHERE excluded.saved_at >= catalog_snapshot.saved_at",
                        rusqlite::params![
                            snapshot.url,
                            snapshot.generated_at,
                            snapshot.saved_at,
                            snapshot.payload
                        ],
                    )
                    .map_err(|e| BackendError::Query(e.to_string()))?;
                drop(_busy_guard);
                drop(conn);
                if changed > 0 {
                    // Portable mode must snapshot the catalog row to disk too.
                    dirty.store(true, Ordering::Relaxed);
                }
                Ok(())
            },
        )
        .await
    }

    async fn delete_catalog_snapshot(&self) -> BackendResult<()> {
        // Wave 94 batch B: blocking pool like the snapshot
        // load/save beside it — the connection lock wait
        // must not park an async worker behind a scan.
        let conn = self.conn.clone();
        let dirty = self.dirty.clone();
        // Delete claim stamp (wave 117 batch B, see
        // the save guard beside it): a delete stalled
        // inside its execute past the caller bound
        // must not erase a snapshot a newer sync
        // saved after this claim.
        let claimed_at = now_secs();
        // Bounded lock wait, no late delete (wave 108
        // batch B; see the load beside it).
        let lock_deadline = Instant::now() + self.snapshot_storage_timeout / 2;
        let caller_deadline = lock_deadline + self.snapshot_storage_timeout / 2;
        run_blocking_backend_bounded(
            "catalog snapshot delete",
            self.snapshot_storage_timeout,
            move || {
                let changed = {
                    let conn = lock_conn_bounded(&conn, lock_deadline, "catalog snapshot delete")?;
                    let _busy_guard = busy_timeout_until(&conn, caller_deadline)?;
                    conn.execute(
                        "DELETE FROM catalog_snapshot WHERE id = 1 AND saved_at <= ?1",
                        [claimed_at],
                    )
                    .map_err(|e| BackendError::Query(e.to_string()))?
                };
                if changed > 0 {
                    // Portable mode must drop the catalog row on
                    // disk too, or the deleted snapshot
                    // resurrects on restart.
                    dirty.store(true, Ordering::Relaxed);
                }
                Ok(())
            },
        )
        .await
    }

    async fn get_evidence_snapshot(&self) -> BackendResult<Option<EvidenceSnapshot>> {
        // Blocking pool, payload cap checked in SQL so an
        // over-cap row is never materialized whole. Unlike
        // the catalog snapshot, the evidence seed is
        // best-effort (wave 107 batch B, live 10:15
        // Tehran): a contended connection mutex skips the
        // load promptly instead of queueing a blocking
        // task behind a wedged scan/flush for the full
        // snapshot bound and delaying startup beside the
        // payload path. Cold evidence is the long-standing
        // missing-seed behaviour.
        let conn = self.conn.clone();
        // Pool-queue deadline (wave 108 batch B): a
        // task starting past the caller bound skips
        // instead of landing late beside the scans.
        let deadline = Instant::now() + self.snapshot_storage_timeout.min(Duration::from_secs(2));
        run_blocking_backend_bounded(
            "evidence snapshot load",
            self.snapshot_storage_timeout.min(Duration::from_secs(2)),
            move || {
                if Instant::now() >= deadline {
                    return Ok(None);
                }
                let Some(conn) = conn.try_lock() else {
                    tracing::debug!("evidence snapshot load skipped: storage lock contended");
                    return Ok(None);
                };
                let _busy_guard = busy_timeout_until(&conn, deadline)?;
                let cap = MAX_EVIDENCE_SNAPSHOT_PAYLOAD_BYTES as i64;
                let row = conn.query_row(
                    "SELECT saved_at,
                        CASE WHEN length(CAST(payload AS BLOB)) <= ?1
                             THEN payload ELSE '' END,
                        length(CAST(payload AS BLOB))
                 FROM evidence_snapshot WHERE id = 1",
                    [cap],
                    |r| {
                        Ok((
                            EvidenceSnapshot {
                                saved_at: r.get(0)?,
                                payload: r.get(1)?,
                            },
                            r.get::<_, i64>(2)?,
                        ))
                    },
                );
                match row {
                    Ok((snapshot, payload_bytes)) => {
                        if payload_bytes > cap {
                            return Err(BackendError::Invalid(format!(
                                "evidence snapshot payload is {payload_bytes} bytes, over the \
                             {MAX_EVIDENCE_SNAPSHOT_PAYLOAD_BYTES}-byte cap; ignoring it"
                            )));
                        }
                        Ok(Some(snapshot))
                    }
                    Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                    Err(e) => Err(BackendError::Query(e.to_string())),
                }
            },
        )
        .await
    }

    async fn save_evidence_snapshot(&self, snapshot: &EvidenceSnapshot) -> BackendResult<()> {
        if snapshot.payload.len() > MAX_EVIDENCE_SNAPSHOT_PAYLOAD_BYTES {
            return Err(BackendError::Invalid(format!(
                "evidence snapshot payload is {} bytes, over the \
                 {MAX_EVIDENCE_SNAPSHOT_PAYLOAD_BYTES}-byte cap; not saving it",
                snapshot.payload.len()
            )));
        }
        let conn = self.conn.clone();
        let dirty = self.dirty.clone();
        let snapshot = snapshot.clone();
        // Best-effort seed (wave 107 batch B): contended
        // lock skips promptly, no queued blocking task
        // and no late upsert holding the mutex beside
        // the scans/flushes assignment already waits on;
        // the next throttle window retries. The bound
        // only covers blocking-pool queueing.
        // Pool-queue deadline (wave 108 batch B): a
        // task starting past the caller bound skips
        // instead of upserting a stale seed over a
        // newer one saved meanwhile.
        let deadline = Instant::now() + self.snapshot_storage_timeout.min(Duration::from_secs(2));
        run_blocking_backend_bounded(
            "evidence snapshot save",
            self.snapshot_storage_timeout.min(Duration::from_secs(2)),
            move || {
                if Instant::now() >= deadline {
                    return Ok(());
                }
                let Some(conn) = conn.try_lock() else {
                    tracing::debug!("evidence snapshot save skipped: storage lock contended");
                    return Ok(());
                };
                let _busy_guard = busy_timeout_until(&conn, deadline)?;
                // Supersede guard (wave 113 batch B):
                // the save spawns off the payload path
                // and serializes on a dedicated thread
                // before this upsert, so a save wedged
                // in serialization past the throttle
                // window could land after the next
                // claim's fresher seed and overwrite it
                // with the older payload — the pool
                // deadline above only starts when this
                // call starts, not when the claim was
                // taken. An upsert older than the
                // standing row skips whole; an equal
                // stamp (the same claim retrying) lands.
                let changed = conn
                    .execute(
                        "INSERT INTO evidence_snapshot (id, saved_at, payload)
                     VALUES (1, ?1, ?2)
                     ON CONFLICT(id) DO UPDATE SET
                        saved_at = ?1, payload = ?2
                     WHERE excluded.saved_at >= evidence_snapshot.saved_at",
                        rusqlite::params![snapshot.saved_at, snapshot.payload],
                    )
                    .map_err(|e| BackendError::Query(e.to_string()))?;
                if changed > 0 {
                    // Portable mode: the seed must reach disk too,
                    // or a restart replays the older snapshot.
                    dirty.store(true, Ordering::Relaxed);
                }
                Ok(())
            },
        )
        .await
    }

    async fn sync_to_disk(&self, path: &str) -> BackendResult<()> {
        // One periodic snapshot at a time (wave 108
        // batch B): claim before flushing, so a tick
        // behind a wedged in-flight snapshot skips
        // promptly instead of queueing a flush message
        // and a blocking task per tick, each obsolete
        // snapshot later running a full backup serially
        // beside assignment scans. Skipping is Ok: the
        // in-flight snapshot owns the state, writes
        // landing during it re-set the dirty flag, and
        // the next tick retries exactly as after a
        // failed snapshot.
        if self
            .snapshot_claimed
            .compare_exchange(false, true, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
        {
            tracing::debug!("periodic portable snapshot skipped: one already in flight");
            return Ok(());
        }
        let claim = SnapshotClaim(self.snapshot_claimed.clone());
        self.flush().await?;
        // Backup + fsync on the blocking pool (see
        // `run_blocking_backend`): the periodic portable snapshot
        // must not stall a tokio worker. If the caller drops this
        // future the snapshot still runs to completion detached —
        // harmless for the periodic caller, which is why the
        // shutdown path uses `sync_to_disk_final` instead. The
        // claim rides inside the blocking task, so a dropped
        // caller never frees the slot while its snapshot runs.
        let parts = self.snapshot_parts();
        let path = path.to_string();
        run_blocking_backend("portable snapshot", move || {
            let _claim = claim;
            parts.flush_to_disk(Path::new(&path))
        })
        .await
    }

    async fn sync_to_disk_final(&self, path: &str) -> BackendResult<()> {
        // One deadline for the flush and the inline
        // lock waits (wave 113 batch B): the flush
        // spent up to its own 60s bound and the
        // inline section then waited on the snapshot
        // and connection locks unbounded, so a wedged
        // periodic snapshot or abandoned scan parked
        // this worker forever — the caller's bounded
        // shutdown phase could not fire its timer
        // while the worker sat in synchronous code,
        // the process never exited, and no shutdown
        // failure was reported. Past the bound this
        // errors and the caller reports it. The
        // backup/FS section after the locks keeps
        // its stall bound; a wedged filesystem there
        // is the stated residual.
        let deadline = Instant::now() + self.snapshot_storage_timeout;
        self.flush_by(deadline).await?;
        // Inline on purpose: at shutdown the snapshot must land
        // before the process exits, and a detached blocking task
        // could be cut off by exit after the caller's timeout
        // fires. The server is already drained here, so blocking
        // this worker costs nothing.
        let mut parts = self.snapshot_parts();
        parts.lock_deadline = Some(deadline);
        parts.flush_to_disk(Path::new(path))
    }
}

// ---------------------------------------------------------------- helpers

/// `u64` micros into an SQLite `i64` column, saturating at
/// `i64::MAX` instead of wrapping negative. A wrapping cast is
/// what let an absurd rate price usage at a negative cost, clamp
/// the daily-spend sum to 0, and stop the budget gate tripping;
/// saturation keeps the figure astronomically positive, so the
/// gate trips. (Rates are also ceiling-checked before they can
/// price anything — this is the second, independent line.)
fn saturating_i64(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

/// A SQLite `total()` float aggregate as `u64`, saturating at
/// `i64::MAX` — the stored columns' own ceiling, so a single
/// saturated row still reads back exactly `i64::MAX` instead of
/// the float rounding of it (2^63). Negative/NaN totals
/// (corrupt rows) clamp to 0 instead of wrapping through an
/// `as` cast, and absurd totals clamp instead of erroring
/// with integer overflow the way integer `SUM` does. Exact
/// below 2^53 — far beyond any real token/cost/latency total;
/// beyond that the figure is a saturated bound, never a
/// panic, wrap, or query error.
fn saturating_u64(v: f64) -> u64 {
    if v.is_nan() || v <= 0.0 {
        0
    } else if v >= i64::MAX as f64 {
        i64::MAX as u64
    } else {
        v as u64
    }
}

/// Saturating addition capped at the same `i64::MAX` ceiling
/// [`saturating_u64`] applies, so merged group totals cannot
/// exceed the per-group saturation point.
fn saturating_add_capped(a: u64, b: u64) -> u64 {
    a.saturating_add(b).min(i64::MAX as u64)
}

/// A stored `i64` count as `u64`, clamping corrupt negatives
/// to 0 instead of wrapping to a huge count.
fn clamped_u64(v: i64) -> u64 {
    v.max(0) as u64
}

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
    price_keys_for(&record.provider, &record.served_model)
}

/// [`price_keys`] for a bare `(provider, served_model)` pair, so
/// the admin rates view matches keys exactly the way pricing
/// does instead of re-deriving a near-copy that can drift.
pub fn price_keys_for(provider: &str, served: &str) -> Vec<String> {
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
/// The embedded frontier estimate matching `keys` (from
/// [`price_keys_for`]), if any: the same lookup `price` falls
/// back to, exposed so the admin rates view can flag estimates
/// that gate the daily budget instead of hiding them.
pub fn frontier_rate_for_keys(keys: &[String]) -> Option<Rates> {
    keys.iter()
        .find_map(|key| frontier_rates().get(key).copied())
}

fn frontier_rates() -> &'static HashMap<String, Rates> {
    static FRONTIER: std::sync::OnceLock<HashMap<String, Rates>> = std::sync::OnceLock::new();
    FRONTIER.get_or_init(|| Rates::default_frontier_rates().into_iter().collect())
}

/// Read the persisted rates table. Called at open (and after portable
/// hydration) to fill the in-memory cache; the response path never
/// scans the table.
fn load_persisted_rates(conn: &rusqlite::Connection) -> BackendResult<HashMap<String, Rates>> {
    let mut stmt = conn
        .prepare(
            "SELECT model, prompt_micros, completion_micros,
                    cache_read_micros, cache_creation_micros,
                    image_micros, speech_char_micros,
                    transcription_second_micros, search_unit_micros
             FROM rates",
        )
        .map_err(|e| BackendError::Query(e.to_string()))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, Option<i64>>(3)?,
                r.get::<_, Option<i64>>(4)?,
                r.get::<_, Option<i64>>(5)?,
                r.get::<_, Option<i64>>(6)?,
                r.get::<_, Option<i64>>(7)?,
                r.get::<_, Option<i64>>(8)?,
            ))
        })
        .map_err(|e| BackendError::Query(e.to_string()))?;
    let mut out = HashMap::new();
    for row in rows {
        let (
            model,
            p,
            c,
            cache_read,
            cache_creation,
            image,
            speech_char,
            transcription_second,
            search_unit,
        ) = row.map_err(|e| BackendError::Query(e.to_string()))?;
        // A row written before the rate ceiling existed can hold a
        // negative value (a u64 rate that wrapped through the i64
        // column) or one above the ceiling. Reading it back with a
        // wrapping cast resurrected the budget-disabling rate, so
        // clamp each side into [0, MAX_RATE_MICROS] — negative or
        // over-ceiling becomes the ceiling itself: it prices
        // astronomically and trips the budget until the operator
        // deletes or replaces it, instead of silently disabling
        // the gate. (A stored 0 stays 0: explicitly free.)
        let clamp_side = |v: i64| -> u64 {
            if v < 0 || v as u64 > MAX_RATE_MICROS {
                MAX_RATE_MICROS
            } else {
                v as u64
            }
        };
        // NULL cache rates (every row written before they
        // existed, and any rate set without them) stay unstated —
        // multiplier pricing — while a stated side clamps exactly
        // like the prompt/completion sides.
        let rates = Rates {
            prompt_micros: clamp_side(p),
            completion_micros: clamp_side(c),
            cache_read_micros: cache_read.map(clamp_side),
            cache_creation_micros: cache_creation.map(clamp_side),
            // NULL unit rates stay unstated; a stated side
            // clamps exactly like every other side.
            image_micros: image.map(clamp_side),
            speech_char_micros: speech_char.map(clamp_side),
            transcription_second_micros: transcription_second.map(clamp_side),
            search_unit_micros: search_unit.map(clamp_side),
        };
        if rates.prompt_micros as i64 != p
            || rates.completion_micros as i64 != c
            || rates.cache_read_micros.map(|v| v as i64) != cache_read
            || rates.cache_creation_micros.map(|v| v as i64) != cache_creation
            || rates.image_micros.map(|v| v as i64) != image
            || rates.speech_char_micros.map(|v| v as i64) != speech_char
            || rates.transcription_second_micros.map(|v| v as i64) != transcription_second
            || rates.search_unit_micros.map(|v| v as i64) != search_unit
        {
            tracing::warn!(
                model = %model,
                stored_prompt_micros = p,
                stored_completion_micros = c,
                cap = MAX_RATE_MICROS,
                "persisted rate out of bounds; clamping to ceiling"
            );
        }
        out.insert(model, rates);
    }
    Ok(out)
}

/// One dimension combination of the cost breakdown, already
/// aggregated in SQL (raw `GROUP BY` or rollup `GROUP BY`).
struct CostGroup {
    provider: String,
    served_model: String,
    /// `''` when the row had no combo (or an empty one).
    combo: String,
    /// `''` when the row had no role (or an empty one).
    role: String,
    /// 2xx rows only — the historical `requests` semantics.
    counted_requests: u64,
    prompt_tokens: u64,
    completion_tokens: u64,
    estimated_rows: u64,
    unpriced_rows: u64,
    /// Priced-case cost (`cost_micros` when positive, else 0 —
    /// the same case spend/metrics sum): the breakdown total and
    /// every line, so a corrupt negative-cost row can neither
    /// cancel real spend nor make lines disagree with the total.
    priced_cost_micros: u64,
    /// Cache-read / cache-creation subsets of `prompt_tokens`.
    cache_read_input_tokens: u64,
    cache_creation_input_tokens: u64,
}

/// Raw cost groups. Positional `GROUP BY` so the coalesced
/// combo/role expressions group NULL and `''` together. Cache
/// sums append after the established columns; `cache` is false
/// only for a pre-version-3 database opened read-only, which
/// recorded no cache tokens and sums literal zeros.
fn cost_groups_raw_sql(cache: bool) -> String {
    let (read, creation) = if cache {
        (
            "COALESCE(total(cache_read_input_tokens), 0)",
            "COALESCE(total(cache_creation_input_tokens), 0)",
        )
    } else {
        ("0", "0")
    };
    format!(
        "SELECT provider, served_model,
        COALESCE(combo, ''), COALESCE(role, ''),
        COALESCE(total(status BETWEEN 200 AND 299), 0),
        COALESCE(total(prompt_tokens), 0),
        COALESCE(total(completion_tokens), 0),
        COALESCE(total(usage_estimated != 0), 0),
        COALESCE(total(unpriced != 0), 0),
        COALESCE(total(CASE WHEN cost_micros > 0
                          THEN cost_micros ELSE 0 END), 0),
        {read}, {creation}
 FROM usage GROUP BY 1, 2, 3, 4"
    )
}

/// The same grouping over the folded rollup days.
fn cost_groups_rollup_sql(cache: bool) -> String {
    let (read, creation) = if cache {
        (
            "COALESCE(total(cache_read_input_tokens), 0)",
            "COALESCE(total(cache_creation_input_tokens), 0)",
        )
    } else {
        ("0", "0")
    };
    format!(
        "SELECT provider, served_model, combo, role,
        COALESCE(total(succeeded), 0),
        COALESCE(total(prompt_tokens), 0),
        COALESCE(total(completion_tokens), 0),
        COALESCE(total(estimated_rows), 0),
        COALESCE(total(unpriced_rows), 0),
        COALESCE(total(priced_cost_micros), 0),
        {read}, {creation}
 FROM usage_rollup GROUP BY 1, 2, 3, 4"
    )
}

fn accumulate_group(map: &mut BTreeMap<String, CostLine>, key: &str, group: &CostGroup) {
    let line = map.entry(key.to_string()).or_insert_with(|| CostLine {
        key: key.to_string(),
        ..Default::default()
    });
    line.requests = saturating_add_capped(line.requests, group.counted_requests);
    line.prompt_tokens = saturating_add_capped(line.prompt_tokens, group.prompt_tokens);
    line.completion_tokens = saturating_add_capped(line.completion_tokens, group.completion_tokens);
    line.cache_read_input_tokens =
        saturating_add_capped(line.cache_read_input_tokens, group.cache_read_input_tokens);
    line.cache_creation_input_tokens = saturating_add_capped(
        line.cache_creation_input_tokens,
        group.cache_creation_input_tokens,
    );
    line.cost_micros = saturating_add_capped(line.cost_micros, group.priced_cost_micros);
    line.estimated_rows = saturating_add_capped(line.estimated_rows, group.estimated_rows);
    line.unpriced_rows = saturating_add_capped(line.unpriced_rows, group.unpriced_rows);
}

/// SQL condition for histogram bucket `i` over a raw `latency_ms`.
fn latency_bucket_condition(bucket: usize) -> String {
    match bucket {
        0 => format!("latency_ms <= {}", LATENCY_BUCKET_BOUNDS_MS[0]),
        i if i < LATENCY_BUCKET_BOUNDS_MS.len() => format!(
            "latency_ms > {} AND latency_ms <= {}",
            LATENCY_BUCKET_BOUNDS_MS[i - 1],
            LATENCY_BUCKET_BOUNDS_MS[i]
        ),
        _ => format!(
            "latency_ms > {}",
            LATENCY_BUCKET_BOUNDS_MS[LATENCY_BUCKET_BOUNDS_MS.len() - 1]
        ),
    }
}

/// `COALESCE(total(CASE WHEN <bucket> THEN 1 ELSE 0 END), 0)` for
/// every bucket, over raw rows.
fn latency_hist_raw_exprs() -> Vec<String> {
    (0..=LATENCY_BUCKET_BOUNDS_MS.len())
        .map(|bucket| {
            format!(
                "COALESCE(total(CASE WHEN {} THEN 1 ELSE 0 END), 0)",
                latency_bucket_condition(bucket)
            )
        })
        .collect()
}

/// The served aggregate key for one usage row: `provider/model`,
/// unless the provider is empty or the served id already carries
/// the prefix. Mirrored in SQL by `model_aggregates_sql`; the two
/// must agree or the exact-latency fold would key samples the
/// grouped pass never counted.
fn served_aggregate_key(provider: &str, served: String) -> String {
    if provider.is_empty() || served.starts_with(&format!("{provider}/")) {
        served
    } else {
        format!("{provider}/{served}")
    }
}

/// Error codes for outcomes the model never caused: client
/// disconnects, local budget/overload gates, unknown-model,
/// malformed-request, and the zero-contact local refusals
/// (data-policy / price-ceiling / bad-request, wave 82
/// batch B). Excluded from measured model aggregates so
/// they cannot demote a model in assignment or ordering.
/// Upstream failures (incl. upstream 429) still count:
/// stated upstream codes book `upstream:<stated>`, which
/// never matches this exact local vocabulary.
/// (`invalid_request` is dead vocabulary — no booking site
/// mints it — kept so historical rows stay excluded.)
const NON_UPSTREAM_ERROR_CODES: &str = "'client_disconnected','daily_budget_exceeded',\
    'model_not_found','overloaded','invalid_request','data_policy','price_ceiling','bad_request'";

/// [`NON_UPSTREAM_ERROR_CODES`] without the disconnect code:
/// a disconnect after the first token is not success/latency
/// evidence, but its TTFT (and a reported-usage throughput)
/// is real upstream evidence, so disconnect rows enter the
/// keyed set and count only toward those samples.
const NON_UPSTREAM_ERROR_CODES_NO_DISCONNECT: &str = "'daily_budget_exceeded','model_not_found',\
    'overloaded','invalid_request','data_policy','price_ceiling','bad_request'";

/// When a usage row's requested id earns aggregate/proven
/// credit beside the served key (wave 93 batch A finding
/// 3): only a non-concrete requested id — the stored
/// combo name itself (`auto/coding`, a named combo), or a
/// slash-free alias/combo name — or the served key
/// itself (handled by the served arm). A concrete
/// `provider/model` requested id that a fallback served
/// (`models[]` `[a/dead, b/z]`, a/dead 401, b/z serves)
/// never served and must not mint proven/measured credit
/// for a/dead. Stated residuals of the stored row's
/// evidence: a slash-bearing alias onto a concrete model
/// earns no requested credit (its served member still
/// does), and a slash-free combo named first in a
/// `models[]` list is indistinguishable from a
/// combo-addressed row.
const REQUESTED_CREDIT_SQL: &str = "(instr(requested_model, '/') = 0 OR requested_model = combo)";

/// SQL condition for histogram bucket `i` over an expression
/// against fixed bounds.
fn bucket_condition(expr: &str, bounds: &[i64], bucket: usize) -> String {
    match bucket {
        0 => format!("({expr}) <= {}", bounds[0]),
        i if i < bounds.len() => {
            format!("({expr}) > {} AND ({expr}) <= {}", bounds[i - 1], bounds[i])
        }
        _ => format!("({expr}) > {}", bounds[bounds.len() - 1]),
    }
}

/// Trailing-window per-model aggregates, grouped in SQL. Each
/// qualifying chat-operation row (wave 93 batch A: a side
/// operation's success is not chat evidence) contributes to
/// its served key and — when the requested id earns credit
/// (see [`REQUESTED_CREDIT_SQL`]) — to the requested id as a
/// second key, via the `UNION ALL`. Column
/// order is the contract `model_usage_aggregates` reads: key,
/// samples, successes, the 24 success-latency histogram
/// buckets, TTFT samples, throughput samples, the 24 TTFT
/// histogram buckets, then the 16 throughput histogram
/// buckets. Samples/successes/latency exclude every
/// non-upstream error code; TTFT/throughput samples also
/// count client-disconnect rows (see
/// [`NON_UPSTREAM_ERROR_CODES_NO_DISCONNECT`]). A key needs
/// at least one counted sample to appear — TTFT evidence
/// rides a counted aggregate, never invents a success rate.
/// `?1` is the window cutoff and `?2` is now (the window
/// end: future-dated rows are excluded), bound once and
/// reused by both UNION arms.
fn model_aggregates_sql() -> String {
    let counted = format!("(error_code IS NULL OR error_code NOT IN ({NON_UPSTREAM_ERROR_CODES}))");
    let hist = (0..=LATENCY_BUCKET_BOUNDS_MS.len())
        .map(|bucket| {
            format!(
                "COALESCE(total(CASE WHEN {counted} AND status BETWEEN 200 AND 299 AND ({}) \
                 THEN 1 ELSE 0 END), 0)",
                latency_bucket_condition(bucket)
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    let ttft_hist = (0..=LATENCY_BUCKET_BOUNDS_MS.len())
        .map(|bucket| {
            format!(
                "COALESCE(total(CASE WHEN ({TTFT_SAMPLE_COND}) AND ({}) \
                 THEN 1 ELSE 0 END), 0)",
                bucket_condition("ttft_ms", &LATENCY_BUCKET_BOUNDS_MS, bucket)
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    let throughput_hist = (0..=THROUGHPUT_BUCKET_BOUNDS_MILLI.len())
        .map(|bucket| {
            format!(
                "COALESCE(total(CASE WHEN ({THROUGHPUT_SAMPLE_COND}) AND ({}) \
                 THEN 1 ELSE 0 END), 0)",
                bucket_condition(
                    THROUGHPUT_SAMPLE_MILLI_EXPR,
                    &THROUGHPUT_BUCKET_BOUNDS_MILLI,
                    bucket
                )
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    // The qualifying rows with their served key derived once;
    // used by both UNION arms. Every column the sample
    // predicates read rides along.
    let keyed = format!(
        "SELECT requested_model, combo, status, streamed, usage_estimated,
                        completion_tokens, latency_ms, ttft_ms, cached, error_code,
                        CASE WHEN provider = ''
                                  OR substr(served_model, 1, length(provider) + 1)
                                     = provider || '/'
                             THEN served_model
                             ELSE provider || '/' || served_model
                        END AS served_key
                 FROM usage
                 WHERE ts >= ?1 AND ts <= ?2 AND cached = 0
                   AND operation = 'chat'
                   AND (error_code IS NULL
                        OR error_code NOT IN ({NON_UPSTREAM_ERROR_CODES_NO_DISCONNECT}))"
    );
    let arms = format!(
        "SELECT served_key AS k, status, streamed, usage_estimated,
                completion_tokens, latency_ms, ttft_ms, cached, error_code
         FROM ({keyed})
         UNION ALL
         SELECT requested_model AS k, status, streamed, usage_estimated,
                completion_tokens, latency_ms, ttft_ms, cached, error_code
         FROM ({keyed})
         WHERE requested_model != '' AND requested_model != served_key
           AND {REQUESTED_CREDIT_SQL}"
    );
    format!(
        "SELECT k,
                COALESCE(total({counted}), 0) AS samples,
                COALESCE(total({counted} AND status BETWEEN 200 AND 299), 0),
                {hist},
                COALESCE(total({TTFT_SAMPLE_COND}), 0),
                COALESCE(total({THROUGHPUT_SAMPLE_COND}), 0),
                {ttft_hist},
                {throughput_hist}
         FROM ({arms})
         GROUP BY k
         HAVING samples > 0"
    )
}

/// All-retained-history proven keys (wave 92 batch B): ids
/// with at least one recorded success, from raw rows unioned
/// with the retention rollup, so folding old rows never
/// un-proves a route. Raw success predicate mirrors the
/// aggregates exactly (chat operation only — wave 93 batch
/// A, an embeddings/rerank serve proves no chat role;
/// non-cached 2xx, no non-upstream error code, not
/// future-dated); the rollup carries no operation column,
/// so its `succeeded` counter is the fold's own 2xx count
/// across operations and a folded side-operation-only
/// history could prove a key the raw predicate would not —
/// stated residual, bounded by the fold having seen a 2xx
/// at all (a folded cache-hit-only history likewise).
/// Keys mirror the aggregate keying: served
/// `provider/model` (prefix added only when absent), plus
/// the requested id when it earns credit (see
/// [`REQUESTED_CREDIT_SQL`]) / the folded combo name. The
/// rollup overflow bucket and empty names prove nothing
/// addressable and are excluded.
/// Distinct-key output only; the scan is O(retained rows)
/// and callers cache it (assignment polls must not rescan).
fn proven_model_keys_conn(conn: &rusqlite::Connection) -> BackendResult<HashSet<String>> {
    let now = now_secs();
    let sql = format!(
        "SELECT DISTINCT k FROM (
             SELECT CASE WHEN provider = ''
                              OR substr(served_model, 1, length(provider) + 1)
                                 = provider || '/'
                         THEN served_model
                         ELSE provider || '/' || served_model
                    END AS k
             FROM usage
             WHERE ts <= ?1 AND cached = 0
               AND operation = 'chat'
               AND status BETWEEN 200 AND 299
               AND (error_code IS NULL
                    OR error_code NOT IN ({NON_UPSTREAM_ERROR_CODES}))
               AND served_model != ''
             UNION
             SELECT requested_model AS k
             FROM usage
             WHERE ts <= ?1 AND cached = 0
               AND operation = 'chat'
               AND status BETWEEN 200 AND 299
               AND (error_code IS NULL
                    OR error_code NOT IN ({NON_UPSTREAM_ERROR_CODES}))
               AND requested_model != ''
               AND {REQUESTED_CREDIT_SQL}
             UNION
             SELECT CASE WHEN provider = ''
                              OR substr(served_model, 1, length(provider) + 1)
                                 = provider || '/'
                         THEN served_model
                         ELSE provider || '/' || served_model
                    END AS k
             FROM usage_rollup
             WHERE day <= ?1 AND succeeded > 0
               AND served_model != ''
               AND served_model != '{ROLLUP_OVERFLOW_MODEL}'
             UNION
             SELECT combo AS k
             FROM usage_rollup
             WHERE day <= ?1 AND succeeded > 0 AND combo != ''
         ) WHERE k != ''"
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| BackendError::Query(e.to_string()))?;
    let mapped = stmt
        .query_map([now], |r| r.get::<_, String>(0))
        .map_err(|e| BackendError::Query(e.to_string()))?;
    let mut keys = HashSet::new();
    for row in mapped {
        keys.insert(row.map_err(|e| BackendError::Query(e.to_string()))?);
    }
    Ok(keys)
}

/// The metrics aggregate: one row of rollup sums + raw sums.
/// Column order is the contract `usage_metrics` reads:
/// requests, succeeded, failed, prompt, completion, cost,
/// estimated_sum, streamed_sum, failovers, latency_sum,
/// raw_requests, rollup_requests, then the 24 histogram buckets,
/// then the cache-read / cache-creation sums, then the
/// TTFT sum/count and throughput milli-sum/count. `cache` is
/// false only for a pre-version-3 database opened read-only,
/// which recorded no cache tokens and sums literal zeros;
/// `ttft` likewise for a pre-version-8 database.
fn usage_metrics_sql(cache: bool, ttft: bool) -> String {
    let (raw_read, raw_creation, rollup_read, rollup_creation) = if cache {
        (
            "COALESCE(total(cache_read_input_tokens), 0)",
            "COALESCE(total(cache_creation_input_tokens), 0)",
            "COALESCE(total(cache_read_input_tokens), 0)",
            "COALESCE(total(cache_creation_input_tokens), 0)",
        )
    } else {
        ("0", "0", "0", "0")
    };
    let (raw_ttft, rollup_ttft) = if ttft {
        (
            format!(
                "COALESCE(total(CASE WHEN {TTFT_SAMPLE_COND} THEN ttft_ms ELSE 0 END), 0) \
                 AS ttft_sum_ms,
                   COALESCE(total({TTFT_SAMPLE_COND}), 0) AS ttft_count,
                   COALESCE(total(CASE WHEN {THROUGHPUT_SAMPLE_COND} \
                                       THEN {THROUGHPUT_SAMPLE_MILLI_EXPR} ELSE 0 END), 0) \
                 AS throughput_milli_sum,
                   COALESCE(total({THROUGHPUT_SAMPLE_COND}), 0) AS throughput_count"
            ),
            "COALESCE(total(ttft_sum_ms), 0) AS ttft_sum_ms,
                   COALESCE(total(ttft_count), 0) AS ttft_count,
                   COALESCE(total(throughput_milli_sum), 0) AS throughput_milli_sum,
                   COALESCE(total(throughput_count), 0) AS throughput_count"
                .to_string(),
        )
    } else {
        (
            "0 AS ttft_sum_ms, 0 AS ttft_count, \
             0 AS throughput_milli_sum, 0 AS throughput_count"
                .to_string(),
            "0 AS ttft_sum_ms, 0 AS ttft_count, \
             0 AS throughput_milli_sum, 0 AS throughput_count"
                .to_string(),
        )
    };
    let raw_hist = latency_hist_raw_exprs()
        .iter()
        .enumerate()
        .map(|(i, expr)| format!("{expr} AS h{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    let rollup_hist = (0..=LATENCY_BUCKET_BOUNDS_MS.len())
        .map(|i| format!("COALESCE(total(h{i}), 0) AS h{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    let outer_hist = (0..=LATENCY_BUCKET_BOUNDS_MS.len())
        .map(|i| format!("COALESCE(total(h{i}), 0)"))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "SELECT COALESCE(total(requests), 0), COALESCE(total(succeeded), 0),
                COALESCE(total(failed), 0), COALESCE(total(prompt_tokens), 0),
                COALESCE(total(completion_tokens), 0), COALESCE(total(cost_micros), 0),
                COALESCE(total(estimated_sum), 0), COALESCE(total(streamed_sum), 0),
                COALESCE(total(failovers), 0), COALESCE(total(latency_sum_ms), 0),
                COALESCE(total(raw_requests), 0), COALESCE(total(rollup_requests), 0),
                {outer_hist},
                COALESCE(total(cache_read_input_tokens), 0),
                COALESCE(total(cache_creation_input_tokens), 0),
                COALESCE(total(ttft_sum_ms), 0),
                COALESCE(total(ttft_count), 0),
                COALESCE(total(throughput_milli_sum), 0),
                COALESCE(total(throughput_count), 0)
         FROM (
            SELECT COUNT(*) AS requests,
                   COALESCE(total(status BETWEEN 200 AND 299), 0) AS succeeded,
                   COALESCE(total(status >= 400 AND status != 499), 0) AS failed,
                   COALESCE(total(prompt_tokens), 0) AS prompt_tokens,
                   COALESCE(total(completion_tokens), 0) AS completion_tokens,
                   COALESCE(total(CASE WHEN cost_micros > 0
                                       THEN cost_micros ELSE 0 END), 0) AS cost_micros,
                   COALESCE(total(usage_estimated != 0), 0) AS estimated_sum,
                   COALESCE(total(streamed != 0), 0) AS streamed_sum,
                   COALESCE(total(failovers), 0) AS failovers,
                   COALESCE(total(MAX(latency_ms, 0)), 0) AS latency_sum_ms,
                   COUNT(*) AS raw_requests,
                   0 AS rollup_requests,
                   {raw_hist},
                   {raw_read} AS cache_read_input_tokens,
                   {raw_creation} AS cache_creation_input_tokens,
                   {raw_ttft}
            FROM usage
            UNION ALL
            SELECT COALESCE(total(requests), 0), COALESCE(total(succeeded), 0),
                   COALESCE(total(failed), 0), COALESCE(total(prompt_tokens), 0),
                   COALESCE(total(completion_tokens), 0),
                   COALESCE(total(priced_cost_micros), 0),
                   COALESCE(total(estimated_sum), 0), COALESCE(total(streamed_sum), 0),
                   COALESCE(total(failovers), 0), COALESCE(total(latency_sum_ms), 0),
                   0, COALESCE(total(requests), 0),
                   {rollup_hist},
                   {rollup_read},
                   {rollup_creation},
                   {rollup_ttft}
            FROM usage_rollup
         )"
    )
}

/// Nearest-rank percentile from a fixed-bucket histogram:
/// the upper bound of the bucket containing the rank (the
/// last bound for the overflow bucket). Same rank rule as
/// the exact [`percentile`]: `round((n - 1) * p)`,
/// zero-based.
fn hist_percentile(hist: &[u64; 24], total: u64, p: f64) -> u64 {
    hist_percentile_bounds(hist, &LATENCY_BUCKET_BOUNDS_MS, total, p)
}

fn hist_percentile_bounds(hist: &[u64], bounds: &[i64], total: u64, p: f64) -> u64 {
    if total == 0 {
        return 0;
    }
    let rank = ((total as f64 - 1.0) * p).round() as u64;
    let mut cumulative = 0u64;
    for (bucket, count) in hist.iter().enumerate() {
        cumulative = cumulative.saturating_add(*count);
        if cumulative > rank {
            let bound = bounds
                .get(bucket)
                .copied()
                .unwrap_or(bounds[bounds.len() - 1]);
            return bound.max(0) as u64;
        }
    }
    // Histogram counts sum to `total` by construction; reaching
    // here means corrupt rollup data. Report the overflow bound
    // rather than fabricating a sample.
    bounds[bounds.len() - 1] as u64
}

/// Fold-then-delete SQL for one prune batch: aggregate the batch
/// into `usage_rollup` (upserting on the day × dimension key).
/// Parameters: `?1` cutoff ts (exclusive), `?2` smallest kept id
/// (exclusive). The day is the UTC day start; the double-modulo
/// keeps even a corrupt pre-1970 `ts` in its true UTC day.
/// Positional `GROUP BY` groups NULL and `''` combo/role together.
///
/// Role and served-model cardinality are capped at the fold
/// (see [`MAX_ROLLUP_ROLES`] / [`MAX_ROLLUP_MODELS`]): the batch
/// is grouped by exact dimensions first, then values already
/// retained in the rollup — plus new values, in name order, up
/// to each cap — keep their name and every further value remaps
/// to its `__other__` bucket in an outer re-aggregation, so
/// counts/costs stay exact while the rollup key space stays
/// finite however many distinct client-supplied roles or
/// passthrough model names arrive.
fn prune_fold_sql(batch_rows: i64) -> String {
    // Saturating aggregate for the fold: `total()` (float)
    // clamped into the i64 column range, so folding absurd or
    // corrupt rows saturates the rollup instead of failing the
    // whole prune with integer overflow (which would also block
    // the delete and wedge retention forever).
    let sat = |expr: &str| {
        format!(
            "CAST(MIN(MAX(total({expr}), -9223372036854775808), \
             9223372036854775807) AS INTEGER)"
        )
    };
    // Exact saturating i64 addition for the upsert merge: plain
    // `a + b` errors on overflow in SQLite.
    let sat_add = |col: &str| {
        format!(
            "{col} = CASE \
               WHEN usage_rollup.{col} >= 0 \
                    AND excluded.{col} > 9223372036854775807 - usage_rollup.{col} \
                 THEN 9223372036854775807 \
               WHEN usage_rollup.{col} < 0 \
                    AND excluded.{col} < -9223372036854775808 - usage_rollup.{col} \
                 THEN -9223372036854775808 \
               ELSE usage_rollup.{col} + excluded.{col} END"
        )
    };
    let hist = latency_hist_raw_exprs()
        .iter()
        .enumerate()
        .map(|(i, expr)| {
            // Histogram exprs are COALESCE(total(...), 0) counts;
            // clamp them into i64 range the same way. Aliased so
            // the outer role-remap aggregation can sum them by name.
            format!(
                "CAST(MIN(MAX({expr}, -9223372036854775808), \
                 9223372036854775807) AS INTEGER) AS h{i}"
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    // Outer re-aggregation over the grouped batch (after the role
    // remap): saturating sums of the already-saturated group sums.
    let sum_cols = [
        "requests",
        "succeeded",
        "failed",
        "prompt_tokens",
        "completion_tokens",
        "cache_read_input_tokens",
        "cache_creation_input_tokens",
        "cost_micros",
        "priced_cost_micros",
        "estimated_sum",
        "estimated_rows",
        "unpriced_rows",
        "streamed_sum",
        "failovers",
        "latency_sum_ms",
        "ttft_sum_ms",
        "ttft_count",
        "throughput_milli_sum",
        "throughput_count",
    ];
    let outer_sums = sum_cols
        .iter()
        .map(|col| sat(col))
        .chain((0..=LATENCY_BUCKET_BOUNDS_MS.len()).map(|i| sat(&format!("h{i}"))))
        .collect::<Vec<_>>()
        .join(", ");
    let hist_cols = (0..=LATENCY_BUCKET_BOUNDS_MS.len())
        .map(|i| format!("h{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut updates = [
        "requests",
        "succeeded",
        "failed",
        "prompt_tokens",
        "completion_tokens",
        "cache_read_input_tokens",
        "cache_creation_input_tokens",
        "cost_micros",
        "priced_cost_micros",
        "estimated_sum",
        "estimated_rows",
        "unpriced_rows",
        "streamed_sum",
        "failovers",
        "latency_sum_ms",
        "ttft_sum_ms",
        "ttft_count",
        "throughput_milli_sum",
        "throughput_count",
    ]
    .iter()
    .map(|col| sat_add(col))
    .collect::<Vec<_>>();
    updates.extend((0..=LATENCY_BUCKET_BOUNDS_MS.len()).map(|i| sat_add(&format!("h{i}"))));
    format!(
        "WITH grouped AS (
            SELECT ts - ((ts % 86400) + 86400) % 86400 AS day,
                   provider, served_model,
                   COALESCE(combo, '') AS combo,
                   COALESCE(role, '') AS role,
                   COUNT(*) AS requests,
                   {succeeded} AS succeeded,
                   {failed} AS failed,
                   {prompt_tokens} AS prompt_tokens,
                   {completion_tokens} AS completion_tokens,
                   {cache_read_input_tokens} AS cache_read_input_tokens,
                   {cache_creation_input_tokens} AS cache_creation_input_tokens,
                   {cost_micros} AS cost_micros,
                   {priced_cost_micros} AS priced_cost_micros,
                   {estimated_sum} AS estimated_sum,
                   {estimated_rows} AS estimated_rows,
                   {unpriced_rows} AS unpriced_rows,
                   {streamed_sum} AS streamed_sum,
                   {failovers} AS failovers,
                   {latency_sum_ms} AS latency_sum_ms,
                   {ttft_sum_ms} AS ttft_sum_ms,
                   {ttft_count} AS ttft_count,
                   {throughput_milli_sum} AS throughput_milli_sum,
                   {throughput_count} AS throughput_count,
                   {hist}
            FROM usage
            WHERE id IN (SELECT id FROM usage
                         WHERE ts < ?1 AND id < ?2
                         ORDER BY ts, id LIMIT {batch_rows})
            GROUP BY 1, 2, 3, 4, 5
         ),
         existing_roles AS (
            SELECT DISTINCT role FROM usage_rollup
            WHERE role != '' AND role != '{ROLLUP_OVERFLOW_ROLE}'
         ),
         new_roles AS (
            SELECT role, ROW_NUMBER() OVER (ORDER BY role) AS rn
            FROM (SELECT DISTINCT role FROM grouped
                  WHERE role != '' AND role != '{ROLLUP_OVERFLOW_ROLE}'
                    AND role NOT IN (SELECT role FROM existing_roles))
         ),
         allowed_roles AS (
            SELECT role FROM new_roles
            WHERE rn <= MAX(0, {MAX_ROLLUP_ROLES}
                               - (SELECT COUNT(*) FROM existing_roles))
         ),
         existing_models AS (
            SELECT DISTINCT served_model FROM usage_rollup
            WHERE served_model != '' AND served_model != '{ROLLUP_OVERFLOW_MODEL}'
         ),
         new_models AS (
            SELECT served_model, ROW_NUMBER() OVER (ORDER BY served_model) AS rn
            FROM (SELECT DISTINCT served_model FROM grouped
                  WHERE served_model != ''
                    AND served_model != '{ROLLUP_OVERFLOW_MODEL}'
                    AND served_model NOT IN (SELECT served_model FROM existing_models))
         ),
         allowed_models AS (
            SELECT served_model FROM new_models
            WHERE rn <= MAX(0, {MAX_ROLLUP_MODELS}
                               - (SELECT COUNT(*) FROM existing_models))
         )
         INSERT INTO usage_rollup (
            day, provider, served_model, combo, role, requests, succeeded,
            failed, prompt_tokens, completion_tokens, cache_read_input_tokens,
            cache_creation_input_tokens, cost_micros,
            priced_cost_micros, estimated_sum, estimated_rows, unpriced_rows,
            streamed_sum, failovers, latency_sum_ms,
            ttft_sum_ms, ttft_count, throughput_milli_sum, throughput_count,
            {hist_cols})
         SELECT day, provider,
                CASE WHEN served_model = ''
                          OR served_model = '{ROLLUP_OVERFLOW_MODEL}'
                          OR served_model IN (SELECT served_model FROM existing_models)
                          OR served_model IN (SELECT served_model FROM allowed_models)
                     THEN served_model ELSE '{ROLLUP_OVERFLOW_MODEL}' END,
                combo,
                CASE WHEN role = '' OR role = '{ROLLUP_OVERFLOW_ROLE}'
                          OR role IN (SELECT role FROM existing_roles)
                          OR role IN (SELECT role FROM allowed_roles)
                     THEN role ELSE '{ROLLUP_OVERFLOW_ROLE}' END,
                {outer_sums}
         FROM grouped
         GROUP BY 1, 2, 3, 4, 5
         ON CONFLICT(day, provider, served_model, combo, role)
         DO UPDATE SET {}",
        updates.join(", "),
        succeeded = sat("status BETWEEN 200 AND 299"),
        failed = sat("status >= 400 AND status != 499"),
        prompt_tokens = sat("prompt_tokens"),
        completion_tokens = sat("completion_tokens"),
        cache_read_input_tokens = sat("cache_read_input_tokens"),
        cache_creation_input_tokens = sat("cache_creation_input_tokens"),
        cost_micros = sat("cost_micros"),
        priced_cost_micros = sat("CASE WHEN cost_micros > 0 \
                 THEN cost_micros ELSE 0 END"),
        estimated_sum = sat("usage_estimated != 0"),
        estimated_rows = sat("usage_estimated != 0"),
        unpriced_rows = sat("unpriced != 0"),
        streamed_sum = sat("streamed != 0"),
        failovers = sat("failovers"),
        latency_sum_ms = sat("MAX(latency_ms, 0)"),
        ttft_sum_ms = sat(&format!(
            "CASE WHEN {TTFT_SAMPLE_COND} THEN ttft_ms ELSE 0 END"
        )),
        ttft_count = sat(TTFT_SAMPLE_COND),
        throughput_milli_sum = sat(&format!(
            "CASE WHEN {THROUGHPUT_SAMPLE_COND} \
             THEN {THROUGHPUT_SAMPLE_MILLI_EXPR} ELSE 0 END"
        )),
        throughput_count = sat(THROUGHPUT_SAMPLE_COND),
    )
}

/// One retention prune. `retention_days <= 0` is keep-forever.
/// Otherwise the cutoff is `now - max(retention, 48h)`: the floor
/// is applied here, in the one place every caller (writer cadence,
/// explicit entry point) shares, so no configuration or skewed
/// clock can fold rows the budget/trailing aggregates still read.
/// The newest [`KEEP_NEWEST_ROWS`] rows are excluded by id — the
/// same order `recent` reads — however old they are.
///
/// Each batch is one transaction (fold, then delete the identical
/// id set; the connection mutex makes the set identical by
/// construction) and the mutex is released between batches.
fn prune_expired_usage(
    conn: &Mutex<rusqlite::Connection>,
    dirty: &AtomicBool,
    retention_days: i64,
    now_secs: i64,
    max_batches: usize,
    batch_rows: i64,
    finish: bool,
) -> BackendResult<UsagePruneReport> {
    if retention_days <= 0 {
        return Ok(UsagePruneReport::default());
    }
    let retention_secs = retention_days
        .saturating_mul(24 * 60 * 60)
        .max(RETENTION_FLOOR_SECS);
    let cutoff = now_secs.saturating_sub(retention_secs);
    let fold_sql = prune_fold_sql(batch_rows);
    let mut pruned_rows = 0u64;
    for _ in 0..max_batches {
        let deleted = {
            let mut conn = conn.lock();
            // Smallest id among the newest KEEP_NEWEST_ROWS; rows
            // at or above it are never folded. No such row means
            // the whole table is within the keep window.
            let keep_from: Option<i64> = conn
                .query_row(
                    "SELECT id FROM usage ORDER BY id DESC LIMIT 1 OFFSET ?1",
                    [KEEP_NEWEST_ROWS - 1],
                    |r| r.get(0),
                )
                .map(Some)
                .or_else(|e| match e {
                    rusqlite::Error::QueryReturnedNoRows => Ok(None),
                    other => Err(other),
                })
                .map_err(|e| BackendError::Query(e.to_string()))?;
            let Some(keep_from) = keep_from else {
                break;
            };
            let tx = conn
                .transaction()
                .map_err(|e| BackendError::Query(e.to_string()))?;
            tx.execute(&fold_sql, rusqlite::params![cutoff, keep_from])
                .map_err(|e| BackendError::Query(e.to_string()))?;
            // The folded rows' tag side rows go with them
            // (schema v10): the rollup never carries client
            // labels, so a folded row's tags are gone, and
            // the per-tag aggregate states that truncation
            // instead of silently covering less history.
            // Same id set, same transaction.
            tx.execute(
                &format!(
                    "DELETE FROM usage_tag
                     WHERE usage_id IN (SELECT id FROM usage
                                        WHERE ts < ?1 AND id < ?2
                                        ORDER BY ts, id LIMIT {batch_rows})"
                ),
                rusqlite::params![cutoff, keep_from],
            )
            .map_err(|e| BackendError::Query(e.to_string()))?;
            let deleted = tx
                .execute(
                    &format!(
                        "DELETE FROM usage
                         WHERE id IN (SELECT id FROM usage
                                      WHERE ts < ?1 AND id < ?2
                                      ORDER BY ts, id LIMIT {batch_rows})"
                    ),
                    rusqlite::params![cutoff, keep_from],
                )
                .map_err(|e| BackendError::Query(e.to_string()))?;
            tx.commit()
                .map_err(|e| BackendError::Query(e.to_string()))?;
            deleted as u64
        };
        pruned_rows += deleted;
        if deleted < batch_rows as u64 {
            break;
        }
    }
    if finish && pruned_rows > 0 {
        prune_finish(conn, dirty);
    }
    Ok(UsagePruneReport {
        pruned_rows,
        cutoff_ts: Some(cutoff),
    })
}

/// Post-prune bookkeeping once per prune check (not per
/// batch): portable mode must snapshot the folded state,
/// and freed pages go back when the database was created
/// with incremental auto-vacuum (a no-op otherwise; see
/// `open_sync`). Best-effort: the fold already committed,
/// and a vacuum hiccup must not report the prune failed.
fn prune_finish(conn: &Mutex<rusqlite::Connection>, dirty: &AtomicBool) {
    dirty.store(true, Ordering::Relaxed);
    let conn = conn.lock();
    if let Err(e) = conn.execute_batch("PRAGMA incremental_vacuum(1024)") {
        tracing::warn!("incremental_vacuum after usage prune failed: {e}");
    }
}

/// Refuse a database stamped by a newer schema, returning the
/// current `user_version`. Called before *any* mutation of the
/// file (journal-mode switch, CREATE TABLE, migration): a
/// refused open must leave a newer build's database exactly as
/// found, not half-migrated by an older build's DDL.
fn check_schema_version(conn: &rusqlite::Connection) -> BackendResult<i64> {
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .map_err(|e| BackendError::Query(e.to_string()))?;
    if version > SCHEMA_VERSION {
        return Err(BackendError::Query(format!(
            "database schema user_version {version} is newer than this build \
             supports ({SCHEMA_VERSION}); refusing to open rather than mangle it"
        )));
    }
    Ok(version)
}

/// Create any missing tables, migrate/validate what is there, then
/// create indexes. Every step propagates its error: opening a store
/// whose schema cannot accept writes must fail at open, loudly,
/// instead of coming up healthy and silently losing every row.
/// The version check runs before the CREATE TABLE batch, so a
/// newer-schema database is refused unmutated.
fn apply_schema(conn: &rusqlite::Connection) -> BackendResult<()> {
    check_schema_version(conn)?;
    conn.execute_batch(SCHEMA)
        .map_err(|e| BackendError::Query(e.to_string()))?;
    migrate_schema(conn)?;
    conn.execute_batch(SCHEMA_INDEXES)
        .map_err(|e| BackendError::Query(e.to_string()))
}

/// One column of a table, as `PRAGMA table_info` reports it.
struct ColumnInfo {
    name: String,
    declared_type: String,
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
                declared_type: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                not_null: r.get::<_, i64>(3)? != 0,
                has_default: r.get::<_, Option<String>>(4)?.is_some(),
                primary_key: r.get::<_, i64>(5)? != 0,
            })
        })
        .map_err(|e| BackendError::Query(e.to_string()))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| BackendError::Query(e.to_string()))
}

/// SQLite column affinity of a declared type, per SQLite's own
/// rules. Affinity — not the literal spelling — is what decides
/// whether this build's writes/reads behave: `VARCHAR(10)` is
/// TEXT-affinity and fine for a text column, while an
/// `INTEGER PRIMARY KEY` id rejects the text ids this build
/// inserts (rowid alias) and a TEXT-affinity rate column
/// round-trips numbers as strings the reader then rejects.
fn column_affinity(declared_type: &str) -> &'static str {
    let t = declared_type.to_ascii_uppercase();
    if t.contains("INT") {
        "INTEGER"
    } else if t.contains("CHAR") || t.contains("CLOB") || t.contains("TEXT") {
        "TEXT"
    } else if t.contains("BLOB") || t.is_empty() {
        "BLOB"
    } else if t.contains("REAL") || t.contains("FLOA") || t.contains("DOUB") {
        "REAL"
    } else {
        "NUMERIC"
    }
}

/// One table this build requires, with the columns (and their
/// affinities) and primary key its writes depend on. Validated
/// at open for *every* table — including `catalog_snapshot`,
/// whose absence from this list once let an incompatible table
/// open fine and fail only on snapshot save. `cached` /
/// `error_code` / `unpriced` and the cache-token columns are
/// deliberately absent from the usage/rollup/rates lists: they are
/// the additive migration below, so an old table lacking them is
/// repaired, while a table missing a core
/// column, carrying an unknown NOT NULL column with no default,
/// lacking the primary key the upserts conflict-target, or
/// declaring a column with the wrong affinity is incompatible
/// and refused at open with a named error.
struct TableSpec {
    name: &'static str,
    columns: &'static [(&'static str, &'static str)],
    primary_key: &'static [&'static str],
}

const REQUIRED_TABLES: &[TableSpec] = &[
    TableSpec {
        name: "providers",
        columns: &[("id", "TEXT"), ("payload", "TEXT")],
        primary_key: &["id"],
    },
    TableSpec {
        name: "combos",
        columns: &[("name", "TEXT"), ("payload", "TEXT")],
        primary_key: &["name"],
    },
    TableSpec {
        name: "aliases",
        columns: &[("alias", "TEXT"), ("target", "TEXT")],
        primary_key: &["alias"],
    },
    TableSpec {
        name: "proxies",
        columns: &[("id", "TEXT"), ("payload", "TEXT")],
        primary_key: &["id"],
    },
    TableSpec {
        name: "rates",
        columns: &[
            ("model", "TEXT"),
            ("prompt_micros", "INTEGER"),
            ("completion_micros", "INTEGER"),
        ],
        primary_key: &["model"],
    },
    TableSpec {
        name: "usage",
        columns: &[
            ("id", "INTEGER"),
            ("ts", "INTEGER"),
            ("requested_model", "TEXT"),
            ("served_model", "TEXT"),
            ("provider", "TEXT"),
            ("combo", "TEXT"),
            ("status", "INTEGER"),
            ("streamed", "INTEGER"),
            ("prompt_tokens", "INTEGER"),
            ("completion_tokens", "INTEGER"),
            ("usage_estimated", "INTEGER"),
            ("latency_ms", "INTEGER"),
            ("failovers", "INTEGER"),
            ("cost_micros", "INTEGER"),
            ("role", "TEXT"),
        ],
        primary_key: &["id"],
    },
    TableSpec {
        name: "usage_rollup",
        columns: &[
            ("day", "INTEGER"),
            ("provider", "TEXT"),
            ("served_model", "TEXT"),
            ("combo", "TEXT"),
            ("role", "TEXT"),
            ("requests", "INTEGER"),
            ("succeeded", "INTEGER"),
            ("failed", "INTEGER"),
            ("prompt_tokens", "INTEGER"),
            ("completion_tokens", "INTEGER"),
            ("cost_micros", "INTEGER"),
            ("priced_cost_micros", "INTEGER"),
            ("estimated_sum", "INTEGER"),
            ("estimated_rows", "INTEGER"),
            ("unpriced_rows", "INTEGER"),
            ("streamed_sum", "INTEGER"),
            ("failovers", "INTEGER"),
            ("latency_sum_ms", "INTEGER"),
            ("h0", "INTEGER"),
            ("h1", "INTEGER"),
            ("h2", "INTEGER"),
            ("h3", "INTEGER"),
            ("h4", "INTEGER"),
            ("h5", "INTEGER"),
            ("h6", "INTEGER"),
            ("h7", "INTEGER"),
            ("h8", "INTEGER"),
            ("h9", "INTEGER"),
            ("h10", "INTEGER"),
            ("h11", "INTEGER"),
            ("h12", "INTEGER"),
            ("h13", "INTEGER"),
            ("h14", "INTEGER"),
            ("h15", "INTEGER"),
            ("h16", "INTEGER"),
            ("h17", "INTEGER"),
            ("h18", "INTEGER"),
            ("h19", "INTEGER"),
            ("h20", "INTEGER"),
            ("h21", "INTEGER"),
            ("h22", "INTEGER"),
            ("h23", "INTEGER"),
        ],
        primary_key: &["day", "provider", "served_model", "combo", "role"],
    },
    TableSpec {
        name: "usage_tag",
        columns: &[("usage_id", "INTEGER"), ("tag", "TEXT")],
        primary_key: &["usage_id", "tag"],
    },
    TableSpec {
        name: "catalog_snapshot",
        columns: &[
            ("id", "INTEGER"),
            ("url", "TEXT"),
            ("generated_at", "INTEGER"),
            ("saved_at", "INTEGER"),
            ("payload", "TEXT"),
        ],
        primary_key: &["id"],
    },
];

/// Additive usage columns for databases created before they existed,
/// with the exact DDL the current schema declares and the affinity
/// a pre-existing column must have. Cache-token columns default to
/// 0 (old rows recorded none); explicit cache rates are nullable,
/// NULL meaning unstated (multiplier pricing), so an old rates row
/// keeps pricing exactly as it did, plus the cache multipliers.
/// One additive column: (name, DDL, required affinity).
type AdditiveColumn = (&'static str, &'static str, &'static str);

const ADDITIVE_COLUMNS: &[(&str, &[AdditiveColumn])] = &[
    (
        "usage",
        &[
            ("cached", "INTEGER NOT NULL DEFAULT 0", "INTEGER"),
            ("error_code", "TEXT", "TEXT"),
            ("unpriced", "INTEGER NOT NULL DEFAULT 0", "INTEGER"),
            (
                "cache_read_input_tokens",
                "INTEGER NOT NULL DEFAULT 0",
                "INTEGER",
            ),
            (
                "cache_creation_input_tokens",
                "INTEGER NOT NULL DEFAULT 0",
                "INTEGER",
            ),
            ("route_explanation", "TEXT", "TEXT"),
            ("operation", "TEXT NOT NULL DEFAULT 'chat'", "TEXT"),
            // Unit quantities (wave 58 batch B): nullable,
            // NULL = absent/unknown, never a stated zero.
            ("images_returned", "INTEGER", "INTEGER"),
            ("speech_input_chars", "INTEGER", "INTEGER"),
            ("transcription_millis", "INTEGER", "INTEGER"),
            ("search_units_micro", "INTEGER", "INTEGER"),
            // Request correlation id (wave 60 batch B):
            // nullable, NULL = pre-v7 row / no id recorded.
            ("request_id", "TEXT", "TEXT"),
            // Measured TTFT (wave 63 batch B): nullable,
            // NULL = unknown (non-streaming / cache / side /
            // pre-v8 row), never a stated zero.
            ("ttft_ms", "INTEGER", "INTEGER"),
            // W3C trace id (wave 71 batch B): nullable,
            // NULL = no valid inbound traceparent /
            // propagation off / pre-v9 row.
            ("trace_id", "TEXT", "TEXT"),
            // Client-stated request tags (wave 74 batch
            // B): nullable canonical JSON array, NULL =
            // untagged / pre-v10 row. The usage_tag side
            // table itself is additive CREATE TABLE IF
            // NOT EXISTS in SCHEMA.
            ("tags", "TEXT", "TEXT"),
        ],
    ),
    (
        "usage_rollup",
        &[
            (
                "cache_read_input_tokens",
                "INTEGER NOT NULL DEFAULT 0",
                "INTEGER",
            ),
            (
                "cache_creation_input_tokens",
                "INTEGER NOT NULL DEFAULT 0",
                "INTEGER",
            ),
            // Measured TTFT / decode-throughput sums (wave 63
            // batch B): folded means stay exact; pre-v8
            // rollup rows read zero samples, which is what
            // they recorded.
            ("ttft_sum_ms", "INTEGER NOT NULL DEFAULT 0", "INTEGER"),
            ("ttft_count", "INTEGER NOT NULL DEFAULT 0", "INTEGER"),
            (
                "throughput_milli_sum",
                "INTEGER NOT NULL DEFAULT 0",
                "INTEGER",
            ),
            ("throughput_count", "INTEGER NOT NULL DEFAULT 0", "INTEGER"),
        ],
    ),
    (
        "rates",
        &[
            ("cache_read_micros", "INTEGER", "INTEGER"),
            ("cache_creation_micros", "INTEGER", "INTEGER"),
            // Unit rates (wave 58 batch B): nullable, NULL =
            // unstated (unit quantity books unpriced), an
            // explicit 0 states the unit side free.
            ("image_micros", "INTEGER", "INTEGER"),
            ("speech_char_micros", "INTEGER", "INTEGER"),
            ("transcription_second_micros", "INTEGER", "INTEGER"),
            ("search_unit_micros", "INTEGER", "INTEGER"),
        ],
    ),
];

/// The additive columns for one table (empty for tables with none).
fn additive_columns(table: &str) -> &'static [AdditiveColumn] {
    ADDITIVE_COLUMNS
        .iter()
        .find(|(name, _)| *name == table)
        .map(|(_, columns)| *columns)
        .unwrap_or(&[])
}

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
/// `usage.id` must be a rowid alias: inserts omit `id` and rely on
/// SQLite assigning it, and `recent`/prune order by it. Affinity
/// and primary-key checks alone pass three traps that are *not*
/// aliases — `INT PRIMARY KEY` (only the exact type `INTEGER`
/// aliases), inline `INTEGER PRIMARY KEY DESC` (the DESC quirk),
/// and `WITHOUT ROWID` — under which inserts store NULL ids (or
/// fail NOT NULL) and recent/prune break forever. Validate the
/// exact declared type plus the DDL traps. (A table-level
/// `PRIMARY KEY (id DESC)` *is* an alias and stays accepted.)
fn validate_usage_rowid_alias(ddl: Option<&str>, columns: &[ColumnInfo]) -> BackendResult<()> {
    let reject = |why: String| {
        Err(BackendError::Query(format!(
            "incompatible database schema: `usage.id` must be declared \
             exactly `INTEGER PRIMARY KEY` (a rowid alias) in a rowid \
             table — {why}; refusing to open rather than lose writes"
        )))
    };
    let Some(id) = columns.iter().find(|c| c.name == "id") else {
        return reject("the column is missing".into());
    };
    if !id.declared_type.trim().eq_ignore_ascii_case("INTEGER") {
        return reject(format!("it is declared `{}`", id.declared_type.trim()));
    }
    let Some(ddl) = ddl else {
        return reject("the table DDL is unavailable to verify".into());
    };
    // Tokenize identifiers/keywords, dropping quoting and
    // punctuation, for the WITHOUT ROWID check.
    let tokens: Vec<String> = ddl
        .to_ascii_uppercase()
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .collect();
    if tokens
        .windows(2)
        .any(|pair| pair[0] == "WITHOUT" && pair[1] == "ROWID")
    {
        return reject("the table is WITHOUT ROWID".into());
    }
    // Inline DESC on the id column definition: split the column
    // list at top-level commas and inspect the `id` segment.
    if let (Some(open), Some(close)) = (ddl.find('('), ddl.rfind(')')) {
        if open < close {
            let mut depth = 0i32;
            let mut segment = String::new();
            let mut segments = Vec::new();
            for c in ddl[open + 1..close].chars() {
                match c {
                    '(' => {
                        depth += 1;
                        segment.push(c);
                    }
                    ')' => {
                        depth -= 1;
                        segment.push(c);
                    }
                    ',' if depth == 0 => segments.push(std::mem::take(&mut segment)),
                    _ => segment.push(c),
                }
            }
            segments.push(segment);
            for segment in segments {
                let seg_tokens: Vec<String> = segment
                    .to_ascii_uppercase()
                    .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .filter(|t| !t.is_empty())
                    .map(str::to_string)
                    .collect();
                if seg_tokens.first().is_some_and(|t| t == "ID")
                    && seg_tokens.iter().any(|t| t == "DESC")
                {
                    return reject("it is declared with DESC".into());
                }
            }
        }
    }
    Ok(())
}

fn migrate_schema(conn: &rusqlite::Connection) -> BackendResult<()> {
    let version = check_schema_version(conn)?;

    for spec in REQUIRED_TABLES {
        let table = spec.name;
        // A view (or index/trigger) squatting on the table name:
        // CREATE TABLE IF NOT EXISTS no-ops over it and every
        // write then fails. Name it at open instead.
        let (object_type, object_sql): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT type, sql FROM sqlite_master WHERE name = ?1",
                [table],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map(|(ty, sql)| (Some(ty), sql))
            .or_else(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => Ok((None, None)),
                other => Err(other),
            })
            .map_err(|e| BackendError::Query(e.to_string()))?;
        match object_type.as_deref() {
            Some("table") => {}
            Some(other) => {
                return Err(BackendError::Query(format!(
                    "incompatible database schema: `{table}` is a {other}, \
                     not a table; refusing to open rather than lose writes"
                )));
            }
            None => {
                return Err(BackendError::Query(format!(
                    "incompatible database schema: table `{table}` is missing; \
                     refusing to open rather than lose writes"
                )));
            }
        }
        let columns = table_columns(conn, table)?;
        let missing: Vec<&str> = spec
            .columns
            .iter()
            .map(|(col, _)| *col)
            .filter(|col| !columns.iter().any(|c| c.name == *col))
            .collect();
        if !missing.is_empty() {
            return Err(BackendError::Query(format!(
                "incompatible database schema: table `{table}` is missing \
                 column(s) {}; refusing to open rather than lose writes",
                missing.join(", ")
            )));
        }
        // Affinity of every required column (and of the additive
        // columns when they already exist).
        let mut expected: Vec<(&str, &str)> = spec.columns.to_vec();
        expected.extend(
            additive_columns(table)
                .iter()
                .map(|(col, _, affinity)| (*col, *affinity)),
        );
        for (col, affinity) in &expected {
            if let Some(found) = columns.iter().find(|c| c.name == *col) {
                let actual = column_affinity(&found.declared_type);
                if actual != *affinity {
                    return Err(BackendError::Query(format!(
                        "incompatible database schema: column `{table}.{col}` \
                         has {} affinity (declared `{}`), this build requires \
                         {affinity}; refusing to open rather than lose writes",
                        actual, found.declared_type
                    )));
                }
            }
        }
        // The primary key the upserts conflict-target (and, for
        // usage/catalog, the row identity) must be exactly the
        // expected one: a missing key makes every
        // ON CONFLICT upsert fail at write time.
        let mut actual_pk: Vec<&str> = columns
            .iter()
            .filter(|c| c.primary_key)
            .map(|c| c.name.as_str())
            .collect();
        actual_pk.sort_unstable();
        let mut expected_pk: Vec<&str> = spec.primary_key.to_vec();
        expected_pk.sort_unstable();
        if actual_pk != expected_pk {
            return Err(BackendError::Query(format!(
                "incompatible database schema: table `{table}` primary key \
                 is ({}), this build requires ({}); refusing to open \
                 rather than lose writes",
                actual_pk.join(", "),
                expected_pk.join(", ")
            )));
        }
        if table == "usage" {
            validate_usage_rowid_alias(object_sql.as_deref(), &columns)?;
        }
        // An unknown NOT NULL column with no default (e.g. from a
        // newer schema sharing this file) would reject every
        // insert this build makes into this table; refuse
        // instead of losing rows. Checked for every table, not
        // just usage.
        let known = |name: &str| {
            spec.columns.iter().any(|(col, _)| *col == name)
                || additive_columns(table)
                    .iter()
                    .any(|(col, _, _)| *col == name)
        };
        for col in &columns {
            if !known(&col.name) && col.not_null && !col.has_default && !col.primary_key {
                return Err(BackendError::Query(format!(
                    "incompatible database schema: table `{table}` has unknown \
                     NOT NULL column `{}` with no default; refusing to open \
                     rather than lose writes",
                    col.name
                )));
            }
        }
    }

    for (table, columns) in ADDITIVE_COLUMNS {
        let existing = table_columns(conn, table)?;
        for (col, ddl, _) in *columns {
            if existing.iter().any(|c| c.name == *col) {
                continue;
            }
            match conn.execute(&format!("ALTER TABLE {table} ADD COLUMN {col} {ddl}"), []) {
                Ok(_) => {}
                // A concurrent opener added it between the check and
                // the ALTER: the column exists, which is all we
                // need. Every other failure is real and propagates.
                Err(e) if e.to_string().contains("duplicate column") => {}
                Err(e) => return Err(BackendError::Query(e.to_string())),
            }
        }
    }

    if version < 1 {
        // The unpriced backfill runs exactly once, on the way to
        // version 1: re-running it at a later version would flip
        // rows that carry the exact flag from pricing time (a
        // stated-free row looks identical to a pre-stamp unpriced
        // one). Gated on the stamp, not on the column existing, so
        // a crash between ALTER and UPDATE is retried.
        conn.execute(
            "UPDATE usage SET unpriced = 1
             WHERE cached = 0 AND cost_micros = 0
               AND (prompt_tokens > 0 OR completion_tokens > 0)",
            [],
        )
        .map_err(|e| BackendError::Query(e.to_string()))?;
    }
    if version < 2 {
        // Version 2: the rollup table itself is created by SCHEMA
        // (additive, empty — no row moves at migration time; the
        // writer's first prune folds what has expired). Drop the
        // per-dimension indexes no query used; the covering
        // `(ts, cost_micros)` index is created by SCHEMA_INDEXES
        // right after this returns. Dropping an index is not data
        // loss, and IF EXISTS keeps a partial earlier attempt
        // retryable.
        conn.execute_batch(
            "DROP INDEX IF EXISTS idx_usage_ts;
             DROP INDEX IF EXISTS idx_usage_provider;
             DROP INDEX IF EXISTS idx_usage_model;
             DROP INDEX IF EXISTS idx_usage_role;",
        )
        .map_err(|e| BackendError::Query(e.to_string()))?;
    }
    if version < SCHEMA_VERSION {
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

/// Insert one usage row, marking the store dirty *after* the
/// commit. The enqueue-side marks in `append`/`record_usage` are
/// not sufficient for portable mode: `flush_to_disk` clears dirty
/// before its backup, so a row inserted after that snapshot was
/// taken would never be re-snapshotted unless the insert itself
/// re-marks dirty. A failed insert does not mark — the drop is
/// surfaced through [`WriterHealth`] instead.
fn write_usage(
    conn: &Arc<Mutex<rusqlite::Connection>>,
    dirty: &AtomicBool,
    record: &UsageRecord,
) -> BackendResult<()> {
    // Test-only panic injection for the writer-containment
    // regression test; compiled out of shipped builds.
    #[cfg(test)]
    if record.requested_model == "__vibe_test_panic__" {
        panic!("injected writer panic (test hook)");
    }
    // Canonical tag set at the storage boundary: a
    // corrupt/foreign set stores NULL (untagged) with no
    // side rows, never unbounded lookup keys.
    let tags = crate::types::canonical_request_tags(&record.tags);
    // Serializing a Vec<String> cannot fail in practice;
    // if it ever did, the row stores untagged with no
    // side rows rather than a JSON column disagreeing
    // with the side table.
    let (tags, tags_json) = match tags {
        Some(tags) => match serde_json::to_string(&tags) {
            Ok(json) => (Some(tags), Some(json)),
            Err(_) => (None, None),
        },
        None => (None, None),
    };
    let mut c = conn.lock();
    // One transaction for the row and its tag side rows:
    // the JSON column and the side table can never
    // disagree about a committed row.
    let tx = c
        .transaction()
        .map_err(|e| BackendError::Query(e.to_string()))?;
    tx.execute(
        "INSERT INTO usage (ts, requested_model, served_model, provider, combo, status,
                            streamed, prompt_tokens, completion_tokens, usage_estimated,
                            latency_ms, failovers, cost_micros, role, cached, error_code, unpriced,
                            cache_read_input_tokens, cache_creation_input_tokens,
                            route_explanation, operation,
                            images_returned, speech_input_chars,
                            transcription_millis, search_units_micro, request_id, ttft_ms,
                            trace_id, tags)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27,?28,?29)",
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
            i64::try_from(record.latency.as_millis()).unwrap_or(i64::MAX),
            record.failovers as i64,
            saturating_i64(record.cost_micros),
            record.role,
            record.cached as i64,
            record.error_code,
            record.unpriced as i64,
            record.cache_read_input_tokens as i64,
            record.cache_creation_input_tokens as i64,
            // Byte cap enforced at the storage boundary too: an
            // over-cap value stores NULL, never a truncated
            // (invalid-JSON) prefix.
            crate::types::capped_route_explanation(&record.route_explanation),
            // An empty operation is no operation stated: store
            // the chat default rather than a blank surface.
            if record.operation.trim().is_empty() {
                "chat"
            } else {
                record.operation.as_str()
            },
            // NULL = quantity absent/unknown, never zero.
            record.images_returned.map(i64::from),
            record.speech_input_chars.map(i64::from),
            record.transcription_millis.map(saturating_i64),
            record.search_units_micro.map(saturating_i64),
            // Only a well-formed server id is stored; anything
            // else is NULL, never an unbounded lookup key.
            crate::types::capped_request_id(&record.request_id),
            // NULL = TTFT unknown, never zero.
            record.ttft_ms.map(saturating_i64),
            // Only a well-formed trace id is stored; anything
            // else is NULL, never an unbounded lookup key.
            crate::types::capped_trace_id(&record.trace_id),
            // Canonical JSON array, or NULL when untagged.
            tags_json,
        ],
    )
    .map_err(|e| BackendError::Query(e.to_string()))?;
    if let Some(tags) = &tags {
        let usage_id = tx.last_insert_rowid();
        for tag in tags {
            tx.execute(
                "INSERT INTO usage_tag (usage_id, tag) VALUES (?1, ?2)",
                rusqlite::params![usage_id, tag],
            )
            .map_err(|e| BackendError::Query(e.to_string()))?;
        }
    }
    tx.commit()
        .map_err(|e| BackendError::Query(e.to_string()))?;
    dirty.store(true, Ordering::Relaxed);
    Ok(())
}

fn row_to_stored(r: &rusqlite::Row<'_>) -> rusqlite::Result<StoredUsage> {
    let ts_secs: i64 = r.get(1)?;
    let record = UsageRecord {
        requested_model: r.get(2)?,
        served_model: r.get(3)?,
        provider: r.get(4)?,
        combo: r.get(5)?,
        // Clamp corrupt stored values instead of wrapping them
        // through `as` casts (a negative latency/cost used to
        // read back as an astronomically huge unsigned figure).
        status: r.get::<_, i64>(6)?.clamp(0, u16::MAX as i64) as u16,
        streamed: r.get::<_, i64>(7)? != 0,
        prompt_tokens: r.get::<_, i64>(8)?.clamp(0, u32::MAX as i64) as u32,
        completion_tokens: r.get::<_, i64>(9)?.clamp(0, u32::MAX as i64) as u32,
        usage_estimated: r.get::<_, i64>(10)? != 0,
        // Pricing input only; the persisted verdict is the
        // `unpriced` column below.
        usage_unreadable: false,
        latency: Duration::from_millis(clamped_u64(r.get::<_, i64>(11)?)),
        failovers: r.get::<_, i64>(12)?.clamp(0, u32::MAX as i64) as u32,
        cost_micros: clamped_u64(r.get::<_, i64>(13)?),
        ts: ts_secs,
        role: r.get(14).ok(),
        cached: r.get::<_, i64>(15).unwrap_or(0) != 0,
        error_code: r.get(16).ok().flatten(),
        unpriced: r.get::<_, i64>(17).unwrap_or(0) != 0,
        cache_read_input_tokens: r.get::<_, i64>(18).unwrap_or(0).clamp(0, u32::MAX as i64) as u32,
        cache_creation_input_tokens: r.get::<_, i64>(19).unwrap_or(0).clamp(0, u32::MAX as i64)
            as u32,
        // NULL (pre-v4 rows, cache hits, disconnects) and an
        // over-cap stored value both read as no explanation.
        route_explanation: r
            .get::<_, Option<String>>(20)
            .ok()
            .flatten()
            .filter(|v| v.len() <= crate::types::MAX_ROUTE_EXPLANATION_BYTES),
        // Pre-v5 rows migrate in as 'chat' (the column
        // default); a NULL/blank corrupt value reads the
        // same, never an empty surface name.
        operation: r
            .get::<_, Option<String>>(21)
            .ok()
            .flatten()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "chat".to_string()),
        // NULL (pre-v6 rows, surfaces with no unit billing,
        // absent quantity) reads absent; a corrupt negative
        // quantity is absent too, never a negative bill.
        images_returned: r
            .get::<_, Option<i64>>(22)
            .ok()
            .flatten()
            .and_then(|v| u32::try_from(v).ok()),
        speech_input_chars: r
            .get::<_, Option<i64>>(23)
            .ok()
            .flatten()
            .and_then(|v| u32::try_from(v).ok()),
        transcription_millis: r
            .get::<_, Option<i64>>(24)
            .ok()
            .flatten()
            .and_then(|v| u64::try_from(v).ok()),
        search_units_micro: r
            .get::<_, Option<i64>>(25)
            .ok()
            .flatten()
            .and_then(|v| u64::try_from(v).ok()),
        // NULL (pre-v7 rows) and a corrupt/foreign stored
        // value both read as no correlation id.
        request_id: r
            .get::<_, Option<String>>(26)
            .ok()
            .flatten()
            .filter(|v| crate::types::is_valid_request_id(v)),
        // NULL (pre-v8 rows, non-streaming, cache hits) and a
        // corrupt negative both read as unknown TTFT.
        ttft_ms: r
            .get::<_, Option<i64>>(27)
            .ok()
            .flatten()
            .and_then(|v| u64::try_from(v).ok()),
        // NULL (pre-v9 rows, untraced requests) and a
        // corrupt/foreign stored value both read as no
        // trace id.
        trace_id: r
            .get::<_, Option<String>>(28)
            .ok()
            .flatten()
            .filter(|v| crate::types::is_valid_trace_id(v)),
        // NULL (pre-v10 rows, untagged requests) and a
        // corrupt/foreign stored value (not a JSON array
        // of well-formed tags within the cap) both read
        // as untagged, never as a partial label set.
        tags: r
            .get::<_, Option<String>>(29)
            .ok()
            .flatten()
            .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
            .and_then(|tags| crate::types::canonical_request_tags(&Some(tags))),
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

    /// Wave 78 batch C: a corrupt database error names the
    /// file, so the operator knows which path is broken
    /// (the raw rusqlite message names none).
    #[test]
    fn corrupt_database_error_names_the_file() {
        let (path, dir) = temp_db("corrupt");
        std::fs::write(&path, b"this is not a sqlite database at all........").unwrap();
        let err = SqliteStore::open_sync(&path)
            .err()
            .expect("corrupt db fails");
        assert!(
            err.to_string().contains(&path),
            "error must name {path}: {err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Readiness ping (wave 62 batch B): a live store
    /// answers; it is a `SELECT 1` plus writer liveness,
    /// never a scan or a write, so repeated pings leave
    /// the store untouched.
    #[tokio::test]
    async fn ping_answers_on_live_store() {
        let store = SqliteStore::open_sync(":memory:").unwrap();
        store.ping().await.expect("live store pings");
        store.ping().await.expect("ping is repeatable");
        assert_eq!(store.totals().unwrap().requests, 0, "ping wrote nothing");
    }

    /// Wave 104 batch B: catalog/evidence snapshot
    /// load/save/delete awaited the blocking pool
    /// unbounded, so a wedged connection-mutex holder
    /// stalled the catalog sync loop before its first
    /// fetch and held the non-fatal evidence seed (and
    /// startup with it) forever. Each call now answers
    /// a named timeout at the snapshot bound; the
    /// detached task may still land, which the
    /// idempotent callers tolerate.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn snapshot_storage_calls_bounded_behind_wedged_lock_wave104() {
        let mut store = SqliteStore::open_sync(":memory:").unwrap();
        store.snapshot_storage_timeout = Duration::from_millis(100);
        let store = Arc::new(store);
        let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let conn = store.conn.clone();
        let holder = std::thread::spawn(move || {
            let _guard = conn.lock();
            held_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        held_rx.recv().unwrap();
        let catalog = CatalogSnapshot {
            url: "https://example.invalid/catalog.json".into(),
            generated_at: None,
            saved_at: 1,
            payload: "{}".into(),
        };
        let evidence = EvidenceSnapshot {
            saved_at: 1,
            payload: "{}".into(),
        };
        for (what, result) in [
            (
                "catalog load",
                tokio::time::timeout(Duration::from_secs(2), store.get_catalog_snapshot())
                    .await
                    .expect("catalog load bounded")
                    .map(|_| ()),
            ),
            (
                "catalog save",
                tokio::time::timeout(
                    Duration::from_secs(2),
                    store.save_catalog_snapshot(&catalog),
                )
                .await
                .expect("catalog save bounded"),
            ),
            (
                "catalog delete",
                tokio::time::timeout(Duration::from_secs(2), store.delete_catalog_snapshot())
                    .await
                    .expect("catalog delete bounded"),
            ),
            // Evidence load/save skip a contended lock
            // instead of timing out since wave 107 batch
            // B; covered by
            // evidence_snapshot_save_load_skip_contended_lock_wave107.
        ] {
            let err = result.expect_err(&format!("{what} must time out behind the wedged lock"));
            assert!(
                err.to_string().contains("timed out"),
                "{what} names the timeout: {err}"
            );
        }
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        // Recovery: the same calls succeed once the lock frees.
        store
            .save_catalog_snapshot(&catalog)
            .await
            .expect("catalog save recovers");
        assert!(store.get_catalog_snapshot().await.unwrap().is_some());
        store
            .save_evidence_snapshot(&evidence)
            .await
            .expect("evidence save recovers");
        assert!(store.get_evidence_snapshot().await.unwrap().is_some());
    }

    /// Wave 107 batch B (live 2026-12-25 10:15 Tehran:
    /// assignment payload compute 7.777s/16.889s under
    /// saturation, evidence snapshot save timed out
    /// 10s behind a wedged storage lock): the evidence
    /// seed save/load are best-effort, yet they queued
    /// a blocking-pool task behind the connection
    /// mutex for the full snapshot bound, then landed
    /// a late upsert holding the mutex beside the
    /// scans/flushes the payload was already waiting
    /// on. A contended evidence save/load now skips
    /// promptly (try-lock): no queued task, no late
    /// write, the next throttle window / cold scan
    /// covers it exactly as a missing seed always did.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn evidence_snapshot_save_load_skip_contended_lock_wave107() {
        let store = Arc::new(SqliteStore::open_sync(":memory:").unwrap());
        let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let conn = store.conn.clone();
        let holder = std::thread::spawn(move || {
            let _guard = conn.lock();
            held_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        held_rx.recv().unwrap();
        let evidence = EvidenceSnapshot {
            saved_at: 1,
            payload: "{}".into(),
        };
        let started = std::time::Instant::now();
        let saved = tokio::time::timeout(
            Duration::from_secs(2),
            store.save_evidence_snapshot(&evidence),
        )
        .await
        .expect("contended evidence save answers promptly");
        assert!(
            saved.is_ok(),
            "contended evidence save skips, not errors: {saved:?}"
        );
        let loaded = tokio::time::timeout(Duration::from_secs(2), store.get_evidence_snapshot())
            .await
            .expect("contended evidence load answers promptly");
        assert_eq!(
            loaded.expect("contended evidence load skips"),
            None,
            "contended evidence load seeds nothing"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "skip is prompt, not the snapshot bound: {:?}",
            started.elapsed()
        );
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            store.get_evidence_snapshot().await.unwrap(),
            None,
            "skipped save queued no late upsert behind the wedge"
        );
        // Recovery: an uncontended save/load lands.
        store
            .save_evidence_snapshot(&evidence)
            .await
            .expect("evidence save recovers");
        assert_eq!(store.get_evidence_snapshot().await.unwrap(), Some(evidence));
    }

    /// Wave 113 batch B: the evidence seed save spawns
    /// off the payload path (serialize on a dedicated
    /// thread, then this upsert), throttled to one
    /// claim per minute. A save wedged in
    /// serialization past the throttle window let the
    /// next claim's fresher seed land first, and the
    /// obsolete save then overwrote it with its older
    /// payload — a restart seeded evidence older than
    /// the freshest save the process had already made
    /// (the wave-112 superseded measured-stats feed
    /// shape, on the persisted seed). An upsert whose
    /// `saved_at` predates the standing row now skips;
    /// an equal stamp (the same claim retrying) still
    /// lands.
    #[tokio::test]
    async fn evidence_snapshot_older_save_never_overwrites_newer_wave113() {
        let store = SqliteStore::open_sync(":memory:").unwrap();
        let newer = EvidenceSnapshot {
            saved_at: 1_700_000_200,
            payload: "{\"v\":1,\"proven\":[\"fresh\"]}".to_string(),
        };
        store.save_evidence_snapshot(&newer).await.unwrap();
        let older = EvidenceSnapshot {
            saved_at: 1_700_000_100,
            payload: "{\"v\":1,\"proven\":[]}".to_string(),
        };
        store
            .save_evidence_snapshot(&older)
            .await
            .expect("superseded save skips, not errors");
        assert_eq!(
            store.get_evidence_snapshot().await.unwrap(),
            Some(newer.clone()),
            "obsolete seed must not overwrite the fresher standing row"
        );
        // Equal stamp: the same claim's retry lands.
        let retry = EvidenceSnapshot {
            saved_at: newer.saved_at,
            payload: "{\"v\":1,\"proven\":[\"retry\"]}".to_string(),
        };
        store.save_evidence_snapshot(&retry).await.unwrap();
        assert_eq!(store.get_evidence_snapshot().await.unwrap(), Some(retry));
    }

    /// Wave 108 batch B: catalog snapshot save/delete
    /// timed out at the caller bound (wave 104) but the
    /// detached blocking task stayed queued on the
    /// connection mutex and landed late. The catalog
    /// loop is sequential only until a timeout breaks
    /// the sequence: a late delete could erase the
    /// newer snapshot the next sync saved, and a late
    /// save could overwrite it with the stale payload
    /// (resurrecting delisted providers on restart).
    /// The lock wait is now bounded inside the task
    /// (half the caller bound, so normal scan
    /// contention is still waited out) and a wedged
    /// lock errors without queueing a late write; the
    /// loop retries next sync exactly as on any save
    /// error. Load shares the discipline: no queued
    /// reader materializing the payload beside the
    /// scans after the caller gave up.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn catalog_snapshot_no_late_write_behind_wedged_lock_wave108() {
        let mut store = SqliteStore::open_sync(":memory:").unwrap();
        store.snapshot_storage_timeout = Duration::from_millis(200);
        let store = Arc::new(store);
        let catalog = CatalogSnapshot {
            url: "https://example.invalid/catalog.json".into(),
            generated_at: None,
            saved_at: 1,
            payload: "{}".into(),
        };
        let wedge = |store: &Arc<SqliteStore>| {
            let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            let conn = store.conn.clone();
            let holder = std::thread::spawn(move || {
                let _guard = conn.lock();
                held_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            });
            held_rx.recv().unwrap();
            (release_tx, holder)
        };
        // Save behind the wedge errors and queues nothing.
        let (release_tx, holder) = wedge(&store);
        let saved = tokio::time::timeout(
            Duration::from_secs(2),
            store.save_catalog_snapshot(&catalog),
        )
        .await
        .expect("wedged catalog save answers at its bound");
        assert!(saved.is_err(), "wedged catalog save errors: {saved:?}");
        let loaded = tokio::time::timeout(Duration::from_secs(2), store.get_catalog_snapshot())
            .await
            .expect("wedged catalog load answers at its bound");
        assert!(loaded.is_err(), "wedged catalog load errors: {loaded:?}");
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(
            store.get_catalog_snapshot().await.unwrap(),
            None,
            "timed-out save queued no late upsert behind the wedge"
        );
        // Delete behind the wedge errors and queues nothing:
        // the standing snapshot survives the release.
        store
            .save_catalog_snapshot(&catalog)
            .await
            .expect("catalog save lands uncontended");
        let (release_tx, holder) = wedge(&store);
        let deleted = tokio::time::timeout(Duration::from_secs(2), store.delete_catalog_snapshot())
            .await
            .expect("wedged catalog delete answers at its bound");
        assert!(
            deleted.is_err(),
            "wedged catalog delete errors: {deleted:?}"
        );
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(
            store.get_catalog_snapshot().await.unwrap(),
            Some(catalog),
            "timed-out delete queued no late delete behind the wedge"
        );
    }

    /// Wave 117 batch B: the wave-108 lock-wait bound
    /// stops a catalog save/delete queued behind a
    /// wedged holder from landing late, but a task
    /// that acquires the connection and then stalls
    /// inside the SQLite execute itself (wedged disk)
    /// still lands after the caller bound, by which
    /// time the catalog loop has moved on and a newer
    /// sync may have saved a fresher snapshot. The
    /// late save overwrote it with the stale payload
    /// and the late delete erased it, so a restart
    /// replayed delisted providers or started empty
    /// despite a fresh snapshot having landed. Like
    /// the wave-113 evidence seed, an upsert older
    /// than the standing row now skips whole, and a
    /// delete only removes a row saved no later than
    /// the delete claim; an equal stamp still lands.
    #[tokio::test]
    async fn catalog_snapshot_late_save_delete_never_clobber_newer_wave117() {
        let store = SqliteStore::open_sync(":memory:").unwrap();
        let newer = CatalogSnapshot {
            url: "https://example.invalid/catalog.json".into(),
            generated_at: Some(1_700_000_200),
            saved_at: 1_700_000_200,
            payload: "{\"fresh\":true}".into(),
        };
        store.save_catalog_snapshot(&newer).await.unwrap();
        let older = CatalogSnapshot {
            saved_at: 1_700_000_100,
            payload: "{\"fresh\":false}".into(),
            ..newer.clone()
        };
        store
            .save_catalog_snapshot(&older)
            .await
            .expect("superseded save skips, not errors");
        assert_eq!(
            store.get_catalog_snapshot().await.unwrap(),
            Some(newer.clone()),
            "late older save must not overwrite the fresher standing row"
        );
        // Equal stamp: a same-second re-save still lands.
        let retry = CatalogSnapshot {
            payload: "{\"fresh\":\"retry\"}".into(),
            ..newer.clone()
        };
        store.save_catalog_snapshot(&retry).await.unwrap();
        assert_eq!(store.get_catalog_snapshot().await.unwrap(), Some(retry));
        // A delete claimed before a fresher save landed
        // must not erase that save: a row stamped after
        // the delete claim survives it.
        let future = CatalogSnapshot {
            saved_at: now_secs() + 3600,
            payload: "{\"fresh\":\"future\"}".into(),
            ..newer.clone()
        };
        store.save_catalog_snapshot(&future).await.unwrap();
        store
            .delete_catalog_snapshot()
            .await
            .expect("superseded delete skips, not errors");
        assert_eq!(
            store.get_catalog_snapshot().await.unwrap(),
            Some(future),
            "late delete must not erase a snapshot saved after its claim"
        );
    }

    /// Wave 151 batch B: the internal connection-mutex
    /// waits are deadline-bounded (waves 104/108/109/110),
    /// but once a task held the mutex its SQLite execute
    /// busy-waited the fixed 5s `BUSY_TIMEOUT` against an
    /// external write lock, whatever the caller bound
    /// was. The evidence seed's caller bound is 2s, so an
    /// external lock released at 3s landed the upsert a
    /// second after its caller timed out, holding the
    /// connection mutex beside the assignment scans the
    /// whole time — the exact late-write/mutex-hold shape
    /// wave 107 closed for the internal lock. Catalog
    /// snapshot and async CRUD had the same shape at
    /// their caller-boundary (lock wait + fixed busy
    /// wait + overhead past the caller bound, write
    /// landing after the caller gave up unpublished).
    /// The busy wait now spends only the budget
    /// remaining to the caller deadline. Shrunk timeouts
    /// keep the test fast; the external lock releases
    /// well past every caller bound and inside the old
    /// fixed busy wait, so a late landing is observable.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn external_lock_busy_wait_bounded_by_caller_deadline_wave151() {
        let (path, dir) = temp_db("wave151-external-lock");
        let mut store = SqliteStore::open_sync(&path).unwrap();
        store.snapshot_storage_timeout = Duration::from_millis(200);
        store.crud_storage_timeout = Duration::from_millis(200);
        let store = Arc::new(store);
        // Hold an external write lock, releasing it after
        // 600ms: past the evidence/catalog caller bound
        // (200ms) and the CRUD caller bound (300ms),
        // inside the old fixed 5s busy wait.
        let lock_externally = |path: &str| {
            let locker = rusqlite::Connection::open(path).unwrap();
            locker.execute_batch("BEGIN IMMEDIATE").unwrap();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(600));
                locker.execute_batch("ROLLBACK").unwrap();
            })
        };
        // Evidence save: best-effort seed, caller bound
        // 200ms here (2s in production).
        let releaser = lock_externally(&path);
        let started = std::time::Instant::now();
        let saved = store
            .save_evidence_snapshot(&EvidenceSnapshot {
                saved_at: 1,
                payload: "{}".into(),
            })
            .await;
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "evidence save answers at its caller bound, not the busy wait: {:?}",
            started.elapsed()
        );
        assert!(
            saved.is_err(),
            "externally locked evidence save errors: {saved:?}"
        );
        releaser.join().unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(
            store.get_evidence_snapshot().await.unwrap(),
            None,
            "evidence save landed no late upsert after its caller gave up"
        );
        // Catalog snapshot save: lock wait half the caller
        // bound, busy wait the remaining budget.
        let releaser = lock_externally(&path);
        let started = std::time::Instant::now();
        let saved = store
            .save_catalog_snapshot(&CatalogSnapshot {
                url: "https://example.invalid/catalog.json".into(),
                generated_at: None,
                saved_at: 1,
                payload: "{}".into(),
            })
            .await;
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "catalog save answers at its caller bound: {:?}",
            started.elapsed()
        );
        assert!(
            saved.is_err(),
            "externally locked catalog save errors: {saved:?}"
        );
        releaser.join().unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(
            store.get_catalog_snapshot().await.unwrap(),
            None,
            "catalog save landed no late upsert after its caller gave up"
        );
        // Async CRUD save: caller bound is the lock bound
        // plus half as execution grace (300ms here).
        let releaser = lock_externally(&path);
        let started = std::time::Instant::now();
        let saved = store.save_alias("fast", "p/m").await;
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "alias save answers at its caller bound: {:?}",
            started.elapsed()
        );
        assert!(
            saved.is_err(),
            "externally locked alias save errors: {saved:?}"
        );
        releaser.join().unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(
            store.get_aliases().await.unwrap().is_empty(),
            "alias save landed no late write after its caller gave up"
        );
        // The shared connection's busy timeout is restored:
        // an uncontended save lands normally afterwards.
        store.save_alias("fast", "p/m").await.unwrap();
        assert_eq!(store.get_aliases().await.unwrap().len(), 1);
        drop(store);
        std::fs::remove_dir_all(dir).ok();
    }

    /// Wave 152 batch B: wave 151 capped the external
    /// busy wait for evidence/catalog/CRUD, but the
    /// deadline-carrying usage scans kept the fixed 5s
    /// wait (the wave-151 residual). Their deadline
    /// bounded only the internal mutex wait, so under
    /// an external EXCLUSIVE lock in the supported
    /// rollback-journal fallback (WAL did not take
    /// effect; WAL readers themselves never block) a
    /// recent/export scan whose caller bound
    /// was 10s - or a totals/daily/flight scan at its
    /// flight deadline - busy-waited past that bound
    /// holding the connection mutex and, for
    /// recent/export, the one-scan permit, then landed
    /// obsolete beside fresh work. Every scan now
    /// spends only the budget remaining to its
    /// deadline. The lock releases at 600ms, past the
    /// 200ms scan deadlines here and inside the old
    /// fixed wait, so a late landing is observable.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn external_lock_usage_scan_busy_wait_bounded_wave152() {
        let (path, dir) = temp_db("wave152-external-lock-scans");
        let mut store = SqliteStore::open_sync(&path).unwrap();
        // WAL readers never block behind a writer, so
        // the blocking shape is the supported
        // rollback-journal fallback (journal_mode=WAL
        // did not take effect - a filesystem without
        // shared-memory support; open warns and serves
        // anyway). Drop the ping connection and switch
        // the journal to DELETE to stand in that state.
        store.ping_conn = None;
        {
            let conn = store.conn.lock();
            let mode: String = conn
                .pragma_update_and_check(None, "journal_mode", "DELETE", |r| r.get(0))
                .unwrap();
            assert_eq!(mode, "delete", "rollback-journal fallback stands");
        }
        let store = Arc::new(store);
        let lock_externally = |path: &str| {
            let locker = rusqlite::Connection::open(path).unwrap();
            locker.execute_batch("BEGIN EXCLUSIVE").unwrap();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(600));
                locker.execute_batch("ROLLBACK").unwrap();
            })
        };
        // Synchronous scans (recent/export/totals/daily
        // and their lookup twins share the shape).
        for what in [
            "recent",
            "recent_by_request_id",
            "recent_by_trace_id",
            "recent_by_tags",
            "export",
            "export_folded",
            "totals",
            "daily",
        ] {
            let releaser = lock_externally(&path);
            let scan_store = store.clone();
            let started = std::time::Instant::now();
            let scan = std::thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_millis(200);
                match what {
                    "recent" => scan_store.recent_by(10, deadline).map(|_| ()),
                    "recent_by_request_id" => scan_store
                        .recent_by_request_id_by(
                            "vr_0123456789abcdef0123456789abcdef",
                            10,
                            deadline,
                        )
                        .map(|_| ()),
                    "recent_by_trace_id" => scan_store
                        .recent_by_trace_id_by("0123456789abcdef0123456789abcdef", 10, deadline)
                        .map(|_| ()),
                    "recent_by_tags" => scan_store
                        .recent_by_tags_by(&["wave152".to_string()], 10, deadline)
                        .map(|_| ()),
                    "export" => scan_store
                        .export_range_by(None, None, 10, deadline)
                        .map(|_| ()),
                    "export_folded" => scan_store
                        .export_folded_in_range_by(None, None, deadline)
                        .map(|_| ()),
                    "totals" => scan_store.totals_by(deadline).map(|_| ()),
                    _ => scan_store.daily_usage_by(0, 86_400, deadline).map(|_| ()),
                }
            });
            let result = scan.join().unwrap();
            assert!(
                started.elapsed() < Duration::from_millis(500),
                "{what} answers at its deadline, not the busy wait: {:?}",
                started.elapsed()
            );
            assert!(result.is_err(), "{what} under external lock errors");
            releaser.join().unwrap();
        }
        // Async flight scans (aggregates/proven/spend/
        // metrics/breakdown): the deadline is the flight
        // cap in production; here it is shrunk so the
        // same stacking past it is observable.
        for what in ["aggregates", "proven", "spend", "metrics", "breakdown"] {
            let releaser = lock_externally(&path);
            let deadline = Instant::now() + Duration::from_millis(200);
            let started = std::time::Instant::now();
            let result: BackendResult<()> = match what {
                "aggregates" => store
                    .get_model_usage_aggregates_by(Duration::from_secs(3600), deadline)
                    .await
                    .map(|_| ()),
                "proven" => store.get_proven_model_keys_by(deadline).await.map(|_| ()),
                "spend" => store
                    .get_spend_micros_since_by(0, deadline)
                    .await
                    .map(|_| ()),
                "metrics" => store.get_usage_metrics_by(deadline).await.map(|_| ()),
                _ => store.get_cost_breakdown_by(deadline).await.map(|_| ()),
            };
            assert!(
                started.elapsed() < Duration::from_millis(500),
                "{what} answers at its deadline, not the busy wait: {:?}",
                started.elapsed()
            );
            assert!(result.is_err(), "{what} under external lock errors");
            releaser.join().unwrap();
        }
        // The shared busy timeout is restored: scans land
        // normally once the external lock is gone.
        assert!(store
            .recent_by(10, Instant::now() + Duration::from_secs(2))
            .is_ok());
        assert!(store
            .get_proven_model_keys_by(Instant::now() + Duration::from_secs(2))
            .await
            .is_ok());
        drop(store);
        std::fs::remove_dir_all(dir).ok();
    }

    /// Wave 155 batch B: wave 154 gave one admin
    /// mutation one shared deadline (preservation read
    /// plus write), and the proxy forms cap their
    /// external busy wait at half the budget *remaining*
    /// to it. The synchronous provider/combo `*_by`
    /// forms kept the plain form's grace arithmetic:
    /// busy wait until `deadline + crud_timeout / 2`,
    /// a fixed extra 5s in production whatever the
    /// shared deadline had left. A preservation read
    /// (or DNS validation) that spent nearly the whole
    /// budget left the write's caller bound at
    /// remaining + remaining/2 (the retryable 503 the
    /// handler answers), while the write itself
    /// busy-waited an external lock for up to 5s past
    /// the deadline holding the connection mutex, then
    /// landed unpublished after the mutation lock had
    /// moved on. The health/providers gated list had
    /// the same hold past its cold deadline. Here the
    /// shared deadline is shrunk to 200ms with the
    /// production CRUD bound standing, and the external
    /// lock releases at 600ms: past the caller grace
    /// (300ms), inside the old fixed grace.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn external_lock_shared_deadline_busy_grace_wave155() {
        let (path, dir) = temp_db("wave155-shared-deadline-busy");
        let store = Arc::new(SqliteStore::open_sync(&path).unwrap());
        let provider = RuntimeProvider {
            id: "late".into(),
            display_name: None,
            base_url: "https://example.test/v1".into(),
            format: None,
            auth_scheme: None,
            auth_secret: None,
            api_keys: vec![],
            key_strategy: None,
            headers: vec![],
            models: vec![],
            passthrough: false,
            billing: None,
            data_policy: None,
            enabled: Some(true),
            last_health_check: None,
        };
        let combo = RuntimeCombo {
            name: "late-combo".into(),
            models: vec!["late/m".into()],
            ..Default::default()
        };
        let lock_externally = |path: &str| {
            let locker = rusqlite::Connection::open(path).unwrap();
            locker.execute_batch("BEGIN IMMEDIATE").unwrap();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(600));
                locker.execute_batch("ROLLBACK").unwrap();
            })
        };
        // Provider upsert by a nearly-spent shared
        // deadline: errors inside the caller grace and
        // lands nothing after the external lock clears.
        let releaser = lock_externally(&path);
        let write_store = store.clone();
        let write_provider = provider.clone();
        let started = std::time::Instant::now();
        let write = std::thread::spawn(move || {
            write_store
                .upsert_provider_by(&write_provider, Instant::now() + Duration::from_millis(200))
        });
        let result = write.join().unwrap();
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "provider write answers inside the shared caller grace: {:?}",
            started.elapsed()
        );
        assert!(result.is_err(), "externally locked provider write errors");
        releaser.join().unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(
            store.list_providers().unwrap().is_empty(),
            "provider write landed no late upsert after its caller gave up"
        );
        // Combo upsert, same shape.
        let releaser = lock_externally(&path);
        let write_store = store.clone();
        let write_combo = combo.clone();
        let started = std::time::Instant::now();
        let write = std::thread::spawn(move || {
            write_store.upsert_combo_by(&write_combo, Instant::now() + Duration::from_millis(200))
        });
        let result = write.join().unwrap();
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "combo write answers inside the shared caller grace: {:?}",
            started.elapsed()
        );
        assert!(result.is_err(), "externally locked combo write errors");
        releaser.join().unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(
            store.list_combos().unwrap().is_empty(),
            "combo write landed no late upsert after its caller gave up"
        );
        // Deletes by a nearly-spent deadline: seed both
        // rows, then each delete must error inside the
        // grace and leave its row standing.
        store.upsert_provider(&provider).unwrap();
        store.upsert_combo(&combo).unwrap();
        for what in ["provider", "combo"] {
            let releaser = lock_externally(&path);
            let write_store = store.clone();
            let started = std::time::Instant::now();
            let write = std::thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_millis(200);
                match what {
                    "provider" => write_store.delete_provider_by("late", deadline),
                    _ => write_store.delete_combo_by("late-combo", deadline),
                }
            });
            let result = write.join().unwrap();
            assert!(
                started.elapsed() < Duration::from_millis(500),
                "{what} delete answers inside the shared caller grace: {:?}",
                started.elapsed()
            );
            assert!(result.is_err(), "externally locked {what} delete errors");
            releaser.join().unwrap();
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        assert_eq!(store.list_providers().unwrap().len(), 1, "no late delete");
        assert_eq!(store.list_combos().unwrap().len(), 1, "no late delete");
        // Gated list by a cold deadline (health/providers
        // page): in the supported rollback-journal
        // fallback (WAL readers never block) an EXCLUSIVE
        // external lock blocks the read itself; it must
        // error inside the grace instead of holding the
        // connection mutex and the one-list permit past
        // the cold bound.
        {
            let conn = store.conn.lock();
            let mode: String = conn
                .pragma_update_and_check(None, "journal_mode", "DELETE", |r| r.get(0))
                .unwrap();
            assert_eq!(mode, "delete", "rollback-journal fallback stands");
        }
        let locker = rusqlite::Connection::open(&path).unwrap();
        locker.execute_batch("BEGIN EXCLUSIVE").unwrap();
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(600));
            locker.execute_batch("ROLLBACK").unwrap();
        });
        let list_store = store.clone();
        let started = std::time::Instant::now();
        let list = std::thread::spawn(move || {
            list_store.list_providers_by(Instant::now() + Duration::from_millis(200))
        });
        let result = list.join().unwrap();
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "gated list answers inside the shared caller grace: {:?}",
            started.elapsed()
        );
        assert!(result.is_err(), "externally locked provider list errors");
        releaser.join().unwrap();
        // Recovery: uncontended writes land normally.
        assert!(store
            .delete_provider_by("late", Instant::now() + Duration::from_secs(2))
            .unwrap());
        assert!(store
            .delete_combo_by("late-combo", Instant::now() + Duration::from_secs(2))
            .unwrap());
        drop(store);
        std::fs::remove_dir_all(dir).ok();
    }

    /// Wave 109 batch B: admin CRUD queued unbounded
    /// on the connection mutex behind a wedged holder,
    /// holding the admin-mutation lock (and hot reload
    /// behind it) forever, and a disconnected caller's
    /// write landed late unpublished. The lock wait is
    /// bounded inside the task: wedged CRUD errors with
    /// nothing queued, recovery lands normally.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn crud_no_late_write_behind_wedged_lock_wave109() {
        let mut store = SqliteStore::open_sync(":memory:").unwrap();
        store.crud_storage_timeout = Duration::from_millis(200);
        let store = Arc::new(store);
        let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let conn = store.conn.clone();
        let holder = std::thread::spawn(move || {
            let _guard = conn.lock();
            held_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        held_rx.recv().unwrap();
        let alias = tokio::time::timeout(Duration::from_secs(2), store.save_alias("fast", "p/m"))
            .await
            .expect("wedged alias save answers at its bound");
        assert!(alias.is_err(), "wedged alias save errors: {alias:?}");
        let rate = tokio::time::timeout(
            Duration::from_secs(2),
            store.set_rate("p/m", Rates::default()),
        )
        .await
        .expect("wedged rate save answers at its bound");
        assert!(rate.is_err(), "wedged rate save errors: {rate:?}");
        // Sync store twin (provider/combo admin path):
        // run it on a side thread so a pre-fix hang
        // fails the recv bound instead of the test.
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let sync_store = store.clone();
        let sync_thread = std::thread::spawn(move || {
            let result = sync_store.upsert_combo(&RuntimeCombo {
                name: "cheap".into(),
                models: vec!["p/m".into()],
                ..Default::default()
            });
            let _ = done_tx.send(result.map_err(|e| e.to_string()));
        });
        let combo = done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("wedged combo save answers at its bound");
        assert!(combo.is_err(), "wedged combo save errors: {combo:?}");
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        sync_thread.join().unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(
            store.get_aliases().await.unwrap().is_empty(),
            "timed-out alias save queued no late write"
        );
        assert!(
            store.get_rates().await.unwrap().is_empty(),
            "timed-out rate save queued no late write"
        );
        assert!(
            store.list_combos().unwrap().is_empty(),
            "timed-out combo save queued no late write"
        );
        // Recovery: the same writes land uncontended.
        store.save_alias("fast", "p/m").await.unwrap();
        assert_eq!(store.get_aliases().await.unwrap().len(), 1);
    }

    /// Wave 110 batch B: wave 109 bounded the CRUD
    /// connection-lock wait, but not the blocking-pool
    /// queue in front of it. With every blocking thread
    /// parked (wedged scans/DNS), an async CRUD caller
    /// awaited its queued task unbounded — holding the
    /// admin-mutation lock and hot reload behind it —
    /// and the synchronous provider/combo path computed
    /// its lock deadline only when the queued task
    /// finally started, so a disconnected caller's
    /// write landed late unpublished however long the
    /// pool stayed saturated. The async caller now
    /// answers at the CRUD bound plus execution grace
    /// (the in-task lock deadline still prevents the
    /// late write), and the sync path takes the
    /// caller's deadline so pool queue time counts
    /// against it. One blocking thread, parked, is the
    /// saturated pool in miniature.
    #[test]
    fn crud_bounded_behind_saturated_blocking_pool_wave110() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let mut store = SqliteStore::open_sync(":memory:").unwrap();
            store.crud_storage_timeout = Duration::from_millis(200);
            let store = Arc::new(store);
            let (parked_tx, parked_rx) = std::sync::mpsc::channel::<()>();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            let park = tokio::task::spawn_blocking(move || {
                parked_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            });
            parked_rx.recv().unwrap();
            // Async leg: the caller answers at its bound
            // even though its task never started.
            let alias =
                tokio::time::timeout(Duration::from_secs(2), store.save_alias("fast", "p/m"))
                    .await
                    .expect("pool-queued alias save answers at its bound");
            assert!(alias.is_err(), "pool-queued alias save errors: {alias:?}");
            // Sync leg, as the admin route runs it: the
            // deadline is taken before the pool queue.
            let sync_store = store.clone();
            let deadline = Instant::now() + Duration::from_millis(200);
            let combo_task = tokio::task::spawn_blocking(move || {
                sync_store.upsert_combo_by(
                    &RuntimeCombo {
                        name: "cheap".into(),
                        models: vec!["p/m".into()],
                        ..Default::default()
                    },
                    deadline,
                )
            });
            let combo = tokio::time::timeout(Duration::from_secs(2), combo_task).await;
            assert!(
                combo.is_err(),
                "combo task still queued behind the parked pool"
            );
            release_tx.send(()).unwrap();
            park.await.unwrap();
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(
                store.get_aliases().await.unwrap().is_empty(),
                "pool-queued alias save landed no late write"
            );
            assert!(
                store.list_combos().unwrap().is_empty(),
                "pool-queued combo save landed no late write"
            );
            // Recovery: the same writes land uncontended.
            store.save_alias("fast", "p/m").await.unwrap();
            assert_eq!(store.get_aliases().await.unwrap().len(), 1);
        });
    }

    /// Wave 111 batch B: the synchronous usage scans
    /// (recent/export/totals/daily) took the
    /// connection mutex unbounded, unlike the CRUD
    /// path (wave 109/110). A scan task that started
    /// before its caller bound but queued on the
    /// mutex behind a wedged holder parked past the
    /// bound and then ran obsolete, holding the
    /// one-scan gate beside fresh work. The `*_by`
    /// deadline forms bound the lock wait at the
    /// caller's deadline, pool queue included.
    #[test]
    fn usage_scan_by_deadline_bounds_lock_wait_wave111() {
        let store = Arc::new(SqliteStore::open_sync(":memory:").unwrap());
        let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let conn = store.conn.clone();
        let holder = std::thread::spawn(move || {
            let _guard = conn.lock();
            held_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        held_rx.recv().unwrap();
        for what in ["recent", "export", "totals", "daily"] {
            let scan_store = store.clone();
            let (done_tx, done_rx) = std::sync::mpsc::channel::<bool>();
            let scan = std::thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_millis(200);
                let is_err = match what {
                    "recent" => scan_store.recent_by(10, deadline).is_err(),
                    "export" => scan_store
                        .export_range_by(None, None, 10, deadline)
                        .is_err(),
                    "totals" => scan_store.totals_by(deadline).is_err(),
                    _ => scan_store.daily_usage_by(0, 86_400, deadline).is_err(),
                };
                let _ = done_tx.send(is_err);
            });
            let is_err = done_rx
                .recv_timeout(Duration::from_secs(2))
                .unwrap_or_else(|_| panic!("{what} scan answers at its lock deadline"));
            assert!(is_err, "{what} scan errors behind the held lock");
            scan.join().unwrap();
        }
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        // Recovery: the same scans land uncontended.
        let deadline = Instant::now() + Duration::from_secs(5);
        assert!(store.recent_by(10, deadline).unwrap().is_empty());
        assert!(store
            .export_range_by(None, None, 10, deadline)
            .unwrap()
            .is_empty());
        store.totals_by(deadline).unwrap();
        store.daily_usage_by(0, 86_400, deadline).unwrap();
    }

    /// Wave 112 batch B: the flight-owned backend scans
    /// (aggregates, proven keys, spend, costs, metrics)
    /// and the readiness ping were the remaining
    /// unbounded connection-mutex waits. Their flight
    /// supervisors abandon them at the 60s cap, but a
    /// scan queued behind a saturated blocking pool or
    /// a wedged lock holder past the cap still ran
    /// obsolete when the pool drained, holding the
    /// mutex beside the fresh re-claim scan. The `*_by`
    /// deadline forms bound the flush and the lock wait
    /// at the fetch-start deadline, pool queue included,
    /// like the wave-111 synchronous scans.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn backend_scan_by_deadline_bounds_lock_wait_wave112() {
        let store = Arc::new(SqliteStore::open_sync(":memory:").unwrap());
        // A deadline already past starts no scan at all,
        // ping included, even uncontended.
        let past = Instant::now() - Duration::from_secs(1);
        assert!(store.ping_by(past).await.is_err());
        assert!(store
            .get_model_usage_aggregates_by(Duration::from_secs(3600), past)
            .await
            .is_err());
        let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let conn = store.conn.clone();
        let holder = std::thread::spawn(move || {
            let _guard = conn.lock();
            held_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        held_rx.recv().unwrap();
        for what in ["aggregates", "proven", "spend", "costs", "metrics"] {
            let scan_store = store.clone();
            let scan = tokio::spawn(async move {
                let deadline = Instant::now() + Duration::from_millis(200);
                match what {
                    "aggregates" => scan_store
                        .get_model_usage_aggregates_by(Duration::from_secs(3600), deadline)
                        .await
                        .map(|_| ()),
                    "proven" => scan_store
                        .get_proven_model_keys_by(deadline)
                        .await
                        .map(|_| ()),
                    "spend" => scan_store
                        .get_spend_micros_since_by(0, deadline)
                        .await
                        .map(|_| ()),
                    "costs" => scan_store.get_cost_breakdown_by(deadline).await.map(|_| ()),
                    _ => scan_store.get_usage_metrics_by(deadline).await.map(|_| ()),
                }
                .is_err()
            });
            // Answer at the lock deadline, not whenever
            // the holder releases: collect the verdict
            // (or its absence) before releasing, so a
            // failing run still unwedges the store.
            let answered = tokio::time::timeout(Duration::from_secs(2), scan).await;
            let is_err = matches!(answered, Ok(Ok(true)));
            assert!(is_err, "{what} scan errors at its lock deadline");
        }
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        // Recovery: the same scans land uncontended.
        let deadline = Instant::now() + Duration::from_secs(5);
        store.ping_by(deadline).await.unwrap();
        store
            .get_model_usage_aggregates_by(Duration::from_secs(3600), deadline)
            .await
            .unwrap();
        store.get_proven_model_keys_by(deadline).await.unwrap();
        store.get_spend_micros_since_by(0, deadline).await.unwrap();
        store.get_cost_breakdown_by(deadline).await.unwrap();
        store.get_usage_metrics_by(deadline).await.unwrap();
    }

    /// Wave 108 batch B: the periodic portable snapshot
    /// timed out at the caller (wave 107, 50s tick
    /// bound) but each tick queued another blocking
    /// task on the snapshot lock behind a wedged
    /// backup/fsync, unbounded over a long wedge; when
    /// the disk healed every queued obsolete snapshot
    /// ran a full backup serially, holding the
    /// connection mutex beside assignment scans. One
    /// periodic snapshot now claims the slot before
    /// flushing; a tick that finds it taken skips
    /// promptly (the dirty flag decides the next tick,
    /// exactly as a failed snapshot already did) and
    /// queues nothing. The final shutdown snapshot
    /// serializes on the snapshot lock with a bounded
    /// wait (wave 113 batch B).
    // Holding the snapshot lock across the awaits is
    // the point of the test: it wedges the in-flight
    // snapshot the tick must skip behind.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn portable_snapshot_tick_skips_while_snapshot_in_flight_wave108() {
        let (path, dir) = temp_db("portable-skip-wave108");
        let store = Arc::new(SqliteStore::open(&path).await.unwrap());
        let snap_path = dir.join("snap.db");
        let snap_str = snap_path.to_string_lossy().into_owned();
        // Claim the slot and hold the snapshot lock: a
        // wedged in-flight snapshot. The tick must
        // skip, not queue.
        store.snapshot_claimed.store(true, Ordering::Relaxed);
        let guard = store.snapshot_lock.lock();
        let skipped = tokio::time::timeout(Duration::from_secs(2), store.sync_to_disk(&snap_str))
            .await
            .expect("tick behind an in-flight snapshot answers promptly");
        assert!(skipped.is_ok(), "tick skips, not errors: {skipped:?}");
        drop(guard);
        store.snapshot_claimed.store(false, Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(
            !snap_path.exists(),
            "skipped tick queued no late snapshot behind the wedge"
        );
        // Recovery: the next tick snapshots for real.
        store
            .sync_to_disk(&snap_str)
            .await
            .expect("snapshot recovers once the slot frees");
        assert!(snap_path.exists(), "recovery snapshot landed");
        std::fs::remove_dir_all(dir).ok();
    }

    /// Wave 113 batch B: the final shutdown snapshot
    /// runs inline (a detached snapshot could be cut
    /// off by exit), but its snapshot-lock and
    /// connection-lock waits were unbounded — a
    /// periodic snapshot wedged on disk IO holding
    /// the snapshot lock, or an abandoned scan
    /// holding the connection mutex, parked the
    /// inline section forever and defeated the
    /// caller's bounded shutdown phase (its timer
    /// cannot fire while the worker is parked in
    /// synchronous code), so the process never exited
    /// and no shutdown failure was ever reported.
    /// The lock waits now share the snapshot bound:
    /// past it the final sync errors, the caller
    /// reports the shutdown failure, and the process
    /// exits. The backup/FS section after the locks
    /// keeps its stall bound; a wedged filesystem
    /// there is the stated residual.
    // Holding the locks across the awaits is the
    // point of the test: it wedges the final sync.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn final_snapshot_lock_waits_bounded_wave113() {
        let (path, dir) = temp_db("portable-final-bound-wave113");
        let mut store = SqliteStore::open(&path).await.unwrap();
        store.snapshot_storage_timeout = Duration::from_millis(200);
        let store = Arc::new(store);
        let snap_path = dir.join("snap.db");
        let snap_str = snap_path.to_string_lossy().into_owned();

        // Snapshot lock wedged (a periodic snapshot
        // stuck in backup/fsync): the final sync
        // errors at the bound instead of parking.
        let guard = store.snapshot_lock.lock();
        let wedged = {
            let store = store.clone();
            let snap_str = snap_str.clone();
            tokio::spawn(async move { store.sync_to_disk_final(&snap_str).await })
        };
        let result = tokio::time::timeout(Duration::from_secs(2), wedged)
            .await
            .expect("final sync answers at its lock bound, not forever")
            .expect("final sync task");
        assert!(
            result.is_err(),
            "wedged snapshot lock errors the final sync: {result:?}"
        );
        assert!(!snap_path.exists(), "no snapshot landed past the bound");
        drop(guard);

        // Connection mutex wedged (an abandoned scan):
        // same bound, same verdict.
        let conn_guard = store.conn.lock();
        let wedged = {
            let store = store.clone();
            let snap_str = snap_str.clone();
            tokio::spawn(async move { store.sync_to_disk_final(&snap_str).await })
        };
        let result = tokio::time::timeout(Duration::from_secs(2), wedged)
            .await
            .expect("final sync answers at its lock bound, not forever")
            .expect("final sync task");
        assert!(
            result.is_err(),
            "wedged connection lock errors the final sync: {result:?}"
        );
        drop(conn_guard);

        // Recovery: uncontended, the final sync lands.
        store
            .sync_to_disk_final(&snap_str)
            .await
            .expect("final sync recovers once the locks free");
        assert!(snap_path.exists(), "recovery final snapshot landed");
        std::fs::remove_dir_all(dir).ok();
    }

    /// Wave 93 batch B: CRUD reads/writes take the
    /// connection mutex on the blocking pool, so a scan
    /// holding it cannot park the async worker running
    /// an admin CRUD call. Current-thread runtime: an
    /// inline lock wait would stall the timer itself.
    #[tokio::test(flavor = "current_thread")]
    async fn crud_does_not_park_async_worker_wave93() {
        let store = Arc::new(SqliteStore::open_sync(":memory:").unwrap());
        let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let conn = store.conn.clone();
        let holder = std::thread::spawn(move || {
            let _guard = conn.lock();
            held_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        held_rx.recv().unwrap();
        let read = {
            let store = store.clone();
            tokio::spawn(async move { store.get_providers().await })
        };
        // The timer fires while the CRUD read queues on
        // the blocking pool behind the held mutex.
        tokio::time::timeout(Duration::from_millis(200), async {
            tokio::time::sleep(Duration::from_millis(50)).await;
        })
        .await
        .expect("async worker stays free while CRUD queues");
        assert!(!read.is_finished(), "read still queued behind the lock");
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        let providers = tokio::time::timeout(Duration::from_secs(5), read)
            .await
            .expect("read completes after release")
            .expect("read task")
            .expect("providers load");
        assert!(providers.is_empty());
    }

    /// Wave 63 audit, revised wave 87 batch C: the
    /// readiness ping must never block a tokio worker
    /// waiting for the connection mutex — `/health/ready`
    /// is unauthenticated, so a blocking wait there is a
    /// worker-exhaustion lever. But failing instantly
    /// false-redded readiness behind every dashboard scan
    /// (memory/portable stores have no ping connection).
    /// The wait is now a bounded async retry: the task
    /// sleeps, the worker stays free, a scan that finishes
    /// inside the bound pings green, and a lock held past
    /// the bound still answers red inside the route's
    /// 2 s timeout.
    // Multi-thread: on a current-thread runtime a blocking
    // wait would stall the timeout timer itself and hide
    // the block.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ping_waits_bounded_async_while_connection_lock_held_wave87() {
        let store = Arc::new(SqliteStore::open_sync(":memory:").unwrap());
        // Hold the connection mutex on a side thread (never
        // across an await in this task) until released.
        let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let conn = store.conn.clone();
        let holder = std::thread::spawn(move || {
            let _guard = conn.lock();
            held_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        held_rx.recv().unwrap();
        let ping_store = store.clone();
        let mut ping = tokio::spawn(async move { ping_store.ping().await });
        // Still waiting (async) after 50 ms, not failed fast
        // and not blocking: the timeout timer itself runs.
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut ping)
                .await
                .is_err(),
            "ping retries asynchronously instead of failing fast"
        );
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        let verdict = tokio::time::timeout(Duration::from_secs(2), ping)
            .await
            .expect("ping answers once the lock frees")
            .expect("ping task completes");
        assert!(
            verdict.is_ok(),
            "a scan finishing inside the bound pings green: {verdict:?}"
        );
        // Held past the bound: red, but bounded.
        let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let conn = store.conn.clone();
        let holder = std::thread::spawn(move || {
            let _guard = conn.lock();
            held_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        held_rx.recv().unwrap();
        let ping_store = store.clone();
        let verdict = tokio::time::timeout(
            Duration::from_secs(2),
            tokio::spawn(async move { ping_store.ping().await }),
        )
        .await
        .expect("ping answers inside the route bound even when wedged")
        .expect("ping task completes");
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        assert!(
            verdict.is_err(),
            "a lock held past the bound is not ready: {verdict:?}"
        );
        store.ping().await.expect("ping recovers once released");
    }

    /// Wave 87 batch C: readiness must not stay green when
    /// the database file was replaced under the open
    /// connection (the path now names a different inode
    /// than the one opened), nor when it was deleted.
    #[cfg(unix)]
    #[tokio::test]
    async fn ping_fails_when_database_file_replaced_or_deleted_wave87() {
        let (path, dir) = temp_db("ping-replaced");
        let store = SqliteStore::open_sync(&path).unwrap();
        store.ping().await.expect("live disk store pings");
        // Rename a different file over the database path:
        // the open connection still answers SELECT 1 on the
        // old inode, so only an identity check catches it.
        let replacement = dir.join("replacement.db");
        std::fs::write(&replacement, b"not the opened database").unwrap();
        std::fs::rename(&replacement, &path).unwrap();
        assert!(
            store.ping().await.is_err(),
            "replaced database file must not ping green"
        );
        std::fs::remove_file(&path).unwrap();
        assert!(
            store.ping().await.is_err(),
            "deleted database file must not ping green"
        );
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Wave 87 batch C: a dashboard scan holding the main
    /// connection mutex must not flip readiness red for a
    /// disk store (false-red): ping answers through its
    /// own read path while the lock is held.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ping_disk_store_answers_while_main_lock_held_wave87() {
        let (path, dir) = temp_db("ping-lock-held-disk");
        let store = Arc::new(SqliteStore::open_sync(&path).unwrap());
        let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let conn = store.conn.clone();
        let holder = std::thread::spawn(move || {
            let _guard = conn.lock();
            held_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        held_rx.recv().unwrap();
        let ping_store = store.clone();
        let verdict = tokio::time::timeout(
            Duration::from_secs(2),
            tokio::spawn(async move { ping_store.ping().await }),
        )
        .await;
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        let verdict = verdict
            .expect("ping answers while the main lock is held")
            .expect("ping task completes");
        assert!(
            verdict.is_ok(),
            "disk ping must not false-red behind the main lock: {verdict:?}"
        );
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Wave 95 batch B: the ping body (path stat +
    /// `sqlite_master` query) ran inline on the async
    /// worker; a query waiting out its busy timeout (or
    /// a stat on a slow filesystem) parked that worker.
    /// The body now runs on the blocking pool, claimer
    /// only. Current-thread runtime with an exclusive
    /// lock held by a second connection and a long ping
    /// busy timeout: inline, the query stalls the timer
    /// itself; on the blocking pool the timer ticks and
    /// the verdict lands once the lock frees.
    #[tokio::test(flavor = "current_thread")]
    async fn ping_sync_io_does_not_park_async_worker_wave95() {
        let (path, dir) = temp_db("ping-blocking-pool");
        let store = Arc::new(SqliteStore::open_sync(&path).unwrap());
        store.ping().await.expect("live disk store pings");
        // Hold the ping connection mutex from a side
        // thread: the ping body must queue for it on the
        // blocking pool, never park the async worker.
        // (A WAL reader cannot be made to block in the
        // query itself from a second connection, so the
        // mutex is the blocking fixture; the stat+query
        // body moves with it.)
        let ping_conn = store
            .ping_conn
            .clone()
            .expect("disk store has a ping connection");
        let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let _guard = ping_conn.lock();
            held_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        held_rx.recv().unwrap();
        let ping_store = store.clone();
        let ping = tokio::spawn(async move { ping_store.ping().await });
        let started = Instant::now();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            started.elapsed() < Duration::from_millis(1000),
            "timer ticked while the ping body blocked: {:?}",
            started.elapsed()
        );
        assert!(!ping.is_finished(), "ping still queued behind the lock");
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        let verdict = tokio::time::timeout(Duration::from_secs(10), ping)
            .await
            .expect("ping answers once the lock frees")
            .expect("ping task completes");
        assert!(verdict.is_ok(), "ping green after release: {verdict:?}");
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn round_trip_preserves_every_field() {
        let (path, dir) = temp_db("roundtrip");
        let store = SqliteStore::open(&path).await.unwrap();
        store.append(record("chain"));
        store.flush().await.unwrap();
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
    async fn export_folded_in_range_tracks_rollup_days() {
        // Wave 54 audit: an export whose range touches a
        // retention-folded UTC day must signal the folded
        // history; a range clear of every folded day must
        // not. Bounds are inclusive epoch ms, either open.
        let store = SqliteStore::open_in_memory().await.unwrap();
        let day = 1_700_006_400i64; // a UTC day start
        assert!(!store.export_folded_in_range(None, None).unwrap());
        {
            let conn = store.conn.lock();
            conn.execute(
                "INSERT INTO usage_rollup (day, provider, served_model, requests)
                 VALUES (?1, 'paid', 'paid/m', 7)",
                [day],
            )
            .unwrap();
        }
        let day_ms = day * 1000;
        let day_end_ms = (day + 86_400) * 1000 - 1;
        assert!(store.export_folded_in_range(None, None).unwrap());
        assert!(store
            .export_folded_in_range(Some(day_ms), Some(day_ms))
            .unwrap());
        assert!(store
            .export_folded_in_range(Some(day_end_ms), None)
            .unwrap());
        assert!(store.export_folded_in_range(None, Some(day_ms)).unwrap());
        // A range starting the next day, or ending the ms
        // before the folded day, is clear.
        assert!(!store
            .export_folded_in_range(Some(day_end_ms + 1), None)
            .unwrap());
        assert!(!store
            .export_folded_in_range(None, Some(day_ms - 1))
            .unwrap());
    }

    #[tokio::test]
    async fn single_usage_write_per_record_usage() {
        let (path, dir) = temp_db("single-write");
        let store = SqliteStore::open(&path).await.unwrap();
        store.record_usage(&record("chain")).await.unwrap();
        store.flush().await.unwrap();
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

    // Holding the mutexes across the timer await is the point
    // of the test: it simulates a scan/snapshot in progress.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn scans_and_snapshot_do_not_stall_the_async_worker() {
        // Regression: the aggregates/metrics/cost scans and the
        // portable snapshot ran synchronously on the async
        // worker under the single connection mutex, so a
        // dashboard poll (or the periodic snapshot) stalled the
        // worker for the whole scan. With one worker thread and
        // the connection mutex held by this test, each call must
        // still let a timer on the worker fire; the scan itself
        // completes once the mutex is released. (Inline, the
        // first call would block the only worker on the mutex
        // and the timer could never fire.)
        let (path, dir) = temp_db("blocking-scans");
        let store = Arc::new(SqliteStore::open(&path).await.unwrap());
        store.record_usage(&record("chain")).await.unwrap();
        store.flush().await.unwrap();

        let guard = store.conn.lock();
        let metrics = tokio::spawn({
            let store = store.clone();
            async move { store.get_usage_metrics().await }
        });
        let aggregates = tokio::spawn({
            let store = store.clone();
            async move {
                store
                    .get_model_usage_aggregates(Duration::from_secs(3600))
                    .await
            }
        });
        let costs = tokio::spawn({
            let store = store.clone();
            async move { store.get_cost_breakdown().await }
        });
        tokio::time::timeout(
            Duration::from_secs(5),
            tokio::time::sleep(Duration::from_millis(50)),
        )
        .await
        .expect("async worker stays responsive while scans wait on the mutex");
        drop(guard);
        assert_eq!(metrics.await.unwrap().unwrap().requests, 1);
        assert!(!aggregates.await.unwrap().unwrap().is_empty());
        assert_eq!(costs.await.unwrap().unwrap().by_provider["p"].requests, 1);

        // Same for the periodic snapshot path: hold the snapshot
        // lock, the worker must stay responsive, and the
        // snapshot lands after release.
        let snap_path = dir.join("snap.db");
        let snap_str = snap_path.to_string_lossy().into_owned();
        let guard = store.snapshot_lock.lock();
        let snapshot = tokio::spawn({
            let store = store.clone();
            async move { store.sync_to_disk(&snap_str).await }
        });
        tokio::time::timeout(
            Duration::from_secs(5),
            tokio::time::sleep(Duration::from_millis(50)),
        )
        .await
        .expect("async worker stays responsive while the snapshot waits");
        drop(guard);
        snapshot.await.unwrap().unwrap();
        assert!(snap_path.exists(), "snapshot landed after release");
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
        store.flush().await.unwrap();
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
        // A client-disconnected stream (499) is a request, but
        // neither a success nor a failure.
        let mut hung_up = record("m");
        hung_up.status = 499;
        hung_up.prompt_tokens = 0;
        hung_up.completion_tokens = 0;
        hung_up.error_code = Some("client_disconnected".into());
        store.append(hung_up);
        store.flush().await.unwrap();
        let t = store.totals().unwrap();
        assert_eq!(t.requests, 4);
        assert_eq!(t.succeeded, 2);
        assert_eq!(t.failed, 1, "499 must not inflate the failure count");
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
        store.flush().await.unwrap();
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
            store.flush().await.unwrap();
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
                ..Default::default()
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
                ..Default::default()
            })
            .unwrap();
        let listed = store.list_combos().unwrap();
        assert_eq!(listed.len(), 1, "upsert replaces, never appends");
        assert_eq!(listed[0].models, vec!["c/z"]);
        assert_eq!(listed[0].description, None);

        store.flush().await.unwrap();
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
                capabilities: vec!["embeddings".into()],
            }],
            passthrough: true,
            billing: None,
            data_policy: None,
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

        store.flush().await.unwrap();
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
                ..Default::default()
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
            ..Default::default()
        }
    }

    #[test]
    fn wave78_unreadable_usage_books_unpriced() {
        // A stated-but-unreadable token field (streamed
        // float/string spelling) books unpriced at any rate,
        // exactly like the non-streaming extractor's verdict
        // on the same bill — never priced on the readable
        // side alone.
        let mut record = priced_record("paid", "paid/m");
        record.usage_unreadable = true;
        let declared: HashMap<String, Rates> = [("paid/m".to_string(), rate(2_500_000))]
            .into_iter()
            .collect();
        let (cost, unpriced) = SqliteStore::price(&record, &HashMap::new(), &declared);
        assert_eq!((cost, unpriced), (0, true));
        // The same record readable prices normally.
        record.usage_unreadable = false;
        let (cost, unpriced) = SqliteStore::price(&record, &HashMap::new(), &declared);
        assert_eq!((cost, unpriced), (2_500_000, false));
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
    async fn rate_ceiling_rejected_at_storage_and_declared_clamps() {
        // Regression (audit): POST /api/rates accepted u64::MAX;
        // the cost wrapped negative through the i64 column, the
        // daily-spend sum clamped to 0, and the budget gate
        // stopped tripping. Storage itself now refuses.
        let store = SqliteStore::open_in_memory().await.unwrap();
        let err = store
            .set_rate(
                "paid/m",
                Rates {
                    prompt_micros: u64::MAX,
                    completion_micros: 0,
                    ..Default::default()
                },
            )
            .await
            .expect_err("u64::MAX rate refused");
        assert!(matches!(err, BackendError::Invalid(_)), "{err}");
        assert!(err.to_string().contains("prompt_micros"), "{err}");
        let err = store
            .set_rate("paid/m", rate(MAX_RATE_MICROS + 1))
            .await
            .expect_err("ceiling+1 refused");
        assert!(matches!(err, BackendError::Invalid(_)), "{err}");
        assert!(
            store.get_rates().await.unwrap().is_empty(),
            "refused rates persist nothing"
        );
        // The ceiling itself is accepted.
        store
            .set_rate("paid/m", rate(MAX_RATE_MICROS))
            .await
            .unwrap();
        assert_eq!(
            store.get_rates().await.unwrap()["paid/m"].prompt_micros,
            MAX_RATE_MICROS
        );
        // Declared prices have no rejection path: over-ceiling
        // clamps to the ceiling (pricing hugely, tripping the
        // budget) instead of wrapping or vanishing.
        store.set_declared_rates(HashMap::from([(
            "paid/m".to_string(),
            Rates {
                prompt_micros: u64::MAX,
                completion_micros: MAX_RATE_MICROS + 5,
                ..Default::default()
            },
        )]));
        let declared = store.declared_rates_snapshot();
        assert_eq!(declared["paid/m"].prompt_micros, MAX_RATE_MICROS);
        assert_eq!(declared["paid/m"].completion_micros, MAX_RATE_MICROS);
    }

    #[tokio::test]
    async fn pre_ceiling_wrapped_rate_row_clamps_on_load() {
        // A row written before the ceiling: u64::MAX wrapped to
        // -1 in the i64 column. Loading must not resurrect it as
        // a wrapping-cast u64::MAX; it clamps to the ceiling.
        let (path, dir) = temp_db("rates-wrapped");
        {
            let store = SqliteStore::open(&path).await.unwrap();
            store
                .conn
                .lock()
                .execute(
                    "INSERT INTO rates (model, prompt_micros, completion_micros) \
                     VALUES ('paid/m', -1, ?1)",
                    [MAX_RATE_MICROS as i64 + 1],
                )
                .unwrap();
        }
        let reopened = SqliteStore::open(&path).await.unwrap();
        let rates = reopened.get_rates().await.unwrap();
        assert_eq!(rates["paid/m"].prompt_micros, MAX_RATE_MICROS);
        assert_eq!(rates["paid/m"].completion_micros, MAX_RATE_MICROS);
        // And it prices positively (budget-tripping), never negative.
        let cost = reopened
            .record_usage(&priced_record("paid", "paid/m"))
            .await
            .unwrap();
        assert_eq!(cost, Some(MAX_RATE_MICROS));
        assert_eq!(
            reopened.get_spend_micros_since(0).await.unwrap(),
            MAX_RATE_MICROS
        );
        drop(reopened);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn stored_cost_saturates_instead_of_wrapping_negative() {
        assert_eq!(saturating_i64(0), 0);
        assert_eq!(saturating_i64(i64::MAX as u64), i64::MAX);
        assert_eq!(saturating_i64(u64::MAX), i64::MAX);
        // Even a cost figure beyond i64 (hostile token counts at
        // the ceiling rate, a direct write) stores as i64::MAX:
        // the spend sum stays astronomically positive.
        let store = SqliteStore::open_in_memory().await.unwrap();
        let mut rec = priced_record("paid", "paid/m");
        rec.ts = now_secs();
        rec.cost_micros = u64::MAX;
        write_usage(&store.conn, &store.dirty, &rec).unwrap();
        assert_eq!(
            store.get_spend_micros_since(0).await.unwrap(),
            i64::MAX as u64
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
        assert_eq!(cost, Some(1_000_000));
        store.flush().await.unwrap();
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
            Some(1_000_000)
        );
        // Bare served id resolves provider/bare before bare.
        assert_eq!(
            store
                .record_usage(&priced_record("paid", "m"))
                .await
                .unwrap(),
            Some(1_000_000)
        );
        // A different provider falls back to the bare-name rate.
        assert_eq!(
            store
                .record_usage(&priced_record("other", "other/m"))
                .await
                .unwrap(),
            Some(3_000_000)
        );
    }

    #[tokio::test]
    async fn unpriced_record_returns_unknown_not_zero() {
        // Wave 33 audit M2: tokens consumed with no rate is
        // unknown cost (`None`), so no $0 header is emitted; a
        // cache hit and a zero-token row are true zeros.
        let store = SqliteStore::open_in_memory().await.unwrap();
        assert_eq!(
            store
                .record_usage(&priced_record("paid", "paid/m"))
                .await
                .unwrap(),
            None,
            "unpriced success is unknown, not $0"
        );
        let mut hit = priced_record("paid", "paid/m");
        hit.cached = true;
        assert_eq!(store.record_usage(&hit).await.unwrap(), Some(0));
        let mut idle = priced_record("paid", "paid/m");
        idle.prompt_tokens = 0;
        assert_eq!(store.record_usage(&idle).await.unwrap(), Some(0));
        // The stored row still counts as unpriced in aggregates.
        store.flush().await.unwrap();
        assert_eq!(store.get_cost_breakdown().await.unwrap().unpriced_rows, 1);
    }

    #[tokio::test]
    async fn estimated_zero_success_is_unpriced_not_true_zero() {
        // Wave 39 audit M1: an absent-usage success (e.g. an
        // Anthropic cache pre-warm whose upstream reported no
        // usage) records estimated zero tokens. That zero is
        // unknown consumption, not a true $0: the row is
        // unpriced (`None`, so no cost header and the budget
        // counts unknown spend), even when a rate exists —
        // pricing estimated-zero tokens at any rate would
        // still fabricate $0.
        let store = SqliteStore::open_in_memory().await.unwrap();
        store.set_rate("paid/m", rate(1_000_000)).await.unwrap();
        let mut absent = priced_record("paid", "paid/m");
        absent.prompt_tokens = 0;
        absent.usage_estimated = true;
        assert_eq!(
            store.record_usage(&absent).await.unwrap(),
            None,
            "estimated-zero success is unknown, not $0"
        );
        // A never-contacted error row (429 budget/rate-limit)
        // keeps its genuine zero even when flagged estimated:
        // nothing was consumed.
        let mut refused = absent.clone();
        refused.status = 429;
        refused.error_code = Some("daily_budget_exceeded".into());
        assert_eq!(store.record_usage(&refused).await.unwrap(), Some(0));
        // A reported zero (not estimated) on success is the
        // upstream stating no consumption: a true zero.
        let mut reported = absent.clone();
        reported.usage_estimated = false;
        assert_eq!(store.record_usage(&reported).await.unwrap(), Some(0));
        store.flush().await.unwrap();
        assert_eq!(
            store.get_cost_breakdown().await.unwrap().unpriced_rows,
            1,
            "only the estimated-zero success counts unpriced"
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
            Some(2_000_000),
            "a stated price must price usage even with no persisted rate"
        );
        // Declared prices are not seeded into the rates table and are
        // not advertised as persisted operator rates.
        assert!(store.get_rates().await.unwrap().is_empty());
        // Replacing the declared map removes the price again:
        // unpriced is `None` (unknown), never a fabricated $0.
        store.set_declared_rates(HashMap::new());
        assert_eq!(
            store
                .record_usage(&priced_record("paid", "paid/m"))
                .await
                .unwrap(),
            None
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
            Some(100_000)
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
            Some(200_000)
        );
        // With neither stated, the frontier default still estimates.
        let fresh = SqliteStore::open_in_memory().await.unwrap();
        assert_eq!(
            fresh
                .record_usage(&priced_record("openai", "openai/gpt-4o"))
                .await
                .unwrap(),
            Some(2_500_000)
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
            Some(0),
            "a stated zero rate is priced, not unpriced"
        );
        assert_eq!(
            store.get_cost_breakdown().await.unwrap().unpriced_rows,
            0,
            "a stated zero price is known-free, not unknown"
        );
    }

    #[tokio::test]
    async fn cache_heavy_record_prices_at_cache_rates_and_feeds_budget() {
        // Regression (audit): core Usage carried cache tokens but
        // the record/rates could not, so price() charged the full
        // prompt rate on every prompt token — a cache-heavy
        // request overstated input spend up to ~10x and tripped
        // the daily budget early. A declared `price_micros` (no
        // cache split on the wire) prices reads at 0.1x and
        // creations at 1.25x the prompt rate.
        let store = SqliteStore::open_in_memory().await.unwrap();
        store.set_declared_rates(HashMap::from([("paid/m".to_string(), rate(3_000_000))]));
        let mut rec = priced_record("paid", "paid/m");
        rec.cache_read_input_tokens = 900_000;
        rec.ts = now_secs();
        let cost = store.record_usage(&rec).await.unwrap();
        assert_eq!(
            cost,
            Some(570_000),
            "100k full-rate + 900k at 0.1x, not $3.00"
        );
        store.flush().await.unwrap();
        // The budget gate reads the corrected spend.
        assert_eq!(store.get_spend_micros_since(0).await.unwrap(), 570_000);
        // Cache tokens persist on the row and in every aggregate.
        let row = &store.recent(1).unwrap()[0].record;
        assert_eq!(row.cache_read_input_tokens, 900_000);
        assert_eq!(row.cache_creation_input_tokens, 0);
        let totals = store.totals().unwrap();
        assert_eq!(totals.cache_read_input_tokens, 900_000);
        let metrics = store.get_usage_metrics().await.unwrap();
        assert_eq!(metrics.cache_read_input_tokens, 900_000);
        assert_eq!(metrics.total_cost_micros, 570_000);
        let breakdown = store.get_cost_breakdown().await.unwrap();
        assert_eq!(
            breakdown.by_model["paid/m"].cache_read_input_tokens,
            900_000
        );
        assert_eq!(breakdown.total_micros, 570_000);
    }

    #[tokio::test]
    async fn explicit_cache_rates_persist_and_price() {
        // A persisted operator rate may state cache rates; they
        // survive a reopen (NULL would mean unstated/multiplier)
        // and an explicit 0 states free creations.
        let (path, dir) = temp_db("cache-rates");
        let stated = Rates {
            prompt_micros: 3_000_000,
            completion_micros: 0,
            cache_read_micros: Some(100_000),
            cache_creation_micros: Some(0),
            ..Default::default()
        };
        let mut rec = priced_record("paid", "paid/m");
        rec.cache_read_input_tokens = 400_000;
        rec.cache_creation_input_tokens = 100_000;
        {
            let store = SqliteStore::open(&path).await.unwrap();
            store.set_rate("paid/m", stated).await.unwrap();
            assert_eq!(store.record_usage(&rec).await.unwrap(), Some(1_540_000));
            store.flush().await.unwrap();
        }
        let reopened = SqliteStore::open(&path).await.unwrap();
        assert_eq!(reopened.get_rates().await.unwrap()["paid/m"], stated);
        assert_eq!(reopened.record_usage(&rec).await.unwrap(), Some(1_540_000));
        // Re-setting without cache rates clears them back to
        // unstated (multiplier pricing), never stale explicit ones.
        reopened.set_rate("paid/m", rate(3_000_000)).await.unwrap();
        let cleared = reopened.get_rates().await.unwrap()["paid/m"];
        assert_eq!(cleared.cache_read_micros, None);
        assert_eq!(cleared.cache_creation_micros, None);
        assert_eq!(
            reopened.record_usage(&rec).await.unwrap(),
            Some(1_500_000 + 120_000 + 375_000),
            "multipliers apply again once unstated"
        );
        drop(reopened);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn unit_rates_persist_and_price_side_rows() {
        // Wave 58 batch B: persisted unit rates survive a
        // reopen (NULL = unstated), price stated quantities
        // beside any token component, and book unpriced —
        // never $0 — when the rate or the quantity is absent.
        let (path, dir) = temp_db("unit-rates");
        let stated = Rates {
            prompt_micros: 1_000_000,
            completion_micros: 1_000_000,
            image_micros: Some(40_000),
            speech_char_micros: Some(15_000_000),
            transcription_second_micros: Some(100),
            search_unit_micros: Some(2_000),
            ..Default::default()
        };
        let side = |operation: &str| UsageRecord {
            requested_model: "paid/m".into(),
            served_model: "paid/m".into(),
            provider: "paid".into(),
            status: 200,
            operation: operation.into(),
            ..UsageRecord::default()
        };
        {
            let store = SqliteStore::open(&path).await.unwrap();
            store.set_rate("paid/m", stated).await.unwrap();
            // Images: 2 returned, no token usage stated
            // (estimated zero tokens) — unit component prices.
            let mut rec = side("images/generations");
            rec.usage_estimated = true;
            rec.images_returned = Some(2);
            assert_eq!(store.record_usage(&rec).await.unwrap(), Some(80_000));
            // Speech: 1,000 chars at $15/1M.
            let mut rec = side("audio/speech");
            rec.usage_estimated = true;
            rec.speech_input_chars = Some(1_000);
            assert_eq!(store.record_usage(&rec).await.unwrap(), Some(15_000));
            // Transcription mixed: 12.5 s (1,250) + 40 prompt
            // tokens at $1/1M (40).
            let mut rec = side("audio/transcriptions");
            rec.prompt_tokens = 40;
            rec.transcription_millis = Some(12_500);
            assert_eq!(store.record_usage(&rec).await.unwrap(), Some(1_290));
            // Rerank mixed fractional: 1.5 search units
            // (3,000) + 42 tokens at $1/1M (42).
            let mut rec = side("rerank");
            rec.prompt_tokens = 40;
            rec.completion_tokens = 2;
            rec.search_units_micro = Some(1_500_000);
            assert_eq!(store.record_usage(&rec).await.unwrap(), Some(3_042));
            // Absent quantity beside a stated unit rate:
            // unpriced, even with stated tokens.
            let mut rec = side("audio/transcriptions");
            rec.prompt_tokens = 40;
            assert_eq!(store.record_usage(&rec).await.unwrap(), None);
            store.flush().await.unwrap();
            let rows = store.recent(10).unwrap();
            assert_eq!(rows[0].record.transcription_millis, None);
            assert!(rows[0].record.unpriced);
            assert_eq!(rows[1].record.search_units_micro, Some(1_500_000));
            assert_eq!(rows[1].record.cost_micros, 3_042);
            assert_eq!(rows[4].record.images_returned, Some(2));
            assert_eq!(rows[4].record.cost_micros, 80_000);
        }
        // Reopen: unit rates and quantities read back stated.
        let reopened = SqliteStore::open(&path).await.unwrap();
        assert_eq!(reopened.get_rates().await.unwrap()["paid/m"], stated);
        // Re-setting without unit rates clears them to
        // unstated: a stated quantity then books unpriced
        // even beside priced tokens (mixed bill, unit side
        // unrated), while a token-only rerank answer (no
        // search quantity stated) prices as before.
        reopened.set_rate("paid/m", rate(1_000_000)).await.unwrap();
        let cleared = reopened.get_rates().await.unwrap()["paid/m"];
        assert_eq!(cleared.image_micros, None);
        assert_eq!(cleared.search_unit_micros, None);
        let mut rec = side("rerank");
        rec.prompt_tokens = 40;
        rec.completion_tokens = 2;
        rec.search_units_micro = Some(1_000_000);
        assert_eq!(reopened.record_usage(&rec).await.unwrap(), None);
        rec.search_units_micro = None;
        assert_eq!(reopened.record_usage(&rec).await.unwrap(), Some(40));
        // Wave 60 audit: an explicit-zero unit rate states
        // that side free, so an absent quantity beside it
        // prices the token component instead of booking
        // unpriced (only a nonzero unit rate needs a stated
        // quantity to price).
        reopened
            .set_rate(
                "paid/m",
                Rates {
                    prompt_micros: 1_000_000,
                    completion_micros: 1_000_000,
                    image_micros: Some(0),
                    search_unit_micros: Some(0),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let mut rec = side("rerank");
        rec.prompt_tokens = 40;
        rec.completion_tokens = 2;
        assert_eq!(reopened.record_usage(&rec).await.unwrap(), Some(42));
        let rec = side("images/generations");
        assert_eq!(reopened.record_usage(&rec).await.unwrap(), Some(0));
        // No rate at all: stated quantity is unpriced, and a
        // stated zero quantity with reported zero tokens is
        // a known no-charge row.
        reopened.delete_rate("paid/m").await.unwrap();
        let mut rec = side("images/generations");
        rec.images_returned = Some(1);
        assert_eq!(reopened.record_usage(&rec).await.unwrap(), None);
        rec.images_returned = Some(0);
        assert_eq!(reopened.record_usage(&rec).await.unwrap(), Some(0));
        drop(reopened);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn v2_database_migrates_cache_columns_additively() {
        // Golden v2 fixture: usage/rollup/rates as version 2 left
        // them (no cache columns), user_version=2, one usage row,
        // one rollup row, one persisted rate. Read-only open must
        // keep working pre-migration (cache sums read as the zero
        // that database recorded); writable open adds the columns,
        // old rows read 0 / unstated, and new cache traffic prices
        // at the multipliers under the old persisted rate.
        let (path, dir) = temp_db("v2-to-v3");
        raw_fixture(
            &path,
            "CREATE TABLE providers (id TEXT PRIMARY KEY, payload TEXT NOT NULL);
             CREATE TABLE combos (name TEXT PRIMARY KEY, payload TEXT NOT NULL);
             CREATE TABLE aliases (alias TEXT PRIMARY KEY, target TEXT NOT NULL);
             CREATE TABLE proxies (id TEXT PRIMARY KEY, payload TEXT NOT NULL);
             CREATE TABLE rates (
                model TEXT PRIMARY KEY,
                prompt_micros INTEGER NOT NULL DEFAULT 0,
                completion_micros INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE usage (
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
             CREATE TABLE usage_rollup (
                day INTEGER NOT NULL, provider TEXT NOT NULL,
                served_model TEXT NOT NULL,
                combo TEXT NOT NULL DEFAULT '', role TEXT NOT NULL DEFAULT '',
                requests INTEGER NOT NULL DEFAULT 0,
                succeeded INTEGER NOT NULL DEFAULT 0,
                failed INTEGER NOT NULL DEFAULT 0,
                prompt_tokens INTEGER NOT NULL DEFAULT 0,
                completion_tokens INTEGER NOT NULL DEFAULT 0,
                cost_micros INTEGER NOT NULL DEFAULT 0,
                priced_cost_micros INTEGER NOT NULL DEFAULT 0,
                estimated_sum INTEGER NOT NULL DEFAULT 0,
                estimated_rows INTEGER NOT NULL DEFAULT 0,
                unpriced_rows INTEGER NOT NULL DEFAULT 0,
                streamed_sum INTEGER NOT NULL DEFAULT 0,
                failovers INTEGER NOT NULL DEFAULT 0,
                latency_sum_ms INTEGER NOT NULL DEFAULT 0,
                h0 INTEGER NOT NULL DEFAULT 0, h1 INTEGER NOT NULL DEFAULT 0,
                h2 INTEGER NOT NULL DEFAULT 0, h3 INTEGER NOT NULL DEFAULT 0,
                h4 INTEGER NOT NULL DEFAULT 0, h5 INTEGER NOT NULL DEFAULT 0,
                h6 INTEGER NOT NULL DEFAULT 0, h7 INTEGER NOT NULL DEFAULT 0,
                h8 INTEGER NOT NULL DEFAULT 0, h9 INTEGER NOT NULL DEFAULT 0,
                h10 INTEGER NOT NULL DEFAULT 0, h11 INTEGER NOT NULL DEFAULT 0,
                h12 INTEGER NOT NULL DEFAULT 0, h13 INTEGER NOT NULL DEFAULT 0,
                h14 INTEGER NOT NULL DEFAULT 0, h15 INTEGER NOT NULL DEFAULT 0,
                h16 INTEGER NOT NULL DEFAULT 0, h17 INTEGER NOT NULL DEFAULT 0,
                h18 INTEGER NOT NULL DEFAULT 0, h19 INTEGER NOT NULL DEFAULT 0,
                h20 INTEGER NOT NULL DEFAULT 0, h21 INTEGER NOT NULL DEFAULT 0,
                h22 INTEGER NOT NULL DEFAULT 0, h23 INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (day, provider, served_model, combo, role)
             );
             INSERT INTO rates VALUES ('paid/m', 3000000, 0);
             INSERT INTO usage (ts, requested_model, served_model, provider, status,
                streamed, prompt_tokens, completion_tokens, usage_estimated,
                latency_ms, failovers, cost_micros)
             VALUES (1700000001, 'paid/m', 'paid/m', 'paid', 200, 0, 10, 5, 0, 42, 0, 500);
             INSERT INTO usage_rollup (day, provider, served_model, requests,
                succeeded, prompt_tokens, completion_tokens, cost_micros,
                priced_cost_micros)
             VALUES (1699920000, 'paid', 'paid/m', 2, 2, 20, 10, 1000, 1000);
             PRAGMA user_version = 2;",
        );
        // Read-only first: no migration, no missing-column failure.
        let readonly = open_readonly(&path).unwrap();
        let totals = readonly.totals().unwrap();
        assert_eq!(totals.requests, 3);
        assert_eq!(totals.cache_read_input_tokens, 0);
        assert_eq!(readonly.usage_metrics().unwrap().cache_read_input_tokens, 0);
        assert_eq!(
            readonly.cost_breakdown().unwrap().by_model["paid/m"].cache_read_input_tokens,
            0
        );
        drop(readonly);

        let store = SqliteStore::open(&path).await.unwrap();
        let version: i64 = store
            .conn
            .lock()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        let old = &store.recent(1).unwrap()[0].record;
        assert_eq!(old.cache_read_input_tokens, 0, "old rows read zero");
        assert_eq!(old.cache_creation_input_tokens, 0);
        let totals = store.totals().unwrap();
        assert_eq!((totals.requests, totals.prompt_tokens), (3, 30));
        assert_eq!(totals.cache_read_input_tokens, 0);
        // The pre-existing persisted rate loads unstated and
        // prices cache tokens at the multipliers.
        let loaded = store.get_rates().await.unwrap()["paid/m"];
        assert_eq!(loaded.cache_read_micros, None);
        assert_eq!(loaded.cache_creation_micros, None);
        let mut rec = priced_record("paid", "paid/m");
        rec.cache_read_input_tokens = 900_000;
        assert_eq!(store.record_usage(&rec).await.unwrap(), Some(570_000));
        store.flush().await.unwrap();
        assert_eq!(store.totals().unwrap().cache_read_input_tokens, 900_000);
        drop(store);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn v6_database_migrates_request_id_additively() {
        // Wave 60 batch B: schema v7 adds nullable
        // `usage.request_id` + its partial index. A v6 file
        // (column and index dropped back off a current
        // database, version restamped 6, one old row) opens,
        // migrates, and the old row reads NULL — no id was
        // minted for it — while a new row's id round-trips
        // and the exact-match lookup finds only it.
        let (path, dir) = temp_db("v6-to-v7");
        {
            let store = SqliteStore::open(&path).await.unwrap();
            store.flush().await.unwrap();
        }
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "DROP INDEX idx_usage_request_id;
                 ALTER TABLE usage DROP COLUMN request_id;
                 INSERT INTO usage (ts, requested_model, served_model, provider, status,
                    streamed, prompt_tokens, completion_tokens, usage_estimated,
                    latency_ms, failovers, cost_micros)
                 VALUES (1700000001, 'paid/m', 'paid/m', 'paid', 200, 0, 10, 5, 0, 42, 0, 500);
                 PRAGMA user_version = 6;",
            )
            .unwrap();
        }
        let store = SqliteStore::open(&path).await.unwrap();
        let version: i64 = store
            .conn
            .lock()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        let index: i64 = store
            .conn
            .lock()
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'index' AND name = 'idx_usage_request_id'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(index, 1, "partial request_id index created");
        let old = &store.recent(1).unwrap()[0].record;
        assert_eq!(old.request_id, None, "pre-v7 row reads null");
        assert!(
            store
                .recent_by_request_id("vr_0123456789abcdef0123456789abcdef", 10)
                .unwrap()
                .is_empty(),
            "old rows never match a lookup"
        );
        let mut rec = priced_record("paid", "paid/m");
        rec.request_id = Some("vr_0123456789abcdef0123456789abcdef".into());
        store.record_usage(&rec).await.unwrap();
        store.flush().await.unwrap();
        let found = store
            .recent_by_request_id("vr_0123456789abcdef0123456789abcdef", 10)
            .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(
            found[0].record.request_id.as_deref(),
            Some("vr_0123456789abcdef0123456789abcdef")
        );
        // Exact match only: a prefix or a different id finds
        // nothing, and a malformed stored value is refused at
        // the boundary (stored NULL, reads None).
        assert!(store
            .recent_by_request_id("vr_0123456789abcdef", 10)
            .unwrap()
            .is_empty());
        let mut bad = priced_record("paid", "paid/m");
        bad.request_id = Some("client-minted".into());
        store.record_usage(&bad).await.unwrap();
        store.flush().await.unwrap();
        assert_eq!(store.recent(1).unwrap()[0].record.request_id, None);
        drop(store);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn v7_database_migrates_ttft_additively() {
        // Wave 63 batch B: schema v8 adds nullable
        // `usage.ttft_ms` + rollup TTFT/throughput sum/count.
        // A v7 file (columns dropped back off a current
        // database, version restamped 7, one old row) opens,
        // migrates, and the old row reads NULL — unknown,
        // never zero — while a new row's TTFT round-trips.
        let (path, dir) = temp_db("v7-to-v8");
        {
            let store = SqliteStore::open(&path).await.unwrap();
            store.flush().await.unwrap();
        }
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "ALTER TABLE usage DROP COLUMN ttft_ms;
                 ALTER TABLE usage_rollup DROP COLUMN ttft_sum_ms;
                 ALTER TABLE usage_rollup DROP COLUMN ttft_count;
                 ALTER TABLE usage_rollup DROP COLUMN throughput_milli_sum;
                 ALTER TABLE usage_rollup DROP COLUMN throughput_count;
                 INSERT INTO usage (ts, requested_model, served_model, provider, status,
                    streamed, prompt_tokens, completion_tokens, usage_estimated,
                    latency_ms, failovers, cost_micros)
                 VALUES (1700000001, 'paid/m', 'paid/m', 'paid', 200, 1, 10, 5, 0, 42, 0, 500);
                 PRAGMA user_version = 7;",
            )
            .unwrap();
        }
        let store = SqliteStore::open(&path).await.unwrap();
        let version: i64 = store
            .conn
            .lock()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        let old = &store.recent(1).unwrap()[0].record;
        assert_eq!(old.ttft_ms, None, "pre-v8 row reads null, never zero");
        let mut rec = record("paid/m");
        rec.streamed = true;
        rec.ttft_ms = Some(123);
        store.append(rec);
        store.flush().await.unwrap();
        assert_eq!(store.recent(1).unwrap()[0].record.ttft_ms, Some(123));
        // A row without TTFT stays NULL through the round-trip.
        store.append(record("paid/m"));
        store.flush().await.unwrap();
        assert_eq!(store.recent(1).unwrap()[0].record.ttft_ms, None);
        drop(store);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn v8_database_migrates_trace_id_additively() {
        // Wave 71 batch B: schema v9 adds nullable
        // `usage.trace_id` + its partial index. A v8 file
        // (column and index dropped back off a current
        // database, version restamped 8, one old row) opens,
        // migrates, and the old row reads NULL — no trace
        // context was propagated for it — while new rows'
        // trace ids round-trip and the exact-match lookup
        // returns every row of the trace.
        let (path, dir) = temp_db("v8-to-v9");
        {
            let store = SqliteStore::open(&path).await.unwrap();
            store.flush().await.unwrap();
        }
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "DROP INDEX idx_usage_trace_id;
                 ALTER TABLE usage DROP COLUMN trace_id;
                 INSERT INTO usage (ts, requested_model, served_model, provider, status,
                    streamed, prompt_tokens, completion_tokens, usage_estimated,
                    latency_ms, failovers, cost_micros)
                 VALUES (1700000001, 'paid/m', 'paid/m', 'paid', 200, 0, 10, 5, 0, 42, 0, 500);
                 PRAGMA user_version = 8;",
            )
            .unwrap();
        }
        let store = SqliteStore::open(&path).await.unwrap();
        let version: i64 = store
            .conn
            .lock()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        let index: i64 = store
            .conn
            .lock()
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'index' AND name = 'idx_usage_trace_id'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(index, 1, "partial trace_id index created");
        let old = &store.recent(1).unwrap()[0].record;
        assert_eq!(old.trace_id, None, "pre-v9 row reads null");
        let trace = "4bf92f3577b34da6a3ce929d0e0e4736";
        assert!(
            store.recent_by_trace_id(trace, 10).unwrap().is_empty(),
            "old rows never match a lookup"
        );
        for _ in 0..2 {
            let mut rec = priced_record("paid", "paid/m");
            rec.trace_id = Some(trace.into());
            store.record_usage(&rec).await.unwrap();
        }
        store.flush().await.unwrap();
        let found = store.recent_by_trace_id(trace, 10).unwrap();
        assert_eq!(found.len(), 2, "every row of the trace");
        assert!(found
            .iter()
            .all(|r| r.record.trace_id.as_deref() == Some(trace)));
        // A malformed stored value is refused at the
        // boundary (stored NULL, reads None).
        let mut bad = priced_record("paid", "paid/m");
        bad.trace_id = Some("not-a-trace".into());
        store.record_usage(&bad).await.unwrap();
        store.flush().await.unwrap();
        assert_eq!(store.recent(1).unwrap()[0].record.trace_id, None);
        drop(store);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn v9_database_migrates_request_tags_additively() {
        // Wave 74 batch B: schema v10 adds nullable
        // `usage.tags` plus the `usage_tag` side table and
        // its index. A v9 file (column, table, and index
        // dropped back off a current database, version
        // restamped 9, one old row) opens, migrates, and
        // the old row reads untagged, while new rows' tag
        // sets round-trip, the AND filter matches exactly,
        // and a malformed set stores untagged.
        let (path, dir) = temp_db("v9-to-v10");
        {
            let store = SqliteStore::open(&path).await.unwrap();
            store.flush().await.unwrap();
        }
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "DROP INDEX idx_usage_tag_tag;
                 DROP TABLE usage_tag;
                 ALTER TABLE usage DROP COLUMN tags;
                 INSERT INTO usage (ts, requested_model, served_model, provider, status,
                    streamed, prompt_tokens, completion_tokens, usage_estimated,
                    latency_ms, failovers, cost_micros)
                 VALUES (1700000001, 'paid/m', 'paid/m', 'paid', 200, 0, 10, 5, 0, 42, 0, 500);
                 PRAGMA user_version = 9;",
            )
            .unwrap();
        }
        let store = SqliteStore::open(&path).await.unwrap();
        let version: i64 = store
            .conn
            .lock()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        let index: i64 = store
            .conn
            .lock()
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'index' AND name = 'idx_usage_tag_tag'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(index, 1, "usage_tag index created");
        let old = &store.recent(1).unwrap()[0].record;
        assert_eq!(old.tags, None, "pre-v10 row reads untagged");
        assert!(
            store
                .recent_by_tags(&["env=prod".into()], 10)
                .unwrap()
                .is_empty(),
            "old rows never match a tag filter"
        );
        let mut a = priced_record("paid", "paid/m");
        a.tags = Some(vec![
            "feature=x".into(),
            "env=prod".into(),
            "env=prod".into(),
        ]);
        store.record_usage(&a).await.unwrap();
        let mut b = priced_record("paid", "paid/m");
        b.tags = Some(vec!["env=prod".into()]);
        store.record_usage(&b).await.unwrap();
        store.flush().await.unwrap();
        // Canonical sorted set round-trips on the row.
        let rows = store.recent(2).unwrap();
        assert_eq!(
            rows[1].record.tags.as_deref(),
            Some(["env=prod".to_string(), "feature=x".to_string()].as_slice())
        );
        // AND semantics; unknown tag is empty, never error.
        assert_eq!(
            store
                .recent_by_tags(&["env=prod".into(), "feature=x".into()], 10)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            store
                .recent_by_tags(&["env=prod".into()], 10)
                .unwrap()
                .len(),
            2
        );
        assert!(store
            .recent_by_tags(&["env=staging".into()], 10)
            .unwrap()
            .is_empty());
        assert!(store.recent_by_tags(&[], 10).unwrap().is_empty());
        // Side rows exist exactly for the recorded sets.
        let side: i64 = store
            .conn
            .lock()
            .query_row("SELECT COUNT(*) FROM usage_tag", [], |r| r.get(0))
            .unwrap();
        assert_eq!(side, 3);
        // A malformed set is refused at the boundary
        // (stored NULL, no side rows, reads untagged).
        let mut bad = priced_record("paid", "paid/m");
        bad.tags = Some(vec!["user@example.com".into()]);
        store.record_usage(&bad).await.unwrap();
        store.flush().await.unwrap();
        assert_eq!(store.recent(1).unwrap()[0].record.tags, None);
        let side: i64 = store
            .conn
            .lock()
            .query_row("SELECT COUNT(*) FROM usage_tag", [], |r| r.get(0))
            .unwrap();
        assert_eq!(side, 3, "malformed set wrote no side rows");
        drop(store);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn by_tag_cost_overlaps_and_states_floor_and_truncation() {
        // Wave 74 batch B honesty: a multi-tag row counts
        // its full cost under each tag (sums exceed the
        // total, never a partition), the untagged bucket
        // is explicit, unpriced rows make a tag's cost a
        // floor, and after retention folding the figures
        // cover retained raw rows only with
        // retention_truncated set and side rows deleted.
        let store = SqliteStore::open_in_memory().await.unwrap();
        store.set_rate("paid/m", rate(1_000_000)).await.unwrap();
        // One priced multi-tag success: 1M prompt tokens
        // at 1_000_000 micros per 1M = 1_000_000 micros.
        let mut a = priced_record("paid", "paid/m");
        a.tags = Some(vec!["env=prod".into(), "feature=x".into()]);
        store.record_usage(&a).await.unwrap();
        // One unpriced tagged failure (no rate for the
        // model): cost unknown, never zero-filled.
        let mut b = priced_record("paid", "paid/other");
        b.status = 502;
        b.tags = Some(vec!["env=prod".into()]);
        store.record_usage(&b).await.unwrap();
        // One untagged priced success.
        let c = priced_record("paid", "paid/m");
        store.record_usage(&c).await.unwrap();
        store.flush().await.unwrap();

        let breakdown = store.get_cost_breakdown().await.unwrap();
        let by_tag = &breakdown.by_tag;
        assert!(!by_tag.retention_truncated);
        assert_eq!(by_tag.tags.len(), 2);
        let prod = by_tag.tags["env=prod"];
        assert_eq!((prod.requests, prod.succeeded, prod.failed), (2, 1, 1));
        assert_eq!(prod.cost_micros, 1_000_000);
        assert_eq!(prod.unpriced_rows, 1);
        assert!(prod.cost_is_floor, "unpriced row makes the cost a floor");
        let feature = by_tag.tags["feature=x"];
        assert_eq!(
            (feature.requests, feature.succeeded, feature.failed),
            (1, 1, 0)
        );
        assert_eq!(feature.cost_micros, 1_000_000);
        assert!(!feature.cost_is_floor);
        // Overlap: per-tag cost sums exceed the recorded
        // total because the multi-tag row counts fully
        // under both tags.
        let tag_sum: u64 = by_tag.tags.values().map(|line| line.cost_micros).sum();
        assert!(
            tag_sum + by_tag.untagged.cost_micros > breakdown.total_micros,
            "overlap, not a partition: {tag_sum} + {} vs {}",
            by_tag.untagged.cost_micros,
            breakdown.total_micros
        );
        assert_eq!(by_tag.untagged.requests, 1);
        assert_eq!(by_tag.untagged.cost_micros, 1_000_000);

        // Fold everything expired: side rows die with
        // their rows and the truncation is stated.
        let now = now_secs();
        let day = 86_400i64;
        {
            let conn = store.conn.lock();
            conn.execute("UPDATE usage SET ts = ?1", [now - 100 * day])
                .unwrap();
            conn.execute(
                "WITH RECURSIVE seq(n) AS (
                    SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 5000
                 )
                 INSERT INTO usage (ts, requested_model, served_model, provider, status,
                    streamed, prompt_tokens, completion_tokens, usage_estimated,
                    latency_ms, failovers, cost_micros)
                 SELECT ?1, 'paid/m', 'paid/m', 'paid', 200, 0, 10, 5, 0, 42, 0, 100
                 FROM seq",
                [now],
            )
            .unwrap();
        }
        store.set_usage_retention_days(Some(90));
        let report = store.prune_expired_usage_at(now).unwrap();
        assert_eq!(report.pruned_rows, 3);
        let side: i64 = store
            .conn
            .lock()
            .query_row("SELECT COUNT(*) FROM usage_tag", [], |r| r.get(0))
            .unwrap();
        assert_eq!(side, 0, "folded rows' side rows deleted with them");
        let after = store.get_cost_breakdown().await.unwrap();
        assert!(after.by_tag.retention_truncated);
        assert!(after.by_tag.tags.is_empty(), "folded tags are gone");
        assert_eq!(after.by_tag.untagged.requests, 5_000);
    }

    #[tokio::test]
    async fn proven_model_keys_cover_all_history_wave92() {
        // Wave 92 batch B regression: proven evidence must
        // not evaporate when the last success ages past the
        // trailing-24h aggregate window or folds into the
        // retention rollup. Old raw success, folded rollup
        // success, and combo-addressed success all prove;
        // failures, cache hits, disconnects, future rows,
        // and the rollup overflow bucket prove nothing.
        let store = SqliteStore::open_in_memory().await.unwrap();
        let now = now_secs();
        let old = now - 30 * 86_400;
        {
            let conn = store.conn.lock();
            let insert = |ts: i64,
                          requested: &str,
                          served: &str,
                          provider: &str,
                          status: i64,
                          cached: i64,
                          error: Option<&str>| {
                conn.execute(
                    "INSERT INTO usage (ts, requested_model, served_model, provider,
                        status, streamed, prompt_tokens, completion_tokens,
                        usage_estimated, latency_ms, failovers, cached, error_code)
                     VALUES (?1, ?2, ?3, ?4, ?5, 0, 10, 5, 0, 42, 0, ?6, ?7)",
                    rusqlite::params![ts, requested, served, provider, status, cached, error],
                )
                .unwrap();
            };
            // 30 days old: outside the 24h aggregates, still proven.
            insert(old, "chain", "openai/gpt-oss-120b", "groq", 200, 0, None);
            insert(
                old,
                "gemini/flash-lite",
                "flash-lite",
                "gemini",
                200,
                0,
                None,
            );
            // Not evidence.
            insert(old, "p/failed", "failed", "p", 503, 0, None);
            insert(old, "p/cached", "cached", "p", 200, 1, None);
            insert(
                old,
                "p/gone",
                "gone",
                "p",
                200,
                0,
                Some("client_disconnected"),
            );
            insert(now + 86_400, "p/future", "future", "p", 200, 0, None);
            // Folded history: served key + combo name prove;
            // overflow bucket and zero-success rows do not.
            conn.execute(
                "INSERT INTO usage_rollup (day, provider, served_model, combo, requests, succeeded)
                 VALUES (?1, 'old', 'model-x', 'old-chain', 9, 7),
                        (?1, 'old', '__other__', '', 5, 5),
                        (?1, 'old', 'never', '', 3, 0)",
                [old - old.rem_euclid(86_400)],
            )
            .unwrap();
        }
        // The 24h aggregates see none of the old successes.
        let aggregates = store
            .get_model_usage_aggregates(Duration::from_secs(86_400))
            .await
            .unwrap();
        assert!(
            !aggregates.contains_key("groq/openai/gpt-oss-120b"),
            "precondition: aged out of the measured window"
        );
        let keys = store.get_proven_model_keys().await.unwrap();
        for expected in [
            "groq/openai/gpt-oss-120b",
            "chain",
            "gemini/flash-lite",
            "old/model-x",
            "old-chain",
        ] {
            assert!(keys.contains(expected), "proven: {expected} in {keys:?}");
        }
        for absent in [
            "p/failed",
            "p/cached",
            "p/gone",
            "p/future",
            "old/__other__",
            "old/never",
        ] {
            assert!(!keys.contains(absent), "not proven: {absent} in {keys:?}");
        }
    }

    #[tokio::test]
    async fn ttft_and_throughput_aggregate_floors() {
        // Wave 63 batch B honesty floors: TTFT samples are
        // streamed, non-cached, stamped, ttft <= latency;
        // throughput additionally needs reported usage,
        // >= 16 completion tokens, >= 500ms decode window,
        // and a completed serve (2xx, or disconnect with
        // reported usage). Disconnect rows feed TTFT/
        // throughput evidence only, never samples/success.
        let store = SqliteStore::open_in_memory().await.unwrap();
        let base = |ttft: Option<u64>, latency: u64, completion: u32| {
            let mut r = record("fast/m");
            // Served key is fast/m itself (wave 93 batch A:
            // a concrete requested id earns no credit when
            // a different key served).
            r.provider = "fast".into();
            r.served_model = "m".into();
            r.combo = None;
            r.streamed = true;
            r.ttft_ms = ttft;
            r.latency = Duration::from_millis(latency);
            r.completion_tokens = completion;
            r
        };
        // Qualifying: ttft 200, decode 1000ms, 50 tokens = 50 tps.
        store.append(base(Some(200), 1200, 50));
        // Estimated usage: TTFT counts, throughput does not.
        let mut est = base(Some(300), 1300, 50);
        est.usage_estimated = true;
        store.append(est);
        // Short decode (499ms): TTFT only.
        store.append(base(Some(400), 899, 50));
        // Too few completion tokens (15): TTFT only.
        store.append(base(Some(500), 1500, 15));
        // Non-streamed stamped row: neither.
        let mut nonstream = base(Some(100), 1100, 50);
        nonstream.streamed = false;
        store.append(nonstream);
        // Cached stamped row: neither.
        let mut cached = base(Some(100), 1100, 50);
        cached.cached = true;
        store.append(cached);
        // ttft past latency (corrupt): neither.
        store.append(base(Some(2000), 1100, 50));
        // Disconnect with reported usage: TTFT + throughput
        // (decode 1000ms, 100 tokens = 100 tps), but no
        // sample/success/latency evidence.
        let mut disc = base(Some(100), 1100, 100);
        disc.status = 499;
        disc.error_code = Some("client_disconnected".into());
        store.append(disc);
        // Mid-stream failure after content: TTFT stands,
        // throughput does not (not a completed serve).
        let mut failed = base(Some(600), 1600, 50);
        failed.status = 502;
        failed.error_code = Some("upstream_error".into());
        store.append(failed);
        store.flush().await.unwrap();
        let aggregates = store
            .get_model_usage_aggregates(Duration::from_secs(86_400))
            .await
            .unwrap();
        let a = &aggregates["fast/m"];
        // Counted samples: every non-cached, non-disconnect
        // row above (7); successes: the six 200s.
        assert_eq!(a.samples, 7, "{a:?}");
        assert_eq!(a.success_samples, 6, "{a:?}");
        // TTFT samples: 200,300,400,500 + disconnect 100 +
        // failed 600 = 6; p50 of [100,200,300,400,500,600]
        // under the existing upper-median percentile
        // convention = 400.
        assert_eq!(a.ttft_samples, 6, "{a:?}");
        assert_eq!(a.ttft_p50_ms, Some(400), "{a:?}");
        // Throughput samples: 50 tps + disconnect 100 tps;
        // upper-median p50 of [50_000, 100_000] milli.
        assert_eq!(a.throughput_samples, 2, "{a:?}");
        assert_eq!(a.throughput_p50_tps_milli, Some(100_000), "{a:?}");
        // Summary means over the same sample sets.
        let metrics = store.get_usage_metrics().await.unwrap();
        assert_eq!(metrics.ttft_samples, 6);
        assert_eq!(metrics.avg_ttft_ms, Some(350));
        assert_eq!(metrics.throughput_samples, 2);
        assert_eq!(metrics.avg_throughput_tps_milli, Some(75_000));
        // Exact sums behind the means (Prometheus sum/count
        // series): latency over every recorded row, TTFT over
        // its 6 samples (200+300+400+500+100+600), throughput
        // over its 2 samples (50k + 100k milli-tps).
        assert_eq!(metrics.latency_sum_ms, 10_899);
        assert_eq!(metrics.ttft_sum_ms, 2_100);
        assert_eq!(metrics.throughput_milli_sum, 150_000);
    }

    #[tokio::test]
    async fn rollup_fold_preserves_ttft_and_throughput_totals() {
        // TTFT/throughput sum/count fold into the rollup:
        // summary sample counts and means are identical
        // before and after the retention prune deletes the
        // raw row.
        let store = SqliteStore::open_in_memory().await.unwrap();
        let now = now_secs();
        let day = 86_400i64;
        {
            let conn = store.conn.lock();
            // Expired qualifying row: ttft 200, decode
            // 1000ms, 50 reported tokens = 50 tps.
            conn.execute(
                "INSERT INTO usage (ts, requested_model, served_model, provider, status,
                    streamed, prompt_tokens, completion_tokens, usage_estimated,
                    latency_ms, failovers, cost_micros, ttft_ms)
                 VALUES (?1, 'paid/m', 'paid/m', 'paid', 200, 1, 10, 50, 0, 1200, 0, 0, 200)",
                [now - 100 * day],
            )
            .unwrap();
            // Enough fresh rows to push it out of the
            // keep-newest window.
            conn.execute(
                "WITH RECURSIVE seq(n) AS (
                    SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 5000
                 )
                 INSERT INTO usage (ts, requested_model, served_model, provider, status,
                    streamed, prompt_tokens, completion_tokens, usage_estimated,
                    latency_ms, failovers, cost_micros)
                 SELECT ?1, 'paid/m', 'paid/m', 'paid', 200, 0, 10, 5, 0, 42, 0, 100
                 FROM seq",
                [now],
            )
            .unwrap();
        }
        let before = store.get_usage_metrics().await.unwrap();
        assert_eq!(before.ttft_samples, 1);
        assert_eq!(before.avg_ttft_ms, Some(200));
        assert_eq!(before.throughput_samples, 1);
        assert_eq!(before.avg_throughput_tps_milli, Some(50_000));
        // Exact sums: latency 1200 + 5000 fresh rows at 42ms.
        assert_eq!(before.latency_sum_ms, 211_200);
        assert_eq!(before.ttft_sum_ms, 200);
        assert_eq!(before.throughput_milli_sum, 50_000);
        store.set_usage_retention_days(Some(90));
        let report = store.prune_expired_usage_at(now).unwrap();
        assert_eq!(report.pruned_rows, 1);
        let after = store.get_usage_metrics().await.unwrap();
        assert_eq!(after.ttft_samples, 1, "folded, not lost");
        assert_eq!(after.avg_ttft_ms, Some(200));
        assert_eq!(after.throughput_samples, 1);
        assert_eq!(after.avg_throughput_tps_milli, Some(50_000));
        // Sums fold exactly too: identical after the prune.
        assert_eq!(after.latency_sum_ms, before.latency_sum_ms);
        assert_eq!(after.ttft_sum_ms, before.ttft_sum_ms);
        assert_eq!(after.throughput_milli_sum, before.throughput_milli_sum);
        assert_eq!(
            store.recent(6000).unwrap().len(),
            5000,
            "raw row folded away"
        );
    }

    #[tokio::test]
    async fn rollup_fold_preserves_cache_token_totals() {
        // Cache sums fold into the rollup with the other token
        // sums: totals/metrics/breakdown are identical before and
        // after the retention prune deletes the raw row.
        let store = SqliteStore::open_in_memory().await.unwrap();
        let now = now_secs();
        let day = 86_400i64;
        {
            let conn = store.conn.lock();
            // One expired cache-heavy row, then enough fresh rows
            // to push it out of the keep-newest window.
            conn.execute(
                "INSERT INTO usage (ts, requested_model, served_model, provider, status,
                    streamed, prompt_tokens, completion_tokens, usage_estimated,
                    latency_ms, failovers, cost_micros,
                    cache_read_input_tokens, cache_creation_input_tokens)
                 VALUES (?1, 'paid/m', 'paid/m', 'paid', 200, 0, 1000000, 0, 0, 42, 0,
                         570000, 900000, 50000)",
                [now - 100 * day],
            )
            .unwrap();
            conn.execute(
                "WITH RECURSIVE seq(n) AS (
                    SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 5000
                 )
                 INSERT INTO usage (ts, requested_model, served_model, provider, status,
                    streamed, prompt_tokens, completion_tokens, usage_estimated,
                    latency_ms, failovers, cost_micros)
                 SELECT ?1, 'paid/m', 'paid/m', 'paid', 200, 0, 10, 5, 0, 42, 0, 100
                 FROM seq",
                [now],
            )
            .unwrap();
        }
        let totals_before = store.totals().unwrap();
        assert_eq!(totals_before.cache_read_input_tokens, 900_000);
        assert_eq!(totals_before.cache_creation_input_tokens, 50_000);
        let metrics_before = store.get_usage_metrics().await.unwrap();
        let breakdown_before = store.get_cost_breakdown().await.unwrap();

        store.set_usage_retention_days(Some(90));
        let report = store.prune_expired_usage_at(now).unwrap();
        assert_eq!(report.pruned_rows, 1);

        let totals_after = store.totals().unwrap();
        assert_eq!(totals_after.requests, totals_before.requests);
        assert_eq!(totals_after.prompt_tokens, totals_before.prompt_tokens);
        assert_eq!(totals_after.cache_read_input_tokens, 900_000);
        assert_eq!(totals_after.cache_creation_input_tokens, 50_000);
        let metrics_after = store.get_usage_metrics().await.unwrap();
        assert_eq!(metrics_after.cache_read_input_tokens, 900_000);
        assert_eq!(metrics_after.cache_creation_input_tokens, 50_000);
        assert_eq!(
            metrics_after.total_cost_micros,
            metrics_before.total_cost_micros
        );
        let breakdown_after = store.get_cost_breakdown().await.unwrap();
        assert_eq!(
            breakdown_after.by_model["paid/m"].cache_read_input_tokens,
            breakdown_before.by_model["paid/m"].cache_read_input_tokens
        );
        assert_eq!(breakdown_after.total_micros, breakdown_before.total_micros);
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
                Some(1_000_000)
            );
            store.set_rate("paid/m", rate(4_000_000)).await.unwrap();
            assert_eq!(
                store
                    .record_usage(&priced_record("paid", "paid/m"))
                    .await
                    .unwrap(),
                Some(4_000_000)
            );
            store.flush().await.unwrap();
        }
        // Reopen: the cache loads persisted rates at open.
        let reopened = SqliteStore::open(&path).await.unwrap();
        assert_eq!(
            reopened
                .record_usage(&priced_record("paid", "paid/m"))
                .await
                .unwrap(),
            Some(4_000_000)
        );
        assert_eq!(
            reopened.get_rates().await.unwrap()["paid/m"],
            rate(4_000_000)
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn delete_rate_round_trips_and_cache_stays_coherent() {
        let (path, dir) = temp_db("rates-delete");
        let store = SqliteStore::open(&path).await.unwrap();
        store.set_declared_rates(HashMap::from([("paid/m".to_string(), rate(2_000_000))]));
        store.set_rate("paid/m", rate(1_000_000)).await.unwrap();
        assert_eq!(
            store
                .record_usage(&priced_record("paid", "paid/m"))
                .await
                .unwrap(),
            Some(1_000_000),
            "persisted rate wins while present"
        );
        assert!(store.delete_rate("paid/m").await.unwrap());
        assert!(
            store.get_rates().await.unwrap().is_empty(),
            "cache drops the deleted rate immediately"
        );
        assert_eq!(
            store
                .record_usage(&priced_record("paid", "paid/m"))
                .await
                .unwrap(),
            Some(2_000_000),
            "pricing falls back to the declared tier after delete"
        );
        assert!(
            !store.delete_rate("paid/m").await.unwrap(),
            "second delete finds nothing"
        );
        store.flush().await.unwrap();
        drop(store);
        // The delete is durable: reopening does not resurrect it.
        let reopened = SqliteStore::open(&path).await.unwrap();
        assert!(reopened.get_rates().await.unwrap().is_empty());
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn rate_and_snapshot_writes_do_not_block_async_worker_wave94() {
        // Wave 94 batch B: set_rate/delete_rate/
        // delete_catalog_snapshot locked SQLite inline on
        // the async worker (set_rate also held the rates
        // cache write lock across the connection wait, so
        // pricing snapshot reads queued behind a wedged
        // scan). The writes now run on the blocking pool;
        // the cache lock is taken only for the final swap,
        // serialized by a dedicated write lock. On a
        // current-thread runtime a 50ms timer must still
        // fire while the connection mutex is held
        // elsewhere for 300ms.
        let store = Arc::new(SqliteStore::open_in_memory().await.unwrap());
        store.set_rate("paid/m", rate(1_000_000)).await.unwrap();
        store
            .save_catalog_snapshot(&CatalogSnapshot {
                url: "https://feed.example/catalog.json".to_string(),
                generated_at: None,
                saved_at: 1,
                payload: "{\"providers\":[]}".to_string(),
            })
            .await
            .unwrap();

        async fn assert_worker_free<Fut>(
            store: &Arc<SqliteStore>,
            what: &str,
            op: impl FnOnce(Arc<SqliteStore>) -> Fut,
        ) where
            Fut: std::future::Future<Output = BackendResult<bool>> + Send + 'static,
        {
            // Hold the connection mutex on a side thread
            // for 300ms: the write under test must queue
            // on the blocking pool, not on this worker.
            let conn = store.conn.clone();
            let holder = std::thread::spawn(move || {
                let _guard = conn.lock();
                std::thread::sleep(Duration::from_millis(300));
            });
            std::thread::sleep(Duration::from_millis(20));
            let task = tokio::spawn(op(store.clone()));
            let started = Instant::now();
            tokio::time::sleep(Duration::from_millis(50)).await;
            let tick = started.elapsed();
            assert!(
                tick < Duration::from_millis(200),
                "{what} blocked the async worker for {tick:?} behind the connection mutex"
            );
            assert!(
                store.persisted_rates.try_read().is_some(),
                "{what} held the rates cache lock across the connection wait"
            );
            assert!(!task.is_finished(), "{what} still queued on the mutex");
            assert!(task.await.unwrap().unwrap(), "{what} lands after release");
            holder.join().unwrap();
        }

        assert_worker_free(&store, "set_rate", |store| async move {
            store
                .set_rate("paid/m", rate(2_000_000))
                .await
                .map(|()| true)
        })
        .await;
        assert_eq!(store.get_rates().await.unwrap()["paid/m"], rate(2_000_000));
        assert_worker_free(&store, "delete_rate", |store| async move {
            store.delete_rate("paid/m").await
        })
        .await;
        assert!(store.get_rates().await.unwrap().is_empty());
        assert_worker_free(&store, "delete_catalog_snapshot", |store| async move {
            store.delete_catalog_snapshot().await.map(|()| true)
        })
        .await;
        assert_eq!(store.get_catalog_snapshot().await.unwrap(), None);
    }

    #[tokio::test]
    async fn portable_hydration_reloads_rates_cache() {
        let (path, dir) = temp_db("rates-portable");
        {
            let store = SqliteStore::open(&path).await.unwrap();
            store.set_rate("paid/m", rate(1_000_000)).await.unwrap();
            store.flush().await.unwrap();
        }
        // Hydration replaces the in-memory image; pricing must see
        // the hydrated rates, not the empty pre-hydration cache.
        let portable = SqliteStore::open_portable(&path).unwrap();
        assert_eq!(
            portable
                .record_usage(&priced_record("paid", "paid/m"))
                .await
                .unwrap(),
            Some(1_000_000)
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
            billing: None,
            data_policy: None,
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
            ..Default::default()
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
            store.flush().await.unwrap();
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

    #[tokio::test]
    async fn aggregate_semantics_characterized() {
        // Characterization (batch 4b, written before the rollup):
        // the exact shapes totals / usage_metrics / cost_breakdown
        // must preserve when part of the history lives in the
        // rollup. Notably: cost lines count only 2xx rows as
        // `requests` but accumulate tokens/cost/estimated from
        // *every* row; empty combo/role produce no line; a 3xx row
        // is neither succeeded nor failed.
        let store = SqliteStore::open_in_memory().await.unwrap();
        let row = |provider: &str,
                   served: &str,
                   combo: Option<&str>,
                   role: Option<&str>,
                   status: u16,
                   prompt: u32,
                   completion: u32,
                   cost: u64,
                   latency_ms: u64| UsageRecord {
            requested_model: served.into(),
            served_model: served.into(),
            provider: provider.into(),
            combo: combo.map(str::to_string),
            role: role.map(str::to_string),
            status,
            prompt_tokens: prompt,
            completion_tokens: completion,
            cost_micros: cost,
            latency: Duration::from_millis(latency_ms),
            ..UsageRecord::default()
        };
        let mut r1 = row(
            "p1",
            "p1/m1",
            Some("chain"),
            Some("boss"),
            200,
            10,
            5,
            500,
            100,
        );
        r1.usage_estimated = true;
        r1.streamed = true;
        r1.failovers = 2;
        let mut r2 = row(
            "p1",
            "p1/m1",
            Some("chain"),
            Some("boss"),
            500,
            20,
            0,
            300,
            300,
        );
        r2.failovers = 1;
        let r3 = row("p2", "p2/m2", None, None, 302, 0, 0, 0, 200);
        let mut r4 = row("p2", "p2/m2", Some(""), Some(""), 200, 7, 3, 0, 400);
        r4.unpriced = true;
        for r in [r1, r2, r3, r4] {
            store.append(r);
        }
        store.flush().await.unwrap();

        let t = store.totals().unwrap();
        assert_eq!((t.requests, t.succeeded, t.failed), (4, 2, 1));
        assert_eq!((t.prompt_tokens, t.completion_tokens), (37, 8));
        assert_eq!(t.estimated_usage_rows, 1);

        let m = store.get_usage_metrics().await.unwrap();
        assert_eq!((m.requests, m.succeeded, m.failed), (4, 2, 1));
        assert_eq!((m.prompt_tokens, m.completion_tokens), (37, 8));
        assert_eq!(m.total_cost_micros, 800);
        assert_eq!(m.estimated_rows, 1);
        assert_eq!(m.streamed_requests, 1);
        assert_eq!(m.failovers, 3);
        assert_eq!(m.avg_latency_ms, 250);
        // Nearest-rank over [100, 200, 300, 400]: rank round(3*p).
        assert_eq!(
            (m.p50_latency_ms, m.p95_latency_ms, m.p99_latency_ms),
            (300, 400, 400)
        );

        let b = store.get_cost_breakdown().await.unwrap();
        assert_eq!(b.total_micros, 800);
        assert_eq!(b.unpriced_rows, 1);
        let p1 = &b.by_provider["p1"];
        assert_eq!(p1.requests, 1, "only the 2xx row counts as a request");
        assert_eq!((p1.prompt_tokens, p1.completion_tokens), (30, 5));
        assert_eq!(p1.cost_micros, 800, "failed row cost still accumulates");
        assert_eq!(p1.estimated_rows, 1);
        let p2 = &b.by_provider["p2"];
        assert_eq!(p2.requests, 1, "3xx is not a counted request");
        assert_eq!((p2.prompt_tokens, p2.completion_tokens), (7, 3));
        assert_eq!(b.by_model["p1/m1"].cost_micros, p1.cost_micros);
        assert_eq!(b.by_model["p1/m1"].requests, p1.requests);
        assert_eq!(b.by_model["p2/m2"].prompt_tokens, p2.prompt_tokens);
        // Per-line unpriced: p2's $0 line is unknown-priced, not
        // free — the count rides the line so displays never
        // render it as $0 (wave-32 honesty).
        assert_eq!(p2.cost_micros, 0);
        assert_eq!(p2.unpriced_rows, 1);
        assert_eq!(b.by_model["p2/m2"].unpriced_rows, 1);
        assert_eq!(p1.unpriced_rows, 0);
        assert_eq!(b.by_combo.len(), 1, "empty combo produces no line");
        assert_eq!(b.by_combo["chain"].requests, 1);
        assert_eq!(b.by_combo["chain"].cost_micros, 800);
        assert_eq!(b.by_role.len(), 1, "empty role produces no line");
        assert_eq!(b.by_role["boss"].cost_micros, 800);
    }

    // -- retention / rollup (batch 4b) ------------------------------

    /// Insert one raw usage row directly, bypassing pricing: the
    /// prune tests seed history with exact stored values (old
    /// timestamps, stated costs, unpriced flags).
    #[allow(clippy::too_many_arguments)]
    fn insert_raw_row(
        store: &SqliteStore,
        ts: i64,
        variant: i64,
        status: i64,
        prompt: i64,
        completion: i64,
        estimated: bool,
        latency_ms: i64,
        failovers: i64,
        cost: i64,
        streamed: bool,
        unpriced: bool,
    ) {
        let (provider, served, combo, role): (&str, &str, Option<&str>, Option<&str>) =
            match variant.rem_euclid(4) {
                0 => ("p1", "p1/m1", Some("chain"), Some("boss")),
                1 => ("p1", "p1/m2", Some("chain"), Some("code")),
                2 => ("p2", "p2/m1", None, None),
                _ => ("p2", "p2/m2", Some(""), Some("")),
            };
        let conn = store.conn.lock();
        conn.execute(
            "INSERT INTO usage (ts, requested_model, served_model, provider, combo, status,
                                streamed, prompt_tokens, completion_tokens, usage_estimated,
                                latency_ms, failovers, cost_micros, role, cached, error_code,
                                unpriced)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, 0, NULL, ?15)",
            rusqlite::params![
                ts,
                served,
                served,
                provider,
                combo,
                status,
                streamed as i64,
                prompt,
                completion,
                estimated as i64,
                latency_ms,
                failovers,
                cost,
                role,
                unpriced as i64,
            ],
        )
        .unwrap();
    }

    fn totals_tuple(t: &Totals) -> (u64, u64, u64, u64, u64, u64) {
        (
            t.requests,
            t.succeeded,
            t.failed,
            t.prompt_tokens,
            t.completion_tokens,
            t.estimated_usage_rows,
        )
    }

    #[tokio::test]
    async fn prune_folds_expired_rows_and_aggregates_are_identical() {
        // 10,000 expired rows (91-100 days old, spread over days,
        // providers, models, combos, roles, statuses) + 600 recent
        // rows. The newest 5,000 stay raw, so exactly 5,600 fold.
        // Every aggregate must be identical before and after:
        // counts/sums/costs exact, and percentiles too here because
        // every latency sits on a histogram bucket bound.
        let store = SqliteStore::open_in_memory().await.unwrap();
        let now = now_secs();
        let day = 24 * 60 * 60;
        let latencies = [10, 50, 100, 250, 600, 1_000, 2_500, 10_000];
        for i in 0..10_000i64 {
            let status = match i % 10 {
                9 => 500,
                8 => 302,
                _ => 200,
            };
            insert_raw_row(
                &store,
                now - 100 * day + (i % 10) * day,
                i,
                status,
                i % 7,
                i % 5,
                i % 3 == 0,
                latencies[(i % 8) as usize],
                i % 2,
                (i % 11) * 10,
                i % 2 == 0,
                i % 11 == 0,
            );
        }
        for i in 0..600i64 {
            let ts = if i < 300 { now - 3_600 } else { now };
            insert_raw_row(
                &store,
                ts,
                i,
                200,
                10,
                5,
                false,
                latencies[(i % 8) as usize],
                0,
                100,
                false,
                false,
            );
        }

        let totals_before = totals_tuple(&store.totals().unwrap());
        let metrics_before = store.get_usage_metrics().await.unwrap();
        let breakdown_before = store.get_cost_breakdown().await.unwrap();
        let day_start = now - now.rem_euclid(day);
        let spend_before = store.get_spend_micros_since(day_start).await.unwrap();
        let aggregates_before = store
            .get_model_usage_aggregates(Duration::from_secs(24 * 60 * 60))
            .await
            .unwrap();
        let recent_before: Vec<i64> = store.recent(500).unwrap().iter().map(|r| r.id).collect();
        let daily_before = store
            .daily_usage(day_start - 101 * day, day_start + day)
            .unwrap();
        assert_eq!(metrics_before.requests, 10_600);
        assert!(spend_before > 0, "today's spend is recorded");

        store.set_usage_retention_days(Some(90));
        let report = store.prune_expired_usage_at(now).unwrap();
        assert_eq!(report.pruned_rows, 5_600);
        assert_eq!(report.cutoff_ts, Some(now - 90 * day));

        assert_eq!(
            store.recent(100_000).unwrap().len(),
            5_000,
            "raw table drops to the keep-newest window"
        );
        assert_eq!(totals_tuple(&store.totals().unwrap()), totals_before);
        assert_eq!(
            store
                .daily_usage(day_start - 101 * day, day_start + day)
                .unwrap(),
            daily_before,
            "per-day series identical after folding (wave 65 batch B)"
        );
        assert_eq!(store.get_usage_metrics().await.unwrap(), metrics_before);
        // Every rollup-backed slice is identical after
        // folding. by_tag is the one deliberate exception
        // (wave 74 batch B): per-tag figures cover
        // retained raw rows only, so after the fold they
        // state the raw remainder and flag the truncation
        // instead of pretending to all-history exactness.
        let breakdown_after = store.get_cost_breakdown().await.unwrap();
        assert_eq!(breakdown_after.total_micros, breakdown_before.total_micros);
        assert_eq!(breakdown_after.by_provider, breakdown_before.by_provider);
        assert_eq!(breakdown_after.by_model, breakdown_before.by_model);
        assert_eq!(breakdown_after.by_combo, breakdown_before.by_combo);
        assert_eq!(breakdown_after.by_role, breakdown_before.by_role);
        assert_eq!(
            breakdown_after.unpriced_rows,
            breakdown_before.unpriced_rows
        );
        assert!(!breakdown_before.by_tag.retention_truncated);
        assert_eq!(breakdown_before.by_tag.untagged.requests, 10_600);
        assert!(breakdown_after.by_tag.retention_truncated);
        assert_eq!(
            breakdown_after.by_tag.untagged.requests, 5_000,
            "by_tag covers the retained raw remainder only"
        );
        assert_eq!(
            store.get_spend_micros_since(day_start).await.unwrap(),
            spend_before,
            "UTC-day budget spend unchanged"
        );
        assert_eq!(
            store
                .get_model_usage_aggregates(Duration::from_secs(24 * 60 * 60))
                .await
                .unwrap(),
            aggregates_before,
            "trailing-24h aggregates unchanged"
        );
        let recent_after: Vec<i64> = store.recent(500).unwrap().iter().map(|r| r.id).collect();
        assert_eq!(recent_after, recent_before, "recent(500) still newest");

        // Idempotent: what remains expired is inside the
        // keep-newest window, so a second prune folds nothing and
        // cannot double-count.
        let report = store.prune_expired_usage_at(now).unwrap();
        assert_eq!(report.pruned_rows, 0);
        assert_eq!(store.get_usage_metrics().await.unwrap(), metrics_before);
        assert!(store.is_dirty(), "prune marks portable state dirty");
    }

    #[tokio::test]
    async fn daily_usage_unions_raw_rows_and_rollup_exactly() {
        // Wave 65 batch B: a day split between raw rows and
        // an already-folded rollup row sums both; statuses
        // classify like `totals` (302/499 in requests
        // only); a corrupt negative cost never cancels
        // priced spend; the range is [from, to).
        let store = SqliteStore::open_in_memory().await.unwrap();
        let day = 1_700_006_400; // a UTC day start
                                 // Raw: success (estimated), failure, 302, 499,
                                 // unpriced success, negative-cost success.
        insert_raw_row(
            &store,
            day + 10,
            0,
            200,
            10,
            5,
            true,
            100,
            0,
            500,
            false,
            false,
        );
        insert_raw_row(
            &store,
            day + 20,
            1,
            500,
            20,
            0,
            false,
            100,
            0,
            300,
            false,
            false,
        );
        insert_raw_row(
            &store,
            day + 30,
            2,
            302,
            1,
            1,
            false,
            100,
            0,
            0,
            false,
            false,
        );
        insert_raw_row(
            &store,
            day + 40,
            3,
            499,
            2,
            2,
            false,
            100,
            0,
            0,
            false,
            false,
        );
        insert_raw_row(
            &store,
            day + 50,
            0,
            200,
            7,
            3,
            false,
            100,
            0,
            0,
            false,
            true,
        );
        insert_raw_row(
            &store,
            day + 60,
            1,
            200,
            1,
            1,
            false,
            100,
            0,
            -50,
            false,
            false,
        );
        // Outside the range on both sides.
        insert_raw_row(
            &store,
            day - 1,
            0,
            200,
            99,
            99,
            false,
            100,
            0,
            99,
            false,
            false,
        );
        insert_raw_row(
            &store,
            day + 2 * 86_400,
            0,
            200,
            99,
            99,
            false,
            100,
            0,
            99,
            false,
            false,
        );
        // Folded history: same day plus the next day.
        {
            let conn = store.conn.lock();
            conn.execute(
                "INSERT INTO usage_rollup (day, provider, served_model, requests, succeeded,
                                           failed, prompt_tokens, completion_tokens,
                                           priced_cost_micros, estimated_rows, unpriced_rows)
                 VALUES (?1, 'p1', 'p1/m1', 4, 3, 1, 40, 9, 700, 2, 1),
                        (?2, 'p2', 'p2/m2', 2, 2, 0, 8, 4, 0, 0, 2)",
                rusqlite::params![day, day + 86_400],
            )
            .unwrap();
        }

        let daily = store.daily_usage(day, day + 2 * 86_400).unwrap();
        assert_eq!(daily.len(), 2);
        assert_eq!(
            daily[0],
            DailyUsage {
                day_start_ts: day,
                requests: 10,
                succeeded: 6,
                failed: 2,
                prompt_tokens: 81,
                completion_tokens: 21,
                estimated_rows: 3,
                cost_micros: 1_500,
                unpriced_rows: 2,
            }
        );
        assert_eq!(
            daily[1],
            DailyUsage {
                day_start_ts: day + 86_400,
                requests: 2,
                succeeded: 2,
                failed: 0,
                prompt_tokens: 8,
                completion_tokens: 4,
                estimated_rows: 0,
                cost_micros: 0,
                unpriced_rows: 2,
            },
            "rollup-only day: zero priced cost with unpriced rows is a floor"
        );
        assert!(
            store.daily_usage(day, day).unwrap().is_empty(),
            "empty range is empty, not an error"
        );
    }

    #[tokio::test]
    async fn model_aggregates_grouped_keys_and_exact_p50() {
        // Key derivation and exclusions, exact p50 under the cap:
        // a combo-addressed row counts for both the served
        // provider/model key and the requested combo id; an
        // already-prefixed served id is not prefixed twice; an
        // empty provider leaves the served id bare; cached and
        // daily-budget rows are not upstream evidence.
        let store = SqliteStore::open_in_memory().await.unwrap();
        let now = now_secs();
        let insert = |requested: &str,
                      served: &str,
                      provider: &str,
                      status: i64,
                      latency: i64,
                      cached: i64,
                      error_code: Option<&str>| {
            store
                .conn
                .lock()
                .execute(
                    "INSERT INTO usage (ts, requested_model, served_model, provider, combo,
                                        status, streamed, prompt_tokens, completion_tokens,
                                        usage_estimated, latency_ms, failovers, cost_micros,
                                        role, cached, error_code, unpriced)
                     VALUES (?1, ?2, ?3, ?4, NULL, ?5, 0, 0, 0, 0, ?6, 0, 0, NULL, ?7, ?8, 0)",
                    rusqlite::params![
                        now, requested, served, provider, status, latency, cached, error_code
                    ],
                )
                .unwrap();
        };
        // Combo-addressed success, served unprefixed.
        insert("chain", "m1", "p1", 200, 123, 0, None);
        // Direct success, served already prefixed; failure too.
        insert("p1/m1", "p1/m1", "p1", 200, 223, 0, None);
        insert("p1/m1", "p1/m1", "p1", 200, 323, 0, None);
        insert("p1/m1", "p1/m1", "p1", 500, 999, 0, None);
        // Empty provider: bare served key, no requested duplicate.
        insert("bare", "bare", "", 200, 50, 0, None);
        // Excluded rows.
        insert("p1/m1", "p1/m1", "p1", 200, 1, 1, None);
        insert(
            "p1/m1",
            "p1/m1",
            "p1",
            429,
            1,
            0,
            Some("daily_budget_exceeded"),
        );
        // Non-upstream outcomes never count as model failures.
        // Wave 82 batch B: the zero-contact local refusals
        // (data-policy / price-ceiling / bad-request) join
        // the exclusion list — they demoted models they
        // never contacted.
        for (status, code) in [
            (499, "client_disconnected"),
            (404, "model_not_found"),
            (503, "overloaded"),
            (400, "invalid_request"),
            (403, "data_policy"),
            (403, "price_ceiling"),
            (400, "bad_request"),
        ] {
            insert("p1/m1", "p1/m1", "p1", status, 1, 0, Some(code));
        }
        // A hostile upstream stating a local exclusion code
        // books prefixed (`upstream:...`, wave 82 batch B)
        // and still counts as the failure it is.
        insert(
            "p1/m1",
            "p1/m1",
            "p1",
            429,
            1,
            0,
            Some("upstream:daily_budget_exceeded"),
        );

        let aggregates = store
            .get_model_usage_aggregates(Duration::from_secs(24 * 60 * 60))
            .await
            .unwrap();
        let served = &aggregates["p1/m1"];
        assert_eq!(
            served.samples, 5,
            "4 local-evidence rows + the prefixed hostile failure"
        );
        assert_eq!(served.success_samples, 3);
        assert_eq!(
            served.latency_p50_ms,
            Some(223),
            "exact nearest-rank p50 of [123, 223, 323], not the 250 bucket bound"
        );
        let combo = &aggregates["chain"];
        assert_eq!(combo.samples, 1);
        assert_eq!(combo.latency_p50_ms, Some(123));
        assert_eq!(aggregates["bare"].samples, 1);
        assert_eq!(aggregates.len(), 3, "no double-prefixed or excluded keys");
    }

    #[tokio::test]
    async fn model_aggregates_p50_uses_histogram_beyond_exact_cap() {
        // Regression: the aggregate used to load every row in the
        // window plus a latency vector per key, unbounded. Beyond
        // EXACT_LATENCY_MAX_ROWS success samples the p50 comes
        // from the fixed-bucket histogram (bucket bound), while
        // counts stay exact.
        let store = SqliteStore::open_in_memory().await.unwrap();
        let now = now_secs();
        let rows = EXACT_LATENCY_MAX_ROWS + 1;
        store
            .conn
            .lock()
            .execute(
                "WITH RECURSIVE c(x) AS (
                     SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < ?2
                 )
                 INSERT INTO usage (ts, requested_model, served_model, provider, combo,
                                    status, streamed, prompt_tokens, completion_tokens,
                                    usage_estimated, latency_ms, failovers, cost_micros,
                                    role, cached, error_code, unpriced)
                 SELECT ?1, 'p/m', 'p/m', 'p', NULL, 200, 0, 0, 0, 0, 123, 0, 0,
                        NULL, 0, NULL, 0
                 FROM c",
                rusqlite::params![now, rows as i64],
            )
            .unwrap();
        let aggregates = store
            .get_model_usage_aggregates(Duration::from_secs(24 * 60 * 60))
            .await
            .unwrap();
        let agg = &aggregates["p/m"];
        assert_eq!(agg.samples, rows, "counts exact beyond the cap");
        assert_eq!(agg.success_samples, rows);
        assert_eq!(
            agg.latency_p50_ms,
            Some(150),
            "123ms sits in the (100, 150] bucket once exact samples are capped"
        );
    }

    #[tokio::test]
    async fn prune_floor_protects_rows_younger_than_48h() {
        // Retention of 1 day must still never fold rows younger
        // than 48h: the budget day and trailing-24h aggregates
        // read raw. The 24h-old rows are seeded *before* the
        // filler so the keep-newest window cannot mask the floor.
        let store = SqliteStore::open_in_memory().await.unwrap();
        let now = now_secs();
        for _ in 0..100 {
            insert_raw_row(
                &store,
                now - 49 * 3_600,
                0,
                200,
                1,
                1,
                false,
                100,
                0,
                10,
                false,
                false,
            );
        }
        for _ in 0..100 {
            insert_raw_row(
                &store,
                now - 24 * 3_600,
                0,
                200,
                1,
                1,
                false,
                100,
                0,
                10,
                false,
                false,
            );
        }
        for _ in 0..5_100 {
            insert_raw_row(&store, now, 0, 200, 1, 1, false, 100, 0, 10, false, false);
        }
        store.set_usage_retention_days(Some(1));
        let report = store.prune_expired_usage_at(now).unwrap();
        assert_eq!(report.cutoff_ts, Some(now - 48 * 3_600), "48h floor wins");
        assert_eq!(report.pruned_rows, 100, "only the 49h-old rows fold");
        assert_eq!(store.recent(100_000).unwrap().len(), 5_200);
        assert_eq!(store.totals().unwrap().requests, 5_300);
    }

    #[tokio::test]
    async fn keep_forever_retention_prunes_nothing() {
        let store = SqliteStore::open_in_memory().await.unwrap();
        let now = now_secs();
        for _ in 0..5_100 {
            insert_raw_row(
                &store,
                now - 365 * 24 * 3_600,
                0,
                200,
                1,
                1,
                false,
                100,
                0,
                10,
                false,
                false,
            );
        }
        for retention in [Some(0), None] {
            store.set_usage_retention_days(retention);
            assert_eq!(store.usage_retention_days(), None);
            let report = store.prune_expired_usage_at(now).unwrap();
            assert_eq!(report.pruned_rows, 0);
            assert_eq!(report.cutoff_ts, None);
        }
        assert_eq!(store.recent(100_000).unwrap().len(), 5_100);
        // Default is 90 days.
        let fresh = SqliteStore::open_in_memory().await.unwrap();
        assert_eq!(
            fresh.usage_retention_days(),
            Some(DEFAULT_USAGE_RETENTION_DAYS)
        );
    }

    #[tokio::test]
    async fn percentiles_become_bucket_bounds_once_rollup_contributes() {
        // Documented approximation: exact while raw-only and small;
        // once folded rows contribute, p50 reports the containing
        // bucket's upper bound. Counts and the mean stay exact.
        let store = SqliteStore::open_in_memory().await.unwrap();
        let now = now_secs();
        for _ in 0..6_000 {
            insert_raw_row(
                &store,
                now - 100 * 24 * 3_600,
                0,
                200,
                1,
                1,
                false,
                123,
                0,
                10,
                false,
                false,
            );
        }
        for _ in 0..100 {
            insert_raw_row(&store, now, 0, 200, 1, 1, false, 123, 0, 10, false, false);
        }
        let before = store.get_usage_metrics().await.unwrap();
        assert_eq!(before.p50_latency_ms, 123, "exact from raw samples");
        assert_eq!(before.avg_latency_ms, 123);

        let report = store.prune_expired_usage_at(now).unwrap();
        assert_eq!(report.pruned_rows, 1_100);
        let after = store.get_usage_metrics().await.unwrap();
        assert_eq!(after.requests, before.requests);
        assert_eq!(after.avg_latency_ms, 123, "mean stays exact");
        assert_eq!(
            after.p50_latency_ms, 150,
            "123ms sits in the (100, 150] bucket"
        );
        assert_eq!(after.p95_latency_ms, 150);
        assert_eq!(after.p99_latency_ms, 150);
    }

    #[tokio::test]
    async fn budget_spend_query_uses_covering_index() {
        let store = SqliteStore::open_in_memory().await.unwrap();
        let conn = store.conn.lock();
        let mut stmt = conn
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT total(CASE WHEN cost_micros > 0 THEN cost_micros ELSE 0 END)
                 FROM usage
                 WHERE ts >= 0 AND ts <= 9999999999",
            )
            .unwrap();
        let plan: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(
            plan.iter()
                .any(|line| line.contains("COVERING INDEX idx_usage_ts_cost")),
            "spend sum must be a covering-index scan: {plan:?}"
        );
    }

    #[tokio::test]
    async fn new_database_gets_incremental_auto_vacuum() {
        let (path, dir) = temp_db("auto-vacuum");
        for suffix in ["", "-wal", "-shm"] {
            std::fs::remove_file(format!("{path}{suffix}")).ok();
        }
        let store = SqliteStore::open(&path).await.unwrap();
        store.flush().await.unwrap();
        drop(store);
        let conn = rusqlite::Connection::open(&path).unwrap();
        let mode: i64 = conn
            .query_row("PRAGMA auto_vacuum", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, 2, "2 = INCREMENTAL on a brand-new database");
        drop(conn);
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
                ..Default::default()
            },
        )]));
        store.record_usage(&record("p/m1")).await.unwrap();
        store.flush().await.unwrap();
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

    #[tokio::test]
    async fn v1_database_migrates_additively() {
        // Golden v1 fixture (batch 4b): schema as batch 4a left it
        // — user_version=1, additive columns present, the four old
        // usage indexes, a priced row and a stated-free row
        // (tokens, zero cost, exact unpriced=0). Opening must add
        // the empty rollup, drop the unused indexes, create the
        // covering index, stamp the current version, keep every
        // row, and NOT
        // re-run the v1 unpriced backfill over the stated-free row.
        let (path, dir) = temp_db("v1-to-v2");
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
            CREATE INDEX idx_usage_ts ON usage (ts DESC);
            CREATE INDEX idx_usage_provider ON usage (provider);
            CREATE INDEX idx_usage_model ON usage (served_model);
            CREATE INDEX idx_usage_role ON usage (role);
            INSERT INTO usage (ts, requested_model, served_model, provider, combo, status,
                streamed, prompt_tokens, completion_tokens, usage_estimated,
                latency_ms, failovers, cost_micros, role, cached, error_code, unpriced) VALUES
                (1700000001, 'p/m1', 'p/m1', 'p', 'chain', 200, 0, 10, 5, 0, 42, 0, 500, 'chat', 0, NULL, 0),
                (1700000002, 'free/m', 'free/m', 'free', NULL, 200, 0, 10, 5, 0, 42, 0, 0, NULL, 0, NULL, 0);
            PRAGMA user_version = 1;",
        );
        let store = SqliteStore::open(&path).await.unwrap();
        assert_eq!(store.recent(10).unwrap().len(), 2, "no row moves or dies");
        let totals = store.totals().unwrap();
        assert_eq!(totals.requests, 2);
        assert_eq!((totals.prompt_tokens, totals.completion_tokens), (20, 10));
        let breakdown = store.get_cost_breakdown().await.unwrap();
        assert_eq!(breakdown.total_micros, 500);
        assert_eq!(
            breakdown.unpriced_rows, 0,
            "v1 backfill must not re-run over exact rows"
        );
        assert_eq!(store.get_usage_metrics().await.unwrap().requests, 2);

        let conn = rusqlite::Connection::open(&path).unwrap();
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        let mut stmt = conn
            .prepare(
                "SELECT name FROM sqlite_master
                 WHERE type = 'index' AND name LIKE 'idx_%' ORDER BY name",
            )
            .unwrap();
        let indexes: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        // The covering ts/cost index plus the partial
        // request_id (schema v7) and trace_id (schema v9)
        // lookup indexes and the usage_tag index (schema
        // v10); the old per-dimension indexes stay
        // dropped.
        assert_eq!(
            indexes,
            vec![
                "idx_usage_request_id".to_string(),
                "idx_usage_tag_tag".to_string(),
                "idx_usage_trace_id".to_string(),
                "idx_usage_ts_cost".to_string()
            ]
        );
        drop(stmt);
        let rollup_rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM usage_rollup", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            rollup_rows, 0,
            "rollup starts empty; nothing folded at open"
        );
        // Existing database: auto-vacuum mode is not forced (that
        // would need a full VACUUM we never run on startup).
        let mode: i64 = conn
            .query_row("PRAGMA auto_vacuum", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, 0, "existing DB keeps its auto_vacuum mode");
        drop(conn);

        // Writes and a reopen both work on the migrated schema.
        store.append(record("p/m1"));
        store.flush().await.unwrap();
        assert_eq!(store.recent(10).unwrap().len(), 3);
        let reopened = SqliteStore::open(&path).await.unwrap();
        assert_eq!(reopened.totals().unwrap().requests, 3);
        assert_eq!(
            reopened.get_cost_breakdown().await.unwrap().total_micros,
            500
        );
        std::fs::remove_dir_all(dir).ok();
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

    #[tokio::test]
    async fn catalog_snapshot_round_trips_and_upserts_single_row() {
        let (path, dir) = temp_db("catalog-snapshot");
        let store = SqliteStore::open(&path).await.unwrap();
        assert_eq!(store.get_catalog_snapshot().await.unwrap(), None);
        let snap = CatalogSnapshot {
            url: "https://feed.example/catalog.json".to_string(),
            generated_at: Some(1_700_000_000),
            saved_at: 1_700_000_100,
            payload: "{\"providers\":[]}".to_string(),
        };
        store.save_catalog_snapshot(&snap).await.unwrap();
        assert!(store.is_dirty(), "portable mode must flush the snapshot");
        assert_eq!(store.get_catalog_snapshot().await.unwrap(), Some(snap));
        // Upsert replaces the single row, never accumulates.
        let snap2 = CatalogSnapshot {
            url: "https://other.example/feed.json".to_string(),
            generated_at: None,
            saved_at: 1_700_000_200,
            payload: "{\"providers_catalog\":[]}".to_string(),
        };
        store.save_catalog_snapshot(&snap2).await.unwrap();
        assert_eq!(store.get_catalog_snapshot().await.unwrap(), Some(snap2));
        drop(store);
        // Survives reopen (the restart-replay path), schema version
        // unchanged by the additive table.
        let reopened = SqliteStore::open(&path).await.unwrap();
        assert!(reopened.get_catalog_snapshot().await.unwrap().is_some());
        let version: i64 = reopened
            .conn
            .lock()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn catalog_snapshot_delete_removes_row_and_is_idempotent() {
        // The over-cap snapshot path deletes the prior row so a
        // restart cannot replay it and resurrect delisted
        // providers; deleting with no row saved is a no-op.
        let (path, dir) = temp_db("catalog-snapshot-delete");
        let store = SqliteStore::open(&path).await.unwrap();
        store.delete_catalog_snapshot().await.unwrap();
        assert_eq!(store.get_catalog_snapshot().await.unwrap(), None);
        let snap = CatalogSnapshot {
            url: "https://feed.example/catalog.json".to_string(),
            generated_at: Some(1_700_000_000),
            saved_at: 1_700_000_100,
            payload: "{\"providers\":[]}".to_string(),
        };
        store.save_catalog_snapshot(&snap).await.unwrap();
        assert!(store.get_catalog_snapshot().await.unwrap().is_some());
        store.delete_catalog_snapshot().await.unwrap();
        assert!(store.is_dirty(), "portable mode must flush the deletion");
        assert_eq!(store.get_catalog_snapshot().await.unwrap(), None);
        store.delete_catalog_snapshot().await.unwrap();
        drop(store);
        // The deletion survives reopen: restart replay is empty.
        let reopened = SqliteStore::open(&path).await.unwrap();
        assert_eq!(reopened.get_catalog_snapshot().await.unwrap(), None);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn catalog_snapshot_over_cap_refused_on_save_and_load() {
        // Regression (audit): the 8 MiB cap was save-side only;
        // a row written by anything else was read whole and
        // replayed. Both ends now enforce it.
        let (path, dir) = temp_db("catalog-snapshot-cap");
        let store = SqliteStore::open(&path).await.unwrap();
        let oversized = CatalogSnapshot {
            url: "https://feed.example/catalog.json".to_string(),
            generated_at: None,
            saved_at: 1,
            payload: "x".repeat(MAX_CATALOG_SNAPSHOT_PAYLOAD_BYTES + 1),
        };
        let err = store
            .save_catalog_snapshot(&oversized)
            .await
            .expect_err("over-cap save refused");
        assert!(matches!(err, BackendError::Invalid(_)), "{err}");
        // Bypass the save path (hand-edited / older-build row):
        // load refuses it without materializing the payload.
        store
            .conn
            .lock()
            .execute(
                "INSERT INTO catalog_snapshot (id, url, generated_at, saved_at, payload) \
                 VALUES (1, ?1, NULL, 1, ?2)",
                rusqlite::params![oversized.url, oversized.payload],
            )
            .unwrap();
        let err = store
            .get_catalog_snapshot()
            .await
            .expect_err("over-cap row refused on load");
        assert!(matches!(err, BackendError::Invalid(_)), "{err}");
        assert!(err.to_string().contains("cap"), "{err}");
        drop(store);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn evidence_snapshot_round_trips_upserts_and_caps_wave97() {
        // Wave 97 batch B: persisted evidence seed for the
        // assignment/models caches. Single-row upsert,
        // survives reopen, payload cap on save and load,
        // additive table (schema version unchanged).
        let (path, dir) = temp_db("evidence-snapshot");
        let store = SqliteStore::open(&path).await.unwrap();
        assert_eq!(store.get_evidence_snapshot().await.unwrap(), None);
        let snap = EvidenceSnapshot {
            saved_at: 1_700_000_100,
            payload: "{\"v\":1}".to_string(),
        };
        store.save_evidence_snapshot(&snap).await.unwrap();
        assert!(store.is_dirty(), "portable mode must flush the seed");
        assert_eq!(store.get_evidence_snapshot().await.unwrap(), Some(snap));
        let snap2 = EvidenceSnapshot {
            saved_at: 1_700_000_200,
            payload: "{\"v\":1,\"proven\":[]}".to_string(),
        };
        store.save_evidence_snapshot(&snap2).await.unwrap();
        assert_eq!(store.get_evidence_snapshot().await.unwrap(), Some(snap2));
        let oversized = EvidenceSnapshot {
            saved_at: 1,
            payload: "x".repeat(MAX_EVIDENCE_SNAPSHOT_PAYLOAD_BYTES + 1),
        };
        let err = store
            .save_evidence_snapshot(&oversized)
            .await
            .expect_err("over-cap save refused");
        assert!(matches!(err, BackendError::Invalid(_)), "{err}");
        store
            .conn
            .lock()
            .execute(
                "INSERT INTO evidence_snapshot (id, saved_at, payload) \
                 VALUES (1, 1, ?1) \
                 ON CONFLICT(id) DO UPDATE SET saved_at = 1, payload = ?1",
                rusqlite::params![oversized.payload],
            )
            .unwrap();
        let err = store
            .get_evidence_snapshot()
            .await
            .expect_err("over-cap row refused on load");
        assert!(matches!(err, BackendError::Invalid(_)), "{err}");
        drop(store);
        let reopened = SqliteStore::open(&path).await.unwrap();
        let version: i64 = reopened
            .conn
            .lock()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn readonly_store_reads_seeded_db_without_mutating_it() {
        let (path, dir) = temp_db("readonly");
        {
            let store = SqliteStore::open(&path).await.unwrap();
            store.record_usage(&record("chain")).await.unwrap();
            store.save_alias("free", "daily-free").await.unwrap();
            store.flush().await.unwrap();
        }
        // Checkpoint so no -wal/-shm remain: the read-only open
        // must not recreate them.
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .unwrap();
        }
        for suffix in ["-wal", "-shm"] {
            std::fs::remove_file(format!("{path}{suffix}")).ok();
        }
        let mtime_before = std::fs::metadata(&path).unwrap().modified().unwrap();
        // Read-only file and directory: any write attempt (WAL
        // setup, schema creation, journal) would fail here.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        }
        // Root bypasses file permissions, so under root the
        // chmod above would not actually constrain the open
        // (SQLite would happily create -wal/-shm). Run the reads
        // in a privilege-dropped child then, so the read-only
        // directory is genuinely enforced either way.
        #[cfg(unix)]
        let as_root = std::fs::read_to_string("/proc/self/status")
            .map(|status| {
                status
                    .lines()
                    .find_map(|l| l.strip_prefix("Uid:"))
                    .and_then(|rest| rest.split_whitespace().next())
                    .is_some_and(|uid| uid == "0")
            })
            .unwrap_or(false);
        #[cfg(not(unix))]
        let as_root = false;
        if as_root {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                use std::os::unix::process::CommandExt;
                // The test binary lives under a home directory the
                // dropped-privilege child cannot traverse; stage a
                // world-executable copy next to the database.
                let child_bin = dir.join("readonly-child-bin");
                std::fs::copy(std::env::current_exe().unwrap(), &child_bin).unwrap();
                std::fs::set_permissions(&child_bin, std::fs::Permissions::from_mode(0o755))
                    .unwrap();
                let status = std::process::Command::new(&child_bin)
                    .args([
                        "--exact",
                        "sqlite::tests::readonly_child_helper",
                        "--nocapture",
                    ])
                    .env("VR_READONLY_CHILD_PATH", &path)
                    .uid(65534)
                    .gid(65534)
                    .output()
                    .expect("spawn privilege-dropped child");
                assert!(
                    status.status.success(),
                    "read-only child reads failed: {} {}",
                    String::from_utf8_lossy(&status.stdout),
                    String::from_utf8_lossy(&status.stderr)
                );
            }
        } else {
            let ro = open_readonly(&path).expect("read-only open");
            assert_eq!(ro.usage_metrics().unwrap().requests, 1);
            assert_eq!(ro.cost_breakdown().unwrap().by_provider.len(), 1);
            assert_eq!(
                ro.aliases().unwrap().get("free").map(String::as_str),
                Some("daily-free")
            );
            drop(ro);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        assert_eq!(
            std::fs::metadata(&path).unwrap().modified().unwrap(),
            mtime_before,
            "read-only reads must not touch the file"
        );
        for suffix in ["-wal", "-shm"] {
            assert!(
                !std::path::Path::new(&format!("{path}{suffix}")).exists(),
                "read-only open created {suffix}"
            );
        }
        std::fs::remove_dir_all(dir).ok();
    }

    /// Child-process half of
    /// `readonly_store_reads_seeded_db_without_mutating_it` when
    /// the suite runs as root: opened via `VR_READONLY_CHILD_PATH`
    /// with privileges dropped so the read-only directory binds.
    /// A no-op in a normal test run.
    #[test]
    fn readonly_child_helper() {
        let Ok(path) = std::env::var("VR_READONLY_CHILD_PATH") else {
            return;
        };
        let ro = open_readonly(&path).expect("read-only open in child");
        assert_eq!(ro.usage_metrics().unwrap().requests, 1);
        assert_eq!(ro.cost_breakdown().unwrap().by_provider.len(), 1);
        assert_eq!(
            ro.aliases().unwrap().get("free").map(String::as_str),
            Some("daily-free")
        );
    }

    #[test]
    fn readonly_store_missing_file_errors_and_creates_nothing() {
        let (path, dir) = temp_db("readonly-missing");
        let missing = dir.join("nope").join("usage.db");
        let err = open_readonly(&missing).err().expect("missing file errors");
        assert!(err.to_string().contains("read-only"), "{err}");
        assert!(!missing.exists(), "no file fabricated");
        assert!(!missing.parent().unwrap().exists(), "no directory created");
        let _ = path;
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn readonly_store_old_schema_is_a_named_error_not_zeros() {
        let (path, dir) = temp_db("readonly-old");
        // Pre-rollup schema: usage + aliases, no usage_rollup.
        raw_fixture(
            &path,
            "CREATE TABLE usage (id INTEGER PRIMARY KEY, ts INTEGER);
             CREATE TABLE aliases (alias TEXT PRIMARY KEY, target TEXT NOT NULL);",
        );
        let err = open_readonly(&path).err().expect("old schema refused");
        assert!(
            err.to_string().contains("usage_rollup"),
            "error names the missing table: {err}"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn readonly_store_newer_schema_is_a_named_error() {
        let (path, dir) = temp_db("readonly-newer");
        raw_fixture(
            &path,
            "CREATE TABLE usage (id INTEGER PRIMARY KEY);
             CREATE TABLE usage_rollup (day INTEGER);
             CREATE TABLE aliases (alias TEXT PRIMARY KEY, target TEXT NOT NULL);
             PRAGMA user_version = 99;",
        );
        let err = open_readonly(&path).err().expect("newer schema refused");
        assert!(err.to_string().contains("newer"), "{err}");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn immutable_fallback_refused_with_hot_journal_or_wal() {
        // Regression (audit): the immutable=1 fallback checked
        // only -wal. A non-empty rollback -journal (hot journal
        // awaiting rollback) must block it too — immutable would
        // silently skip the rollback and read an inconsistent
        // main file.
        let (path, dir) = temp_db("readonly-journal");
        let db = std::path::Path::new(&path);
        assert_eq!(immutable_fallback_blocker(db), None, "no sidecars");
        std::fs::write(sidecar_path(db, "-journal"), b"").unwrap();
        assert_eq!(
            immutable_fallback_blocker(db),
            None,
            "empty journal does not block"
        );
        std::fs::write(sidecar_path(db, "-journal"), b"hot").unwrap();
        assert_eq!(immutable_fallback_blocker(db), Some("-journal"));
        std::fs::remove_file(sidecar_path(db, "-journal")).unwrap();
        std::fs::write(sidecar_path(db, "-wal"), b"rows").unwrap();
        assert_eq!(immutable_fallback_blocker(db), Some("-wal"));
        std::fs::remove_dir_all(dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn immutable_fallback_refuses_non_utf8_path_instead_of_lossy_open() {
        use std::os::unix::ffi::OsStrExt;
        // A non-UTF-8 database path: sidecar checks must address
        // the real sidecars (OsStr-built), and the immutable URI
        // open must error rather than lossily naming another file.
        let (path, dir) = temp_db("readonly-nonutf8");
        let _ = path;
        let nonutf8_dir = dir.join(std::ffi::OsStr::from_bytes(b"db-\xff"));
        std::fs::create_dir_all(&nonutf8_dir).unwrap();
        let db = nonutf8_dir.join("usage.db");
        assert!(db.to_str().is_none());
        std::fs::write(sidecar_path(&db, "-journal"), b"hot").unwrap();
        assert_eq!(
            immutable_fallback_blocker(&db),
            Some("-journal"),
            "sidecar of the real (non-UTF-8) path is seen"
        );
        let err = match open_readonly_conn(&db, true) {
            Ok(_) => panic!("immutable open of non-UTF-8 path refused"),
            Err(e) => e,
        };
        assert!(err.to_string().contains("non-UTF-8"), "{err}");
        assert!(!db.exists(), "no lossy-named file opened or created");
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn readonly_store_totals_providers_proxies_match_writable() {
        // Regression (audit F1): totals/list_providers/proxies
        // existed only on the writable store, so CLI/MCP read
        // paths opened writable (migrations, writer thread) to
        // answer pure reads. The read-only equivalents must
        // return the same rows without touching the file.
        let (path, dir) = temp_db("readonly-read-set");
        {
            let store = SqliteStore::open(&path).await.unwrap();
            store.record_usage(&record("chain")).await.unwrap();
            store
                .upsert_provider(&RuntimeProvider {
                    id: "groq".into(),
                    display_name: None,
                    base_url: "https://example.test/v1".into(),
                    format: None,
                    auth_scheme: None,
                    auth_secret: None,
                    api_keys: vec!["sk-test".into()],
                    key_strategy: None,
                    headers: vec![],
                    models: vec![],
                    passthrough: false,
                    billing: None,
                    data_policy: None,
                    enabled: Some(true),
                    last_health_check: None,
                })
                .unwrap();
            store
                .save_proxy(&ProxyRecord {
                    id: "px".into(),
                    url: "https://proxy.example.test".into(),
                    tag: "direct".into(),
                    enabled: true,
                    weight: 1,
                })
                .await
                .unwrap();
            store.flush().await.unwrap();
        }
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .unwrap();
        }
        let bytes_before = std::fs::read(&path).unwrap();
        let ro = open_readonly(&path).expect("read-only open");
        let totals = ro.totals().unwrap();
        assert_eq!(totals.requests, 1);
        assert_eq!(totals.succeeded, 1);
        assert_eq!(totals.prompt_tokens, 10);
        let providers = ro.list_providers().unwrap();
        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0].id, "groq");
        assert_eq!(providers[0].api_keys, vec!["sk-test".to_string()]);
        let proxies = ro.proxies().unwrap();
        assert_eq!(proxies.len(), 1);
        assert_eq!(proxies[0].id, "px");
        drop(ro);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            bytes_before,
            "read-only reads must not modify the database file"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn readonly_store_reopens_when_database_file_is_replaced() {
        // Regression (audit): portable mode replaces the database
        // by atomic rename every snapshot flush, but the read-only
        // store held one connection forever — after the first
        // rename it pointed at the unlinked old inode and every
        // query kept succeeding on the frozen snapshot, so the
        // TUI dashboard silently froze. A query after a rename
        // must see the new file; a replacement that cannot be
        // opened (or a vanished file) must error rather than
        // serve the frozen snapshot, and a later valid
        // replacement must recover.
        async fn seed(path: &str, requests: usize) {
            for suffix in ["", "-wal", "-shm", "-journal"] {
                std::fs::remove_file(format!("{path}{suffix}")).ok();
            }
            let store = SqliteStore::open(path).await.unwrap();
            for _ in 0..requests {
                store.record_usage(&record("chain")).await.unwrap();
            }
            store.flush().await.unwrap();
            drop(store);
            // Checkpoint so every row is in the main file the
            // rename carries (the portable snapshot temp is a
            // standalone file the same way).
            let conn = rusqlite::Connection::open(path).unwrap();
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .unwrap();
            drop(conn);
            for suffix in ["-wal", "-shm"] {
                std::fs::remove_file(format!("{path}{suffix}")).ok();
            }
        }

        let (path, dir) = temp_db("readonly-replaced");
        let replacement = dir.join("replacement.db");
        let recovery = dir.join("recovery.db");
        seed(&path, 1).await;
        seed(&replacement.to_string_lossy(), 3).await;
        seed(&recovery.to_string_lossy(), 2).await;

        let ro = open_readonly(&path).expect("read-only open");
        assert_eq!(ro.usage_metrics().unwrap().requests, 1);

        // The portable snapshot rename, sidecars and all.
        rename_snapshot_into_place(&replacement, Path::new(&path)).unwrap();
        assert_eq!(
            ro.usage_metrics().unwrap().requests,
            3,
            "query after an atomic rename must read the new file, \
             not the unlinked old inode"
        );
        // Every read surface follows the replacement, not just
        // the one that happened to reopen.
        assert_eq!(ro.totals().unwrap().requests, 3);

        // A replacement that is not a database errors instead of
        // serving the frozen snapshot...
        let garbage = dir.join("garbage.db");
        std::fs::write(&garbage, b"not a database").unwrap();
        rename_snapshot_into_place(&garbage, Path::new(&path)).unwrap();
        assert!(
            ro.usage_metrics().is_err(),
            "unopenable replacement must error, not serve frozen data"
        );

        // ...and the failed reopen does not poison the store: the
        // next valid replacement is picked up.
        rename_snapshot_into_place(&recovery, Path::new(&path)).unwrap();
        assert_eq!(ro.usage_metrics().unwrap().requests, 2);

        // A vanished file errors too, never frozen success.
        std::fs::remove_file(&path).unwrap();
        assert!(
            ro.usage_metrics().is_err(),
            "deleted database must error, not serve frozen data"
        );
        drop(ro);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn readonly_store_missing_provider_proxy_tables_is_named_error() {
        // The expanded read set requires providers/proxies too:
        // a database without them is refused by name instead of
        // being migrated by a read (or reporting empty lists).
        let (path, dir) = temp_db("readonly-no-providers");
        raw_fixture(
            &path,
            "CREATE TABLE usage (id INTEGER PRIMARY KEY);
             CREATE TABLE usage_rollup (day INTEGER);
             CREATE TABLE aliases (alias TEXT PRIMARY KEY, target TEXT NOT NULL);",
        );
        let err = open_readonly(&path).err().expect("missing tables refused");
        assert!(
            err.to_string().contains("providers"),
            "error names the missing table: {err}"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn portable_hydration_missing_file_starts_empty_and_creates_nothing() {
        // Regression (audit F3): hydration opened the disk image
        // READ_WRITE|CREATE, so an exists()->open race (or a
        // missing parent) fabricated an empty database file. A
        // missing file is now a deliberate empty start and
        // nothing is created; the first flush creates the file.
        let (path, dir) = temp_db("portable-missing");
        let _ = path;
        let missing = dir.join("nope").join("usage.db");
        let store = SqliteStore::open_portable(&missing).expect("empty start");
        assert_eq!(store.totals().unwrap().requests, 0);
        assert!(!missing.exists(), "hydration must not create the file");
        assert!(
            !missing.parent().unwrap().exists(),
            "hydration must not create directories"
        );
        drop(store);
        // An existing zero-byte file hydrates as empty too, and
        // is left exactly as found.
        let empty = dir.join("empty.db");
        std::fs::write(&empty, b"").unwrap();
        let store = SqliteStore::open_portable(&empty).expect("empty file hydrates");
        assert_eq!(store.totals().unwrap().requests, 0);
        drop(store);
        assert_eq!(std::fs::metadata(&empty).unwrap().len(), 0);
        // A path that exists but is not a database file is an
        // error, never a silent empty start over real state.
        let err = SqliteStore::open_portable(&dir)
            .err()
            .expect("directory path refused");
        assert!(
            err.to_string().contains(&dir.display().to_string()),
            "error names the path: {err}"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn portable_hydration_reads_disk_without_modifying_it() {
        let (path, dir) = temp_db("portable-readonly-hydration");
        {
            let store = SqliteStore::open(&path).await.unwrap();
            store.record_usage(&record("chain")).await.unwrap();
            store.flush().await.unwrap();
        }
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .unwrap();
        }
        let bytes_before = std::fs::read(&path).unwrap();
        let portable = SqliteStore::open_portable(&path).expect("hydration");
        assert_eq!(portable.totals().unwrap().requests, 1);
        drop(portable);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            bytes_before,
            "hydration is a read: the disk image must not change"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// Seed a disk database with one usage row, then close it and
    /// wait for the writer thread's connection to actually close
    /// (checkpointing/deleting the WAL): a late checkpoint after
    /// portable hydration is indistinguishable from a peer write
    /// to the clobber guard, and would make these tests race the
    /// very refusal they assert on the peer.
    async fn seed_disk(path: &str, model: &str) {
        {
            let store = SqliteStore::open(path).await.unwrap();
            store.append(record(model));
            store.flush().await.unwrap();
        }
        let wal = sidecar_path(Path::new(path), "-wal");
        for _ in 0..500 {
            if !wal.exists() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("seed WAL never checkpointed away: {}", wal.display());
    }

    fn requested_models(store: &SqliteStore) -> Vec<String> {
        store
            .recent(10)
            .unwrap()
            .into_iter()
            .map(|r| r.record.requested_model)
            .collect()
    }

    #[tokio::test]
    async fn portable_peer_flush_is_refused_not_clobbered() {
        // Two portable stores hydrated from the same file simulate
        // two portable processes on one database: the second
        // flusher must refuse instead of silently overwriting the
        // first process's snapshot (last-flusher-wins), keep its
        // dirty flag, and leave the peer's data intact on disk.
        let (path, dir) = temp_db("portable-peer-clobber");
        seed_disk(&path, "seed").await;
        let a = SqliteStore::open_portable(&path).unwrap();
        let b = SqliteStore::open_portable(&path).unwrap();
        a.append(record("peer-a"));
        a.flush().await.unwrap();
        a.flush_to_disk(&path).expect("first flusher wins the file");
        assert!(!a.is_dirty());

        b.append(record("peer-b"));
        b.flush().await.unwrap();
        let err = b
            .flush_to_disk(&path)
            .expect_err("second flusher must refuse, not clobber");
        assert!(
            err.to_string().contains("refusing to overwrite"),
            "error names the refusal: {err}"
        );
        assert!(b.is_dirty(), "refused flush keeps the dirty flag set");

        let check = SqliteStore::open_portable(&path).unwrap();
        assert_eq!(check.totals().unwrap().requests, 2);
        let models = requested_models(&check);
        assert!(models.iter().any(|m| m == "peer-a"), "{models:?}");
        assert!(!models.iter().any(|m| m == "peer-b"), "{models:?}");
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn portable_missing_file_race_is_refused() {
        // Both processes hydrated from a missing file (empty
        // start). Once one creates the file, the other's flush
        // must refuse: the file appearing where none existed at
        // hydration is another process's state.
        let (path, dir) = temp_db("portable-missing-race");
        let a = SqliteStore::open_portable(&path).unwrap();
        let b = SqliteStore::open_portable(&path).unwrap();
        a.append(record("peer-a"));
        a.flush().await.unwrap();
        a.flush_to_disk(&path)
            .expect("first flush creates the file");

        b.append(record("peer-b"));
        b.flush().await.unwrap();
        let err = b
            .flush_to_disk(&path)
            .expect_err("file appearing after hydration must refuse");
        assert!(
            err.to_string().contains("refusing to overwrite"),
            "error names the refusal: {err}"
        );
        assert!(b.is_dirty(), "refused flush keeps the dirty flag set");

        let check = SqliteStore::open_portable(&path).unwrap();
        assert_eq!(check.totals().unwrap().requests, 1);
        assert_eq!(requested_models(&check), vec!["peer-a".to_string()]);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn portable_legitimate_flush_sequence_passes() {
        // The guard must not false-positive on the single-owner
        // lifecycle: flush, mutate, flush again, drop, rehydrate,
        // mutate, flush — plus a clean re-flush (shutdown syncs
        // unconditionally).
        let (path, dir) = temp_db("portable-legit-sequence");
        {
            let store = SqliteStore::open_portable(&path).unwrap();
            store.append(record("one"));
            store.flush().await.unwrap();
            store.flush_to_disk(&path).expect("first flush");
            assert!(!store.is_dirty());
            store.append(record("two"));
            store.flush().await.unwrap();
            store
                .flush_to_disk(&path)
                .expect("second flush after mutation");
            store.flush_to_disk(&path).expect("clean re-flush");
        }
        let store = SqliteStore::open_portable(&path).unwrap();
        assert_eq!(store.totals().unwrap().requests, 2);
        store.append(record("three"));
        store.flush().await.unwrap();
        store.flush_to_disk(&path).expect("flush after rehydrate");
        drop(store);
        let check = SqliteStore::open_portable(&path).unwrap();
        assert_eq!(check.totals().unwrap().requests, 3);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn portable_flush_refuses_after_disk_peer_commit() {
        // A disk-mode writer committing beside a running portable
        // store (the direct-CLI-write case) changes the file/WAL
        // under the portable snapshot: its next flush must refuse
        // rather than overwrite the disk writer's commit.
        let (path, dir) = temp_db("portable-disk-peer");
        seed_disk(&path, "seed").await;
        let portable = SqliteStore::open_portable(&path).unwrap();
        let disk = SqliteStore::open(&path).await.unwrap();
        disk.append(record("disk-peer"));
        disk.flush().await.unwrap();

        portable.append(record("portable"));
        portable.flush().await.unwrap();
        let err = portable
            .flush_to_disk(&path)
            .expect_err("disk peer commit must block the portable flush");
        assert!(
            err.to_string().contains("refusing to overwrite"),
            "error names the refusal: {err}"
        );
        assert!(portable.is_dirty(), "refused flush keeps dirty set");
        assert_eq!(disk.totals().unwrap().requests, 2);
        drop(portable);
        drop(disk);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn portable_flush_removes_sidecars_for_non_db_extension() {
        // Sidecar deletion must append `-wal`/`-shm` to the whole
        // file name, not assume a `.db` extension: for
        // `usage.data` the old `with_extension("db-wal")` deleted
        // `usage.db-wal` and left the real sidecars beside the
        // renamed snapshot.
        let (_path, dir) = temp_db("portable-sidecar-ext");
        let path = dir.join("usage.data");
        let store = SqliteStore::open_portable(&path).unwrap();
        std::fs::write(sidecar_path(&path, "-wal"), b"stale").unwrap();
        std::fs::write(sidecar_path(&path, "-shm"), b"stale").unwrap();
        store.append(record("one"));
        store.flush().await.unwrap();
        store.flush_to_disk(&path).expect("flush");
        assert!(!sidecar_path(&path, "-wal").exists(), "-wal removed");
        assert!(!sidecar_path(&path, "-shm").exists(), "-shm removed");
        let check = SqliteStore::open_portable(&path).unwrap();
        assert_eq!(check.totals().unwrap().requests, 1);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn portable_hydration_with_leftover_wal_flushes_cleanly() {
        // A crashed disk writer leaves a content-bearing -wal
        // beside the main file. Hydration reads through it, arms
        // its stamp on the post-hydration state, and the first
        // flush must succeed (deleting the sidecars it absorbed)
        // instead of refusing against its own baseline.
        let (path, dir) = temp_db("portable-leftover-wal");
        seed_disk(&path, "seed").await;
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute(
                "INSERT INTO usage (ts, requested_model, served_model, provider,
                                    status, streamed, prompt_tokens,
                                    completion_tokens, usage_estimated,
                                    latency_ms, failovers)
                 VALUES (1, 'wal-row', 'p/m1', 'p', 200, 0, 10, 5, 0, 42, 0)",
                [],
            )
            .unwrap();
            // Crash-like exit: the connection never closes, so the
            // WAL is never checkpointed away.
            std::mem::forget(conn);
        }
        let wal = sidecar_path(Path::new(&path), "-wal");
        assert!(
            std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0) > 0,
            "leftover WAL present"
        );
        let portable = SqliteStore::open_portable(&path).expect("hydration over WAL");
        assert_eq!(portable.totals().unwrap().requests, 2);
        portable.append(record("after"));
        portable.flush().await.unwrap();
        portable
            .flush_to_disk(&path)
            .expect("flush against own WAL baseline");
        drop(portable);
        let check = SqliteStore::open_portable(&path).unwrap();
        assert_eq!(check.totals().unwrap().requests, 3);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn hydration_stamp_accepts_only_sidecar_shrinkage() {
        // Closing our own read-only hydration connection may
        // checkpoint the WAL, shrinking or deleting the sidecar:
        // that sidecar-only shrinkage becomes the baseline. A
        // sidecar that appeared/grew/was replaced, or any main
        // file change, is a peer writing mid-hydration.
        fn sidecar(len: u64) -> Option<SidecarStamp> {
            Some(SidecarStamp {
                len,
                mtime: None,
                #[cfg(unix)]
                dev: 1,
                #[cfg(unix)]
                ino: 2,
            })
        }
        fn stamp(wal: Option<SidecarStamp>) -> Option<DiskStamp> {
            Some(DiskStamp {
                len: 4096,
                mtime: None,
                header: [7u8; 100],
                header_len: 100,
                wal,
                journal: None,
                #[cfg(unix)]
                dev: 1,
                #[cfg(unix)]
                ino: 3,
            })
        }
        let before = stamp(sidecar(12_392));
        assert!(hydration_stamp_acceptable(&before, &stamp(sidecar(12_392))));
        assert!(hydration_stamp_acceptable(&before, &stamp(sidecar(0))));
        assert!(hydration_stamp_acceptable(&before, &stamp(None)));
        assert!(!hydration_stamp_acceptable(
            &before,
            &stamp(sidecar(16_488))
        ));
        // Same length, different identity (mtime): replaced.
        let mut replaced = sidecar(12_392).unwrap();
        replaced.mtime = Some(SystemTime::UNIX_EPOCH);
        assert!(!hydration_stamp_acceptable(&before, &stamp(Some(replaced))));
        // Sidecar appearing where none was: peer activity.
        assert!(!hydration_stamp_acceptable(
            &stamp(None),
            &stamp(sidecar(0))
        ));
        // Main file changed (peer rename/rewrite): never accepted,
        // whatever the sidecars did.
        let mut renamed = stamp(None).unwrap();
        renamed.header[24] = 8;
        assert!(!hydration_stamp_acceptable(&before, &Some(renamed)));
        assert!(!hydration_stamp_acceptable(&before, &None));
        assert!(!hydration_stamp_acceptable(&None, &stamp(None)));
        assert!(hydration_stamp_acceptable(&None, &None));
    }

    #[test]
    fn backup_stall_is_bounded_and_progress_resets_it() {
        // Regression (audit F3/F9): run_to_completion retries
        // Busy/Locked forever while the caller holds a
        // connection mutex. A permanent stall must error within
        // the deadline; progress must reset the stall clock so
        // a merely contended backup still completes.
        use rusqlite::backup::StepResult;
        use std::cell::Cell;

        let calls = Cell::new(0u32);
        let started = Instant::now();
        let err = run_backup_bounded_with(
            || {
                calls.set(calls.get() + 1);
                Ok(StepResult::Busy)
            },
            Duration::from_millis(60),
            "test backup",
        )
        .expect_err("permanent Busy must give up");
        assert!(err.to_string().contains("busy/locked"), "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "gave up promptly, not spun: {:?}",
            started.elapsed()
        );
        assert!(calls.get() < 100, "bounded retries: {}", calls.get());

        // Busy, progress, Locked, done: each stall is well
        // under the deadline and More resets the clock.
        let script = [
            StepResult::Busy,
            StepResult::Busy,
            StepResult::More,
            StepResult::Locked,
            StepResult::Locked,
            StepResult::Done,
        ];
        let idx = Cell::new(0usize);
        run_backup_bounded_with(
            || {
                let r = script[idx.get().min(script.len() - 1)];
                idx.set(idx.get() + 1);
                Ok(r)
            },
            Duration::from_secs(5),
            "test backup",
        )
        .expect("contended but progressing backup completes");
    }

    #[test]
    fn journal_mode_wal_verification() {
        // Regression (audit F6): pragma_update(journal_mode=WAL)
        // silently leaves a rollback journal in place when the
        // switch cannot happen; the returned mode is now
        // checked and a non-WAL result warned about.
        assert!(journal_mode_is_wal("wal"));
        assert!(journal_mode_is_wal("WAL"));
        assert!(!journal_mode_is_wal("delete"));
        assert!(!journal_mode_is_wal("truncate"));
        assert!(!journal_mode_is_wal("memory"));
        // And a writable disk open really lands in WAL here.
        let (path, dir) = temp_db("journal-wal");
        let store = SqliteStore::open_sync(&path).unwrap();
        let mode: String = store
            .conn
            .lock()
            .pragma_query_value(None, "journal_mode", |r| r.get(0))
            .unwrap();
        assert!(journal_mode_is_wal(&mode), "mode is {mode}");
        drop(store);
        std::fs::remove_dir_all(dir).ok();
    }
    // -- wave 12 storage-bug regressions --------------------------

    #[tokio::test]
    async fn wave12_writer_retries_past_external_lock_instead_of_dropping() {
        // External BEGIN IMMEDIATE held past the 5s busy timeout:
        // the accepted row must survive via writer retry, not be
        // silently discarded after record_usage returned Ok(cost).
        let (path, dir) = temp_db("wave12-lock-retry");
        let store = SqliteStore::open(&path).await.unwrap();
        store
            .set_rate(
                "p/m1",
                Rates {
                    prompt_micros: 1_000_000,
                    completion_micros: 1_000_000,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let locker = rusqlite::Connection::open(&path).unwrap();
        locker.execute_batch("BEGIN IMMEDIATE").unwrap();
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(6));
            locker.execute_batch("ROLLBACK").unwrap();
        });
        let cost = store.record_usage(&record("p/m1")).await.unwrap();
        assert_eq!(cost, Some(15));
        store.flush().await.unwrap();
        releaser.join().unwrap();
        assert_eq!(
            store.get_spend_micros_since(0).await.unwrap(),
            15,
            "row accepted by record_usage must not vanish under lock contention"
        );
        assert_eq!(store.totals().unwrap().requests, 1);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn spend_and_catalog_snapshot_do_not_block_worker_wave91() {
        // Wave 91 batch B: the spend scan and catalog
        // snapshot get/save held the connection mutex inline
        // on a tokio worker. With the mutex held elsewhere,
        // a current-thread runtime must still tick while
        // each call waits on the blocking pool.
        fn assert_ticks_while_blocked<F, Fut>(label: &'static str, call: F)
        where
            F: FnOnce(Arc<SqliteStore>) -> Fut + Send + 'static,
            Fut: std::future::Future<Output = BackendResult<String>> + Send + 'static,
        {
            let store = Arc::new(SqliteStore::open_sync(":memory:").unwrap());
            let guard = store.conn.lock();
            let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();
            let worker_store = store.clone();
            let worker = std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                rt.block_on(async move {
                    let task = tokio::spawn(call(worker_store));
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    let _ = ready_tx.send(());
                    task.await.expect("call task")
                })
            });
            let ticked = ready_rx.recv_timeout(Duration::from_secs(2)).is_ok();
            drop(guard);
            let result = worker.join().expect("worker thread");
            assert!(ticked, "{label} blocked the tokio worker");
            result.unwrap_or_else(|e| panic!("{label} failed after release: {e}"));
        }
        assert_ticks_while_blocked("spend scan", |store| async move {
            store
                .get_spend_micros_since(0)
                .await
                .map(|spend| spend.to_string())
        });
        assert_ticks_while_blocked("catalog snapshot load", |store| async move {
            store
                .get_catalog_snapshot()
                .await
                .map(|snapshot| format!("{:?}", snapshot.map(|s| s.payload.len())))
        });
        assert_ticks_while_blocked("catalog snapshot save", |store| async move {
            store
                .save_catalog_snapshot(&CatalogSnapshot {
                    url: "https://example.invalid/feed".to_string(),
                    generated_at: None,
                    saved_at: 1,
                    payload: "{}".to_string(),
                })
                .await
                .map(|()| "saved".to_string())
        });
    }

    #[tokio::test]
    async fn abandoned_flush_does_not_steal_pending_drop_error_wave91() {
        // Wave 91 batch B: a flush whose caller timed out /
        // disconnected (reply receiver dropped) still ran in
        // the writer and consumed the one-shot dropped-row
        // error, so the next real flush reported success over
        // a lost accepted row. The abandoned flush must leave
        // the pending error for the first live flush.
        let store = SqliteStore::open(":memory:").await.unwrap();
        store
            .writer_health
            .record_drop("wave91 test drop".to_string());
        let (tx, rx) = oneshot::channel();
        drop(rx);
        store.tx.send(Message::Flush(tx)).await.unwrap();
        let err = store
            .flush()
            .await
            .expect_err("live flush must still report the dropped row");
        assert!(err.to_string().contains("dropped"), "{err}");
        store
            .flush()
            .await
            .expect("reported exactly once, then flush recovers");
    }

    // Holding the connection mutex across the awaits is
    // the point of the test: it wedges the writer.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn record_usage_enqueue_bounded_when_writer_wedged_wave106() {
        // Wave 106 batch B: `record_usage` awaited the
        // bounded writer queue unbounded. A wedged writer
        // (connection mutex held by an abandoned scan)
        // filled the queue and every later non-streaming
        // success response hung forever after the upstream
        // had already answered. The enqueue is bounded
        // now; past the bound the row drops loudly
        // (counted, surfaced by the next flush) instead
        // of hanging the response.
        let store = SqliteStore::open(":memory:").await.unwrap();
        let guard = store.conn.lock();
        // Fill the writer queue behind the wedged writer.
        let mut filled = 0usize;
        while store
            .tx
            .try_send(Message::Usage(Box::new(record("p/m1"))))
            .is_ok()
        {
            filled += 1;
            assert!(filled <= WRITER_CAPACITY + 1, "queue must be bounded");
        }
        assert!(filled >= WRITER_CAPACITY - 1, "queue filled: {filled}");
        let started = std::time::Instant::now();
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            store.record_usage_bounded(&record("p/m1"), Duration::from_millis(200)),
        )
        .await
        .expect("record enqueue must answer within its bound, not hang");
        assert!(started.elapsed() < Duration::from_secs(2));
        let err = result.expect_err("wedged writer queue must error, not accept");
        assert!(err.to_string().contains("timed out"), "{err}");
        assert_eq!(store.dropped_usage_rows(), 1, "drop counted loudly");
        drop(guard);
        // The queued rows land; the first flush surfaces
        // the dropped row exactly once, then recovers.
        let err = store
            .flush()
            .await
            .expect_err("flush surfaces the enqueue drop");
        assert!(err.to_string().contains("dropped"), "{err}");
        store.flush().await.expect("flush recovers after report");
        assert_eq!(
            store.record_usage(&record("p/m1")).await.unwrap(),
            None,
            "writer accepts again after the wedge clears"
        );
        store.flush().await.expect("final flush");
    }

    // Holding the connection mutex across the awaits is
    // the point of the test: it wedges the writer.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn flush_bounded_when_writer_wedged_wave107() {
        // Wave 107 batch B: `flush()` awaited both the
        // bounded-queue send and the writer reply
        // unbounded at the storage layer. Request-path
        // callers were flight/wrapper-bounded, but the
        // periodic portable snapshot awaited it bare:
        // one wedged writer parked that task forever,
        // so no snapshot ever retried (admin state
        // included) even though the dirty flag stood.
        // The flush is bounded at the layer now; past
        // the bound it errors honestly instead of
        // certifying completeness, and the abandoned
        // flush message leaves any dropped-row report
        // pending for the first live flush.
        let store = SqliteStore::open(":memory:").await.unwrap();
        let guard = store.conn.lock();
        let mut filled = 0usize;
        while store
            .tx
            .try_send(Message::Usage(Box::new(record("p/m1"))))
            .is_ok()
        {
            filled += 1;
            assert!(filled <= WRITER_CAPACITY + 1, "queue must be bounded");
        }
        assert!(filled >= WRITER_CAPACITY - 1, "queue filled: {filled}");
        let started = std::time::Instant::now();
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            store.flush_bounded(Duration::from_millis(200)),
        )
        .await
        .expect("flush must answer within its bound, not hang");
        assert!(started.elapsed() < Duration::from_secs(2));
        let err = result.expect_err("wedged writer flush must error, not certify");
        assert!(err.to_string().contains("timed out"), "{err}");
        drop(guard);
        store
            .flush()
            .await
            .expect("flush recovers once the wedge clears");
    }

    #[tokio::test]
    async fn writer_prune_yields_to_queued_flush_wave92() {
        // Wave 92 batch B: the writer prune ran up to 20
        // batches of 5,000 rows without receiving, so a
        // flush (and every usage row) queued behind it
        // waited for the whole 100k-row check. The prune
        // now yields to queued messages between smaller
        // batches: a flush queued as the prune starts
        // answers while most of the backlog still stands.
        let store = SqliteStore::open_in_memory().await.unwrap();
        let old_ts = now_secs() - 200 * 86_400;
        {
            let conn = store.conn.lock();
            conn.execute(
                "WITH RECURSIVE c(x) AS (
                     SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 65000
                 )
                 INSERT INTO usage (ts, requested_model, served_model, provider,
                     status, streamed, prompt_tokens, completion_tokens,
                     usage_estimated, latency_ms, failovers, cost_micros,
                     cached, unpriced)
                 SELECT ?1, 'm', 'm', 'p', 200, 0, 1, 1, 0, 1, 0, 1, 0, 0
                 FROM c",
                [old_ts],
            )
            .unwrap();
        }
        // A second writer on the same connection with an
        // immediate first prune; the store's own writer is
        // idle inside its first-prune delay.
        let (tx, rx) = mpsc::channel::<Message>(16);
        spawn_writer(
            store.conn.clone(),
            rx,
            store.dirty.clone(),
            Arc::new(AtomicI64::new(90)),
            Arc::new(Mutex::new(PruneClock::seeded(
                now_secs(),
                Some(now_secs()),
                Instant::now(),
            ))),
            Arc::new(WriterHealth::new()),
            Duration::ZERO,
        )
        .unwrap();
        let (reply_tx, reply_rx) = oneshot::channel();
        tx.send(Message::Flush(reply_tx)).await.unwrap();
        tokio::time::timeout(Duration::from_secs(30), reply_rx)
            .await
            .expect("flush answers during prune")
            .expect("writer alive")
            .expect("flush ok");
        let remaining: i64 = store
            .conn
            .lock()
            .query_row("SELECT COUNT(*) FROM usage", [], |r| r.get(0))
            .unwrap();
        assert!(
            remaining > KEEP_NEWEST_ROWS + 10_000,
            "flush answered only after the prune drained the backlog \
             (remaining {remaining}); prune must yield between batches"
        );
        drop(tx);
    }

    #[tokio::test]
    async fn wave12_writer_drop_surfaces_on_read_instead_of_stale_ok() {
        // A permanently failing insert (abort trigger) exhausts
        // bounded retries; the next flush-then-read must error
        // loudly instead of reporting spend that omits the row.
        let (path, dir) = temp_db("wave12-drop-surface");
        let store = SqliteStore::open(&path).await.unwrap();
        store
            .set_rate(
                "p/m1",
                Rates {
                    prompt_micros: 1_000_000,
                    completion_micros: 1_000_000,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TRIGGER wave12_block_usage BEFORE INSERT ON usage
                 BEGIN SELECT RAISE(ABORT, 'wave12 blocked'); END;",
            )
            .unwrap();
        }
        assert_eq!(store.record_usage(&record("p/m1")).await.unwrap(), Some(15));
        let spend = store.get_spend_micros_since(0).await;
        assert!(
            spend.is_err(),
            "dropped accepted row must surface as an error, got {spend:?}"
        );
        assert_eq!(store.dropped_usage_rows(), 1);
        // Once the failure is reported and the blocker removed,
        // the writer recovers and later rows land normally.
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch("DROP TRIGGER wave12_block_usage")
                .unwrap();
        }
        assert_eq!(store.record_usage(&record("p/m1")).await.unwrap(), Some(15));
        assert_eq!(store.get_spend_micros_since(0).await.unwrap(), 15);
        assert_eq!(
            store.dropped_usage_rows(),
            1,
            "counter is cumulative even after the error was reported"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn wave12_aggregate_overflow_saturates_never_errors() {
        let store = SqliteStore::open_in_memory().await.unwrap();
        let now = now_secs();
        {
            let conn = store.conn.lock();
            for provider in ["p1", "p2"] {
                conn.execute(
                    "INSERT INTO usage (ts, requested_model, served_model, provider, combo,
                        status, streamed, prompt_tokens, completion_tokens, usage_estimated,
                        latency_ms, failovers, cost_micros, role, cached, error_code, unpriced)
                     VALUES (?1, 'm', 'm', ?2, NULL, 200, 0, ?3, ?3, 0, ?3, 0, ?3, NULL, 0, NULL, 0)",
                    rusqlite::params![now, provider, i64::MAX],
                )
                .unwrap();
            }
        }
        let metrics = store.get_usage_metrics().await.unwrap();
        assert_eq!(metrics.total_cost_micros, i64::MAX as u64);
        assert_eq!(metrics.prompt_tokens, i64::MAX as u64);
        let breakdown = store.get_cost_breakdown().await.unwrap();
        assert_eq!(breakdown.total_micros, i64::MAX as u64);
        assert_eq!(breakdown.by_provider["p1"].cost_micros, i64::MAX as u64);
        let totals = store.totals().unwrap();
        assert_eq!(totals.prompt_tokens, i64::MAX as u64);
        assert_eq!(
            store.get_spend_micros_since(0).await.unwrap(),
            i64::MAX as u64,
            "spend saturates instead of integer-overflow error"
        );
    }

    #[test]
    fn wave12_future_schema_refused_before_any_ddl() {
        let (path, dir) = temp_db("wave12-future-no-ddl");
        raw_fixture(&path, "PRAGMA user_version = 999;");
        let err = SqliteStore::open_sync(&path)
            .err()
            .expect("future schema must be refused");
        assert!(err.to_string().contains("999"), "{err}");
        let conn = rusqlite::Connection::open(&path).unwrap();
        let tables: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tables, 0, "refused open must not create tables first");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn wave12_unwritable_schema_fails_at_open_named() {
        // catalog_snapshot missing a column, unknown NOT NULL
        // columns on non-usage tables, a missing primary key, and
        // wrong column affinity: each opens fine today and only
        // fails (or silently loses) writes later.
        for (name, ddl, needle) in [
            (
                "wave12-catalog-missing",
                "CREATE TABLE catalog_snapshot (id INTEGER PRIMARY KEY, url TEXT NOT NULL,
                    generated_at INTEGER, saved_at INTEGER NOT NULL);",
                "catalog_snapshot",
            ),
            (
                "wave12-providers-notnull",
                "CREATE TABLE providers (id TEXT PRIMARY KEY, payload TEXT NOT NULL,
                    tenant TEXT NOT NULL);",
                "tenant",
            ),
            (
                "wave12-rollup-notnull",
                "CREATE TABLE usage_rollup (day INTEGER NOT NULL, provider TEXT NOT NULL,
                    served_model TEXT NOT NULL, combo TEXT NOT NULL DEFAULT '',
                    role TEXT NOT NULL DEFAULT '', requests INTEGER NOT NULL DEFAULT 0,
                    succeeded INTEGER NOT NULL DEFAULT 0, failed INTEGER NOT NULL DEFAULT 0,
                    prompt_tokens INTEGER NOT NULL DEFAULT 0,
                    completion_tokens INTEGER NOT NULL DEFAULT 0,
                    cost_micros INTEGER NOT NULL DEFAULT 0,
                    priced_cost_micros INTEGER NOT NULL DEFAULT 0,
                    estimated_sum INTEGER NOT NULL DEFAULT 0,
                    estimated_rows INTEGER NOT NULL DEFAULT 0,
                    unpriced_rows INTEGER NOT NULL DEFAULT 0,
                    streamed_sum INTEGER NOT NULL DEFAULT 0,
                    failovers INTEGER NOT NULL DEFAULT 0,
                    latency_sum_ms INTEGER NOT NULL DEFAULT 0,
                    h0 INTEGER NOT NULL DEFAULT 0, h1 INTEGER NOT NULL DEFAULT 0,
                    h2 INTEGER NOT NULL DEFAULT 0, h3 INTEGER NOT NULL DEFAULT 0,
                    h4 INTEGER NOT NULL DEFAULT 0, h5 INTEGER NOT NULL DEFAULT 0,
                    h6 INTEGER NOT NULL DEFAULT 0, h7 INTEGER NOT NULL DEFAULT 0,
                    h8 INTEGER NOT NULL DEFAULT 0, h9 INTEGER NOT NULL DEFAULT 0,
                    h10 INTEGER NOT NULL DEFAULT 0, h11 INTEGER NOT NULL DEFAULT 0,
                    h12 INTEGER NOT NULL DEFAULT 0, h13 INTEGER NOT NULL DEFAULT 0,
                    h14 INTEGER NOT NULL DEFAULT 0, h15 INTEGER NOT NULL DEFAULT 0,
                    h16 INTEGER NOT NULL DEFAULT 0, h17 INTEGER NOT NULL DEFAULT 0,
                    h18 INTEGER NOT NULL DEFAULT 0, h19 INTEGER NOT NULL DEFAULT 0,
                    h20 INTEGER NOT NULL DEFAULT 0, h21 INTEGER NOT NULL DEFAULT 0,
                    h22 INTEGER NOT NULL DEFAULT 0, h23 INTEGER NOT NULL DEFAULT 0,
                    tenant TEXT NOT NULL,
                    PRIMARY KEY (day, provider, served_model, combo, role));",
                "tenant",
            ),
            (
                "wave12-combos-nopk",
                "CREATE TABLE combos (name TEXT, payload TEXT NOT NULL);",
                "combos",
            ),
            (
                "wave12-providers-intpk",
                "CREATE TABLE providers (id INTEGER PRIMARY KEY, payload TEXT NOT NULL);",
                "providers",
            ),
            (
                "wave12-providers-view",
                "CREATE VIEW providers AS SELECT 'x' AS id, 'y' AS payload;",
                "providers",
            ),
            (
                "wave12-rates-texttype",
                "CREATE TABLE rates (model TEXT PRIMARY KEY, prompt_micros TEXT NOT NULL,
                    completion_micros INTEGER NOT NULL);",
                "prompt_micros",
            ),
        ] {
            let (path, dir) = temp_db(name);
            raw_fixture(&path, ddl);
            let err = SqliteStore::open_sync(&path)
                .err()
                .unwrap_or_else(|| panic!("{name}: unwritable schema must fail at open"));
            assert!(
                err.to_string().contains(needle),
                "{name}: error must name {needle}: {err}"
            );
            std::fs::remove_dir_all(dir).ok();
        }
    }

    #[test]
    fn wave12_writer_survives_opening_runtime_drop() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let store = rt.block_on(async { SqliteStore::open_in_memory().await.unwrap() });
        drop(rt);
        let rt2 = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt2.block_on(async {
            store.record_usage(&record("p/m1")).await.unwrap();
            store.flush().await.unwrap();
            assert_eq!(store.totals().unwrap().requests, 1);
        });
    }

    #[tokio::test]
    async fn wave12_future_rows_excluded_from_spend_and_trailing_window() {
        let store = SqliteStore::open_in_memory().await.unwrap();
        store
            .set_rate(
                "p/m1",
                Rates {
                    prompt_micros: 1_000_000,
                    completion_micros: 1_000_000,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let now = now_secs();
        let mut past = record("p/m1");
        past.ts = now - 10;
        let mut future = record("p/m1");
        future.ts = now + 3600;
        store.record_usage(&past).await.unwrap();
        store.record_usage(&future).await.unwrap();
        assert_eq!(
            store.get_spend_micros_since(now - 86_400).await.unwrap(),
            15,
            "future-dated row must not count in today's spend"
        );
        let aggregates = store
            .get_model_usage_aggregates(Duration::from_secs(24 * 60 * 60))
            .await
            .unwrap();
        assert_eq!(aggregates["p/m1"].samples, 1);
    }

    #[tokio::test]
    async fn wave12_empty_path_is_an_error_not_ephemeral_db() {
        assert!(SqliteStore::open_sync("").is_err());
        assert!(SqliteStore::open_sync("   ").is_err());
        assert!(SqliteStore::open_portable("").is_err());
        assert!(crate::open_backend("").await.is_err());
        let store = SqliteStore::open_in_memory().await.unwrap();
        assert!(store.flush_to_disk("").is_err());
    }

    #[tokio::test]
    async fn wave12_latency_saturates_instead_of_wrapping_negative() {
        let store = SqliteStore::open_in_memory().await.unwrap();
        let mut r = record("p/m1");
        r.latency = Duration::from_millis(i64::MAX as u64);
        store.append(r);
        store.flush().await.unwrap();
        let rows = store.recent(1).unwrap();
        assert_eq!(
            rows[0].record.latency,
            Duration::from_millis(i64::MAX as u64)
        );
    }

    #[tokio::test]
    async fn wave12_zero_token_error_row_is_not_unpriced() {
        let store = SqliteStore::open_in_memory().await.unwrap();
        let mut r = record("unknown/model");
        r.provider = "unknown".into();
        r.served_model = "unknown/model".into();
        r.status = 429;
        r.prompt_tokens = 0;
        r.completion_tokens = 0;
        r.error_code = Some("daily_budget_exceeded".into());
        assert_eq!(store.record_usage(&r).await.unwrap(), Some(0));
        let breakdown = store.get_cost_breakdown().await.unwrap();
        assert_eq!(breakdown.unpriced_rows, 0);
        assert!(!store.recent(1).unwrap()[0].record.unpriced);
    }

    #[test]
    fn wave12_snapshot_tmp_path_never_collides_across_extensions() {
        // usage.db and usage.sqlite in one directory used to
        // share usage.tmp.<pid> via with_extension.
        let a = snapshot_tmp_path(Path::new("/tmp/x/usage.db"));
        let b = snapshot_tmp_path(Path::new("/tmp/x/usage.sqlite"));
        let a2 = snapshot_tmp_path(Path::new("/tmp/x/usage.db"));
        assert_ne!(a, b);
        assert_ne!(a, a2, "successive snapshots get unique temp names");
        assert!(
            a.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("usage.db.tmp."),
            "{a:?}"
        );
        assert!(
            b.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("usage.sqlite.tmp."),
            "{b:?}"
        );
    }

    #[tokio::test]
    async fn wave12_concurrent_flushes_to_sibling_extensions_both_land() {
        let dir = std::env::temp_dir().join(format!(
            "vr-wave12-flush-ext-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("usage.db");
        let sqlite_path = dir.join("usage.sqlite");
        let a = SqliteStore::open_sync(":memory:").unwrap();
        let b = SqliteStore::open_sync(":memory:").unwrap();
        a.append(record("a/m"));
        b.append(record("b/m"));
        a.flush().await.unwrap();
        b.flush().await.unwrap();
        std::thread::scope(|scope| {
            let ha = scope.spawn(|| a.flush_to_disk(&db_path));
            let hb = scope.spawn(|| b.flush_to_disk(&sqlite_path));
            ha.join().unwrap().unwrap();
            hb.join().unwrap().unwrap();
        });
        for (path, model) in [(&db_path, "a/m"), (&sqlite_path, "b/m")] {
            let reopened = SqliteStore::open_sync(path).unwrap();
            let rows = reopened.recent(1).unwrap();
            assert_eq!(rows[0].record.requested_model, model);
        }
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn wave12_prune_fold_overflow_saturates_instead_of_wedging() {
        // 6,000 expired rows at i64::MAX cost: the fold's sums
        // and upsert merge must saturate, not error (an erroring
        // prune also blocks the delete, wedging retention).
        let store = SqliteStore::open_in_memory().await.unwrap();
        let now = now_secs();
        let old = now - 100 * 86_400;
        {
            let conn = store.conn.lock();
            conn.execute(
                "WITH RECURSIVE seq(n) AS (
                     SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 6000
                 )
                 INSERT INTO usage (ts, requested_model, served_model, provider, combo,
                     status, streamed, prompt_tokens, completion_tokens, usage_estimated,
                     latency_ms, failovers, cost_micros, role, cached, error_code, unpriced)
                 SELECT ?1, 'm', 'm', 'p', NULL, 200, 0, ?2, 0, 0, 0, 0, ?2,
                        NULL, 0, NULL, 0
                 FROM seq",
                rusqlite::params![old, i64::MAX],
            )
            .unwrap();
        }
        let report = store.prune_expired_usage_at(now).unwrap();
        assert_eq!(report.pruned_rows, 1000, "newest 5,000 stay raw");
        let breakdown = store.get_cost_breakdown().await.unwrap();
        assert_eq!(breakdown.total_micros, i64::MAX as u64);
        let metrics = store.get_usage_metrics().await.unwrap();
        assert_eq!(metrics.requests, 6000);
        assert_eq!(metrics.total_cost_micros, i64::MAX as u64);
    }
    // ---- storage audit fix batch regressions ----

    fn insert_cost_row(
        store: &SqliteStore,
        ts: i64,
        cost_micros: i64,
        prompt_tokens: i64,
        completion_tokens: i64,
        role: Option<&str>,
    ) {
        store
            .conn
            .lock()
            .execute(
                "INSERT INTO usage (ts, requested_model, served_model, provider, combo,
                    status, streamed, prompt_tokens, completion_tokens, usage_estimated,
                    latency_ms, failovers, cost_micros, role, cached, error_code, unpriced)
                 VALUES (?1, 'p/m', 'p/m', 'p', NULL, 200, 0, ?2, ?3, 0, 10, 0, ?4, ?5,
                         0, NULL, 0)",
                rusqlite::params![ts, prompt_tokens, completion_tokens, cost_micros, role],
            )
            .unwrap();
    }

    fn insert_filler_rows(store: &SqliteStore, ts: i64, count: i64) {
        store
            .conn
            .lock()
            .execute(
                "WITH RECURSIVE seq(n) AS (
                     SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < ?2
                 )
                 INSERT INTO usage (ts, requested_model, served_model, provider, combo,
                     status, streamed, prompt_tokens, completion_tokens, usage_estimated,
                     latency_ms, failovers, cost_micros, role, cached, error_code, unpriced)
                 SELECT ?1, 'p/m', 'p/m', 'p', NULL, 200, 0, 1, 1, 0, 10, 0, 0,
                        NULL, 0, NULL, 0
                 FROM seq",
                rusqlite::params![ts, count],
            )
            .unwrap();
    }

    #[tokio::test]
    async fn audit_writer_insert_marks_dirty_after_commit() {
        // MED1: append/record_usage mark dirty *before* enqueue and
        // flush_to_disk clears it before the backup, so a row the
        // writer inserts after the snapshot was taken must re-mark
        // dirty itself or it is never re-snapshotted.
        let store = SqliteStore::open_in_memory().await.unwrap();
        store.dirty.store(false, Ordering::Relaxed);
        write_usage(&store.conn, &store.dirty, &record("m")).unwrap();
        assert!(
            store.is_dirty(),
            "a committed usage insert must mark the store dirty"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn audit_database_files_are_owner_only() {
        // MED2: provider payloads hold plaintext API keys, so the
        // database file (fresh, pre-existing, and portable snapshot
        // alike) is 0600 regardless of umask or a prior chmod.
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let (path, dir) = temp_db("audit-perms");
        for suffix in ["", "-wal", "-shm"] {
            std::fs::remove_file(format!("{path}{suffix}")).ok();
        }
        let store = SqliteStore::open(&path).await.unwrap();
        store.append(record("m"));
        store.flush().await.unwrap();
        assert_eq!(mode(Path::new(&path)), 0o600, "fresh database is 0600");
        for suffix in ["-wal", "-shm"] {
            let sidecar = format!("{path}{suffix}");
            if Path::new(&sidecar).exists() {
                assert_eq!(mode(Path::new(&sidecar)), 0o600, "{suffix} is 0600");
            }
        }
        // An operator-loosened (or pre-fix created) file is
        // re-restricted on open: 0600 always for a secrets file.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let reopened = SqliteStore::open(&path).await.unwrap();
        assert_eq!(mode(Path::new(&path)), 0o600, "reopen re-restricts to 0600");
        drop(reopened);
        drop(store);

        // Portable snapshot: the rename must not strip protection —
        // flushing over a 0644 target lands a 0600 file.
        let target = dir.join("snapshot.db");
        std::fs::write(&target, b"old").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
        let mem = SqliteStore::open_in_memory().await.unwrap();
        mem.append(record("m"));
        mem.flush().await.unwrap();
        mem.flush_to_disk(&target).unwrap();
        assert_eq!(mode(&target), 0o600, "snapshot target is 0600");
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn audit_negative_legacy_cost_never_offsets_spend() {
        // MED3: a corrupt/legacy negative cost row must not cancel
        // real spend in any total — spend, metrics, breakdown total
        // and breakdown lines all agree, before and after the rows
        // fold into the rollup.
        let store = SqliteStore::open_in_memory().await.unwrap();
        let now = now_secs();
        let old = now - 100 * 86_400;
        insert_cost_row(&store, old, 1_000, 10, 5, None);
        insert_cost_row(&store, old, -400, 10, 5, None);
        insert_cost_row(&store, old, -300, 0, 0, None);
        insert_cost_row(&store, old, 200, 0, 0, None);
        insert_filler_rows(&store, now, 5_000);

        assert_eq!(store.get_spend_micros_since(0).await.unwrap(), 1_200);
        assert_eq!(
            store.get_usage_metrics().await.unwrap().total_cost_micros,
            1_200
        );
        let breakdown = store.get_cost_breakdown().await.unwrap();
        assert_eq!(breakdown.total_micros, 1_200);
        assert_eq!(breakdown.by_provider["p"].cost_micros, 1_200);

        let report = store.prune_expired_usage_at(now).unwrap();
        assert_eq!(report.pruned_rows, 4);
        assert_eq!(
            store.get_usage_metrics().await.unwrap().total_cost_micros,
            1_200,
            "metrics total unchanged by the fold"
        );
        let breakdown = store.get_cost_breakdown().await.unwrap();
        assert_eq!(breakdown.total_micros, 1_200);
        assert_eq!(breakdown.by_provider["p"].cost_micros, 1_200);
    }

    #[tokio::test]
    async fn audit_failed_snapshot_rename_preserves_target_sidecars() {
        // LOW6: the snapshot rename must not delete the target's
        // -wal/-shm before it succeeds — a failed rename would lose
        // committed WAL data. Sidecars move aside and roll back.
        let dir = std::env::temp_dir().join(format!(
            "vr-audit-rename-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        // Target is a directory: renaming a file over it fails.
        let target = dir.join("target.db");
        std::fs::create_dir_all(&target).unwrap();
        let wal = dir.join("target.db-wal");
        let shm = dir.join("target.db-shm");
        std::fs::write(&wal, b"committed-wal").unwrap();
        std::fs::write(&shm, b"shm-index").unwrap();

        let store = SqliteStore::open_in_memory().await.unwrap();
        store.append(record("m"));
        store.flush().await.unwrap();
        assert!(store.flush_to_disk(&target).is_err());
        assert_eq!(
            std::fs::read(&wal).unwrap(),
            b"committed-wal",
            "failed rename must not lose the target WAL"
        );
        assert_eq!(std::fs::read(&shm).unwrap(), b"shm-index");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn audit_usage_id_must_be_rowid_alias() {
        // LOW7: `INT PRIMARY KEY`, `INTEGER PRIMARY KEY DESC`, and
        // WITHOUT ROWID are not rowid aliases — inserts omitting id
        // store NULL (or fail), breaking recent()/prune forever.
        // Open must refuse them, naming the rowid-alias requirement.
        let columns = |id_ddl: &str| {
            format!(
                "{id_ddl}, ts INTEGER NOT NULL, requested_model TEXT NOT NULL,
                 served_model TEXT NOT NULL, provider TEXT NOT NULL, combo TEXT,
                 status INTEGER NOT NULL, streamed INTEGER NOT NULL,
                 prompt_tokens INTEGER NOT NULL, completion_tokens INTEGER NOT NULL,
                 usage_estimated INTEGER NOT NULL, latency_ms INTEGER NOT NULL,
                 failovers INTEGER NOT NULL, cost_micros INTEGER NOT NULL DEFAULT 0,
                 role TEXT, cached INTEGER NOT NULL DEFAULT 0, error_code TEXT,
                 unpriced INTEGER NOT NULL DEFAULT 0"
            )
        };
        for (name, ddl) in [
            (
                "audit-int-pk",
                format!("CREATE TABLE usage ({});", columns("id INT PRIMARY KEY")),
            ),
            (
                "audit-int-pk-desc",
                format!(
                    "CREATE TABLE usage ({});",
                    columns("id INTEGER PRIMARY KEY DESC")
                ),
            ),
            (
                "audit-without-rowid",
                format!(
                    "CREATE TABLE usage ({}) WITHOUT ROWID;",
                    columns("id INTEGER PRIMARY KEY")
                ),
            ),
        ] {
            let (path, dir) = temp_db(name);
            raw_fixture(&path, &ddl);
            let err = SqliteStore::open_sync(&path)
                .err()
                .unwrap_or_else(|| panic!("open must reject {name}"));
            assert!(
                err.to_string().contains("rowid"),
                "{name}: error names the rowid-alias requirement: {err}"
            );
            std::fs::remove_dir_all(dir).ok();
        }
    }

    #[tokio::test]
    async fn audit_rollup_role_cardinality_is_capped() {
        // LOW9a: role is client-supplied (x-vibe-role); folding must
        // not retain unbounded distinct roles in the rollup forever.
        // Beyond the cap, roles fold into the __other__ bucket and
        // every count/cost stays exact.
        let store = SqliteStore::open_in_memory().await.unwrap();
        let now = now_secs();
        let old = now - 100 * 86_400;
        for i in 0..100 {
            insert_cost_row(&store, old, 10, 1, 1, Some(&format!("role-{i:03}")));
        }
        insert_filler_rows(&store, now, 5_000);
        let report = store.prune_expired_usage_at(now).unwrap();
        assert_eq!(report.pruned_rows, 100);

        let (distinct, other_requests, total_requests): (i64, i64, i64) = {
            let conn = store.conn.lock();
            conn.query_row(
                "SELECT COUNT(DISTINCT role),
                        COALESCE(SUM(CASE WHEN role = '__other__' THEN requests END), 0),
                        COALESCE(SUM(requests), 0)
                 FROM usage_rollup",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap()
        };
        assert_eq!(total_requests, 100, "no folded row is lost");
        assert!(
            distinct <= 65,
            "rollup retains at most 64 named roles + __other__, got {distinct}"
        );
        assert_eq!(other_requests, 36, "overflow roles fold into __other__");
        let breakdown = store.get_cost_breakdown().await.unwrap();
        assert_eq!(breakdown.total_micros, 1_000);
        assert_eq!(breakdown.by_role["__other__"].cost_micros, 360);
        assert_eq!(store.get_usage_metrics().await.unwrap().requests, 5_100);
    }

    #[tokio::test]
    async fn audit_rollup_served_model_cardinality_is_capped() {
        // Batch C audit: served_model was the uncapped rollup
        // dimension (passthrough model names are client-minted, so
        // folding retained every distinct name forever). Beyond
        // the cap, models fold into the __other__ bucket and every
        // count/cost stays exact, like roles.
        let store = SqliteStore::open_in_memory().await.unwrap();
        let now = now_secs();
        let old = now - 100 * 86_400;
        {
            let conn = store.conn.lock();
            for i in 0..600 {
                conn.execute(
                    "INSERT INTO usage (ts, requested_model, served_model, provider, combo,
                        status, streamed, prompt_tokens, completion_tokens, usage_estimated,
                        latency_ms, failovers, cost_micros, role, cached, error_code, unpriced)
                     VALUES (?1, ?2, ?2, 'p', NULL, 200, 0, 1, 1, 0, 10, 0, 10,
                             NULL, 0, NULL, 0)",
                    rusqlite::params![old, format!("p/model-{i:04}")],
                )
                .unwrap();
            }
        }
        insert_filler_rows(&store, now, 5_000);
        let before = store.get_usage_metrics().await.unwrap();
        assert_eq!(before.requests, 5_600);
        assert_eq!(before.total_cost_micros, 6_000);

        let report = store.prune_expired_usage_at(now).unwrap();
        assert_eq!(report.pruned_rows, 600);

        let (distinct, other_requests, total_requests, total_cost): (i64, i64, i64, i64) = {
            let conn = store.conn.lock();
            conn.query_row(
                "SELECT COUNT(DISTINCT served_model),
                        COALESCE(SUM(CASE WHEN served_model = '__other__'
                                          THEN requests END), 0),
                        COALESCE(SUM(requests), 0),
                        COALESCE(SUM(priced_cost_micros), 0)
                 FROM usage_rollup",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap()
        };
        assert_eq!(total_requests, 600, "no folded row is lost");
        assert_eq!(total_cost, 6_000, "folded cost is exact");
        assert!(
            distinct <= 513,
            "rollup retains at most 512 named models + __other__, got {distinct}"
        );
        assert_eq!(other_requests, 88, "overflow models fold into __other__");
        let breakdown = store.get_cost_breakdown().await.unwrap();
        assert_eq!(breakdown.total_micros, 6_000);
        assert_eq!(breakdown.by_model["__other__"].cost_micros, 880);
        let after = store.get_usage_metrics().await.unwrap();
        assert_eq!(after.requests, before.requests);
        assert_eq!(after.total_cost_micros, before.total_cost_micros);
    }

    #[tokio::test]
    async fn audit_first_prune_check_runs_soon_after_open() {
        // MED4: the first prune check used to be open+1h (or 1,000
        // inserts), so a frequently restarted quiet router might
        // never prune. It is now PRUNE_FIRST_DELAY after open —
        // still after the server synchronously applies config
        // retention — proven here with an injected short delay.
        assert_eq!(PRUNE_FIRST_DELAY, Duration::from_secs(60));
        let (path, dir) = temp_db("audit-first-prune");
        for suffix in ["", "-wal", "-shm"] {
            std::fs::remove_file(format!("{path}{suffix}")).ok();
        }
        let now = now_secs();
        {
            let seed = SqliteStore::open_sync(&path).unwrap();
            insert_cost_row(&seed, now - 100 * 86_400, 10, 1, 1, None);
            insert_filler_rows(&seed, now, 5_000);
            seed.flush().await.unwrap();
        }
        let store =
            SqliteStore::open_sync_inner(Path::new(&path), Duration::from_millis(50), now).unwrap();
        store.set_usage_retention_days(Some(90));
        // Poll for the writer's first prune to fold the expired row.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let rollup_requests: i64 = store
                .conn
                .lock()
                .query_row(
                    "SELECT COALESCE(SUM(requests), 0) FROM usage_rollup",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            if rollup_requests == 1 {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "first prune check did not fold the expired row soon after open"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(store.totals().unwrap().requests, 5_001);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn writer_survives_panicking_insert_and_keeps_writing() {
        // A panic inside one insert used to unwind the writer
        // thread: alive flipped false, nothing respawned it, and
        // every later row queued behind a dead writer. Now the
        // panicking row is a recorded drop (surfaced by flush,
        // exactly like an insert failure past retries) and the
        // writer keeps draining.
        let store = SqliteStore::open_in_memory().await.unwrap();
        store.append(record("__vibe_test_panic__"));
        let flush = store.flush().await;
        assert!(
            flush.is_err(),
            "panicked row must surface as a drop, got {flush:?}"
        );
        assert_eq!(store.dropped_usage_rows(), 1);
        assert!(
            store.check_writer_alive().is_ok(),
            "writer must still be alive after containing the panic"
        );
        // Later rows land normally.
        store.append(record("chain"));
        store.flush().await.unwrap();
        let rows = store.recent(10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].record.requested_model, "chain");
        assert_eq!(
            store.dropped_usage_rows(),
            1,
            "counter is cumulative even after the error was reported"
        );
    }

    // -- prune clock-skew guard -----------------------------------
    //
    // The prune cutoff derives from the wall clock and folding is
    // irreversible, so a forward wall-clock jump (NTP correction,
    // VM resume, skewed clock at startup) must not mass-fold live
    // raw history. `PruneClock` bounds the effective prune time
    // to monotonic elapsed + skew allowance per check.

    #[test]
    fn prune_clock_forward_jump_clamped_to_elapsed_plus_skew() {
        let t0 = Instant::now();
        let mut clock = PruneClock::seeded(1_000_000, None, t0);
        // Wall jumps a year forward 10 monotonic seconds later:
        // the effective now advances only elapsed + allowance.
        let jumped = 1_000_000 + 365 * 86_400;
        assert_eq!(
            clock.effective_now(jumped, t0 + Duration::from_secs(10)),
            1_000_000 + 10 + PRUNE_CLOCK_SKEW_SECS
        );
        // The next check steps the same bounded amount again — it
        // does not catch up to the skewed wall clock.
        assert_eq!(
            clock.effective_now(jumped, t0 + Duration::from_secs(20)),
            1_000_000 + 20 + 2 * PRUNE_CLOCK_SKEW_SECS
        );
    }

    #[test]
    fn prune_clock_never_retreats_on_backward_jump() {
        let t0 = Instant::now();
        let mut clock = PruneClock::seeded(1_000_000, None, t0);
        assert_eq!(
            clock.effective_now(1_003_600, t0 + Duration::from_secs(3_600)),
            1_003_600
        );
        // Wall falls back an hour-plus: effective now freezes.
        assert_eq!(
            clock.effective_now(900_000, t0 + Duration::from_secs(3_700)),
            1_003_600,
            "backward jump must not retreat the prune time"
        );
        // Once the wall clock catches back up past the frozen
        // value, normal advance resumes.
        assert_eq!(
            clock.effective_now(1_003_700, t0 + Duration::from_secs(3_800)),
            1_003_700
        );
    }

    #[test]
    fn prune_clock_normal_advance_passes_through() {
        let t0 = Instant::now();
        let mut clock = PruneClock::seeded(1_000_000, None, t0);
        // Wall and monotonic advance together: exact pass-through.
        assert_eq!(
            clock.effective_now(1_003_600, t0 + Duration::from_secs(3_600)),
            1_003_600
        );
        // Small wall jitter within the skew allowance also passes.
        assert_eq!(
            clock.effective_now(1_003_900, t0 + Duration::from_secs(3_660)),
            1_003_900
        );
    }

    #[test]
    fn prune_clock_seed_clamps_to_newest_stored_row() {
        let t0 = Instant::now();
        let now = 1_700_000_000;
        // Skewed wall at startup with history present: seed from
        // the newest row + allowance, not the wall clock.
        assert_eq!(
            PruneClock::seeded(now + 365 * 86_400, Some(now), t0).effective_now,
            now + PRUNE_CLOCK_SKEW_SECS
        );
        // Correct wall, old newest row (quiet router): seed lags
        // at the newest row — retention folds late, never early.
        assert_eq!(
            PruneClock::seeded(now, Some(now - 100 * 86_400), t0).effective_now,
            now - 100 * 86_400 + PRUNE_CLOCK_SKEW_SECS
        );
        // Future-dated rows never pull the seed past the wall.
        assert_eq!(
            PruneClock::seeded(now, Some(now + 365 * 86_400), t0).effective_now,
            now
        );
        // Empty table: nothing to protect, seed from the wall.
        assert_eq!(PruneClock::seeded(now, None, t0).effective_now, now);
    }

    /// Seed the skew-guard scenario: one row aged 100d (expired
    /// at 90d retention), one aged 80d (live), then 5,000 filler
    /// rows at `now` so the keep-newest window cannot mask the
    /// guard — both aged rows are fold-eligible by id.
    fn seed_skew_guard_rows(store: &SqliteStore, now: i64) {
        insert_cost_row(store, now - 100 * 86_400, 10, 1, 1, None);
        insert_cost_row(store, now - 80 * 86_400, 10, 1, 1, None);
        insert_filler_rows(store, now, 5_000);
    }

    #[tokio::test]
    async fn guarded_prune_with_forward_wall_jump_folds_only_expired() {
        // Wall clock jumps a year forward after open: the guarded
        // prune must fold only the genuinely expired 100d row,
        // not the live 80d row an unguarded cutoff would take.
        let store = SqliteStore::open_in_memory().await.unwrap();
        let now = now_secs();
        seed_skew_guard_rows(&store, now);
        store.set_usage_retention_days(Some(90));

        let report = store
            .prune_expired_usage_guarded(now + 365 * 86_400)
            .unwrap();
        assert_eq!(
            report.pruned_rows, 1,
            "only the 100d row folds; the 80d row survives the jump"
        );
        let cutoff = report.cutoff_ts.expect("retention enabled");
        assert!(
            cutoff < now - 80 * 86_400,
            "cutoff {cutoff} must stay behind the live 80d row"
        );
        assert_eq!(store.recent(100_000).unwrap().len(), 5_001);
        assert_eq!(store.totals().unwrap().requests, 5_002);

        // A second check under the same skewed wall steps the
        // effective now by another bounded allowance — still
        // nowhere near folding the 80d row.
        let report = store
            .prune_expired_usage_guarded(now + 365 * 86_400)
            .unwrap();
        assert_eq!(report.pruned_rows, 0);
        assert_eq!(store.recent(100_000).unwrap().len(), 5_001);
    }

    #[tokio::test]
    async fn skewed_wall_at_open_does_not_mass_fold() {
        // The wall clock is already a year ahead when the store
        // opens over existing history: the seed clamp (newest
        // stored row + allowance) must keep the first guarded
        // prune from folding the live 80d row. Without the clamp
        // the seed would be the skewed wall and both aged rows
        // would fold.
        let (path, dir) = temp_db("prune-clock-seed");
        for suffix in ["", "-wal", "-shm"] {
            std::fs::remove_file(format!("{path}{suffix}")).ok();
        }
        let now = now_secs();
        {
            let seed = SqliteStore::open_sync(&path).unwrap();
            seed_skew_guard_rows(&seed, now);
            seed.flush().await.unwrap();
        }
        let skewed_wall = now + 365 * 86_400;
        let store =
            SqliteStore::open_sync_inner(Path::new(&path), PRUNE_FIRST_DELAY, skewed_wall).unwrap();
        store.set_usage_retention_days(Some(90));
        let report = store.prune_expired_usage_guarded(skewed_wall).unwrap();
        assert_eq!(
            report.pruned_rows, 1,
            "only the 100d row folds; skewed-at-startup seed protects the 80d row"
        );
        assert_eq!(store.recent(100_000).unwrap().len(), 5_001);
        assert_eq!(store.totals().unwrap().requests, 5_002);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn v3_database_migrates_route_explanation_column() {
        // Fixture: a version-3 database (usage table without
        // `route_explanation`, stamped 3) with one old row.
        // Opening migrates to the current version, the old row reads null, new
        // rows round-trip, and the rollup never gains the column.
        let (path, dir) = temp_db("route-explanation-v3");
        {
            let store = SqliteStore::open(&path).await.unwrap();
            {
                let conn = store.conn.lock();
                conn.execute_batch(
                    "ALTER TABLE usage DROP COLUMN route_explanation;
                 INSERT INTO usage (ts, requested_model, served_model, provider, combo,
                    status, streamed, prompt_tokens, completion_tokens, usage_estimated,
                    latency_ms, failovers, cost_micros)
                 VALUES (1700000001, 'chain', 'a/x', 'a', 'chain', 200, 0, 10, 5, 0, 42, 1, 0);
                 PRAGMA user_version = 3;",
                )
                .unwrap();
            }
            store.flush().await.unwrap();
        }
        let store = SqliteStore::open(&path).await.unwrap();
        let version: i64 = store
            .conn
            .lock()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        let rollup_cols = table_columns(&store.conn.lock(), "usage_rollup").unwrap();
        assert!(
            !rollup_cols.iter().any(|c| c.name == "route_explanation"),
            "rollup must not carry per-request trails"
        );
        let rows = store.recent(10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].record.route_explanation, None,
            "pre-v4 row reads null"
        );

        let explanation = r#"{"v":1,"combo":"chain","chain_len":2,"served":"b/y","fell_back_past":1,"failovers":1,"truncated":false,"attempts":[]}"#;
        let mut rec = record("chain");
        rec.route_explanation = Some(explanation.to_string());
        store.append(rec);
        // Over-cap value stores null, never a truncated prefix.
        let mut big = record("chain");
        big.route_explanation = Some("x".repeat(crate::types::MAX_ROUTE_EXPLANATION_BYTES + 1));
        store.append(big);
        store.flush().await.unwrap();
        let rows = store.recent(10).unwrap();
        assert_eq!(rows[0].record.route_explanation, None, "over-cap dropped");
        assert_eq!(
            rows[1].record.route_explanation.as_deref(),
            Some(explanation)
        );
        drop(store);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn v4_database_migrates_operation_and_unit_columns() {
        // Fixture: a version-4 database (usage table without
        // `operation` or the unit-quantity columns, rates
        // without the unit-rate columns, stamped 4) with one
        // old row. Opening migrates to 6, the old row reads
        // `chat` with absent quantities (what it recorded —
        // side rows from before the columns are not
        // relabelled), and a side-operation row round-trips.
        let (path, dir) = temp_db("operation-v4");
        {
            let store = SqliteStore::open(&path).await.unwrap();
            {
                let conn = store.conn.lock();
                conn.execute_batch(
                    "ALTER TABLE usage DROP COLUMN operation;
                 ALTER TABLE usage DROP COLUMN images_returned;
                 ALTER TABLE usage DROP COLUMN speech_input_chars;
                 ALTER TABLE usage DROP COLUMN transcription_millis;
                 ALTER TABLE usage DROP COLUMN search_units_micro;
                 ALTER TABLE rates DROP COLUMN image_micros;
                 ALTER TABLE rates DROP COLUMN speech_char_micros;
                 ALTER TABLE rates DROP COLUMN transcription_second_micros;
                 ALTER TABLE rates DROP COLUMN search_unit_micros;
                 INSERT INTO rates (model, prompt_micros, completion_micros)
                 VALUES ('paid/m', 1000000, 1000000);
                 INSERT INTO usage (ts, requested_model, served_model, provider, combo,
                    status, streamed, prompt_tokens, completion_tokens, usage_estimated,
                    latency_ms, failovers, cost_micros)
                 VALUES (1700000001, 'chain', 'a/x', 'a', 'chain', 200, 0, 10, 5, 0, 42, 1, 0);
                 PRAGMA user_version = 4;",
                )
                .unwrap();
            }
            store.flush().await.unwrap();
        }
        let store = SqliteStore::open(&path).await.unwrap();
        let version: i64 = store
            .conn
            .lock()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        assert_eq!(SCHEMA_VERSION, 10);
        let rows = store.recent(10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].record.operation, "chat", "pre-v5 row reads chat");
        assert_eq!(
            rows[0].record.images_returned, None,
            "pre-v6 quantity absent"
        );
        assert_eq!(rows[0].record.search_units_micro, None);
        assert_eq!(rows[0].record.request_id, None, "pre-v7 id absent");
        let rates = store.get_rates().await.unwrap();
        assert_eq!(
            rates["paid/m"].image_micros, None,
            "pre-v6 unit rate unstated"
        );
        assert_eq!(rates["paid/m"].search_unit_micros, None);

        let mut rec = record("emb/m");
        rec.operation = "embeddings".to_string();
        store.append(rec);
        store.flush().await.unwrap();
        let rows = store.recent(10).unwrap();
        assert_eq!(rows[0].record.operation, "embeddings");
        drop(store);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn requested_concrete_never_proven_by_fallback_serve_wave93() {
        // Wave 93 batch A finding 3: aggregates and the
        // proven-history keys credited a success to the
        // requested id beside the served id, so a client
        // `models[]` list `[a/dead, b/z]` where a/dead
        // 401'd and b/z served minted a/dead proven
        // forever. The requested id earns the credit only
        // when it is non-concrete (combo/alias/auto: the
        // stored combo name, or a slash-free alias/combo
        // name) or equals the served key. Proven-for-
        // assignment also requires a chat-operation
        // success: an embeddings serve proves no chat role.
        let store = SqliteStore::open_in_memory().await.unwrap();
        let now = now_secs();
        {
            let conn = store.conn.lock();
            // (requested, served, provider, combo, operation)
            for (requested, served, provider, combo, operation) in [
                // models[] fallback serve: a/dead never served.
                ("a/dead", "z", "b", None, "chat"),
                // Combo-addressed serve: the combo earns it.
                ("chain", "z", "b", Some("chain"), "chat"),
                // Generated auto combo (slash name, combo set).
                ("auto/coding", "z", "b", Some("auto/coding"), "chat"),
                // Slash-free alias onto a concrete model.
                ("fast", "z", "b", None, "chat"),
                // Side-operation success: no chat proof.
                ("e/emb", "emb", "e", None, "embeddings"),
                ("e/rerank", "rerank", "e", None, "rerank"),
            ] {
                conn.execute(
                    "INSERT INTO usage (ts, requested_model, served_model, provider,
                        combo, status, streamed, prompt_tokens, completion_tokens,
                        usage_estimated, latency_ms, failovers, cached, operation)
                     VALUES (?1, ?2, ?3, ?4, ?5, 200, 0, 10, 5, 0, 42, 0, 0, ?6)",
                    rusqlite::params![now, requested, served, provider, combo, operation],
                )
                .unwrap();
            }
        }
        let aggregates = store
            .get_model_usage_aggregates(Duration::from_secs(86_400))
            .await
            .unwrap();
        let proven = store.get_proven_model_keys().await.unwrap();
        for credited in ["b/z", "chain", "auto/coding", "fast"] {
            assert!(
                aggregates
                    .get(credited)
                    .is_some_and(|a| a.success_samples >= 1),
                "aggregate credit: {credited} in {:?}",
                aggregates.keys().collect::<Vec<_>>()
            );
            assert!(
                proven.contains(credited),
                "proven: {credited} in {proven:?}"
            );
        }
        for denied in ["a/dead", "e/emb", "e/rerank"] {
            assert!(
                !aggregates.contains_key(denied),
                "no aggregate credit: {denied} in {:?}",
                aggregates.keys().collect::<Vec<_>>()
            );
            assert!(
                !proven.contains(denied),
                "not proven: {denied} in {proven:?}"
            );
        }
    }
}
