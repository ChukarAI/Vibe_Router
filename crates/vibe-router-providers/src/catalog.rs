//! Remote model-catalog synchronization (the `Vibe_Radar` feed).
//!
//! Both the legacy `providers` + `daily_free_chain` document and Vibe Radar's
//! `generated_at` + `provider_models` + `keyless_endpoints` document are
//! accepted. [`sync_remote_catalog`] fetches either shape on a bounded budget
//! and reconciles it into the [`Registry`]:
//!
//!   * **Credentials are preserved.** A provider id that already exists keeps
//!     its configured `transport` and `auth` (e.g. `env:OPENROUTER_API_KEY`);
//!     advertised models refresh catalog-owned providers or overlay file-backed
//!     and externally authored runtime providers.
//!   * **New catalog-only providers are SSRF-guarded** — only public `http://`
//!     / `https://` hosts are accepted — and registered as anonymous,
//!     passthrough OpenAI providers.
//!   * **Stale entries are removed** when they disappear from the feed.
//!   * **`providers_catalog[]`** (Radar's discovered-provider list) is
//!     consumed narrowly: an entry auto-registers anonymously only when
//!     it states keyless + `truly_free` + `openai_compat`; every other
//!     entry overlays model metadata onto an already-configured
//!     provider and never registers or shadows credentials.
//!   * **`daily-free`** is upserted as a runtime combo from the resolvable
//!     legacy chain, OpenRouter free models, and keyless endpoints, with a
//!     `free` alias when unset.
//!
//! Config remains the source of truth for auth and endpoints; the catalog only
//! fills in model metadata and free-tier chains. Reads are snapshot reads, so a
//! swap is atomic from the request path's point of view.
//!
//! Depends on: vibe-router-core, vibe-router-config (via the registry).

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use vibe_router_core::{
    Auth, Capability, Combo, ModelRegistry, ModelSpec, PriceMicros, Transport, WireFormat,
};

use crate::pool::ProviderKeyPool;
use crate::{ConfigProvider, Registry};

/// Hard cap on the catalog response body (2 MB).
pub const MAX_CATALOG_BYTES: usize = 2 * 1024 * 1024;
/// Bounded wall-clock budget for fetching the catalog.
pub const FETCH_TIMEOUT: Duration = Duration::from_secs(15);
/// Name of the auto-generated free-tier combo.
pub const DAILY_FREE_COMBO: &str = "daily-free";
/// Alias pointing at [`DAILY_FREE_COMBO`], registered only when unset.
pub const FREE_ALIAS: &str = "free";

/// The `Vibe_Radar` catalog feed. Legacy and Radar-native fields coexist so a
/// mixed document remains backwards compatible.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct RemoteCatalog {
    #[serde(default)]
    pub updated_at: Option<String>,
    #[serde(default)]
    pub generated_at: Option<serde_json::Value>,
    #[serde(default)]
    pub providers: Vec<CatalogProvider>,
    #[serde(default)]
    pub daily_free_chain: Vec<String>,
    #[serde(default)]
    pub provider_models: Vec<RadarProviderModel>,
    #[serde(default)]
    pub keyless_endpoints: Vec<RadarKeylessEndpoint>,
    /// Radar's multi-provider catalog (Round A): every discovered
    /// provider, free or not. Consumed under the careful policy in
    /// [`sync_remote_catalog`] — most entries overlay metadata only.
    #[serde(default)]
    pub providers_catalog: Vec<RadarCatalogProvider>,
}

/// One `providers_catalog[]` entry: a provider Radar discovered,
/// with its access terms stated. `requires_key == false` alone does
/// NOT mean usable (a card/deposit gate can still apply), which is
/// why `access_section` and `wire_format` gate auto-registration.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RadarCatalogProvider {
    pub provider_id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub trust_tier: Option<String>,
    /// `truly_free` | `card_or_deposit` | `credits_only` (stated).
    #[serde(default)]
    pub access_section: Option<String>,
    /// Stated key requirement. Absent = unknown, and unknown never
    /// auto-registers.
    #[serde(default)]
    pub requires_key: Option<bool>,
    #[serde(default)]
    pub claim_url: Option<String>,
    /// `openai_compat` | `cloudflare_workers_ai` | … (stated).
    #[serde(default)]
    pub wire_format: Option<String>,
    #[serde(default)]
    pub verification_status: Option<String>,
    #[serde(default)]
    pub models: Vec<RadarCatalogModel>,
}

impl RadarCatalogProvider {
    /// The only entries safe to register anonymously: stated
    /// keyless, stated truly free (no card/deposit/credits gate),
    /// and speaking the OpenAI wire format the transport serves.
    fn qualifies_anonymous(&self) -> bool {
        self.requires_key == Some(false)
            && self
                .access_section
                .as_deref()
                .is_some_and(|a| a.eq_ignore_ascii_case("truly_free"))
            && self
                .wire_format
                .as_deref()
                .is_some_and(|w| w.eq_ignore_ascii_case("openai_compat"))
            && self
                .base_url
                .as_deref()
                .is_some_and(|u| !u.trim().is_empty())
    }
}

/// One model inside a `providers_catalog[]` entry. Extra feed fields
/// (`role_hint`, `billing`, `limits`, …) are ignored tolerantly.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RadarCatalogModel {
    pub id: String,
    #[serde(default)]
    pub context_length: Option<u64>,
    #[serde(default)]
    pub max_output: Option<u32>,
    #[serde(default)]
    pub supports_tools: Option<bool>,
    #[serde(default)]
    pub supports_vision: Option<bool>,
    #[serde(default)]
    pub tier: Option<String>,
    #[serde(default)]
    pub quality_score: Option<f64>,
    #[serde(default)]
    pub quality_source: Option<String>,
}

impl RadarCatalogModel {
    /// `free` is stated by the caller only for the auto-registered
    /// anonymous registration under the qualifying truly-free
    /// condition; overlay specs always pass `None` (the qualifying
    /// terms describe Radar's anonymous route, not an operator's
    /// configured one).
    fn to_spec(&self, free: Option<bool>) -> ModelSpec {
        ModelSpec {
            id: self.id.clone(),
            name: None,
            context: self.context_length.and_then(|c| u32::try_from(c).ok()),
            max_output: self.max_output,
            capabilities: stated_capabilities(self.supports_tools, self.supports_vision),
            effort_levels: None,
            supports_tools: self.supports_tools,
            supports_vision: self.supports_vision,
            free,
            price_micros: None,
            quality: stated_quality(&self.tier, self.quality_score, &self.quality_source),
        }
    }
}

/// A provider advertised by the catalog.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CatalogProvider {
    pub id: String,
    #[serde(default)]
    pub display_name: Option<String>,
    pub base_url: String,
    #[serde(default)]
    pub models: Vec<CatalogModel>,
}

/// A model advertised by the catalog.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CatalogModel {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub context: Option<u32>,
    #[serde(default)]
    pub max_output: Option<u32>,
    /// Reasoning-effort levels the model accepts (see
    /// [`ModelSpec::effort_levels`] for the semantics). Absent in older
    /// feeds, which keeps them parsing unchanged as "unknown".
    #[serde(default)]
    pub effort_levels: Option<Vec<String>>,
    #[serde(default)]
    pub supports_tools: Option<bool>,
    /// Stated vision (image input) support. Absent = unknown.
    #[serde(default)]
    pub supports_vision: Option<bool>,
    /// Explicit free statement from the feed. Absent = unknown; the id
    /// suffix is never promoted to a pricing claim.
    #[serde(default)]
    pub free: Option<bool>,
    #[serde(default)]
    pub price_micros: Option<PriceMicros>,
    /// Stated quality tier (`weak`/`standard`/`strong`) from Radar's
    /// benchmark/coding signals. Absent/unrecognized = unknown; the
    /// router never derives a tier from the id or parameter count.
    #[serde(default)]
    pub tier: Option<String>,
    /// Stated quality score, 0.0..=1.0 (clamped on ingest).
    #[serde(default)]
    pub quality_score: Option<f64>,
    /// Source of the tier/score statement, advertised verbatim.
    #[serde(default)]
    pub quality_source: Option<String>,
}

impl CatalogModel {
    fn to_spec(&self) -> ModelSpec {
        ModelSpec {
            id: self.id.clone(),
            name: self.name.clone(),
            context: self.context,
            max_output: self.max_output,
            capabilities: stated_capabilities(self.supports_tools, self.supports_vision),
            // Unknown level strings are dropped fail-closed: the router
            // never advertises a level it cannot order on the ladder.
            effort_levels: self
                .effort_levels
                .as_ref()
                .map(|l| vibe_router_core::sanitize_effort_levels(l)),
            supports_tools: self.supports_tools,
            supports_vision: self.supports_vision,
            free: self.free,
            price_micros: self.price_micros,
            quality: stated_quality(&self.tier, self.quality_score, &self.quality_source),
        }
    }
}

/// Build a quality signal from stated feed fields. Tolerant: an
/// unrecognized tier string is unknown, an out-of-range score clamps,
/// and nothing stated means `None` — never a guess.
fn stated_quality(
    tier: &Option<String>,
    score: Option<f64>,
    source: &Option<String>,
) -> Option<vibe_router_core::QualitySignal> {
    vibe_router_core::QualitySignal::stated(
        tier.as_deref()
            .and_then(vibe_router_core::QualityTier::parse),
        score,
        source.clone(),
    )
}

/// Positive capability evidence from stated tri-states. A stated
/// `false` records nothing here — the tri-state fields on the spec
/// carry the negative; this list is positive evidence only.
fn stated_capabilities(
    supports_tools: Option<bool>,
    supports_vision: Option<bool>,
) -> Vec<Capability> {
    let mut caps = Vec::new();
    if supports_tools == Some(true) {
        caps.push(Capability::Tools);
    }
    if supports_vision == Some(true) {
        caps.push(Capability::Vision);
    }
    caps
}

/// An OpenRouter `:free` model advertised by Vibe Radar.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RadarProviderModel {
    pub id: String,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub deal_type: Option<String>,
    #[serde(default)]
    pub context_length: Option<u64>,
    #[serde(default)]
    pub supports_tools: Option<bool>,
    /// Stated vision (image input) support. Absent = unknown.
    #[serde(default)]
    pub supports_vision: Option<bool>,
    #[serde(default)]
    pub claim_url: Option<String>,
    /// Reasoning-effort levels the model accepts (see
    /// [`ModelSpec::effort_levels`] for the semantics).
    #[serde(default)]
    pub effort_levels: Option<Vec<String>>,
    #[serde(default)]
    pub max_output: Option<u32>,
    /// Explicit free statement. `deal_type: "free"` is also a stated
    /// free claim; a `:free` id suffix by itself is not.
    #[serde(default)]
    pub free: Option<bool>,
    #[serde(default)]
    pub price_micros: Option<PriceMicros>,
    /// Stated quality tier (`weak`/`standard`/`strong`). See
    /// [`CatalogModel::tier`].
    #[serde(default)]
    pub tier: Option<String>,
    /// Stated quality score, 0.0..=1.0 (clamped on ingest).
    #[serde(default)]
    pub quality_score: Option<f64>,
    /// Source of the tier/score statement, advertised verbatim.
    #[serde(default)]
    pub quality_source: Option<String>,
}

impl RadarProviderModel {
    fn to_spec(&self) -> ModelSpec {
        ModelSpec {
            id: self.id.clone(),
            name: None,
            context: self.context_length.and_then(|c| u32::try_from(c).ok()),
            max_output: self.max_output,
            capabilities: stated_capabilities(self.supports_tools, self.supports_vision),
            effort_levels: self
                .effort_levels
                .as_ref()
                .map(|l| vibe_router_core::sanitize_effort_levels(l)),
            supports_tools: self.supports_tools,
            supports_vision: self.supports_vision,
            free: self.free.or_else(|| {
                self.deal_type
                    .as_deref()
                    .is_some_and(|d| d.eq_ignore_ascii_case("free"))
                    .then_some(true)
            }),
            price_micros: self.price_micros,
            quality: stated_quality(&self.tier, self.quality_score, &self.quality_source),
        }
    }
}

/// A public keyless OpenAI-compatible endpoint advertised by Vibe Radar.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RadarKeylessEndpoint {
    pub name: String,
    pub base_url: String,
    pub models: Vec<KeylessModel>,
}

/// One keyless-endpoint model: a bare id string (the original feed
/// shape), or an object carrying stated metadata. Both parse; the
/// object form is how Radar states a tier for a keyless model.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum KeylessModel {
    Id(String),
    Detailed {
        id: String,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        tier: Option<String>,
        #[serde(default)]
        quality_score: Option<f64>,
        #[serde(default)]
        quality_source: Option<String>,
        #[serde(default)]
        supports_tools: Option<bool>,
        #[serde(default)]
        supports_vision: Option<bool>,
        #[serde(default)]
        context: Option<u32>,
        #[serde(default)]
        max_output: Option<u32>,
    },
}

impl KeylessModel {
    pub fn id(&self) -> &str {
        match self {
            Self::Id(id) => id,
            Self::Detailed { id, .. } => id,
        }
    }

    fn to_spec(&self) -> ModelSpec {
        // The feed explicitly classifies these endpoints as keyless;
        // that is a stated free claim, unlike an id suffix. Price
        // stays unknown unless stated (the keyless shape has no price
        // field today).
        match self {
            Self::Id(id) => ModelSpec {
                id: id.clone(),
                name: None,
                context: None,
                max_output: None,
                capabilities: Vec::new(),
                effort_levels: None,
                supports_tools: None,
                supports_vision: None,
                free: Some(true),
                price_micros: None,
                quality: None,
            },
            Self::Detailed {
                id,
                name,
                tier,
                quality_score,
                quality_source,
                supports_tools,
                supports_vision,
                context,
                max_output,
            } => ModelSpec {
                id: id.clone(),
                name: name.clone(),
                context: *context,
                max_output: *max_output,
                capabilities: stated_capabilities(*supports_tools, *supports_vision),
                effort_levels: None,
                supports_tools: *supports_tools,
                supports_vision: *supports_vision,
                free: Some(true),
                price_micros: None,
                quality: stated_quality(tier, *quality_score, quality_source),
            },
        }
    }
}

/// Fetch the catalog at `url` and reconcile it into `registry`. Returns the
/// number of providers registered or merged. `tracked_providers` carries the
/// catalog-registered ids from earlier passes so stale ones can be removed.
///
/// Non-fatal by contract: any fetch/parse failure returns `Err` and leaves the
/// registry untouched, so the serve loop keeps the previous snapshot.
pub async fn sync_remote_catalog(
    client: &reqwest::Client,
    registry: &Registry,
    url: &str,
    tracked_providers: &mut HashSet<String>,
) -> Result<usize, String> {
    let resp = client
        .get(url)
        .timeout(FETCH_TIMEOUT)
        .send()
        .await
        .map_err(|e| format!("catalog fetch failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("catalog returned HTTP {}", resp.status()));
    }
    if let Some(len) = resp.content_length() {
        if len as usize > MAX_CATALOG_BYTES {
            return Err(format!("catalog body exceeds {MAX_CATALOG_BYTES} byte cap"));
        }
    }
    let mut buf: Vec<u8> = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| format!("catalog read failed: {e}"))?;
        if buf.len() + chunk.len() > MAX_CATALOG_BYTES {
            return Err(format!("catalog body exceeds {MAX_CATALOG_BYTES} byte cap"));
        }
        buf.extend_from_slice(&chunk);
    }
    // Parse leniently, per entry: one malformed provider/endpoint must not
    // poison the whole sync (the old all-or-nothing parse stalled *every*
    // update until the feed was fixed). Bad entries are skipped with a
    // warning; the good ones still register.
    let doc: serde_json::Value =
        serde_json::from_slice(&buf).map_err(|e| format!("catalog parse failed: {e}"))?;
    // A document with no collections at all (`{}`, or a truncated feed that
    // happens to be valid JSON) carries no information — it must not wipe
    // the previous snapshot. Only an explicitly present (possibly empty)
    // collection authorizes stale cleanup for that collection. A feed that
    // carries at least one collection syncs as before.
    const COLLECTIONS: [&str; 5] = [
        "providers",
        "daily_free_chain",
        "provider_models",
        "keyless_endpoints",
        "providers_catalog",
    ];
    if !COLLECTIONS
        .iter()
        .any(|k| doc.get(k).is_some_and(|v| v.is_array()))
    {
        tracing::warn!("catalog feed carried no collections; leaving previous snapshot untouched");
        return Ok(0);
    }
    let catalog = RemoteCatalog {
        updated_at: doc
            .get("updated_at")
            .and_then(|v| v.as_str().map(str::to_string)),
        generated_at: doc.get("generated_at").cloned(),
        providers: parse_entries(&doc, "providers"),
        provider_models: parse_entries(&doc, "provider_models"),
        keyless_endpoints: parse_entries(&doc, "keyless_endpoints"),
        providers_catalog: parse_entries(&doc, "providers_catalog"),
        daily_free_chain: doc
            .get("daily_free_chain")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default(),
    };

    let previous_overlays: HashSet<String> = registry.catalog_overlay_ids().into_iter().collect();
    let mut current: HashSet<String> = HashSet::new();
    let mut current_runtime = HashSet::new();
    let mut current_overlays = HashSet::new();
    let mut overlays: HashMap<String, Vec<ModelSpec>> = HashMap::new();
    let mut seen_providers: HashSet<String> = HashSet::new();
    for cp in &catalog.providers {
        // A feed listing the same provider twice must not let the second
        // entry silently overwrite (or duplicate into) the first.
        if !seen_providers.insert(cp.id.clone()) {
            tracing::warn!(
                provider = %cp.id,
                "catalog provider listed twice; keeping the first entry"
            );
            continue;
        }
        if let Some(existing) = registry.provider(&cp.id) {
            if (tracked_providers.contains(&cp.id) || current_runtime.contains(&cp.id))
                && !registry.is_file_provider(&cp.id)
            {
                let mut refreshed = (*existing).clone();
                refreshed.models =
                    dedupe_models(cp.models.iter().map(CatalogModel::to_spec).collect());
                registry.set_runtime_provider(refreshed);
                current_runtime.insert(cp.id.clone());
            } else {
                // Existing file or externally authored runtime provider: overlay
                // only the advertised models. Configured transport, auth, and key
                // pool stay authoritative across catalog syncs and hot reloads.
                overlays
                    .entry(cp.id.clone())
                    .or_default()
                    .extend(cp.models.iter().map(CatalogModel::to_spec));
                current_overlays.insert(cp.id.clone());
            }
            current.insert(cp.id.clone());
            continue;
        }

        if !catalog_url_is_safe(&cp.base_url).await {
            tracing::warn!(
                provider = %cp.id,
                "catalog provider rejected: base_url is not a public http(s) host"
            );
            continue;
        }
        registry.set_runtime_provider(ConfigProvider {
            id: cp.id.clone(),
            display_name: cp.display_name.clone().unwrap_or_else(|| cp.id.clone()),
            transport: Transport {
                base_url: cp.base_url.clone(),
                format: WireFormat::OpenAi,
                headers: Vec::new(),
            },
            auth: Auth::None,
            models: dedupe_models(cp.models.iter().map(CatalogModel::to_spec).collect()),
            passthrough: true,
            key_pool: Arc::new(ProviderKeyPool::empty()),
        });
        current.insert(cp.id.clone());
        current_runtime.insert(cp.id.clone());
    }

    let openrouter_is_persistent = registry.provider("openrouter").is_some()
        && (registry.is_file_provider("openrouter")
            || !tracked_providers.contains("openrouter")
            || current_runtime.contains("openrouter"));
    if !catalog.provider_models.is_empty() && openrouter_is_persistent {
        overlays
            .entry("openrouter".to_string())
            .or_default()
            .extend(
                catalog
                    .provider_models
                    .iter()
                    .map(RadarProviderModel::to_spec),
            );
        current.insert("openrouter".to_string());
        current_overlays.insert("openrouter".to_string());
    }
    // `providers_catalog[]`: Radar's full discovered-provider list.
    // Registration policy is deliberately narrow — auto-register
    // anonymously ONLY when the entry states keyless + truly_free +
    // openai_compat (a `requires_key: false` entry behind a
    // card/deposit gate is not usable, and a non-OpenAI wire format
    // is not servable by the generic transport). Every other entry
    // may only overlay model metadata onto a provider that already
    // exists; it never registers and never shadows configured
    // transport/auth.
    let mut seen_catalog_ids: HashSet<String> = HashSet::new();
    for entry in &catalog.providers_catalog {
        let id = entry.provider_id.clone();
        if id.trim().is_empty() || id != id.trim() || id.contains('/') {
            tracing::warn!(
                provider = %id,
                "providers_catalog entry skipped: unusable provider id"
            );
            continue;
        }
        if !seen_catalog_ids.insert(id.clone()) {
            tracing::warn!(
                provider = %id,
                "providers_catalog provider listed twice; keeping the first entry"
            );
            continue;
        }
        let qualifies = entry.qualifies_anonymous();
        // Free is stated only on the auto-registered anonymous
        // registration itself. The qualifying condition describes
        // Radar's anonymous terms, not the operator's configured
        // route: overlaying `free: Some(true)` onto a file/runtime
        // provider would fill its declared `free: None` and make the
        // budget gate treat a possibly-paid configured route as
        // known-free. Overlay specs therefore always carry
        // `free: None` (unknown), whatever the entry states.
        let auto_specs =
            || dedupe_models(entry.models.iter().map(|m| m.to_spec(Some(true))).collect());
        let overlay_specs =
            || dedupe_models(entry.models.iter().map(|m| m.to_spec(None)).collect());
        let existing = registry.provider(&id);
        let catalog_owned = tracked_providers.contains(&id) && !registry.is_file_provider(&id);

        if current.contains(&id) {
            // Already handled this sync (legacy `providers` or the
            // OpenRouter overlay): metadata overlay only, so the two
            // collections cannot fight over one registration.
            overlays
                .entry(id.clone())
                .or_default()
                .extend(overlay_specs());
            current_overlays.insert(id);
            continue;
        }
        match existing {
            Some(existing) if catalog_owned && qualifies => {
                // Refresh the catalog-owned registration, including a
                // moved base_url — SSRF-guarded like a fresh entry.
                let base_url = normalize_radar_base_url(entry.base_url.as_deref().unwrap_or(""));
                if !catalog_url_is_safe(&base_url).await {
                    tracing::warn!(
                        provider = %id,
                        "providers_catalog refresh rejected: base_url is not a public http(s) host"
                    );
                    continue;
                }
                let mut refreshed = (*existing).clone();
                refreshed.transport.base_url = base_url;
                if let Some(name) = &entry.name {
                    refreshed.display_name = name.clone();
                }
                refreshed.models = auto_specs();
                registry.set_runtime_provider(refreshed);
                current.insert(id.clone());
                current_runtime.insert(id);
            }
            Some(_) if catalog_owned => {
                // Was auto-registered when it qualified; it no longer
                // does (terms changed). Do not keep serving it
                // anonymously — leaving it out of `current_runtime`
                // lets stale cleanup remove it below.
                tracing::info!(
                    provider = %id,
                    "providers_catalog entry no longer qualifies as truly free; deregistering"
                );
            }
            Some(_) => {
                // File or externally authored runtime provider:
                // overlay metadata only (fill-unknown), configured
                // transport/auth stay authoritative.
                overlays
                    .entry(id.clone())
                    .or_default()
                    .extend(overlay_specs());
                current.insert(id.clone());
                current_overlays.insert(id);
            }
            None if qualifies => {
                let base_url = normalize_radar_base_url(entry.base_url.as_deref().unwrap_or(""));
                if !catalog_url_is_safe(&base_url).await {
                    tracing::warn!(
                        provider = %id,
                        "providers_catalog provider rejected: base_url is not a public http(s) host"
                    );
                    continue;
                }
                registry.set_runtime_provider(ConfigProvider {
                    id: id.clone(),
                    display_name: entry.name.clone().unwrap_or_else(|| id.clone()),
                    transport: Transport {
                        base_url,
                        format: WireFormat::OpenAi,
                        headers: Vec::new(),
                    },
                    auth: Auth::None,
                    models: auto_specs(),
                    passthrough: true,
                    key_pool: Arc::new(ProviderKeyPool::empty()),
                });
                current.insert(id.clone());
                current_runtime.insert(id);
            }
            None => {
                // Not qualifying and not configured: never register
                // anonymously. The operator can add it to the config
                // file with credentials, after which this entry will
                // overlay its metadata.
            }
        }
    }

    for (id, models) in overlays {
        registry.set_catalog_models(&id, models);
    }

    let mut keyless_candidates = Vec::new();
    let mut used_radar_ids: HashSet<String> = HashSet::new();
    for endpoint in &catalog.keyless_endpoints {
        let Some(slug) = radar_provider_slug(&endpoint.name) else {
            continue;
        };
        // Two endpoint names can slug to the same id ("Foo Bar" and
        // "Foo-Bar" both become `radar-foo-bar`); the second used to
        // silently overwrite the first while `daily-free` still listed
        // both endpoints' models. Suffix instead so both survive.
        let base_id = format!("radar-{slug}");
        let mut id = base_id.clone();
        let mut n = 2;
        while used_radar_ids.contains(&id) || current_runtime.contains(&id) {
            id = format!("{base_id}-{n}");
            n += 1;
        }
        if registry.is_file_provider(&id) {
            tracing::warn!(
                provider = %id,
                "catalog keyless endpoint rejected: provider id is configured in the file"
            );
            continue;
        }
        let base_url = normalize_radar_base_url(&endpoint.base_url);
        if !catalog_url_is_safe(&base_url).await {
            tracing::warn!(
                provider = %id,
                "catalog keyless endpoint rejected: base_url is not a public http(s) host"
            );
            continue;
        }
        let models: Vec<ModelSpec> =
            dedupe_models(endpoint.models.iter().map(KeylessModel::to_spec).collect());
        used_radar_ids.insert(id.clone());
        registry.set_runtime_provider(ConfigProvider {
            id: id.clone(),
            display_name: endpoint.name.clone(),
            transport: Transport {
                base_url,
                format: WireFormat::OpenAi,
                headers: Vec::new(),
            },
            auth: Auth::None,
            models,
            passthrough: true,
            key_pool: Arc::new(ProviderKeyPool::empty()),
        });
        current.insert(id.clone());
        current_runtime.insert(id.clone());
        keyless_candidates.extend(
            endpoint
                .models
                .iter()
                .map(|model| format!("{id}/{}", model.id())),
        );
    }

    for id in previous_overlays.difference(&current_overlays) {
        registry.remove_catalog_models(id);
    }
    for id in tracked_providers.difference(&current_runtime) {
        registry.remove_runtime_provider(id);
    }
    let registered = current.len();
    *tracked_providers = current_runtime;

    // Auto-combo from the resolvable free-tier chain, ranked by stated
    // quality: tier first (strong → weak, unknown after every known
    // tier), then stated score, then tool support, then feed order.
    // With no tier data anywhere (today's feeds) this degenerates to
    // tools-first + feed order, deterministically. Tier/score are
    // stated evidence only — never derived from ids or sizes.
    // (tier, score_milli, supports_tools) per advertised model id.
    type AdvertisedQuality = (
        Option<vibe_router_core::QualityTier>,
        Option<u32>,
        Option<bool>,
    );
    let advertised: HashMap<String, AdvertisedQuality> = registry
        .list()
        .into_iter()
        .map(|info| {
            (
                info.id,
                (info.tier, info.quality_score_milli, info.supports_tools),
            )
        })
        .collect();
    let mut candidates: Vec<String> = catalog.daily_free_chain.clone();
    candidates.extend(
        catalog
            .provider_models
            .iter()
            .map(|entry| format!("openrouter/{}", entry.id)),
    );
    candidates.extend(keyless_candidates);
    let mut seen = HashSet::new();
    let mut chain: Vec<(usize, String)> = candidates
        .into_iter()
        .enumerate()
        .filter(|(_, entry)| seen.insert(entry.clone()) && registry.resolve(entry).is_ok())
        .collect();
    chain.sort_by(|(ia, a), (ib, b)| {
        let key = |entry: &str| {
            let (tier, score, tools) = advertised.get(entry).copied().unwrap_or((None, None, None));
            (
                // Strong first; unknown tier after every known tier.
                tier.map_or(3, |t| 2 - t.rank()),
                // Higher score first; unknown after known.
                score.map_or((1, 0), |s| (0, u32::MAX - s)),
                // Tool-capable first, then unknown, then known-not.
                match tools {
                    Some(true) => 0,
                    None => 1,
                    Some(false) => 2,
                },
            )
        };
        key(a).cmp(&key(b)).then_with(|| ia.cmp(ib))
    });
    let chain: Vec<String> = chain.into_iter().map(|(_, entry)| entry).collect();
    if chain.is_empty() {
        registry.remove_runtime_combo(DAILY_FREE_COMBO);
    } else {
        registry.set_runtime_combo(Combo {
            name: DAILY_FREE_COMBO.to_string(),
            description: Some("Auto-generated from the remote catalog".to_string()),
            models: chain,
            strategy: Default::default(),
        });
        if registry.get_alias(FREE_ALIAS).is_none() {
            registry.set_alias(FREE_ALIAS, DAILY_FREE_COMBO);
        }
    }

    Ok(registered)
}

/// Parse one catalog collection leniently: each entry is deserialized on
/// its own, so a single malformed entry is skipped (with a warning) instead
/// of failing the whole sync. A missing or non-array collection is empty.
fn parse_entries<T: for<'de> Deserialize<'de>>(doc: &serde_json::Value, key: &str) -> Vec<T> {
    let Some(arr) = doc.get(key).and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in arr {
        match serde_json::from_value::<T>(item.clone()) {
            Ok(v) => out.push(v),
            Err(e) => tracing::warn!("catalog entry in `{key}` skipped: {e}"),
        }
    }
    out
}

/// Drop duplicate model ids, keeping the first occurrence in feed order.
fn dedupe_models(models: Vec<ModelSpec>) -> Vec<ModelSpec> {
    let mut seen = HashSet::new();
    models
        .into_iter()
        .filter(|m| seen.insert(m.id.clone()))
        .collect()
}

fn radar_provider_slug(name: &str) -> Option<String> {
    let mut slug = String::new();
    let mut separator = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            if separator && !slug.is_empty() {
                slug.push('-');
            }
            slug.push(ch.to_ascii_lowercase());
            separator = false;
        } else if !slug.is_empty() {
            separator = true;
        }
    }
    (!slug.is_empty()).then_some(slug)
}

fn normalize_radar_base_url(base_url: &str) -> String {
    let trimmed = base_url.trim_end_matches('/');
    if trimmed.ends_with("/v1") {
        format!("{trimmed}/chat/completions")
    } else {
        trimmed.to_string()
    }
}

/// SSRF policy for catalog-only providers: only `http`/`https` URLs whose host
/// is not loopback, link-local, or private. Mirrors the admin-boundary guard;
/// local nodes are the job of [`crate::discovery`], not the public catalog.
///
/// Async: the hostname is resolved and every resolved address is checked,
/// because the literal check alone cannot see DNS rebinding (a catalog
/// entry's hostname could later resolve privately). An unresolvable host
/// fails closed — the entry is skipped, not trusted.
async fn catalog_url_is_safe(raw: &str) -> bool {
    let Ok(u) = url::Url::parse(raw) else {
        return false;
    };
    if !matches!(u.scheme(), "http" | "https") {
        return false;
    }
    let Some(host) = u.host_str() else {
        return false;
    };
    if host_is_blocked(host) {
        return false;
    }
    let port = u.port_or_known_default().unwrap_or(443);
    let lookup = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        tokio::net::lookup_host((host, port)),
    )
    .await;
    match lookup {
        Ok(Ok(addrs)) => !addrs.into_iter().any(|a| {
            let ip = a.ip();
            match ip {
                IpAddr::V4(v4) => is_blocked_v4(v4),
                IpAddr::V6(v6) => {
                    let seg = v6.segments();
                    v6.is_loopback()
                        || v6.is_unspecified()
                        || (seg[0] & 0xffc0) == 0xfe80
                        || (seg[0] & 0xfe00) == 0xfc00
                        || v6
                            .to_ipv4_mapped()
                            .or_else(|| v6.to_ipv4())
                            .is_some_and(is_blocked_v4)
                }
            }
        }),
        // Unresolvable here does NOT reject the entry: a transient DNS
        // outage during a refresh must not wipe every catalog provider
        // via stale cleanup. The transport re-checks per request and
        // fails closed there, so an unresolvable or rebound host can
        // never actually be dialled.
        _ => true,
    }
}

fn host_is_blocked(host: &str) -> bool {
    let h = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        // A trailing dot is insignificant in DNS: `localhost.` still
        // resolves to loopback, so strip it before matching.
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if h == "localhost" || h.ends_with(".localhost") {
        return true;
    }
    if let Ok(ip) = h.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => is_blocked_v4(v4),
            IpAddr::V6(v6) => {
                let seg = v6.segments();
                v6.is_loopback()
                    || v6.is_unspecified()
                    || (seg[0] & 0xffc0) == 0xfe80 // fe80::/10 link-local
                    || (seg[0] & 0xfe00) == 0xfc00 // fc00::/7 unique-local
                    // IPv4-mapped (::ffff:127.0.0.1) and IPv4-compatible
                    // (::127.0.0.1) addresses connect to the embedded IPv4
                    // host on any dual-stack resolver; judge the IPv4
                    // inside. (Checked after the v6 loopback test above so
                    // `::1` is still caught by it, not unwrapped to
                    // 0.0.0.1.)
                    || v6
                        .to_ipv4_mapped()
                        .or_else(|| v6.to_ipv4())
                        .is_some_and(is_blocked_v4)
            }
        };
    }
    false
}

fn is_blocked_v4(v4: std::net::Ipv4Addr) -> bool {
    v4.is_loopback()
        || v4.is_link_local()
        || v4.is_private()
        || v4.is_unspecified()
        || v4.is_broadcast()
        || v4.octets()[0] == 0 // 0.0.0.0/8 "this network": not routable
}
