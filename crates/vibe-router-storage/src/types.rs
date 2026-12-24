//! Storage-facing record types.
//!
//! These are the shapes that cross the `StorageBackend` boundary. They are
//! deliberately *not* the config types (`vibe-router-config`) or the core vocabulary
//! (`vibe-router-core`): storage is a persistence concern, and a row that outlives a
//! config reload must not borrow its schema from either.

use std::collections::BTreeMap;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// A provider persisted in storage.
///
/// Mirrors what a user can create at runtime (`POST /api/providers`) and what
/// `vibe-router providers keys add` writes. Secrets are stored here because
/// they must survive a restart — the config file keeps only *references*
/// (`env:NAME`); this row may hold the resolved value.
///
/// `Debug` is manual for exactly that reason: resolved secrets,
/// pinned header values, and credentialed `base_url`s never print.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Provider {
    pub id: String,
    #[serde(default)]
    pub display_name: Option<String>,
    pub base_url: String,
    /// Wire format id, e.g. `openai`.
    #[serde(default = "default_format")]
    pub format: String,
    /// `Bearer` or a custom header name.
    #[serde(default = "default_auth_scheme")]
    pub auth_scheme: String,
    /// Legacy single secret. Retained for backward compatibility; prefer
    /// `api_keys` for pools.
    #[serde(default)]
    pub auth_secret: Option<String>,
    /// Key pool for rotation, with per-key cooldown handled in-process.
    #[serde(default)]
    pub api_keys: Vec<String>,
    /// `round-robin` (default) or `least-loaded`.
    #[serde(default)]
    pub key_strategy: Option<String>,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    #[serde(default)]
    pub models: Vec<ModelRecord>,
    #[serde(default)]
    pub passthrough: bool,
    /// Operator-declared billing shape (`"subscription"`), as
    /// written. Absent in older payloads reads as undeclared.
    /// Storage keeps the string; the config enum validates it
    /// at the write boundaries.
    #[serde(default)]
    pub billing: Option<String>,
    /// Operator-declared data policy object, as written.
    /// Absent in older payloads reads as unknown. Storage
    /// keeps the JSON value; the core declaration type
    /// validates it at the write boundaries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_policy: Option<serde_json::Value>,
    /// Epoch seconds; `None` means "never seen a health probe".
    #[serde(default)]
    pub last_health_check: Option<i64>,
    /// Absent reads as enabled, matching `Provider::new`: a payload
    /// written before this field existed must not resurrect as a
    /// disabled provider.
    #[serde(default = "default_true")]
    pub enabled: bool,
}

impl std::fmt::Debug for Provider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Provider")
            .field("id", &self.id)
            .field("display_name", &self.display_name)
            .field("base_url", &crate::redact_url_for_log(&self.base_url))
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
            .field("headers", &crate::header_names(&self.headers))
            .field("models", &self.models)
            .field("passthrough", &self.passthrough)
            .field("billing", &self.billing)
            .field("data_policy", &self.data_policy)
            .field("last_health_check", &self.last_health_check)
            .field("enabled", &self.enabled)
            .finish()
    }
}

fn default_format() -> String {
    "openai".to_string()
}

fn default_auth_scheme() -> String {
    "Bearer".to_string()
}

impl Provider {
    /// A provider row with sensible defaults.
    pub fn new(id: impl Into<String>, base_url: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            display_name: None,
            base_url: base_url.into(),
            format: default_format(),
            auth_scheme: default_auth_scheme(),
            auth_secret: None,
            api_keys: Vec::new(),
            key_strategy: None,
            headers: Vec::new(),
            models: Vec::new(),
            passthrough: false,
            billing: None,
            data_policy: None,
            last_health_check: None,
            enabled: true,
        }
    }

    /// Every key this provider can authenticate with, pool first, legacy
    /// single secret last.
    pub fn all_keys(&self) -> Vec<String> {
        let mut keys = self.api_keys.clone();
        if let Some(secret) = &self.auth_secret {
            if !secret.trim().is_empty() && !keys.contains(secret) {
                keys.push(secret.clone());
            }
        }
        keys
    }
}

/// Stated per-million-token price in micro-dollars, persisted with a
/// runtime model declaration. Storage keeps its own shape rather than
/// borrowing the core vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PriceMicros {
    pub prompt: u64,
    pub completion: u64,
}

/// A model declared by a provider.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelRecord {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub context: Option<u32>,
    #[serde(default)]
    pub max_output: Option<u32>,
    /// Reasoning-effort ladder declaration. `#[serde(default)]` keeps
    /// provider payloads written before this field existed readable as
    /// "unknown" instead of failing the whole row.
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

impl ModelRecord {
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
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
        }
    }
}

/// A named fallback chain.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Combo {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    /// `provider/model` strings in priority order.
    pub models: Vec<String>,
    /// Selection strategy (`"round_robin"`; absent =
    /// fallback, including older stored JSON).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strategy: Option<String>,
    /// Round-robin sticky batch (absent = default 3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sticky_limit: Option<u32>,
    /// Epoch seconds.
    #[serde(default)]
    pub created_at: Option<i64>,
    #[serde(default)]
    pub updated_at: Option<i64>,
}

impl Combo {
    pub fn new(name: impl Into<String>, models: Vec<String>) -> Self {
        Self {
            name: name.into(),
            description: None,
            models,
            strategy: None,
            sticky_limit: None,
            created_at: None,
            updated_at: None,
        }
    }
}

/// One completed request.
///
/// Shared by both storage layers: the async [`crate::StorageBackend`] takes
/// it, and the request path's synchronous `UsageStore::append` takes the same
/// shape so there is exactly one definition to keep correct.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageRecord {
    /// What the client asked for (a combo name stays a combo name).
    pub requested_model: String,
    /// `provider/model` that actually served it.
    pub served_model: String,
    pub provider: String,
    #[serde(default)]
    pub combo: Option<String>,
    pub status: u16,
    #[serde(default)]
    pub streamed: bool,
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    /// Prompt tokens served from a prompt cache, as reported upstream
    /// (Anthropic `cache_read_input_tokens`, OpenAI
    /// `prompt_tokens_details.cached_tokens`). A *subset* of
    /// `prompt_tokens`: the canonical prompt total already includes
    /// cache reads and creations (Anthropic translation adds them to
    /// `input_tokens`; OpenAI `prompt_tokens` includes cached tokens),
    /// so pricing subtracts them from the full-rate share instead of
    /// adding them on top. Zero when unreported — never estimated.
    /// `#[serde(default)]` keeps rows/snapshots written before this
    /// field existed readable as zero.
    #[serde(default)]
    pub cache_read_input_tokens: u32,
    /// Prompt tokens spent writing to a prompt cache, as reported
    /// upstream (Anthropic `cache_creation_input_tokens`). Also a
    /// subset of `prompt_tokens`; see `cache_read_input_tokens`.
    #[serde(default)]
    pub cache_creation_input_tokens: u32,
    /// True when token counts were estimated rather than reported upstream.
    /// This flag is what keeps an estimate from masquerading as a report.
    #[serde(default)]
    pub usage_estimated: bool,
    /// True when the provider stated a token field in an
    /// unreadable spelling (float/string/negative, wave 78
    /// audit): the readable counts are recorded, but pricing
    /// books the row unpriced — the same verdict the
    /// non-streaming extractor gives that bill — instead of
    /// pricing the readable side alone. Transient pricing
    /// input like `usage_estimated`; the persisted verdict
    /// is `unpriced`.
    #[serde(default)]
    pub usage_unreadable: bool,
    /// Wall-clock time from request receipt to response completion.
    #[serde(default, with = "duration_secs")]
    pub latency: Duration,
    /// Failover transitions: candidates passed over before
    /// the serving one on success; on failure, distinct
    /// candidates passed over minus the terminal one (a
    /// single direct failure is 0).
    #[serde(default)]
    pub failovers: u32,
    /// Cost in micro-dollars (1 USD = 1_000_000), computed at write time so
    /// historical rows keep the rate that applied when they were served.
    #[serde(default)]
    pub cost_micros: u64,
    /// Epoch seconds.
    #[serde(default = "now_secs")]
    pub ts: i64,
    /// Vibe Assembly role (`boss`, `code`, `debug`, `judge`, `chat`, `hermes`).
    #[serde(default)]
    pub role: Option<String>,
    /// True when this row was served from the prompt cache (no upstream call,
    /// zero cost). Kept distinct from a reported zero-usage upstream response.
    #[serde(default)]
    pub cached: bool,
    /// Error code for a failed request, `None` on success:
    /// the router's own code (`rate_limit_exceeded`,
    /// `daily_budget_exceeded`, …), or `upstream:<stated>`
    /// when the terminal upstream stated its own code
    /// (wave 82 batch B; the prefix keeps a stated code
    /// from spoofing a local exclusion below). Lets
    /// measured aggregates exclude rows that are not
    /// upstream evidence — a budget-exceeded 429 never
    /// contacted the model and must not demote it in
    /// rankings.
    #[serde(default)]
    pub error_code: Option<String>,
    /// True when no rate (persisted, declared, or frontier) priced
    /// this row: `cost_micros` is then 0 because the price is unknown,
    /// not because the request was free. Persisted per row so the
    /// unpriced count survives restarts.
    #[serde(default)]
    pub unpriced: bool,
    /// Route explanation JSON (`{"v":1,...}`: combo, chain
    /// length, served candidate, failover count, and the
    /// chronological attempt trail of outcome codes / statuses
    /// / counts — never a detail string, URL, or credential),
    /// byte-capped at [`MAX_ROUTE_EXPLANATION_BYTES`]. `None`
    /// for cache hits, disconnect rows, rows written before
    /// the column existed, and explanations dropped for
    /// exceeding the cap.
    #[serde(default)]
    pub route_explanation: Option<String>,
    /// Which surface served the request: `chat` (the default —
    /// every row written before this field existed, and every
    /// chat/Anthropic/Responses row) or the side operation's
    /// name (`embeddings`, `rerank`, `moderations`,
    /// `audio/speech`, `audio/transcriptions`,
    /// `audio/translations`, `images/generations`,
    /// `images/edits`). Additive: old payloads read as
    /// `chat`, exactly what they recorded.
    #[serde(default = "default_operation")]
    pub operation: String,
    /// Unit-billing quantities for side operations (wave 58
    /// batch B), each stated/known or absent (`None`): images
    /// actually returned (`data[]` length, never the requested
    /// `n`), speech input characters (Unicode scalars of the
    /// input sent upstream), transcription duration in
    /// milliseconds (from stated `usage.seconds`), and rerank
    /// search units in micro-units (stated `search_units`
    /// scaled by 1,000,000, so fractional units survive).
    /// Absent is unknown, never zero: a unit-priced operation
    /// whose quantity is absent books unpriced, and a stated
    /// quantity with no stated unit rate does too. Additive:
    /// old payloads/rows read `None` for every quantity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub images_returned: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speech_input_chars: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcription_millis: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search_units_micro: Option<u64>,
    /// Server-generated request correlation id
    /// (`vr_` + 32 lowercase hex chars, wave 60 batch B):
    /// the same value the client saw on the response's
    /// `x-vibe-request-id` / `x-request-id` headers, so a
    /// header can be matched to exactly this row. `None`
    /// for rows written before schema v7 and for rows
    /// whose stored value is not a well-formed id (never
    /// echoed back as if it were one). Additive: old
    /// payloads read `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    /// Measured time to first content-bearing streamed chunk
    /// (wave 63 batch B), milliseconds from the serving
    /// attempt's dispatch. `None` = unknown: non-streaming
    /// serves, cache hits, side operations, failed attempts,
    /// and rows written before schema v8 — never zero and
    /// never total latency dressed as TTFT. A reasoning-only
    /// stream stamps at its first reasoning delta; a client
    /// disconnect after the first token keeps the sample.
    /// Additive: old payloads read `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttft_ms: Option<u64>,
    /// The client's W3C trace id (32 lowercase hex, wave
    /// 71 batch B) when the request carried a valid
    /// `traceparent` and propagation was enabled: the same
    /// value echoed on `x-vibe-trace-id`, so every row of
    /// one client trace can be listed together. `None`
    /// when no valid header arrived, propagation was off,
    /// or the row predates schema v9 — never empty, never
    /// fabricated. Additive: old payloads read `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    /// Client-stated request tags (wave 74 batch B), the
    /// canonical sorted set from `x-vibe-tags` /
    /// `x-litellm-tags` or body `metadata.tags`, recorded
    /// for cost/usage attribution. Self-asserted and
    /// untrusted: an attribution label, never an identity,
    /// never used for auth/routing/affinity/rate-limit/
    /// budget/cache decisions. `None` when the request
    /// stated no tags, recording was off (a tagged request
    /// is refused then, so no row books), or the row
    /// predates schema v10; never an empty list, never a
    /// fabricated default. Additive: old payloads read
    /// `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
}

/// Decode-window floor for a throughput sample: below
/// 500 ms the window is mostly chunk-boundary noise, so the
/// row contributes no sample (not a zero, not a guess).
pub const THROUGHPUT_MIN_DECODE_MS: u64 = 500;
/// Completion-token floor for a throughput sample: below
/// 16 reported tokens the rate is anecdote.
pub const THROUGHPUT_MIN_COMPLETION_TOKENS: u32 = 16;
/// Reported completion ceiling for a throughput sample: a
/// larger count is a corrupt/hostile usage report, and
/// excluding it keeps the sample arithmetic (and its SQL
/// mirror) far from overflow.
pub const THROUGHPUT_MAX_COMPLETION_TOKENS: u32 = 1_000_000_000;

impl UsageRecord {
    /// Whether this row carries a TTFT sample: streamed, not
    /// cached, with a stamped figure no larger than the
    /// row's total latency (a larger value is corrupt — the
    /// first token cannot arrive after the row ended).
    pub fn ttft_sample_ms(&self) -> Option<u64> {
        if !self.streamed || self.cached {
            return None;
        }
        self.ttft_ms
            .filter(|ttft| *ttft <= self.latency.as_millis() as u64)
    }

    /// This row's measured decode throughput sample in
    /// milli-tokens per second, when it qualifies: streamed,
    /// not cached, *reported* (non-estimated) completion
    /// tokens within the floors above, a TTFT sample, a
    /// decode window (`latency - ttft`) of at least
    /// [`THROUGHPUT_MIN_DECODE_MS`], and a completed serve —
    /// 2xx, or a client disconnect (499 /
    /// `client_disconnected`) after reported usage arrived
    /// (the usage chunk is terminal-shaped, so its decode
    /// window is real; an estimated disconnect row never
    /// qualifies). `None` = no sample, never zero.
    pub fn throughput_sample_tps_milli(&self) -> Option<u64> {
        if self.usage_estimated
            || !(THROUGHPUT_MIN_COMPLETION_TOKENS..=THROUGHPUT_MAX_COMPLETION_TOKENS)
                .contains(&self.completion_tokens)
        {
            return None;
        }
        let completed = (200..300).contains(&self.status)
            || (self.status == 499 && self.error_code.as_deref() == Some("client_disconnected"));
        if !completed {
            return None;
        }
        let ttft = self.ttft_sample_ms()?;
        let decode_ms = (self.latency.as_millis() as u64).checked_sub(ttft)?;
        if decode_ms < THROUGHPUT_MIN_DECODE_MS {
            return None;
        }
        // tokens / (decode_ms / 1000) x 1000 milli = tokens
        // x 1_000_000 / decode_ms, exact integer division.
        Some(
            (u128::from(self.completion_tokens) * 1_000_000 / u128::from(decode_ms))
                .min(u128::from(u64::MAX)) as u64,
        )
    }
}

/// True when `value` is a well-formed server request id:
/// `vr_` followed by exactly 32 lowercase hex characters.
/// The one format definition shared by generation (server),
/// storage-boundary validation, and the exact-match lookup
/// filter — a value that fails this is never stored or
/// echoed as a request id.
pub fn is_valid_request_id(value: &str) -> bool {
    value.len() == 35
        && value.starts_with("vr_")
        && value[3..]
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The request id as stored: itself when well-formed,
/// `None` otherwise — a corrupt or foreign value stores
/// NULL rather than minting an unbounded lookup key.
pub fn capped_request_id(value: &Option<String>) -> Option<&str> {
    value.as_deref().filter(|v| is_valid_request_id(v))
}

/// True when `value` is a well-formed W3C trace id:
/// exactly 32 lowercase hex characters, not all zero.
/// Deliberately duplicated from core's
/// `trace_context::is_valid_trace_id` — this crate depends
/// on no workspace crate, and the grammar is small and
/// stable. Keep the two in step.
pub fn is_valid_trace_id(value: &str) -> bool {
    value.len() == 32
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && value.bytes().any(|b| b != b'0')
}

/// The trace id as stored: itself when well-formed, `None`
/// otherwise: a corrupt or foreign value stores NULL
/// rather than minting an unbounded lookup key.
pub fn capped_trace_id(value: &Option<String>) -> Option<&str> {
    value.as_deref().filter(|v| is_valid_trace_id(v))
}

/// Most distinct request tags one row may carry. Mirrors
/// core's `MAX_REQUEST_TAGS`; duplicated because this
/// crate depends on no workspace crate. Keep in step.
pub const MAX_REQUEST_TAGS: usize = 8;
/// Longest single request tag. Mirrors core's
/// `MAX_REQUEST_TAG_CHARS`.
pub const MAX_REQUEST_TAG_CHARS: usize = 64;

/// True when `value` is one well-formed client-stated
/// request tag: 1..=[`MAX_REQUEST_TAG_CHARS`] chars of
/// `[A-Za-z0-9._:/=-]`. Deliberately duplicated from
/// core's `request_tags::is_valid_request_tag`: this
/// crate depends on no workspace crate, and the grammar
/// is small and stable. Keep the two in step.
pub fn is_valid_request_tag(value: &str) -> bool {
    !value.is_empty()
        && value.chars().count() <= MAX_REQUEST_TAG_CHARS
        && value.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'/' | b'=' | b'-')
        })
}

/// The tags as stored: the canonical sorted, deduplicated
/// set when every stated tag is well-formed and the
/// distinct count is within [`MAX_REQUEST_TAGS`], `None`
/// otherwise: a corrupt or foreign value stores NULL
/// (untagged) rather than minting unbounded lookup keys
/// in the side table. An empty list is no tags stated,
/// so it stores `None` too, never an empty set.
pub fn canonical_request_tags(value: &Option<Vec<String>>) -> Option<Vec<String>> {
    let tags = value.as_ref()?;
    if tags.is_empty() || tags.iter().any(|tag| !is_valid_request_tag(tag)) {
        return None;
    }
    let mut tags = tags.clone();
    tags.sort();
    tags.dedup();
    if tags.len() > MAX_REQUEST_TAGS {
        return None;
    }
    Some(tags)
}

/// One stated/known unit-billing quantity on a side-operation
/// row, in the scale pricing consumes. The operation decides
/// which variant applies (see [`UsageRecord::unit_quantity`]);
/// a quantity carried on the wrong operation never prices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnitQuantity {
    /// Images actually returned.
    Images(u32),
    /// Speech input characters (Unicode scalars).
    SpeechChars(u32),
    /// Transcription duration, milliseconds.
    TranscriptionMillis(u64),
    /// Rerank search units, micro-units (units x 1,000,000).
    SearchUnitsMicro(u64),
}

impl UnitQuantity {
    /// True when the stated quantity bills something: a
    /// stated zero is a known no-charge unit component and
    /// needs no unit rate to price.
    pub fn is_positive(&self) -> bool {
        match self {
            UnitQuantity::Images(n) | UnitQuantity::SpeechChars(n) => *n > 0,
            UnitQuantity::TranscriptionMillis(n) | UnitQuantity::SearchUnitsMicro(n) => *n > 0,
        }
    }
}

impl UsageRecord {
    /// The unit-billing quantity this row's operation prices,
    /// if the operation has one: outer `None` = no unit
    /// billing on this surface (chat, embeddings,
    /// moderations — token pricing exactly as before); inner
    /// `None` = the operation bills by unit but this row's
    /// quantity is absent/unknown, which is never a zero.
    /// Translations share the transcription duration shape
    /// (`usage.seconds`), so they price by the same rate.
    pub fn unit_quantity(&self) -> Option<Option<UnitQuantity>> {
        match self.operation.as_str() {
            "images/generations" | "images/edits" => {
                Some(self.images_returned.map(UnitQuantity::Images))
            }
            "audio/speech" => Some(self.speech_input_chars.map(UnitQuantity::SpeechChars)),
            "audio/transcriptions" | "audio/translations" => Some(
                self.transcription_millis
                    .map(UnitQuantity::TranscriptionMillis),
            ),
            "rerank" => Some(self.search_units_micro.map(UnitQuantity::SearchUnitsMicro)),
            _ => None,
        }
    }
}

fn default_operation() -> String {
    "chat".to_string()
}

/// Byte cap on a stored route explanation. The server pops
/// attempt entries (marking the trail truncated) to fit; a
/// value still over the cap is stored as `None` rather than
/// truncated into invalid JSON.
pub const MAX_ROUTE_EXPLANATION_BYTES: usize = 8192;

/// The explanation as stored: itself when within the byte
/// cap, `None` when over it.
pub fn capped_route_explanation(value: &Option<String>) -> Option<&str> {
    value
        .as_deref()
        .filter(|v| v.len() <= MAX_ROUTE_EXPLANATION_BYTES)
}

/// A tagged proxy persisted in storage.
///
/// Storage owns its own record shape so it never depends on the providers
/// crate; the server converts to/from `vibe_router_providers::ProxyEntry`.
///
/// `Debug` is manual: the URL routinely embeds `user:pass@`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyRecord {
    pub id: String,
    pub url: String,
    /// Tier tag: `cf-worker`, `datacenter`, `residential`, `direct`.
    pub tag: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_weight")]
    pub weight: u32,
}

impl std::fmt::Debug for ProxyRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProxyRecord")
            .field("id", &self.id)
            .field("url", &crate::redact_url_for_log(&self.url))
            .field("tag", &self.tag)
            .field("enabled", &self.enabled)
            .field("weight", &self.weight)
            .finish()
    }
}

fn default_true() -> bool {
    true
}

fn default_weight() -> u32 {
    1
}

impl Default for UsageRecord {
    fn default() -> Self {
        Self {
            requested_model: String::new(),
            served_model: String::new(),
            provider: String::new(),
            combo: None,
            status: 200,
            streamed: false,
            prompt_tokens: 0,
            completion_tokens: 0,
            cache_read_input_tokens: 0,
            cache_creation_input_tokens: 0,
            usage_estimated: false,
            usage_unreadable: false,
            latency: Duration::ZERO,
            failovers: 0,
            cost_micros: 0,
            ts: now_secs(),
            role: None,
            cached: false,
            error_code: None,
            unpriced: false,
            route_explanation: None,
            operation: default_operation(),
            images_returned: None,
            speech_input_chars: None,
            transcription_millis: None,
            search_units_micro: None,
            request_id: None,
            ttft_ms: None,
            trace_id: None,
            tags: None,
        }
    }
}

/// Serialize a `Duration` as whole milliseconds and back, so rows stay
/// readable and a round trip preserves sub-ms precision.
mod duration_secs {
    use std::time::Duration;

    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(d: &Duration, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_u64(d.as_millis() as u64)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Duration, D::Error> {
        Ok(Duration::from_millis(u64::deserialize(d)?))
    }
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs() as i64
}

/// Aggregate usage counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageMetricsSummary {
    pub requests: u64,
    pub succeeded: u64,
    pub failed: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    /// Cache-read / cache-creation subsets of `prompt_tokens`,
    /// summed over raw rows plus the rollup. `#[serde(default)]`
    /// keeps summaries serialized before these fields existed
    /// readable as zero.
    #[serde(default)]
    pub cache_read_input_tokens: u64,
    #[serde(default)]
    pub cache_creation_input_tokens: u64,
    pub total_cost_micros: u64,
    /// Rows whose tokens were estimated, not reported.
    pub estimated_rows: u64,
    /// Requests that streamed.
    pub streamed_requests: u64,
    /// Candidates skipped via failover.
    pub failovers: u64,
    /// Mean latency across all requests, milliseconds.
    pub avg_latency_ms: u64,
    /// p50 / p95 / p99 latency, milliseconds.
    pub p50_latency_ms: u64,
    pub p95_latency_ms: u64,
    pub p99_latency_ms: u64,
    /// Rows carrying a measured TTFT sample (wave 63 batch
    /// B), raw plus rollup. `#[serde(default)]` keeps older
    /// summaries readable as zero samples.
    #[serde(default)]
    pub ttft_samples: u64,
    /// Mean measured TTFT across `ttft_samples`, exact after
    /// retention folding (rollup sum/count). `None` when no
    /// sample exists — unknown, never zero.
    #[serde(default)]
    pub avg_ttft_ms: Option<u64>,
    /// Rows carrying a qualifying measured decode-throughput
    /// sample, raw plus rollup.
    #[serde(default)]
    pub throughput_samples: u64,
    /// Mean measured decode throughput in milli-tokens/sec
    /// across `throughput_samples`, exact after folding.
    /// `None` when no sample exists.
    #[serde(default)]
    pub avg_throughput_tps_milli: Option<u64>,
    /// Exact sum of recorded request latency in milliseconds
    /// over all retained history (raw rows plus the rollup;
    /// every recorded row contributes, so the sample count
    /// behind it is `requests`). Exported for Prometheus
    /// sum/count windowed means; exact after retention
    /// folding. `#[serde(default)]` keeps older summaries
    /// readable as zero.
    #[serde(default)]
    pub latency_sum_ms: u64,
    /// Exact sum of measured TTFT in milliseconds over
    /// `ttft_samples`, raw plus rollup. Zero with zero
    /// samples means unknown, never a measured zero TTFT.
    #[serde(default)]
    pub ttft_sum_ms: u64,
    /// Exact sum of per-request measured decode-throughput
    /// samples in milli-tokens/sec over
    /// `throughput_samples`, raw plus rollup. This is a sum
    /// of per-request rates (its mean is a mean-of-rates),
    /// not an aggregate tokens/sec across requests.
    #[serde(default)]
    pub throughput_milli_sum: u64,
}

impl UsageMetricsSummary {
    pub fn total_tokens(&self) -> u64 {
        self.prompt_tokens.saturating_add(self.completion_tokens)
    }
}

/// Measured per-model aggregates over a stated trailing window of
/// recorded usage rows. Present only for models with at least one
/// non-cached recorded outcome in the window; absence means "no
/// samples", never a fabricated zero.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelUsageAggregate {
    /// Addressable id the aggregate describes (`provider/model`, a combo
    /// name for requests addressed to the combo, or an alias).
    pub model: String,
    /// Median latency of successful (2xx) recorded outcomes, nearest-rank.
    /// `None` when the window contains samples but no success.
    pub latency_p50_ms: Option<u64>,
    /// Successful recorded outcomes / all recorded outcomes in window.
    /// These are final request outcomes, not per-attempt results: a
    /// combo member that failed before a fallback succeeded has no row.
    pub success_rate: f64,
    /// Non-cached recorded outcomes in the window.
    pub samples: u64,
    /// Recorded outcomes in the window that succeeded (2xx) — the
    /// denominator behind `latency_p50_ms`. Latency evidence floors
    /// count this, not `samples`. `#[serde(default)]` keeps
    /// aggregates serialized before this field existed readable
    /// (as zero successes: no latency evidence, never invented).
    #[serde(default)]
    pub success_samples: u64,
    /// Median measured TTFT (wave 63 batch B) over the
    /// window's TTFT samples, nearest-rank exact while the
    /// window fits the exact-sample cap, histogram bucket
    /// bound beyond it (the latency discipline). `None` =
    /// no TTFT sample in the window, never zero.
    /// `#[serde(default)]` keeps older aggregates readable.
    #[serde(default)]
    pub ttft_p50_ms: Option<u64>,
    /// TTFT samples behind `ttft_p50_ms` (disconnects after
    /// the first token included; see
    /// [`UsageRecord::ttft_sample_ms`]).
    #[serde(default)]
    pub ttft_samples: u64,
    /// Median measured decode throughput in milli-tokens/sec
    /// over qualifying samples (see
    /// [`UsageRecord::throughput_sample_tps_milli`]), same
    /// exact/histogram discipline. `None` = no qualifying
    /// sample, never zero.
    #[serde(default)]
    pub throughput_p50_tps_milli: Option<u64>,
    /// Qualifying throughput samples behind the p50.
    #[serde(default)]
    pub throughput_samples: u64,
}

/// Cost for one dimension of a breakdown.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CostLine {
    pub key: String,
    pub requests: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    /// Cache-read / cache-creation subsets of `prompt_tokens`.
    #[serde(default)]
    pub cache_read_input_tokens: u64,
    #[serde(default)]
    pub cache_creation_input_tokens: u64,
    pub cost_micros: u64,
    /// Rows in this line whose tokens were estimated.
    pub estimated_rows: u64,
    /// Rows in this line with no matching rate: their cost is
    /// unknown, so `cost_micros` is a floor for the line — a
    /// zero here with unpriced rows must never render as $0.
    #[serde(default)]
    pub unpriced_rows: u64,
}

/// Recorded usage/cost for one client-stated request tag
/// (or the explicit untagged bucket), over retained raw
/// rows only (wave 74 batch B). `succeeded` is status
/// 200-299 and `failed` is status >= 400 except 499, the
/// classification every aggregate here uses; rows in
/// neither class (3xx, 499) count only in `requests`.
/// `cost_micros` is the priced sum: when `unpriced_rows`
/// is nonzero it is a floor (`cost_is_floor`), never the
/// tag's true cost, and unknown cost is never filled in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagCostLine {
    pub requests: u64,
    pub succeeded: u64,
    pub failed: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    pub cost_micros: u64,
    pub unpriced_rows: u64,
    /// `cost_micros` understates the true cost because
    /// some rows in this line were unpriced.
    pub cost_is_floor: bool,
}

/// Per-tag recorded usage/cost (wave 74 batch B), over
/// retained raw rows only: retention folding drops a
/// row's tags with the row (the rollup never carries
/// client labels), so once history has folded,
/// `retention_truncated` is true and these figures cover
/// the raw remainder, not all history. This is NOT a
/// partition of the total: a multi-tag row counts its
/// full requests/tokens/cost under each of its tags, so
/// the per-tag lines overlap and their sums exceed the
/// recorded total. `untagged` is the explicit bucket for
/// raw rows that stated no tags, so tagged plus untagged
/// coverage can be read without deriving it by
/// subtraction. Tags are self-asserted labels, not
/// identities.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TagCostBreakdown {
    /// One line per distinct tag on retained raw rows,
    /// keyed by the exact tag string.
    pub tags: BTreeMap<String, TagCostLine>,
    /// Retained raw rows that stated no tags.
    pub untagged: TagCostLine,
    /// Folded (retention-pruned) history exists, so the
    /// per-tag figures cover retained raw rows only and
    /// understate all-history attribution.
    pub retention_truncated: bool,
}

/// A cost breakdown sliced by provider, model, combo, and Vibe role.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CostBreakdown {
    pub total_micros: u64,
    pub by_provider: BTreeMap<String, CostLine>,
    pub by_model: BTreeMap<String, CostLine>,
    pub by_combo: BTreeMap<String, CostLine>,
    pub by_role: BTreeMap<String, CostLine>,
    /// Per-tag attribution over retained raw rows (wave
    /// 74 batch B). Unlike the slices above this is not
    /// exact after retention folding and not a partition;
    /// see [`TagCostBreakdown`]. Additive:
    /// `#[serde(default)]` keeps breakdowns serialized
    /// before this field existed readable.
    #[serde(default)]
    pub by_tag: TagCostBreakdown,
    /// Rows priced with no matching rate — cost is genuinely unknown, so we
    /// say so rather than silently counting them as zero.
    pub unpriced_rows: u64,
}

/// The last successfully applied remote-catalog snapshot, persisted
/// so a restart can replay it before (or instead of) the first feed
/// fetch: the registry then serves the catalog it already had
/// rather than starting nearly empty while a mirror is down.
/// `payload` is the opaque replay document the providers crate
/// produced — storage never parses it. `url` records which feed it
/// came from: a snapshot is only replayed while the configured
/// feed URL still matches, so repointing the feed never resurrects
/// the old feed's providers. `generated_at` is the feed's own
/// timestamp (epoch seconds) when it stated one; it seeds the
/// monotonic stale-feed guard across restarts. `saved_at` is when
/// this process wrote the row (epoch seconds).
/// Hard cap on a persisted catalog snapshot payload (8 MiB),
/// enforced on save *and* on load: a row written by anything else
/// (an older build, a hand-edited database) must not be read whole
/// into memory or replayed. The providers crate's save-side cap
/// (`MAX_SNAPSHOT_PAYLOAD_BYTES`) is the same value; a CLI test
/// pins the two together so they cannot drift.
pub const MAX_CATALOG_SNAPSHOT_PAYLOAD_BYTES: usize = 8 * 1024 * 1024;

/// `Debug` is manual: `url` may carry a query token and `payload`
/// is a whole catalog document — it shows as a byte count, never
/// verbatim.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogSnapshot {
    pub url: String,
    pub generated_at: Option<i64>,
    pub saved_at: i64,
    pub payload: String,
}

impl std::fmt::Debug for CatalogSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CatalogSnapshot")
            .field("url", &crate::redact_url_for_log(&self.url))
            .field("generated_at", &self.generated_at)
            .field("saved_at", &self.saved_at)
            .field("payload", &format_args!("<{} bytes>", self.payload.len()))
            .finish()
    }
}

/// The last landed assignment/models evidence pair
/// (trailing-24h aggregates + all-history proven keys),
/// persisted so a restart seeds the evidence caches
/// stale instead of paying the cold scan bound (or
/// flipping readiness to `evidence_unavailable`) on the
/// first poll (wave 97 batch B). `payload` is the opaque
/// JSON document the server produced — storage never
/// parses it. `saved_at` is when the evidence landed
/// (epoch seconds); the server refuses to seed from a
/// snapshot too old for its window. Hard cap on the
/// payload (1 MiB), enforced on save *and* on load like
/// the catalog snapshot: a row written by anything else
/// must not be read whole into memory.
pub const MAX_EVIDENCE_SNAPSHOT_PAYLOAD_BYTES: usize = 1024 * 1024;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceSnapshot {
    pub saved_at: i64,
    pub payload: String,
}

/// Manual `Debug`: the payload is a whole evidence
/// document — byte count only, never verbatim.
impl std::fmt::Debug for EvidenceSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EvidenceSnapshot")
            .field("saved_at", &self.saved_at)
            .field("payload", &format_args!("<{} bytes>", self.payload.len()))
            .finish()
    }
}

/// Per-million-token rates, in micro-dollars, keyed by `provider/model`
/// or a bare upstream model id.
///
/// Three tiers price a request, most authoritative first: a persisted
/// operator rate (set via `POST /api/rates` / `vibe-router rates set`,
/// stored in the `rates` table), then a declared `price_micros` from
/// config/catalog/runtime declarations (in-memory only — the config
/// file does *not* seed the rates table), then an embedded frontier
/// estimate ([`Rates::default_frontier_rates`]). A model matched by
/// no tier is *unpriced*, never free; an explicit zero rate is how
/// free is stated. `GET /api/rates` shows which tier prices each
/// model.
///
/// Each side is bounded by [`MAX_RATE_MICROS`]: an unbounded
/// `u64` rate (e.g. `u64::MAX` via the admin API) priced usage at
/// a cost that wrapped negative through the SQLite `i64` column,
/// the daily-spend sum clamped to 0, and the budget gate stopped
/// tripping — a rate edit silently disabling the spend cap.
///
/// Prompt-cache tokens price separately from the rest of the
/// prompt: cache reads and cache creations are subsets of the
/// prompt total (see [`UsageRecord::cache_read_input_tokens`]),
/// and charging them the full prompt rate overstates cache-heavy
/// spend by up to ~10x on the input side. The cache rates are
/// optional: when unstated (`None` — every declared `price_micros`,
/// whose wire shape stays `{prompt, completion}`, and every
/// persisted rate written before cache rates existed), pricing
/// applies the Anthropic convention of 0.1x the prompt rate for a
/// cache read and 1.25x for a cache creation. An explicitly stated
/// cache rate (including an explicit 0) is honored as stated.
///
/// Side operations may also bill by unit (wave 58 batch B):
/// per returned image, per 1M speech input characters, per
/// transcription second, per rerank search unit. Those rates
/// are optional and persisted-operator only (declared
/// `price_micros` and frontier estimates never state them):
/// `None` is unstated, never free, and a stated unit quantity
/// beside an unstated unit rate books unpriced rather than
/// dropping the unit charge. An explicit 0 states the unit
/// side is free (e.g. token-billed images whose token rates
/// carry the whole bill).
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Rates {
    /// Micro-dollars per 1M prompt tokens (the non-cache share).
    pub prompt_micros: u64,
    /// Micro-dollars per 1M completion tokens.
    pub completion_micros: u64,
    /// Micro-dollars per 1M cache-read prompt tokens, when stated.
    /// `None` prices reads at 0.1x `prompt_micros`. Skipped in
    /// serialization when unstated, so the serialized shape of a
    /// rate without cache pricing is unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_micros: Option<u64>,
    /// Micro-dollars per 1M cache-creation prompt tokens, when
    /// stated. `None` prices creations at 1.25x `prompt_micros`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation_micros: Option<u64>,
    /// Micro-dollars per returned image, when stated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_micros: Option<u64>,
    /// Micro-dollars per 1M speech input characters
    /// (Unicode scalars), when stated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speech_char_micros: Option<u64>,
    /// Micro-dollars per transcription second, when stated
    /// (quantities ride in milliseconds internally).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcription_second_micros: Option<u64>,
    /// Micro-dollars per rerank search unit, when stated
    /// (fractional units price proportionally).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search_unit_micros: Option<u64>,
}

/// Ceiling for one side of a [`Rates`] pair, in micro-dollars per
/// 1M tokens: 10^12 micros = $1,000,000 per 1M tokens ($1 per
/// token). That is orders of magnitude above any real price —
/// frontier completion rates are tens of dollars per 1M tokens —
/// so no legitimate rate is refused, while cost arithmetic stays
/// far from the `i64` storage column's wrap point. Enforced at
/// the admin API, the CLI, and the storage layer; values already
/// stored above it (or negative, from a pre-ceiling wrap) clamp
/// to it on load so they price astronomically and trip the
/// budget instead of disabling it.
// Same value as core's MAX_PRICE_MICROS (storage does not
// depend on core); config validation enforces that side.
pub const MAX_RATE_MICROS: u64 = 1_000_000_000_000;

impl Rates {
    /// Reject a rate with either side above [`MAX_RATE_MICROS`].
    /// The message names the offending field and the ceiling, for
    /// the API/CLI/storage error surfaces that share it.
    pub fn validate(&self) -> Result<(), String> {
        for (field, value) in [
            ("prompt_micros", Some(self.prompt_micros)),
            ("completion_micros", Some(self.completion_micros)),
            ("cache_read_micros", self.cache_read_micros),
            ("cache_creation_micros", self.cache_creation_micros),
            ("image_micros", self.image_micros),
            ("speech_char_micros", self.speech_char_micros),
            (
                "transcription_second_micros",
                self.transcription_second_micros,
            ),
            ("search_unit_micros", self.search_unit_micros),
        ] {
            let Some(value) = value else { continue };
            if value > MAX_RATE_MICROS {
                return Err(format!(
                    "{field} {value} exceeds the maximum rate of {MAX_RATE_MICROS} \
                     micro-dollars ($1,000,000 per 1M tokens, per image, \
                     per 1M speech characters, per transcription second, \
                     or per search unit, by field)"
                ));
            }
        }
        Ok(())
    }

    /// This rate with each side clamped to [`MAX_RATE_MICROS`].
    /// For values that arrive without a rejection path (declared
    /// `price_micros` pushed into storage, rows already on disk):
    /// clamping keeps them pricing — hugely, so the budget gate
    /// trips — instead of wrapping or vanishing into "unpriced".
    pub fn clamped(&self) -> Rates {
        Rates {
            prompt_micros: self.prompt_micros.min(MAX_RATE_MICROS),
            completion_micros: self.completion_micros.min(MAX_RATE_MICROS),
            cache_read_micros: self.cache_read_micros.map(|v| v.min(MAX_RATE_MICROS)),
            cache_creation_micros: self.cache_creation_micros.map(|v| v.min(MAX_RATE_MICROS)),
            image_micros: self.image_micros.map(|v| v.min(MAX_RATE_MICROS)),
            speech_char_micros: self.speech_char_micros.map(|v| v.min(MAX_RATE_MICROS)),
            transcription_second_micros: self
                .transcription_second_micros
                .map(|v| v.min(MAX_RATE_MICROS)),
            search_unit_micros: self.search_unit_micros.map(|v| v.min(MAX_RATE_MICROS)),
        }
    }

    /// The honest effective input rate of a persisted rate:
    /// the highest price a prompt token can carry — prompt,
    /// stated cache-read, and cache-creation (stated, or
    /// ceil(1.25x prompt) unstated, the multiplier
    /// [`Rates::cost_micros_with_cache`] applies). The
    /// price-ceiling gate judges this beside the declared
    /// price (core's `PersistedRate::effective_input_micros`
    /// is the same rule on the gate's view of this rate;
    /// storage depends on no workspace crate, so the small
    /// rule is stated in both places and pinned by tests in
    /// each). Saturating, never wrapping cheap.
    pub fn effective_input_micros(&self) -> u64 {
        let creation = self.cache_creation_micros.unwrap_or_else(|| {
            self.prompt_micros
                .saturating_add(self.prompt_micros.div_ceil(4))
        });
        self.prompt_micros
            .max(self.cache_read_micros.unwrap_or(0))
            .max(creation)
    }

    /// True when any side (cache and unit sides included)
    /// states a nonzero rate: a model priced only per image /
    /// character / second / search unit still meter-bills, so
    /// it must not read free to the budget gate on side
    /// operations.
    pub fn is_nonzero(&self) -> bool {
        self.prompt_micros > 0
            || self.completion_micros > 0
            || self.cache_read_micros.is_some_and(|r| r > 0)
            || self.cache_creation_micros.is_some_and(|r| r > 0)
            || self.image_micros.is_some_and(|r| r > 0)
            || self.speech_char_micros.is_some_and(|r| r > 0)
            || self.transcription_second_micros.is_some_and(|r| r > 0)
            || self.search_unit_micros.is_some_and(|r| r > 0)
    }

    /// True when any unit side (image / speech character /
    /// transcription second / search unit) states a
    /// nonzero rate (wave 86 batch B): such a model
    /// meter-bills by unit even when its token sides are
    /// zero, so `/v1/models` must not advertise it as a
    /// bare zero token price and token-price filters
    /// must not judge it on the token sides alone.
    pub fn has_nonzero_unit(&self) -> bool {
        self.image_micros.is_some_and(|r| r > 0)
            || self.speech_char_micros.is_some_and(|r| r > 0)
            || self.transcription_second_micros.is_some_and(|r| r > 0)
            || self.search_unit_micros.is_some_and(|r| r > 0)
    }

    /// The stated unit rate for one operation's unit billing:
    /// outer `None` = the operation has no unit billing;
    /// inner `None` = unit billing exists but this rate does
    /// not state it (unstated, never free).
    pub fn unit_rate_for_operation(&self, operation: &str) -> Option<Option<u64>> {
        match operation {
            "images/generations" | "images/edits" => Some(self.image_micros),
            "audio/speech" => Some(self.speech_char_micros),
            "audio/transcriptions" | "audio/translations" => Some(self.transcription_second_micros),
            "rerank" => Some(self.search_unit_micros),
            _ => None,
        }
    }

    /// Cost in micro-dollars for a request, rounded to the
    /// nearest micro (half up) over the *combined* prompt +
    /// completion numerator. Flooring each side separately priced
    /// tiny requests at 0 while counting them priced; a combined
    /// cost below half a micro still rounds to 0 — integer micros
    /// cannot represent it, and the row is priced, not unpriced.
    pub fn cost_micros(&self, prompt_tokens: u32, completion_tokens: u32) -> u64 {
        self.cost_micros_with_cache(prompt_tokens, completion_tokens, 0, 0)
    }

    /// Cost in micro-dollars for a request whose prompt includes
    /// reported cache-read / cache-creation tokens, rounded to the
    /// nearest micro (half up) over the combined numerator, exactly
    /// like [`Rates::cost_micros`].
    ///
    /// `cache_read_input_tokens` and `cache_creation_input_tokens`
    /// are subsets of `prompt_tokens` (the canonical total includes
    /// them in both wire conventions), so the non-cache share is
    /// what remains after subtracting both — never double-counted.
    /// Components are clamped to the prompt total (reads first,
    /// then creations against what is left): a hostile or partial
    /// usage report claiming more cache tokens than prompt tokens
    /// prices at most the whole prompt at cache rates, and the
    /// subtraction can never underflow.
    ///
    /// Unstated cache rates apply the documented multipliers of
    /// the prompt rate — 0.1x for reads, 1.25x for creations — as
    /// exact rationals over a common denominator of 20, so a prompt
    /// rate not divisible by 10 or 4 still prices the cache share
    /// proportionally instead of rounding the rate first.
    pub fn cost_micros_with_cache(
        &self,
        prompt_tokens: u32,
        completion_tokens: u32,
        cache_read_input_tokens: u32,
        cache_creation_input_tokens: u32,
    ) -> u64 {
        let numerator = self.token_numerator(
            prompt_tokens,
            completion_tokens,
            cache_read_input_tokens,
            cache_creation_input_tokens,
        );
        let total = (numerator + 10_000_000) / 20_000_000;
        total.min(u64::MAX as u128) as u64
    }

    /// Token-cost numerator over a denominator of 20,000,000
    /// (the cache multipliers' common denominator 20, times
    /// the per-1M-token scale), shared by the plain and
    /// unit-inclusive prices so both round once, half up,
    /// over the combined bill.
    fn token_numerator(
        &self,
        prompt_tokens: u32,
        completion_tokens: u32,
        cache_read_input_tokens: u32,
        cache_creation_input_tokens: u32,
    ) -> u128 {
        let read = cache_read_input_tokens.min(prompt_tokens) as u128;
        let creation = cache_creation_input_tokens.min(prompt_tokens - read as u32) as u128;
        let non_cache = prompt_tokens as u128 - read - creation;
        // Work in u128: `tokens * rate` overflows u64 for absurd
        // token counts, and a router must not panic on a hostile
        // upstream's usage report. The numerator is scaled by 20
        // (the multipliers' common denominator: 0.1 = 2/20,
        // 1.25 = 25/20); even u32::MAX tokens at u64::MAX rates
        // stay far inside u128.
        let mut numerator = 20
            * (non_cache * self.prompt_micros as u128
                + completion_tokens as u128 * self.completion_micros as u128);
        numerator += match self.cache_read_micros {
            Some(rate) => 20 * read * rate as u128,
            None => 2 * read * self.prompt_micros as u128,
        };
        numerator += match self.cache_creation_micros {
            Some(rate) => 20 * creation * rate as u128,
            None => 25 * creation * self.prompt_micros as u128,
        };
        numerator
    }

    /// Cost in micro-dollars for a mixed token + unit bill,
    /// rounded half up once over the combined numerator.
    /// `None` when a positive stated unit quantity has no
    /// stated unit rate: that component is unrated, so the
    /// whole bill is unpriced rather than silently dropping
    /// the unit charge. A stated zero quantity needs no rate
    /// (known no-charge), and `unit: None` is the plain token
    /// price. Token sides price at their stated rates
    /// (including stated zeros) exactly as
    /// [`Rates::cost_micros_with_cache`].
    pub fn cost_micros_with_unit(
        &self,
        prompt_tokens: u32,
        completion_tokens: u32,
        cache_read_input_tokens: u32,
        cache_creation_input_tokens: u32,
        unit: Option<UnitQuantity>,
    ) -> Option<u64> {
        // Unit numerator over the same 20,000,000 denominator:
        // per-image is exact micros (x20M), per-1M-chars and
        // per-search-unit (micro-unit quantities) divide by
        // 1M (x20), per-second over millisecond quantities
        // divides by 1,000 (x20,000). Saturating: a hostile
        // quantity/rate pair prices astronomically and trips
        // the budget, never wraps cheap.
        let unit_numerator: u128 = match unit {
            None => 0,
            Some(quantity) if !quantity.is_positive() => 0,
            Some(UnitQuantity::Images(count)) => (count as u128)
                .saturating_mul(self.image_micros? as u128)
                .saturating_mul(20_000_000),
            Some(UnitQuantity::SpeechChars(chars)) => (chars as u128)
                .saturating_mul(self.speech_char_micros? as u128)
                .saturating_mul(20),
            Some(UnitQuantity::TranscriptionMillis(millis)) => (millis as u128)
                .saturating_mul(self.transcription_second_micros? as u128)
                .saturating_mul(20_000),
            Some(UnitQuantity::SearchUnitsMicro(micro)) => (micro as u128)
                .saturating_mul(self.search_unit_micros? as u128)
                .saturating_mul(20),
        };
        let numerator = self
            .token_numerator(
                prompt_tokens,
                completion_tokens,
                cache_read_input_tokens,
                cache_creation_input_tokens,
            )
            .saturating_add(unit_numerator);
        let total = numerator.saturating_add(10_000_000) / 20_000_000;
        Some(total.min(u64::MAX as u128) as u64)
    }

    /// Return embedded default rates for major frontier models and providers.
    pub fn default_frontier_rates() -> BTreeMap<String, Rates> {
        let mut m = BTreeMap::new();
        // OpenAI
        m.insert(
            "gpt-4o".into(),
            Rates {
                prompt_micros: 2_500_000,
                completion_micros: 10_000_000,
                ..Default::default()
            },
        );
        m.insert(
            "gpt-4o-mini".into(),
            Rates {
                prompt_micros: 150_000,
                completion_micros: 600_000,
                ..Default::default()
            },
        );
        m.insert(
            "o1".into(),
            Rates {
                prompt_micros: 15_000_000,
                completion_micros: 60_000_000,
                ..Default::default()
            },
        );
        m.insert(
            "o3-mini".into(),
            Rates {
                prompt_micros: 1_100_000,
                completion_micros: 4_400_000,
                ..Default::default()
            },
        );
        // Anthropic
        m.insert(
            "claude-3-7-sonnet".into(),
            Rates {
                prompt_micros: 3_000_000,
                completion_micros: 15_000_000,
                ..Default::default()
            },
        );
        m.insert(
            "claude-3-5-sonnet".into(),
            Rates {
                prompt_micros: 3_000_000,
                completion_micros: 15_000_000,
                ..Default::default()
            },
        );
        m.insert(
            "claude-3-5-haiku".into(),
            Rates {
                prompt_micros: 800_000,
                completion_micros: 4_000_000,
                ..Default::default()
            },
        );
        m.insert(
            "claude-3-opus".into(),
            Rates {
                prompt_micros: 15_000_000,
                completion_micros: 75_000_000,
                ..Default::default()
            },
        );
        // DeepSeek
        m.insert(
            "deepseek-chat".into(),
            Rates {
                prompt_micros: 140_000,
                completion_micros: 280_000,
                ..Default::default()
            },
        );
        m.insert(
            "deepseek-v3".into(),
            Rates {
                prompt_micros: 140_000,
                completion_micros: 280_000,
                ..Default::default()
            },
        );
        m.insert(
            "deepseek-reasoner".into(),
            Rates {
                prompt_micros: 550_000,
                completion_micros: 2_190_000,
                ..Default::default()
            },
        );
        m.insert(
            "deepseek-r1".into(),
            Rates {
                prompt_micros: 550_000,
                completion_micros: 2_190_000,
                ..Default::default()
            },
        );
        // Google Gemini
        m.insert(
            "gemini-1.5-pro".into(),
            Rates {
                prompt_micros: 1_250_000,
                completion_micros: 5_000_000,
                ..Default::default()
            },
        );
        m.insert(
            "gemini-2.0-flash".into(),
            Rates {
                prompt_micros: 75_000,
                completion_micros: 300_000,
                ..Default::default()
            },
        );
        m.insert(
            "gemini-1.5-flash".into(),
            Rates {
                prompt_micros: 75_000,
                completion_micros: 300_000,
                ..Default::default()
            },
        );
        // Open-weights / Meta / Qwen
        m.insert(
            "llama-3.3-70b".into(),
            Rates {
                prompt_micros: 400_000,
                completion_micros: 400_000,
                ..Default::default()
            },
        );
        m.insert(
            "llama-3.1-70b".into(),
            Rates {
                prompt_micros: 400_000,
                completion_micros: 400_000,
                ..Default::default()
            },
        );
        m.insert(
            "qwen-2.5-72b".into(),
            Rates {
                prompt_micros: 400_000,
                completion_micros: 400_000,
                ..Default::default()
            },
        );
        m
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_never_prints_stored_secrets() {
        let mut provider = Provider::new(
            "p",
            "https://user:SENTINEL_STORED_BASE@api.example/v1?key=SENTINEL_STORED_QUERY",
        );
        provider.auth_secret = Some("SENTINEL_STORED_SECRET".into());
        provider.api_keys = vec!["SENTINEL_STORED_KEY".into()];
        provider.headers = vec![(
            "Authorization".into(),
            "Bearer SENTINEL_STORED_HEADER".into(),
        )];
        let proxy = ProxyRecord {
            id: "px".into(),
            url: "http://user:SENTINEL_PROXY_PASS@proxy.example:8080".into(),
            tag: "direct".into(),
            enabled: true,
            weight: 1,
        };
        let snapshot = CatalogSnapshot {
            url: "https://feed.example/c.json?token=SENTINEL_SNAPSHOT_TOKEN".into(),
            generated_at: None,
            saved_at: 0,
            payload: "{\"k\":\"SENTINEL_SNAPSHOT_PAYLOAD\"}".into(),
        };
        for dbg in [
            format!("{provider:?}"),
            format!("{proxy:?}"),
            format!("{snapshot:?}"),
        ] {
            for sentinel in [
                "SENTINEL_STORED_BASE",
                "SENTINEL_STORED_QUERY",
                "SENTINEL_STORED_SECRET",
                "SENTINEL_STORED_KEY",
                "SENTINEL_STORED_HEADER",
                "SENTINEL_PROXY_PASS",
                "SENTINEL_SNAPSHOT_TOKEN",
                "SENTINEL_SNAPSHOT_PAYLOAD",
            ] {
                assert!(!dbg.contains(sentinel), "{sentinel} leaked in {dbg}");
            }
        }
    }

    #[test]
    fn provider_all_keys_dedups_and_appends_legacy_secret() {
        let mut p = Provider::new("groq", "https://api.groq.test/v1");
        p.api_keys = vec!["k1".into(), "k2".into()];
        p.auth_secret = Some("k3".into());
        assert_eq!(p.all_keys(), vec!["k1", "k2", "k3"]);

        // A legacy secret already present in the pool is not duplicated.
        p.auth_secret = Some("k1".into());
        assert_eq!(p.all_keys(), vec!["k1", "k2"]);
    }

    #[test]
    fn provider_without_enabled_field_deserializes_enabled() {
        // Payloads written before `enabled` existed (or by hand without
        // it) read back enabled, matching Provider::new — not disabled.
        let p: Provider = serde_json::from_str(r#"{"id":"x","base_url":"https://x.test/v1"}"#)
            .expect("old payload parses");
        assert!(p.enabled);
        assert_eq!(p.last_health_check, None);
        // An explicit false still round-trips.
        let mut p = Provider::new("x", "https://x.test/v1");
        p.enabled = false;
        p.last_health_check = Some(99);
        let back: Provider = serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
        assert_eq!(back, p);
    }

    #[test]
    fn model_record_without_metadata_fields_still_deserializes() {
        // Provider payloads persisted before effort/metadata existed must
        // read back as unknown, not corrupt the row.
        let record: ModelRecord =
            serde_json::from_str(r#"{"id":"m","context":64000}"#).expect("old payload parses");
        assert_eq!(record.context, Some(64000));
        assert_eq!(record.effort_levels, None);
        assert_eq!(record.supports_tools, None);
        assert_eq!(record.free, None);
        assert_eq!(record.price_micros, None);
    }

    #[test]
    fn rate_cost_uses_million_token_denominator() {
        let r = Rates {
            prompt_micros: 1_000_000,     // $1 / 1M prompt tokens
            completion_micros: 2_000_000, // $2 / 1M completion tokens
            ..Default::default()
        };
        assert_eq!(r.cost_micros(1_000_000, 0), 1_000_000);
        assert_eq!(r.cost_micros(0, 1_000_000), 2_000_000);
        assert_eq!(r.cost_micros(500_000, 500_000), 1_500_000);
        // Sub-million requests still cost real money: the combined
        // numerator rounds to the nearest micro-dollar instead of
        // truncating a small request to zero.
        assert_eq!(r.cost_micros(1, 1), 3);
    }

    #[test]
    fn rate_cost_does_not_overflow_on_hostile_usage() {
        let r = Rates {
            prompt_micros: u64::MAX,
            completion_micros: u64::MAX,
            ..Default::default()
        };
        // Would overflow u64 if computed naively; must saturate instead.
        let cost = r.cost_micros(u32::MAX, u32::MAX);
        assert!(cost > 0);
    }

    #[test]
    fn rate_cost_rounds_combined_sides_to_nearest_micro() {
        // LOW5: flooring each side separately priced tiny requests
        // at 0 while counting them priced. The combined numerator
        // rounds to the nearest micro-dollar (half up).
        let r = Rates {
            prompt_micros: 400_000,
            completion_micros: 400_000,
            ..Default::default()
        };
        // Each side alone is 0.4 micros (floored to 0 before);
        // combined 0.8 rounds to 1.
        assert_eq!(r.cost_micros(1, 1), 1);
        // Exactly half a micro rounds up; below half stays 0
        // (integer micros cannot represent it).
        let half = Rates {
            prompt_micros: 500_000,
            completion_micros: 0,
            ..Default::default()
        };
        assert_eq!(half.cost_micros(1, 0), 1);
        let under = Rates {
            prompt_micros: 499_999,
            completion_micros: 0,
            ..Default::default()
        };
        assert_eq!(under.cost_micros(1, 0), 0);
        // Rounding never inflates an exact price.
        let exact = Rates {
            prompt_micros: 1_000_000,
            completion_micros: 2_000_000,
            ..Default::default()
        };
        assert_eq!(exact.cost_micros(3, 7), 17);
    }

    #[test]
    fn cache_tokens_price_at_default_multipliers_not_full_rate() {
        // Regression (audit): cache tokens were dropped before
        // pricing, so a cache-heavy prompt paid the full prompt
        // rate on every token — up to ~10x the input side, tripping
        // the daily budget early. Unstated cache rates apply the
        // Anthropic convention: reads 0.1x, creations 1.25x.
        let r = Rates {
            prompt_micros: 3_000_000, // $3 / 1M prompt tokens
            completion_micros: 15_000_000,
            ..Default::default()
        };
        // 1M prompt tokens, 900k of them cache reads: 100k at $3/1M
        // + 900k at $0.30/1M = $0.30 + $0.27, not $3.00.
        assert_eq!(r.cost_micros_with_cache(1_000_000, 0, 900_000, 0), 570_000);
        // All cache-read: exactly a tenth of the full-rate price.
        assert_eq!(
            r.cost_micros_with_cache(1_000_000, 0, 1_000_000, 0),
            300_000
        );
        // All cache-creation: 1.25x the full-rate price.
        assert_eq!(
            r.cost_micros_with_cache(1_000_000, 0, 0, 1_000_000),
            3_750_000
        );
        // Mixed shares sum exactly, completion unaffected:
        // 500k full ($1.50) + 400k read ($0.12) + 100k creation
        // ($0.375) + 100k completion ($1.50).
        assert_eq!(
            r.cost_micros_with_cache(1_000_000, 100_000, 400_000, 100_000),
            3_495_000
        );
        // No cache reported: identical to the plain price.
        assert_eq!(
            r.cost_micros_with_cache(123_456, 7_890, 0, 0),
            r.cost_micros(123_456, 7_890)
        );
    }

    #[test]
    fn explicit_cache_rates_are_honored_including_zero() {
        let r = Rates {
            prompt_micros: 3_000_000,
            completion_micros: 0,
            cache_read_micros: Some(100_000), // stated, below 0.1x
            cache_creation_micros: Some(0),   // stated free creations
            ..Default::default()
        };
        // 500k full ($1.50) + 400k read at $0.10/1M ($0.04) + 100k
        // creation at the stated zero.
        assert_eq!(
            r.cost_micros_with_cache(1_000_000, 0, 400_000, 100_000),
            1_540_000
        );
        // One side stated, the other still defaults: creation
        // unstated prices at 1.25x.
        let partial = Rates {
            cache_creation_micros: None,
            ..r
        };
        assert_eq!(
            partial.cost_micros_with_cache(1_000_000, 0, 400_000, 100_000),
            1_540_000 + 375_000
        );
    }

    #[test]
    fn cache_components_clamp_to_the_prompt_total() {
        // A hostile/partial report claiming more cache tokens than
        // prompt tokens (or cache tokens with no prompt total) must
        // neither underflow the non-cache share nor price more
        // tokens than the prompt total.
        let r = Rates {
            prompt_micros: 1_000_000,
            completion_micros: 0,
            ..Default::default()
        };
        // Reads clamp to the whole prompt: 100 tokens at 0.1x.
        assert_eq!(r.cost_micros_with_cache(100, 0, u32::MAX, u32::MAX), 10);
        // Creations clamp to what reads left: 60 read + 40 creation.
        assert_eq!(r.cost_micros_with_cache(100, 0, 60, u32::MAX), 6 + 50);
        // Cache tokens with no prompt total price nothing (the
        // canonical total includes them; there is nothing to take
        // a share of).
        assert_eq!(r.cost_micros_with_cache(0, 0, 1_000, 1_000), 0);
    }

    #[test]
    fn cache_multiplier_is_exact_for_indivisible_prompt_rates() {
        // 0.1x of a 5-micro rate is half a micro per 1M tokens;
        // rounding the rate first (to 0 or 1) would misprice by
        // 2x. The rational numerator keeps it exact.
        let r = Rates {
            prompt_micros: 5,
            completion_micros: 0,
            ..Default::default()
        };
        assert_eq!(r.cost_micros_with_cache(1_000_000, 0, 1_000_000, 0), 1);
        assert_eq!(r.cost_micros_with_cache(1_000_000, 0, 0, 1_000_000), 6);
    }

    #[test]
    fn cache_rates_validate_clamp_and_serialize_additively() {
        let over = Rates {
            prompt_micros: 1,
            completion_micros: 1,
            cache_read_micros: Some(MAX_RATE_MICROS + 1),
            cache_creation_micros: None,
            ..Default::default()
        };
        assert!(over.validate().is_err());
        assert_eq!(over.clamped().cache_read_micros, Some(MAX_RATE_MICROS));
        assert_eq!(over.clamped().cache_creation_micros, None);
        // Unstated cache rates keep the serialized shape unchanged;
        // a rate serialized before cache rates existed reads back
        // unstated (multiplier pricing), never zero.
        let plain = Rates {
            prompt_micros: 10,
            completion_micros: 20,
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_string(&plain).unwrap(),
            r#"{"prompt_micros":10,"completion_micros":20}"#
        );
        let back: Rates =
            serde_json::from_str(r#"{"prompt_micros":10,"completion_micros":20}"#).unwrap();
        assert_eq!(back, plain);
        let stated: Rates = serde_json::from_str(
            r#"{"prompt_micros":10,"completion_micros":20,"cache_read_micros":1}"#,
        )
        .unwrap();
        assert_eq!(stated.cache_read_micros, Some(1));
        assert_eq!(stated.cache_creation_micros, None);
    }

    #[test]
    fn effective_input_rate_is_the_highest_prompt_token_price() {
        // Wave 41 audit: the price ceiling judges a
        // persisted rate's effective input, cache terms
        // included — same rule as core's PersistedRate.
        let unstated = Rates {
            prompt_micros: 1_200_000,
            completion_micros: 0,
            ..Default::default()
        };
        assert_eq!(
            unstated.effective_input_micros(),
            1_500_000,
            "1.25x creation"
        );
        assert!(unstated.is_nonzero());
        let stated_free_creation = Rates {
            cache_creation_micros: Some(0),
            ..unstated
        };
        assert_eq!(stated_free_creation.effective_input_micros(), 1_200_000);
        let stated_read = Rates {
            cache_read_micros: Some(9_000_000),
            cache_creation_micros: Some(0),
            ..unstated
        };
        assert_eq!(stated_read.effective_input_micros(), 9_000_000);
        assert!(!Rates::default().is_nonzero());
        assert_eq!(Rates::default().effective_input_micros(), 0);
    }

    #[test]
    fn unit_rates_price_each_shape_and_sum_with_tokens() {
        // Wave 58 batch B: per returned image, per 1M speech
        // chars, per transcription second (millis), per
        // search unit (fractional, micro-units) — summed with
        // any token component, rounded once half up.
        let r = Rates {
            prompt_micros: 1_000_000,               // $1 / 1M prompt tokens
            completion_micros: 2_000_000,           // $2 / 1M completion
            image_micros: Some(40_000),             // $0.04 / image
            speech_char_micros: Some(15_000_000),   // $15 / 1M chars
            transcription_second_micros: Some(100), // $0.0001 / s
            search_unit_micros: Some(2_000),        // $0.002 / search unit
            ..Default::default()
        };
        // 2 images, no tokens: exactly 2 x 40,000.
        assert_eq!(
            r.cost_micros_with_unit(0, 0, 0, 0, Some(UnitQuantity::Images(2))),
            Some(80_000)
        );
        // Mixed: 1M prompt ($1) + 1 image ($0.04).
        assert_eq!(
            r.cost_micros_with_unit(1_000_000, 0, 0, 0, Some(UnitQuantity::Images(1))),
            Some(1_040_000)
        );
        // 1,000 speech chars at $15/1M = $0.015 = 15,000 micros.
        assert_eq!(
            r.cost_micros_with_unit(0, 0, 0, 0, Some(UnitQuantity::SpeechChars(1_000))),
            Some(15_000)
        );
        // 12.5 s = 12,500 millis at 100 micros/s = 1,250.
        assert_eq!(
            r.cost_micros_with_unit(0, 0, 0, 0, Some(UnitQuantity::TranscriptionMillis(12_500))),
            Some(1_250)
        );
        // Fractional search units: 1.5 units = 1,500,000
        // micro-units at 2,000 micros/unit = 3,000, plus
        // 40 prompt + 2 completion tokens at $1/$2 per 1M
        // (44 micros) in one combined rounding.
        assert_eq!(
            r.cost_micros_with_unit(40, 2, 0, 0, Some(UnitQuantity::SearchUnitsMicro(1_500_000))),
            Some(3_044)
        );
        // A positive quantity with no stated unit rate is
        // unrated (None), never dropped to a tokens-only or
        // $0 figure; a stated zero quantity needs no rate.
        let token_only = Rates {
            prompt_micros: 1_000_000,
            completion_micros: 0,
            ..Default::default()
        };
        assert_eq!(
            token_only.cost_micros_with_unit(0, 0, 0, 0, Some(UnitQuantity::Images(1))),
            None
        );
        assert_eq!(
            token_only.cost_micros_with_unit(0, 0, 0, 0, Some(UnitQuantity::Images(0))),
            Some(0)
        );
        // Explicit zero unit rate states the unit side free
        // (token-billed images): tokens price alone.
        let free_unit = Rates {
            image_micros: Some(0),
            ..token_only
        };
        assert_eq!(
            free_unit.cost_micros_with_unit(1_000_000, 0, 0, 0, Some(UnitQuantity::Images(3))),
            Some(1_000_000)
        );
        // A unit-only rate is nonzero (meter-bills; must not
        // read free), validates/clamps like every side, and
        // serializes additively.
        let unit_only = Rates {
            image_micros: Some(40_000),
            ..Default::default()
        };
        assert!(unit_only.is_nonzero());
        assert_eq!(
            serde_json::to_string(&unit_only).unwrap(),
            r#"{"prompt_micros":0,"completion_micros":0,"image_micros":40000}"#
        );
        let over = Rates {
            search_unit_micros: Some(MAX_RATE_MICROS + 1),
            ..Default::default()
        };
        assert!(over.validate().unwrap_err().contains("search_unit_micros"));
        assert_eq!(over.clamped().search_unit_micros, Some(MAX_RATE_MICROS));
    }

    #[test]
    fn usage_record_without_cache_fields_deserializes_zero() {
        // Snapshots/JSON written before cache tokens were carried
        // read back as zero, not as a corrupt row.
        let record: UsageRecord = serde_json::from_str(
            r#"{"requested_model":"m","served_model":"p/m","provider":"p",
                "status":200,"prompt_tokens":10,"completion_tokens":5}"#,
        )
        .expect("old payload parses");
        assert_eq!(record.cache_read_input_tokens, 0);
        assert_eq!(record.cache_creation_input_tokens, 0);
        assert_eq!(
            record.operation, "chat",
            "pre-operation payloads read as chat"
        );
        assert_eq!(record.images_returned, None);
        assert_eq!(record.speech_input_chars, None);
        assert_eq!(record.transcription_millis, None);
        assert_eq!(record.search_units_micro, None);
    }
}
