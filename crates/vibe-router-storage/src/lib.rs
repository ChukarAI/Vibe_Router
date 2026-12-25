//! Storage for Vibe Router: one async trait, two backends.
//!
//! # Two layers, deliberately
//!
//! * [`StorageBackend`] — the async, remote-capable persistence API
//!   (providers, combos, aliases, usage, cost). SQLite implements it today;
//!   PostgreSQL will be a new module, not a change to any caller.
//! * [`UsageStore`] / [`ComboStore`] — the *synchronous* traits the request
//!   path already uses. `append` must never await: a slow disk must not add
//!   latency to a response. The SQLite backend serves these from the same
//!   connection it writes through.
//!
//! # What is persisted
//!
//! Static configuration stays in TOML. Storage holds what must outlive a
//! restart and must be editable at runtime: runtime-authored providers and
//! combos, key pools, model aliases, pricing rates, and the usage log.
//!
//! Depends on: nothing in the workspace (record shapes are its own).

#![forbid(unsafe_code)]

mod backend;
mod memory;
mod sqlite;
mod types;

pub use backend::{BackendError, BackendResult, StorageBackend};
pub use memory::MemoryStore;
/// Backwards-compatible name: the async backend and the sync store are now the
/// same single owner ([`SqliteStore`]).
pub use sqlite::SqliteStore as SqliteAsyncBackend;
pub use sqlite::{
    frontier_rate_for_keys, open_readonly, price_keys_for, ReadOnlyStore, SqliteStore,
    UsagePruneReport, DEFAULT_USAGE_RETENTION_DAYS,
};
pub use types::{
    canonical_request_tags, capped_request_id, capped_route_explanation, capped_trace_id,
    is_valid_request_id, is_valid_request_tag, is_valid_trace_id, CatalogSnapshot, Combo,
    CostBreakdown, CostLine, EvidenceSnapshot, ModelRecord, ModelUsageAggregate, PriceMicros,
    Provider, ProxyRecord, Rates, TagCostBreakdown, TagCostLine, UnitQuantity, UsageMetricsSummary,
    UsageRecord, MAX_CATALOG_SNAPSHOT_PAYLOAD_BYTES, MAX_EVIDENCE_SNAPSHOT_PAYLOAD_BYTES,
    MAX_RATE_MICROS, MAX_REQUEST_TAGS, MAX_REQUEST_TAG_CHARS, MAX_ROUTE_EXPLANATION_BYTES,
    THROUGHPUT_MAX_COMPLETION_TOKENS, THROUGHPUT_MIN_COMPLETION_TOKENS, THROUGHPUT_MIN_DECODE_MS,
};

use std::path::Path;
use std::sync::Arc;

use thiserror::Error;

/// Redact a URL for `Debug` output: userinfo plus the whole query
/// string and fragment. Deliberately duplicated from core's
/// `redact_url_for_log` — this crate depends on no workspace crate
/// (its record shapes are its own), and the redaction rule is small
/// and stable. Keep the two in step.
pub(crate) fn redact_url_for_log(url: &str) -> String {
    let redacted = match url.find("://") {
        Some(scheme_end) => {
            let rest = &url[scheme_end + 3..];
            let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
            let authority = &rest[..authority_end];
            match authority.rfind('@') {
                Some(at) => format!("{}://***@{}", &url[..scheme_end], &rest[at + 1..]),
                None => url.to_string(),
            }
        }
        None => url.to_string(),
    };
    let end = redacted.find(['?', '#']).unwrap_or(redacted.len());
    redacted[..end].to_string()
}

/// Header names only, for `Debug`: values can pin a credential.
pub(crate) fn header_names(headers: &[(String, String)]) -> Vec<&str> {
    headers.iter().map(|(name, _)| name.as_str()).collect()
}

/// A provider authored at runtime (via API, CLI, or dashboard), keyed by id.
///
/// This is the *legacy* shape kept for the synchronous request-path traits.
/// It is intentionally a near-subset of [`Provider`]; new code should use the
/// async [`StorageBackend`] and [`Provider`] instead.
///
/// `Debug` is manual: `auth_secret`/`api_keys`/header values may
/// hold resolved credentials, and `base_url` may embed userinfo or
/// a query token — none may print verbatim.
#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RuntimeProvider {
    pub id: String,
    #[serde(default)]
    pub display_name: Option<String>,
    pub base_url: String,
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default)]
    pub auth_scheme: Option<String>,
    #[serde(default)]
    pub auth_secret: Option<String>,
    /// Multiple API keys for pool rotation.
    #[serde(default)]
    pub api_keys: Vec<String>,
    /// "round-robin" (default) or "least-loaded".
    #[serde(default)]
    pub key_strategy: Option<String>,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    #[serde(default)]
    pub models: Vec<RuntimeModel>,
    #[serde(default)]
    pub passthrough: bool,
    /// Operator-declared billing shape (`"subscription"`), as
    /// written; absent in older payloads reads as undeclared.
    #[serde(default)]
    pub billing: Option<String>,
    /// Operator-declared data policy object, as written;
    /// absent in older payloads reads as unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_policy: Option<serde_json::Value>,
    /// `None` = unspecified: an upsert preserves the stored value
    /// (a brand-new provider defaults to enabled). `Some(false)` is
    /// an explicit disable that round-trips losslessly.
    #[serde(default)]
    pub enabled: Option<bool>,
    /// Epoch seconds of the last health probe. `None` on upsert
    /// preserves the stored value instead of wiping it.
    #[serde(default)]
    pub last_health_check: Option<i64>,
}

impl std::fmt::Debug for RuntimeProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuntimeProvider")
            .field("id", &self.id)
            .field("display_name", &self.display_name)
            .field("base_url", &redact_url_for_log(&self.base_url))
            .field("format", &self.format)
            .field("auth_scheme", &self.auth_scheme)
            .field(
                "auth_secret",
                &self.auth_secret.as_ref().map(|_| "<redacted>"),
            )
            .field(
                "api_keys",
                &format_args!("<redacted: {}>", self.api_keys.len()),
            )
            .field("key_strategy", &self.key_strategy)
            .field("headers", &header_names(&self.headers))
            .field("models", &self.models)
            .field("passthrough", &self.passthrough)
            .field("billing", &self.billing)
            .field("data_policy", &self.data_policy)
            .field("enabled", &self.enabled)
            .field("last_health_check", &self.last_health_check)
            .finish()
    }
}

/// A model declared inside a runtime provider. (No `Eq`: the stated
/// quality score is a float, as on the wire.)
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RuntimeModel {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub context: Option<u32>,
    #[serde(default)]
    pub max_output: Option<u32>,
    /// Reasoning-effort ladder declaration; absent in older stored JSON
    /// reads back as unknown.
    #[serde(default)]
    pub effort_levels: Option<Vec<String>>,
    #[serde(default)]
    pub supports_tools: Option<bool>,
    /// Stated vision (image input) support. Absent = unknown.
    #[serde(default)]
    pub supports_vision: Option<bool>,
    #[serde(default)]
    pub free: Option<bool>,
    #[serde(default)]
    pub price_micros: Option<PriceMicros>,
    /// Stated quality tier/score/source; absent in older stored
    /// JSON reads back as unknown.
    #[serde(default)]
    pub tier: Option<String>,
    #[serde(default)]
    pub quality_score: Option<f64>,
    #[serde(default)]
    pub quality_source: Option<String>,
    /// Stated capability names (side-endpoint gating); absent
    /// in older stored JSON reads back as none stated.
    #[serde(default)]
    pub capabilities: Vec<String>,
}

/// A combo authored at runtime, keyed by name.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RuntimeCombo {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    /// `provider/model` strings in priority order.
    pub models: Vec<String>,
    /// Selection strategy (`"round_robin"`; absent =
    /// fallback). Stored as stated; parsed/validated by
    /// core's `ComboStrategy::parse` at the API boundary and
    /// again on restore. Absent in older stored JSON reads
    /// back as fallback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strategy: Option<String>,
    /// Round-robin sticky batch (absent = default 3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sticky_limit: Option<u32>,
    /// Epoch seconds. `None` on upsert preserves the stored
    /// `created_at` (or stamps it for a new combo) instead of
    /// resetting it on every edit.
    #[serde(default)]
    pub created_at: Option<i64>,
    #[serde(default)]
    pub updated_at: Option<i64>,
}

// Conversions between the legacy sync record shapes and the unified async
// shapes. Both surfaces persist the same payload, so these are lossless:
// every field of either shape is carried, with `None` in the runtime
// shape meaning "unspecified" for `enabled` (defaults to true for a new
// provider; the store preserves the stored value on upsert).
impl From<RuntimeProvider> for types::Provider {
    fn from(rp: RuntimeProvider) -> Self {
        types::Provider {
            id: rp.id,
            display_name: rp.display_name,
            base_url: rp.base_url,
            format: rp.format.unwrap_or_else(|| "openai".into()),
            auth_scheme: rp.auth_scheme.unwrap_or_else(|| "Bearer".into()),
            auth_secret: rp.auth_secret,
            api_keys: rp.api_keys,
            key_strategy: rp.key_strategy,
            headers: rp.headers,
            models: rp
                .models
                .into_iter()
                .map(|m| types::ModelRecord {
                    id: m.id,
                    name: m.name,
                    context: m.context,
                    max_output: m.max_output,
                    effort_levels: m.effort_levels,
                    supports_tools: m.supports_tools,
                    supports_vision: m.supports_vision,
                    free: m.free,
                    price_micros: m.price_micros,
                    tier: m.tier,
                    quality_score: m.quality_score,
                    quality_source: m.quality_source,
                    capabilities: m.capabilities,
                })
                .collect(),
            passthrough: rp.passthrough,
            billing: rp.billing,
            data_policy: rp.data_policy,
            last_health_check: rp.last_health_check,
            enabled: rp.enabled.unwrap_or(true),
        }
    }
}

impl From<types::Provider> for RuntimeProvider {
    fn from(p: types::Provider) -> Self {
        RuntimeProvider {
            id: p.id,
            display_name: p.display_name,
            base_url: p.base_url,
            format: Some(p.format),
            auth_scheme: Some(p.auth_scheme),
            auth_secret: p.auth_secret,
            api_keys: p.api_keys,
            key_strategy: p.key_strategy,
            headers: p.headers,
            models: p
                .models
                .into_iter()
                .map(|m| RuntimeModel {
                    id: m.id,
                    name: m.name,
                    context: m.context,
                    max_output: m.max_output,
                    effort_levels: m.effort_levels,
                    supports_tools: m.supports_tools,
                    supports_vision: m.supports_vision,
                    free: m.free,
                    price_micros: m.price_micros,
                    tier: m.tier,
                    quality_score: m.quality_score,
                    quality_source: m.quality_source,
                    capabilities: m.capabilities,
                })
                .collect(),
            passthrough: p.passthrough,
            billing: p.billing,
            data_policy: p.data_policy,
            enabled: Some(p.enabled),
            last_health_check: p.last_health_check,
        }
    }
}

impl From<RuntimeCombo> for types::Combo {
    fn from(c: RuntimeCombo) -> Self {
        types::Combo {
            name: c.name,
            description: c.description,
            models: c.models,
            strategy: c.strategy,
            sticky_limit: c.sticky_limit,
            created_at: c.created_at,
            updated_at: c.updated_at,
        }
    }
}

impl From<types::Combo> for RuntimeCombo {
    fn from(c: types::Combo) -> Self {
        RuntimeCombo {
            name: c.name,
            description: c.description,
            models: c.models,
            strategy: c.strategy,
            sticky_limit: c.sticky_limit,
            created_at: c.created_at,
            updated_at: c.updated_at,
        }
    }
}

/// Rows as read back out of the store (record + identity + timestamp).
#[derive(Debug, Clone)]
pub struct StoredUsage {
    pub id: i64,
    /// Unix milliseconds when the row was written.
    pub ts_ms: i64,
    pub record: UsageRecord,
}

/// Aggregate counters for the status endpoint.
#[derive(Debug, Clone, Copy, Default)]
pub struct Totals {
    pub requests: u64,
    pub succeeded: u64,
    pub failed: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    /// Cache-read / cache-creation subsets of `prompt_tokens`
    /// (raw rows plus the rollup, so identical before and after a
    /// retention prune).
    pub cache_read_input_tokens: u64,
    pub cache_creation_input_tokens: u64,
    pub estimated_usage_rows: u64,
}

/// Recorded usage aggregated over one UTC day (wave 65
/// batch B): raw rows plus the retention rollup, so the
/// figures are identical before and after a prune folds
/// the day. `succeeded` is status 200-299 and `failed` is
/// status >= 400 except 499 (client disconnect), the same
/// classification `totals` uses; rows in neither class
/// (3xx, 499) count only in `requests`. `cost_micros` is
/// the priced sum (positive stored costs only): when
/// `unpriced_rows` is nonzero it is a floor, not the
/// day's true cost. Token sums are as recorded, estimates
/// included; `estimated_rows` says how many rows carried
/// estimated token counts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DailyUsage {
    /// UTC day start, epoch seconds.
    pub day_start_ts: i64,
    pub requests: u64,
    pub succeeded: u64,
    pub failed: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub estimated_rows: u64,
    pub cost_micros: u64,
    pub unpriced_rows: u64,
}

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("sqlite: {0}")]
    Sqlite(String),
    #[error("io: {0}")]
    Io(String),
    #[error("usage worker stopped")]
    Closed,
    #[error("backend: {0}")]
    Backend(String),
}

pub type StorageResult<T> = Result<T, StorageError>;

/// Usage logging for the request path.
///
/// Synchronous on purpose: `append` must never block a response on a disk
/// write. The backend buffers and commits in the background.
pub trait UsageStore: Send + Sync {
    /// Queue one already-priced row without blocking. A backend
    /// that cannot accept/commit it (full or dead queue) must
    /// count and log the drop and surface it on the next flush
    /// or read — never lose it silently.
    fn append(&self, record: UsageRecord);
    fn recent(&self, limit: u32) -> StorageResult<Vec<StoredUsage>>;
    /// Newest-first rows whose stored request id equals
    /// `request_id` exactly (wave 60 batch B), at most
    /// `limit` — the header-to-row lookup behind
    /// `GET /api/usage/recent?request_id=`. The caller
    /// validates the id's format first; a well-formed id
    /// with no row is an empty result, never an error.
    /// Rows written before schema v7 carry no id and
    /// never match.
    fn recent_by_request_id(&self, request_id: &str, limit: u32)
        -> StorageResult<Vec<StoredUsage>>;
    /// Newest-first rows whose stored trace id equals
    /// `trace_id` exactly (wave 71 batch B), at most
    /// `limit` — every recorded request of one client
    /// trace, behind `GET /api/usage/recent?trace_id=`.
    /// The caller validates the id's format first; a
    /// well-formed id with no rows is an empty result,
    /// never an error. Rows written before schema v9 (and
    /// requests with no valid inbound `traceparent`)
    /// carry no trace id and never match.
    fn recent_by_trace_id(&self, trace_id: &str, limit: u32) -> StorageResult<Vec<StoredUsage>>;
    /// Newest-first rows carrying every one of `tags`
    /// exactly (wave 74 batch B), at most `limit`: the
    /// AND filter behind
    /// `GET /api/usage/recent?tag=a&tag=b`. The caller
    /// validates each tag's format first; a well-formed
    /// tag no row carries is an empty result, never an
    /// error. Rows written before schema v10 (and
    /// untagged requests) carry no tags and never match.
    /// An empty `tags` slice matches nothing: it is not a
    /// spelling of "all rows".
    fn recent_by_tags(&self, tags: &[String], limit: u32) -> StorageResult<Vec<StoredUsage>>;
    /// Chronological (oldest first) rows whose `ts_ms`
    /// lies in the inclusive `[from_ms, to_ms]` range
    /// (either bound open when `None`), at most `limit`
    /// rows — the usage/audit export read (wave 53). The
    /// caller asks for one row past its cap to state
    /// truncation honestly.
    fn export_range(
        &self,
        from_ms: Option<i64>,
        to_ms: Option<i64>,
        limit: u32,
    ) -> StorageResult<Vec<StoredUsage>>;
    /// Whether history inside the inclusive
    /// `[from_ms, to_ms]` range (either bound open) was
    /// folded out of the raw rows an export can state —
    /// the SQLite retention rollup, or the memory ring's
    /// eviction (wave 54 audit: an export over a folded
    /// range must signal its incompleteness instead of
    /// reading as the complete record). Day-granular on
    /// SQLite (the rollup keys by UTC day), so a range
    /// touching a folded day reports `true` even if the
    /// folded rows that day may all sit outside the exact
    /// bounds — honest over-statement, never a silent gap.
    fn export_folded_in_range(
        &self,
        _from_ms: Option<i64>,
        _to_ms: Option<i64>,
    ) -> StorageResult<bool> {
        Ok(false)
    }
    fn totals(&self) -> StorageResult<Totals>;
    /// Per-UTC-day recorded usage for day starts in
    /// `[from_day_start_ts, to_day_start_ts_exclusive)`
    /// (both UTC day starts, epoch seconds), ascending,
    /// sparse: only days with recorded rows appear; the
    /// caller zero-fills gaps. Exact across raw rows and
    /// the retention rollup (see [`DailyUsage`]); the
    /// memory ring covers only rows it still holds, like
    /// its `totals`.
    fn daily_usage(
        &self,
        from_day_start_ts: i64,
        to_day_start_ts_exclusive: i64,
    ) -> StorageResult<Vec<DailyUsage>>;
    /// Deadline forms of the usage scans above (wave
    /// 111 batch B), as on [`ProviderStore`]: these run
    /// on the blocking pool behind a caller bound, and
    /// a task queued behind a saturated pool (or queued
    /// on the connection mutex) past its deadline must
    /// error with nothing queued instead of running an
    /// obsolete scan for a caller that already gave up,
    /// holding the one-scan gate and the connection
    /// mutex beside fresh work. Stores with no lock to
    /// wait on (in-memory) inherit the plain forms;
    /// their caller still checks the deadline before
    /// calling.
    fn recent_by(
        &self,
        limit: u32,
        _deadline: std::time::Instant,
    ) -> StorageResult<Vec<StoredUsage>> {
        self.recent(limit)
    }
    fn recent_by_request_id_by(
        &self,
        request_id: &str,
        limit: u32,
        _deadline: std::time::Instant,
    ) -> StorageResult<Vec<StoredUsage>> {
        self.recent_by_request_id(request_id, limit)
    }
    fn recent_by_trace_id_by(
        &self,
        trace_id: &str,
        limit: u32,
        _deadline: std::time::Instant,
    ) -> StorageResult<Vec<StoredUsage>> {
        self.recent_by_trace_id(trace_id, limit)
    }
    fn recent_by_tags_by(
        &self,
        tags: &[String],
        limit: u32,
        _deadline: std::time::Instant,
    ) -> StorageResult<Vec<StoredUsage>> {
        self.recent_by_tags(tags, limit)
    }
    fn export_range_by(
        &self,
        from_ms: Option<i64>,
        to_ms: Option<i64>,
        limit: u32,
        _deadline: std::time::Instant,
    ) -> StorageResult<Vec<StoredUsage>> {
        self.export_range(from_ms, to_ms, limit)
    }
    fn export_folded_in_range_by(
        &self,
        from_ms: Option<i64>,
        to_ms: Option<i64>,
        _deadline: std::time::Instant,
    ) -> StorageResult<bool> {
        self.export_folded_in_range(from_ms, to_ms)
    }
    fn totals_by(&self, _deadline: std::time::Instant) -> StorageResult<Totals> {
        self.totals()
    }
    fn daily_usage_by(
        &self,
        from_day_start_ts: i64,
        to_day_start_ts_exclusive: i64,
        _deadline: std::time::Instant,
    ) -> StorageResult<Vec<DailyUsage>> {
        self.daily_usage(from_day_start_ts, to_day_start_ts_exclusive)
    }
}

/// Runtime-authored providers, keyed by id.
///
/// The `*_by` forms carry the caller's deadline
/// (wave 110 batch B): the admin path runs these on
/// the blocking pool, and a task queued behind a
/// saturated pool must count that queue time against
/// its lock wait — a deadline computed when the task
/// finally starts let a disconnected caller's write
/// land late unpublished however long the pool stayed
/// saturated. Past the deadline the call errors with
/// nothing queued. Stores with no lock to wait on
/// (in-memory) inherit the plain forms; their caller
/// still checks the deadline before calling.
pub trait ProviderStore: Send + Sync {
    fn list_providers(&self) -> StorageResult<Vec<RuntimeProvider>>;
    fn upsert_provider(&self, provider: &RuntimeProvider) -> StorageResult<()>;
    fn delete_provider(&self, id: &str) -> StorageResult<bool>;
    fn list_providers_by(
        &self,
        _deadline: std::time::Instant,
    ) -> StorageResult<Vec<RuntimeProvider>> {
        self.list_providers()
    }
    fn upsert_provider_by(
        &self,
        provider: &RuntimeProvider,
        _deadline: std::time::Instant,
    ) -> StorageResult<()> {
        self.upsert_provider(provider)
    }
    fn delete_provider_by(&self, id: &str, _deadline: std::time::Instant) -> StorageResult<bool> {
        self.delete_provider(id)
    }
}

/// Runtime-authored combos. `*_by` deadline forms as
/// on [`ProviderStore`].
pub trait ComboStore: Send + Sync {
    fn list_combos(&self) -> StorageResult<Vec<RuntimeCombo>>;
    fn upsert_combo(&self, combo: &RuntimeCombo) -> StorageResult<()>;
    fn delete_combo(&self, name: &str) -> StorageResult<bool>;
    fn list_combos_by(&self, _deadline: std::time::Instant) -> StorageResult<Vec<RuntimeCombo>> {
        self.list_combos()
    }
    fn upsert_combo_by(
        &self,
        combo: &RuntimeCombo,
        _deadline: std::time::Instant,
    ) -> StorageResult<()> {
        self.upsert_combo(combo)
    }
    fn delete_combo_by(&self, name: &str, _deadline: std::time::Instant) -> StorageResult<bool> {
        self.delete_combo(name)
    }
}

/// One backend serving all synchronous facets.
pub trait Store: UsageStore + ComboStore + ProviderStore {}
impl<T: UsageStore + ComboStore + ProviderStore> Store for T {}

/// Open the configured synchronous backend: SQLite at `path`, or in-memory
/// when empty. The SQLite store starts at the default usage
/// retention (90 days); the server overrides it from config.
pub fn open(path: &str) -> StorageResult<Arc<dyn Store>> {
    if path.trim().is_empty() {
        return Ok(Arc::new(MemoryStore::default()));
    }
    // Parent-directory creation (and its log line) lives in
    // `open_sync` alone: duplicating it here created the
    // directories silently before the store could report it.
    Ok(Arc::new(SqliteStore::open_sync(path)?))
}

/// Open the async backend at `path` (`:memory:` for a throwaway store).
/// An empty path is an error, never a silent ephemeral database:
/// callers that mean "no persistence" pass `:memory:` explicitly.
pub async fn open_backend(path: impl AsRef<Path>) -> BackendResult<Arc<dyn StorageBackend>> {
    Ok(Arc::new(SqliteAsyncBackend::open(path).await?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_never_prints_runtime_provider_secrets() {
        let rp = RuntimeProvider {
            id: "p".into(),
            display_name: None,
            base_url:
                "https://user:SENTINEL_RUNTIME_BASE@api.example/v1?key=SENTINEL_RUNTIME_QUERY"
                    .into(),
            format: None,
            auth_scheme: None,
            auth_secret: Some("SENTINEL_RUNTIME_SECRET".into()),
            api_keys: vec!["SENTINEL_RUNTIME_KEY".into()],
            key_strategy: None,
            headers: vec![(
                "Authorization".into(),
                "Bearer SENTINEL_RUNTIME_HEADER".into(),
            )],
            models: Vec::new(),
            passthrough: false,
            billing: None,
            data_policy: None,
            enabled: None,
            last_health_check: None,
        };
        let dbg = format!("{rp:?}");
        for sentinel in [
            "SENTINEL_RUNTIME_BASE",
            "SENTINEL_RUNTIME_QUERY",
            "SENTINEL_RUNTIME_SECRET",
            "SENTINEL_RUNTIME_KEY",
            "SENTINEL_RUNTIME_HEADER",
        ] {
            assert!(!dbg.contains(sentinel), "{sentinel} leaked in {dbg}");
        }
    }

    #[test]
    fn runtime_provider_conversion_round_trips_every_field() {
        let rp = RuntimeProvider {
            id: "p".into(),
            display_name: Some("P".into()),
            base_url: "https://p.test/v1".into(),
            format: Some("anthropic".into()),
            auth_scheme: Some("x-api-key".into()),
            auth_secret: Some("s".into()),
            api_keys: vec!["k1".into()],
            key_strategy: Some("least-loaded".into()),
            headers: vec![("h".into(), "v".into())],
            models: vec![RuntimeModel {
                id: "m".into(),
                name: Some("M".into()),
                context: Some(1),
                max_output: Some(2),
                effort_levels: Some(vec!["low".into()]),
                supports_tools: Some(true),
                supports_vision: Some(false),
                free: Some(true),
                price_micros: Some(PriceMicros {
                    prompt: 3,
                    completion: 4,
                }),
                tier: Some("strong".into()),
                quality_score: Some(0.5),
                quality_source: Some("src".into()),
                capabilities: vec!["embeddings".into()],
            }],
            passthrough: true,
            billing: None,
            data_policy: None,
            enabled: Some(false),
            last_health_check: Some(12345),
        };
        let full: types::Provider = rp.clone().into();
        assert!(!full.enabled, "explicit disable must not resurrect");
        assert_eq!(full.last_health_check, Some(12345));
        let back: RuntimeProvider = full.into();
        assert_eq!(back, rp);
    }

    #[test]
    fn runtime_combo_conversion_round_trips_timestamps() {
        let c = RuntimeCombo {
            name: "cheap".into(),
            description: Some("d".into()),
            models: vec!["a/x".into()],
            created_at: Some(100),
            updated_at: Some(200),
            ..Default::default()
        };
        let full: types::Combo = c.clone().into();
        assert_eq!(full.created_at, Some(100));
        assert_eq!(full.updated_at, Some(200));
        assert_eq!(RuntimeCombo::from(full), c);
    }
}
