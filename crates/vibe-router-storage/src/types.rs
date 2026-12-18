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
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
    /// Epoch seconds; `None` means "never seen a health probe".
    #[serde(default)]
    pub last_health_check: Option<i64>,
    /// Absent reads as enabled, matching `Provider::new`: a payload
    /// written before this field existed must not resurrect as a
    /// disabled provider.
    #[serde(default = "default_true")]
    pub enabled: bool,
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
    /// True when token counts were estimated rather than reported upstream.
    /// This flag is what keeps an estimate from masquerading as a report.
    #[serde(default)]
    pub usage_estimated: bool,
    /// Wall-clock time from request receipt to response completion.
    #[serde(default, with = "duration_secs")]
    pub latency: Duration,
    /// Candidates tried before success.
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
    /// Router error code for a failed request (`rate_limit_exceeded`,
    /// `daily_budget_exceeded`, …), `None` on success. Lets measured
    /// aggregates exclude rows that are not upstream evidence —
    /// a budget-exceeded 429 never contacted the model and must
    /// not demote it in rankings.
    #[serde(default)]
    pub error_code: Option<String>,
    /// True when no rate (persisted, declared, or frontier) priced
    /// this row: `cost_micros` is then 0 because the price is unknown,
    /// not because the request was free. Persisted per row so the
    /// unpriced count survives restarts.
    #[serde(default)]
    pub unpriced: bool,
}

/// A tagged proxy persisted in storage.
///
/// Storage owns its own record shape so it never depends on the providers
/// crate; the server converts to/from `vibe_router_providers::ProxyEntry`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
            usage_estimated: false,
            latency: Duration::ZERO,
            failovers: 0,
            cost_micros: 0,
            ts: now_secs(),
            role: None,
            cached: false,
            error_code: None,
            unpriced: false,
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
}

/// Cost for one dimension of a breakdown.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CostLine {
    pub key: String,
    pub requests: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cost_micros: u64,
    /// Rows in this line whose tokens were estimated.
    pub estimated_rows: u64,
}

/// A cost breakdown sliced by provider, model, combo, and Vibe role.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CostBreakdown {
    pub total_micros: u64,
    pub by_provider: BTreeMap<String, CostLine>,
    pub by_model: BTreeMap<String, CostLine>,
    pub by_combo: BTreeMap<String, CostLine>,
    pub by_role: BTreeMap<String, CostLine>,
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogSnapshot {
    pub url: String,
    pub generated_at: Option<i64>,
    pub saved_at: i64,
    pub payload: String,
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
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Rates {
    /// Micro-dollars per 1M prompt tokens.
    pub prompt_micros: u64,
    /// Micro-dollars per 1M completion tokens.
    pub completion_micros: u64,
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
pub const MAX_RATE_MICROS: u64 = 1_000_000_000_000;

impl Rates {
    /// Reject a rate with either side above [`MAX_RATE_MICROS`].
    /// The message names the offending field and the ceiling, for
    /// the API/CLI/storage error surfaces that share it.
    pub fn validate(&self) -> Result<(), String> {
        for (field, value) in [
            ("prompt_micros", self.prompt_micros),
            ("completion_micros", self.completion_micros),
        ] {
            if value > MAX_RATE_MICROS {
                return Err(format!(
                    "{field} {value} exceeds the maximum rate of {MAX_RATE_MICROS} \
                     micro-dollars per 1M tokens ($1,000,000 per 1M tokens)"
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
        }
    }

    /// Cost in micro-dollars for a request, rounded to the
    /// nearest micro (half up) over the *combined* prompt +
    /// completion numerator. Flooring each side separately priced
    /// tiny requests at 0 while counting them priced; a combined
    /// cost below half a micro still rounds to 0 — integer micros
    /// cannot represent it, and the row is priced, not unpriced.
    pub fn cost_micros(&self, prompt_tokens: u32, completion_tokens: u32) -> u64 {
        // Work in u128: `tokens * rate` overflows u64 for absurd token counts,
        // and a router must not panic on a hostile upstream's usage report.
        let numerator = prompt_tokens as u128 * self.prompt_micros as u128
            + completion_tokens as u128 * self.completion_micros as u128;
        let total = (numerator + 500_000) / 1_000_000;
        total.min(u64::MAX as u128) as u64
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
            },
        );
        m.insert(
            "gpt-4o-mini".into(),
            Rates {
                prompt_micros: 150_000,
                completion_micros: 600_000,
            },
        );
        m.insert(
            "o1".into(),
            Rates {
                prompt_micros: 15_000_000,
                completion_micros: 60_000_000,
            },
        );
        m.insert(
            "o3-mini".into(),
            Rates {
                prompt_micros: 1_100_000,
                completion_micros: 4_400_000,
            },
        );
        // Anthropic
        m.insert(
            "claude-3-7-sonnet".into(),
            Rates {
                prompt_micros: 3_000_000,
                completion_micros: 15_000_000,
            },
        );
        m.insert(
            "claude-3-5-sonnet".into(),
            Rates {
                prompt_micros: 3_000_000,
                completion_micros: 15_000_000,
            },
        );
        m.insert(
            "claude-3-5-haiku".into(),
            Rates {
                prompt_micros: 800_000,
                completion_micros: 4_000_000,
            },
        );
        m.insert(
            "claude-3-opus".into(),
            Rates {
                prompt_micros: 15_000_000,
                completion_micros: 75_000_000,
            },
        );
        // DeepSeek
        m.insert(
            "deepseek-chat".into(),
            Rates {
                prompt_micros: 140_000,
                completion_micros: 280_000,
            },
        );
        m.insert(
            "deepseek-v3".into(),
            Rates {
                prompt_micros: 140_000,
                completion_micros: 280_000,
            },
        );
        m.insert(
            "deepseek-reasoner".into(),
            Rates {
                prompt_micros: 550_000,
                completion_micros: 2_190_000,
            },
        );
        m.insert(
            "deepseek-r1".into(),
            Rates {
                prompt_micros: 550_000,
                completion_micros: 2_190_000,
            },
        );
        // Google Gemini
        m.insert(
            "gemini-1.5-pro".into(),
            Rates {
                prompt_micros: 1_250_000,
                completion_micros: 5_000_000,
            },
        );
        m.insert(
            "gemini-2.0-flash".into(),
            Rates {
                prompt_micros: 75_000,
                completion_micros: 300_000,
            },
        );
        m.insert(
            "gemini-1.5-flash".into(),
            Rates {
                prompt_micros: 75_000,
                completion_micros: 300_000,
            },
        );
        // Open-weights / Meta / Qwen
        m.insert(
            "llama-3.3-70b".into(),
            Rates {
                prompt_micros: 400_000,
                completion_micros: 400_000,
            },
        );
        m.insert(
            "llama-3.1-70b".into(),
            Rates {
                prompt_micros: 400_000,
                completion_micros: 400_000,
            },
        );
        m.insert(
            "qwen-2.5-72b".into(),
            Rates {
                prompt_micros: 400_000,
                completion_micros: 400_000,
            },
        );
        m
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        };
        // Each side alone is 0.4 micros (floored to 0 before);
        // combined 0.8 rounds to 1.
        assert_eq!(r.cost_micros(1, 1), 1);
        // Exactly half a micro rounds up; below half stays 0
        // (integer micros cannot represent it).
        let half = Rates {
            prompt_micros: 500_000,
            completion_micros: 0,
        };
        assert_eq!(half.cost_micros(1, 0), 1);
        let under = Rates {
            prompt_micros: 499_999,
            completion_micros: 0,
        };
        assert_eq!(under.cost_micros(1, 0), 0);
        // Rounding never inflates an exact price.
        let exact = Rates {
            prompt_micros: 1_000_000,
            completion_micros: 2_000_000,
        };
        assert_eq!(exact.cost_micros(3, 7), 17);
    }
}
